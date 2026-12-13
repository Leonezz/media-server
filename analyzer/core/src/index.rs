pub(crate) mod parameters;
pub(crate) mod references;

use std::{ops::Range, sync::LazyLock};

use imbl::{HashMap, OrdMap, OrdSet};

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

impl FrameTime {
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
pub(crate) struct SessionIndex {
    parameters: HashMap<TrackId, parameters::ParameterTimeline>,
    pub(crate) references: references::ReferenceIndex,
    frame_issues: HashMap<FrameId, Vec<DiagnosticId>>,
    packet_issues: HashMap<PacketId, Vec<DiagnosticId>>,
    configs: HashMap<TrackId, SnapshotVec<FrameId>>,
    clean_keys: HashMap<TrackId, SnapshotVec<FrameId>>,
    track_frames: HashMap<TrackId, SnapshotVec<FrameId>>,
    // DTS order can differ from presentation order. Include the ID for equal PTS.
    by_pts: OrdSet<(TrackId, i64, FrameId)>,
    regions: SnapshotVec<Region>,
    // Keep a video frame addressable when config/audio has exactly the same DTS.
    by_dts: TimeIndex<FrameId>,
    by_arrival: TimeIndex<PacketId>,
    keys: usize,
    errors: usize,
    warnings: usize,
}

static NO_FRAMES: LazyLock<SnapshotVec<FrameId>> = LazyLock::new(SnapshotVec::default);

fn fragmented(format: InputFormat, frame: &crate::MediaFrame) -> bool {
    matches!(format, InputFormat::Pcap | InputFormat::PcapNg) && frame.packet_ids.len() > 1
}

impl SessionIndex {
    /// The same path builds a recording from scratch or extends a frozen live index.
    pub(crate) fn build_media(
        format: InputFormat,
        source: &crate::ByteSource,
        draft: &IngestDraft,
        base: Option<&AnalysisSession>,
    ) -> Self {
        let mut index = base.map(|s| s.index.clone()).unwrap_or_default();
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
            index
                .by_dts
                .entry(frame.kind)
                .or_default()
                .entry(frame.dts_ms)
                .or_insert(frame.id);
            index
                .track_frames
                .entry(frame.track_id)
                .or_default()
                .push(frame.id);
            if matches!(
                frame.kind,
                FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
            ) {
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
                index
                    .configs
                    .entry(frame.track_id)
                    .or_default()
                    .push(frame.id);
            }
            if frame.kind == FrameKind::VideoKey {
                index.keys += 1;
                if !frame.is_corrupted {
                    index
                        .clean_keys
                        .entry(frame.track_id)
                        .or_default()
                        .push(frame.id);
                }
            }
        }
        for packet in draft.packets.range(base.map_or(0, |s| s.packets.len())..) {
            // Only linked packets participate in A/B frame synchronization.
            if let Some(frame) = packet
                .frame_id
                .and_then(|id| draft.frames.get(id.0 as usize))
            {
                index
                    .by_arrival
                    .entry(frame.kind)
                    .or_default()
                    .entry(packet.arrival_us)
                    .or_insert(packet.id);
            }
            add(&packet.byte_range, EntityAnchor::Packet(packet.id));
        }
        for event in draft
            .transport
            .range(base.map_or(0, |s| s.transport.len())..)
        {
            // A captured HTTP message has local wire offsets, never source offsets.
            if event.http.is_none() {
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
        index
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
                DiagnosticSeverity::Info => {}
            }
        }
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
        let first = self
            .by_dts
            .values()
            .filter_map(|m| m.get_min().map(|p| p.0))
            .min();
        let last = self
            .by_dts
            .values()
            .filter_map(|m| m.get_max().map(|p| p.0))
            .max();
        let duration_ms = first
            .zip(last)
            .map_or(0, |(min, max)| max.saturating_sub(min));
        SessionSummary {
            format,
            total_bytes,
            duration_ms,
            frame_count: draft.frames.len(),
            packet_count: draft.packets.len(),
            keyframe_count: self.keys,
            error_count: self.errors,
            warning_count: self.warnings,
        }
    }
}

type TimeIndex<T> = HashMap<FrameKind, OrdMap<i64, T>>;

// Match the first entity in capture order in case of tied distances, including
// equal timestamps and clock rollbacks. IDs are assigned in capture order.
fn nearest<T: Ord + Copy>(
    index: &TimeIndex<T>,
    timestamp: i64,
    kind: Option<FrameKind>,
) -> Option<T> {
    use FrameKind::{VideoDelta, VideoKey};
    index
        .iter()
        .filter(|&(candidate, _)| match kind {
            Some(VideoKey | VideoDelta) => matches!(candidate, VideoKey | VideoDelta),
            Some(wanted) => *candidate == wanted,
            None => true,
        })
        .flat_map(|(_, times)| {
            times
                .get_prev(&timestamp)
                .into_iter()
                .chain(times.get_next(&timestamp))
        })
        .min_by_key(|&(time, id)| (time.abs_diff(timestamp), *id))
        .map(|(_, id)| *id)
}

impl AnalysisSession {
    pub fn nearest_decode_time(&self, dts_ms: i64) -> Option<FrameId> {
        self.nearest_decode_time_for(dts_ms, None)
    }

    /// Match within a media kind for A/B comparisons. Keyframes and delta
    /// pictures form one video stream, independent of each stream's GOP layout.
    pub fn nearest_decode_time_for(&self, dts_ms: i64, kind: Option<FrameKind>) -> Option<FrameId> {
        nearest(&self.index.by_dts, dts_ms, kind)
    }

    pub fn nearest_arrival_packet(
        &self,
        arrival_us: i64,
        kind: Option<FrameKind>,
    ) -> Option<&crate::PacketRecord> {
        self.packet(nearest(&self.index.by_arrival, arrival_us, kind)?)
    }

    pub fn nearest_arrival(&self, arrival_us: i64) -> Option<FrameId> {
        self.nearest_arrival_packet(arrival_us, None)?.frame_id
    }

    pub fn issues_for_frame(&self, id: FrameId) -> Vec<&DiagnosticIssue> {
        self.frame_diagnostics(id).collect()
    }

    /// The most severe reported issue. Bitstream corruption is tracked separately.
    pub fn frame_severity(&self, id: FrameId) -> Option<DiagnosticSeverity> {
        self.frame_diagnostics(id).map(|issue| issue.severity).min()
    }

    fn frame_diagnostics(&self, id: FrameId) -> impl Iterator<Item = &DiagnosticIssue> {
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

    pub fn has_frame_issue(&self, id: FrameId) -> bool {
        self.index.frame_issues.contains_key(&id)
    }

    pub fn has_packet_issue(&self, id: PacketId) -> bool {
        self.index.packet_issues.contains_key(&id)
    }

    pub fn track_frames(&self, track: TrackId) -> &SnapshotVec<FrameId> {
        self.index.track_frames.get(&track).unwrap_or(&NO_FRAMES)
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

    pub fn nearest_keyframe_before(&self, frame_id: FrameId) -> Option<FrameId> {
        let track = self.frame(frame_id)?.track_id;
        let keys = self.index.clean_keys.get(&track)?;
        let at = keys.partition_point(|id| *id <= frame_id);
        keys.get(at.checked_sub(1)?).copied()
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
