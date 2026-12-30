//! One track plan for file fMP4, live fMP4 and CMAF. Configuration is mutable
//! until its first dependent sample is queued, and track membership freezes at init.
use bytes::Bytes;
use codec_common::{
    FrameType,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use media_core::MediaFrame;

use crate::{
    av2::SequenceConstraint,
    errors::{Mp4AdapterError, Mp4AdapterResult},
    track::encode_video_sample_entry,
};

use super::{
    BufferedDuration, BufferedSample, FragmentMux, InitKind, MuxVideoConfig, VIDEO_TIMESCALE,
    VideoComposition,
    av2::Continuation,
    build_mux_audio_config, encode_video_sample_payload, require_codec,
    timing::{AudioEdit, Cadence, VideoDuration, rescale_ns_to_ticks, rescale_ticks_to_ns},
    validate_video_sample_codec,
};

pub(crate) enum TrackSelection {
    /// A file takes all configured tracks at the first explicit fragment cut.
    Configured { expect_audio: bool },
    Expected {
        video: bool,
        audio: bool,
        max_frames: usize,
        max_bytes: usize,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum Track {
    Video {
        cadence: Cadence,
    },
    Audio {
        step_ns: u64,
        edit: Option<AudioEdit>,
    },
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
    clock: TrackClock,
    pub(super) raised_peak: Option<Box<super::MuxAudioConfig>>,
    pub(crate) track: Track,
    pub(crate) sample: BufferedSample,
    av2: Option<Box<PendingAv2>>,
}

struct PendingAv2 {
    description: Option<MuxVideoConfig>,
    continuation: Continuation,
    constraint: SequenceConstraint,
}

/// A single translation for the lifetime of a track. Keep it with the
/// candidate until push so rejection or a failed flush cannot move the clock.
#[derive(Clone, Copy)]
pub(super) struct TrackClock(i128);

impl TrackClock {
    fn join(
        raw: u64,
        base: Option<u64>,
        peer: &[BufferedSample],
        peer_end: Option<u64>,
        selection: &TrackSelection,
    ) -> Self {
        const MAX_STARTUP_SKEW_NS: u64 = 500_000_000;
        let anchor = match base {
            Some(base) if raw < base => peer
                .first()
                .map(|s| s.dts_ns)
                .or(peer_end)
                .unwrap_or(base)
                .max(base),
            // Recordings arrive on the input's common media clock. A large
            // first-packet offset can be an intentional edit. Only a live
            // packager may be joining two independent clock epochs here.
            None if matches!(selection, TrackSelection::Expected { .. })
                && let (Some(first), Some(last)) = (peer.first(), peer.last())
                && (first.dts_ns.saturating_sub(raw) > MAX_STARTUP_SKEW_NS
                    || raw.saturating_sub(last.dts_ns) > MAX_STARTUP_SKEW_NS) =>
            {
                first.dts_ns
            }
            _ => raw,
        };
        Self(i128::from(anchor) - i128::from(raw))
    }

    fn decode_time(self, raw: u64) -> Mp4AdapterResult<u64> {
        u64::try_from(i128::from(raw) + self.0).map_err(|_| {
            Mp4AdapterError::InvalidFragment("decode timestamp overflow after rebasing".into())
        })
    }

    fn presentation_time(self, raw: u64) -> Mp4AdapterResult<i128> {
        let pts = i128::from(raw) + self.0;
        if pts > i128::from(u64::MAX) {
            return Err(Mp4AdapterError::InvalidFragment(
                "presentation timestamp overflow after rebasing".into(),
            ));
        }
        Ok(pts)
    }
}

pub(super) struct AudioTail {
    end_ns: u64,
    step_ns: u64,
}

impl FragmentMux {
    pub(crate) fn audio_end_ns(&self) -> Option<u64> {
        self.audio_tail.as_ref().map(|tail| tail.end_ns)
    }

    pub(crate) fn waiting_for_av2(&self) -> bool {
        self.av2.configured() && self.video_cfg.is_none()
    }

    pub(crate) fn ready(&self) -> bool {
        if self.waiting_for_av2() {
            return false;
        }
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
        let input = self.prepare_input(frame)?;
        if let Input::Sample(next) = &input {
            self.validate_payload(next)?;
        }
        Ok(input)
    }

    fn validate_payload(&self, next: &PendingSample) -> Mp4AdapterResult<()> {
        if next.sample.payload.len() > self.payload_limit {
            return Err(Mp4AdapterError::InvalidFragment(
                "sample exceeds the fragment payload limit".into(),
            ));
        }
        if self.waiting_for_av2()
            && next.av2.is_none()
            && let TrackSelection::Expected {
                max_frames,
                max_bytes,
                ..
            } = self.selection
            && (self.pending_samples() >= max_frames
                || next.sample.payload.len() > max_bytes.saturating_sub(self.pending_bytes))
        {
            return Err(Mp4AdapterError::InvalidFragment(
                "waiting for AV2 display dimensions exceeded the initialization limit".into(),
            ));
        }
        Ok(())
    }

    fn pending_video(
        &self,
        frame_info: &VideoFrameInfo,
        duration_ns: Option<std::num::NonZeroU64>,
        encode: impl FnOnce() -> Mp4AdapterResult<Bytes>,
    ) -> Mp4AdapterResult<PendingSample> {
        let raw_dts_ns = frame_info.timestamp.dts();
        let raw_pts_ns = frame_info.timestamp.pts();
        let clock = self.video.clock.unwrap_or_else(|| {
            TrackClock::join(
                raw_dts_ns,
                self.base_ns,
                &self.audio.samples,
                self.audio_end_ns(),
                &self.selection,
            )
        });
        let dts_ns = clock.decode_time(raw_dts_ns)?;
        let pts_ns = clock.presentation_time(raw_pts_ns)?;
        let base = self.video_origin(dts_ns);
        VideoComposition::new(frame_info.codec_id, base).checked_offset(dts_ns, pts_ns)?;
        let duration = VideoDuration::checked(dts_ns, duration_ns)?;
        let (cadence, gap) = self.video_cadence.after(dts_ns, duration);
        // AV2 sample timestamps carry the decode clock even without CI.
        let av2 = frame_info.codec_id == VideoCodecCommon::AV2;
        // A gap starts a new tfdt. Only a continuous step has to fit one
        // sample_duration, with no rounding to the previous sample's DTS.
        if av2
            && !gap
            && let Some(last) = self.video_cadence.last_ns
        {
            let previous = rescale_ns_to_ticks(last.saturating_sub(base), VIDEO_TIMESCALE);
            super::timing::video_decode_tick(base, dts_ns, Some(previous))?;
        }
        // A timer may have committed the preceding interval without
        // lookahead. It is now too late to shorten it for a new DTS.
        if self.video.samples.is_empty()
            && (av2 || self.video_cadence.duration.is_some())
            && let Some(base) = self.base_ns
            && rescale_ns_to_ticks(dts_ns.saturating_sub(base), VIDEO_TIMESCALE)
                < self.video.next_dts_ticks
        {
            return Err(Mp4AdapterError::InvalidFragment(
                "video DTS overlaps a committed sample duration".into(),
            ));
        }
        Ok(PendingSample {
            clock,
            av2: None,
            raised_peak: None,
            track: Track::Video { cadence },
            sample: BufferedSample {
                ingested_at: frame_info.ingested_at,
                dts_ns,
                pts_ns,
                is_sync: frame_info.frame_type == FrameType::KeyFrame,
                gap_before: gap,
                duration: BufferedDuration::Video(duration),
                payload: encode()?,
            },
        })
    }

    fn prepare_input(&mut self, frame: &MediaFrame) -> Mp4AdapterResult<Input> {
        let (video, audio) = match self.selection {
            TrackSelection::Configured { .. } => (true, true),
            TrackSelection::Expected { video, audio, .. } => (video, audio),
        };
        if audio && let InitKind::Segmented(profile, _) = self.kind {
            let codec = match frame {
                MediaFrame::AudioConfig { config, .. } => Some(config.as_ref().into()),
                MediaFrame::Audio { frame_info, .. } => Some(frame_info.codec_id),
                _ => None,
            };
            if let Some(codec) = codec
                && !profile.supports_audio(codec)
            {
                return Err(Mp4AdapterError::UnsupportedCodec(format!(
                    "{} audio profile for {}",
                    match profile {
                        super::SegmentProfile::Cmaf => "CMAF",
                        super::SegmentProfile::IsoffLive => "ISO BMFF live DASH",
                    },
                    codec.get_codec_name()
                )));
            }
        }
        match frame {
            MediaFrame::VideoConfig {
                config, layer_id, ..
            } if video => {
                if self.av2.other_layer(layer_id.as_deref())
                    || self
                        .video_cfg
                        .as_ref()
                        .is_some_and(|cfg| cfg.selected_layer != *layer_id)
                {
                    return Ok(Input::Ignored);
                }
                let codec = VideoCodecCommon::from(config.as_ref());
                if self.cenc.is_some()
                    && !matches!(codec, VideoCodecCommon::AVC | VideoCodecCommon::HEVC)
                {
                    return Err(Mp4AdapterError::UnsupportedCodec(format!(
                        "CENC is not supported for video codec {codec:?}"
                    )));
                }
                if let VideoConfig::Av2(expected) = config.as_ref() {
                    if matches!(
                        self.kind,
                        InitKind::Segmented(super::SegmentProfile::IsoffLive, _)
                    ) {
                        return Err(Mp4AdapterError::UnsupportedCodec(
                            "segmented AV2 requires a CMAF track".into(),
                        ));
                    }
                    if let Some(cfg) = &self.video_cfg {
                        require_codec(cfg.codec, VideoCodecCommon::AV2)?;
                    }
                    // A declaration can be replaced before any sample is accepted.
                    // Check it against the track without fixing the first sequence.
                    let mut candidate = self.av2_constraint;
                    candidate.observe(
                        std::iter::once(expected.sequence())
                            .chain(expected.external_parameters().map(|(_, o)| o)),
                    )?;
                    let frozen = self.initialized() || !self.video.samples.is_empty();
                    return Ok(if self.av2.configure(expected, layer_id.clone(), frozen)? {
                        Input::Configured
                    } else {
                        Input::Ignored
                    });
                }
                if self.av2.configured() {
                    return Err(Mp4AdapterError::VideoConfigurationChanged);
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
                    return Err(Mp4AdapterError::VideoConfigurationChanged);
                }
                let cenc_params = match &entry {
                    mp4_formats::boxes::SampleEntry::Avc { avcc, .. } => {
                        let rec = wire_codec::WireDecode::decode_exact(avcc.clone())?;
                        Some(crate::cenc::CencVideoParams::Avc(
                            codec_h264::slice::AvcParameterSets::from_avcc(&rec),
                        ))
                    }
                    mp4_formats::boxes::SampleEntry::Hevc { hvcc, .. } => {
                        let rec = wire_codec::WireDecode::decode_exact(hvcc.clone())?;
                        Some(crate::cenc::CencVideoParams::Hevc(
                            codec_hevc::slice::HevcParameterSets::from_hvcc(&rec),
                        ))
                    }
                    _ => None,
                };
                self.video_cfg = Some(MuxVideoConfig {
                    codec,
                    entry,
                    width,
                    height,
                    selected_layer: layer_id.clone(),
                    cenc_params,
                });
                Ok(Input::Configured)
            }
            MediaFrame::AudioConfig { config, .. } if audio => {
                let next = build_mux_audio_config(config)?;
                if let Some(current) = &self.audio_cfg {
                    if current.covers(&next) {
                        return Ok(Input::Ignored);
                    }
                    if !self.audio.samples.is_empty() && !next.covers(current) {
                        return Err(Mp4AdapterError::AudioConfigurationChanged);
                    }
                }
                if self.initialized() {
                    return Err(Mp4AdapterError::AudioConfigurationChanged);
                }
                self.audio_cfg = Some(next);
                Ok(Input::Configured)
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } if video => {
                if self.av2.configured() {
                    if self.av2.other_layer(frame_info.layer_id.as_deref()) {
                        return Ok(Input::Ignored);
                    }
                    require_codec(VideoCodecCommon::AV2, frame_info.codec_id)?;
                    require_codec(frame_info.codec_id, payload.codec_id())?;
                    let VideoFrameUnit::Av2 { unit } = payload else {
                        unreachable!()
                    };
                    let mut constraint = self.av2_constraint;
                    if matches!(constraint, SequenceConstraint::Cmaf(_)) {
                        let selected = crate::av2::active(unit)?;
                        constraint.observe(
                            std::iter::once(selected.sequence())
                                .chain(selected.external_parameters().map(|(_, o)| o))
                                .chain(unit.obus().iter().map(|r| &r.obu)),
                        )?;
                    }
                    let prepared = self
                        .av2
                        .prepare(unit, frame_info, self.video_cfg.as_ref())?;
                    if prepared.description.is_some()
                        && (self.initialized() || self.video_cfg.is_some())
                    {
                        return Err(Mp4AdapterError::VideoConfigurationChanged);
                    }
                    let mut next =
                        self.pending_video(frame_info, prepared.continuation.duration_ns, || {
                            Ok(prepared.payload)
                        })?;
                    next.av2 = Some(Box::new(PendingAv2 {
                        description: prepared.description,
                        continuation: prepared.continuation,
                        constraint,
                    }));
                    return Ok(Input::Sample(next));
                }
                let Some(cfg) = &self.video_cfg else {
                    validate_video_sample_codec(frame_info.codec_id, payload)?;
                    return self.unconfigured_sample("video");
                };
                if cfg.selected_layer != frame_info.layer_id {
                    return Ok(Input::Ignored);
                }
                require_codec(cfg.codec, frame_info.codec_id)?;
                self.pending_video(
                    frame_info,
                    frame_info.timestamp.decode_duration_ns(),
                    || encode_video_sample_payload(frame_info.codec_id, payload),
                )
                .map(Input::Sample)
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } if audio => {
                let Some(cfg) = &self.audio_cfg else {
                    return self.unconfigured_sample("audio");
                };
                require_codec(cfg.codec, frame_info.codec_id)?;
                let packet = cfg.validate_sample(payload)?;
                if packet.raised_peak.is_some() && self.initialized() {
                    // The dec3 maximum in a published init cannot be
                    // increased in place. Reject before touching either track.
                    return Err(Mp4AdapterError::AudioConfigurationChanged);
                }
                let raw_ts = frame_info.timestamp_nano;
                let clock = self.audio.clock.unwrap_or_else(|| {
                    let video_end = self.base_ns.map(|base| {
                        base.saturating_add(rescale_ticks_to_ns(
                            self.video.next_dts_ticks,
                            super::VIDEO_TIMESCALE,
                        ))
                    });
                    TrackClock::join(
                        raw_ts,
                        self.base_ns,
                        &self.video.samples,
                        video_end,
                        &self.selection,
                    )
                });
                let translated_ts = clock.decode_time(raw_ts)?;
                let floor_ns = self.audio_end_ns().or(self.base_ns).unwrap_or_default();
                let dts_ns = translated_ts.max(floor_ns);
                let ticks = cfg.sample_ticks(frame_info, packet.ticks);
                let step_ns = rescale_ticks_to_ns(u64::from(ticks), cfg.timescale.get());
                let gap = self
                    .audio_tail
                    .as_ref()
                    .is_some_and(|tail| dts_ns.saturating_sub(tail.end_ns) >= tail.step_ns);
                Ok(Input::Sample(PendingSample {
                    clock,
                    av2: None,
                    raised_peak: packet.raised_peak,
                    track: Track::Audio {
                        step_ns,
                        edit: cfg.audio_edit(frame_info)?,
                    },
                    sample: BufferedSample {
                        ingested_at: frame_info.ingested_at,
                        dts_ns,
                        pts_ns: i128::from(dts_ns),
                        is_sync: packet.is_sync,
                        gap_before: gap,
                        duration: BufferedDuration::Audio(ticks),
                        payload: payload.clone(),
                    },
                }))
            }
            _ => Ok(Input::Ignored),
        }
    }

    fn unconfigured_sample(&self, kind: &'static str) -> Mp4AdapterResult<Input> {
        if matches!(self.selection, TrackSelection::Configured { .. }) {
            // A file or stdout recording cannot signal a skipped sample to
            // a live delivery driver. Reject it even before the first cut.
            return Err(Mp4AdapterError::MissingTrackConfiguration { kind });
        }
        Ok(Input::Ignored)
    }

    pub(crate) fn push(&mut self, pending: PendingSample) {
        self.pending_bytes += pending.sample.payload.len();
        match pending.track {
            Track::Video { cadence } => {
                if let Some(update) = pending.av2 {
                    if let Some(description) = update.description {
                        self.video_cfg = Some(description);
                    }
                    self.av2.commit(update.continuation);
                    self.av2_constraint = update.constraint;
                }
                self.video_cadence = cadence;
                self.video.clock = Some(pending.clock);
                self.video.samples.push(pending.sample);
            }
            Track::Audio { step_ns, edit } => {
                if let Some(next) = pending.raised_peak {
                    self.audio_cfg = Some(*next);
                }
                // A source edit belongs to the recording. An open
                // live publication may loop or replace that source.
                if matches!(self.selection, TrackSelection::Configured { .. })
                    && !self.initialized()
                {
                    if self.audio.clock.is_none() {
                        self.audio_edit = edit;
                    } else if edit.is_some() {
                        self.audio_edit = None;
                    }
                }
                self.audio.clock = Some(pending.clock);
                self.audio_tail = Some(AudioTail {
                    end_ns: pending.sample.dts_ns.saturating_add(step_ns),
                    step_ns,
                });
                self.audio.samples.push(pending.sample);
            }
        }
    }
}
