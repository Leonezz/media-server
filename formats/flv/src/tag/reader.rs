use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecode, WireFrame, WireInspect, WireInspectWith,
    WireSchema,
};

use crate::errors::FLVError;

use super::{FLVTag, FLVTagBodyWithFilter, FLVTagHeader, flv_tag_header::FLVTagType};

#[derive(WireSchema)]
#[wire(name = "flv_tag")]
#[wire_scope(tag_header)]
#[wire_scope(body_with_filter)]
struct FLVTagSchema;

impl WireInspect for FLVTag {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &FLVTagSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &FLVTagSchema::F;
        let tag_header = cursor.scope(f.tag_header, FLVTagHeader::decode_wire)?;
        let tag_body = cursor.scope(f.body_with_filter, |c| {
            FLVTagBodyWithFilter::decode_wire_with(c, &tag_header)
        })?;
        Ok(FLVTag {
            tag_header,
            body_with_filter: tag_body,
        })
    }
}

impl WireDecode for FLVTag {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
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
