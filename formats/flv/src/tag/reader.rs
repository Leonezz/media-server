use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecode, WireDecodeWith, WireFrame};

use crate::errors::FLVError;

use super::{FLVTag, FLVTagBodyWithFilter, FLVTagHeader, flv_tag_header::FLVTagType};

impl WireDecode for FLVTag {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let tag_header = FLVTagHeader::decode(reader)?;
        let tag_body = FLVTagBodyWithFilter::decode_with(reader, &tag_header)?;
        Ok(FLVTag {
            tag_header,
            body_with_filter: tag_body,
        })
    }
}

impl WireFrame for FLVTag {
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        if buf.len() < FLVTagHeader::LEN {
            return Ok(None);
        }
        let _tag_type: FLVTagType = (buf[0] & 0b1_1111).try_into()?;
        let data_size = ((buf[1] as usize) << 16) | ((buf[2] as usize) << 8) | (buf[3] as usize);
        Ok(Some(FLVTagHeader::LEN + data_size))
    }
}
