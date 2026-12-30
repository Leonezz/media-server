//! RFC 2198 RTP Payload for Redundant Audio/Video Data (`red`) syntax, `WireInspect`, and `fmtp`.

use std::{fmt, str::FromStr};

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, DelimitedFields, StructSchema, TextCursor,
    TextInspect, WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::{errors::RtpError, header::PayloadType, packet::RtpTrivialPacket};

pub const MAX_RED_BLOCKS: usize = 8;

/// Parsed `a=fmtp:<red-pt> <pt0>/<pt1>/...` parameter list.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "red_fmtp", spec = media_standards::RFC2198, syntax = "5")]
#[wire_transient(
    separator,
    domain = Fixed,
    doc = "Slash delimiter separating redundant encoding payload types."
)]
#[wire_transient(
    padding,
    local,
    doc = "Leading or trailing ASCII whitespace around the fmtp value."
)]
pub struct RedFmtp {
    /// Ordered payload types referenced by the redundant encoding format parameter.
    #[wire(domain = Negotiated)]
    pub encodings: Vec<u8>,
}

impl TextInspect for RedFmtp {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        cursor.with_trimmed_str(Self::F.padding, |c, raw| {
            if raw.is_empty() {
                return Err(RtpError::FecPacket("empty RED fmtp payload-type list"));
            }
            let mut fields = DelimitedFields::new(raw, '/', Self::F.separator);
            let mut encodings = Vec::new();
            let mut idx = 0u32;
            while let Some(part) = fields.next(c) {
                if idx as usize >= MAX_RED_BLOCKS {
                    return Err(RtpError::FecPacket("RED fmtp exceeds MAX_RED_BLOCKS"));
                }
                let pt = c.try_map_checked_uint_str(
                    Self::F.encodings,
                    part,
                    |s| {
                        s.parse::<u8>()
                            .map_err(|_| RtpError::FecPacket("invalid RED fmtp payload type"))
                    },
                    |v| {
                        if v > 127 {
                            return Err(RtpError::FecPacket("RED payload type must be 0..=127"));
                        }
                        Ok(v)
                    },
                )?;
                encodings.push(pt);
                idx += 1;
            }
            Ok(Self { encodings })
        })
    }
}

impl FromStr for RedFmtp {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl fmt::Display for RedFmtp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, pt) in self.encodings.iter().enumerate() {
            if i > 0 {
                f.write_str("/")?;
            }
            write!(f, "{pt}")?;
        }
        Ok(())
    }
}

/// Single redundant or primary block header in a RED RTP payload.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "red_block_header", spec = media_standards::RFC2198, syntax = "3")]
pub struct RedBlockHeader {
    /// Continuation flag set to 1 when another block header follows.
    #[wire(domain = Flag)]
    pub f_bit: bool,
    /// Payload type of the encoded data block.
    #[wire(domain = Negotiated)]
    pub block_pt: u8,
    /// Unsigned 14-bit timestamp offset relative to the RTP header timestamp.
    #[wire(domain = Numeric)]
    pub timestamp_offset: Option<u16>,
    /// Length in bytes of the redundant data block payload.
    #[wire(domain = Numeric)]
    pub block_length: Option<u16>,
}

/// Decoded redundant or primary media block from a RED payload.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "red_block", spec = media_standards::RFC2198, syntax = "3")]
pub struct RedBlock {
    /// Payload type of the encoded data block.
    #[wire(domain = Negotiated)]
    pub pt: u8,
    /// Timestamp offset relative to the RTP header timestamp for redundant blocks.
    #[wire(domain = Numeric)]
    pub timestamp_offset: Option<u16>,
    /// Encoded payload bytes for this block.
    #[wire(domain = Opaque)]
    pub payload: Bytes,
}

/// Redundant audio or video RTP payload containing block headers and data blocks.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "red_packet", spec = media_standards::RFC2198, syntax = "3")]
#[wire_scope(
    headers,
    doc = "Sequence of block headers terminated by a header with F=0."
)]
#[wire_scope(
    payloads,
    doc = "Sequence of block payloads corresponding to the headers."
)]
pub struct RedPacket {
    /// Ordered redundant blocks followed by the primary block.
    #[wire(domain = Structure)]
    pub blocks: Vec<RedBlock>,
}

impl RedPacket {
    /// Wrap redundant blocks (`(pt, timestamp_offset, payload)`) plus one primary `(pt, payload)`.
    pub fn encode_blocks(
        redundant: &[(u8, u16, &[u8])],
        primary_pt: u8,
        primary_payload: &[u8],
    ) -> Result<Bytes, RtpError> {
        if redundant.len() + 1 > MAX_RED_BLOCKS {
            return Err(RtpError::FecPacket("RED packet exceeds MAX_RED_BLOCKS"));
        }
        if primary_pt > 127 {
            return Err(RtpError::FecPacket("RED primary PT must be 0..=127"));
        }
        let mut cap = 1 + primary_payload.len();
        for &(pt, ts_off, body) in redundant {
            if pt > 127 || ts_off >= (1 << 14) || body.len() >= (1 << 10) {
                return Err(RtpError::FecPacket("RED block field out of range"));
            }
            cap += 4 + body.len();
        }
        let mut buf = BytesMut::with_capacity(cap);
        let mut w = ByteWriter::new(&mut buf);
        for &(pt, ts_off, body) in redundant {
            let word = (1u32 << 31)
                | (u32::from(pt) << 24)
                | (u32::from(ts_off) << 10)
                | (body.len() as u32);
            w.write_u32_be(word);
        }
        w.write_u8(primary_pt & 0x7F);
        for &(_, _, body) in redundant {
            w.write_slice(body);
        }
        w.write_slice(primary_payload);
        Ok(buf.freeze())
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, RtpError> {
        let mut hdrs: Vec<(u8, Option<u16>, Option<usize>)> = Vec::new();
        let mut total_redundant_len = 0usize;
        cursor.scope(Self::F.headers, |hc| {
            loop {
                let idx = hdrs.len();
                if idx >= MAX_RED_BLOCKS {
                    return Err(RtpError::FecPacket(
                        "RED header count exceeds MAX_RED_BLOCKS",
                    ));
                }
                let entry = hc.scope_indexed(Self::F.headers, idx as u32, |ehc| {
                    let (f_bit, pt) =
                        ehc.msb_fields::<1, _, _, _, _>(RedBlockHeader::F.block_pt, |bc| {
                            let f = bc.bit(RedBlockHeader::F.f_bit)?;
                            let pt = bc.u8_bits(RedBlockHeader::F.block_pt, 7)?;
                            Ok::<_, RtpError>((f, pt))
                        })?;
                    if !f_bit {
                        return Ok::<_, RtpError>((pt, None, None));
                    }
                    let (ts_off, block_len) =
                        ehc.msb_fields::<3, _, _, _, _>(RedBlockHeader::F.block_length, |bc| {
                            let ts = bc.u16_bits(RedBlockHeader::F.timestamp_offset, 14)?;
                            let len = bc.u16_bits(RedBlockHeader::F.block_length, 10)?;
                            Ok::<_, RtpError>((ts, len))
                        })?;
                    Ok((pt, Some(ts_off), Some(usize::from(block_len))))
                })?;
                if let Some(len) = entry.2 {
                    total_redundant_len = total_redundant_len.saturating_add(len);
                    hdrs.push(entry);
                } else {
                    hdrs.push(entry);
                    break;
                }
            }
            Ok::<_, RtpError>(())
        })?;
        if hdrs.is_empty() || hdrs.last().is_some_and(|h| h.2.is_some()) {
            return Err(RtpError::FecPacket(
                "RED packet missing terminating F=0 header",
            ));
        }
        if cursor.remaining() < total_redundant_len {
            return Err(RtpError::FecPacket(
                "RED block lengths exceed remaining packet bytes",
            ));
        }
        let blocks = cursor.scope(Self::F.payloads, |pc| {
            let mut out = Vec::with_capacity(hdrs.len());
            for (idx, (pt, ts_off, len_opt)) in hdrs.into_iter().enumerate() {
                let payload = pc.scope_indexed(RedPacket::F.blocks, idx as u32, |bc| {
                    let n = len_opt.unwrap_or_else(|| bc.remaining());
                    bc.bytes(RedBlock::F.payload, n)
                })?;
                out.push(RedBlock {
                    pt,
                    timestamp_offset: ts_off,
                    payload,
                });
            }
            Ok::<_, RtpError>(out)
        })?;
        Ok(Self { blocks })
    }
}

impl WireInspect for RedPacket {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for RedPacket {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for RedPacket {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.blocks.is_empty() {
            return Err(RtpError::FecPacket("cannot encode empty RED packet"));
        }
        let split = self.blocks.len() - 1;
        let redundant: Vec<(u8, u16, &[u8])> = self.blocks[..split]
            .iter()
            .map(|b| (b.pt, b.timestamp_offset.unwrap_or(0), b.payload.as_ref()))
            .collect();
        let primary = &self.blocks[split];
        let encoded = Self::encode_blocks(&redundant, primary.pt, &primary.payload)?;
        writer.write_slice(&encoded);
        Ok(())
    }
}

/// Encapsulate a primary RTP packet and optional redundant blocks into an RFC 2198 `RED` RTP packet.
pub fn wrap_red_packet(
    primary: &RtpTrivialPacket,
    red_pt: PayloadType,
    redundant: &[(u8, u16, &[u8])],
) -> Result<RtpTrivialPacket, RtpError> {
    let payload =
        RedPacket::encode_blocks(redundant, primary.header.payload_type(), &primary.payload)?;
    let mut header = primary.header.clone();
    header.set_payload_type(red_pt);
    // RED changes the payload length. Re-aligning it would change the P bit
    // or trailer of the primary packet used for FEC.
    Ok(RtpTrivialPacket::new(header, payload).with_padding(primary.padding_len()))
}

/// Redundant RFC 2198 block tuple `(payload_type, timestamp_offset, payload)`.
pub type RedRedundantBlock = (u8, u16, Bytes);

/// Parse an incoming RFC 2198 `RED` RTP packet and extract the primary `RtpTrivialPacket`
/// together with all redundant `(pt, ts_offset, payload)` blocks.
pub fn unwrap_red_packet(
    red_pkt: &RtpTrivialPacket,
) -> Result<(RtpTrivialPacket, Vec<RedRedundantBlock>), RtpError> {
    let parsed = RedPacket::decode_exact(red_pkt.payload.clone())?;
    let mut blocks = parsed.blocks;
    let primary = blocks
        .pop()
        .ok_or(RtpError::FecPacket("RED packet missing primary block"))?;
    let pt = PayloadType::try_from(primary.pt)
        .map_err(|_| RtpError::FecPacket("invalid RED primary payload type"))?;
    let mut header = red_pkt.header.clone();
    header.set_payload_type(pt);
    let redundant = blocks
        .into_iter()
        .map(|b| (b.pt, b.timestamp_offset.unwrap_or(0), b.payload))
        .collect();
    Ok((
        RtpTrivialPacket::new(header, primary.payload).with_padding(red_pkt.padding_len()),
        redundant,
    ))
}

#[cfg(test)]
mod tests {
    use wire_codec::{BitHit, BitPos, TextInspect, WireDecode, WireInspect};

    use super::*;
    use crate::header::{ONE_BYTE_EXTENSION_PROFILE, RtpHeaderBuilder, RtpHeaderExtension};

    #[test]
    fn red_wire_roundtrip_preserves_primary_padding_and_packet_bytes() {
        let audio_history: &[(u8, u16, &[u8])] = &[(111, 960, b"prev")];
        let data = Bytes::from_static(b"abcdefg");
        for (primary_pt, red_pt, history, overhead) in
            [(96u8, 116u8, &[][..], 1usize), (111, 63, audio_history, 9)]
        {
            let red_pt = PayloadType::try_from(red_pt).unwrap();
            let extension = RtpHeaderExtension::try_new(
                ONE_BYTE_EXTENSION_PROFILE,
                Bytes::from_static(&[0x31, 1, 2, 0]),
            )
            .unwrap();
            let header = RtpHeaderBuilder::new(PayloadType::try_from(primary_pt).unwrap())
                .marker(true)
                .sequence_number(42)
                .timestamp(9_000)
                .ssrc(7)
                .extension(extension)
                .build();
            for len in 4..=7 {
                for padding in [None, Some(0), Some(1), Some(5)] {
                    let mut primary = RtpTrivialPacket::new(header.clone(), data.slice(..len));
                    if let Some(count) = padding {
                        primary = primary.with_padding(count);
                    }
                    let original = primary.encode_to_bytes().unwrap();
                    let red = wrap_red_packet(&primary, red_pt, history).unwrap();
                    let wire = red.encode_to_bytes().unwrap();
                    assert_eq!(wire[0], original[0]);
                    assert_eq!(wire.len(), original.len() + overhead);
                    let received = RtpTrivialPacket::decode_exact(wire).unwrap();
                    assert_eq!(received.padding_len(), primary.padding_len());
                    let (media, blocks) = unwrap_red_packet(&received).unwrap();
                    assert_eq!(blocks.len(), history.len());
                    for ((pt, offset, bytes), &(want_pt, want_offset, want_bytes)) in
                        blocks.iter().zip(history)
                    {
                        assert_eq!(
                            (*pt, *offset, bytes.as_ref()),
                            (want_pt, want_offset, want_bytes)
                        );
                    }
                    assert_eq!(media.encode_to_bytes().unwrap(), original);
                }
            }
        }
    }

    #[test]
    fn red_packet_roundtrip_inspect_and_bounds() {
        let primary_pt = PayloadType::try_from(111u8).unwrap();
        let red_pt = PayloadType::try_from(63u8).unwrap();
        let primary = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(primary_pt)
                .sequence_number(10)
                .timestamp(960)
                .ssrc(1)
                .build(),
            Bytes::from_static(b"curr"),
        );
        let wrapped = wrap_red_packet(&primary, red_pt, &[(111, 960, b"prev")]).unwrap();
        let rep = RedPacket::inspect_bytes(wrapped.payload.clone());
        let parsed = rep.parsed.unwrap();
        assert_eq!(parsed.blocks.len(), 2);
        assert_eq!(parsed.blocks[0].pt, 111);
        assert_eq!(parsed.blocks[0].timestamp_offset, Some(960));
        assert_eq!(parsed.blocks[0].payload.as_ref(), b"prev");
        assert_eq!(parsed.blocks[1].payload.as_ref(), b"curr");
        let root = rep.tree.root().unwrap();
        assert_eq!(root.span.byte_range(), 0..wrapped.payload.len());
        assert!(matches!(
            rep.tree.node_at_bit(BitPos::from_total_bits(0, 0)),
            BitHit::Node(_)
        ));
        let (unwrapped, red_blocks) = unwrap_red_packet(&wrapped).unwrap();
        assert_eq!(unwrapped.payload.as_ref(), b"curr");
        assert_eq!(red_blocks.len(), 1);

        // Missing terminating F=0 header rejected.
        assert!(RedPacket::decode_exact(Bytes::from_static(&[0x80, 0x00, 0x00, 0x01])).is_err());
        // Declared block length larger than remaining rejected.
        assert!(
            RedPacket::decode_exact(Bytes::from_static(&[0xEF, 0x00, 0x00, 0x0A, 0x6F, 0x01]))
                .is_err()
        );

        let fmtp = RedFmtp::inspect_text("111/111");
        assert_eq!(fmtp.parsed.unwrap().encodings, vec![111, 111]);
        assert!(RedFmtp::parse_text("128").is_err());

        // Indexed header scopes + trimmed separator spans + truncation parity.
        assert!(rep.tree.find_by_path("headers.headers[0]").is_some());
        assert!(rep.tree.find_by_path("headers.headers[1]").is_some());
        let trimmed = RedFmtp::inspect_text(" 111/111 ");
        assert_eq!(trimmed.parsed.unwrap().encodings, vec![111, 111]);
        assert!(trimmed.tree.find_by_path("separator[0]").is_some());
        let trunc = Bytes::from_static(&[0xEF, 0x00]);
        assert!(RedPacket::decode_exact(trunc.clone()).is_err());
        assert!(RedPacket::inspect_bytes(trunc).parsed.is_err());
    }
}
