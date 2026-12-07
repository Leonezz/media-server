use tokio_util::bytes::Bytes;
use wire_codec::{
    ByteReader, NaluPackaging, WireDecode,
    nalu::{split_annexb_nalus, split_length_prefixed_nalus},
};

use crate::errors::{CodecCommonError, CodecCommonResult};

use super::{VideoCodecCommon, VideoFrameUnit};

/// Zero-copy split of Annex-B NALU stream from [`Bytes`].
#[inline]
pub fn split_nalu_bytes_by_start_codes(bytes: Bytes) -> Vec<Bytes> {
    split_annexb_nalus(bytes)
}

pub fn split_nalu_by_start_codes(bytes: &[u8]) -> CodecCommonResult<Vec<Bytes>> {
    Ok(split_annexb_nalus(Bytes::copy_from_slice(bytes)))
}

/// Zero-copy split of length-prefixed (`1 | 2 | 4`-byte) NALU stream from [`Bytes`].
pub fn split_nalu_bytes_by_size_length(
    bytes: Bytes,
    nalu_size_length: u8,
) -> CodecCommonResult<Vec<Bytes>> {
    if !matches!(nalu_size_length, 1 | 2 | 4) {
        return Err(CodecCommonError::InvalidNaluSizeLengthMinueOne(
            nalu_size_length.wrapping_sub(1),
        ));
    }
    let mut reader = ByteReader::from_bytes(bytes);
    Ok(split_length_prefixed_nalus(&mut reader, nalu_size_length)?)
}

pub fn split_nalu_by_nalu_size_length(
    bytes: &[u8],
    nalu_size_length: u8,
) -> CodecCommonResult<Vec<Bytes>> {
    if !matches!(nalu_size_length, 1 | 2 | 4) {
        return Err(CodecCommonError::InvalidNaluSizeLengthMinueOne(
            nalu_size_length.wrapping_sub(1),
        ));
    }
    let mut reader = ByteReader::from_slice(bytes);
    Ok(split_length_prefixed_nalus(&mut reader, nalu_size_length)?)
}

pub fn parse_to_nalu_bytes(
    bytes: &[u8],
    nalu_size_length: Option<u8>,
) -> CodecCommonResult<Vec<Bytes>> {
    if let Some(nalu_size_length) = nalu_size_length {
        split_nalu_by_nalu_size_length(bytes, nalu_size_length)
    } else {
        split_nalu_by_start_codes(bytes)
    }
}

pub fn parse_to_avc_nal_units(
    bytes: Vec<Bytes>,
) -> CodecCommonResult<Vec<codec_h264::nalu::NalUnit>> {
    let mut nal_units = Vec::with_capacity(bytes.len());
    for nalu_bytes in bytes {
        nal_units.push(codec_h264::nalu::NalUnit::decode_from_bytes(nalu_bytes)?);
    }
    Ok(nal_units)
}

/// Zero-copy parse of [`Bytes`] payload into a [`VideoFrameUnit`] according to [`NaluPackaging`].
pub fn parse_nal_units_zero_copy(
    bytes: Bytes,
    codec_id: VideoCodecCommon,
    packaging: NaluPackaging,
) -> CodecCommonResult<VideoFrameUnit> {
    match codec_id {
        VideoCodecCommon::AVC => {
            let nalu_bytes = match packaging {
                NaluPackaging::AnnexB { .. } => split_nalu_bytes_by_start_codes(bytes),
                NaluPackaging::LengthPrefixed { len_bytes } => {
                    split_nalu_bytes_by_size_length(bytes, len_bytes)?
                }
            };
            let nal_units = parse_to_avc_nal_units(nalu_bytes)?;
            Ok(VideoFrameUnit::H264 { nal_units })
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
