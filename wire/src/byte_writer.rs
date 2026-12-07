use tokio_util::bytes::{BufMut, BytesMut};

use crate::{
    byte_reader::QUIC_VARINT_MAX,
    errors::{WireCodecError, WireCodecResult},
};

#[derive(Debug, Clone, Copy)]
pub struct U8Slot(usize);

#[derive(Debug, Clone, Copy)]
pub struct U16BeSlot(usize);

#[derive(Debug, Clone, Copy)]
pub struct U24BeSlot(usize);

#[derive(Debug, Clone, Copy)]
pub struct U32BeSlot(usize);

/// Single-pass binary writer backed by [`BytesMut`] with O(1) in-place length backpatching.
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
    pub fn inner_mut(&mut self) -> &mut BytesMut {
        self.buf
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

    // --- O(1) Single-Pass Backpatching Slots ---

    #[inline]
    pub fn reserve_u8(&mut self) -> U8Slot {
        let pos = self.buf.len();
        self.buf.put_u8(0);
        U8Slot(pos)
    }

    #[inline]
    pub fn patch_u8(&mut self, slot: U8Slot, val: u8) {
        self.buf[slot.0] = val;
    }

    #[inline]
    pub fn finish_u8(&mut self, slot: U8Slot) -> WireCodecResult<usize> {
        let payload_len = self.buf.len() - slot.0 - 1;
        let len_u8 = u8::try_from(payload_len).map_err(|_| WireCodecError::LengthOverflow {
            value: payload_len,
            max: u8::MAX as usize,
        })?;
        self.buf[slot.0] = len_u8;
        Ok(payload_len)
    }

    #[inline]
    pub fn reserve_u16_be(&mut self) -> U16BeSlot {
        let pos = self.buf.len();
        self.buf.put_u16(0);
        U16BeSlot(pos)
    }

    #[inline]
    pub fn patch_u16_be(&mut self, slot: U16BeSlot, val: u16) {
        self.buf[slot.0..slot.0 + 2].copy_from_slice(&val.to_be_bytes());
    }

    #[inline]
    pub fn finish_u16_be(&mut self, slot: U16BeSlot) -> WireCodecResult<usize> {
        let payload_len = self.buf.len() - slot.0 - 2;
        let len_u16 = u16::try_from(payload_len).map_err(|_| WireCodecError::LengthOverflow {
            value: payload_len,
            max: u16::MAX as usize,
        })?;
        self.patch_u16_be(slot, len_u16);
        Ok(payload_len)
    }

    #[inline]
    pub fn reserve_u24_be(&mut self) -> U24BeSlot {
        let pos = self.buf.len();
        self.buf.put_slice(&[0, 0, 0]);
        U24BeSlot(pos)
    }

    #[inline]
    pub fn patch_u24_be(&mut self, slot: U24BeSlot, val: u32) -> WireCodecResult<()> {
        if val > 0x00FF_FFFF {
            return Err(WireCodecError::LengthOverflow {
                value: val as usize,
                max: 0x00FF_FFFF,
            });
        }
        self.buf[slot.0..slot.0 + 3].copy_from_slice(&[
            ((val >> 16) & 0xFF) as u8,
            ((val >> 8) & 0xFF) as u8,
            (val & 0xFF) as u8,
        ]);
        Ok(())
    }

    #[inline]
    pub fn finish_u24_be(&mut self, slot: U24BeSlot) -> WireCodecResult<usize> {
        let payload_len = self.buf.len() - slot.0 - 3;
        if payload_len > 0x00FF_FFFF {
            return Err(WireCodecError::LengthOverflow {
                value: payload_len,
                max: 0x00FF_FFFF,
            });
        }
        self.patch_u24_be(slot, payload_len as u32)?;
        Ok(payload_len)
    }

    #[inline]
    pub fn reserve_u32_be(&mut self) -> U32BeSlot {
        let pos = self.buf.len();
        self.buf.put_u32(0);
        U32BeSlot(pos)
    }

    #[inline]
    pub fn patch_u32_be(&mut self, slot: U32BeSlot, val: u32) {
        self.buf[slot.0..slot.0 + 4].copy_from_slice(&val.to_be_bytes());
    }

    #[inline]
    pub fn finish_u32_be(&mut self, slot: U32BeSlot) -> WireCodecResult<usize> {
        let payload_len = self.buf.len() - slot.0 - 4;
        let len_u32 = u32::try_from(payload_len).map_err(|_| WireCodecError::LengthOverflow {
            value: payload_len,
            max: u32::MAX as usize,
        })?;
        self.patch_u32_be(slot, len_u32);
        Ok(payload_len)
    }

    /// Encode an infallible nested body prefixed by its 16-bit big-endian byte length in one pass.
    pub fn with_u16_be_len<F>(&mut self, f: F) -> WireCodecResult<usize>
    where
        F: FnOnce(&mut Self),
    {
        let slot = self.reserve_u16_be();
        f(self);
        self.finish_u16_be(slot)
    }

    /// Encode a fallible nested body prefixed by its 16-bit big-endian byte length in one pass.
    pub fn try_with_u16_be_len<E, F>(&mut self, f: F) -> Result<usize, E>
    where
        E: From<WireCodecError>,
        F: FnOnce(&mut Self) -> Result<(), E>,
    {
        let slot = self.reserve_u16_be();
        f(self)?;
        Ok(self.finish_u16_be(slot)?)
    }

    /// Encode an infallible nested body prefixed by its 24-bit big-endian byte length in one pass.
    pub fn with_u24_be_len<F>(&mut self, f: F) -> WireCodecResult<usize>
    where
        F: FnOnce(&mut Self),
    {
        let slot = self.reserve_u24_be();
        f(self);
        self.finish_u24_be(slot)
    }

    /// Encode a fallible nested body prefixed by its 24-bit big-endian byte length in one pass.
    pub fn try_with_u24_be_len<E, F>(&mut self, f: F) -> Result<usize, E>
    where
        E: From<WireCodecError>,
        F: FnOnce(&mut Self) -> Result<(), E>,
    {
        let slot = self.reserve_u24_be();
        f(self)?;
        Ok(self.finish_u24_be(slot)?)
    }

    /// Encode an infallible nested body prefixed by its 32-bit big-endian byte length in one pass.
    pub fn with_u32_be_len<F>(&mut self, f: F) -> WireCodecResult<usize>
    where
        F: FnOnce(&mut Self),
    {
        let slot = self.reserve_u32_be();
        f(self);
        self.finish_u32_be(slot)
    }

    /// Encode a fallible nested body prefixed by its 32-bit big-endian byte length in one pass.
    pub fn try_with_u32_be_len<E, F>(&mut self, f: F) -> Result<usize, E>
    where
        E: From<WireCodecError>,
        F: FnOnce(&mut Self) -> Result<(), E>,
    {
        let slot = self.reserve_u32_be();
        f(self)?;
        Ok(self.finish_u32_be(slot)?)
    }
}
