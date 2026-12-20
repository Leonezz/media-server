mod audio;
mod clocks;
mod http;
pub use http::{HttpDirection, HttpSegment};
pub(crate) mod parameters;
pub(crate) mod references;

use std::{
    ops::Range,
    sync::{Arc, LazyLock},
};

use clocks::TimeIndex;
use imbl::{HashMap, OrdSet};

use crate::{
    AnalysisSession, ClockDomain, DiagnosticId, DiagnosticIssue, DiagnosticSeverity, EntityAnchor,
    FrameId, FrameKind, InputFormat, PacketId, SessionSummary, SnapshotVec, SourceId, TrackId,
    ingest::IngestDraft,
};

/// Source timestamp and rational presentation time base, independent of packet arrival time.
/// The source timestamp is the tag DTS for FLV and the raw timestamp for RTP.
/// elapsed_ticks is the unwrapped presentation time including composition offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameTime {
    pub domain: ClockDomain,
    pub ticks: u64,
    pub elapsed_ticks: i128,
    pub numerator: u32,
    pub denominator: u32,
}

impl InputFormat {
    // IVF has only a presentation clock. A raw OBU stream carries neither
    // container clock, even when the UI assigns records a nominal duration.
    pub(crate) fn has_dts(self) -> bool {
        !matches!(self, Self::Ivf | Self::Av1Obu)
    }

    pub(crate) fn has_pts(self, time: Option<&FrameTime>) -> bool {
        match self {
            Self::Av1Obu => false,
            Self::Ivf => time.is_some_and(|t| t.checked_micros().is_some()),
            _ => true,
        }
    }
}

impl FrameTime {
    pub fn checked_micros(self) -> Option<i64> {
        let us = self
            .elapsed_ticks
            .checked_mul(self.numerator.into())?
            .checked_mul(1_000_000)?
            .checked_div(self.denominator.into())?;
        i64::try_from(us).ok()
    }

    pub fn micros(self) -> i64 {
        let us = self
            .elapsed_ticks
            .saturating_mul(self.numerator as i128)
            .saturating_mul(1_000_000)
            / i128::from(self.denominator.max(1));
        us.clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSpan {
    pub source: SourceId,
    pub range: Range<usize>,
}

#[derive(Debug, Clone)]
struct Region {
    range: Range<usize>,
    anchor: EntityAnchor,
    max_end: usize,
}

#[derive(Debug, Default, Clone)]
struct TrackGopTracker {
    keyframe_count: usize,
    interval_count: usize,
    min_interval_ms: Option<i64>,
    max_interval_ms: Option<i64>,
    last_video_dts_ms: Option<i64>,
    last_keyframe_dts_ms: Option<i64>,
    clock_period: Option<Option<u64>>,
}

impl TrackGopTracker {
    fn observe(&mut self, kind: FrameKind, dts_ms: Option<i64>, clock_period: Option<u64>) {
        if kind == FrameKind::VideoKey {
            self.keyframe_count += 1;
        }
        // Presentation-only and raw sources can count keys without inventing a decode clock.
        let Some(dts_ms) = dts_ms else {
            self.last_video_dts_ms = None;
            self.last_keyframe_dts_ms = None;
            return;
        };
        if self.clock_period.is_some_and(|prev| prev != clock_period) {
            self.last_video_dts_ms = None;
            self.last_keyframe_dts_ms = None;
        }
        self.clock_period = Some(clock_period);
        if self.last_video_dts_ms.is_some_and(|prev| dts_ms < prev) {
            self.last_keyframe_dts_ms = None;
        }
        self.last_video_dts_ms = Some(dts_ms);
        if kind == FrameKind::VideoKey {
            if let Some(prev_key) = self.last_keyframe_dts_ms
                && let Some(interval) = dts_ms.checked_sub(prev_key)
                && interval >= 0
            {
                self.interval_count += 1;
                self.min_interval_ms =
                    Some(self.min_interval_ms.map_or(interval, |m| m.min(interval)));
                self.max_interval_ms =
                    Some(self.max_interval_ms.map_or(interval, |m| m.max(interval)));
            }
            self.last_keyframe_dts_ms = Some(dts_ms);
        }
    }

    fn stats(&self) -> crate::TrackGopStats {
        crate::TrackGopStats {
            keyframe_count: self.keyframe_count,
            interval_count: self.interval_count,
            min_interval_ms: self.min_interval_ms,
            max_interval_ms: self.max_interval_ms,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct SessionIndex {
    http: http::HttpIndex,
    pub(crate) export: crate::export::ExportIndex,
    pub(crate) presentation: crate::presentation::PresentationIndex,
    pub(crate) producers: crate::ingest::presentation::Producers,
    parameters: HashMap<TrackId, parameters::ParameterTimeline>,
    pub(crate) references: references::ReferenceIndex,
    frame_issues: HashMap<FrameId, Vec<DiagnosticId>>,
    packet_issues: HashMap<PacketId, Vec<DiagnosticId>>,
    diagnostic_groups: Arc<[crate::DiagnosticGroup]>,
    prioritized_issues: Arc<[DiagnosticId]>,
    configs: HashMap<TrackId, SnapshotVec<FrameId>>,
    aac_duration: HashMap<FrameId, u64>,
    clean_keys: HashMap<TrackId, SnapshotVec<FrameId>>,
    track_gop: HashMap<TrackId, TrackGopTracker>,
    track_frames: HashMap<TrackId, SnapshotVec<FrameId>>,
    indexed_samples: HashMap<TrackId, usize>,
    // DTS order can differ from presentation order. Include the ID for equal PTS.
    by_pts: OrdSet<(TrackId, i64, FrameId)>,
    regions: SnapshotVec<Region>,
    // Keep a video frame addressable when config/audio has exactly the same DTS.
    by_dts: TimeIndex<FrameId>,
    by_arrival: TimeIndex<(PacketId, FrameId)>,
    keys: usize,
    errors: usize,
    warnings: usize,
    infos: usize,
}

static NO_FRAMES: LazyLock<SnapshotVec<FrameId>> = LazyLock::new(SnapshotVec::default);

fn fragmented(format: InputFormat, frame: &crate::MediaFrame) -> bool {
    matches!(format, InputFormat::Pcap | InputFormat::PcapNg) && frame.packet_ids.len() > 1
}

impl SessionIndex {
    /// The same path builds a recording from scratch or extends a frozen live index.
    pub(crate) fn build_media(
        format: InputFormat,
        has_packet_arrivals: bool,
        source: &crate::ByteSource,
        draft: &IngestDraft,
        base: Option<&AnalysisSession>,
        observer: &mut dyn crate::IndexObserver,
    ) -> crate::AnalyzerResult<Self> {
        let mut index = base.map(|s| s.index.clone()).unwrap_or_default();
        let count = draft.frames.len() + draft.packets.len();
        let done = base.map_or(0, |s| s.frames.len() + s.packets.len());
        observer.checkpoint(crate::IndexPhase::Linking {
            processed: done,
            count,
        })?;
        let mut regions = Vec::new();
        let mut add = |range: &Range<usize>, anchor| {
            if !range.is_empty() {
                regions.push(Region {
                    range: range.clone(),
                    anchor,
                    max_end: 0,
                });
            }
        };
        if base.is_none()
            && let Some(header) = &draft.container_header_range
        {
            add(header, EntityAnchor::ContainerHeader);
        }

        for frame in draft.frames.range(base.map_or(0, |s| s.frames.len())..) {
            if frame.index.is_multiple_of(128) {
                observer.checkpoint(crate::IndexPhase::Linking {
                    processed: frame.index + base.map_or(0, |s| s.packets.len()),
                    count,
                })?;
            }
            if let Some(header) =
                index
                    .producers
                    .observe(&mut index.presentation, format, source, draft, frame)?
            {
                index
                    .clean_keys
                    .entry(frame.track_id)
                    .or_default()
                    .push(header);
            }
            if matches!(frame.codec, crate::CodecKind::H264 | crate::CodecKind::Hevc) {
                for unit in frame
                    .sub_units
                    .iter()
                    .filter_map(|id| draft.sub_units.get(id.0 as usize))
                {
                    if parameters::is_parameter_unit(&unit.kind) {
                        index
                            .parameters
                            .entry(frame.track_id)
                            .or_default()
                            .observe(format, source, unit);
                        // The record already includes the SPS/PPS sub-units exposed
                        // for navigation. Do not apply them a second time.
                        if matches!(
                            unit.kind,
                            crate::SubUnitKind::AvcDecoderConfig
                                | crate::SubUnitKind::HevcDecoderConfig
                        ) {
                            break;
                        }
                    }
                }
                if !matches!(format, InputFormat::Pcap | InputFormat::PcapNg) {
                    index.references.observe(
                        frame,
                        &draft.sub_units,
                        source,
                        index.parameters.get(&frame.track_id),
                    );
                }
            }
            if !fragmented(format, frame) {
                add(&frame.byte_range, EntityAnchor::Frame(frame.id));
            }
            let dts_us = draft
                .container_configs
                .mp4
                .frames
                .get(&frame.id)
                .map_or_else(
                    || frame.dts_ms.saturating_mul(1000),
                    |r| (r.dts_ns / 1000) as i64,
                );
            if format.has_dts() {
                index.by_dts.push(frame.kind, dts_us, frame.id);
            }
            index
                .track_frames
                .entry(frame.track_id)
                .or_default()
                .push(frame.id);
            if matches!(
                frame.kind,
                FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
            ) {
                *index.indexed_samples.entry(frame.track_id).or_default() += 1;
            }
            if format.has_pts(draft.frame_times.get(&frame.id))
                && index.presentation.has_display(frame.id) != Some(false)
                && matches!(
                    frame.kind,
                    FrameKind::VideoKey
                        | FrameKind::VideoDelta
                        | FrameKind::Audio
                        | FrameKind::Unit
                )
            {
                index
                    .by_pts
                    .insert((frame.track_id, frame.pts_ms, frame.id));
            }
            // Keep an empty FLV AAC placeholder in the frame list, but don't let
            // it supersede a real AudioSpecificConfig for decoding or export.
            let placeholder = format == InputFormat::Flv
                && frame.codec == crate::CodecKind::Aac
                && frame.payload_range.is_empty();
            if frame.kind == FrameKind::Config && !placeholder {
                if matches!(format, InputFormat::Flv | InputFormat::Mp4)
                    && frame.codec == crate::CodecKind::Aac
                    && !frame.is_corrupted
                    && let Some(duration) = audio::asc_duration(source, frame)
                {
                    index.aac_duration.insert(frame.id, duration);
                }
                index
                    .configs
                    .entry(frame.track_id)
                    .or_default()
                    .push(frame.id);
            }
            if matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta) {
                let clock_period = draft
                    .container_configs
                    .mp4
                    .frames
                    .get(&frame.id)
                    .and_then(|r| r.discontinuity_sequence);
                index.track_gop.entry(frame.track_id).or_default().observe(
                    frame.kind,
                    format.has_dts().then_some(frame.dts_ms),
                    clock_period,
                );
            }
            if frame.kind == FrameKind::VideoKey {
                index.keys += 1;
                if index.presentation.restart(frame.id) == crate::presentation::Restart::Candidate {
                    index
                        .clean_keys
                        .entry(frame.track_id)
                        .or_default()
                        .push(frame.id);
                }
            }
        }
        for packet in draft.packets.range(base.map_or(0, |s| s.packets.len())..) {
            if packet.index.is_multiple_of(128) {
                observer.checkpoint(crate::IndexPhase::Linking {
                    processed: draft.frames.len() + packet.index,
                    count,
                })?;
            }
            // A file demuxer's synthesized packet time is not an arrival.
            if has_packet_arrivals {
                for frame in packet
                    .all_frame_ids()
                    .filter_map(|id| draft.frames.get(id.0 as usize))
                {
                    index
                        .by_arrival
                        .push(frame.kind, packet.arrival_us, (packet.id, frame.id));
                }
            }
            add(&packet.byte_range, EntityAnchor::Packet(packet.id));
        }
        for event in draft
            .transport
            .range(base.map_or(0, |s| s.transport.len())..)
        {
            // A captured HTTP message has local wire offsets, never source offsets.
            if let Some(record) = &event.http {
                index.http.append(event.id, record);
            } else {
                add(&event.byte_range, EntityAnchor::Transport(event.id));
            }
        }
        for sig in draft
            .signaling
            .range(base.map_or(0, |s| s.signaling.len())..)
        {
            add(&sig.byte_range, EntityAnchor::Signaling(sig.id));
        }
        index.append_regions(regions);
        Ok(index)
    }

    /// Run after the doctor has evaluated the picture lists in this index.
    pub(crate) fn append_issues<'a>(&mut self, issues: impl Iterator<Item = &'a DiagnosticIssue>) {
        for d in issues {
            if let Some(fid) = d.frame_id {
                self.frame_issues.entry(fid).or_default().push(d.id);
            }
            if let Some(pid) = d.packet_id {
                self.packet_issues.entry(pid).or_default().push(d.id);
            }
            match d.severity {
                DiagnosticSeverity::Error => self.errors += 1,
                DiagnosticSeverity::Warning => self.warnings += 1,
                DiagnosticSeverity::Info => self.infos += 1,
            }
        }
    }

    pub(crate) fn replace_issues<'a>(&mut self, issues: impl Iterator<Item = &'a DiagnosticIssue>) {
        self.frame_issues.clear();
        self.packet_issues.clear();
        self.errors = 0;
        self.warnings = 0;
        self.infos = 0;
        self.append_issues(issues);
    }

    pub(crate) fn rebuild_groups(
        &mut self,
        diagnostics: &SnapshotVec<DiagnosticIssue>,
        frames: &SnapshotVec<crate::MediaFrame>,
        packets: &SnapshotVec<crate::PacketRecord>,
    ) {
        let groups =
            crate::doctor::group_diagnostics_for_records(diagnostics.iter(), frames, packets);
        let prioritized: Vec<DiagnosticId> = groups
            .iter()
            .flat_map(|group| group.issue_ids.iter().copied())
            .collect();
        self.diagnostic_groups = Arc::from(groups);
        self.prioritized_issues = Arc::from(prioritized);
    }

    #[inline]
    pub(crate) fn error_count(&self) -> usize {
        self.errors
    }

    #[inline]
    pub(crate) fn warning_count(&self) -> usize {
        self.warnings
    }

    #[inline]
    pub(crate) fn info_count(&self) -> usize {
        self.infos
    }

    fn append_regions(&mut self, mut batch: Vec<Region>) {
        let Some(first) = batch.iter().map(|r| r.range.start).min() else {
            return;
        };
        // Live packets are normally in byte order. A newly reconstructed frame
        // may instead refer to earlier bytes. Re-sort only the overlapping suffix.
        if self
            .regions
            .last()
            .is_some_and(|last| first < last.range.start)
        {
            let at = self.regions.partition_point(|r| r.range.start < first);
            let mut suffix = self.regions.split_off(at);
            suffix.append(&mut batch);
            batch = suffix;
        }
        batch.sort_by_key(|r| r.range.start);
        let mut max_end = self.regions.last().map_or(0, |r| r.max_end);
        for mut r in batch {
            max_end = max_end.max(r.range.end);
            r.max_end = max_end;
            self.regions.push(r);
        }
    }

    pub(crate) fn summary(
        &self,
        format: InputFormat,
        total_bytes: usize,
        draft: &IngestDraft,
    ) -> SessionSummary {
        let duration_ms = if format == InputFormat::Ivf {
            // A single-track presentation span, without a fabricated tail.
            self.by_pts
                .get_min()
                .zip(self.by_pts.get_max())
                .map_or(0, |(first, last)| last.1.saturating_sub(first.1))
        } else {
            draft
                .container_configs
                .mp4
                .duration_ms()
                .unwrap_or(self.by_dts.span() / 1000)
        };
        SessionSummary {
            format,
            total_bytes,
            duration_ms,
            frame_count: draft.frames.len(),
            packet_count: draft.packets.len(),
            keyframe_count: self.keys,
            error_count: self.errors,
            warning_count: self.warnings,
            info_count: self.infos,
        }
    }
}

impl AnalysisSession {
    pub fn nearest_decode_time(&self, dts_ms: i64) -> Option<FrameId> {
        self.nearest_decode_time_for(dts_ms, None)
    }

    /// Match within a media kind for A/B comparisons. Keyframes and delta
    /// pictures form one video stream, independent of each stream's GOP layout.
    pub fn nearest_decode_time_for(&self, dts_ms: i64, kind: Option<FrameKind>) -> Option<FrameId> {
        self.nearest_decode_us(dts_ms.saturating_mul(1000), kind)
    }

    pub fn nearest_decode_us(&self, dts_us: i64, kind: Option<FrameKind>) -> Option<FrameId> {
        self.index.by_dts.nearest(dts_us, kind)
    }

    pub fn decode_time_us(&self, id: FrameId) -> Option<i64> {
        if let Some(record) = self.mp4_record(id) {
            return Some((record.dts_ns / 1000) as i64);
        }
        let frame = self.frame(id)?;
        (self.format == InputFormat::Flv).then(|| frame.dts_ms.saturating_mul(1000))
    }

    pub fn has_decode_clock(&self) -> bool {
        self.format == InputFormat::Flv || !self.container_configs.mp4.frames.is_empty()
    }

    pub fn nearest_arrival_match(
        &self,
        us: i64,
        kind: Option<FrameKind>,
    ) -> Option<(PacketId, FrameId)> {
        self.index.by_arrival.nearest(us, kind)
    }

    pub fn nearest_arrival_packet(
        &self,
        arrival_us: i64,
        kind: Option<FrameKind>,
    ) -> Option<&crate::PacketRecord> {
        self.packet(self.nearest_arrival_match(arrival_us, kind)?.0)
    }

    pub fn nearest_arrival(&self, arrival_us: i64) -> Option<FrameId> {
        Some(self.nearest_arrival_match(arrival_us, None)?.1)
    }

    pub fn issues_for_frame(&self, id: FrameId) -> Vec<&DiagnosticIssue> {
        self.frame_diagnostics(id).collect()
    }

    /// The most severe reported issue. Bitstream corruption is tracked separately.
    pub fn frame_severity(&self, id: FrameId) -> Option<DiagnosticSeverity> {
        self.frame_diagnostics(id).map(|issue| issue.severity).min()
    }

    pub fn frame_diagnostics(&self, id: FrameId) -> impl Iterator<Item = &DiagnosticIssue> {
        self.index
            .frame_issues
            .get(&id)
            .into_iter()
            .flatten()
            .filter_map(|id| self.diagnostics.get(id.0 as usize))
    }

    pub fn issues_for_packet(&self, id: PacketId) -> impl Iterator<Item = &DiagnosticIssue> {
        self.index
            .packet_issues
            .get(&id)
            .into_iter()
            .flatten()
            .filter_map(|id| self.diagnostics.get(id.0 as usize))
    }

    pub fn track_configs(&self, track: TrackId) -> &SnapshotVec<FrameId> {
        self.index.configs.get(&track).unwrap_or(&NO_FRAMES)
    }

    pub fn track_gop_stats(&self, id: TrackId) -> Option<crate::TrackGopStats> {
        let tracker = self.index.track_gop.get(&id)?;
        (tracker.keyframe_count > 0).then(|| tracker.stats())
    }

    pub fn has_frame_issue(&self, id: FrameId) -> bool {
        self.index.frame_issues.contains_key(&id)
    }

    pub fn has_actionable_frame_issue(&self, id: FrameId) -> bool {
        self.frame_severity(id)
            .is_some_and(|severity| severity != DiagnosticSeverity::Info)
    }

    pub fn diagnostic_groups(&self) -> &[crate::DiagnosticGroup] {
        &self.index.diagnostic_groups
    }

    pub fn prioritized_diagnostics(&self) -> &[DiagnosticId] {
        &self.index.prioritized_issues
    }

    pub fn has_packet_issue(&self, id: PacketId) -> bool {
        self.index.packet_issues.contains_key(&id)
    }

    /// Interpreted audio and video samples, excluding configuration and
    /// opaque source records that remain available for byte inspection.
    pub fn indexed_samples(&self, track: TrackId) -> usize {
        self.index.indexed_samples.get(&track).copied().unwrap_or(0)
    }

    pub fn track_frames(&self, track: TrackId) -> &SnapshotVec<FrameId> {
        self.index.track_frames.get(&track).unwrap_or(&NO_FRAMES)
    }

    /// Indexed, undamaged random-access candidates in source order. Their
    /// presence does not imply that the picture decoder can render them.
    pub fn clean_keyframes(&self, track: TrackId) -> &SnapshotVec<FrameId> {
        self.index.clean_keys.get(&track).unwrap_or(&NO_FRAMES)
    }

    /// Last media frame starting at or before this presentation instant.
    /// Do not choose a closer future frame across a timestamp gap.
    pub fn presentation_at_or_before(&self, track: TrackId, pts_ms: i64) -> Option<FrameId> {
        self.index
            .by_pts
            .get_prev(&(track, pts_ms, FrameId(u32::MAX)))
            .filter(|(id, _, _)| *id == track)
            .map(|(_, _, frame)| *frame)
    }

    pub fn presentation_at_or_after(&self, track: TrackId, pts_ms: i64) -> Option<FrameId> {
        self.index
            .by_pts
            .get_next(&(track, pts_ms, FrameId(0)))
            .filter(|(id, _, _)| *id == track)
            .map(|(_, _, frame)| *frame)
    }

    /// The last configuration that precedes this frame on its own track.
    /// A later header must not affect historical playback, alignment or export.
    pub fn config_before(&self, track: TrackId, id: FrameId) -> Option<&crate::MediaFrame> {
        let configs = self.track_configs(track);
        let index = configs
            .partition_point(|candidate| *candidate < id)
            .checked_sub(1)?;
        self.frame(configs[index])
    }

    pub fn nearest_presentation(&self, track: TrackId, pts_ms: i64) -> Option<FrameId> {
        let key = (track, pts_ms, FrameId(0));
        let pts = &self.index.by_pts;
        pts.get_prev(&key)
            .into_iter()
            .chain(pts.get_next(&key))
            .filter(|(t, _, _)| *t == track)
            .min_by_key(|(_, ts, _)| ts.abs_diff(pts_ms))
            .map(|(_, _, id)| *id)
    }

    /// Step only through media on this track in presentation order. The ID
    /// tie-break keeps equal timestamps reachable in both directions.
    pub fn step_presentation(
        &self,
        from: FrameId,
        delta: isize,
        mut visible: impl FnMut(FrameId) -> bool,
    ) -> Option<FrameId> {
        use std::ops::Bound::{Excluded, Included};
        let frame = self.frame(from)?;
        let track = frame.track_id;
        let key = (track, frame.pts_ms, from);
        let n = delta.unsigned_abs().checked_sub(1)?;
        let ids = &self.index.by_pts;
        if delta > 0 {
            ids.range((
                Excluded(key),
                Included((track, i64::MAX, FrameId(u32::MAX))),
            ))
            .map(|&(_, _, id)| id)
            .filter(|&id| visible(id))
            .nth(n)
        } else {
            ids.range((Included((track, i64::MIN, FrameId(0))), Excluded(key)))
                .rev()
                .map(|&(_, _, id)| id)
                .filter(|&id| visible(id))
                .nth(n)
        }
    }

    pub fn nearest_keyframe_before(&self, frame_id: FrameId) -> Option<FrameId> {
        let track = self.frame(frame_id)?.track_id;
        let keys = self.index.clean_keys.get(&track)?;
        let at = keys.partition_point(|id| *id <= frame_id);
        keys.get(at.checked_sub(1)?).copied()
    }

    /// Independent recovery point on this exact track, strictly after the
    /// damaged access unit. A clean index entry is not a decoder success.
    pub fn next_clean_keyframe(&self, frame_id: FrameId) -> Option<FrameId> {
        let track = self.frame(frame_id)?.track_id;
        let keys = self.index.clean_keys.get(&track)?;
        keys.get(keys.partition_point(|id| *id <= frame_id))
            .copied()
    }

    /// Slices include all tracks, so even an audio mark rewinds to the latest
    /// clean video keyframe in capture order. Keep preview and export identical.
    pub fn export_start_frame(&self, start: usize) -> usize {
        self.index
            .clean_keys
            .values()
            .filter_map(|keys| {
                let at = keys.partition_point(|id| id.0 as usize <= start);
                Some(keys.get(at.checked_sub(1)?)?.0 as usize)
            })
            .max()
            .unwrap_or(start)
    }

    pub fn frame_time(&self, id: FrameId) -> Option<FrameTime> {
        if let Some(record) = self.mp4_record(id) {
            return Some(FrameTime {
                domain: ClockDomain::MediaPts {
                    timescale: 1_000_000_000,
                },
                ticks: record.pts_ns,
                elapsed_ticks: record.pts_ns.into(),
                numerator: 1,
                denominator: 1_000_000_000,
            });
        }
        if let Some(time) = self.frame_times.get(&id) {
            return Some(*time);
        }
        let frame = self.frame(id)?;
        // FLV tag DTS and composition offset are already in exact milliseconds.
        // Raw elementary streams may carry only synthetic display spacing, not a media clock.
        (self.format == InputFormat::Flv).then_some(FrameTime {
            domain: ClockDomain::MediaPts { timescale: 1000 },
            ticks: frame.dts_ms as u64,
            elapsed_ticks: frame.pts_ms.into(),
            numerator: 1,
            denominator: 1000,
        })
    }

    /// A fragmented access unit owns exactly its packets. Concurrent streams and link-layer
    /// headers between them are outside its provenance, even when inside the bounding range.
    pub fn frame_spans(&self, id: FrameId) -> impl Iterator<Item = SourceSpan> + '_ {
        self.frame(id)
            .into_iter()
            .flat_map(move |frame| {
                let (whole, fragments) = if fragmented(self.format, frame) {
                    (None, frame.packet_ids.as_slice())
                } else {
                    (Some(frame.byte_range.clone()), &[][..])
                };
                whole.into_iter().chain(
                    fragments
                        .iter()
                        .filter_map(|id| self.packet(*id).map(|p| p.byte_range.clone())),
                )
            })
            .map(|range| SourceSpan {
                source: self.source_id,
                range,
            })
    }

    pub fn frame_byte_len(&self, id: FrameId) -> usize {
        self.frame_spans(id).map(|span| span.range.len()).sum()
    }

    /// The source can include container framing and capture padding with no
    /// packet owner. Keep packet provenance separate from byte navigation.
    pub fn media_byte_anchor(&self, offset: usize) -> Option<EntityAnchor> {
        self.anchor_at_offset(offset).or_else(|| {
            let (span, _) = self.source_gap(offset)?;
            Some(EntityAnchor::SourceBytes(span.start))
        })
    }

    /// Bound inspection of unknown runs independently of file size. FLV
    /// back-pointers occupy exactly the four bytes after a complete header
    /// or tag. Never infer a packet from an arbitrary four-byte gap.
    pub(crate) fn source_gap(&self, offset: usize) -> Option<(Range<usize>, Option<usize>)> {
        const PAGE: usize = 4096;
        if offset >= self.source.len() {
            return None;
        }
        let regions = &self.index.regions;
        let next = regions.partition_point(|r| r.range.start <= offset);
        let mut start = next
            .checked_sub(1)
            .and_then(|i| regions.get(i))
            .map_or(0, |r| r.max_end);
        if start > offset {
            return None;
        }
        let end = regions
            .get(next)
            .map_or(self.source.len(), |r| r.range.start.min(self.source.len()));
        if self.format == InputFormat::Flv && end - start >= 4 {
            let expected = if self
                .container_header_range
                .as_ref()
                .is_some_and(|header| header.end == start)
            {
                Some(0)
            } else {
                let n = self.packets.partition_point(|p| p.byte_range.end <= start);
                n.checked_sub(1)
                    .and_then(|i| self.packets.get(i))
                    .filter(|p| {
                        p.byte_range.end == start
                            && p.inspect_target == crate::InspectTarget::FlvTag
                    })
                    .map(|p| p.byte_range.len())
            };
            if expected.is_some() {
                if offset - start < 4 {
                    return Some((start..start + 4, expected));
                }
                start += 4;
            }
        }
        start += (offset - start) / PAGE * PAGE;
        Some((start..end.min(start.saturating_add(PAGE)), None))
    }

    /// Samples in storage order, independent of decode order and track interleaving.
    pub(crate) fn frames_in_bytes(
        &self,
        range: Range<usize>,
    ) -> impl Iterator<Item = &crate::MediaFrame> {
        let regions = &self.index.regions;
        let first = regions.partition_point(|r| r.range.start < range.start);
        let last = regions.partition_point(|r| r.range.start < range.end);
        regions.range(first..last.max(first)).filter_map(move |r| {
            if let EntityAnchor::Frame(id) = r.anchor
                && !r.range.is_empty()
                && r.range.end <= range.end
            {
                return self.frame(id);
            }
            None
        })
    }

    /// Prefer the narrowest enclosing entity, with a deterministic tie-break at identical ranges.
    pub fn anchor_at_offset(&self, offset: usize) -> Option<EntityAnchor> {
        if offset >= self.source.len() {
            return None;
        }
        let ranges = &self.index.regions;
        let end = ranges.partition_point(|r| r.range.start <= offset);
        ranges
            .range(..end)
            .rev()
            .take_while(|r| r.max_end > offset)
            .filter(|r| r.range.contains(&offset))
            .min_by_key(|r| {
                (
                    r.range.len(),
                    match r.anchor {
                        EntityAnchor::ContainerHeader => 0,
                        EntityAnchor::Signaling(_) => 1,
                        EntityAnchor::Packet(_) => 2,
                        EntityAnchor::Transport(_) => 3,
                        _ => 4,
                    },
                )
            })
            .map(|r| r.anchor)
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        ByteSource, FrameKind, MediaFrame, PacketRecord, SessionBuilder, SessionOrigin, demo,
        ingest::flv::FlvTagIndexer,
    };

    use super::*;

    #[test]
    fn incremental_flv_matches_a_fresh_parse_after_each_tag() {
        let bytes = demo::build_demo_flv_bytes();
        let whole = AnalysisSession::from_bytes("demo.flv", bytes.clone(), None).unwrap();
        assert!(!whole.has_packet_arrivals);
        assert_eq!(whole.nearest_arrival(0), None);
        let mut tags = FlvTagIndexer::default();
        let mut builder = SessionBuilder::new(InputFormat::Flv, SessionOrigin::ReconstructedFlv);
        let mut draft = IngestDraft {
            container_header_range: Some(0..9),
            ..Default::default()
        };
        for packet in &whole.packets {
            let range = packet.byte_range.clone();
            tags.push_tag(&mut draft, &bytes.slice(range.clone()), range.start)
                .unwrap();
            let prefix = bytes.slice(..range.end + 4);
            let current = builder
                .snapshot_appended(ByteSource::from_bytes("live", prefix.clone()), &mut draft);
            let expected = AnalysisSession::from_bytes("prefix.flv", prefix, None).unwrap();
            assert_eq!(current.summary, expected.summary);
            assert_eq!(current.diagnostics, expected.diagnostics);
            assert_eq!(current.frames, expected.frames);
            for time in [i64::MIN, -1, 0, 16, 33, 65, 82, 250, i64::MAX] {
                let expected_dts = expected
                    .frames
                    .iter()
                    .min_by_key(|frame| frame.dts_ms.abs_diff(time))
                    .map(|frame| frame.id);
                let expected_arrival = expected
                    .packets
                    .iter()
                    .filter(|packet| packet.frame_id.is_some())
                    .min_by_key(|packet| packet.arrival_us.abs_diff(time.saturating_mul(1000)))
                    .and_then(|packet| packet.frame_id);
                assert_eq!(current.nearest_decode_time(time), expected_dts);
                assert_eq!(
                    current.nearest_arrival(time.saturating_mul(1000)),
                    expected_arrival
                );
            }
            for offset in 0..current.source.len() {
                assert_eq!(
                    current.anchor_at_offset(offset),
                    expected.anchor_at_offset(offset)
                );
            }
            for frame in &current.frames {
                let expected_start = expected
                    .frames
                    .range(..=frame.index)
                    .rposition(|f| f.kind == FrameKind::VideoKey && !f.is_corrupted)
                    .unwrap_or(frame.index);
                assert_eq!(current.export_start_frame(frame.index), expected_start);
                assert_eq!(
                    current.issues_for_frame(frame.id),
                    expected.issues_for_frame(frame.id)
                );
                assert_eq!(
                    current.nearest_keyframe_before(frame.id),
                    expected.nearest_keyframe_before(frame.id)
                );
                assert_eq!(
                    current.track_frames(frame.track_id),
                    expected.track_frames(frame.track_id)
                );
                assert_eq!(
                    current.track_configs(frame.track_id),
                    expected.track_configs(frame.track_id)
                );
            }
        }
    }

    #[test]
    fn append_shares_history_and_orders_repeated_pts_and_overlapping_byte_ranges() {
        let source = ByteSource::from_bytes("demo.flv", demo::build_demo_flv_bytes());
        let original = crate::ingest::flv::ingest_flv(&source).unwrap();
        let template = original
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        let track = template.track_id;
        let mut draft = IngestDraft {
            tracks: original.tracks.clone(),
            ..Default::default()
        };
        let mut builder = SessionBuilder::new(InputFormat::Flv, SessionOrigin::LiveTransport);
        for idx in 0..512 {
            let pts = (idx / 2) as i64;
            draft.frames.push(MediaFrame {
                id: FrameId(idx as u32),
                index: idx,
                dts_ms: pts,
                pts_ms: pts,
                cts_ms: 0,
                byte_range: idx..idx + 1,
                payload_range: idx..idx + 1,
                sub_units: Vec::new(),
                packet_ids: Vec::new(),
                ..template.clone()
            });
        }
        let first = builder.snapshot_appended(source.clone(), &mut draft);
        // A tag arriving later points into the published byte range and
        // carries an earlier presentation timestamp than the current tail.
        draft.frames.push(MediaFrame {
            id: FrameId(512),
            index: 512,
            dts_ms: 256,
            pts_ms: -2,
            cts_ms: -258,
            byte_range: 65..67,
            payload_range: 65..67,
            sub_units: Vec::new(),
            packet_ids: Vec::new(),
            ..template.clone()
        });
        draft.packets.push(PacketRecord {
            byte_range: 64..65,
            frame_id: None,
            ..original.packets[0].clone()
        });
        let second = builder.snapshot_appended(source.clone(), &mut draft);
        assert_eq!(second.append_base_revision(), Some(first.revision));
        assert_eq!(second.nearest_arrival(0), None);
        assert_eq!(second.nearest_decode_time(23), Some(FrameId(46)));
        assert!(std::ptr::eq(&first.frames[0], &second.frames[0]));
        assert!(std::ptr::eq(
            &first.index.regions[0],
            &second.index.regions[0]
        ));
        assert!(std::ptr::eq(
            &first.track_frames(track)[0],
            &second.track_frames(track)[0]
        ));
        assert_eq!(
            first.anchor_at_offset(64),
            Some(EntityAnchor::Frame(FrameId(64)))
        );
        assert_eq!(
            second.anchor_at_offset(64),
            Some(EntityAnchor::Packet(PacketId(0)))
        );
        assert_eq!(
            second.anchor_at_offset(65),
            Some(EntityAnchor::Frame(FrameId(65)))
        );
        assert_eq!(first.presentation_at_or_before(track, -2), None);
        assert_eq!(
            second.presentation_at_or_before(track, -1),
            Some(FrameId(512))
        );
        assert_eq!(
            second.presentation_at_or_before(TrackId(999), i64::MAX),
            None
        );
        assert_eq!(first.nearest_presentation(track, -2), Some(FrameId(0)));
        assert_eq!(second.nearest_presentation(track, -1), Some(FrameId(512)));
        assert_eq!(second.nearest_presentation(track, 23), Some(FrameId(46)));
        assert_eq!(
            second.nearest_presentation(track, i64::MAX),
            Some(FrameId(511))
        );
        assert_eq!(second.nearest_presentation(TrackId(999), 42), None);
        draft.tracks[track.0 as usize].width = Some(123);
        let third = builder.snapshot_appended(source, &mut draft);
        assert_eq!(third.append_base_revision(), None);
        assert_ne!(second.tracks, third.tracks);
        assert_eq!(second.summary, third.summary);
    }
}
