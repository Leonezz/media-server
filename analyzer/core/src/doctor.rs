use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::{
    InputFormat, PictureReferences,
    index::references::ReferenceIndex,
    model::{
        DiagnosticId, FrameId, FrameKind, MediaFrame, MediaTrack, PacketId, PacketRecord, TrackKind,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Info,
}

impl DiagnosticSeverity {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warning => "WARN",
            Self::Info => "INFO",
        }
    }
}

/// Delivery context that determines whether threshold crossings are descriptive
/// observations or contextual delivery warnings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorProfile {
    /// Local recording / VOD: long keyframe intervals are descriptive seekability observations (`Info`).
    #[default]
    Recording,
    /// Live stream or explicit delivery target: exceeding the keyframe interval target is a `Warning`.
    LiveDelivery,
}

impl DoctorProfile {
    #[inline]
    pub const fn for_origin(origin: crate::SessionOrigin) -> Self {
        match origin {
            crate::SessionOrigin::Recording => Self::Recording,
            crate::SessionOrigin::LiveTransport | crate::SessionOrigin::ReconstructedFlv => {
                Self::LiveDelivery
            }
        }
    }

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::LiveDelivery => "live_delivery",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorConfig {
    pub profile: DoctorProfile,
    pub max_gop_ms: i64,
    pub pts_gap_ms: i64,
    pub av_drift_ms: i64,
}

impl DoctorConfig {
    pub const fn for_profile(profile: DoctorProfile) -> Self {
        Self {
            profile,
            max_gop_ms: 4_000,
            pts_gap_ms: 250,
            av_drift_ms: 150,
        }
    }

    pub const fn for_origin(origin: crate::SessionOrigin) -> Self {
        Self::for_profile(DoctorProfile::for_origin(origin))
    }

    pub const fn with_profile(mut self, profile: DoctorProfile) -> Self {
        self.profile = profile;
        self
    }

    pub const fn with_max_gop_ms(mut self, max_gop_ms: i64) -> Self {
        self.max_gop_ms = max_gop_ms;
        self
    }
}

impl Default for DoctorConfig {
    fn default() -> Self {
        Self::for_profile(DoctorProfile::Recording)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticIssue {
    pub id: DiagnosticId,
    pub code: String,
    pub severity: DiagnosticSeverity,
    pub title: String,
    pub detail: String,
    pub frame_id: Option<FrameId>,
    pub packet_id: Option<PacketId>,
    pub timestamp_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_ms: Option<i64>,
}

/// Repeated diagnostics collapsed by stable finding code and track while
/// preserving counts, measured ranges, threshold, worst example, and links to
/// every individual record and timestamp.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticGroup {
    pub code: String,
    pub severity: DiagnosticSeverity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_id: Option<crate::TrackId>,
    pub count: usize,
    pub title: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_measured_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_measured_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold_ms: Option<i64>,
    pub worst_issue_id: DiagnosticId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worst_frame_id: Option<FrameId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worst_packet_id: Option<PacketId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worst_timestamp_ms: Option<i64>,
    pub issue_ids: Vec<DiagnosticId>,
    pub timestamps_ms: Vec<i64>,
}

fn issue_location(frame_id: Option<FrameId>, packet_id: Option<PacketId>) -> String {
    match (frame_id, packet_id) {
        (Some(frame), _) => format!("frame #{}", frame.0),
        (None, Some(packet)) => format!("packet #{}", packet.0),
        (None, None) => "session".to_owned(),
    }
}

fn format_range_ms(min_ms: Option<i64>, max_ms: Option<i64>) -> Option<String> {
    match (min_ms, max_ms) {
        (Some(min), Some(max)) if min == max => Some(format!("{max} ms")),
        (Some(min), Some(max)) => Some(format!("{min}–{max} ms")),
        _ => None,
    }
}

fn describe_group(
    code: &str,
    severity: DiagnosticSeverity,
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
    let range = format_range_ms(min_measured_ms, max_measured_ms);
    match (code, severity) {
        ("LONG_GOP", DiagnosticSeverity::Info) => {
            let title = "Long keyframe intervals — higher seek cost".to_owned();
            let summary = match (range, max_measured_ms, threshold_ms) {
                (Some(range), Some(max), Some(threshold)) => format!(
                    "{count} keyframe intervals exceed {threshold} ms reference ({range}; longest {max} ms at {worst_loc}) — higher random-access seek cost."
                ),
                (Some(range), Some(max), None) => format!(
                    "{count} long keyframe intervals ({range}; longest {max} ms at {worst_loc}) — higher random-access seek cost."
                ),
                (_, _, Some(threshold)) => format!(
                    "{count} keyframe intervals exceed {threshold} ms reference (longest at {worst_loc}) — higher random-access seek cost."
                ),
                _ => format!(
                    "{count} long keyframe intervals (longest at {worst_loc}) — higher random-access seek cost."
                ),
            };
            (title, summary)
        }
        ("LONG_GOP", DiagnosticSeverity::Warning) => {
            let title = match threshold_ms {
                Some(threshold) => {
                    format!("Keyframe intervals exceed {threshold} ms delivery target")
                }
                None => "Long keyframe intervals exceed delivery target".to_owned(),
            };
            let summary = match (range, max_measured_ms, threshold_ms) {
                (Some(range), Some(max), Some(threshold)) => format!(
                    "{count} keyframe intervals exceed {threshold} ms live delivery target ({range}; worst {max} ms at {worst_loc}) — increases live join latency, startup delay, and segment switching latency."
                ),
                (Some(range), Some(max), None) => format!(
                    "{count} keyframe intervals exceed live delivery target ({range}; worst {max} ms at {worst_loc}) — increases live join latency, startup delay, and segment switching latency."
                ),
                (_, _, Some(threshold)) => format!(
                    "{count} keyframe intervals exceed {threshold} ms live delivery target (worst at {worst_loc}) — increases live join latency, startup delay, and segment switching latency."
                ),
                _ => format!(
                    "{count} keyframe intervals exceed live delivery target (worst at {worst_loc}) — increases live join latency, startup delay, and segment switching latency."
                ),
            };
            (title, summary)
        }
        ("CORRUPTED_FRAME", _) => (
            format!("{count} corrupted frames"),
            format!("{count} frames failed syntax or payload checks (worst at {worst_loc})."),
        ),
        ("DTS_ROLLBACK", _) => {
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
        ("PTS_DISCONTINUITY", _) => {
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
        ("MISSING_DECODER_CONFIG", _) => (
            format!("{count} frames missing decoder config or keyframe"),
            format!(
                "{count} inter frames appeared before a sequence header or keyframe (worst at {worst_loc})."
            ),
        ),
        ("MISSING_REFERENCE", _) => (
            format!("{count} frames missing reference pictures"),
            format!(
                "{count} pictures have unresolved active reference candidates (worst at {worst_loc})."
            ),
        ),
        ("AV_SYNC_DRIFT", _) => {
            let title = format!("{count} initial A/V PTS offsets");
            let summary = match (range, max_measured_ms, threshold_ms) {
                (Some(range), Some(max), Some(threshold)) => format!(
                    "{count} initial A/V PTS offsets exceed {threshold} ms ({range}; worst {max} ms at {worst_loc})."
                ),
                _ => format!("{count} initial A/V PTS offsets (worst at {worst_loc})."),
            };
            (title, summary)
        }
        ("RTP_SEQ_GAP", _) => (
            format!("{count} RTP sequence gaps"),
            format!("{count} RTP packet-loss gaps detected (worst at {worst_loc})."),
        ),
        ("RTP_OUT_OF_ORDER", _) => (
            format!("{count} out-of-order RTP packets"),
            format!(
                "{count} RTP packets arrived behind the latest sequence number (worst at {worst_loc})."
            ),
        ),
        ("RTP_DUP_SEQ", _) => (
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
    resolve_track: impl Fn(FrameId) -> Option<crate::TrackId>,
) -> Vec<DiagnosticGroup> {
    struct Accumulator<'a> {
        severity: DiagnosticSeverity,
        min_measured_ms: Option<i64>,
        max_measured_ms: Option<i64>,
        threshold_ms: Option<i64>,
        worst: &'a DiagnosticIssue,
        issue_ids: Vec<DiagnosticId>,
        timestamps_ms: Vec<i64>,
    }

    let mut grouped: BTreeMap<(&'a str, Option<crate::TrackId>), Accumulator<'a>> = BTreeMap::new();
    for issue in diagnostics {
        let track_id = issue.frame_id.and_then(&resolve_track);
        let entry = grouped
            .entry((issue.code.as_str(), track_id))
            .or_insert_with(|| Accumulator {
                severity: issue.severity,
                min_measured_ms: None,
                max_measured_ms: None,
                threshold_ms: None,
                worst: issue,
                issue_ids: Vec::new(),
                timestamps_ms: Vec::new(),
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
    }

    let mut groups: Vec<DiagnosticGroup> = grouped
        .into_iter()
        .map(|((code, track_id), acc)| {
            let count = acc.issue_ids.len();
            let threshold_ms = acc.worst.threshold_ms.or(acc.threshold_ms);
            let (title, summary) = describe_group(
                code,
                acc.severity,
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

/// State is scoped to one capture, with independent clocks and prediction chains per track.
#[derive(Debug, Default)]
struct TrackState {
    last_dts: Option<i64>,
    last_pts: Option<i64>,
    last_keyframe_dts: Option<i64>,
    seen_anchor: bool,
    broken_gop: bool,
}

#[derive(Debug, Default)]
pub struct StreamDoctor {
    tracks: HashMap<crate::TrackId, TrackState>,
    last_seq_by_stream: HashMap<String, u16>,
    first_video_pts: Option<i64>,
    first_audio_pts: Option<i64>,
    checked_sync: bool,
}

impl StreamDoctor {
    pub fn analyze(
        tracks: &[MediaTrack],
        frames: &mut [MediaFrame],
        config: &DoctorConfig,
    ) -> Vec<DiagnosticIssue> {
        let mut issues = Vec::new();
        Self::default().push_frames(tracks, frames, config, &mut issues);
        issues
    }

    pub fn analyze_packets(packets: &[PacketRecord]) -> Vec<DiagnosticIssue> {
        let mut issues = Vec::new();
        Self::default().push_packets(packets, &mut issues);
        issues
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
        references: Option<(&ReferenceIndex, InputFormat)>,
        issues: &mut Vec<DiagnosticIssue>,
    ) {
        for frame in frames {
            frame.is_error_propagated = false;
            let state = self.tracks.entry(frame.track_id).or_default();
            let track_kind = tracks
                .get(frame.track_id.0 as usize)
                .map(|t| t.kind)
                .unwrap_or(TrackKind::Video);
            let packet_id = frame.packet_ids.first().copied();

            // 1. Track config / keyframe prerequisite + error propagation
            if track_kind == TrackKind::Video {
                match frame.kind {
                    FrameKind::Config => {
                        state.seen_anchor = true;
                    }
                    FrameKind::VideoKey => {
                        state.seen_anchor = true;
                        state.broken_gop = frame.is_corrupted;

                        if let Some(prev_key_dts) = state.last_keyframe_dts {
                            let gop_ms = frame.dts_ms.saturating_sub(prev_key_dts);
                            if gop_ms > config.max_gop_ms {
                                let (severity, title, detail) = match config.profile {
                                    DoctorProfile::Recording => (
                                        DiagnosticSeverity::Info,
                                        format!(
                                            "Long keyframe interval ({gop_ms} ms) — higher seek cost"
                                        ),
                                        format!(
                                            "Keyframe interval {gop_ms} ms exceeds {} ms seekability reference at frame #{} — increases random-access seek cost.",
                                            config.max_gop_ms, frame.index
                                        ),
                                    ),
                                    DoctorProfile::LiveDelivery => (
                                        DiagnosticSeverity::Warning,
                                        format!(
                                            "Keyframe interval ({gop_ms} ms) exceeds {} ms delivery target",
                                            config.max_gop_ms
                                        ),
                                        format!(
                                            "Keyframe interval {gop_ms} ms exceeds {} ms live delivery target at frame #{} — increases live join latency, startup delay, and segment switching latency.",
                                            config.max_gop_ms, frame.index
                                        ),
                                    ),
                                };
                                issues.push(DiagnosticIssue {
                                    id: DiagnosticId(issues.len() as u32),
                                    code: "LONG_GOP".to_owned(),
                                    severity,
                                    title,
                                    detail,
                                    frame_id: Some(frame.id),
                                    packet_id,
                                    timestamp_ms: Some(frame.pts_ms),
                                    measured_ms: Some(gop_ms),
                                    threshold_ms: Some(config.max_gop_ms),
                                });
                            }
                        }
                        state.last_keyframe_dts = Some(frame.dts_ms);
                    }
                    FrameKind::VideoDelta => {
                        if !state.seen_anchor {
                            state.broken_gop = true;
                            frame.is_error_propagated = true;
                            issues.push(DiagnosticIssue {
                                id: DiagnosticId(issues.len() as u32),
                                code: "MISSING_DECODER_CONFIG".to_owned(),
                                severity: DiagnosticSeverity::Error,
                                title: format!("Delta frame #{} before keyframe/config", frame.index),
                                detail: "Inter frame arrived without an antecedent Sequence Header or IDR keyframe on this track.".to_owned(),
                                frame_id: Some(frame.id),
                                packet_id,
                                timestamp_ms: Some(frame.pts_ms),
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

            // Only a reconstructed list can establish missing candidates.
            // Parsing failures and absent random-access anchors have no list.
            if let Some((index, format)) = references
                && let Some(picture) = index.picture(frame.id)
            {
                Self::check_references(frame, picture, format, issues);
            }

            // 2. Corrupted frame detection + poison downstream delta frames until next IDR
            if frame.is_corrupted {
                if track_kind == TrackKind::Video {
                    state.broken_gop = true;
                }
                issues.push(DiagnosticIssue {
                    id: DiagnosticId(issues.len() as u32),
                    code: "CORRUPTED_FRAME".to_owned(),
                    severity: DiagnosticSeverity::Error,
                    title: format!(
                        "Corrupted {} frame #{}",
                        frame.codec.short_name(),
                        frame.index
                    ),
                    detail: frame.summary.clone(),
                    frame_id: Some(frame.id),
                    packet_id,
                    timestamp_ms: Some(frame.pts_ms),
                    measured_ms: None,
                    threshold_ms: None,
                });
            }

            // 3. Per-track DTS rollback & PTS discontinuity
            if matches!(
                frame.kind,
                FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
            ) {
                if let Some(prev_dts) = state.last_dts
                    && frame.dts_ms < prev_dts
                {
                    let rollback_ms = prev_dts.saturating_sub(frame.dts_ms);
                    issues.push(DiagnosticIssue {
                        id: DiagnosticId(issues.len() as u32),
                        code: "DTS_ROLLBACK".to_owned(),
                        severity: DiagnosticSeverity::Error,
                        title: format!(
                            "DTS non-monotonic rollback on frame #{} ({}ms -> {}ms)",
                            frame.index, prev_dts, frame.dts_ms
                        ),
                        detail: format!(
                            "Track {} decoding timestamp rolled back by {}ms.",
                            frame.track_id.0, rollback_ms
                        ),
                        frame_id: Some(frame.id),
                        packet_id,
                        timestamp_ms: Some(frame.dts_ms),
                        measured_ms: Some(rollback_ms),
                        threshold_ms: None,
                    });
                }
                state.last_dts = Some(frame.dts_ms);

                if let Some(prev_pts) = state.last_pts {
                    let gap = frame.pts_ms.saturating_sub(prev_pts);
                    if gap > config.pts_gap_ms {
                        issues.push(DiagnosticIssue {
                            id: DiagnosticId(issues.len() as u32),
                            code: "PTS_DISCONTINUITY".to_owned(),
                            severity: DiagnosticSeverity::Warning,
                            title: format!("PTS gap +{gap}ms on frame #{}", frame.index),
                            detail: format!(
                                "Presentation timestamp jumped from {prev_pts}ms to {}ms.",
                                frame.pts_ms
                            ),
                            frame_id: Some(frame.id),
                            packet_id,
                            timestamp_ms: Some(frame.pts_ms),
                            measured_ms: Some(gap),
                            threshold_ms: Some(config.pts_gap_ms),
                        });
                    }
                }
                state.last_pts = Some(frame.pts_ms);

                if track_kind == TrackKind::Video && self.first_video_pts.is_none() {
                    self.first_video_pts = Some(frame.pts_ms);
                } else if track_kind == TrackKind::Audio && self.first_audio_pts.is_none() {
                    self.first_audio_pts = Some(frame.pts_ms);
                }
            }
            // Emit once, as soon as the second clock becomes available.
            if !self.checked_sync
                && let (Some(v_pts), Some(a_pts)) = (self.first_video_pts, self.first_audio_pts)
            {
                self.checked_sync = true;
                let drift = v_pts.saturating_sub(a_pts).saturating_abs();
                if drift > config.av_drift_ms {
                    issues.push(DiagnosticIssue {
                        id: DiagnosticId(issues.len() as u32),
                        code: "AV_SYNC_DRIFT".to_owned(),
                        severity: DiagnosticSeverity::Warning,
                        title: format!("Initial A/V PTS offset {drift}ms"),
                        detail: format!(
                            "First video PTS ({v_pts}ms) and first audio PTS ({a_pts}ms) differ by {drift}ms (threshold {}ms).",
                            config.av_drift_ms
                        ),
                        frame_id: None,
                        packet_id: None,
                        timestamp_ms: Some(v_pts.min(a_pts)),
                        measured_ms: Some(drift),
                        threshold_ms: Some(config.av_drift_ms),
                    });
                }
            }
        }
    }

    fn check_references(
        frame: &MediaFrame,
        picture: &PictureReferences,
        format: InputFormat,
        issues: &mut Vec<DiagnosticIssue>,
    ) {
        if picture.skipped_rasl() {
            return;
        }
        let missing = picture.missing_slot_count();
        if missing == 0 {
            return;
        }

        // Collapse repeated slots and dependent slices into one frame warning.
        // An active candidate need not be selected by any coded block.
        for (i, slice) in picture.slices.iter().enumerate() {
            for (list, slots) in slice.lists.iter().enumerate() {
                let Some(slot) = slots.iter().position(Option::is_none) else {
                    continue;
                };
                let packet_id = if format.is_annex_b() {
                    frame
                        .sub_units
                        .iter()
                        .position(|id| *id == slice.sub_unit_id)
                        .and_then(|idx| frame.packet_ids.get(idx).copied())
                } else {
                    None
                };
                let noun = if missing == 1 { "slot" } else { "slots" };
                issues.push(DiagnosticIssue {
                    id: DiagnosticId(issues.len() as u32),
                    code: "MISSING_REFERENCE".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    title: format!("Missing reference on {} frame #{}", frame.codec.short_name(), frame.index),
                    detail: format!(
                        "Slice {} L{list}[{slot}] has no matching picture. This frame has {missing} unresolved active {noun}. Block usage is unknown.",
                        i + 1
                    ),
                    frame_id: Some(frame.id),
                    packet_id,
                    timestamp_ms: Some(frame.pts_ms),
                    measured_ms: None,
                    threshold_ms: None,
                });
                return;
            }
        }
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

        // x265 B picture at POC 2 with its L1 candidate (POC 4) removed.
        // The AUD shares the picture but has no list.
        let units: &[&[u8]] = &[
            &[
                0x42, 1, 1, 1, 0x60, 0, 0, 3, 0, 0x90, 0, 0, 3, 0, 0, 3, 0, 0x1e, 0xa0, 0x30, 0x81,
                5, 0x96, 0x56, 0x59, 0x24, 0xca, 0xf0, 0x16, 0x80, 0x80, 0, 0, 3, 0, 0x80, 0, 0,
                0xc, 0x84,
            ],
            &[0x44, 1, 0xc1, 0x72, 0xb4, 0x22, 0x40],
            &[
                0x28, 1, 0xaf, 0x1d, 0x80, 0x62, 0x78, 0x4b, 0x99, 0x55, 0xcb, 0xb6, 0xce, 0xdb,
            ],
            &[0x46, 1, 0x50],
            &[
                2, 1, 0xe0, 0x44, 0x95, 0x78, 0x61, 0x24, 0xfe, 0x89, 1, 0x5f, 0x4c, 0xb,
            ],
        ];
        let mut raw = Vec::new();
        for unit in units {
            raw.extend_from_slice(&[0, 0, 1]);
            raw.extend_from_slice(unit);
        }
        let source = ByteSource::from_bytes("missing.h265", raw.into());
        let mut draft = ingest_annexb(&source, true).unwrap();
        let mut builder =
            SessionBuilder::new(InputFormat::AnnexBHevc, SessionOrigin::LiveTransport);
        let frames = draft.frames.split_off(3);
        let packets = draft.packets.split_off(3);
        let prefix = builder.snapshot_appended(source.clone(), &mut draft);
        assert!(prefix.diagnostics.is_empty());
        for frame in frames {
            draft.frames.push(frame);
        }
        for packet in packets {
            draft.packets.push(packet);
        }
        let session = builder.snapshot_appended(source.clone(), &mut draft);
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

        let again = builder.snapshot_appended(source.clone(), &mut draft);
        assert_eq!(again.summary, session.summary);
        assert_eq!(again.diagnostics, session.diagnostics);
        builder.reset_diagnostics();
        let replay = builder.snapshot_appended(source.clone(), &mut draft);
        assert_eq!(replay.diagnostics, session.diagnostics);
        let offline =
            AnalysisSession::from_source(source.clone(), InputFormat::AnnexBHevc).unwrap();
        assert_eq!(offline.diagnostics, session.diagnostics);

        // Add an independent issue, then lose the prediction chain. The
        // replacement corruption error must not move the unrelated anchor.
        draft.frames[3].dts_ms = -1;
        builder.reset_diagnostics();
        let before = builder.snapshot_appended(source.clone(), &mut draft);
        assert_eq!(before.diagnostics[1].code, "DTS_ROLLBACK");
        assert_eq!(
            before.frame_severity(FrameId(3)),
            Some(DiagnosticSeverity::Error)
        );

        draft.frames[2].is_corrupted = true;
        builder.reset_diagnostics();
        let damaged = builder.snapshot_appended(source, &mut draft);
        assert!(damaged.reference_error(FrameId(3)).is_some());
        assert_eq!(damaged.diagnostics[0].code, "CORRUPTED_FRAME");
        assert_eq!(damaged.diagnostics[1], before.diagnostics[1]);
        assert_eq!(damaged.summary.warning_count, 0);
        assert_eq!(session.summary.warning_count, 1);
    }

    #[test]
    fn repeated_slots_across_slices_produce_one_warning_for_the_picture() {
        use crate::{PictureDetails, SliceKind, SliceReferences, SubUnitId};
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let frame = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoDelta)
            .unwrap();
        let picture = PictureReferences {
            dpb: Default::default(),
            poc: 4,
            details: PictureDetails::Avc {
                frame_num: 2,
                prediction_poc: 4,
            },
            is_reference: true,
            slices: [0, 1]
                .map(|id| SliceReferences {
                    sub_unit_id: SubUnitId(id),
                    slice_type: SliceKind::P,
                    dependent: false,
                    lists: [vec![Some(FrameId(0)), None, None], vec![]],
                })
                .into(),
        };
        let mut issues = Vec::new();
        StreamDoctor::check_references(frame, &picture, InputFormat::Flv, &mut issues);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].detail.contains("Slice 1 L0[1]"));
        assert!(issues[0].detail.contains("4 unresolved active slots"));
    }

    #[test]
    fn incremental_rules_match_offline_and_isolate_prediction_chains() {
        let session =
            AnalysisSession::from_bytes("test.flv", demo::build_demo_flv_bytes(), None).unwrap();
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

    fn build_long_gop_session(
        origin: crate::SessionOrigin,
        late_error: bool,
    ) -> (AnalysisSession, FrameId, Option<FrameId>) {
        use crate::{ByteSource, SessionBuilder, ingest::IngestDraft};

        let demo =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let key = demo
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .clone();
        let video_track = demo.track(key.track_id).unwrap().clone();
        let mut draft = IngestDraft {
            tracks: vec![video_track],
            ..Default::default()
        };
        let mut push = |ts: i64, kind: FrameKind, is_corrupted: bool| -> FrameId {
            let idx = draft.frames.len();
            let id = FrameId(idx as u32);
            draft.frames.push(MediaFrame {
                id,
                index: idx,
                track_id: TrackId(0),
                dts_ms: ts,
                pts_ms: ts,
                kind,
                is_corrupted,
                sub_units: Vec::new(),
                packet_ids: Vec::new(),
                ..key.clone()
            });
            id
        };
        let mut ts = 0i64;
        let mut last_key = FrameId(0);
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
                    push(cur, FrameKind::VideoDelta, false);
                    cur += 250;
                }
                ts = target;
            }
            last_key = push(ts, FrameKind::VideoKey, false);
        }
        let bad_frame = late_error.then(|| push(ts - 50, FrameKind::VideoDelta, true));
        let source = ByteSource::from_bytes("long-gop.flv", tokio_util::bytes::Bytes::new());
        let session = SessionBuilder::new(InputFormat::Flv, origin).finish(source, draft);
        (session, last_key, bad_frame)
    }

    #[test]
    fn healthy_long_gop_recording_is_grouped_info_without_corruption_claims() {
        use crate::{SessionOrigin, export_doctor_json, export_doctor_markdown};

        let (session, last_key, _) = build_long_gop_session(SessionOrigin::Recording, false);
        assert_eq!(session.doctor_config.profile, DoctorProfile::Recording);
        assert_eq!(session.summary.error_count, 0);
        assert_eq!(session.summary.warning_count, 0);
        assert_eq!(session.summary.info_count, 65);
        assert_eq!(session.summary.actionable_count(), 0);
        assert_eq!(session.summary.diagnostic_count(), 65);
        assert_eq!(session.diagnostics.len(), 65);
        assert!(
            session
                .diagnostics
                .iter()
                .all(|d| d.code == "LONG_GOP" && d.severity == DiagnosticSeverity::Info)
        );

        let groups = session.diagnostic_groups();
        assert_eq!(groups.len(), 1);
        let group = &groups[0];
        assert_eq!(group.code, "LONG_GOP");
        assert_eq!(group.severity, DiagnosticSeverity::Info);
        assert_eq!(group.track_id, Some(TrackId(0)));
        assert_eq!(group.count, 65);
        assert_eq!(group.min_measured_ms, Some(4_033));
        assert_eq!(group.max_measured_ms, Some(8_333));
        assert_eq!(group.threshold_ms, Some(4_000));
        assert_eq!(group.worst_frame_id, Some(last_key));
        assert_eq!(group.issue_ids.len(), 65);
        assert_eq!(group.timestamps_ms.len(), 65);
        assert!(group.summary.to_ascii_lowercase().contains("seek"));
        for forbidden in ["corrupt", "damage", "problem"] {
            assert!(!group.title.to_ascii_lowercase().contains(forbidden));
            assert!(!group.summary.to_ascii_lowercase().contains(forbidden));
        }

        let json: serde_json::Value =
            serde_json::from_str(&export_doctor_json(&session).unwrap()).unwrap();
        assert_eq!(json["doctor_profile"], "recording");
        assert_eq!(json["diagnostic_counts"]["total_events"], 65);
        assert_eq!(json["diagnostic_counts"]["group_count"], 1);
        assert_eq!(json["diagnostic_counts"]["error_count"], 0);
        assert_eq!(json["diagnostic_counts"]["warning_count"], 0);
        assert_eq!(json["diagnostic_counts"]["info_count"], 65);
        assert_eq!(json["diagnostic_groups"].as_array().unwrap().len(), 1);
        assert_eq!(json["diagnostics"].as_array().unwrap().len(), 65);

        let md = export_doctor_markdown(&session);
        assert!(
            md.contains("0 errors, 0 warnings, 65 observations (65 total events across 1 group)")
        );
        assert!(md.contains("## Diagnostic Groups (1 group, 65 events)"));
        assert!(md.contains("## Individual Diagnostics (65)"));
        assert!(md.contains("4033–8333 ms"));
        assert!(md.contains("seek"));
        for forbidden in ["corrupt", "damage"] {
            assert!(!md.to_ascii_lowercase().contains(forbidden));
        }
    }

    #[test]
    fn live_delivery_and_reanalyze_report_long_gop_as_contextual_warning() {
        use crate::SessionOrigin;

        let (recording, _, _) = build_long_gop_session(SessionOrigin::Recording, false);
        let (live_default, _, _) = build_long_gop_session(SessionOrigin::LiveTransport, false);
        let (reconstructed, _, _) = build_long_gop_session(SessionOrigin::ReconstructedFlv, false);
        let reanalyzed =
            recording.reanalyze(DoctorConfig::for_profile(DoctorProfile::LiveDelivery));

        for session in [&live_default, &reconstructed, &reanalyzed] {
            assert_eq!(session.doctor_config.profile, DoctorProfile::LiveDelivery);
            assert_eq!(session.summary.error_count, 0);
            assert_eq!(session.summary.warning_count, 65);
            assert_eq!(session.summary.info_count, 0);
            let groups = session.diagnostic_groups();
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0].severity, DiagnosticSeverity::Warning);
            assert_eq!(groups[0].threshold_ms, Some(4_000));
            assert!(groups[0].summary.contains("4000 ms"));
            assert!(groups[0].summary.contains("join latency"));
        }
        assert_eq!(reanalyzed.diagnostics, live_default.diagnostics);
        assert_eq!(reanalyzed.revision, recording.revision + 1);

        let strict = recording.reanalyze(
            DoctorConfig::for_profile(DoctorProfile::LiveDelivery).with_max_gop_ms(2_000),
        );
        let groups = strict.diagnostic_groups();
        assert_eq!(groups[0].severity, DiagnosticSeverity::Warning);
        assert_eq!(groups[0].threshold_ms, Some(2_000));
        assert!(groups[0].title.contains("2000 ms"));
        assert!(groups[0].summary.contains("segment switching latency"));
    }

    #[test]
    fn grouping_sorts_late_errors_before_early_advisories_and_keeps_tracks_separate() {
        use crate::SessionOrigin;

        let (mixed, _, bad_frame) = build_long_gop_session(SessionOrigin::Recording, true);
        let bad_frame = bad_frame.unwrap();
        assert_eq!(mixed.summary.error_count, 2);
        assert_eq!(mixed.summary.warning_count, 0);
        assert_eq!(mixed.summary.info_count, 65);
        assert_eq!(mixed.diagnostics.len(), 67);

        let groups = mixed.diagnostic_groups();
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].code, "CORRUPTED_FRAME");
        assert_eq!(groups[0].severity, DiagnosticSeverity::Error);
        assert_eq!(groups[0].worst_frame_id, Some(bad_frame));
        assert_eq!(groups[1].code, "DTS_ROLLBACK");
        assert_eq!(groups[1].severity, DiagnosticSeverity::Error);
        assert_eq!(groups[1].worst_frame_id, Some(bad_frame));
        assert_eq!(groups[1].min_measured_ms, Some(50));
        assert_eq!(groups[2].code, "LONG_GOP");
        assert_eq!(groups[2].severity, DiagnosticSeverity::Info);
        assert_eq!(groups[2].count, 65);
        assert_eq!(groups[2].issue_ids.len(), 65);

        // Multi-track tie-breaking: severity > count desc > earliest occurrence.
        let synthetic = [
            DiagnosticIssue {
                id: DiagnosticId(0),
                code: "LONG_GOP".into(),
                severity: DiagnosticSeverity::Info,
                title: "t0".into(),
                detail: String::new(),
                frame_id: Some(FrameId(0)),
                packet_id: None,
                timestamp_ms: Some(100),
                measured_ms: Some(5_000),
                threshold_ms: Some(4_000),
            },
            DiagnosticIssue {
                id: DiagnosticId(1),
                code: "LONG_GOP".into(),
                severity: DiagnosticSeverity::Info,
                title: "t1-a".into(),
                detail: String::new(),
                frame_id: Some(FrameId(1)),
                packet_id: None,
                timestamp_ms: Some(200),
                measured_ms: Some(6_000),
                threshold_ms: Some(4_000),
            },
            DiagnosticIssue {
                id: DiagnosticId(2),
                code: "LONG_GOP".into(),
                severity: DiagnosticSeverity::Info,
                title: "t1-b".into(),
                detail: String::new(),
                frame_id: Some(FrameId(1)),
                packet_id: None,
                timestamp_ms: Some(300),
                measured_ms: Some(7_000),
                threshold_ms: Some(4_000),
            },
            DiagnosticIssue {
                id: DiagnosticId(3),
                code: "PTS_DISCONTINUITY".into(),
                severity: DiagnosticSeverity::Warning,
                title: "warn".into(),
                detail: String::new(),
                frame_id: Some(FrameId(0)),
                packet_id: None,
                timestamp_ms: Some(400),
                measured_ms: Some(500),
                threshold_ms: Some(250),
            },
            DiagnosticIssue {
                id: DiagnosticId(4),
                code: "CORRUPTED_FRAME".into(),
                severity: DiagnosticSeverity::Error,
                title: "err".into(),
                detail: String::new(),
                frame_id: Some(FrameId(1)),
                packet_id: None,
                timestamp_ms: Some(500),
                measured_ms: None,
                threshold_ms: None,
            },
        ];
        let ordered = group_diagnostics(synthetic.iter(), |fid| Some(TrackId(fid.0)));
        assert_eq!(
            ordered
                .iter()
                .map(|g| (g.code.as_str(), g.track_id, g.count, g.severity))
                .collect::<Vec<_>>(),
            [
                (
                    "CORRUPTED_FRAME",
                    Some(TrackId(1)),
                    1,
                    DiagnosticSeverity::Error
                ),
                (
                    "PTS_DISCONTINUITY",
                    Some(TrackId(0)),
                    1,
                    DiagnosticSeverity::Warning
                ),
                ("LONG_GOP", Some(TrackId(1)), 2, DiagnosticSeverity::Info),
                ("LONG_GOP", Some(TrackId(0)), 1, DiagnosticSeverity::Info),
            ]
        );
    }
}
