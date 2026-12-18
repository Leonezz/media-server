use analyzer_core::{
    AnalysisSession, DiagnosticSeverity, EntityAnchor, FrameId, FrameKind, InspectTarget,
    MediaFrame, PacketId, PacketRecord, TrackId,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    ops::Range,
};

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
    pub is_corrupted: bool,
    pub is_error_propagated: bool,
    pub has_issue: bool,
    /// Most severe linked diagnostic. Corrupt media always displays as an error.
    #[serde(default)]
    pub severity: Option<DiagnosticSeverity>,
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
    /// Non-media frame markers and diagnostics have separate append orders.
    pub event_markers: Vec<EventPinItem>,
    pub issue_markers: Vec<EventPinItem>,
    pub error_bands: Vec<ErrorPropagationBand>,
    pub overlay_series: TimelineCurves,
    pub frame_items: Vec<TimelineItem>,
    pub packet_items: Vec<TimelineItem>,
    pub max_frame_bytes: usize,
    pub max_packet_bytes: usize,
    pub frame_span_us: Range<i64>,
    pub packet_span_us: Range<i64>,
    progress: TimelineProgress,
}

/// Only one duration per track (and the most recent packet) is provisional. Keep
/// those ends separate so that replacing a 33 ms estimate with 1 ms may shrink the span.
#[derive(Debug, Clone, Default, PartialEq)]
struct TimelineProgress {
    tracks: HashMap<TrackId, TrackTail>,
    provisional_ends: BTreeSet<(i64, TrackId)>,
    dts: Extent,
    frames: Extent,
    packets: Extent,
    diagnostics_seen: usize,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct TrackTail {
    previous_pts: Option<i64>,
    pending: Option<(usize, Lane)>,
    open_band: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Lane {
    Video(usize),
    Audio(usize),
    Event,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Extent {
    first: Option<i64>,
    final_end: Option<i64>,
}

impl Extent {
    fn observe(&mut self, timestamp: i64) {
        self.first = Some(self.first.map_or(timestamp, |v| v.min(timestamp)));
    }

    fn finish(&mut self, end: i64) {
        self.final_end = Some(self.final_end.map_or(end, |v| v.max(end)));
    }

    fn range(&self, provisional: Option<i64>, minimum: i64) -> Range<i64> {
        let first = self.first.unwrap_or(0);
        let end = self.final_end.max(provisional).unwrap_or(first);
        first..end.max(first.saturating_add(minimum))
    }
}

impl TimelineItem {
    fn end_us(&self) -> i64 {
        self.timestamp_us.saturating_add(self.duration_us)
    }
}

/// Build the initial projection with the same duration, curve and band rules as live appends.
pub fn build_timeline_model(session: &AnalysisSession) -> TimelineModel {
    let mut model = TimelineModel::default();
    model.append(session);
    model
}

impl TimelineModel {
    /// The caller has verified that the existing rows are an unchanged prefix.
    pub(crate) fn append(&mut self, session: &AnalysisSession) {
        let frames_seen = self.frame_items.len();
        let packets_seen = self.packet_items.len();
        self.frame_items.reserve(session.frames.len() - frames_seen);
        self.packet_items
            .reserve(session.packets.len() - packets_seen);
        for frame in session.frames.range(frames_seen..) {
            self.append_frame(session, frame);
        }
        for packet in session.packets.range(packets_seen..) {
            self.append_packet(session, packet);
        }
        for diag in session.diagnostics.range(self.progress.diagnostics_seen..) {
            let kind = match diag.severity {
                DiagnosticSeverity::Error => EventPinKind::Error,
                DiagnosticSeverity::Warning => EventPinKind::Warning,
                DiagnosticSeverity::Info => continue,
            };
            if let Some(ts) = diag.timestamp_ms {
                self.issue_markers.push(EventPinItem {
                    anchor: EntityAnchor::Issue(diag.id),
                    dts_ms: ts,
                    label: diag.title.clone(),
                    kind,
                });
            }
        }
        self.progress.diagnostics_seen = session.diagnostics.len();
        self.time_span_ms = self.progress.dts.range(None, 1);
        self.frame_span_us = self.progress.frames.range(
            self.progress.provisional_ends.last().map(|&(end, _)| end),
            1000,
        );
        self.packet_span_us = self
            .progress
            .packets
            .range(self.packet_items.last().map(TimelineItem::end_us), 1000);
    }

    fn finalize_previous_frame(&mut self, frame: &MediaFrame) {
        let Some((idx, lane)) = self
            .progress
            .tracks
            .get_mut(&frame.track_id)
            .and_then(|track| track.pending.take())
        else {
            return;
        };
        let item = &mut self.frame_items[idx];
        self.progress
            .provisional_ends
            .remove(&(item.end_us(), frame.track_id));
        let duration = frame.dts_ms.saturating_sub(item.dts_ms).max(1);
        item.duration_us = duration.saturating_mul(1000);
        self.progress.frames.finish(item.end_us());
        match lane {
            Lane::Video(i) => {
                self.video_lane[i].duration_ms = duration;
                self.overlay_series.bitrate_kbps[i].1 =
                    (item.byte_len as f32 * 8.0) / duration as f32;
            }
            Lane::Audio(i) => self.audio_lane[i].duration_ms = duration,
            Lane::Event => {}
        }
    }

    fn append_frame(&mut self, session: &AnalysisSession, frame: &MediaFrame) {
        self.finalize_previous_frame(frame);
        let idx = self.frame_items.len();
        let track = self.progress.tracks.entry(frame.track_id).or_default();
        self.progress.dts.observe(frame.dts_ms);
        self.progress
            .dts
            .finish(frame.dts_ms.saturating_add(frame.duration_ms.unwrap_or(0)));
        let severity = if frame.is_corrupted {
            Some(DiagnosticSeverity::Error)
        } else {
            session.frame_severity(frame.id)
        };
        let has_issue = severity.is_some();
        let byte_len = session.frame_byte_len(frame.id);
        let delta_pts_ms = if matches!(
            frame.kind,
            FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
        ) {
            track
                .previous_pts
                .replace(frame.pts_ms)
                .map(|prev| frame.pts_ms.saturating_sub(prev))
        } else {
            None
        };
        let inferred_dur = frame.duration_ms.unwrap_or(33).max(1);
        let lane = match frame.kind {
            FrameKind::VideoKey | FrameKind::VideoDelta => {
                self.max_video_bytes = self.max_video_bytes.max(byte_len);
                self.video_lane.push(VideoBarItem {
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
                    self.overlay_series
                        .delta_pts_ms
                        .push((frame.dts_ms, delta as f32));
                }
                self.overlay_series
                    .cts_ms
                    .push((frame.dts_ms, frame.cts_ms as f32));
                let kbps = (byte_len as f32 * 8.0) / inferred_dur as f32;
                self.overlay_series.bitrate_kbps.push((frame.dts_ms, kbps));

                // Insert at the first bad video frame, so interleaved tracks never need
                // to sort closed and still-open bands after publication.
                if frame.is_corrupted || frame.is_error_propagated {
                    let index = *track.open_band.get_or_insert_with(|| {
                        self.error_bands.push(ErrorPropagationBand {
                            start_dts_ms: frame.dts_ms,
                            end_dts_ms: frame.dts_ms,
                            start_frame_idx: idx,
                            end_frame_idx: idx,
                        });
                        self.error_bands.len() - 1
                    });
                    let band = &mut self.error_bands[index];
                    band.end_dts_ms = frame.dts_ms.max(band.start_dts_ms);
                    band.end_frame_idx = idx;
                } else {
                    track.open_band = None;
                }
                Lane::Video(self.video_lane.len() - 1)
            }
            FrameKind::Audio => {
                self.max_audio_bytes = self.max_audio_bytes.max(byte_len);
                self.audio_lane.push(AudioPulseItem {
                    frame_id: frame.id,
                    index: frame.index,
                    dts_ms: frame.dts_ms,
                    pts_ms: frame.pts_ms,
                    duration_ms: inferred_dur,
                    byte_len,
                    is_corrupted: frame.is_corrupted,
                });
                Lane::Audio(self.audio_lane.len() - 1)
            }
            FrameKind::Config | FrameKind::Signaling | FrameKind::Script => {
                let kind = match frame.kind {
                    FrameKind::Config => EventPinKind::Config,
                    FrameKind::Signaling => EventPinKind::Signaling,
                    _ => EventPinKind::Script,
                };
                self.event_markers.push(EventPinItem {
                    anchor: EntityAnchor::Frame(frame.id),
                    dts_ms: frame.dts_ms,
                    label: frame.summary.clone(),
                    kind,
                });
                Lane::Event
            }
        };
        let category = match frame.kind {
            FrameKind::VideoKey | FrameKind::VideoDelta => TimelineItemCategory::Video,
            FrameKind::Audio => TimelineItemCategory::Audio,
            FrameKind::Config => TimelineItemCategory::Config,
            FrameKind::Script | FrameKind::Signaling => TimelineItemCategory::Signaling,
        };
        self.max_frame_bytes = self.max_frame_bytes.max(byte_len);
        self.frame_items.push(TimelineItem {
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
            is_corrupted: frame.is_corrupted,
            is_error_propagated: frame.is_error_propagated,
            has_issue,
            severity,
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
        let item = &self.frame_items[idx];
        self.progress.frames.observe(item.timestamp_us);
        if frame.duration_ms.is_none() {
            self.progress
                .provisional_ends
                .insert((item.end_us(), frame.track_id));
            track.pending = Some((idx, lane));
        } else {
            self.progress.frames.finish(item.end_us());
        }
    }

    fn append_packet(&mut self, session: &AnalysisSession, pkt: &PacketRecord) {
        if let Some(previous) = self.packet_items.last_mut() {
            previous.duration_us = pkt
                .arrival_us
                .saturating_sub(previous.timestamp_us)
                .max(1_000);
            self.progress.packets.finish(previous.end_us());
        }
        self.progress.packets.observe(pkt.arrival_us);
        let dur_us = pkt
            .arrival_us
            .saturating_add(10_000)
            .saturating_sub(pkt.arrival_us)
            .max(1_000);
        let byte_len = pkt.byte_range.len();
        let linked_frame = pkt.frame_id.and_then(|fid| session.frame(fid));
        let pkt_severity = session.issues_for_packet(pkt.id).map(|d| d.severity).min();
        let (category, is_keyframe, is_corrupted, is_error_propagated, severity) =
            if let Some(frame) = linked_frame {
                let item = &self.frame_items[frame.id.0 as usize];
                (
                    item.category,
                    item.is_keyframe,
                    item.is_corrupted,
                    item.is_error_propagated,
                    pkt_severity.into_iter().chain(item.severity).min(),
                )
            } else {
                let cat = match pkt.inspect_target {
                    InspectTarget::FlvHeader
                    | InspectTarget::H264Sps
                    | InspectTarget::H264Pps
                    | InspectTarget::H264AvccConfig
                    | InspectTarget::HevcHvccConfig
                    | InspectTarget::Av1Config
                    | InspectTarget::Av1SequenceHeader
                    | InspectTarget::IvfHeader
                    | InspectTarget::OpusHead
                    | InspectTarget::AacAudioSpecificConfig => TimelineItemCategory::Config,
                    InspectTarget::AacAdtsFrame | InspectTarget::OpusPacket => {
                        TimelineItemCategory::Audio
                    }
                    InspectTarget::RtspRequest
                    | InspectTarget::RtspResponse
                    | InspectTarget::SdpSession
                    | InspectTarget::HlsPlaylist
                    | InspectTarget::DashMpd
                    | InspectTarget::StunMessage
                    | InspectTarget::TurnChannelData
                    | InspectTarget::RtcpCompound => TimelineItemCategory::Signaling,
                    InspectTarget::H264Nalu
                    | InspectTarget::AnnexB
                    | InspectTarget::IvfFrame
                    | InspectTarget::HevcNalu
                    | InspectTarget::Av1Obu
                    | InspectTarget::Vp8Frame
                    | InspectTarget::Vp9FrameHeader => TimelineItemCategory::Video,
                    InspectTarget::IsobmffBox
                        if pkt.summary.contains("`ftyp`")
                            || pkt.summary.contains("`styp`")
                            || pkt.summary.contains("`moov`") =>
                    {
                        TimelineItemCategory::Config
                    }
                    InspectTarget::FlvTag
                    | InspectTarget::IsobmffBox
                    | InspectTarget::RtpPacket
                    | InspectTarget::RtpH264Packet
                    | InspectTarget::RtspInterleaved
                    | InspectTarget::Http(_)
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
                (cat, false, false, false, pkt_severity)
            };

        self.max_packet_bytes = self.max_packet_bytes.max(byte_len);
        self.packet_items.push(TimelineItem {
            anchor: EntityAnchor::Packet(pkt.id),
            index: pkt.index,
            timestamp_us: pkt.arrival_us,
            duration_us: dur_us,
            byte_len,
            category,
            is_keyframe,
            is_corrupted,
            is_error_propagated,
            has_issue: severity.is_some(),
            severity,
            label: format!("PKT #{} {} ({}B)", pkt.index, pkt.protocol, byte_len),
            dts_ms: linked_frame
                .map(|f| f.dts_ms)
                .unwrap_or(pkt.arrival_us / 1000),
            pts_ms: linked_frame
                .map(|f| f.pts_ms)
                .unwrap_or(pkt.arrival_us / 1000),
            delta_pts_ms: pkt
                .frame_id
                .and_then(|id| self.frame_items.get(id.0 as usize)?.delta_pts_ms),
            track_id: linked_frame.map(|f| f.track_id),
            frame_id: pkt.frame_id,
            packet_id: Some(pkt.id),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::{ByteSource, InputFormat, SessionBuilder, SessionOrigin, demo, ingest};

    #[test]
    fn timeline_distinguishes_packet_warnings_from_corruption_and_loss() {
        let source = ByteSource::from_bytes("demo.flv", demo::build_demo_flv_bytes());
        let mut draft = ingest::flv::ingest_flv(&source).unwrap();
        let frame = draft
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id;
        // A duplicate linked to a video frame, an unlinked duplicate, then a missing packet.
        for (i, seq) in [10, 10, 10, 12].into_iter().enumerate() {
            let pkt = &mut draft.packets[i];
            pkt.protocol = "RTP/test".into();
            pkt.seq = Some(seq);
            pkt.frame_id = (i == 1).then_some(frame);
        }
        let session =
            SessionBuilder::new(InputFormat::Flv, SessionOrigin::Recording).finish(source, draft);
        let model = build_timeline_model(&session);
        for item in [
            &model.frame_items[frame.0 as usize],
            &model.packet_items[1],
            &model.packet_items[2],
        ] {
            assert_eq!(item.severity, Some(DiagnosticSeverity::Warning));
            assert!(item.has_issue && !item.is_corrupted);
        }
        assert_eq!(
            model.packet_items[3].severity,
            Some(DiagnosticSeverity::Error)
        );
        let corrupt = model
            .frame_items
            .iter()
            .find(|item| item.is_corrupted)
            .unwrap();
        assert_eq!(corrupt.severity, Some(DiagnosticSeverity::Error));
    }
}
