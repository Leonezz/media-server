mod clocks;
mod wire;
pub use wire::{WireDirection, WireSegment};
pub(crate) mod references;

use std::{
    ops::Range,
    sync::{Arc, LazyLock},
};

use clocks::TimeIndex;
use imbl::{HashMap, OrdSet};

use crate::{
    AnalysisSession, ClockDomain, DiagnosticId, DiagnosticIssue, DiagnosticSeverity, EntityAnchor,
    FrameId, FrameKind, InputFormat, PacketId, Records, SessionSummary, SnapshotVec, SourceId,
    TrackId,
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
pub struct Navigation {
    wire: wire::WireIndex,
    pub presentation: crate::presentation::PresentationIndex,
    frame_issues: HashMap<FrameId, Vec<DiagnosticId>>,
    packet_issues: HashMap<PacketId, Vec<DiagnosticId>>,
    diagnostic_groups: Arc<[crate::DiagnosticGroup]>,
    prioritized_issues: Arc<[DiagnosticId]>,
    configs: HashMap<TrackId, SnapshotVec<FrameId>>,
    clean_keys: HashMap<TrackId, SnapshotVec<FrameId>>,
    // Additional cold decoder entry points. Keep GOP/export semantics and
    // avoid duplicating the ordinary keyframe index on every track.
    other_restarts: HashMap<TrackId, SnapshotVec<FrameId>>,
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

/// Facts contributed by the reader and track analyzers for a single record.
/// The host, not the provider, owns ordering, interval and reverse indexes.
#[derive(Clone, Copy, Debug, Default)]
pub struct RecordPolicy {
    pub decode_us: Option<i64>,
    /// Intervals cannot span a change in the source clock epoch.
    pub clock_period: Option<u64>,
    pub presentation: bool,
    pub configuration: bool,
    pub recovered_key: Option<FrameId>,
    pub fragmented: bool,
}
impl Navigation {
    pub fn region_anchor(&self, index: usize) -> Option<&EntityAnchor> {
        self.regions.get(index).map(|r| &r.anchor)
    }

    pub fn configurations(&self, track: TrackId) -> Option<&SnapshotVec<FrameId>> {
        self.configs.get(&track)
    }
    /// Extend a persistent prefix without modifying an already published view.
    pub fn link<C>(
        has_packet_arrivals: bool,
        draft: &Records<C>,
        base: Option<&AnalysisSession>,
        observer: &mut dyn crate::IndexObserver,
        mut observe: impl FnMut(
            &mut crate::presentation::PresentationIndex,
            &crate::MediaFrame,
        ) -> crate::AnalyzerResult<RecordPolicy>,
    ) -> crate::AnalyzerResult<Self> {
        let mut index = base.map(|s| s.navigation().clone()).unwrap_or_default();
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

            let policy = observe(&mut index.presentation, frame)?;
            // A reordered partner can already have a standalone timestamp
            // in an earlier snapshot. Only edit this version of the index.
            if let Some(pair) = index.presentation.field_pair(frame.id)
                && pair.first() == frame.id
            {
                let other = &draft.frames[pair.second().0 as usize];
                index
                    .by_pts
                    .remove(&(other.track_id, other.pts_ms, other.id));
            }
            if let Some(header) = policy.recovered_key {
                index
                    .clean_keys
                    .entry(frame.track_id)
                    .or_default()
                    .push(header);
            }
            if !policy.fragmented {
                add(&frame.byte_range, EntityAnchor::Frame(frame.id));
            }
            if let Some(dts_us) = policy.decode_us {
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
            if policy.presentation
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

            if policy.configuration {
                index
                    .configs
                    .entry(frame.track_id)
                    .or_default()
                    .push(frame.id);
            }
            if matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta) {
                index.track_gop.entry(frame.track_id).or_default().observe(
                    frame.kind,
                    policy.decode_us.map(|_| frame.dts_ms),
                    policy.clock_period,
                );
            }
            if frame.kind == FrameKind::VideoKey {
                index.keys += 1;
            }
            if index.presentation.restart(frame.id) == crate::presentation::Restart::Candidate {
                let entries = match frame.kind {
                    FrameKind::VideoKey => &mut index.clean_keys,
                    FrameKind::VideoDelta => &mut index.other_restarts,
                    _ => continue,
                };
                entries.entry(frame.track_id).or_default().push(frame.id);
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
            // A captured wire record has local wire offsets, never source offsets.
            if let Some(record) = &event.wire {
                index.wire.append(event.id, record);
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
    pub fn append_issues<'a>(&mut self, issues: impl Iterator<Item = &'a DiagnosticIssue>) {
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

    /// Publish the reader's grouping and priority order for this revision.
    pub fn set_diagnostic_groups(&mut self, groups: Vec<crate::DiagnosticGroup>) {
        let prioritized: Vec<DiagnosticId> = groups
            .iter()
            .flat_map(|group| group.issue_ids.iter().copied())
            .collect();
        self.diagnostic_groups = Arc::from(groups);
        self.prioritized_issues = Arc::from(prioritized);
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

    pub fn summary<C>(
        &self,
        format: InputFormat,
        total_bytes: usize,
        draft: &Records<C>,
        duration_ms: Option<i64>,
        presentation_only: bool,
    ) -> SessionSummary {
        let duration_ms = duration_ms.unwrap_or_else(|| {
            if presentation_only {
                let mut bounds: Option<(i64, i64)> = None;
                for &(_, pts, _) in &self.by_pts {
                    bounds = Some(match bounds {
                        Some((min, max)) => (min.min(pts), max.max(pts)),
                        None => (pts, pts),
                    });
                }
                bounds.map_or(0, |(first, last)| last.saturating_sub(first))
            } else {
                self.by_dts.span() / 1000
            }
        });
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
        self.navigation().by_dts.nearest(dts_us, kind)
    }

    pub fn decode_time_us(&self, id: FrameId) -> Option<i64> {
        self.queries().decode_time_us(self, id)
    }

    /// A source timestamp is only a PTS when its format supplies a
    /// presentation clock and the converted value fits in microseconds.
    pub fn presentation_time_us(&self, id: FrameId) -> Option<i64> {
        let time = self.frame_time(id)?;
        if !self.format.has_pts(Some(&time)) {
            return None;
        }
        time.checked_micros()
    }

    /// Packet links are in reassembly order. The first packet to arrive may
    /// be a later fragment, and file demuxers can use synthetic packet times.
    pub fn earliest_arrival_us(&self, id: FrameId) -> Option<i64> {
        if !self.has_packet_arrivals {
            return None;
        }
        self.frame(id)?
            .packet_ids
            .iter()
            .filter_map(|&packet| self.packet(packet).map(|p| p.arrival_us))
            .min()
    }

    pub fn has_decode_clock(&self) -> bool {
        self.queries().has_decode_clock()
    }

    pub fn nearest_arrival_match(
        &self,
        us: i64,
        kind: Option<FrameKind>,
    ) -> Option<(PacketId, FrameId)> {
        self.navigation().by_arrival.nearest(us, kind)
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
        self.navigation()
            .frame_issues
            .get(&id)
            .into_iter()
            .flatten()
            .filter_map(|id| self.diagnostics.get(id.0 as usize))
    }

    pub fn issues_for_packet(&self, id: PacketId) -> impl Iterator<Item = &DiagnosticIssue> {
        self.navigation()
            .packet_issues
            .get(&id)
            .into_iter()
            .flatten()
            .filter_map(|id| self.diagnostics.get(id.0 as usize))
    }

    pub fn track_configs(&self, track: TrackId) -> &SnapshotVec<FrameId> {
        self.navigation().configs.get(&track).unwrap_or(&NO_FRAMES)
    }

    pub fn track_gop_stats(&self, id: TrackId) -> Option<crate::TrackGopStats> {
        let tracker = self.navigation().track_gop.get(&id)?;
        (tracker.keyframe_count > 0).then(|| tracker.stats())
    }

    pub fn has_frame_issue(&self, id: FrameId) -> bool {
        self.navigation().frame_issues.contains_key(&id)
    }

    pub fn has_actionable_frame_issue(&self, id: FrameId) -> bool {
        self.frame_severity(id)
            .is_some_and(|severity| severity != DiagnosticSeverity::Info)
    }

    pub fn diagnostic_groups(&self) -> &[crate::DiagnosticGroup] {
        &self.navigation().diagnostic_groups
    }

    pub fn prioritized_diagnostics(&self) -> &[DiagnosticId] {
        &self.navigation().prioritized_issues
    }

    pub fn has_packet_issue(&self, id: PacketId) -> bool {
        self.navigation().packet_issues.contains_key(&id)
    }

    /// Interpreted audio and video samples, excluding configuration and
    /// opaque source records that remain available for byte inspection.
    pub fn indexed_samples(&self, track: TrackId) -> usize {
        self.navigation()
            .indexed_samples
            .get(&track)
            .copied()
            .unwrap_or(0)
    }

    pub fn track_frames(&self, track: TrackId) -> &SnapshotVec<FrameId> {
        self.navigation()
            .track_frames
            .get(&track)
            .unwrap_or(&NO_FRAMES)
    }

    /// Indexed, undamaged random-access candidates in source order. Their
    /// presence does not imply that the picture decoder can render them.
    pub fn clean_keyframes(&self, track: TrackId) -> &SnapshotVec<FrameId> {
        self.navigation()
            .clean_keys
            .get(&track)
            .unwrap_or(&NO_FRAMES)
    }

    /// Last media frame starting at or before this presentation instant.
    /// Do not choose a closer future frame across a timestamp gap.
    pub fn presentation_at_or_before(&self, track: TrackId, pts_ms: i64) -> Option<FrameId> {
        self.navigation()
            .by_pts
            .get_prev(&(track, pts_ms, FrameId(u32::MAX)))
            .filter(|(id, _, _)| *id == track)
            .map(|(_, _, frame)| *frame)
    }

    pub fn presentation_at_or_after(&self, track: TrackId, pts_ms: i64) -> Option<FrameId> {
        self.navigation()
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
        let pts = &self.navigation().by_pts;
        pts.get_prev(&key)
            .into_iter()
            .chain(pts.get_next(&key))
            .filter(|(t, _, _)| *t == track)
            .min_by_key(|(_, ts, id)| {
                let distance = ts.abs_diff(pts_ms);
                self.presentation_companion(*id)
                    .map(|other| other.record())
                    .filter(|&other| {
                        self.presentation_time_us(other).is_some()
                            && self
                                .frame_time(other)
                                .zip(self.frame_time(*id))
                                .is_some_and(|(a, b)| a.domain == b.domain)
                    })
                    .and_then(|other| self.frame(other))
                    .map_or(distance, |second| {
                        distance.min(second.pts_ms.abs_diff(pts_ms))
                    })
            })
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
        let from = self
            .presentation()
            .presentation_owner(self.frame(from)?)
            .unwrap_or(from);
        let frame = self.frame(from)?;
        let track = frame.track_id;
        let key = (track, frame.pts_ms, from);
        let n = delta.unsigned_abs().checked_sub(1)?;
        let ids = &self.navigation().by_pts;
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
        Self::latest_entry(self.navigation().clean_keys.get(&track), frame_id)
    }

    /// Last candidate for a cold replay on this track, including the record
    /// itself. A provider may establish all required state without producing
    /// a keyframe. Replay must still verify configuration and continuity.
    pub fn nearest_restart_before(&self, frame_id: FrameId) -> Option<FrameId> {
        let track = self.frame(frame_id)?.track_id;
        let index = self.navigation();
        Self::latest_entry(index.clean_keys.get(&track), frame_id).max(Self::latest_entry(
            index.other_restarts.get(&track),
            frame_id,
        ))
    }

    fn latest_entry(entries: Option<&SnapshotVec<FrameId>>, frame_id: FrameId) -> Option<FrameId> {
        let entries = entries?;
        let at = entries.partition_point(|id| *id <= frame_id);
        entries.get(at.checked_sub(1)?).copied()
    }

    /// Independent recovery point on this exact track, strictly after the
    /// damaged access unit. A clean index entry is not a decoder success.
    pub fn next_clean_keyframe(&self, frame_id: FrameId) -> Option<FrameId> {
        let track = self.frame(frame_id)?.track_id;
        let keys = self.navigation().clean_keys.get(&track)?;
        keys.get(keys.partition_point(|id| *id <= frame_id))
            .copied()
    }

    /// For exporters that support alignment, even an audio mark rewinds to
    /// the latest clean video keyframe in capture order. Preview and export
    /// share the same policy, independent of keyframe navigation.
    pub fn export_start_frame(&self, start: usize) -> usize {
        if self
            .queries()
            .exporter()
            .is_some_and(|exporter| !exporter.supports_keyframe_alignment())
        {
            return start;
        }
        self.navigation()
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
        self.frame_times
            .get(&id)
            .copied()
            .or_else(|| self.queries().frame_time(self, id))
    }

    /// A fragmented access unit owns exactly its packets. Concurrent streams and link-layer
    /// headers between them are outside its provenance, even when inside the bounding range.
    pub fn frame_spans(&self, id: FrameId) -> impl Iterator<Item = SourceSpan> + '_ {
        self.frame(id)
            .into_iter()
            .flat_map(move |frame| {
                let parts = self.queries().frame_fragments(id);
                let (whole, packets) = if parts.is_some() {
                    (None, &[][..])
                } else if self.queries().fragmented(frame) {
                    (None, frame.packet_ids.as_slice())
                } else {
                    (Some(frame.byte_range.clone()), &[][..])
                };
                parts
                    .unwrap_or_default()
                    .iter()
                    .cloned()
                    .chain(whole)
                    .chain(
                        packets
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

    /// Expected back-pointer at an exact record boundary, including EOF
    /// where there may be no pointer bytes left to select.
    pub fn expected_backlink(&self, start: usize) -> Option<usize> {
        self.queries().backlink_width()?;
        if self
            .container_header_range
            .as_ref()
            .is_some_and(|header| header.end == start)
        {
            return Some(0);
        }
        let n = self.packets.partition_point(|p| p.byte_range.end <= start);
        self.packets
            .get(n.checked_sub(1)?)
            .filter(|p| p.byte_range.end == start && self.queries().backlink_packet(p))
            .map(|p| p.byte_range.len())
    }

    /// Bound unknown runs independently of file size. Only recognize a
    /// back-pointer at a known boundary, even if EOF cuts it short.
    pub fn source_gap(&self, offset: usize) -> Option<(Range<usize>, Option<usize>)> {
        const PAGE: usize = 4096;
        if offset >= self.source.len() {
            return None;
        }
        let regions = &self.navigation().regions;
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
        if let Some(width) = self.queries().backlink_width()
            && let Some(expected) = self.expected_backlink(start)
        {
            let available = width.min(end - start);
            if offset - start < available {
                return Some((start..start + available, Some(expected)));
            }
            start += available;
        }
        start += (offset - start) / PAGE * PAGE;
        Some((start..end.min(start.saturating_add(PAGE)), None))
    }

    /// Samples in storage order, independent of decode order and track interleaving.
    pub fn frames_in_bytes(&self, range: Range<usize>) -> impl Iterator<Item = &crate::MediaFrame> {
        let regions = &self.navigation().regions;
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
        let ranges = &self.navigation().regions;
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
