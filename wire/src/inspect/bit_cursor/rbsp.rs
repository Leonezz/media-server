//! RBSP bit source and translation between logical bits and escaped wire bytes.
use bytes::Bytes;

use crate::{
    bit_reader::BitRead,
    errors::{WireCodecError, WireCodecResult},
    inspect::tree::{BitOrder, BitPos, FieldSpec, record_escape_sorted},
};

use super::{BitCursor, InspectBitReader, RbspBitCursor, TracedBitSource};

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
        let slice = self.ebsp.as_ref();
        let mut total_bits_seen = 0usize;
        let mut last_one_offset: Option<usize> = None;

        if self.bits_left > 0 {
            let mask = if self.bits_left == 8 {
                0xFFu8
            } else {
                (1u8 << self.bits_left) - 1
            };
            let rem_cur = self.cur_byte & mask;
            if rem_cur != 0 {
                let tz = rem_cur.trailing_zeros() as u8;
                last_one_offset = Some((self.bits_left - 1 - tz) as usize);
            }
            total_bits_seen = self.bits_left as usize;
        }

        let mut z = self.zeros_run;
        for &b in &slice[self.next_idx..] {
            if z == 2 && b == 0x03 {
                z = 0;
                continue;
            }
            z = if b == 0 {
                z.saturating_add(1).min(2)
            } else {
                0
            };
            if b != 0 {
                if total_bits_seen > 0 {
                    return true;
                }
                let tz = b.trailing_zeros() as usize;
                let offset = 7 - tz;
                if offset > 0 {
                    return true;
                }
                last_one_offset = Some(offset);
            }
            total_bits_seen += 8;
        }

        last_one_offset.is_some_and(|off| off > 0)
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

    fn has_bits(&self, mut count: usize) -> bool {
        if count <= self.bits_left as usize {
            return true;
        }
        count -= self.bits_left as usize;
        let needed_bytes = count.div_ceil(8);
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
        found >= needed_bytes
    }
}

impl<B: AsRef<[u8]>> BitCursor for OwnedRbspBitReader<B> {}

impl<B: AsRef<[u8]>> RbspBitCursor for OwnedRbspBitReader<B> {
    #[inline]
    fn more_rbsp_data(&self) -> bool {
        OwnedRbspBitReader::more_rbsp_data(self)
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
            while self.next_idx < slice.len() && self.zeros_run == 2 && slice[self.next_idx] == 0x03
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
}

impl InspectBitReader<OwnedRbspBitReader<&[u8]>> {
    /// Temporarily limit reads to the next `len` *unescaped* bytes. The
    /// cursor is not rewound or advanced on return. If the declared length
    /// exceeds the input, field reads report truncation at the physical EOF.
    /// Retain the zero run across boundaries, including an escape immediately
    /// before the first byte of the next field.
    pub fn with_rbsp_bytes<T>(
        &mut self,
        len: usize,
        read: impl FnOnce(&mut Self) -> WireCodecResult<T>,
    ) -> WireCodecResult<T> {
        if !self.is_byte_aligned() {
            return Err(WireCodecError::InvalidData("unaligned RBSP byte region"));
        }
        let original = self.source.ebsp;
        let mut probe = OwnedRbspBitReader::new(original);
        probe.next_idx = self.source.next_idx;
        probe.zeros_run = self.source.zeros_run;
        for _ in 0..len {
            if probe.pull_next_rbsp_byte().is_none() {
                break;
            }
        }
        self.source.ebsp = &original[..probe.next_idx];
        let result = read(self);
        self.source.ebsp = original;
        result
    }
}
