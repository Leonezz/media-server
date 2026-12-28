//! Built-in reader descriptions. These values also travel with the live
//! media session, including when no preview backend was installed.
use analyzer_core::{
    Clocks, ConfigurationUpdate, FormatProfile, InputFormat, RecordBoundary, RecordLayout,
    RecordSyntax,
};
use flv_formats::tag::{FLVTag, flv_tag_header::FLVTagHeader};

pub const FLV: InputFormat = InputFormat::new(
    "Flv",
    &FormatProfile {
        layout: RecordLayout::Tags,
        record_syntax: Some(&RecordSyntax {
            target: crate::targets::FLV_TAG,
            header: Some(FLVTag::F.tag_header),
            body_length: Some(FLVTagHeader::F.data_size),
            decode_clock: &[
                FLVTagHeader::F.timestamp_low24,
                FLVTagHeader::F.timestamp_extended,
            ],
        }),
        boundary: RecordBoundary::AccessUnit,
        extension: Some("flv"),
        container_fields: &["tag_type"],
        decode_fields: &[
            "timestamp_low24",
            "timestamp_extended",
            "effective_timestamp_ms",
        ],
        presentation_fields: &["composition_time", "timestamp_low24"],
        ..FormatProfile::new("FLV", "FLV")
    },
);
pub const MP4: InputFormat = InputFormat::new(
    "Mp4",
    &FormatProfile {
        layout: RecordLayout::Samples,
        extension: Some("mp4"),
        decode_fields: &["decode_time_ns", "source_dts"],
        presentation_fields: &["presentation_time_ns", "composition_offset"],
        ..FormatProfile::new("MP4 / fMP4", "MP4 / fMP4")
    },
);
pub const MPEG_TS: InputFormat = InputFormat::new(
    "MpegTs",
    &FormatProfile {
        boundary: RecordBoundary::Fragment,
        extension: Some("ts"),
        decode_fields: &["dts", "pcr"],
        presentation_fields: &["pts"],
        ..FormatProfile::new("MPEG-TS", "MPEG-TS")
    },
);
pub const AVC_ANNEX_B: InputFormat = InputFormat::new(
    "AnnexBH264",
    &FormatProfile {
        layout: RecordLayout::StartCodes,
        extension: Some("h264"),
        ..FormatProfile::new("H.264 Annex-B", "H264")
    },
);
pub const HEVC_ANNEX_B: InputFormat = InputFormat::new(
    "AnnexBHevc",
    &FormatProfile {
        layout: RecordLayout::StartCodes,
        extension: Some("h265"),
        ..FormatProfile::new("HEVC Annex-B", "HEVC")
    },
);
pub const VVC_ANNEX_B: InputFormat = InputFormat::new(
    "AnnexBVvc",
    &FormatProfile {
        layout: RecordLayout::StartCodes,
        boundary: RecordBoundary::Unit,
        clocks: Clocks::None,
        extension: Some("vvc"),
        ..FormatProfile::new("VVC Annex-B", "VVC")
    },
);
pub const AV1_OBU: InputFormat = InputFormat::new(
    "Av1Obu",
    &FormatProfile {
        layout: RecordLayout::Elementary,
        extension: Some("obu"),
        clocks: Clocks::None,
        ..FormatProfile::new("AV1 OBU", "AV1")
    },
);
pub const AV2_OBU: InputFormat = InputFormat::new(
    "Av2Obu",
    &FormatProfile {
        layout: RecordLayout::Elementary,
        boundary: RecordBoundary::Unit,
        extension: Some("av2"),
        clocks: Clocks::None,
        ..FormatProfile::new("AV2 OBU", "AV2")
    },
);
pub const OGG: InputFormat = InputFormat::new(
    "Ogg",
    &FormatProfile {
        layout: RecordLayout::Frames,
        boundary: RecordBoundary::Fragment,
        extension: Some("ogg"),
        clocks: Clocks::Presentation,
        container_fields: &["serial_number", "sequence_number", "checksum_valid"],
        presentation_fields: &["granule_position"],
        ..FormatProfile::new("Ogg", "Ogg")
    },
);
pub const MATROSKA: InputFormat = InputFormat::new(
    "Matroska",
    &FormatProfile {
        layout: RecordLayout::Frames,
        boundary: RecordBoundary::AccessUnit,
        extension: Some("mkv"),
        clocks: Clocks::Presentation,
        container_fields: &["track_number", "track_type", "codec_id"],
        presentation_fields: &["timestamp"],
        ..FormatProfile::new("Matroska / WebM", "MKV")
    },
);
pub const IVF: InputFormat = InputFormat::new(
    "Ivf",
    &FormatProfile {
        layout: RecordLayout::Frames,
        boundary: RecordBoundary::AccessUnit,
        extension: Some("ivf"),
        clocks: Clocks::Presentation,
        container_fields: &["frame_size"],
        presentation_fields: &["timestamp"],
        ..FormatProfile::new("IVF", "IVF")
    },
);
pub const ADTS: InputFormat = InputFormat::new(
    "AacAdts",
    &FormatProfile {
        layout: RecordLayout::Elementary,
        extension: Some("aac"),
        ..FormatProfile::new("AAC ADTS", "ADTS")
    },
);
pub const MP3: InputFormat = InputFormat::new(
    "MpegLayer3",
    &FormatProfile {
        layout: RecordLayout::Elementary,
        extension: Some("mp3"),
        clocks: Clocks::Presentation,
        ..FormatProfile::new("MPEG Audio Layer III", "MP3")
    },
);
pub const AC3: InputFormat = InputFormat::new(
    "Ac3",
    &FormatProfile {
        layout: RecordLayout::Elementary,
        extension: Some("ac3"),
        clocks: Clocks::Presentation,
        ..FormatProfile::new("AC-3", "AC-3")
    },
);
pub const EAC3: InputFormat = InputFormat::new(
    "Eac3",
    &FormatProfile {
        layout: RecordLayout::Elementary,
        extension: Some("eac3"),
        clocks: Clocks::Presentation,
        ..FormatProfile::new("Enhanced AC-3", "E-AC-3")
    },
);
pub const PCAP: InputFormat = InputFormat::new(
    "Pcap",
    &FormatProfile {
        boundary: RecordBoundary::Fragment,
        ..FormatProfile::new("PCAP", "PCAP")
    },
);
pub const PCAP_NG: InputFormat = InputFormat::new(
    "PcapNg",
    &FormatProfile {
        boundary: RecordBoundary::Fragment,
        ..FormatProfile::new("PCAPNG", "PCAPNG")
    },
);
pub const RTSP: InputFormat = InputFormat::new(
    "Rtsp",
    &FormatProfile {
        boundary: RecordBoundary::AccessUnit,
        configuration_update: ConfigurationUpdate::Merge,
        ..FormatProfile::new("RTSP", "RTSP")
    },
);
pub const SDP: InputFormat = InputFormat::new("Sdp", &FormatProfile::new("SDP", "SDP"));
pub const WEBVTT: InputFormat = InputFormat::new(
    "WebVtt",
    &FormatProfile {
        layout: RecordLayout::Frames,
        boundary: RecordBoundary::AccessUnit,
        extension: Some("vtt"),
        clocks: Clocks::Presentation,
        ..FormatProfile::new("WebVTT", "VTT")
    },
);
pub const MPEG_PS: InputFormat = InputFormat::new(
    "MpegPs",
    &FormatProfile {
        layout: RecordLayout::StartCodes,
        boundary: RecordBoundary::AccessUnit,
        extension: Some("ps"),
        ..FormatProfile::new("MPEG-2 PS", "MPEG-PS")
    },
);
pub const SIP: InputFormat = InputFormat::new(
    "Sip",
    &FormatProfile {
        boundary: RecordBoundary::AccessUnit,
        ..FormatProfile::new("SIP", "SIP")
    },
);
pub const GB28181_SDP: InputFormat = InputFormat::new(
    "Gb28181Sdp",
    &FormatProfile::new("GB/T 28181 SDP", "GB-SDP"),
);
pub const MANSCDP_XML: InputFormat =
    InputFormat::new("ManscdpXml", &FormatProfile::new("MANSCDP+XML", "MANSCDP"));
pub const RTP_TELEPHONE_EVENT: InputFormat = InputFormat::new(
    "RtpTelephoneEvent",
    &FormatProfile::new("RFC 4733 telephone-event", "DTMF"),
);
pub const ONVIF_SOAP: InputFormat =
    InputFormat::new("OnvifSoap", &FormatProfile::new("ONVIF SOAP 1.2", "ONVIF"));
