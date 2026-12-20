use std::collections::HashMap;

use analyzer_core::{
    AnalysisSession, DiagnosticSeverity, EntityAnchor, FrameId, FrameKind, InspectTarget,
    MediaFrame, PacketId, PacketRecord, TrackId,
};
use serde::{Deserialize, Serialize};

use crate::{TimelineCurveOverlay, TimingPoint};

/// Coarse visual/filter category for a unified chronological timeline item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TimelineItemCategory {
    Video,
    Audio,
    Config,
    Signaling,
}

/// A mixed or unclassified picture cannot be assigned to the P or B series.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoGroup {
    IntraOrKey,
    Predicted,
    Bidirectional,
    Other,
}

/// Unified chronological timeline element supporting both Codec Frame and Transport Packet
/// dimensions on a single shared axis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineItem {
    pub anchor: EntityAnchor,
    pub index: usize,
    /// Declared duration or positive distance to the next comparable clock
    /// reading. A missing measurement does not imply a nominal frame rate.
    pub duration_us: Option<i64>,
    pub byte_len: usize,
    pub category: TimelineItemCategory,
    /// Computed during indexing so panning never needs to rescan slice headers.
    pub video_group: Option<VideoGroup>,
    pub is_keyframe: bool,
    pub is_corrupted: bool,
    pub is_error_propagated: bool,
    /// Most severe linked diagnostic. Corrupt media always displays as an error.
    pub severity: Option<DiagnosticSeverity>,
    /// Per-track delta, aligned by identity even when different tracks share timestamps.
    pub delta_pts_us: Option<i64>,
    pub track_id: Option<TrackId>,
    pub frame_id: Option<FrameId>,
    pub packet_id: Option<PacketId>,
}

/// The two source-ordered strips use these records directly. Time mode
/// addresses them by ID through the per-track presentation index.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TimelineModel {
    pub presentation: super::PresentationIndex,
    pub frame_items: Vec<TimelineItem>,
    pub packet_items: Vec<TimelineItem>,
    tracks: HashMap<TrackId, TrackTail>,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct TrackTail {
    previous_pts: Option<i64>,
    pending_dts: Option<(usize, i64)>,
}

impl TimelineItem {
    /// Names are used by the hovered record only. Avoid allocating and
    /// retaining a string per frame and packet in a long recording.
    pub fn label(&self, session: &AnalysisSession) -> String {
        match self.anchor {
            EntityAnchor::Packet(id) if let Some(packet) = session.packet(id) => {
                format!("PKT #{} {}", self.index, packet.protocol)
            }
            EntityAnchor::Frame(id) if let Some(frame) = session.frame(id) => {
                format!(
                    "#{} {} {}",
                    self.index,
                    super::frame_badge(session, frame),
                    frame.codec.short_name()
                )
            }
            _ => format!("#{}", self.index),
        }
    }

    pub fn packet_arrival(&self, session: &AnalysisSession) -> Option<i64> {
        match self.anchor {
            EntityAnchor::Packet(id) if session.has_packet_arrivals => {
                Some(session.packet(id)?.arrival_us)
            }
            _ => None,
        }
    }
    pub fn curve_value(
        &self,
        curve: TimelineCurveOverlay,
        timing: Option<&TimingPoint>,
    ) -> Option<f32> {
        match curve {
            TimelineCurveOverlay::None => None,
            TimelineCurveOverlay::BitrateKbps => self.bitrate_kbps(),
            TimelineCurveOverlay::DeltaPtsMs => self.delta_pts_us.map(|us| us as f32 / 1000.),
            TimelineCurveOverlay::CtsMs if self.category == TimelineItemCategory::Video => {
                let t = timing?;
                Some(t.pts?.checked_sub(t.dts?)? as f32 / 1000.)
            }
            TimelineCurveOverlay::CtsMs => None,
        }
    }
    pub fn bitrate_kbps(&self) -> Option<f32> {
        self.duration_us
            .filter(|&us| us > 0)
            .map(|us| self.byte_len as f32 * 8000. / us as f32)
    }
}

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
        self.presentation.finish_append();
        for packet in session.packets.range(packets_seen..) {
            self.append_packet(session, packet);
        }
    }

    fn append_frame(&mut self, session: &AnalysisSession, frame: &MediaFrame) {
        let idx = self.frame_items.len();
        let track = self.tracks.entry(frame.track_id).or_default();
        let media = matches!(
            frame.kind,
            FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
        );
        let time = media.then(|| session.frame_time(frame.id)).flatten();
        let duration_us = time.and_then(|_| super::presentation::declared_duration(session, frame));
        let pts = time.map(|t| self.presentation.push(frame, t, duration_us));
        // In FLV only, the next media DTS on the same track can finalize an
        // otherwise unknown duration. Metadata never closes a sample.
        if session.format == analyzer_core::InputFormat::Flv && media {
            if let Some((previous, dts)) = track.pending_dts.take() {
                self.frame_items[previous].duration_us = frame
                    .dts_ms
                    .checked_sub(dts)
                    .filter(|&ms| ms > 0)
                    .and_then(|ms| ms.checked_mul(1000));
            }
            if duration_us.is_none() {
                track.pending_dts = Some((idx, frame.dts_ms));
            }
        }
        let severity = if frame.is_corrupted {
            Some(DiagnosticSeverity::Error)
        } else {
            session.frame_severity(frame.id)
        };
        let byte_len = session.frame_byte_len(frame.id);
        let delta_pts_us = pts.and_then(|t| {
            track
                .previous_pts
                .replace(t)
                .and_then(|prev| t.checked_sub(prev))
        });
        let category = match frame.kind {
            FrameKind::VideoKey | FrameKind::VideoDelta => TimelineItemCategory::Video,
            FrameKind::Audio => TimelineItemCategory::Audio,
            FrameKind::Config => TimelineItemCategory::Config,
            FrameKind::Unit | FrameKind::Script | FrameKind::Signaling => {
                TimelineItemCategory::Signaling
            }
        };
        self.frame_items.push(TimelineItem {
            anchor: EntityAnchor::Frame(frame.id),
            index: frame.index,
            duration_us,
            byte_len,
            category,
            video_group: super::presentation::picture_label(session, frame).1,
            is_keyframe: frame.kind == FrameKind::VideoKey,
            is_corrupted: frame.is_corrupted,
            is_error_propagated: frame.is_error_propagated,
            severity,
            delta_pts_us,
            track_id: Some(frame.track_id),
            frame_id: Some(frame.id),
            packet_id: frame.packet_ids.first().copied(),
        });
    }

    fn append_packet(&mut self, session: &AnalysisSession, pkt: &PacketRecord) {
        if session.has_packet_arrivals
            && let Some(previous) = self.packet_items.last_mut()
        {
            previous.duration_us = previous
                .packet_id
                .and_then(|id| session.packet(id))
                .and_then(|prev| pkt.arrival_us.checked_sub(prev.arrival_us))
                .filter(|&delta| delta > 0);
        }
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
                    | InspectTarget::FlvPreviousTagSize
                    | InspectTarget::H264Sps
                    | InspectTarget::H264Pps
                    | InspectTarget::H264AvccConfig
                    | InspectTarget::HevcHvccConfig
                    | InspectTarget::Av1Config
                    | InspectTarget::Av1SequenceHeader
                    | InspectTarget::IvfHeader
                    | InspectTarget::OpusHead
                    | InspectTarget::OpusSpecificBox
                    | InspectTarget::VpCodecConfig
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
                    | InspectTarget::Mp4Sample
                    | InspectTarget::HevcNalu
                    | InspectTarget::Av1Obu
                    | InspectTarget::Vp8Frame
                    | InspectTarget::Vp9FrameHeader
                    | InspectTarget::Vp9SuperframeIndex => TimelineItemCategory::Video,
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

        self.packet_items.push(TimelineItem {
            anchor: EntityAnchor::Packet(pkt.id),
            index: pkt.index,
            duration_us: None,
            byte_len,
            category,
            video_group: pkt
                .frame_id
                .and_then(|id| self.frame_items.get(id.0 as usize)?.video_group),
            is_keyframe,
            is_corrupted,
            is_error_propagated,
            severity,
            delta_pts_us: pkt
                .frame_id
                .and_then(|id| self.frame_items.get(id.0 as usize)?.delta_pts_us),
            track_id: linked_frame.map(|f| f.track_id),
            frame_id: pkt.frame_id,
            packet_id: Some(pkt.id),
        });
    }
}

/// Bytes in an occupied presentation-time interval, or at one exact PTS
/// when individual frames fit. Empty intervals remain empty on the chart.
#[derive(Debug, Default)]
pub struct VideoColumn {
    pub at: i64,
    pub count: usize,
    bytes: [u64; 4],
    pub severity: Option<DiagnosticSeverity>,
    pub propagated: bool,
}

impl VideoColumn {
    pub fn total(&self) -> u64 {
        self.bytes.iter().copied().sum()
    }

    pub fn bytes(&self, group: VideoGroup) -> u64 {
        self.bytes[group as usize]
    }

    fn push(&mut self, item: &TimelineItem) {
        let group = item.video_group.unwrap_or(VideoGroup::Other);
        self.bytes[group as usize] += item.byte_len as u64;
        self.count += 1;
        self.propagated |= item.is_error_propagated;
        self.severity = self.severity.into_iter().chain(item.severity).min();
    }
}

/// The same time buckets drive the overview chart and its pointer readout.
/// A point exactly at the right edge belongs to the last displayed interval.
#[derive(Debug, Default)]
pub struct VideoHistogram {
    pub columns: Vec<VideoColumn>,
    pub peak: u64,
    pub interval_us: Option<i64>,
    start: i64,
    end: i64,
}

impl VideoHistogram {
    pub fn visible(
        tab: &crate::SessionState,
        track: &super::PresentationTrack,
        start: i64,
        end: i64,
        limit: usize,
    ) -> Self {
        let visible = track.interval(start, end).iter().filter_map(|point| {
            let item = tab.timeline_model.frame_items.get(point.id.0 as usize)?;
            tab.timeline_item_visible(item).then_some((point.at, item))
        });
        Self::build(start, end, limit, visible)
    }

    fn build<'a>(
        start: i64,
        end: i64,
        limit: usize,
        items: impl Iterator<Item = (i64, &'a TimelineItem)> + Clone,
    ) -> Self {
        // Leave room for a gap between adjacent columns and choose whole
        // 1/2/5 time units. Count only visible records when deciding to group.
        let interval_us = (items.clone().nth(limit).is_some()).then(|| {
            let span = i128::from(end) - i128::from(start);
            let bins = (limit / 2).max(1) as i128;
            let minimum = ((span + bins - 1) / bins).max(1);
            let scale = 10_i128.pow(minimum.ilog10());
            [1, 2, 5, 10]
                .into_iter()
                .map(|n| n * scale)
                .find(|&n| n >= minimum)
                .unwrap()
                .min(i128::from(i64::MAX)) as i64
        });
        let mut plot = Self {
            start,
            end,
            interval_us,
            ..Self::default()
        };
        for (time, item) in items {
            let at = plot.column_start(time);
            if plot.columns.last().is_none_or(|bar| bar.at != at) {
                plot.columns.push(VideoColumn {
                    at,
                    ..Default::default()
                });
            }
            let column = plot.columns.last_mut().unwrap();
            column.push(item);
        }
        plot.peak = plot
            .columns
            .iter()
            .map(VideoColumn::total)
            .max()
            .unwrap_or(0);
        plot
    }

    fn column_start(&self, time: i64) -> i64 {
        let Some(step) = self.interval_us else {
            return time;
        };
        let start = i128::from(self.start);
        let offset = (i128::from(time) - start)
            .min(i128::from(self.end) - start - 1)
            .max(0);
        (start + offset / i128::from(step) * i128::from(step)) as i64
    }

    pub fn column_at(&self, time: i64) -> Option<&VideoColumn> {
        if !(self.start..=self.end).contains(&time) {
            return None;
        }
        let at = self.column_start(time);
        let index = self.columns.binary_search_by_key(&at, |bar| bar.at).ok()?;
        self.columns.get(index)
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
            assert!(!item.is_corrupted);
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

    fn demo_items() -> Vec<TimelineItem> {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        build_timeline_model(&session).frame_items
    }

    #[test]
    fn indexing_keeps_key_delta_and_unknown_pictures_distinct() {
        let items = demo_items();
        assert_eq!(items[3].video_group, Some(VideoGroup::IntraOrKey));
        assert_eq!(items[4].video_group, None);
        // The synthetic deltas have no validated reference index.
        assert_eq!(items[7].video_group, Some(VideoGroup::Other));
        assert_eq!(items[9].video_group, Some(VideoGroup::Other));
        let session = AnalysisSession::from_bytes(
            "tmvp.h264",
            include_bytes!("../../../decode/tests/tmvp.h264")
                .as_slice()
                .into(),
            Some(std::path::Path::new("tmvp.h264")),
        )
        .unwrap();
        let model = build_timeline_model(&session);
        let pictures: Vec<_> = model
            .frame_items
            .iter()
            .filter_map(|item| item.video_group)
            .collect();
        assert_eq!(
            pictures,
            [
                VideoGroup::IntraOrKey,
                VideoGroup::Predicted,
                VideoGroup::Bidirectional
            ]
        );
    }

    #[test]
    fn grouped_bytes_retain_all_picture_kinds_gaps_and_diagnostics() {
        let mut items = demo_items();
        items[7].video_group = Some(VideoGroup::Predicted);
        items[7].severity = Some(DiagnosticSeverity::Warning);
        items[9].severity = Some(DiagnosticSeverity::Error);
        let mut bidir = items[7].clone();
        bidir.video_group = Some(VideoGroup::Bidirectional);
        bidir.is_error_propagated = true;
        let points = [
            (0, &items[3]),
            (33_000, &items[7]),
            (66_000, &bidir),
            (75_000, &items[9]),
            (200_000, &items[7]),
            (300_000, &items[7]),
            (355_000, &bidir),
            (399_000, &items[7]),
            (400_000, &items[3]),
        ];
        let plot = VideoHistogram::build(0, 400_000, 8, points.into_iter());
        assert_eq!(plot.interval_us, Some(100_000));
        assert_eq!(plot.columns.len(), 3);
        let col = plot.column_at(50_000).unwrap();
        assert_eq!(col.count, 4);
        for (kind, index) in [
            (VideoGroup::IntraOrKey, 3),
            (VideoGroup::Predicted, 7),
            (VideoGroup::Bidirectional, 7),
            (VideoGroup::Other, 9),
        ] {
            assert_eq!(col.bytes(kind), items[index].byte_len as u64);
        }
        assert_eq!(col.severity, Some(DiagnosticSeverity::Error));
        assert!(col.propagated);
        assert!(plot.column_at(100_000).is_none());
        assert_eq!(plot.column_at(200_000).unwrap().count, 1);
        assert_eq!(plot.column_at(400_000).unwrap().count, 4);
        assert!(plot.column_at(400_001).is_none());
        assert_eq!(
            plot.columns.iter().map(VideoColumn::total).sum::<u64>(),
            points
                .iter()
                .map(|(_, item)| item.byte_len as u64)
                .sum::<u64>()
        );
        let detailed = VideoHistogram::build(0, 400_000, 9, points.into_iter());
        assert_eq!(detailed.interval_us, None);
        assert_eq!(detailed.columns.len(), points.len());
        assert_eq!(
            detailed.column_at(33_000).unwrap().total(),
            items[7].byte_len as u64
        );
        assert_eq!(detailed.peak, items[3].byte_len as u64);
    }

    #[test]
    fn repeated_timestamps_and_large_origins_preserve_exact_byte_counts() {
        let items = demo_items();
        let start = i64::MAX - 40;
        let plot = VideoHistogram::build(
            start,
            i64::MAX,
            3,
            [
                (start, &items[7]),
                (start, &items[3]),
                (start + 1, &items[7]),
            ]
            .into_iter(),
        );
        assert_eq!(plot.columns.len(), 2);
        assert_eq!(plot.columns[0].count, 2);
        assert_eq!(plot.peak, (items[3].byte_len + items[7].byte_len) as u64);
        assert_eq!(plot.column_at(start + 1).unwrap().count, 1);
        let huge = VideoHistogram::build(
            i64::MIN,
            i64::MAX,
            2,
            [(i64::MIN, &items[7]), (0, &items[7]), (i64::MAX, &items[3])].into_iter(),
        );
        assert_eq!(huge.columns.iter().map(|c| c.count).sum::<usize>(), 3);
        assert_eq!(huge.column_at(i64::MAX).unwrap().count, 1);
    }
}
