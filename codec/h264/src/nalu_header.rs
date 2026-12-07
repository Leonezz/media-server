use tokio_util::bytes::Buf;
use utils::traits::fixed_packet::FixedPacket;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::{
    errors::H264CodecError,
    nalu_type::{H264_NALU_TYPE_U8_MASK, NALUType},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NaluHeader {
    /// 1 bit (`forbidden_zero_bit`, must be 0)
    pub forbidden_zero_bit: bool,
    /// 2 bits (`nal_ref_idc`)
    pub nal_ref_idc: u8,
    /// 5 bits (`nal_unit_type`)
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
        let forbidden_zero_bit = ((value >> 7) & 0b1) == 0b1;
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

impl WireDecode for NaluHeader {
    type Error = H264CodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        reader.read_u8()?.try_into()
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

impl FixedPacket for NaluHeader {
    #[inline]
    fn bytes_count() -> usize {
        1
    }
}
