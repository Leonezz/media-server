use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecode};

use crate::errors::FLVError;

use super::{FLVTagHeader, FLVTagType};

impl WireDecode for FLVTagHeader {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let first_byte = reader.read_u8()?;
        let filter_enabled = ((first_byte >> 5) & 0b1) != 0;
        let tag_type: FLVTagType = (first_byte & 0b1_1111).try_into()?;
        let data_size = reader.read_u24_be()?;
        let timestamp = reader.read_u24_be()?;
        let timestamp_extended = reader.read_u8()?;
        let timestamp = (((timestamp_extended as u32) << 24) | timestamp) & 0x7FFF_FFFF;
        let _stream_id = reader.read_u24_be()?;

        Ok(FLVTagHeader {
            tag_type,
            data_size,
            timestamp,
            filter_enabled,
        })
    }
}
