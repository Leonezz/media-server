//! RBSP bit source and translation between logical bits and escaped wire bytes.
use bytes::Bytes;

use crate::{
    bit_reader::BitRead,
    errors::{WireCodecError, WireCodecResult},
    inspect::tree::{BitOrder, BitPos, FieldSpec, record_escape_sorted},
};

use super::{BitCursor, InspectBitReader, RbspBitCursor, RbspByteCursor, TracedBitSource};

/// Owned zero-copy streaming RBSP bit reader over [`Bytes`] or `&[u8]` tracking `0x03` escape offsets.
#[derive(Debug, Clone)]
pub struct OwnedRbspBitReader<B = Bytes> {
    ebsp: B,
    next_idx: usize,
    zeros_run: u8,
    cur_byte: u8,
    bits_left: u8,
    logical_bits: u32,
    pending_escapes: Vec<u32>,
    record_escapes: bool,
}

impl<B: AsRef<[u8]>> OwnedRbspBitReader<B> {
    #[inline]
    pub const fn new(ebsp: B) -> Self {
        Self {
            ebsp,
            next_idx: 0,
            zeros_run: 0,
            cur_byte: 0,
            bits_left: 0,
            logical_bits: 0,
            pending_escapes: Vec::new(),
            record_escapes: false,
        }
    }

    #[inline]
    pub(crate) const fn new_traced(ebsp: B) -> Self {
        Self {
            ebsp,
            next_idx: 0,
            zeros_run: 0,
            cur_byte: 0,
            bits_left: 0,
            logical_bits: 0,
            pending_escapes: Vec::new(),
            record_escapes: true,
        }
    }

    fn pull_next_rbsp_byte(&mut self) -> Option<u8> {
        let slice = self.ebsp.as_ref();
        while self.next_idx < slice.len() {
            let idx = self.next_idx;
            let b = slice[idx];
            self.next_idx += 1;
            if self.zeros_run == 2 && b == 0x03 {
                self.zeros_run = 0;
                if self.record_escapes {
                    self.pending_escapes.push(idx as u32);
                }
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

    pub fn more_rbsp_data(&self) -> bool {
        self.rbsp_has_one(true)
    }

    pub(crate) fn rbsp_has_one(&self, after_first: bool) -> bool {
        crate::ebsp::rbsp_has_one(
            self.cur_byte,
            self.bits_left,
            &self.ebsp.as_ref()[self.next_idx..],
            self.zeros_run,
            after_first,
        )
    }
}

impl<B: AsRef<[u8]>> BitRead for OwnedRbspBitReader<B> {
    fn read_bit(&mut self) -> WireCodecResult<bool> {
        if self.bits_left == 0 {
            let Some(next) = self.pull_next_rbsp_byte() else {
                return Err(WireCodecError::eof_bits(1, 0));
            };
            self.cur_byte = next;
            self.bits_left = 8;
        }
        self.bits_left -= 1;
        self.logical_bits += 1;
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
            self.logical_bits += u32::from(take);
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
        self.logical_bits += u32::from(self.bits_left);
        self.bits_left = 0;
    }

    fn has_bits(&self, count: usize) -> bool {
        self.available_bits_up_to(count) == count
    }

    fn available_bits_up_to(&self, limit: usize) -> usize {
        let buffered = self.bits_left as usize;
        let needed_bytes = limit.saturating_sub(buffered).div_ceil(8);
        let slice = self.ebsp.as_ref();
        let mut idx = self.next_idx;
        let mut z = self.zeros_run;
        let mut found = 0usize;
        while idx < slice.len() && found < needed_bytes {
            let b = slice[idx];
            idx += 1;
            if z == 2 && b == 0x03 {
                z = 0;
                continue;
            }
            z = if b == 0 {
                z.saturating_add(1).min(2)
            } else {
                0
            };
            found += 1;
        }
        buffered.saturating_add(found.saturating_mul(8)).min(limit)
    }
}

impl<B: AsRef<[u8]>> BitCursor for OwnedRbspBitReader<B> {}

impl<B: AsRef<[u8]>> RbspBitCursor for OwnedRbspBitReader<B> {
    #[inline]
    fn more_rbsp_data(&self) -> bool {
        OwnedRbspBitReader::more_rbsp_data(self)
    }

    fn has_rbsp_stop_bit(&self) -> bool {
        self.rbsp_has_one(false)
    }

    fn remaining_rbsp_bits(&self) -> WireCodecResult<u32> {
        crate::ebsp::remaining_rbsp_bits(
            &self.ebsp.as_ref()[self.next_idx..],
            self.zeros_run,
            self.bits_left,
        )
    }

    fn rbsp_remainder(&mut self, _field: FieldSpec) -> WireCodecResult<u32> {
        let bytes = self.ebsp.as_ref().len();
        let max = (u32::MAX / 8) as usize;
        if bytes > max {
            return Err(WireCodecError::LengthOverflow { value: bytes, max });
        }
        let start = self.logical_bits;
        self.byte_align();
        while self.pull_next_rbsp_byte().is_some() {
            self.logical_bits += 8;
        }
        Ok(self.logical_bits - start)
    }
}

impl<B: AsRef<[u8]>> TracedBitSource for OwnedRbspBitReader<B> {
    const BIT_ORDER: BitOrder = BitOrder::Msb0;
    const CONSUMES_ON_EOF: bool = true;

    #[inline]
    fn wire_pos(&self, base_byte: u32) -> BitPos {
        if self.bits_left > 0 {
            BitPos::new(base_byte + ((self.next_idx - 1) as u32), 8 - self.bits_left)
        } else {
            BitPos::new(base_byte + (self.next_idx as u32), 0)
        }
    }

    fn eof_pos(&self, base_byte: u32) -> (BitPos, u32) {
        let slice = self.ebsp.as_ref();
        let total_logical = self
            .logical_bits
            .saturating_add(self.remaining_rbsp_bits().unwrap_or(u32::MAX));
        (
            BitPos::new(base_byte + (slice.len() as u32), 0),
            total_logical,
        )
    }

    #[inline]
    fn logical_bits_read(&self) -> u32 {
        self.logical_bits
    }

    fn prepare_field_start(&mut self, base_byte: u32, escapes: &mut Vec<u32>) {
        if self.bits_left == 0 {
            let slice = self.ebsp.as_ref();
            // An escape between fields precedes the next logical byte. With no
            // following byte, leave it for rbsp_remainder to own on the wire.
            if self.next_idx + 1 < slice.len()
                && self.zeros_run == 2
                && slice[self.next_idx] == 0x03
            {
                record_escape_sorted(escapes, base_byte + (self.next_idx as u32));
                self.next_idx += 1;
                self.zeros_run = 0;
            }
        }
    }

    fn flush_escapes(&mut self, base_byte: u32, escapes: &mut Vec<u32>) {
        for idx in self.pending_escapes.drain(..) {
            record_escape_sorted(escapes, base_byte + idx);
        }
    }

    fn unread_escapes(&self, base_byte: u32) -> impl Iterator<Item = u32> + '_ {
        let start = self.next_idx;
        crate::ebsp::rbsp_escape_offsets(&self.ebsp.as_ref()[start..], self.zeros_run)
            .map(move |offset| base_byte + (start + offset) as u32)
    }
}

// Both borrowed SEI readers and byte-cursor-owned NAL readers can restrict
// their view to a prefix without copying or unescaping the payload.
trait EbspView: AsRef<[u8]> {
    fn prefix(&self, len: usize) -> Self;
}

impl EbspView for &[u8] {
    fn prefix(&self, len: usize) -> Self {
        &self[..len]
    }
}

impl EbspView for Bytes {
    fn prefix(&self, len: usize) -> Self {
        self.slice(..len)
    }
}

impl<B: AsRef<[u8]>> OwnedRbspBitReader<B> {
    fn limit_bytes(&mut self, len: usize) -> WireCodecResult<B>
    where
        B: EbspView,
    {
        if !self.is_byte_aligned() {
            return Err(WireCodecError::InvalidData("unaligned RBSP byte region"));
        }
        let mut probe = OwnedRbspBitReader::new(self.ebsp.as_ref());
        probe.next_idx = self.next_idx;
        probe.zeros_run = self.zeros_run;
        for _ in 0..len {
            if probe.pull_next_rbsp_byte().is_none() {
                break;
            }
        }
        let bounded = self.ebsp.prefix(probe.next_idx);
        Ok(std::mem::replace(&mut self.ebsp, bounded))
    }
}

impl<B: EbspView> RbspByteCursor for OwnedRbspBitReader<B> {
    fn rbsp_position(&self) -> u32 {
        self.logical_bits_read()
    }

    fn rbsp_data_bits(&self) -> WireCodecResult<Option<u32>> {
        let mut probe = OwnedRbspBitReader::new(self.ebsp.as_ref());
        probe.next_idx = self.next_idx;
        probe.zeros_run = self.zeros_run;
        let mut n = u32::from(self.bits_left);
        let trailing = self.cur_byte.trailing_zeros();
        let mut last_one = (trailing < n).then(|| n - trailing - 1);
        while let Some(byte) = probe.pull_next_rbsp_byte() {
            n = n.checked_add(8).ok_or(WireCodecError::LengthOverflow {
                value: self.ebsp.as_ref().len(),
                max: (u32::MAX / 8) as usize,
            })?;
            if byte != 0 {
                last_one = Some(n - byte.trailing_zeros() - 1);
            }
        }
        Ok(last_one)
    }

    fn with_rbsp_bytes<T, E: From<WireCodecError>>(
        &mut self,
        len: usize,
        read: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        let original = self.limit_bytes(len)?;
        let result = read(self);
        self.ebsp = original;
        result
    }
}

impl<B: EbspView> RbspByteCursor for InspectBitReader<OwnedRbspBitReader<B>> {
    fn rbsp_position(&self) -> u32 {
        self.source.rbsp_position()
    }

    fn rbsp_data_bits(&self) -> WireCodecResult<Option<u32>> {
        self.source.rbsp_data_bits()
    }

    fn with_rbsp_bytes<T, E: From<WireCodecError>>(
        &mut self,
        len: usize,
        read: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        let original = self.source.limit_bytes(len)?;
        let result = read(self);
        self.source.ebsp = original;
        result
    }
}
