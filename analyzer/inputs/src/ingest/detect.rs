use std::path::Path;

use codec_aac::adts::AdtsHeader;
use codec_av1::obu::{Av1ObuHeader, Av1ObuType};
use codec_av2::obu::{Av2Obu, Av2ObuType};
use codec_h26x::annexb::{AnnexB, find_annexb_nalu_ranges, start_code_len};
use codec_h264::sps::Sps;
use codec_hevc::{nalu::HevcNaluType, params::HevcSps};
use codec_vvc::{VvcNalUnit, VvcNaluHeader, VvcNaluType, VvcSyntax};
use wire_codec::{ByteReader, WireDecode, WireInspect};

use crate::{AnalyzerResult, ByteSource, IndexObserver, formats::*, ingest::*};
pub use analyzer_core::detect::*;

pub fn detect_format(bytes: &[u8], path: Option<&Path>) -> InputFormat {
    readers().detect(bytes, path)
}

const PROBE_BYTES: usize = 64 * 1024;
const PROBE_UNITS: usize = 32;

// An AVC SEI can also parse as a VVC SPS prefix. Check the rest of the
// bounded probe for a competing parameter set before changing readers.
fn legacy_sps(nal: &[u8]) -> bool {
    let Some((&first, body)) = nal.split_first() else {
        return false;
    };
    if HevcNaluType::from_header_byte(first) == HevcNaluType::SpsNut {
        return HevcSps::decode_wire(&mut ByteReader::from_slice(nal)).is_ok();
    }
    NaluHeader::try_from(first)
        .is_ok_and(|h| h.nal_unit_type == NALUType::SPS && h.nal_ref_idc != 0)
        && Sps::decode_wire(&mut ByteReader::from_slice(body)).is_ok()
}

fn vvc_annex_b(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(PROBE_BYTES)];
    if !AnnexB::has_prefix(head) {
        return false;
    }
    let mut found_sps = false;
    for (_, range) in find_annexb_nalu_ranges(head).take(PROBE_UNITS) {
        let nal = &head[range];
        if legacy_sps(nal) {
            return false;
        }
        if found_sps {
            continue;
        }
        let Ok(header) = VvcNaluHeader::from_prefix(nal) else {
            return false;
        };
        if !header.must_discard() && header.nal_unit_type == VvcNaluType::SpsNut {
            found_sps = VvcNalUnit::decode_exact(nal)
                .is_ok_and(|n| matches!(n.syntax(), VvcSyntax::Sps(_)));
        }
    }
    found_sps
}

// Both AV1 and AV2 encoders write .obu files. Require a complete AV2
// delimiter and a parsed sequence header before overriding that extension.
fn av2_obu(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(PROBE_BYTES)];
    let Ok((first, mut rest)) = Av2Obu::decode_prefix(head) else {
        return false;
    };
    if first.header().obu_type != Av2ObuType::TemporalDelimiter {
        return false;
    }
    for _ in 1..PROBE_UNITS {
        let (obu, tail) = match Av2Obu::decode_prefix(rest) {
            Ok(record) => record,
            // A terminated zero cannot conceal a new delimiter or frame.
            // Skip only its encoded width and still require a real sequence.
            Err(codec_av2::errors::Av2CodecError::InvalidObuSize(0)) => {
                rest = &rest[crate::video::av2_unit_len(rest)..];
                continue;
            }
            Err(_) => return false,
        };
        if obu.sequence_header().is_some() {
            return true;
        }
        if obu.header().obu_type == Av2ObuType::TemporalDelimiter || obu.starts_frame() {
            return false;
        }
        rest = tail;
    }
    false
}

fn annex_b(bytes: &[u8], hevc: bool) -> bool {
    let prefix = start_code_len(bytes);
    prefix != 0
        && bytes
            .get(prefix)
            .is_some_and(|b| HevcNaluType::is_parameter_set_header(*b) == hevc)
        && !vvc_annex_b(bytes)
}
fn av1_obu(bytes: &[u8]) -> bool {
    // The EBML header ID begins with a valid sized FrameHeader OBU prefix.
    // Disambiguate only the heuristic. Explicit OBU inputs still reach the parser.
    if bytes.starts_with(b"\x1a\x45\xdf\xa3") {
        return false;
    }
    Av1ObuHeader::decode(&mut ByteReader::new(bytes)).is_ok_and(|header| {
        header.has_size_field
            && matches!(
                header.obu_type,
                Av1ObuType::SequenceHeader
                    | Av1ObuType::TemporalDelimiter
                    | Av1ObuType::FrameHeader
                    | Av1ObuType::Frame
            )
    })
}

fn read_flv(
    source: &ByteSource,
    observer: &mut dyn IndexObserver,
    publish: &mut PrefixPublisher<'_, IngestDraft>,
) -> AnalyzerResult<IngestDraft> {
    flv::read_tags(source, |end, draft| publish(end, draft, observer))
}

pub fn readers() -> Readers<'static, IngestDraft> {
    static BUILTINS: &[FormatReader<IngestDraft>] = &[
        FormatReader {
            signature: |b| b.starts_with(b"FLV"),
            extension: |e| e == "flv",
            format: FLV,
            heuristic: |_| false,
            read: Read::Progressive(read_flv),
        },
        FormatReader {
            signature: |b| b.starts_with(ogg_formats::CAPTURE_PATTERN),
            extension: |e| matches!(e, "ogg" | "ogv" | "oga" | "ogx" | "opus" | "spx"),
            ..FormatReader::new(OGG, ogg::read)
        },
        FormatReader {
            signature: matroska::signature,
            extension: |e| matches!(e, "mkv" | "mk3d" | "mka" | "mks" | "webm" | "weba"),
            ..FormatReader::new(MATROSKA, matroska::read)
        },
        FormatReader {
            signature: |b| b.starts_with(b"DKIF"),
            extension: |e| e == "ivf",
            ..FormatReader::new(IVF, ivf::ingest_ivf_observed)
        },
        FormatReader {
            signature: |b| b.starts_with(&[0x0a, 0x0d, 0x0d, 0x0a]),
            extension: |e| e == "pcapng",
            ..FormatReader::new(PCAP_NG, pcap::ingest_pcapng_observed)
        },
        FormatReader {
            signature: |b| {
                matches!(
                    b.get(..4),
                    Some(
                        [0xd4, 0xc3, 0xb2, 0xa1]
                            | [0xa1, 0xb2, 0xc3, 0xd4]
                            | [0x4d, 0x3c, 0xb2, 0xa1]
                            | [0xa1, 0xb2, 0x3c, 0x4d]
                    )
                )
            },
            extension: |e| e == "pcap",
            ..FormatReader::new(PCAP, pcap::ingest_pcap_observed)
        },
        FormatReader {
            signature: |bytes| mp4_adapter::demux::looks_like_mp4(bytes),
            extension: |e| mp4_adapter::Mp4FileKind::from_extension(e).is_some(),
            ..FormatReader::new(MP4, mp4::ingest_observed)
        },
        FormatReader {
            signature: looks_like_mpegts_at_start,
            extension: |e| matches!(e, "ts" | "tsv" | "tsa" | "m2ts" | "mts"),
            ..FormatReader::new(MPEG_TS, mpegts::ingest_observed)
        },
        FormatReader {
            signature: mpegps::looks_like_mpegps,
            extension: |e| matches!(e, "ps" | "mpg" | "mpeg"),
            ..FormatReader::new(MPEG_PS, |s, _| mpegps::ingest_mpegps(s))
        },
        FormatReader {
            signature: looks_like_rtsp,
            extension: |e| e == "rtsp",
            ..FormatReader::new(RTSP, signaling::ingest_rtsp_observed)
        },
        FormatReader {
            signature: looks_like_sdp,
            extension: |e| e == "sdp",
            ..FormatReader::new(SDP, |s, _| signaling::ingest_sdp(s))
        },
        FormatReader {
            signature: looks_like_webvtt,
            extension: |e| e == "vtt",
            ..FormatReader::new(WEBVTT, |s, _| signaling::ingest_webvtt(s))
        },
        FormatReader {
            heuristic: |b| annex_b(b, false),
            extension: |e| matches!(e, "h264" | "264" | "avc"),
            ..FormatReader::new(AVC_ANNEX_B, |s, o| {
                annexb::ingest_annexb_observed(s, false, o)
            })
        },
        FormatReader {
            heuristic: |b| annex_b(b, true),
            extension: |e| matches!(e, "h265" | "265" | "hevc"),
            ..FormatReader::new(HEVC_ANNEX_B, |s, o| {
                annexb::ingest_annexb_observed(s, true, o)
            })
        },
        FormatReader {
            heuristic: vvc_annex_b,
            extension: |e| matches!(e, "h266" | "266" | "vvc"),
            ..FormatReader::new(VVC_ANNEX_B, elementary::vvc)
        },
        FormatReader {
            signature: |b| audio::recognize(b, &crate::codecs::MP3, true),
            extension: |e| e == "mp3",
            ..FormatReader::new(MP3, |s, o| audio::read(s, o, MP3, crate::codecs::MP3, true))
        },
        FormatReader {
            signature: |b| audio::recognize(b, &crate::codecs::AC3, false),
            extension: |e| e == "ac3",
            ..FormatReader::new(AC3, |s, o| {
                audio::read(s, o, AC3, crate::codecs::AC3, false)
            })
        },
        FormatReader {
            signature: |b| audio::recognize(b, &crate::codecs::EAC3, false),
            extension: |e| matches!(e, "eac3" | "ec3"),
            ..FormatReader::new(EAC3, |s, o| {
                audio::read(s, o, EAC3, crate::codecs::EAC3, false)
            })
        },
        FormatReader {
            heuristic: |b| b.len() >= AdtsHeader::LEN && AdtsHeader::has_syncword(b),
            extension: |e| matches!(e, "aac" | "adts"),
            ..FormatReader::new(ADTS, adts::ingest_aac_adts_observed)
        },
        FormatReader {
            heuristic: av1_obu,
            extension: |e| matches!(e, "obu" | "av1"),
            ..FormatReader::new(AV1_OBU, av1::ingest_av1_obu_observed)
        },
        FormatReader {
            signature: av2_obu,
            extension: |e| matches!(e, "av2" | "av2obu"),
            ..FormatReader::new(AV2_OBU, elementary::av2)
        },
    ];
    Readers::try_new(BUILTINS).expect("distinct built-in reader IDs")
}

fn looks_like_mpegts_at_start(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(192 * 3 + 1)];
    matches!(mpegts_formats::detect_ts_stride(head), Some((_, 0)))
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

fn looks_like_webvtt(bytes: &[u8]) -> bool {
    let trimmed = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let Some(rest) = trimmed.strip_prefix(b"WEBVTT") else {
        return false;
    };
    rest.first()
        .is_none_or(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ogg_capture_pattern_selects_a_recording_reader_with_or_without_an_extension() {
        for file in [
            None,
            Some(Path::new("capture.opus")),
            Some(Path::new("unknown.bin")),
        ] {
            let kind = detect_format(b"OggS\0\x02", file);
            assert_eq!(kind.short_label(), "Ogg");
        }
    }

    #[test]
    fn matroska_recording_signature_precedes_raw_av1() {
        for doc in [
            &b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm"[..],
            b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska",
        ] {
            let kind = detect_format(doc, None);
            assert_ne!(kind, InputFormat::UNKNOWN);
            assert_ne!(kind, AV1_OBU);
        }
    }

    #[test]
    fn ebml_header_does_not_identify_a_raw_av1_frame() {
        // The EBML header ID also starts like an AV1 frame header of size 69.
        let header = b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81\x01";
        assert_eq!(detect_format(header, None), InputFormat::UNKNOWN);
        for path in [Some(Path::new("a.webm")), Some(Path::new("a.mkv"))] {
            assert_eq!(detect_format(header, path), MATROSKA);
        }
        assert_eq!(detect_format(&[0x1a, 0x45, 0xdf, 0xa2], None), AV1_OBU);
        assert_eq!(detect_format(&[0x12, 0], None), AV1_OBU);
        assert_eq!(detect_format(header, Some(Path::new("a.obu"))), AV1_OBU);
    }
}
