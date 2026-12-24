use mtap::{Mtap16Format, Mtap24Format};
use stap::{StapAFormat, StapBFormat};
use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecodeWith, WireEncode, WireInspect,
    WireInspectWith, WireSchema,
};

use super::errors::RtpH264Error;

pub mod mtap;
pub mod stap;

// @see: RFC 6184 5.2. Payload Structures
#[repr(u8)]
#[derive(Debug, Clone, Copy)]
pub enum AggregationPacketType {
    STAPA = 24,  // Single-Time Aggregation Packet type A
    STAPB = 25,  // Single-Time Aggregation Packet type B
    MTAP16 = 26, // Multi-Time Aggregation Packet (MTAP) with 16-bit offset
    MTAP24 = 27, // Multi-Time Aggregation Packet (MTAP) with 24-bit offset
}

impl From<AggregationPacketType> for u8 {
    fn from(value: AggregationPacketType) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for AggregationPacketType {
    type Error = RtpH264Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value & 0x1F {
            24 => Ok(Self::STAPA),
            25 => Ok(Self::STAPB),
            26 => Ok(Self::MTAP16),
            27 => Ok(Self::MTAP24),
            v => Err(RtpH264Error::InvalidH264PacketType(v)),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AggregatedHeader {
    pub forbidden_zero_bit: bool,
    pub nal_ref_idc: u8,                       // 2 bits
    pub aggregate_type: AggregationPacketType, // 5 bits
}

impl AggregatedHeader {
    pub const LEN: usize = 1;
}

impl TryFrom<u8> for AggregatedHeader {
    type Error = RtpH264Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        let forbidden_zero_bit = ((value >> 7) & 0b1) == 0b1;
        assert!(!forbidden_zero_bit);
        let nal_ref_idc = (value >> 5) & 0b11;
        let agg_type = value & 0b1_1111;
        Ok(Self {
            forbidden_zero_bit,
            nal_ref_idc,
            aggregate_type: agg_type.try_into()?,
        })
    }
}

impl From<AggregatedHeader> for u8 {
    fn from(value: AggregatedHeader) -> Self {
        assert!(!value.forbidden_zero_bit);
        (value.nal_ref_idc << 5) | u8::from(value.aggregate_type)
    }
}

#[derive(Debug)]
pub enum AggregatedPayload {
    StapA(StapAFormat),
    StapB(StapBFormat),
    Mtap16(Mtap16Format),
    Mtap24(Mtap24Format),
}

#[derive(Debug, WireSchema)]
#[wire(name = "rtp_h264_aggregation_nal_units", spec = media_standards::RFC6184, syntax = "5.7")]
#[wire_scope(
    stap_a,
    doc = "Single-Time Aggregation Packet type A body (NAL type 24) carrying same-timestamp NAL units without DON."
)]
#[wire_scope(
    stap_b,
    doc = "Single-Time Aggregation Packet type B body (NAL type 25) carrying same-timestamp NAL units with a leading DON."
)]
#[wire_scope(
    mtap16,
    doc = "Multi-Time Aggregation Packet body (NAL type 26) carrying NAL units with DON deltas and 16-bit timestamp offsets."
)]
#[wire_scope(
    mtap24,
    doc = "Multi-Time Aggregation Packet body (NAL type 27) carrying NAL units with DON deltas and 24-bit timestamp offsets."
)]
pub struct AggregationNalUnits {
    #[wire(skip)]
    pub header: AggregatedHeader,
    #[wire(skip)]
    pub payload: AggregatedPayload,
}

impl AggregationNalUnits {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        AggregatedHeader::LEN
            + match &self.payload {
                AggregatedPayload::StapA(packet) => packet.encoded_len(),
                AggregatedPayload::StapB(packet) => packet.encoded_len(),
                AggregatedPayload::Mtap16(packet) => packet.encoded_len(),
                AggregatedPayload::Mtap24(packet) => packet.encoded_len(),
            }
    }
}

impl WireInspectWith<AggregatedHeader> for AggregationNalUnits {
    type Error = RtpH264Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: AggregatedHeader,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let payload = match header.aggregate_type {
            AggregationPacketType::STAPA => {
                AggregatedPayload::StapA(cursor.scope(f.stap_a, StapAFormat::decode_wire)?)
            }
            AggregationPacketType::STAPB => {
                AggregatedPayload::StapB(cursor.scope(f.stap_b, StapBFormat::decode_wire)?)
            }
            AggregationPacketType::MTAP16 => {
                AggregatedPayload::Mtap16(cursor.scope(f.mtap16, Mtap16Format::decode_wire)?)
            }
            AggregationPacketType::MTAP24 => {
                AggregatedPayload::Mtap24(cursor.scope(f.mtap24, Mtap24Format::decode_wire)?)
            }
        };
        Ok(Self { header, payload })
    }
}

impl WireDecodeWith<AggregatedHeader> for AggregationNalUnits {
    type Error = RtpH264Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: AggregatedHeader,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl WireEncode for AggregationNalUnits {
    type Error = RtpH264Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(self.header.into());
        match &self.payload {
            AggregatedPayload::StapA(packet) => packet.encode(writer),
            AggregatedPayload::StapB(packet) => packet.encode(writer),
            AggregatedPayload::Mtap16(packet) => packet.encode(writer),
            AggregatedPayload::Mtap24(packet) => packet.encode(writer),
        }
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
