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
    Video { cadence: Cadence, shift_ns: u64 },
    Audio { step_ns: u64, shift_ns: u64 },
}

impl Track {
    pub(crate) fn step_ns(self) -> u64 {
        match self {
            Self::Video { cadence, .. } => cadence.step_ns(),
            Self::Audio { step_ns, .. } => step_ns,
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
}

pub(super) struct AudioTail {
    end_ns: u64,
    step_ns: u64,
}

impl FragmentMux {
    pub(crate) fn audio_end_ns(&self) -> Option<u64> {
        self.audio_tail.as_ref().map(|tail| tail.end_ns)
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
                let raw_dts_ns = frame_info.timestamp.dts();
                let raw_pts_ns = frame_info.timestamp.pts();
                // Only a first sample predating the already committed origin
                // (or separated from a pre-flush peer epoch by > MAX_SAMPLE_STEP_NS)
                // needs a new anchor. Translate the whole track once, preserving
                // frame intervals and signed CTS across fragment boundaries.
                let shift_ns = match (self.video_cadence.last_ns, self.base_ns) {
                    (None, Some(base_ns)) if raw_dts_ns < base_ns => {
                        self.audio
                            .samples
                            .first()
                            .map(|sample| sample.dts_ns)
                            .or_else(|| self.audio_end_ns())
                            .unwrap_or(base_ns)
                            .max(base_ns)
                            - raw_dts_ns
                    }
                    (None, None) => self
                        .audio
                        .samples
                        .first()
                        .filter(|first| {
                            first.dts_ns.saturating_sub(raw_dts_ns) > super::MAX_SAMPLE_STEP_NS
                        })
                        .map_or(0, |first| first.dts_ns - raw_dts_ns),
                    _ => self.video_shift_ns,
                };
                let translate = |ns: u64| {
                    ns.checked_add(shift_ns).ok_or_else(|| {
                        Mp4AdapterError::InvalidFragment(
                            "video timestamp overflow after rebasing".into(),
                        )
                    })
                };
                let dts_ns = translate(raw_dts_ns)?;
                let pts_ns = translate(raw_pts_ns)?;
                let (cadence, gap) = self.video_cadence.after(dts_ns);
                Ok(Input::Sample(PendingSample {
                    track: Track::Video { cadence, shift_ns },
                    sample: BufferedSample {
                        ingested_at: frame_info.ingested_at,
                        dts_ns,
                        pts_ns,
                        is_sync: frame_info.frame_type == FrameType::KeyFrame,
                        gap_before: gap,
                        intrinsic_duration_ticks: None,
                        payload: encode_video_sample_payload(payload)?,
                    },
                }))
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } if audio => {
                let Some(cfg) = &self.audio_cfg else {
                    return self.unconfigured_sample("audio");
                };
                // Audio has no composition offset. Translate the track once when
                // joining from an earlier or disjoint clock epoch, then clamp only
                // minor sub-packet jitter/duplicates against the committed floor so
                // real post-join audio pauses remain visible in `gap_before` and `tfdt`.
                let raw_ts = frame_info.timestamp_nano;
                let shift_ns = match (self.audio_end_ns(), self.base_ns) {
                    (None, Some(base_ns)) if raw_ts < base_ns => {
                        self.video
                            .samples
                            .first()
                            .map_or_else(
                                || {
                                    base_ns.saturating_add(rescale_ticks_to_ns(
                                        self.video.next_dts_ticks,
                                        super::VIDEO_TIMESCALE,
                                    ))
                                },
                                |sample| sample.dts_ns,
                            )
                            .max(base_ns)
                            - raw_ts
                    }
                    (None, None) => self
                        .video
                        .samples
                        .first()
                        .filter(|first| {
                            first.dts_ns.saturating_sub(raw_ts) > super::MAX_SAMPLE_STEP_NS
                        })
                        .map_or(0, |first| first.dts_ns - raw_ts),
                    _ => self.audio_shift_ns,
                };
                let translated_ts = raw_ts.checked_add(shift_ns).ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment(
                        "audio timestamp overflow after rebasing".into(),
                    )
                })?;
                let floor_ns = self.audio_end_ns().or(self.base_ns).unwrap_or_default();
                let dts_ns = translated_ts.max(floor_ns);
                let ticks = cfg.sample_ticks(frame_info, payload);
                let step_ns = rescale_ticks_to_ns(u64::from(ticks), cfg.timescale);
                let gap = self
                    .audio_tail
                    .as_ref()
                    .is_some_and(|tail| dts_ns.saturating_sub(tail.end_ns) >= tail.step_ns);
                Ok(Input::Sample(PendingSample {
                    track: Track::Audio { step_ns, shift_ns },
                    sample: BufferedSample {
                        ingested_at: frame_info.ingested_at,
                        dts_ns,
                        pts_ns: dts_ns,
                        is_sync: true,
                        gap_before: gap,
                        intrinsic_duration_ticks: Some(ticks),
                        payload: payload.clone(),
                    },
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
        match pending.track {
            Track::Video { cadence, shift_ns } => {
                self.video_cadence = cadence;
                self.video_shift_ns = shift_ns;
                self.video.samples.push(pending.sample);
            }
            Track::Audio { step_ns, shift_ns } => {
                self.audio_shift_ns = shift_ns;
                self.audio_tail = Some(AudioTail {
                    end_ns: pending.sample.dts_ns.saturating_add(step_ns),
                    step_ns,
                });
                self.audio.samples.push(pending.sample);
            }
        }
    }
}
