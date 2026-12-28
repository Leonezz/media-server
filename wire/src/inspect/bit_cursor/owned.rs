//! Owned MSB-first and LSB-first bit sources with direct wire coordinates.
use crate::{
    bit_reader::{BitRead, skip_contiguous},
    errors::{WireCodecError, WireCodecResult},
    inspect::tree::{BitOrder, BitPos},
};

use super::{BitCursor, TracedBitSource};

/// Stack-allocated MSB-first bit reader over `[u8; N]` or `Bytes`.
#[derive(Debug, Clone)]
pub struct OwnedMsbBitReader<B> {
    buf: B,
    bit_pos: usize,
}

impl<B: AsRef<[u8]>> OwnedMsbBitReader<B> {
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

impl<B: AsRef<[u8]>> BitRead for OwnedMsbBitReader<B> {
    #[inline]
    fn read_bit(&mut self) -> WireCodecResult<bool> {
        let slice = self.buf.as_ref();
        let total = slice.len().saturating_mul(8);
        if self.bit_pos >= total {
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
    fn skip_bits(&mut self, count: u32) -> WireCodecResult<()> {
        skip_contiguous(self.total_bits(), &mut self.bit_pos, count)
    }

    #[inline]
    fn has_bits(&self, count: usize) -> bool {
        self.remaining_bits() >= count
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

impl<B: AsRef<[u8]>> super::MsbLookahead for OwnedMsbBitReader<B> {
    fn peek_bits(&self, count: u32) -> WireCodecResult<u64> {
        OwnedMsbBitReader {
            buf: self.buf.as_ref(),
            bit_pos: self.bit_pos,
        }
        .read_bits(count)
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
    fn skip_bits(&mut self, count: u32) -> WireCodecResult<()> {
        skip_contiguous(self.total_bits(), &mut self.bit_pos, count)
    }

    #[inline]
    fn has_bits(&self, count: usize) -> bool {
        self.remaining_bits() >= count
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
        let total = self.total_bits();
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
