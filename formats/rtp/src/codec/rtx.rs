//! RFC 4588 RTP Retransmission Payload Format (`rtx`) codec and `fmtp` (`apt=`, `rtx-time=`) helpers.

use std::{fmt, str::FromStr};

use bytes::BytesMut;
use wire_codec::{
    ByteReader, ByteWriter, StructSchema, TextCursor, TextFieldError, TextInspect, WireSchema,
};

use crate::{errors::RtpError, header::PayloadType, packet::RtpTrivialPacket};

use super::fmtp_syntax::pairs;

/// `a=fmtp:<rtx-pt> apt=<associated-pt>[;rtx-time=<ms>]` parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "rtx_fmtp", spec = media_standards::RFC4588, syntax = "8.6")]
pub struct RtxFmtp {
    /// Primary payload type associated with this RTX format in the same media section.
    #[wire(domain = Negotiated)]
    pub apt: u8,
    /// Optional sender packet buffer duration in milliseconds (`rtx-time`).
    #[wire(domain = Numeric)]
    pub rtx_time: Option<u32>,
}

impl RtxFmtp {
    pub const fn new(apt: u8) -> Self {
        Self {
            apt,
            rtx_time: None,
        }
    }

    pub const fn with_rtx_time(mut self, rtx_time_ms: u32) -> Self {
        self.rtx_time = Some(rtx_time_ms);
        self
    }
}

impl TextInspect for RtxFmtp {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut apt: Option<u8> = None;
        let mut rtx_time: Option<u32> = None;

        let root = cursor.root_str();
        pairs(cursor, |cursor, pair| {
            if !pair.has_equals {
                return Ok(());
            }
            let invalid = |field, cause| RtpError::RtxFmtp {
                parameter: pair.index,
                source: TextFieldError::invalid(field, root, pair.value).with_integer(cause),
            };
            if pair.key.eq_ignore_ascii_case("apt") {
                apt = Some(cursor.parse_uint_str(f.apt, pair.value, |e| invalid(f.apt, e))?);
            } else if pair.key.eq_ignore_ascii_case("rtx-time") {
                rtx_time = Some(
                    cursor.parse_uint_str(f.rtx_time, pair.value, |e| invalid(f.rtx_time, e))?,
                );
            } else {
                pair.unknown(cursor);
            }
            Ok::<_, RtpError>(())
        })?;

        let apt = apt.ok_or_else(|| RtpError::RtxMissingApt {
            origin: yams_diagnostics::SourceLocation::caller(),
        })?;
        Ok(Self { apt, rtx_time })
    }
}

impl FromStr for RtxFmtp {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl fmt::Display for RtxFmtp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "apt={}", self.apt)?;
        if let Some(ms) = self.rtx_time {
            write!(f, ";rtx-time={}", ms)?;
        }
        Ok(())
    }
}

/// Outcome of unwrapping an incoming RFC 4588 RTX packet.
#[derive(Debug, Clone)]
pub enum RtxUnwrapOutcome {
    /// Valid RFC 4588 retransmission packet restored to the original media SSRC, PT, and OSN.
    Recovered {
        original_seq: u16,
        packet: RtpTrivialPacket,
    },
    /// Empty/padding-only RTX packet (e.g. WebRTC BWE bandwidth probe with `P=1` and 0 media bytes).
    PaddingProbe,
    /// Malformed RTX payload shorter than the mandatory 2-byte OSN header.
    Malformed,
}

/// Encapsulate an original RTP packet into an RFC 4588 §4 RTX packet.
///
/// Prepends the 2-byte big-endian Original Sequence Number (`OSN`) to `orig.payload`,
/// sets `rtx_payload_type`, `rtx_ssrc`, and `rtx_seq`, and clears header extensions so
/// the caller can attach fresh transport-layer extensions (`mid`, `abs-send-time`, `transport-wide-cc`).
pub fn wrap_rtx_packet(
    orig: &RtpTrivialPacket,
    rtx_payload_type: PayloadType,
    rtx_ssrc: u32,
    rtx_seq: u16,
) -> RtpTrivialPacket {
    let mut rtx_payload = BytesMut::with_capacity(2 + orig.payload.len());
    let mut writer = ByteWriter::new(&mut rtx_payload);
    writer.write_u16_be(orig.header.sequence_number);
    writer.write_slice(&orig.payload);

    let mut header = orig.header.clone();
    header.clear_extension();
    header.set_payload_type(rtx_payload_type);
    header.ssrc = rtx_ssrc;
    header.sequence_number = rtx_seq;
    RtpTrivialPacket::new(header, rtx_payload.freeze())
}

/// Decapsulate an incoming RFC 4588 §4 RTX packet back into its original primary RTP packet.
pub fn unwrap_rtx_packet(
    rtx_pkt: &RtpTrivialPacket,
    media_payload_type: u8,
    media_ssrc: u32,
) -> RtxUnwrapOutcome {
    if rtx_pkt.payload.is_empty() {
        return RtxUnwrapOutcome::PaddingProbe;
    }
    let mut reader = ByteReader::from_bytes(rtx_pkt.payload.clone());
    let Ok(original_seq) = reader.read_u16_be() else {
        return RtxUnwrapOutcome::Malformed;
    };
    let orig_payload = reader.read_remaining_bytes();
    if orig_payload.is_empty() {
        return RtxUnwrapOutcome::PaddingProbe;
    }

    let mut header = rtx_pkt.header.clone();
    let Ok(payload_type) = PayloadType::try_from(media_payload_type) else {
        return RtxUnwrapOutcome::Malformed;
    };
    header.set_payload_type(payload_type);
    header.sequence_number = original_seq;
    header.ssrc = media_ssrc;

    RtxUnwrapOutcome::Recovered {
        original_seq,
        packet: RtpTrivialPacket::new(header, orig_payload),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::RtpHeaderBuilder;
    use bytes::Bytes;

    #[test]
    fn test_rtx_fmtp_parse_and_display() {
        let f1: RtxFmtp = "apt=96".parse().unwrap();
        assert_eq!(f1, RtxFmtp::new(96));
        assert_eq!(f1.to_string(), "apt=96");

        let f2: RtxFmtp = "apt=102; rtx-time=3000".parse().unwrap();
        assert_eq!(f2, RtxFmtp::new(102).with_rtx_time(3000));
        assert_eq!(f2.to_string(), "apt=102;rtx-time=3000");

        let raw = "rtx-time=2000;private_extension=PRIVATE_VALUE";
        for error in [
            raw.parse::<RtxFmtp>().unwrap_err(),
            RtxFmtp::inspect_text(raw).parsed.unwrap_err(),
        ] {
            assert!(matches!(error, RtpError::RtxMissingApt { .. }));
            assert!(!format!("{error:?} {error}").contains("PRIVATE_"));
        }
    }

    #[test]
    fn rtx_fmtp_locates_the_failed_value_without_repeating_peer_text() {
        use std::num::ParseIntError;
        use wire_codec::{BitHit, BitPos, NodeStatus};
        use yams_diagnostics::{Diagnostic, DiagnosticReport, find_source};

        for (name, field, value) in [
            ("apt", "apt", "PRIVATE_NUMBER"),
            ("apt", "apt", "256"),
            ("rtx-time", "rtx_time", "4294967296"),
        ] {
            let prefix = format!("\u{2603}\u{2606}={value}; {name} = ");
            let input = format!("{prefix}{value} ; apt=96");
            let report = RtxFmtp::inspect_text(&input);
            let node = report.tree.find_by_path(field).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(
                node.span.byte_range(),
                prefix.len()..prefix.len() + value.len()
            );
            assert_eq!(
                report.tree.node_at_bit(BitPos::from_byte(prefix.len())),
                BitHit::Node(node.id)
            );
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
            assert!(!format!("{:?}", report.tree.diagnostics).contains("PRIVATE_"));
            for error in [
                report.parsed.unwrap_err(),
                input.parse::<RtxFmtp>().unwrap_err(),
            ] {
                assert!(matches!(error, RtpError::RtxFmtp { parameter: 1, .. }));
                let source = find_source::<TextFieldError>(&error).unwrap();
                assert_eq!(
                    (source.field, source.byte_offset, source.bytes),
                    (field, Some(prefix.len()), value.len())
                );
                assert!(find_source::<ParseIntError>(&error).is_some());
                let diagnostic =
                    DiagnosticReport::capture(&error).with_fallback(error.diagnostic().unwrap());
                assert_eq!(diagnostic.code(), "wire.invalid_integer");
                assert!(diagnostic.to_string().contains("parameter=1"));
                assert!(
                    diagnostic
                        .reason()
                        .unwrap()
                        .origin()
                        .unwrap()
                        .file()
                        .ends_with("rtx.rs")
                );
                assert!(!format!("{error} {error:?} {diagnostic}").contains("PRIVATE_"));
            }
        }
    }

    #[test]
    fn rtx_fmtp_keeps_extension_and_duplicate_policy_and_covers_the_input() {
        use wire_codec::{NodeStatus, SyntaxValue};

        let input = " x=\u{2603}\u{2606}; apt = 96 ; bare; APT=102; rtx-TIME = 3000 ";
        let report = RtxFmtp::inspect_text(input);
        let expected = RtxFmtp::new(102).with_rtx_time(3000);
        assert_eq!(input.parse::<RtxFmtp>().unwrap(), expected);
        assert_eq!(report.parsed.unwrap(), expected);
        assert!(report.tree.diagnostics.is_empty());
        let root = report.tree.root().unwrap();
        let mut next = 0;
        for node in report
            .tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(root.id))
        {
            let range = node.span.byte_range();
            assert_eq!(node.status, NodeStatus::Ok);
            assert_eq!(range.start, next);
            next = range.end;
        }
        assert_eq!(next, input.len());
        let time = report.tree.find_by_path("rtx_time").unwrap();
        assert_eq!(&input[time.span.byte_range()], "3000");
        assert_eq!(time.value, SyntaxValue::UInt(3000));
    }

    #[test]
    fn test_rtx_wrap_unwrap_and_padding_probe() {
        let orig_hdr = RtpHeaderBuilder::new(96u8.try_into().unwrap())
            .sequence_number(0xBEEF)
            .timestamp(180_000)
            .ssrc(0x1122_3344)
            .marker(true)
            .build();
        let orig_pkt = RtpTrivialPacket::new(orig_hdr, Bytes::from_static(b"H264_IDR_SLICE"));

        let rtx_pkt = wrap_rtx_packet(&orig_pkt, 97u8.try_into().unwrap(), 0x9988_7766, 42);
        assert_eq!(rtx_pkt.header.payload_type(), 97);
        assert_eq!(rtx_pkt.header.ssrc, 0x9988_7766);
        assert_eq!(rtx_pkt.header.sequence_number, 42);
        assert_eq!(rtx_pkt.header.timestamp, 180_000);
        assert!(rtx_pkt.header.marker);
        assert_eq!(&rtx_pkt.payload[..2], &[0xBE, 0xEF]);

        match unwrap_rtx_packet(&rtx_pkt, 96, 0x1122_3344) {
            RtxUnwrapOutcome::Recovered {
                original_seq,
                packet,
            } => {
                assert_eq!(original_seq, 0xBEEF);
                assert_eq!(packet.header.payload_type(), 96);
                assert_eq!(packet.header.ssrc, 0x1122_3344);
                assert_eq!(packet.header.sequence_number, 0xBEEF);
                assert_eq!(packet.header.timestamp, 180_000);
                assert!(packet.header.marker);
                assert_eq!(&packet.payload[..], b"H264_IDR_SLICE");
            }
            other => panic!("expected Recovered, got {:?}", other),
        }

        // Empty payload after stripping RTP padding -> PaddingProbe
        let probe_hdr = RtpHeaderBuilder::new(97u8.try_into().unwrap())
            .sequence_number(43)
            .ssrc(0x9988_7766)
            .build();
        let probe_pkt = RtpTrivialPacket::new(probe_hdr.clone(), Bytes::new());
        assert!(matches!(
            unwrap_rtx_packet(&probe_pkt, 96, 0x1122_3344),
            RtxUnwrapOutcome::PaddingProbe
        ));

        // 1-byte truncated payload -> Malformed
        let probe = RtpTrivialPacket::new(probe_hdr.clone(), Bytes::from_static(&[0, 42]));
        assert!(matches!(
            unwrap_rtx_packet(&probe, 96, 1),
            RtxUnwrapOutcome::PaddingProbe
        ));
        let bad_pkt = RtpTrivialPacket::new(probe_hdr, Bytes::from_static(&[0xFF]));
        assert!(matches!(
            unwrap_rtx_packet(&bad_pkt, 96, 0x1122_3344),
            RtxUnwrapOutcome::Malformed
        ));
    }
}
