use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::errors::{RtpError, RtpResult};

use super::{RtcpPacket, RtcpPacketSizeTrait, RtcpPacketTrait, common_header::RtcpCommonHeader};

/// RTCP packet framing validation policy.
///
/// - [`Self::Compound`]: strict RFC 3550 compound RTCP (starts with SR/RR and carries matching SDES CNAME).
/// - [`Self::ReducedSize`]: RFC 5506 reduced-size RTCP negotiated via `a=rtcp-rsize` (permits standalone RR/SR/feedback without SDES CNAME).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RtcpValidationMode {
    #[default]
    Compound,
    ReducedSize,
}

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "rtcp_compound_packet")]
#[wire_scope(common_header)]
pub struct RtcpCompoundPacket {
    #[wire(rename = "packet")]
    packets: Vec<RtcpPacket>,
}

impl WireInspectWith<RtcpValidationMode> for RtcpCompoundPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        mode: RtcpValidationMode,
    ) -> Result<Self, Self::Error> {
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
        match mode {
            RtcpValidationMode::Compound => result.validate_compound()?,
            RtcpValidationMode::ReducedSize => {
                if result.packets.is_empty() {
                    return Err(RtpError::EmptyRtcpCompoundPacket);
                }
                result.validate_packets()?;
            }
        }
        Ok(result)
    }
}

impl WireInspect for RtcpCompoundPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Self::decode_wire_with(cursor, RtcpValidationMode::Compound)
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

    /// RFC 5506 reduced-size RTCP packet, when the session negotiated `a=rtcp-rsize`.
    pub fn build_reduced(self) -> RtpResult<RtcpCompoundPacket> {
        let compound = RtcpCompoundPacket { packets: self.0 };
        if compound.packets.is_empty() {
            return Err(RtpError::EmptyRtcpCompoundPacket);
        }
        compound.validate_packets()?;
        Ok(compound)
    }
}

impl RtcpCompoundPacket {
    pub fn builder() -> RtcpCompoundPacketBuilder {
        RtcpCompoundPacketBuilder::new()
    }

    pub fn decode_exact_with_mode<B: Buf + Clone>(
        buf: B,
        mode: RtcpValidationMode,
    ) -> RtpResult<Self> {
        let mut reader = ByteReader::new(buf);
        let packet = Self::decode_wire_with(&mut reader, mode)?;
        if reader.has_remaining() {
            return Err(RtpError::RtcpPacketTooLong);
        }
        Ok(packet)
    }

    /// Bounded, privacy-safe summary of raw RTCP packet type bytes (capped at 8 headers).
    pub fn summarize_raw_packet_types(data: &[u8]) -> String {
        use std::fmt::Write;
        const MAX_HEADERS: usize = 8;
        let mut out = String::from("pt=[");
        let mut offset = 0usize;
        let mut count = 0usize;
        while offset < data.len() && count < MAX_HEADERS {
            if offset + 4 > data.len() {
                if count > 0 {
                    out.push(',');
                }
                out.push_str("trunc");
                break;
            }
            let pt = data[offset + 1];
            let len_words = usize::from(u16::from_be_bytes([data[offset + 2], data[offset + 3]]));
            let packet_bytes = len_words.saturating_add(1).saturating_mul(4);
            if count > 0 {
                out.push(',');
            }
            let _ = write!(out, "{pt}");
            count += 1;
            if offset.saturating_add(packet_bytes) > data.len() {
                out.push_str(":trunc");
                break;
            }
            offset += packet_bytes;
        }
        if offset < data.len() && count == MAX_HEADERS {
            out.push_str(",...");
        }
        out.push(']');
        out
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        self.packets.iter().map(RtcpPacket::encoded_len).sum()
    }

    pub fn packets(&self) -> &[RtcpPacket] {
        &self.packets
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
            RtcpCompoundPacket::decode_exact(compound.encode_to_bytes().unwrap()).unwrap();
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
    fn reduced_size_and_compound_modes_have_distinct_requirements() {
        let sr = RtcpPacket::SenderReport(RtcpSenderReport::builder().ssrc(2).build());
        assert!(RtcpCompoundPacket::builder().build().is_err());
        assert!(RtcpCompoundPacket::builder().build_reduced().is_err());
        assert!(RtcpCompoundPacket::builder().packet(pli()).build().is_err());
        assert!(RtcpCompoundPacket::builder().packet(rr(1)).build().is_err());
        assert!(
            RtcpCompoundPacket::builder()
                .packet(rr(1))
                .packet(cname(2))
                .build()
                .is_err()
        );
        for packets in [
            vec![pli()],
            vec![rr(1)],
            vec![sr],
            vec![rr(1), pli()],
            vec![pli(), rr(1)],
        ] {
            let reduced = RtcpCompoundPacket::builder()
                .packets(packets)
                .build_reduced()
                .unwrap();
            let raw = reduced.encode_to_bytes().unwrap();
            assert!(matches!(
                RtcpCompoundPacket::decode_exact(raw.clone()),
                Err(RtpError::MissingCnameInRtcpCompound)
                    | Err(RtpError::BadFirstPacketInRtcpCompound)
            ));
            assert!(
                RtcpCompoundPacket::decode_exact_with_mode(raw, RtcpValidationMode::ReducedSize)
                    .is_ok()
            );
        }
        assert!(matches!(
            RtcpCompoundPacket::decode_exact_with_mode(
                Bytes::new(),
                RtcpValidationMode::ReducedSize
            ),
            Err(RtpError::EmptyRtcpCompoundPacket)
        ));
        let padded_rr = [0xa0, 201, 0, 2, 0, 0, 0, 1, 0, 0, 0, 4];
        let mut bad_padding = padded_rr.to_vec();
        bad_padding.extend_from_slice(&rr(2).encode_to_bytes().unwrap());
        assert!(matches!(
            RtcpCompoundPacket::decode_exact_with_mode(
                Bytes::from(bad_padding),
                RtcpValidationMode::ReducedSize
            ),
            Err(RtpError::UnexpectedRtcpPadding)
        ));
        let rr_bytes = rr(1).encode_to_bytes().unwrap();
        assert_eq!(
            RtcpCompoundPacket::summarize_raw_packet_types(&rr_bytes),
            "pt=[201]"
        );
        let mut rr_pli = rr_bytes.to_vec();
        rr_pli.extend_from_slice(&pli().encode_to_bytes().unwrap());
        assert_eq!(
            RtcpCompoundPacket::summarize_raw_packet_types(&rr_pli),
            "pt=[201,206]"
        );
        assert_eq!(
            RtcpCompoundPacket::summarize_raw_packet_types(&[0x80, 201]),
            "pt=[trunc]"
        );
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
