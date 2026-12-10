use std::path::Path;

use serde::{Deserialize, Serialize};

/// Detected container or elementary-bitstream input format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InputFormat {
    Flv,
    AnnexBH264,
    AnnexBHevc,
    Av1Obu,
    AacAdts,
    Pcap,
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
            Self::AacAdts => "AAC ADTS",
            Self::Pcap => "PCAP",
            Self::Unknown => "Unknown",
        }
    }
}

/// Detect the input format using magic bytes first, falling back to file extension.
pub fn detect_format(bytes: &[u8], path: Option<&Path>) -> InputFormat {
    if bytes.len() >= 3 && &bytes[..3] == b"FLV" {
        return InputFormat::Flv;
    }

    if bytes.len() >= 4 {
        let magic = &bytes[..4];
        if magic == [0xd4, 0xc3, 0xb2, 0xa1]
            || magic == [0xa1, 0xb2, 0xc3, 0xd4]
            || magic == [0x0a, 0x0d, 0x0d, 0x0a]
        {
            return InputFormat::Pcap;
        }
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
            "obu" | "av1" => return InputFormat::Av1Obu,
            "aac" | "adts" => return InputFormat::AacAdts,
            "pcap" | "pcapng" => return InputFormat::Pcap,
            _ => {}
        }
    }

    // Check Annex-B start codes (3-byte `00 00 01` or 4-byte `00 00 00 01`)
    if let Some(sc_end) = find_first_start_code_end(bytes)
        && sc_end < bytes.len()
    {
        return sniff_annexb_codec(bytes[sc_end]);
    }

    // ADTS syncword 0xFFF
    if bytes.len() >= 2 && bytes[0] == 0xff && (bytes[1] & 0xf0) == 0xf0 {
        return InputFormat::AacAdts;
    }

    InputFormat::Unknown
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
    // HEVC SPS/VPS/PPS typically start with forbidden=0, type in {32, 33, 34, 19, 20} -> (b & 0x7E) >> 1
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
