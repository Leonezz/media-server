use tokio_util::bytes::Bytes;
use wire_codec::{
    ByteReader, NaluPackaging, WireDecode,
    nalu::{split_annexb_nalus, split_length_prefixed_nalus},
};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::errors::{CodecCommonError, CodecCommonResult};

use super::{VideoCodecCommon, VideoFrameUnit};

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
