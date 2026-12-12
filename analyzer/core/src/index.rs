use std::{collections::HashMap, ops::Range};

use crate::{
    AnalysisSession, ClockDomain, DiagnosticId, DiagnosticIssue, DiagnosticSeverity, EntityAnchor,
    FrameId, FrameKind, InputFormat, PacketId, SessionSummary, SourceId, TrackId,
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
    frame_issues: HashMap<FrameId, Vec<DiagnosticId>>,
    packet_issues: HashMap<PacketId, Vec<DiagnosticId>>,
    configs: HashMap<TrackId, Vec<FrameId>>,
    clean_keys: HashMap<TrackId, Vec<FrameId>>,
    track_frames: HashMap<TrackId, Vec<FrameId>>,
    by_pts: HashMap<TrackId, Vec<FrameId>>,
    regions: Vec<Region>,
}

fn fragmented(format: InputFormat, frame: &crate::MediaFrame) -> bool {
    matches!(format, InputFormat::Pcap | InputFormat::PcapNg) && frame.packet_ids.len() > 1
}

impl SessionIndex {
    pub(crate) fn build(
        format: InputFormat,
        draft: &IngestDraft,
        issues: &[DiagnosticIssue],
    ) -> Self {
        let mut index = Self::default();
        for d in issues {
            if let Some(fid) = d.frame_id {
                index.frame_issues.entry(fid).or_default().push(d.id);
            }
            if let Some(pid) = d.packet_id {
                index.packet_issues.entry(pid).or_default().push(d.id);
            }
        }
        let mut add = |range: &Range<usize>, anchor| {
            if !range.is_empty() {
                index.regions.push(Region {
                    range: range.clone(),
                    anchor,
                    max_end: 0,
                });
            }
        };
        if let Some(header) = &draft.container_header_range {
            add(header, EntityAnchor::ContainerHeader);
        }
        for frame in &draft.frames {
            if !fragmented(format, frame) {
                add(&frame.byte_range, EntityAnchor::Frame(frame.id));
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
                index
                    .by_pts
                    .entry(frame.track_id)
                    .or_default()
                    .push(frame.id);
            }
            if frame.kind == FrameKind::Config {
                index
                    .configs
                    .entry(frame.track_id)
                    .or_default()
                    .push(frame.id);
            }
            if frame.kind == FrameKind::VideoKey && !frame.is_corrupted {
                index
                    .clean_keys
                    .entry(frame.track_id)
                    .or_default()
                    .push(frame.id);
            }
        }
        for packet in &draft.packets {
            add(&packet.byte_range, EntityAnchor::Packet(packet.id));
        }
        for sig in &draft.signaling {
            add(&sig.byte_range, EntityAnchor::Signaling(sig.id));
        }
        for ids in index.by_pts.values_mut() {
            ids.sort_by_key(|id| draft.frames[id.0 as usize].pts_ms);
        }
        index.regions.sort_by_key(|r| r.range.start);
        let mut max_end = 0;
        for r in &mut index.regions {
            max_end = max_end.max(r.range.end);
            r.max_end = max_end;
        }
        index
    }

    pub(crate) fn summary(
        &self,
        format: InputFormat,
        total_bytes: usize,
        draft: &IngestDraft,
        issues: &[DiagnosticIssue],
    ) -> SessionSummary {
        let min = draft
            .frames
            .iter()
            .map(|f| f.dts_ms)
            .min()
            .unwrap_or_default();
        let max = draft
            .frames
            .iter()
            .map(|f| f.dts_ms)
            .max()
            .unwrap_or_default();
        SessionSummary {
            format,
            total_bytes,
            duration_ms: max.saturating_sub(min),
            frame_count: draft.frames.len(),
            packet_count: draft.packets.len(),
            keyframe_count: draft
                .frames
                .iter()
                .filter(|f| f.kind == FrameKind::VideoKey)
                .count(),
            error_count: issues
                .iter()
                .filter(|i| i.severity == DiagnosticSeverity::Error)
                .count(),
            warning_count: issues
                .iter()
                .filter(|i| i.severity == DiagnosticSeverity::Warning)
                .count(),
        }
    }
}

impl AnalysisSession {
    pub fn issues_for_frame(&self, id: FrameId) -> Vec<&DiagnosticIssue> {
        self.index
            .frame_issues
            .get(&id)
            .into_iter()
            .flatten()
            .filter_map(|id| self.diagnostics.get(id.0 as usize))
            .collect()
    }

    pub fn issues_for_packet(&self, id: PacketId) -> impl Iterator<Item = &DiagnosticIssue> {
        self.index
            .packet_issues
            .get(&id)
            .into_iter()
            .flatten()
            .filter_map(|id| self.diagnostics.get(id.0 as usize))
    }

    pub fn track_configs(&self, track: TrackId) -> &[FrameId] {
        self.index.configs.get(&track).map_or(&[], Vec::as_slice)
    }

    pub fn has_frame_issue(&self, id: FrameId) -> bool {
        self.index.frame_issues.contains_key(&id)
    }

    pub fn has_packet_issue(&self, id: PacketId) -> bool {
        self.index.packet_issues.contains_key(&id)
    }

    pub fn track_frames(&self, track: TrackId) -> &[FrameId] {
        self.index
            .track_frames
            .get(&track)
            .map_or(&[], Vec::as_slice)
    }

    pub fn nearest_presentation(&self, track: TrackId, pts_ms: i64) -> Option<FrameId> {
        let ids = self.index.by_pts.get(&track)?;
        let time = |id: &FrameId| self.frames[id.0 as usize].pts_ms;
        let at = ids.partition_point(|id| time(id) < pts_ms);
        ids[at.saturating_sub(1)..(at + 1).min(ids.len())]
            .iter()
            .min_by_key(|id| time(id).abs_diff(pts_ms))
            .copied()
    }

    pub fn nearest_keyframe_before(&self, frame_id: FrameId) -> Option<FrameId> {
        let track = self.frame(frame_id)?.track_id;
        let keys = self.index.clean_keys.get(&track)?;
        let at = keys.partition_point(|id| *id <= frame_id);
        keys.get(at.checked_sub(1)?).copied()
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
        ranges[..end]
            .iter()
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
                        _ => 3,
                    },
                )
            })
            .map(|r| r.anchor)
    }
}
