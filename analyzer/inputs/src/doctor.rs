use std::{
    cmp::{Ordering, Reverse},
    collections::{BTreeMap, BinaryHeap, HashMap},
};

use analyzer_core::{
    DiagnosticEvidence, DiagnosticGroup, DiagnosticIssue, DiagnosticOccurrence, DiagnosticSeverity,
    format_duration_range_ms,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorConfig {
    pub pts_gap_ms: i64,
    pub av_drift_ms: i64,
}

impl Default for DoctorConfig {
    fn default() -> Self {
        Self {
            pts_gap_ms: 250,
            av_drift_ms: 150,
        }
    }
}

use crate::{
    ByteSource, ClockDomain, FrameTime, InputFormat, PictureReferences, SessionOrigin,
    index::SessionIndex,
    ingest::ContainerConfigs,
    model::{
        DiagnosticId, FrameId, FrameKind, MediaFrame, MediaTrack, PacketId, PacketRecord, TrackId,
        TrackKind,
    },
    presentation::Restart,
};

const VIDEO_REORDER_CAPACITY: usize = 32;
const AUDIO_REORDER_CAPACITY: usize = 1;

#[inline]
fn us_to_measured_ms(us: i64) -> i64 {
    if us > 0 {
        us.saturating_sub(1) / 1000 + 1
    } else {
        us / 1000
    }
}

fn issue_location(frame_id: Option<FrameId>, packet_id: Option<PacketId>) -> String {
    match (frame_id, packet_id) {
        (Some(frame), _) => format!("frame #{}", frame.0),
        (None, Some(packet)) => format!("packet #{}", packet.0),
        (None, None) => "session".to_owned(),
    }
}

fn describe_group(
    code: &str,
    count: usize,
    min_measured_ms: Option<i64>,
    max_measured_ms: Option<i64>,
    threshold_ms: Option<i64>,
    worst: &DiagnosticIssue,
) -> (String, String) {
    if count <= 1 {
        return (worst.title.clone(), worst.detail.clone());
    }
    let worst_loc = issue_location(worst.frame_id, worst.packet_id);
    let range = format_duration_range_ms(min_measured_ms, max_measured_ms);
    match code {
        "CORRUPTED_FRAME" => (
            format!("{count} corrupted frames"),
            format!("{count} frames failed syntax or payload checks (worst at {worst_loc})."),
        ),
        "DTS_ROLLBACK" => {
            let title = format!("{count} DTS rollbacks");
            let summary = match (range, max_measured_ms) {
                (Some(range), Some(max)) => format!(
                    "{count} non-monotonic decoding timestamp rollbacks ({range}; worst {max} ms at {worst_loc})."
                ),
                _ => format!(
                    "{count} non-monotonic decoding timestamp rollbacks (worst at {worst_loc})."
                ),
            };
            (title, summary)
        }
        "PTS_DISCONTINUITY" => {
            let title = format!("{count} PTS discontinuities");
            let summary = match (range, max_measured_ms, threshold_ms) {
                (Some(range), Some(max), Some(threshold)) => format!(
                    "{count} presentation timestamp gaps exceed {threshold} ms ({range}; worst {max} ms at {worst_loc})."
                ),
                (Some(range), Some(max), None) => format!(
                    "{count} presentation timestamp gaps ({range}; worst {max} ms at {worst_loc})."
                ),
                _ => format!("{count} presentation timestamp gaps (worst at {worst_loc})."),
            };
            (title, summary)
        }
        "MISSING_DECODER_CONFIG" => (
            format!("{count} frames missing decoder config or keyframe"),
            format!(
                "{count} inter frames appeared before a sequence header or keyframe (worst at {worst_loc})."
            ),
        ),
        "MISSING_REFERENCE" => (
            format!("{count} frames missing reference pictures"),
            format!(
                "{count} pictures have unresolved active reference candidates (worst at {worst_loc})."
            ),
        ),
        "AV_SYNC_DRIFT" => {
            let title = format!("{count} initial A/V PTS offsets");
            let summary = match (range, max_measured_ms, threshold_ms) {
                (Some(range), Some(max), Some(threshold)) => format!(
                    "{count} initial A/V PTS offsets exceed {threshold} ms ({range}; worst {max} ms at {worst_loc})."
                ),
                _ => format!("{count} initial A/V PTS offsets (worst at {worst_loc})."),
            };
            (title, summary)
        }
        "RTP_SEQ_GAP" => (
            format!("{count} RTP sequence gaps"),
            format!("{count} RTP packet-loss gaps detected (worst at {worst_loc})."),
        ),
        "RTP_OUT_OF_ORDER" => (
            format!("{count} out-of-order RTP packets"),
            format!(
                "{count} RTP packets arrived behind the latest sequence number (worst at {worst_loc})."
            ),
        ),
        "RTP_DUP_SEQ" => (
            format!("{count} duplicate RTP packets"),
            format!(
                "{count} RTP packets repeated an already seen sequence number (worst at {worst_loc})."
            ),
        ),
        _ => {
            let title = format!("{count}× {}", worst.title);
            let mut summary = format!("{count} occurrences of {code} (worst at {worst_loc})");
            if let Some(range) = range {
                summary.push_str(&format!("; measured {range}"));
            }
            if let Some(threshold) = threshold_ms {
                summary.push_str(&format!("; threshold {threshold} ms"));
            }
            summary.push('.');
            (title, summary)
        }
    }
}

/// Group diagnostics by `(code, track_id)`, ordered strictly by highest
/// severity (`Error > Warning > Info`), then count descending, then earliest
/// occurrence.
pub fn group_diagnostics<'a>(
    diagnostics: impl IntoIterator<Item = &'a DiagnosticIssue>,
    resolve_track: impl Fn(FrameId) -> Option<TrackId>,
) -> Vec<DiagnosticGroup> {
    group_diagnostics_inner(diagnostics, resolve_track, |_| None)
}

/// Group a scoped or extended report using the original track and RTP
/// packet identities, even for findings with no media-frame link.
pub fn group_diagnostics_for_records<'a>(
    diagnostics: impl IntoIterator<Item = &'a DiagnosticIssue>,
    frames: &crate::SnapshotVec<MediaFrame>,
    packets: &crate::SnapshotVec<PacketRecord>,
) -> Vec<DiagnosticGroup> {
    group_diagnostics_inner(
        diagnostics,
        |fid| frames.get(fid.0 as usize).map(|f| f.track_id),
        |pid| {
            packets
                .get(pid.0 as usize)
                .filter(|p| p.protocol.starts_with("RTP"))
                .map(|p| p.protocol.as_str())
        },
    )
}

fn group_diagnostics_inner<'a, 'b>(
    diagnostics: impl IntoIterator<Item = &'a DiagnosticIssue>,
    resolve_track: impl Fn(FrameId) -> Option<TrackId>,
    resolve_stream: impl Fn(PacketId) -> Option<&'b str>,
) -> Vec<DiagnosticGroup> {
    struct Accumulator<'a> {
        severity: DiagnosticSeverity,
        min_measured_ms: Option<i64>,
        max_measured_ms: Option<i64>,
        threshold_ms: Option<i64>,
        worst: &'a DiagnosticIssue,
        issue_ids: Vec<DiagnosticId>,
        timestamps_ms: Vec<i64>,
        occurrences: Vec<DiagnosticOccurrence>,
    }

    let mut grouped: BTreeMap<(&'a str, Option<TrackId>, Option<&'b str>), Accumulator<'a>> =
        BTreeMap::new();
    for issue in diagnostics {
        // Key RTP packet diagnostics by the same protocol stream identity used
        // in StreamDoctor::push_packets so linked and unlinked packets from one
        // stream stay together and distinct unlinked RTP streams stay separate.
        let stream_label = if issue.code.starts_with("RTP_") {
            issue.packet_id.and_then(&resolve_stream)
        } else {
            None
        };
        let track_id = if stream_label.is_some() {
            None
        } else {
            issue.frame_id.and_then(&resolve_track)
        };
        let entry = grouped
            .entry((issue.code.as_str(), track_id, stream_label))
            .or_insert_with(|| Accumulator {
                severity: issue.severity,
                min_measured_ms: None,
                max_measured_ms: None,
                threshold_ms: None,
                worst: issue,
                issue_ids: Vec::new(),
                timestamps_ms: Vec::new(),
                occurrences: Vec::new(),
            });
        // DiagnosticSeverity derives Ord as Error < Warning < Info, so min() is highest severity.
        entry.severity = entry.severity.min(issue.severity);
        if let Some(measured) = issue.measured_ms {
            entry.min_measured_ms =
                Some(entry.min_measured_ms.map_or(measured, |m| m.min(measured)));
            entry.max_measured_ms =
                Some(entry.max_measured_ms.map_or(measured, |m| m.max(measured)));
        }
        if entry.threshold_ms.is_none() {
            entry.threshold_ms = issue.threshold_ms;
        }
        if (
            issue.severity,
            std::cmp::Reverse(issue.measured_ms),
            issue.id,
        ) < (
            entry.worst.severity,
            std::cmp::Reverse(entry.worst.measured_ms),
            entry.worst.id,
        ) {
            entry.worst = issue;
        }
        entry.issue_ids.push(issue.id);
        if let Some(ts) = issue.timestamp_ms {
            entry.timestamps_ms.push(ts);
        }
        entry.occurrences.push(DiagnosticOccurrence {
            issue_id: issue.id,
            frame_id: issue.frame_id,
            packet_id: issue.packet_id,
            timestamp_ms: issue.timestamp_ms,
            measured_ms: issue.measured_ms,
        });
    }

    let mut groups: Vec<DiagnosticGroup> = grouped
        .into_iter()
        .map(|((code, track_id, stream_label), acc)| {
            let count = acc.issue_ids.len();
            let threshold_ms = acc.worst.threshold_ms.or(acc.threshold_ms);
            let (title, summary) = describe_group(
                code,
                count,
                acc.min_measured_ms,
                acc.max_measured_ms,
                threshold_ms,
                acc.worst,
            );
            DiagnosticGroup {
                code: code.to_owned(),
                severity: acc.severity,
                track_id,
                stream_label: stream_label.map(str::to_owned),
                count,
                title,
                summary,
                min_measured_ms: acc.min_measured_ms,
                max_measured_ms: acc.max_measured_ms,
                threshold_ms,
                worst_issue_id: acc.worst.id,
                worst_frame_id: acc.worst.frame_id,
                worst_packet_id: acc.worst.packet_id,
                worst_timestamp_ms: acc.worst.timestamp_ms,
                issue_ids: acc.issue_ids,
                timestamps_ms: acc.timestamps_ms,
                occurrences: acc.occurrences,
            }
        })
        .collect();

    groups.sort_by_key(|g| {
        (
            g.severity,
            std::cmp::Reverse(g.count),
            g.issue_ids.first().copied(),
        )
    });
    groups
}

pub(crate) struct DoctorContext<'a> {
    pub(crate) origin: SessionOrigin,
    pub(crate) format: InputFormat,
    pub(crate) source: &'a ByteSource,
    pub(crate) index: &'a SessionIndex,
    pub(crate) containers: &'a ContainerConfigs,
    pub(crate) frame_times: &'a imbl::HashMap<FrameId, FrameTime>,
}

struct FrameTiming {
    dts_us: i64,
    pts_us: Option<i64>,
    duration_us: Option<i64>,
    discontinuity_sequence: Option<u64>,
    local_clock: bool,
}

fn resolve_timing(frame: &MediaFrame, context: Option<&DoctorContext<'_>>) -> FrameTiming {
    if let Some(ctx) = context {
        if let Some(record) = ctx.containers.mp4.frames.get(&frame.id) {
            return FrameTiming {
                dts_us: i64::try_from(record.dts_ns / 1000).unwrap_or(i64::MAX),
                pts_us: ctx
                    .containers
                    .mp4
                    .presentation_ns(frame.id, record)
                    .and_then(|ns| i64::try_from(ns / 1000).ok()),
                // A missing picture can leave a long distance to the
                // next CTS. The projected duration may shorten the expected
                // cadence at an edit boundary, but must not erase a gap.
                duration_us: record
                    .duration_us()
                    .zip(ctx.containers.mp4.duration_us(frame.id, record))
                    .map(|(nominal, presented)| nominal.min(presented))
                    .and_then(|us| i64::try_from(us).ok())
                    .filter(|&us| us > 0),
                discontinuity_sequence: record.discontinuity_sequence,
                local_clock: false,
            };
        }
        let frame_time = ctx.frame_times.get(&frame.id).copied();
        let pts_us =
            frame_time.map_or_else(|| frame.pts_ms.saturating_mul(1000), FrameTime::micros);
        let dts_us = if frame.kind == FrameKind::Audio && ctx.format == crate::formats::FLV {
            pts_us
        } else {
            frame.dts_ms.saturating_mul(1000)
        };
        let local_clock =
            frame_time.is_some_and(|t| matches!(t.domain, ClockDomain::RtpClock { .. }));
        let duration_us = if frame.kind == FrameKind::Audio {
            ctx.index
                .audio_duration_us(ctx.source, ctx.format, ctx.containers, frame)
                .and_then(|us| i64::try_from(us).ok())
                .filter(|&us| us > 0)
        } else {
            frame
                .duration_ms
                .filter(|&ms| ms > 0)
                .map(|ms| ms.saturating_mul(1000))
        };
        return FrameTiming {
            dts_us,
            pts_us: Some(pts_us),
            duration_us,
            discontinuity_sequence: None,
            local_clock,
        };
    }

    FrameTiming {
        dts_us: frame.dts_ms.saturating_mul(1000),
        pts_us: Some(frame.pts_ms.saturating_mul(1000)),
        duration_us: frame
            .duration_ms
            .filter(|&ms| ms > 0)
            .map(|ms| ms.saturating_mul(1000)),
        discontinuity_sequence: None,
        local_clock: false,
    }
}

fn format_us(us: i64) -> String {
    if us % 1000 == 0 {
        format!("{}ms", us / 1000)
    } else {
        format!(
            "{}{}.{:03}ms",
            if us < 0 { "-" } else { "" },
            us.unsigned_abs() / 1000,
            us.unsigned_abs() % 1000
        )
    }
}

#[derive(Debug, Clone, Copy)]
struct ReorderEntry {
    clock_period: Option<u64>,
    pts_us: i64,
    pts_ms: i64,
    duration_us: Option<i64>,
    frame_id: FrameId,
    frame_index: usize,
    packet_id: Option<PacketId>,
    decode_seq: u64,
    local_clock: bool,
}

impl ReorderEntry {
    #[inline]
    fn end_us(self) -> i128 {
        i128::from(self.pts_us) + i128::from(self.duration_us.unwrap_or(0))
    }
}

impl PartialEq for ReorderEntry {
    fn eq(&self, other: &Self) -> bool {
        (self.pts_us, self.decode_seq) == (other.pts_us, other.decode_seq)
    }
}

impl Eq for ReorderEntry {}

impl PartialOrd for ReorderEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ReorderEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.pts_us, self.decode_seq).cmp(&(other.pts_us, other.decode_seq))
    }
}

/// State is scoped to one capture, with independent clocks and prediction chains per track.
#[derive(Debug)]
struct TrackState {
    kind: TrackKind,
    clock_period: Option<Option<u64>>,
    last_dts: Option<(FrameId, i64)>,
    seen_anchor: bool,
    broken_gop: bool,
    first_unanchored_delta: Option<(FrameId, usize, Option<PacketId>, Option<i64>)>,
    reorder_buf: BinaryHeap<Reverse<ReorderEntry>>,
    last_presented: Option<ReorderEntry>,
    max_presented_pts_us: Option<i64>,
}

impl Default for TrackState {
    fn default() -> Self {
        Self {
            kind: TrackKind::Video,
            clock_period: None,
            last_dts: None,
            seen_anchor: false,
            broken_gop: false,
            first_unanchored_delta: None,
            reorder_buf: BinaryHeap::new(),
            last_presented: None,
            max_presented_pts_us: None,
        }
    }
}

impl TrackState {
    #[inline]
    fn reorder_capacity(&self) -> usize {
        if self.kind == TrackKind::Audio {
            AUDIO_REORDER_CAPACITY
        } else {
            VIDEO_REORDER_CAPACITY
        }
    }
}

#[derive(Debug, Default)]
struct PeriodSyncState {
    video_track: Option<TrackId>,
    audio_track: Option<TrackId>,
    first_video_pts_us: Option<i64>,
    first_audio_pts_us: Option<i64>,
    checked_sync: bool,
}

#[derive(Debug, Default)]
pub struct StreamDoctor {
    tracks: BTreeMap<TrackId, TrackState>,
    last_seq_by_stream: HashMap<String, u16>,
    sync_periods: BTreeMap<Option<u64>, PeriodSyncState>,
    next_decode_seq: u64,
}

impl StreamDoctor {
    pub fn analyze(
        tracks: &[MediaTrack],
        frames: &mut [MediaFrame],
        config: &DoctorConfig,
    ) -> Vec<DiagnosticIssue> {
        let mut issues = Vec::new();
        let mut doctor = Self::default();
        doctor.push_frames(tracks, frames, config, &mut issues);
        doctor.finish(config, &mut issues);
        issues
    }

    pub fn analyze_packets(packets: &[PacketRecord]) -> Vec<DiagnosticIssue> {
        let mut issues = Vec::new();
        Self::default().push_packets(packets, &mut issues);
        issues
    }

    pub fn finish(&mut self, config: &DoctorConfig, issues: &mut Vec<DiagnosticIssue>) {
        let track_ids: Vec<_> = self.tracks.keys().copied().collect();
        for track_id in track_ids {
            self.flush_track(track_id, config, issues);
            if let Some(state) = self.tracks.get_mut(&track_id)
                && !state.seen_anchor
                && let Some((fid, idx, pid, ts_ms)) = state.first_unanchored_delta.take()
            {
                issues.push(DiagnosticIssue {
                    evidence: None,
                    id: DiagnosticId(issues.len() as u32),
                    code: "MISSING_DECODER_CONFIG".to_owned(),
                    severity: DiagnosticSeverity::Error,
                    title: format!("No keyframe or configuration received (first delta frame #{idx})"),
                    detail: "The live stream ended before a configuration or a random access point arrived on this track.".to_owned(),
                    frame_id: Some(fid),
                    packet_id: pid,
                    timestamp_ms: ts_ms,
                    measured_ms: None,
                    threshold_ms: None,
                });
            }
        }
    }

    pub fn push_frames<'a>(
        &mut self,
        tracks: &[MediaTrack],
        frames: impl IntoIterator<Item = &'a mut MediaFrame>,
        config: &DoctorConfig,
        issues: &mut Vec<DiagnosticIssue>,
    ) {
        self.push_indexed_frames(tracks, frames, config, None, issues);
    }

    pub(crate) fn push_indexed_frames<'a>(
        &mut self,
        tracks: &[MediaTrack],
        frames: impl IntoIterator<Item = &'a mut MediaFrame>,
        config: &DoctorConfig,
        context: Option<&DoctorContext<'_>>,
        issues: &mut Vec<DiagnosticIssue>,
    ) {
        for frame in frames {
            frame.is_error_propagated = false;
            let track_id = frame.track_id;
            let track_kind = tracks
                .get(track_id.0 as usize)
                .filter(|t| t.id == track_id)
                .or_else(|| tracks.iter().find(|t| t.id == track_id))
                .map(|t| t.kind)
                .unwrap_or(match frame.kind {
                    FrameKind::Audio => TrackKind::Audio,
                    FrameKind::Script => TrackKind::Script,
                    FrameKind::Signaling => TrackKind::Signaling,
                    _ => TrackKind::Video,
                });
            let packet_id = frame.packet_ids.first().copied();
            let is_media = matches!(
                frame.kind,
                FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
            );
            let has_dts = context.is_none_or(|ctx| ctx.format.has_dts());
            let has_pts =
                context.is_none_or(|ctx| ctx.format.has_pts(ctx.frame_times.get(&frame.id)));
            let timing = (is_media && (has_dts || has_pts)).then(|| resolve_timing(frame, context));
            let restart = context.map(|ctx| ctx.index.navigation.presentation.restart(frame.id));
            let invalid_header = !frame.is_corrupted && restart == Some(Restart::Damaged);

            {
                let state = self.tracks.entry(track_id).or_default();
                if is_media {
                    state.kind = track_kind;
                }
            }

            // 0. Explicit clock discontinuity resets the continuous period for this track.
            if let Some(timing) = &timing {
                let period_changed = self
                    .tracks
                    .get(&track_id)
                    .and_then(|s| s.clock_period)
                    .is_some_and(|prev| prev != timing.discontinuity_sequence);
                if period_changed {
                    self.flush_track(track_id, config, issues);
                    let state = self.tracks.get_mut(&track_id).expect("track exists");
                    state.last_presented = None;
                    state.max_presented_pts_us = None;
                    state.last_dts = None;
                }
                self.tracks
                    .get_mut(&track_id)
                    .expect("track exists")
                    .clock_period = Some(timing.discontinuity_sequence);
            }

            // 1. Track config / keyframe prerequisite + error propagation
            {
                let is_live = context.is_some_and(|ctx| ctx.origin == SessionOrigin::LiveTransport);
                let state = self.tracks.get_mut(&track_id).expect("track exists");
                if track_kind == TrackKind::Video && restart == Some(Restart::MissingConfiguration)
                {
                    frame.is_error_propagated = true;
                    state.broken_gop = true;
                    let severity = if is_live && !state.seen_anchor {
                        state.first_unanchored_delta.get_or_insert((
                            frame.id,
                            frame.index,
                            packet_id,
                            has_pts.then_some(frame.pts_ms),
                        ));
                        DiagnosticSeverity::Info
                    } else {
                        DiagnosticSeverity::Error
                    };
                    issues.push(DiagnosticIssue {
                        evidence: None,
                        id: DiagnosticId(issues.len() as u32),
                        code: "MISSING_DECODER_CONFIG".to_owned(),
                        severity,
                        title: format!("Missing configuration for frame #{}", frame.index),
                        detail: "No validated sequence is available for this frame header."
                            .to_owned(),
                        frame_id: Some(frame.id),
                        packet_id,
                        timestamp_ms: has_pts.then_some(frame.pts_ms),
                        measured_ms: None,
                        threshold_ms: None,
                    });
                } else if track_kind == TrackKind::Video && !invalid_header {
                    match frame.kind {
                        FrameKind::Config => {
                            state.seen_anchor = true;
                        }
                        FrameKind::VideoDelta if restart == Some(Restart::Candidate) => {
                            state.seen_anchor = true;
                            state.broken_gop = false;
                        }
                        FrameKind::VideoKey => {
                            state.seen_anchor = true;
                            state.broken_gop = frame.is_corrupted;
                        }
                        FrameKind::VideoDelta => {
                            if !state.seen_anchor {
                                state.broken_gop = true;
                                frame.is_error_propagated = true;
                                let severity = if is_live {
                                    state.first_unanchored_delta.get_or_insert((
                                        frame.id,
                                        frame.index,
                                        packet_id,
                                        has_pts.then_some(frame.pts_ms),
                                    ));
                                    DiagnosticSeverity::Info
                                } else {
                                    DiagnosticSeverity::Error
                                };
                                issues.push(DiagnosticIssue {
                                    evidence: None,
                                    id: DiagnosticId(issues.len() as u32),
                                    code: "MISSING_DECODER_CONFIG".to_owned(),
                                    severity,
                                    title: format!(
                                        "Delta frame #{} before keyframe/config",
                                        frame.index
                                    ),
                                    detail: "A dependent frame arrived before a configuration or a random access point on this track.".to_owned(),
                                    frame_id: Some(frame.id),
                                    packet_id,
                                    timestamp_ms: has_pts.then_some(frame.pts_ms),
                                    measured_ms: None,
                                    threshold_ms: None,
                                });
                            } else if state.broken_gop && !frame.is_corrupted {
                                frame.is_error_propagated = true;
                            }
                        }
                        _ => {}
                    }
                }
            }

            // Only a reconstructed list can establish missing candidates.
            // Parsing failures and absent random-access anchors have no list.
            if let Some(ctx) = context
                && let Some(picture) = ctx.index.picture(frame)
            {
                Self::check_references(frame, picture, ctx.format, ctx.containers, issues);
            }

            if let Some(ctx) = context
                && let Some(missing) = ctx
                    .index
                    .navigation
                    .presentation
                    .displays_for_record(frame.id)
                    .find_map(|d| d.target.err())
            {
                frame.is_error_propagated = true;
                issues.push(DiagnosticIssue {
                    evidence: None,
                    id: DiagnosticId(issues.len() as u32),
                    code: "UNRESOLVED_DISPLAY".into(),
                    severity: DiagnosticSeverity::Error,
                    title: format!("Unresolved display in frame #{}", frame.index),
                    detail: format!("The requested picture is unavailable ({missing})."),
                    frame_id: Some(frame.id),
                    packet_id,
                    timestamp_ms: has_pts.then_some(frame.pts_ms),
                    measured_ms: None,
                    threshold_ms: None,
                });
            }

            // Preserve the original draft for replay. A failed contextual parse
            // blocks remux here and is marked as corruption on the published copy.
            if frame.is_corrupted || invalid_header {
                frame.is_error_propagated |= invalid_header;
                if track_kind == TrackKind::Video {
                    self.tracks
                        .get_mut(&track_id)
                        .expect("track exists")
                        .broken_gop = true;
                }
                issues.push(DiagnosticIssue {
                    evidence: Some(DiagnosticEvidence::RecordIntegrity),
                    id: DiagnosticId(issues.len() as u32),
                    code: "CORRUPTED_FRAME".to_owned(),
                    severity: DiagnosticSeverity::Error,
                    title: format!(
                        "Corrupted {} frame #{}",
                        frame.codec.short_name(),
                        frame.index
                    ),
                    detail: if invalid_header {
                        "Invalid frame header or missing picture payload.".into()
                    } else {
                        frame.summary.clone()
                    },
                    frame_id: Some(frame.id),
                    packet_id,
                    timestamp_ms: has_pts.then_some(frame.pts_ms),
                    measured_ms: None,
                    threshold_ms: None,
                });
            }

            // 3. Per-track DTS rollback (decode order) & PTS discontinuity (presentation order)
            if let Some(timing) = timing {
                let rollback = self
                    .tracks
                    .get(&track_id)
                    .and_then(|s| s.last_dts)
                    .filter(|&(_, prev_dts_us)| timing.dts_us < prev_dts_us);
                if let Some((previous, prev_dts_us)) = rollback {
                    self.flush_track(track_id, config, issues);
                    let state = self.tracks.get_mut(&track_id).expect("track exists");
                    state.last_presented = None;
                    state.max_presented_pts_us = None;
                    let rollback_us =
                        i64::try_from(i128::from(prev_dts_us) - i128::from(timing.dts_us))
                            .unwrap_or(i64::MAX);
                    issues.push(DiagnosticIssue {
                        evidence: Some(DiagnosticEvidence::DecodeOrder {
                            previous,
                            previous_us: prev_dts_us,
                            current_us: timing.dts_us,
                        }),
                        id: DiagnosticId(issues.len() as u32),
                        code: "DTS_ROLLBACK".to_owned(),
                        severity: DiagnosticSeverity::Error,
                        title: format!(
                            "DTS non-monotonic rollback on frame #{} ({} -> {})",
                            frame.index,
                            format_us(prev_dts_us),
                            format_us(timing.dts_us)
                        ),
                        detail: format!(
                            "Track {} decoding timestamp rolled back by {}.",
                            track_id.0,
                            format_us(rollback_us)
                        ),
                        frame_id: Some(frame.id),
                        packet_id,
                        timestamp_ms: Some(frame.dts_ms),
                        measured_ms: Some(us_to_measured_ms(rollback_us)),
                        threshold_ms: None,
                    });
                }

                // A hidden picture advances decode order without entering the
                // presentation reorder queue or selecting an A/V sync anchor.
                self.tracks
                    .get_mut(&track_id)
                    .expect("track exists")
                    .last_dts = has_dts.then_some((frame.id, timing.dts_us));
                let Some(pts_us) = timing.pts_us else {
                    continue;
                };
                if !has_pts
                    || context.is_some_and(|ctx| {
                        ctx.index.navigation.presentation.has_display(frame.id) == Some(false)
                    })
                {
                    continue;
                }
                if !timing.local_clock {
                    let sync = self
                        .sync_periods
                        .entry(timing.discontinuity_sequence)
                        .or_default();
                    if track_kind == TrackKind::Video {
                        sync.video_track.get_or_insert(track_id);
                    } else if track_kind == TrackKind::Audio {
                        sync.audio_track.get_or_insert(track_id);
                    }
                }

                let decode_seq = self.next_decode_seq;
                self.next_decode_seq = self.next_decode_seq.wrapping_add(1);
                let entry = ReorderEntry {
                    clock_period: timing.discontinuity_sequence,
                    pts_us,
                    pts_ms: frame.pts_ms,
                    duration_us: timing.duration_us,
                    frame_id: frame.id,
                    frame_index: frame.index,
                    packet_id,
                    decode_seq,
                    local_clock: timing.local_clock,
                };
                let evicted = {
                    let state = self.tracks.get_mut(&track_id).expect("track exists");
                    state.reorder_buf.push(Reverse(entry));
                    (state.reorder_buf.len() > state.reorder_capacity())
                        .then(|| state.reorder_buf.pop().expect("non-empty").0)
                };
                if let Some(popped) = evicted {
                    self.emit_presented(track_id, popped, config, issues);
                }
            }
        }
    }

    fn flush_track(
        &mut self,
        track_id: TrackId,
        config: &DoctorConfig,
        issues: &mut Vec<DiagnosticIssue>,
    ) {
        while let Some(Reverse(entry)) = self
            .tracks
            .get_mut(&track_id)
            .and_then(|state| state.reorder_buf.pop())
        {
            self.emit_presented(track_id, entry, config, issues);
        }
    }

    fn emit_presented(
        &mut self,
        track_id: TrackId,
        entry: ReorderEntry,
        config: &DoctorConfig,
        issues: &mut Vec<DiagnosticIssue>,
    ) {
        let track_kind = self.tracks.get(&track_id).expect("track exists").kind;
        if !entry.local_clock {
            let sync = self.sync_periods.entry(entry.clock_period).or_default();
            if track_kind == TrackKind::Video
                && sync.video_track == Some(track_id)
                && sync.first_video_pts_us.is_none()
            {
                sync.first_video_pts_us = Some(entry.pts_us);
            } else if track_kind == TrackKind::Audio
                && sync.audio_track == Some(track_id)
                && sync.first_audio_pts_us.is_none()
            {
                sync.first_audio_pts_us = Some(entry.pts_us);
            }
            self.maybe_check_av_sync(entry.clock_period, config, issues);
        }

        let state = self.tracks.get_mut(&track_id).expect("track exists");
        if let Some(prev) = state.last_presented {
            if state
                .max_presented_pts_us
                .is_some_and(|max_pts_us| entry.pts_us < max_pts_us)
            {
                return;
            }
            let expected_us = prev.end_us();
            let gap_us = i128::from(entry.pts_us) - expected_us;
            let threshold_us = i128::from(config.pts_gap_ms).saturating_mul(1000);
            if gap_us > threshold_us {
                let gap_i64 = i64::try_from(gap_us).unwrap_or(i64::MAX);
                let detail = if let Some(dur_us) = prev.duration_us {
                    let expected_i64 =
                        expected_us.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
                    format!(
                        "Track {} presentation gap of {} ({} to {}) between frame #{} (PTS {}, duration {}) and frame #{} (PTS {}).",
                        track_id.0,
                        format_us(gap_i64),
                        format_us(expected_i64),
                        format_us(entry.pts_us),
                        prev.frame_index,
                        format_us(prev.pts_us),
                        format_us(dur_us),
                        entry.frame_index,
                        format_us(entry.pts_us),
                    )
                } else {
                    format!(
                        "Track {} presentation gap of {} ({} to {}) between frame #{} and frame #{}.",
                        track_id.0,
                        format_us(gap_i64),
                        format_us(prev.pts_us),
                        format_us(entry.pts_us),
                        prev.frame_index,
                        entry.frame_index,
                    )
                };
                issues.push(DiagnosticIssue {
                    evidence: None,
                    id: DiagnosticId(issues.len() as u32),
                    code: "PTS_DISCONTINUITY".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    title: format!(
                        "PTS gap +{} on track {} frame #{}",
                        format_us(gap_i64),
                        track_id.0,
                        entry.frame_index
                    ),
                    detail,
                    frame_id: Some(entry.frame_id),
                    packet_id: entry.packet_id,
                    timestamp_ms: Some(entry.pts_ms),
                    measured_ms: Some(us_to_measured_ms(gap_i64)),
                    threshold_ms: Some(config.pts_gap_ms),
                });
            }
            state.max_presented_pts_us = Some(
                state
                    .max_presented_pts_us
                    .map_or(entry.pts_us, |max_pts| max_pts.max(entry.pts_us)),
            );
            if entry.end_us() >= prev.end_us() {
                state.last_presented = Some(entry);
            }
        } else {
            state.last_presented = Some(entry);
            state.max_presented_pts_us = Some(entry.pts_us);
        }
    }

    fn maybe_check_av_sync(
        &mut self,
        clock_period: Option<u64>,
        config: &DoctorConfig,
        issues: &mut Vec<DiagnosticIssue>,
    ) {
        let Some(sync) = self.sync_periods.get_mut(&clock_period) else {
            return;
        };
        // Emit once per clock period, as soon as both clocks are available in presentation order.
        if !sync.checked_sync
            && let (Some(v_pts_us), Some(a_pts_us)) =
                (sync.first_video_pts_us, sync.first_audio_pts_us)
        {
            sync.checked_sync = true;
            let drift_us = (i128::from(v_pts_us) - i128::from(a_pts_us)).abs();
            if drift_us > i128::from(config.av_drift_ms).saturating_mul(1000) {
                let drift_i64 = i64::try_from(drift_us).unwrap_or(i64::MAX);
                let detail = match clock_period {
                    Some(seq) => format!(
                        "Discontinuity sequence {seq}: first video PTS ({}) and first audio PTS ({}) differ by {} (threshold {}ms).",
                        format_us(v_pts_us),
                        format_us(a_pts_us),
                        format_us(drift_i64),
                        config.av_drift_ms
                    ),
                    None => format!(
                        "First video PTS ({}) and first audio PTS ({}) differ by {} (threshold {}ms).",
                        format_us(v_pts_us),
                        format_us(a_pts_us),
                        format_us(drift_i64),
                        config.av_drift_ms
                    ),
                };
                issues.push(DiagnosticIssue {
                    evidence: None,
                    id: DiagnosticId(issues.len() as u32),
                    code: "AV_SYNC_DRIFT".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    title: format!("Initial A/V PTS offset {}", format_us(drift_i64)),
                    detail,
                    frame_id: None,
                    packet_id: None,
                    timestamp_ms: Some(v_pts_us.min(a_pts_us) / 1000),
                    measured_ms: Some(us_to_measured_ms(drift_i64)),
                    threshold_ms: Some(config.av_drift_ms),
                });
            }
        }
    }

    fn check_references(
        frame: &MediaFrame,
        picture: &PictureReferences,
        format: InputFormat,
        containers: &ContainerConfigs,
        issues: &mut Vec<DiagnosticIssue>,
    ) {
        if picture.skipped_rasl() {
            return;
        }
        // Collapse repeated slots and dependent slices into one frame warning.
        // An active candidate need not be selected by any coded block.
        let mut missing = picture.missing_slots();
        let Some((i, list, slot)) = missing.next() else {
            return;
        };
        let missing = 1 + missing.count();
        let slice = &picture.slices[i];
        // Only raw Annex B has one packet per unit. A PES can carry
        // several NALs, or just a fragment of one.
        let packet_id = if format.uses_start_codes()
            && format.profile.boundary == crate::RecordBoundary::Unit
        {
            frame
                .sub_units
                .iter()
                .position(|id| *id == slice.sub_unit_id)
                .and_then(|idx| frame.packet_ids.get(idx).copied())
        } else {
            containers
                .mpegps
                .get(&frame.id)
                .and_then(|record| record.unit(slice.sub_unit_id))
                .and_then(|spec| spec.packet)
        };
        let noun = if missing == 1 { "slot" } else { "slots" };
        issues.push(DiagnosticIssue {
            evidence: None,
            id: DiagnosticId(issues.len() as u32),
            code: "MISSING_REFERENCE".to_owned(),
            severity: DiagnosticSeverity::Warning,
            title: format!(
                "Missing reference on {} frame #{}",
                frame.codec.short_name(),
                frame.index
            ),
            detail: format!(
                "Slice {} L{list}[{slot}] has no matching picture. \
                 This frame has {missing} unresolved active {noun}. Block usage is unknown.",
                i + 1
            ),
            frame_id: Some(frame.id),
            packet_id,
            timestamp_ms: Some(frame.pts_ms),
            measured_ms: None,
            threshold_ms: None,
        });
    }

    pub fn push_packets<'a>(
        &mut self,
        packets: impl IntoIterator<Item = &'a PacketRecord>,
        issues: &mut Vec<DiagnosticIssue>,
    ) {
        for pkt in packets {
            if !pkt.protocol.starts_with("RTP") {
                continue;
            }
            let Some(seq_u32) = pkt.seq else {
                continue;
            };
            let seq = seq_u32 as u16;
            if let Some(&prev) = self.last_seq_by_stream.get(pkt.protocol.as_str()) {
                let diff = seq.wrapping_sub(prev);
                if diff == 0 {
                    issues.push(DiagnosticIssue {
                        evidence: None,
                        id: DiagnosticId(issues.len() as u32),
                        code: "RTP_DUP_SEQ".to_owned(),
                        severity: DiagnosticSeverity::Warning,
                        title: format!("Duplicate RTP seq {seq} on {}", pkt.protocol),
                        detail: format!("Packet #{} repeated sequence number {seq}.", pkt.index),
                        frame_id: pkt.frame_id,
                        packet_id: Some(pkt.id),
                        timestamp_ms: Some(pkt.arrival_us / 1000),
                        measured_ms: None,
                        threshold_ms: None,
                    });
                } else if diff > 1 && diff < 0x8000 {
                    let lost = diff - 1;
                    issues.push(DiagnosticIssue {
                        evidence: None,
                        id: DiagnosticId(issues.len() as u32),
                        code: "RTP_SEQ_GAP".to_owned(),
                        severity: DiagnosticSeverity::Error,
                        title: format!(
                            "RTP packet loss: {lost} missing packet(s) before seq {seq} ({})",
                            pkt.protocol
                        ),
                        detail: format!(
                            "Sequence jumped from {prev} to {seq} on packet #{}.",
                            pkt.index
                        ),
                        frame_id: pkt.frame_id,
                        packet_id: Some(pkt.id),
                        timestamp_ms: Some(pkt.arrival_us / 1000),
                        measured_ms: None,
                        threshold_ms: None,
                    });
                } else if diff >= 0x8000 {
                    issues.push(DiagnosticIssue {
                        evidence: None,
                        id: DiagnosticId(issues.len() as u32),
                        code: "RTP_OUT_OF_ORDER".to_owned(),
                        severity: DiagnosticSeverity::Warning,
                        title: format!("Out-of-order RTP seq {seq} (prev {prev})"),
                        detail: format!(
                            "Packet #{} arrived behind latest sequence {prev}.",
                            pkt.index
                        ),
                        frame_id: pkt.frame_id,
                        packet_id: Some(pkt.id),
                        timestamp_ms: Some(pkt.arrival_us / 1000),
                        measured_ms: None,
                        threshold_ms: None,
                    });
                    // Do not regress highest seen seq on out-of-order arrival.
                    continue;
                }
            }
            self.last_seq_by_stream.insert(pkt.protocol.clone(), seq);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnalysisSession, TrackId, demo};

    #[test]
    fn missing_reference_links_to_the_slice_and_survives_append_and_replay() {
        use crate::{
            ByteSource, EntityAnchor, SessionBuilder, SessionOrigin, ingest::annexb::ingest_annexb,
        };

        let mut raw = Vec::new();
        for unit in demo::HEVC_MISSING_REFERENCE {
            raw.extend_from_slice(&[0, 0, 1]);
            raw.extend_from_slice(unit);
        }
        let source = ByteSource::from_bytes("missing.h265", raw.into());
        let mut draft = ingest_annexb(&source, true).unwrap();
        let mut builder =
            SessionBuilder::new(crate::formats::HEVC_ANNEX_B, SessionOrigin::LiveTransport);
        let frames = draft.frames.split_off(3);
        let packets = draft.packets.split_off(3);
        let prefix = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        assert!(prefix.diagnostics.is_empty());
        for frame in frames {
            draft.frames.push(frame);
        }
        for packet in packets {
            draft.packets.push(packet);
        }
        let session = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        assert_eq!(session.append_base_revision(), Some(prefix.revision));
        assert_eq!(session.summary.warning_count, 1);
        assert_eq!(session.diagnostics.len(), 1);
        let warning = &session.diagnostics[0];
        assert_eq!(warning.code, "MISSING_REFERENCE");
        assert_eq!(warning.frame_id, Some(FrameId(3)));
        assert_eq!(warning.packet_id, Some(PacketId(4)));
        assert!(warning.detail.contains("Slice 1 L1[0]"));
        assert_eq!(session.issues_for_frame(FrameId(3)), [warning]);
        assert_eq!(
            session.frame_severity(FrameId(3)),
            Some(DiagnosticSeverity::Warning)
        );
        assert_eq!(session.frame_severity(FrameId(2)), None);
        assert_eq!(session.issues_for_packet(PacketId(4)).next(), Some(warning));
        assert!(session.issues_for_packet(PacketId(3)).next().is_none());
        let stack = session.resolve_lineage(EntityAnchor::Issue(warning.id));
        assert_eq!(stack.active_node().unwrap().packet_id, Some(PacketId(4)));
        assert!(!session.frames[3].is_corrupted && !session.frames[3].is_error_propagated);

        let again = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        assert_eq!(again.summary, session.summary);
        assert_eq!(again.diagnostics, session.diagnostics);
        builder.reset_diagnostics();
        let replay = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        assert_eq!(replay.diagnostics, session.diagnostics);
        let offline =
            crate::Inputs::from_source(source.clone(), crate::formats::HEVC_ANNEX_B).unwrap();
        assert_eq!(offline.diagnostics, session.diagnostics);

        // Add an independent issue, then lose the prediction chain. The
        // replacement corruption error must not move the unrelated anchor.
        draft.frames[3].dts_ms = -1;
        builder.reset_diagnostics();
        let before = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        assert_eq!(before.diagnostics[1].code, "DTS_ROLLBACK");
        assert_eq!(
            before.frame_severity(FrameId(3)),
            Some(DiagnosticSeverity::Error)
        );

        draft.frames[2].is_corrupted = true;
        builder.reset_diagnostics();
        let damaged = builder.snapshot_appended(source, &mut draft).unwrap();
        assert!(damaged.reference_error(FrameId(3)).is_some());
        assert_eq!(damaged.diagnostics[0].code, "CORRUPTED_FRAME");
        assert_eq!(damaged.diagnostics[1], before.diagnostics[1]);
        assert_eq!(damaged.summary.warning_count, 0);
        assert_eq!(session.summary.warning_count, 1);
    }

    #[test]
    fn generated_recovery_slots_do_not_mask_a_genuinely_missing_vvc_reference() {
        use crate::{FilterExpr, Inputs, ReferenceSource, ingest::elementary::assemblies};

        let data = include_bytes!("../../../codec/vvc/tests/vtm-gdr-p.vvc");
        let session = Inputs::from_bytes("recovery.vvc", data.as_slice().into(), None).unwrap();
        let frames = assemblies(&session).unwrap().frames();
        assert_eq!(frames.len(), 7);
        let missing = FilterExpr::parse("frame.missing_refs > 0")
            .unwrap()
            .unwrap();
        for (i, assembly) in frames.iter().enumerate() {
            let frame = session.frame(assembly.record).unwrap();
            let refs = session.picture_references(frame.id).unwrap();
            let slice = &refs.slices[0];
            assert_eq!(slice.generated.len(), 4usize.saturating_sub(i));
            assert_eq!(slice.source(0, 4), None);
            assert!(!missing.matches(frame, &session));
            for &record in refs.slots().flatten() {
                assert!(frames.range(0..i).any(|f| f.record == record));
            }
        }
        assert!(
            session
                .diagnostics
                .iter()
                .all(|d| d.code != "MISSING_REFERENCE")
        );
        let frame = session.frame(frames[0].record).unwrap();
        let mut picture = session.picture_references(frame.id).unwrap().clone();
        assert!(picture.rps_summary().unwrap().contains("generated POC 4"));
        let slice = &mut picture.slices[0];
        assert!(
            slice
                .to_string()
                .contains("L0 [generated POC 4, generated POC 3")
        );
        // Leave slots 0 and 2 generated. Their neighbours have no evidence.
        slice.generated = Box::new([slice.generated[0], slice.generated[2]]);
        assert_eq!(
            slice.source(0, 0),
            Some(ReferenceSource::Generated { poc: 4 })
        );
        assert_eq!(slice.source(0, 1), Some(ReferenceSource::Missing));
        assert_eq!(
            picture.missing_slots().collect::<Vec<_>>(),
            [(0, 0, 1), (0, 0, 3)]
        );
        assert_eq!(picture.missing_slot_count(), 2);
        let mut issues = Vec::new();
        StreamDoctor::check_references(
            frame,
            &picture,
            session.format,
            &ContainerConfigs::default(),
            &mut issues,
        );
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].code, "MISSING_REFERENCE");
        assert_eq!(issues[0].frame_id, Some(frame.id));
        assert_eq!(issues[0].packet_id, frame.packet_ids.first().copied());
        assert!(issues[0].detail.contains("Slice 1 L0[1]"));
        assert!(issues[0].detail.contains("2 unresolved active slots"));
    }

    #[test]
    fn repeated_slots_across_slices_produce_one_warning_for_the_picture() {
        use crate::{PictureDetails, SliceKind, SliceReferences, SubUnitId};
        let session =
            crate::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let frame = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoDelta)
            .unwrap();
        let picture = PictureReferences {
            color: None,
            dpb: Default::default(),
            poc: 4,
            details: PictureDetails::FrameNumber {
                frame_num: 2,
                prediction_poc: 4,
            },
            is_reference: true,
            slices: [0, 1]
                .map(|id| SliceReferences {
                    field: None,
                    sub_unit_id: SubUnitId(id),
                    slice_type: SliceKind::P,
                    colour_plane_id: None,
                    dependent: false,
                    lists: [vec![Some(FrameId(0)), None, None], vec![]],
                    generated: Box::default(),
                })
                .into(),
        };
        let mut issues = Vec::new();
        StreamDoctor::check_references(
            frame,
            &picture,
            crate::formats::FLV,
            &ContainerConfigs::default(),
            &mut issues,
        );
        assert_eq!(issues.len(), 1);
        assert!(issues[0].detail.contains("Slice 1 L0[1]"));
        assert!(issues[0].detail.contains("4 unresolved active slots"));
    }

    #[test]
    fn incremental_rules_match_offline_and_isolate_prediction_chains() {
        let session =
            crate::Inputs::from_bytes("test.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let key = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        let mut first = session.track(key.track_id).unwrap().clone();
        first.id = TrackId(0);
        let mut second = first.clone();
        second.id = TrackId(1);
        let tracks = [first, second];
        let mut frames: Vec<_> = [
            (0, FrameKind::VideoKey, 0, true),
            (1, FrameKind::VideoKey, 12_000, false),
            (0, FrameKind::VideoDelta, 30, false),
            (1, FrameKind::VideoDelta, 12_030, false),
            (0, FrameKind::VideoKey, 60, false),
            (0, FrameKind::VideoDelta, 45, false),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (track, kind, ts, corrupted))| MediaFrame {
            id: FrameId(i as u32),
            index: i,
            track_id: TrackId(track),
            dts_ms: ts,
            pts_ms: ts,
            kind,
            is_corrupted: corrupted,
            ..key.clone()
        })
        .collect();
        let mut offline_frames = frames.clone();
        let config = DoctorConfig::default();
        let offline = StreamDoctor::analyze(&tracks, &mut offline_frames, &config);
        let mut doctor = StreamDoctor::default();
        let mut issues = Vec::new();
        for batch in frames.chunks_mut(2) {
            doctor.push_frames(&tracks, batch, &config, &mut issues);
        }
        assert_eq!(issues, offline);
        assert_eq!(frames, offline_frames);
        assert_eq!(
            issues.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
            ["CORRUPTED_FRAME", "DTS_ROLLBACK"]
        );
        assert!(frames[2].is_error_propagated);
        assert!(!frames[3].is_error_propagated);
        assert!(!frames[5].is_error_propagated);
    }

    fn test_video_and_audio_tracks() -> (MediaTrack, MediaTrack, MediaFrame) {
        let session =
            crate::Inputs::from_bytes("test.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let key = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .clone();
        let mut video = session.track(key.track_id).unwrap().clone();
        video.id = TrackId(0);
        video.kind = TrackKind::Video;
        let mut audio = session
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio)
            .unwrap()
            .clone();
        audio.id = TrackId(1);
        (video, audio, key)
    }

    fn mk_frame(
        template: &MediaFrame,
        id: usize,
        track_id: TrackId,
        kind: FrameKind,
        dts_ms: i64,
        pts_ms: i64,
        duration_ms: Option<i64>,
    ) -> MediaFrame {
        MediaFrame {
            id: FrameId(id as u32),
            index: id,
            track_id,
            kind,
            codec: if kind == FrameKind::Audio {
                crate::codecs::AAC
            } else {
                crate::codecs::AVC
            },
            dts_ms,
            pts_ms,
            cts_ms: pts_ms - dts_ms,
            duration_ms,
            is_corrupted: false,
            is_error_propagated: false,
            ..template.clone()
        }
    }

    /// Build a hierarchical B-frame pyramid presentation order (display indices)
    /// for one GOP of length `gop_len` with up to 16-frame reorder depth.
    fn pyramid_decode_order(gop_len: usize) -> Vec<usize> {
        let mut order = Vec::with_capacity(gop_len);
        if gop_len == 0 {
            return order;
        }
        order.push(0);
        let mut stack = Vec::new();
        if gop_len > 1 {
            // Put the far P picture immediately after the keyframe to force a
            // large forward jump in decode order (like BBB 17-frame B-pyramid).
            order.push(gop_len - 1);
            if gop_len > 2 {
                stack.push((1, gop_len - 2));
            }
        }
        while let Some((lo, hi)) = stack.pop() {
            let mid = lo + (hi - lo) / 2;
            order.push(mid);
            if mid < hi {
                stack.push((mid + 1, hi));
            }
            if lo < mid {
                stack.push((lo, mid - 1));
            }
        }
        order
    }

    fn build_reordered_h264_mp4(
        gop_count: usize,
        gop_len: usize,
        drop_pts_range: Option<std::ops::Range<usize>>,
    ) -> Vec<u8> {
        use std::{io::Cursor, num::NonZeroU32};

        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
        use codec_common::{
            audio::AudioConfig,
            video::{H264VideoConfig, VideoConfig},
        };
        use codec_h264::{
            avc_decoder_configuration_record::AvcDecoderConfigurationRecord, nalu::NalUnit,
            pps::Pps, sps::Sps,
        };
        use media_core::{MediaFrame as EncodedFrame, sample::SampleClock};
        use mp4_adapter::mux::{Mp4Muxer, RemuxSample};
        use tokio_util::bytes::Bytes;
        use wire_codec::WireDecode;

        let sps_nalu = NalUnit::decode_exact(Bytes::from_static(&[
            0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 0x01, 0x10, 0x00, 0x00,
            0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x83, 0x19, 0x60,
        ]))
        .unwrap();
        let pps_nalu =
            NalUnit::decode_exact(Bytes::from_static(&[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0]))
                .unwrap();
        let sps = Sps::try_from(&sps_nalu).unwrap();
        let chroma = sps.effective_chroma_format();
        let pps = Pps::try_from((chroma, &pps_nalu)).unwrap();
        let avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
        let vcfg = VideoConfig::H264(Box::new(H264VideoConfig {
            sps: Some(sps),
            pps: Some(pps),
            sps_ext: None,
            avc_decoder_configuration_record: Some(avcc),
        }));
        let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
        let acfg = AudioConfig::AAC(Box::new(asc));
        let audio_format = acfg.audio_format().unwrap();
        let v_header = EncodedFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        };
        let a_header = EncodedFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format,
            config: Box::new(acfg),
        };

        let idr_sample = Bytes::from_static(&[
            0x00, 0x00, 0x00, 0x02, 0x09, 0xf0, 0x00, 0x00, 0x00, 0x06, 0x65, 0x88, 0x84, 0x21,
            0xa0, 0x00,
        ]);
        let p_sample =
            Bytes::from_static(&[0x00, 0x00, 0x00, 0x06, 0x41, 0x9a, 0x20, 0x30, 0x40, 0x50]);
        let aac_sample = Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c]);

        let v_scale = NonZeroU32::new(30_000).unwrap();
        let a_scale = NonZeroU32::new(48_000).unwrap();
        let mut cursor = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut cursor);
        mux.write_frame(&v_header).unwrap();
        mux.write_frame(&a_header).unwrap();

        let reorder_delay_ticks = 2_000i64;
        let mut video_pts_indices = Vec::new();
        for gop in 0..gop_count {
            let base = gop * gop_len;
            for local in pyramid_decode_order(gop_len) {
                let pts_idx = base + local;
                if drop_pts_range
                    .as_ref()
                    .is_some_and(|r| r.contains(&pts_idx))
                {
                    continue;
                }
                video_pts_indices.push((pts_idx, local == 0));
            }
        }

        let total_ns = (gop_count * gop_len) as u64 * 1_000_000_000 / 30;
        let audio_count = (total_ns * 48_000 / (1_024 * 1_000_000_000)) as usize;
        let mut a_idx = 0usize;

        for (dts_idx, &(pts_idx, is_sync)) in video_pts_indices.iter().enumerate() {
            let dts_ticks = dts_idx as u64 * 1_000;
            let pts_ticks = pts_idx as i64 * 1_000 + reorder_delay_ticks;
            let cts = pts_ticks - dts_ticks as i64;
            let dts_ns = dts_ticks * 1_000_000_000 / 30_000;
            let pts_ns = pts_ticks as u64 * 1_000_000_000 / 30_000;
            mux.write_sample(
                &v_header,
                RemuxSample {
                    sap_groups: None,
                    visual_groups: None,
                    payload: if is_sync {
                        idr_sample.clone()
                    } else {
                        p_sample.clone()
                    },
                    clock: SampleClock {
                        timescale: v_scale,
                        dts: dts_ticks,
                        composition_offset: cts,
                        duration: 1_000,
                    },
                    dts_ns,
                    pts_ns,
                    is_sync,
                    presentation: None,
                },
            )
            .unwrap();

            while a_idx < audio_count {
                let a_dts_ticks = a_idx as u64 * 1_024;
                let a_ns = a_dts_ticks * 1_000_000_000 / 48_000;
                if a_ns > dts_ns {
                    break;
                }
                mux.write_sample(
                    &a_header,
                    RemuxSample {
                        sap_groups: None,
                        visual_groups: None,
                        payload: aac_sample.clone(),
                        clock: SampleClock {
                            timescale: a_scale,
                            dts: a_dts_ticks,
                            composition_offset: 0,
                            duration: 1_024,
                        },
                        dts_ns: a_ns,
                        pts_ns: a_ns,
                        is_sync: true,
                        presentation: None,
                    },
                )
                .unwrap();
                a_idx += 1;
            }
        }
        while a_idx < audio_count {
            let a_dts_ticks = a_idx as u64 * 1_024;
            let a_ns = a_dts_ticks * 1_000_000_000 / 48_000;
            mux.write_sample(
                &a_header,
                RemuxSample {
                    sap_groups: None,
                    visual_groups: None,
                    payload: aac_sample.clone(),
                    clock: SampleClock {
                        timescale: a_scale,
                        dts: a_dts_ticks,
                        composition_offset: 0,
                        duration: 1_024,
                    },
                    dts_ns: a_ns,
                    pts_ns: a_ns,
                    is_sync: true,
                    presentation: None,
                },
            )
            .unwrap();
            a_idx += 1;
        }
        mux.finish().unwrap();
        cursor.into_inner()
    }

    #[test]
    fn reordered_h264_pyramid_30fps_mp4_emits_no_pts_discontinuities() {
        use tokio_util::bytes::Bytes;

        // 19-frame GOPs force an 18-frame forward jump (>560ms in decode order)
        // matching the BBB 30fps B-pyramid pattern across 5 GOPs (95 video samples).
        let bytes = Bytes::from(build_reordered_h264_mp4(5, 19, None));
        let session = crate::Inputs::from_bytes("reordered.mp4", bytes.clone(), None).unwrap();
        assert!(
            session.diagnostics.iter().all(|d| !matches!(
                d.code.as_str(),
                "PTS_DISCONTINUITY" | "DTS_ROLLBACK" | "AV_SYNC_DRIFT"
            )),
            "unexpected diagnostics: {:?}",
            session.diagnostics
        );

        // Even with a strict 0ms gap threshold, 1000/30000 and 1024/48000
        // microsecond rounding must produce zero false PTS discontinuities.
        let source = crate::ByteSource::from_bytes("reordered.mp4", bytes);
        let mut draft = crate::ingest::ingest_source(&source, crate::formats::MP4).unwrap();
        let index = crate::index::SessionIndex::build_media(
            crate::formats::MP4,
            false,
            &crate::analyzers(),
            &source,
            &draft,
            None,
            &mut (),
        )
        .unwrap();
        let strict = DoctorConfig {
            pts_gap_ms: 0,
            ..DoctorConfig::default()
        };
        let context = DoctorContext {
            origin: SessionOrigin::Recording,
            format: crate::formats::MP4,
            source: &source,
            index: &index,
            containers: &draft.container_configs,
            frame_times: &draft.frame_times,
        };
        let mut issues = Vec::new();
        let mut doctor = StreamDoctor::default();
        doctor.push_indexed_frames(
            &draft.tracks,
            draft.frames.tail_mut(0),
            &strict,
            Some(&context),
            &mut issues,
        );
        doctor.finish(&strict, &mut issues);
        assert!(
            issues.iter().all(|d| d.code != "PTS_DISCONTINUITY"),
            "strict 0ms threshold reported false gaps: {issues:?}"
        );
    }

    #[test]
    fn variable_sample_durations_do_not_trigger_false_pts_gaps() {
        let (video, _, key) = test_video_and_audio_tracks();
        let tracks = [video];
        // Continuous presentation intervals with variable durations exceeding pts_gap_ms (250ms).
        // Decode order puts the 1500ms frame before the 500ms frame.
        let mut clean = vec![
            mk_frame(&key, 0, TrackId(0), FrameKind::VideoKey, 0, 0, Some(500)),
            mk_frame(
                &key,
                1,
                TrackId(0),
                FrameKind::VideoDelta,
                33,
                1_500,
                Some(600),
            ),
            mk_frame(
                &key,
                2,
                TrackId(0),
                FrameKind::VideoDelta,
                66,
                500,
                Some(1_000),
            ),
            mk_frame(
                &key,
                3,
                TrackId(0),
                FrameKind::VideoDelta,
                99,
                2_100,
                Some(400),
            ),
        ];
        let config = DoctorConfig::default();
        let issues = StreamDoctor::analyze(&tracks, &mut clean, &config);
        assert!(issues.is_empty(), "unexpected issues: {issues:?}");

        // Now leave a 300ms uncovered gap between frame #0 (0..500ms) and frame #1 (800..1200ms).
        let mut gapped = vec![
            mk_frame(&key, 0, TrackId(0), FrameKind::VideoKey, 0, 0, Some(500)),
            mk_frame(
                &key,
                1,
                TrackId(0),
                FrameKind::VideoDelta,
                33,
                800,
                Some(400),
            ),
        ];
        let issues = StreamDoctor::analyze(&tracks, &mut gapped, &config);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].code, "PTS_DISCONTINUITY");
        assert_eq!(issues[0].frame_id, Some(FrameId(1)));
        assert!(issues[0].title.contains("+300ms"), "{}", issues[0].title);
        assert!(
            issues[0].detail.contains("500ms to 800ms"),
            "{}",
            issues[0].detail
        );
        assert!(
            issues[0].detail.contains("duration 500ms"),
            "{}",
            issues[0].detail
        );
    }

    #[test]
    fn genuine_gap_inside_reordered_stream_reports_exact_track_range_and_adjacent_frames() {
        let (video, _, key) = test_video_and_audio_tracks();
        let tracks = [video];
        // Drop display indices 10..20 (10 * 33ms = 330ms uncovered gap).
        // Decode order jumps forward to the far P-frame at display index 24 first.
        let display_order: Vec<usize> = (0..10).chain(20..25).collect();
        let mut decode_order = vec![0, 24];
        decode_order.extend((1..10).chain(20..24));
        assert!(display_order.len() == decode_order.len());
        let mut frames: Vec<_> = decode_order
            .into_iter()
            .enumerate()
            .map(|(i, pts_idx)| {
                let kind = if i == 0 {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                };
                mk_frame(
                    &key,
                    i,
                    TrackId(0),
                    kind,
                    i as i64 * 33,
                    pts_idx as i64 * 33,
                    Some(33),
                )
            })
            .collect();
        let expected_prev = frames.iter().find(|f| f.pts_ms == 9 * 33).unwrap().index;
        let expected_next = frames.iter().find(|f| f.pts_ms == 20 * 33).unwrap().clone();

        let issues = StreamDoctor::analyze(&tracks, &mut frames, &DoctorConfig::default());
        assert_eq!(issues.len(), 1, "issues: {issues:?}");
        let issue = &issues[0];
        assert_eq!(issue.code, "PTS_DISCONTINUITY");
        assert_eq!(issue.frame_id, Some(expected_next.id));
        assert_eq!(issue.timestamp_ms, Some(expected_next.pts_ms));
        assert!(issue.title.contains("track 0"), "{}", issue.title);
        assert!(
            issue
                .title
                .contains(&format!("frame #{}", expected_next.index)),
            "{}",
            issue.title
        );
        assert!(
            issue.detail.contains(&format!(
                "between frame #{expected_prev} (PTS 297ms, duration 33ms) and frame #{} (PTS 660ms)",
                expected_next.index
            )),
            "{}",
            issue.detail
        );
        assert!(issue.detail.contains("330ms to 660ms"), "{}", issue.detail);
    }

    #[test]
    fn dts_rollback_stays_in_decode_order_without_corrupting_subsequent_pts_continuity() {
        let (video, _, key) = test_video_and_audio_tracks();
        let tracks = [video];
        let mut frames = vec![
            // Period 1: genuine gap 0 -> 400ms (with duration 33ms -> 367ms gap)
            mk_frame(&key, 0, TrackId(0), FrameKind::VideoKey, 0, 0, Some(33)),
            mk_frame(
                &key,
                1,
                TrackId(0),
                FrameKind::VideoDelta,
                33,
                400,
                Some(33),
            ),
            // DTS rollback starts period 2 cleanly (no cross-rollback false PTS gap)
            mk_frame(&key, 2, TrackId(0), FrameKind::VideoDelta, 10, 10, Some(33)),
            mk_frame(&key, 3, TrackId(0), FrameKind::VideoDelta, 43, 43, Some(33)),
            // Period 2: genuine gap 43+33=76ms -> 500ms
            mk_frame(
                &key,
                4,
                TrackId(0),
                FrameKind::VideoDelta,
                76,
                500,
                Some(33),
            ),
        ];
        let issues = StreamDoctor::analyze(&tracks, &mut frames, &DoctorConfig::default());
        assert_eq!(
            issues.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
            ["PTS_DISCONTINUITY", "DTS_ROLLBACK", "PTS_DISCONTINUITY"]
        );
        assert_eq!(issues[0].frame_id, Some(FrameId(1)));
        assert_eq!(issues[1].frame_id, Some(FrameId(2)));
        assert_eq!(issues[2].frame_id, Some(FrameId(4)));
        assert!(issues[2].detail.contains("between frame #3"));
    }

    #[test]
    fn independent_audio_video_clocks_reordered_initial_av_sync_and_rtp_local_clocks() {
        let (video, audio, key) = test_video_and_audio_tracks();
        let tracks = [video.clone(), audio.clone()];
        let config = DoctorConfig::default();

        // Out-of-order initial video reference picture (PTS 300ms) followed by B pictures down to 0ms,
        // alongside audio starting at 0ms -> zero AV_SYNC_DRIFT and zero PTS_DISCONTINUITY.
        let mut aligned = vec![
            mk_frame(&key, 0, TrackId(0), FrameKind::VideoKey, 0, 300, Some(33)),
            mk_frame(&key, 1, TrackId(1), FrameKind::Audio, 0, 0, Some(21)),
            mk_frame(&key, 2, TrackId(0), FrameKind::VideoDelta, 33, 0, Some(33)),
            mk_frame(&key, 3, TrackId(1), FrameKind::Audio, 21, 21, Some(21)),
            mk_frame(
                &key,
                4,
                TrackId(0),
                FrameKind::VideoDelta,
                66,
                33,
                Some(267),
            ),
            mk_frame(&key, 5, TrackId(1), FrameKind::Audio, 42, 42, Some(21)),
        ];
        let issues = StreamDoctor::analyze(&tracks, &mut aligned, &config);
        assert!(issues.is_empty(), "unexpected issues: {issues:?}");

        // Genuine initial A/V offset (video 500ms vs audio 0ms) emits AV_SYNC_DRIFT once.
        let mut skewed = vec![
            mk_frame(&key, 0, TrackId(0), FrameKind::VideoKey, 0, 500, Some(33)),
            mk_frame(&key, 1, TrackId(1), FrameKind::Audio, 0, 0, Some(21)),
            mk_frame(
                &key,
                2,
                TrackId(0),
                FrameKind::VideoDelta,
                33,
                533,
                Some(33),
            ),
            mk_frame(&key, 3, TrackId(1), FrameKind::Audio, 21, 21, Some(21)),
        ];
        let issues = StreamDoctor::analyze(&tracks, &mut skewed, &config);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].code, "AV_SYNC_DRIFT");
        assert!(issues[0].title.contains("500ms"), "{}", issues[0].title);

        // Video DTS rollback does not disturb audio PTS continuity.
        let mut isolated = vec![
            mk_frame(&key, 0, TrackId(0), FrameKind::VideoKey, 100, 100, Some(33)),
            mk_frame(&key, 1, TrackId(1), FrameKind::Audio, 100, 100, Some(21)),
            mk_frame(&key, 2, TrackId(0), FrameKind::VideoDelta, 10, 10, Some(33)),
            mk_frame(&key, 3, TrackId(1), FrameKind::Audio, 121, 121, Some(21)),
            mk_frame(&key, 4, TrackId(1), FrameKind::Audio, 500, 500, Some(21)),
        ];
        let issues = StreamDoctor::analyze(&tracks, &mut isolated, &config);
        assert_eq!(
            issues.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
            ["DTS_ROLLBACK", "PTS_DISCONTINUITY"]
        );
        assert_eq!(issues[1].frame_id, Some(FrameId(4)));

        // RTP local clocks must not trigger AV_SYNC_DRIFT across independent origins,
        // while still detecting per-track PTS gaps.
        let source = crate::ByteSource::from_bytes("rtp", tokio_util::bytes::Bytes::new());
        let mut draft = crate::ingest::IngestDraft {
            tracks: vec![video, audio],
            frames: vec![
                mk_frame(&key, 0, TrackId(0), FrameKind::VideoKey, 0, 5_000, Some(33)),
                mk_frame(&key, 1, TrackId(1), FrameKind::Audio, 0, 0, Some(21)),
                mk_frame(&key, 2, TrackId(1), FrameKind::Audio, 600, 600, Some(21)),
            ]
            .into(),
            ..Default::default()
        };
        for frame in &draft.frames {
            draft.frame_times.insert(
                frame.id,
                FrameTime {
                    domain: ClockDomain::RtpClock { clock_rate: 90_000 },
                    ticks: frame.pts_ms as u64,
                    elapsed_ticks: i128::from(frame.pts_ms),
                    numerator: 1,
                    denominator: 1000,
                },
            );
        }
        let session =
            crate::SessionBuilder::new(crate::formats::PCAP, crate::SessionOrigin::Recording)
                .finish(source, draft)
                .unwrap();
        assert_eq!(
            session
                .diagnostics
                .iter()
                .map(|d| d.code.as_str())
                .collect::<Vec<_>>(),
            ["PTS_DISCONTINUITY"]
        );
    }

    #[test]
    fn discontinuity_sequence_resets_period_and_append_after_finish_never_duplicates() {
        use std::num::NonZeroU32;

        use media_core::sample::{SampleClock, SamplePayload, SampleSource, SourceSpan};

        let (video, _, key) = test_video_and_audio_tracks();
        let source = crate::ByteSource::from_bytes("hls.mp4", tokio_util::bytes::Bytes::new());
        let mut draft = crate::ingest::IngestDraft {
            tracks: vec![video.clone()],
            ..Default::default()
        };
        let mut push_mp4 = |id: usize, seq: u64, kind: FrameKind, dts_ms: u64, pts_ms: u64| {
            let frame = mk_frame(
                &key,
                id,
                TrackId(0),
                kind,
                dts_ms as i64,
                pts_ms as i64,
                Some(33),
            );
            draft.container_configs.mp4.frames.insert(
                frame.id,
                crate::ingest::mp4::Mp4Record {
                    duration_omitted: false,
                    inspection_only: false,
                    sync: None,
                    av2_direct_layer: None,
                    edited_ns: None,
                    delivered: false,
                    gap_before: false,
                    status: crate::ingest::mp4::Mp4DescriptionStatus::Supported,
                    init: PacketId(0),
                    source: SampleSource {
                        description_index: 1,
                        generation: 0,
                        track_id: 1,
                        payload: SamplePayload::Data {
                            span: SourceSpan { offset: 0, size: 1 },
                            clock: SampleClock {
                                timescale: NonZeroU32::new(1000).unwrap(),
                                dts: dts_ms,
                                composition_offset: pts_ms as i64 - dts_ms as i64,
                                duration: 33,
                            },
                        },
                    },
                    discontinuity_sequence: Some(seq),
                    dts_ns: dts_ms * 1_000_000,
                    pts_ns: pts_ms * 1_000_000,
                    config: None,
                    audible_samples: None,
                    presentation: None,
                },
            );
            draft.frames.push(frame);
        };
        // Period 1 has a genuine gap (0..33ms -> 400ms).
        push_mp4(0, 1, FrameKind::VideoKey, 0, 0);
        push_mp4(1, 1, FrameKind::VideoDelta, 33, 400);
        // Period 2 resets timestamps to 0 after a large GOP delta -> no DTS_ROLLBACK or cross-period gap.
        push_mp4(2, 2, FrameKind::VideoKey, 0, 0);
        push_mp4(3, 2, FrameKind::VideoDelta, 33, 33);
        let session =
            crate::SessionBuilder::new(crate::formats::MP4, crate::SessionOrigin::Recording)
                .finish(source, draft)
                .unwrap();
        assert_eq!(
            session
                .diagnostics
                .iter()
                .map(|d| (d.code.as_str(), d.frame_id))
                .collect::<Vec<_>>(),
            [("PTS_DISCONTINUITY", Some(FrameId(1)))]
        );

        // Repeated finish() and appending continuous/late/gapped frames never duplicate or emit stale warnings.
        let tracks = [video];
        let config = DoctorConfig::default();
        let mut doctor = StreamDoctor::default();
        let mut issues = Vec::new();
        let mut batch1 = vec![
            mk_frame(&key, 0, TrackId(0), FrameKind::VideoKey, 0, 0, Some(33)),
            mk_frame(
                &key,
                1,
                TrackId(0),
                FrameKind::VideoDelta,
                33,
                400,
                Some(33),
            ),
        ];
        doctor.push_frames(&tracks, &mut batch1, &config, &mut issues);
        doctor.finish(&config, &mut issues);
        assert_eq!(issues.len(), 1);
        doctor.finish(&config, &mut issues);
        assert_eq!(issues.len(), 1);

        let mut batch2 = vec![
            // Late picture behind already-emitted 400ms frontier must be ignored without regressing frontier.
            mk_frame(
                &key,
                2,
                TrackId(0),
                FrameKind::VideoDelta,
                66,
                200,
                Some(33),
            ),
            // Continuous frame after 400ms + 33ms.
            mk_frame(
                &key,
                3,
                TrackId(0),
                FrameKind::VideoDelta,
                99,
                433,
                Some(33),
            ),
            // New genuine gap after 433ms + 33ms = 466ms -> 900ms.
            mk_frame(
                &key,
                4,
                TrackId(0),
                FrameKind::VideoDelta,
                132,
                900,
                Some(33),
            ),
        ];
        doctor.push_frames(&tracks, &mut batch2, &config, &mut issues);
        doctor.finish(&config, &mut issues);
        doctor.finish(&config, &mut issues);
        assert_eq!(
            issues
                .iter()
                .map(|d| (d.code.as_str(), d.frame_id))
                .collect::<Vec<_>>(),
            [
                ("PTS_DISCONTINUITY", Some(FrameId(1))),
                ("PTS_DISCONTINUITY", Some(FrameId(4))),
            ]
        );
    }

    #[test]
    fn one_shot_and_incremental_doctor_match_across_arbitrary_split_points() {
        let (video, audio, key) = test_video_and_audio_tracks();
        let tracks = [video, audio];
        let mut frames = Vec::new();
        let mut next_id = 0usize;
        let mut push = |track_id: u32,
                        kind: FrameKind,
                        dts: i64,
                        pts: i64,
                        dur: Option<i64>,
                        corrupted: bool| {
            let mut f = mk_frame(&key, next_id, TrackId(track_id), kind, dts, pts, dur);
            f.is_corrupted = corrupted;
            next_id += 1;
            frames.push(f);
        };

        // 72 reordered video frames across 4 GOPs, with a mid-stream evicted gap
        // in GOP 1, a corrupted frame in GOP 2, a DTS rollback in GOP 3, a tail
        // gap drained only at finish() in GOP 4, and interleaved audio.
        let mut dts_ms = 0i64;
        let mut audio_ts = 0i64;
        for gop in 0..4usize {
            let base = gop * 18;
            for local in pyramid_decode_order(18) {
                let pts_idx = base + local;
                let mut pts_ms = pts_idx as i64 * 33;
                if gop == 1 && local >= 9 {
                    pts_ms += 400; // evicted mid-stream gap
                }
                if gop == 3 && local >= 12 {
                    pts_ms += 450; // tail gap drained only at finish()
                }
                let kind = if local == 0 {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                };
                if gop == 2 && local == 0 {
                    dts_ms -= 50; // intentional DTS rollback
                }
                let corrupted = gop == 2 && local == 3;
                push(0, kind, dts_ms, pts_ms, Some(33), corrupted);
                push(1, FrameKind::Audio, audio_ts, audio_ts, Some(21), false);
                dts_ms += 33;
                audio_ts += 21;
            }
        }
        // Final audio frame with a genuine gap.
        push(
            1,
            FrameKind::Audio,
            audio_ts + 500,
            audio_ts + 500,
            Some(21),
            false,
        );

        let config = DoctorConfig::default();
        let mut offline_frames = frames.clone();
        let offline = StreamDoctor::analyze(&tracks, &mut offline_frames, &config);
        assert!(offline.iter().any(|d| d.code == "PTS_DISCONTINUITY"));
        assert!(offline.iter().any(|d| d.code == "DTS_ROLLBACK"));
        assert!(offline.iter().any(|d| d.code == "CORRUPTED_FRAME"));

        for chunk in [1usize, 2, 3, 5, 7, 13, 31, 32, 33, 50] {
            let mut inc_frames = frames.clone();
            let mut doctor = StreamDoctor::default();
            let mut issues = Vec::new();
            for batch in inc_frames.chunks_mut(chunk) {
                doctor.push_frames(&tracks, batch, &config, &mut issues);
            }
            doctor.finish(&config, &mut issues);
            assert_eq!(issues, offline, "diagnostics diverged for chunk={chunk}");
            assert_eq!(
                inc_frames, offline_frames,
                "frames diverged for chunk={chunk}"
            );
        }

        // Verify SessionBuilder one-shot vs incremental snapshot_appended + snapshot_final
        // parity on a real reordered MP4 draft with a genuine gap.
        let bytes = tokio_util::bytes::Bytes::from(build_reordered_h264_mp4(3, 19, Some(25..35)));
        let source = crate::ByteSource::from_bytes("gap.mp4", bytes);
        let full_draft = crate::ingest::ingest_source(&source, crate::formats::MP4).unwrap();
        let one_shot =
            crate::SessionBuilder::new(crate::formats::MP4, crate::SessionOrigin::Recording)
                .finish(source.clone(), full_draft.clone())
                .unwrap();
        assert_eq!(
            one_shot
                .diagnostics
                .iter()
                .filter(|d| d.code == "PTS_DISCONTINUITY")
                .count(),
            1
        );

        for split in [1usize, 10, 32, full_draft.frames.len() - 1] {
            let mut inc_draft = full_draft.clone();
            let rest = inc_draft.frames.split_off(split);
            let mut builder = crate::SessionBuilder::new(
                crate::formats::MP4,
                crate::SessionOrigin::LiveTransport,
            );
            let _ = builder
                .snapshot_appended(source.clone(), &mut inc_draft)
                .unwrap();
            for f in rest {
                inc_draft.frames.push(f);
            }
            let finalized = builder
                .snapshot_final(source.clone(), &mut inc_draft)
                .unwrap();
            assert_eq!(
                finalized.diagnostics, one_shot.diagnostics,
                "builder diagnostics diverged for split={split}"
            );
            assert_eq!(
                finalized.frames, one_shot.frames,
                "builder frames diverged for split={split}"
            );
            assert!(
                builder
                    .finish_diagnostics_if_changed(source.clone(), &mut inc_draft)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                builder
                    .snapshot_final(source.clone(), &mut inc_draft)
                    .unwrap()
                    .diagnostics,
                one_shot.diagnostics
            );
        }
    }

    #[test]
    fn av_sync_drift_is_scoped_by_clock_period_and_earliest_track() {
        use std::num::NonZeroU32;

        use media_core::sample::{SampleClock, SamplePayload, SampleSource, SourceSpan};

        let (video, audio, key) = test_video_and_audio_tracks();
        let mk_mp4_record =
            |seq: u64, dts_ms: u64, pts_ms: u64, dur_ms: u32| crate::ingest::mp4::Mp4Record {
                duration_omitted: false,
                inspection_only: false,
                sync: None,
                av2_direct_layer: None,
                edited_ns: None,
                delivered: false,
                gap_before: false,
                status: crate::ingest::mp4::Mp4DescriptionStatus::Supported,
                init: PacketId(0),
                source: SampleSource {
                    description_index: 1,
                    generation: 0,
                    track_id: 1,
                    payload: SamplePayload::Data {
                        span: SourceSpan { offset: 0, size: 1 },
                        clock: SampleClock {
                            timescale: NonZeroU32::new(1000).unwrap(),
                            dts: dts_ms,
                            composition_offset: pts_ms as i64 - dts_ms as i64,
                            duration: dur_ms,
                        },
                    },
                },
                discontinuity_sequence: Some(seq),
                dts_ns: dts_ms * 1_000_000,
                pts_ns: pts_ms * 1_000_000,
                config: None,
                audible_samples: None,
                presentation: None,
            };
        let push_mp4 = |draft: &mut crate::ingest::IngestDraft,
                        track_id: u32,
                        kind: FrameKind,
                        seq: u64,
                        dts_ms: u64,
                        pts_ms: u64,
                        dur_ms: u32| {
            let id = draft.frames.len();
            let frame = mk_frame(
                &key,
                id,
                TrackId(track_id),
                kind,
                dts_ms as i64,
                pts_ms as i64,
                Some(i64::from(dur_ms)),
            );
            draft
                .container_configs
                .mp4
                .frames
                .insert(frame.id, mk_mp4_record(seq, dts_ms, pts_ms, dur_ms));
            draft.frames.push(frame);
        };
        let source = crate::ByteSource::from_bytes("periods.mp4", tokio_util::bytes::Bytes::new());

        // Subcase A: HLS discontinuity + new moov allocates new TrackIds.
        // Period 1 video (< 33 frames) stays buffered while Period 1 audio locks 10_000ms.
        // Period 2 starts at 0ms and evicts video first; must not compare across periods.
        let mut tracks = vec![video.clone(), audio.clone()];
        let mut v2 = video.clone();
        v2.id = TrackId(2);
        let mut a2 = audio.clone();
        a2.id = TrackId(3);
        tracks.extend([v2, a2]);
        let mut draft_a = crate::ingest::IngestDraft {
            tracks,
            ..Default::default()
        };
        for i in 0..20u64 {
            push_mp4(
                &mut draft_a,
                0,
                if i == 0 {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                },
                1,
                10_000 + i * 33,
                10_000 + i * 33,
                33,
            );
        }
        for i in 0..30u64 {
            push_mp4(
                &mut draft_a,
                1,
                FrameKind::Audio,
                1,
                10_000 + i * 21,
                10_000 + i * 21,
                21,
            );
        }
        let split_a = draft_a.frames.len();
        for i in 0..40u64 {
            push_mp4(
                &mut draft_a,
                2,
                if i == 0 {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                },
                2,
                i * 33,
                i * 33,
                33,
            );
        }
        for i in 0..50u64 {
            push_mp4(&mut draft_a, 3, FrameKind::Audio, 2, i * 21, i * 21, 21);
        }
        let one_shot_a =
            crate::SessionBuilder::new(crate::formats::MP4, crate::SessionOrigin::Recording)
                .finish(source.clone(), draft_a.clone())
                .unwrap();
        assert!(
            one_shot_a
                .diagnostics
                .iter()
                .all(|d| !matches!(d.code.as_str(), "AV_SYNC_DRIFT" | "PTS_DISCONTINUITY")),
            "unexpected diagnostics in subcase A: {:?}",
            one_shot_a.diagnostics
        );
        let mut inc_a = draft_a.clone();
        let rest_a = inc_a.frames.split_off(split_a);
        let mut builder_a =
            crate::SessionBuilder::new(crate::formats::MP4, crate::SessionOrigin::LiveTransport);
        let _ = builder_a
            .snapshot_appended(source.clone(), &mut inc_a)
            .unwrap();
        for frame in rest_a {
            inc_a.frames.push(frame);
        }
        let finalized_a = builder_a
            .snapshot_final(source.clone(), &mut inc_a)
            .unwrap();
        assert_eq!(finalized_a.diagnostics, one_shot_a.diagnostics);

        // Subcase B: Same TrackIds; Period 1 is audio-only at 10_000ms, Period 2 resets to 0ms.
        let mut draft_b = crate::ingest::IngestDraft {
            tracks: vec![video.clone(), audio.clone()],
            ..Default::default()
        };
        for i in 0..10u64 {
            push_mp4(
                &mut draft_b,
                1,
                FrameKind::Audio,
                1,
                10_000 + i * 21,
                10_000 + i * 21,
                21,
            );
        }
        for i in 0..40u64 {
            push_mp4(
                &mut draft_b,
                0,
                if i == 0 {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                },
                2,
                i * 33,
                i * 33,
                33,
            );
            push_mp4(&mut draft_b, 1, FrameKind::Audio, 2, i * 21, i * 21, 21);
        }
        let session_b =
            crate::SessionBuilder::new(crate::formats::MP4, crate::SessionOrigin::Recording)
                .finish(source.clone(), draft_b)
                .unwrap();
        assert!(
            session_b
                .diagnostics
                .iter()
                .all(|d| d.code != "AV_SYNC_DRIFT"),
            "unexpected AV_SYNC_DRIFT in subcase B: {:?}",
            session_b.diagnostics
        );

        // Subcase C: Same period (None); early multi-moov rendition switch before TrackId(0) evicts.
        let mut v_switch = video.clone();
        v_switch.id = TrackId(2);
        let tracks_c = [video.clone(), audio.clone(), v_switch];
        let mut frames_c = Vec::new();
        for i in 0..20usize {
            let id = frames_c.len();
            frames_c.push(mk_frame(
                &key,
                id,
                TrackId(0),
                if i == 0 {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                },
                i as i64 * 33,
                i as i64 * 33,
                Some(33),
            ));
        }
        for i in 0..20usize {
            let id = frames_c.len();
            frames_c.push(mk_frame(
                &key,
                id,
                TrackId(1),
                FrameKind::Audio,
                i as i64 * 21,
                i as i64 * 21,
                Some(21),
            ));
        }
        for i in 0..40usize {
            let id = frames_c.len();
            let ts = 660 + i as i64 * 33;
            frames_c.push(mk_frame(
                &key,
                id,
                TrackId(2),
                if i == 0 {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                },
                ts,
                ts,
                Some(33),
            ));
        }
        let issues_c = StreamDoctor::analyze(&tracks_c, &mut frames_c, &DoctorConfig::default());
        assert!(
            issues_c.iter().all(|d| d.code != "AV_SYNC_DRIFT"),
            "unexpected AV_SYNC_DRIFT in subcase C: {issues_c:?}"
        );

        // Subcase D: Genuine initial drift in Period 2 (video 500ms vs audio 0ms) is still reported once.
        let mut draft_d = crate::ingest::IngestDraft {
            tracks: vec![video, audio],
            ..Default::default()
        };
        for i in 0..10u64 {
            push_mp4(
                &mut draft_d,
                0,
                if i == 0 {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                },
                1,
                10_000 + i * 33,
                10_000 + i * 33,
                33,
            );
            push_mp4(
                &mut draft_d,
                1,
                FrameKind::Audio,
                1,
                10_000 + i * 21,
                10_000 + i * 21,
                21,
            );
        }
        for i in 0..10u64 {
            push_mp4(
                &mut draft_d,
                0,
                if i == 0 {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                },
                2,
                500 + i * 33,
                500 + i * 33,
                33,
            );
            push_mp4(&mut draft_d, 1, FrameKind::Audio, 2, i * 21, i * 21, 21);
        }
        let session_d =
            crate::SessionBuilder::new(crate::formats::MP4, crate::SessionOrigin::Recording)
                .finish(source, draft_d)
                .unwrap();
        let drifts: Vec<_> = session_d
            .diagnostics
            .iter()
            .filter(|d| d.code == "AV_SYNC_DRIFT")
            .collect();
        assert_eq!(drifts.len(), 1, "diagnostics: {:?}", session_d.diagnostics);
        assert!(drifts[0].title.contains("500ms"), "{}", drifts[0].title);
        assert!(
            drifts[0].detail.contains("Discontinuity sequence 2"),
            "{}",
            drifts[0].detail
        );
    }

    #[test]
    fn overlapping_frame_intervals_do_not_regress_coverage_frontier() {
        let (video, _, key) = test_video_and_audio_tracks();
        let tracks = [video];
        let config = DoctorConfig::default();

        // Short overlapping frame [100, 133) inside [0, 1000) must not pull frontier back to 133ms.
        let mut clean = vec![
            mk_frame(&key, 0, TrackId(0), FrameKind::VideoKey, 0, 0, Some(1_000)),
            mk_frame(
                &key,
                1,
                TrackId(0),
                FrameKind::VideoDelta,
                33,
                100,
                Some(33),
            ),
            mk_frame(
                &key,
                2,
                TrackId(0),
                FrameKind::VideoDelta,
                66,
                1_000,
                Some(33),
            ),
        ];
        let issues = StreamDoctor::analyze(&tracks, &mut clean, &config);
        assert!(issues.is_empty(), "unexpected issues: {issues:?}");

        // Genuine gap after overlap is measured from frame #0's 1000ms end, not frame #1's 133ms end.
        let mut gapped = vec![
            mk_frame(&key, 0, TrackId(0), FrameKind::VideoKey, 0, 0, Some(1_000)),
            mk_frame(
                &key,
                1,
                TrackId(0),
                FrameKind::VideoDelta,
                33,
                100,
                Some(33),
            ),
            mk_frame(
                &key,
                2,
                TrackId(0),
                FrameKind::VideoDelta,
                66,
                1_400,
                Some(33),
            ),
        ];
        let issues = StreamDoctor::analyze(&tracks, &mut gapped, &config);
        assert_eq!(issues.len(), 1, "issues: {issues:?}");
        assert_eq!(issues[0].code, "PTS_DISCONTINUITY");
        assert!(issues[0].title.contains("+400ms"), "{}", issues[0].title);
        assert!(
            issues[0].detail.contains("1000ms to 1400ms"),
            "{}",
            issues[0].detail
        );
        assert!(
            issues[0].detail.contains("between frame #0"),
            "{}",
            issues[0].detail
        );

        // Late frame behind max_presented_pts_us (50ms < 100ms) after finish() is ignored.
        let mut doctor = StreamDoctor::default();
        let mut inc_issues = Vec::new();
        let mut batch1 = vec![
            mk_frame(&key, 0, TrackId(0), FrameKind::VideoKey, 0, 0, Some(1_000)),
            mk_frame(
                &key,
                1,
                TrackId(0),
                FrameKind::VideoDelta,
                33,
                100,
                Some(33),
            ),
        ];
        doctor.push_frames(&tracks, &mut batch1, &config, &mut inc_issues);
        doctor.finish(&config, &mut inc_issues);
        let mut batch2 = vec![
            mk_frame(&key, 2, TrackId(0), FrameKind::VideoDelta, 66, 50, Some(33)),
            mk_frame(
                &key,
                3,
                TrackId(0),
                FrameKind::VideoDelta,
                99,
                1_000,
                Some(33),
            ),
        ];
        doctor.push_frames(&tracks, &mut batch2, &config, &mut inc_issues);
        doctor.finish(&config, &mut inc_issues);
        assert!(inc_issues.is_empty(), "unexpected issues: {inc_issues:?}");
    }

    #[test]
    fn finish_diagnostics_if_changed_publishes_and_reindexes_non_media_appends() {
        let (video, _, key) = test_video_and_audio_tracks();
        let source = crate::ByteSource::from_bytes(
            "non-media.bin",
            tokio_util::bytes::Bytes::from(vec![0u8; 64]),
        );

        // Subcase A: no pending diagnostics, appended TransportEvent and SignalingEvent.
        let mut draft_a = crate::ingest::IngestDraft {
            tracks: vec![video.clone()],
            frames: vec![mk_frame(
                &key,
                0,
                TrackId(0),
                FrameKind::VideoKey,
                0,
                0,
                Some(33),
            )]
            .into(),
            ..Default::default()
        };
        let mut builder_a =
            crate::SessionBuilder::new(crate::formats::MP4, crate::SessionOrigin::LiveTransport);
        let _ = builder_a
            .snapshot_appended(source.clone(), &mut draft_a)
            .unwrap();
        draft_a.transport.push(crate::TransportEvent {
            id: crate::TransportId(0),
            index: 0,
            timestamp_us: 0,
            direction: "Rx".to_owned(),
            protocol: "UDP".to_owned(),
            summary: "t".to_owned(),
            byte_range: 10..20,
            inspect_target: crate::InspectTarget::RawBytes,
            wire: None,
        });
        draft_a.signaling.push(crate::SignalingEvent {
            id: crate::SignalingId(0),
            index: 0,
            timestamp_us: 0,
            direction: "Rx".to_owned(),
            protocol: "RTSP".to_owned(),
            summary: "s".to_owned(),
            byte_range: 20..30,
            frame_id: None,
            inspect_target: crate::InspectTarget::RawBytes,
            evidence: analyzer_core::SignalingEvidence::Metadata,
        });
        let updated_a = builder_a
            .finish_diagnostics_if_changed(source.clone(), &mut draft_a)
            .unwrap()
            .expect("must publish appended transport and signaling records");
        assert_eq!(updated_a.transport.len(), 1);
        assert_eq!(updated_a.signaling.len(), 1);
        assert_eq!(
            updated_a.anchor_at_offset(12),
            Some(crate::EntityAnchor::Transport(crate::TransportId(0)))
        );
        assert_eq!(
            updated_a.anchor_at_offset(22),
            Some(crate::EntityAnchor::Signaling(crate::SignalingId(0)))
        );

        // Subcase B: buffered PTS_DISCONTINUITY plus appended TransportEvent.
        let mut draft_b = crate::ingest::IngestDraft {
            tracks: vec![video],
            frames: vec![
                mk_frame(&key, 0, TrackId(0), FrameKind::VideoKey, 0, 0, Some(33)),
                mk_frame(
                    &key,
                    1,
                    TrackId(0),
                    FrameKind::VideoDelta,
                    33,
                    600,
                    Some(33),
                ),
            ]
            .into(),
            ..Default::default()
        };
        let mut builder_b =
            crate::SessionBuilder::new(crate::formats::MP4, crate::SessionOrigin::LiveTransport);
        let prefix_b = builder_b
            .snapshot_appended(source.clone(), &mut draft_b)
            .unwrap();
        assert!(
            prefix_b
                .diagnostics
                .iter()
                .all(|d| d.code != "PTS_DISCONTINUITY")
        );
        draft_b.transport.push(crate::TransportEvent {
            id: crate::TransportId(0),
            index: 0,
            timestamp_us: 0,
            direction: "Rx".to_owned(),
            protocol: "UDP".to_owned(),
            summary: "t".to_owned(),
            byte_range: 10..20,
            inspect_target: crate::InspectTarget::RawBytes,
            wire: None,
        });
        let updated_b = builder_b
            .finish_diagnostics_if_changed(source, &mut draft_b)
            .unwrap()
            .expect("must publish flushed diagnostic and transport record");
        assert!(
            updated_b
                .diagnostics
                .iter()
                .any(|d| d.code == "PTS_DISCONTINUITY")
        );
        assert_eq!(
            updated_b.anchor_at_offset(12),
            Some(crate::EntityAnchor::Transport(crate::TransportId(0)))
        );
    }

    #[test]
    fn reset_diagnostics_replay_preserves_dense_ids_with_multiple_av_sync_drifts() {
        use std::num::NonZeroU32;

        use media_core::sample::{SampleClock, SamplePayload, SampleSource, SourceSpan};

        let (video, audio, key) = test_video_and_audio_tracks();
        let source = crate::ByteSource::from_bytes("replay.mp4", tokio_util::bytes::Bytes::new());
        let mut draft = crate::ingest::IngestDraft {
            tracks: vec![video, audio],
            ..Default::default()
        };
        let mut push_mp4 = |track_id: u32,
                            kind: FrameKind,
                            seq: u64,
                            dts_ms: u64,
                            pts_ms: u64,
                            dur_ms: u32,
                            is_corrupted: bool| {
            let id = draft.frames.len();
            let mut frame = mk_frame(
                &key,
                id,
                TrackId(track_id),
                kind,
                dts_ms as i64,
                pts_ms as i64,
                Some(i64::from(dur_ms)),
            );
            frame.is_corrupted = is_corrupted;
            let frame_id = frame.id;
            draft.container_configs.mp4.frames.insert(
                frame_id,
                crate::ingest::mp4::Mp4Record {
                    duration_omitted: false,
                    inspection_only: false,
                    sync: None,
                    av2_direct_layer: None,
                    edited_ns: None,
                    delivered: false,
                    gap_before: false,
                    status: crate::ingest::mp4::Mp4DescriptionStatus::Supported,
                    init: PacketId(0),
                    source: SampleSource {
                        description_index: 1,
                        generation: 0,
                        track_id: 1,
                        payload: SamplePayload::Data {
                            span: SourceSpan { offset: 0, size: 1 },
                            clock: SampleClock {
                                timescale: NonZeroU32::new(1000).unwrap(),
                                dts: dts_ms,
                                composition_offset: pts_ms as i64 - dts_ms as i64,
                                duration: dur_ms,
                            },
                        },
                    },
                    discontinuity_sequence: Some(seq),
                    dts_ns: dts_ms * 1_000_000,
                    pts_ns: pts_ms * 1_000_000,
                    config: None,
                    audible_samples: None,
                    presentation: None,
                },
            );
            draft.frames.push(frame);
            frame_id
        };

        // 34 frames per period ensures Period 1's AV_SYNC_DRIFT (seq 1) fires before
        // `corrupted_a`, placing CORRUPTED_FRAME strictly between the two AV_SYNC_DRIFTs.
        let mut corrupted_a = None;
        for i in 0..34u64 {
            let fid = push_mp4(
                0,
                if i == 0 {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                },
                1,
                500 + i * 33,
                500 + i * 33,
                33,
                i == 33,
            );
            if i == 33 {
                corrupted_a = Some(fid);
            }
            push_mp4(1, FrameKind::Audio, 1, i * 21, i * 21, 21, false);
        }
        let corrupted_a = corrupted_a.expect("corrupted_a present");

        let mut corrupted_b = None;
        for i in 0..34u64 {
            let fid = push_mp4(
                0,
                if i == 0 {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                },
                2,
                600 + i * 33,
                600 + i * 33,
                33,
                false,
            );
            if i == 33 {
                corrupted_b = Some(fid);
            }
            push_mp4(1, FrameKind::Audio, 2, i * 21, i * 21, 21, false);
        }
        let corrupted_b = corrupted_b.expect("corrupted_b present");

        let assert_dense_ids = |session: &AnalysisSession| {
            for (i, d) in session.diagnostics.iter().enumerate() {
                assert_eq!(
                    d.id,
                    DiagnosticId(i as u32),
                    "non-dense diagnostic id at {i}: {:?}",
                    session.diagnostics
                );
            }
        };

        let mut builder =
            crate::SessionBuilder::new(crate::formats::MP4, crate::SessionOrigin::LiveTransport);
        let first = builder.snapshot_final(source.clone(), &mut draft).unwrap();
        assert_dense_ids(&first);
        let drifts: Vec<_> = first
            .diagnostics
            .iter()
            .filter(|d| d.code == "AV_SYNC_DRIFT")
            .collect();
        assert_eq!(drifts.len(), 2, "diagnostics: {:?}", first.diagnostics);
        assert!(
            drifts
                .iter()
                .any(|d| d.detail.contains("Discontinuity sequence 1")),
            "{drifts:?}"
        );
        assert!(
            drifts
                .iter()
                .any(|d| d.detail.contains("Discontinuity sequence 2")),
            "{drifts:?}"
        );
        assert_eq!(
            first
                .diagnostics
                .iter()
                .map(|d| d.code.as_str())
                .collect::<Vec<_>>(),
            ["AV_SYNC_DRIFT", "CORRUPTED_FRAME", "AV_SYNC_DRIFT"]
        );

        builder.reset_diagnostics();
        let replayed = builder.snapshot_final(source.clone(), &mut draft).unwrap();
        assert_dense_ids(&replayed);
        assert_eq!(replayed.diagnostics, first.diagnostics);
        let issues_a = replayed.issues_for_frame(corrupted_a);
        assert!(issues_a.iter().any(|d| d.code == "CORRUPTED_FRAME"));
        assert!(issues_a.iter().all(|d| d.code != "AV_SYNC_DRIFT"));
        assert_eq!(
            replayed.frame_severity(corrupted_a),
            Some(DiagnosticSeverity::Error)
        );

        // Mutate a Period 2 frame to corrupted and replay again; prior IDs remain stable.
        draft.frames[corrupted_b.0 as usize].is_corrupted = true;
        builder.reset_diagnostics();
        let grown = builder.snapshot_final(source, &mut draft).unwrap();
        assert_dense_ids(&grown);
        for old in &first.diagnostics {
            assert_eq!(
                grown.diagnostics[old.id.0 as usize], *old,
                "existing diagnostic shifted on replay"
            );
        }
        assert!(
            grown
                .issues_for_frame(corrupted_a)
                .iter()
                .any(|d| d.code == "CORRUPTED_FRAME")
        );
        assert_eq!(
            grown.frame_severity(corrupted_a),
            Some(DiagnosticSeverity::Error)
        );
        assert!(
            grown
                .issues_for_frame(corrupted_b)
                .iter()
                .any(|d| d.code == "CORRUPTED_FRAME")
        );
        assert_eq!(
            grown.frame_severity(corrupted_b),
            Some(DiagnosticSeverity::Error)
        );
    }

    #[test]
    fn long_gop_intervals_produce_no_diagnostics_and_record_track_gop_stats() {
        let (video, _, key) = test_video_and_audio_tracks();
        let mut draft = crate::ingest::IngestDraft {
            tracks: vec![video],
            ..Default::default()
        };
        let mut push = |ts: i64, kind: FrameKind| {
            let id = draft.frames.len();
            draft
                .frames
                .push(mk_frame(&key, id, TrackId(0), kind, ts, ts, Some(250)));
        };
        let mut ts = 0i64;
        for i in 0..=65usize {
            if i > 0 {
                let interval = match i {
                    1 => 4_033,
                    65 => 8_333,
                    n => 4_033 + ((n - 1) as i64) * 4_300 / 64,
                };
                let target = ts + interval;
                let mut cur = ts + 250;
                while cur < target {
                    push(cur, FrameKind::VideoDelta);
                    cur += 250;
                }
                ts = target;
            }
            push(ts, FrameKind::VideoKey);
        }
        let session =
            crate::SessionBuilder::new(crate::formats::FLV, crate::SessionOrigin::Recording)
                .finish(
                    crate::ByteSource::from_bytes("long-gop.flv", tokio_util::bytes::Bytes::new()),
                    draft,
                )
                .unwrap();
        assert!(session.diagnostics.is_empty(), "{:?}", session.diagnostics);
        assert!(session.diagnostic_groups().is_empty());
        assert_eq!(session.summary.diagnostic_count(), 0);
        assert_eq!(
            session.track_gop_stats(TrackId(0)),
            Some(crate::TrackGopStats {
                keyframe_count: 66,
                interval_count: 65,
                min_interval_ms: Some(4_033),
                max_interval_ms: Some(8_333),
            })
        );
    }

    #[test]
    fn grouping_prioritizes_late_errors_above_repeated_warnings() {
        let (video, _, key) = test_video_and_audio_tracks();
        let mut draft = crate::ingest::IngestDraft {
            tracks: vec![video],
            ..Default::default()
        };
        let mut ts = 0i64;
        let mut push = |dts: i64, pts: i64, kind: FrameKind, corrupted: bool| {
            let id = draft.frames.len();
            let mut f = mk_frame(&key, id, TrackId(0), kind, dts, pts, Some(33));
            f.is_corrupted = corrupted;
            draft.frames.push(f);
            FrameId(id as u32)
        };
        push(ts, ts, FrameKind::VideoKey, false);
        let mut expected_min_gap = i64::MAX;
        let mut expected_max_gap = i64::MIN;
        for i in 1..=50i64 {
            let gap = 300 + i * 10;
            expected_min_gap = expected_min_gap.min(gap);
            expected_max_gap = expected_max_gap.max(gap);
            ts += 33 + gap;
            push(ts, ts, FrameKind::VideoDelta, false);
        }
        ts += 33;
        let corrupted = push(ts, ts, FrameKind::VideoDelta, true);
        let rollback = push(ts - 10, ts - 10, FrameKind::VideoDelta, false);

        let session =
            crate::SessionBuilder::new(crate::formats::FLV, crate::SessionOrigin::Recording)
                .finish(
                    crate::ByteSource::from_bytes("mixed.flv", tokio_util::bytes::Bytes::new()),
                    draft,
                )
                .unwrap();
        let groups = session.diagnostic_groups();
        assert_eq!(groups.len(), 3, "{groups:?}");
        assert_eq!(groups[0].severity, DiagnosticSeverity::Error);
        assert_eq!(groups[1].severity, DiagnosticSeverity::Error);
        assert_eq!(groups[2].code, "PTS_DISCONTINUITY");
        assert_eq!(groups[2].severity, DiagnosticSeverity::Warning);
        assert_eq!(groups[2].count, 50);
        assert_eq!(groups[2].min_measured_ms, Some(expected_min_gap));
        assert_eq!(groups[2].max_measured_ms, Some(expected_max_gap));
        assert_eq!(groups[2].threshold_ms, Some(250));
        assert_eq!(groups[2].issue_ids.len(), 50);
        assert_eq!(
            groups[2].worst_issue_id,
            *groups[2].issue_ids.last().unwrap()
        );
        let error_codes: Vec<_> = groups[..2].iter().map(|g| g.code.as_str()).collect();
        assert!(error_codes.contains(&"CORRUPTED_FRAME"));
        assert!(error_codes.contains(&"DTS_ROLLBACK"));
        let prioritized = session.prioritized_diagnostics();
        assert_eq!(prioritized.len(), 52);
        let first_two: Vec<_> = prioritized[..2]
            .iter()
            .filter_map(|id| session.diagnostics[id.0 as usize].frame_id)
            .collect();
        assert!(first_two.contains(&corrupted));
        assert!(first_two.contains(&rollback));
    }

    #[test]
    fn submillisecond_pts_gap_with_zero_threshold_reports_nonzero_measured_ms() {
        let (video, _, key) = test_video_and_audio_tracks();
        let source = crate::ByteSource::from_bytes("subms.flv", tokio_util::bytes::Bytes::new());
        let mut draft = crate::ingest::IngestDraft {
            tracks: vec![video],
            ..Default::default()
        };
        let f0 = mk_frame(&key, 0, TrackId(0), FrameKind::VideoKey, 0, 0, Some(33));
        let f1 = mk_frame(&key, 1, TrackId(0), FrameKind::VideoDelta, 33, 33, Some(33));
        draft.frame_times.insert(
            f0.id,
            FrameTime {
                domain: ClockDomain::MediaPts {
                    timescale: 1_000_000,
                },
                ticks: 0,
                elapsed_ticks: 0,
                numerator: 1,
                denominator: 1_000_000,
            },
        );
        draft.frame_times.insert(
            f1.id,
            FrameTime {
                domain: ClockDomain::MediaPts {
                    timescale: 1_000_000,
                },
                ticks: 33_500,
                elapsed_ticks: 33_500,
                numerator: 1,
                denominator: 1_000_000,
            },
        );
        draft.frames.push(f0);
        draft.frames.push(f1);
        let index = crate::index::SessionIndex::build_media(
            crate::formats::FLV,
            false,
            &crate::analyzers(),
            &source,
            &draft,
            None,
            &mut (),
        )
        .unwrap();
        let ctx = DoctorContext {
            origin: SessionOrigin::Recording,
            format: crate::formats::FLV,
            source: &source,
            index: &index,
            containers: &draft.container_configs,
            frame_times: &draft.frame_times,
        };
        let strict = DoctorConfig {
            pts_gap_ms: 0,
            ..DoctorConfig::default()
        };
        let mut doctor = StreamDoctor::default();
        let mut issues = Vec::new();
        doctor.push_indexed_frames(
            &draft.tracks,
            draft.frames.tail_mut(0),
            &strict,
            Some(&ctx),
            &mut issues,
        );
        doctor.finish(&strict, &mut issues);
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].code, "PTS_DISCONTINUITY");
        assert_eq!(issues[0].measured_ms, Some(1));
        assert_eq!(issues[0].threshold_ms, Some(0));
        assert!(issues[0].detail.contains("0.500ms"), "{}", issues[0].detail);
    }

    #[test]
    fn track_gop_stats_resets_on_discontinuity_and_dts_rollback_and_matches_incremental() {
        use std::num::NonZeroU32;

        use media_core::sample::{SampleClock, SamplePayload, SampleSource, SourceSpan};

        let (video, _, key) = test_video_and_audio_tracks();
        let source = crate::ByteSource::from_bytes("gop.mp4", tokio_util::bytes::Bytes::new());
        let mut draft = crate::ingest::IngestDraft {
            tracks: vec![video],
            ..Default::default()
        };
        let mut push_mp4 = |seq: u64, kind: FrameKind, dts_ms: u64| {
            let id = draft.frames.len();
            let frame = mk_frame(
                &key,
                id,
                TrackId(0),
                kind,
                dts_ms as i64,
                dts_ms as i64,
                Some(33),
            );
            draft.container_configs.mp4.frames.insert(
                frame.id,
                crate::ingest::mp4::Mp4Record {
                    duration_omitted: false,
                    inspection_only: false,
                    sync: None,
                    av2_direct_layer: None,
                    edited_ns: None,
                    delivered: false,
                    gap_before: false,
                    status: crate::ingest::mp4::Mp4DescriptionStatus::Supported,
                    init: PacketId(0),
                    source: SampleSource {
                        description_index: 1,
                        generation: 0,
                        track_id: 1,
                        payload: SamplePayload::Data {
                            span: SourceSpan { offset: 0, size: 1 },
                            clock: SampleClock {
                                timescale: NonZeroU32::new(1000).unwrap(),
                                dts: dts_ms,
                                composition_offset: 0,
                                duration: 33,
                            },
                        },
                    },
                    discontinuity_sequence: Some(seq),
                    dts_ns: dts_ms * 1_000_000,
                    pts_ns: dts_ms * 1_000_000,
                    config: None,
                    audible_samples: None,
                    presentation: None,
                },
            );
            draft.frames.push(frame);
        };
        // Period 1: keyframes at 0 and 2000 (interval 2000ms).
        push_mp4(1, FrameKind::VideoKey, 0);
        push_mp4(1, FrameKind::VideoDelta, 500);
        push_mp4(1, FrameKind::VideoKey, 2_000);
        // Period 2 resets clock to 0 (no cross-period interval).
        push_mp4(2, FrameKind::VideoKey, 0);
        push_mp4(2, FrameKind::VideoKey, 5_000);
        // DTS rollback resets GOP baseline (no interval across rollback).
        push_mp4(2, FrameKind::VideoDelta, 1_000);
        push_mp4(2, FrameKind::VideoKey, 1_500);
        push_mp4(2, FrameKind::VideoKey, 5_500);

        let one_shot =
            crate::SessionBuilder::new(crate::formats::MP4, crate::SessionOrigin::Recording)
                .finish(source.clone(), draft.clone())
                .unwrap();
        let expected = Some(crate::TrackGopStats {
            keyframe_count: 6,
            interval_count: 3,
            min_interval_ms: Some(2_000),
            max_interval_ms: Some(5_000),
        });
        assert_eq!(one_shot.track_gop_stats(TrackId(0)), expected);

        let mut inc = draft;
        let rest = inc.frames.split_off(3);
        let mut builder =
            crate::SessionBuilder::new(crate::formats::MP4, crate::SessionOrigin::LiveTransport);
        builder.snapshot_appended(source.clone(), &mut inc).unwrap();
        for frame in rest {
            inc.frames.push(frame);
        }
        let finalized = builder.snapshot_final(source, &mut inc).unwrap();
        assert_eq!(finalized.track_gop_stats(TrackId(0)), expected);
    }

    #[test]
    fn live_mid_gop_join_recovers_with_info_only() {
        let (video, _, key) = test_video_and_audio_tracks();
        let source = crate::ByteSource::from_bytes("live.flv", tokio_util::bytes::Bytes::new());
        let mut draft = crate::ingest::IngestDraft {
            tracks: vec![video],
            ..Default::default()
        };
        draft.frames.push(mk_frame(
            &key,
            0,
            TrackId(0),
            FrameKind::VideoDelta,
            0,
            0,
            Some(33),
        ));
        draft.frames.push(mk_frame(
            &key,
            1,
            TrackId(0),
            FrameKind::VideoDelta,
            33,
            33,
            Some(33),
        ));
        draft.frames.push(mk_frame(
            &key,
            2,
            TrackId(0),
            FrameKind::VideoKey,
            66,
            66,
            Some(33),
        ));
        let session = crate::SessionBuilder::new(crate::formats::FLV, SessionOrigin::LiveTransport)
            .finish(source, draft)
            .unwrap();
        let missing: Vec<_> = session
            .diagnostics
            .iter()
            .filter(|d| d.code == "MISSING_DECODER_CONFIG")
            .collect();
        assert!(
            missing
                .iter()
                .all(|d| d.severity != DiagnosticSeverity::Error),
            "expected no errors after live keyframe recovery: {missing:?}"
        );
        assert!(
            missing
                .iter()
                .any(|d| d.severity == DiagnosticSeverity::Info),
            "expected info diagnostics for pre-keyframe deltas: {missing:?}"
        );
        assert!(session.frames[0].is_error_propagated);
        assert!(session.frames[1].is_error_propagated);
        assert!(!session.frames[2].is_error_propagated);
    }

    #[test]
    fn live_without_keyframe_appends_error_on_finish() {
        let (video, _, key) = test_video_and_audio_tracks();
        let source = crate::ByteSource::from_bytes("live.flv", tokio_util::bytes::Bytes::new());
        let mut draft = crate::ingest::IngestDraft {
            tracks: vec![video],
            ..Default::default()
        };
        draft.frames.push(mk_frame(
            &key,
            0,
            TrackId(0),
            FrameKind::VideoDelta,
            0,
            0,
            Some(33),
        ));
        draft.frames.push(mk_frame(
            &key,
            1,
            TrackId(0),
            FrameKind::VideoDelta,
            33,
            33,
            Some(33),
        ));
        let mut builder =
            crate::SessionBuilder::new(crate::formats::FLV, SessionOrigin::LiveTransport);
        let live_snap = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        let live_missing: Vec<_> = live_snap
            .diagnostics
            .iter()
            .filter(|d| d.code == "MISSING_DECODER_CONFIG")
            .collect();
        assert_eq!(live_missing.len(), 2);
        assert!(
            live_missing
                .iter()
                .all(|d| d.severity == DiagnosticSeverity::Info),
            "{live_missing:?}"
        );
        let finalized = builder.snapshot_final(source, &mut draft).unwrap();
        let final_missing: Vec<_> = finalized
            .diagnostics
            .iter()
            .filter(|d| d.code == "MISSING_DECODER_CONFIG")
            .collect();
        assert_eq!(final_missing.len(), 3, "{final_missing:?}");
        assert_eq!(final_missing[0].severity, DiagnosticSeverity::Info);
        assert_eq!(final_missing[1].severity, DiagnosticSeverity::Info);
        assert_eq!(final_missing[2].severity, DiagnosticSeverity::Error);
        assert_eq!(final_missing[2].frame_id, Some(finalized.frames[0].id));
    }

    #[test]
    fn recording_delta_before_keyframe_emits_error_immediately() {
        let (video, _, key) = test_video_and_audio_tracks();
        let source = crate::ByteSource::from_bytes("rec.flv", tokio_util::bytes::Bytes::new());
        let mut draft = crate::ingest::IngestDraft {
            tracks: vec![video],
            ..Default::default()
        };
        draft.frames.push(mk_frame(
            &key,
            0,
            TrackId(0),
            FrameKind::VideoDelta,
            0,
            0,
            Some(33),
        ));
        draft.frames.push(mk_frame(
            &key,
            1,
            TrackId(0),
            FrameKind::VideoKey,
            33,
            33,
            Some(33),
        ));
        let mut builder = crate::SessionBuilder::new(crate::formats::FLV, SessionOrigin::Recording);
        let snap = builder.snapshot_appended(source, &mut draft).unwrap();
        let errors: Vec<_> = snap
            .diagnostics
            .iter()
            .filter(|d| {
                d.code == "MISSING_DECODER_CONFIG" && d.severity == DiagnosticSeverity::Error
            })
            .collect();
        assert!(!errors.is_empty(), "{:?}", snap.diagnostics);
    }
}
