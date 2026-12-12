use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::model::{
    DiagnosticId, FrameId, FrameKind, MediaFrame, MediaTrack, PacketId, PacketRecord, TrackKind,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorConfig {
    pub max_gop_ms: i64,
    pub pts_gap_ms: i64,
    pub av_drift_ms: i64,
}

impl Default for DoctorConfig {
    fn default() -> Self {
        Self {
            max_gop_ms: 4_000,
            pts_gap_ms: 250,
            av_drift_ms: 150,
        }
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
}

/// Phase-1 Stream Doctor engine detecting container/timestamp/GOP/sync anomalies and flagging
/// reference-chain error propagation across GOP boundaries.
pub struct StreamDoctor;

impl StreamDoctor {
    pub fn analyze(
        tracks: &[MediaTrack],
        frames: &mut [MediaFrame],
        config: &DoctorConfig,
    ) -> Vec<DiagnosticIssue> {
        let mut issues = Vec::new();
        let mut last_dts_by_track: HashMap<u32, i64> = HashMap::new();
        let mut last_pts_by_track: HashMap<u32, i64> = HashMap::new();
        let mut last_keyframe_dts: Option<i64> = None;
        let mut seen_video_key_or_config: HashMap<u32, bool> = HashMap::new();
        let mut video_broken_gop = false;

        let mut first_video_pts: Option<i64> = None;
        let mut first_audio_pts: Option<i64> = None;

        for frame in frames.iter_mut() {
            let track_kind = tracks
                .get(frame.track_id.0 as usize)
                .map(|t| t.kind)
                .unwrap_or(TrackKind::Video);
            let packet_id = frame.packet_ids.first().copied();

            // 1. Track config / keyframe prerequisite + error propagation
            if track_kind == TrackKind::Video {
                match frame.kind {
                    FrameKind::Config => {
                        seen_video_key_or_config.insert(frame.track_id.0, true);
                    }
                    FrameKind::VideoKey => {
                        seen_video_key_or_config.insert(frame.track_id.0, true);
                        video_broken_gop = frame.is_corrupted;

                        if let Some(prev_key_dts) = last_keyframe_dts {
                            let gop_ms = frame.dts_ms - prev_key_dts;
                            if gop_ms > config.max_gop_ms {
                                issues.push(DiagnosticIssue {
                                    id: DiagnosticId(issues.len() as u32),
                                    code: "LONG_GOP".to_owned(),
                                    severity: DiagnosticSeverity::Warning,
                                    title: format!("Oversized GOP ({gop_ms} ms)"),
                                    detail: format!(
                                        "Keyframe interval {gop_ms}ms exceeds configured threshold {}ms at frame #{}",
                                        config.max_gop_ms, frame.index
                                    ),
                                    frame_id: Some(frame.id),
                                    packet_id,
                                    timestamp_ms: Some(frame.pts_ms),
                                });
                            }
                        }
                        last_keyframe_dts = Some(frame.dts_ms);
                    }
                    FrameKind::VideoDelta => {
                        let has_anchor = seen_video_key_or_config
                            .get(&frame.track_id.0)
                            .copied()
                            .unwrap_or(false);
                        if !has_anchor {
                            video_broken_gop = true;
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
                            });
                        } else if video_broken_gop && !frame.is_corrupted {
                            frame.is_error_propagated = true;
                        }
                    }
                    _ => {}
                }
            }

            // 2. Corrupted frame detection + poison downstream delta frames until next IDR
            if frame.is_corrupted {
                if track_kind == TrackKind::Video {
                    video_broken_gop = true;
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
                });
            }

            // 3. Per-track DTS rollback & PTS discontinuity
            if frame.kind != FrameKind::Config && frame.kind != FrameKind::Script {
                if let Some(&prev_dts) = last_dts_by_track.get(&frame.track_id.0)
                    && frame.dts_ms < prev_dts
                {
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
                            frame.track_id.0,
                            prev_dts - frame.dts_ms
                        ),
                        frame_id: Some(frame.id),
                        packet_id,
                        timestamp_ms: Some(frame.dts_ms),
                    });
                }
                last_dts_by_track.insert(frame.track_id.0, frame.dts_ms);

                if let Some(&prev_pts) = last_pts_by_track.get(&frame.track_id.0) {
                    let gap = frame.pts_ms - prev_pts;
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
                        });
                    }
                }
                last_pts_by_track.insert(frame.track_id.0, frame.pts_ms);

                if track_kind == TrackKind::Video && first_video_pts.is_none() {
                    first_video_pts = Some(frame.pts_ms);
                } else if track_kind == TrackKind::Audio && first_audio_pts.is_none() {
                    first_audio_pts = Some(frame.pts_ms);
                }
            }
        }

        // 4. Initial A/V clock offset check
        if let (Some(v_pts), Some(a_pts)) = (first_video_pts, first_audio_pts) {
            let drift = (v_pts - a_pts).abs();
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
                });
            }
        }

        issues
    }

    /// Analyze packet-level anomalies (such as RTP sequence gaps and reordering).
    pub fn analyze_packets(packets: &[PacketRecord]) -> Vec<DiagnosticIssue> {
        let mut issues = Vec::new();
        let mut last_seq_by_stream: HashMap<&str, u16> = HashMap::new();

        for pkt in packets {
            if !pkt.protocol.starts_with("RTP") {
                continue;
            }
            let Some(seq_u32) = pkt.seq else {
                continue;
            };
            let seq = seq_u32 as u16;
            if let Some(&prev) = last_seq_by_stream.get(pkt.protocol.as_str()) {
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
                    });
                    // Do not regress highest seen seq on out-of-order arrival.
                    continue;
                }
            }
            last_seq_by_stream.insert(pkt.protocol.as_str(), seq);
        }

        issues
    }
}
