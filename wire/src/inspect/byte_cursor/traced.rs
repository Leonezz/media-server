//! Bounded reads, diagnostic spans and transitions into child byte and bit scopes.
mod cursor;

use std::{borrow::Cow, fmt, ops::Range};

use bytes::Bytes;

use crate::{
    byte_reader::ByteReader,
    errors::{WireCodecError, WireCodecResult},
    inspect::{
        bit_cursor::{InspectBitReader, TracedBitSource},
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
}

impl InspectByteReader {
    pub(crate) fn new_root(root_scope: ScopeSpec, root: Bytes) -> Self {
        let limit = root.len();
        Self {
            root,
            pos: 0,
            limit,
            logical_bits: 0,
            builder: SyntaxTreeBuilder::with_root(root_scope, BitOrder::Msb0),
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
            let start = self.pos;
            let end = self.limit;
            // Preserve the attempted diagnostic span without consuming bytes.
            // Plain ByteReader also commits a fixed-width field only on success.
            let span = BitSpan::from_byte_range(start, end);
            let err = WireCodecError::eof_bytes(len, rem);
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
        let span = BitSpan::from_byte_range(start, start + len);
        self.builder
            .push_node(desc, index, span, coding, to_val(val), None, NodeStatus::Ok);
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

    fn read_uleb128(&mut self, field: FieldSpec, max_bytes: usize) -> WireCodecResult<u64> {
        let desc = field.descriptor();
        let start = self.pos;
        let mut r = ByteReader::from_slice(&self.root[self.pos..self.limit]);
        let before = r.remaining();
        match r.read_uleb128_bounded(max_bytes) {
            Ok(val) => {
                let consumed = before - r.remaining();
                self.pos += consumed;
                let bits = (consumed * 8) as u32;
                self.logical_bits += bits;
                let span = BitSpan::from_byte_range(start, self.pos);
                self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::Leb128,
                    SyntaxValue::UInt(val),
                    None,
                    NodeStatus::Ok,
                );
                Ok(val)
            }
            Err(err) => {
                let consumed = before - r.remaining();
                let end = match err {
                    WireCodecError::UnexpectedEof { .. } => self.limit,
                    _ => start + consumed,
                };
                self.pos = end;
                self.logical_bits += ((end - start) * 8) as u32;
                let status = match err {
                    WireCodecError::UnexpectedEof { .. } => NodeStatus::Truncated,
                    _ => NodeStatus::Invalid,
                };
                let span = BitSpan::from_byte_range(start, end);
                let id = self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::Leb128,
                    SyntaxValue::Incomplete,
                    None,
                    status,
                );
                self.builder.push_diagnostic(id, span, err.to_string());
                Err(err)
            }
        }
    }

    fn read_quic_varint(&mut self, field: FieldSpec) -> WireCodecResult<u64> {
        let desc = field.descriptor();
        let start = self.pos;
        let r = ByteReader::from_slice(&self.root[self.pos..self.limit]);
        match r.peek_quic_varint() {
            Ok((val, len)) => {
                self.pos += len;
                self.logical_bits += (len * 8) as u32;
                let span = BitSpan::from_byte_range(start, self.pos);
                self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::QuicVarInt,
                    SyntaxValue::UInt(val),
                    None,
                    NodeStatus::Ok,
                );
                Ok(val)
            }
            Err(err) => {
                // Record the attempted range but leave the cursor uncommitted.
                let span = BitSpan::from_byte_range(start, self.limit);
                let id = self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::QuicVarInt,
                    SyntaxValue::Incomplete,
                    None,
                    NodeStatus::Truncated,
                );
                self.builder.push_diagnostic(id, span, err.to_string());
                Err(err)
            }
        }
    }

    fn run_scope<T, E: fmt::Display>(
        &mut self,
        desc: &'static FieldDescriptor,
        index: Option<u32>,
        f: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        let start = BitPos::from_byte(self.pos);
        let before_logical = self.logical_bits;
        let scope_id = self.builder.enter_scope(desc, index, start, BitOrder::Msb0);
        let diags_before = self.builder.diagnostics_len();
        let res = f(self);
        let scope_end = BitPos::from_byte(self.pos);
        let eff = self.logical_bits.saturating_sub(before_logical);
        let failed = if let Err(ref err) = res {
            if self.builder.diagnostics_len() == diags_before {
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
        let scope_id =
            self.builder
                .enter_scope(desc, None, BitPos::from_byte(start_byte), S::BIT_ORDER);
        let diags_before = self.builder.diagnostics_len();

        let source = make_source(self, start_byte);
        let taken_builder = std::mem::take(&mut self.builder);
        let mut bit_reader = InspectBitReader::new(source, start_byte as u32, taken_builder);
        let res = f(&mut bit_reader);
        let (source_after, restored_builder) = bit_reader.into_parts();
        self.builder = restored_builder;

        if matches!(extent, BitExtent::Prefix) && res.is_ok() {
            self.pos += (source_after.logical_bits_read() as usize).div_ceil(8);
        }
        let end_byte = self.pos;
        let byte_len = end_byte - start_byte;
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
            && self.builder.diagnostics_len() == diags_before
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
}
