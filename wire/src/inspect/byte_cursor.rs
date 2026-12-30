//! Byte cursor contract shared by production decoders and traced inspection.
mod plain;
mod traced;

use std::{borrow::Cow, fmt};

use bytes::Bytes;

use crate::{
    errors::{WireCodecError, WireCodecResult},
    inspect::{
        bit_cursor::{BitCursor, RbspByteCursor},
        tree::{
            BitPos, ComputedSpec, FieldSpec, InspectLabel, ScopeTarget, SyntaxTree, SyntaxValue,
        },
    },
};

pub use traced::InspectByteReader;

/// Unsigned payload size in bytes, excluding the prefix itself.
/// The enclosing syntax chooses which encodings are legal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LengthPrefix {
    U8,
    U16Be,
    U24Be,
    U32Be,
}

impl LengthPrefix {
    #[inline]
    fn read<E: From<WireCodecError> + fmt::Display>(
        self,
        c: &mut (impl ByteCursor + ?Sized),
        field: FieldSpec,
        validate: impl FnOnce(usize) -> Result<(), E>,
    ) -> Result<usize, E> {
        let len = match self {
            Self::U8 => usize::from(c.u8(field)?),
            Self::U16Be => usize::from(c.u16_be(field)?),
            Self::U24Be => c.u24_be(field)? as usize,
            Self::U32Be => c.u32_be(field)? as usize,
        };
        validate(len).map_err(|error| c.field_error(field, error))?;
        Ok(len)
    }
}

fn unpack_u4(bytes: &[u8], count: usize) -> (Vec<u16>, Option<u8>) {
    let mut values = Vec::with_capacity(count);
    for &byte in bytes {
        values.push(u16::from(byte >> 4));
        if values.len() == count {
            return (values, Some(byte & 0xf));
        }
        values.push(u16::from(byte & 0xf));
    }
    (values, None)
}

/// Zero-overhead byte-level cursor contract accepting ONLY compile-time [`FieldSpec`],
/// [`ScopeTarget`], and [`ComputedSpec`] handles declared via `#[derive(WireSchema)]`.
pub trait ByteCursor {
    const TRACING: bool = false;

    /// Read shared members once when their discriminator may arrive last.
    /// On success, select the declaring fields from the parsed variant. Pairs
    /// identify the original and selected handles of the same wire member.
    /// Only this read's nodes are eligible, with their values (including
    /// redaction), spans, and children intact. Plain cursors skip selection.
    #[inline]
    fn select_fields<T, E>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, E>,
        _select: impl FnOnce(&T) -> &'static [(FieldSpec, FieldSpec)],
    ) -> Result<T, E> {
        read(self)
    }

    type Sub: ByteCursor;
    type MsbArray<const N: usize>: BitCursor;
    type LsbArray<const N: usize>: BitCursor;
    type MsbPrefix<'a>: BitCursor;
    type MsbSlice: BitCursor;
    type RbspSlice: RbspByteCursor;

    fn remaining(&self) -> usize;

    #[inline]
    fn has_remaining(&self) -> bool {
        self.remaining() > 0
    }

    /// Copy lookahead bytes at a relative offset without consuming or tracing them.
    /// Stop at the current cursor's boundary, leaving the rest of `dst` untouched.
    fn peek_at(&self, offset: usize, dst: &mut [u8]) -> usize;

    /// Non-destructively copy up to `dst.len().min(self.remaining())` lookahead bytes into `dst`.
    #[inline]
    fn peek_up_to(&self, dst: &mut [u8]) -> usize {
        self.peek_at(0, dst)
    }

    /// Non-destructively copy up to `dst.len().min(self.remaining())` trailing bytes into `dst`.
    #[inline]
    fn peek_tail(&self, dst: &mut [u8]) -> usize {
        self.peek_at(self.remaining().saturating_sub(dst.len()), dst)
    }

    fn u8(&mut self, field: FieldSpec) -> WireCodecResult<u8>;
    fn u8_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u8>;
    fn i8(&mut self, field: FieldSpec) -> WireCodecResult<i8>;
    fn u16_be(&mut self, field: FieldSpec) -> WireCodecResult<u16>;
    fn u16_be_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u16>;
    fn u16_le(&mut self, field: FieldSpec) -> WireCodecResult<u16>;
    fn u16_le_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u16>;
    fn i16_be(&mut self, field: FieldSpec) -> WireCodecResult<i16>;
    fn i16_le(&mut self, field: FieldSpec) -> WireCodecResult<i16>;
    fn u24_be(&mut self, field: FieldSpec) -> WireCodecResult<u32>;
    fn u24_le(&mut self, field: FieldSpec) -> WireCodecResult<u32>;
    fn u24_le_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u32>;
    fn i24_be(&mut self, field: FieldSpec) -> WireCodecResult<i32>;
    fn u32_be(&mut self, field: FieldSpec) -> WireCodecResult<u32>;
    fn u32_be_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u32>;
    fn i32_be(&mut self, field: FieldSpec) -> WireCodecResult<i32>;
    fn i32_be_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<i32>;
    fn u32_le(&mut self, field: FieldSpec) -> WireCodecResult<u32>;
    fn u32_le_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u32>;
    fn u64_be(&mut self, field: FieldSpec) -> WireCodecResult<u64>;
    fn u64_be_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u64>;
    fn i64_be(&mut self, field: FieldSpec) -> WireCodecResult<i64>;
    fn u64_le(&mut self, field: FieldSpec) -> WireCodecResult<u64>;
    fn f64_be(&mut self, field: FieldSpec) -> WireCodecResult<f64>;
    fn uleb128(&mut self, field: FieldSpec) -> WireCodecResult<u64> {
        self.uleb128_bounded(field, 10)
    }
    fn uleb128_bounded(&mut self, field: FieldSpec, max_bytes: usize) -> WireCodecResult<u64>;
    fn quic_varint(&mut self, field: FieldSpec) -> WireCodecResult<u64>;
    fn vi64(&mut self, field: FieldSpec) -> WireCodecResult<u64>;

    /// Keep the encoded value and field span when a narrower domain rejects it.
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
        map(self.uleb128_bounded(field, max_bytes)?)
    }

    fn try_map_vi64<T, E, F>(&mut self, field: FieldSpec, map: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u64) -> Result<T, E>,
    {
        map(self.vi64(field)?)
    }

    fn try_map_quic_varint<T, E, F>(&mut self, field: FieldSpec, map: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u64) -> Result<T, E>,
    {
        map(self.quic_varint(field)?)
    }

    fn array<const N: usize>(&mut self, field: FieldSpec) -> WireCodecResult<[u8; N]>;
    fn bytes(&mut self, field: FieldSpec, len: usize) -> WireCodecResult<Bytes>;
    fn bytes_indexed(&mut self, field: FieldSpec, index: u32, len: usize)
    -> WireCodecResult<Bytes>;
    fn remaining_bytes(&mut self, field: FieldSpec) -> Bytes;

    /// Take a bounded arithmetic-coded partition. The byte field is committed
    /// exactly once, before the codec starts reading its symbols.
    fn take_partition(
        &mut self,
        field: FieldSpec,
        index: Option<u32>,
        len: usize,
    ) -> WireCodecResult<(Bytes, crate::ArithmeticTrace)> {
        let bytes = match index {
            Some(i) => self.bytes_indexed(field, i, len)?,
            None => self.bytes(field, len)?,
        };
        Ok((bytes, crate::ArithmeticTrace::default()))
    }

    /// Attach symbols to the original field, even after intervening reads or
    /// another partition. Must be called on failure as well as success.
    fn finish_partition(&mut self, _trace: crate::ArithmeticTrace) {}

    fn advance(&mut self, field: FieldSpec, len: usize) -> WireCodecResult<()>;

    fn try_map_u8<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u8) -> Result<T, E>;

    fn try_map_u16_be<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u16) -> Result<T, E>;

    fn try_map_u16_le<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u16) -> Result<T, E>;

    fn try_map_i16_be<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i16) -> Result<T, E>;

    fn try_map_i32_be<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i32) -> Result<T, E>;

    fn try_map_i16_le<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i16) -> Result<T, E>;

    fn try_map_u32_be<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u32) -> Result<T, E>;

    fn try_map_u32_le<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u32) -> Result<T, E>;

    fn try_map_array<const N: usize, T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce([u8; N]) -> Result<T, E>;

    /// Pin a semantic error to the latest matching field in the current scope.
    /// This preserves the original value and cursor position, as in [BitCursor::field_error].
    #[inline(always)]
    fn field_error<E: fmt::Display>(&mut self, _field: FieldSpec, error: E) -> E {
        error
    }

    /// Pin a deferred error to an exact descendant, even after its scope has
    /// closed. The physical bit position is relative to the inspection root.
    /// The caller still returns the same error if the field was not recorded.
    #[inline(always)]
    fn field_error_at<E: fmt::Display>(
        &mut self,
        _field: FieldSpec,
        _start: BitPos,
        error: E,
    ) -> E {
        error
    }

    /// Decode a variable-length field, keeping its raw byte range on validation
    /// failure. A short read consumes nothing and never calls the mapper.
    #[inline]
    fn try_map_bytes<T, E, F>(&mut self, field: FieldSpec, len: usize, map: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(Bytes) -> Result<T, E>,
    {
        map(self.bytes(field, len)?)
    }

    /// Decode one bounded UTF-8 field with its own text grammar. The raw field
    /// owns the byte range and every child keeps the original byte coordinates.
    fn text<T: crate::TextInspect>(&mut self, field: FieldSpec, len: usize) -> Result<T, T::Error>
    where
        T::Error: From<WireCodecError>,
    {
        let bytes = self.bytes(field, len)?;
        T::parse_text(std::str::from_utf8(&bytes).map_err(WireCodecError::InvalidUtf8)?)
    }

    fn scope<Sc, T, E, F>(&mut self, scope: Sc, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>;

    fn scope_indexed<Sc, T, E, F>(&mut self, scope: Sc, index: u32, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>;

    /// Read one delegated string argument, then let its owner consume it and
    /// finish dispatch. Only the selected result gives the argument a role.
    /// The argument index belongs to the source grammar. Its group spans the
    /// read alone, including the original children, never the later dispatch.
    /// Only a registered text key may be copied to the group. Use this for
    /// public tokens, never for fields protected by the source grammar.
    /// Plain cursors run only `read` and `apply`, each exactly once.
    #[inline]
    fn delegated_text<T: AsRef<str>, U, E: fmt::Display>(
        &mut self,
        _source: crate::ScopeSpec,
        _index: u32,
        _field: FieldSpec,
        read: impl FnOnce(&mut Self) -> Result<T, E>,
        apply: impl FnOnce(&mut Self, T) -> Result<U, E>,
        _selected: impl FnOnce(&U) -> bool,
    ) -> Result<U, E> {
        let token = read(self)?;
        apply(self, token)
    }

    /// Read high-nibble-first packed values, with a trailing padding nibble for odd counts.
    /// Table windows, spans and indices refer to individual four-bit values.
    /// The format checks the low nibble only when it is padding, regardless of the table window.
    fn packed_u4_table<E, F>(
        &mut self,
        field: FieldSpec,
        _padding: FieldSpec,
        count: u32,
        check_padding: F,
    ) -> Result<Vec<u16>, E>
    where
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u8) -> Result<(), E>,
    {
        let count = count as usize;
        let bytes = self.bytes(field, count.div_ceil(2))?;
        let (values, pad) = unpack_u4(&bytes, count);
        if let Some(pad) = pad {
            check_padding(pad)?;
        }
        Ok(values)
    }

    /// Decode `count` repeated table entries while allowing traced cursors to materialize only
    /// a bounded window and represent skipped valid ranges as [`SyntaxValue::OmittedRange`] nodes.
    ///
    /// Every entry is always decoded and validated identically to plain `WireDecode`.
    ///
    /// Traced cursors may call `decode_entry` more than once for the same index (locating a
    /// byte offset, or re-running a failing entry with tracing enabled). The closure must be
    /// idempotent and free of external side effects.
    fn table_entries<Sc, T, E, F>(
        &mut self,
        entry_target: Sc,
        count: usize,
        decode_entry: F,
    ) -> Result<Vec<T>, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: Fn(&mut Self, u32) -> Result<T, E>,
    {
        self.table_entries_with_previous(entry_target, count, |c, idx, _| decode_entry(c, idx))
    }

    /// As [Self::table_entries], with the previous successfully decoded row.
    /// The predecessor is local to each pass and stays the same when replaying
    /// an error, including across the edges of the visible table window.
    #[inline]
    fn table_entries_with_previous<Sc, T, E, F>(
        &mut self,
        _entry_target: Sc,
        count: usize,
        decode_entry: F,
    ) -> Result<Vec<T>, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: Fn(&mut Self, u32, Option<&T>) -> Result<T, E>,
    {
        let mut out = Vec::with_capacity(count.min(self.remaining()));
        for idx in 0..count {
            out.push(decode_entry(self, idx as u32, out.last())?);
        }
        Ok(out)
    }

    /// Read a payload length, then run [Self::sub_bytes] on exactly that many bytes.
    /// The parent commits the prefix and the complete slice separately. The child
    /// owns its trailing-byte policy, including whether an empty payload is valid.
    /// Inspection binds the two actual nodes even when the payload fails.
    #[inline]
    fn length_prefixed<Sc, T, E, F>(
        &mut self,
        field: FieldSpec,
        prefix: LengthPrefix,
        scope: Sc,
        f: F,
    ) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut Self::Sub) -> Result<T, E>,
    {
        self.try_length_prefixed(field, prefix, scope, |_| Ok(()), f)
    }

    /// Like [Self::length_prefixed], with a syntax constraint on the declared
    /// length. A rejected prefix is committed and marked invalid before any
    /// payload bytes are requested. No child or length bound is created.
    #[inline]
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
        let len = prefix.read(self, field, validate)?;
        self.sub_bytes(scope, len, f)
    }

    /// Read a length-prefixed byte field without creating a child scope.
    /// The bound describes the raw read, independent of any later interpretation
    /// of the bytes. Short input commits only the complete prefix.
    #[inline]
    fn length_prefixed_bytes(
        &mut self,
        field: FieldSpec,
        prefix: LengthPrefix,
        payload: FieldSpec,
    ) -> WireCodecResult<Bytes> {
        let len = prefix.read::<WireCodecError>(self, field, |_| Ok(()))?;
        self.bytes(payload, len)
    }

    /// Like [Self::sub_bytes], also return the entire original bounded slice.
    /// A wire object can retain its encoded bytes while the child cursor
    /// describes their structure. This never reads the parent twice.
    fn sub_bytes_with_raw<Sc, T, E, F>(
        &mut self,
        scope: Sc,
        byte_len: usize,
        f: F,
    ) -> Result<(Bytes, T), E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut Self::Sub) -> Result<T, E>;

    /// Slice out a bounded `byte_len`-byte child scope preventing nested structures from over-reading.
    fn sub_bytes<Sc, T, E, F>(&mut self, scope: Sc, byte_len: usize, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut Self::Sub) -> Result<T, E>;

    /// Consume `N` bytes on the stack and unpack MSB-first bitfields (`bit 0` = `0x80`).
    fn msb_fields<const N: usize, Sc, T, E, F>(&mut self, scope: Sc, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut Self::MsbArray<N>) -> Result<T, E>;

    /// Consume `N` bytes on the stack and unpack LSB-first bitfields (`bit 0` = `0x01`, e.g. VP8).
    fn lsb_fields<const N: usize, Sc, T, E, F>(&mut self, scope: Sc, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut Self::LsbArray<N>) -> Result<T, E>;

    /// Probe up to N bytes of a variable-length MSB-first header. Commit
    /// only the bytes touched on success. On error keep the parent cursor
    /// unchanged, including when the failed fields have diagnostic spans.
    fn msb_prefix<const N: usize, Sc, T, E, F>(&mut self, scope: Sc, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: for<'a> FnOnce(&mut Self::MsbPrefix<'a>) -> Result<T, E>;

    /// Consume `byte_len` bytes and parse as an MSB-first bitstream.
    fn msb_bits<Sc, T, E, F>(&mut self, scope: Sc, byte_len: usize, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut Self::MsbSlice) -> Result<T, E>;

    /// Consume `byte_len` EBSP bytes and parse as an ITU-T streaming RBSP bitstream (auto-recording `0x03` escapes).
    fn rbsp_bits<Sc, T, E, F>(&mut self, scope: Sc, byte_len: usize, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut Self::RbspSlice) -> Result<T, E>;

    #[inline(always)]
    fn current_byte_offset(&self) -> usize {
        0
    }

    #[inline(always)]
    fn mount_subtree_here(&mut self, _base_byte_offset: u32, _subtree: SyntaxTree) {}

    /// Interpret bytes already consumed by this cursor. The callback must be
    /// observational only. Plain, folded and exhausted cursors never run it.
    #[inline(always)]
    fn mount_subtree_with(&mut self, _base_byte_offset: u32, _build: impl FnOnce() -> SyntaxTree) {}

    /// Interpret the most recently read byte field in its own physical range.
    /// The builder derives the base from the actual read. Plain and folded
    /// cursors, omitted output and mismatched handles never run the callback.
    #[inline(always)]
    fn inspect_last_bytes(&mut self, _field: FieldSpec, _build: impl FnOnce() -> SyntaxTree) {}

    #[inline(always)]
    fn attach_decoded_to_last(&mut self, _label: &'static str, _bytes: Bytes, _tree: SyntaxTree) {}

    /// Give a successfully read field its decoded value without changing its wire span.
    /// The closure only runs in inspection mode, for the last leaf of the current scope.
    #[inline(always)]
    fn annotate_field<F>(&mut self, _field: FieldSpec, _f: F)
    where
        F: FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    {
    }

    /// Display a runtime label alongside a scope's stable schema name and index.
    #[inline(always)]
    fn label_scope<F>(&mut self, _label: F)
    where
        F: FnOnce() -> Cow<'static, str>,
    {
    }

    #[inline(always)]
    fn computed<F>(&mut self, _spec: ComputedSpec, _f: F)
    where
        F: FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    {
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ByteReader, PayloadProgress};

    #[derive(crate::WireSchema)]
    #[wire(local, doc = "Byte cursor test packet.")]
    #[wire_transient(byte, local, doc = "First byte of the packet.")]
    #[wire_transient(other, local, doc = "Second field of the packet.")]
    #[wire_scope(group, local, doc = "Byte fields in one group.")]
    struct Packet;

    #[test]
    fn lookahead_respects_offsets_splits_and_bounded_children_without_consuming() {
        fn check(c: &mut impl ByteCursor) -> WireCodecResult<()> {
            assert_eq!(c.u8(Packet::F.byte)?, b'a');
            let mut dst = [0; 3];
            assert_eq!(c.peek_at(1, &mut dst), 3);
            assert_eq!(&dst, b"cde");
            assert_eq!(c.peek_tail(&mut dst), 3);
            assert_eq!(&dst, b"def");
            c.sub_bytes(Packet::F.group, 3, |child| {
                assert_eq!(child.u8(Packet::F.byte)?, b'b');
                for offset in [2, usize::MAX] {
                    assert_eq!(child.peek_at(offset, &mut dst), 0);
                    assert_eq!(&dst, b"def");
                }
                dst.fill(b'!');
                assert_eq!(child.peek_at(1, &mut dst), 1);
                assert_eq!(&dst, b"d!!");
                assert_eq!(child.peek_tail(&mut dst), 2);
                assert_eq!(&dst, b"cd!");
                assert_eq!(child.remaining_bytes(Packet::F.other), &b"cd"[..]);
                Ok::<_, WireCodecError>(())
            })?;
            assert_eq!(c.remaining_bytes(Packet::F.other), &b"ef"[..]);
            Ok(())
        }

        let input = Bytes::from_static(b"abcdef");
        for split in 0..=input.len() {
            check(&mut ByteReader::new(crate::tests::split_buffer(
                &input, split,
            )))
            .unwrap();
        }
        let mut traced = InspectByteReader::new_root(Packet::SCHEMA.root, input);
        let parsed = check(&mut traced);
        let (report, rest) = traced.finish_prefix(parsed);
        report.parsed.unwrap();
        assert!(rest.is_empty());
        assert_eq!(report.tree.nodes.len(), 6);
        assert_eq!(
            report
                .tree
                .find_by_path("group.other")
                .unwrap()
                .span
                .byte_range(),
            2..4
        );
    }

    #[test]
    fn length_prefixes_commit_the_prefix_and_the_payload_separately_across_splits() {
        use crate::{BitCoding, NodeStatus};

        fn parse(c: &mut impl ByteCursor, prefix: LengthPrefix) -> WireCodecResult<u16> {
            c.length_prefixed(Packet::F.byte, prefix, Packet::F.group, |child| {
                child.u16_be(Packet::F.other)
            })
        }

        for (width, prefix) in [
            (1, LengthPrefix::U8),
            (2, LengthPrefix::U16Be),
            (3, LengthPrefix::U24Be),
            (4, LengthPrefix::U32Be),
        ] {
            let sample = Bytes::from_static(&[0, 0, 0, 2, 0xab, 0xcd, 0xff]).slice(4 - width..);
            for end in 0..=sample.len() {
                let data = sample.slice(..end);
                let committed = if end < width {
                    0
                } else if end < width + 2 {
                    width
                } else {
                    width + 2
                };
                let mut c = InspectByteReader::new_root(Packet::SCHEMA.root, data.clone());
                let result = parse(&mut c, prefix);
                let (report, tail) = c.finish_prefix(result);
                assert_eq!(tail, data.slice(committed..));
                let tree = report.tree;
                let field = tree.find_by_path("byte").unwrap();
                assert_eq!(field.coding, BitCoding::BytesBe(width as u8));
                assert_eq!(field.span.byte_range(), 0..end.min(width));
                if end < width {
                    assert_eq!(field.status, NodeStatus::Truncated);
                    assert_eq!(field.value, SyntaxValue::Incomplete);
                    assert!(tree.length_bounds.is_empty());
                    assert!(tree.find_by_path("group").is_none());
                } else {
                    let bound = tree.length_bound(field.id).unwrap();
                    let payload = tree.find_by_path("group").unwrap();
                    assert_eq!(field.value, SyntaxValue::UInt(2));
                    assert_eq!(bound.payload, payload.id);
                    assert_eq!(tree.length_bound(payload.id), Some(bound));
                    assert_eq!(payload.span.byte_range(), width..end.min(width + 2));
                    if end < width + 2 {
                        assert_eq!(payload.status, NodeStatus::Truncated);
                        assert_eq!(
                            bound.progress,
                            PayloadProgress::ShortBy((width + 2 - end) as u32)
                        );
                        assert!(tree.find_by_path("group.other").is_none());
                    } else {
                        assert_eq!(bound.progress, PayloadProgress::Consumed(2));
                        assert_eq!(payload.status, NodeStatus::Ok);
                        assert!(matches!(report.parsed, Ok(0xabcd)));
                    }
                }
                let expected = report.parsed.map_err(|e| e.to_string());
                assert_eq!(expected.is_ok(), end >= width + 2);
                for split in 0..=end {
                    let mut plain = ByteReader::new(crate::tests::split_buffer(&data, split));
                    assert_eq!(
                        parse(&mut plain, prefix).map_err(|e| e.to_string()),
                        expected
                    );
                    assert_eq!(plain.read_remaining_bytes(), tail);
                }
            }
        }
    }

    #[test]
    fn length_prefixed_bytes_bind_one_raw_field_across_splits() {
        use crate::{BitCoding, NodeStatus};

        fn parse(c: &mut impl ByteCursor, prefix: LengthPrefix) -> WireCodecResult<Bytes> {
            c.length_prefixed_bytes(Packet::F.byte, prefix, Packet::F.other)
        }

        for (width, prefix) in [
            (1, LengthPrefix::U8),
            (2, LengthPrefix::U16Be),
            (3, LengthPrefix::U24Be),
            (4, LengthPrefix::U32Be),
        ] {
            let sample = Bytes::from_static(&[0, 0, 0, 2, 0xab, 0xcd, 0xff]).slice(4 - width..);
            for end in 0..=sample.len() {
                let data = sample.slice(..end);
                let mut c = InspectByteReader::new_root(Packet::SCHEMA.root, data.clone());
                let result = parse(&mut c, prefix);
                let (report, tail) = c.finish_prefix(result);
                let tree = report.tree;
                if end < width {
                    assert!(tree.length_bounds.is_empty());
                    assert!(tree.find_by_path("other").is_none());
                    assert_eq!(tail, data);
                } else {
                    let length = tree.find_by_path("byte").unwrap();
                    let blob = tree.find_by_path("other").unwrap();
                    let bound = tree.length_bound(length.id).unwrap();
                    assert_eq!(tree.nodes.len(), 3);
                    assert_eq!(length.coding, BitCoding::BytesBe(width as u8));
                    assert_eq!(blob.coding, BitCoding::Blob);
                    assert_eq!(bound.payload, blob.id);
                    assert_eq!(tree.length_bound(blob.id), Some(bound));
                    assert_eq!(blob.span.byte_range(), width..end.min(width + 2));
                    if end < width + 2 {
                        assert_eq!(blob.status, NodeStatus::Truncated);
                        assert_eq!(blob.value, SyntaxValue::Incomplete);
                        assert_eq!(
                            bound.progress,
                            PayloadProgress::ShortBy((width + 2 - end) as u32)
                        );
                        assert_eq!(tail, data.slice(width..));
                    } else {
                        assert_eq!(
                            blob.value,
                            SyntaxValue::BytesRange {
                                start: width as u32,
                                len: 2
                            }
                        );
                        assert_eq!(bound.progress, PayloadProgress::Consumed(2));
                        let payload = data.slice(width..width + 2);
                        assert_eq!(report.parsed.as_ref().unwrap().as_ptr(), payload.as_ptr());
                        let mut plain = ByteReader::new(data.clone());
                        assert_eq!(
                            parse(&mut plain, prefix).unwrap().as_ptr(),
                            payload.as_ptr()
                        );
                        assert_eq!(tail, data.slice(width + 2..));
                    }
                }
                let expected = report.parsed.map_err(|e| e.to_string());
                assert_eq!(expected.is_ok(), end >= width + 2);
                for split in 0..=end {
                    let mut plain = ByteReader::new(crate::tests::split_buffer(&data, split));
                    assert_eq!(
                        parse(&mut plain, prefix).map_err(|e| e.to_string()),
                        expected
                    );
                    assert_eq!(plain.read_remaining_bytes(), tail);
                }
            }
        }
    }

    #[test]
    fn length_constraints_precede_payload_availability_and_preserve_the_invalid_field() {
        use crate::{NodeStatus, SyntaxValue};

        fn parse(c: &mut impl ByteCursor) -> WireCodecResult<u16> {
            c.try_length_prefixed(
                Packet::F.byte,
                LengthPrefix::U16Be,
                Packet::F.group,
                |len| match len {
                    2 => Ok(()),
                    _ => Err(WireCodecError::InvalidData("expected two bytes")),
                },
                |child| child.u16_be(Packet::F.other),
            )
        }

        for len in [0, 1, 2, 3] {
            let bytes = Bytes::from(vec![0, len, 0xab, 0xcd, 0xff]);
            for end in 0..=bytes.len() {
                let data = bytes.slice(..end);
                let mut c = InspectByteReader::new_root(Packet::SCHEMA.root, data.clone());
                let result = parse(&mut c);
                let (report, tail) = c.finish_prefix(result);
                let tree = report.tree;
                let field = tree.find_by_path("byte").unwrap();
                let committed = if end < 2 {
                    assert_eq!(field.status, NodeStatus::Truncated);
                    assert!(tree.length_bounds.is_empty());
                    0
                } else if len != 2 {
                    assert!(matches!(
                        report.parsed,
                        Err(WireCodecError::InvalidData("expected two bytes"))
                    ));
                    assert_eq!(field.value, SyntaxValue::UInt(u64::from(len)));
                    assert_eq!(field.status, NodeStatus::Invalid);
                    assert_eq!(tree.diagnostics.len(), 1);
                    assert_eq!(tree.diagnostics[0].node_id, field.id);
                    assert_eq!(tree.diagnostics[0].span, field.span);
                    assert!(tree.length_bounds.is_empty());
                    assert!(tree.find_by_path("group").is_none());
                    2
                } else {
                    let bound = tree.length_bound(field.id).unwrap();
                    assert_eq!(bound.payload, tree.find_by_path("group").unwrap().id);
                    if end < 4 {
                        assert_eq!(bound.progress, PayloadProgress::ShortBy((4 - end) as u32));
                        2
                    } else {
                        assert_eq!(bound.progress, PayloadProgress::Consumed(2));
                        assert!(matches!(report.parsed, Ok(0xabcd)));
                        4
                    }
                };
                assert_eq!(tail, data.slice(committed..));
                let expected = report.parsed.map_err(|e| e.to_string());
                for split in 0..=end {
                    let mut plain = ByteReader::new(crate::tests::split_buffer(&data, split));
                    assert_eq!(parse(&mut plain).map_err(|e| e.to_string()), expected);
                    assert_eq!(plain.read_remaining_bytes(), tail);
                }
            }
        }
    }

    #[test]
    fn bounded_child_progress_is_independent_of_the_parent_and_of_the_exit_status() {
        fn parse(c: &mut impl ByteCursor) -> WireCodecResult<()> {
            c.length_prefixed(Packet::F.byte, LengthPrefix::U8, Packet::F.group, |child| {
                child.u8(Packet::F.other)?;
                if child.has_remaining() {
                    return Err(WireCodecError::TrailingBytes(child.remaining()));
                }
                Ok(())
            })
        }
        for (data, consumed, ok) in [
            (&[0, 9][..], 0, false),
            (&[1, 7, 9][..], 1, true),
            (&[2, 7, 8, 9][..], 1, false),
        ] {
            let mut c =
                InspectByteReader::new_root(Packet::SCHEMA.root, Bytes::copy_from_slice(data));
            let mut plain = ByteReader::new(data);
            let result = parse(&mut c);
            let (report, tail) = c.finish_prefix(result);
            assert_eq!(report.parsed.is_ok(), ok);
            assert_eq!(
                parse(&mut plain).map_err(|e| e.to_string()),
                report.parsed.map_err(|e| e.to_string())
            );
            assert_eq!(plain.read_remaining_bytes(), tail);
            assert_eq!(&tail[..], &[9]);
            let tree = report.tree;
            assert_eq!(tree.length_bounds.len(), 1);
            assert_eq!(
                tree.length_bounds[0].progress,
                PayloadProgress::Consumed(consumed)
            );
        }
    }

    #[test]
    fn table_probes_do_not_publish_length_bounds_and_failure_replay_records_one() {
        use crate::{InspectOptions, TableSelection};

        let data = Bytes::from_static(&[1, 7, 1, 7, 4, 7]);
        let options = InspectOptions::new().with_table_selections([
            TableSelection::containing_byte(5, 1),
            TableSelection::containing_byte(3, 1),
        ]);
        let f = &Packet::F;
        let mut c = InspectByteReader::new_root_with_options(Packet::SCHEMA.root, data, options);
        let result = c.table_entries(f.group, 3, |row, idx| {
            row.scope_indexed(f.group, idx, |entry| {
                entry.length_prefixed(f.byte, LengthPrefix::U8, f.group, |child| child.u8(f.other))
            })
        });
        let (report, tail) = c.finish_prefix(result);
        assert!(matches!(
            report.parsed,
            Err(WireCodecError::UnexpectedEof {
                needed: 4,
                remaining: 1,
                ..
            })
        ));
        assert_eq!(&tail[..], &[7]);
        let tree = report.tree;
        assert_eq!(tree.omitted_entry_count(), 1);
        assert_eq!(tree.length_bounds.len(), 2);
        for (idx, progress) in [
            (1, PayloadProgress::Consumed(1)),
            (2, PayloadProgress::ShortBy(3)),
        ] {
            let prefix = tree.find_by_path(&format!("group[{idx}].byte")).unwrap();
            let payload = tree.find_by_path(&format!("group[{idx}].group")).unwrap();
            let bound = tree.length_bound(prefix.id).unwrap();
            assert_eq!(bound.payload, payload.id);
            assert_eq!(bound.progress, progress);
        }
    }

    #[test]
    fn length_bounds_follow_both_endpoints_across_tree_edits_and_stay_local_to_attachments() {
        use crate::{Graft, NodeId};

        let raw = Bytes::from_static(&[1, 7]);
        let f = &Packet::F;
        let read = |c: &mut InspectByteReader| {
            c.length_prefixed(f.byte, LengthPrefix::U8, f.group, |child| child.u8(f.other))
        };
        let mut c = InspectByteReader::new_root(Packet::SCHEMA.root, raw.clone());
        let parsed = read(&mut c);
        let source = c.finish(parsed).tree;
        let pair = source.length_bounds[0];
        let mut c =
            InspectByteReader::new_root(Packet::SCHEMA.root, Bytes::from_static(&[0, 1, 7]));
        c.u8(f.other).unwrap();
        c.attach_decoded_to_last("decoded", raw, source.clone());
        let parsed = read(&mut c);
        let mut tree = c.finish(parsed).tree;
        assert_eq!(tree.attachments[0].tree.length_bounds, [pair]);
        let local = tree.length_bounds[0];
        assert_eq!(tree.get(local.prefix).unwrap().span.byte_range(), 1..2);
        assert_eq!(tree.get(local.payload).unwrap().span.byte_range(), 2..3);
        let root = NodeId(0);
        let mounted = tree.mount_subtree(root, 3, source.clone()).unwrap();
        let graft = |tree: &mut SyntaxTree, roots: &[NodeId]| {
            tree.try_graft(
                root,
                Graft::Selected {
                    tree: &source,
                    roots,
                    byte_shift: 5,
                },
            )
            .unwrap()
        };
        graft(&mut tree, &[pair.payload]);
        assert_eq!(tree.length_bounds.len(), 2);
        let range = graft(&mut tree, &[pair.prefix, pair.payload]);
        assert_eq!(tree.length_bounds.len(), 3);
        let added = *tree.length_bound(range.start).unwrap();
        let ids = tree.clear_children(mounted).unwrap();
        assert_eq!(tree.length_bounds.len(), 2);
        let kept = tree
            .length_bound(ids[added.prefix.index()].unwrap())
            .unwrap();
        assert_eq!(kept.payload, ids[added.payload.index()].unwrap());
        assert_eq!(tree.get(kept.prefix).unwrap().span.byte_range(), 5..6);
        assert_eq!(tree.get(kept.payload).unwrap().span.byte_range(), 6..7);
        assert_eq!(tree.length_bound(local.prefix), Some(&local));
    }

    #[test]
    fn length_binding_never_reuses_an_id_when_only_the_prefix_fits_the_node_budget() {
        // One root plus two nodes per complete empty record leaves room for one prefix.
        let count = SyntaxTree::MAX_NODES / 2;
        let data = Bytes::from(vec![0; count]);
        let f = &Packet::F;
        for raw in [false, true] {
            let mut c = InspectByteReader::new_root(Packet::SCHEMA.root, data.clone());
            for _ in 0..count {
                if raw {
                    assert!(
                        c.length_prefixed_bytes(f.byte, LengthPrefix::U8, f.other)
                            .unwrap()
                            .is_empty()
                    );
                } else {
                    c.length_prefixed(f.byte, LengthPrefix::U8, f.group, |child| {
                        assert!(!child.has_remaining());
                        Ok::<_, WireCodecError>(())
                    })
                    .unwrap();
                }
            }
            let (report, tail) = c.finish_prefix(Ok::<_, WireCodecError>(()));
            assert!(report.parsed.is_ok());
            assert!(tail.is_empty());
            let tree = report.tree;
            assert!(tree.output_budget_exhausted);
            assert_eq!(tree.length_bounds.len(), count - 1);
            let last = tree.nodes.last().unwrap();
            assert_eq!(last.span.byte_range(), count - 1..count);
            assert_eq!(last.value, SyntaxValue::UInt(0));
            assert!(tree.length_bound(last.id).is_none());
        }
    }

    #[test]
    fn mapped_uleb128_keeps_the_raw_code_and_matches_plain_progress_at_each_boundary() {
        use crate::{BitCoding, BitHit, BitPos, NodeStatus, SyntaxValue};

        fn parse(c: &mut impl ByteCursor) -> WireCodecResult<u8> {
            c.u8(Packet::F.byte)?;
            c.try_map_uleb128_bounded(Packet::F.other, 2, |raw| {
                u8::try_from(raw).map_err(|_| WireCodecError::InvalidData("expected a byte"))
            })
        }

        for (data, expected, status, raw) in [
            (
                &[1, 0x81, 1, 9][..],
                3,
                NodeStatus::Ok,
                SyntaxValue::UInt(129),
            ),
            (
                &[1, 0x80, 2, 9][..],
                3,
                NodeStatus::Invalid,
                SyntaxValue::UInt(256),
            ),
            (
                &[1, 0x80, 0x80, 9][..],
                3,
                NodeStatus::Invalid,
                SyntaxValue::Incomplete,
            ),
            (
                &[1, 0x81][..],
                2,
                NodeStatus::Truncated,
                SyntaxValue::Incomplete,
            ),
            (&[1][..], 1, NodeStatus::Truncated, SyntaxValue::Incomplete),
        ] {
            let mut traced =
                InspectByteReader::new_root(Packet::SCHEMA.root, Bytes::copy_from_slice(data));
            let parsed = parse(&mut traced);
            let (report, tail) = traced.finish_prefix(parsed);
            assert_eq!(tail.as_ref(), &data[expected..]);
            for split in 0..=data.len() {
                let mut plain = ByteReader::new(crate::tests::split_buffer(data, split));
                let result = parse(&mut plain);
                assert_eq!(plain.remaining(), tail.len());
                match (&result, &report.parsed) {
                    (Ok(129), Ok(129)) => assert_eq!(status, NodeStatus::Ok),
                    (Err(a), Err(b)) => {
                        assert_eq!(std::mem::discriminant(a), std::mem::discriminant(b))
                    }
                    _ => panic!("cursor disagreement on {data:?} at {split}"),
                }
            }
            let node = report.tree.find_by_path("other").unwrap();
            assert_eq!(node.status, status);
            assert_eq!(node.value, raw);
            assert_eq!(node.coding, BitCoding::Leb128);
            assert_eq!(node.span.byte_range(), 1..expected);
            if expected > 1 {
                assert_eq!(
                    report.tree.node_at_bit(BitPos::from_byte(1)),
                    BitHit::Node(node.id)
                );
            }
            assert_eq!(
                report
                    .tree
                    .diagnostics
                    .iter()
                    .any(|d| d.node_id == node.id && d.span == node.span),
                status != NodeStatus::Ok
            );
        }
    }

    #[test]
    fn truncated_length_prefixed_integers_report_uncommitted_bytes() {
        use crate::NodeStatus;

        // Both prefixes require eight bytes or more. Unlike ULEB128, they
        // leave the entire attempted value in the caller's remainder.
        for data in [&[0xff, 0x12][..], &[0xff, 0x12, 0x34, 0x56][..]] {
            for quic in [false, true] {
                fn parse(c: &mut impl ByteCursor, quic: bool) -> WireCodecResult<u64> {
                    if quic {
                        c.quic_varint(Packet::F.other)
                    } else {
                        c.vi64(Packet::F.other)
                    }
                }
                let mut plain = ByteReader::new(crate::tests::split_buffer(data, 1));
                let mut traced =
                    InspectByteReader::new_root(Packet::SCHEMA.root, Bytes::copy_from_slice(data));
                let parsed = parse(&mut traced, quic);
                let (report, tail) = traced.finish_prefix(parsed);
                assert_eq!(tail.as_ref(), data);
                for result in [parse(&mut plain, quic), report.parsed] {
                    assert!(matches!(result, Err(WireCodecError::UnexpectedEof { .. })));
                }
                assert_eq!(plain.remaining(), data.len());
                let node = report.tree.find_by_path("other").unwrap();
                assert_eq!(node.status, NodeStatus::Truncated);
                assert_eq!(node.span.byte_range(), 0..data.len());
            }
        }
    }

    #[test]
    fn mapped_bytes_preserve_the_attempted_span_and_commit_only_complete_input() {
        use crate::{BitHit, BitPos, NodeStatus};

        fn parse(c: &mut impl ByteCursor) -> Result<String, WireCodecError> {
            c.u8(Packet::F.byte)?;
            c.try_map_bytes(Packet::F.other, 2, |raw| {
                assert_eq!(raw.len(), 2);
                Ok(std::str::from_utf8(&raw)?.to_owned())
            })
        }

        for (data, status, consumed) in [
            (&[1, b'a', b'b', 2][..], NodeStatus::Ok, 3),
            (&[1, b'a', 0xff, 2][..], NodeStatus::Invalid, 3),
            (&[1, b'a'][..], NodeStatus::Truncated, 1),
        ] {
            let mut plain = ByteReader::new(crate::tests::split_buffer(data, 2));
            let result = parse(&mut plain);
            let mut traced =
                InspectByteReader::new_root(Packet::SCHEMA.root, Bytes::copy_from_slice(data));
            let parsed = parse(&mut traced);
            let (report, tail) = traced.finish_prefix(parsed);
            assert_eq!(tail.as_ref(), &data[consumed..]);
            assert_eq!(plain.remaining(), tail.len());
            match status {
                NodeStatus::Ok => {
                    assert_eq!(result.unwrap(), "ab");
                    assert_eq!(report.parsed.unwrap(), "ab");
                }
                NodeStatus::Invalid => {
                    for error in [result.unwrap_err(), report.parsed.unwrap_err()] {
                        assert!(
                            matches!(error, WireCodecError::InvalidUtf8(e) if e.valid_up_to() == 1)
                        );
                    }
                }
                NodeStatus::Truncated => {
                    for error in [result.unwrap_err(), report.parsed.unwrap_err()] {
                        assert!(matches!(
                            error,
                            WireCodecError::UnexpectedEof {
                                needed: 2,
                                remaining: 1,
                                ..
                            }
                        ));
                    }
                }
            }
            let node = report.tree.find_by_path("other").unwrap();
            assert_eq!(node.status, status);
            assert_eq!(node.span.byte_range(), 1..data.len().min(3));
            assert_eq!(
                report.tree.node_at_bit(BitPos::from_byte(1)),
                BitHit::Node(node.id)
            );
            if status != NodeStatus::Ok {
                assert!(
                    report
                        .tree
                        .diagnostics
                        .iter()
                        .any(|d| d.node_id == node.id && d.span == node.span)
                );
            }
        }
    }

    #[test]
    fn table_validation_is_local_to_each_probe_and_replays_only_the_failing_row() {
        use crate::{BitHit, InspectOptions, NodeStatus, TableSelection};

        fn parse(c: &mut impl ByteCursor) -> Result<Vec<u16>, WireCodecError> {
            let field = Packet::F.byte;
            c.table_entries_with_previous(field, 4, |ec, idx, prev| {
                let value = ec.u16_be_indexed(field, idx)?;
                if prev.is_some_and(|&prev| value <= prev) {
                    return Err(ec.field_error(field, WireCodecError::InvalidData("out of order")));
                }
                Ok(value)
            })
        }

        let data = Bytes::from_static(&[0, 1, 0, 3, 0, 2, 0, 9]);
        for split in 0..=data.len() {
            let mut plain = ByteReader::new(crate::tests::split_buffer(&data, split));
            assert!(matches!(
                parse(&mut plain),
                Err(WireCodecError::InvalidData("out of order"))
            ));
            assert_eq!(plain.read_remaining_bytes(), data.slice(6..));
        }

        // The first probe encounters the failure. The second selects row 1,
        // so row 2 fails silently before being replayed in the real pass.
        let options = InspectOptions::new().with_table_selections([
            TableSelection::containing_byte(7, 1),
            TableSelection::containing_byte(3, 1),
        ]);
        let mut cursor =
            InspectByteReader::new_root_with_options(Packet::SCHEMA.root, data.clone(), options);
        let parsed = parse(&mut cursor);
        let (report, suffix) = cursor.finish_prefix(parsed);
        assert!(matches!(
            report.parsed,
            Err(WireCodecError::InvalidData("out of order"))
        ));
        assert_eq!(suffix, data.slice(6..));
        let tree = report.tree;
        assert_eq!(tree.omitted_entry_count(), 1);
        assert_eq!(tree.find_by_path("byte[1]").unwrap().status, NodeStatus::Ok);
        let bad = tree.find_by_path("byte[2]").unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(bad.span.byte_range(), 4..6);
        assert_eq!(bad.value, SyntaxValue::UInt(2));
        assert_eq!(tree.node_at_bit(bad.span.start), BitHit::Node(bad.id));
        assert_eq!(tree.diagnostics.len(), 1);
        assert_eq!(tree.diagnostics[0].node_id, bad.id);
        assert_eq!(tree.diagnostics[0].span, bad.span);
    }

    #[test]
    fn deferred_field_error_marks_only_the_selected_closed_bit_scope() {
        use crate::{BitHit, NodeStatus};

        fn parse(c: &mut impl ByteCursor) -> WireCodecResult<()> {
            let f = Packet::F;
            c.u8(f.other)?;
            let base = BitPos::from_byte(c.current_byte_offset());
            for index in 0..2 {
                c.scope_indexed(f.group, index, |sub| {
                    sub.msb_fields::<1, _, _, WireCodecError, _>(f.group, |bits| {
                        bits.bits(f.other, 3)?;
                        bits.bits(f.byte, 5)?;
                        Ok(())
                    })
                })?;
            }
            let start = BitPos::new(base.byte, 3);
            // Neither a wrong descriptor nor a missing position may fall
            // back to a similarly named field in the last scope.
            c.field_error_at(f.other, start, "wrong descriptor");
            c.field_error_at(f.byte, BitPos::new(base.byte, 4), "wrong position");
            Err(c.field_error_at(f.byte, start, WireCodecError::InvalidData("first group")))
        }

        let data = Bytes::from_static(&[0, 0x22, 0x22, 9]);
        let mut plain = ByteReader::from_bytes(data.clone());
        let mut traced = InspectByteReader::new_root(Packet::SCHEMA.root, data.clone());
        let result = parse(&mut traced);
        let (report, rest) = traced.finish_prefix(result);
        assert_eq!(
            parse(&mut plain).unwrap_err().to_string(),
            report.parsed.unwrap_err().to_string()
        );
        assert_eq!(plain.into_inner(), rest);
        assert_eq!(rest, data.slice(3..));
        let tree = report.tree;
        let bad = tree.find_by_path("group[0].group.byte").unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(bad.value, SyntaxValue::UInt(2));
        assert_eq!(bad.span.start, BitPos::new(1, 3));
        assert_eq!(bad.span.end, BitPos::from_byte(2));
        assert_eq!(tree.node_at_bit(bad.span.start), BitHit::Node(bad.id));
        assert_eq!(
            tree.find_by_path("group[0]").unwrap().status,
            NodeStatus::Invalid
        );
        assert_eq!(
            tree.find_by_path("group[0].group").unwrap().status,
            NodeStatus::Invalid
        );
        assert_eq!(
            tree.find_by_path("group[1].group.byte").unwrap().status,
            NodeStatus::Ok
        );
        assert_eq!(tree.diagnostics.len(), 1);
        assert_eq!(tree.diagnostics[0].node_id, bad.id);
        assert_eq!(tree.diagnostics[0].span, bad.span);
    }

    #[test]
    fn split_codes_keep_their_children_and_cannot_label_another_scope() {
        use crate::{BitCoding, BitHit};

        fn parse(c: &mut impl ByteCursor) -> WireCodecResult<u64> {
            let f = Packet::F;
            c.msb_fields::<1, _, _, WireCodecError, _>(f.byte, |b| {
                b.record_scope_uint(f.byte, 0xff); // No children yet.
                let hi = b.bits(f.other, 3)?;
                let lo = b.scope(f.group, |nested| {
                    let lo = nested.bits(f.byte, 5)?;
                    nested.record_scope_uint(f.byte, lo); // An ancestor is not the active scope.
                    Ok::<_, WireCodecError>(lo)
                })?;
                let value = (hi << 5) | lo;
                b.record_scope_uint(f.other, hi); // The same descriptor as a child.
                b.record_scope_uint(f.byte, value);
                Ok(value)
            })
        }

        let input = Bytes::from_static(&[0xa6, 0x3f]);
        let mut plain = ByteReader::from_bytes(input.clone());
        let mut traced = InspectByteReader::new_root(Packet::SCHEMA.root, input);
        let result = parse(&mut traced);
        let (report, rest) = traced.finish_prefix(result);
        assert_eq!(report.parsed.unwrap(), parse(&mut plain).unwrap());
        assert_eq!(rest, plain.into_inner());
        let tree = report.tree;
        assert_eq!(tree.nodes.len(), 5);
        let code = tree.find_by_path("byte").unwrap();
        assert_eq!(code.coding, BitCoding::Group);
        assert_eq!(code.value, SyntaxValue::UInt(0xa6));
        assert_eq!(code.span.byte_range(), 0..1);
        assert_eq!(
            tree.find_by_path("byte.group").unwrap().value,
            SyntaxValue::Group
        );
        for (name, start, raw) in [("byte.other", 0, 5), ("byte.group.byte", 3, 6)] {
            let part = tree.find_by_path(name).unwrap();
            assert_eq!(part.value, SyntaxValue::UInt(raw));
            assert_eq!(
                tree.node_at_bit(BitPos::new(0, start)),
                BitHit::Node(part.id)
            );
        }
    }

    #[test]
    fn annotations_are_lazy_and_scoped_to_a_successful_read() {
        let f = Packet::F;
        let mut plain = ByteReader::from_slice(&[1]);
        plain.u8(f.byte).unwrap();
        plain.annotate_field(f.byte, || panic!("untraced value"));
        plain.label_scope(|| panic!("untraced label"));

        let mut cursor = InspectByteReader::new_root(Packet::SCHEMA.root, Bytes::from_static(&[1]));
        cursor.u8(f.byte).unwrap();
        cursor.annotate_field(f.other, || panic!("wrong field"));
        cursor
            .scope(f.group, |child| {
                child.annotate_field(f.byte, || panic!("previous scope"));
                child.label_scope(|| "empty".into());
                Ok::<_, WireCodecError>(())
            })
            .unwrap();
        cursor.annotate_field(f.byte, || panic!("empty scope"));
        assert!(cursor.u8(f.byte).is_err());
        cursor.annotate_field(f.byte, || panic!("truncated field"));
        let report = cursor.finish(Ok::<_, WireCodecError>(()));
        assert_eq!(report.tree.nodes[1].value, SyntaxValue::UInt(1));
        assert_eq!(report.tree.nodes[2].meaning.as_deref(), Some("empty"));
        assert_eq!(report.tree.nodes[3].value, SyntaxValue::Incomplete);
    }

    #[derive(crate::WireSchema)]
    #[wire(local, doc = "Big-endian numeric test record.")]
    #[wire_transient(u16_idx, local, doc = "Indexed unsigned 16-bit value.")]
    #[wire_transient(i32_val, local, doc = "Signed 32-bit value.")]
    #[wire_transient(i32_idx, local, doc = "Indexed signed 32-bit value.")]
    #[wire_transient(u64_idx, local, doc = "Indexed unsigned 64-bit value.")]
    #[wire_transient(i64_val, local, doc = "Signed 64-bit value.")]
    #[wire_transient(f64_val, local, doc = "Double-precision value.")]
    struct BigEndianPrimitives;

    #[test]
    fn new_be_primitives_match_plain_and_traced() {
        let f = BigEndianPrimitives::F;
        let mut raw = Vec::new();
        raw.extend_from_slice(&0x1234u16.to_be_bytes());
        raw.extend_from_slice(&(-42i32).to_be_bytes());
        raw.extend_from_slice(&(-999i32).to_be_bytes());
        raw.extend_from_slice(&0x0102_0304_0506_0708u64.to_be_bytes());
        raw.extend_from_slice(&(-123_456_789_012i64).to_be_bytes());
        raw.extend_from_slice(&48_000.5f64.to_be_bytes());

        let mut plain = ByteReader::from_slice(&raw);
        assert_eq!(plain.u16_be_indexed(f.u16_idx, 2).unwrap(), 0x1234);
        assert_eq!(plain.i32_be(f.i32_val).unwrap(), -42);
        assert_eq!(plain.i32_be_indexed(f.i32_idx, 5).unwrap(), -999);
        assert_eq!(
            plain.u64_be_indexed(f.u64_idx, 3).unwrap(),
            0x0102_0304_0506_0708
        );
        assert_eq!(plain.i64_be(f.i64_val).unwrap(), -123_456_789_012);
        assert_eq!(plain.f64_be(f.f64_val).unwrap(), 48_000.5);

        let mut traced = InspectByteReader::new_root(
            BigEndianPrimitives::SCHEMA.root,
            Bytes::copy_from_slice(&raw),
        );
        assert_eq!(traced.u16_be_indexed(f.u16_idx, 2).unwrap(), 0x1234);
        assert_eq!(traced.i32_be(f.i32_val).unwrap(), -42);
        assert_eq!(traced.i32_be_indexed(f.i32_idx, 5).unwrap(), -999);
        assert_eq!(
            traced.u64_be_indexed(f.u64_idx, 3).unwrap(),
            0x0102_0304_0506_0708
        );
        assert_eq!(traced.i64_be(f.i64_val).unwrap(), -123_456_789_012);
        assert_eq!(traced.f64_be(f.f64_val).unwrap(), 48_000.5);

        let report = traced.finish_exact(Ok::<_, WireCodecError>(()));
        assert!(report.is_ok());
        let nodes = &report.tree.nodes;
        assert_eq!(nodes[1].index, Some(2));
        assert_eq!(nodes[1].value, SyntaxValue::UInt(0x1234));
        assert_eq!(nodes[2].value, SyntaxValue::Int(-42));
        assert_eq!(nodes[3].index, Some(5));
        assert_eq!(nodes[3].value, SyntaxValue::Int(-999));
        assert_eq!(nodes[4].index, Some(3));
        assert_eq!(nodes[4].value, SyntaxValue::UInt(0x0102_0304_0506_0708));
        assert_eq!(nodes[5].value, SyntaxValue::Int(-123_456_789_012));
        assert_eq!(nodes[6].value, SyntaxValue::Float(48_000.5));
    }
}
