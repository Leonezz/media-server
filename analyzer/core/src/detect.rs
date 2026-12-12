use std::path::Path;

use serde::{Deserialize, Serialize};

/// Detected container, elementary-bitstream, capture, or text-signaling input format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InputFormat {
    Flv,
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
    #[inline]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Flv => "FLV",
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

    // Check Annex-B start codes (3-byte `00 00 01` or 4-byte `00 00 00 01`)
    if let Some(sc_end) = find_first_start_code_end(bytes)
        && sc_end < bytes.len()
    {
        return sniff_annexb_codec(bytes[sc_end]);
    }

    // ADTS syncword 0xFFF with layer bits == 00
    if bytes.len() >= 7 && bytes[0] == 0xff && (bytes[1] & 0xf6) == 0xf0 {
        return InputFormat::AacAdts;
    }

    // AV1 low-overhead OBU heuristic (forbidden=0, has_size_field=1, common first OBU type)
    if let Some(&b0) = bytes.first()
        && (b0 & 0x80) == 0
        && (b0 & 0x02) != 0
    {
        let obu_type = (b0 >> 3) & 0x0f;
        if matches!(obu_type, 1 | 2 | 3 | 6) {
            return InputFormat::Av1Obu;
        }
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

fn find_first_start_code_end(bytes: &[u8]) -> Option<usize> {
    if bytes.len() >= 4 && bytes[..4] == [0x00, 0x00, 0x00, 0x01] {
        return Some(4);
    }
    if bytes.len() >= 3 && bytes[..3] == [0x00, 0x00, 0x01] {
        return Some(3);
    }
    None
}

fn sniff_annexb_codec(first_header_byte: u8) -> InputFormat {
    let hevc_type = (first_header_byte & 0x7e) >> 1;
    let h264_type = first_header_byte & 0x1f;
    if matches!(hevc_type, 32..=34) && (first_header_byte & 0x80) == 0 {
        return InputFormat::AnnexBHevc;
    }
    if matches!(h264_type, 1..=12) && (first_header_byte & 0x80) == 0 {
        return InputFormat::AnnexBH264;
    }
    InputFormat::AnnexBH264
}
