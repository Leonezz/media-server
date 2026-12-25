//! RFC 9605 §4.2 SFrame header and encrypted frame wire syntax with single-cursor `WireInspect`.

use std::borrow::Cow;

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, SyntaxValue,
    WireDecode, WireEncode, WireInspect, WireInspectWith, WireSchema,
};

use crate::errors::{SFrameError, SFrameResult};

/// RFC 9605 §4.4 cipher suite identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[repr(u16)]
pub enum SFrameCipherSuite {
    Aes128CtrHmacSha256_80 = 0x0001,
    Aes128CtrHmacSha256_64 = 0x0002,
    Aes128CtrHmacSha256_32 = 0x0003,
    Aes128GcmSha256_128 = 0x0004,
    Aes256GcmSha512_128 = 0x0005,
}

impl SFrameCipherSuite {
    pub const fn from_u16(value: u16) -> SFrameResult<Self> {
        match value {
            0x0001 => Ok(Self::Aes128CtrHmacSha256_80),
            0x0002 => Ok(Self::Aes128CtrHmacSha256_64),
            0x0003 => Ok(Self::Aes128CtrHmacSha256_32),
            0x0004 => Ok(Self::Aes128GcmSha256_128),
            0x0005 => Ok(Self::Aes256GcmSha512_128),
            other => Err(SFrameError::UnsupportedCipherSuite(other)),
        }
    }

    pub const fn to_u16(self) -> u16 {
        self as u16
    }

    /// Encryption key size in bytes (`Nk`).
    pub const fn key_len(self) -> usize {
        match self {
            Self::Aes128CtrHmacSha256_80
            | Self::Aes128CtrHmacSha256_64
            | Self::Aes128CtrHmacSha256_32
            | Self::Aes128GcmSha256_128 => 16,
            Self::Aes256GcmSha512_128 => 32,
        }
    }

    /// Nonce/salt size in bytes (`Nn`).
    pub const fn nonce_len(self) -> usize {
        12
    }

    /// Authentication tag length in bytes (`Nt`).
    pub const fn tag_len(self) -> usize {
        match self {
            Self::Aes128CtrHmacSha256_80 => 10,
            Self::Aes128CtrHmacSha256_64 => 8,
            Self::Aes128CtrHmacSha256_32 => 4,
            Self::Aes128GcmSha256_128 | Self::Aes256GcmSha512_128 => 16,
        }
    }

    /// Hash output size in bytes (`Nh`).
    pub const fn hash_len(self) -> usize {
        match self {
            Self::Aes256GcmSha512_128 => 64,
            _ => 32,
        }
    }

    pub const fn is_ctr_hmac(self) -> bool {
        matches!(
            self,
            Self::Aes128CtrHmacSha256_80
                | Self::Aes128CtrHmacSha256_64
                | Self::Aes128CtrHmacSha256_32
        )
    }
}

/// Minimum number of big-endian bytes needed to encode `val` (at least 1 byte).
#[inline]
pub fn minimal_uint_bytes(val: u64) -> usize {
    if val == 0 {
        1
    } else {
        (64 - val.leading_zeros() as usize).div_ceil(8)
    }
}

/// Variable-length SFrame header carrying key identifier and frame counter.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sframe_header", spec = media_standards::RFC9605, syntax = "4.3")]
#[wire_scope(
    config_byte,
    doc = "Leading byte encoding X, K, Y, and C header fields."
)]
#[wire_computed(
    key_id,
    doc = "Decoded key identifier derived from K or extended KID bytes."
)]
#[wire_computed(
    counter,
    doc = "Decoded frame counter derived from C or extended CTR bytes."
)]
pub struct SFrameHeader {
    /// Extended key identifier flag selecting inline K (0) or K+1 byte KID field (1).
    pub x_extended_kid: bool,
    /// Inline key identifier value (when X=0) or extended KID byte count minus one (when X=1).
    pub k_kid_or_len: u8,
    /// Extended counter flag selecting inline C (0) or C+1 byte CTR field (1).
    pub y_extended_ctr: bool,
    /// Inline counter value (when Y=0) or extended CTR byte count minus one (when Y=1).
    pub c_ctr_or_len: u8,
    /// Big-endian extended key identifier bytes present when X=1.
    pub kid_bytes: Option<Bytes>,
    /// Big-endian extended frame counter bytes present when Y=1.
    pub ctr_bytes: Option<Bytes>,
}

impl SFrameHeader {
    pub fn new(key_id: u64, counter: u64) -> Self {
        let (x_extended_kid, k_kid_or_len, kid_bytes) = if key_id < 8 {
            (false, key_id as u8, None)
        } else {
            let n = minimal_uint_bytes(key_id);
            let full = key_id.to_be_bytes();
            (
                true,
                (n - 1) as u8,
                Some(Bytes::copy_from_slice(&full[8 - n..])),
            )
        };
        let (y_extended_ctr, c_ctr_or_len, ctr_bytes) = if counter < 8 {
            (false, counter as u8, None)
        } else {
            let n = minimal_uint_bytes(counter);
            let full = counter.to_be_bytes();
            (
                true,
                (n - 1) as u8,
                Some(Bytes::copy_from_slice(&full[8 - n..])),
            )
        };
        Self {
            x_extended_kid,
            k_kid_or_len,
            y_extended_ctr,
            c_ctr_or_len,
            kid_bytes,
            ctr_bytes,
        }
    }

    pub fn key_id(&self) -> u64 {
        if self.x_extended_kid {
            self.kid_bytes.as_ref().map_or(0, |b| {
                b.iter().fold(0u64, |acc, &v| (acc << 8) | u64::from(v))
            })
        } else {
            u64::from(self.k_kid_or_len)
        }
    }

    pub fn counter(&self) -> u64 {
        if self.y_extended_ctr {
            self.ctr_bytes.as_ref().map_or(0, |b| {
                b.iter().fold(0u64, |acc, &v| (acc << 8) | u64::from(v))
            })
        } else {
            u64::from(self.c_ctr_or_len)
        }
    }

    pub fn encoded_len(&self) -> usize {
        1 + self.kid_bytes.as_ref().map_or(0, Bytes::len)
            + self.ctr_bytes.as_ref().map_or(0, Bytes::len)
    }

    pub fn encode_to_vec(&self) -> SFrameResult<Vec<u8>> {
        let mut buf = BytesMut::with_capacity(self.encoded_len());
        self.encode(&mut ByteWriter::new(&mut buf))?;
        Ok(buf.to_vec())
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SFrameResult<Self> {
        let (x_extended_kid, k_kid_or_len, y_extended_ctr, c_ctr_or_len) = cursor
            .msb_fields::<1, _, _, _, _>(Self::F.config_byte, |bc| {
                let x = bc.bit(Self::F.x_extended_kid)?;
                let k = bc.u8_bits(Self::F.k_kid_or_len, 3)?;
                let y = bc.bit(Self::F.y_extended_ctr)?;
                let c = bc.u8_bits(Self::F.c_ctr_or_len, 3)?;
                Ok::<_, SFrameError>((x, k, y, c))
            })?;
        let kid_bytes = if x_extended_kid {
            let len = usize::from(k_kid_or_len) + 1;
            let raw = cursor.bytes(Self::F.kid_bytes, len)?;
            Some(raw)
        } else {
            None
        };
        let ctr_bytes = if y_extended_ctr {
            let len = usize::from(c_ctr_or_len) + 1;
            let raw = cursor.bytes(Self::F.ctr_bytes, len)?;
            Some(raw)
        } else {
            None
        };
        let hdr = Self {
            x_extended_kid,
            k_kid_or_len,
            y_extended_ctr,
            c_ctr_or_len,
            kid_bytes,
            ctr_bytes,
        };
        let kid = hdr.key_id();
        let ctr = hdr.counter();
        cursor.computed(Self::F.key_id, || (SyntaxValue::UInt(kid), None));
        cursor.computed(Self::F.counter, || (SyntaxValue::UInt(ctr), None));
        Ok(hdr)
    }
}

impl WireInspect for SFrameHeader {
    type Error = SFrameError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SFrameResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for SFrameHeader {
    type Error = SFrameError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> SFrameResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SFrameHeader {
    type Error = SFrameError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> SFrameResult<()> {
        if self.k_kid_or_len > 7 || self.c_ctr_or_len > 7 {
            return Err(SFrameError::InvalidHeader(
                "K and C fields must fit in 3 bits (0..=7)",
            ));
        }
        if self.x_extended_kid {
            let expected = usize::from(self.k_kid_or_len) + 1;
            if self.kid_bytes.as_ref().map_or(0, Bytes::len) != expected {
                return Err(SFrameError::InvalidHeader(
                    "extended KID byte length does not match K+1",
                ));
            }
        } else if self.kid_bytes.is_some() {
            return Err(SFrameError::InvalidHeader("unexpected KID bytes when X=0"));
        }
        if self.y_extended_ctr {
            let expected = usize::from(self.c_ctr_or_len) + 1;
            if self.ctr_bytes.as_ref().map_or(0, Bytes::len) != expected {
                return Err(SFrameError::InvalidHeader(
                    "extended CTR byte length does not match C+1",
                ));
            }
        } else if self.ctr_bytes.is_some() {
            return Err(SFrameError::InvalidHeader("unexpected CTR bytes when Y=0"));
        }
        let config = (u8::from(self.x_extended_kid) << 7)
            | ((self.k_kid_or_len & 0x07) << 4)
            | (u8::from(self.y_extended_ctr) << 3)
            | (self.c_ctr_or_len & 0x07);
        writer.write_u8(config);
        if let Some(kid) = &self.kid_bytes {
            writer.write_slice(kid);
        }
        if let Some(ctr) = &self.ctr_bytes {
            writer.write_slice(ctr);
        }
        Ok(())
    }
}

/// Redacted wrapper for SFrame authentication tags in Debug / WireInspect trees.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedTag(pub Bytes);

impl std::fmt::Debug for RedactedTag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<redacted {} bytes>", self.0.len())
    }
}

impl InspectLabel for RedactedTag {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Owned(format!("<tag {}B>", self.0.len())))
    }
}

/// Protected SFrame consisting of header, ciphertext, and optional authentication tag.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sframe_packet", spec = media_standards::RFC9605, syntax = "4.2")]
pub struct SFramePacket {
    /// Unencrypted SFrame header carrying key identifier and counter.
    pub header: SFrameHeader,
    /// Encrypted media payload bytes (including authentication tag when cipher suite is unspecified).
    pub ciphertext: Bytes,
    /// Trailing authentication tag bytes separated according to the active cipher suite.
    pub auth_tag: Option<RedactedTag>,
}

impl SFramePacket {
    pub fn decode_wire<C: ByteCursor>(
        cursor: &mut C,
        suite: Option<SFrameCipherSuite>,
    ) -> SFrameResult<Self> {
        let header = cursor.scope(Self::F.header, SFrameHeader::decode_wire)?;
        let rem = cursor.remaining();
        if let Some(suite) = suite {
            let tag_len = suite.tag_len();
            if rem < tag_len {
                return Err(SFrameError::Truncated {
                    min: header.encoded_len() + tag_len,
                    actual: header.encoded_len() + rem,
                });
            }
            let ct_len = rem - tag_len;
            let ciphertext = cursor.bytes(Self::F.ciphertext, ct_len)?;
            let tag = cursor.bytes(Self::F.auth_tag, tag_len)?;
            Ok(Self {
                header,
                ciphertext,
                auth_tag: Some(RedactedTag(tag)),
            })
        } else {
            let ciphertext = cursor.bytes(Self::F.ciphertext, rem)?;
            Ok(Self {
                header,
                ciphertext,
                auth_tag: None,
            })
        }
    }
}

impl WireInspect for SFramePacket {
    type Error = SFrameError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> SFrameResult<Self> {
        Self::decode_wire(cursor, None)
    }
}

impl WireInspectWith<SFrameCipherSuite> for SFramePacket {
    type Error = SFrameError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        ctx: SFrameCipherSuite,
    ) -> SFrameResult<Self> {
        Self::decode_wire(cursor, Some(ctx))
    }
}

impl WireDecode for SFramePacket {
    type Error = SFrameError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> SFrameResult<Self> {
        Self::decode_wire(reader, None)
    }
}

impl WireEncode for SFramePacket {
    type Error = SFrameError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> SFrameResult<()> {
        self.header.encode(writer)?;
        writer.write_slice(&self.ciphertext);
        if let Some(tag) = &self.auth_tag {
            writer.write_slice(&tag.0);
        }
        Ok(())
    }
}
