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
    pub const HTTP_CHUNK_SIZE: InspectTarget = InspectTarget::named("HttpChunkSize");
    pub const HTTP_CHUNK_DATA: InspectTarget = InspectTarget::named("HttpChunkData");
    pub const HTTP_CHUNK_DELIMITER: InspectTarget = InspectTarget::named("HttpChunkDelimiter");
    pub const HTTP_TRAILERS: InspectTarget = InspectTarget::named("HttpTrailers");
    pub const HTTP_BODY: InspectTarget = InspectTarget::named("HttpBody");
    pub const ID3V2: InspectTarget = InspectTarget::named("Id3v2");
    pub const ID3V1: InspectTarget = InspectTarget::named("Id3v1");
    pub const FLV_HEADER: InspectTarget = InspectTarget::named("FlvHeader");
    pub const FLV_PREVIOUS_TAG_SIZE: InspectTarget = InspectTarget::named("FlvPreviousTagSize");
    pub const FLV_TAG: InspectTarget = InspectTarget::named("FlvTag");
    pub const ANNEX_B: InspectTarget = InspectTarget::named("AnnexB");
    pub const OGG_PAGE: InspectTarget = InspectTarget::named("OggPage");
    pub const MATROSKA_RECORD: InspectTarget = InspectTarget::named("MatroskaRecord");
    pub const MATROSKA_SAMPLE: InspectTarget = InspectTarget::named("MatroskaSample");
    pub const IVF_HEADER: InspectTarget = InspectTarget::named("IvfHeader");
    pub const IVF_FRAME: InspectTarget = InspectTarget::named("IvfFrame");
    pub const H264_NALU: InspectTarget = InspectTarget::named("H264Nalu");
    pub const H264_SPS: InspectTarget = InspectTarget::named("H264Sps");
    pub const H264_PPS: InspectTarget = InspectTarget::named("H264Pps");
    pub const H264_AVCC_CONFIG: InspectTarget = InspectTarget::named("H264AvccConfig");
    pub const HEVC_NALU: InspectTarget = InspectTarget::named("HevcNalu");
    pub const VVC_NALU: InspectTarget = InspectTarget::named("VvcNalu");
    pub const HEVC_HVCC_CONFIG: InspectTarget = InspectTarget::named("HevcHvccConfig");
    pub const AV1_CONFIG: InspectTarget = InspectTarget::named("Av1Config");
    pub const AV1_OBU: InspectTarget = InspectTarget::named("Av1Obu");
    pub const AV2_OBU: InspectTarget = InspectTarget::named("Av2Obu");
    pub const AV1_SEQUENCE_HEADER: InspectTarget = InspectTarget::named("Av1SequenceHeader");
    pub const PRORES_FRAME: InspectTarget = InspectTarget::named("ProResFrame");
    pub const PRORES_BODY: InspectTarget = InspectTarget::named("ProResBody");
    pub const VP8_FRAME: InspectTarget = InspectTarget::named("Vp8Frame");
    pub const VP9_FRAME_HEADER: InspectTarget = InspectTarget::named("Vp9FrameHeader");
    pub const VP9_SUPERFRAME_INDEX: InspectTarget = InspectTarget::named("Vp9SuperframeIndex");
    pub const AAC_AUDIO_SPECIFIC_CONFIG: InspectTarget =
        InspectTarget::named("AacAudioSpecificConfig");
    pub const AAC_RAW_DATA_BLOCK: InspectTarget = InspectTarget::named("AacRawDataBlock");
    pub const MP3_FRAME: InspectTarget = InspectTarget::named("Mp3Frame");
    pub const EAC3_PACKET: InspectTarget = InspectTarget::named("Eac3Packet");
    pub const EC3_SPECIFIC_BOX: InspectTarget = InspectTarget::named("Ec3SpecificBox");
    pub const AC3_FRAME: InspectTarget = InspectTarget::named("Ac3Syncframe");
    pub const AC3_SPECIFIC_BOX: InspectTarget = InspectTarget::named("Ac3SpecificBox");
    pub const AAC_ADTS_FRAME: InspectTarget = InspectTarget::named("AacAdtsFrame");
    pub const OPUS_TAGS: InspectTarget = InspectTarget::named("OpusTags");
    pub const OPUS_HEAD: InspectTarget = InspectTarget::named("OpusHead");
    pub const OPUS_SPECIFIC_BOX: InspectTarget = InspectTarget::named("OpusSpecificBox");
    pub const VP_CODEC_CONFIG: InspectTarget = InspectTarget::named("VpCodecConfig");
    pub const OPUS_PACKET: InspectTarget = InspectTarget::named("OpusPacket");
    pub const RTP_PACKET: InspectTarget = InspectTarget::named("RtpPacket");
    pub const RTP_H264_PACKET: InspectTarget = InspectTarget::named("RtpH264Packet");
    pub const RTP_RED_PACKET: InspectTarget = InspectTarget::named("RtpRedPacket");
    pub const RTP_ULPFEC_PACKET: InspectTarget = InspectTarget::named("RtpUlpFecPacket");
    pub const RTP_FLEXFEC_PACKET: InspectTarget = InspectTarget::named("RtpFlexFecPacket");
    pub const RTCP_COMPOUND: InspectTarget = InspectTarget::named("RtcpCompound");
    pub const MOQT_CONTROL: InspectTarget = InspectTarget::named("MoqtControl");
    pub const MOQT_REQUEST: InspectTarget = InspectTarget::named("MoqtRequest");
    pub const MSF_CATALOG: InspectTarget = InspectTarget::named("MsfCatalog");
    pub const LOC_PROPERTIES: InspectTarget = InspectTarget::named("LocObjectProperties");
    pub const SCTP_PACKET: InspectTarget = InspectTarget::named("SctpPacket");
    pub const SFRAME_PACKET: InspectTarget = InspectTarget::named("SFramePacket");
    pub const WS_FRAME: InspectTarget = InspectTarget::named("WsFrame");
    pub const STUN_MESSAGE: InspectTarget = InspectTarget::named("StunMessage");
    pub const TURN_CHANNEL_DATA: InspectTarget = InspectTarget::named("TurnChannelData");
    pub const RTSP_REQUEST: InspectTarget = InspectTarget::named("RtspRequest");
    pub const RTSP_RESPONSE: InspectTarget = InspectTarget::named("RtspResponse");
    pub const RTSP_INTERLEAVED: InspectTarget = InspectTarget::named("RtspInterleaved");
    pub const SDP_SESSION: InspectTarget = InspectTarget::named("SdpSession");
    pub const TRICKLE_ICE_SDPFRAG: InspectTarget = InspectTarget::named("TrickleIceSdpFrag");
    pub const ISOBMFF_BOX: InspectTarget = InspectTarget::named("IsobmffBox");
    pub const MP4_SAMPLE: InspectTarget = InspectTarget::named("Mp4Sample");
    pub const MP4_AV2_CONFIG: InspectTarget = InspectTarget::named("Mp4Av2Config");
    pub const MPEGTS_PACKET: InspectTarget = InspectTarget::named("MpegTsPacket");
    pub const M2TS_PACKET: InspectTarget = InspectTarget::named("M2tsPacket");
    pub const TS204_PACKET: InspectTarget = InspectTarget::named("Ts204Packet");
    pub const MPEGTS_PAT: InspectTarget = InspectTarget::named("MpegTsPat");
    pub const MPEGTS_PMT: InspectTarget = InspectTarget::named("MpegTsPmt");
    pub const MPEGTS_PES_HEADER: InspectTarget = InspectTarget::named("MpegTsPesHeader");
    pub const MPEGTS_OPUS_HEADER: InspectTarget = InspectTarget::named("MpegTsOpusHeader");
    pub const RTP_MP2T: InspectTarget = InspectTarget::named("RtpMp2t");
    pub const SRT_PACKET: InspectTarget = InspectTarget::named("SrtPacket");
    pub const RIST_GRE: InspectTarget = InspectTarget::named("RistGre");
    pub const HLS_PLAYLIST: InspectTarget = InspectTarget::named("HlsPlaylist");
    pub const DASH_MPD: InspectTarget = InspectTarget::named("DashMpd");
    pub const SCTE35_SPLICE_INFO: InspectTarget = InspectTarget::named("Scte35SpliceInfo");
    pub const WEBVTT_DOCUMENT: InspectTarget = InspectTarget::named("WebVttDocument");
    pub const MP4_WEBVTT_SAMPLE: InspectTarget = InspectTarget::named("Mp4WebVttSample");
    pub const MPEG_PS_RECORD: InspectTarget = InspectTarget::named("MpegPsRecord");
    pub const SIP_MESSAGE: InspectTarget = InspectTarget::named("SipMessage");
    pub const GB28181_SDP: InspectTarget = InspectTarget::named("Gb28181Sdp");
    pub const MANSCDP_XML: InspectTarget = InspectTarget::named("ManscdpXml");
    pub const RTP_TELEPHONE_EVENT: InspectTarget = InspectTarget::named("RtpTelephoneEvent");
    pub const ONVIF_SOAP: InspectTarget = InspectTarget::named("OnvifSoap");
    pub const G711_FRAME: InspectTarget = InspectTarget::named("G711Frame");
    pub const G722_FRAME: InspectTarget = InspectTarget::named("G722Frame");
}
pub mod units {
    use analyzer_core::{Key, SubUnitKind};
    pub const FLV_HEADER: SubUnitKind = SubUnitKind::named("FlvHeader");
    pub const FLV_TAG: SubUnitKind = SubUnitKind::named("FlvTag");
    pub const H264_NALU: Key = Key::literal("H264Nalu");
    pub const HEVC_NALU: Key = Key::literal("HevcNalu");
    pub const VVC_NALU: Key = Key::literal("VvcNalu");
    pub const AV1_OBU: Key = Key::literal("Av1Obu");
    pub const AV2_OBU: Key = Key::literal("Av2Obu");
    /// Bytes retained after reaching the per-record unit inspection limit.
    pub const UNINSPECTED_TAIL: SubUnitKind = SubUnitKind::named("UninspectedTail");
    pub const AV1_SEQUENCE_HEADER: SubUnitKind = SubUnitKind::named("Av1SequenceHeader");
    pub const PRORES_FRAME: SubUnitKind = SubUnitKind::named("ProResFrame");
    pub const VP8_FRAME: SubUnitKind = SubUnitKind::named("Vp8Frame");
    pub const VP9_FRAME: SubUnitKind = SubUnitKind::named("Vp9Frame");
    pub const VP9_SUPERFRAME_INDEX: SubUnitKind = SubUnitKind::named("Vp9SuperframeIndex");
    pub const AAC_RAW_DATA_BLOCK: SubUnitKind = SubUnitKind::named("AacRawDataBlock");
    pub const MP3_FRAME: SubUnitKind = SubUnitKind::named("Mp3Frame");
    pub const EAC3_PACKET: SubUnitKind = SubUnitKind::named("Eac3Packet");
    pub const EC3_SPECIFIC_BOX: SubUnitKind = SubUnitKind::named("Ec3SpecificBox");
    pub const AC3_FRAME: SubUnitKind = SubUnitKind::named("Ac3Syncframe");
    pub const AC3_SPECIFIC_BOX: SubUnitKind = SubUnitKind::named("Ac3SpecificBox");
    pub const AAC_ADTS_FRAME: SubUnitKind = SubUnitKind::named("AacAdtsFrame");
    pub const OPUS_TAGS: SubUnitKind = SubUnitKind::named("OpusTags");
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
    pub const MPEGTS_PES_HEADER: SubUnitKind = SubUnitKind::named("MpegTsPesHeader");
    pub const MPEGTS_OPUS_HEADER: SubUnitKind = SubUnitKind::named("MpegTsOpusHeader");
    pub const SCTE35_SPLICE_INFO: SubUnitKind = SubUnitKind::named("Scte35SpliceInfo");
    pub const WEBVTT_DOCUMENT: SubUnitKind = SubUnitKind::named("WebVttDocument");
    pub const MPEG_PS_RECORD: SubUnitKind = SubUnitKind::named("MpegPsRecord");
    pub const SIP_MESSAGE: SubUnitKind = SubUnitKind::named("SipMessage");
    pub const G711_FRAME: SubUnitKind = SubUnitKind::named("G711Frame");
    pub const G722_FRAME: SubUnitKind = SubUnitKind::named("G722Frame");
}

pub(crate) fn profile(video: crate::video::Bindings, target: InspectTarget) -> SyntaxProfile {
    if let Some(syntax) = video.inspector(None, target) {
        return syntax.profile();
    }
    if let Some(syntax) = crate::audio::by_target(target) {
        return syntax.profile();
    }
    let scope = match target {
        targets::HTTP_REQUEST
        | targets::HTTP_RESPONSE
        | targets::HTTP_CHUNK
        | targets::HTTP_CHUNK_SIZE
        | targets::HTTP_CHUNK_DATA
        | targets::HTTP_CHUNK_DELIMITER
        | targets::HTTP_TRAILERS
        | targets::HTTP_BODY
        | crate::targets::RTP_PACKET
        | crate::targets::RTP_H264_PACKET
        | crate::targets::RTP_MP2T
        | crate::targets::RTP_RED_PACKET
        | crate::targets::RTP_ULPFEC_PACKET
        | crate::targets::RTP_FLEXFEC_PACKET
        | crate::targets::RTCP_COMPOUND
        | crate::targets::MOQT_CONTROL
        | crate::targets::MOQT_REQUEST
        | crate::targets::LOC_PROPERTIES
        | crate::targets::SCTP_PACKET
        | crate::targets::SFRAME_PACKET
        | crate::targets::WS_FRAME
        | crate::targets::RTSP_INTERLEAVED
        | crate::targets::TURN_CHANNEL_DATA
        | crate::targets::STUN_MESSAGE
        | crate::targets::SRT_PACKET
        | crate::targets::RIST_GRE => SyntaxScope::Transport,
        crate::targets::ID3V2
        | crate::targets::ID3V1
        | crate::targets::ISOBMFF_BOX
        | crate::targets::OGG_PAGE
        | crate::targets::MATROSKA_RECORD
        | crate::targets::MSF_CATALOG
        | crate::targets::MATROSKA_SAMPLE
        | crate::targets::MP4_AV2_CONFIG
        | crate::targets::MP4_SAMPLE
        | crate::targets::MPEGTS_PACKET
        | crate::targets::M2TS_PACKET
        | crate::targets::TS204_PACKET
        | crate::targets::MPEGTS_PAT
        | crate::targets::MPEGTS_PMT
        | crate::targets::MPEGTS_PES_HEADER
        | crate::targets::MPEGTS_OPUS_HEADER
        | crate::targets::FLV_HEADER
        | crate::targets::FLV_PREVIOUS_TAG_SIZE
        | crate::targets::FLV_TAG
        | crate::targets::IVF_HEADER
        | crate::targets::IVF_FRAME
        | crate::targets::ANNEX_B
        | crate::targets::RTSP_REQUEST
        | crate::targets::RTSP_RESPONSE
        | crate::targets::SDP_SESSION
        | crate::targets::TRICKLE_ICE_SDPFRAG
        | crate::targets::SCTE35_SPLICE_INFO
        | crate::targets::WEBVTT_DOCUMENT
        | crate::targets::MP4_WEBVTT_SAMPLE
        | crate::targets::MPEG_PS_RECORD
        | crate::targets::SIP_MESSAGE
        | crate::targets::GB28181_SDP
        | crate::targets::MANSCDP_XML
        | crate::targets::ONVIF_SOAP
        | InspectTarget::RawBytes => SyntaxScope::Container,
        _ => SyntaxScope::Codec,
    };
    let role = match target {
        crate::targets::FLV_HEADER
        | crate::targets::FLV_PREVIOUS_TAG_SIZE
        | crate::targets::MP4_AV2_CONFIG
        | crate::targets::IVF_HEADER => RecordRole::Configuration,
        crate::targets::RTSP_REQUEST
        | crate::targets::RTSP_RESPONSE
        | crate::targets::SDP_SESSION
        | crate::targets::TRICKLE_ICE_SDPFRAG
        | crate::targets::SIP_MESSAGE
        | crate::targets::GB28181_SDP
        | crate::targets::MANSCDP_XML
        | crate::targets::ONVIF_SOAP
        | crate::targets::HLS_PLAYLIST
        | crate::targets::DASH_MPD
        | crate::targets::MOQT_CONTROL
        | crate::targets::MOQT_REQUEST
        | crate::targets::MSF_CATALOG
        | crate::targets::STUN_MESSAGE
        | crate::targets::TURN_CHANNEL_DATA
        | crate::targets::RTCP_COMPOUND
        | crate::targets::MPEGTS_PAT
        | crate::targets::MPEGTS_PMT
        | crate::targets::SCTE35_SPLICE_INFO => RecordRole::Signaling,
        crate::targets::ANNEX_B
        | crate::targets::IVF_FRAME
        | crate::targets::MP4_SAMPLE
        | crate::targets::MATROSKA_SAMPLE => RecordRole::Video,
        _ => RecordRole::Data,
    };
    let watches: &'static [&'static str] = match target {
        crate::targets::FLV_TAG => &[
            "tag_type",
            "effective_timestamp_ms",
            "slice_type",
            "slice_qp_y",
        ],
        crate::targets::ANNEX_B => crate::video::NAL_WATCHES,
        crate::targets::RTP_PACKET | crate::targets::RTP_H264_PACKET => {
            &["sequence_number", "payload_type"]
        }
        crate::targets::MPEGTS_PACKET
        | crate::targets::M2TS_PACKET
        | crate::targets::TS204_PACKET => {
            &["pid", "continuity_counter", "payload_unit_start_indicator"]
        }
        crate::targets::SRT_PACKET => &["seq_number", "control_type"],
        crate::targets::RIST_GRE => &["protocol_type"],
        crate::targets::MOQT_CONTROL | crate::targets::MOQT_REQUEST => {
            &["message_type", "message_length"]
        }
        _ => &[],
    };
    let payload = match target {
        crate::targets::RTSP_REQUEST
        | crate::targets::RTSP_RESPONSE
        | crate::targets::SDP_SESSION
        | crate::targets::TRICKLE_ICE_SDPFRAG
        | crate::targets::SIP_MESSAGE
        | crate::targets::GB28181_SDP
        | crate::targets::MANSCDP_XML
        | crate::targets::ONVIF_SOAP
        | crate::targets::HLS_PLAYLIST
        | crate::targets::DASH_MPD
        | crate::targets::MSF_CATALOG
        | crate::targets::WEBVTT_DOCUMENT => PayloadKind::TextUtf8,
        targets::HTTP_REQUEST
        | targets::HTTP_RESPONSE
        | targets::HTTP_CHUNK_SIZE
        | targets::HTTP_TRAILERS => PayloadKind::TextUtf8,
        _ => PayloadKind::Binary,
    };
    let embeds_units = matches!(
        target,
        crate::targets::FLV_TAG
            | crate::targets::MP4_AV2_CONFIG
            | crate::targets::MP4_SAMPLE
            | crate::targets::MATROSKA_SAMPLE
            | crate::targets::ANNEX_B
            | crate::targets::IVF_FRAME
    );
    let badge = match target {
        crate::targets::FLV_HEADER => "FLV-HDR",
        crate::targets::FLV_PREVIOUS_TAG_SIZE => "FLV-SIZE",
        crate::targets::FLV_TAG => "FLV",
        crate::targets::ANNEX_B => "Annex B",
        crate::targets::IVF_HEADER => "IVF-HDR",
        crate::targets::IVF_FRAME => "IVF",
        crate::targets::OGG_PAGE => "Ogg",
        crate::targets::RTP_PACKET | crate::targets::RTP_H264_PACKET => "RTP",
        crate::targets::RTP_RED_PACKET => "RED",
        crate::targets::RTP_ULPFEC_PACKET => "ULPFEC",
        crate::targets::RTP_FLEXFEC_PACKET => "FLEXFEC",
        crate::targets::RTCP_COMPOUND => "RTCP",
        crate::targets::MOQT_CONTROL | crate::targets::MOQT_REQUEST => "MOQT",
        crate::targets::MSF_CATALOG => "MSF",
        crate::targets::LOC_PROPERTIES => "LOC",
        crate::targets::SCTP_PACKET => "SCTP",
        crate::targets::SFRAME_PACKET => "SFrame",
        crate::targets::WS_FRAME => "WS",
        crate::targets::STUN_MESSAGE => "STUN",
        crate::targets::TURN_CHANNEL_DATA => "TURN",
        crate::targets::RTSP_REQUEST | crate::targets::RTSP_RESPONSE => "RTSP",
        crate::targets::RTSP_INTERLEAVED => "RTSP-$",
        crate::targets::SDP_SESSION => "SDP",
        crate::targets::TRICKLE_ICE_SDPFRAG => "ICE-frag",
        crate::targets::MPEG_PS_RECORD => "MPEG-PS",
        crate::targets::SIP_MESSAGE => "SIP",
        crate::targets::GB28181_SDP => "GB-SDP",
        crate::targets::MANSCDP_XML => "MANSCDP",
        crate::targets::RTP_TELEPHONE_EVENT => "DTMF",
        crate::targets::ONVIF_SOAP => "ONVIF",
        crate::targets::G711_FRAME => "G.711",
        crate::targets::G722_FRAME => "G.722",
        crate::targets::ISOBMFF_BOX => "BMFF",
        crate::targets::MATROSKA_RECORD => "EBML",
        crate::targets::MATROSKA_SAMPLE | crate::targets::MP4_SAMPLE => "Sample",
        crate::targets::MP4_AV2_CONFIG => "AV2 config",
        crate::targets::MPEGTS_PACKET => "TS",
        crate::targets::M2TS_PACKET => "M2TS",
        crate::targets::TS204_PACKET => "TS204",
        crate::targets::MPEGTS_PAT => "PAT",
        crate::targets::MPEGTS_PMT => "PMT",
        crate::targets::MPEGTS_PES_HEADER => "PES",
        crate::targets::MPEGTS_OPUS_HEADER => "OpusTS",
        crate::targets::RTP_MP2T => "MP2T",
        crate::targets::SRT_PACKET => "SRT",
        crate::targets::RIST_GRE => "RIST",
        crate::targets::HLS_PLAYLIST => "HLS",
        crate::targets::DASH_MPD => "DASH",
        crate::targets::SCTE35_SPLICE_INFO => "SCTE35",
        crate::targets::WEBVTT_DOCUMENT | crate::targets::MP4_WEBVTT_SAMPLE => "VTT",
        targets::HTTP_REQUEST
        | targets::HTTP_RESPONSE
        | targets::HTTP_CHUNK
        | targets::HTTP_CHUNK_SIZE
        | targets::HTTP_CHUNK_DATA
        | targets::HTTP_CHUNK_DELIMITER
        | targets::HTTP_TRAILERS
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
            "audio_specific_config",
            "aac_audio_specific_config",
            "opus_packet",
            "opus_head",
            "opus_specific_box",
            "aac_raw_data_block",
            "mp3_frame",
            "ac3_syncframe",
            "ac3_specific_box",
            "ec3_specific_box",
            "eac3_packet",
        ],
    }
}

pub(crate) fn unit(video: crate::video::Bindings, kind: SubUnitKind) -> UnitProfile {
    if let Some(profile) = video.unit(kind) {
        return profile;
    }
    if let Some(syntax) = crate::audio::by_unit(&kind) {
        return syntax.unit_profile();
    }
    let (badge, role) = match kind {
        crate::units::FLV_HEADER => ("HDR", UnitRole::Configuration),
        crate::units::FLV_TAG => ("FLV", UnitRole::Packet),
        SubUnitKind::Packet {
            schema: crate::units::RTP_PACKET,
            ..
        } => ("RTP", UnitRole::Packet),
        crate::units::RTCP_COMPOUND => ("RTCP", UnitRole::Control),
        crate::units::STUN_MESSAGE => ("STUN", UnitRole::Configuration),
        crate::units::TURN_CHANNEL_DATA => ("TURN", UnitRole::Configuration),
        crate::units::RTSP_MESSAGE => ("RTSP", UnitRole::Packet),
        crate::units::SDP_SESSION => ("SDP", UnitRole::Packet),
        crate::units::MPEGTS_PES_HEADER => ("PES", UnitRole::Packet),
        crate::units::MPEGTS_OPUS_HEADER => ("OpusTS", UnitRole::Configuration),
        crate::units::SCTE35_SPLICE_INFO => ("SCTE35", UnitRole::Control),
        crate::units::WEBVTT_DOCUMENT => ("VTT", UnitRole::Packet),
        crate::units::MPEG_PS_RECORD => ("PS", UnitRole::Packet),
        crate::units::SIP_MESSAGE => ("SIP", UnitRole::Packet),
        crate::units::G711_FRAME => ("G711", UnitRole::Audio),
        crate::units::G722_FRAME => ("G722", UnitRole::Audio),
        SubUnitKind::RawPayload | crate::units::UNINSPECTED_TAIL => ("RAW", UnitRole::Data),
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
    ChunkSize,
    ChunkData,
    ChunkDelimiter,
    Trailers,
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
            Self::ChunkSize => &WirePart {
                protocol: "HTTP",
                label: "Chunk size",
                target: targets::HTTP_CHUNK_SIZE,
                direction: WireDirection::Rx,
                layout: WireLayout::Text,
            },
            Self::ChunkData => &WirePart {
                protocol: "HTTP",
                label: "Chunk data",
                target: targets::HTTP_CHUNK_DATA,
                direction: WireDirection::Rx,
                layout: WireLayout::Payload,
            },
            Self::ChunkDelimiter => &WirePart {
                protocol: "HTTP",
                label: "Chunk delimiter",
                target: targets::HTTP_CHUNK_DELIMITER,
                direction: WireDirection::Rx,
                layout: WireLayout::Text,
            },
            Self::Trailers => &WirePart {
                protocol: "HTTP",
                label: "Trailers",
                target: targets::HTTP_TRAILERS,
                direction: WireDirection::Rx,
                layout: WireLayout::Text,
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
            targets::HTTP_CHUNK_SIZE => Some(Self::ChunkSize),
            targets::HTTP_CHUNK_DATA => Some(Self::ChunkData),
            targets::HTTP_CHUNK_DELIMITER => Some(Self::ChunkDelimiter),
            targets::HTTP_TRAILERS => Some(Self::Trailers),
            targets::HTTP_BODY => Some(Self::Body),
            _ => None,
        }
    }
}
