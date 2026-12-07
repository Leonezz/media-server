use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecode};

use crate::errors::FLVError;

use super::FLVHeader;

impl WireDecode for FLVHeader {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let signature = reader.read_array::<3>()?;
        if signature != *b"FLV" {
            return Err(FLVError::UnknownSignature(signature));
        }
        let version = reader.read_u8()?;
        let byte = reader.read_u8()?;
        let data_offset = reader.read_u32_be()?;
        Ok(FLVHeader {
            flv_marker: signature,
            flv_version: version,
            has_audio: (byte & 0b100) != 0,
            has_video: (byte & 0b1) != 0,
            data_offset,
        })
    }
}
