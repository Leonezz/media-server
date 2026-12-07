use tokio_util::bytes::{Buf, Bytes};

use crate::errors::{WireCodecError, WireCodecResult};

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

    /// Read an unsigned LEB128 integer (up to 8 encoded bytes, matching AV1 §4.10.5 `leb128()`).
    pub fn read_uleb128(&mut self) -> WireCodecResult<u64> {
        let mut value: u64 = 0;
        for i in 0..8usize {
            let byte = self.read_u8()?;
            let low = (byte & 0x7F) as u64;
            let shift = i * 7;
            value |= low << shift;
            if (byte & 0x80) == 0 {
                return Ok(value);
            }
        }
        Err(WireCodecError::VarIntOverflow("uleb128"))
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
        Ok(String::from_utf8(bytes.to_vec())?)
    }
}
