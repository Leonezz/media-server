use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecode, WireDecodeWith, WireInspect, WireInspectWith,
    WireSchema,
};

use crate::{errors::H264CodecError, nalu::NalUnit, nalu_header::NaluHeader};

#[derive(WireSchema)]
#[wire(name = "h264_nal_unit")]
#[wire_scope(header)]
#[wire_transient(body)]
struct NalUnitSchema;

impl WireInspect for NalUnit {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &NalUnitSchema::SCHEMA;

    #[inline]
    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &NalUnitSchema::F;
        let header = cursor.scope(f.header, NaluHeader::decode_wire)?;
        let body = cursor.remaining_bytes(f.body);
        Ok(Self { header, body })
    }
}

impl WireDecode for NalUnit {
    type Error = H264CodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspectWith<NaluHeader> for NalUnit {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &NalUnitSchema::SCHEMA;

    #[inline]
    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: NaluHeader,
    ) -> Result<Self, Self::Error> {
        let body = cursor.remaining_bytes(NalUnitSchema::F.body);
        Ok(Self { header, body })
    }
}

impl WireDecodeWith<NaluHeader> for NalUnit {
    type Error = H264CodecError;

    #[inline]
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: NaluHeader,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl WireInspectWith<(NaluHeader, usize)> for NalUnit {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &NalUnitSchema::SCHEMA;

    #[inline]
    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        (header, body_len): (NaluHeader, usize),
    ) -> Result<Self, Self::Error> {
        let body = cursor.bytes(NalUnitSchema::F.body, body_len)?;
        Ok(Self { header, body })
    }
}

impl WireDecodeWith<(NaluHeader, usize)> for NalUnit {
    type Error = H264CodecError;

    #[inline]
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: (NaluHeader, usize),
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}
