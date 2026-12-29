use bytes::Bytes;

use crate::{
    EscapedValueWidths,
    ebsp::rbsp_vec_to_ebsp_bytes,
    errors::{WireCodecError, WireCodecResult},
};

/// Endian-agnostic bit-level write contract with ITU-T, MPEG, AV1 and VPx
/// variable-length coding primitives.
pub trait BitWrite {
    fn write_bit(&mut self, bit: bool);

    fn write_bits(&mut self, count: u32, value: u64) -> WireCodecResult<()> {
        if count > 64 {
            return Err(WireCodecError::InvalidBitCount { count, max: 64 });
        }
        if count < 64 && (value >> count) != 0 {
            return Err(WireCodecError::LengthOverflow {
                value: value as usize,
                max: ((1u64 << count) - 1) as usize,
            });
        }
        for shift in (0..count).rev() {
            self.write_bit(((value >> shift) & 1) != 0);
        }
        Ok(())
    }

    fn is_byte_aligned(&self) -> bool;

    fn byte_align_zero(&mut self) {
        while !self.is_byte_aligned() {
            self.write_bit(false);
        }
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> WireCodecResult<()> {
        for &b in bytes {
            self.write_bits(8, b as u64)?;
        }
        Ok(())
    }

    /// Write ITU-T H.264 / H.265 `rbsp_trailing_bits()` (`1` stop bit + `0` byte-alignment bits).
    fn write_rbsp_trailing_bits(&mut self) {
        self.write_bit(true);
        self.byte_align_zero();
    }

    /// Write a two's-complement signed integer of `count` bits (`1..=64`).
    fn write_signed(&mut self, count: u32, value: i64) -> WireCodecResult<()> {
        if count == 0 || count > 64 {
            return Err(WireCodecError::InvalidBitCount { count, max: 64 });
        }
        if count < 64 {
            let min = -(1i64 << (count - 1));
            let max = (1i64 << (count - 1)) - 1;
            if value < min || value > max {
                return Err(WireCodecError::InvalidData(
                    "signed value out of bit-width range",
                ));
            }
            let masked = (value as u64) & ((1u64 << count) - 1);
            self.write_bits(count, masked)
        } else {
            self.write_bits(64, value as u64)
        }
    }

    /// ITU-T H.264 / H.265 unsigned Exp-Golomb `ue(v)` (`0..=u64::MAX - 1`).
    fn write_ue(&mut self, value: u64) -> WireCodecResult<()> {
        let Some(code_plus_one) = value.checked_add(1) else {
            return Err(WireCodecError::VarIntOverflow("exp-golomb ue(v)"));
        };
        let bit_len = u64::BITS - code_plus_one.leading_zeros();
        let leading_zeros = bit_len - 1;
        for _ in 0..leading_zeros {
            self.write_bit(false);
        }
        self.write_bits(bit_len, code_plus_one)
    }

    /// ITU-T H.264 / H.265 signed Exp-Golomb `se(v)`.
    fn write_se(&mut self, value: i64) -> WireCodecResult<()> {
        let code_num = if value == 0 {
            0u64
        } else if value > 0 {
            (value as u64)
                .checked_mul(2)
                .and_then(|v| v.checked_sub(1))
                .ok_or(WireCodecError::VarIntOverflow("exp-golomb se(v)"))?
        } else if value == i64::MIN {
            return Err(WireCodecError::VarIntOverflow("exp-golomb se(v)"));
        } else {
            (value.unsigned_abs())
                .checked_mul(2)
                .ok_or(WireCodecError::VarIntOverflow("exp-golomb se(v)"))?
        };
        self.write_ue(code_num)
    }

    /// ITU-T H.264 truncated Exp-Golomb `te(v)` given syntax range `0..=max`.
    fn write_te(&mut self, max: u64, value: u64) -> WireCodecResult<()> {
        if value > max {
            return Err(WireCodecError::LengthOverflow {
                value: value as usize,
                max: max as usize,
            });
        }
        if max == 0 {
            Ok(())
        } else if max == 1 {
            self.write_bit(value == 0);
            Ok(())
        } else {
            self.write_ue(value)
        }
    }

    /// ISO/IEC 23003-3:2020, Table 19. Check the entire value before
    /// writing even the first escape into an unaligned stream.
    fn write_escaped_value(
        &mut self,
        widths: EscapedValueWidths,
        mut value: u32,
    ) -> WireCodecResult<()> {
        let max = widths.max_value();
        if value > max {
            return Err(WireCodecError::ValueOutOfRange {
                value: value.into(),
                min: 0,
                max: max.into(),
            });
        }
        for bits in widths.widths() {
            if bits == 0 {
                break;
            }
            let escape = (1u32 << bits) - 1;
            self.write_bits(bits.into(), value.min(escape).into())?;
            if value < escape {
                break;
            }
            value -= escape;
        }
        Ok(())
    }

    /// AV1 §4.10.3 `uvlc()` variable-length unsigned 32-bit integer.
    fn write_uvlc(&mut self, value: u32) -> WireCodecResult<()> {
        if value == u32::MAX {
            self.write_bits(32, 0)?;
            self.write_bit(true);
            return Ok(());
        }
        self.write_ue(value as u64)
    }

    /// AV1 §4.10.7 non-symmetric unsigned integer `ns(n)` in `0..n`.
    fn write_ns(&mut self, n: u32, value: u32) -> WireCodecResult<()> {
        if n == 0 || value >= n {
            return Err(WireCodecError::LengthOverflow {
                value: value as usize,
                max: n.saturating_sub(1) as usize,
            });
        }
        if n == 1 {
            return Ok(());
        }
        let w = u32::BITS - n.leading_zeros();
        let m = (1u64 << w) - (n as u64);
        let v = value as u64;
        if v < m {
            self.write_bits(w - 1, v)
        } else {
            let shifted = v + m;
            self.write_bits(w - 1, shifted >> 1)?;
            self.write_bit((shifted & 1) != 0);
            Ok(())
        }
    }

    /// AV1 §4.10.6 signed `n`-bit integer `su(n)`.
    fn write_su(&mut self, n: u32, value: i32) -> WireCodecResult<()> {
        if n == 0 || n > 32 {
            return Err(WireCodecError::InvalidBitCount { count: n, max: 32 });
        }
        self.write_signed(n, value as i64)
    }
}

/// MSB-first single-pass bit writer — eliminates double-pass bit-counting traits!
#[derive(Debug, Default, Clone)]
pub struct MsbBitWriter {
    bytes: Vec<u8>,
    cur_byte: u8,
    used_bits: u8,
}

impl MsbBitWriter {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn with_capacity(byte_cap: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(byte_cap),
            cur_byte: 0,
            used_bits: 0,
        }
    }

    #[inline]
    pub fn bits_written(&self) -> usize {
        self.bytes.len() * 8 + (self.used_bits as usize)
    }

    /// Append one record without copying the existing bitstream. A failed
    /// encoder leaves even a partially filled leading byte unchanged.
    pub fn encode_record<T: crate::BitEncode + ?Sized>(
        &mut self,
        value: &T,
    ) -> Result<(), T::Error> {
        let (len, byte, used) = (self.bytes.len(), self.cur_byte, self.used_bits);
        let result = value.encode_bits(self);
        if result.is_err() {
            self.bytes.truncate(len);
            self.cur_byte = byte;
            self.used_bits = used;
        }
        result
    }

    /// Pad any partial byte with zeros and return the raw byte buffer.
    pub fn into_vec(mut self) -> Vec<u8> {
        self.byte_align_zero();
        self.bytes
    }

    pub fn into_bytes(self) -> Bytes {
        Bytes::from(self.into_vec())
    }

    /// Finalize into wire-ready EBSP [`Bytes`] (inserting `0x03` emulation-prevention bytes
    /// where needed — ideal for H.264 / HEVC `SPS` / `PPS` / `VPS` serialization).
    pub fn into_ebsp_bytes(self) -> Bytes {
        rbsp_vec_to_ebsp_bytes(self.into_vec())
    }
}

impl BitWrite for MsbBitWriter {
    #[inline]
    fn write_bit(&mut self, bit: bool) {
        self.cur_byte = (self.cur_byte << 1) | (bit as u8);
        self.used_bits += 1;
        if self.used_bits == 8 {
            self.bytes.push(self.cur_byte);
            self.cur_byte = 0;
            self.used_bits = 0;
        }
    }

    fn write_bits(&mut self, count: u32, value: u64) -> WireCodecResult<()> {
        if count > 64 {
            return Err(WireCodecError::InvalidBitCount { count, max: 64 });
        }
        if count == 0 {
            return Ok(());
        }
        if count < 64 && (value >> count) != 0 {
            return Err(WireCodecError::LengthOverflow {
                value: value as usize,
                max: ((1u64 << count) - 1) as usize,
            });
        }
        let mut rem = count as u8;
        while rem > 0 {
            let space = 8 - self.used_bits;
            let take = rem.min(space);
            let shift = rem - take;
            let mask = if take == 8 {
                0xFFu64
            } else {
                (1u64 << take) - 1
            };
            let chunk = ((value >> shift) & mask) as u8;
            self.cur_byte = if take == 8 {
                chunk
            } else {
                (self.cur_byte << take) | chunk
            };
            self.used_bits += take;
            if self.used_bits == 8 {
                self.bytes.push(self.cur_byte);
                self.cur_byte = 0;
                self.used_bits = 0;
            }
            rem -= take;
        }
        Ok(())
    }

    #[inline]
    fn is_byte_aligned(&self) -> bool {
        self.used_bits == 0
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> WireCodecResult<()> {
        if self.used_bits == 0 {
            self.bytes.extend_from_slice(bytes);
            return Ok(());
        }
        for &b in bytes {
            self.write_bits(8, b as u64)?;
        }
        Ok(())
    }
}

/// LSB-first single-pass bit writer (for RFC 6386 VP8 frame tag generation / testing).
#[derive(Debug, Default, Clone)]
pub struct LsbBitWriter {
    bytes: Vec<u8>,
    cur_byte: u8,
    used_bits: u8,
}

impl LsbBitWriter {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn into_vec(mut self) -> Vec<u8> {
        self.byte_align_zero();
        self.bytes
    }

    pub fn into_bytes(self) -> Bytes {
        Bytes::from(self.into_vec())
    }
}

impl BitWrite for LsbBitWriter {
    #[inline]
    fn write_bit(&mut self, bit: bool) {
        self.cur_byte |= (bit as u8) << self.used_bits;
        self.used_bits += 1;
        if self.used_bits == 8 {
            self.bytes.push(self.cur_byte);
            self.cur_byte = 0;
            self.used_bits = 0;
        }
    }

    fn write_bits(&mut self, count: u32, value: u64) -> WireCodecResult<()> {
        if count > 64 {
            return Err(WireCodecError::InvalidBitCount { count, max: 64 });
        }
        if count < 64 && (value >> count) != 0 {
            return Err(WireCodecError::LengthOverflow {
                value: value as usize,
                max: ((1u64 << count) - 1) as usize,
            });
        }
        for shift in 0..count {
            self.write_bit(((value >> shift) & 1) != 0);
        }
        Ok(())
    }

    #[inline]
    fn is_byte_aligned(&self) -> bool {
        self.used_bits == 0
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> WireCodecResult<()> {
        if self.used_bits == 0 {
            self.bytes.extend_from_slice(bytes);
            return Ok(());
        }
        for &b in bytes {
            self.write_bits(8, b as u64)?;
        }
        Ok(())
    }
}
