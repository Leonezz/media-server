use crate::errors::{WireCodecError, WireCodecResult};

/// Field widths of the MPEG audio `escapedValue(nBits1,nBits2,nBits3)`
/// code (ISO/IEC 23003-3:2020, Table 19). A zero third width omits the
/// last increment. The complete value must fit in a u32.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EscapedValueWidths([u8; 3]);

impl EscapedValueWidths {
    pub const fn try_new(first: u8, second: u8, third: u8) -> Option<Self> {
        if first == 0
            || second == 0
            || first >= u32::BITS as u8
            || second >= u32::BITS as u8
            || third >= u32::BITS as u8
        {
            return None;
        }
        let widths = Self([first, second, third]);
        if widths.capacity() > u32::MAX as u64 {
            return None;
        }
        Some(widths)
    }

    pub const fn widths(self) -> [u8; 3] {
        self.0
    }

    const fn capacity(self) -> u64 {
        let [a, b, c] = self.0;
        ((1u64 << a) - 1) + ((1u64 << b) - 1) + ((1u64 << c) - 1)
    }

    pub const fn max_value(self) -> u32 {
        self.capacity() as u32
    }
}

/// Endian-agnostic bit-level read contract with ITU-T, MPEG, AV1 and VPx
/// variable-length coding primitives.
pub trait BitRead {
    fn read_bit(&mut self) -> WireCodecResult<bool>;

    fn read_bits(&mut self, count: u32) -> WireCodecResult<u64> {
        if count > 64 {
            return Err(WireCodecError::InvalidBitCount { count, max: 64 });
        }
        let mut acc = 0u64;
        for _ in 0..count {
            acc = (acc << 1) | (self.read_bit()? as u64);
        }
        Ok(acc)
    }

    fn is_byte_aligned(&self) -> bool;

    fn byte_align(&mut self);

    fn has_bits(&self, count: usize) -> bool;

    /// Count logical bits up to a limit without consuming any input.
    /// Readers that scan escaped input override this to make one pass.
    fn available_bits_up_to(&self, limit: usize) -> usize {
        if self.has_bits(limit) {
            return limit;
        }
        let (mut low, mut high) = (0, limit);
        while high - low > 1 {
            let mid = low + (high - low) / 2;
            if self.has_bits(mid) {
                low = mid;
            } else {
                high = mid;
            }
        }
        low
    }

    fn read_bytes_vec(&mut self, len: usize) -> WireCodecResult<Vec<u8>> {
        let needed_bits = len.checked_mul(8).ok_or(WireCodecError::LengthOverflow {
            value: len,
            max: usize::MAX / 8,
        })?;
        let available = self.available_bits_up_to(needed_bits);
        if available < needed_bits {
            return Err(WireCodecError::eof_bits(needed_bits, available));
        }
        let mut out = Vec::with_capacity(len.min(64 * 1024));
        for _ in 0..len {
            out.push(self.read_u8(8)?);
        }
        Ok(out)
    }

    /// Read a two's-complement signed integer of `count` bits (`1..=64`).
    fn read_signed(&mut self, count: u32) -> WireCodecResult<i64> {
        if count == 0 || count > 64 {
            return Err(WireCodecError::InvalidBitCount { count, max: 64 });
        }
        let raw = self.read_bits(count)?;
        if count == 64 {
            Ok(raw as i64)
        } else {
            let shift = 64 - count;
            Ok(((raw << shift) as i64) >> shift)
        }
    }

    #[inline]
    fn read_u8(&mut self, count: u32) -> WireCodecResult<u8> {
        if count > 8 {
            return Err(WireCodecError::InvalidBitCount { count, max: 8 });
        }
        Ok(self.read_bits(count)? as u8)
    }

    #[inline]
    fn read_u16(&mut self, count: u32) -> WireCodecResult<u16> {
        if count > 16 {
            return Err(WireCodecError::InvalidBitCount { count, max: 16 });
        }
        Ok(self.read_bits(count)? as u16)
    }

    #[inline]
    fn read_u32(&mut self, count: u32) -> WireCodecResult<u32> {
        if count > 32 {
            return Err(WireCodecError::InvalidBitCount { count, max: 32 });
        }
        Ok(self.read_bits(count)? as u32)
    }

    fn skip_bits(&mut self, mut count: u32) -> WireCodecResult<()> {
        while count > 0 {
            let step = count.min(64);
            let _ = self.read_bits(step)?;
            count -= step;
        }
        Ok(())
    }

    /// Count zero bits up to the terminating one. If the limit is crossed,
    /// stop at the first impossible zero without reading a following field.
    fn read_unary(&mut self, max: u32) -> WireCodecResult<u32> {
        let mut count = 0;
        while !self.read_bit()? {
            if count == max {
                return Err(unary_overflow(max));
            }
            count += 1;
        }
        Ok(count)
    }

    /// Truncated unary: count ones up to the first zero or the supplied
    /// maximum. At the maximum there is no terminator to consume.
    fn read_truncated_unary(&mut self, max: u32) -> WireCodecResult<u32> {
        let mut count = 0;
        while count < max && self.read_bit()? {
            count += 1;
        }
        Ok(count)
    }

    /// Each all-ones group escapes to the next increment, if present.
    fn read_escaped_value(&mut self, widths: EscapedValueWidths) -> WireCodecResult<u32> {
        let mut value = 0;
        for bits in widths.widths() {
            if bits == 0 {
                break;
            }
            let part = self.read_u32(bits.into())?;
            value += part;
            if part < (1u32 << bits) - 1 {
                break;
            }
        }
        Ok(value)
    }

    /// Signed 32-bit Rice code with an unsigned unary quotient and a
    /// fixed-width remainder, folded as 0, -1, 1, -2, 2, ... (RFC 9639 §9.2.7.2).
    /// A format may further restrict the range of the decoded integer.
    fn read_signed_rice(&mut self, parameter: u8) -> WireCodecResult<i32> {
        let k = u32::from(parameter);
        if k >= u32::BITS {
            return Err(WireCodecError::InvalidBitCount {
                count: k,
                max: u32::BITS - 1,
            });
        }
        let quotient = self.read_unary(u32::MAX >> k)?;
        let remainder = self.read_u32(k)?;
        let folded = (quotient << k) | remainder;
        Ok(((folded >> 1) as i32) ^ -((folded & 1) as i32))
    }

    /// ITU-T H.264 / H.265 unsigned Exp-Golomb `ue(v)` (`0..=u64::MAX - 1`).
    fn read_ue(&mut self) -> WireCodecResult<u64> {
        let mut leading_zeros = 0u32;
        while !self.read_bit()? {
            leading_zeros += 1;
            if leading_zeros > 63 {
                return Err(WireCodecError::VarIntOverflow("exp-golomb ue(v)"));
            }
        }
        if leading_zeros == 0 {
            return Ok(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        if leading_zeros == 63 {
            (1u64 << 63)
                .checked_sub(1)
                .and_then(|base| base.checked_add(suffix))
                .ok_or(WireCodecError::VarIntOverflow("exp-golomb ue(v)"))
        } else {
            Ok(((1u64 << leading_zeros) - 1) + suffix)
        }
    }

    /// ITU-T H.264 / H.265 signed Exp-Golomb `se(v)`.
    fn read_se(&mut self) -> WireCodecResult<i64> {
        let code_num = self.read_ue()?;
        let abs = (code_num >> 1) + (code_num & 1);
        if (code_num & 1) == 1 {
            i64::try_from(abs).map_err(|_| WireCodecError::VarIntOverflow("exp-golomb se(v)"))
        } else if abs == (1u64 << 63) {
            Ok(i64::MIN)
        } else {
            i64::try_from(abs)
                .map(|v| -v)
                .map_err(|_| WireCodecError::VarIntOverflow("exp-golomb se(v)"))
        }
    }

    /// ITU-T H.264 truncated Exp-Golomb `te(v)` given syntax range `0..=max`.
    fn read_te(&mut self, max: u64) -> WireCodecResult<u64> {
        if max == 0 {
            Ok(0)
        } else if max == 1 {
            Ok((!self.read_bit()?) as u64)
        } else {
            self.read_ue()
        }
    }

    /// AV1 §4.10.3 `uvlc()` variable-length unsigned 32-bit integer.
    fn read_uvlc(&mut self) -> WireCodecResult<u32> {
        let mut leading_zeros = 0u32;
        while !self.read_bit()? {
            leading_zeros += 1;
            if leading_zeros > 64 {
                return Err(WireCodecError::VarIntOverflow("av1 uvlc"));
            }
        }
        if leading_zeros >= 32 {
            return Ok(u32::MAX);
        }
        if leading_zeros == 0 {
            return Ok(0);
        }
        let value = self.read_bits(leading_zeros)? as u32;
        Ok(value + ((1u32 << leading_zeros) - 1))
    }

    /// AV1 §4.10.7 non-symmetric unsigned integer `ns(n)` in `0..n`.
    fn read_ns(&mut self, n: u32) -> WireCodecResult<u32> {
        if n <= 1 {
            return Ok(0);
        }
        let w = u32::BITS - n.leading_zeros();
        let m = (1u64 << w) - (n as u64);
        let v = self.read_bits(w - 1)?;
        if v < m {
            return Ok(v as u32);
        }
        let extra_bit = self.read_bit()? as u64;
        Ok(((v << 1) - m + extra_bit) as u32)
    }

    /// AV1 §4.10.6 signed `n`-bit integer `su(n)`.
    fn read_su(&mut self, n: u32) -> WireCodecResult<i32> {
        if n == 0 || n > 32 {
            return Err(WireCodecError::InvalidBitCount { count: n, max: 32 });
        }
        Ok(self.read_signed(n)? as i32)
    }
}

fn unary_overflow(max: u32) -> WireCodecError {
    WireCodecError::ValueOutOfRange {
        value: u64::from(max) + 1,
        min: 0,
        max: max.into(),
    }
}

/// The owned and borrowed MSB readers can skip a whole zero byte at
/// once. Keep the same failure position as the bit-at-a-time fallback.
pub(crate) fn read_msb_unary(
    data: &[u8],
    pos: &mut usize,
    end: usize,
    max: u32,
) -> WireCodecResult<u32> {
    let mut count = 0;
    while *pos < end
        && let Some(&byte) = data.get(*pos >> 3)
    {
        let offset = *pos & 7;
        let left = (8 - offset).min(end - *pos) as u32;
        let zeros = (byte << offset).leading_zeros().min(left);
        if zeros > max - count {
            *pos += (max - count) as usize + 1;
            return Err(unary_overflow(max));
        }
        *pos += zeros as usize;
        count += zeros;
        if zeros < left {
            *pos += 1;
            return Ok(count);
        }
    }
    Err(WireCodecError::eof_bits(1, 0))
}

/// MSB-first (big-endian bit order) reader over `&[u8]` — used by H.264, HEVC, VP9, AV1, AAC.
#[derive(Debug, Clone)]
pub struct MsbBitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> MsbBitReader<'a> {
    #[inline]
    pub const fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    #[inline]
    pub const fn total_bits(&self) -> usize {
        self.data.len().saturating_mul(8)
    }

    #[inline]
    pub const fn position_bits(&self) -> usize {
        self.bit_pos
    }

    #[inline]
    pub const fn remaining_bits(&self) -> usize {
        self.total_bits().saturating_sub(self.bit_pos)
    }

    #[inline]
    pub fn peek_bits(&self, count: u32) -> WireCodecResult<u64> {
        let mut cloned = self.clone();
        cloned.read_bits(count)
    }
}

impl<'a> BitRead for MsbBitReader<'a> {
    #[inline]
    fn read_unary(&mut self, max: u32) -> WireCodecResult<u32> {
        let end = self.total_bits();
        read_msb_unary(self.data, &mut self.bit_pos, end, max)
    }

    #[inline]
    fn read_bit(&mut self) -> WireCodecResult<bool> {
        let rem = self.remaining_bits();
        if rem == 0 {
            return Err(WireCodecError::eof_bits(1, 0));
        }
        let byte_idx = self.bit_pos >> 3;
        let bit_idx = 7 - (self.bit_pos & 7);
        self.bit_pos += 1;
        Ok(((self.data[byte_idx] >> bit_idx) & 1) != 0)
    }

    fn read_bits(&mut self, count: u32) -> WireCodecResult<u64> {
        if count > 64 {
            return Err(WireCodecError::InvalidBitCount { count, max: 64 });
        }
        if count == 0 {
            return Ok(0);
        }
        let rem = self.remaining_bits();
        if (count as usize) > rem {
            return Err(WireCodecError::eof_bits(count as usize, rem));
        }
        let mut needed = count as usize;
        let mut acc = 0u64;
        while needed > 0 {
            let byte_idx = self.bit_pos >> 3;
            let bit_offset = self.bit_pos & 7;
            let avail = 8 - bit_offset;
            let take = needed.min(avail);
            let shift = avail - take;
            let mask = if take == 8 { 0xFFu8 } else { (1u8 << take) - 1 };
            let bits = (self.data[byte_idx] >> shift) & mask;
            acc = if take == 64 {
                bits as u64
            } else {
                (acc << take) | (bits as u64)
            };
            self.bit_pos += take;
            needed -= take;
        }
        Ok(acc)
    }

    #[inline]
    fn is_byte_aligned(&self) -> bool {
        (self.bit_pos & 7) == 0
    }

    #[inline]
    fn byte_align(&mut self) {
        let rem = self.bit_pos & 7;
        if rem != 0 {
            self.bit_pos = (self.bit_pos + (8 - rem)).min(self.total_bits());
        }
    }

    #[inline]
    fn has_bits(&self, count: usize) -> bool {
        self.remaining_bits() >= count
    }

    #[inline]
    fn available_bits_up_to(&self, limit: usize) -> usize {
        self.remaining_bits().min(limit)
    }

    fn read_bytes_vec(&mut self, len: usize) -> WireCodecResult<Vec<u8>> {
        let needed_bits = len.checked_mul(8).ok_or(WireCodecError::LengthOverflow {
            value: len,
            max: usize::MAX / 8,
        })?;
        let rem = self.remaining_bits();
        if needed_bits > rem {
            return Err(WireCodecError::eof_bits(needed_bits, rem));
        }
        if (self.bit_pos & 7) == 0 {
            let start = self.bit_pos >> 3;
            self.bit_pos += needed_bits;
            return Ok(self.data[start..start + len].to_vec());
        }
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push(self.read_u8(8)?);
        }
        Ok(out)
    }
}

/// LSB-first (little-endian bit order) reader over `&[u8]` — used by RFC 6386 VP8 frame tags
/// (`bit 0` of `byte 0` is read first; multi-bit fields assemble low-order bits first).
#[derive(Debug, Clone)]
pub struct LsbBitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> LsbBitReader<'a> {
    #[inline]
    pub const fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    #[inline]
    pub const fn total_bits(&self) -> usize {
        self.data.len().saturating_mul(8)
    }

    #[inline]
    pub const fn remaining_bits(&self) -> usize {
        self.total_bits().saturating_sub(self.bit_pos)
    }
}

impl<'a> BitRead for LsbBitReader<'a> {
    #[inline]
    fn read_bit(&mut self) -> WireCodecResult<bool> {
        let rem = self.remaining_bits();
        if rem == 0 {
            return Err(WireCodecError::eof_bits(1, 0));
        }
        let byte_idx = self.bit_pos >> 3;
        let bit_idx = self.bit_pos & 7;
        self.bit_pos += 1;
        Ok(((self.data[byte_idx] >> bit_idx) & 1) != 0)
    }

    fn read_bits(&mut self, count: u32) -> WireCodecResult<u64> {
        if count > 64 {
            return Err(WireCodecError::InvalidBitCount { count, max: 64 });
        }
        if count == 0 {
            return Ok(0);
        }
        let rem = self.remaining_bits();
        if (count as usize) > rem {
            return Err(WireCodecError::eof_bits(count as usize, rem));
        }
        let mut acc = 0u64;
        for shift in 0..count {
            let bit = self.read_bit()? as u64;
            acc |= bit << shift;
        }
        Ok(acc)
    }

    #[inline]
    fn is_byte_aligned(&self) -> bool {
        (self.bit_pos & 7) == 0
    }

    #[inline]
    fn byte_align(&mut self) {
        let rem = self.bit_pos & 7;
        if rem != 0 {
            self.bit_pos = (self.bit_pos + (8 - rem)).min(self.total_bits());
        }
    }

    #[inline]
    fn has_bits(&self, count: usize) -> bool {
        self.remaining_bits() >= count
    }

    #[inline]
    fn available_bits_up_to(&self, limit: usize) -> usize {
        self.remaining_bits().min(limit)
    }
}

/// Zero-allocation streaming RBSP bit reader over raw EBSP `&[u8]` (ITU-T H.264 / H.265).
///
/// Transparently skips `0x03` emulation-prevention bytes following `0x00 0x00` without
/// copying or allocating a temporary unescaped buffer, and implements exact `more_rbsp_data()`.
#[derive(Debug, Clone)]
pub struct RbspBitReader<'a> {
    ebsp: &'a [u8],
    next_idx: usize,
    zeros_run: u8,
    cur_byte: u8,
    bits_left: u8,
}

impl<'a> RbspBitReader<'a> {
    #[inline]
    pub const fn new(ebsp: &'a [u8]) -> Self {
        Self {
            ebsp,
            next_idx: 0,
            zeros_run: 0,
            cur_byte: 0,
            bits_left: 0,
        }
    }

    fn pull_next_rbsp_byte(&mut self) -> Option<u8> {
        while self.next_idx < self.ebsp.len() {
            let b = self.ebsp[self.next_idx];
            self.next_idx += 1;
            if self.zeros_run == 2 && b == 0x03 {
                self.zeros_run = 0;
                continue;
            }
            self.zeros_run = if b == 0 {
                self.zeros_run.saturating_add(1).min(2)
            } else {
                0
            };
            return Some(b);
        }
        None
    }

    pub(crate) fn remaining_logical_bits(&self) -> WireCodecResult<u32> {
        crate::ebsp::remaining_rbsp_bits(
            &self.ebsp[self.next_idx..],
            self.zeros_run,
            self.bits_left,
            |_| {},
        )
    }

    /// ITU-T H.264 §7.2 / H.265 §7.2 `more_rbsp_data()`: returns `true` iff any RBSP bit
    /// remains strictly prior to the final `rbsp_stop_one_bit` (`1` followed by zero bits).
    pub fn more_rbsp_data(&self) -> bool {
        self.rbsp_has_one(true)
    }

    pub(crate) fn rbsp_has_one(&self, after_first: bool) -> bool {
        crate::ebsp::rbsp_has_one(
            self.cur_byte,
            self.bits_left,
            &self.ebsp[self.next_idx..],
            self.zeros_run,
            after_first,
        )
    }
}

impl<'a> BitRead for RbspBitReader<'a> {
    fn read_bit(&mut self) -> WireCodecResult<bool> {
        if self.bits_left == 0 {
            let Some(next) = self.pull_next_rbsp_byte() else {
                return Err(WireCodecError::eof_bits(1, 0));
            };
            self.cur_byte = next;
            self.bits_left = 8;
        }
        self.bits_left -= 1;
        Ok(((self.cur_byte >> self.bits_left) & 1) != 0)
    }

    fn read_bits(&mut self, count: u32) -> WireCodecResult<u64> {
        if count > 64 {
            return Err(WireCodecError::InvalidBitCount { count, max: 64 });
        }
        if count == 0 {
            return Ok(0);
        }
        let mut needed = count as u8;
        let mut acc = 0u64;
        while needed > 0 {
            if self.bits_left == 0 {
                let Some(next) = self.pull_next_rbsp_byte() else {
                    let read_so_far = (count as usize) - (needed as usize);
                    return Err(WireCodecError::eof_bits(count as usize, read_so_far));
                };
                self.cur_byte = next;
                self.bits_left = 8;
            }
            let take = needed.min(self.bits_left);
            let shift = self.bits_left - take;
            let mask = if take == 8 { 0xFFu8 } else { (1u8 << take) - 1 };
            let bits = (self.cur_byte >> shift) & mask;
            acc = if take == 64 {
                bits as u64
            } else {
                (acc << take) | (bits as u64)
            };
            self.bits_left -= take;
            needed -= take;
        }
        Ok(acc)
    }

    #[inline]
    fn is_byte_aligned(&self) -> bool {
        self.bits_left == 0
    }

    #[inline]
    fn byte_align(&mut self) {
        self.bits_left = 0;
    }

    fn has_bits(&self, count: usize) -> bool {
        self.available_bits_up_to(count) == count
    }

    fn available_bits_up_to(&self, limit: usize) -> usize {
        let mut available = self.bits_left as usize;
        let mut probe = self.clone();
        while available < limit && probe.pull_next_rbsp_byte().is_some() {
            available = available.saturating_add(8);
        }
        available.min(limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contiguous_readers_count_remaining_bits_at_every_alignment() {
        use crate::inspect::{OwnedLsbBitReader, OwnedMsbBitReader};
        fn check(mut reader: impl BitRead) {
            for remaining in (0..=24).rev() {
                for limit in [0, 1, 7, 8, 13, 24, usize::MAX] {
                    assert_eq!(reader.available_bits_up_to(limit), remaining.min(limit));
                    assert!(reader.has_bits(remaining));
                    assert!(!reader.has_bits(remaining + 1));
                }
                if remaining != 0 {
                    reader.read_bit().unwrap();
                }
            }
        }
        let bytes = [0x37, 0x8c, 0xba];
        check(MsbBitReader::new(&bytes));
        check(LsbBitReader::new(&bytes));
        check(OwnedMsbBitReader::new(bytes));
        check(OwnedLsbBitReader::new(bytes));
    }

    #[test]
    fn default_read_bytes_vec_rejects_oversized_length_before_allocating() {
        let data = [0x12u8, 0x34u8];
        for reader in &mut [
            &mut LsbBitReader::new(&data) as &mut dyn BitRead,
            &mut RbspBitReader::new(&data),
            &mut MsbBitReader::new(&data),
        ] {
            assert!(matches!(
                reader.read_bytes_vec(usize::MAX / 4),
                Err(WireCodecError::LengthOverflow { .. })
            ));
            assert!(matches!(
                reader.read_bytes_vec(3),
                Err(WireCodecError::UnexpectedEof {
                    needed: 24,
                    remaining: 16,
                    ..
                })
            ));
            assert_eq!(reader.read_bytes_vec(2).unwrap(), data);
        }
        let mut escaped = RbspBitReader::new(&[0, 0, 3, 1]);
        escaped.read_bit().unwrap();
        assert!(matches!(
            escaped.read_bytes_vec(3),
            Err(WireCodecError::UnexpectedEof {
                needed: 24,
                remaining: 23,
                ..
            })
        ));
    }
}
