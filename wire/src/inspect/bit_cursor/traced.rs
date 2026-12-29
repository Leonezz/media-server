//! Record fields, scopes and diagnostics for any traced bit source.
use crate::inspect::InspectOptions;
use std::{borrow::Cow, fmt, sync::Arc};

use crate::{
    EscapedValueWidths,
    bit_reader::BitRead,
    errors::{WireCodecError, WireCodecResult},
    inspect::tree::{
        BitCoding, BitOrder, BitPos, BitSpan, ComputedSpec, FieldDescriptor, FieldSpec,
        InspectLabel, InspectReport, NodeStatus, ScopeSpec, ScopeTarget, SyntaxTreeBuilder,
        SyntaxValue,
    },
};

use super::{
    BitCursor, BitReadCursor, MsbBitCursor, OwnedMsbBitReader, OwnedRbspBitReader, RbspBitCursor,
    TracedBitSource,
};

/// Traced bit cursor recording exact [`BitSpan`]s, [`FieldDescriptor`] pointers, and diagnostics.
#[derive(Debug)]
pub struct InspectBitReader<S> {
    pub(super) source: S,
    base_byte: u32,
    builder: SyntaxTreeBuilder,
    // None while probing or decoding a folded range.
    options: Option<Arc<InspectOptions>>,
    // A short atomic read can diagnose the available tail without
    // advancing the source. Only a silent page probe needs this extent.
    truncated_end: Option<BitPos>,
}

impl<S: TracedBitSource> InspectBitReader<S> {
    pub(crate) fn new(
        source: S,
        base_byte: u32,
        builder: SyntaxTreeBuilder,
        options: Arc<InspectOptions>,
    ) -> Self {
        Self {
            source,
            base_byte,
            builder,
            options: Some(options),
            truncated_end: None,
        }
    }

    pub(crate) fn new_silent(source: S, base_byte: u32) -> Self {
        Self {
            source,
            base_byte,
            builder: SyntaxTreeBuilder::default(),
            options: None,
            truncated_end: None,
        }
    }

    pub(crate) fn into_parts(mut self) -> (S, SyntaxTreeBuilder) {
        if self.options.is_some() {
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
        if self.options.is_none() {
            let result = read_fn(&mut self.source);
            if matches!(result, Err(WireCodecError::UnexpectedEof { .. })) {
                let end = self.source.wire_end(self.base_byte);
                self.truncated_end = self.truncated_end.max(Some(end));
            }
            return result.map(|val| (val, BitSpan::default()));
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
            self.source
                .trace_eof(self.base_byte, self.builder.ebsp_escapes_mut())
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
        if self.options.is_some() {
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
        if self.options.is_some() {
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
        if self.options.is_some() {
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
        if self.options.is_none() {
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
        if self.options.is_none() {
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
        // A bounded child has restored its parent by now. exit_scope extends
        // the committed position to the precise span of any failed read.
        let end = self.source.wire_pos(self.base_byte);
        let end_logical = self.source.logical_bits_read();
        if let Err(ref err) = res
            && !self.builder.has_error_since(diags_before)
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
        if self.options.is_some() {
            self.source
                .flush_escapes(self.base_byte, self.builder.ebsp_escapes_mut());
        }
        Ok(b)
    }

    #[inline]
    fn read_bits(&mut self, count: u32) -> WireCodecResult<u64> {
        let v = self.source.read_bits(count)?;
        if self.options.is_some() {
            self.source
                .flush_escapes(self.base_byte, self.builder.ebsp_escapes_mut());
        }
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

    fn available_bits_up_to(&self, limit: usize) -> usize {
        self.source.available_bits_up_to(limit)
    }
}

impl<S: TracedBitSource + Clone> InspectBitReader<S> {
    fn fold_entries<H, T, E, F>(
        &mut self,
        desc: &'static FieldDescriptor,
        indices: std::ops::Range<u32>,
        total: u32,
        history: &mut H,
        out: &mut T,
        read: &F,
    ) -> Result<(), E>
    where
        E: fmt::Display,
        H: Copy,
        T: Default,
        F: Fn(&mut Self, u32, &mut H, &mut T) -> Result<(), E>,
    {
        if indices.is_empty() {
            return Ok(());
        }
        self.source
            .prepare_field_start(self.base_byte, self.builder.ebsp_escapes_mut());
        let start = self.current_pos();
        let logical = self.logical_bits_read();
        let emit = |cursor: &mut Self, end: u32| {
            if indices.start < end {
                let span = BitSpan {
                    start,
                    end: cursor.current_pos(),
                    effective_bits: cursor.logical_bits_read().saturating_sub(logical),
                    bit_order: S::BIT_ORDER,
                };
                cursor.builder.push_omitted_range(
                    desc,
                    indices.start as usize,
                    end as usize,
                    total,
                    span,
                );
            }
        };
        // One checkpoint per folded range. Restore the decoding history
        // alongside the source when narrowing a failure to a single row.
        let mut checkpoint = *history;
        let mut probe = Self::new_silent(self.source.clone(), self.base_byte);
        let failure = indices.clone().find_map(|index| {
            read(&mut probe, index, history, out)
                .err()
                .map(|e| (index, e))
        });
        if let Some((failed, _)) = &failure {
            let mut scratch = T::default();
            // Recover the precise position before the failing row, without
            // committing its speculative data or duplicate escape offsets.
            probe.source = self.source.clone();
            for index in indices.start..*failed {
                read(&mut probe, index, &mut checkpoint, &mut scratch)?;
            }
        }
        self.source = probe.source;
        self.source
            .flush_escapes(self.base_byte, self.builder.ebsp_escapes_mut());
        if let Some((failed, error)) = failure {
            emit(self, failed);
            let _ = self.run_scope(desc, Some(failed), |c| {
                read(c, failed, &mut checkpoint, &mut T::default())
            });
            return Err(error);
        }
        emit(self, indices.end);
        Ok(())
    }
}

impl<S: TracedBitSource + Clone> BitCursor for InspectBitReader<S> {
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

    fn bit_range(&mut self, field: FieldSpec, count: u32) -> WireCodecResult<()> {
        self.trace_bit_range(field, |s| s.skip_bits(count))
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

    fn unary(&mut self, field: FieldSpec, max: u32) -> WireCodecResult<u32> {
        self.trace_primitive(
            field,
            BitCoding::Unary,
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| s.read_unary(max),
        )
    }

    fn truncated_unary(&mut self, field: FieldSpec, max: u32) -> WireCodecResult<u32> {
        self.trace_primitive(
            field,
            BitCoding::TruncatedUnary(max),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| s.read_truncated_unary(max),
        )
    }

    fn escaped_value(
        &mut self,
        field: FieldSpec,
        widths: EscapedValueWidths,
    ) -> WireCodecResult<u32> {
        self.trace_primitive(
            field,
            BitCoding::EscapedValue(widths),
            |value| SyntaxValue::UInt(value.into()),
            |source| source.read_escaped_value(widths),
        )
    }

    fn signed_rice(&mut self, field: FieldSpec, parameter: u8) -> WireCodecResult<i32> {
        self.trace_primitive(
            field,
            BitCoding::SignedRice(parameter),
            |v| SyntaxValue::Int(i64::from(v)),
            |s| s.read_signed_rice(parameter),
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
        if self.options.is_none() {
            self.source.byte_align();
            return;
        }
        if !self.source.is_byte_aligned() && self.source.has_bits(1) {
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
        if self.options.is_some() {
            self.builder.invalidate_field(field, &error);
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

    fn table_rows_with_state<Sc, H, T, E, F>(
        &mut self,
        scope: Sc,
        indices: std::ops::Range<u32>,
        mut history: H,
        out: &mut T,
        read: F,
    ) -> Result<(), E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        H: Copy,
        T: Default,
        F: Fn(&mut Self, u32, &mut H, &mut T) -> Result<(), E>,
    {
        if indices.is_empty() {
            return Ok(());
        }
        let Some(options) = &self.options else {
            for index in indices {
                read(self, index, &mut history, out)?;
            }
            return Ok(());
        };
        self.source
            .prepare_field_start(self.base_byte, self.builder.ebsp_escapes_mut());
        let entries = indices.start as usize..indices.end as usize;
        let limit = self.source.physical_byte_limit(self.base_byte);
        let desc = scope.scope_descriptor();
        let window = options.table_window(desc, self.current_pos(), limit, entries, |byte| {
            let mut probe = Self::new_silent(self.source.clone(), self.base_byte);
            let mut escapes = Vec::new();
            let mut scratch = T::default();
            let mut probe_history = history;
            for index in indices.clone() {
                probe
                    .source
                    .prepare_field_start(probe.base_byte, &mut escapes);
                let start = probe.current_pos();
                if start.byte as usize > byte {
                    break;
                }
                // A row can fail after reading the requested byte, including
                // inside a nested table. Keep its page and let the real parse
                // report the failure with the preceding rows in context.
                probe.truncated_end = None;
                let row = read(&mut probe, index, &mut probe_history, &mut scratch);
                let end = match (&row, probe.truncated_end) {
                    (Err(_), Some(end)) => end.max(probe.current_pos()),
                    _ => probe.current_pos(),
                };
                if start < end && BitPos::from_byte(byte) < end {
                    return Some(index as usize);
                }
                row.ok()?;
            }
            None
        });
        let end = indices.end;
        let Some(w) = window else {
            for index in indices {
                self.run_scope(desc, Some(index), |c| read(c, index, &mut history, out))?;
            }
            return Ok(());
        };
        if w.is_empty() {
            return self.fold_entries(desc, indices, end, &mut history, out, &read);
        }
        let visible = w.start as u32..w.end as u32;
        self.fold_entries(
            desc,
            indices.start..visible.start,
            end,
            &mut history,
            out,
            &read,
        )?;
        let tail = visible.end..end;
        for index in visible {
            self.run_scope(desc, Some(index), |c| read(c, index, &mut history, out))?;
        }
        self.fold_entries(desc, tail, end, &mut history, out, &read)
    }

    fn computed<F>(&mut self, spec: ComputedSpec, f: F)
    where
        F: FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    {
        if self.options.is_none() {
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

impl<B: AsRef<[u8]> + Clone> MsbBitCursor for InspectBitReader<OwnedMsbBitReader<B>> {
    #[inline]
    fn peek_bits(&self, count: u32) -> WireCodecResult<u64> {
        self.source.peek_bits(count)
    }

    fn sub_bits<Sc, T, E, F>(&mut self, scope: Sc, bit_len: usize, read: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        let (parent, _) =
            self.read_spanned(scope, BitCoding::Group, |s| s.enter_window(bit_len))?;
        self.scope(scope, |b| {
            let result = read(b);
            b.source.finish_window(parent, result)
        })
    }
}

impl<B: AsRef<[u8]> + Clone> RbspBitCursor for InspectBitReader<OwnedRbspBitReader<B>> {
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
    let mut reader = InspectBitReader::new(
        OwnedRbspBitReader::new_traced(ebsp),
        0,
        builder,
        Arc::default(),
    );
    let parsed = f(&mut reader);
    let (source, builder) = reader.into_parts();
    let report = builder.finish(source.wire_pos(0), source.logical_bits_read(), parsed);
    (report, source)
}
