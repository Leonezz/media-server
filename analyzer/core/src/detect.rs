use std::path::Path;

use codec_aac::adts::AdtsHeader;
use codec_av1::obu::{Av1ObuHeader, Av1ObuType};
use codec_h26x::annexb::start_code_len;
use codec_hevc::nalu::HevcNaluType;
use serde::{Deserialize, Serialize};
use wire_codec::{ByteReader, WireDecode};

/// Detected container, elementary-bitstream, capture, or text-signaling input format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InputFormat {
    Flv,
    Mp4,
    AnnexBH264,
    AnnexBHevc,
    Av1Obu,
    Ivf,
    AacAdts,
    Pcap,
    PcapNg,
    Rtsp,
    Sdp,
    Unknown,
}

impl InputFormat {
    pub const fn is_annex_b(self) -> bool {
        matches!(self, Self::AnnexBH264 | Self::AnnexBHevc)
    }

    #[inline]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Flv => "FLV",
            Self::Mp4 => "MP4 / fMP4",
            Self::AnnexBH264 => "H.264 Annex-B",
            Self::AnnexBHevc => "HEVC Annex-B",
            Self::Av1Obu => "AV1 OBU",
            Self::Ivf => "IVF",
            Self::AacAdts => "AAC ADTS",
            Self::Pcap => "PCAP",
            Self::PcapNg => "PCAPNG",
            Self::Rtsp => "RTSP",
            Self::Sdp => "SDP",
            Self::Unknown => "Unknown",
        }
    }
}

/// Supported live-capture transport protocols shared across analyzer crates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LiveProtocol {
    HttpFlv,
    HttpFmp4,
    Hls,
    Dash,
    Rtmp,
    Rtsp,
    Moq,
}

impl LiveProtocol {
    pub const HTTP_PROTOCOLS: &'static [Self] =
        &[Self::HttpFlv, Self::HttpFmp4, Self::Hls, Self::Dash];
    pub const HTTPS_PROTOCOLS: &'static [Self] = &[
        Self::HttpFlv,
        Self::HttpFmp4,
        Self::Hls,
        Self::Dash,
        Self::Moq,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::HttpFlv => "HTTP-FLV",
            Self::HttpFmp4 => "HTTP-fMP4",
            Self::Hls => "HLS",
            Self::Dash => "DASH",
            Self::Rtmp => "RTMP",
            Self::Rtsp => "RTSP",
            Self::Moq => "MoQ",
        }
    }

    pub const fn supports_strip(self) -> bool {
        matches!(
            self,
            Self::HttpFlv | Self::HttpFmp4 | Self::Hls | Self::Dash
        )
    }

    pub const fn input_format(self) -> InputFormat {
        match self {
            Self::HttpFlv => InputFormat::Flv,
            Self::HttpFmp4 | Self::Hls | Self::Dash => InputFormat::Mp4,
            Self::Rtsp => InputFormat::Rtsp,
            Self::Rtmp | Self::Moq => InputFormat::Unknown,
        }
    }

    pub fn accepts_scheme(self, scheme: &str) -> bool {
        match self {
            Self::HttpFlv | Self::HttpFmp4 | Self::Hls | Self::Dash => {
                matches!(scheme, "http" | "https")
            }
            Self::Rtmp => matches!(scheme, "rtmp" | "rtmps"),
            Self::Rtsp => matches!(scheme, "rtsp" | "rtsps"),
            Self::Moq => matches!(scheme, "https" | "moq" | "moqt" | "quic" | "wt"),
        }
    }
}

/// Detect the input format using magic bytes / headers first, falling back to file extension.
pub fn detect_format(bytes: &[u8], path: Option<&Path>) -> InputFormat {
    if bytes.len() >= 3 && &bytes[..3] == b"FLV" {
        return InputFormat::Flv;
    }

    if bytes.len() >= 4 && &bytes[..4] == b"DKIF" {
        return InputFormat::Ivf;
    }

    if bytes.len() >= 4 {
        let magic = &bytes[..4];
        if magic == [0x0a, 0x0d, 0x0d, 0x0a] {
            return InputFormat::PcapNg;
        }
        if magic == [0xd4, 0xc3, 0xb2, 0xa1]
            || magic == [0xa1, 0xb2, 0xc3, 0xd4]
            || magic == [0x4d, 0x3c, 0xb2, 0xa1]
            || magic == [0xa1, 0xb2, 0x3c, 0x4d]
        {
            return InputFormat::Pcap;
        }
    }

    // A 32-bit box size can also look like an Annex B start code. Check the
    // first FourCC before trying to classify the payload as a raw bitstream.
    if mp4_adapter::demux::looks_like_mp4(bytes) {
        return InputFormat::Mp4;
    }

    if looks_like_rtsp(bytes) {
        return InputFormat::Rtsp;
    }

    if looks_like_sdp(bytes) {
        return InputFormat::Sdp;
    }

    if let Some(ext) = path
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
    {
        match ext.as_str() {
            "flv" => return InputFormat::Flv,
            e if mp4_adapter::Mp4FileKind::from_extension(e).is_some() => return InputFormat::Mp4,
            "h264" | "264" | "avc" => return InputFormat::AnnexBH264,
            "h265" | "265" | "hevc" => return InputFormat::AnnexBHevc,
            "ivf" => return InputFormat::Ivf,
            "obu" | "av1" => return InputFormat::Av1Obu,
            "aac" | "adts" => return InputFormat::AacAdts,
            "pcap" => return InputFormat::Pcap,
            "pcapng" => return InputFormat::PcapNg,
            "rtsp" => return InputFormat::Rtsp,
            "sdp" => return InputFormat::Sdp,
            _ => {}
        }
    }

    let prefix = start_code_len(bytes);
    if prefix != 0
        && let Some(&first) = bytes.get(prefix)
    {
        return if HevcNaluType::is_parameter_set_header(first) {
            InputFormat::AnnexBHevc
        } else {
            InputFormat::AnnexBH264
        };
    }

    if bytes.len() >= AdtsHeader::LEN && AdtsHeader::has_syncword(bytes) {
        return InputFormat::AacAdts;
    }

    if let Ok(header) = Av1ObuHeader::decode(&mut ByteReader::new(bytes))
        && header.has_size_field
        && matches!(
            header.obu_type,
            Av1ObuType::SequenceHeader
                | Av1ObuType::TemporalDelimiter
                | Av1ObuType::FrameHeader
                | Av1ObuType::Frame
        )
    {
        return InputFormat::Av1Obu;
    }

    InputFormat::Unknown
}

fn looks_like_rtsp(bytes: &[u8]) -> bool {
    let prefix = &bytes[..bytes.len().min(64)];
    let Ok(s) = std::str::from_utf8(prefix) else {
        return false;
    };
    const RTSP_STARTS: &[&str] = &[
        "RTSP/1.0",
        "OPTIONS ",
        "DESCRIBE ",
        "ANNOUNCE ",
        "SETUP ",
        "PLAY ",
        "PAUSE ",
        "TEARDOWN ",
        "GET_PARAMETER ",
        "SET_PARAMETER ",
        "RECORD ",
    ];
    RTSP_STARTS.iter().any(|p| s.starts_with(p))
}

fn looks_like_sdp(bytes: &[u8]) -> bool {
    let prefix = &bytes[..bytes.len().min(16)];
    let Ok(s) = std::str::from_utf8(prefix) else {
        return false;
    };
    s.starts_with("v=0\r\n") || s.starts_with("v=0\n")
}
