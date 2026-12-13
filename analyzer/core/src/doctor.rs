use std::collections::HashMap;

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
                            prev_dts.saturating_sub(frame.dts_ms)
                        ),
                        frame_id: Some(frame.id),
                        packet_id,
                        timestamp_ms: Some(frame.dts_ms),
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
}
