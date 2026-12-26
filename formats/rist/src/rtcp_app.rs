//! VSF TR-06-1 RTCP `APP` `"RIST"` (`PT = 204`, `subtype = 0`) Range NACK wire syntax.

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::errors::{RistFormatError, RistFormatResult};

pub const RTCP_PT_APP: u8 = 204;
pub const RIST_APP_NAME: [u8; 4] = *b"RIST";
pub const RIST_APP_SUBTYPE_RANGE_NACK: u8 = 0;
pub const RIST_APP_SUBTYPE_ECHO_REQUEST: u8 = 2;
pub const RIST_APP_SUBTYPE_ECHO_RESPONSE: u8 = 3;
pub const RIST_ECHO_PAYLOAD_LEN: usize = 12;
pub const MAX_RIST_NACK_RANGES: usize = 256;

/// Missing RTP sequence range: `start` plus `additional` consecutive packets (`0` = 1 packet).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "rist_seq_range", spec = media_standards::VSF_TR_06_1)]
pub struct RistSeqRange {
    /// First missing RTP sequence number in the range.
    pub start: u16,
    /// Number of additional consecutive missing packets following `start`.
    pub additional: u16,
}

impl RistSeqRange {
    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> RistFormatResult<Self> {
        let start = cursor.u16_be(Self::F.start)?;
        let additional = cursor.u16_be(Self::F.additional)?;
        Ok(Self { start, additional })
    }

    pub fn iter_seqs(self) -> impl Iterator<Item = u16> {
        let count = usize::from(self.additional) + 1;
        (0..count).map(move |i| self.start.wrapping_add(i as u16))
    }
}

/// RTCP APP packet carrying RIST Range NACK sequence-number loss reports.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "rist_range_nack",
    spec = media_standards::VSF_TR_06_1,
    reference(spec = media_standards::RFC3550, role = informative)
)]
#[wire_scope(
    common_header,
    doc = "First two bytes containing RTCP version, padding flag, subtype, and payload type."
)]
#[wire_scope(body, doc = "RTCP APP packet body bounded by the header length field.")]
#[wire_transient(version, doc = "RTCP protocol version (2).")]
#[wire_transient(padding, doc = "Indicates trailing RTCP padding octets.")]
#[wire_transient(subtype, doc = "RTCP APP subtype (0 for RIST Range NACK).")]
#[wire_transient(payload_type, doc = "RTCP payload type (204 for APP).")]
#[wire_transient(
    length_words,
    unit = "words",
    doc = "RTCP packet length in 32-bit words minus one."
)]
#[wire_transient(name, fourcc, doc = "Four-character ASCII APP identifier (`RIST`).")]
#[wire_transient(
    padding_bytes,
    doc = "RTCP padding octets preceding the final padding length byte."
)]
#[wire_transient(
    padding_len,
    unit = "bytes",
    doc = "Total number of trailing RTCP padding octets including this byte."
)]
pub struct RistRangeNack {
    /// SSRC of the receiver transmitting the NACK packet.
    #[wire(hex)]
    pub sender_ssrc: u32,
    /// SSRC of the RTP media stream whose packets are reported missing.
    #[wire(hex)]
    pub media_ssrc: u32,
    /// List of missing RTP sequence number ranges.
    pub ranges: Vec<RistSeqRange>,
}

impl RistRangeNack {
    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> RistFormatResult<Self> {
        let has_padding = cursor.msb_fields::<2, _, _, _, _>(Self::F.common_header, |bc| {
            bc.try_map_bits(Self::F.version, 2, |raw| {
                if raw != 2 {
                    Err(RistFormatError::InvalidRtcpApp("expected RTCP version 2"))
                } else {
                    Ok(2u8)
                }
            })?;
            let p = bc.bit(Self::F.padding)?;
            bc.try_map_bits(Self::F.subtype, 5, |raw| {
                if raw != u64::from(RIST_APP_SUBTYPE_RANGE_NACK) {
                    Err(RistFormatError::InvalidRtcpApp(
                        "expected RTCP APP subtype 0",
                    ))
                } else {
                    Ok(RIST_APP_SUBTYPE_RANGE_NACK)
                }
            })?;
            bc.try_map_bits(Self::F.payload_type, 8, |raw| {
                if raw != u64::from(RTCP_PT_APP) {
                    Err(RistFormatError::InvalidRtcpApp("expected RTCP APP PT=204"))
                } else {
                    Ok(RTCP_PT_APP)
                }
            })?;
            Ok::<_, RistFormatError>(p)
        })?;
        let length_words = cursor.try_map_u16_be(Self::F.length_words, |lw| {
            if usize::from(lw) * 4 < 12 {
                Err(RistFormatError::InvalidRtcpApp(
                    "length too short for RIST APP",
                ))
            } else {
                Ok(lw)
            }
        })?;
        let body_bytes = usize::from(length_words) * 4;
        cursor.sub_bytes(Self::F.body, body_bytes, |sub| {
            let sender_ssrc = sub.u32_be(Self::F.sender_ssrc)?;
            let _name = sub.try_map_array::<4, _, _, _>(Self::F.name, |b| {
                if b != RIST_APP_NAME {
                    Err(RistFormatError::InvalidRtcpApp("APP name is not RIST"))
                } else {
                    Ok(RIST_APP_NAME)
                }
            })?;
            let media_ssrc = sub.u32_be(Self::F.media_ssrc)?;
            let padding_len = if has_padding {
                let rem = sub.remaining();
                if rem == 0 {
                    return Err(RistFormatError::InvalidRtcpApp(
                        "padding bit set with empty payload",
                    ));
                }
                let mut tail = [0u8; 1];
                sub.peek_tail(&mut tail);
                let pad = usize::from(tail[0]);
                if pad == 0 || pad > rem || !pad.is_multiple_of(4) {
                    return Err(RistFormatError::InvalidRtcpApp(
                        "invalid RTCP padding length",
                    ));
                }
                pad
            } else {
                0
            };
            let range_count = (sub.remaining() - padding_len) / 4;
            if range_count > MAX_RIST_NACK_RANGES {
                return Err(RistFormatError::TooManyRanges {
                    count: range_count,
                    limit: MAX_RIST_NACK_RANGES,
                });
            }
            let mut ranges = Vec::with_capacity(range_count);
            for idx in 0..range_count {
                ranges.push(sub.scope_indexed(
                    Self::F.ranges,
                    idx as u32,
                    RistSeqRange::decode_wire,
                )?);
            }
            if padding_len > 0 {
                if padding_len > 1 {
                    let _ = sub.bytes(Self::F.padding_bytes, padding_len - 1)?;
                }
                let _ = sub.u8(Self::F.padding_len)?;
            }
            if sub.remaining() != 0 {
                return Err(RistFormatError::InvalidRtcpApp(
                    "unconsumed trailing bytes in RIST APP packet",
                ));
            }
            Ok(Self {
                sender_ssrc,
                media_ssrc,
                ranges,
            })
        })
    }
}

impl WireInspect for RistRangeNack {
    type Error = RistFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> RistFormatResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for RistRangeNack {
    type Error = RistFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for RistRangeNack {
    type Error = RistFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> RistFormatResult<()> {
        if self.ranges.len() > MAX_RIST_NACK_RANGES {
            return Err(RistFormatError::TooManyRanges {
                count: self.ranges.len(),
                limit: MAX_RIST_NACK_RANGES,
            });
        }
        let length_words = 3usize + self.ranges.len();
        writer.write_u8(0x80); // V=2, P=0, subtype=0
        writer.write_u8(RTCP_PT_APP);
        writer.write_u16_be(length_words as u16);
        writer.write_u32_be(self.sender_ssrc);
        writer.write_slice(&RIST_APP_NAME);
        writer.write_u32_be(self.media_ssrc);
        for range in &self.ranges {
            writer.write_u16_be(range.start);
            writer.write_u16_be(range.additional);
        }
        Ok(())
    }
}
