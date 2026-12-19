//! Track-local filtering happens after each complete MP4 record has been decoded.
//! Protocol engines own the response cursor and commit it after successful delivery.
use std::time::{Duration, Instant};

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapSequencer, WireTap},
};
use media_core::{
    MediaFrame,
    delivery::{DeliveryPolicy, QueueLimits},
};
use mp4_adapter::errors::Mp4AdapterError;

use crate::{engine::HttpFmp4DemuxEngine, errors::HttpFmp4ClientResult};

/// A complete fragment may repackage the samples of several previously
/// streamed chunks. Compare decode times per track, never interleaved order
/// or presentation times (which can go backwards).
#[derive(Clone, Copy, Default)]
pub struct MediaProgress {
    audio: Option<u64>,
    video: Option<u64>,
}

impl MediaProgress {
    /// A new audio rendition must not inherit a video decoder's position.
    pub fn audio_only(self) -> Self {
        Self {
            audio: self.audio,
            video: None,
        }
    }

    /// Merge samples already delivered by an external audio rendition.
    pub fn include_audio(&mut self, other: Self) {
        self.audio = self.audio.max(other.audio);
    }

    fn position(&mut self, frame: &MediaFrame) -> Option<&mut Option<u64>> {
        match frame {
            MediaFrame::Audio { .. } => Some(&mut self.audio),
            MediaFrame::Video { .. } => Some(&mut self.video),
            _ => None,
        }
    }
}

const SUB_SAMPLE_TOLERANCE_NS: i128 = 1_000_000;

/// Only compare against positions committed *before* this response. A response
/// may itself contain distinct samples with identical decode times.
#[derive(Default)]
pub struct SegmentContinuation<'a> {
    after: MediaProgress,
    progress: Option<&'a mut MediaProgress>,
    timestamp_shift_ns: i128,
    video_preroll_allowance_ns: i128,
    video_dts_floor: Option<u64>,
    discontinuity_sequence: Option<u64>,
    probe: Option<&'a mut AccessPointProbe>,
}

impl<'a> SegmentContinuation<'a> {
    pub fn resume(progress: &'a mut MediaProgress) -> Self {
        Self::resume_at(progress, 0)
    }

    /// Map a representation's raw decode and presentation clocks into the same
    /// coordinates as the last delivered samples, preserving signed CTS.
    pub fn resume_at(progress: &'a mut MediaProgress, timestamp_shift_ns: i128) -> Self {
        Self {
            after: *progress,
            progress: Some(progress),
            timestamp_shift_ns,
            video_preroll_allowance_ns: 0,
            video_dts_floor: None,
            discontinuity_sequence: None,
            probe: None,
        }
    }

    /// Allow a higher-preroll replacement video representation to admit its
    /// access point while keeping transition DTS monotonic and PTS aligned.
    pub fn with_video_preroll_allowance(mut self, allowance_ns: i128) -> Self {
        self.video_preroll_allowance_ns = allowance_ns.max(0);
        self
    }

    /// Identify this response's source clock without retiming its samples.
    pub fn with_discontinuity_sequence(mut self, sequence: u64) -> Self {
        self.discontinuity_sequence = Some(sequence);
        self
    }

    pub fn with_access_point_probe(mut self, probe: &'a mut AccessPointProbe) -> Self {
        self.probe = Some(probe);
        self
    }

    pub(super) fn active(&self) -> bool {
        self.probe
            .as_deref()
            .is_none_or(AccessPointProbe::is_accepted)
    }

    pub(super) fn rejected(&self) -> bool {
        self.probe
            .as_deref()
            .is_some_and(AccessPointProbe::is_rejected)
    }

    pub(super) fn start_probe(&mut self, now: Instant, limits: QueueLimits) {
        if let Some(probe) = &mut self.probe {
            probe.start(now, limits);
        }
    }

    pub(super) fn read_timeout(&self, now: Instant, idle: Duration) -> Duration {
        match self.probe.as_deref() {
            Some(probe) if !probe.is_accepted() => probe.remaining(now).min(idle),
            _ => idle,
        }
    }

    fn map_inband_config(&self, frame: &mut MediaFrame) -> Result<(), Mp4AdapterError> {
        if self.timestamp_shift_ns == 0 {
            return Ok(());
        }
        let overflow =
            || Mp4AdapterError::InvalidFragment("shifted sample timestamp out of range".into());
        let shift = |t: u64| -> Result<u64, Mp4AdapterError> {
            let shifted = i128::from(t)
                .checked_add(self.timestamp_shift_ns)
                .ok_or_else(overflow)?;
            if shifted > i128::from(u64::MAX) {
                return Err(overflow());
            }
            Ok(u64::try_from(shifted.max(0)).expect("clamped within u64"))
        };
        match frame {
            MediaFrame::VideoConfig { timestamp_nano, .. }
            | MediaFrame::AudioConfig { timestamp_nano, .. } => {
                *timestamp_nano = shift(*timestamp_nano)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn map_sample(&mut self, frame: &mut MediaFrame) -> Result<bool, Mp4AdapterError> {
        let is_video = matches!(frame, MediaFrame::Video { .. });
        let Some(last) = self.after.position(frame) else {
            return Ok(true);
        };
        let overflow =
            || Mp4AdapterError::InvalidFragment("shifted sample timestamp out of range".into());
        let shift = |t| {
            let shifted = i128::from(t)
                .checked_add(self.timestamp_shift_ns)
                .ok_or_else(overflow)?;
            if shifted > i128::from(u64::MAX) {
                return Err(overflow());
            }
            Ok(shifted)
        };
        let mut dts = shift(frame.get_decode_timestamp_ns())?;
        let pts = shift(frame.get_presentation_timestamp_ns())?;
        let mut adjusted_dts = false;
        if let Some(last_dts) = *last {
            let allowance = if is_video {
                self.video_preroll_allowance_ns
            } else {
                0
            };
            if allowance > 0 {
                if dts.saturating_add(allowance) <= i128::from(last_dts) {
                    return Ok(false);
                }
                let floor = self.video_dts_floor.unwrap_or(last_dts);
                if dts <= i128::from(floor) {
                    dts = i128::from(floor.saturating_add(1));
                    adjusted_dts = true;
                }
                self.video_dts_floor = Some(u64::try_from(dts.max(0)).map_err(|_| overflow())?);
            } else if dts <= i128::from(last_dts) {
                return Ok(false);
            }
        } else if dts < -SUB_SAMPLE_TOLERANCE_NS && pts < -SUB_SAMPLE_TOLERANCE_NS {
            // Genuine pre-Period lead-in packet straddling the Period origin.
            return Ok(false);
        }
        if self.timestamp_shift_ns != 0 || adjusted_dts {
            let dts = u64::try_from(dts.max(0)).map_err(|_| overflow())?;
            let pts = u64::try_from(pts.max(0)).map_err(|_| overflow())?;
            frame.set_decode_timestamp_ns(dts);
            frame.set_presentation_timestamp_ns(pts);
        }
        Ok(true)
    }

    fn record(&mut self, frame: &MediaFrame) {
        if let Some(progress) = &mut self.progress
            && let Some(last) = progress.position(frame)
        {
            *last = (*last).max(Some(frame.get_decode_timestamp_ns()));
        }
    }
}

/// A speculative video switch must not replace the active decoder's config
/// until the first unseen sample proves the new representation is decodable.
pub struct AccessPointProbe {
    limits: QueueLimits,
    started_at: Option<Instant>,
    state: ProbeState,
}

enum ProbeState {
    Waiting {
        prefix: Vec<SequencedMediaFrame>,
        bytes: usize,
    },
    Accepted,
    Rejected,
}

impl Default for AccessPointProbe {
    fn default() -> Self {
        Self {
            limits: DeliveryPolicy::live().limits(),
            started_at: None,
            state: ProbeState::Waiting {
                prefix: Vec::new(),
                bytes: 0,
            },
        }
    }
}

impl AccessPointProbe {
    // An init response, subsequent media request and all partial reads share
    // one budget. A trickle of bytes cannot keep the old layer stalled.
    fn start(&mut self, now: Instant, limits: QueueLimits) {
        if self.started_at.is_none() {
            self.started_at = Some(now);
            self.limits = limits;
        }
    }

    fn remaining(&self, now: Instant) -> Duration {
        self.limits
            .max_age()
            .saturating_sub(now.saturating_duration_since(self.started_at.unwrap_or(now)))
    }

    pub fn is_accepted(&self) -> bool {
        matches!(self.state, ProbeState::Accepted)
    }

    pub fn is_rejected(&self) -> bool {
        matches!(self.state, ProbeState::Rejected)
    }

    fn gate(
        &mut self,
        out: &mut Vec<SequencedMediaFrame>,
        initial: usize,
        now: Instant,
        audio_only: bool,
    ) {
        self.start(now, self.limits);
        let expired = self.remaining(now).is_zero();
        let ProbeState::Waiting { prefix, bytes } = &mut self.state else {
            if self.is_rejected() {
                out.truncate(initial);
            }
            return;
        };
        let batch = &out[initial..];
        let access = batch.iter().position(|item| {
            if audio_only {
                matches!(item.frame, MediaFrame::Audio { .. })
            } else {
                matches!(item.frame, MediaFrame::Video { .. })
            }
        });
        // Charge exactly the pre-roll, independent of how HTTP grouped the boxes.
        let pre_roll = &batch[..access.unwrap_or(batch.len())];
        *bytes = pre_roll.iter().fold(*bytes, |sum, item| {
            sum.saturating_add(item.frame.retained_bytes())
        });
        let bad_access =
            !audio_only && access.is_some_and(|i| !batch[i].frame.is_video_key_frame());
        if expired
            || *bytes > self.limits.max_bytes()
            || prefix.len().saturating_add(pre_roll.len()) > self.limits.max_frames()
            || bad_access
        {
            self.state = ProbeState::Rejected;
            out.truncate(initial);
        } else if access.is_some() {
            out.splice(initial..initial, prefix.drain(..));
            self.state = ProbeState::Accepted;
        } else {
            prefix.extend(out.drain(initial..));
        }
    }
}

/// Borrow the selected track for exactly one response. Track selection and
/// recovery policy stay with its protocol engine.
pub struct TrackInput<'a> {
    pub primary: bool,
    pub require_complete: bool,
    pub continuation: SegmentContinuation<'a>,
    pub demux: &'a mut HttpFmp4DemuxEngine,
    pub sequencer: &'a mut TapSequencer,
    pub awaiting_video_keyframe: &'a mut bool,
    pub chunk_counter: Option<&'a mut u64>,
}

impl TrackInput<'_> {
    pub fn push<T: WireTap>(
        &mut self,
        bytes: &[u8],
        now: Instant,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HttpFmp4ClientResult<()> {
        let initial = out.len();
        let init_before = self.demux.init_boxes_received();
        let decoded = self.demux.push_bytes_with_sequencer(
            bytes,
            now,
            self.sequencer,
            self.continuation.discontinuity_sequence,
            tap,
            out,
        );
        if self.demux.init_boxes_received() > init_before
            && self
                .demux
                .file_info()
                .is_some_and(|info| info.video_codec.is_none())
        {
            *self.awaiting_video_keyframe = false;
        }

        let audio_only = self
            .demux
            .file_info()
            .is_some_and(|info| info.video_codec.is_none());
        let in_mdat = self.demux.last_batch_in_mdat();
        let mut valid = Ok(());
        let mut index = 0;
        let active = self.continuation.active();
        out.retain_mut(|item| {
            index += 1;
            if index <= initial {
                return true;
            }
            if valid.is_err() {
                return false;
            }
            let rel_idx = index - initial - 1;
            if in_mdat.get(rel_idx).copied().unwrap_or(false)
                && matches!(
                    item.frame,
                    MediaFrame::VideoConfig { .. } | MediaFrame::AudioConfig { .. }
                )
            {
                if let Err(err) = self.continuation.map_inband_config(&mut item.frame) {
                    valid = Err(err);
                    return false;
                }
                return true;
            }
            match self.continuation.map_sample(&mut item.frame) {
                Ok(false) => return false,
                Ok(true) => {}
                Err(err) => {
                    valid = Err(err);
                    return false;
                }
            }
            if active
                && *self.awaiting_video_keyframe
                && matches!(item.frame, MediaFrame::Video { .. })
            {
                if !item.frame.is_video_key_frame() {
                    if self.require_complete {
                        valid = Err(Mp4AdapterError::InvalidFragment(
                            "dependent video at a required random access boundary".into(),
                        ));
                    }
                    return false;
                }
                *self.awaiting_video_keyframe = false;
            }
            true
        });
        if let Err(err) = valid {
            out.truncate(initial);
            return Err(err.into());
        }
        if let Some(probe) = &mut self.continuation.probe {
            probe.gate(out, initial, now, audio_only);
            if probe.is_accepted() {
                *self.awaiting_video_keyframe = false;
            }
        }
        for item in &out[initial..] {
            self.continuation.record(&item.frame);
        }
        decoded
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segmented::tests::build_240_frame_4s_60fps_batch;

    #[test]
    fn signed_composition_offsets_survive_the_shift_and_failures_do_not_retime_half_a_sample() {
        let mut frame = build_240_frame_4s_60fps_batch().remove(1).frame;
        frame.set_decode_timestamp_ns(100);
        frame.set_presentation_timestamp_ns(80);
        let mut progress = MediaProgress::default();
        // Sub-sample negative rounding and negative trun v1 CTS clamp cleanly to 0.
        let mut input = SegmentContinuation::resume_at(&mut progress, -90);
        assert!(input.map_sample(&mut frame).unwrap());
        assert_eq!(frame.get_decode_timestamp_ns(), 10);
        assert_eq!(frame.get_presentation_timestamp_ns(), 0);
        // Genuine pre-Period lead-in packet straddling PeriodStart is dropped when last.is_none().
        let mut lead_in = build_240_frame_4s_60fps_batch().remove(1).frame;
        lead_in.set_decode_timestamp_ns(1_000_000);
        lead_in.set_presentation_timestamp_ns(1_000_000);
        let mut input = SegmentContinuation::resume_at(&mut progress, -21_333_333);
        assert!(!input.map_sample(&mut lead_in).unwrap());
        // Sub-sample rounding (-6_803 ns) clamps cleanly to 0 instead of failing.
        let mut sub_sample = build_240_frame_4s_60fps_batch().remove(1).frame;
        sub_sample.set_decode_timestamp_ns(10_000);
        sub_sample.set_presentation_timestamp_ns(10_000);
        let mut input = SegmentContinuation::resume_at(&mut progress, -16_803);
        assert!(input.map_sample(&mut sub_sample).unwrap());
        assert_eq!(sub_sample.get_decode_timestamp_ns(), 0);
        assert_eq!(sub_sample.get_presentation_timestamp_ns(), 0);
        // Normal shift preserves signed CTS and deduplication.
        let mut frame = build_240_frame_4s_60fps_batch().remove(1).frame;
        frame.set_decode_timestamp_ns(100);
        frame.set_presentation_timestamp_ns(80);
        let mut input = SegmentContinuation::resume_at(&mut progress, -70);
        assert!(input.map_sample(&mut frame).unwrap());
        assert_eq!(frame.get_decode_timestamp_ns(), 30);
        assert_eq!(frame.get_presentation_timestamp_ns(), 10);
        input.record(&frame);
        let mut input = SegmentContinuation::resume_at(&mut progress, -70);
        assert!(!input.map_sample(&mut frame).unwrap());
        // Overflow (i128 / u64::MAX) fails without mutating the sample.
        let mut input = SegmentContinuation::resume_at(&mut progress, i128::MAX);
        assert!(input.map_sample(&mut frame).is_err());
        assert_eq!(frame.get_decode_timestamp_ns(), 30);
        assert_eq!(frame.get_presentation_timestamp_ns(), 10);
        let mut input = SegmentContinuation::resume_at(&mut progress, i128::from(u64::MAX));
        assert!(input.map_sample(&mut frame).is_err());
        assert_eq!(frame.get_decode_timestamp_ns(), 30);
        assert_eq!(frame.get_presentation_timestamp_ns(), 10);
    }

    #[test]
    fn higher_preroll_video_continuation_keeps_idr_monotonic_with_aligned_pts() {
        let mut progress = MediaProgress::default();
        let mut prev = build_240_frame_4s_60fps_batch().remove(1).frame;
        prev.set_decode_timestamp_ns(1_950_000_000);
        prev.set_presentation_timestamp_ns(1_950_000_000);
        let mut first = SegmentContinuation::resume(&mut progress);
        assert!(first.map_sample(&mut prev).unwrap());
        first.record(&prev);

        let mut idr = build_240_frame_4s_60fps_batch().remove(1).frame;
        idr.set_decode_timestamp_ns(1_900_000_000);
        idr.set_presentation_timestamp_ns(2_000_000_000);
        let mut switch = SegmentContinuation::resume_at(&mut progress, 0)
            .with_video_preroll_allowance(100_000_000);
        assert!(switch.map_sample(&mut idr).unwrap());
        assert!(idr.get_decode_timestamp_ns() > 1_950_000_000);
        assert_eq!(idr.get_presentation_timestamp_ns(), 2_000_000_000);
    }

    #[test]
    fn audio_only_probe_accepts_first_audio_and_inband_config_shifts() {
        use codec_common::{
            FrameType,
            audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
        };
        let now = Instant::now();
        let audio_frame = SequencedMediaFrame {
            frame_seq: 1,
            received_at: now,
            frame: MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    1_000_000,
                ),
                payload: tokio_util::bytes::Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
            },
        };
        let mut probe = AccessPointProbe::default();
        let mut out = vec![audio_frame];
        probe.gate(&mut out, 0, now, true);
        assert!(probe.is_accepted());
        assert_eq!(out.len(), 1);

        let mut cfg = build_240_frame_4s_60fps_batch().remove(0).frame;
        cfg.set_decode_timestamp_ns(500_000_000);
        let mut progress = MediaProgress::default();
        let cont = SegmentContinuation::resume_at(&mut progress, 250_000_000);
        cont.map_inband_config(&mut cfg).unwrap();
        assert_eq!(cfg.get_decode_timestamp_ns(), 750_000_000);
    }

    #[test]
    fn candidate_preroll_is_bounded_and_independent_of_batching() {
        let frames = build_240_frame_4s_60fps_batch();
        let now = frames[0].received_at;
        let size = frames[0].frame.retained_bytes();
        let age = Duration::from_millis(100);
        for split in [true, false] {
            // Include exactly one config before the access point, then
            // exceed each of the three budgets separately.
            for (count, bytes, elapsed, sample, accepted) in [
                (1, size, Duration::ZERO, 1, true),
                (2, 2 * size, Duration::ZERO, 1, false),
                (1, size - 1, Duration::ZERO, 1, false),
                (1, size, age, 1, false),
                (1, size, Duration::ZERO, 2, false),
            ] {
                let mut probe = AccessPointProbe::default();
                probe.start(now, QueueLimits::new(1, bytes, age).unwrap());
                let mut out = vec![frames[0].clone(); count];
                if split {
                    probe.gate(&mut out, 0, now, false);
                    assert!(out.is_empty());
                    probe.start(now + elapsed, DeliveryPolicy::ordered().limits());
                }
                out.push(frames[sample].clone());
                probe.gate(&mut out, 0, now + elapsed, false);
                assert_eq!(probe.is_accepted(), accepted);
                assert_eq!(probe.is_rejected(), !accepted);
                if accepted {
                    assert_eq!(out.len(), 2);
                    assert!(out[0].frame.is_sequence_header());
                    assert!(out[1].frame.is_video_key_frame());
                } else {
                    assert!(out.is_empty());
                }
            }
        }
    }
}
