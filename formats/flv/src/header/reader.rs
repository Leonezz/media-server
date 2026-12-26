use tokio_util::bytes::Buf;
use wire_codec::{BitCursor, ByteCursor, ByteReader, StructSchema, WireDecode, WireInspect};

use crate::errors::FLVError;

use super::FLVHeader;

impl WireInspect for FLVHeader {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let signature = c.try_map_array::<3, [u8; 3], FLVError, _>(f.flv_marker, |sig| {
            if &sig != b"FLV" {
                return Err(FLVError::UnknownSignature(sig));
            }
            Ok(sig)
        })?;
        let flv_version = c.u8(f.flv_version)?;
        let (has_audio, has_video) = c.msb_fields::<1, _, _, FLVError, _>(f.type_flags, |b| {
            let _r5 = b.u8_bits(f.type_flags_reserved_5bits, 5)?;
            let has_audio = b.bit(f.has_audio)?;
            let _r1 = b.bit(f.type_flags_reserved_1bit)?;
            let has_video = b.bit(f.has_video)?;
            Ok((has_audio, has_video))
        })?;
        let data_offset = c.try_map_u32_be(f.data_offset, |offset| {
            if offset < Self::LEN as u32
                || (offset as usize)
                    .checked_add(crate::file::PreviousTagSize::LEN)
                    .is_none()
            {
                return Err(FLVError::InvalidDataOffset(offset));
            }
            Ok(offset)
        })?;
        Ok(FLVHeader {
            flv_marker: signature,
            flv_version,
            has_audio,
            has_video,
            data_offset,
        })
    }
}

impl WireDecode for FLVHeader {
    type Error = FLVError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}
