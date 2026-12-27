use codec_h264::{nalu_header::NaluHeader, nalu_type::NALUType, sps::Sps};
use codec_hevc::{
    nalu::{HevcNaluHeader, HevcNaluType},
    params::HevcSps,
};
use tokio_util::bytes::Bytes;
use wire_codec::nalu::{find_annexb_nalu_ranges, has_annexb_prefix};
use wire_codec::{
    ByteReader, NaluPackaging, WireDecode,
    nalu::{split_annexb_nalus, split_length_prefixed_nalus},
};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::errors::{CodecCommonError, CodecCommonResult};

use super::{VideoCodecCommon, VideoFrameUnit};

/// Candidates for unlabelled Annex B video. A start code alone is shared
/// with other elementary streams, including MPEG-2 Video, AVS and VVC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnexBCodec {
    Avc,
    Hevc,
}

impl AnnexBCodec {
    const PROBE_BYTES: usize = 64 * 1024;
    const PROBE_UNITS: usize = 32;

    /// A previously established elementary stream can omit its SPS between
    /// random access points. Never infer a new codec from a slice header alone.
    pub fn accepts_continuation(self, bytes: &[u8]) -> bool {
        let head = &bytes[..bytes.len().min(Self::PROBE_BYTES)];
        if !has_annexb_prefix(head) {
            return false;
        }
        let mut matched = false;
        for (packet, range) in find_annexb_nalu_ranges(head).take(Self::PROBE_UNITS) {
            let nal = &head[range];
            let cut = packet.end == head.len() && head.len() < bytes.len();
            // The probe can end in a header. An actual truncated header,
            // including one after the first VCL, contradicts the candidate.
            if cut && (nal.is_empty() || (self == Self::Hevc && nal.len() < HevcNaluHeader::LEN)) {
                break;
            }
            matched |= match self {
                Self::Avc => {
                    let Ok(header) = NaluHeader::decode(&mut ByteReader::new(nal)) else {
                        return false;
                    };
                    header.nal_unit_type.is_vcl()
                        || matches!(
                            header.nal_unit_type,
                            NALUType::PPS
                                | NALUType::AccessUnitDelimiter
                                | NALUType::SEI
                                | NALUType::EndOfSequence
                                | NALUType::EndOfStream
                                | NALUType::FillerData
                        )
                }
                Self::Hevc => {
                    let Ok(header) = HevcNaluHeader::from_prefix(nal) else {
                        return false;
                    };
                    header.is_base_vcl()
                        || matches!(
                            header.nal_unit_type,
                            HevcNaluType::PpsNut
                                | HevcNaluType::VpsNut
                                | HevcNaluType::AudNut
                                | HevcNaluType::PrefixSeiNut
                                | HevcNaluType::SuffixSeiNut
                                | HevcNaluType::EosNut
                                | HevcNaluType::EobNut
                                | HevcNaluType::FdNut
                        )
                }
            };
        }
        matched
    }

    /// Look past delimiters and SEI for positive evidence from the codec's
    /// SPS parser. This is a bounded format hint, not a decodability check.
    pub fn has_sequence_header(self, bytes: &[u8]) -> bool {
        let head = &bytes[..bytes.len().min(Self::PROBE_BYTES)];
        if !has_annexb_prefix(head) {
            return false;
        }
        for (packet, range) in find_annexb_nalu_ranges(head).take(Self::PROBE_UNITS) {
            // A cut at the budget is not a known NAL boundary.
            if packet.end == head.len() && head.len() < bytes.len() {
                break;
            }
            let nal = &head[range];
            let Some((&first, body)) = nal.split_first() else {
                continue;
            };
            // A PES or MPEG sequence header can precede an embedded SPS.
            // Its start code belongs to the outer format, not this reader.
            if codec_h26x::forbidden_zero_bit(first) {
                return false;
            }
            let complete = match self {
                Self::Avc => {
                    NaluHeader::try_from(first).is_ok_and(|header| {
                        header.nal_unit_type == NALUType::SPS && header.nal_ref_idc != 0
                    }) && Sps::from_complete_ebsp(body).is_ok()
                }
                Self::Hevc => {
                    HevcNaluHeader::from_prefix(nal)
                        .is_ok_and(|header| header == HevcNaluHeader::new(HevcNaluType::SpsNut))
                        && HevcSps::from_complete_ebsp(&nal[HevcNaluHeader::LEN..]).is_ok()
                }
            };
            if complete {
                return true;
            }
        }
        false
    }
}

pub fn parse_to_avc_nal_units(
    bytes: Vec<Bytes>,
) -> CodecCommonResult<Vec<codec_h264::nalu::NalUnit>> {
    let mut nal_units = Vec::with_capacity(bytes.len());
    for (nalu_index, nalu_bytes) in bytes.into_iter().enumerate() {
        let size_bytes = nalu_bytes.len();
        nal_units.push(codec_h264::nalu::NalUnit::decode_exact(nalu_bytes).ctx(
            CodecCommonError::ParseH264NaluFailed,
            |error| {
                frame!("codec.decode_nalu", codec = "AVC", nalu_index, size_bytes)
                    .with_reason(error.diagnostic())
            },
        )?);
    }
    Ok(nal_units)
}

pub fn parse_to_hevc_nal_units(
    bytes: Vec<Bytes>,
) -> CodecCommonResult<Vec<codec_hevc::nalu::HevcNalUnit>> {
    let mut nal_units = Vec::with_capacity(bytes.len());
    for (nalu_index, nalu_bytes) in bytes.into_iter().enumerate() {
        let size_bytes = nalu_bytes.len();
        nal_units.push(codec_hevc::nalu::HevcNalUnit::decode_exact(nalu_bytes).ctx(
            CodecCommonError::HevcCodec,
            |error| {
                frame!("codec.decode_nalu", codec = "HEVC", nalu_index, size_bytes)
                    .with_reason(error.diagnostic())
            },
        )?);
    }
    Ok(nal_units)
}

fn split_nalu_payload(bytes: Bytes, packaging: NaluPackaging) -> CodecCommonResult<Vec<Bytes>> {
    match packaging {
        NaluPackaging::AnnexB { .. } => Ok(split_annexb_nalus(bytes)),
        NaluPackaging::LengthPrefixed { len_bytes } => {
            if !matches!(len_bytes, 1 | 2 | 4) {
                return Err(CodecCommonError::InvalidNaluSizeLengthMinueOne(
                    len_bytes.wrapping_sub(1),
                ));
            }
            let mut reader = ByteReader::from_bytes(bytes);
            let payload_bytes = reader.remaining();
            split_length_prefixed_nalus(&mut reader, len_bytes).ctx(
                CodecCommonError::SplitNalus,
                |error| {
                    frame!(
                        "codec.split_nalus",
                        len_bytes,
                        payload_bytes,
                        byte_offset = payload_bytes - reader.remaining()
                    )
                    .with_reason(error.diagnostic())
                },
            )
        }
    }
}

/// Stateless input must contain one independently resolvable picture. Stateful
/// consumers feed the per-stream assembler instead, retaining its parameters.
fn vvc_picture(bytes: Bytes, packaging: NaluPackaging) -> CodecCommonResult<VideoFrameUnit> {
    use codec_vvc::{VvcAccessUnitAssembler, VvcAnnexB, VvcNalUnit};

    let mut assembler = VvcAccessUnitAssembler::default();
    let mut push = |nal| -> CodecCommonResult<()> {
        if assembler.push(nal, ())?.is_some() {
            return Err(CodecCommonError::ExpectedSingleVideoUnit("VVC access"));
        }
        Ok(())
    };
    match packaging {
        NaluPackaging::AnnexB { .. } => {
            for record in VvcAnnexB::decode_exact(bytes)?.units() {
                push(record.nal.clone())?;
            }
        }
        NaluPackaging::LengthPrefixed { len_bytes } => {
            if !matches!(len_bytes, 1 | 2 | 4) {
                return Err(CodecCommonError::InvalidNaluSizeLengthMinueOne(
                    len_bytes.wrapping_sub(1),
                ));
            }
            let mut reader = ByteReader::from_bytes(bytes);
            while !reader.is_empty() {
                let len = wire_codec::nalu::read_nalu_length(&mut reader, len_bytes)?;
                push(VvcNalUnit::decode_exact(reader.read_bytes(len)?)?)?;
            }
        }
    }
    let unit = assembler
        .finish()?
        .ok_or(CodecCommonError::ExpectedSingleVideoUnit("VVC access"))?;
    Ok(VideoFrameUnit::Vvc {
        unit: Box::new(unit),
    })
}

fn av2_temporal_unit(bytes: Bytes) -> CodecCommonResult<VideoFrameUnit> {
    use codec_av2::{assembly::Av2TemporalAssembler, obu::Av2Obu};

    let mut assembler = Av2TemporalAssembler::default();
    let total = bytes.len();
    let mut reader = ByteReader::from_bytes(bytes);
    while !reader.is_empty() {
        let offset = total - reader.remaining();
        if assembler
            .push(offset, Av2Obu::decode(&mut reader)?)?
            .is_some()
        {
            return Err(CodecCommonError::ExpectedSingleVideoUnit("AV2 temporal"));
        }
    }
    let unit = assembler
        .finish()?
        .ok_or(CodecCommonError::ExpectedSingleVideoUnit("AV2 temporal"))?;
    Ok(VideoFrameUnit::Av2 {
        unit: Box::new(unit),
    })
}

/// Zero-copy parse of [`Bytes`] payload into a [`VideoFrameUnit`] according to [`NaluPackaging`].
pub fn parse_nal_units_zero_copy(
    bytes: Bytes,
    codec_id: VideoCodecCommon,
    packaging: NaluPackaging,
) -> CodecCommonResult<VideoFrameUnit> {
    match codec_id {
        VideoCodecCommon::AVC => {
            let nalu_bytes = split_nalu_payload(bytes, packaging)?;
            let nal_units = parse_to_avc_nal_units(nalu_bytes)?;
            Ok(VideoFrameUnit::H264 { nal_units })
        }
        VideoCodecCommon::HEVC => {
            let nalu_bytes = split_nalu_payload(bytes, packaging)?;
            let nal_units = parse_to_hevc_nal_units(nalu_bytes)?;
            Ok(VideoFrameUnit::Hevc { nal_units })
        }
        VideoCodecCommon::VVC => vvc_picture(bytes, packaging),
        VideoCodecCommon::AV2 => av2_temporal_unit(bytes),
        VideoCodecCommon::VP8 => {
            codec_vp8::frame::Vp8Frame::decode_exact(bytes.clone()).ctx(
                CodecCommonError::Vp8Codec,
                |e| {
                    frame!("codec.decode_sample", codec = "VP8", bytes = bytes.len())
                        .with_reason(e.diagnostic())
                },
            )?;
            Ok(VideoFrameUnit::Vp8 { frame: bytes })
        }
        VideoCodecCommon::VP9 => {
            codec_vp9::config::inspect_vp9_sample(&bytes).ctx(CodecCommonError::Vp9Codec, |e| {
                frame!("codec.decode_sample", codec = "VP9", bytes = bytes.len())
                    .with_reason(e.diagnostic())
            })?;
            Ok(VideoFrameUnit::Vp9 { frame: bytes })
        }
        VideoCodecCommon::AV1 => {
            codec_av1::seq::inspect_av1_sample(bytes.clone()).ctx(
                CodecCommonError::Av1Codec,
                |e| {
                    frame!("codec.decode_sample", codec = "AV1", bytes = bytes.len())
                        .with_reason(e.diagnostic())
                },
            )?;
            Ok(VideoFrameUnit::Av1 { frame: bytes })
        }
        _ => Err(CodecCommonError::InvalidCodecId(0)),
    }
}

pub fn parse_to_nal_units(
    bytes: &[u8],
    codec_id: VideoCodecCommon,
    nalu_size_length: Option<u8>,
) -> CodecCommonResult<VideoFrameUnit> {
    let packaging = match nalu_size_length {
        Some(len_bytes) => NaluPackaging::LengthPrefixed { len_bytes },
        None => NaluPackaging::AnnexB {
            four_byte_start_code: false,
        },
    };
    parse_nal_units_zero_copy(Bytes::copy_from_slice(bytes), codec_id, packaging)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;
    use wire_codec::WireEncode;

    #[test]
    fn continuation_checks_the_entire_visible_window_but_not_a_cut_header() {
        for (codec, slice, sei, other) in [
            (
                AnnexBCodec::Avc,
                &[0x41, 0x9a][..],
                &[6, 0x80][..],
                &[0xb3, 1][..],
            ),
            (
                AnnexBCodec::Hevc,
                &[2, 1, 0x61][..],
                &[0x4e, 1, 0x80][..],
                &[0x26][..],
            ),
        ] {
            let prefix = &[0, 0, 1][..];
            assert!(!codec.accepts_continuation(&[prefix, slice, prefix, other].concat()));
            assert!(codec.accepts_continuation(&[prefix, sei].concat()));
            let mut data = [prefix, sei].concat();
            let boundary = AnnexBCodec::PROBE_BYTES - prefix.len();
            for cut in [boundary, boundary - 1] {
                data.resize(cut, 0xff);
                let header = [data.as_slice(), prefix, slice].concat();
                assert!(codec.accepts_continuation(&header));
            }
        }
    }

    #[test]
    fn annex_b_probe_requires_framing_and_respects_both_limits() {
        let dim = NonZeroU32::new(64).unwrap();
        let sps = HevcSps::minimal_main(dim, dim, Default::default())
            .to_nalu()
            .encode_to_bytes()
            .unwrap();
        let probe = |mut prefix: Vec<u8>| {
            prefix.extend_from_slice(&[0, 0, 1]);
            prefix.extend_from_slice(&sps);
            AnnexBCodec::Hevc.has_sequence_header(&prefix)
        };
        assert!(probe(Vec::new()));
        assert!(!probe(vec![0xff]));
        let aud = [0, 0, 1, 0x46, 1, 0x10];
        assert!(probe(aud.repeat(AnnexBCodec::PROBE_UNITS - 1)));
        assert!(!probe(aud.repeat(AnnexBCodec::PROBE_UNITS)));
        assert!(!probe(vec![0; AnnexBCodec::PROBE_BYTES]));

        // At true EOF the last NAL is complete. The same visible prefix
        // ending at the byte budget cannot prove a boundary in a longer AU.
        let start = [0, 0, 1];
        let mut exact = vec![0; AnnexBCodec::PROBE_BYTES - start.len() - sps.len()];
        exact.extend_from_slice(&start);
        exact.extend_from_slice(&sps);
        assert!(AnnexBCodec::Hevc.has_sequence_header(&exact));
        exact.push(0x80);
        assert!(!AnnexBCodec::Hevc.has_sequence_header(&exact));
    }
}
