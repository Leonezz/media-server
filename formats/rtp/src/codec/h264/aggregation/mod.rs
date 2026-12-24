use codec_h264::{nalu::NalUnit, nalu_header::NaluHeader};
use mtap::{Mtap16Format, Mtap24Format};
use stap::{StapAFormat, StapBFormat};
use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, FieldSpec, ScopeSpec, StructSchema, WireCodecError,
    WireDecodeWith, WireEncode, WireInspect, WireInspectWith, WireSchema,
};

use super::errors::{RtpH264Error, RtpH264Result};
use crate::errors::RtpError;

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
        if forbidden_zero_bit {
            return Err(codec_h264::errors::H264CodecError::ForbiddenZeroBitSet(value).into());
        }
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
        (u8::from(value.forbidden_zero_bit) << 7)
            | (value.nal_ref_idc << 5)
            | u8::from(value.aggregate_type)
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
        writer.transaction(|writer| {
            writer.write_u8(self.header.into());
            match &self.payload {
                AggregatedPayload::StapA(packet) => packet.encode(writer),
                AggregatedPayload::StapB(packet) => packet.encode(writer),
                AggregatedPayload::Mtap16(packet) => packet.encode(writer),
                AggregatedPayload::Mtap24(packet) => packet.encode(writer),
            }
        })
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

// RFC 6184 §5.7. Each packet contains at least one aggregation unit. The
// length counts the NAL header and EBSP, never the MTAP timing fields.
fn read_units<C: ByteCursor, T>(
    cursor: &mut C,
    entry: ScopeSpec,
    size: FieldSpec,
    read: impl Fn(&mut C, usize) -> RtpH264Result<T>,
) -> RtpH264Result<Vec<T>> {
    let mut units = Vec::new();
    loop {
        let unit = cursor.scope_indexed(entry, units.len() as u32, |c| {
            let body_len = c.try_map_u16_be(size, |n| {
                usize::from(n)
                    .checked_sub(NalUnit::HEADER_LEN)
                    .ok_or_else(|| {
                        RtpError::payload_field(
                            "h264.nal_size",
                            n,
                            NalUnit::HEADER_LEN,
                            usize::from(u16::MAX),
                        )
                    })
            })?;
            read(c, body_len)
        })?;
        units.push(unit);
        if !cursor.has_remaining() {
            return Ok(units);
        }
    }
}

fn read_nal(
    c: &mut impl ByteCursor,
    header: FieldSpec,
    body: FieldSpec,
    body_len: usize,
) -> RtpH264Result<NalUnit> {
    let header = NaluHeader::try_from(c.u8(header)?)?;
    Ok(NalUnit::new(header, c.bytes(body, body_len)?))
}

fn write_units<T>(
    writer: &mut ByteWriter<'_>,
    don: Option<u16>,
    units: &[T],
    nal: impl Fn(&T) -> &NalUnit,
    write_timing: impl Fn(&mut ByteWriter<'_>, &T) -> RtpH264Result<()>,
) -> RtpH264Result<()> {
    if units.is_empty() {
        return Err(RtpError::EmptyPayload.into());
    }
    writer.transaction(|w| {
        if let Some(don) = don {
            w.write_u16_be(don);
        }
        for unit in units {
            let nal = nal(unit);
            let len = nal.encoded_len();
            let size = u16::try_from(len).map_err(|_| WireCodecError::LengthOverflow {
                value: len,
                max: usize::from(u16::MAX),
            })?;
            w.write_u16_be(size);
            write_timing(w, unit)?;
            nal.encode(w)?;
        }
        Ok(())
    })
}
