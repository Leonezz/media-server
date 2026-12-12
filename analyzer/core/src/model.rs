use std::{ops::Range, path::Path};

use serde::{Deserialize, Serialize};
use tokio_util::bytes::Bytes;

use crate::{
    detect::{InputFormat, detect_format},
    doctor::{DiagnosticIssue, DiagnosticSeverity, DoctorConfig, StreamDoctor},
    errors::AnalyzerResult,
    ingest,
    source::ByteSource,
};

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct TrackId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FrameId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SubUnitId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PacketId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SignalingId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DiagnosticId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TrackKind {
    Video,
    Audio,
    Script,
    Signaling,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CodecKind {
    H264,
    Hevc,
    Av1,
    Vp8,
    Vp9,
    Aac,
    Opus,
    Unknown(String),
}

impl CodecKind {
    pub fn short_name(&self) -> &str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
            Self::Vp8 => "VP8",
            Self::Vp9 => "VP9",
            Self::Aac => "AAC",
            Self::Opus => "Opus",
            Self::Unknown(name) => name.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaTrack {
    pub id: TrackId,
    pub kind: TrackKind,
    pub codec: CodecKind,
    pub label: String,
    pub timescale: u32,
    #[serde(skip)]
    pub decoder_config: Option<Bytes>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FrameKind {
    VideoKey,
    VideoDelta,
    Audio,
    Config,
    Script,
    Signaling,
}

impl FrameKind {
    #[inline]
    pub const fn short_badge(self) -> &'static str {
        match self {
            Self::VideoKey => "IDR",
            Self::VideoDelta => "P/B",
            Self::Audio => "AUD",
            Self::Config => "CFG",
            Self::Script => "META",
            Self::Signaling => "SIG",
        }
    }

    #[inline]
    pub const fn filter_name(self) -> &'static str {
        match self {
            Self::VideoKey => "key",
            Self::VideoDelta => "delta",
            Self::Audio => "audio",
            Self::Config => "config",
            Self::Script => "script",
            Self::Signaling => "signaling",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InspectTarget {
    FlvHeader,
    FlvTag,
    H264Nalu,
    H264Sps,
    H264Pps,
    H264AvccConfig,
    HevcNalu,
    HevcHvccConfig,
    Av1Obu,
    Av1SequenceHeader,
    Vp8Frame,
    Vp9FrameHeader,
    AacAudioSpecificConfig,
    RtpPacket,
    RtpH264Packet,
    RtcpCompound,
    StunMessage,
    TurnChannelData,
    RtspRequest,
    RtspResponse,
    RtspInterleaved,
    SdpSession,
    RawBytes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubUnitKind {
    FlvHeader,
    FlvTag,
    H264Nalu { nal_type: u8 },
    HevcNalu { nal_type: u8 },
    Av1Obu { obu_type: u8 },
    Av1SequenceHeader,
    Vp8Frame,
    Vp9Frame,
    AacAdtsFrame,
    AvcDecoderConfig,
    HevcDecoderConfig,
    AudioSpecificConfig,
    RtpPacket { seq: u16, pt: u8 },
    RtcpCompound,
    StunMessage,
    TurnChannelData,
    RtspMessage,
    SdpSession,
    RawPayload,
}

/// Inner codec/protocol structure nested inside a [`MediaFrame`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubUnit {
    pub id: SubUnitId,
    pub frame_id: FrameId,
    pub kind: SubUnitKind,
    pub label: String,
    pub byte_range: Range<usize>,
    pub inspect_target: InspectTarget,
}

/// Primary time-ordered media or signaling unit displayed in Timeline, List, and Canvas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaFrame {
    pub id: FrameId,
    pub track_id: TrackId,
    pub index: usize,
    pub kind: FrameKind,
    pub codec: CodecKind,
    pub dts_ms: i64,
    pub pts_ms: i64,
    pub cts_ms: i64,
    pub duration_ms: Option<i64>,
    pub byte_range: Range<usize>,
    pub payload_range: Range<usize>,
    pub gop_index: u32,
    pub sub_units: Vec<SubUnitId>,
    pub packet_ids: Vec<PacketId>,
    pub is_corrupted: bool,
    pub is_error_propagated: bool,
    pub summary: String,
}

/// Time-axis unit domain for aligning packets, frames, and signaling across capture layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClockDomain {
    ArrivalMicros,
    RtpClock { clock_rate: u32 },
    MediaPts { timescale: u32 },
    FrameIndex,
}

/// Protocol state machine transition recorded during ingest or live protocol handshakes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolStateEvent {
    pub index: usize,
    pub timestamp_us: i64,
    pub protocol: String,
    pub from_state: Option<String>,
    pub to_state: String,
    pub reason: String,
    pub anchor: Option<crate::projection::EntityAnchor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PacketRecord {
    pub id: PacketId,
    pub index: usize,
    pub arrival_us: i64,
    pub protocol: String,
    pub seq: Option<u32>,
    pub byte_range: Range<usize>,
    pub frame_id: Option<FrameId>,
    #[serde(default)]
    pub extra_frame_ids: Vec<FrameId>,
    pub inspect_target: InspectTarget,
    pub summary: String,
}

impl PacketRecord {
    /// Iterate over all [`FrameId`]s mapped to this transport packet (1:N aggregation + N:1 fragmentation).
    pub fn all_frame_ids(&self) -> impl Iterator<Item = FrameId> + '_ {
        self.frame_id
            .into_iter()
            .chain(self.extra_frame_ids.iter().copied())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalingEvent {
    pub id: SignalingId,
    pub index: usize,
    pub timestamp_us: i64,
    pub direction: String,
    pub protocol: String,
    pub summary: String,
    pub byte_range: Range<usize>,
    pub frame_id: Option<FrameId>,
    pub inspect_target: InspectTarget,
    pub raw_text: Option<String>,
}

/// Single layer along a cross-layer lineage chain (Packet / Container Tag -> Frame -> Codec Sub-Unit).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageLayer {
    pub label: String,
    pub badge: String,
    pub byte_range: Range<usize>,
    pub target: InspectTarget,
}

/// Ordered lineage chain from outer container/packet to inner codec unit for Zone 4 breadcrumb switching.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageBreadcrumb {
    pub layers: Vec<LineageLayer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub format: InputFormat,
    pub total_bytes: usize,
    pub duration_ms: i64,
    pub frame_count: usize,
    pub keyframe_count: usize,
    pub packet_count: usize,
    pub error_count: usize,
    pub warning_count: usize,
}

/// Complete analyzed stream session combining the immutable mmap [`ByteSource`] with indexed
/// multi-layer timelines, lineage links, and Stream Doctor diagnostics.
#[derive(Debug, Clone)]
pub struct AnalysisSession {
    pub source: ByteSource,
    pub name: String,
    pub format: InputFormat,
    pub container_header_range: Option<Range<usize>>,
    pub tracks: Vec<MediaTrack>,
    pub frames: Vec<MediaFrame>,
    pub sub_units: Vec<SubUnit>,
    pub packets: Vec<PacketRecord>,
    pub signaling: Vec<SignalingEvent>,
    pub state_events: Vec<ProtocolStateEvent>,
    pub diagnostics: Vec<DiagnosticIssue>,
    pub summary: SessionSummary,
}

impl AnalysisSession {
    /// Open and index a media recording or capture from disk via `memmap2`.
    pub fn open_file(path: impl AsRef<Path>) -> AnalyzerResult<Self> {
        let path = path.as_ref();
        let source = ByteSource::from_file(path)?;
        let format = detect_format(source.as_slice(), Some(path));
        Self::from_source(source, format)
    }

    /// Analyze an in-memory buffer.
    pub fn from_bytes(
        name: impl Into<String>,
        bytes: Bytes,
        hint_path: Option<&Path>,
    ) -> AnalyzerResult<Self> {
        let source = ByteSource::from_bytes(name, bytes);
        let format = detect_format(source.as_slice(), hint_path);
        Self::from_source(source, format)
    }

    pub fn from_source(source: ByteSource, format: InputFormat) -> AnalyzerResult<Self> {
        let draft = ingest::ingest_source(&source, format)?;
        Ok(Self::from_assembled(
            source,
            format,
            draft.container_header_range,
            draft.tracks,
            draft.frames,
            draft.sub_units,
            draft.packets,
            draft.signaling,
        ))
    }

    /// Construct a complete [`AnalysisSession`] from pre-assembled tracks, frames, packets, and
    /// signaling (used by both offline ingesters and [`analyzer_live`] incremental accumulators).
    #[allow(clippy::too_many_arguments)]
    pub fn from_assembled(
        source: ByteSource,
        format: InputFormat,
        container_header_range: Option<Range<usize>>,
        tracks: Vec<MediaTrack>,
        mut frames: Vec<MediaFrame>,
        sub_units: Vec<SubUnit>,
        packets: Vec<PacketRecord>,
        signaling: Vec<SignalingEvent>,
    ) -> Self {
        let mut diagnostics = StreamDoctor::analyze(&tracks, &mut frames, &DoctorConfig::default());
        let pkt_issues = StreamDoctor::analyze_packets(&packets);
        let base_id = diagnostics.len() as u32;
        for (i, mut issue) in pkt_issues.into_iter().enumerate() {
            issue.id = DiagnosticId(base_id + i as u32);
            diagnostics.push(issue);
        }

        let min_dts = frames.iter().map(|f| f.dts_ms).min().unwrap_or(0);
        let max_dts = frames.iter().map(|f| f.dts_ms).max().unwrap_or(0);
        let keyframe_count = frames
            .iter()
            .filter(|f| f.kind == FrameKind::VideoKey)
            .count();
        let error_count = diagnostics
            .iter()
            .filter(|d| d.severity == DiagnosticSeverity::Error)
            .count();
        let warning_count = diagnostics
            .iter()
            .filter(|d| d.severity == DiagnosticSeverity::Warning)
            .count();

        let summary = SessionSummary {
            format,
            total_bytes: source.len(),
            duration_ms: (max_dts - min_dts).max(0),
            frame_count: frames.len(),
            keyframe_count,
            packet_count: packets.len(),
            error_count,
            warning_count,
        };

        Self {
            name: source.display_name().to_owned(),
            source,
            format,
            container_header_range,
            tracks,
            frames,
            sub_units,
            packets,
            signaling,
            state_events: Vec::new(),
            diagnostics,
            summary,
        }
    }

    /// Attach protocol state machine transition events assembled during live or PCAP ingestion.
    pub fn with_state_events(mut self, events: Vec<ProtocolStateEvent>) -> Self {
        self.state_events = events;
        self
    }

    #[inline]
    pub fn track(&self, id: TrackId) -> Option<&MediaTrack> {
        self.tracks.get(id.0 as usize)
    }

    #[inline]
    pub fn frame(&self, id: FrameId) -> Option<&MediaFrame> {
        self.frames.get(id.0 as usize)
    }

    #[inline]
    pub fn sub_unit(&self, id: SubUnitId) -> Option<&SubUnit> {
        self.sub_units.get(id.0 as usize)
    }

    #[inline]
    pub fn packet(&self, id: PacketId) -> Option<&PacketRecord> {
        self.packets.get(id.0 as usize)
    }

    #[inline]
    pub fn signaling_event(&self, id: SignalingId) -> Option<&SignalingEvent> {
        self.signaling.get(id.0 as usize)
    }

    pub fn sub_units_of(&self, frame_id: FrameId) -> Vec<&SubUnit> {
        let Some(frame) = self.frame(frame_id) else {
            return Vec::new();
        };
        frame
            .sub_units
            .iter()
            .filter_map(|id| self.sub_unit(*id))
            .collect()
    }

    pub fn packets_of(&self, frame_id: FrameId) -> Vec<&PacketRecord> {
        let Some(frame) = self.frame(frame_id) else {
            return Vec::new();
        };
        frame
            .packet_ids
            .iter()
            .filter_map(|id| self.packets.get(id.0 as usize))
            .collect()
    }

    pub fn issues_for_frame(&self, frame_id: FrameId) -> Vec<&DiagnosticIssue> {
        self.diagnostics
            .iter()
            .filter(|d| d.frame_id == Some(frame_id))
            .collect()
    }

    pub fn nearest_keyframe_before(&self, frame_id: FrameId) -> Option<FrameId> {
        let idx = (frame_id.0 as usize).min(self.frames.len().saturating_sub(1));
        self.frames[..=idx]
            .iter()
            .rev()
            .find(|f| f.kind == FrameKind::VideoKey && !f.is_corrupted)
            .map(|f| f.id)
    }

    /// Build the default Zone 4 Lineage Breadcrumb for `frame_id`.
    pub fn lineage_for_frame(&self, frame_id: FrameId) -> LineageBreadcrumb {
        let Some(frame) = self.frame(frame_id) else {
            return LineageBreadcrumb::default();
        };

        let mut layers = Vec::new();
        match self.format {
            InputFormat::Flv => {
                layers.push(LineageLayer {
                    label: format!("FLV Tag #{}", frame.index),
                    badge: "FLV".to_owned(),
                    byte_range: frame.byte_range.clone(),
                    target: InspectTarget::FlvTag,
                });
            }
            InputFormat::Pcap | InputFormat::PcapNg => {
                for pkt in self.packets_of(frame_id).into_iter().take(1) {
                    layers.push(LineageLayer {
                        label: format!("{} #{}", pkt.protocol, pkt.index),
                        badge: pkt.protocol.clone(),
                        byte_range: pkt.byte_range.clone(),
                        target: pkt.inspect_target,
                    });
                }
            }
            _ => {
                layers.push(LineageLayer {
                    label: format!("Frame #{}", frame.index),
                    badge: frame.codec.short_name().to_owned(),
                    byte_range: frame.byte_range.clone(),
                    target: InspectTarget::RawBytes,
                });
            }
        }

        if let Some(first_sub) = self
            .sub_units_of(frame_id)
            .into_iter()
            .find(|s| s.inspect_target != InspectTarget::FlvTag)
        {
            layers.push(LineageLayer {
                label: first_sub.label.clone(),
                badge: sub_unit_badge(&first_sub.kind).to_owned(),
                byte_range: first_sub.byte_range.clone(),
                target: first_sub.inspect_target,
            });
        }

        LineageBreadcrumb { layers }
    }

    /// Build a Lineage Breadcrumb focused on a specific [`SubUnitId`].
    pub fn lineage_for_sub_unit(&self, sub_unit_id: SubUnitId) -> LineageBreadcrumb {
        let Some(sub) = self.sub_unit(sub_unit_id) else {
            return LineageBreadcrumb::default();
        };
        let Some(frame) = self.frame(sub.frame_id) else {
            return LineageBreadcrumb::default();
        };

        let mut layers = Vec::new();
        match self.format {
            InputFormat::Flv => {
                layers.push(LineageLayer {
                    label: format!("FLV Tag #{}", frame.index),
                    badge: "FLV".to_owned(),
                    byte_range: frame.byte_range.clone(),
                    target: InspectTarget::FlvTag,
                });
            }
            InputFormat::Pcap | InputFormat::PcapNg => {
                if let Some(pkt) = self.packets_of(frame.id).into_iter().next() {
                    layers.push(LineageLayer {
                        label: format!("{} #{}", pkt.protocol, pkt.index),
                        badge: pkt.protocol.clone(),
                        byte_range: pkt.byte_range.clone(),
                        target: pkt.inspect_target,
                    });
                }
            }
            _ => {}
        }
        layers.push(LineageLayer {
            label: sub.label.clone(),
            badge: sub_unit_badge(&sub.kind).to_owned(),
            byte_range: sub.byte_range.clone(),
            target: sub.inspect_target,
        });
        LineageBreadcrumb { layers }
    }

    /// Build a Lineage Breadcrumb focused directly on a [`PacketId`] (useful for standalone STUN/RTCP/TURN/RTSP packets).
    pub fn lineage_for_packet(&self, packet_id: PacketId) -> LineageBreadcrumb {
        let Some(pkt) = self.packet(packet_id) else {
            return LineageBreadcrumb::default();
        };
        let mut layers = vec![LineageLayer {
            label: format!("{} #{}", pkt.protocol, pkt.index),
            badge: pkt.protocol.clone(),
            byte_range: pkt.byte_range.clone(),
            target: pkt.inspect_target,
        }];
        if let Some(fid) = pkt.frame_id {
            for sub in self.sub_units_of(fid).into_iter().take(1) {
                if sub.byte_range != pkt.byte_range {
                    layers.push(LineageLayer {
                        label: sub.label.clone(),
                        badge: sub_unit_badge(&sub.kind).to_owned(),
                        byte_range: sub.byte_range.clone(),
                        target: sub.inspect_target,
                    });
                }
            }
        }
        LineageBreadcrumb { layers }
    }

    /// Build a Lineage Breadcrumb focused on a [`SignalingEvent`] (e.g. RTSP + nested SDP).
    pub fn lineage_for_signaling(&self, sig_id: SignalingId) -> LineageBreadcrumb {
        let Some(sig) = self.signaling_event(sig_id) else {
            return LineageBreadcrumb::default();
        };
        let mut layers = vec![LineageLayer {
            label: sig.summary.clone(),
            badge: sig.protocol.clone(),
            byte_range: sig.byte_range.clone(),
            target: sig.inspect_target,
        }];
        if let Some(fid) = sig.frame_id {
            for sub in self.sub_units_of(fid) {
                if sub.byte_range != sig.byte_range {
                    layers.push(LineageLayer {
                        label: sub.label.clone(),
                        badge: sub_unit_badge(&sub.kind).to_owned(),
                        byte_range: sub.byte_range.clone(),
                        target: sub.inspect_target,
                    });
                }
            }
        }
        LineageBreadcrumb { layers }
    }
}

const fn sub_unit_badge(kind: &SubUnitKind) -> &'static str {
    match kind {
        SubUnitKind::FlvHeader => "HDR",
        SubUnitKind::FlvTag => "FLV",
        SubUnitKind::H264Nalu { .. } => "AVC",
        SubUnitKind::HevcNalu { .. } => "HEVC",
        SubUnitKind::Av1Obu { .. } => "AV1",
        SubUnitKind::Av1SequenceHeader => "SEQ",
        SubUnitKind::Vp8Frame => "VP8",
        SubUnitKind::Vp9Frame => "VP9",
        SubUnitKind::AacAdtsFrame => "ADTS",
        SubUnitKind::AvcDecoderConfig => "avcC",
        SubUnitKind::HevcDecoderConfig => "hvcC",
        SubUnitKind::AudioSpecificConfig => "ASC",
        SubUnitKind::RtpPacket { .. } => "RTP",
        SubUnitKind::RtcpCompound => "RTCP",
        SubUnitKind::StunMessage => "STUN",
        SubUnitKind::TurnChannelData => "TURN",
        SubUnitKind::RtspMessage => "RTSP",
        SubUnitKind::SdpSession => "SDP",
        SubUnitKind::RawPayload => "RAW",
    }
}
