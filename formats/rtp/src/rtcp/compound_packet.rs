use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireDecodeWith, WireEncode,
    WireInspect, WireInspectWith, WireSchema,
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
#[wire(name = "rtcp_compound_packet", spec = media_standards::RFC3550, syntax = "6.1")]
#[wire_scope(
    common_header,
    doc = "Indexed 4-byte RTCP common header preceding each stacked packet in the datagram."
)]
pub struct RtcpCompoundPacket {
    /// RTCP packet body paired by index with its common header in a compound or reduced-size datagram.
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
            }
        }
        Ok(result)
    }
}

impl WireDecodeWith<RtcpValidationMode> for RtcpCompoundPacket {
    type Error = RtpError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        mode: RtcpValidationMode,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, mode)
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
        Self::decode_with_exact(buf, mode)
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
            let version = data[offset] >> 6;
            let fmt = data[offset] & 0x1f;
            let pt = data[offset + 1];
            let len_words = usize::from(u16::from_be_bytes([data[offset + 2], data[offset + 3]]));
            let packet_bytes = len_words.saturating_add(1).saturating_mul(4);
            if count > 0 {
                out.push(',');
            }
            if version != 2 {
                let _ = write!(out, "v{version}:{pt}");
            } else if pt == 205 || pt == 206 {
                let _ = write!(out, "{pt}/{fmt}");
            } else {
                let _ = write!(out, "{pt}");
            }
            if offset.saturating_add(packet_bytes) > data.len() {
                out.push_str(":trunc");
                break;
            }
            count += 1;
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
            "pt=[201,206/1]"
        );
        assert_eq!(
            RtcpCompoundPacket::summarize_raw_packet_types(&[0x80, 201]),
            "pt=[trunc]"
        );
        assert_eq!(RtcpCompoundPacket::summarize_raw_packet_types(&[]), "pt=[]");
        assert_eq!(
            RtcpCompoundPacket::summarize_raw_packet_types(&[0x00, 201, 0, 1, 0, 0, 0, 1]),
            "pt=[v0:201]"
        );
        // Minimal TWCC header: V=2, P=0, FMT=15, PT=205, length=4 (20 bytes)
        let mut twcc_hdr = vec![0x8f, 205, 0, 4];
        twcc_hdr.resize(20, 0);
        assert_eq!(
            RtcpCompoundPacket::summarize_raw_packet_types(&twcc_hdr),
            "pt=[205/15]"
        );

        // 8-header cap boundary: truncated 8th header must not append ",...".
        let mut seven_rr = Vec::new();
        for _ in 0..7 {
            seven_rr.extend_from_slice(&rr_bytes);
        }
        let mut seven_plus_trunc = seven_rr.clone();
        seven_plus_trunc.extend_from_slice(&[0x80, 201, 0, 1, 0, 0]);
        assert_eq!(
            RtcpCompoundPacket::summarize_raw_packet_types(&seven_plus_trunc),
            "pt=[201,201,201,201,201,201,201,201:trunc]"
        );
        let mut eight_rr = seven_rr;
        eight_rr.extend_from_slice(&rr_bytes);
        assert_eq!(
            RtcpCompoundPacket::summarize_raw_packet_types(&eight_rr),
            "pt=[201,201,201,201,201,201,201,201]"
        );
        let mut nine_rr = eight_rr;
        nine_rr.extend_from_slice(&rr_bytes);
        assert_eq!(
            RtcpCompoundPacket::summarize_raw_packet_types(&nine_rr),
            "pt=[201,201,201,201,201,201,201,201,...]"
        );
    }

    #[test]
    fn reduced_size_decodes_and_inspects_unaligned_twcc_and_bye_followed_by_rr() {
        use wire_codec::{BitHit, BitPos, NodeId, NodeStatus, SyntaxTree, SyntaxValue};

        let is_descendant_of = |tree: &SyntaxTree, mut id: NodeId, ancestor: NodeId| {
            loop {
                if id == ancestor {
                    return true;
                }
                let Some(parent) = tree.get(id).and_then(|n| n.parent) else {
                    return false;
                };
                id = parent;
            }
        };

        let assert_contiguous_coverage = |tree: &SyntaxTree, raw_len: usize| {
            let total_bits = (raw_len as u64) * 8;
            let expected = [
                ("common_header[0]", 0u64, 32u64),
                ("packet[0]", 32, (raw_len as u64 - 8) * 8),
                (
                    "common_header[1]",
                    (raw_len as u64 - 8) * 8,
                    (raw_len as u64 - 4) * 8,
                ),
                ("packet[1]", (raw_len as u64 - 4) * 8, total_bits),
            ];
            for (path, start_bit, end_bit) in expected {
                let node = tree
                    .find_by_path(path)
                    .unwrap_or_else(|| panic!("missing node {path}"));
                assert_eq!(node.status, NodeStatus::Ok, "unexpected status at {path}");
                let s = (node.span.start.byte as u64) * 8 + node.span.start.bit as u64;
                let e = (node.span.end.byte as u64) * 8 + node.span.end.bit as u64;
                assert_eq!((s, e), (start_bit, end_bit), "span mismatch at {path}");
                assert!(matches!(
                    tree.node_at_bit(BitPos::new((start_bit / 8) as u32, (start_bit % 8) as u8)),
                    BitHit::Node(id) if is_descendant_of(tree, id, node.id)
                ));
                assert!(matches!(
                    tree.node_at_bit(BitPos::new(((end_bit - 1) / 8) as u32, ((end_bit - 1) % 8) as u8)),
                    BitHit::Node(id) if is_descendant_of(tree, id, node.id)
                ));
            }
        };

        let rr_bytes = rr(0x2222_3333).encode_to_bytes().unwrap();

        // Non-4-byte-aligned TWCC (raw 23B -> 1 zero pad byte -> 24B, V=2, P=0, FMT=15, PT=205, length=5) + RR (8B).
        let mut twcc_plus_rr = vec![
            0x8f, 205, 0x00, 0x05, // header: V=2, P=0, FMT=15, PT=205, len=5 (24B)
            0x00, 0x00, 0x00, 0x01, // sender_ssrc
            0x00, 0x00, 0x00, 0x02, // media_ssrc
            0x00, 0x10, // base_seq = 16
            0x00, 0x01, // packet_status_count = 1
            0x00, 0x00, 0x01, // reference_time = 1
            0x07, // feedback_packet_count = 7
            0x20, 0x01, // Run-length chunk: sym=1 (small delta), run=1
            0x04, // 1-byte small delta
            0x00, // internal zero padding to 32-bit word boundary (P=0)
        ];
        twcc_plus_rr.extend_from_slice(&rr_bytes);
        let twcc_raw = Bytes::from(twcc_plus_rr);

        let decoded = RtcpCompoundPacket::decode_exact_with_mode(
            twcc_raw.clone(),
            RtcpValidationMode::ReducedSize,
        )
        .unwrap();
        assert_eq!(decoded.packets().len(), 2);
        let report = RtcpCompoundPacket::inspect_bytes_with(
            twcc_raw.clone(),
            RtcpValidationMode::ReducedSize,
        );
        assert!(report.parsed.is_ok());
        assert_eq!(report.parsed.unwrap().packets().len(), 2);
        assert_contiguous_coverage(&report.tree, twcc_raw.len());
        assert_eq!(
            report
                .tree
                .find_by_path("common_header[0].flags.padding")
                .unwrap()
                .value,
            SyntaxValue::Bool(false)
        );
        assert_eq!(
            report
                .tree
                .find_by_path("packet[1].body.sender_ssrc")
                .unwrap()
                .value,
            SyntaxValue::UInt(0x2222_3333)
        );

        // Non-4-byte-aligned BYE with reason="hi" (raw 11B -> 1 zero pad byte -> 12B, P=0) + RR (8B).
        let mut bye_plus_rr = vec![
            0x81, 203, 0x00, 0x02, // header: V=2, P=0, SC=1, PT=203, len=2 (12B)
            0x00, 0x00, 0x00, 0x01, // ssrc
            0x02, b'h', b'i', 0x00, // reason_len=2, "hi", zero pad byte (P=0)
        ];
        bye_plus_rr.extend_from_slice(&rr_bytes);
        let bye_raw = Bytes::from(bye_plus_rr);

        let decoded = RtcpCompoundPacket::decode_exact_with_mode(
            bye_raw.clone(),
            RtcpValidationMode::ReducedSize,
        )
        .unwrap();
        assert_eq!(decoded.packets().len(), 2);
        let report = RtcpCompoundPacket::inspect_bytes_with(
            bye_raw.clone(),
            RtcpValidationMode::ReducedSize,
        );
        assert!(report.parsed.is_ok());
        assert_eq!(report.parsed.unwrap().packets().len(), 2);
        assert_contiguous_coverage(&report.tree, bye_raw.len());
        let leave_reason = report
            .tree
            .find_by_path("packet[0].body.leave_reason")
            .unwrap();
        assert_eq!(
            leave_reason.value,
            SyntaxValue::BytesRange { start: 9, len: 2 }
        );
        assert_eq!(&bye_raw[9..11], b"hi");
        assert_eq!(
            report
                .tree
                .find_by_path("packet[1].body.sender_ssrc")
                .unwrap()
                .value,
            SyntaxValue::UInt(0x2222_3333)
        );
    }

    #[test]
    fn compound_and_reduced_inspect_failures_preserve_parsed_prefixes() {
        use wire_codec::NodeStatus;

        let assert_first_ok = |tree: &wire_codec::SyntaxTree| {
            for path in ["common_header[0]", "packet[0]"] {
                let node = tree
                    .find_by_path(path)
                    .unwrap_or_else(|| panic!("missing {path}"));
                assert_eq!(node.status, NodeStatus::Ok, "unexpected status at {path}");
            }
        };

        // Compound mode rejects RR(1) + SDES(cname(2)) on decode and inspect, retaining all 4 nodes.
        let mut mismatched = rr(1).encode_to_bytes().unwrap().to_vec();
        mismatched.extend_from_slice(&cname(2).encode_to_bytes().unwrap());
        let mismatched = Bytes::from(mismatched);
        assert!(matches!(
            RtcpCompoundPacket::decode_exact(mismatched.clone()),
            Err(RtpError::MissingCnameInRtcpCompound)
        ));
        let report = RtcpCompoundPacket::inspect_bytes(mismatched);
        assert!(matches!(
            report.parsed,
            Err(RtpError::MissingCnameInRtcpCompound)
        ));
        assert_first_ok(&report.tree);
        for path in ["common_header[1]", "packet[1]"] {
            assert!(report.tree.find_by_path(path).is_some(), "missing {path}");
        }

        // Standalone RR in Compound mode retains parsed prefix.
        let standalone_rr = rr(1).encode_to_bytes().unwrap();
        let report = RtcpCompoundPacket::inspect_bytes(standalone_rr.clone());
        assert!(matches!(
            report.parsed,
            Err(RtpError::MissingCnameInRtcpCompound)
        ));
        assert_first_ok(&report.tree);

        // PLI + RR in Compound mode retains both parsed subtrees.
        let mut pli_rr = pli().encode_to_bytes().unwrap().to_vec();
        pli_rr.extend_from_slice(&standalone_rr);
        let report = RtcpCompoundPacket::inspect_bytes(Bytes::from(pli_rr));
        assert!(matches!(
            report.parsed,
            Err(RtpError::BadFirstPacketInRtcpCompound)
        ));
        assert_first_ok(&report.tree);
        assert!(report.tree.find_by_path("packet[1]").is_some());

        // Non-final wire P=1 in ReducedSize mode fails identically and retains first packet subtree.
        let mut bad_padding = vec![0xa0, 201, 0, 2, 0, 0, 0, 1, 0, 0, 0, 4];
        bad_padding.extend_from_slice(&rr(2).encode_to_bytes().unwrap());
        let bad_padding = Bytes::from(bad_padding);
        let dec_err = RtcpCompoundPacket::decode_exact_with_mode(
            bad_padding.clone(),
            RtcpValidationMode::ReducedSize,
        )
        .unwrap_err();
        let report =
            RtcpCompoundPacket::inspect_bytes_with(bad_padding, RtcpValidationMode::ReducedSize);
        assert!(matches!(dec_err, RtpError::UnexpectedRtcpPadding));
        assert!(matches!(
            report.parsed,
            Err(RtpError::UnexpectedRtcpPadding)
        ));
        assert_first_ok(&report.tree);

        // Truncated second packet in ReducedSize mode retains the first packet subtree and marks truncation.
        let mut trunc_second = standalone_rr.to_vec();
        trunc_second.extend_from_slice(&[0x80, 201, 0, 1, 0, 0]);
        let trunc_second = Bytes::from(trunc_second);
        let dec_err = RtcpCompoundPacket::decode_exact_with_mode(
            trunc_second.clone(),
            RtcpValidationMode::ReducedSize,
        )
        .unwrap_err();
        let report =
            RtcpCompoundPacket::inspect_bytes_with(trunc_second, RtcpValidationMode::ReducedSize);
        assert!(matches!(dec_err, RtpError::Wire(_)));
        assert!(matches!(report.parsed, Err(RtpError::Wire(_))));
        assert_first_ok(&report.tree);
        assert!(
            report
                .tree
                .nodes
                .iter()
                .any(|n| n.status == NodeStatus::Truncated),
            "expected a Truncated node in syntax tree"
        );
        assert!(
            !report.tree.diagnostics.is_empty(),
            "expected diagnostics for truncated second packet"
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
