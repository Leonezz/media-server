use serde::{Deserialize, Serialize};
use tokio_util::bytes::{Buf, Bytes};
pub use wire_codec::QUIC_VARINT_MAX;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, FieldSpec, StructSchema, WireDecode, WireEncode, WireFrame,
    WireInspect, WireSchema, quic_varint_len,
};

use crate::errors::{MoqFormatError, MoqFormatResult};

/// QUIC 62-bit variable-length integer.
#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    WireSchema,
)]
#[wire(name = "quic_varint", spec = media_standards::RFC9000, syntax = "16")]
pub struct QuicVarInt(
    #[wire(
        name = "value",
        doc = "Unsigned value of up to 62 bits. The two leading bits select a total width of 1, 2, 4 or 8 bytes."
    )]
    pub u64,
);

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
        quic_varint_len(value)
    }

    /// Non-blocking lookahead read returning `None` without advancing `reader` if insufficient bytes remain.
    #[inline]
    pub fn try_read<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Option<Self> {
        reader.try_read_quic_varint().map(Self)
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

impl WireInspect for QuicVarInt {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    #[inline]
    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Ok(Self(cursor.quic_varint(Self::F.value)?))
    }
}

impl WireDecode for QuicVarInt {
    type Error = MoqFormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for QuicVarInt {
    type Error = MoqFormatError;

    #[inline]
    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        write_varint_u64(writer, self.0)
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        Self::encoded_len(self.0)
    }
}

impl WireFrame for QuicVarInt {
    #[inline]
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        if buf.is_empty() {
            return Ok(None);
        }
        Ok(Some(1usize << (buf[0] >> 6)))
    }
}

/// Write a validated 62-bit QUIC varint into `writer`.
#[inline]
pub fn write_varint_u64(writer: &mut ByteWriter<'_>, val: u64) -> MoqFormatResult<()> {
    if val > QUIC_VARINT_MAX {
        return Err(MoqFormatError::VarIntOverflow(val));
    }
    writer.write_quic_varint(val)?;
    Ok(())
}

/// Read a draft-23 vi64 and preserve the field context on truncation.
pub(crate) fn read_vi64_cursor<C: ByteCursor>(
    cursor: &mut C,
    field: FieldSpec,
    ctx: &'static str,
) -> MoqFormatResult<u64> {
    cursor
        .vi64(field)
        .map_err(|e| MoqFormatError::wire_field(ctx, e))
}

/// Read a 62-bit QUIC varint from `cursor`, tagging EOF errors with `ctx`.
#[inline]
pub fn read_varint_u64_cursor<C: ByteCursor>(
    cursor: &mut C,
    field: FieldSpec,
    ctx: &'static str,
) -> MoqFormatResult<u64> {
    cursor
        .quic_varint(field)
        .map_err(|e| MoqFormatError::wire_field(ctx, e))
}

/// Read a QUIC varint length-prefixed [`Bytes`] from `cursor`.
pub fn read_varint_bytes_cursor<C: ByteCursor>(
    cursor: &mut C,
    len_field: FieldSpec,
    bytes_field: FieldSpec,
    ctx: &'static str,
) -> MoqFormatResult<Bytes> {
    let len = read_varint_u64_cursor(cursor, len_field, ctx)? as usize;
    cursor
        .bytes(bytes_field, len)
        .map_err(|e| MoqFormatError::wire_field(ctx, e))
}

/// Read a QUIC varint length-prefixed UTF-8 string from `cursor`.
pub fn read_varint_string_cursor<C: ByteCursor>(
    cursor: &mut C,
    len_field: FieldSpec,
    bytes_field: FieldSpec,
    field_name: &'static str,
) -> MoqFormatResult<String> {
    let raw = read_varint_bytes_cursor(cursor, len_field, bytes_field, field_name)?;
    String::from_utf8(raw.to_vec()).map_err(|source| MoqFormatError::InvalidUtf8 {
        field: field_name,
        source: source.utf8_error(),
    })
}

/// Read a 62-bit QUIC varint from `reader`, tagging EOF errors with `ctx`.
#[inline]
pub fn read_varint_u64<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    ctx: &'static str,
) -> MoqFormatResult<u64> {
    reader
        .read_quic_varint()
        .map_err(|e| MoqFormatError::wire_field(ctx, e))
}

/// Write a QUIC varint length-prefixed byte slice.
#[inline]
pub fn write_varint_bytes(writer: &mut ByteWriter<'_>, bytes: &[u8]) -> MoqFormatResult<()> {
    write_varint_u64(writer, bytes.len() as u64)?;
    writer.write_slice(bytes);
    Ok(())
}

/// Read a QUIC varint length-prefixed [`Bytes`] from `reader` (zero-copy when `B = Bytes`).
pub fn read_varint_bytes<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    ctx: &'static str,
) -> MoqFormatResult<Bytes> {
    let len = read_varint_u64(reader, ctx)? as usize;
    reader
        .read_bytes(len)
        .map_err(|e| MoqFormatError::wire_field(ctx, e))
}

/// Write a QUIC varint length-prefixed UTF-8 string.
#[inline]
pub fn write_varint_str(writer: &mut ByteWriter<'_>, s: &str) -> MoqFormatResult<()> {
    write_varint_bytes(writer, s.as_bytes())
}

/// Read a QUIC varint length-prefixed UTF-8 string.
pub fn read_varint_string<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    field: &'static str,
) -> MoqFormatResult<String> {
    let raw = read_varint_bytes(reader, field)?;
    String::from_utf8(raw.to_vec()).map_err(|source| MoqFormatError::InvalidUtf8 {
        field,
        source: source.utf8_error(),
    })
}

#[inline]
pub const fn varint_bytes_encoded_len(bytes: &[u8]) -> usize {
    QuicVarInt::encoded_len(bytes.len() as u64) + bytes.len()
}
