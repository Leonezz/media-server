//! Built-in syntax identities and their projections. Consumers receive
//! semantic roles and the exact watch paths through the inspector.
use analyzer_core::{
    InspectTarget, PayloadKind, SubUnitKind,
    inspect::{RecordRole, SyntaxProfile, SyntaxScope, UnitProfile, UnitRole},
};

pub mod targets {
    use analyzer_core::InspectTarget;
    pub const HTTP_REQUEST: InspectTarget = InspectTarget::named("HttpRequest");
    pub const HTTP_RESPONSE: InspectTarget = InspectTarget::named("HttpResponse");
    pub const HTTP_CHUNK: InspectTarget = InspectTarget::named("HttpChunk");
    pub const HTTP_BODY: InspectTarget = InspectTarget::named("HttpBody");
    pub const FLV_HEADER: InspectTarget = InspectTarget::named("FlvHeader");
    pub const FLV_PREVIOUS_TAG_SIZE: InspectTarget = InspectTarget::named("FlvPreviousTagSize");
    pub const FLV_TAG: InspectTarget = InspectTarget::named("FlvTag");
    pub const ANNEX_B: InspectTarget = InspectTarget::named("AnnexB");
    pub const IVF_HEADER: InspectTarget = InspectTarget::named("IvfHeader");
    pub const IVF_FRAME: InspectTarget = InspectTarget::named("IvfFrame");
    pub const H264_NALU: InspectTarget = InspectTarget::named("H264Nalu");
    pub const H264_SPS: InspectTarget = InspectTarget::named("H264Sps");
    pub const H264_PPS: InspectTarget = InspectTarget::named("H264Pps");
    pub const H264_AVCC_CONFIG: InspectTarget = InspectTarget::named("H264AvccConfig");
    pub const HEVC_NALU: InspectTarget = InspectTarget::named("HevcNalu");
    pub const HEVC_HVCC_CONFIG: InspectTarget = InspectTarget::named("HevcHvccConfig");
    pub const AV1_CONFIG: InspectTarget = InspectTarget::named("Av1Config");
    pub const AV1_OBU: InspectTarget = InspectTarget::named("Av1Obu");
    pub const AV1_SEQUENCE_HEADER: InspectTarget = InspectTarget::named("Av1SequenceHeader");
    pub const VP8_FRAME: InspectTarget = InspectTarget::named("Vp8Frame");
    pub const VP9_FRAME_HEADER: InspectTarget = InspectTarget::named("Vp9FrameHeader");
    pub const VP9_SUPERFRAME_INDEX: InspectTarget = InspectTarget::named("Vp9SuperframeIndex");
    pub const AAC_AUDIO_SPECIFIC_CONFIG: InspectTarget =
        InspectTarget::named("AacAudioSpecificConfig");
    pub const AAC_ADTS_FRAME: InspectTarget = InspectTarget::named("AacAdtsFrame");
    pub const OPUS_HEAD: InspectTarget = InspectTarget::named("OpusHead");
    pub const OPUS_SPECIFIC_BOX: InspectTarget = InspectTarget::named("OpusSpecificBox");
    pub const VP_CODEC_CONFIG: InspectTarget = InspectTarget::named("VpCodecConfig");
    pub const OPUS_PACKET: InspectTarget = InspectTarget::named("OpusPacket");
    pub const RTP_PACKET: InspectTarget = InspectTarget::named("RtpPacket");
    pub const RTP_H264_PACKET: InspectTarget = InspectTarget::named("RtpH264Packet");
    pub const RTCP_COMPOUND: InspectTarget = InspectTarget::named("RtcpCompound");
    pub const STUN_MESSAGE: InspectTarget = InspectTarget::named("StunMessage");
    pub const TURN_CHANNEL_DATA: InspectTarget = InspectTarget::named("TurnChannelData");
    pub const RTSP_REQUEST: InspectTarget = InspectTarget::named("RtspRequest");
    pub const RTSP_RESPONSE: InspectTarget = InspectTarget::named("RtspResponse");
    pub const RTSP_INTERLEAVED: InspectTarget = InspectTarget::named("RtspInterleaved");
    pub const SDP_SESSION: InspectTarget = InspectTarget::named("SdpSession");
    pub const ISOBMFF_BOX: InspectTarget = InspectTarget::named("IsobmffBox");
    pub const MP4_SAMPLE: InspectTarget = InspectTarget::named("Mp4Sample");
    pub const HLS_PLAYLIST: InspectTarget = InspectTarget::named("HlsPlaylist");
    pub const DASH_MPD: InspectTarget = InspectTarget::named("DashMpd");
}
pub mod units {
    use analyzer_core::{Key, SubUnitKind};
    pub const FLV_HEADER: SubUnitKind = SubUnitKind::named("FlvHeader");
    pub const FLV_TAG: SubUnitKind = SubUnitKind::named("FlvTag");
    pub const H264_NALU: Key = Key::literal("H264Nalu");
    pub const HEVC_NALU: Key = Key::literal("HevcNalu");
    pub const AV1_OBU: Key = Key::literal("Av1Obu");
    pub const AV1_SEQUENCE_HEADER: SubUnitKind = SubUnitKind::named("Av1SequenceHeader");
    pub const VP8_FRAME: SubUnitKind = SubUnitKind::named("Vp8Frame");
    pub const VP9_FRAME: SubUnitKind = SubUnitKind::named("Vp9Frame");
    pub const VP9_SUPERFRAME_INDEX: SubUnitKind = SubUnitKind::named("Vp9SuperframeIndex");
    pub const AAC_ADTS_FRAME: SubUnitKind = SubUnitKind::named("AacAdtsFrame");
    pub const OPUS_HEAD: SubUnitKind = SubUnitKind::named("OpusHead");
    pub const OPUS_SPECIFIC_BOX: SubUnitKind = SubUnitKind::named("OpusSpecificBox");
    pub const VP_CODEC_CONFIG: SubUnitKind = SubUnitKind::named("VpCodecConfig");
    pub const OPUS_PACKET: SubUnitKind = SubUnitKind::named("OpusPacket");
    pub const AVC_DECODER_CONFIG: SubUnitKind = SubUnitKind::named("AvcDecoderConfig");
    pub const HEVC_DECODER_CONFIG: SubUnitKind = SubUnitKind::named("HevcDecoderConfig");
    pub const AV1_DECODER_CONFIG: SubUnitKind = SubUnitKind::named("Av1DecoderConfig");
    pub const AUDIO_SPECIFIC_CONFIG: SubUnitKind = SubUnitKind::named("AudioSpecificConfig");
    pub const RTP_PACKET: Key = Key::literal("RtpPacket");
    pub const RTCP_COMPOUND: SubUnitKind = SubUnitKind::named("RtcpCompound");
    pub const STUN_MESSAGE: SubUnitKind = SubUnitKind::named("StunMessage");
    pub const TURN_CHANNEL_DATA: SubUnitKind = SubUnitKind::named("TurnChannelData");
    pub const RTSP_MESSAGE: SubUnitKind = SubUnitKind::named("RtspMessage");
    pub const SDP_SESSION: SubUnitKind = SubUnitKind::named("SdpSession");
}

pub fn profile(target: InspectTarget) -> SyntaxProfile {
    let scope = match target {
        targets::HTTP_REQUEST
        | targets::HTTP_RESPONSE
        | targets::HTTP_CHUNK
        | targets::HTTP_BODY
        | crate::targets::RTP_PACKET
        | crate::targets::RTP_H264_PACKET
        | crate::targets::RTCP_COMPOUND
        | crate::targets::RTSP_INTERLEAVED
        | crate::targets::TURN_CHANNEL_DATA
        | crate::targets::STUN_MESSAGE => SyntaxScope::Transport,
        crate::targets::ISOBMFF_BOX
        | crate::targets::MP4_SAMPLE
        | crate::targets::FLV_HEADER
        | crate::targets::FLV_PREVIOUS_TAG_SIZE
        | crate::targets::FLV_TAG
        | crate::targets::IVF_HEADER
        | crate::targets::IVF_FRAME
        | crate::targets::ANNEX_B
        | crate::targets::RTSP_REQUEST
        | crate::targets::RTSP_RESPONSE
        | crate::targets::SDP_SESSION
        | InspectTarget::RawBytes => SyntaxScope::Container,
        _ => SyntaxScope::Codec,
    };
    let role = match target {
        crate::targets::FLV_HEADER
        | crate::targets::FLV_PREVIOUS_TAG_SIZE
        | crate::targets::H264_SPS
        | crate::targets::H264_PPS
        | crate::targets::H264_AVCC_CONFIG
        | crate::targets::HEVC_HVCC_CONFIG
        | crate::targets::AV1_CONFIG
        | crate::targets::AV1_SEQUENCE_HEADER
        | crate::targets::IVF_HEADER
        | crate::targets::OPUS_HEAD
        | crate::targets::OPUS_SPECIFIC_BOX
        | crate::targets::VP_CODEC_CONFIG
        | crate::targets::AAC_AUDIO_SPECIFIC_CONFIG => RecordRole::Configuration,
        crate::targets::AAC_ADTS_FRAME | crate::targets::OPUS_PACKET => RecordRole::Audio,
        crate::targets::RTSP_REQUEST
        | crate::targets::RTSP_RESPONSE
        | crate::targets::SDP_SESSION
        | crate::targets::HLS_PLAYLIST
        | crate::targets::DASH_MPD
        | crate::targets::STUN_MESSAGE
        | crate::targets::TURN_CHANNEL_DATA
        | crate::targets::RTCP_COMPOUND => RecordRole::Signaling,
        crate::targets::H264_NALU
        | crate::targets::ANNEX_B
        | crate::targets::IVF_FRAME
        | crate::targets::MP4_SAMPLE
        | crate::targets::HEVC_NALU
        | crate::targets::AV1_OBU
        | crate::targets::VP8_FRAME
        | crate::targets::VP9_FRAME_HEADER
        | crate::targets::VP9_SUPERFRAME_INDEX => RecordRole::Video,
        _ => RecordRole::Data,
    };
    let watches: &'static [&'static str] = match target {
        crate::targets::FLV_TAG => &[
            "tag_type",
            "effective_timestamp_ms",
            "slice_type",
            "slice_qp_y",
        ],
        crate::targets::AAC_ADTS_FRAME => &["sampling_frequency_index", "aac_frame_length"],
        crate::targets::OPUS_HEAD => &["output_channel_count", "pre_skip"],
        crate::targets::OPUS_PACKET => &["config", "c"],
        crate::targets::ANNEX_B | crate::targets::H264_NALU | crate::targets::HEVC_NALU => &[
            "nal_unit_type",
            "slice_type",
            "frame_num",
            "slice_qp_y",
            "slice_pic_order_cnt_lsb",
        ],
        crate::targets::H264_AVCC_CONFIG => &["AVCProfileIndication"],
        crate::targets::AAC_AUDIO_SPECIFIC_CONFIG => {
            &["audio_object_type", "sampling_frequency_index"]
        }
        crate::targets::RTP_PACKET | crate::targets::RTP_H264_PACKET => {
            &["sequence_number", "payload_type"]
        }
        _ => &[],
    };
    let payload = match target {
        crate::targets::H264_NALU
        | crate::targets::H264_SPS
        | crate::targets::H264_PPS
        | crate::targets::HEVC_NALU => PayloadKind::EbspNal,
        crate::targets::RTSP_REQUEST
        | crate::targets::RTSP_RESPONSE
        | crate::targets::SDP_SESSION
        | crate::targets::HLS_PLAYLIST
        | crate::targets::DASH_MPD => PayloadKind::TextUtf8,
        targets::HTTP_REQUEST | targets::HTTP_RESPONSE => PayloadKind::TextUtf8,
        _ => PayloadKind::Binary,
    };
    let embeds_units = matches!(
        target,
        crate::targets::FLV_TAG
            | crate::targets::MP4_SAMPLE
            | crate::targets::ANNEX_B
            | crate::targets::IVF_FRAME
            | crate::targets::H264_AVCC_CONFIG
            | crate::targets::H264_NALU
            | crate::targets::HEVC_HVCC_CONFIG
            | crate::targets::HEVC_NALU
            | crate::targets::AV1_CONFIG
            | crate::targets::AV1_OBU
    );
    let badge = match target {
        crate::targets::FLV_HEADER => "FLV-HDR",
        crate::targets::FLV_PREVIOUS_TAG_SIZE => "FLV-SIZE",
        crate::targets::FLV_TAG => "FLV",
        crate::targets::ANNEX_B => "Annex B",
        crate::targets::IVF_HEADER => "IVF-HDR",
        crate::targets::IVF_FRAME => "IVF",
        crate::targets::H264_NALU => "AVC",
        crate::targets::H264_SPS => "SPS",
        crate::targets::H264_PPS => "PPS",
        crate::targets::H264_AVCC_CONFIG => "avcC",
        crate::targets::HEVC_NALU => "HEVC",
        crate::targets::HEVC_HVCC_CONFIG => "hvcC",
        crate::targets::AV1_CONFIG => "av1C",
        crate::targets::AV1_OBU => "OBU",
        crate::targets::AV1_SEQUENCE_HEADER => "AV1-SEQ",
        crate::targets::VP8_FRAME => "VP8",
        crate::targets::VP9_FRAME_HEADER => "VP9",
        crate::targets::VP9_SUPERFRAME_INDEX => "VP9 index",
        crate::targets::AAC_AUDIO_SPECIFIC_CONFIG => "ASC",
        crate::targets::AAC_ADTS_FRAME => "ADTS",
        crate::targets::OPUS_HEAD => "OpusHead",
        crate::targets::OPUS_SPECIFIC_BOX => "dOps",
        crate::targets::VP_CODEC_CONFIG => "vpcC",
        crate::targets::OPUS_PACKET => "Opus",
        crate::targets::RTP_PACKET | crate::targets::RTP_H264_PACKET => "RTP",
        crate::targets::RTCP_COMPOUND => "RTCP",
        crate::targets::STUN_MESSAGE => "STUN",
        crate::targets::TURN_CHANNEL_DATA => "TURN",
        crate::targets::RTSP_REQUEST | crate::targets::RTSP_RESPONSE => "RTSP",
        crate::targets::RTSP_INTERLEAVED => "RTSP-$",
        crate::targets::SDP_SESSION => "SDP",
        crate::targets::ISOBMFF_BOX => "BMFF",
        crate::targets::MP4_SAMPLE => "Sample",
        crate::targets::HLS_PLAYLIST => "HLS",
        crate::targets::DASH_MPD => "DASH",
        targets::HTTP_REQUEST
        | targets::HTTP_RESPONSE
        | targets::HTTP_CHUNK
        | targets::HTTP_BODY => "HTTP",
        InspectTarget::RawBytes => "RAW",
        _ => "FIELD",
    };
    SyntaxProfile {
        scope,
        role,
        watches,
        payload,
        embeds_units,
        badge,
        paired_units: target == crate::targets::ANNEX_B,
        packet_envelope: matches!(
            target,
            crate::targets::FLV_TAG | crate::targets::ISOBMFF_BOX
        ),
        codec_roots: &[
            "sample_data",
            "avcc_nalu_stream",
            "hvcc_nalu_stream",
            "avc_decoder_configuration_record",
            "hevc_decoder_configuration_record",
            "audio_specific_config",
            "aac_audio_specific_config",
            "av1_codec_configuration_record",
            "av1_obu",
            "obu",
            "av1_obu_stream",
            "nalu",
            "nal_unit",
            "opus_packet",
            "opus_head",
            "opus_specific_box",
            "vpcc_record",
            "vpcc_full_box",
            "vp9_superframe",
            "vp9_uncompressed_header",
            "vp9_frame",
            "vp8_frame",
            "aac_raw_data_block",
            "avc_nalu",
            "hevc_nalu",
        ],
    }
}

pub fn unit(kind: SubUnitKind) -> UnitProfile {
    let (badge, role) = match kind {
        crate::units::FLV_HEADER => ("HDR", UnitRole::Configuration),
        crate::units::FLV_TAG => ("FLV", UnitRole::Packet),
        SubUnitKind::Tagged {
            schema: crate::units::H264_NALU,
            ..
        } => ("AVC", UnitRole::Nal),
        SubUnitKind::Tagged {
            schema: crate::units::HEVC_NALU,
            ..
        } => ("HEVC", UnitRole::Nal),
        SubUnitKind::Tagged {
            schema: crate::units::AV1_OBU,
            ..
        } => ("AV1", UnitRole::Obu),
        crate::units::AV1_SEQUENCE_HEADER => ("SEQ", UnitRole::Configuration),
        crate::units::VP8_FRAME => ("VP8", UnitRole::Video),
        crate::units::VP9_FRAME => ("VP9", UnitRole::Video),
        crate::units::VP9_SUPERFRAME_INDEX => ("VP9 index", UnitRole::Metadata),
        crate::units::AAC_ADTS_FRAME => ("ADTS", UnitRole::Audio),
        crate::units::OPUS_HEAD => ("OpusHead", UnitRole::Configuration),
        crate::units::OPUS_SPECIFIC_BOX => ("dOps", UnitRole::Configuration),
        crate::units::VP_CODEC_CONFIG => ("vpcC", UnitRole::Configuration),
        crate::units::OPUS_PACKET => ("Opus", UnitRole::Audio),
        crate::units::AVC_DECODER_CONFIG => ("avcC", UnitRole::Configuration),
        crate::units::HEVC_DECODER_CONFIG => ("hvcC", UnitRole::Configuration),
        crate::units::AV1_DECODER_CONFIG => ("av1C", UnitRole::Configuration),
        crate::units::AUDIO_SPECIFIC_CONFIG => ("ASC", UnitRole::Configuration),
        SubUnitKind::Packet {
            schema: crate::units::RTP_PACKET,
            ..
        } => ("RTP", UnitRole::Packet),
        crate::units::RTCP_COMPOUND => ("RTCP", UnitRole::Control),
        crate::units::STUN_MESSAGE => ("STUN", UnitRole::Configuration),
        crate::units::TURN_CHANNEL_DATA => ("TURN", UnitRole::Configuration),
        crate::units::RTSP_MESSAGE => ("RTSP", UnitRole::Packet),
        crate::units::SDP_SESSION => ("SDP", UnitRole::Packet),
        SubUnitKind::RawPayload => ("RAW", UnitRole::Data),
        _ => return UnitProfile::default(),
    };
    UnitProfile { badge, role }
}

/// HTTP owns its part grammar. The host only projects retained wire bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpPartKind {
    Request,
    Response,
    Chunk,
    Body,
}

impl HttpPartKind {
    pub const fn wire(self) -> &'static crate::WirePart {
        use crate::{WireDirection, WireLayout, WirePart};
        match self {
            Self::Request => &WirePart {
                protocol: "HTTP",
                label: "Request",
                target: targets::HTTP_REQUEST,
                direction: WireDirection::Tx,
                layout: WireLayout::Text,
            },
            Self::Response => &WirePart {
                protocol: "HTTP",
                label: "Response",
                target: targets::HTTP_RESPONSE,
                direction: WireDirection::Rx,
                layout: WireLayout::Text,
            },
            Self::Chunk => &WirePart {
                protocol: "HTTP",
                label: "Chunk",
                target: targets::HTTP_CHUNK,
                direction: WireDirection::Rx,
                layout: WireLayout::Framed {
                    header_suffix: "\r\n",
                },
            },
            Self::Body => &WirePart {
                protocol: "HTTP",
                label: "Body",
                target: targets::HTTP_BODY,
                direction: WireDirection::Rx,
                layout: WireLayout::Payload,
            },
        }
    }
    pub fn from_target(target: InspectTarget) -> Option<Self> {
        match target {
            targets::HTTP_REQUEST => Some(Self::Request),
            targets::HTTP_RESPONSE => Some(Self::Response),
            targets::HTTP_CHUNK => Some(Self::Chunk),
            targets::HTTP_BODY => Some(Self::Body),
            _ => None,
        }
    }
}
