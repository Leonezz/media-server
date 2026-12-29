use bytes::{BufMut, BytesMut};

use crate::{
    byte_reader::QUIC_VARINT_MAX,
    errors::{WireCodecError, WireCodecResult},
};

/// Single-pass binary writer backed by [`BytesMut`] with in-place length backpatching.
#[derive(Debug)]
pub struct ByteWriter<'a> {
    buf: &'a mut BytesMut,
}

impl<'a> ByteWriter<'a> {
    #[inline]
    pub fn new(buf: &'a mut BytesMut) -> Self {
        Self { buf }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf[..]
    }

    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.buf.reserve(additional);
    }

    #[inline]
    pub fn write_u8(&mut self, val: u8) {
        self.buf.put_u8(val);
    }

    #[inline]
    pub fn write_i8(&mut self, val: i8) {
        self.buf.put_i8(val);
    }

    #[inline]
    pub fn write_u16_be(&mut self, val: u16) {
        self.buf.put_u16(val);
    }

    #[inline]
    pub fn write_u16_le(&mut self, val: u16) {
        self.buf.put_u16_le(val);
    }

    #[inline]
    pub fn write_i16_be(&mut self, val: i16) {
        self.buf.put_i16(val);
    }

    #[inline]
    pub fn write_i16_le(&mut self, val: i16) {
        self.buf.put_i16_le(val);
    }

    #[inline]
    pub fn write_u24_be(&mut self, val: u32) -> WireCodecResult<()> {
        if val > 0x00FF_FFFF {
            return Err(WireCodecError::LengthOverflow {
                value: val as usize,
                max: 0x00FF_FFFF,
            });
        }
        self.buf.put_slice(&[
            ((val >> 16) & 0xFF) as u8,
            ((val >> 8) & 0xFF) as u8,
            (val & 0xFF) as u8,
        ]);
        Ok(())
    }

    #[inline]
    pub fn write_u24_le(&mut self, val: u32) -> WireCodecResult<()> {
        if val > 0x00FF_FFFF {
            return Err(WireCodecError::LengthOverflow {
                value: val as usize,
                max: 0x00FF_FFFF,
            });
        }
        self.buf.put_slice(&[
            (val & 0xFF) as u8,
            ((val >> 8) & 0xFF) as u8,
            ((val >> 16) & 0xFF) as u8,
        ]);
        Ok(())
    }

    /// Write a signed 24-bit big-endian integer (`-8_388_608..=8_388_607`).
    #[inline]
    pub fn write_i24_be(&mut self, val: i32) -> WireCodecResult<()> {
        if !(-0x0080_0000..=0x007F_FFFF).contains(&val) {
            return Err(WireCodecError::InvalidData(
                "signed 24-bit integer out of range",
            ));
        }
        let raw = (val as u32) & 0x00FF_FFFF;
        self.buf.put_slice(&[
            ((raw >> 16) & 0xFF) as u8,
            ((raw >> 8) & 0xFF) as u8,
            (raw & 0xFF) as u8,
        ]);
        Ok(())
    }

    #[inline]
    pub fn write_u32_be(&mut self, val: u32) {
        self.buf.put_u32(val);
    }

    #[inline]
    pub fn write_u32_le(&mut self, val: u32) {
        self.buf.put_u32_le(val);
    }

    #[inline]
    pub fn write_i32_be(&mut self, val: i32) {
        self.buf.put_i32(val);
    }

    #[inline]
    pub fn write_i32_le(&mut self, val: i32) {
        self.buf.put_i32_le(val);
    }

    #[inline]
    pub fn write_u64_be(&mut self, val: u64) {
        self.buf.put_u64(val);
    }

    #[inline]
    pub fn write_u64_le(&mut self, val: u64) {
        self.buf.put_u64_le(val);
    }

    #[inline]
    pub fn write_i64_be(&mut self, val: i64) {
        self.buf.put_i64(val);
    }

    #[inline]
    pub fn write_i64_le(&mut self, val: i64) {
        self.buf.put_i64_le(val);
    }

    #[inline]
    pub fn write_f32_be(&mut self, val: f32) {
        self.buf.put_f32(val);
    }

    #[inline]
    pub fn write_f64_be(&mut self, val: f64) {
        self.buf.put_f64(val);
    }

    /// Write a `1..=8`-byte unsigned big-endian integer with overflow checking.
    #[inline]
    pub fn write_uint_be(&mut self, n_bytes: usize, val: u64) -> WireCodecResult<()> {
        if n_bytes == 0 || n_bytes > 8 {
            return Err(WireCodecError::InvalidData(
                "write_uint_be byte width must be in 1..=8",
            ));
        }
        if n_bytes < 8 {
            let max = (1u64 << (n_bytes * 8)) - 1;
            if val > max {
                return Err(WireCodecError::LengthOverflow {
                    value: val as usize,
                    max: max as usize,
                });
            }
        }
        self.buf.put_uint(val, n_bytes);
        Ok(())
    }

    /// Write an unsigned LEB128 integer (AV1 OBU `leb128()`).
    pub fn write_uleb128(&mut self, mut val: u64) {
        loop {
            let mut byte = (val & 0x7F) as u8;
            val >>= 7;
            if val != 0 {
                byte |= 0x80;
                self.buf.put_u8(byte);
            } else {
                self.buf.put_u8(byte);
                break;
            }
        }
    }

    /// Encode an unsigned number in the shortest extended UTF-8 form
    /// (RFC 9639 §9.1.5). Reject values wider than 36 bits before writing.
    pub fn write_utf8_uint(&mut self, value: u64) -> WireCodecResult<()> {
        let width = crate::byte_reader::utf8_uint_len(value)?;
        if width == 1 {
            self.write_u8(value as u8);
        } else {
            let prefix = u8::MAX << (8 - width);
            self.write_u8(prefix | (value >> (6 * (width - 1))) as u8);
            for index in (0..width - 1).rev() {
                self.write_u8(0x80 | ((value >> (6 * index)) as u8 & 0x3f));
            }
        }
        Ok(())
    }

    /// Encode a MOQT vi64 in its shortest form, including the nine-octet escape.
    pub fn write_vi64(&mut self, value: u64) {
        self.buf.put_slice(vi64_bytes(value, &mut [0; 9]));
    }

    /// Write an RFC 9000 §16 62-bit QUIC variable-length integer (`1`, `2`, `4`, or `8` bytes).
    #[inline]
    pub fn write_quic_varint(&mut self, val: u64) -> WireCodecResult<()> {
        if val > QUIC_VARINT_MAX {
            return Err(WireCodecError::VarIntOverflow("quic_varint"));
        }
        if val < (1 << 6) {
            self.buf.put_u8(val as u8);
        } else if val < (1 << 14) {
            self.buf.put_u16(0x4000 | (val as u16));
        } else if val < (1 << 30) {
            self.buf.put_u32(0x8000_0000 | (val as u32));
        } else {
            self.buf.put_u64(0xC000_0000_0000_0000 | val);
        }
        Ok(())
    }

    #[inline]
    pub fn write_slice(&mut self, slice: &[u8]) {
        self.buf.put_slice(slice);
    }

    #[inline]
    pub fn write_zeros(&mut self, count: usize) {
        if count > 0 {
            self.buf.put_bytes(0, count);
        }
    }

    /// Append `0..align` zero bytes so `self.len()` is a multiple of `align` (returns bytes added).
    #[inline]
    pub fn pad_to_alignment(&mut self, align: usize) -> usize {
        self.pad_since(0, align)
    }

    /// Append `0..align` zero bytes so `self.len() - start` is a multiple of `align`.
    #[inline]
    pub fn pad_since(&mut self, start: usize, align: usize) -> usize {
        if align <= 1 {
            return 0;
        }
        let rem = (self.buf.len() - start) % align;
        if rem == 0 {
            0
        } else {
            let pad = align - rem;
            self.buf.put_bytes(0, pad);
            pad
        }
    }

    /// Append one record, rolling back on a payload or finalization error.
    pub fn transaction<T, E>(
        &mut self,
        f: impl FnOnce(&mut ByteWriter<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let start = self.buf.len();
        let result = f(&mut ByteWriter::new(self.buf));
        if result.is_err() {
            self.buf.truncate(start);
        }
        result
    }

    fn try_with_length<E: From<WireCodecError>>(
        &mut self,
        width: usize,
        excluded: usize,
        f: impl FnOnce(&mut ByteWriter<'_>) -> Result<(), E>,
    ) -> Result<usize, E> {
        self.transaction(|writer| {
            let slot = writer.len();
            writer.buf.put_bytes(0, width);
            f(writer)?;
            let length = (writer.len() - slot - width).checked_sub(excluded).ok_or(
                WireCodecError::InvalidData("incomplete length-prefixed header"),
            )?;
            let max = u32::MAX as usize >> (32 - width * 8);
            if length > max {
                return Err(WireCodecError::LengthOverflow { value: length, max }.into());
            }
            writer.buf[slot..slot + width]
                .copy_from_slice(&(length as u32).to_be_bytes()[4 - width..]);
            Ok(length)
        })
    }

    /// Write a vi64 byte length and its body atomically (MOQT draft-23 §8.1).
    ///
    /// The closure runs once. Short bodies need no move. For a wider prefix the
    /// body slides right once, after the length has passed the caller's limit.
    pub fn try_with_vi64_len<E: From<WireCodecError>>(
        &mut self,
        max: usize,
        f: impl FnOnce(&mut ByteWriter<'_>) -> Result<(), E>,
    ) -> Result<usize, E> {
        self.transaction(|writer| {
            let slot = writer.len();
            writer.write_u8(0);
            f(writer)?;
            let end = writer.len();
            let length = end - slot - 1;
            if length > max {
                return Err(WireCodecError::LengthOverflow { value: length, max }.into());
            }
            let mut storage = [0; 9];
            let prefix = vi64_bytes(length as u64, &mut storage);
            let start = slot + prefix.len();
            if prefix.len() > 1 {
                writer.buf.resize(end + (prefix.len() - 1), 0);
                writer.buf.copy_within(slot + 1..end, start);
            }
            writer.buf[slot..start].copy_from_slice(prefix);
            Ok(length)
        })
    }

    /// Exclude the fixed header between the length and its payload from the byte count.
    pub fn try_with_u24_be_len_excluding<E: From<WireCodecError>>(
        &mut self,
        header_len: usize,
        f: impl FnOnce(&mut ByteWriter<'_>) -> Result<(), E>,
    ) -> Result<usize, E> {
        self.try_with_length(3, header_len, f)
    }

    pub fn with_u16_be_len(
        &mut self,
        f: impl FnOnce(&mut ByteWriter<'_>),
    ) -> WireCodecResult<usize> {
        self.try_with_u16_be_len(|writer| {
            f(writer);
            Ok(())
        })
    }

    pub fn try_with_u16_be_len<E: From<WireCodecError>>(
        &mut self,
        f: impl FnOnce(&mut ByteWriter<'_>) -> Result<(), E>,
    ) -> Result<usize, E> {
        self.try_with_length(2, 0, f)
    }

    pub fn with_u24_be_len(
        &mut self,
        f: impl FnOnce(&mut ByteWriter<'_>),
    ) -> WireCodecResult<usize> {
        self.try_with_u24_be_len(|writer| {
            f(writer);
            Ok(())
        })
    }

    pub fn try_with_u24_be_len<E: From<WireCodecError>>(
        &mut self,
        f: impl FnOnce(&mut ByteWriter<'_>) -> Result<(), E>,
    ) -> Result<usize, E> {
        self.try_with_length(3, 0, f)
    }

    pub fn with_u32_be_len(
        &mut self,
        f: impl FnOnce(&mut ByteWriter<'_>),
    ) -> WireCodecResult<usize> {
        self.try_with_u32_be_len(|writer| {
            f(writer);
            Ok(())
        })
    }

    pub fn try_with_u32_be_len<E: From<WireCodecError>>(
        &mut self,
        f: impl FnOnce(&mut ByteWriter<'_>) -> Result<(), E>,
    ) -> Result<usize, E> {
        self.try_with_length(4, 0, f)
    }
}

#[inline]
fn vi64_bytes(value: u64, storage: &mut [u8; 9]) -> &[u8] {
    let width = crate::vi64_len(value);
    storage[1..].copy_from_slice(&value.to_be_bytes());
    let bytes = &mut storage[9 - width..];
    if width == 9 {
        bytes[0] = 0xff;
    } else {
        bytes[0] |= !(0xffu8 >> (width - 1));
    }
    bytes
}

impl std::fmt::Write for ByteWriter<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.write_slice(s.as_bytes());
        Ok(())
    }
}
