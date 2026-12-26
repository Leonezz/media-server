use tokio_util::bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, StructSchema, SyntaxValue, WireDecode, WireInspect,
};

use crate::errors::FLVError;

use super::{FLVTagHeader, FLVTagType, TagPrefix};

impl FLVTagHeader {
    pub(crate) fn peek(bytes: &[u8]) -> Result<Option<TagPrefix>, FLVError> {
        bytes
            .get(..Self::LEN)
            .map(|bytes| Self::read_prefix(&mut ByteReader::new(bytes)))
            .transpose()
    }

    fn read_prefix<C: ByteCursor>(c: &mut C) -> Result<TagPrefix, FLVError> {
        let f = &Self::F;
        let (filter_enabled, tag_type) =
            c.msb_fields::<1, _, _, FLVError, _>(f.tag_flags, |b| {
                let _reserved = b.u8_bits(f.reserved_2bits, 2)?;
                let filter_enabled = b.bit(f.filter_enabled)?;
                let tag_type = b.try_map_bits(f.tag_type, 5, |v| FLVTagType::try_from(v as u8))?;
                Ok((filter_enabled, tag_type))
            })?;
        let data_size = c.u24_be(f.data_size)?;
        let timestamp_low = c.u24_be(f.timestamp_low24)?;
        let timestamp_extended = c.u8(f.timestamp_extended)?;
        let timestamp = (u32::from(timestamp_extended) << 24) | timestamp_low;
        let stream_id = c.u24_be(f.stream_id)?;

        let header = FLVTagHeader {
            tag_type,
            data_size,
            timestamp,
            filter_enabled,
        };
        c.computed(f.effective_timestamp_ms, || {
            (
                SyntaxValue::Int(i64::from(header.signed_timestamp_ms())),
                None,
            )
        });
        Ok(TagPrefix { header, stream_id })
    }
}

impl WireInspect for FLVTagHeader {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Ok(Self::read_prefix(c)?.header)
    }
}

impl WireDecode for FLVTagHeader {
    type Error = FLVError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}
