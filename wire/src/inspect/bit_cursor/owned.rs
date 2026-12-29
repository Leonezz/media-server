//! Owned MSB-first and LSB-first bit sources with direct wire coordinates.
use std::{fmt, ops::Range};

use crate::{
    bit_reader::BitRead,
    errors::{WireCodecError, WireCodecResult},
    inspect::tree::{BitOrder, BitPos},
};

use super::{BitCursor, MsbBitCursor, ScopeTarget, TracedBitSource};

/// Stack-allocated MSB-first bit reader over `[u8; N]` or `Bytes`.
#[derive(Debug, Clone)]
pub struct OwnedMsbBitReader<B> {
    buf: B,
    bit_pos: usize,
    window: Range<usize>,
}

impl<B: AsRef<[u8]>> OwnedMsbBitReader<B> {
    #[inline]
    pub const fn new(buf: B) -> Self {
        Self {
            buf,
            bit_pos: 0,
            window: 0..usize::MAX,
        }
    }

    #[inline]
    fn end_bit(&self) -> usize {
        self.buf
            .as_ref()
            .len()
            .saturating_mul(8)
            .min(self.window.end)
    }

    #[inline]
    pub fn total_bits(&self) -> usize {
        self.end_bit().saturating_sub(self.window.start)
    }

    #[inline]
    pub fn remaining_bits(&self) -> usize {
        self.end_bit().saturating_sub(self.bit_pos)
    }

    pub(super) fn enter_window(&mut self, len: usize) -> WireCodecResult<Range<usize>> {
        let remaining = self.remaining_bits();
        if len > remaining {
            return Err(WireCodecError::eof_bits(len, remaining));
        }
        let child = self.bit_pos..self.bit_pos + len;
        Ok(std::mem::replace(&mut self.window, child))
    }

    pub(super) fn finish_window<T, E: From<WireCodecError>>(
        &mut self,
        parent: Range<usize>,
        result: Result<T, E>,
    ) -> Result<T, E> {
        let remaining = self.remaining_bits();
        self.window = parent;
        let value = result?;
        if remaining != 0 {
            return Err(WireCodecError::TrailingBits(remaining).into());
        }
        Ok(value)
    }
}

impl<B: AsRef<[u8]>> BitRead for OwnedMsbBitReader<B> {
    #[inline]
    fn read_unary(&mut self, max: u32) -> WireCodecResult<u32> {
        let end = self.end_bit();
        crate::bit_reader::read_msb_unary(self.buf.as_ref(), &mut self.bit_pos, end, max)
    }

    #[inline]
    fn read_bit(&mut self) -> WireCodecResult<bool> {
        let slice = self.buf.as_ref();
        if self.bit_pos >= self.end_bit() {
            return Err(WireCodecError::eof_bits(1, 0));
        }
        let byte_idx = self.bit_pos >> 3;
        let bit_idx = 7 - (self.bit_pos & 7);
        self.bit_pos += 1;
        Ok(((slice[byte_idx] >> bit_idx) & 1) != 0)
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
        let slice = self.buf.as_ref();
        let mut needed = count as usize;
        let mut acc = 0u64;
        while needed > 0 {
            let byte_idx = self.bit_pos >> 3;
            let bit_offset = self.bit_pos & 7;
            let avail = 8 - bit_offset;
            let take = needed.min(avail);
            let shift = avail - take;
            let mask = if take == 8 { 0xFFu8 } else { (1u8 << take) - 1 };
            let bits = (slice[byte_idx] >> shift) & mask;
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
        (self.bit_pos - self.window.start) & 7 == 0
    }

    #[inline]
    fn byte_align(&mut self) {
        let rem = (self.bit_pos - self.window.start) & 7;
        if rem != 0 {
            self.bit_pos = self.bit_pos.saturating_add(8 - rem).min(self.end_bit());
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
        // Only physical alignment permits a direct slice.
        if (self.bit_pos & 7) == 0 {
            let start = self.bit_pos >> 3;
            self.bit_pos += needed_bits;
            return Ok(self.buf.as_ref()[start..start + len].to_vec());
        }
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push(self.read_u8(8)?);
        }
        Ok(out)
    }
}

impl<B: AsRef<[u8]>> BitCursor for OwnedMsbBitReader<B> {}

impl<B: AsRef<[u8]>> MsbBitCursor for OwnedMsbBitReader<B> {
    #[inline]
    fn peek_bits(&self, count: u32) -> WireCodecResult<u64> {
        // Borrow even a non-Clone buffer. The probe inherits the exact bit
        // window, including an end in the middle of a physical byte.
        OwnedMsbBitReader {
            buf: self.buf.as_ref(),
            bit_pos: self.bit_pos,
            window: self.window.clone(),
        }
        .read_bits(count)
    }

    fn sub_bits<Sc, T, E, F>(&mut self, _scope: Sc, bit_len: usize, read: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        let parent = self.enter_window(bit_len)?;
        let result = read(self);
        self.finish_window(parent, result)
    }
}

/// Stack-allocated LSB-first bit reader over `[u8; N]` or `Bytes` (RFC 6386 VP8 headers).
#[derive(Debug, Clone)]
pub struct OwnedLsbBitReader<B> {
    buf: B,
    bit_pos: usize,
}

impl<B: AsRef<[u8]>> OwnedLsbBitReader<B> {
    #[inline]
    pub const fn new(buf: B) -> Self {
        Self { buf, bit_pos: 0 }
    }

    #[inline]
    pub fn total_bits(&self) -> usize {
        self.buf.as_ref().len().saturating_mul(8)
    }

    #[inline]
    pub fn remaining_bits(&self) -> usize {
        self.total_bits().saturating_sub(self.bit_pos)
    }
}

impl<B: AsRef<[u8]>> BitRead for OwnedLsbBitReader<B> {
    #[inline]
    fn read_bit(&mut self) -> WireCodecResult<bool> {
        let slice = self.buf.as_ref();
        let total = slice.len().saturating_mul(8);
        if self.bit_pos >= total {
            return Err(WireCodecError::eof_bits(1, 0));
        }
        let byte_idx = self.bit_pos >> 3;
        let bit_idx = self.bit_pos & 7;
        self.bit_pos += 1;
        Ok(((slice[byte_idx] >> bit_idx) & 1) != 0)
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

impl<B: AsRef<[u8]>> BitCursor for OwnedLsbBitReader<B> {}

impl<B: AsRef<[u8]>> TracedBitSource for OwnedMsbBitReader<B> {
    const BIT_ORDER: BitOrder = BitOrder::Msb0;

    #[inline]
    fn wire_pos(&self, base_byte: u32) -> BitPos {
        BitPos::from_total_bits(base_byte, self.bit_pos)
    }

    #[inline]
    fn eof_pos(&self, base_byte: u32) -> (BitPos, u32) {
        let total = self.end_bit();
        (BitPos::from_total_bits(base_byte, total), total as u32)
    }

    #[inline]
    fn logical_bits_read(&self) -> u32 {
        self.bit_pos as u32
    }
}

impl<B: AsRef<[u8]>> TracedBitSource for OwnedLsbBitReader<B> {
    const BIT_ORDER: BitOrder = BitOrder::Lsb0;

    #[inline]
    fn wire_pos(&self, base_byte: u32) -> BitPos {
        BitPos::from_total_bits(base_byte, self.bit_pos)
    }

    #[inline]
    fn eof_pos(&self, base_byte: u32) -> (BitPos, u32) {
        let total = self.total_bits();
        (BitPos::from_total_bits(base_byte, total), total as u32)
    }

    #[inline]
    fn logical_bits_read(&self) -> u32 {
        self.bit_pos as u32
    }
}
