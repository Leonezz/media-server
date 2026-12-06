use std::io::{self, Read};

use byteorder::ReadBytesExt;
use num::ToPrimitive;
use tokio_util::bytes::{Buf, Bytes};
use utils::traits::reader::ReadFrom;

use crate::errors::{CodecCommonError, CodecCommonResult};

use super::{VideoCodecCommon, VideoFrameUnit};

pub fn split_nalu_by_start_codes(bytes: &[u8]) -> CodecCommonResult<Vec<Bytes>> {
    let mut nalu_bytes = Vec::new();
    let len = bytes.len();
    let mut nalu_start: Option<usize> = None;
    let mut i = 2;

    while i < len {
        let Some(rel) = bytes[i..].iter().position(|&b| b == 1) else {
            break;
        };
        let one_idx = i + rel;
        if bytes[one_idx - 1] == 0 && bytes[one_idx - 2] == 0 {
            let sc_start = if one_idx >= 3 && bytes[one_idx - 3] == 0 {
                one_idx - 3
            } else {
                one_idx - 2
            };
            if let Some(start) = nalu_start
                && start < sc_start
            {
                nalu_bytes.push(Bytes::copy_from_slice(&bytes[start..sc_start]));
            }
            nalu_start = Some(one_idx + 1);
            i = one_idx + 3;
        } else {
            i = one_idx + 1;
        }
    }

    if let Some(start) = nalu_start
        && start < len
    {
        nalu_bytes.push(Bytes::copy_from_slice(&bytes[start..len]));
    }
    Ok(nalu_bytes)
}

pub fn split_nalu_by_nalu_size_length(
    bytes: &[u8],
    nalu_size_length: u8,
) -> CodecCommonResult<Vec<Bytes>> {
    if nalu_size_length != 1 && nalu_size_length != 2 && nalu_size_length != 4 {
        return Err(CodecCommonError::InvalidNaluSizeLengthMinueOne(
            nalu_size_length - 1,
        ));
    }

    let nalu_size_length = nalu_size_length.to_usize().unwrap();
    let mut nalu_bytes = Vec::new();
    let mut cursor = io::Cursor::new(bytes);
    while cursor.has_remaining() {
        let nalu_size = match nalu_size_length {
            1 => cursor.read_u8()?.to_usize().unwrap(),
            2 => cursor
                .read_u16::<byteorder::BigEndian>()?
                .to_usize()
                .unwrap(),
            4 => cursor
                .read_u32::<byteorder::BigEndian>()?
                .to_usize()
                .unwrap(),
            _ => unreachable!(),
        };
        let mut buf = vec![0; nalu_size as usize];
        cursor.read_exact(&mut buf)?;
        nalu_bytes.push(Bytes::from_owner(buf));
    }
    Ok(nalu_bytes)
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
    let mut nal_units = Vec::new();
    bytes.into_iter().try_for_each(|nalu_bytes| {
        nal_units.push(codec_h264::nalu::NalUnit::read_from(
            &mut nalu_bytes.reader(),
        )?);
        Ok::<(), CodecCommonError>(())
    })?;
    Ok(nal_units)
}

pub fn parse_to_nal_units(
    bytes: &[u8],
    codec_id: VideoCodecCommon,
    nalu_size_length: Option<u8>,
) -> CodecCommonResult<VideoFrameUnit> {
    match codec_id {
        VideoCodecCommon::AVC => {
            let nalu_bytes = parse_to_nalu_bytes(bytes, nalu_size_length)?;
            let nal_units = parse_to_avc_nal_units(nalu_bytes)?;
            Ok(VideoFrameUnit::H264 { nal_units })
        }
        _ => unimplemented!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_nalu_by_start_codes_3_and_4_byte_and_trailing() {
        let stream = [
            0, 0, 0, 1, 0x67, 0x42, 0x00,
            0x1f, // 4-byte start code + SPS ending in 0x00, 0x1f
            0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80, // 4-byte start code + PPS
            0, 0, 1, 0x65, 0x88, 0x00, 0x01,
            0xff, // 3-byte start code + IDR containing [0, 1]
        ];
        let parts = split_nalu_by_start_codes(&stream).unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(&parts[0][..], &[0x67, 0x42, 0x00, 0x1f]);
        assert_eq!(&parts[1][..], &[0x68, 0xce, 0x3c, 0x80]);
        assert_eq!(&parts[2][..], &[0x65, 0x88, 0x00, 0x01, 0xff]);
    }
}
