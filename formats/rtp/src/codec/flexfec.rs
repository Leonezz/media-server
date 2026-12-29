//! RFC 8627 `flexfec-03` wire syntax, `WireInspect`, `fmtp`, XOR generation, and recovery.

use std::{fmt, str::FromStr};

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, TextCursor, TextInspect,
    WireDecode, WireEncode, WireInspect, WireSchema,
};

use super::fmtp_syntax::pairs;
use crate::{errors::RtpError, packet::RtpTrivialPacket};

/// Parsed `a=fmtp:<pt> repair-window=<microseconds>` parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "flexfec_fmtp", spec = media_standards::RFC8627, syntax = "5.1")]
pub struct FlexFecFmtp {
    /// Duration in microseconds during which repair packets remain valid for recovery.
    #[wire(domain = Numeric)]
    pub repair_window_us: u64,
}

impl TextInspect for FlexFecFmtp {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let mut repair_window_us: Option<u64> = None;
        pairs(cursor, |c, pair| {
            if !pair.has_equals {
                return Ok(());
            }
            if pair.key.eq_ignore_ascii_case("repair-window") {
                repair_window_us = Some(c.try_map_checked_uint_str(
                    Self::F.repair_window_us,
                    pair.value,
                    |s| {
                        s.parse::<u64>()
                            .map_err(|_| RtpError::FecPacket("invalid FlexFEC repair-window"))
                    },
                    |n| match n {
                        0 => Err(RtpError::FecPacket(
                            "FlexFEC repair-window must be non-zero",
                        )),
                        _ => Ok(n),
                    },
                )?);
            } else {
                pair.unknown(c);
            }
            Ok::<_, RtpError>(())
        })?;
        let repair_window_us = repair_window_us.ok_or(RtpError::FecPacket(
            "missing FlexFEC repair-window parameter",
        ))?;
        Ok(Self { repair_window_us })
    }
}

impl FromStr for FlexFecFmtp {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl fmt::Display for FlexFecFmtp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "repair-window={}", self.repair_window_us)
    }
}

const MAX_FLEXFEC_PROTECTED: usize = 128;

/// RFC 8627 §4.2.2 packet mask (`F=0` flexible cascaded 15/46/109-bit mask, `F=1` fixed row/column).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlexFecMask {
    Flexible {
        sn_base: u16,
        mask_bits: u128,
        bit_len: u8,
    },
    Grid {
        sn_base: u16,
        m_columns: u8,
        n_rows: u8,
    },
}

/// Zero-allocation bounded iterator over protected sequence numbers in a [`FlexFecMask`].
pub struct FlexFecProtectedIter {
    sn_base: u16,
    state: FlexFecIterState,
}

enum FlexFecIterState {
    Flexible {
        mask_bits: u128,
        bit_len: u8,
        idx: u8,
    },
    Row {
        remaining: u8,
        offset: u16,
    },
    Column {
        stride: u16,
        remaining: u8,
        offset: u16,
    },
}

impl Iterator for FlexFecProtectedIter {
    type Item = u16;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.state {
            FlexFecIterState::Flexible {
                mask_bits,
                bit_len,
                idx,
            } => {
                while *idx < *bit_len {
                    let i = *idx;
                    *idx += 1;
                    if (*mask_bits >> (u32::from(*bit_len) - 1 - u32::from(i))) & 1 == 1 {
                        return Some(self.sn_base.wrapping_add(u16::from(i)));
                    }
                }
                None
            }
            FlexFecIterState::Row { remaining, offset } => {
                if *remaining == 0 {
                    return None;
                }
                let seq = self.sn_base.wrapping_add(*offset);
                *remaining -= 1;
                *offset = offset.wrapping_add(1);
                Some(seq)
            }
            FlexFecIterState::Column {
                stride,
                remaining,
                offset,
            } => {
                if *remaining == 0 {
                    return None;
                }
                let seq = self.sn_base.wrapping_add(*offset);
                *remaining -= 1;
                *offset = offset.wrapping_add(*stride);
                Some(seq)
            }
        }
    }
}

fn validate_grid(m_columns: u8, n_rows: u8) -> Result<(), RtpError> {
    if m_columns == 0 {
        return Err(RtpError::FecPacket(
            "FlexFEC F=1 M (columns) must be non-zero",
        ));
    }
    let count = if n_rows <= 1 {
        usize::from(m_columns)
    } else {
        usize::from(n_rows)
    };
    if count > MAX_FLEXFEC_PROTECTED {
        return Err(RtpError::FecPacket(
            "FlexFEC F=1 protected packet count exceeds limit",
        ));
    }
    Ok(())
}

impl FlexFecMask {
    /// Return a zero-allocation bounded iterator over protected RTP sequence numbers per RFC 8627 §4.2.2.
    pub fn protected_sequences_iter(&self) -> FlexFecProtectedIter {
        match *self {
            Self::Flexible {
                sn_base,
                mask_bits,
                bit_len,
            } => FlexFecProtectedIter {
                sn_base,
                state: FlexFecIterState::Flexible {
                    mask_bits,
                    bit_len,
                    idx: 0,
                },
            },
            Self::Grid {
                sn_base,
                m_columns,
                n_rows,
            } => {
                // Per RFC 8627 §4.2.2.2:
                // - M > 0, N == 0 or N == 1: single row of M consecutive packets (SN, SN+1, ..., SN+M-1).
                // - M > 0, N > 1: single column of N packets spaced by stride M (SN, SN+M, ..., SN+(N-1)*M).
                let state = if n_rows <= 1 {
                    FlexFecIterState::Row {
                        remaining: m_columns,
                        offset: 0,
                    }
                } else {
                    FlexFecIterState::Column {
                        stride: u16::from(m_columns),
                        remaining: n_rows,
                        offset: 0,
                    }
                };
                FlexFecProtectedIter { sn_base, state }
            }
        }
    }

    pub fn protected_sequences(&self) -> Vec<u16> {
        self.protected_sequences_iter().collect()
    }
}

/// FlexFEC repair packet header and payload with retransmission bit clear.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "flexfec_packet", spec = media_standards::RFC8627, syntax = "4.2.2")]
#[wire_scope(
    header_flags,
    doc = "First two octets carrying R, F, and RTP header recovery fields."
)]
#[wire_scope(
    mask,
    doc = "Protected sequence number base and mask or grid dimensions."
)]
#[wire_scope(
    mask_word_0,
    doc = "First 16-bit flexible packet mask word (K0 and 15 mask bits)."
)]
#[wire_scope(
    mask_word_1,
    doc = "Second 32-bit flexible packet mask word (K1 and 31 mask bits)."
)]
#[wire_scope(
    mask_word_2,
    doc = "Third 64-bit flexible packet mask word (K2 and 63 mask bits)."
)]
#[wire_transient(reserved_24, domain = Reserved, doc = "Reserved 24-bit field set to zero.")]
#[wire_transient(
    sn_base,
    domain = Numeric,
    doc = "Lowest RTP sequence number protected by this repair packet."
)]
#[wire_transient(m_columns, domain = Numeric, doc = "Number of columns M in a fixed grid packet mask.")]
#[wire_transient(n_rows, domain = Numeric, doc = "Rows N in a fixed grid. Zero or one selects a single row, larger values select a column.")]
#[wire_transient(
    k_bit,
    domain = Flag,
    doc = "Continuation bit indicating whether another mask word follows."
)]
#[wire_transient(
    mask_bits,
    domain = Bitmask,
    hex,
    doc = "Bitmask indicating protected packet offsets from sn_base."
)]
pub struct FlexFecPacket {
    /// Set for retransmission, clear for forward error correction.
    #[wire(domain = Flag)]
    pub r_bit: bool,
    /// Mask format flag selecting flexible bitmask (0) or fixed grid (1).
    #[wire(domain = Flag)]
    pub f_bit: bool,
    /// Set when an odd number of protected packets have the RTP padding flag set.
    #[wire(domain = Flag)]
    pub p_recovery: bool,
    /// Set when an odd number of protected packets have the RTP header extension flag set.
    #[wire(domain = Flag)]
    pub x_recovery: bool,
    /// XOR of the 4-bit CSRC counts across the protected RTP packets.
    #[wire(domain = Contextual)]
    pub cc_recovery: u8,
    /// Set when an odd number of protected packets have the RTP marker flag set.
    #[wire(domain = Flag)]
    pub m_recovery: bool,
    /// XOR of the 7-bit payload types across the protected RTP packets.
    #[wire(domain = Contextual)]
    pub pt_recovery: u8,
    /// XOR recovery value for the length of protected RTP packet bytes after the fixed header.
    #[wire(domain = Contextual)]
    pub length_recovery: u16,
    /// XOR of the 32-bit timestamps across the protected RTP packets.
    #[wire(domain = Contextual, hex)]
    pub ts_recovery: u32,
    /// Number of protected source SSRCs carried in this packet.
    #[wire(domain = Numeric)]
    pub ssrc_count: u8,
    /// SSRC of the media stream protected by this repair packet.
    #[wire(domain = Identifier, hex)]
    pub protected_ssrc: u32,
    #[wire(skip)]
    pub mask: FlexFecMask,
    /// XOR repair payload covering protected RTP packets beyond the fixed header.
    #[wire(domain = Bytes)]
    pub repair_payload: Bytes,
}

impl FlexFecPacket {
    pub fn protected_sequences(&self) -> Vec<u16> {
        self.mask.protected_sequences()
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, RtpError> {
        let (r_bit, f_bit, p_recovery, x_recovery, cc_recovery, m_recovery, pt_recovery) =
            cursor.msb_fields::<2, _, _, _, _>(Self::F.header_flags, |bc| {
                let r = bc.bit(Self::F.r_bit)?;
                if r {
                    return Err(RtpError::FecPacket(
                        "FlexFEC retransmission R bit must be 0",
                    ));
                }
                let f = bc.bit(Self::F.f_bit)?;
                let p = bc.bit(Self::F.p_recovery)?;
                let x = bc.bit(Self::F.x_recovery)?;
                let cc = bc.u8_bits(Self::F.cc_recovery, 4)?;
                let m = bc.bit(Self::F.m_recovery)?;
                let pt = bc.u8_bits(Self::F.pt_recovery, 7)?;
                Ok::<_, RtpError>((r, f, p, x, cc, m, pt))
            })?;
        let length_recovery = cursor.u16_be(Self::F.length_recovery)?;
        let ts_recovery = cursor.u32_be(Self::F.ts_recovery)?;
        let ssrc_count = cursor.try_map_u8(Self::F.ssrc_count, |n| {
            if n != 1 {
                Err(RtpError::FecPacket("FlexFEC ssrc_count must be 1"))
            } else {
                Ok(n)
            }
        })?;
        cursor.try_map_bytes(Self::F.reserved_24, 3, |b| {
            if b[0] != 0 || b[1] != 0 || b[2] != 0 {
                Err(RtpError::FecPacket("FlexFEC reserved 24 bits must be 0"))
            } else {
                Ok(())
            }
        })?;
        let protected_ssrc = cursor.u32_be(Self::F.protected_ssrc)?;
        let mask = cursor.scope(Self::F.mask, |mc| {
            let sn_base = mc.u16_be(Self::F.sn_base)?;
            if f_bit {
                let m_columns = mc.try_map_u8(Self::F.m_columns, |m| {
                    if m == 0 {
                        Err(RtpError::FecPacket(
                            "FlexFEC F=1 M (columns) must be non-zero",
                        ))
                    } else {
                        Ok(m)
                    }
                })?;
                let n_rows = mc.try_map_u8(Self::F.n_rows, |n| {
                    validate_grid(m_columns, n)?;
                    Ok::<_, RtpError>(n)
                })?;
                Ok::<_, RtpError>(FlexFecMask::Grid {
                    sn_base,
                    m_columns,
                    n_rows,
                })
            } else {
                let (k0, m0) = mc.msb_fields::<2, _, _, _, _>(Self::F.mask_word_0, |bc| {
                    let k = bc.bit(Self::F.k_bit)?;
                    let bits = bc.u16_bits(Self::F.mask_bits, 15)?;
                    Ok::<_, RtpError>((k, bits))
                })?;
                if !k0 {
                    Ok(FlexFecMask::Flexible {
                        sn_base,
                        mask_bits: u128::from(m0),
                        bit_len: 15,
                    })
                } else {
                    let (k1, m1) = mc.msb_fields::<4, _, _, _, _>(Self::F.mask_word_1, |bc| {
                        let k = bc.bit(Self::F.k_bit)?;
                        let bits = bc.u32_bits(Self::F.mask_bits, 31)?;
                        Ok::<_, RtpError>((k, bits))
                    })?;
                    if !k1 {
                        let combined = (u128::from(m0) << 31) | u128::from(m1);
                        Ok(FlexFecMask::Flexible {
                            sn_base,
                            mask_bits: combined,
                            bit_len: 46,
                        })
                    } else {
                        let (k2, m2) =
                            mc.msb_fields::<8, _, _, _, _>(Self::F.mask_word_2, |bc| {
                                let k = bc.bit(Self::F.k_bit)?;
                                let bits = bc.bits(Self::F.mask_bits, 63)?;
                                Ok::<_, RtpError>((k, bits))
                            })?;
                        if k2 {
                            return Err(RtpError::FecPacket("FlexFEC mask exceeds 109 bits"));
                        }
                        let combined =
                            (u128::from(m0) << 94) | (u128::from(m1) << 63) | u128::from(m2);
                        Ok(FlexFecMask::Flexible {
                            sn_base,
                            mask_bits: combined,
                            bit_len: 109,
                        })
                    }
                }
            }
        })?;
        let rem = cursor.remaining();
        let repair_payload = cursor.bytes(Self::F.repair_payload, rem)?;
        Ok(Self {
            r_bit,
            f_bit,
            p_recovery,
            x_recovery,
            cc_recovery,
            m_recovery,
            pt_recovery,
            length_recovery,
            ts_recovery,
            ssrc_count,
            protected_ssrc,
            mask,
            repair_payload,
        })
    }

    pub fn encode_to_bytes(&self) -> Result<Bytes, RtpError> {
        let mut buf = BytesMut::with_capacity(32 + self.repair_payload.len());
        self.encode(&mut ByteWriter::new(&mut buf))?;
        Ok(buf.freeze())
    }
}

impl WireInspect for FlexFecPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for FlexFecPacket {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for FlexFecPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.r_bit {
            return Err(RtpError::FecPacket("FlexFEC R bit must be 0"));
        }
        if self.ssrc_count != 1 {
            return Err(RtpError::FecPacket("FlexFEC ssrc_count must be 1"));
        }
        let f_bit = matches!(self.mask, FlexFecMask::Grid { .. });
        let b0 = (u8::from(f_bit) << 6)
            | (u8::from(self.p_recovery) << 5)
            | (u8::from(self.x_recovery) << 4)
            | (self.cc_recovery & 0x0F);
        let b1 = (u8::from(self.m_recovery) << 7) | (self.pt_recovery & 0x7F);
        writer.write_u8(b0);
        writer.write_u8(b1);
        writer.write_u16_be(self.length_recovery);
        writer.write_u32_be(self.ts_recovery);
        writer.write_u8(1);
        writer.write_slice(&[0, 0, 0]);
        writer.write_u32_be(self.protected_ssrc);
        match self.mask {
            FlexFecMask::Grid {
                sn_base,
                m_columns,
                n_rows,
            } => {
                validate_grid(m_columns, n_rows)?;
                writer.write_u16_be(sn_base);
                writer.write_u8(m_columns);
                writer.write_u8(n_rows);
            }
            FlexFecMask::Flexible {
                sn_base,
                mask_bits,
                bit_len,
            } => {
                writer.write_u16_be(sn_base);
                match bit_len {
                    15 => {
                        writer.write_u16_be((mask_bits & 0x7FFF) as u16);
                    }
                    46 => {
                        let m0 = ((mask_bits >> 31) & 0x7FFF) as u16;
                        let m1 = (mask_bits & 0x7FFF_FFFF) as u32;
                        writer.write_u16_be(0x8000 | m0);
                        writer.write_u32_be(m1);
                    }
                    109 => {
                        let m0 = ((mask_bits >> 94) & 0x7FFF) as u16;
                        let m1 = ((mask_bits >> 63) & 0x7FFF_FFFF) as u32;
                        let m2 = (mask_bits & 0x7FFF_FFFF_FFFF_FFFF) as u64;
                        writer.write_u16_be(0x8000 | m0);
                        writer.write_u32_be(0x8000_0000 | m1);
                        writer.write_u64_be(m2);
                    }
                    _ => return Err(RtpError::FecPacket("invalid FlexFEC flexible mask width")),
                }
            }
        }
        writer.write_slice(&self.repair_payload);
        Ok(())
    }
}

fn xor_slice(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.iter_mut().zip(src.iter()) {
        *d ^= *s;
    }
}

/// Generate a FlexFEC-03 repair packet protecting `media_packets` (all sharing `protected_ssrc`).
pub fn generate_flexfec(
    protected_ssrc: u32,
    media_packets: &[&RtpTrivialPacket],
) -> Result<FlexFecPacket, RtpError> {
    if media_packets.is_empty() {
        return Err(RtpError::FecPacket(
            "cannot generate FlexFEC from empty group",
        ));
    }
    let sn_base = media_packets[0].header.sequence_number;
    let mut max_off = 0u16;
    let mut max_len = 0usize;
    for pkt in media_packets {
        if pkt.header.ssrc != protected_ssrc {
            return Err(RtpError::FecPacket("FlexFEC group mixes SSRCs"));
        }
        let raw = pkt.encode_to_bytes()?;
        if raw.len() < 12 {
            return Err(RtpError::FecPacket("RTP packet shorter than 12 bytes"));
        }
        let post_fixed = &raw[12..];
        let off = pkt.header.sequence_number.wrapping_sub(sn_base);
        if off >= 109 {
            return Err(RtpError::FecPacket("FlexFEC sequence span exceeds 109"));
        }
        max_off = max_off.max(off);
        max_len = max_len.max(post_fixed.len());
    }
    let bit_len: u8 = if max_off < 15 {
        15
    } else if max_off < 46 {
        46
    } else {
        109
    };
    let mut mask_bits = 0u128;
    let mut p_rec = false;
    let mut x_rec = false;
    let mut cc_rec = 0u8;
    let mut m_rec = false;
    let mut pt_rec = 0u8;
    let mut ts_rec = 0u32;
    let mut len_rec = 0u16;
    let mut repair = vec![0u8; max_len];
    for pkt in media_packets {
        let raw = pkt.encode_to_bytes()?;
        let post_fixed = &raw[12..];
        let off = pkt.header.sequence_number.wrapping_sub(sn_base) as u32;
        mask_bits |= 1u128 << (u32::from(bit_len) - 1 - off);
        p_rec ^= (raw[0] & 0x20) != 0;
        x_rec ^= (raw[0] & 0x10) != 0;
        cc_rec ^= raw[0] & 0x0F;
        m_rec ^= (raw[1] & 0x80) != 0;
        pt_rec ^= raw[1] & 0x7F;
        ts_rec ^= pkt.header.timestamp;
        len_rec ^= post_fixed.len() as u16;
        xor_slice(&mut repair, post_fixed);
    }
    Ok(FlexFecPacket {
        r_bit: false,
        f_bit: false,
        p_recovery: p_rec,
        x_recovery: x_rec,
        cc_recovery: cc_rec,
        m_recovery: m_rec,
        pt_recovery: pt_rec,
        length_recovery: len_rec,
        ts_recovery: ts_rec,
        ssrc_count: 1,
        protected_ssrc,
        mask: FlexFecMask::Flexible {
            sn_base,
            mask_bits,
            bit_len,
        },
        repair_payload: Bytes::from(repair),
    })
}

/// Recover a single missing packet on `fec.protected_ssrc` if exactly one protected sequence is absent.
pub fn recover_flexfec(
    fec: &FlexFecPacket,
    received: &[&RtpTrivialPacket],
) -> Result<Option<RtpTrivialPacket>, RtpError> {
    let mut missing_seq = None;
    let mut present = Vec::new();
    let mut any_protected = false;
    for seq in fec.mask.protected_sequences_iter() {
        any_protected = true;
        if let Some(pkt) = received
            .iter()
            .copied()
            .find(|p| p.header.ssrc == fec.protected_ssrc && p.header.sequence_number == seq)
        {
            present.push(pkt);
        } else if missing_seq.is_none() {
            missing_seq = Some(seq);
        } else {
            return Ok(None);
        }
    }
    if !any_protected {
        return Ok(None);
    }
    let Some(target_seq) = missing_seq else {
        return Ok(None);
    };
    let mut p_rec = fec.p_recovery;
    let mut x_rec = fec.x_recovery;
    let mut cc_rec = fec.cc_recovery;
    let mut m_rec = fec.m_recovery;
    let mut pt_rec = fec.pt_recovery;
    let mut ts_rec = fec.ts_recovery;
    let mut len_rec = fec.length_recovery;
    let mut payload_buf = fec.repair_payload.to_vec();
    for pkt in present {
        let raw = pkt.encode_to_bytes()?;
        if raw.len() < 12 {
            return Err(RtpError::FecPacket("RTP packet shorter than 12 bytes"));
        }
        let post_fixed = &raw[12..];
        p_rec ^= (raw[0] & 0x20) != 0;
        x_rec ^= (raw[0] & 0x10) != 0;
        cc_rec ^= raw[0] & 0x0F;
        m_rec ^= (raw[1] & 0x80) != 0;
        pt_rec ^= raw[1] & 0x7F;
        ts_rec ^= pkt.header.timestamp;
        len_rec ^= post_fixed.len() as u16;
        if post_fixed.len() > payload_buf.len() {
            return Err(RtpError::FecPacket(
                "FlexFEC media packet exceeds repair payload",
            ));
        }
        xor_slice(&mut payload_buf, post_fixed);
    }
    let target_len = usize::from(len_rec);
    if target_len > payload_buf.len() {
        return Err(RtpError::FecPacket(
            "FlexFEC recovered length exceeds repair payload",
        ));
    }
    payload_buf.truncate(target_len);
    let mut full = Vec::with_capacity(12 + target_len);
    full.push(0x80 | (u8::from(p_rec) << 5) | (u8::from(x_rec) << 4) | (cc_rec & 0x0F));
    full.push((u8::from(m_rec) << 7) | (pt_rec & 0x7F));
    full.extend_from_slice(&target_seq.to_be_bytes());
    full.extend_from_slice(&ts_rec.to_be_bytes());
    full.extend_from_slice(&fec.protected_ssrc.to_be_bytes());
    full.extend_from_slice(&payload_buf);
    Ok(Some(RtpTrivialPacket::decode_exact(Bytes::from(full))?))
}

#[cfg(test)]
mod tests {
    use crate::header::{
        PayloadType, RtpHeaderBuilder, RtpHeaderExtension, RtpHeaderExtensionEntry,
    };
    use wire_codec::{TextInspect, WireDecode, WireInspect};

    use super::*;

    fn mk(ssrc: u32, seq: u16, ts: u32, payload: &'static [u8]) -> RtpTrivialPacket {
        let pt = PayloadType::try_from(96u8).unwrap();
        RtpTrivialPacket::new(
            RtpHeaderBuilder::new(pt)
                .sequence_number(seq)
                .timestamp(ts)
                .ssrc(ssrc)
                .build(),
            Bytes::from_static(payload),
        )
    }

    #[test]
    fn flexfec_repair_window_retains_a_complete_number_on_rejection() {
        use wire_codec::{NodeStatus, SyntaxValue};

        for (token, expected) in [
            ("00", SyntaxValue::UInt(0)),
            ("PRIVATE", SyntaxValue::Text("PRIVATE".into())),
        ] {
            let raw = format!("repair-window={token}");
            let report = FlexFecFmtp::inspect_text(&raw);
            assert_eq!(
                report.parsed.unwrap_err().to_string(),
                FlexFecFmtp::parse_text(&raw).unwrap_err().to_string()
            );
            let node = report.tree.find_by_path("repair_window_us").unwrap();
            assert_eq!(&raw[node.span.byte_range()], token);
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.value, expected);
            assert!(!report.tree.diagnostics[0].message.contains("PRIVATE"));
        }
    }

    #[test]
    fn flexfec_generate_inspect_recover_and_fmtp() {
        let p0 = mk(0xCAFE, 200, 9000, b"alpha");
        let p1 = mk(0xCAFE, 201, 12000, b"bravo-pkt");
        let p2 = mk(0xCAFE, 220, 15000, b"charlie"); // offset 20 => 46-bit cascaded mask
        let fec = generate_flexfec(0xCAFE, &[&p0, &p1, &p2]).unwrap();
        let raw = fec.encode_to_bytes().unwrap();
        let rep = FlexFecPacket::inspect_bytes(raw);
        let parsed = rep.parsed.unwrap();
        assert_eq!(parsed.protected_sequences(), vec![200, 201, 220]);
        let pt = rep.tree.find_by_path("header_flags.pt_recovery").unwrap();
        assert_eq!(
            pt.desc.semantics.domain,
            Some(wire_codec::ValueDomain::Contextual)
        );
        assert!(pt.desc.semantics.values.is_none());
        let mask = rep.tree.find_by_path("mask.mask_word_0.mask_bits").unwrap();
        assert_eq!(
            mask.desc.semantics.domain,
            Some(wire_codec::ValueDomain::Bitmask)
        );
        assert_eq!(
            rep.tree
                .find_by_path("protected_ssrc")
                .unwrap()
                .span
                .byte_range(),
            12..16
        );
        assert_eq!(
            rep.tree
                .find_by_path("mask.sn_base")
                .unwrap()
                .span
                .byte_range(),
            16..18
        );
        assert!(rep.tree.find_by_path("mask.mask_word_0.k_bit").is_some());
        assert!(rep.tree.find_by_path("mask.mask_word_1.k_bit").is_some());

        let rec = recover_flexfec(&parsed, &[&p0, &p2]).unwrap().unwrap();
        assert_eq!(rec.header.ssrc, 0xCAFE);
        assert_eq!(rec.header.sequence_number, 201);
        assert_eq!(rec.payload.as_ref(), b"bravo-pkt");

        // Verify RFC 8285 mid extension survives FlexFEC recovery.
        let ext = RtpHeaderExtension::from_one_byte_entries(&[RtpHeaderExtensionEntry {
            id: 1,
            payload: Bytes::from_static(b"0"),
        }])
        .unwrap();
        let p_ext = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(PayloadType::try_from(96u8).unwrap())
                .sequence_number(202)
                .timestamp(13_500)
                .ssrc(0xCAFE)
                .extension(ext)
                .build(),
            Bytes::from_static(b"ext-media"),
        );
        let fec_ext = generate_flexfec(0xCAFE, &[&p0, &p_ext]).unwrap();
        let rec_ext = recover_flexfec(&fec_ext, &[&p0]).unwrap().unwrap();
        assert_eq!(rec_ext.header.sequence_number, 202);
        assert_eq!(
            rec_ext.header.get_extension_payload(1).as_deref(),
            Some(b"0".as_slice())
        );
        assert_eq!(rec_ext.payload.as_ref(), b"ext-media");

        // R=1 rejected.
        let mut bad = fec.encode_to_bytes().unwrap().to_vec();
        bad[0] |= 0x80;
        assert!(FlexFecPacket::decode_exact(Bytes::from(bad)).is_err());

        let fmtp = FlexFecFmtp::inspect_text("repair-window=200000");
        assert_eq!(fmtp.parsed.unwrap().repair_window_us, 200_000);
        assert_eq!(
            fmtp.tree.find_by_path("repair_window_us").unwrap().value,
            wire_codec::SyntaxValue::UInt(200_000)
        );

        // RFC 8627 §4.2.2.2 F=1 row/column mask validation.
        let row_mask = FlexFecMask::Grid {
            sn_base: 10,
            m_columns: 4,
            n_rows: 0,
        };
        assert_eq!(row_mask.protected_sequences(), vec![10, 11, 12, 13]);
        let col_mask = FlexFecMask::Grid {
            sn_base: 10,
            m_columns: 3,
            n_rows: 4,
        };
        assert_eq!(col_mask.protected_sequences(), vec![10, 13, 16, 19]);
        let row_n1 = FlexFecMask::Grid {
            sn_base: 10,
            m_columns: 3,
            n_rows: 1,
        };
        assert_eq!(row_n1.protected_sequences(), vec![10, 11, 12]);
        let bad_grid = FlexFecPacket {
            f_bit: true,
            mask: FlexFecMask::Grid {
                sn_base: 10,
                m_columns: 0,
                n_rows: 2,
            },
            ..parsed.clone()
        };
        assert!(bad_grid.encode_to_bytes().is_err());
        let wire_m0 = Bytes::from_static(&[
            0x40, 0x60, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0xCA, 0xFE, 0, 10, 0, 2,
        ]);
        assert!(FlexFecPacket::decode_exact(wire_m0).is_err());
    }
}
