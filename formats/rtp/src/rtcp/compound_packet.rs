use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireFrame,
    WireInspect, WireInspectWith, WireSchema,
};

use crate::errors::{RtpError, RtpResult};

use super::{RtcpPacket, RtcpPacketSizeTrait, RtcpPacketTrait, common_header::RtcpCommonHeader};

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "rtcp_compound_packet")]
#[wire_scope(common_header)]
pub struct RtcpCompoundPacket {
    #[wire(rename = "packet")]
    packets: Vec<RtcpPacket>,
}

impl WireInspect for RtcpCompoundPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut packets = Vec::new();
        let mut idx = 0usize;
        while cursor.has_remaining() {
            let header =
                cursor.scope_indexed(f.common_header, idx as u32, RtcpCommonHeader::decode_wire)?;
            let packet = cursor.scope_indexed(f.packets, idx as u32, |c| {
                RtcpPacket::decode_wire_with(c, header)
            })?;
            if header.padding && cursor.has_remaining() {
                return Err(RtpError::UnexpectedRtcpPadding);
            }
            packets.push(packet);
            idx += 1;
        }
        let result = Self { packets };
        if result.is_reduced_feedback() {
            return Ok(result);
        }
        result.validate_compound()?;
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
pub struct RtcpCompoundPacketBuilder(Vec<RtcpPacket>);

impl RtcpCompoundPacketBuilder {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn packet(mut self, packet: RtcpPacket) -> Self {
        self.0.push(packet);
        self
    }

    pub fn packets(mut self, packets: Vec<RtcpPacket>) -> Self {
        self.0.extend(packets);
        self
    }

    /// RFC 3550 compound reports start with SR/RR and carry the sender's CNAME.
    pub fn build(mut self) -> RtpResult<RtcpCompoundPacket> {
        self.0.sort_by_key(|packet| match packet {
            RtcpPacket::SenderReport(_) | RtcpPacket::ReceiverReport(_) => 0,
            RtcpPacket::SourceDescription(sdes) if sdes.get_cname().is_some() => 1,
            _ => 2,
        });
        let compound = RtcpCompoundPacket { packets: self.0 };
        compound.validate_compound()?;
        compound.validate_packets()?;
        Ok(compound)
    }

    /// RFC 5506 feedback, when the session allows reduced-size RTCP.
    pub fn build_reduced(self) -> RtpResult<RtcpCompoundPacket> {
        let compound = RtcpCompoundPacket { packets: self.0 };
        if !compound.is_reduced_feedback() {
            return Err(RtpError::InvalidReducedFeedback);
        }
        compound.validate_packets()?;
        Ok(compound)
    }
}

impl RtcpCompoundPacket {
    pub fn builder() -> RtcpCompoundPacketBuilder {
        RtcpCompoundPacketBuilder::new()
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        self.packets.iter().map(RtcpPacket::encoded_len).sum()
    }

    pub fn packets(&self) -> &[RtcpPacket] {
        &self.packets
    }

    fn is_reduced_feedback(&self) -> bool {
        let mut packets = self.packets.as_slice();
        while let [
            RtcpPacket::ReceiverReport(_) | RtcpPacket::SenderReport(_),
            rest @ ..,
        ] = packets
        {
            packets = rest;
        }
        !packets.is_empty()
            && packets.iter().all(|p| {
                matches!(
                    p,
                    RtcpPacket::TransportFeedback(_) | RtcpPacket::PayloadFeedback(_)
                )
            })
    }

    fn validate_compound(&self) -> RtpResult<()> {
        let ssrc = match self.packets.first() {
            None => return Err(RtpError::EmptyRtcpCompoundPacket),
            Some(RtcpPacket::SenderReport(sr)) => sr.sender_ssrc,
            Some(RtcpPacket::ReceiverReport(rr)) => rr.sender_ssrc,
            _ => return Err(RtpError::BadFirstPacketInRtcpCompound),
        };
        if !self.packets.iter().any(|p| {
            matches!(p, RtcpPacket::SourceDescription(sdes)
            if sdes.get_cname_of(ssrc).is_some_and(|name| !name.is_empty()))
        }) {
            return Err(RtpError::MissingCnameInRtcpCompound);
        }
        Ok(())
    }

    fn validate_packets(&self) -> RtpResult<()> {
        for (idx, packet) in self.packets.iter().enumerate() {
            match packet {
                RtcpPacket::Bye(bye) => bye.validate()?,
                RtcpPacket::TransportFeedback(feedback) | RtcpPacket::PayloadFeedback(feedback) => {
                    feedback.validate()?
                }
                _ => {}
            }
            let length = RtcpCommonHeader::checked_length(packet.raw_encoded_len())?;
            let header = packet.get_header();
            if header.padding && idx + 1 < self.packets.len() {
                return Err(RtpError::UnexpectedRtcpPadding);
            }
            if header.payload_type != packet.payload_type() || header.length != length {
                return Err(RtpError::WrongPayloadType(
                    "RTCP header does not match body".into(),
                ));
            }
            header.validate()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtcp::{
        feedback::{RtcpFeedbackPacket, RtcpPliPacket},
        receiver_report::RtcpReceiverReport,
        report_block::ReportBlock,
        sdes::RtcpSourceDescriptionPacket,
        sender_report::RtcpSenderReport,
    };
    use tokio_util::bytes::Bytes;

    fn rr(ssrc: u32) -> RtcpPacket {
        RtcpPacket::ReceiverReport(RtcpReceiverReport::builder().ssrc(ssrc).build())
    }

    fn cname(ssrc: u32) -> RtcpPacket {
        RtcpPacket::SourceDescription(
            RtcpSourceDescriptionPacket::builder()
                .cname(ssrc, format!("sender-{ssrc}"))
                .unwrap()
                .build()
                .unwrap(),
        )
    }

    fn pli() -> RtcpPacket {
        RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(RtcpPliPacket::new(1, 2)))
    }

    #[test]
    fn compound_preserves_report_and_cname_order() {
        let sr = RtcpPacket::SenderReport(RtcpSenderReport::builder().ssrc(2).build());
        let compound = RtcpCompoundPacket::builder()
            .packets(vec![pli(), cname(2), rr(1), sr, cname(1), rr(3)])
            .build()
            .unwrap();
        let decoded =
            RtcpCompoundPacket::decode_from_bytes(compound.encode_to_bytes().unwrap()).unwrap();
        let packets = decoded.packets();
        assert_eq!(
            packets[..3]
                .iter()
                .filter_map(RtcpPacketTrait::sender_ssrc)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(
            matches!(&packets[3], RtcpPacket::SourceDescription(s) if s.get_cname_of(2).is_some())
        );
        assert!(
            matches!(&packets[4], RtcpPacket::SourceDescription(s) if s.get_cname_of(1).is_some())
        );
        assert!(matches!(&packets[5], RtcpPacket::PayloadFeedback(_)));
    }

    #[test]
    fn reduced_feedback_and_regular_reports_have_distinct_requirements() {
        assert!(RtcpCompoundPacket::builder().build().is_err());
        assert!(RtcpCompoundPacket::builder().packet(pli()).build().is_err());
        assert!(
            RtcpCompoundPacket::builder()
                .packet(rr(1))
                .packet(cname(2))
                .build()
                .is_err()
        );
        assert!(
            RtcpCompoundPacket::builder()
                .packet(rr(1))
                .build_reduced()
                .is_err()
        );
        assert!(
            RtcpCompoundPacket::builder()
                .packet(pli())
                .packet(rr(1))
                .build_reduced()
                .is_err()
        );
        for packets in [vec![pli()], vec![rr(1), pli()]] {
            let reduced = RtcpCompoundPacket::builder()
                .packets(packets)
                .build_reduced()
                .unwrap();
            assert!(
                RtcpCompoundPacket::decode_from_bytes(reduced.encode_to_bytes().unwrap()).is_ok()
            );
        }
    }

    #[test]
    fn report_counts_and_aligned_length_are_checked_before_writing() {
        let blocks = vec![ReportBlock::default(); 31];
        assert!(
            RtcpReceiverReport::builder()
                .report_blocks(blocks.clone())
                .unwrap()
                .report_block(ReportBlock::default())
                .is_err()
        );
        assert!(
            RtcpSenderReport::builder()
                .report_block(ReportBlock::default())
                .unwrap()
                .report_blocks(blocks.clone())
                .is_err()
        );
        let rr = RtcpReceiverReport::builder()
            .report_blocks(blocks)
            .unwrap()
            .build();
        assert_eq!(rr.get_header().count, 31);
        let max = (usize::from(u16::MAX) + 1) * 4 - 8;
        let extension = Bytes::from(vec![0; max + 1]);
        assert!(
            RtcpReceiverReport::builder()
                .extension(extension.clone())
                .is_err()
        );
        let rr = RtcpReceiverReport::builder()
            .extension(extension.slice(..max - 1))
            .unwrap()
            .build();
        assert_eq!(rr.get_header().length, u16::MAX);
        assert!(
            RtcpSenderReport::builder()
                .extension(extension.slice(..max - 20))
                .unwrap()
                .report_block(ReportBlock::default())
                .is_err()
        );
    }
}
