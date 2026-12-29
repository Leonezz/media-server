//! Bit cursor contracts and the adapter for borrowed readers.
mod owned;
mod rbsp;
mod traced;

use std::{borrow::Cow, fmt};

use crate::{
    bit_reader::{BitRead, LsbBitReader, MsbBitReader, RbspBitReader},
    errors::{WireCodecError, WireCodecResult},
    inspect::tree::{
        BitOrder, BitPos, ComputedSpec, FieldSpec, InspectLabel, ScopeTarget, SyntaxValue,
    },
};

pub use owned::{OwnedLsbBitReader, OwnedMsbBitReader};
pub use rbsp::OwnedRbspBitReader;
pub use traced::{InspectBitReader, decode_rbsp, inspect_rbsp, inspect_rbsp_prefix};

/// Previously decoded groups outside the visible page. Logical indices
/// are independent of the number of bits they contribute (possibly zero).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitGroupRange {
    start: u32,
    end: u32,
    total: u32,
}

impl BitGroupRange {
    pub fn try_new(groups: std::ops::Range<u32>, total: u32) -> WireCodecResult<Self> {
        if groups.is_empty() || groups.end > total {
            return Err(WireCodecError::InvalidData("invalid bit group range"));
        }
        Ok(Self {
            start: groups.start,
            end: groups.end,
            total,
        })
    }
}

impl From<BitGroupRange> for SyntaxValue {
    fn from(range: BitGroupRange) -> Self {
        Self::OmittedRange {
            start_index: range.start,
            end_index: range.end,
            total: range.total,
        }
    }
}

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

    /// Read one prefix-free codeword. The trace retains its exact input
    /// bits, including leading zeroes in the field span. The standard
    /// inspection tree also attaches the symbol's optional label.
    #[inline]
    fn vlc<T: Copy + InspectLabel, const N: usize>(
        &mut self,
        _field: FieldSpec,
        table: &crate::VlcTable<T, N>,
    ) -> WireCodecResult<T> {
        table.read(self).map(|word| word.symbol)
    }

    /// Preserve a contiguous bit range without materializing an integer or a buffer.
    /// The logical count excludes emulation prevention bytes and the endpoints
    /// need not be byte aligned.
    #[inline(always)]
    fn bit_range(&mut self, _field: FieldSpec, count: u32) -> WireCodecResult<()> {
        self.skip_bits(count)
    }

    /// Project a validated run of indexed groups as a single range.
    /// The caller must first run the ordinary grammar on the same input
    /// and context to derive the count and the exact logical bit extent.
    /// Never use this to bypass syntax or to conceal a failed read.
    #[inline(always)]
    fn omitted_groups(
        &mut self,
        _scope: impl ScopeTarget,
        _groups: BitGroupRange,
        count: u32,
    ) -> WireCodecResult<()> {
        self.skip_bits(count)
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

    /// One zero-terminated unary codeword, including the terminating bit.
    #[inline(always)]
    fn unary_ones(&mut self, _field: FieldSpec, max: u32) -> WireCodecResult<u32> {
        self.read_unary_ones(max)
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

    /// Reject a previously read field after a later field makes validation
    /// possible. Tracing pins the error to the latest matching field in scope.
    #[inline(always)]
    fn field_error<E: fmt::Display>(&mut self, _field: FieldSpec, error: E) -> E {
        error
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

    /// Whether any unread logical bit is one, including the next bit itself.
    /// Does not consume input or count emulation prevention bytes as data.
    fn has_rbsp_stop_bit(&self) -> bool;

    /// Count all remaining logical bits including trailing bits, excluding
    /// emulation prevention bytes. Scans the bounded suffix once without
    /// consuming it, so a partial grammar can retain it as one `bit_range`.
    fn remaining_rbsp_bits(&self) -> WireCodecResult<u32>;

    /// Consume the entire suffix as a single range and return its logical
    /// length. A terminal emulation prevention byte belongs to the wire
    /// span even though no logical bit follows it.
    fn rbsp_remainder(&mut self, field: FieldSpec) -> WireCodecResult<u32> {
        let count = self.remaining_rbsp_bits()?;
        self.bit_range(field, count)?;
        Ok(count)
    }
}

impl BitCursor for MsbBitReader<'_> {}

/// Non-consuming lookahead on an MSB-first bit window. Only committed
/// syntax owns input ranges. A failed peek leaves no diagnostic or node.
pub trait MsbLookahead: BitCursor {
    fn peek_bits(&self, count: u32) -> WireCodecResult<u64>;
}

impl MsbLookahead for MsbBitReader<'_> {
    fn peek_bits(&self, count: u32) -> WireCodecResult<u64> {
        MsbBitReader::peek_bits(self, count)
    }
}
impl BitCursor for LsbBitReader<'_> {}
impl BitCursor for RbspBitReader<'_> {}

impl RbspBitCursor for RbspBitReader<'_> {
    #[inline]
    fn more_rbsp_data(&self) -> bool {
        RbspBitReader::more_rbsp_data(self)
    }

    fn has_rbsp_stop_bit(&self) -> bool {
        self.rbsp_has_one(false)
    }

    fn remaining_rbsp_bits(&self) -> WireCodecResult<u32> {
        self.remaining_logical_bits()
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
    fn skip_bits(&mut self, count: u32) -> WireCodecResult<()> {
        self.0.skip_bits(count)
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

    fn available_bits_up_to(&self, limit: usize) -> usize {
        self.0.available_bits_up_to(limit)
    }

    #[inline(always)]
    fn read_bytes_vec(&mut self, len: usize) -> WireCodecResult<Vec<u8>> {
        self.0.read_bytes_vec(len)
    }
}

impl<R: BitRead + ?Sized> BitCursor for BitReadCursor<'_, R> {}

pub trait TracedBitSource: BitRead {
    const BIT_ORDER: BitOrder;
    /// Streaming readers stop at the actual failed read, which may be the
    /// end of a bounded child rather than the end of its enclosing stream.
    const CONSUMES_ON_EOF: bool = false;

    fn wire_pos(&self, base_byte: u32) -> BitPos;
    fn eof_pos(&self, base_byte: u32) -> (BitPos, u32);
    fn logical_bits_read(&self) -> u32;
    fn prepare_field_start(&mut self, _base_byte: u32, _escapes: &mut Vec<u32>) {}
    fn flush_escapes(&mut self, _base_byte: u32, _escapes: &mut Vec<u32>) {}
}
