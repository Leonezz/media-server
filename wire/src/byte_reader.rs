use bytes::{Buf, Bytes};

use crate::errors::{WireCodecError, WireCodecResult};

/// Maximum 62-bit integer value representable by RFC 9000 §16 variable-length encoding.
pub const QUIC_VARINT_MAX: u64 = (1 << 62) - 1;

/// Encoded byte width (`1`, `2`, `4`, or `8`) of an RFC 9000 §16 variable-length integer.
#[inline]
pub const fn quic_varint_len(val: u64) -> usize {
    if val < (1 << 6) {
        1
    } else if val < (1 << 14) {
        2
    } else if val < (1 << 30) {
        4
    } else {
        8
    }
}

/// Upper bounds (exclusive) of the one through seven octet numerical
/// encodings in RFC 9639 §9.1.5, Table 18. They do not describe Unicode.
const UTF8_UINT_LIMITS: [u64; 7] = [1 << 7, 1 << 11, 1 << 16, 1 << 21, 1 << 26, 1 << 31, 1 << 36];

pub(crate) fn utf8_uint_len(value: u64) -> WireCodecResult<usize> {
    UTF8_UINT_LIMITS
        .iter()
        .position(|&bound| value < bound)
        .map(|index| index + 1)
        .ok_or(WireCodecError::VarIntOverflow("UTF-8 coded number"))
}

/// Minimal width of a leading-ones variable-length integer (MOQT draft-23 §8.1).
pub const fn vi64_len(value: u64) -> usize {
    let bits = u64::BITS - value.leading_zeros();
    match bits {
        0 => 1,
        1..=56 => bits.div_ceil(7) as usize,
        _ => 9,
    }
}

/// Zero-panic, zero-copy-capable binary wire reader over any [`Buf`] + [`Clone`] source
/// (primarily [`Bytes`] in production pipelines and `&[u8]` in unit tests / slice parsers).
#[derive(Debug, Clone)]
pub struct ByteReader<B = Bytes> {
    buf: B,
}

impl ByteReader<Bytes> {
    #[inline]
    pub fn from_bytes(bytes: Bytes) -> Self {
        Self { buf: bytes }
    }
}

impl<'a> ByteReader<&'a [u8]> {
    #[inline]
    pub fn from_slice(slice: &'a [u8]) -> Self {
        Self { buf: slice }
    }
}

impl<B: Buf + Clone> ByteReader<B> {
    #[inline]
    pub fn new(buf: B) -> Self {
        Self { buf }
    }

    #[inline]
    pub fn into_inner(self) -> B {
        self.buf
    }

    #[inline]
    pub fn inner(&self) -> &B {
        &self.buf
    }

    #[inline]
    pub fn remaining(&self) -> usize {
        self.buf.remaining()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        !self.buf.has_remaining()
    }

    #[inline]
    pub fn has_remaining(&self) -> bool {
        self.buf.has_remaining()
    }

    /// Return a lightweight O(1) cloned lookahead cursor without mutating `self`.
    #[inline]
    pub fn fork(&self) -> Self {
        self.clone()
    }

    #[inline]
    #[track_caller]
    pub fn ensure_remaining(&self, needed: usize) -> WireCodecResult<()> {
        let rem = self.buf.remaining();
        if rem < needed {
            Err(WireCodecError::eof_bytes(needed, rem))
        } else {
            Ok(())
        }
    }

    #[inline]
    pub fn advance(&mut self, count: usize) -> WireCodecResult<()> {
        self.ensure_remaining(count)?;
        self.buf.advance(count);
        Ok(())
    }

    #[inline]
    pub fn peek_array<const N: usize>(&self) -> WireCodecResult<[u8; N]> {
        self.ensure_remaining(N)?;
        let chunk = self.buf.chunk();
        if chunk.len() >= N {
            let mut out = [0u8; N];
            out.copy_from_slice(&chunk[..N]);
            return Ok(out);
        }
        let mut forked = self.buf.clone();
        let mut out = [0u8; N];
        forked.copy_to_slice(&mut out);
        Ok(out)
    }

    #[inline]
    pub fn peek_u8(&self) -> WireCodecResult<u8> {
        Ok(self.peek_array::<1>()?[0])
    }

    #[inline]
    pub fn peek_u16_be(&self) -> WireCodecResult<u16> {
        Ok(u16::from_be_bytes(self.peek_array::<2>()?))
    }

    #[inline]
    pub fn peek_u24_be(&self) -> WireCodecResult<u32> {
        let b = self.peek_array::<3>()?;
        Ok(((b[0] as u32) << 16) | ((b[1] as u32) << 8) | (b[2] as u32))
    }

    #[inline]
    pub fn peek_u32_be(&self) -> WireCodecResult<u32> {
        Ok(u32::from_be_bytes(self.peek_array::<4>()?))
    }

    #[inline]
    pub fn read_array<const N: usize>(&mut self) -> WireCodecResult<[u8; N]> {
        self.ensure_remaining(N)?;
        let mut out = [0u8; N];
        self.buf.copy_to_slice(&mut out);
        Ok(out)
    }

    #[inline]
    pub fn read_u8(&mut self) -> WireCodecResult<u8> {
        self.ensure_remaining(1)?;
        Ok(self.buf.get_u8())
    }

    #[inline]
    pub fn read_i8(&mut self) -> WireCodecResult<i8> {
        self.ensure_remaining(1)?;
        Ok(self.buf.get_i8())
    }

    #[inline]
    pub fn read_u16_be(&mut self) -> WireCodecResult<u16> {
        self.ensure_remaining(2)?;
        Ok(self.buf.get_u16())
    }

    #[inline]
    pub fn read_u16_le(&mut self) -> WireCodecResult<u16> {
        self.ensure_remaining(2)?;
        Ok(self.buf.get_u16_le())
    }

    #[inline]
    pub fn read_i16_be(&mut self) -> WireCodecResult<i16> {
        self.ensure_remaining(2)?;
        Ok(self.buf.get_i16())
    }

    #[inline]
    pub fn read_i16_le(&mut self) -> WireCodecResult<i16> {
        self.ensure_remaining(2)?;
        Ok(self.buf.get_i16_le())
    }

    #[inline]
    pub fn read_u24_be(&mut self) -> WireCodecResult<u32> {
        let b = self.read_array::<3>()?;
        Ok(((b[0] as u32) << 16) | ((b[1] as u32) << 8) | (b[2] as u32))
    }

    #[inline]
    pub fn read_u24_le(&mut self) -> WireCodecResult<u32> {
        let b = self.read_array::<3>()?;
        Ok((b[0] as u32) | ((b[1] as u32) << 8) | ((b[2] as u32) << 16))
    }

    /// Read a signed 24-bit big-endian integer with sign extension (e.g. FLV `composition_time`).
    #[inline]
    pub fn read_i24_be(&mut self) -> WireCodecResult<i32> {
        let raw = self.read_u24_be()?;
        Ok(((raw << 8) as i32) >> 8)
    }

    #[inline]
    pub fn read_u32_be(&mut self) -> WireCodecResult<u32> {
        self.ensure_remaining(4)?;
        Ok(self.buf.get_u32())
    }

    #[inline]
    pub fn read_u32_le(&mut self) -> WireCodecResult<u32> {
        self.ensure_remaining(4)?;
        Ok(self.buf.get_u32_le())
    }

    #[inline]
    pub fn read_i32_be(&mut self) -> WireCodecResult<i32> {
        self.ensure_remaining(4)?;
        Ok(self.buf.get_i32())
    }

    #[inline]
    pub fn read_i32_le(&mut self) -> WireCodecResult<i32> {
        self.ensure_remaining(4)?;
        Ok(self.buf.get_i32_le())
    }

    #[inline]
    pub fn read_u64_be(&mut self) -> WireCodecResult<u64> {
        self.ensure_remaining(8)?;
        Ok(self.buf.get_u64())
    }

    #[inline]
    pub fn read_u64_le(&mut self) -> WireCodecResult<u64> {
        self.ensure_remaining(8)?;
        Ok(self.buf.get_u64_le())
    }

    #[inline]
    pub fn read_i64_be(&mut self) -> WireCodecResult<i64> {
        self.ensure_remaining(8)?;
        Ok(self.buf.get_i64())
    }

    #[inline]
    pub fn read_i64_le(&mut self) -> WireCodecResult<i64> {
        self.ensure_remaining(8)?;
        Ok(self.buf.get_i64_le())
    }

    #[inline]
    pub fn read_f32_be(&mut self) -> WireCodecResult<f32> {
        self.ensure_remaining(4)?;
        Ok(self.buf.get_f32())
    }

    #[inline]
    pub fn read_f64_be(&mut self) -> WireCodecResult<f64> {
        self.ensure_remaining(8)?;
        Ok(self.buf.get_f64())
    }

    /// Read a `1..=8`-byte unsigned big-endian integer (e.g. AVCC/HVCC 1/2/3/4-byte NALU lengths).
    #[inline]
    pub fn read_uint_be(&mut self, n_bytes: usize) -> WireCodecResult<u64> {
        if n_bytes == 0 || n_bytes > 8 {
            return Err(WireCodecError::InvalidData(
                "read_uint_be byte width must be in 1..=8",
            ));
        }
        self.ensure_remaining(n_bytes)?;
        Ok(self.buf.get_uint(n_bytes))
    }

    /// Unsigned LEB128 over the complete u64 value domain.
    pub fn read_uleb128(&mut self) -> WireCodecResult<u64> {
        self.read_uleb128_bounded(10)
    }

    pub fn read_uleb128_bounded(&mut self, max_bytes: usize) -> WireCodecResult<u64> {
        let mut value = 0u64;
        for i in 0..max_bytes.min(10) {
            let byte = self.read_u8()?;
            if i == 9 && byte > 1 {
                break;
            }
            value |= u64::from(byte & 0x7f) << (i * 7);
            if byte < 0x80 {
                return Ok(value);
            }
        }
        Err(WireCodecError::VarIntOverflow("uleb128"))
    }

    /// Extended UTF-8 integer (RFC 9639 §9.1.5). Consume each octet once,
    /// rejecting invalid prefixes as soon as they become unambiguous.
    pub fn read_utf8_uint(&mut self) -> WireCodecResult<u64> {
        let first = self.read_u8()?;
        let width = first.leading_ones() as usize;
        match width {
            0 => return Ok(first.into()),
            2..=7 => {}
            _ => return Err(WireCodecError::InvalidData("invalid coded number prefix")),
        }
        let minimum = UTF8_UINT_LIMITS[width - 2];
        let mut value = u64::from(first & (u8::MAX >> width));
        for remaining in (1..width).rev() {
            if value < minimum >> (6 * remaining) {
                return Err(WireCodecError::InvalidData("overlong coded number"));
            }
            let next = self.read_u8()?;
            if next & 0xc0 != 0x80 {
                return Err(WireCodecError::InvalidData(
                    "invalid coded number continuation",
                ));
            }
            value = (value << 6) | u64::from(next & 0x3f);
        }
        Ok(value)
    }

    /// A leading run of ones gives the number of additional big-endian octets.
    /// The 0xff form carries all 64 bits in the next eight octets.
    pub fn peek_vi64(&self) -> WireCodecResult<(u64, usize)> {
        let first = self.peek_u8()?;
        let extra = first.leading_ones() as usize;
        let len = extra + 1;
        self.ensure_remaining(len)?;
        if extra == 0 {
            return Ok((first.into(), len));
        }
        let mut bytes = [0u8; 8];
        let tail = &mut bytes[8 - extra..];
        let chunk = self.buf.chunk();
        if chunk.len() >= len {
            tail.copy_from_slice(&chunk[1..len]);
        } else {
            let mut buf = self.buf.clone();
            buf.advance(1);
            buf.copy_to_slice(tail);
        }
        if extra < 8 {
            bytes[7 - extra] = first & (0x7f >> extra);
        }
        let value = u64::from_be_bytes(bytes);
        Ok((value, len))
    }

    pub fn try_read_vi64(&mut self) -> Option<u64> {
        self.read_vi64().ok()
    }

    pub fn read_vi64(&mut self) -> WireCodecResult<u64> {
        let (val, len) = self.peek_vi64()?;
        self.buf.advance(len);
        Ok(val)
    }

    /// Peek an RFC 9000 §16 62-bit QUIC variable-length integer (`(value, encoded_byte_len)`)
    /// without advancing the reader.
    pub fn peek_quic_varint(&self) -> WireCodecResult<(u64, usize)> {
        let first = self.peek_u8()?;
        let len = 1usize << (first >> 6);
        let val = match len {
            1 => u64::from(first & 0x3F),
            2 => u64::from(u16::from_be_bytes(self.peek_array::<2>()?) & 0x3FFF),
            4 => u64::from(u32::from_be_bytes(self.peek_array::<4>()?) & 0x3FFF_FFFF),
            8 => u64::from_be_bytes(self.peek_array::<8>()?) & 0x3FFF_FFFF_FFFF_FFFF,
            _ => unreachable!(),
        };
        Ok((val, len))
    }

    /// Non-blocking RFC 9000 §16 62-bit QUIC variable-length integer read:
    /// returns `None` without advancing `self` if fewer bytes than required are remaining.
    #[inline]
    pub fn try_read_quic_varint(&mut self) -> Option<u64> {
        let (val, len) = self.peek_quic_varint().ok()?;
        self.buf.advance(len);
        Some(val)
    }

    /// Read an RFC 9000 §16 62-bit QUIC variable-length integer.
    /// Leaves the reader cursor unadvanced if the multi-byte integer is truncated.
    #[inline]
    pub fn read_quic_varint(&mut self) -> WireCodecResult<u64> {
        let (val, len) = self.peek_quic_varint()?;
        self.buf.advance(len);
        Ok(val)
    }

    /// Slice `len` bytes out as [`Bytes`] (O(1) zero-copy when `B = Bytes`).
    #[inline]
    pub fn read_bytes(&mut self, len: usize) -> WireCodecResult<Bytes> {
        self.ensure_remaining(len)?;
        Ok(self.buf.copy_to_bytes(len))
    }

    /// Consume all remaining bytes as [`Bytes`] (O(1) zero-copy when `B = Bytes`).
    #[inline]
    pub fn read_remaining_bytes(&mut self) -> Bytes {
        let rem = self.buf.remaining();
        if rem == 0 {
            Bytes::new()
        } else {
            self.buf.copy_to_bytes(rem)
        }
    }

    #[inline]
    pub fn read_vec(&mut self, len: usize) -> WireCodecResult<Vec<u8>> {
        self.ensure_remaining(len)?;
        let mut out = vec![0u8; len];
        self.buf.copy_to_slice(&mut out);
        Ok(out)
    }

    #[inline]
    pub fn read_remaining_vec(&mut self) -> Vec<u8> {
        let rem = self.buf.remaining();
        if rem == 0 {
            return Vec::new();
        }
        let mut out = vec![0u8; rem];
        self.buf.copy_to_slice(&mut out);
        out
    }

    /// Slice out a bounded `len`-byte child reader, preventing nested structures from over-reading.
    #[inline]
    pub fn split_sub_reader(&mut self, len: usize) -> WireCodecResult<ByteReader<Bytes>> {
        Ok(ByteReader::from_bytes(self.read_bytes(len)?))
    }

    pub fn read_utf8(&mut self, len: usize) -> WireCodecResult<String> {
        let bytes = self.read_bytes(len)?;
        Ok(std::str::from_utf8(&bytes)?.to_owned())
    }
}
