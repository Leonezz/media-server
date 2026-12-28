//! Bounded reads, diagnostic spans and transitions into child byte and bit scopes.
mod cursor;

use std::{borrow::Cow, fmt, ops::Range, sync::Arc};

use bytes::Bytes;

use crate::{
    byte_reader::ByteReader,
    errors::{WireCodecError, WireCodecResult},
    inspect::{
        bit_cursor::{InspectBitReader, TracedBitSource},
        options::{InspectOptions, TableWindow},
        tree::{
            BitCoding, BitOrder, BitPos, BitSpan, FieldDescriptor, FieldSpec, InspectLabel,
            InspectReport, NodeStatus, ScopeSpec, SyntaxTreeBuilder, SyntaxValue,
        },
    },
};

use super::ByteCursor;

enum BitExtent {
    Fixed(usize),
    Prefix,
}

/// Zero-copy bounded byte inspector recording full [`SyntaxTree`](crate::inspect::SyntaxTree) spans.
#[derive(Debug)]
pub struct InspectByteReader {
    root: Bytes,
    pos: usize,
    limit: usize,
    logical_bits: u32,
    builder: SyntaxTreeBuilder,
    options: Arc<InspectOptions>,
    silent: bool,
}

impl InspectByteReader {
    #[cfg(test)]
    pub(crate) fn new_root(root_scope: ScopeSpec, root: Bytes) -> Self {
        Self::new_root_with_options(root_scope, root, InspectOptions::default())
    }

    pub(crate) fn new_root_with_options(
        root_scope: ScopeSpec,
        root: Bytes,
        options: InspectOptions,
    ) -> Self {
        let limit = root.len();
        Self {
            root,
            pos: 0,
            limit,
            logical_bits: 0,
            builder: SyntaxTreeBuilder::with_root(root_scope, BitOrder::Msb0),
            options: Arc::new(options),
            silent: false,
        }
    }

    pub(crate) fn finish<T, E: fmt::Display>(self, parsed: Result<T, E>) -> InspectReport<T, E> {
        let end = BitPos::from_byte(self.pos);
        self.builder.finish(end, self.logical_bits, parsed)
    }

    pub(crate) fn finish_exact<T, E: fmt::Display + From<WireCodecError>>(
        self,
        parsed: Result<T, E>,
    ) -> InspectReport<T, E> {
        let parsed = parsed.and_then(|value| {
            if self.remaining() == 0 {
                Ok(value)
            } else {
                Err(WireCodecError::TrailingBytes(self.remaining()).into())
            }
        });
        self.finish(parsed)
    }

    pub(crate) fn finish_prefix<T, E: fmt::Display>(
        self,
        parsed: Result<T, E>,
    ) -> (InspectReport<T, E>, Bytes) {
        let suffix = self.root.slice(self.pos..);
        (self.finish(parsed), suffix)
    }

    #[inline]
    pub fn position(&self) -> usize {
        self.pos
    }

    fn slice_raw(
        &mut self,
        desc: &'static FieldDescriptor,
        index: Option<u32>,
        coding: BitCoding,
        len: usize,
    ) -> WireCodecResult<usize> {
        let rem = self.remaining();
        if rem < len {
            let err = WireCodecError::eof_bytes(len, rem);
            if !self.silent {
                let start = self.pos;
                let end = self.limit;
                // Preserve the attempted diagnostic span without consuming bytes.
                // Plain ByteReader also commits a fixed-width field only on success.
                let span = BitSpan::from_byte_range(start, end);
                let node_id = self.builder.push_node(
                    desc,
                    index,
                    span,
                    coding,
                    SyntaxValue::Incomplete,
                    None,
                    NodeStatus::Truncated,
                );
                self.builder.push_diagnostic(node_id, span, err.to_string());
            }
            return Err(err);
        }
        let start = self.pos;
        self.pos += len;
        Ok(start)
    }

    fn read_fixed<T, F>(
        &mut self,
        field: FieldSpec,
        index: Option<u32>,
        len: usize,
        coding: BitCoding,
        to_val: fn(T) -> SyntaxValue,
        decode_fn: F,
    ) -> WireCodecResult<T>
    where
        T: Copy,
        F: FnOnce(&[u8]) -> T,
    {
        let desc = field.descriptor();
        let start = self.slice_raw(desc, index, coding, len)?;
        let val = decode_fn(&self.root[start..start + len]);
        let bits = (len * 8) as u32;
        self.logical_bits += bits;
        if !self.silent {
            let span = BitSpan::from_byte_range(start, start + len);
            self.builder
                .push_node(desc, index, span, coding, to_val(val), None, NodeStatus::Ok);
        }
        Ok(val)
    }

    fn read_mapped<const N: usize, T, E>(
        &mut self,
        field: FieldSpec,
        coding: BitCoding,
        map: impl FnOnce([u8; N], usize) -> (SyntaxValue, Result<T, E>),
    ) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
    {
        let start = self.slice_raw(field.descriptor(), None, coding, N)?;
        let mut bytes = [0u8; N];
        bytes.copy_from_slice(&self.root[start..self.pos]);
        self.logical_bits += (N * 8) as u32;
        let span = BitSpan::from_byte_range(start, self.pos);
        let (raw, mapped) = map(bytes, start);
        if self.silent {
            return mapped;
        }
        self.builder.push_mapped(field, span, coding, raw, mapped)
    }

    fn read_blob(
        &mut self,
        field: FieldSpec,
        index: Option<u32>,
        len: usize,
        meaning: Option<Cow<'static, str>>,
    ) -> WireCodecResult<Range<usize>> {
        let start = self.slice_raw(field.descriptor(), index, BitCoding::Blob, len)?;
        self.record_blob(field, index, start, meaning);
        Ok(start..self.pos)
    }

    fn record_blob(
        &mut self,
        field: FieldSpec,
        index: Option<u32>,
        start: usize,
        meaning: Option<Cow<'static, str>>,
    ) {
        let len = self.pos - start;
        self.logical_bits += (len * 8) as u32;
        if !self.silent {
            self.builder.push_node(
                field.descriptor(),
                index,
                BitSpan::from_byte_range(start, self.pos),
                BitCoding::Blob,
                SyntaxValue::BytesRange {
                    start: start as u32,
                    len: len as u32,
                },
                meaning,
                NodeStatus::Ok,
            );
        }
    }

    fn read_mapped_varint<T: InspectLabel, E: From<WireCodecError> + fmt::Display>(
        &mut self,
        field: FieldSpec,
        coding: BitCoding,
        read: impl FnOnce(&mut ByteReader<&[u8]>) -> WireCodecResult<u64>,
        map: impl FnOnce(u64) -> Result<T, E>,
    ) -> Result<T, E> {
        let start = self.pos;
        let mut reader = ByteReader::from_slice(&self.root[start..self.limit]);
        let raw = read(&mut reader);
        // ULEB128 and extended UTF-8 integers consume each group, whereas
        // VI64 and QUIC commit only after the complete integer is available.
        self.pos = self.limit - reader.remaining();
        self.logical_bits += ((self.pos - start) * 8) as u32;
        let val = raw.map_err(|err| {
            if !self.silent {
                let (end, status) = match err {
                    WireCodecError::UnexpectedEof { .. } => (self.limit, NodeStatus::Truncated),
                    _ => (self.pos, NodeStatus::Invalid),
                };
                let span = BitSpan::from_byte_range(start, end);
                let id = self.builder.push_node(
                    field.descriptor(),
                    None,
                    span,
                    coding,
                    SyntaxValue::Incomplete,
                    None,
                    status,
                );
                self.builder.push_diagnostic(id, span, err.to_string());
            }
            E::from(err)
        })?;
        let result = map(val);
        if self.silent {
            return result;
        }
        self.builder.push_mapped(
            field,
            BitSpan::from_byte_range(start, self.pos),
            coding,
            SyntaxValue::UInt(val),
            result,
        )
    }

    fn run_scope<T, E: fmt::Display>(
        &mut self,
        desc: &'static FieldDescriptor,
        index: Option<u32>,
        f: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        if self.silent {
            return f(self);
        }
        let start = BitPos::from_byte(self.pos);
        let before_logical = self.logical_bits;
        let scope_id = self.builder.enter_scope(desc, index, start, BitOrder::Msb0);
        let diags_before = self.builder.diagnostics_len();
        let res = f(self);
        let scope_end = BitPos::from_byte(self.pos);
        let eff = self.logical_bits.saturating_sub(before_logical);
        let failed = if let Err(ref err) = res {
            if !self.builder.has_error_since(diags_before) {
                self.builder.push_diagnostic(
                    scope_id,
                    BitSpan::empty(scope_end, BitOrder::Msb0),
                    err.to_string(),
                );
            }
            Some(self.builder.latest_child_failure_since(scope_id))
        } else {
            None
        };
        self.builder.exit_scope(scope_id, scope_end, eff, failed);
        res
    }

    fn run_bit_subscope<S, T, E, F>(
        &mut self,
        desc: &'static FieldDescriptor,
        extent: BitExtent,
        make_source: impl FnOnce(&Self, usize) -> S,
        f: F,
    ) -> Result<T, E>
    where
        S: TracedBitSource,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut InspectBitReader<S>) -> Result<T, E>,
    {
        let start_byte = match extent {
            BitExtent::Fixed(len) => self.slice_raw(desc, None, BitCoding::Group, len)?,
            BitExtent::Prefix => self.pos,
        };
        let trace = (!self.silent).then(|| {
            let scope_id =
                self.builder
                    .enter_scope(desc, None, BitPos::from_byte(start_byte), S::BIT_ORDER);
            (scope_id, self.builder.diagnostics_len())
        });
        let source = make_source(self, start_byte);
        let mut bit_reader = if self.silent {
            InspectBitReader::new_silent(source, start_byte as u32)
        } else {
            InspectBitReader::new(
                source,
                start_byte as u32,
                std::mem::take(&mut self.builder),
                Arc::clone(&self.options),
            )
        };
        let res = f(&mut bit_reader);
        let (mut source_after, restored_builder) = bit_reader.into_parts();

        // A paged-out entry must commit exactly the same bytes as a visible one.
        // Fixed scopes already advanced in slice_raw. Failed prefixes consume nothing.
        if matches!(extent, BitExtent::Prefix) && res.is_ok() {
            self.pos += (source_after.logical_bits_read() as usize).div_ceil(8);
        }
        let end_byte = self.pos;
        let byte_len = end_byte - start_byte;
        let Some((scope_id, diags_before)) = trace else {
            let mut escapes = Vec::new();
            source_after.flush_escapes(start_byte as u32, &mut escapes);
            self.logical_bits += (byte_len.saturating_sub(escapes.len()) * 8) as u32;
            return res;
        };
        self.builder = restored_builder;
        let escapes_in_slice = self
            .builder
            .ebsp_escapes()
            .iter()
            .filter(|&&b| (b as usize) >= start_byte && (b as usize) < end_byte)
            .count();
        let full_slice_logical_bits = (byte_len.saturating_sub(escapes_in_slice) * 8) as u32;
        let failed = if res.is_err() {
            Some(self.builder.latest_child_failure_since(scope_id))
        } else {
            None
        };
        let (scope_end, scope_eff) = if res.is_ok() {
            (BitPos::from_byte(end_byte), full_slice_logical_bits)
        } else if failed == Some(NodeStatus::Truncated) {
            source_after.eof_pos(start_byte as u32)
        } else {
            (
                source_after.wire_pos(start_byte as u32),
                source_after.logical_bits_read(),
            )
        };
        if let Err(ref err) = res
            && !self.builder.has_error_since(diags_before)
        {
            self.builder.push_diagnostic(
                scope_id,
                BitSpan::empty(scope_end, S::BIT_ORDER),
                err.to_string(),
            );
        }
        self.logical_bits += full_slice_logical_bits;

        self.builder
            .exit_scope(scope_id, scope_end, scope_eff, failed);
        res
    }

    fn resolve_table_window<T, E, F>(
        &mut self,
        field: &'static FieldDescriptor,
        count: usize,
        decode_entry: &F,
    ) -> Option<TableWindow>
    where
        F: Fn(&mut Self, u32, Option<&T>) -> Result<T, E>,
    {
        let start_pos = self.pos;
        let options = Arc::clone(&self.options);
        options.table_window(
            field,
            BitPos::from_byte(start_pos),
            self.limit,
            0..count,
            |byte_offset| {
                let saved_pos = self.pos;
                let saved_logical = self.logical_bits;
                self.silent = true;
                let mut hit = None;
                let mut previous = None;
                for idx in 0..count {
                    let e_start = self.pos;
                    let Ok(value) = decode_entry(self, idx as u32, previous.as_ref()) else {
                        break;
                    };
                    previous = Some(value);
                    let e_end = self.pos;
                    if e_start <= byte_offset && byte_offset < e_end {
                        hit = Some(idx);
                        break;
                    }
                    if e_start > byte_offset {
                        break;
                    }
                }
                self.pos = saved_pos;
                self.logical_bits = saved_logical;
                self.silent = false;
                hit
            },
        )
    }

    fn decode_silent_table_range<T, E, F>(
        &mut self,
        desc: &'static FieldDescriptor,
        range_start: usize,
        range_end: usize,
        total: u32,
        out: &mut Vec<T>,
        decode_entry: &F,
    ) -> Result<(), E>
    where
        F: Fn(&mut Self, u32, Option<&T>) -> Result<T, E>,
    {
        let mut omitted_start = range_start;
        let mut omitted_start_byte = self.pos;
        for idx in range_start..range_end {
            let entry_start_pos = self.pos;
            let entry_start_logical = self.logical_bits;
            self.silent = true;
            let res = decode_entry(self, idx as u32, out.last());
            self.silent = false;
            match res {
                Ok(value) => out.push(value),
                Err(_) => {
                    self.pos = entry_start_pos;
                    self.logical_bits = entry_start_logical;
                    if idx > omitted_start {
                        self.builder.push_omitted_range(
                            desc,
                            omitted_start,
                            idx,
                            total,
                            BitSpan::from_byte_range(omitted_start_byte, entry_start_pos),
                        );
                    }
                    let traced_value = decode_entry(self, idx as u32, out.last())?;
                    out.push(traced_value);
                    omitted_start = idx + 1;
                    omitted_start_byte = self.pos;
                }
            }
        }
        if range_end > omitted_start {
            self.builder.push_omitted_range(
                desc,
                omitted_start,
                range_end,
                total,
                BitSpan::from_byte_range(omitted_start_byte, self.pos),
            );
        }
        Ok(())
    }
}

#[test]
fn optional_subtrees_stop_building_when_the_parent_omits_output() {
    #[derive(crate::WireSchema)]
    #[wire(local, doc = "Byte trace test record.")]
    #[wire_transient(byte, local, doc = "Byte read inside a folded range.")]
    struct Record;

    let bytes = Bytes::from_static(&[7, 8]);
    let mut plain = ByteReader::from_bytes(bytes.clone());
    plain.mount_subtree_with(0, || panic!("plain parser built an inspection"));
    let mut traced = InspectByteReader::new_root(Record::SCHEMA.root, bytes);
    traced.silent = true;
    assert_eq!(traced.u8(Record::F.byte).unwrap(), 7);
    traced.mount_subtree_with(0, || panic!("folded range built an inspection"));
    traced.silent = false;
    traced.builder.omit_output();
    assert_eq!(traced.u8(Record::F.byte).unwrap(), 8);
    traced.mount_subtree_with(1, || panic!("exhausted parent built an inspection"));
    assert_eq!(traced.remaining(), 0);
    let report = traced.finish(Ok::<_, WireCodecError>(()));
    assert!(report.parsed.is_ok());
    assert!(report.tree.coverage().budget_exhausted);
}

#[test]
fn deferred_error_after_omission_marks_only_the_exact_field() {
    use crate::{BitCursor, ChildFailure};

    struct HiddenDiagnostic;
    impl fmt::Display for HiddenDiagnostic {
        fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
            panic!("a suppressed diagnostic must not be formatted")
        }
    }

    #[derive(crate::WireSchema)]
    #[wire(local, doc = "Delayed validation after truncating the trace.")]
    #[wire_scope(group, local, doc = "Completed bit scope.")]
    #[wire_transient(byte, local, doc = "Fixed byte in a test group.")]
    struct Record;

    for index in [0, 1] {
        let mut c =
            InspectByteReader::new_root(Record::SCHEMA.root, Bytes::from_static(&[7, 8, 9]));
        for n in 0..2 {
            if n == 1 {
                c.builder.omit_output();
            }
            let byte = c
                .msb_fields::<1, _, _, WireCodecError, _>(Record::F.group, |bits| {
                    bits.u8_bits(Record::F.byte, 8)
                })
                .unwrap();
            assert_eq!(byte, 7 + n);
        }
        let HiddenDiagnostic =
            c.field_error_at(Record::F.byte, BitPos::from_byte(index), HiddenDiagnostic);
        // The parent recovers and retains its unread suffix.
        let (r, tail) = c.finish_prefix(Ok::<_, WireCodecError>(()));
        assert_eq!(&tail[..], &[9]);
        let tree = r.tree;
        assert!(r.parsed.is_ok() && tree.coverage().budget_exhausted);
        let status = if index == 0 {
            NodeStatus::Invalid
        } else {
            NodeStatus::Ok
        };
        assert_eq!(tree.find_by_path("group.byte").unwrap().status, status);
        assert_eq!(tree.find_by_path("group").unwrap().status, status);
        if index == 1 {
            assert_eq!(tree.coverage().failed_child, Some(ChildFailure::Omitted));
        } else {
            assert!(tree.coverage().failed_child.is_some());
        }
    }
}
