//! VSF TR-06-1 RTCP `APP` `"RIST"` (`PT = 204`, `subtype = 0`) Range NACK wire syntax.

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectValues, RefRole, SpecRef, StructSchema,
    ValueInfo, ValueKey, ValueStatus, ValueTable, WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::errors::{RistFormatError, RistFormatResult};

pub const RTCP_PT_APP: u8 = 204;
pub const RIST_APP_NAME: [u8; 4] = *b"RIST";
pub const RIST_APP_SUBTYPE_RANGE_NACK: u8 = 0;
pub const RIST_APP_SUBTYPE_ECHO_REQUEST: u8 = 2;
pub const RIST_APP_SUBTYPE_ECHO_RESPONSE: u8 = 3;
pub const RIST_ECHO_PAYLOAD_LEN: usize = 12;
/// VSF TR-06-1:2020 §5.3.2.2, Length field.
pub const MAX_RIST_NACK_RANGES: usize = 16;

const RTCP_VERSION: u8 = 2;
const RTCP_VERSION_SHIFT: u8 = 6;
const RTCP_WORD_BYTES: usize = 4;
/// The RTCP length excludes the common header and includes the media SSRC and name.
const RANGE_NACK_FIXED_WORDS: usize = 2;

// The APP subtype is a code in the RIST namespace, even when the Range NACK
// decoder rejects a complete Echo or Extended Sequence Number header.
struct RistAppSubtype;

impl InspectValues for RistAppSubtype {
    const TABLE: &'static ValueTable = {
        const fn subtype(
            code: u8,
            label: &'static str,
            summary: &'static str,
            refs: &'static [SpecRef],
        ) -> ValueInfo {
            ValueInfo {
                key: ValueKey::Exact(code as u64),
                label,
                summary: Some(summary),
                status: ValueStatus::Assigned,
                refs,
            }
        }
        const RANGE: &[SpecRef] =
            &[media_standards::VSF_TR_06_1.reference(RefRole::ValueTable, Some("5.3.2.2"))];
        const EXTENDED: &[SpecRef] =
            &[media_standards::VSF_TR_06_2.reference(RefRole::ValueTable, Some("8.4"))];
        const ECHO: &[SpecRef] =
            &[media_standards::VSF_TR_06_1.reference(RefRole::ValueTable, Some("5.2.6"))];
        static TABLE: ValueTable = ValueTable::new(
            "rist.app_subtype",
            &[],
            &[
                subtype(
                    RIST_APP_SUBTYPE_RANGE_NACK,
                    "RangeNack",
                    "Request retransmission of one or more sequence ranges.",
                    RANGE,
                ),
                subtype(
                    1,
                    "EXTSEQ",
                    "Supply the high-order sequence bits for a NACK.",
                    EXTENDED,
                ),
                subtype(
                    RIST_APP_SUBTYPE_ECHO_REQUEST,
                    "EchoRequest",
                    "Request a round-trip timing echo.",
                    ECHO,
                ),
                subtype(
                    RIST_APP_SUBTYPE_ECHO_RESPONSE,
                    "EchoResponse",
                    "Reply to a round-trip timing echo.",
                    ECHO,
                ),
            ],
        );
        &TABLE
    };
}

/// Missing RTP sequence range: `start` plus `additional` consecutive packets (`0` = 1 packet).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "rist_seq_range",
    spec = media_standards::VSF_TR_06_1,
    syntax = "5.3.2.2"
)]
pub struct RistSeqRange {
    /// First missing RTP sequence number in the range.
    #[wire(domain = Numeric)]
    pub start: u16,
    /// Number of additional consecutive missing packets following `start`.
    #[wire(domain = Numeric)]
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
    syntax = "5.3.2.2",
    reference(spec = media_standards::RFC3550, role = informative)
)]
#[wire_scope(
    common_header,
    doc = "First two bytes containing RTCP version, padding flag, subtype, and payload type."
)]
#[wire_scope(body, doc = "RTCP APP packet body bounded by the header length field.")]
#[wire_transient(version, domain = Fixed, doc = "RTCP protocol version (2).")]
#[wire_transient(padding, domain = Flag, doc = "Indicates whether trailing RTCP padding octets are present.")]
#[wire_transient(subtype, values = RistAppSubtype, doc = "RTCP APP subtype (0 for RIST Range NACK).")]
#[wire_transient(payload_type, domain = Fixed, doc = "A RIST Range NACK requires the RTCP APP packet type (204).")]
#[wire_transient(
    length_words,
    domain = Numeric,
    unit = "words",
    doc = "RTCP packet length in 32-bit words minus one."
)]
#[wire_transient(name, fourcc, domain = Fixed, doc = "Four-character ASCII APP identifier (`RIST`).")]
#[wire_transient(
    padding_bytes,
    domain = Reserved,
    doc = "RTCP padding octets preceding the final padding length byte."
)]
#[wire_transient(
    padding_len,
    domain = Numeric,
    unit = "bytes",
    doc = "Total number of trailing RTCP padding octets including this byte."
)]
pub struct RistRangeNack {
    /// APP header SSRC of the RTP media source, preserving either value of the
    /// retransmission bit (VSF TR-06-1:2020 §5.3.2.2, footnote 1).
    #[wire(hex, domain = Identifier)]
    pub media_ssrc: u32,
    /// List of missing RTP sequence number ranges.
    #[wire(domain = Structure)]
    pub ranges: Vec<RistSeqRange>,
}

impl RistRangeNack {
    fn check_subtype(subtype: u64) -> RistFormatResult<u8> {
        if subtype != u64::from(RIST_APP_SUBTYPE_RANGE_NACK) {
            return Err(RistFormatError::InvalidRtcpApp(
                "expected RTCP APP subtype 0",
            ));
        }
        Ok(RIST_APP_SUBTYPE_RANGE_NACK)
    }

    fn check_name(name: [u8; 4]) -> RistFormatResult<[u8; 4]> {
        if name != RIST_APP_NAME {
            return Err(RistFormatError::InvalidRtcpApp("APP name is not RIST"));
        }
        Ok(name)
    }

    fn check_range_count(count: usize) -> RistFormatResult<()> {
        if count == 0 {
            return Err(RistFormatError::InvalidRtcpApp("empty Range NACK"));
        }
        if count > MAX_RIST_NACK_RANGES {
            return Err(RistFormatError::TooManyRanges {
                count,
                limit: MAX_RIST_NACK_RANGES,
            });
        }
        Ok(())
    }

    /// Decode the fields of an already delimited RTCP APP packet. The RTCP
    /// decoder supplies the SSRC from the APP header, and the application
    /// payload starts at the first request, after the name and without padding.
    pub fn from_app_fields(
        subtype: u8,
        media_ssrc: u32,
        name: [u8; 4],
        payload: Bytes,
    ) -> RistFormatResult<Self> {
        Self::check_subtype(u64::from(subtype))?;
        Self::check_name(name)?;
        Self::decode_requests(&mut ByteReader::new(payload), media_ssrc, false)
    }

    fn decode_requests<C: ByteCursor>(
        cursor: &mut C,
        media_ssrc: u32,
        has_padding: bool,
    ) -> RistFormatResult<Self> {
        let remaining = cursor.remaining();
        if !remaining.is_multiple_of(RTCP_WORD_BYTES) {
            return Err(RistFormatError::InvalidRtcpApp(
                "incomplete Range NACK request",
            ));
        }
        // Accept word-aligned RTCP padding on input. The canonical RIST writer
        // emits only the SSRC, name and n requests (length = n + 2).
        let padding_len = if has_padding {
            let mut tail = [0u8; 1];
            cursor.peek_tail(&mut tail);
            let pad = usize::from(tail[0]);
            if pad == 0 || pad > remaining || !pad.is_multiple_of(RTCP_WORD_BYTES) {
                return Err(RistFormatError::InvalidRtcpApp(
                    "invalid RTCP padding length",
                ));
            }
            pad
        } else {
            0
        };
        let count = (remaining - padding_len) / RTCP_WORD_BYTES;
        Self::check_range_count(count)?;
        let mut ranges = Vec::with_capacity(count);
        for idx in 0..count {
            ranges.push(cursor.scope_indexed(
                Self::F.ranges,
                idx as u32,
                RistSeqRange::decode_wire,
            )?);
        }
        if padding_len > 0 {
            cursor.bytes(Self::F.padding_bytes, padding_len - 1)?;
            cursor.u8(Self::F.padding_len)?;
        }
        Ok(Self { media_ssrc, ranges })
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> RistFormatResult<Self> {
        let has_padding = cursor.msb_fields::<2, _, _, _, _>(Self::F.common_header, |bc| {
            bc.try_map_bits(Self::F.version, 2, |raw| {
                if raw != u64::from(RTCP_VERSION) {
                    Err(RistFormatError::InvalidRtcpApp("expected RTCP version 2"))
                } else {
                    Ok(RTCP_VERSION)
                }
            })?;
            let p = bc.bit(Self::F.padding)?;
            bc.try_map_bits(Self::F.subtype, 5, Self::check_subtype)?;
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
            let words = usize::from(lw);
            if words <= RANGE_NACK_FIXED_WORDS {
                return Err(RistFormatError::InvalidRtcpApp(
                    "length too short for RIST Range NACK",
                ));
            }
            let payload_words = words - RANGE_NACK_FIXED_WORDS;
            if !has_padding {
                Self::check_range_count(payload_words)?;
            } else if payload_words > MAX_RIST_NACK_RANGES + usize::from(u8::MAX) / RTCP_WORD_BYTES
            {
                return Err(RistFormatError::InvalidRtcpApp(
                    "padded Range NACK is too long",
                ));
            }
            Ok(lw)
        })?;
        let body_bytes = usize::from(length_words) * RTCP_WORD_BYTES;
        cursor.sub_bytes(Self::F.body, body_bytes, |sub| {
            let media_ssrc = sub.u32_be(Self::F.media_ssrc)?;
            sub.try_map_array::<4, _, _, _>(Self::F.name, Self::check_name)?;
            Self::decode_requests(sub, media_ssrc, has_padding)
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
        Self::check_range_count(self.ranges.len())?;
        let length_words = RANGE_NACK_FIXED_WORDS + self.ranges.len();
        writer.write_u8((RTCP_VERSION << RTCP_VERSION_SHIFT) | RIST_APP_SUBTYPE_RANGE_NACK);
        writer.write_u8(RTCP_PT_APP);
        writer.write_u16_be(length_words as u16);
        writer.write_u32_be(self.media_ssrc);
        writer.write_slice(&RIST_APP_NAME);
        for range in &self.ranges {
            writer.write_u16_be(range.start);
            writer.write_u16_be(range.additional);
        }
        Ok(())
    }
}
