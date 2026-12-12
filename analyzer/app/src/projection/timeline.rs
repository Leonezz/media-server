use analyzer_core::{
    AnalysisSession, CodecKind, DiagnosticSeverity, EntityAnchor, FrameId, FrameKind,
    InspectTarget, PacketId, TrackId,
};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, ops::Range};

/// Video lane bar in Zone 1 Timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoBarItem {
    pub frame_id: FrameId,
    pub index: usize,
    pub dts_ms: i64,
    pub pts_ms: i64,
    pub cts_ms: i64,
    pub duration_ms: i64,
    pub byte_len: usize,
    pub kind: FrameKind,
    pub is_corrupted: bool,
    pub is_error_propagated: bool,
    pub has_issue: bool,
}

/// Audio lane symmetric pulse item in Zone 1 Timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioPulseItem {
    pub frame_id: FrameId,
    pub index: usize,
    pub dts_ms: i64,
    pub pts_ms: i64,
    pub duration_ms: i64,
    pub byte_len: usize,
    pub is_dtx: bool,
    pub is_corrupted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventPinKind {
    Config,
    Signaling,
    Script,
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventPinItem {
    pub anchor: EntityAnchor,
    pub dts_ms: i64,
    pub label: String,
    pub kind: EventPinKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorPropagationBand {
    pub start_dts_ms: i64,
    pub end_dts_ms: i64,
    pub start_frame_idx: usize,
    pub end_frame_idx: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TimelineCurves {
    pub delta_pts_ms: Vec<(i64, f32)>,
    pub cts_ms: Vec<(i64, f32)>,
    pub bitrate_kbps: Vec<(i64, f32)>,
}

/// Coarse visual/filter category for a unified chronological timeline item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TimelineItemCategory {
    Video,
    Audio,
    Config,
    Signaling,
}

/// Unified chronological timeline element supporting both Codec Frame and Transport Packet
/// dimensions on a single shared axis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineItem {
    pub anchor: EntityAnchor,
    pub index: usize,
    pub timestamp_us: i64,
    pub duration_us: i64,
    pub byte_len: usize,
    pub category: TimelineItemCategory,
    pub is_keyframe: bool,
    pub is_dtx: bool,
    pub is_corrupted: bool,
    pub is_error_propagated: bool,
    pub has_issue: bool,
    pub label: String,
    pub dts_ms: i64,
    pub pts_ms: i64,
    /// Per-track delta, aligned by identity even when different tracks share timestamps.
    pub delta_pts_ms: Option<i64>,
    pub track_id: Option<TrackId>,
    pub frame_id: Option<FrameId>,
    pub packet_id: Option<PacketId>,
}

/// Complete multi-lane projection for Zone 1 Timeline.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TimelineModel {
    pub time_span_ms: Range<i64>,
    pub max_video_bytes: usize,
    pub max_audio_bytes: usize,
    pub video_lane: Vec<VideoBarItem>,
    pub audio_lane: Vec<AudioPulseItem>,
    pub event_markers: Vec<EventPinItem>,
    pub error_bands: Vec<ErrorPropagationBand>,
    pub overlay_series: TimelineCurves,
    pub frame_items: Vec<TimelineItem>,
    pub packet_items: Vec<TimelineItem>,
    pub max_frame_bytes: usize,
    pub max_packet_bytes: usize,
    pub frame_span_us: Range<i64>,
    pub packet_span_us: Range<i64>,
}

/// Build the Zone 1 multi-lane [`TimelineModel`] for `session`.
pub fn build_timeline_model(session: &AnalysisSession) -> TimelineModel {
    let min_dts = session.frames.iter().map(|f| f.dts_ms).min().unwrap_or(0);
    let max_dts = session
        .frames
        .iter()
        .map(|f| f.dts_ms.saturating_add(f.duration_ms.unwrap_or(0)))
        .max()
        .unwrap_or(min_dts);

    let mut model = TimelineModel {
        frame_items: Vec::with_capacity(session.frames.len()),
        packet_items: Vec::with_capacity(session.packets.len()),
        time_span_ms: min_dts..max_dts.max(min_dts.saturating_add(1)),
        ..Default::default()
    };

    let mut bands = HashMap::new();
    let mut previous_pts = HashMap::new();
    let mut next_dts = vec![None; session.frames.len()];
    let mut future = HashMap::new();
    for (idx, frame) in session.frames.iter().enumerate().rev() {
        next_dts[idx] = future.insert(frame.track_id, frame.dts_ms);
    }

    for (idx, frame) in session.frames.iter().enumerate() {
        let has_issue = frame.is_corrupted || session.has_frame_issue(frame.id);
        let byte_len = session.frame_byte_len(frame.id);
        let next_same_track_dts = next_dts[idx];
        let delta_pts_ms = if matches!(
            frame.kind,
            FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
        ) {
            previous_pts
                .insert(frame.track_id, frame.pts_ms)
                .map(|prev| frame.pts_ms.saturating_sub(prev))
        } else {
            None
        };
        let inferred_dur = frame
            .duration_ms
            .or_else(|| next_same_track_dts.map(|n| (n.saturating_sub(frame.dts_ms)).max(1)))
            .unwrap_or(33)
            .max(1);

        match frame.kind {
            FrameKind::VideoKey | FrameKind::VideoDelta => {
                model.max_video_bytes = model.max_video_bytes.max(byte_len);
                model.video_lane.push(VideoBarItem {
                    frame_id: frame.id,
                    index: frame.index,
                    dts_ms: frame.dts_ms,
                    pts_ms: frame.pts_ms,
                    cts_ms: frame.cts_ms,
                    duration_ms: inferred_dur,
                    byte_len,
                    kind: frame.kind,
                    is_corrupted: frame.is_corrupted,
                    is_error_propagated: frame.is_error_propagated,
                    has_issue,
                });

                if let Some(delta) = delta_pts_ms {
                    model
                        .overlay_series
                        .delta_pts_ms
                        .push((frame.dts_ms, delta as f32));
                }
                model
                    .overlay_series
                    .cts_ms
                    .push((frame.dts_ms, frame.cts_ms as f32));
                let kbps = (byte_len as f32 * 8.0) / (inferred_dur as f32).max(1.0);
                model.overlay_series.bitrate_kbps.push((frame.dts_ms, kbps));

                if frame.is_corrupted || frame.is_error_propagated {
                    let band = bands.entry(frame.track_id).or_insert(ErrorPropagationBand {
                        start_dts_ms: frame.dts_ms,
                        end_dts_ms: frame.dts_ms,
                        start_frame_idx: idx,
                        end_frame_idx: idx,
                    });
                    band.end_dts_ms = frame.dts_ms.max(band.start_dts_ms);
                    band.end_frame_idx = idx;
                } else if let Some(band) = bands.remove(&frame.track_id) {
                    model.error_bands.push(band);
                }
            }
            FrameKind::Audio => {
                model.max_audio_bytes = model.max_audio_bytes.max(byte_len);
                let is_dtx = byte_len <= 4 || (frame.codec == CodecKind::Opus && byte_len <= 8);
                model.audio_lane.push(AudioPulseItem {
                    frame_id: frame.id,
                    index: frame.index,
                    dts_ms: frame.dts_ms,
                    pts_ms: frame.pts_ms,
                    duration_ms: inferred_dur,
                    byte_len,
                    is_dtx,
                    is_corrupted: frame.is_corrupted,
                });
            }
            FrameKind::Config => {
                model.event_markers.push(EventPinItem {
                    anchor: EntityAnchor::Frame(frame.id),
                    dts_ms: frame.dts_ms,
                    label: frame.summary.clone(),
                    kind: EventPinKind::Config,
                });
            }
            FrameKind::Signaling => {
                model.event_markers.push(EventPinItem {
                    anchor: EntityAnchor::Frame(frame.id),
                    dts_ms: frame.dts_ms,
                    label: frame.summary.clone(),
                    kind: EventPinKind::Signaling,
                });
            }
            FrameKind::Script => {
                model.event_markers.push(EventPinItem {
                    anchor: EntityAnchor::Frame(frame.id),
                    dts_ms: frame.dts_ms,
                    label: frame.summary.clone(),
                    kind: EventPinKind::Script,
                });
            }
        }

        let category = match frame.kind {
            FrameKind::VideoKey | FrameKind::VideoDelta => TimelineItemCategory::Video,
            FrameKind::Audio => TimelineItemCategory::Audio,
            FrameKind::Config => TimelineItemCategory::Config,
            FrameKind::Script | FrameKind::Signaling => TimelineItemCategory::Signaling,
        };
        let is_dtx = frame.kind == FrameKind::Audio
            && (byte_len <= 4 || (frame.codec == CodecKind::Opus && byte_len <= 8));
        model.max_frame_bytes = model.max_frame_bytes.max(byte_len);
        model.frame_items.push(TimelineItem {
            anchor: EntityAnchor::Frame(frame.id),
            index: frame.index,
            timestamp_us: session.frame_time(frame.id).map_or_else(
                || frame.dts_ms.saturating_mul(1000),
                |time| {
                    time.micros()
                        .saturating_sub(frame.cts_ms.saturating_mul(1000))
                },
            ),
            duration_us: inferred_dur.saturating_mul(1000),
            byte_len,
            category,
            is_keyframe: frame.kind == FrameKind::VideoKey,
            is_dtx,
            is_corrupted: frame.is_corrupted,
            is_error_propagated: frame.is_error_propagated,
            has_issue,
            label: format!(
                "#{} {} {}",
                frame.index,
                frame.kind.short_badge(),
                frame.codec.short_name()
            ),
            dts_ms: frame.dts_ms,
            pts_ms: frame.pts_ms,
            delta_pts_ms,
            track_id: Some(frame.track_id),
            frame_id: Some(frame.id),
            packet_id: frame.packet_ids.first().copied(),
        });
    }

    let min_frame_us = model
        .frame_items
        .iter()
        .map(|i| i.timestamp_us)
        .min()
        .unwrap_or(0);
    let max_frame_us = model
        .frame_items
        .iter()
        .map(|i| i.timestamp_us.saturating_add(i.duration_us))
        .max()
        .unwrap_or(min_frame_us);
    model.frame_span_us = min_frame_us..max_frame_us.max(min_frame_us.saturating_add(1000));

    for (pkt_idx, pkt) in session.packets.iter().enumerate() {
        let next_ts = session
            .packets
            .get(pkt_idx + 1)
            .map(|p| p.arrival_us)
            .unwrap_or(pkt.arrival_us.saturating_add(10_000));
        let dur_us = (next_ts.saturating_sub(pkt.arrival_us)).max(1_000);
        let byte_len = pkt.byte_range.len();
        let linked_frame = pkt.frame_id.and_then(|fid| session.frame(fid));
        let pkt_issues = session.has_packet_issue(pkt.id);
        let (category, is_keyframe, is_dtx, is_corrupted, is_error_propagated, has_issue) =
            if let Some(frame) = linked_frame {
                let item = &model.frame_items[frame.id.0 as usize];
                (
                    item.category,
                    item.is_keyframe,
                    item.is_dtx,
                    item.is_corrupted,
                    item.is_error_propagated,
                    pkt_issues || item.has_issue,
                )
            } else {
                let cat = match pkt.inspect_target {
                    InspectTarget::FlvHeader
                    | InspectTarget::H264Sps
                    | InspectTarget::H264Pps
                    | InspectTarget::H264AvccConfig
                    | InspectTarget::HevcHvccConfig
                    | InspectTarget::Av1SequenceHeader
                    | InspectTarget::AacAudioSpecificConfig => TimelineItemCategory::Config,
                    InspectTarget::RtspRequest
                    | InspectTarget::RtspResponse
                    | InspectTarget::SdpSession
                    | InspectTarget::StunMessage
                    | InspectTarget::TurnChannelData
                    | InspectTarget::RtcpCompound => TimelineItemCategory::Signaling,
                    InspectTarget::H264Nalu
                    | InspectTarget::HevcNalu
                    | InspectTarget::Av1Obu
                    | InspectTarget::Vp8Frame
                    | InspectTarget::Vp9FrameHeader => TimelineItemCategory::Video,
                    InspectTarget::FlvTag
                    | InspectTarget::RtpPacket
                    | InspectTarget::RtpH264Packet
                    | InspectTarget::RtspInterleaved
                    | InspectTarget::RawBytes => {
                        let p_lc = pkt.protocol.to_ascii_lowercase();
                        if p_lc.contains("audio") {
                            TimelineItemCategory::Audio
                        } else if p_lc.contains("script")
                            || p_lc.contains("rtsp")
                            || p_lc.contains("rtcp")
                            || p_lc.contains("stun")
                            || p_lc.contains("sdp")
                        {
                            TimelineItemCategory::Signaling
                        } else {
                            TimelineItemCategory::Video
                        }
                    }
                };
                (cat, false, false, pkt_issues, false, pkt_issues)
            };

        model.max_packet_bytes = model.max_packet_bytes.max(byte_len);
        model.packet_items.push(TimelineItem {
            anchor: EntityAnchor::Packet(pkt.id),
            index: pkt.index,
            timestamp_us: pkt.arrival_us,
            duration_us: dur_us,
            byte_len,
            category,
            is_keyframe,
            is_dtx,
            is_corrupted,
            is_error_propagated,
            has_issue,
            label: format!("PKT #{} {} ({}B)", pkt.index, pkt.protocol, byte_len),
            dts_ms: linked_frame
                .map(|f| f.dts_ms)
                .unwrap_or(pkt.arrival_us / 1000),
            pts_ms: linked_frame
                .map(|f| f.pts_ms)
                .unwrap_or(pkt.arrival_us / 1000),
            delta_pts_ms: pkt
                .frame_id
                .and_then(|id| model.frame_items.get(id.0 as usize)?.delta_pts_ms),
            track_id: linked_frame.map(|f| f.track_id),
            frame_id: pkt.frame_id,
            packet_id: Some(pkt.id),
        });
    }

    let min_pkt_us = model
        .packet_items
        .iter()
        .map(|i| i.timestamp_us)
        .min()
        .unwrap_or(0);
    let max_pkt_us = model
        .packet_items
        .iter()
        .map(|i| i.timestamp_us.saturating_add(i.duration_us))
        .max()
        .unwrap_or(min_pkt_us);
    model.packet_span_us = min_pkt_us..max_pkt_us.max(min_pkt_us.saturating_add(1000));

    model.error_bands.extend(bands.into_values());
    model.error_bands.sort_by_key(|b| b.start_frame_idx);

    for diag in &session.diagnostics {
        let kind = match diag.severity {
            DiagnosticSeverity::Error => EventPinKind::Error,
            DiagnosticSeverity::Warning => EventPinKind::Warning,
            DiagnosticSeverity::Info => continue,
        };
        if let Some(ts) = diag.timestamp_ms {
            model.event_markers.push(EventPinItem {
                anchor: EntityAnchor::Issue(diag.id),
                dts_ms: ts,
                label: diag.title.clone(),
                kind,
            });
        }
    }

    model
}
