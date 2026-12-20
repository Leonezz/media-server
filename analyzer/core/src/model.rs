use std::{ops::Range, path::Path};

use codec_aac::mpeg4_configuration::audio_specific_config::{
    AudioSpecificConfig, SpecificConfig, audio_object_type::AudioObjectType,
};
use serde::{Deserialize, Serialize};
use tokio_util::bytes::Bytes;

use crate::{
    FrameTime, SessionBuilder, SessionOrigin, SnapshotVec, SourceId,
    detect::{InputFormat, detect_format},
    doctor::DiagnosticIssue,
    errors::AnalyzerResult,
    index::SessionIndex,
    ingest,
    source::ByteSource,
};

/// Half-open sample rectangle. Block probes use visible luma coordinates.
/// Reconstruction blocks use coded coordinates in their own component.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct BlockRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Reconstructed picture bounds in luma samples, excluding decoder padding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PictureGeometry {
    /// Visible window relative to the coded picture origin.
    pub crop: BlockRect,
    pub coded_width: u32,
    pub coded_height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prediction {
    Intra,
    Inter,
    Skip,
    Direct,
    Pcm,
}

/// Final predicted displacement in quarter-luma samples and its active list index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MotionVector {
    pub dx: i16,
    pub dy: i16,
    pub ref_idx: u8,
}

/// Prediction at one location on the coded 4×4 luma grid. The rectangle
/// covers only visible samples, including partial cells along cropped edges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PredictionCell {
    pub cell: BlockRect,
    pub slice_index: usize,
    pub mode: Prediction,
    /// An unused list has no vector. A zero displacement still uses a reference.
    pub motion: [Option<MotionVector>; 2],
}

/// Luma information with the granularity retained by the AVC entropy decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvcLuma {
    /// An inter macroblock without coded luma or a transform size.
    Uncoded,
    FourByFour {
        nonzero: u8,
    },
    EightByEight {
        coded: bool,
    },
    /// AC belongs to the selected 4×4, DC to the entire macroblock.
    Intra16x16 {
        ac_nonzero: u8,
        dc_coded: bool,
    },
}

/// AVC probe data for a non-PCM, non-skipped macroblock. Chroma pairs are
/// ordered Cb, Cr. Each chroma 4×4 covers 8×8 visible or cropped luma samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvcSample {
    /// Derived Intra_4x4 or Intra_8x8 direction. I16 direction is not retained.
    pub intra_mode: Option<u8>,
    pub luma: Option<AvcLuma>,
    pub chroma_intra_mode: Option<u8>,
    pub chroma_qp: [u8; 2],
    pub chroma_ac: [u8; 2],
    /// Coded DC groups for the entire macroblock, unavailable for CAVLC.
    pub chroma_dc: Option<[bool; 2]>,
}

/// Boundary strengths on the coded 4×4 grid. A zero also covers absent edges.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HevcDeblock {
    pub left_bs: u8,
    pub top_bs: u8,
    pub beta_offset_div2: i8,
    pub tc_offset_div2: i8,
}

/// Resolved sample adaptive offset parameters after CTU merges and scaling.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HevcSao {
    #[default]
    Off,
    Band {
        start: u8,
        offsets: [i16; 4],
    },
    Edge {
        class: u8,
        offsets: [i16; 4],
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HevcFilters {
    /// Local bypass is independent of the surrounding CTU's parameters.
    pub bypass: bool,
    pub deblock: Option<HevcDeblock>,
    /// CTU parameters in Y, Cb, Cr order.
    pub sao: [HevcSao; 3],
}

/// One decoded probe sample shared by the decoder and headless projections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockDetails {
    Avc {
        transform_8x8: Option<bool>,
        cbp: Option<u8>,
        cabac: bool,
        sample: Option<AvcSample>,
    },
    Hevc {
        tile_id: u32,
        intra_mode: Option<u8>,
        luma_cbf: Option<bool>,
        filters: HevcFilters,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoBlock {
    /// Raster grid (MB or CTU) and actual coding unit, clipped to the preview.
    pub grid: BlockRect,
    pub grid_size: u32,
    pub address: u32,
    pub unit: BlockRect,
    pub unit_size: u32,
    /// Visible portion of the coded 4×4 sampling grid, independent of partitions.
    pub cell: BlockRect,
    pub slice_index: usize,
    pub qp_y: i8,
    pub slice_qp_y: i8,
    pub mode: Prediction,
    pub motion: [Option<MotionVector>; 2],
    pub details: BlockDetails,
}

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
pub struct TransportId(pub u32);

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
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TrackFlags {
    pub raw: u32,
    pub enabled: bool,
    pub in_movie: bool,
    pub in_preview: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TrackCapabilityReason {
    Encrypted {
        sample_entry: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        original_format: Option<String>,
    },
    UnknownHandler {
        handler: String,
    },
    EmptySampleDescription,
    UnsupportedEsdsObjectType {
        object_type_indication: u8,
    },
    UnsupportedSampleEntry {
        fourcc: String,
    },
    HandlerSampleEntryMismatch {
        handler: String,
        sample_entry: String,
    },
    InvalidDecoderConfig {
        code: String,
    },
    SkippedByPlaybackSelection,
    EmptyTrack,
    NoMediaFragmentsYet,
    NoPreviewDecoder {
        codec: CodecKind,
    },
    UnsupportedAacProfile,
    UnsupportedAacChannels {
        configuration: u8,
    },
    UnsupportedAacFrameLength,
    UnsupportedAvcFormat,
    UnsupportedAvcProfile {
        profile_idc: u8,
    },
    UnsupportedHevcFormat,
    UnsupportedOpusMapping {
        family: u8,
    },
}

impl TrackCapabilityReason {
    pub fn summary(&self) -> String {
        match self {
            Self::Encrypted {
                sample_entry,
                original_format: Some(orig),
            } => format!("Encrypted ({sample_entry}, original {orig})"),
            Self::Encrypted {
                sample_entry,
                original_format: None,
            } => format!("Encrypted ({sample_entry})"),
            Self::UnknownHandler { handler } => format!("Unsupported handler {handler}"),
            Self::EmptySampleDescription => "Empty sample description (stsd)".to_owned(),
            Self::UnsupportedEsdsObjectType {
                object_type_indication,
            } => format!("Unsupported esds OTI 0x{object_type_indication:02X}"),
            Self::UnsupportedSampleEntry { fourcc } => {
                format!("Unsupported sample entry {fourcc}")
            }
            Self::HandlerSampleEntryMismatch {
                handler,
                sample_entry,
            } => format!("Handler {handler} mismatches sample entry {sample_entry}"),
            Self::InvalidDecoderConfig { code } => {
                format!("Invalid decoder configuration ({code})")
            }
            Self::SkippedByPlaybackSelection => "Skipped by playback selection".to_owned(),
            Self::EmptyTrack => "No samples declared".to_owned(),
            Self::NoMediaFragmentsYet => "Init only; no media fragments yet".to_owned(),
            Self::NoPreviewDecoder { codec } => {
                format!("No preview decoder for {}", codec.short_name())
            }
            Self::UnsupportedAacProfile => "Preview requires AAC-LC".to_owned(),
            Self::UnsupportedAacChannels { configuration } => format!(
                "AAC preview requires mono or stereo (channelConfiguration {configuration})"
            ),
            Self::UnsupportedAacFrameLength => {
                "AAC preview requires 1024 samples per frame".to_owned()
            }
            Self::UnsupportedAvcFormat => {
                "H.264 preview requires progressive 8-bit monochrome or 4:2:0".to_owned()
            }
            Self::UnsupportedAvcProfile { profile_idc } => {
                format!("H.264 preview does not support profile_idc {profile_idc}")
            }
            Self::UnsupportedHevcFormat => {
                "HEVC preview requires 4:2:0 with 8, 10 or 12 bits per component".to_owned()
            }
            Self::UnsupportedOpusMapping { family } => {
                format!("Preview does not support Opus mapping family {family}")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackCapabilities {
    pub discovered: bool,
    /// The adapter can demux this description, independently of track selection.
    pub demux_supported: bool,
    /// At least one media sample was indexed. Configuration records do not count.
    pub indexed: bool,
    pub syntax_inspectable: bool,
    /// Analyzer has a preview backend for the indexed samples' codec and
    /// configuration. Individual damaged or incomplete frames may still fail.
    pub playback_supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<TrackCapabilityReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackContainerInfo {
    pub handler_fourcc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_entry_fourcc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub esds_object_type_indication: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags: Option<TrackFlags>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alternate_group: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_duration_ticks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_sample_count: Option<u64>,
    pub encrypted: bool,
    pub capabilities: TrackCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trak_byte_range: Option<Range<usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stsd_byte_range: Option<Range<usize>>,
}

impl TrackContainerInfo {
    pub fn describe_details(&self, indexed_samples: usize) -> String {
        let mut parts = vec![format!("handler={}", self.handler_fourcc)];
        if let Some(entry) = &self.sample_entry_fourcc {
            parts.push(format!("entry={entry}"));
        }
        if let Some(oti) = self.esds_object_type_indication {
            parts.push(format!("oti=0x{oti:02X}"));
        }
        if let Some(lang) = &self.language {
            parts.push(format!("lang={lang}"));
        }
        if let Some(flags) = self.flags
            && !flags.enabled
        {
            parts.push("disabled".to_owned());
        }
        if let Some(group) = self.alternate_group
            && group != 0
        {
            parts.push(format!("alt_group={group}"));
        }
        if self.encrypted {
            parts.push("encrypted".to_owned());
        }
        parts.push(format!("indexed={indexed_samples}"));
        if let Some(declared) = self.declared_sample_count {
            parts.push(format!("declared={declared}"));
        }
        let status = if self.capabilities.indexed {
            "indexed"
        } else if self.capabilities.syntax_inspectable {
            "syntax_only"
        } else {
            "discovered"
        };
        parts.push(format!("status={status}"));
        for (key, supported) in [
            ("demux", self.capabilities.demux_supported),
            ("playback", self.capabilities.playback_supported),
        ] {
            let value = if supported {
                "supported"
            } else {
                "unsupported"
            };
            parts.push(format!("{key}={value}"));
        }
        if let Some(reason) = &self.capabilities.reason {
            parts.push(format!("reason={}", reason.summary()));
        }
        parts.join(", ")
    }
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
    pub fn supports_video_preview(&self) -> bool {
        matches!(self, Self::H264 | Self::Hevc)
    }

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

/// Shared with the HEVC reconstruction path, which reads the active SPS independently.
pub fn supports_hevc_preview_format(chroma_idc: u8, luma_depth: u8, chroma_depth: u8) -> bool {
    chroma_idc == 1 && luma_depth == chroma_depth && matches!(luma_depth, 8 | 10 | 12)
}

pub fn supports_aac_preview_profile(object_type: AudioObjectType) -> bool {
    object_type == AudioObjectType::AACLC
}

/// Mirror Symphonia's configuration checks without constructing a decoder during indexing.
pub fn aac_preview_limit(asc: &AudioSpecificConfig) -> Option<TrackCapabilityReason> {
    // An explicit SBR/PS wrapper can contain an AAC-LC core.
    if asc.extension_audio_object_type == AudioObjectType::SBR
        || !supports_aac_preview_profile(asc.audio_object_type)
    {
        return Some(TrackCapabilityReason::UnsupportedAacProfile);
    }
    // Configuration 0 requires a program config element, unsupported even for stereo.
    if !matches!(asc.channel_configuration, 1 | 2) {
        return Some(TrackCapabilityReason::UnsupportedAacChannels {
            configuration: asc.channel_configuration,
        });
    }
    if matches!(&asc.specific_config, SpecificConfig::Ga(ga) if ga.frame_length_flag) {
        return Some(TrackCapabilityReason::UnsupportedAacFrameLength);
    }
    None
}

pub fn supports_opus_preview(mapping_family: u8) -> bool {
    mapping_family == 0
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_track_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_packet: Option<PacketId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_info: Option<TrackContainerInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FrameKind {
    /// A bounded source record without an established picture or audio packet.
    Unit,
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
            Self::VideoKey => "KEY",
            Self::VideoDelta => "P/B",
            Self::Audio => "AUD",
            Self::Config => "CFG",
            Self::Script => "META",
            Self::Signaling => "SIG",
            Self::Unit => "UNIT",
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
            Self::Unit => "unit",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InspectTarget {
    FlvHeader,
    FlvPreviousTagSize,
    FlvTag,
    AnnexB,
    IvfHeader,
    IvfFrame,
    H264Nalu,
    H264Sps,
    H264Pps,
    H264AvccConfig,
    HevcNalu,
    HevcHvccConfig,
    Av1Config,
    Av1Obu,
    Av1SequenceHeader,
    Vp8Frame,
    Vp9FrameHeader,
    Vp9SuperframeIndex,
    AacAudioSpecificConfig,
    AacAdtsFrame,
    OpusHead,
    OpusSpecificBox,
    VpCodecConfig,
    OpusPacket,
    RtpPacket,
    RtpH264Packet,
    RtcpCompound,
    StunMessage,
    TurnChannelData,
    RtspRequest,
    RtspResponse,
    RtspInterleaved,
    SdpSession,
    IsobmffBox,
    Mp4Sample,
    HlsPlaylist,
    DashMpd,
    RawBytes,
    Http(HttpPartKind),
}

impl InspectTarget {
    /// The outer inspector already mounts the syntax of enclosed codec units.
    pub fn embeds_sub_units(self) -> bool {
        matches!(
            self,
            Self::FlvTag
                | Self::Mp4Sample
                | Self::AnnexB
                | Self::IvfFrame
                | Self::H264AvccConfig
                | Self::H264Nalu
                | Self::HevcHvccConfig
                | Self::HevcNalu
                | Self::Av1Config
                | Self::Av1Obu
        )
    }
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
    Vp9SuperframeIndex,
    AacAdtsFrame,
    OpusHead,
    OpusSpecificBox,
    VpCodecConfig,
    OpusPacket,
    AvcDecoderConfig,
    HevcDecoderConfig,
    Av1DecoderConfig,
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

/// An HTTP/1 head, a chunk including its framing, or an unchunked body fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HttpPartKind {
    Request,
    Response,
    Chunk,
    Body,
}

impl HttpPartKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Request => "Request",
            Self::Response => "Response",
            Self::Chunk => "Chunk",
            Self::Body => "Body",
        }
    }

    pub const fn is_text(self) -> bool {
        matches!(self, Self::Request | Self::Response)
    }

    pub fn payload_kind(self, bytes: &[u8]) -> crate::PayloadKind {
        if self.is_text() && std::str::from_utf8(bytes).is_ok_and(|text| !text.trim().is_empty()) {
            crate::PayloadKind::TextUtf8
        } else {
            crate::PayloadKind::Binary
        }
    }
}

/// A contiguous part of one HTTP record consumed by the media reader.
/// Servers may ignore Range and return bytes both before and after the requested span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpMediaMapping {
    pub wire_start: usize,
    pub source: Range<usize>,
}

/// Local HTTP bytes can contain credentials. Do not put them into session
/// reports, debug logs or the reconstructed media source.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRecord {
    pub kind: HttpPartKind,
    /// One-based position within this response. TransportId, on the other
    /// hand, also counts request, response and connection events.
    pub chunk_number: Option<usize>,
    pub bytes: Bytes,
    /// Available payload in local wire coordinates, excluding all chunk framing.
    pub data_range: Range<usize>,
    pub media: Option<HttpMediaMapping>,
}

impl HttpRecord {
    /// Local wire extent of the mapping, excluding framing and skipped body bytes.
    pub fn mapped_data(&self) -> Option<Range<usize>> {
        let mapping = self.media.as_ref()?;
        let end = mapping.wire_start.checked_add(mapping.source.len())?;
        (!mapping.source.is_empty()
            && self.data_range.start <= mapping.wire_start
            && end <= self.data_range.end
            && self.data_range.end <= self.bytes.len())
        .then_some(mapping.wire_start..end)
    }

    pub fn media_range(&self) -> Option<Range<usize>> {
        self.mapped_data()?;
        Some(self.media.as_ref()?.source.clone())
    }

    pub fn media_offset(&self, local_offset: usize) -> Option<usize> {
        let local = self.mapped_data()?;
        let media = &self.media.as_ref()?.source;
        local
            .contains(&local_offset)
            .then(|| media.start + (local_offset - local.start))
    }

    pub fn packet_overlap(&self, packet: &PacketRecord) -> Option<Range<usize>> {
        let local = self.mapped_data()?;
        let media = &self.media.as_ref()?.source;
        let start = media.start.max(packet.byte_range.start);
        let end = media.end.min(packet.byte_range.end);
        (start < end)
            .then(|| (local.start + (start - media.start))..(local.start + (end - media.start)))
    }
}

impl std::fmt::Debug for HttpRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRecord")
            .field("kind", &self.kind)
            .field("chunk_number", &self.chunk_number)
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// A connection event or a captured HTTP record, independent of protocol signaling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportEvent {
    pub id: TransportId,
    pub index: usize,
    pub timestamp_us: i64,
    pub direction: String,
    pub protocol: String,
    pub summary: String,
    /// Source offsets only. HTTP records use their own local byte coordinates.
    pub byte_range: Range<usize>,
    pub inspect_target: InspectTarget,
    #[serde(skip)]
    pub http: Option<HttpRecord>,
}

impl TransportEvent {
    /// HTTP bytes include framing and live in the record's local coordinates.
    /// An empty source range alone does not mean the wire bytes are missing.
    pub fn wire_len(&self) -> Option<usize> {
        match &self.http {
            Some(record) => Some(record.bytes.len()),
            None if !self.byte_range.is_empty() => Some(self.byte_range.len()),
            None => None,
        }
    }

    pub fn no_bytes_reason(&self) -> Option<&'static str> {
        if self.wire_len().is_some() {
            return None;
        }
        Some(if self.protocol == "HTTP" {
            "This event has no attached HTTP bytes. Raw messages stay in the capture."
        } else {
            "Connection metadata only. The client did not capture packet bytes for this event."
        })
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
    /// Sanitized transcript for a live RTSP event without retained bytes.
    /// Never duplicate file, manifest or handshake contents in this record.
    #[serde(skip)]
    pub transcript: Option<String>,
}

impl SignalingEvent {
    /// Live RTSP control messages retain only a sanitized transcript. A nonempty
    /// source range always takes precedence, including RTSP imported from a file.
    pub fn redacted_transcript(&self) -> Option<&str> {
        if self.byte_range.is_empty() && self.protocol == "RTSP" {
            self.transcript.as_deref().filter(|text| !text.is_empty())
        } else {
            None
        }
    }

    pub fn no_bytes_reason(&self) -> Option<&'static str> {
        if !self.byte_range.is_empty() || self.redacted_transcript().is_some() {
            return None;
        }
        Some(match self.protocol.as_str() {
            "RTSP" | "RTMP-AMF" => {
                "Summary only. Message bytes were omitted to protect credentials and stream keys."
            }
            _ => "Metadata only. No message bytes were captured for this event.",
        })
    }
}

/// Descriptive keyframe-interval statistics for one video track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackGopStats {
    pub keyframe_count: usize,
    pub interval_count: usize,
    pub min_interval_ms: Option<i64>,
    pub max_interval_ms: Option<i64>,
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
    #[serde(default)]
    pub info_count: usize,
}

impl SessionSummary {
    #[inline]
    pub const fn actionable_count(&self) -> usize {
        self.error_count + self.warning_count
    }

    #[inline]
    pub const fn diagnostic_count(&self) -> usize {
        self.error_count + self.warning_count + self.info_count
    }
}

/// Complete analyzed stream session combining the immutable mmap [`ByteSource`] with indexed
/// multi-layer timelines, lineage links, and Stream Doctor diagnostics.
#[derive(Debug, Clone)]
pub struct AnalysisSession {
    pub source_id: SourceId,
    pub revision: u64,
    // Only the builder can certify an append. Changing the public revision
    // number alone must never extend the decoder's cache lifetime.
    pub(crate) stable_revisions: Range<u64>,
    pub origin: SessionOrigin,
    /// Only capture timestamps are arrival measurements. File demuxers may
    /// populate packet time from the media clock for ordering.
    pub has_packet_arrivals: bool,
    pub(crate) index: SessionIndex,
    pub(crate) frame_times: imbl::HashMap<FrameId, FrameTime>,
    pub(crate) container_configs: crate::ingest::ContainerConfigs,
    pub source: ByteSource,
    pub name: String,
    pub format: InputFormat,
    pub container_header_range: Option<Range<usize>>,
    pub tracks: Vec<MediaTrack>,
    pub frames: SnapshotVec<MediaFrame>,
    pub sub_units: SnapshotVec<SubUnit>,
    pub packets: SnapshotVec<PacketRecord>,
    pub transport: SnapshotVec<TransportEvent>,
    pub signaling: SnapshotVec<SignalingEvent>,
    pub diagnostics: SnapshotVec<DiagnosticIssue>,
    pub summary: SessionSummary,
}

impl AnalysisSession {
    /// The immediately preceding revision when previously published records,
    /// their issue links and track metadata are unchanged. Compare source IDs too.
    pub fn append_base_revision(&self) -> Option<u64> {
        self.revision
            .checked_sub(1)
            .filter(|&r| self.extends_revision(r))
    }

    /// True if all snapshots since this earlier revision preserved their prefix.
    /// The caller must also match the source ID. Replays start a new chain.
    pub fn extends_revision(&self, revision: u64) -> bool {
        self.revision == self.stable_revisions.end && self.stable_revisions.contains(&revision)
    }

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
        Ok(SessionBuilder::new(format, SessionOrigin::Recording).finish(source, draft))
    }

    /// Construct a complete [`AnalysisSession`] from pre-assembled tracks, frames, packets, and
    /// signaling (used by both offline ingesters and [`analyzer_live`] incremental accumulators).
    #[allow(clippy::too_many_arguments)]
    pub fn from_assembled(
        source: ByteSource,
        format: InputFormat,
        container_header_range: Option<Range<usize>>,
        tracks: Vec<MediaTrack>,
        frames: Vec<MediaFrame>,
        sub_units: Vec<SubUnit>,
        packets: Vec<PacketRecord>,
        signaling: Vec<SignalingEvent>,
    ) -> Self {
        SessionBuilder::new(format, SessionOrigin::LiveTransport).finish(
            source,
            ingest::IngestDraft {
                container_header_range,
                tracks,
                frames: frames.into(),
                sub_units: sub_units.into(),
                packets: packets.into(),
                signaling: signaling.into(),
                ..Default::default()
            },
        )
    }

    pub fn with_origin(mut self, origin: SessionOrigin) -> Self {
        self.origin = origin;
        self
    }

    /// Replace diagnostics and rebuild all derived diagnostic indexes and cached groups.
    pub fn set_diagnostics(&mut self, diagnostics: SnapshotVec<DiagnosticIssue>) {
        self.index.replace_issues(diagnostics.iter());
        self.index
            .rebuild_groups(&diagnostics, &self.frames, &self.packets);
        self.summary.error_count = self.index.error_count();
        self.summary.warning_count = self.index.warning_count();
        self.summary.info_count = self.index.info_count();
        self.diagnostics = diagnostics;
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
    pub fn transport_event(&self, id: TransportId) -> Option<&TransportEvent> {
        self.transport.get(id.0 as usize)
    }

    pub fn supports_http_mapping(&self) -> bool {
        matches!(
            (self.origin, self.format),
            (SessionOrigin::ReconstructedFlv, InputFormat::Flv)
                | (SessionOrigin::LiveTransport, InputFormat::Mp4)
        )
    }

    /// Tags and top-level boxes are disjoint in source byte order. Resolve in
    /// the current snapshot as later chunks may have completed more packets.
    pub fn transport_packet_range(&self, id: TransportId) -> Range<usize> {
        if !self.supports_http_mapping() {
            return 0..0;
        }
        let Some(range) = self
            .transport_event(id)
            .and_then(|event| event.http.as_ref())
            .and_then(HttpRecord::media_range)
        else {
            return 0..0;
        };
        let first = self
            .packets
            .partition_point(|p| p.byte_range.end <= range.start);
        let end = self
            .packets
            .partition_point(|p| p.byte_range.start < range.end);
        if first < end { first..end } else { 0..0 }
    }

    /// Resolve a picked HTTP byte to a complete tag or box. Framing, the FLV
    /// preamble, PreviousTagSize fields and incomplete tags have no packet.
    pub fn transport_packet_at(
        &self,
        id: TransportId,
        local_offset: usize,
    ) -> Option<&PacketRecord> {
        if !self.supports_http_mapping() {
            return None;
        }
        let http = self.transport_event(id)?.http.as_ref()?;
        let media = http.media_offset(local_offset)?;
        let index = self
            .packets
            .partition_point(|packet| packet.byte_range.end <= media);
        let packet = self
            .packets
            .get(index)
            .filter(|packet| packet.byte_range.contains(&media))?;
        self.verified_packet_overlap(http, packet)?;
        Some(packet)
    }

    /// Reconstructed FLV may omit a tag rejected by the demuxer. Never
    /// attribute the next tag's fields to different bytes at the same offset.
    pub(crate) fn verified_packet_overlap(
        &self,
        http: &HttpRecord,
        packet: &PacketRecord,
    ) -> Option<Range<usize>> {
        let local = http.packet_overlap(packet)?;
        let start = http.media_offset(local.start)?;
        self.source
            .matches_at(start, http.bytes.get(local.clone())?)
            .then_some(local)
    }

    pub fn transport_packets(&self, id: TransportId) -> impl Iterator<Item = &PacketRecord> {
        self.packets.range(self.transport_packet_range(id))
    }

    #[inline]
    pub fn signaling_event(&self, id: SignalingId) -> Option<&SignalingEvent> {
        self.signaling.get(id.0 as usize)
    }

    /// Raw control messages stay local to the capture. The inspector borrows
    /// them from the selected event's original range, never a serialized copy.
    pub fn signaling_text(&self, id: SignalingId) -> Option<&str> {
        let event = self.signaling_event(id)?;
        if event.byte_range.is_empty() {
            return event.redacted_transcript();
        }
        if matches!(
            event.inspect_target,
            InspectTarget::HlsPlaylist
                | InspectTarget::DashMpd
                | InspectTarget::SdpSession
                | InspectTarget::RtspRequest
                | InspectTarget::RtspResponse
        ) || event.protocol == "MSF"
        {
            return std::str::from_utf8(self.source.slice(event.byte_range.clone()).ok()?).ok();
        }
        None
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
}

pub const fn sub_unit_badge(kind: &SubUnitKind) -> &'static str {
    match kind {
        SubUnitKind::FlvHeader => "HDR",
        SubUnitKind::FlvTag => "FLV",
        SubUnitKind::H264Nalu { .. } => "AVC",
        SubUnitKind::HevcNalu { .. } => "HEVC",
        SubUnitKind::Av1Obu { .. } => "AV1",
        SubUnitKind::Av1SequenceHeader => "SEQ",
        SubUnitKind::Vp8Frame => "VP8",
        SubUnitKind::Vp9Frame => "VP9",
        SubUnitKind::Vp9SuperframeIndex => "VP9 index",
        SubUnitKind::AacAdtsFrame => "ADTS",
        SubUnitKind::OpusHead => "OpusHead",
        SubUnitKind::OpusSpecificBox => "dOps",
        SubUnitKind::VpCodecConfig => "vpcC",
        SubUnitKind::OpusPacket => "Opus",
        SubUnitKind::AvcDecoderConfig => "avcC",
        SubUnitKind::HevcDecoderConfig => "hvcC",
        SubUnitKind::Av1DecoderConfig => "av1C",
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
