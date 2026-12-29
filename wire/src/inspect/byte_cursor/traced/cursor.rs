//! Bind each byte cursor operation to its wire encoding and trace value.
use std::{borrow::Cow, fmt, sync::Arc};

use bytes::Bytes;

use crate::{
    errors::{WireCodecError, WireCodecResult},
    inspect::{
        bit_cursor::{InspectBitReader, OwnedLsbBitReader, OwnedMsbBitReader, OwnedRbspBitReader},
        byte_cursor::LengthPrefix,
        tree::{
            BitCoding, BitOrder, BitPos, BitSpan, ComputedSpec, FieldSpec, InspectLabel,
            NodeStatus, ScopeTarget, SyntaxTree, SyntaxTreeBuilder, SyntaxValue,
        },
    },
};

use super::{BitExtent, ByteCursor, InspectByteReader};

impl ByteCursor for InspectByteReader {
    const TRACING: bool = true;

    fn select_fields<T, E>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, E>,
        select: impl FnOnce(&T) -> &'static [(FieldSpec, FieldSpec)],
    ) -> Result<T, E> {
        let first = self.builder.next_node_id();
        let parsed = read(self)?;
        if first != self.builder.next_node_id() {
            self.builder.select_fields_since(first, select(&parsed));
        }
        Ok(parsed)
    }

    type Sub = InspectByteReader;
    type MsbArray<const N: usize> = InspectBitReader<OwnedMsbBitReader<[u8; N]>>;
    type LsbArray<const N: usize> = InspectBitReader<OwnedLsbBitReader<[u8; N]>>;
    type MsbPrefix<'a> = Self::MsbSlice;
    type MsbSlice = InspectBitReader<OwnedMsbBitReader<Bytes>>;
    type RbspSlice = InspectBitReader<OwnedRbspBitReader<Bytes>>;

    #[inline]
    fn remaining(&self) -> usize {
        self.limit.saturating_sub(self.pos)
    }

    #[inline]
    fn peek_at(&self, offset: usize, dst: &mut [u8]) -> usize {
        let bytes = &self.root[self.pos..self.limit];
        let Some(suffix) = bytes.get(offset..) else {
            return 0;
        };
        let n = suffix.len().min(dst.len());
        dst[..n].copy_from_slice(&suffix[..n]);
        n
    }

    fn u8(&mut self, field: FieldSpec) -> WireCodecResult<u8> {
        self.read_fixed(
            field,
            None,
            1,
            BitCoding::BytesBe(1),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| s[0],
        )
    }

    fn u8_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u8> {
        self.read_fixed(
            field,
            Some(index),
            1,
            BitCoding::BytesBe(1),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| s[0],
        )
    }

    fn i8(&mut self, field: FieldSpec) -> WireCodecResult<i8> {
        self.read_fixed(
            field,
            None,
            1,
            BitCoding::SignedBits(8),
            |v| SyntaxValue::Int(i64::from(v)),
            |s| s[0] as i8,
        )
    }

    fn u16_be(&mut self, field: FieldSpec) -> WireCodecResult<u16> {
        self.read_fixed(
            field,
            None,
            2,
            BitCoding::BytesBe(2),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| u16::from_be_bytes([s[0], s[1]]),
        )
    }

    fn u16_be_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u16> {
        self.read_fixed(
            field,
            Some(index),
            2,
            BitCoding::BytesBe(2),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| u16::from_be_bytes([s[0], s[1]]),
        )
    }

    fn u16_le(&mut self, field: FieldSpec) -> WireCodecResult<u16> {
        self.read_fixed(
            field,
            None,
            2,
            BitCoding::BytesLe(2),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| u16::from_le_bytes([s[0], s[1]]),
        )
    }

    fn u16_le_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u16> {
        self.read_fixed(
            field,
            Some(index),
            2,
            BitCoding::BytesLe(2),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| u16::from_le_bytes([s[0], s[1]]),
        )
    }

    fn i16_be(&mut self, field: FieldSpec) -> WireCodecResult<i16> {
        self.read_fixed(
            field,
            None,
            2,
            BitCoding::SignedBits(16),
            |v| SyntaxValue::Int(i64::from(v)),
            |s| i16::from_be_bytes([s[0], s[1]]),
        )
    }

    fn i16_le(&mut self, field: FieldSpec) -> WireCodecResult<i16> {
        self.read_fixed(
            field,
            None,
            2,
            BitCoding::SignedBits(16),
            |v| SyntaxValue::Int(i64::from(v)),
            |s| i16::from_le_bytes([s[0], s[1]]),
        )
    }

    fn u24_be(&mut self, field: FieldSpec) -> WireCodecResult<u32> {
        self.read_fixed(
            field,
            None,
            3,
            BitCoding::BytesBe(3),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| ((s[0] as u32) << 16) | ((s[1] as u32) << 8) | (s[2] as u32),
        )
    }

    fn u24_le(&mut self, field: FieldSpec) -> WireCodecResult<u32> {
        self.read_fixed(
            field,
            None,
            3,
            BitCoding::BytesLe(3),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| (s[0] as u32) | ((s[1] as u32) << 8) | ((s[2] as u32) << 16),
        )
    }

    fn u24_le_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u32> {
        self.read_fixed(
            field,
            Some(index),
            3,
            BitCoding::BytesLe(3),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| (s[0] as u32) | ((s[1] as u32) << 8) | ((s[2] as u32) << 16),
        )
    }

    fn i24_be(&mut self, field: FieldSpec) -> WireCodecResult<i32> {
        self.read_fixed(
            field,
            None,
            3,
            BitCoding::SignedBits(24),
            |v| SyntaxValue::Int(i64::from(v)),
            |s| {
                let raw = ((s[0] as u32) << 16) | ((s[1] as u32) << 8) | (s[2] as u32);
                ((raw << 8) as i32) >> 8
            },
        )
    }

    fn u32_be(&mut self, field: FieldSpec) -> WireCodecResult<u32> {
        self.read_fixed(
            field,
            None,
            4,
            BitCoding::BytesBe(4),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]),
        )
    }

    fn u32_be_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u32> {
        self.read_fixed(
            field,
            Some(index),
            4,
            BitCoding::BytesBe(4),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]),
        )
    }

    fn i32_be(&mut self, field: FieldSpec) -> WireCodecResult<i32> {
        self.read_fixed(
            field,
            None,
            4,
            BitCoding::SignedBits(32),
            |v| SyntaxValue::Int(i64::from(v)),
            |s| i32::from_be_bytes([s[0], s[1], s[2], s[3]]),
        )
    }

    fn i32_be_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<i32> {
        self.read_fixed(
            field,
            Some(index),
            4,
            BitCoding::SignedBits(32),
            |v| SyntaxValue::Int(i64::from(v)),
            |s| i32::from_be_bytes([s[0], s[1], s[2], s[3]]),
        )
    }

    fn u32_le(&mut self, field: FieldSpec) -> WireCodecResult<u32> {
        self.read_fixed(
            field,
            None,
            4,
            BitCoding::BytesLe(4),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]),
        )
    }

    fn u32_le_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u32> {
        self.read_fixed(
            field,
            Some(index),
            4,
            BitCoding::BytesLe(4),
            |v| SyntaxValue::UInt(u64::from(v)),
            |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]),
        )
    }

    fn u64_be(&mut self, field: FieldSpec) -> WireCodecResult<u64> {
        self.read_fixed(
            field,
            None,
            8,
            BitCoding::BytesBe(8),
            SyntaxValue::UInt,
            |s| u64::from_be_bytes(s.try_into().unwrap()),
        )
    }

    fn u64_be_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u64> {
        self.read_fixed(
            field,
            Some(index),
            8,
            BitCoding::BytesBe(8),
            SyntaxValue::UInt,
            |s| u64::from_be_bytes(s.try_into().unwrap()),
        )
    }

    fn i64_be(&mut self, field: FieldSpec) -> WireCodecResult<i64> {
        self.read_fixed(
            field,
            None,
            8,
            BitCoding::SignedBits(64),
            SyntaxValue::Int,
            |s| i64::from_be_bytes(s.try_into().unwrap()),
        )
    }

    fn u64_le(&mut self, field: FieldSpec) -> WireCodecResult<u64> {
        self.read_fixed(
            field,
            None,
            8,
            BitCoding::BytesLe(8),
            SyntaxValue::UInt,
            |s| u64::from_le_bytes(s.try_into().unwrap()),
        )
    }

    fn f64_be(&mut self, field: FieldSpec) -> WireCodecResult<f64> {
        self.read_fixed(
            field,
            None,
            8,
            BitCoding::BytesBe(8),
            SyntaxValue::Float,
            |s| f64::from_be_bytes(s.try_into().unwrap()),
        )
    }

    fn uleb128_bounded(&mut self, field: FieldSpec, max_bytes: usize) -> WireCodecResult<u64> {
        self.try_map_uleb128_bounded(field, max_bytes, Ok)
    }

    fn try_map_uleb128_bounded<T, E, F>(
        &mut self,
        field: FieldSpec,
        max_bytes: usize,
        map: F,
    ) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u64) -> Result<T, E>,
    {
        self.read_mapped_varint(
            field,
            BitCoding::Leb128,
            |r| r.read_uleb128_bounded(max_bytes),
            map,
        )
    }

    fn quic_varint(&mut self, field: FieldSpec) -> WireCodecResult<u64> {
        self.try_map_quic_varint(field, Ok)
    }

    fn vi64(&mut self, field: FieldSpec) -> WireCodecResult<u64> {
        self.try_map_vi64(field, Ok)
    }

    fn try_map_vi64<T, E, F>(&mut self, field: FieldSpec, map: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u64) -> Result<T, E>,
    {
        self.read_mapped_varint(field, BitCoding::Vi64, |r| r.read_vi64(), map)
    }

    fn try_map_quic_varint<T, E, F>(&mut self, field: FieldSpec, map: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u64) -> Result<T, E>,
    {
        self.read_mapped_varint(field, BitCoding::QuicVarInt, |r| r.read_quic_varint(), map)
    }

    fn array<const N: usize>(&mut self, field: FieldSpec) -> WireCodecResult<[u8; N]> {
        let range = self.read_blob(field, None, N, None)?;
        let mut out = [0u8; N];
        out.copy_from_slice(&self.root[range]);
        Ok(out)
    }

    fn bytes(&mut self, field: FieldSpec, len: usize) -> WireCodecResult<Bytes> {
        let range = self.read_blob(field, None, len, None)?;
        Ok(self.root.slice(range))
    }

    fn bytes_indexed(
        &mut self,
        field: FieldSpec,
        index: u32,
        len: usize,
    ) -> WireCodecResult<Bytes> {
        let range = self.read_blob(field, Some(index), len, None)?;
        Ok(self.root.slice(range))
    }

    fn take_partition(
        &mut self,
        field: FieldSpec,
        index: Option<u32>,
        len: usize,
    ) -> WireCodecResult<(Bytes, crate::ArithmeticTrace)> {
        let range = self.read_blob(field, index, len, None)?;
        let trace = if self.silent || self.builder.output_omitted() {
            crate::ArithmeticTrace::default()
        } else {
            crate::ArithmeticTrace::new(
                &self.options,
                self.builder.last_id(),
                range.start,
                len,
                self.root.len(),
            )
        };
        Ok((self.root.slice(range), trace))
    }

    fn finish_partition(&mut self, trace: crate::ArithmeticTrace) {
        if !trace.belongs_to(&self.options) {
            self.builder.push_diagnostic(
                crate::NodeId(0),
                BitSpan::empty(BitPos::from_byte(self.pos), BitOrder::Msb0),
                "arithmetic partition belongs to another input".into(),
            );
            return;
        }
        if let Some((parent, start, tree)) = trace.finish(self.builder.node_count()) {
            self.builder.mount_partition(parent, start, tree);
        }
    }

    fn remaining_bytes(&mut self, field: FieldSpec) -> Bytes {
        let start = self.pos;
        self.pos = self.limit;
        self.record_blob(field, None, start, None);
        self.root.slice(start..self.pos)
    }

    fn advance(&mut self, field: FieldSpec, len: usize) -> WireCodecResult<()> {
        self.read_blob(field, None, len, Some(Cow::Borrowed("padding/skipped")))?;
        Ok(())
    }

    fn try_map_u8<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u8) -> Result<T, E>,
    {
        self.read_mapped(field, BitCoding::BytesBe(1), |bytes, _| {
            let raw = u8::from_be_bytes(bytes);
            (SyntaxValue::UInt(u64::from(raw)), f(raw))
        })
    }

    fn try_map_u16_be<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u16) -> Result<T, E>,
    {
        self.read_mapped(field, BitCoding::BytesBe(2), |bytes, _| {
            let raw = u16::from_be_bytes(bytes);
            (SyntaxValue::UInt(u64::from(raw)), f(raw))
        })
    }

    fn try_map_u16_le<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u16) -> Result<T, E>,
    {
        self.read_mapped(field, BitCoding::BytesLe(2), |bytes, _| {
            let raw = u16::from_le_bytes(bytes);
            (SyntaxValue::UInt(u64::from(raw)), f(raw))
        })
    }

    fn try_map_i16_be<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i16) -> Result<T, E>,
    {
        self.read_mapped(field, BitCoding::SignedBits(16), |bytes, _| {
            let raw = i16::from_be_bytes(bytes);
            (SyntaxValue::Int(i64::from(raw)), f(raw))
        })
    }

    fn try_map_i32_be<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i32) -> Result<T, E>,
    {
        self.read_mapped(field, BitCoding::SignedBits(32), |bytes, _| {
            let raw = i32::from_be_bytes(bytes);
            (SyntaxValue::Int(i64::from(raw)), f(raw))
        })
    }

    fn try_map_i16_le<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i16) -> Result<T, E>,
    {
        self.read_mapped(field, BitCoding::SignedBits(16), |bytes, _| {
            let raw = i16::from_le_bytes(bytes);
            (SyntaxValue::Int(i64::from(raw)), f(raw))
        })
    }

    fn try_map_u32_be<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u32) -> Result<T, E>,
    {
        self.read_mapped(field, BitCoding::BytesBe(4), |bytes, _| {
            let raw = u32::from_be_bytes(bytes);
            (SyntaxValue::UInt(u64::from(raw)), f(raw))
        })
    }

    fn try_map_u32_le<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u32) -> Result<T, E>,
    {
        self.read_mapped(field, BitCoding::BytesLe(4), |bytes, _| {
            let raw = u32::from_le_bytes(bytes);
            (SyntaxValue::UInt(u64::from(raw)), f(raw))
        })
    }

    fn try_map_array<const N: usize, T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce([u8; N]) -> Result<T, E>,
    {
        self.read_mapped(field, BitCoding::Blob, |bytes, start| {
            let raw = SyntaxValue::BytesRange {
                start: start as u32,
                len: N as u32,
            };
            (raw, f(bytes))
        })
    }

    fn field_error<E: fmt::Display>(&mut self, field: FieldSpec, error: E) -> E {
        if !self.silent && !self.builder.output_omitted() {
            self.builder.invalidate_field(field, error.to_string());
        }
        error
    }

    fn field_error_at<E: fmt::Display>(&mut self, field: FieldSpec, start: BitPos, error: E) -> E {
        if !self.silent && !self.builder.output_omitted() {
            self.builder
                .invalidate_field_at(field, start, &error, |coding| {
                    !matches!(coding, BitCoding::Group | BitCoding::Computed)
                });
        }
        error
    }

    fn try_map_bytes<T, E, F>(&mut self, field: FieldSpec, len: usize, map: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(Bytes) -> Result<T, E>,
    {
        let start = self.slice_raw(field.descriptor(), None, BitCoding::Blob, len)?;
        self.logical_bits += (len * 8) as u32;
        let span = BitSpan::from_byte_range(start, self.pos);
        let raw = SyntaxValue::BytesRange {
            start: start as u32,
            len: len as u32,
        };
        let result = map(self.root.slice(start..self.pos));
        if self.silent {
            return result;
        }
        self.builder
            .push_mapped(field, span, BitCoding::Blob, raw, result)
    }

    fn text<T: crate::TextInspect>(&mut self, field: FieldSpec, len: usize) -> Result<T, T::Error>
    where
        T::Error: From<WireCodecError>,
    {
        let start = self.slice_raw(field.descriptor(), None, BitCoding::Text, len)?;
        self.logical_bits += (len * 8) as u32;
        if self.silent {
            let text = std::str::from_utf8(&self.root[start..self.pos])
                .map_err(WireCodecError::InvalidUtf8)?;
            return T::parse_text(text);
        }
        let span = BitSpan::from_byte_range(start, self.pos);
        let raw = SyntaxValue::BytesRange {
            start: start as u32,
            len: len as u32,
        };
        let (parsed, tree) = match std::str::from_utf8(&self.root[start..self.pos]) {
            Ok(text) => {
                let report = T::inspect_text(text);
                (report.parsed, Some(report.tree))
            }
            Err(error) => (Err(WireCodecError::InvalidUtf8(error).into()), None),
        };
        let status = if parsed.is_ok() {
            NodeStatus::Ok
        } else {
            NodeStatus::Invalid
        };
        let id = self.builder.push_node(
            field.descriptor(),
            None,
            span,
            BitCoding::Text,
            raw,
            None,
            status,
        );
        if let Some(tree) = tree {
            self.builder
                .mount_at_node(id, start as u32, self.pos as u32, tree);
        } else if let Err(error) = &parsed {
            self.builder.push_diagnostic(id, span, error.to_string());
        }
        parsed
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

    fn delegated_text<T: AsRef<str>, U, E: fmt::Display>(
        &mut self,
        source: crate::ScopeSpec,
        index: u32,
        field: FieldSpec,
        read: impl FnOnce(&mut Self) -> Result<T, E>,
        apply: impl FnOnce(&mut Self, T) -> Result<U, E>,
        selected: impl FnOnce(&U) -> bool,
    ) -> Result<U, E> {
        if self.silent || self.builder.output_omitted() {
            let token = read(self)?;
            return apply(self, token);
        }
        // Keep the handle local. A later read may have the same spelling,
        // descriptor or byte offset in a different arena.
        let id = self.builder.next_node_id();
        let token = self.scope_indexed(source, index, read)?;
        let key = if !self.builder.output_omitted()
            && let Some(table) = field.descriptor().semantics.values
            && let Some(row) = table.lookup_text(token.as_ref())
            && let crate::ValueKey::Text(key) = row.key
        {
            Some(key)
        } else {
            None
        };
        let result = apply(self, token)?;
        if !self.builder.output_omitted() && selected(&result) {
            self.builder.bind_delegated_text(id, field, key);
        }
        Ok(result)
    }

    fn packed_u4_table<E, F>(
        &mut self,
        field: FieldSpec,
        padding: FieldSpec,
        count: u32,
        check_padding: F,
    ) -> Result<Vec<u16>, E>
    where
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u8) -> Result<(), E>,
    {
        let len = count as usize;
        let start = self.slice_raw(field.descriptor(), None, BitCoding::Blob, len.div_ceil(2))?;
        self.logical_bits = self
            .logical_bits
            .saturating_add(count.div_ceil(2).saturating_mul(8));
        let bytes = &self.root[start..self.pos];
        let (values, pad) = super::super::unpack_u4(bytes, len);
        let checked = pad.map_or(Ok(()), check_padding);
        if self.silent || len == 0 {
            return checked.map(|()| values);
        }
        let window = Self::select_window(&self.options, start, self.pos, len, |byte| {
            Some((byte - start) * 2)
        })
        .unwrap_or(crate::TableWindow::new(0, len));
        let pos = |i: usize| BitPos::new((start + i / 2) as u32, (i % 2 * 4) as u8);
        let span = |lo: usize, hi: usize| BitSpan {
            start: pos(lo),
            end: pos(hi),
            bit_order: BitOrder::Msb0,
            effective_bits: ((hi - lo) as u32).saturating_mul(4),
        };
        let (lo, hi) = if window.is_empty() {
            (0, 0)
        } else {
            (window.start, window.end)
        };
        if lo > 0 {
            self.push_omitted_range(field.descriptor(), 0, lo, count, span(0, lo));
        }
        for (i, &value) in values.iter().enumerate().take(hi).skip(lo) {
            if self.builder.output_omitted() {
                break;
            }
            self.builder.push_node(
                field.descriptor(),
                Some(i as u32),
                span(i, i + 1),
                BitCoding::Bits(4),
                SyntaxValue::UInt(value.into()),
                None,
                NodeStatus::Ok,
            );
        }
        if hi < len {
            self.push_omitted_range(field.descriptor(), hi, len, count, span(hi, len));
        }
        if let Some(pad) = pad {
            self.builder.push_mapped(
                padding,
                span(len, len + 1),
                BitCoding::Bits(4),
                SyntaxValue::UInt(pad.into()),
                checked,
            )?;
        }
        Ok(values)
    }

    fn table_entries_with_previous<Sc, T, E, F>(
        &mut self,
        entry_target: Sc,
        count: usize,
        decode_entry: F,
    ) -> Result<Vec<T>, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: Fn(&mut Self, u32, Option<&T>) -> Result<T, E>,
    {
        if count == 0 {
            return Ok(Vec::new());
        }
        let window = if self.silent {
            None
        } else {
            self.resolve_table_window(count, &decode_entry)
        };
        let mut out = Vec::with_capacity(count.min(self.remaining()));
        let Some(window) = window else {
            for idx in 0..count {
                out.push(decode_entry(self, idx as u32, out.last())?);
            }
            return Ok(out);
        };
        let desc = entry_target.scope_descriptor();
        let total = u32::try_from(count).unwrap_or(u32::MAX);
        if window.is_empty() {
            self.decode_silent_table_range(desc, 0, count, total, &mut out, &decode_entry)?;
            return Ok(out);
        }
        if window.start > 0 {
            self.decode_silent_table_range(desc, 0, window.start, total, &mut out, &decode_entry)?;
        }
        for idx in window.start..window.end {
            out.push(decode_entry(self, idx as u32, out.last())?);
        }
        if window.end < count {
            self.decode_silent_table_range(
                desc,
                window.end,
                count,
                total,
                &mut out,
                &decode_entry,
            )?;
        }
        Ok(out)
    }

    fn try_length_prefixed<Sc, T, E, F>(
        &mut self,
        field: FieldSpec,
        prefix: LengthPrefix,
        scope: Sc,
        validate: impl FnOnce(usize) -> Result<(), E>,
        f: F,
    ) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut Self::Sub) -> Result<T, E>,
    {
        self.read_length_prefixed(field, prefix, validate, |c, len| {
            let mut consumed = None;
            let result = c.sub_bytes(scope, len, |child| {
                let result = f(child);
                consumed = Some(len - child.remaining());
                result
            });
            (result, consumed)
        })
    }

    fn length_prefixed_bytes(
        &mut self,
        field: FieldSpec,
        prefix: LengthPrefix,
        payload: FieldSpec,
    ) -> WireCodecResult<Bytes> {
        self.read_length_prefixed(
            field,
            prefix,
            |_| Ok(()),
            |c, len| {
                let result = c.bytes(payload, len);
                let consumed = result.as_ref().ok().map(Bytes::len);
                (result, consumed)
            },
        )
    }

    fn sub_bytes_with_raw<Sc, T, E, F>(
        &mut self,
        scope: Sc,
        byte_len: usize,
        f: F,
    ) -> Result<(Bytes, T), E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut Self::Sub) -> Result<T, E>,
    {
        self.sub_bytes(scope, byte_len, |child| {
            let raw = child.root.slice(child.pos..child.limit);
            Ok((raw, f(child)?))
        })
    }

    fn sub_bytes<Sc, T, E, F>(&mut self, scope: Sc, byte_len: usize, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut InspectByteReader) -> Result<T, E>,
    {
        let desc = scope.scope_descriptor();
        let start_byte = match self.slice_raw(desc, None, BitCoding::Group, byte_len) {
            Ok(s) => s,
            Err(e) => return Err(E::from(e)),
        };
        let end_byte = start_byte + byte_len;
        if self.silent {
            let mut child = InspectByteReader {
                root: self.root.clone(),
                pos: start_byte,
                limit: end_byte,
                logical_bits: 0,
                builder: SyntaxTreeBuilder::default(),
                options: Arc::clone(&self.options),
                silent: true,
            };
            let res = f(&mut child);
            let unread_bytes = end_byte.saturating_sub(child.pos);
            let full_slice_logical_bits = child.logical_bits + (unread_bytes * 8) as u32;
            self.logical_bits += full_slice_logical_bits;
            return res;
        }
        let scope_id =
            self.builder
                .enter_scope(desc, None, BitPos::from_byte(start_byte), BitOrder::Msb0);
        let diags_before = self.builder.diagnostics_len();

        let mut child = InspectByteReader {
            root: self.root.clone(),
            pos: start_byte,
            limit: end_byte,
            logical_bits: 0,
            builder: std::mem::take(&mut self.builder),
            options: Arc::clone(&self.options),
            silent: false,
        };
        let res = f(&mut child);
        self.builder = child.builder;
        let escapes = self.builder.ebsp_escapes();
        let unread_escapes = escapes
            .partition_point(|&b| (b as usize) < end_byte)
            .saturating_sub(escapes.partition_point(|&b| (b as usize) < child.pos));
        let unread_bytes = end_byte
            .saturating_sub(child.pos)
            .saturating_sub(unread_escapes);
        let full_slice_logical_bits = child.logical_bits + (unread_bytes * 8) as u32;
        self.logical_bits += full_slice_logical_bits;
        let (scope_end, eff) = if res.is_ok() {
            self.builder.record_unread_tail(
                scope_id,
                BitPos::from_byte(child.pos),
                BitPos::from_byte(end_byte),
            );
            (BitPos::from_byte(end_byte), full_slice_logical_bits)
        } else {
            (BitPos::from_byte(child.pos), child.logical_bits)
        };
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

    fn msb_fields<const N: usize, Sc, T, E, F>(&mut self, scope: Sc, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut InspectBitReader<OwnedMsbBitReader<[u8; N]>>) -> Result<T, E>,
    {
        self.run_bit_subscope(
            scope.scope_descriptor(),
            BitExtent::Fixed(N),
            |this, start| {
                let mut arr = [0u8; N];
                arr.copy_from_slice(&this.root[start..start + N]);
                OwnedMsbBitReader::new(arr)
            },
            f,
        )
    }

    fn lsb_fields<const N: usize, Sc, T, E, F>(&mut self, scope: Sc, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut InspectBitReader<OwnedLsbBitReader<[u8; N]>>) -> Result<T, E>,
    {
        self.run_bit_subscope(
            scope.scope_descriptor(),
            BitExtent::Fixed(N),
            |this, start| {
                let mut arr = [0u8; N];
                arr.copy_from_slice(&this.root[start..start + N]);
                OwnedLsbBitReader::new(arr)
            },
            f,
        )
    }

    fn msb_prefix<const N: usize, Sc, T, E, F>(&mut self, scope: Sc, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: for<'a> FnOnce(&mut Self::MsbPrefix<'a>) -> Result<T, E>,
    {
        let len = self.remaining().min(N);
        self.run_bit_subscope(
            scope.scope_descriptor(),
            BitExtent::Prefix,
            |this, start| OwnedMsbBitReader::new(this.root.slice(start..start + len)),
            f,
        )
    }

    fn msb_bits<Sc, T, E, F>(&mut self, scope: Sc, byte_len: usize, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut InspectBitReader<OwnedMsbBitReader<Bytes>>) -> Result<T, E>,
    {
        self.run_bit_subscope(
            scope.scope_descriptor(),
            BitExtent::Fixed(byte_len),
            |this, start| OwnedMsbBitReader::new(this.root.slice(start..start + byte_len)),
            f,
        )
    }

    fn rbsp_bits<Sc, T, E, F>(&mut self, scope: Sc, byte_len: usize, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut InspectBitReader<OwnedRbspBitReader<Bytes>>) -> Result<T, E>,
    {
        self.run_bit_subscope(
            scope.scope_descriptor(),
            BitExtent::Fixed(byte_len),
            |this, start| OwnedRbspBitReader::new_traced(this.root.slice(start..start + byte_len)),
            f,
        )
    }

    #[inline]
    fn current_byte_offset(&self) -> usize {
        self.pos
    }

    fn mount_subtree_with(&mut self, base_byte_offset: u32, build: impl FnOnce() -> SyntaxTree) {
        if !self.silent && !self.builder.output_omitted() {
            self.mount_subtree_here(base_byte_offset, build());
        }
    }

    fn mount_subtree_here(&mut self, base_byte_offset: u32, subtree: SyntaxTree) {
        if self.silent {
            return;
        }
        let newly_inserted = self.builder.mount_at_current_scope(
            base_byte_offset,
            u32::try_from(self.pos).unwrap_or(u32::MAX),
            subtree,
        );
        self.logical_bits = self
            .logical_bits
            .saturating_sub(newly_inserted.saturating_mul(8));
    }

    fn inspect_last_bytes(&mut self, field: FieldSpec, build: impl FnOnce() -> SyntaxTree) {
        if !self.silent {
            let inserted = self.builder.inspect_last_bytes(field, build);
            self.logical_bits = self.logical_bits.saturating_sub(inserted.saturating_mul(8));
        }
    }

    fn attach_decoded_to_last(&mut self, label: &'static str, bytes: Bytes, tree: SyntaxTree) {
        if self.silent {
            return;
        }
        self.builder.attach_to_last_node(label, bytes, tree);
    }

    fn annotate_field<F>(&mut self, field: FieldSpec, f: F)
    where
        F: FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    {
        if self.silent {
            return;
        }
        self.builder.annotate_field(field, f);
    }

    fn label_scope<F>(&mut self, label: F)
    where
        F: FnOnce() -> Cow<'static, str>,
    {
        if self.silent {
            return;
        }
        self.builder.label_scope(label);
    }

    fn computed<F>(&mut self, spec: ComputedSpec, f: F)
    where
        F: FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    {
        if self.silent {
            return;
        }
        let pos = BitPos::from_byte(self.pos);
        let (value, meaning) = f();
        self.builder.push_node(
            spec.descriptor(),
            None,
            BitSpan::empty(pos, BitOrder::Msb0),
            BitCoding::Computed,
            value,
            meaning,
            NodeStatus::Ok,
        );
    }
}
