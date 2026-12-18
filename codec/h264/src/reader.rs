use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecode, WireDecodeWith, WireInspect, WireInspectWith,
};

use crate::{
    errors::H264CodecError,
    nalu::NalUnit,
    nalu_header::NaluHeader,
    nalu_type::NALUType,
    pps::Pps,
    slice::{AvcParameterSets, SliceHeader},
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};

impl WireInspect for NalUnit {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    #[inline]
    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Self::read_nalu(cursor, None)
    }
}

impl WireInspectWith<&AvcParameterSets> for NalUnit {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        sets: &AvcParameterSets,
    ) -> Result<Self, Self::Error> {
        Self::read_nalu(cursor, Some(sets))
    }
}

impl NalUnit {
    pub(crate) fn read_nalu<C: ByteCursor>(
        cursor: &mut C,
        sets: Option<&AvcParameterSets>,
    ) -> Result<Self, H264CodecError> {
        Self::read_with_chroma(cursor, sets, |body| sets.and_then(|s| s.pps_chroma(body)))
    }

    pub(crate) fn read_with_chroma<C: ByteCursor>(
        cursor: &mut C,
        sets: Option<&AvcParameterSets>,
        chroma: impl FnOnce(&[u8]) -> Option<ChromaFormatIdc>,
    ) -> Result<Self, H264CodecError> {
        let f = &Self::F;
        let header = cursor.scope(f.header, NaluHeader::decode_wire)?;
        let body_start = cursor.current_byte_offset();
        let body = cursor.remaining_bytes(f.body);
        if C::TRACING {
            let tree = match header.nal_unit_type {
                NALUType::SPS => Sps::inspect_bytes(body.clone()).tree,
                NALUType::PPS => Pps::inspect_bytes_with(body.clone(), chroma(&body)).tree,
                NALUType::NonIDRSlice | NALUType::IDRSlice => {
                    SliceHeader::inspect_ebsp(header, &body, sets).tree
                }
                NALUType::SEI => crate::sei::inspect(&body, sets),
                NALUType::AccessUnitDelimiter => codec_h26x::inspect_aud(&body, false),
                _ => return Ok(Self { header, body }),
            };
            cursor.mount_subtree_here(body_start as u32, tree);
        }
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
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    #[inline]
    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: NaluHeader,
    ) -> Result<Self, Self::Error> {
        let body = cursor.remaining_bytes(Self::F.body);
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
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    #[inline]
    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        (header, body_len): (NaluHeader, usize),
    ) -> Result<Self, Self::Error> {
        let body = cursor.bytes(Self::F.body, body_len)?;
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
