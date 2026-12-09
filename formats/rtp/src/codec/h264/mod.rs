pub mod aggregation;
pub mod errors;
pub mod fragmented;
pub mod packet;
pub mod paramters;
pub mod single_nalu;
pub(crate) mod util;

use aggregation::AggregationNalUnits;
use errors::RtpH264Error;
use fragmented::{FragmentedUnit, FuIndicator};
use single_nalu::SingleNalUnit;
use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::codec::h264::{aggregation::AggregatedHeader, fragmented::FUHeader};

#[derive(Debug, Clone, Copy)]
pub enum PayloadStructureType {
    SingleNALUPacket(u8),
    AggregationPacket(AggregatedHeader),
    FragmentationUnit(FuIndicator),
}

impl From<PayloadStructureType> for u8 {
    fn from(value: PayloadStructureType) -> Self {
        match value {
            PayloadStructureType::SingleNALUPacket(v) => v,
            PayloadStructureType::AggregationPacket(v) => v.into(),
            PayloadStructureType::FragmentationUnit(v) => v.into(),
        }
    }
}

impl TryFrom<u8> for PayloadStructureType {
    type Error = RtpH264Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value & 0x1F {
            v if (1..=23).contains(&v) => Ok(Self::SingleNALUPacket(value)),
            v if (24..=27).contains(&v) => {
                Ok(Self::AggregationPacket(AggregatedHeader::try_from(value)?))
            }
            v if v == 28 || v == 29 => Ok(Self::FragmentationUnit(value.try_into()?)),
            _ => Err(RtpH264Error::InvalidH264PacketType(value)),
        }
    }
}

#[derive(Debug)]
pub enum RtpH264NalUnit {
    SingleNalu(SingleNalUnit),
    Aggregated(AggregationNalUnits),
    Fragmented(FragmentedUnit),
}

impl RtpH264NalUnit {
    pub fn first_byte(&self) -> u8 {
        match self {
            Self::SingleNalu(nalu) => nalu.0.header.into(),
            Self::Aggregated(nalu) => nalu.header.into(),
            Self::Fragmented(nalu) => match nalu {
                FragmentedUnit::FuA(packet) => packet.indicator.into(),
                FragmentedUnit::FuB(packet) => packet.indicator.into(),
            },
        }
    }

    pub fn is_fragmented(&self) -> bool {
        matches!(self, Self::Fragmented(_))
    }

    pub fn fu_header(&self) -> Option<FUHeader> {
        match self {
            Self::Fragmented(f) => match f {
                FragmentedUnit::FuA(fa) => Some(fa.fu_header),
                FragmentedUnit::FuB(fb) => Some(fb.fu_header),
            },
            _ => None,
        }
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        match self {
            Self::SingleNalu(packet) => packet.encoded_len(),
            Self::Aggregated(packet) => packet.encoded_len(),
            Self::Fragmented(packet) => packet.encoded_len(),
        }
    }
}

#[derive(WireSchema)]
#[wire(name = "rtp_h264_nal_unit")]
#[wire_transient(first_byte)]
#[wire_scope(single_nalu)]
#[wire_scope(aggregated)]
#[wire_scope(fragmented)]
struct RtpH264NalUnitSchema;

impl WireInspect for RtpH264NalUnit {
    type Error = RtpH264Error;
    const SCHEMA: &'static StructSchema = &RtpH264NalUnitSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &RtpH264NalUnitSchema::F;
        let first_byte = cursor.u8(f.first_byte)?;
        let payload_structure: PayloadStructureType = first_byte.try_into()?;
        match payload_structure {
            PayloadStructureType::SingleNALUPacket(header) => {
                Ok(Self::SingleNalu(cursor.scope(f.single_nalu, |c| {
                    SingleNalUnit::decode_wire_with(c, header)
                })?))
            }
            PayloadStructureType::AggregationPacket(header) => {
                Ok(Self::Aggregated(cursor.scope(f.aggregated, |c| {
                    AggregationNalUnits::decode_wire_with(c, header)
                })?))
            }
            PayloadStructureType::FragmentationUnit(header) => {
                Ok(Self::Fragmented(cursor.scope(f.fragmented, |c| {
                    FragmentedUnit::decode_wire_with(c, header)
                })?))
            }
        }
    }
}

impl WireDecode for RtpH264NalUnit {
    type Error = RtpH264Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for RtpH264NalUnit {
    type Error = RtpH264Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::SingleNalu(packet) => packet.encode(writer),
            Self::Aggregated(packet) => packet.encode(writer),
            Self::Fragmented(packet) => packet.encode(writer),
        }
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
