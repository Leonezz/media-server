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

/// The wire width is significant even for small values. An extended integer
/// can start with zeroes and must re-encode to the same authenticated bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HeaderInteger {
    Inline(u8),
    Extended(Bytes),
}

impl HeaderInteger {
    fn minimal(value: u64) -> Self {
        if value < 8 {
            Self::Inline(value as u8)
        } else {
            let bytes = value.to_be_bytes();
            Self::Extended(Bytes::copy_from_slice(
                &bytes[bytes.len() - minimal_uint_bytes(value)..],
            ))
        }
    }

    fn value(&self) -> u64 {
        match self {
            Self::Inline(n) => u64::from(*n),
            Self::Extended(bytes) => bytes.iter().fold(0, |n, byte| (n << 8) | u64::from(*byte)),
        }
    }

    fn extra_bytes(&self) -> &[u8] {
        match self {
            Self::Inline(_) => &[],
            Self::Extended(bytes) => bytes,
        }
    }

    /// One extension bit followed by the inline value or byte count minus one.
    fn nibble(&self) -> u8 {
        match self {
            Self::Inline(n) => *n,
            Self::Extended(bytes) => 0b1000 | (bytes.len() as u8 - 1),
        }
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
    domain = Identifier,
    doc = "Decoded key identifier derived from K or extended KID bytes."
)]
#[wire_computed(
    counter,
    domain = Numeric,
    doc = "Decoded frame counter derived from C or extended CTR bytes."
)]
#[wire_transient(
    x_extended_kid,
    domain = Flag,
    doc = "Set for the extended key identifier representation."
)]
#[wire_transient(
    k_kid_or_len,
    domain = Contextual,
    doc = "Inline key identifier when X is clear, otherwise the extended KID byte count minus one."
)]
#[wire_transient(y_extended_ctr, domain = Flag, doc = "Set for the extended counter representation.")]
#[wire_transient(c_ctr_or_len, domain = Contextual, doc = "Inline counter when Y is clear, otherwise the extended CTR byte count minus one.")]
pub struct SFrameHeader {
    /// Key identifier, including its exact extended representation when present.
    #[wire(domain = Bytes)]
    kid_bytes: HeaderInteger,
    /// Frame counter, including its exact extended representation when present.
    #[wire(domain = Bytes)]
    ctr_bytes: HeaderInteger,
}

impl SFrameHeader {
    pub fn new(key_id: u64, counter: u64) -> Self {
        Self {
            kid_bytes: HeaderInteger::minimal(key_id),
            ctr_bytes: HeaderInteger::minimal(counter),
        }
    }

    pub fn key_id(&self) -> u64 {
        self.kid_bytes.value()
    }

    pub fn counter(&self) -> u64 {
        self.ctr_bytes.value()
    }

    pub fn encoded_len(&self) -> usize {
        1 + self.kid_bytes.extra_bytes().len() + self.ctr_bytes.extra_bytes().len()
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
            HeaderInteger::Extended(cursor.bytes(Self::F.kid_bytes, usize::from(k_kid_or_len) + 1)?)
        } else {
            HeaderInteger::Inline(k_kid_or_len)
        };
        let ctr_bytes = if y_extended_ctr {
            HeaderInteger::Extended(cursor.bytes(Self::F.ctr_bytes, usize::from(c_ctr_or_len) + 1)?)
        } else {
            HeaderInteger::Inline(c_ctr_or_len)
        };
        let hdr = Self {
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
        writer.write_u8((self.kid_bytes.nibble() << 4) | self.ctr_bytes.nibble());
        writer.write_slice(self.kid_bytes.extra_bytes());
        writer.write_slice(self.ctr_bytes.extra_bytes());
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
    #[wire(domain = Structure)]
    pub header: SFrameHeader,
    /// Encrypted media payload bytes (including authentication tag when cipher suite is unspecified).
    #[wire(domain = Opaque)]
    pub ciphertext: Bytes,
    /// Trailing authentication tag bytes separated according to the active cipher suite.
    #[wire(domain = Bytes)]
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
