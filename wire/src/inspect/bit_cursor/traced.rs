//! Record fields, scopes and diagnostics for any traced bit source.
use std::{borrow::Cow, fmt};

use crate::{
    bit_reader::BitRead,
    errors::{WireCodecError, WireCodecResult},
    inspect::tree::{
        BitCoding, BitOrder, BitPos, BitSpan, ComputedSpec, FieldDescriptor, FieldSpec,
        InspectLabel, InspectReport, NodeStatus, ScopeSpec, ScopeTarget, SyntaxTreeBuilder,
        SyntaxValue,
    },
};

use super::{
    BitCursor, BitGroupRange, BitReadCursor, OwnedRbspBitReader, RbspBitCursor, TracedBitSource,
};

/// Traced bit cursor recording exact [`BitSpan`]s, [`FieldDescriptor`] pointers, and diagnostics.
#[derive(Debug)]
pub struct InspectBitReader<S> {
    pub(super) source: S,
    base_byte: u32,
    builder: SyntaxTreeBuilder,
    silent: bool,
}

impl<S: TracedBitSource> InspectBitReader<S> {
    pub(crate) fn new(source: S, base_byte: u32, builder: SyntaxTreeBuilder) -> Self {
        Self {
            source,
            base_byte,
            builder,
            silent: false,
        }
    }

    pub(crate) fn new_silent(source: S, base_byte: u32) -> Self {
        Self {
            source,
            base_byte,
            builder: SyntaxTreeBuilder::default(),
            silent: true,
        }
    }

    pub(crate) fn into_parts(mut self) -> (S, SyntaxTreeBuilder) {
        if !self.silent {
            self.source
                .flush_escapes(self.base_byte, self.builder.ebsp_escapes_mut());
        }
        (self.source, self.builder)
    }

    #[inline]
    pub fn current_pos(&self) -> BitPos {
        self.source.wire_pos(self.base_byte)
    }

    /// Number of data bits consumed, excluding emulation prevention bytes.
    #[inline]
    pub fn logical_bits_read(&self) -> u32 {
        self.source.logical_bits_read()
    }

    /// Whether the tree has started omitting output. Standalone inspectors
    /// can stop optional work at a record boundary. Shared decoders must
    /// still consume their input and produce the same result.
    pub fn output_omitted(&self) -> bool {
        self.builder.output_omitted()
    }

    /// Keep wire and logical offsets synchronized even if the read crosses an escape or fails.
    fn read_spanned<T>(
        &mut self,
        field: impl ScopeTarget,
        coding: BitCoding,
        read_fn: impl FnOnce(&mut S) -> WireCodecResult<T>,
    ) -> WireCodecResult<(T, BitSpan)> {
        if self.silent {
            return read_fn(&mut self.source).map(|val| (val, BitSpan::default()));
        }
        self.source
            .prepare_field_start(self.base_byte, self.builder.ebsp_escapes_mut());
        let start = self.source.wire_pos(self.base_byte);
        let start_logical = self.source.logical_bits_read();
        let result = read_fn(&mut self.source);
        self.source
            .flush_escapes(self.base_byte, self.builder.ebsp_escapes_mut());

        let truncated = matches!(result, Err(WireCodecError::UnexpectedEof { .. }));
        let (end, end_logical) = if truncated {
            self.source.eof_pos(self.base_byte)
        } else {
            (
                self.source.wire_pos(self.base_byte),
                self.source.logical_bits_read(),
            )
        };
        let span = BitSpan {
            start,
            end,
            effective_bits: end_logical.saturating_sub(start_logical),
            bit_order: S::BIT_ORDER,
        };
        match result {
            Ok(val) => Ok((val, span)),
            Err(err) => {
                let status = if truncated {
                    NodeStatus::Truncated
                } else {
                    NodeStatus::Invalid
                };
                let id = self.builder.push_node(
                    field.scope_descriptor(),
                    None,
                    span,
                    coding,
                    SyntaxValue::Incomplete,
                    None,
                    status,
                );
                self.builder.push_diagnostic(id, span, err.to_string());
                Err(err)
            }
        }
    }

    /// Trace a byte-aligned field of variable logical length as one node,
    /// including any emulation prevention bytes inside its physical span.
    /// The non-tracing cursor must start and finish on a byte boundary.
    pub fn byte_field<T>(
        &mut self,
        field: FieldSpec,
        read: impl FnOnce(&mut BitReadCursor<'_, S>) -> WireCodecResult<T>,
        render: impl FnOnce(&T, BitSpan) -> (SyntaxValue, Option<Cow<'static, str>>),
    ) -> WireCodecResult<T> {
        let (value, span) = self.read_spanned(field, BitCoding::Blob, |source| {
            if !source.is_byte_aligned() {
                return Err(WireCodecError::InvalidData("unaligned byte field start"));
            }
            let value = read(&mut BitReadCursor::new(source))?;
            if !source.is_byte_aligned() {
                return Err(WireCodecError::InvalidData("unaligned byte field end"));
            }
            Ok(value)
        })?;
        if !self.silent {
            let (raw, meaning) = render(&value, span);
            self.builder.push_node(
                field.descriptor(),
                None,
                span,
                BitCoding::Blob,
                raw,
                meaning,
                NodeStatus::Ok,
            );
        }
        Ok(value)
    }

    fn trace_bit_range<T>(
        &mut self,
        field: FieldSpec,
        read: impl FnOnce(&mut S) -> WireCodecResult<T>,
    ) -> WireCodecResult<T> {
        let (result, span) = self.read_spanned(field, BitCoding::Blob, read)?;
        if !self.silent {
            self.builder.push_node(
                field.descriptor(),
                None,
                span,
                BitCoding::Blob,
                SyntaxValue::BytesRange {
                    start: span.start.byte,
                    len: span.byte_range().len() as u32,
                },
                None,
                NodeStatus::Ok,
            );
        }
        Ok(result)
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
        let (value, span) = self.read_spanned(field, coding, read_fn)?;
        if !self.silent {
            self.builder.push_node(
                field.descriptor(),
                None,
                span,
                coding,
                to_val(value),
                None,
                NodeStatus::Ok,
            );
        }
        Ok(value)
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
        let (raw, span) = self.read_spanned(field, coding, read_fn)?;
        if self.silent {
            return map_fn(raw);
        }
        self.builder
            .push_mapped(field, span, coding, to_val(raw), map_fn(raw))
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
        if self.silent {
            return f(self);
        }
        self.source
            .prepare_field_start(self.base_byte, self.builder.ebsp_escapes_mut());
        let start = self.source.wire_pos(self.base_byte);
        let start_logical = self.source.logical_bits_read();
        let scope_id = self.builder.enter_scope(desc, index, start, S::BIT_ORDER);
        let diags_before = self.builder.diagnostics_len();
        let res = f(self);
        self.source
            .flush_escapes(self.base_byte, self.builder.ebsp_escapes_mut());
        let failed = if res.is_err() {
            Some(self.builder.latest_child_failure_since(scope_id))
        } else {
            None
        };
        let (end, end_logical) = if failed == Some(NodeStatus::Truncated) && !S::CONSUMES_ON_EOF {
            self.source.eof_pos(self.base_byte)
        } else {
            (
                self.source.wire_pos(self.base_byte),
                self.source.logical_bits_read(),
            )
        };
        if let Err(ref err) = res
            && self.builder.diagnostics_len() == diags_before
        {
            self.builder.push_diagnostic(
                scope_id,
                BitSpan::empty(end, S::BIT_ORDER),
                err.to_string(),
            );
        }
        let eff = end_logical.saturating_sub(start_logical);
        self.builder.exit_scope(scope_id, end, eff, failed);
        res
    }
}

impl<S: TracedBitSource> BitRead for InspectBitReader<S> {
    #[inline]
    fn read_bit(&mut self) -> WireCodecResult<bool> {
        let b = self.source.read_bit()?;
        if !self.silent {
            self.source
                .flush_escapes(self.base_byte, self.builder.ebsp_escapes_mut());
        }
        Ok(b)
    }

    #[inline]
    fn read_bits(&mut self, count: u32) -> WireCodecResult<u64> {
        let v = self.source.read_bits(count)?;
        if !self.silent {
            self.source
                .flush_escapes(self.base_byte, self.builder.ebsp_escapes_mut());
        }
        Ok(v)
    }

    fn skip_bits(&mut self, count: u32) -> WireCodecResult<()> {
        let result = self.source.skip_bits(count);
        if !self.silent {
            self.source
                .flush_escapes(self.base_byte, self.builder.ebsp_escapes_mut());
        }
        result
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

    fn available_bits_up_to(&self, limit: usize) -> usize {
        self.source.available_bits_up_to(limit)
    }
}

impl<S: TracedBitSource> BitCursor for InspectBitReader<S> {
    const TRACING: bool = true;

    fn vlc<T: Copy + InspectLabel, const N: usize>(
        &mut self,
        field: FieldSpec,
        table: &crate::VlcTable<T, N>,
    ) -> WireCodecResult<T> {
        self.trace_mapped(
            field,
            BitCoding::Vlc,
            |word: crate::VlcWord<T>| SyntaxValue::UInt(word.bits),
            |source| table.read(source),
            |word| Ok(word.symbol),
        )
    }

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

    fn bit_range(&mut self, field: FieldSpec, count: u32) -> WireCodecResult<()> {
        self.trace_bit_range(field, |s| s.skip_bits(count))
    }

    fn omitted_groups(
        &mut self,
        scope: impl ScopeTarget,
        groups: BitGroupRange,
        count: u32,
    ) -> WireCodecResult<()> {
        // A group implied by an earlier symbol owns no physical bits.
        // Leave any escape at this boundary to the next actual read.
        let span = if count == 0 {
            BitSpan::empty(self.current_pos(), S::BIT_ORDER)
        } else {
            self.read_spanned(scope, BitCoding::Group, |s| s.skip_bits(count))?
                .1
        };
        if !self.silent {
            self.builder.push_node(
                scope.scope_descriptor(),
                None,
                span,
                BitCoding::Group,
                groups.into(),
                None,
                NodeStatus::Ok,
            );
        }
        Ok(())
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

    fn unary_ones(&mut self, field: FieldSpec, max: u32) -> WireCodecResult<u32> {
        self.trace_primitive(
            field,
            BitCoding::UnaryOnes,
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| s.read_unary_ones(max),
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
        if self.silent {
            self.source.byte_align();
            return;
        }
        if !self.source.is_byte_aligned() {
            self.source
                .prepare_field_start(self.base_byte, self.builder.ebsp_escapes_mut());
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
                .flush_escapes(self.base_byte, self.builder.ebsp_escapes_mut());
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

    fn field_error<E: fmt::Display>(&mut self, field: FieldSpec, error: E) -> E {
        if !self.silent {
            self.builder.invalidate_field(field, error.to_string());
        }
        error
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
        if self.silent {
            return;
        }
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

impl<S: TracedBitSource + super::MsbLookahead> super::MsbLookahead for InspectBitReader<S> {
    fn peek_bits(&self, count: u32) -> WireCodecResult<u64> {
        self.source.peek_bits(count)
    }
}

impl<B: AsRef<[u8]>> RbspBitCursor for InspectBitReader<OwnedRbspBitReader<B>> {
    #[inline]
    fn more_rbsp_data(&self) -> bool {
        self.source.more_rbsp_data()
    }

    fn has_rbsp_stop_bit(&self) -> bool {
        self.source.has_rbsp_stop_bit()
    }

    fn remaining_rbsp_bits(&self) -> WireCodecResult<u32> {
        self.source.remaining_rbsp_bits()
    }

    fn rbsp_remainder(&mut self, field: FieldSpec) -> WireCodecResult<u32> {
        self.trace_bit_range(field, |s| s.rbsp_remainder(field))
    }
}

/// Run the same streaming, byte-bounded RBSP grammar without recording
/// nodes, diagnostics, labels or an escape table.
pub fn decode_rbsp<'a, T, E>(
    ebsp: &'a [u8],
    f: impl FnOnce(&mut InspectBitReader<OwnedRbspBitReader<&'a [u8]>>) -> Result<T, E>,
) -> Result<T, E> {
    let mut reader = InspectBitReader::new_silent(OwnedRbspBitReader::new(ebsp), 0);
    f(&mut reader)
}

/// Entry-point helper to inspect standalone RBSP bitstreams directly against a `ScopeSpec` root.
pub fn inspect_rbsp<T, E, F>(root_scope: ScopeSpec, ebsp: &[u8], f: F) -> InspectReport<T, E>
where
    E: fmt::Display,
    F: FnOnce(&mut InspectBitReader<OwnedRbspBitReader<&[u8]>>) -> Result<T, E>,
{
    inspect_rbsp_prefix(root_scope, ebsp, f).0
}

/// Inspect an RBSP prefix and continue from its exact physical and logical
/// position. The returned reader retains a partial byte and the zero run
/// preceding the next field, even when an escape falls across the boundary.
/// Escapes in the prefix belong to the report. Subsequent ones are available
/// through [`TracedBitSource::flush_escapes`].
pub fn inspect_rbsp_prefix<'a, T, E, F>(
    root_scope: ScopeSpec,
    ebsp: &'a [u8],
    f: F,
) -> (InspectReport<T, E>, OwnedRbspBitReader<&'a [u8]>)
where
    E: fmt::Display,
    F: FnOnce(&mut InspectBitReader<OwnedRbspBitReader<&'a [u8]>>) -> Result<T, E>,
{
    let builder = SyntaxTreeBuilder::with_root(root_scope, BitOrder::Msb0);
    let mut reader = InspectBitReader::new(OwnedRbspBitReader::new_traced(ebsp), 0, builder);
    let parsed = f(&mut reader);
    let (source, builder) = reader.into_parts();
    let report = builder.finish(source.wire_pos(0), source.logical_bits_read(), parsed);
    (report, source)
}
