use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecode, WireFrame, WireInspect, WireInspectWith,
};

use crate::errors::FLVError;

use super::{FLVTag, FLVTagBodyWithFilter, FLVTagHeader};

impl WireInspect for FLVTag {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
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
        Ok(FLVTagHeader::peek(buf)?.map(|prefix| prefix.tag_len() as usize))
    }
}
