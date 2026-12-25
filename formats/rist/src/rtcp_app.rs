//! VSF TR-06-1 RTCP `APP` `"RIST"` (`PT = 204`, `subtype = 0`) Range NACK wire syntax.

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::errors::{RistFormatError, RistFormatResult};

pub const RTCP_PT_APP: u8 = 204;
pub const RIST_APP_NAME: [u8; 4] = *b"RIST";
pub const MAX_RIST_NACK_RANGES: usize = 256;

/// Missing RTP sequence range: `start` plus `additional` consecutive packets (`0` = 1 packet).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "rist_seq_range")]
pub struct RistSeqRange {
    pub start: u16,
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

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "rist_range_nack")]
#[wire_scope(common_header)]
#[wire_scope(body)]
#[wire_transient(version)]
#[wire_transient(padding)]
#[wire_transient(subtype)]
#[wire_transient(payload_type)]
#[wire_transient(length_words, unit = "words")]
#[wire_transient(name, fourcc)]
pub struct RistRangeNack {
    #[wire(hex)]
    pub sender_ssrc: u32,
    #[wire(hex)]
    pub media_ssrc: u32,
    pub ranges: Vec<RistSeqRange>,
}

impl RistRangeNack {
    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> RistFormatResult<Self> {
        cursor.msb_fields::<2, _, _, _, _>(Self::F.common_header, |bc| {
            bc.try_map_bits(Self::F.version, 2, |raw| {
                if raw != 2 {
                    Err(RistFormatError::InvalidRtcpApp("expected RTCP version 2"))
                } else {
                    Ok(2u8)
                }
            })?;
            let _p = bc.bit(Self::F.padding)?;
            bc.try_map_bits(Self::F.subtype, 5, |raw| {
                if raw != 0 {
                    Err(RistFormatError::InvalidRtcpApp(
                        "expected RTCP APP subtype 0",
                    ))
                } else {
                    Ok(0u8)
                }
            })?;
            bc.try_map_bits(Self::F.payload_type, 8, |raw| {
                if raw != u64::from(RTCP_PT_APP) {
                    Err(RistFormatError::InvalidRtcpApp("expected RTCP APP PT=204"))
                } else {
                    Ok(RTCP_PT_APP)
                }
            })?;
            Ok::<_, RistFormatError>(())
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
            let mut ranges = Vec::new();
            let mut idx = 0u32;
            while sub.remaining() > 0 {
                if idx as usize >= MAX_RIST_NACK_RANGES {
                    return Err(RistFormatError::TooManyRanges {
                        count: idx as usize + 1,
                        limit: MAX_RIST_NACK_RANGES,
                    });
                }
                ranges.push(sub.scope_indexed(Self::F.ranges, idx, RistSeqRange::decode_wire)?);
                idx += 1;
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
