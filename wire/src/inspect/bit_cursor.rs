use std::{borrow::Cow, fmt};

use tokio_util::bytes::Bytes;

use crate::{
    bit_reader::{BitRead, LsbBitReader, MsbBitReader, RbspBitReader},
    errors::{WireCodecError, WireCodecResult},
    inspect::tree::{
        BitCoding, BitOrder, BitPos, BitSpan, ComputedSpec, FieldDescriptor, FieldSpec,
        InspectLabel, InspectReport, NodeStatus, ScopeSpec, ScopeTarget, SyntaxTreeBuilder,
        SyntaxValue, record_escape_sorted,
    },
};

/// Zero-overhead bit-level cursor contract accepting ONLY compile-time [`FieldSpec`],
/// [`ScopeTarget`], and [`ComputedSpec`] handles declared via `#[derive(WireSchema)]`.
pub trait BitCursor: BitRead {
    const TRACING: bool = false;

    #[inline(always)]
    fn bit(&mut self, _field: FieldSpec) -> WireCodecResult<bool> {
        self.read_bit()
    }

    #[inline(always)]
    fn bits(&mut self, _field: FieldSpec, count: u32) -> WireCodecResult<u64> {
        self.read_bits(count)
    }

    #[inline(always)]
    fn u8_bits(&mut self, _field: FieldSpec, count: u32) -> WireCodecResult<u8> {
        self.read_u8(count)
    }

    #[inline(always)]
    fn u16_bits(&mut self, _field: FieldSpec, count: u32) -> WireCodecResult<u16> {
        self.read_u16(count)
    }

    #[inline(always)]
    fn u32_bits(&mut self, _field: FieldSpec, count: u32) -> WireCodecResult<u32> {
        self.read_u32(count)
    }

    #[inline(always)]
    fn signed_bits(&mut self, _field: FieldSpec, count: u32) -> WireCodecResult<i64> {
        self.read_signed(count)
    }

    #[inline(always)]
    fn ue(&mut self, _field: FieldSpec) -> WireCodecResult<u64> {
        self.read_ue()
    }

    #[inline(always)]
    fn se(&mut self, _field: FieldSpec) -> WireCodecResult<i64> {
        self.read_se()
    }

    #[inline(always)]
    fn te(&mut self, _field: FieldSpec, max: u64) -> WireCodecResult<u64> {
        self.read_te(max)
    }

    #[inline(always)]
    fn uvlc(&mut self, _field: FieldSpec) -> WireCodecResult<u32> {
        self.read_uvlc()
    }

    #[inline(always)]
    fn ns(&mut self, _field: FieldSpec, n: u32) -> WireCodecResult<u32> {
        self.read_ns(n)
    }

    #[inline(always)]
    fn su(&mut self, _field: FieldSpec, n: u32) -> WireCodecResult<i32> {
        self.read_su(n)
    }

    #[inline(always)]
    fn align_byte(&mut self, _field: FieldSpec) {
        self.byte_align();
    }

    #[inline(always)]
    fn try_map_bit<T, E, F>(&mut self, _field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(bool) -> Result<T, E>,
    {
        let raw = self.read_bit()?;
        f(raw)
    }

    #[inline(always)]
    fn try_map_bits<T, E, F>(&mut self, _field: FieldSpec, count: u32, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u64) -> Result<T, E>,
    {
        let raw = self.read_bits(count)?;
        f(raw)
    }

    #[inline(always)]
    fn try_map_ue<T, E, F>(&mut self, _field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u64) -> Result<T, E>,
    {
        let raw = self.read_ue()?;
        f(raw)
    }

    #[inline(always)]
    fn try_map_se<T, E, F>(&mut self, _field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i64) -> Result<T, E>,
    {
        let raw = self.read_se()?;
        f(raw)
    }

    #[inline(always)]
    fn scope<S, T, E, F>(&mut self, _scope: S, f: F) -> Result<T, E>
    where
        S: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        f(self)
    }

    #[inline(always)]
    fn scope_indexed<S, T, E, F>(&mut self, _scope: S, _index: u32, f: F) -> Result<T, E>
    where
        S: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        f(self)
    }

    /// Emit a zero-bit computed metadata node when inspecting; completely elided on hot paths.
    #[inline(always)]
    fn computed<F>(&mut self, _spec: ComputedSpec, _f: F)
    where
        F: FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    {
    }
}

/// Extension subtrait for RBSP bit cursors supporting ITU-T `more_rbsp_data()`.
pub trait RbspBitCursor: BitCursor {
    fn more_rbsp_data(&self) -> bool;
}

impl BitCursor for MsbBitReader<'_> {}
impl BitCursor for LsbBitReader<'_> {}
impl BitCursor for RbspBitReader<'_> {}

impl RbspBitCursor for RbspBitReader<'_> {
    #[inline]
    fn more_rbsp_data(&self) -> bool {
        RbspBitReader::more_rbsp_data(self)
    }
}

/// Zero-cost adapter wrapping any `&mut R` (`R: BitRead + ?Sized`) as a non-tracing [`BitCursor`].
pub struct BitReadCursor<'a, R: BitRead + ?Sized>(&'a mut R);

impl<'a, R: BitRead + ?Sized> BitReadCursor<'a, R> {
    #[inline]
    pub fn new(reader: &'a mut R) -> Self {
        Self(reader)
    }
}

impl<R: BitRead + ?Sized> BitRead for BitReadCursor<'_, R> {
    #[inline(always)]
    fn read_bit(&mut self) -> WireCodecResult<bool> {
        self.0.read_bit()
    }

    #[inline(always)]
    fn read_bits(&mut self, count: u32) -> WireCodecResult<u64> {
        self.0.read_bits(count)
    }

    #[inline(always)]
    fn is_byte_aligned(&self) -> bool {
        self.0.is_byte_aligned()
    }

    #[inline(always)]
    fn byte_align(&mut self) {
        self.0.byte_align();
    }

    #[inline(always)]
    fn has_bits(&self, count: usize) -> bool {
        self.0.has_bits(count)
    }

    #[inline(always)]
    fn read_bytes_vec(&mut self, len: usize) -> WireCodecResult<Vec<u8>> {
        self.0.read_bytes_vec(len)
    }
}

impl<R: BitRead + ?Sized> BitCursor for BitReadCursor<'_, R> {}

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
}

impl<B: AsRef<[u8]>> BitCursor for OwnedLsbBitReader<B> {}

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
}

pub trait TracedBitSource: BitRead {
    const BIT_ORDER: BitOrder;

    fn wire_pos(&self, base_byte: u32) -> BitPos;
    fn eof_pos(&self, base_byte: u32) -> (BitPos, u32);
    fn logical_bits_read(&self) -> u32;
    fn prepare_field_start(&mut self, _base_byte: u32, _escapes: &mut Vec<u32>) {}
    fn flush_escapes(&mut self, _base_byte: u32, _escapes: &mut Vec<u32>) {}
}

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

impl<B: AsRef<[u8]>> TracedBitSource for OwnedRbspBitReader<B> {
    const BIT_ORDER: BitOrder = BitOrder::Msb0;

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
        let mut idx = self.next_idx;
        let mut z = self.zeros_run;
        let mut rem_rbsp_bytes = 0u32;
        while idx < slice.len() {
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
            rem_rbsp_bytes += 1;
        }
        let total_logical = self.logical_bits + u32::from(self.bits_left) + rem_rbsp_bytes * 8;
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

/// Traced bit cursor recording exact [`BitSpan`]s, [`FieldDescriptor`] pointers, and diagnostics.
#[derive(Debug)]
pub struct InspectBitReader<S> {
    source: S,
    base_byte: u32,
    builder: SyntaxTreeBuilder,
}

impl<S: TracedBitSource> InspectBitReader<S> {
    pub(crate) fn new(source: S, base_byte: u32, builder: SyntaxTreeBuilder) -> Self {
        Self {
            source,
            base_byte,
            builder,
        }
    }

    pub(crate) fn into_parts(mut self) -> (S, SyntaxTreeBuilder) {
        self.source
            .flush_escapes(self.base_byte, &mut self.builder.ebsp_escapes);
        (self.source, self.builder)
    }

    #[inline]
    pub fn current_pos(&self) -> BitPos {
        self.source.wire_pos(self.base_byte)
    }

    fn trace_primitive<T, F>(
        &mut self,
        field: FieldSpec,
        coding: BitCoding,
        to_val: fn(T) -> SyntaxValue,
        read_fn: F,
    ) -> WireCodecResult<T>
    where
        T: Copy,
        F: FnOnce(&mut S) -> WireCodecResult<T>,
    {
        self.source
            .prepare_field_start(self.base_byte, &mut self.builder.ebsp_escapes);
        let start = self.source.wire_pos(self.base_byte);
        let start_logical = self.source.logical_bits_read();
        let res = read_fn(&mut self.source);
        self.source
            .flush_escapes(self.base_byte, &mut self.builder.ebsp_escapes);

        match res {
            Ok(val) => {
                let end = self.source.wire_pos(self.base_byte);
                let eff = self
                    .source
                    .logical_bits_read()
                    .saturating_sub(start_logical);
                let span = BitSpan {
                    start,
                    end,
                    effective_bits: eff,
                    bit_order: S::BIT_ORDER,
                };
                self.builder.push_node(
                    field.descriptor(),
                    None,
                    span,
                    coding,
                    to_val(val),
                    None,
                    NodeStatus::Ok,
                );
                Ok(val)
            }
            Err(err) => {
                let (end, eof_logical) = match err {
                    WireCodecError::UnexpectedEof { .. } => self.source.eof_pos(self.base_byte),
                    _ => (
                        self.source.wire_pos(self.base_byte),
                        self.source.logical_bits_read(),
                    ),
                };
                let status = match err {
                    WireCodecError::UnexpectedEof { .. } => NodeStatus::Truncated,
                    _ => NodeStatus::Invalid,
                };
                let span = BitSpan {
                    start,
                    end,
                    effective_bits: eof_logical.saturating_sub(start_logical),
                    bit_order: S::BIT_ORDER,
                };
                let node_id = self.builder.push_node(
                    field.descriptor(),
                    None,
                    span,
                    coding,
                    SyntaxValue::Incomplete,
                    None,
                    status,
                );
                self.builder.push_diagnostic(node_id, span, err.to_string());
                Err(err)
            }
        }
    }

    fn trace_mapped<Raw, T, E, ReadFn, MapFn>(
        &mut self,
        field: FieldSpec,
        coding: BitCoding,
        to_val: fn(Raw) -> SyntaxValue,
        read_fn: ReadFn,
        map_fn: MapFn,
    ) -> Result<T, E>
    where
        Raw: Copy,
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        ReadFn: FnOnce(&mut S) -> WireCodecResult<Raw>,
        MapFn: FnOnce(Raw) -> Result<T, E>,
    {
        self.source
            .prepare_field_start(self.base_byte, &mut self.builder.ebsp_escapes);
        let start = self.source.wire_pos(self.base_byte);
        let start_logical = self.source.logical_bits_read();
        let raw_res = read_fn(&mut self.source);
        self.source
            .flush_escapes(self.base_byte, &mut self.builder.ebsp_escapes);

        let raw = match raw_res {
            Ok(v) => v,
            Err(wire_err) => {
                let (end, eof_logical) = match wire_err {
                    WireCodecError::UnexpectedEof { .. } => self.source.eof_pos(self.base_byte),
                    _ => (
                        self.source.wire_pos(self.base_byte),
                        self.source.logical_bits_read(),
                    ),
                };
                let status = match wire_err {
                    WireCodecError::UnexpectedEof { .. } => NodeStatus::Truncated,
                    _ => NodeStatus::Invalid,
                };
                let span = BitSpan {
                    start,
                    end,
                    effective_bits: eof_logical.saturating_sub(start_logical),
                    bit_order: S::BIT_ORDER,
                };
                let node_id = self.builder.push_node(
                    field.descriptor(),
                    None,
                    span,
                    coding,
                    SyntaxValue::Incomplete,
                    None,
                    status,
                );
                self.builder
                    .push_diagnostic(node_id, span, wire_err.to_string());
                return Err(E::from(wire_err));
            }
        };

        let end = self.source.wire_pos(self.base_byte);
        let eff = self
            .source
            .logical_bits_read()
            .saturating_sub(start_logical);
        let span = BitSpan {
            start,
            end,
            effective_bits: eff,
            bit_order: S::BIT_ORDER,
        };

        match map_fn(raw) {
            Ok(mapped) => {
                let meaning = mapped.inspect_label();
                self.builder.push_node(
                    field.descriptor(),
                    None,
                    span,
                    coding,
                    to_val(raw),
                    meaning,
                    NodeStatus::Ok,
                );
                Ok(mapped)
            }
            Err(domain_err) => {
                let node_id = self.builder.push_node(
                    field.descriptor(),
                    None,
                    span,
                    coding,
                    to_val(raw),
                    None,
                    NodeStatus::Invalid,
                );
                self.builder
                    .push_diagnostic(node_id, span, domain_err.to_string());
                Err(domain_err)
            }
        }
    }

    fn run_scope<T, E, F>(
        &mut self,
        desc: &'static FieldDescriptor,
        index: Option<u32>,
        f: F,
    ) -> Result<T, E>
    where
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        self.source
            .prepare_field_start(self.base_byte, &mut self.builder.ebsp_escapes);
        let start = self.source.wire_pos(self.base_byte);
        let start_logical = self.source.logical_bits_read();
        let scope_id = self.builder.enter_scope(desc, index, start, S::BIT_ORDER);
        let res = f(self);
        self.source
            .flush_escapes(self.base_byte, &mut self.builder.ebsp_escapes);
        let failed = if res.is_err() {
            Some(self.builder.latest_child_failure_since(scope_id))
        } else {
            None
        };
        let (end, end_logical) = if failed == Some(NodeStatus::Truncated) {
            self.source.eof_pos(self.base_byte)
        } else {
            (
                self.source.wire_pos(self.base_byte),
                self.source.logical_bits_read(),
            )
        };
        let eff = end_logical.saturating_sub(start_logical);
        self.builder.exit_scope(scope_id, end, eff, failed);
        res
    }
}

impl<S: TracedBitSource> BitRead for InspectBitReader<S> {
    #[inline]
    fn read_bit(&mut self) -> WireCodecResult<bool> {
        let b = self.source.read_bit()?;
        self.source
            .flush_escapes(self.base_byte, &mut self.builder.ebsp_escapes);
        Ok(b)
    }

    #[inline]
    fn read_bits(&mut self, count: u32) -> WireCodecResult<u64> {
        let v = self.source.read_bits(count)?;
        self.source
            .flush_escapes(self.base_byte, &mut self.builder.ebsp_escapes);
        Ok(v)
    }

    #[inline]
    fn is_byte_aligned(&self) -> bool {
        self.source.is_byte_aligned()
    }

    #[inline]
    fn byte_align(&mut self) {
        self.source.byte_align();
    }

    #[inline]
    fn has_bits(&self, count: usize) -> bool {
        self.source.has_bits(count)
    }
}

impl<S: TracedBitSource> BitCursor for InspectBitReader<S> {
    const TRACING: bool = true;

    fn bit(&mut self, field: FieldSpec) -> WireCodecResult<bool> {
        self.trace_primitive(field, BitCoding::Flag, SyntaxValue::Bool, |s| s.read_bit())
    }

    fn bits(&mut self, field: FieldSpec, count: u32) -> WireCodecResult<u64> {
        self.trace_primitive(
            field,
            BitCoding::Bits(count as u8),
            SyntaxValue::UInt,
            |s| s.read_bits(count),
        )
    }

    fn u8_bits(&mut self, field: FieldSpec, count: u32) -> WireCodecResult<u8> {
        self.trace_primitive(
            field,
            BitCoding::Bits(count as u8),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| s.read_u8(count),
        )
    }

    fn u16_bits(&mut self, field: FieldSpec, count: u32) -> WireCodecResult<u16> {
        self.trace_primitive(
            field,
            BitCoding::Bits(count as u8),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| s.read_u16(count),
        )
    }

    fn u32_bits(&mut self, field: FieldSpec, count: u32) -> WireCodecResult<u32> {
        self.trace_primitive(
            field,
            BitCoding::Bits(count as u8),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| s.read_u32(count),
        )
    }

    fn signed_bits(&mut self, field: FieldSpec, count: u32) -> WireCodecResult<i64> {
        self.trace_primitive(
            field,
            BitCoding::SignedBits(count as u8),
            SyntaxValue::Int,
            |s| s.read_signed(count),
        )
    }

    fn ue(&mut self, field: FieldSpec) -> WireCodecResult<u64> {
        self.trace_primitive(field, BitCoding::Ue, SyntaxValue::UInt, |s| s.read_ue())
    }

    fn se(&mut self, field: FieldSpec) -> WireCodecResult<i64> {
        self.trace_primitive(field, BitCoding::Se, SyntaxValue::Int, |s| s.read_se())
    }

    fn te(&mut self, field: FieldSpec, max: u64) -> WireCodecResult<u64> {
        self.trace_primitive(field, BitCoding::Te(max), SyntaxValue::UInt, |s| {
            s.read_te(max)
        })
    }

    fn uvlc(&mut self, field: FieldSpec) -> WireCodecResult<u32> {
        self.trace_primitive(
            field,
            BitCoding::Uvlc,
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| s.read_uvlc(),
        )
    }

    fn ns(&mut self, field: FieldSpec, n: u32) -> WireCodecResult<u32> {
        self.trace_primitive(
            field,
            BitCoding::Ns(n),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| s.read_ns(n),
        )
    }

    fn su(&mut self, field: FieldSpec, n: u32) -> WireCodecResult<i32> {
        self.trace_primitive(
            field,
            BitCoding::SignedBits(n as u8),
            |v| SyntaxValue::Int(i64::from(v)),
            |s| s.read_su(n),
        )
    }

    fn align_byte(&mut self, field: FieldSpec) {
        if !self.source.is_byte_aligned() {
            self.source
                .prepare_field_start(self.base_byte, &mut self.builder.ebsp_escapes);
            let start = self.source.wire_pos(self.base_byte);
            let before = self.source.logical_bits_read();
            let mut val = 0u64;
            let mut bit_idx = 0u32;
            while !self.source.is_byte_aligned() {
                let Ok(b) = self.source.read_bit() else {
                    break;
                };
                match S::BIT_ORDER {
                    BitOrder::Msb0 => val = (val << 1) | u64::from(b),
                    BitOrder::Lsb0 => val |= u64::from(b) << bit_idx,
                }
                bit_idx += 1;
            }
            self.source
                .flush_escapes(self.base_byte, &mut self.builder.ebsp_escapes);
            let end = self.source.wire_pos(self.base_byte);
            let eff = self.source.logical_bits_read().saturating_sub(before);
            self.builder.push_node(
                field.descriptor(),
                None,
                BitSpan {
                    start,
                    end,
                    effective_bits: eff,
                    bit_order: S::BIT_ORDER,
                },
                BitCoding::Bits(eff as u8),
                SyntaxValue::UInt(val),
                Some(Cow::Borrowed("byte_alignment")),
                NodeStatus::Ok,
            );
        }
    }

    fn try_map_bit<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(bool) -> Result<T, E>,
    {
        self.trace_mapped(
            field,
            BitCoding::Flag,
            SyntaxValue::Bool,
            |s| s.read_bit(),
            f,
        )
    }

    fn try_map_bits<T, E, F>(&mut self, field: FieldSpec, count: u32, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u64) -> Result<T, E>,
    {
        self.trace_mapped(
            field,
            BitCoding::Bits(count as u8),
            SyntaxValue::UInt,
            |s| s.read_bits(count),
            f,
        )
    }

    fn try_map_ue<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u64) -> Result<T, E>,
    {
        self.trace_mapped(field, BitCoding::Ue, SyntaxValue::UInt, |s| s.read_ue(), f)
    }

    fn try_map_se<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i64) -> Result<T, E>,
    {
        self.trace_mapped(field, BitCoding::Se, SyntaxValue::Int, |s| s.read_se(), f)
    }

    fn scope<Sc, T, E, F>(&mut self, scope: Sc, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        self.run_scope(scope.scope_descriptor(), None, f)
    }

    fn scope_indexed<Sc, T, E, F>(&mut self, scope: Sc, index: u32, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        self.run_scope(scope.scope_descriptor(), Some(index), f)
    }

    fn computed<F>(&mut self, spec: ComputedSpec, f: F)
    where
        F: FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    {
        let pos = self.source.wire_pos(self.base_byte);
        let (value, meaning) = f();
        self.builder.push_node(
            spec.descriptor(),
            None,
            BitSpan::empty(pos, S::BIT_ORDER),
            BitCoding::Computed,
            value,
            meaning,
            NodeStatus::Ok,
        );
    }
}

impl<B: AsRef<[u8]>> RbspBitCursor for InspectBitReader<OwnedRbspBitReader<B>> {
    #[inline]
    fn more_rbsp_data(&self) -> bool {
        self.source.more_rbsp_data()
    }
}

/// Entry-point helper to inspect standalone RBSP bitstreams directly against a `ScopeSpec` root.
pub fn inspect_rbsp<T, E, F>(root_scope: ScopeSpec, ebsp: &[u8], f: F) -> InspectReport<T, E>
where
    E: fmt::Display,
    F: FnOnce(&mut InspectBitReader<OwnedRbspBitReader<&[u8]>>) -> Result<T, E>,
{
    let builder = SyntaxTreeBuilder::with_root(root_scope, BitOrder::Msb0);
    let mut reader = InspectBitReader::new(OwnedRbspBitReader::new_traced(ebsp), 0, builder);
    let parsed = f(&mut reader);
    let (source, builder) = reader.into_parts();
    builder.finish(source.wire_pos(0), source.logical_bits_read(), parsed)
}
