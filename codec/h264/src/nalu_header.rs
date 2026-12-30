use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    errors::H264CodecError,
    nalu_type::{H264_NALU_TYPE_U8_MASK, NALUType},
};

wire_codec::value_table! {
    NalRefIdc, "h264.nal_ref_idc", media_standards::H264_V15, "7.4.1",
    [
        (Exact(0), Assigned, "Non-reference", "A coded slice or partition belongs to a non-reference picture. Also used for units such as SEI and AUD."),
        (Range(1, 3), Assigned, "Reference", "A parameter set, a slice or partition of a reference picture, or its prefix NAL unit."),
    ]
}

/// AVC NAL unit header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "h264_nalu_header", spec = media_standards::H264_V15, syntax = "7.3.1", semantics = "7.4.1")]
#[wire_scope(bits, doc = "Bit-packed fields of the one-byte NAL unit header.")]
pub struct NaluHeader {
    /// Forbidden bit preceding the reference indicator.
    #[wire(domain = Fixed, constraint = "7.4.1", note = "Must be zero.")]
    pub forbidden_zero_bit: bool,
    /// Indicates the relevance of this unit for reference picture reconstruction.
    #[wire(values = NalRefIdc)]
    pub nal_ref_idc: u8,
    /// Selects the syntax of the raw byte sequence payload.
    #[wire(values = NALUType)]
    pub nal_unit_type: NALUType,
}

impl From<NaluHeader> for u8 {
    #[inline]
    fn from(value: NaluHeader) -> Self {
        let mut result: u8 = value.nal_unit_type.into();
        result |= (value.nal_ref_idc & 0b11) << 5;
        result |= (value.forbidden_zero_bit as u8) << 7;
        result
    }
}

impl TryFrom<u8> for NaluHeader {
    type Error = H264CodecError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        let forbidden_zero_bit = codec_h26x::forbidden_zero_bit(value);
        if forbidden_zero_bit {
            return Err(H264CodecError::ForbiddenZeroBitSet(value));
        }
        let nal_ref_idc = (value >> 5) & 0b11;
        let nal_unit_type: NALUType = (value & H264_NALU_TYPE_U8_MASK).try_into()?;
        Ok(Self {
            forbidden_zero_bit,
            nal_ref_idc,
            nal_unit_type,
        })
    }
}

impl WireInspect for NaluHeader {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut raw = [0u8; 1];
        let _ = c.peek_up_to(&mut raw);
        c.msb_fields::<1, _, _, H264CodecError, _>(f.bits, |b| Self::read_fields(b, raw[0]))
    }
}

impl NaluHeader {
    pub(crate) fn read_fields(b: &mut impl BitCursor, raw: u8) -> Result<Self, H264CodecError> {
        let f = &Self::F;
        let forbidden_zero_bit = b.try_map_bit(f.forbidden_zero_bit, |bit| {
            if bit {
                return Err(H264CodecError::ForbiddenZeroBitSet(raw));
            }
            Ok(bit)
        })?;
        let nal_ref_idc = b.u8_bits(f.nal_ref_idc, 2)?;
        let nal_unit_type = b.try_map_bits(f.nal_unit_type, 5, |v| {
            NALUType::try_from((v as u8) & H264_NALU_TYPE_U8_MASK)
        })?;
        Ok(Self {
            forbidden_zero_bit,
            nal_ref_idc,
            nal_unit_type,
        })
    }
}

impl WireDecode for NaluHeader {
    type Error = H264CodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for NaluHeader {
    type Error = H264CodecError;

    #[inline]
    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8((*self).into());
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nal_unit_type_table_matches_every_header_code() {
        use wire_codec::{InspectLabel, InspectValues};

        for code in 0..32u8 {
            let raw = [code];
            let plain = NaluHeader::decode_exact(&raw[..]).unwrap();
            let report = NaluHeader::inspect_slice(&raw);
            assert_eq!(report.parsed.unwrap(), plain);
            let node = report.tree.find_by_path("bits.nal_unit_type").unwrap();
            assert_eq!(node.value, wire_codec::SyntaxValue::UInt(u64::from(code)));
            let entry = NALUType::TABLE.lookup(u64::from(code)).unwrap();
            assert!(std::ptr::eq(
                plain.nal_unit_type.value_info().unwrap(),
                entry
            ));
            assert!(std::ptr::eq(node.value_info().unwrap(), entry));
            assert_eq!(
                plain.nal_unit_type.inspect_label().as_deref(),
                Some(entry.label)
            );
            assert_eq!(node.meaning.as_deref(), Some(entry.label));
            assert_eq!(
                node.semantics().refs().next().unwrap().citation(),
                "ITU-T H.264 Table 7-1"
            );
        }
        assert!(NALUType::TABLE.lookup(32).is_none());
        assert!(NALUType::Reserved(7).value_info().is_none());
        assert_eq!(
            NALUType::TABLE.lookup(17).unwrap().status,
            wire_codec::ValueStatus::Reserved
        );
        assert_eq!(
            NALUType::TABLE.lookup(24).unwrap().status,
            wire_codec::ValueStatus::Unspecified
        );
    }

    #[test]
    fn forbidden_zero_bit_error_preserves_offending_byte() {
        assert!(matches!(
            NaluHeader::decode_exact(&[0xE7][..]),
            Err(H264CodecError::ForbiddenZeroBitSet(0xE7))
        ));
    }
}
