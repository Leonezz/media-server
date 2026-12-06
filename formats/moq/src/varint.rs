use std::io::{self, Cursor};

use serde::{Deserialize, Serialize};
use tokio_util::bytes::{Buf, BufMut, Bytes, BytesMut};
use utils::traits::{
    dynamic_sized_packet::DynamicSizedPacket,
    reader::{ReadFrom, TryReadFrom},
    writer::WriteTo,
};

use crate::errors::{MoqFormatError, MoqFormatResult};

/// Maximum 62-bit integer value representable by RFC 9000 §16 variable-length encoding.
pub const QUIC_VARINT_MAX: u64 = (1 << 62) - 1;

/// RFC 9000 §16 62-bit variable-length integer (`vi64` in MOQT specifications).
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct QuicVarInt(pub u64);

impl QuicVarInt {
    pub const ZERO: Self = Self(0);
    pub const MAX: Self = Self(QUIC_VARINT_MAX);

    #[inline]
    pub const fn new(value: u64) -> Result<Self, MoqFormatError> {
        if value > QUIC_VARINT_MAX {
            Err(MoqFormatError::VarIntOverflow(value))
        } else {
            Ok(Self(value))
        }
    }

    #[inline]
    pub const fn from_u32(value: u32) -> Self {
        Self(value as u64)
    }

    #[inline]
    pub const fn value(self) -> u64 {
        self.0
    }

    #[inline]
    pub const fn encoded_len(value: u64) -> usize {
        if value < (1 << 6) {
            1
        } else if value < (1 << 14) {
            2
        } else if value < (1 << 30) {
            4
        } else {
            8
        }
    }

    pub fn write_buf<B: BufMut>(self, buf: &mut B) -> MoqFormatResult<()> {
        let v = self.0;
        if v > QUIC_VARINT_MAX {
            return Err(MoqFormatError::VarIntOverflow(v));
        }
        if v < (1 << 6) {
            buf.put_u8(v as u8);
        } else if v < (1 << 14) {
            buf.put_u16(0x4000 | (v as u16));
        } else if v < (1 << 30) {
            buf.put_u32(0x8000_0000 | (v as u32));
        } else {
            buf.put_u64(0xC000_0000_0000_0000 | v);
        }
        Ok(())
    }

    /// Non-blocking slice/cursor read returning `Ok(None)` if buffer has insufficient bytes.
    pub fn try_read_buf<B: Buf>(buf: &mut B) -> Option<Self> {
        if !buf.has_remaining() {
            return None;
        }
        let chunk = buf.chunk();
        let first = chunk[0];
        let tag = first >> 6;
        let len = 1usize << tag;
        if buf.remaining() < len {
            return None;
        }
        let val = match len {
            1 => u64::from(buf.get_u8() & 0x3F),
            2 => u64::from(buf.get_u16() & 0x3FFF),
            4 => u64::from(buf.get_u32() & 0x3FFF_FFFF),
            8 => buf.get_u64() & 0x3FFF_FFFF_FFFF_FFFF,
            _ => unreachable!(),
        };
        Some(Self(val))
    }

    pub fn read_buf<B: Buf>(buf: &mut B, ctx: &'static str) -> MoqFormatResult<Self> {
        Self::try_read_buf(buf).ok_or(MoqFormatError::UnexpectedEof(ctx))
    }
}

impl TryFrom<u64> for QuicVarInt {
    type Error = MoqFormatError;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<u32> for QuicVarInt {
    fn from(value: u32) -> Self {
        Self::from_u32(value)
    }
}

impl From<u16> for QuicVarInt {
    fn from(value: u16) -> Self {
        Self(u64::from(value))
    }
}

impl From<u8> for QuicVarInt {
    fn from(value: u8) -> Self {
        Self(u64::from(value))
    }
}

impl From<QuicVarInt> for u64 {
    fn from(value: QuicVarInt) -> Self {
        value.0
    }
}

impl DynamicSizedPacket for QuicVarInt {
    #[inline]
    fn get_packet_bytes_count(&self) -> usize {
        Self::encoded_len(self.0)
    }
}

impl<R: io::Read> ReadFrom<R> for QuicVarInt {
    type Error = MoqFormatError;

    fn read_from(reader: &mut R) -> Result<Self, Self::Error> {
        let mut first = [0u8; 1];
        reader.read_exact(&mut first)?;
        let tag = first[0] >> 6;
        let len = 1usize << tag;
        let mut val = u64::from(first[0] & 0x3F);
        if len > 1 {
            let mut tail = [0u8; 7];
            reader.read_exact(&mut tail[..len - 1])?;
            for &b in &tail[..len - 1] {
                val = (val << 8) | u64::from(b);
            }
        }
        Ok(Self(val))
    }
}

impl<R: AsRef<[u8]>> TryReadFrom<R> for QuicVarInt {
    type Error = MoqFormatError;

    fn try_read_from(reader: &mut Cursor<R>) -> Result<Option<Self>, Self::Error> {
        let pos = reader.position();
        if let Some(v) = Self::try_read_buf(reader) {
            Ok(Some(v))
        } else {
            reader.set_position(pos);
            Ok(None)
        }
    }
}

impl<W: io::Write> WriteTo<W> for QuicVarInt {
    type Error = MoqFormatError;

    fn write_to(&self, writer: &mut W) -> Result<(), Self::Error> {
        let mut buf = BytesMut::with_capacity(8);
        self.write_buf(&mut buf)?;
        writer.write_all(&buf)?;
        Ok(())
    }
}

/// Write a `vi64` length-prefixed byte slice.
pub fn write_varint_bytes<B: BufMut>(buf: &mut B, bytes: &[u8]) -> MoqFormatResult<()> {
    QuicVarInt::new(bytes.len() as u64)?.write_buf(buf)?;
    buf.put_slice(bytes);
    Ok(())
}

/// Read a `vi64` length-prefixed [`Bytes`] from a [`Bytes`] cursor without copying when possible.
pub fn read_varint_bytes(buf: &mut Bytes, ctx: &'static str) -> MoqFormatResult<Bytes> {
    let len = QuicVarInt::read_buf(buf, ctx)?.0 as usize;
    if buf.remaining() < len {
        return Err(MoqFormatError::UnexpectedEof(ctx));
    }
    Ok(buf.split_to(len))
}

/// Write a `vi64` length-prefixed UTF-8 string.
pub fn write_varint_str<B: BufMut>(buf: &mut B, s: &str) -> MoqFormatResult<()> {
    write_varint_bytes(buf, s.as_bytes())
}

/// Read a `vi64` length-prefixed UTF-8 string.
pub fn read_varint_string(buf: &mut Bytes, field: &'static str) -> MoqFormatResult<String> {
    let raw = read_varint_bytes(buf, field)?;
    String::from_utf8(raw.to_vec()).map_err(|source| MoqFormatError::InvalidUtf8 { field, source })
}

#[inline]
pub fn varint_bytes_encoded_len(bytes: &[u8]) -> usize {
    QuicVarInt::encoded_len(bytes.len() as u64) + bytes.len()
}
