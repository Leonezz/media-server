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

use crate::{
    engine::{HttpFmp4DemuxEngine, MpegTsBoundary},
    errors::HttpFmp4ClientResult,
};

const SUB_SAMPLE_TOLERANCE_NS: i128 = 1_000_000;
const MAX_NEGATIVE_DECODE_PREROLL_NS: i128 = 2_000_000_000;

fn timestamp_out_of_range() -> Mp4AdapterError {
    Mp4AdapterError::InvalidFragment("shifted sample timestamp out of range".into())
}

fn shift_timestamp_ns(raw: u64, shift_ns: i128) -> Result<i128, Mp4AdapterError> {
    if shift_ns < -i128::from(u64::MAX) {
        return Err(timestamp_out_of_range());
    }
    let shifted = i128::from(raw)
        .checked_add(shift_ns)
        .ok_or_else(timestamp_out_of_range)?;
    if shifted > i128::from(u64::MAX) {
        return Err(timestamp_out_of_range());
    }
    Ok(shifted)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DtsTransition {
    origin_dts: i128,
    start_dts: u64,
    catchup_dts: u64,
}

impl DtsTransition {
    fn new(origin_dts: i128, floor_dts: u64, sample_pts: u64) -> Self {
        let deficit =
            u64::try_from((i128::from(floor_dts) - origin_dts).max(0)).unwrap_or(u64::MAX);
        // Step Sample 0 above `floor_dts` by at most 1ms (and <= 1/8 of the PTS
        // headroom) so leading RADL pictures (`PTS < PTS(IRAP)`) keep `DTS <= PTS`.
        let pts_headroom = sample_pts.saturating_sub(floor_dts);
        let step = (pts_headroom / 8).clamp(1, 1_000_000);
        let start_dts = if pts_headroom > 0 {
            floor_dts.saturating_add(step).min(sample_pts)
        } else {
            floor_dts.saturating_add(1)
        };
        let catchup_dts = floor_dts
            .saturating_add(deficit)
            .max(start_dts.saturating_add(1));
        Self {
            origin_dts,
            start_dts,
            catchup_dts,
        }
    }

    fn map(
        self,
        raw_dts: i128,
        prev_emitted_dts: u64,
        raw_pts: i128,
        emitted_pts: u64,
    ) -> (u64, Option<Self>) {
        if let Ok(raw_u64) = u64::try_from(raw_dts)
            && raw_u64 >= self.catchup_dts
            && raw_u64 > prev_emitted_dts
        {
            return (raw_u64, None);
        }
        let floor = if raw_dts == self.origin_dts && prev_emitted_dts < self.start_dts {
            self.start_dts
        } else {
            prev_emitted_dts.saturating_add(1)
        };
        let span_in = (i128::from(self.catchup_dts) - self.origin_dts).max(0) as u128;
        let span_out = u128::from(self.catchup_dts.saturating_sub(self.start_dts));
        let mut mapped = if span_in == 0 || span_out == 0 {
            floor
        } else {
            let progressed = ((raw_dts - self.origin_dts).max(0) as u128).min(span_in);
            let advance = (progressed * span_out) / span_in;
            self.start_dts
                .saturating_add(u64::try_from(advance).unwrap_or(u64::MAX))
                .max(floor)
        };
        if raw_dts <= raw_pts && emitted_pts >= floor {
            mapped = mapped.min(emitted_pts);
        }
        (mapped, Some(self))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VideoProgress {
    source_dts: i128,
    emitted_dts: u64,
    max_pts: u64,
    min_pts_ns: i128,
    switching: bool,
    transition: Option<DtsTransition>,
}

/// A complete fragment may repackage the samples of several previously
/// streamed chunks. Compare decode times per track within a representation,
/// and presentation boundaries across video representation switches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaProgress {
    audio: Option<i128>,
    audio_emitted: Option<u64>,
    video: Option<VideoProgress>,
}

impl MediaProgress {
    /// A new audio rendition must not inherit a video decoder's position.
    pub fn audio_only(self) -> Self {
        Self {
            audio: self.audio,
            audio_emitted: self.audio_emitted,
            video: None,
        }
    }

    /// Merge samples already delivered by an external audio rendition.
    pub fn include_audio(&mut self, other: Self) {
        self.audio = self.audio.max(other.audio);
        self.audio_emitted = self.audio_emitted.max(other.audio_emitted);
    }

    pub fn max_timestamp(&self) -> Option<u64> {
        let video = self.video.map(|v| v.emitted_dts.max(v.max_pts));
        video.max(self.audio_emitted)
    }

    /// Mark the video cursor as awaiting the random access point of a newly
    /// selected video representation (which may have a larger decode preroll).
    pub fn begin_video_switch(&mut self) {
        if let Some(video) = &mut self.video {
            video.switching = true;
        }
    }
}

/// State that follows a TS demuxer across response boundaries. A buffered
/// VVC picture keeps its own overlap gates. AVC and HEVC configurations
/// stay staged until a picture names their exact publication packet.
#[derive(Default)]
pub struct MpegTsVideoTail {
    after: Option<VideoProgress>,
    switch_entry: Option<i128>,
    // A configuration may be complete long before its first timed picture.
    // Keep only the latest, with the original frame sequence for lineage.
    configuration: Option<(u64, SequencedMediaFrame)>,
    /// A decoder may still hold a previous rendition's configuration. Its
    /// first accepted replacement picture must install a local one.
    needs_configuration: bool,
}

impl MpegTsVideoTail {
    pub fn new_rendition() -> Self {
        Self {
            needs_configuration: true,
            ..Self::default()
        }
    }
}

/// Only compare against positions committed *before* this response. A response
/// may itself contain distinct samples with identical decode times.
#[derive(Default)]
pub struct SegmentContinuation<'a> {
    after: MediaProgress,
    pending: MediaProgress,
    progress: Option<&'a mut MediaProgress>,
    ts_tail: Option<&'a mut MpegTsVideoTail>,
    timestamp_shift_ns: i128,
    switch_entered: bool,
    switch_entry_source_dts: i128,
    pending_inband_video_cfg: Option<SequencedMediaFrame>,
    pending_inband_audio_cfg: Option<SequencedMediaFrame>,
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
        let snapshot = *progress;
        Self {
            after: snapshot,
            pending: snapshot,
            progress: Some(progress),
            ts_tail: None,
            timestamp_shift_ns,
            switch_entered: false,
            switch_entry_source_dts: 0,
            pending_inband_video_cfg: None,
            pending_inband_audio_cfg: None,
            discontinuity_sequence: None,
            probe: None,
        }
    }

    /// Identify this response's source clock without retiming its samples.
    pub fn with_discontinuity_sequence(mut self, sequence: u64) -> Self {
        self.discontinuity_sequence = Some(sequence);
        self
    }

    pub fn with_mpegts_tail(mut self, tail: &'a mut MpegTsVideoTail) -> Self {
        self.ts_tail = Some(tail);
        self
    }

    pub(super) fn remember_video_tail(&mut self) {
        if let Some(tail) = &mut self.ts_tail {
            tail.after = self.after.video;
            tail.switch_entry = self.switch_entered.then_some(self.switch_entry_source_dts);
        }
    }

    pub(super) fn resume_video_tail(&mut self) {
        if let Some(tail) = &self.ts_tail {
            self.after.video = tail.after;
            self.switch_entered = tail.switch_entry.is_some();
            self.switch_entry_source_dts = tail.switch_entry.unwrap_or_default();
        }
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

    fn stage_inband_config(
        &mut self,
        item: SequencedMediaFrame,
        video_config_packet: Option<u64>,
    ) -> Result<(), Mp4AdapterError> {
        match item.frame {
            MediaFrame::VideoConfig { timestamp_nano, .. } => {
                let _ = shift_timestamp_ns(timestamp_nano, self.timestamp_shift_ns)?;
                if let Some(tail) = &mut self.ts_tail {
                    if let Some(packet) = video_config_packet {
                        self.pending_inband_video_cfg = None;
                        tail.configuration = Some((packet, item));
                        return Ok(());
                    }
                    tail.configuration = None;
                }
                self.pending_inband_video_cfg = Some(item);
            }
            MediaFrame::AudioConfig { timestamp_nano, .. } => {
                let _ = shift_timestamp_ns(timestamp_nano, self.timestamp_shift_ns)?;
                self.pending_inband_audio_cfg = Some(item);
            }
            _ => {}
        }
        Ok(())
    }

    fn take_video_config(
        &mut self,
        video_config_packet: Option<u64>,
    ) -> HttpFmp4ClientResult<Option<SequencedMediaFrame>> {
        let Some(tail) = &mut self.ts_tail else {
            return Ok(self.pending_inband_video_cfg.take());
        };
        let config = if let Some((packet, config)) = tail.configuration.take() {
            // A PMT can reassign even the same PID to a new parameter table.
            (Some(packet) == video_config_packet).then_some(config)
        } else {
            self.pending_inband_video_cfg.take()
        };
        if tail.needs_configuration && config.is_none() {
            return Err(mpegts_adapter::MpegTsAdapterError::MissingCodecConfig(
                "video parameter sets for the selected rendition",
            )
            .into());
        }
        tail.needs_configuration = false;
        Ok(config)
    }

    #[cfg(test)]
    fn map_sample(&mut self, frame: &mut MediaFrame) -> Result<bool, Mp4AdapterError> {
        self.map_sample_with_gate(frame, true, false, false)
    }

    fn map_sample_with_gate(
        &mut self,
        frame: &mut MediaFrame,
        active: bool,
        awaiting_video_keyframe: bool,
        require_complete: bool,
    ) -> Result<bool, Mp4AdapterError> {
        match frame {
            MediaFrame::Audio { .. } => self.map_audio_sample(frame),
            MediaFrame::Video { .. } => {
                self.map_video_sample(frame, active, awaiting_video_keyframe, require_complete)
            }
            _ => Ok(true),
        }
    }

    fn map_audio_sample(&mut self, frame: &mut MediaFrame) -> Result<bool, Mp4AdapterError> {
        let dts = shift_timestamp_ns(frame.get_decode_timestamp_ns(), self.timestamp_shift_ns)?;
        let pts = shift_timestamp_ns(
            frame.get_presentation_timestamp_ns(),
            self.timestamp_shift_ns,
        )?;
        if let Some(last_dts) = self.after.audio {
            if dts <= last_dts {
                return Ok(false);
            }
            if pts < -SUB_SAMPLE_TOLERANCE_NS || dts < -MAX_NEGATIVE_DECODE_PREROLL_NS {
                return Err(timestamp_out_of_range());
            }
        } else {
            if pts < -SUB_SAMPLE_TOLERANCE_NS {
                return Ok(false);
            }
            if dts < -MAX_NEGATIVE_DECODE_PREROLL_NS {
                return Err(timestamp_out_of_range());
            }
        }
        let emitted_dts = u64::try_from(dts.max(0)).map_err(|_| timestamp_out_of_range())?;
        let emitted_pts = u64::try_from(pts.max(0)).map_err(|_| timestamp_out_of_range())?;
        if self.timestamp_shift_ns != 0 || dts < 0 || pts < 0 {
            frame.set_decode_timestamp_ns(emitted_dts);
            frame.set_presentation_timestamp_ns(emitted_pts);
        }
        self.pending.audio = Some(self.pending.audio.map_or(dts, |prev| prev.max(dts)));
        self.pending.audio_emitted = Some(
            self.pending
                .audio_emitted
                .map_or(emitted_dts, |prev| prev.max(emitted_dts)),
        );
        Ok(true)
    }

    fn map_video_sample(
        &mut self,
        frame: &mut MediaFrame,
        active: bool,
        awaiting_video_keyframe: bool,
        require_complete: bool,
    ) -> Result<bool, Mp4AdapterError> {
        let dts = shift_timestamp_ns(frame.get_decode_timestamp_ns(), self.timestamp_shift_ns)?;
        let pts = shift_timestamp_ns(
            frame.get_presentation_timestamp_ns(),
            self.timestamp_shift_ns,
        )?;
        let is_keyframe = frame.is_video_key_frame();
        let MediaFrame::Video { frame_info, .. } = frame else {
            unreachable!("video sample selected by map_sample_with_gate")
        };
        let mut emit_times = |emitted_pts, emitted_dts| {
            // Clipping both clocks to zero may look like a translation.
            if pts < 0 || dts < 0 {
                frame_info.timestamp = frame_info.timestamp.with_decode_duration_ns(None);
            }
            frame_info
                .timestamp
                .set_timestamps(emitted_pts, emitted_dts);
        };

        let Some(after_v) = self.after.video else {
            let initial_min_pts = -SUB_SAMPLE_TOLERANCE_NS - 1;
            if pts <= initial_min_pts {
                return Ok(false);
            }
            if dts < -MAX_NEGATIVE_DECODE_PREROLL_NS {
                return Err(timestamp_out_of_range());
            }
            if active && awaiting_video_keyframe && !is_keyframe {
                if require_complete {
                    return Err(Mp4AdapterError::InvalidFragment(
                        "dependent video at a required random access boundary".into(),
                    ));
                }
                return Ok(false);
            }
            let emitted_dts = u64::try_from(dts.max(0)).map_err(|_| timestamp_out_of_range())?;
            let emitted_pts = u64::try_from(pts.max(0)).map_err(|_| timestamp_out_of_range())?;
            emit_times(emitted_pts, emitted_dts);
            self.pending.video = Some(match self.pending.video {
                Some(prev) => VideoProgress {
                    source_dts: prev.source_dts.max(dts),
                    emitted_dts: prev.emitted_dts.max(emitted_dts),
                    max_pts: prev.max_pts.max(emitted_pts),
                    min_pts_ns: prev.min_pts_ns,
                    switching: false,
                    transition: None,
                },
                None => VideoProgress {
                    source_dts: dts,
                    emitted_dts,
                    max_pts: emitted_pts,
                    min_pts_ns: initial_min_pts,
                    switching: false,
                    transition: None,
                },
            });
            return Ok(true);
        };

        if after_v.switching && !self.switch_entered {
            if pts <= i128::from(after_v.max_pts) {
                return Ok(false);
            }
            if dts < -MAX_NEGATIVE_DECODE_PREROLL_NS {
                return Err(timestamp_out_of_range());
            }
            let emitted_pts = u64::try_from(pts.max(0)).map_err(|_| timestamp_out_of_range())?;
            if !is_keyframe {
                if active && awaiting_video_keyframe {
                    if require_complete {
                        return Err(Mp4AdapterError::InvalidFragment(
                            "dependent video at a required random access boundary".into(),
                        ));
                    }
                    return Ok(false);
                }
                // Keep the dependent candidate visible to `AccessPointProbe::gate`
                // so the probe rejects immediately without committing switch state.
                let unentered_dts =
                    u64::try_from(dts.max(0)).map_err(|_| timestamp_out_of_range())?;
                emit_times(emitted_pts, unentered_dts);
                return Ok(true);
            }

            let switch_min_pts = i128::from(after_v.max_pts);
            let (emitted_dts, transition) = match u64::try_from(dts) {
                Ok(raw_u64) if raw_u64 > after_v.emitted_dts => (raw_u64, None),
                _ => DtsTransition::new(dts, after_v.emitted_dts, emitted_pts).map(
                    dts,
                    after_v.emitted_dts,
                    pts,
                    emitted_pts,
                ),
            };
            emit_times(emitted_pts, emitted_dts);
            self.switch_entered = true;
            self.switch_entry_source_dts = dts;
            self.pending.video = Some(VideoProgress {
                source_dts: dts,
                emitted_dts,
                max_pts: after_v.max_pts.max(emitted_pts),
                min_pts_ns: switch_min_pts,
                switching: false,
                transition,
            });
            return Ok(true);
        }

        let cur = self.pending.video.unwrap_or(after_v);
        if self.switch_entered {
            if dts < self.switch_entry_source_dts {
                return Ok(false);
            }
        } else if dts <= after_v.source_dts {
            return Ok(false);
        }
        // Drop post-IRAP Open-GOP RASL leading pictures that precede the
        // presentation floor established at PeriodStart or at a layer switch.
        if pts <= cur.min_pts_ns {
            return Ok(false);
        }
        if dts < -MAX_NEGATIVE_DECODE_PREROLL_NS {
            return Err(timestamp_out_of_range());
        }
        if active && awaiting_video_keyframe && !is_keyframe {
            if require_complete {
                return Err(Mp4AdapterError::InvalidFragment(
                    "dependent video at a required random access boundary".into(),
                ));
            }
            return Ok(false);
        }

        let emitted_pts = u64::try_from(pts.max(0)).map_err(|_| timestamp_out_of_range())?;
        let (emitted_dts, transition) = if let Some(trans) = cur.transition {
            trans.map(dts, cur.emitted_dts, pts, emitted_pts)
        } else {
            let clamped = u64::try_from(dts.max(0)).map_err(|_| timestamp_out_of_range())?;
            (clamped, None)
        };
        emit_times(emitted_pts, emitted_dts);
        self.pending.video = Some(VideoProgress {
            source_dts: cur.source_dts.max(dts),
            emitted_dts: cur.emitted_dts.max(emitted_dts),
            max_pts: cur.max_pts.max(emitted_pts),
            min_pts_ns: cur.min_pts_ns,
            switching: false,
            transition,
        });
        Ok(true)
    }

    fn commit(&mut self) {
        if let Some(progress) = &mut self.progress {
            **progress = self.pending;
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
pub struct TrackResponse<'a> {
    pub primary: bool,
    pub require_complete: bool,
    pub continuation: SegmentContinuation<'a>,
    pub demux: &'a mut HttpFmp4DemuxEngine,
    pub awaiting_video_keyframe: &'a mut bool,
}

/// Both tracks share one transport/frame sequence and one session chunk count.
pub struct TrackInput<'a> {
    pub track: TrackResponse<'a>,
    pub sequencer: &'a mut TapSequencer,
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
        self.track.push(bytes, now, self.sequencer, tap, out)
    }
}

impl TrackResponse<'_> {
    pub(super) fn push<T: WireTap>(
        &mut self,
        bytes: &[u8],
        now: Instant,
        sequencer: &mut TapSequencer,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HttpFmp4ClientResult<()> {
        let initial = out.len();
        let init_before = self.demux.init_boxes_received();
        self.demux.set_mpegts_strict_cc(self.require_complete);
        let decoded = self.demux.push_bytes_with_sequencer(
            bytes,
            now,
            sequencer,
            self.continuation.discontinuity_sequence,
            tap,
            out,
        );
        self.process_decoded_batch(initial, init_before, decoded, now, out)
    }

    /// Differentiate a segment's trailing PES from a completed timeline or stream.
    pub(super) fn finish_mpegts<T: WireTap>(
        &mut self,
        boundary: MpegTsBoundary,
        now: Instant,
        sequencer: &mut TapSequencer,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HttpFmp4ClientResult<()> {
        if !self.demux.has_ts_segment() {
            return Ok(());
        }
        let initial = out.len();
        let init_before = self.demux.init_boxes_received();
        let decoded = self.demux.finish_mpegts_with_sequencer(
            boundary,
            self.continuation.discontinuity_sequence,
            now,
            sequencer,
            tap,
            out,
        );
        self.process_decoded_batch(initial, init_before, decoded, now, out)
    }

    fn process_decoded_batch(
        &mut self,
        initial: usize,
        init_before: u64,
        decoded: HttpFmp4ClientResult<()>,
        now: Instant,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HttpFmp4ClientResult<()> {
        let audio_only = self.demux.has_video_track() == Some(false);
        if self.demux.init_boxes_received() > init_before && audio_only {
            *self.awaiting_video_keyframe = false;
        }
        let trailing_discontinuity = self.demux.take_discontinuity() && !audio_only;

        let in_mdat = self.demux.last_batch_in_mdat();
        let ts_frames = self.demux.last_batch_ts_frames();
        let active = self.continuation.active();
        let saved_pending = (
            self.continuation.pending,
            self.continuation.switch_entered,
            self.continuation.switch_entry_source_dts,
            self.continuation.pending_inband_video_cfg.clone(),
            self.continuation.pending_inband_audio_cfg.clone(),
            *self.awaiting_video_keyframe,
        );
        let raw_batch = out.split_off(initial);

        for (rel_idx, mut item) in raw_batch.into_iter().enumerate() {
            let ts = ts_frames.get(rel_idx).copied().unwrap_or_default();
            if ts.after_discontinuity && !audio_only {
                *self.awaiting_video_keyframe = true;
            }
            let from_mdat = in_mdat.get(rel_idx).copied().unwrap_or(false);
            if from_mdat
                && matches!(
                    item.frame,
                    MediaFrame::VideoConfig { .. } | MediaFrame::AudioConfig { .. }
                )
            {
                if let Err(err) = self
                    .continuation
                    .stage_inband_config(item, ts.video_config_packet)
                {
                    (
                        self.continuation.pending,
                        self.continuation.switch_entered,
                        self.continuation.switch_entry_source_dts,
                        self.continuation.pending_inband_video_cfg,
                        self.continuation.pending_inband_audio_cfg,
                        *self.awaiting_video_keyframe,
                    ) = saved_pending;
                    out.truncate(initial);
                    return Err(err.into());
                }
                continue;
            }
            if !from_mdat {
                match item.frame {
                    MediaFrame::VideoConfig { .. } => {
                        self.continuation.pending_inband_video_cfg = None;
                    }
                    MediaFrame::AudioConfig { .. } => {
                        self.continuation.pending_inband_audio_cfg = None;
                    }
                    _ => {}
                }
            }

            let accepted = match self.continuation.map_sample_with_gate(
                &mut item.frame,
                active,
                *self.awaiting_video_keyframe,
                self.require_complete,
            ) {
                Ok(accepted) => accepted,
                Err(err) => {
                    (
                        self.continuation.pending,
                        self.continuation.switch_entered,
                        self.continuation.switch_entry_source_dts,
                        self.continuation.pending_inband_video_cfg,
                        self.continuation.pending_inband_audio_cfg,
                        *self.awaiting_video_keyframe,
                    ) = saved_pending;
                    out.truncate(initial);
                    return Err(err.into());
                }
            };
            if !accepted {
                continue;
            }
            if active
                && *self.awaiting_video_keyframe
                && matches!(item.frame, MediaFrame::Video { .. })
            {
                *self.awaiting_video_keyframe = false;
            }
            match &item.frame {
                MediaFrame::Video { .. } => {
                    if let Some(mut cfg_item) = self
                        .continuation
                        .take_video_config(ts.video_config_packet)?
                    {
                        cfg_item
                            .frame
                            .set_decode_timestamp_ns(item.frame.get_decode_timestamp_ns());
                        out.push(cfg_item);
                    }
                }
                MediaFrame::Audio { .. } => {
                    if let Some(mut cfg_item) = self.continuation.pending_inband_audio_cfg.take() {
                        cfg_item
                            .frame
                            .set_decode_timestamp_ns(item.frame.get_decode_timestamp_ns());
                        out.push(cfg_item);
                    }
                }
                _ => {}
            }
            out.push(item);
        }

        if let Some(probe) = &mut self.continuation.probe {
            probe.gate(out, initial, now, audio_only);
            if probe.is_accepted() {
                *self.awaiting_video_keyframe = false;
            }
        }
        if trailing_discontinuity && !ts_frames.iter().any(|frame| frame.after_discontinuity) {
            *self.awaiting_video_keyframe = true;
        }
        if self.continuation.active() {
            self.continuation.commit();
        }
        decoded
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segmented::tests::build_240_frame_4s_60fps_batch;

    #[test]
    fn a_period_translation_keeps_the_video_duration_but_clipping_discards_it() {
        let duration = std::num::NonZeroU64::new(20_000_000);
        for (dts, shift, expected) in [
            (100, 90, duration),
            (100, -90, None),
            (80, -80, duration),
            (80, -90, None),
        ] {
            let mut frame = build_240_frame_4s_60fps_batch().remove(1).frame;
            let MediaFrame::Video { frame_info, .. } = &mut frame else {
                panic!()
            };
            frame_info.timestamp.set_timestamps(80, dts);
            frame_info.timestamp = frame_info.timestamp.with_decode_duration_ns(duration);
            let mut progress = MediaProgress::default();
            let mut input = SegmentContinuation::resume_at(&mut progress, shift);
            assert!(input.map_sample(&mut frame).unwrap());
            let MediaFrame::Video { frame_info, .. } = frame else {
                panic!()
            };
            assert_eq!(frame_info.timestamp.decode_duration_ns(), expected);
        }
    }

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
        // One-sided negative PTS precede PeriodStart and are dropped, while extreme
        // negative DTS beyond bounded decode preroll fail range validation.
        let mut neg_pts = build_240_frame_4s_60fps_batch().remove(1).frame;
        neg_pts.set_decode_timestamp_ns(10_000_000_000);
        neg_pts.set_presentation_timestamp_ns(0);
        let mut input = SegmentContinuation::resume_at(&mut progress, -10_000_000_000);
        assert!(!input.map_sample(&mut neg_pts).unwrap());
        let mut extreme_neg_dts = build_240_frame_4s_60fps_batch().remove(1).frame;
        extreme_neg_dts.set_decode_timestamp_ns(0);
        extreme_neg_dts.set_presentation_timestamp_ns(10_000_000_000);
        let mut input = SegmentContinuation::resume_at(&mut progress, -10_000_000_000);
        assert!(input.map_sample(&mut extreme_neg_dts).is_err());
        assert_eq!(extreme_neg_dts.get_decode_timestamp_ns(), 0);
        assert_eq!(
            extreme_neg_dts.get_presentation_timestamp_ns(),
            10_000_000_000
        );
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
        input.commit();
        let mut input = SegmentContinuation::resume_at(&mut progress, -70);
        assert!(!input.map_sample(&mut frame).unwrap());
        // Overflow (i128::MAX / i128::MIN / > u64::MAX) fails without mutating the sample.
        for bad_shift in [i128::MAX, i128::MIN, i128::from(u64::MAX)] {
            let mut input = SegmentContinuation::resume_at(&mut progress, bad_shift);
            assert!(input.map_sample(&mut frame).is_err());
            assert_eq!(frame.get_decode_timestamp_ns(), 30);
            assert_eq!(frame.get_presentation_timestamp_ns(), 10);
        }
    }

    #[test]
    fn higher_preroll_video_switch_drops_overlaps_and_persists_across_short_segments() {
        let batch = build_240_frame_4s_60fps_batch();
        let key_template = batch[1].frame.clone();
        let dep_template = batch[2].frame.clone();
        let mut progress = MediaProgress::default();

        let mut prev = key_template.clone();
        prev.set_decode_timestamp_ns(1_950_000_000);
        prev.set_presentation_timestamp_ns(1_950_000_000);
        let mut first = SegmentContinuation::resume(&mut progress);
        assert!(first.map_sample(&mut prev).unwrap());
        first.commit();

        progress.begin_video_switch();
        let mut switch_seg = SegmentContinuation::resume_at(&mut progress, 0);
        // Overlapping already-presented samples (even with smaller CTS than elst) are dropped.
        let mut stale_dep = dep_template.clone();
        stale_dep.set_decode_timestamp_ns(1_900_000_000);
        stale_dep.set_presentation_timestamp_ns(1_950_000_000);
        assert!(!switch_seg.map_sample(&mut stale_dep).unwrap());

        // Short 1-frame switch segment containing only the IDR (`raw_dts = 1900ms, pts = 2000ms`).
        let mut idr = key_template.clone();
        idr.set_decode_timestamp_ns(1_900_000_000);
        idr.set_presentation_timestamp_ns(2_000_000_000);
        assert!(switch_seg.map_sample(&mut idr).unwrap());
        let idr_dts = idr.get_decode_timestamp_ns();
        assert!(idr_dts > 1_950_000_000 && idr_dts < 2_000_000_000);
        assert_eq!(idr.get_presentation_timestamp_ns(), 2_000_000_000);
        switch_seg.commit();

        // Next segment begins at `raw_dts = 1950ms` (still `<= idr_dts`): MUST be kept and paced!
        let mut next_seg = SegmentContinuation::resume_at(&mut progress, 0);
        let mut p_frame = dep_template.clone();
        p_frame.set_decode_timestamp_ns(1_950_000_000);
        p_frame.set_presentation_timestamp_ns(2_150_000_000);
        assert!(next_seg.map_sample(&mut p_frame).unwrap());
        let p_dts = p_frame.get_decode_timestamp_ns();
        assert!(p_dts > idr_dts && p_dts < 2_000_000_000);
        assert_eq!(p_frame.get_presentation_timestamp_ns(), 2_150_000_000);

        let mut b_frame = dep_template;
        b_frame.set_decode_timestamp_ns(2_000_000_000);
        b_frame.set_presentation_timestamp_ns(2_050_000_000);
        assert!(next_seg.map_sample(&mut b_frame).unwrap());
        assert_eq!(b_frame.get_decode_timestamp_ns(), 2_000_000_000);
        assert_eq!(b_frame.get_presentation_timestamp_ns(), 2_050_000_000);
        next_seg.commit();
    }

    #[test]
    fn audio_only_probe_accepts_coded_audio_and_inband_config_validates_bounds() {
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
                    FrameType::CodedFrames,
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

        let mut cfg_item = build_240_frame_4s_60fps_batch().remove(0);
        cfg_item.frame.set_decode_timestamp_ns(500_000_000);
        let mut progress = MediaProgress::default();
        let mut cont = SegmentContinuation::resume_at(&mut progress, 250_000_000);
        cont.stage_inband_config(cfg_item.clone(), None).unwrap();
        assert!(cont.pending_inband_video_cfg.is_some());

        for bad_shift in [i128::MAX, i128::MIN, i128::from(u64::MAX)] {
            let mut cont = SegmentContinuation::resume_at(&mut progress, bad_shift);
            assert!(cont.stage_inband_config(cfg_item.clone(), None).is_err());
            assert!(cont.pending_inband_video_cfg.is_none());
        }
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

    fn attach_track_elst(init: &[u8], track_idx: usize, media_time: i64) -> Vec<u8> {
        use mp4_formats::{
            boxes::{EditBox, EditListBox, EditListEntry, MovieBox},
            fourcc::FourCC,
            header::{BoxHeader, FullBoxHeader, encode_box},
        };
        use wire_codec::{ByteReader, WireDecode};

        let mut reader = ByteReader::from_slice(init);
        let mut out = Vec::new();
        while reader.has_remaining() {
            let start = init.len() - reader.remaining();
            let hdr = BoxHeader::decode(&mut reader).unwrap();
            let body_len = hdr.payload_size.unwrap() as usize;
            let body = reader.read_bytes(body_len).unwrap();
            if hdr.box_type == FourCC::MOOV {
                let mut movie = MovieBox::decode_exact(body).unwrap();
                movie.tracks[track_idx].edts = Some(EditBox {
                    elst: Some(EditListBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![EditListEntry {
                            segment_duration: 0,
                            media_time,
                            media_rate_integer: 1,
                            media_rate_fraction: 0,
                        }],
                    }),
                });
                out.extend_from_slice(&encode_box(FourCC::MOOV, &movie).unwrap());
            } else {
                let end = init.len() - reader.remaining();
                out.extend_from_slice(&init[start..end]);
            }
        }
        out
    }

    #[test]
    fn track_input_shifts_mdat_inband_configs_leaves_moov_at_zero_and_truncates_on_error() {
        use client_utils::tap::{NoopTap, TapEvent};
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
        };
        use codec_h264::{
            avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
            nalu::NalUnit,
            pps::Pps,
            sps::{Sps, chroma_format_idc::ChromaFormatIdc},
        };
        use mp4_adapter::live::{Fmp4StreamDemuxConfig, Fmp4StreamMuxConfig, Fmp4StreamMuxEngine};
        use tokio_util::bytes::Bytes;
        use wire_codec::WireDecode;

        const SPS: &[u8] = &[
            0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
            0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
        ];
        const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
        const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];

        #[derive(Default)]
        struct EnabledTap(usize);
        impl WireTap for EnabledTap {
            const ENABLED: bool = true;
            fn on_event(&mut self, _now: Instant, _event: TapEvent) {
                self.0 += 1;
            }
        }

        let sps_nal = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
        let pps_nal = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
        let mut sps2_raw = SPS.to_vec();
        sps2_raw[3] += 1;
        let sps2_nal = NalUnit::decode_exact(Bytes::from(sps2_raw)).unwrap();
        assert_eq!(Sps::try_from(&sps2_nal).unwrap().level_idc, SPS[3] + 1);

        let avcc = AvcDecoderConfigurationRecord::try_from((
            &Sps::try_from(&sps_nal).unwrap(),
            &Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap(),
        ))
        .unwrap();
        let idr_nal = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();

        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        mux.push_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: None,
        })
        .unwrap();
        let mut wire = Vec::new();
        for (ts_ns, nals) in [
            (0, vec![idr_nal.clone()]),
            (500_000_000, vec![sps2_nal, pps_nal, idr_nal]),
        ] {
            if let Some(chunk) = mux
                .push_frame(&MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_nano(ts_ns),
                    ),
                    payload: VideoFrameUnit::H264 { nal_units: nals },
                })
                .unwrap()
            {
                wire.extend_from_slice(&chunk);
            }
        }
        if let Some(tail) = mux.flush().unwrap() {
            wire.extend_from_slice(&tail);
        }
        let avc1_pos = wire.windows(4).position(|w| w == b"avc1").unwrap();
        wire[avc1_pos..avc1_pos + 4].copy_from_slice(b"avc3");

        let now = Instant::now();
        for traced in [false, true] {
            let mut demux = HttpFmp4DemuxEngine::new(Fmp4StreamDemuxConfig::default());
            let mut seq = TapSequencer::new();
            let mut progress = MediaProgress::default();
            let mut awaiting_kf = true;
            let mut out = Vec::new();
            let mut input = TrackInput {
                track: TrackResponse {
                    primary: true,
                    require_complete: true,
                    continuation: SegmentContinuation::resume_at(&mut progress, 250_000_000),
                    demux: &mut demux,
                    awaiting_video_keyframe: &mut awaiting_kf,
                },
                sequencer: &mut seq,
                chunk_counter: None,
            };
            if traced {
                let mut tap = EnabledTap::default();
                input.push(&wire, now, &mut tap, &mut out).unwrap();
                assert!(tap.0 > 0);
            } else {
                let mut tap = NoopTap;
                input.push(&wire, now, &mut tap, &mut out).unwrap();
            }
            assert!(!awaiting_kf);
            // `[Metadata(0), moov VideoConfig(0), Video(250ms), mdat VideoConfig(750ms), Video(750ms)]`
            assert_eq!(out.len(), 5);
            assert_eq!(out[0].frame.get_decode_timestamp_ns(), 0);
            assert!(matches!(
                out[1].frame,
                MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    ..
                }
            ));
            assert_eq!(out[2].frame.get_decode_timestamp_ns(), 250_000_000);
            assert!(matches!(
                out[3].frame,
                MediaFrame::VideoConfig {
                    timestamp_nano: 750_000_000,
                    ..
                }
            ));
            assert_eq!(out[4].frame.get_decode_timestamp_ns(), 750_000_000);
        }

        // Error truncation: overflow in `TrackInput::push` preserves existing `out[..initial]`,
        // leaves `progress` uncommitted, and does not accept an attached probe.
        let mut demux = HttpFmp4DemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut seq = TapSequencer::new();
        let mut progress = MediaProgress::default();
        let mut awaiting_kf = true;
        let mut probe = AccessPointProbe::default();
        let sentinel = build_240_frame_4s_60fps_batch().remove(0);
        let mut out = vec![sentinel];
        let mut tap = NoopTap;
        let mut bad_input = TrackInput {
            track: TrackResponse {
                primary: true,
                require_complete: true,
                continuation: SegmentContinuation::resume_at(&mut progress, i128::MAX)
                    .with_access_point_probe(&mut probe),
                demux: &mut demux,
                awaiting_video_keyframe: &mut awaiting_kf,
            },
            sequencer: &mut seq,
            chunk_counter: None,
        };
        assert!(bad_input.push(&wire, now, &mut tap, &mut out).is_err());
        assert_eq!(out.len(), 1);
        assert!(!probe.is_accepted());
        assert_eq!(progress, MediaProgress::default());
    }

    #[test]
    fn pair_timelines_recomputes_before_media_and_guards_pending_moof() {
        use client_utils::tap::NoopTap;
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            audio::{
                AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig,
                SampleFormat, SampleRate,
            },
            video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
        };
        use codec_h264::{
            avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
            nalu::NalUnit,
            pps::Pps,
            sps::{Sps, chroma_format_idc::ChromaFormatIdc},
        };
        use mp4_adapter::live::{Fmp4StreamDemuxConfig, Fmp4StreamMuxConfig, Fmp4StreamMuxEngine};
        use tokio_util::bytes::Bytes;
        use wire_codec::WireDecode;

        const SPS: &[u8] = &[
            0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
            0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
        ];
        const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
        const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];

        let sps_nal = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
        let pps_nal = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
        let avcc = AvcDecoderConfigurationRecord::try_from((
            &Sps::try_from(&sps_nal).unwrap(),
            &Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap(),
        ))
        .unwrap();
        let idr_nal = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();

        let mut vmux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        vmux.push_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: None,
        })
        .unwrap();
        let mut v_init = Vec::new();
        let mut v_frag = Vec::new();
        for ch in vmux
            .push_frame_traced(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::new(100_000_000, 0),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![idr_nal],
                },
            })
            .unwrap()
            .into_chunks()
        {
            if ch.is_init {
                v_init.extend_from_slice(&ch.bytes);
            } else {
                v_frag.extend_from_slice(&ch.bytes);
            }
        }
        for ch in vmux.flush_traced().unwrap() {
            if ch.is_init {
                v_init.extend_from_slice(&ch.bytes);
            } else {
                v_frag.extend_from_slice(&ch.bytes);
            }
        }
        let v_high_init = attach_track_elst(&v_init, 0, 9_000);

        let mut amux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: false,
            expect_audio: true,
            ..Default::default()
        })
        .unwrap();
        let opus_cfg = AudioConfig::Opus(OpusConfig::default());
        amux.push_frame(&MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: opus_cfg.audio_format().unwrap(),
            config: Box::new(opus_cfg),
        })
        .unwrap();
        let mut a_init = Vec::new();
        let mut a_frag = Vec::new();
        for ch in amux
            .push_frame_traced(&MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    0,
                ),
                payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
            })
            .unwrap()
            .into_chunks()
        {
            if ch.is_init {
                a_init.extend_from_slice(&ch.bytes);
            } else {
                a_frag.extend_from_slice(&ch.bytes);
            }
        }
        for ch in amux.flush_traced().unwrap() {
            if ch.is_init {
                a_init.extend_from_slice(&ch.bytes);
            } else {
                a_frag.extend_from_slice(&ch.bytes);
            }
        }
        let a_init = attach_track_elst(&a_init, 0, 960);

        let now = Instant::now();
        let mut tap = NoopTap;

        // 1. Recompute max preroll (`20ms -> 100ms`) when switching video init before any media fragment.
        let mut video = HttpFmp4DemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut audio = HttpFmp4DemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut out = Vec::new();
        video.push_bytes(&v_init, now, &mut tap, &mut out).unwrap();
        audio.push_bytes(&a_init, now, &mut tap, &mut out).unwrap();
        video.pair_timelines(&mut audio);
        video
            .push_bytes(&v_high_init, now, &mut tap, &mut out)
            .unwrap();
        video.pair_timelines(&mut audio);
        out.clear();
        audio.push_bytes(&a_frag, now, &mut tap, &mut out).unwrap();
        assert_eq!(out[0].frame.get_decode_timestamp_ns(), 80_000_000);

        // 2. When `audio` already parsed a `moof` (`pending_moof.is_some()`, `media_samples_received == 0`),
        //    `pair_timelines` MUST NOT reset `audio`'s 20ms clock or desynchronize `video`.
        let mdat_pos = a_frag.windows(4).position(|w| w == b"mdat").unwrap() - 4;
        let (a_moof_only, a_mdat_only) = a_frag.split_at(mdat_pos);
        let mut video = HttpFmp4DemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut audio = HttpFmp4DemuxEngine::new(Fmp4StreamDemuxConfig::default());
        out.clear();
        video.push_bytes(&v_init, now, &mut tap, &mut out).unwrap();
        audio.push_bytes(&a_init, now, &mut tap, &mut out).unwrap();
        video.pair_timelines(&mut audio);
        audio
            .push_bytes(a_moof_only, now, &mut tap, &mut out)
            .unwrap();
        assert_eq!(audio.media_samples_received(), 0);
        video
            .push_bytes(&v_high_init, now, &mut tap, &mut out)
            .unwrap();
        video.pair_timelines(&mut audio);
        out.clear();
        audio
            .push_bytes(a_mdat_only, now, &mut tap, &mut out)
            .unwrap();
        video.push_bytes(&v_frag, now, &mut tap, &mut out).unwrap();
        // Both stay locked to the already-in-flight `20ms` shift (`audio` = 0ms,
        // `video` edited PTS `100ms - 100ms = 0ms` shifted by `20ms` = `20ms`).
        assert_eq!(out[0].frame.get_decode_timestamp_ns(), 0);
        assert_eq!(out[1].frame.get_presentation_timestamp_ns(), 20_000_000);

        // 3. In-place `MOOV` re-init after media has committed preserves the committed `100ms`
        //    presentation clock until `reset_timeline()` is explicitly invoked at a discontinuity.
        let mut muxed_single = HttpFmp4DemuxEngine::new(Fmp4StreamDemuxConfig::default());
        out.clear();
        muxed_single
            .push_bytes(&v_high_init, now, &mut tap, &mut out)
            .unwrap();
        muxed_single
            .push_bytes(&v_frag, now, &mut tap, &mut out)
            .unwrap();
        assert!(muxed_single.has_committed_timeline());
        // Empty push clears `last_batch_in_mdat()`.
        assert!(!muxed_single.last_batch_in_mdat().is_empty());
        muxed_single
            .push_bytes(&[], now, &mut tap, &mut out)
            .unwrap();
        assert!(muxed_single.last_batch_in_mdat().is_empty());

        // Same-epoch re-init to `v_init` (0ms preroll) inherits the committed `100ms` shift!
        muxed_single
            .push_bytes(&v_init, now, &mut tap, &mut out)
            .unwrap();
        out.clear();
        muxed_single
            .push_bytes(&v_frag, now, &mut tap, &mut out)
            .unwrap();
        assert_eq!(out[0].frame.get_decode_timestamp_ns(), 100_000_000);

        // Explicit `reset_timeline()` clears the committed shift for a new Period/discontinuity,
        // even if a stale `pending_moof` was buffered without its `mdat`.
        let mut frag_reader = wire_codec::ByteReader::from_slice(&v_frag);
        let moof_hdr = mp4_formats::header::BoxHeader::decode(&mut frag_reader).unwrap();
        let moof_total_len =
            (v_frag.len() - frag_reader.remaining()) + moof_hdr.payload_size.unwrap() as usize;
        muxed_single
            .push_bytes(&v_frag[..moof_total_len], now, &mut tap, &mut out)
            .unwrap();
        assert!(!muxed_single.is_at_box_boundary());
        muxed_single.reset_timeline();
        assert!(muxed_single.is_at_box_boundary());
        assert!(!muxed_single.has_committed_timeline());
        muxed_single
            .push_bytes(&v_init, now, &mut tap, &mut out)
            .unwrap();
        out.clear();
        muxed_single
            .push_bytes(&v_frag, now, &mut tap, &mut out)
            .unwrap();
        assert_eq!(out[0].frame.get_decode_timestamp_ns(), 0);
    }

    #[test]
    fn open_gop_radl_keeps_dts_le_pts_and_rasl_is_dropped_across_part_boundaries() {
        let batch = build_240_frame_4s_60fps_batch();
        let key_template = batch[1].frame.clone();
        let dep_template = batch[2].frame.clone();

        // 1. SAP Type 2 (`IDR_W_RADL` + 3 `RADL` leading pictures, 150ms preroll):
        //    `IDR_W_RADL` (`raw_dts = 1850ms, pts = 2150ms`), followed by `RADL_0..2`
        //    (`(1900, 2000)`, `(1950, 2050)`, `(2000, 2100)`). Every sample MUST keep `DTS <= PTS`!
        let mut progress = MediaProgress::default();
        let mut prev = key_template.clone();
        prev.set_decode_timestamp_ns(1_950_000_000);
        prev.set_presentation_timestamp_ns(1_950_000_000);
        let mut first = SegmentContinuation::resume(&mut progress);
        assert!(first.map_sample(&mut prev).unwrap());
        first.commit();

        progress.begin_video_switch();
        let mut switch = SegmentContinuation::resume(&mut progress);
        let mut emitted = Vec::new();
        for (is_key, dts_ms, pts_ms) in [
            (true, 1_850u64, 2_150u64),
            (false, 1_900, 2_000),
            (false, 1_950, 2_050),
            (false, 2_000, 2_100),
            (false, 2_050, 2_200),
        ] {
            let mut f = if is_key {
                key_template.clone()
            } else {
                dep_template.clone()
            };
            f.set_decode_timestamp_ns(dts_ms * 1_000_000);
            f.set_presentation_timestamp_ns(pts_ms * 1_000_000);
            assert!(switch.map_sample(&mut f).unwrap());
            emitted.push((
                f.get_decode_timestamp_ns(),
                f.get_presentation_timestamp_ns(),
            ));
        }
        switch.commit();
        assert!(emitted[0].0 > 1_950_000_000);
        for pair in emitted.windows(2) {
            assert!(pair[0].0 < pair[1].0, "non-monotonic RADL DTS: {emitted:?}");
        }
        for &(dts, pts) in &emitted {
            assert!(dts <= pts, "RADL DTS ({dts}) exceeded PTS ({pts})");
        }

        // 2. SAP Type 3 (`CRA_NUT` in 1-frame segment, `RASL` with `pts <= 1950ms` in next segment):
        let mut progress = MediaProgress::default();
        let mut first = SegmentContinuation::resume(&mut progress);
        assert!(first.map_sample(&mut prev).unwrap());
        first.commit();
        progress.begin_video_switch();

        let mut cra_seg = SegmentContinuation::resume(&mut progress);
        let mut cra = key_template.clone();
        cra.set_decode_timestamp_ns(1_900_000_000);
        cra.set_presentation_timestamp_ns(2_000_000_000);
        assert!(cra_seg.map_sample(&mut cra).unwrap());
        cra_seg.commit();

        let mut rasl_seg = SegmentContinuation::resume(&mut progress);
        let mut rasl = dep_template.clone();
        rasl.set_decode_timestamp_ns(1_950_000_000);
        rasl.set_presentation_timestamp_ns(1_900_000_000);
        assert!(!rasl_seg.map_sample(&mut rasl).unwrap());

        // 3. PeriodStart Open-GOP across LL-HLS parts (`CRA` at `dts=-100ms, pts=0` in Part 0,
        //    pre-Period `RASL` at `dts=-50ms, pts=-100ms` in Part 1): dropped cleanly without error!
        let mut start_prog = MediaProgress::default();
        let mut part0 = SegmentContinuation::resume_at(&mut start_prog, -100_000_000);
        let mut start_cra = key_template;
        start_cra.set_decode_timestamp_ns(0);
        start_cra.set_presentation_timestamp_ns(100_000_000);
        assert!(part0.map_sample(&mut start_cra).unwrap());
        part0.commit();

        let mut part1 = SegmentContinuation::resume_at(&mut start_prog, -100_000_000);
        let mut start_rasl = dep_template;
        start_rasl.set_decode_timestamp_ns(50_000_000);
        start_rasl.set_presentation_timestamp_ns(0);
        assert!(!part1.map_sample(&mut start_rasl).unwrap());
    }

    #[test]
    fn track_input_drops_orphaned_and_superseded_inband_configs_and_pre_period_avc3_gops() {
        use client_utils::tap::NoopTap;
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
        };
        use codec_h264::{
            avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
            nalu::NalUnit,
            pps::Pps,
            sps::{Sps, chroma_format_idc::ChromaFormatIdc},
        };
        use mp4_adapter::live::{
            Fmp4StreamDemuxConfig, Fmp4StreamMuxConfig, Fmp4StreamMuxEngine, FragmentMode,
        };
        use tokio_util::bytes::Bytes;
        use wire_codec::WireDecode;

        const SPS: &[u8] = &[
            0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
            0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
        ];
        const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
        const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
        const PFRAME: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];

        let sps_a = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
        let mut sps_b_raw = SPS.to_vec();
        sps_b_raw[3] += 1;
        let sps_b = NalUnit::decode_exact(Bytes::from(sps_b_raw)).unwrap();
        let mut sps_c_raw = SPS.to_vec();
        sps_c_raw[3] += 2;
        let sps_c = NalUnit::decode_exact(Bytes::from(sps_c_raw)).unwrap();
        let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
        let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();
        let pframe = NalUnit::decode_exact(Bytes::from_static(PFRAME)).unwrap();

        let avcc = AvcDecoderConfigurationRecord::try_from((
            &Sps::try_from(&sps_a).unwrap(),
            &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
        ))
        .unwrap();

        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            fragment_mode: FragmentMode::EveryKeyframe,
            max_fragment_duration_ns: 20_000_000,
            ..Default::default()
        })
        .unwrap();
        mux.push_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: None,
        })
        .unwrap();

        let mut init = Vec::new();
        let mut frags = Vec::new();
        for (ts_ms, key, nals) in [
            (0u64, true, vec![sps_b, pps.clone(), idr.clone()]),
            (1_000, true, vec![sps_c, pps, idr]),
            (2_000, false, vec![pframe]),
        ] {
            for ch in mux
                .push_frame_traced(&MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        if key {
                            FrameType::KeyFrame
                        } else {
                            FrameType::CodedFrames
                        },
                        MediaFrameTimestamp::with_timestamp_nano(ts_ms * 1_000_000),
                    ),
                    payload: VideoFrameUnit::H264 { nal_units: nals },
                })
                .unwrap()
                .into_chunks()
            {
                if ch.is_init {
                    init.extend_from_slice(&ch.bytes);
                } else {
                    frags.push(ch.bytes);
                }
            }
        }
        for ch in mux.flush_traced().unwrap() {
            if ch.is_init {
                init.extend_from_slice(&ch.bytes);
            } else {
                frags.push(ch.bytes);
            }
        }
        let avc1_pos = init.windows(4).position(|w| w == b"avc1").unwrap();
        init[avc1_pos..avc1_pos + 4].copy_from_slice(b"avc3");

        let now = Instant::now();
        let mut tap = NoopTap;

        // 1. Pre-Period `avc3` lead-in GOP > 2s (`shifted = -3s` on `frags[0]`) is dropped cleanly
        //    with zero orphaned `VideoConfig` and no false `< -2s` range error!
        let mut demux = HttpFmp4DemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut seq = TapSequencer::new();
        let mut progress = MediaProgress::default();
        let mut awaiting_kf = true;
        let mut out = Vec::new();
        demux.push_bytes(&init, now, &mut tap, &mut out).unwrap();
        out.clear();
        let mut lead_input = TrackInput {
            track: TrackResponse {
                primary: true,
                require_complete: true,
                continuation: SegmentContinuation::resume_at(&mut progress, -3_000_000_000),
                demux: &mut demux,
                awaiting_video_keyframe: &mut awaiting_kf,
            },
            sequencer: &mut seq,
            chunk_counter: None,
        };
        lead_input.push(&frags[0], now, &mut tap, &mut out).unwrap();
        assert!(out.is_empty(), "pre-Period avc3 GOP must emit nothing");

        // 2. Overlapping deduplication across `[SPS_B@0ms (dropped), SPS_C@1000ms (dropped), P@2000ms (kept)]`
        //    emits ONLY `[VideoConfig(SPS_C, ts=2000ms), Video(P@2000ms)]` (never superseded `SPS_B`)!
        let mut demux = HttpFmp4DemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut progress = MediaProgress::default();
        let mut awaiting_kf = false;
        out.clear();
        demux.push_bytes(&init, now, &mut tap, &mut out).unwrap();
        out.clear();
        let mut seed_frame = build_240_frame_4s_60fps_batch().remove(1).frame;
        seed_frame.set_decode_timestamp_ns(1_500_000_000);
        seed_frame.set_presentation_timestamp_ns(1_500_000_000);
        let mut seed = SegmentContinuation::resume(&mut progress);
        assert!(seed.map_sample(&mut seed_frame).unwrap());
        seed.commit();

        let full_seg: Vec<u8> = frags.iter().flat_map(|b| b.iter().copied()).collect();
        let mut dedup_input = TrackInput {
            track: TrackResponse {
                primary: true,
                require_complete: false,
                continuation: SegmentContinuation::resume(&mut progress),
                demux: &mut demux,
                awaiting_video_keyframe: &mut awaiting_kf,
            },
            sequencer: &mut seq,
            chunk_counter: None,
        };
        dedup_input
            .push(&full_seg, now, &mut tap, &mut out)
            .unwrap();
        assert_eq!(out.len(), 2);
        match &out[0].frame {
            MediaFrame::VideoConfig {
                timestamp_nano,
                config,
                ..
            } => {
                assert_eq!(*timestamp_nano, 2_000_000_000);
                let VideoConfig::H264(rec) = config.as_ref() else {
                    panic!("expected H264 config");
                };
                assert_eq!(
                    rec.avc_decoder_configuration_record
                        .as_ref()
                        .unwrap()
                        .avc_level_indication,
                    SPS[3] + 2
                );
            }
            other => panic!("expected VideoConfig, got {other:?}"),
        }
        assert_eq!(out[1].frame.get_decode_timestamp_ns(), 2_000_000_000);
    }

    #[test]
    fn per_frame_after_discontinuity_prevents_earlier_idr_from_clearing_later_p_frame() {
        let mut demux = HttpFmp4DemuxEngine::new_hls_auto(
            mp4_adapter::live::Fmp4StreamDemuxConfig::default(),
            false,
        );
        let mut progress = MediaProgress::default();
        let mut seq = TapSequencer::new();
        let mut awaiting_kf = true;
        let now = Instant::now();
        let mut out = Vec::new();
        let mut batch = build_240_frame_4s_60fps_batch();
        let idr = batch.remove(1);
        let mut p_frame = batch.remove(1);
        assert!(idr.frame.is_video_key_frame());
        assert!(!p_frame.frame.is_video_key_frame());
        p_frame.frame.set_decode_timestamp_ns(40_000_000);
        p_frame.frame.set_presentation_timestamp_ns(40_000_000);
        out.push(idr);
        out.push(p_frame);
        demux.set_batch_flags_for_test(vec![false, false], vec![false, true]);
        let mut input = TrackInput {
            track: TrackResponse {
                primary: true,
                require_complete: false,
                continuation: SegmentContinuation::resume(&mut progress),
                demux: &mut demux,
                awaiting_video_keyframe: &mut awaiting_kf,
            },
            sequencer: &mut seq,
            chunk_counter: None,
        };
        input
            .track
            .process_decoded_batch(0, 0, Ok(()), now, &mut out)
            .unwrap();
        // IDR passes, post-loss P-frame is gated and re-arms awaiting_video_keyframe.
        assert_eq!(out.len(), 1);
        assert!(out[0].frame.is_video_key_frame());
        assert!(awaiting_kf);
    }
}
