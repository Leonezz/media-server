//! RFC 5109 ULPFEC (`ulpfec`) wire syntax, `WireInspect`, XOR parity generation, and recovery.

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{errors::RtpError, packet::RtpTrivialPacket};

/// ULPFEC Level-0 header and repair payload.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ulpfec_level0", spec = media_standards::RFC5109, syntax = "7.4")]
pub struct UlpFecLevelHeader {
    /// Length in bytes of the Level-0 FEC repair payload.
    #[wire(domain = Numeric)]
    pub protection_length: u16,
    /// Bitmask indicating protected RTP packets relative to sn_base.
    #[wire(domain = Bitmask, hex)]
    pub mask: u64,
    /// XOR parity bytes protecting RTP headers beyond the fixed header and payloads.
    #[wire(domain = Bytes)]
    pub fec_payload: Bytes,
}

/// Generic forward error correction packet header and Level-0 section.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ulpfec_packet", spec = media_standards::RFC5109, syntax = "7.3")]
#[wire_scope(
    fec_header_flags,
    doc = "First two octets carrying E, L, and RTP header recovery fields."
)]
pub struct UlpFecPacket {
    /// Extension flag, fixed to zero in this format.
    #[wire(domain = Fixed)]
    pub e_bit: bool,
    /// Long-mask flag selecting a 48-bit mask (1) or 16-bit mask (0).
    #[wire(domain = Flag)]
    pub l_bit: bool,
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
    /// Lowest RTP sequence number protected by this FEC packet.
    #[wire(domain = Numeric)]
    pub sn_base: u16,
    /// XOR of the 32-bit timestamps across the protected RTP packets.
    #[wire(domain = Contextual, hex)]
    pub ts_recovery: u32,
    /// XOR recovery value for the protected RTP payload lengths.
    #[wire(domain = Contextual)]
    pub length_recovery: u16,
    /// ULP Level-0 header and parity payload.
    #[wire(domain = Structure)]
    pub level0: UlpFecLevelHeader,
}

impl UlpFecPacket {
    /// Return the protected RTP sequence numbers derived from `sn_base` and Level-0 `mask`.
    pub fn protected_sequences(&self) -> Vec<u16> {
        let bits = if self.l_bit { 48u32 } else { 16u32 };
        let mut out = Vec::new();
        for i in 0..bits {
            if (self.level0.mask >> (bits - 1 - i)) & 1 == 1 {
                out.push(self.sn_base.wrapping_add(i as u16));
            }
        }
        out
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, RtpError> {
        let (e_bit, l_bit, p_recovery, x_recovery, cc_recovery, m_recovery, pt_recovery) =
            cursor.msb_fields::<2, _, _, _, _>(Self::F.fec_header_flags, |bc| {
                let e = bc.bit(Self::F.e_bit)?;
                if e {
                    return Err(RtpError::FecPacket("RFC 5109 E bit must be 0"));
                }
                let l = bc.bit(Self::F.l_bit)?;
                let p = bc.bit(Self::F.p_recovery)?;
                let x = bc.bit(Self::F.x_recovery)?;
                let cc = bc.u8_bits(Self::F.cc_recovery, 4)?;
                let m = bc.bit(Self::F.m_recovery)?;
                let pt = bc.u8_bits(Self::F.pt_recovery, 7)?;
                Ok::<_, RtpError>((e, l, p, x, cc, m, pt))
            })?;
        let sn_base = cursor.u16_be(Self::F.sn_base)?;
        let ts_recovery = cursor.u32_be(Self::F.ts_recovery)?;
        let length_recovery = cursor.u16_be(Self::F.length_recovery)?;
        let level0 = cursor.scope(Self::F.level0, |lc| {
            let protection_length = lc.u16_be(UlpFecLevelHeader::F.protection_length)?;
            let mask = if l_bit {
                lc.try_map_bytes(UlpFecLevelHeader::F.mask, 6, |b| {
                    Ok::<_, RtpError>(
                        (u64::from(b[0]) << 40)
                            | (u64::from(b[1]) << 32)
                            | (u64::from(b[2]) << 24)
                            | (u64::from(b[3]) << 16)
                            | (u64::from(b[4]) << 8)
                            | u64::from(b[5]),
                    )
                })?
            } else {
                u64::from(lc.u16_be(UlpFecLevelHeader::F.mask)?)
            };
            let take = usize::from(protection_length);
            if lc.remaining() < take {
                return Err(RtpError::FecPacket(
                    "ULPFEC protection_length exceeds remaining bytes",
                ));
            }
            let fec_payload = lc.bytes(UlpFecLevelHeader::F.fec_payload, take)?;
            Ok::<_, RtpError>(UlpFecLevelHeader {
                protection_length,
                mask,
                fec_payload,
            })
        })?;
        Ok(Self {
            e_bit,
            l_bit,
            p_recovery,
            x_recovery,
            cc_recovery,
            m_recovery,
            pt_recovery,
            sn_base,
            ts_recovery,
            length_recovery,
            level0,
        })
    }

    pub fn encode_to_bytes(&self) -> Result<Bytes, RtpError> {
        let mut buf = BytesMut::with_capacity(
            14 + usize::from(self.l_bit) * 4 + self.level0.fec_payload.len(),
        );
        self.encode(&mut ByteWriter::new(&mut buf))?;
        Ok(buf.freeze())
    }
}

impl WireInspect for UlpFecPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for UlpFecPacket {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for UlpFecPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.e_bit {
            return Err(RtpError::FecPacket("RFC 5109 E bit must be 0"));
        }
        if usize::from(self.level0.protection_length) != self.level0.fec_payload.len() {
            return Err(RtpError::FecPacket(
                "ULPFEC protection_length does not match payload bytes",
            ));
        }
        let b0 = (u8::from(self.l_bit) << 6)
            | (u8::from(self.p_recovery) << 5)
            | (u8::from(self.x_recovery) << 4)
            | (self.cc_recovery & 0x0F);
        let b1 = (u8::from(self.m_recovery) << 7) | (self.pt_recovery & 0x7F);
        writer.write_u8(b0);
        writer.write_u8(b1);
        writer.write_u16_be(self.sn_base);
        writer.write_u32_be(self.ts_recovery);
        writer.write_u16_be(self.length_recovery);
        writer.write_u16_be(self.level0.protection_length);
        if self.l_bit {
            writer.write_u16_be(((self.level0.mask >> 32) & 0xFFFF) as u16);
            writer.write_u32_be((self.level0.mask & 0xFFFF_FFFF) as u32);
        } else {
            writer.write_u16_be((self.level0.mask & 0xFFFF) as u16);
        }
        writer.write_slice(&self.level0.fec_payload);
        Ok(())
    }
}

fn xor_slice(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.iter_mut().zip(src.iter()) {
        *d ^= *s;
    }
}

/// Generate a single-level RFC 5109 ULPFEC packet protecting `media_packets` (up to 48-seq span).
pub fn generate_ulpfec(media_packets: &[&RtpTrivialPacket]) -> Result<UlpFecPacket, RtpError> {
    if media_packets.is_empty() {
        return Err(RtpError::FecPacket(
            "cannot generate ULPFEC from empty group",
        ));
    }
    let sn_base = media_packets[0].header.sequence_number;
    let mut max_offset = 0u16;
    let mut max_len = 0usize;
    for pkt in media_packets {
        let raw = pkt.encode_to_bytes()?;
        if raw.len() < 12 {
            return Err(RtpError::FecPacket("RTP packet shorter than 12 bytes"));
        }
        let post_fixed = &raw[12..];
        let off = pkt.header.sequence_number.wrapping_sub(sn_base);
        if off >= 48 {
            return Err(RtpError::FecPacket("ULPFEC sequence span exceeds 48"));
        }
        max_offset = max_offset.max(off);
        max_len = max_len.max(post_fixed.len());
    }
    let l_bit = max_offset >= 16;
    let mask_bits = if l_bit { 48u32 } else { 16u32 };
    let mut mask = 0u64;
    let mut p_rec = false;
    let mut x_rec = false;
    let mut cc_rec = 0u8;
    let mut m_rec = false;
    let mut pt_rec = 0u8;
    let mut ts_rec = 0u32;
    let mut len_rec = 0u16;
    let mut fec_payload = vec![0u8; max_len];

    for pkt in media_packets {
        let raw = pkt.encode_to_bytes()?;
        let post_fixed = &raw[12..];
        let off = pkt.header.sequence_number.wrapping_sub(sn_base) as u32;
        mask |= 1u64 << (mask_bits - 1 - off);
        p_rec ^= (raw[0] & 0x20) != 0;
        x_rec ^= (raw[0] & 0x10) != 0;
        cc_rec ^= raw[0] & 0x0F;
        m_rec ^= (raw[1] & 0x80) != 0;
        pt_rec ^= raw[1] & 0x7F;
        ts_rec ^= pkt.header.timestamp;
        len_rec ^= post_fixed.len() as u16;
        xor_slice(&mut fec_payload, post_fixed);
    }

    Ok(UlpFecPacket {
        e_bit: false,
        l_bit,
        p_recovery: p_rec,
        x_recovery: x_rec,
        cc_recovery: cc_rec,
        m_recovery: m_rec,
        pt_recovery: pt_rec,
        sn_base,
        ts_recovery: ts_rec,
        length_recovery: len_rec,
        level0: UlpFecLevelHeader {
            protection_length: max_len as u16,
            mask,
            fec_payload: Bytes::from(fec_payload),
        },
    })
}

/// Recover a single missing media packet covered by `fec` if exactly one protected sequence is absent.
pub fn recover_ulpfec(
    fec: &UlpFecPacket,
    media_ssrc: u32,
    received: &[&RtpTrivialPacket],
) -> Result<Option<RtpTrivialPacket>, RtpError> {
    let protected = fec.protected_sequences();
    if protected.is_empty() {
        return Ok(None);
    }
    let mut missing_seq: Option<u16> = None;
    let mut present = Vec::with_capacity(protected.len());
    for seq in protected {
        if let Some(pkt) = received
            .iter()
            .copied()
            .find(|p| p.header.ssrc == media_ssrc && p.header.sequence_number == seq)
        {
            present.push(pkt);
        } else if missing_seq.is_none() {
            missing_seq = Some(seq);
        } else {
            return Ok(None);
        }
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
    let mut payload_buf = fec.level0.fec_payload.to_vec();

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
                "ULPFEC media packet exceeds protection_length",
            ));
        }
        xor_slice(&mut payload_buf, post_fixed);
    }
    let target_len = usize::from(len_rec);
    if target_len > payload_buf.len() {
        return Err(RtpError::FecPacket(
            "ULPFEC recovered length exceeds protection_length",
        ));
    }
    payload_buf.truncate(target_len);
    let mut full = Vec::with_capacity(12 + target_len);
    full.push(0x80 | (u8::from(p_rec) << 5) | (u8::from(x_rec) << 4) | (cc_rec & 0x0F));
    full.push((u8::from(m_rec) << 7) | (pt_rec & 0x7F));
    full.extend_from_slice(&target_seq.to_be_bytes());
    full.extend_from_slice(&ts_rec.to_be_bytes());
    full.extend_from_slice(&media_ssrc.to_be_bytes());
    full.extend_from_slice(&payload_buf);
    Ok(Some(RtpTrivialPacket::decode_exact(Bytes::from(full))?))
}

#[cfg(test)]
mod tests {
    use crate::header::{
        PayloadType, RtpHeaderBuilder, RtpHeaderExtension, RtpHeaderExtensionEntry,
    };
    use wire_codec::{WireDecode, WireInspect};

    use super::*;

    fn mk(seq: u16, ts: u32, payload: &'static [u8]) -> RtpTrivialPacket {
        let pt = PayloadType::try_from(96u8).unwrap();
        RtpTrivialPacket::new(
            RtpHeaderBuilder::new(pt)
                .sequence_number(seq)
                .timestamp(ts)
                .ssrc(0x1234)
                .build(),
            Bytes::from_static(payload),
        )
    }

    #[test]
    fn ulpfec_generate_inspect_recover_and_reject_e_bit() {
        let p0 = mk(100, 1000, b"hello!");
        let p1 = mk(101, 4000, b"world");
        let p2 = mk(102, 7000, b"xyz12345");
        let fec = generate_ulpfec(&[&p0, &p1, &p2]).unwrap();
        let raw = fec.encode_to_bytes().unwrap();
        let rep = UlpFecPacket::inspect_bytes(raw);
        let parsed = rep.parsed.unwrap();
        assert_eq!(parsed.sn_base, 100);
        assert_eq!(parsed.protected_sequences(), vec![100, 101, 102]);
        assert_eq!(
            rep.tree.find_by_path("sn_base").unwrap().span.byte_range(),
            2..4
        );

        let rec = recover_ulpfec(&parsed, 0x1234, &[&p0, &p2])
            .unwrap()
            .unwrap();
        assert_eq!(rec.header.sequence_number, 101);
        assert_eq!(rec.header.timestamp, 4000);
        assert_eq!(rec.payload.as_ref(), b"world");

        // E=1 rejected.
        let bad = Bytes::from_static(&[0x80, 0x60, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(UlpFecPacket::decode_exact(bad).is_err());

        // L=1 (48-bit mask) produces a single 6-byte mask node spanning bytes 12..18.
        let p_far = mk(125, 99_000, b"far");
        let fec_long = generate_ulpfec(&[&p0, &p_far]).unwrap();
        assert!(fec_long.l_bit);
        let raw_long = fec_long.encode_to_bytes().unwrap();
        let rep_long = UlpFecPacket::inspect_bytes(raw_long.clone());
        assert!(rep_long.parsed.is_ok());
        assert_eq!(
            rep_long
                .tree
                .find_by_path("level0.mask")
                .unwrap()
                .span
                .byte_range(),
            12..18
        );
        // Truncation parity at mask boundary.
        let trunc = raw_long.slice(..15);
        assert!(UlpFecPacket::decode_exact(trunc.clone()).is_err());
        assert!(UlpFecPacket::inspect_bytes(trunc).parsed.is_err());
    }

    #[test]
    fn ulpfec_preserves_rfc8285_header_extension_on_recovery() {
        let ext = RtpHeaderExtension::from_one_byte_entries(&[RtpHeaderExtensionEntry {
            id: 1,
            payload: Bytes::from_static(b"0"),
        }])
        .unwrap();
        let pt = PayloadType::try_from(96u8).unwrap();
        let p0 = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(pt)
                .sequence_number(200)
                .timestamp(90_000)
                .ssrc(0xAABB)
                .extension(ext.clone())
                .build(),
            Bytes::from_static(b"alpha"),
        );
        let p1 = mk(201, 93_000, b"beta-packet");
        let p1_same_ssrc = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(pt)
                .sequence_number(201)
                .timestamp(93_000)
                .ssrc(0xAABB)
                .build(),
            p1.payload.clone(),
        );
        let fec = generate_ulpfec(&[&p0, &p1_same_ssrc]).unwrap();
        let rec = recover_ulpfec(&fec, 0xAABB, &[&p1_same_ssrc])
            .unwrap()
            .unwrap();
        assert_eq!(rec.header.sequence_number, 200);
        assert_eq!(rec.header.timestamp, 90_000);
        assert_eq!(
            rec.header.get_extension_payload(1).as_deref(),
            Some(b"0".as_slice())
        );
        assert_eq!(rec.payload.as_ref(), b"alpha");
    }

    #[test]
    fn recover_ulpfec_ignores_packets_from_other_ssrcs() {
        let pt = PayloadType::try_from(96u8).unwrap();
        let make = |ssrc, seq, ts, data: &'static [u8]| {
            RtpTrivialPacket::new(
                RtpHeaderBuilder::new(pt)
                    .ssrc(ssrc)
                    .sequence_number(seq)
                    .timestamp(ts)
                    .build(),
                Bytes::from_static(data),
            )
        };
        let a0 = make(0x1111, 10, 1000, b"layer-a-0");
        let a1 = make(0x1111, 11, 4000, b"layer-a-1");
        let b0 = make(0x2222, 10, 9999, b"WRONG-SRC");
        let fec_a = generate_ulpfec(&[&a0, &a1]).unwrap();

        // b0 (wrong SSRC, seq 10) must be ignored, leaving only a1 present so a0 is cleanly recovered.
        let rec_a0 = recover_ulpfec(&fec_a, 0x1111, &[&b0, &a1])
            .unwrap()
            .unwrap();
        assert_eq!(rec_a0.header.ssrc, 0x1111);
        assert_eq!(rec_a0.header.sequence_number, 10);
        assert_eq!(rec_a0.header.timestamp, 1000);
        assert_eq!(rec_a0.payload.as_ref(), b"layer-a-0");

        // With both b0 and a0 present, recovery MUST select a0 and reproduce a1 exactly.
        let rec = recover_ulpfec(&fec_a, 0x1111, &[&b0, &a0])
            .unwrap()
            .unwrap();
        assert_eq!(rec.header.ssrc, 0x1111);
        assert_eq!(rec.header.sequence_number, 11);
        assert_eq!(rec.header.timestamp, 4000);
        assert_eq!(rec.payload.as_ref(), b"layer-a-1");
    }
}
