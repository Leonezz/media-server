//! Bit cursor contracts and the adapter for borrowed readers.
mod owned;
mod rbsp;
mod traced;

use std::{borrow::Cow, fmt};

use crate::{
    EscapedValueWidths,
    bit_reader::{BitRead, LsbBitReader, MsbBitReader, RbspBitReader},
    errors::{WireCodecError, WireCodecResult},
    inspect::tree::{
        BitOrder, BitPos, ComputedSpec, FieldSpec, InspectLabel, ScopeTarget, SyntaxValue,
    },
};

pub use owned::{OwnedLsbBitReader, OwnedMsbBitReader};
pub use rbsp::OwnedRbspBitReader;
pub use traced::{InspectBitReader, decode_rbsp, inspect_rbsp, inspect_rbsp_prefix};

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

    /// Preserve a contiguous bit range without materializing an integer or a buffer.
    /// The logical count excludes emulation prevention bytes and the endpoints
    /// need not be byte aligned.
    #[inline(always)]
    fn bit_range(&mut self, _field: FieldSpec, count: u32) -> WireCodecResult<()> {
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

    #[inline]
    fn unary(&mut self, _field: FieldSpec, max: u32) -> WireCodecResult<u32> {
        self.read_unary(max)
    }

    #[inline]
    fn truncated_unary(&mut self, _field: FieldSpec, max: u32) -> WireCodecResult<u32> {
        self.read_truncated_unary(max)
    }

    #[inline]
    fn escaped_value(
        &mut self,
        _field: FieldSpec,
        widths: EscapedValueWidths,
    ) -> WireCodecResult<u32> {
        self.read_escaped_value(widths)
    }

    #[inline]
    fn signed_rice(&mut self, _field: FieldSpec, parameter: u8) -> WireCodecResult<i32> {
        self.read_signed_rice(parameter)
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

    /// Append an indexed sequence to caller-owned storage. The scope and
    /// index belong to each row. A partition can start at a nonzero index.
    /// Validate counts and combined allocation limits before calling.
    ///
    /// Tracing can probe an entry to find a byte or repeat a failing row
    /// with diagnostics enabled. The closure must be deterministic and
    /// free of external side effects. Only successful rows are appended.
    #[inline]
    fn extend_table<Sc, T, E, F>(
        &mut self,
        scope: Sc,
        indices: std::ops::Range<u32>,
        out: &mut Vec<T>,
        read: F,
    ) -> Result<(), E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: Fn(&mut Self, u32) -> Result<T, E>,
    {
        self.table_rows(scope, indices, out, |c, index, out| {
            out.push(read(c, index)?);
            Ok(())
        })
    }

    /// Decode nested rows directly into a bounded accumulator, for example
    /// headers and a flat vector of values. Avoid a temporary allocation per
    /// row. A probe or replay receives fresh default storage, so the reader
    /// may append only and must never derive its syntax from that storage.
    /// Discard the accumulator on failure, including the incomplete row.
    #[inline]
    fn table_rows<Sc, A, E, F>(
        &mut self,
        scope: Sc,
        indices: std::ops::Range<u32>,
        out: &mut A,
        read: F,
    ) -> Result<(), E>
    where
        Sc: ScopeTarget,
        A: Default,
        E: fmt::Display,
        F: Fn(&mut Self, u32, &mut A) -> Result<(), E>,
    {
        self.table_rows_with_state(scope, indices, (), out, |c, index, (), out| {
            read(c, index, out)
        })
    }

    /// Read rows whose syntax depends on earlier rows. Keep the small
    /// decoding history separate from the append-only result. A byte probe
    /// or diagnostic replay starts with a copy of the history at its own
    /// entry point and cannot advance the real reader's state.
    #[inline]
    fn table_rows_with_state<Sc, H, A, E, F>(
        &mut self,
        scope: Sc,
        indices: std::ops::Range<u32>,
        mut history: H,
        out: &mut A,
        read: F,
    ) -> Result<(), E>
    where
        Sc: ScopeTarget,
        H: Copy,
        A: Default,
        E: fmt::Display,
        F: Fn(&mut Self, u32, &mut H, &mut A) -> Result<(), E>,
    {
        for index in indices {
            self.scope_indexed(scope, index, |c| read(c, index, &mut history, out))?;
        }
        Ok(())
    }

    /// Emit a zero-bit computed metadata node when inspecting; completely elided on hot paths.
    #[inline(always)]
    fn computed<F>(&mut self, _spec: ComputedSpec, _f: F)
    where
        F: FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    {
    }
}

/// MSB-first syntax with length-delimited child records, including records
/// that start between physical bytes.
pub trait MsbBitCursor: BitCursor {
    /// Read up to 64 bits without advancing or producing evidence, within
    /// the current subrecord. As with `read_bits`, a short prefix is an
    /// error. Use a field read to commit the selected codeword and to
    /// report any truncation at that field.
    fn peek_bits(&self, count: u32) -> WireCodecResult<u64>;

    /// Parse exactly `bit_len` bits without copying them. Byte alignment is
    /// relative to the child's first bit. Wire positions stay in the parent.
    /// A short input fails before calling `read`. Otherwise only consumed bits
    /// advance the cursor, including on error. Unread child bits are an error.
    fn sub_bits<Sc, T, E, F>(&mut self, scope: Sc, bit_len: usize, read: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>;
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

    fn wire_pos(&self, base_byte: u32) -> BitPos;
    fn eof_pos(&self, base_byte: u32) -> (BitPos, u32);

    /// Locate the end of a failed read and record any escape bytes it
    /// encompassed, even if a length check left the source untouched.
    fn trace_eof(&self, base_byte: u32, _escapes: &mut Vec<u32>) -> (BitPos, u32) {
        self.eof_pos(base_byte)
    }

    /// Exclusive physical end of the current window, without scanning
    /// logical bits on sources with byte escapes.
    fn wire_end(&self, base_byte: u32) -> BitPos {
        self.eof_pos(base_byte).0
    }

    fn physical_byte_limit(&self, base_byte: u32) -> usize {
        let end = self.wire_end(base_byte);
        end.byte as usize + usize::from(end.bit != 0)
    }
    fn logical_bits_read(&self) -> u32;
    fn prepare_field_start(&mut self, _base_byte: u32, _escapes: &mut Vec<u32>) {}
    fn flush_escapes(&mut self, _base_byte: u32, _escapes: &mut Vec<u32>) {}
}
