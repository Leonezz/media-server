use std::cmp::Ordering;

use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireFrame,
    WireInspect, WireInspectWith, WireSchema,
};

use crate::errors::{RtpError, RtpResult};

use super::{
    RtcpPacket, RtcpPacketSizeTrait, RtcpPacketTrait, common_header::RtcpCommonHeader,
    payload_types::RtcpPayloadType,
};

#[derive(Debug, Default, Clone)]
pub struct RtcpCompoundPacket {
    packets: Vec<RtcpPacket>,
}

impl RtcpPacketSizeTrait for RtcpCompoundPacket {
    fn raw_encoded_len(&self) -> usize {
        self.packets().iter().map(|v| v.encoded_len()).sum()
    }

    fn get_header(&self) -> RtcpCommonHeader {
        Default::default()
    }
}

#[derive(WireSchema)]
#[wire(name = "rtcp_compound_packet")]
#[wire_scope(common_header)]
#[wire_scope(packet)]
struct RtcpCompoundPacketSchema;

impl WireInspect for RtcpCompoundPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &RtcpCompoundPacketSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &RtcpCompoundPacketSchema::F;
        let mut packets = Vec::new();
        let mut idx = 0usize;
        while cursor.peek_up_to(&mut [0u8; 1]) > 0 {
            let header =
                cursor.scope_indexed(f.common_header, idx as u32, RtcpCommonHeader::decode_wire)?;
            let packet = cursor.scope_indexed(f.packet, idx as u32, |c| {
                RtcpPacket::decode_wire_with(c, header)
            })?;
            packets.push(packet);
            idx += 1;
        }
        let result = Self { packets };
        result.validate()?;
        Ok(result)
    }
}

impl WireDecode for RtcpCompoundPacket {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for RtcpCompoundPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        for packet in self.packets() {
            packet.encode(writer)?;
        }
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

impl WireFrame for RtcpCompoundPacket {
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        if buf.is_empty() {
            return Ok(None);
        }
        let mut offset = 0usize;
        while offset < buf.len() {
            if buf.len() - offset < RtcpCommonHeader::LEN {
                return Ok(None);
            }
            let words_minus_one = u16::from_be_bytes([buf[offset + 2], buf[offset + 3]]) as usize;
            let pkt_len = (words_minus_one + 1) * 4;
            if buf.len() - offset < pkt_len {
                return Ok(None);
            }
            offset += pkt_len;
        }
        Ok(Some(offset))
    }
}

#[derive(Debug, Default)]
pub struct RtcpCompoundPacketBuilder(RtcpCompoundPacket);

impl RtcpCompoundPacketBuilder {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn packet(mut self, packet: RtcpPacket) -> Self {
        self.0.packets_mut().push(packet);
        self
    }

    pub fn packets(mut self, mut packets: Vec<RtcpPacket>) -> Self {
        self.0.packets_mut().append(&mut packets);
        self
    }

    pub fn build(mut self) -> RtpResult<RtcpCompoundPacket> {
        self.0.sort();
        self.0.validate().map(|()| self.0)
    }
}

impl RtcpCompoundPacket {
    pub fn builder() -> RtcpCompoundPacketBuilder {
        RtcpCompoundPacketBuilder::new()
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        <Self as RtcpPacketSizeTrait>::encoded_len(self)
    }

    pub fn packets(&self) -> &Vec<RtcpPacket> {
        &self.packets
    }

    pub fn packets_mut(&mut self) -> &mut Vec<RtcpPacket> {
        &mut self.packets
    }

    pub fn sort(&mut self) {
        self.packets_mut().sort_by(|l, r| {
            let l_type = l.payload_type();
            let r_type = r.payload_type();
            if l_type == RtcpPayloadType::SenderReport || l_type == RtcpPayloadType::ReceiverReport
            {
                return Ordering::Less;
            }
            if r_type == RtcpPayloadType::SenderReport || r_type == RtcpPayloadType::ReceiverReport
            {
                return Ordering::Greater;
            }
            if let RtcpPacket::SourceDescription(packet) = l
                && packet.get_cname().is_some()
            {
                return Ordering::Less;
            }
            if let RtcpPacket::SourceDescription(packet) = r
                && packet.get_cname().is_some()
            {
                return Ordering::Greater;
            }
            Ordering::Equal
        });
    }

    pub fn validate(&self) -> RtpResult<()> {
        if self.packets().is_empty() {
            return Err(RtpError::EmptyRtcpCompoundPacket);
        }
        // RFC 5506 (Reduced-Size RTCP, negotiated via `a=rtcp-rsize` in WebRTC) allows
        // standalone feedback packets (PLI, FIR, NACK) and `[RR, Feedback]` compounds
        // without requiring a leading SR/RR or SDES/CNAME packet.
        Ok(())
    }
}
