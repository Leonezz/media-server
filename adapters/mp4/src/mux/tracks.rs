//! One track plan for file fMP4, live fMP4 and CMAF. Configuration is mutable
//! until its first dependent sample is queued, and track membership freezes at init.
use codec_common::FrameType;
use media_core::MediaFrame;

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    track::encode_video_sample_entry,
};

use super::{
    BufferedSample, FragmentMux, MuxVideoConfig, build_mux_audio_config,
    encode_video_sample_payload,
    timing::{Cadence, rescale_ticks_to_ns},
};

pub(crate) enum TrackSelection {
    /// A file takes all configured tracks at the first explicit fragment cut.
    Configured,
    Expected {
        video: bool,
        audio: bool,
        max_frames: usize,
        max_bytes: usize,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum Track {
    Video(Cadence),
    Audio { step_ns: u64 },
}

impl Track {
    pub(crate) fn step_ns(self) -> u64 {
        match self {
            Self::Video(cadence) => cadence.step_ns(),
            Self::Audio { step_ns } => step_ns,
        }
    }
}

pub(crate) enum Input {
    Ignored,
    Configured,
    Sample(PendingSample),
}

/// Lookahead is computed once, but the new cadence only takes effect after
/// closing any fragment that precedes this sample.
pub(crate) struct PendingSample {
    pub(crate) track: Track,
    pub(crate) sample: BufferedSample,
    pub(crate) gap: bool,
}

impl FragmentMux {
    pub(crate) fn audio_end_ns(&self) -> Option<u64> {
        let cfg = self.audio_cfg.as_ref()?;
        let sample = self.audio.samples.last()?;
        let ticks = sample
            .intrinsic_duration_ticks
            .unwrap_or(cfg.default_sample_ticks);
        Some(
            sample
                .dts_ns
                .saturating_add(rescale_ticks_to_ns(u64::from(ticks), cfg.timescale)),
        )
    }

    pub(crate) fn ready(&self) -> bool {
        let TrackSelection::Expected {
            video,
            audio,
            max_frames,
            max_bytes,
        } = self.selection
        else {
            return true;
        };
        self.initialized()
            || ((!video || self.video_cfg.is_some()) && (!audio || self.audio_cfg.is_some()))
            || (self.pending_samples() > 0
                && (self.pending_samples() >= max_frames || self.pending_bytes >= max_bytes))
    }

    pub(crate) fn select(&mut self, frame: &MediaFrame) -> Mp4AdapterResult<Input> {
        let (video, audio) = match self.selection {
            TrackSelection::Configured => (true, true),
            TrackSelection::Expected { video, audio, .. } => (video, audio),
        };
        match frame {
            MediaFrame::VideoConfig {
                config, layer_id, ..
            } if video => {
                if self
                    .video_cfg
                    .as_ref()
                    .is_some_and(|cfg| cfg.selected_layer != *layer_id)
                {
                    return Ok(Input::Ignored);
                }
                let (entry, width, height, _) = encode_video_sample_entry(config)?;
                if self
                    .video_cfg
                    .as_ref()
                    .is_some_and(|cfg| cfg.entry == entry)
                {
                    return Ok(Input::Ignored);
                }
                if self.initialized() || !self.video.samples.is_empty() {
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "incompatible VideoConfig after buffering video or initializing fMP4"
                            .into(),
                    ));
                }
                self.video_cfg = Some(MuxVideoConfig {
                    entry,
                    width,
                    height,
                    selected_layer: layer_id.clone(),
                });
                Ok(Input::Configured)
            }
            MediaFrame::AudioConfig { config, .. } if audio => {
                let next = build_mux_audio_config(config)?;
                if self
                    .audio_cfg
                    .as_ref()
                    .is_some_and(|cfg| cfg.entry == next.entry && cfg.timescale == next.timescale)
                {
                    return Ok(Input::Ignored);
                }
                if self.initialized() || !self.audio.samples.is_empty() {
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "incompatible AudioConfig after buffering audio or initializing fMP4"
                            .into(),
                    ));
                }
                self.audio_cfg = Some(next);
                Ok(Input::Configured)
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } if video => {
                let Some(cfg) = &self.video_cfg else {
                    return self.unconfigured_sample("video");
                };
                if cfg.selected_layer != frame_info.layer_id {
                    return Ok(Input::Ignored);
                }
                let dts_ns = frame_info.timestamp.dts();
                let (cadence, gap) = self.video_cadence.after(dts_ns);
                Ok(Input::Sample(PendingSample {
                    track: Track::Video(cadence),
                    sample: BufferedSample {
                        dts_ns,
                        pts_ns: frame_info.timestamp.pts(),
                        is_sync: frame_info.frame_type == FrameType::KeyFrame,
                        intrinsic_duration_ticks: None,
                        payload: encode_video_sample_payload(payload)?,
                    },
                    gap,
                }))
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } if audio => {
                let Some(cfg) = &self.audio_cfg else {
                    return self.unconfigured_sample("audio");
                };
                let dts_ns = frame_info.timestamp_nano;
                let ticks = cfg.sample_ticks(frame_info, payload);
                let step_ns = rescale_ticks_to_ns(u64::from(ticks), cfg.timescale);
                let gap = self.audio.samples.last().is_some_and(|last| {
                    let previous = rescale_ticks_to_ns(
                        u64::from(
                            last.intrinsic_duration_ticks
                                .unwrap_or(cfg.default_sample_ticks),
                        ),
                        cfg.timescale,
                    );
                    dts_ns.saturating_sub(last.dts_ns) >= previous * 2
                });
                Ok(Input::Sample(PendingSample {
                    track: Track::Audio { step_ns },
                    sample: BufferedSample {
                        dts_ns,
                        pts_ns: dts_ns,
                        is_sync: true,
                        intrinsic_duration_ticks: Some(ticks),
                        payload: payload.clone(),
                    },
                    gap,
                }))
            }
            _ => Ok(Input::Ignored),
        }
    }

    fn unconfigured_sample(&self, kind: &str) -> Mp4AdapterResult<Input> {
        if self.initialized() && matches!(self.selection, TrackSelection::Configured) {
            return Err(Mp4AdapterError::InvalidFragment(format!(
                "received {kind} sample after fMP4 initialization without a {kind} track"
            )));
        }
        Ok(Input::Ignored)
    }

    pub(crate) fn push(&mut self, pending: PendingSample) {
        self.pending_bytes += pending.sample.payload.len();
        if let Track::Video(cadence) = pending.track {
            self.video_cadence = cadence;
            self.video.samples.push(pending.sample);
        } else {
            self.audio.samples.push(pending.sample);
        }
    }
}
