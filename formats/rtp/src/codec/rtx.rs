//! RFC 4588 RTP Retransmission Payload Format (`rtx`) codec and `fmtp` (`apt=`, `rtx-time=`) helpers.

use std::{fmt, str::FromStr};

use tokio_util::bytes::BytesMut;
use wire_codec::{ByteReader, ByteWriter, StructSchema, TextCursor, TextInspect, WireSchema};

use crate::{header::RtpHeader, packet::RtpTrivialPacket};

/// Parsed RFC 4588 §8.1 `a=fmtp:<rtx-pt> apt=<associated-pt>[;rtx-time=<ms>]` parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtxFmtp {
    /// Associated primary media payload type (`apt`).
    pub apt: u8,
    /// Optional sender packet buffer duration in milliseconds (`rtx-time`).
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

#[derive(WireSchema)]
#[wire(name = "rtx_fmtp")]
#[wire_transient(apt)]
#[wire_transient(rtx_time)]
struct RtxFmtpSchema;

impl TextInspect for RtxFmtp {
    type Error = String;
    const SCHEMA: &'static StructSchema = &RtxFmtpSchema::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &RtxFmtpSchema::F;
        let mut apt: Option<u8> = None;
        let mut rtx_time: Option<u32> = None;

        for token in cursor.remaining_str().split(';') {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((k, v)) = trimmed.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("apt") {
                apt =
                    Some(cursor.parse_uint_str(f.apt, val, |e| {
                        format!("invalid rtx apt '{}': {}", val, e)
                    })?);
            } else if key.eq_ignore_ascii_case("rtx-time") {
                rtx_time = Some(cursor.parse_uint_str(f.rtx_time, val, |e| {
                    format!("invalid rtx-time '{}': {}", val, e)
                })?);
            }
        }

        let apt = apt.ok_or_else(|| {
            format!(
                "missing mandatory apt= in rtx fmtp: {}",
                cursor.remaining_str()
            )
        })?;
        Ok(Self { apt, rtx_time })
    }
}

impl FromStr for RtxFmtp {
    type Err = String;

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
    rtx_payload_type: u8,
    rtx_ssrc: u32,
    rtx_seq: u16,
) -> RtpTrivialPacket {
    let mut rtx_payload = BytesMut::with_capacity(2 + orig.payload.len());
    let mut writer = ByteWriter::new(&mut rtx_payload);
    writer.write_u16_be(orig.header.sequence_number);
    writer.write_slice(&orig.payload);

    let header = RtpHeader {
        version: 2,
        padding: false,
        extension: false,
        csrc_count: orig.header.csrc_list.len() as u8,
        marker: orig.header.marker,
        payload_type: rtx_payload_type,
        sequence_number: rtx_seq,
        timestamp: orig.header.timestamp,
        ssrc: rtx_ssrc,
        csrc_list: orig.header.csrc_list.clone(),
        header_extension: None,
    };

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

    let mut header = rtx_pkt.header.clone();
    header.padding = false;
    header.payload_type = media_payload_type;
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
    use tokio_util::bytes::Bytes;

    #[test]
    fn test_rtx_fmtp_parse_and_display() {
        let f1: RtxFmtp = "apt=96".parse().unwrap();
        assert_eq!(f1, RtxFmtp::new(96));
        assert_eq!(f1.to_string(), "apt=96");

        let f2: RtxFmtp = "apt=102; rtx-time=3000".parse().unwrap();
        assert_eq!(f2, RtxFmtp::new(102).with_rtx_time(3000));
        assert_eq!(f2.to_string(), "apt=102;rtx-time=3000");

        assert!("rtx-time=2000".parse::<RtxFmtp>().is_err());
    }

    #[test]
    fn test_rtx_wrap_unwrap_and_padding_probe() {
        let orig_hdr = RtpHeaderBuilder::new()
            .payload_type(96)
            .sequence_number(0xBEEF)
            .timestamp(180_000)
            .ssrc(0x1122_3344)
            .marker(true)
            .build();
        let orig_pkt = RtpTrivialPacket::new(orig_hdr, Bytes::from_static(b"H264_IDR_SLICE"));

        let rtx_pkt = wrap_rtx_packet(&orig_pkt, 97, 0x9988_7766, 42);
        assert_eq!(rtx_pkt.header.payload_type, 97);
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
                assert_eq!(packet.header.payload_type, 96);
                assert_eq!(packet.header.ssrc, 0x1122_3344);
                assert_eq!(packet.header.sequence_number, 0xBEEF);
                assert_eq!(packet.header.timestamp, 180_000);
                assert!(packet.header.marker);
                assert_eq!(&packet.payload[..], b"H264_IDR_SLICE");
            }
            other => panic!("expected Recovered, got {:?}", other),
        }

        // Empty payload after stripping RTP padding -> PaddingProbe
        let probe_hdr = RtpHeaderBuilder::new()
            .payload_type(97)
            .sequence_number(43)
            .ssrc(0x9988_7766)
            .build();
        let probe_pkt = RtpTrivialPacket {
            header: probe_hdr.clone(),
            payload: Bytes::new(),
        };
        assert!(matches!(
            unwrap_rtx_packet(&probe_pkt, 96, 0x1122_3344),
            RtxUnwrapOutcome::PaddingProbe
        ));

        // 1-byte truncated payload -> Malformed
        let bad_pkt = RtpTrivialPacket {
            header: probe_hdr,
            payload: Bytes::from_static(&[0xFF]),
        };
        assert!(matches!(
            unwrap_rtx_packet(&bad_pkt, 96, 0x1122_3344),
            RtxUnwrapOutcome::Malformed
        ));
    }
}
