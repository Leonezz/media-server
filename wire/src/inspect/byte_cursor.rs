use std::{borrow::Cow, fmt};

use tokio_util::bytes::{Buf, Bytes};

use crate::{
    byte_reader::ByteReader,
    errors::{WireCodecError, WireCodecResult},
    inspect::{
        bit_cursor::{
            BitCursor, InspectBitReader, OwnedLsbBitReader, OwnedMsbBitReader, OwnedRbspBitReader,
            RbspBitCursor, TracedBitSource,
        },
        tree::{
            BitCoding, BitOrder, BitPos, BitSpan, ComputedSpec, FieldDescriptor, FieldSpec,
            InspectLabel, InspectReport, NodeStatus, ScopeSpec, ScopeTarget, SyntaxTree,
            SyntaxTreeBuilder, SyntaxValue,
        },
    },
};

/// Zero-overhead byte-level cursor contract accepting ONLY compile-time [`FieldSpec`],
/// [`ScopeTarget`], and [`ComputedSpec`] handles declared via `#[derive(WireSchema)]`.
pub trait ByteCursor {
    const TRACING: bool = false;

    type Sub: ByteCursor;
    type MsbArray<const N: usize>: BitCursor;
    type LsbArray<const N: usize>: BitCursor;
    type MsbSlice: BitCursor;
    type RbspSlice: RbspBitCursor;

    fn remaining(&self) -> usize;

    #[inline]
    fn has_remaining(&self) -> bool {
        self.remaining() > 0
    }

    /// Non-destructively copy up to `dst.len().min(self.remaining())` lookahead bytes into `dst`.
    fn peek_up_to(&self, dst: &mut [u8]) -> usize;

    /// Non-destructively copy up to `dst.len().min(self.remaining())` trailing bytes into `dst`.
    fn peek_tail(&self, dst: &mut [u8]) -> usize;

    fn u8(&mut self, field: FieldSpec) -> WireCodecResult<u8>;
    fn u8_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u8>;
    fn i8(&mut self, field: FieldSpec) -> WireCodecResult<i8>;
    fn u16_be(&mut self, field: FieldSpec) -> WireCodecResult<u16>;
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
    fn u32_le(&mut self, field: FieldSpec) -> WireCodecResult<u32>;
    fn u32_le_indexed(&mut self, field: FieldSpec, index: u32) -> WireCodecResult<u32>;
    fn u64_be(&mut self, field: FieldSpec) -> WireCodecResult<u64>;
    fn u64_le(&mut self, field: FieldSpec) -> WireCodecResult<u64>;
    fn uleb128(&mut self, field: FieldSpec) -> WireCodecResult<u64>;
    fn quic_varint(&mut self, field: FieldSpec) -> WireCodecResult<u64>;

    fn array<const N: usize>(&mut self, field: FieldSpec) -> WireCodecResult<[u8; N]>;
    fn bytes(&mut self, field: FieldSpec, len: usize) -> WireCodecResult<Bytes>;
    fn bytes_indexed(&mut self, field: FieldSpec, index: u32, len: usize)
    -> WireCodecResult<Bytes>;
    fn remaining_bytes(&mut self, field: FieldSpec) -> Bytes;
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

    fn try_map_i16_be<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i16) -> Result<T, E>;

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

impl<B: Buf + Clone> ByteCursor for ByteReader<B> {
    const TRACING: bool = false;

    type Sub = ByteReader<Bytes>;
    type MsbArray<const N: usize> = OwnedMsbBitReader<[u8; N]>;
    type LsbArray<const N: usize> = OwnedLsbBitReader<[u8; N]>;
    type MsbSlice = OwnedMsbBitReader<Bytes>;
    type RbspSlice = OwnedRbspBitReader<Bytes>;

    #[inline(always)]
    fn remaining(&self) -> usize {
        ByteReader::remaining(self)
    }

    #[inline]
    fn peek_up_to(&self, dst: &mut [u8]) -> usize {
        let n = self.remaining().min(dst.len());
        if n == 0 {
            return 0;
        }
        let chunk = self.inner().chunk();
        if chunk.len() >= n {
            dst[..n].copy_from_slice(&chunk[..n]);
        } else {
            let mut forked = self.inner().clone();
            forked.copy_to_slice(&mut dst[..n]);
        }
        n
    }

    #[inline]
    fn peek_tail(&self, dst: &mut [u8]) -> usize {
        let rem = self.remaining();
        let n = rem.min(dst.len());
        if n == 0 {
            return 0;
        }
        let chunk = self.inner().chunk();
        if chunk.len() >= rem {
            dst[..n].copy_from_slice(&chunk[rem - n..rem]);
        } else {
            let mut forked = self.inner().clone();
            forked.advance(rem - n);
            forked.copy_to_slice(&mut dst[..n]);
        }
        n
    }

    #[inline(always)]
    fn u8(&mut self, _field: FieldSpec) -> WireCodecResult<u8> {
        self.read_u8()
    }

    #[inline(always)]
    fn u8_indexed(&mut self, _field: FieldSpec, _index: u32) -> WireCodecResult<u8> {
        self.read_u8()
    }

    #[inline(always)]
    fn i8(&mut self, _field: FieldSpec) -> WireCodecResult<i8> {
        self.read_i8()
    }

    #[inline(always)]
    fn u16_be(&mut self, _field: FieldSpec) -> WireCodecResult<u16> {
        self.read_u16_be()
    }

    #[inline(always)]
    fn u16_le(&mut self, _field: FieldSpec) -> WireCodecResult<u16> {
        self.read_u16_le()
    }

    #[inline(always)]
    fn u16_le_indexed(&mut self, _field: FieldSpec, _index: u32) -> WireCodecResult<u16> {
        self.read_u16_le()
    }

    #[inline(always)]
    fn i16_be(&mut self, _field: FieldSpec) -> WireCodecResult<i16> {
        self.read_i16_be()
    }

    #[inline(always)]
    fn i16_le(&mut self, _field: FieldSpec) -> WireCodecResult<i16> {
        self.read_i16_le()
    }

    #[inline(always)]
    fn u24_be(&mut self, _field: FieldSpec) -> WireCodecResult<u32> {
        self.read_u24_be()
    }

    #[inline(always)]
    fn u24_le(&mut self, _field: FieldSpec) -> WireCodecResult<u32> {
        self.read_u24_le()
    }

    #[inline(always)]
    fn u24_le_indexed(&mut self, _field: FieldSpec, _index: u32) -> WireCodecResult<u32> {
        self.read_u24_le()
    }

    #[inline(always)]
    fn i24_be(&mut self, _field: FieldSpec) -> WireCodecResult<i32> {
        self.read_i24_be()
    }

    #[inline(always)]
    fn u32_be(&mut self, _field: FieldSpec) -> WireCodecResult<u32> {
        self.read_u32_be()
    }

    #[inline(always)]
    fn u32_be_indexed(&mut self, _field: FieldSpec, _index: u32) -> WireCodecResult<u32> {
        self.read_u32_be()
    }

    #[inline(always)]
    fn u32_le(&mut self, _field: FieldSpec) -> WireCodecResult<u32> {
        self.read_u32_le()
    }

    #[inline(always)]
    fn u32_le_indexed(&mut self, _field: FieldSpec, _index: u32) -> WireCodecResult<u32> {
        self.read_u32_le()
    }

    #[inline(always)]
    fn u64_be(&mut self, _field: FieldSpec) -> WireCodecResult<u64> {
        self.read_u64_be()
    }

    #[inline(always)]
    fn u64_le(&mut self, _field: FieldSpec) -> WireCodecResult<u64> {
        self.read_u64_le()
    }

    #[inline(always)]
    fn uleb128(&mut self, _field: FieldSpec) -> WireCodecResult<u64> {
        self.read_uleb128()
    }

    #[inline(always)]
    fn quic_varint(&mut self, _field: FieldSpec) -> WireCodecResult<u64> {
        self.read_quic_varint()
    }

    #[inline(always)]
    fn array<const N: usize>(&mut self, _field: FieldSpec) -> WireCodecResult<[u8; N]> {
        self.read_array::<N>()
    }

    #[inline(always)]
    fn bytes(&mut self, _field: FieldSpec, len: usize) -> WireCodecResult<Bytes> {
        self.read_bytes(len)
    }

    #[inline(always)]
    fn bytes_indexed(
        &mut self,
        _field: FieldSpec,
        _index: u32,
        len: usize,
    ) -> WireCodecResult<Bytes> {
        self.read_bytes(len)
    }

    #[inline(always)]
    fn remaining_bytes(&mut self, _field: FieldSpec) -> Bytes {
        self.read_remaining_bytes()
    }

    #[inline(always)]
    fn advance(&mut self, _field: FieldSpec, len: usize) -> WireCodecResult<()> {
        ByteReader::advance(self, len)
    }

    #[inline(always)]
    fn try_map_u8<T, E, F>(&mut self, _field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u8) -> Result<T, E>,
    {
        f(self.read_u8()?)
    }

    #[inline(always)]
    fn try_map_u16_be<T, E, F>(&mut self, _field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u16) -> Result<T, E>,
    {
        f(self.read_u16_be()?)
    }

    #[inline(always)]
    fn try_map_i16_be<T, E, F>(&mut self, _field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i16) -> Result<T, E>,
    {
        f(self.read_i16_be()?)
    }

    #[inline(always)]
    fn try_map_i16_le<T, E, F>(&mut self, _field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i16) -> Result<T, E>,
    {
        f(self.read_i16_le()?)
    }

    #[inline(always)]
    fn try_map_u32_be<T, E, F>(&mut self, _field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u32) -> Result<T, E>,
    {
        f(self.read_u32_be()?)
    }

    #[inline(always)]
    fn try_map_u32_le<T, E, F>(&mut self, _field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u32) -> Result<T, E>,
    {
        f(self.read_u32_le()?)
    }

    #[inline(always)]
    fn try_map_array<const N: usize, T, E, F>(&mut self, _field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce([u8; N]) -> Result<T, E>,
    {
        f(self.read_array::<N>()?)
    }

    #[inline(always)]
    fn scope<Sc, T, E, F>(&mut self, _scope: Sc, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        f(self)
    }

    #[inline(always)]
    fn scope_indexed<Sc, T, E, F>(&mut self, _scope: Sc, _index: u32, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        f(self)
    }

    #[inline(always)]
    fn sub_bytes<Sc, T, E, F>(&mut self, _scope: Sc, byte_len: usize, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut ByteReader<Bytes>) -> Result<T, E>,
    {
        let mut sub = self.split_sub_reader(byte_len)?;
        f(&mut sub)
    }

    #[inline(always)]
    fn msb_fields<const N: usize, Sc, T, E, F>(&mut self, _scope: Sc, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut OwnedMsbBitReader<[u8; N]>) -> Result<T, E>,
    {
        let arr = self.read_array::<N>()?;
        let mut br = OwnedMsbBitReader::new(arr);
        f(&mut br)
    }

    #[inline(always)]
    fn lsb_fields<const N: usize, Sc, T, E, F>(&mut self, _scope: Sc, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut OwnedLsbBitReader<[u8; N]>) -> Result<T, E>,
    {
        let arr = self.read_array::<N>()?;
        let mut br = OwnedLsbBitReader::new(arr);
        f(&mut br)
    }

    #[inline(always)]
    fn msb_bits<Sc, T, E, F>(&mut self, _scope: Sc, byte_len: usize, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut OwnedMsbBitReader<Bytes>) -> Result<T, E>,
    {
        let bytes = self.read_bytes(byte_len)?;
        let mut br = OwnedMsbBitReader::new(bytes);
        f(&mut br)
    }

    #[inline(always)]
    fn rbsp_bits<Sc, T, E, F>(&mut self, _scope: Sc, byte_len: usize, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut OwnedRbspBitReader<Bytes>) -> Result<T, E>,
    {
        let bytes = self.read_bytes(byte_len)?;
        let mut br = OwnedRbspBitReader::new(bytes);
        f(&mut br)
    }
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
            self.pos = self.limit;
            let partial_bits = ((end - start) * 8) as u32;
            self.logical_bits += partial_bits;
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

    fn run_bit_subscope<S, T, E, F>(
        &mut self,
        desc: &'static FieldDescriptor,
        byte_len: usize,
        make_source: impl FnOnce(&Self, usize) -> S,
        f: F,
    ) -> Result<T, E>
    where
        S: TracedBitSource,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(&mut InspectBitReader<S>) -> Result<T, E>,
    {
        let start_byte = match self.slice_raw(desc, None, BitCoding::Group, byte_len) {
            Ok(s) => s,
            Err(e) => return Err(E::from(e)),
        };
        let end_byte = start_byte + byte_len;
        let scope_id =
            self.builder
                .enter_scope(desc, None, BitPos::from_byte(start_byte), S::BIT_ORDER);

        let source = make_source(self, start_byte);
        let taken_builder = std::mem::take(&mut self.builder);
        let mut bit_reader = InspectBitReader::new(source, start_byte as u32, taken_builder);
        let res = f(&mut bit_reader);
        let (source_after, restored_builder) = bit_reader.into_parts();
        self.builder = restored_builder;

        let escapes_in_slice = self
            .builder
            .ebsp_escapes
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
        self.logical_bits += scope_eff;

        self.builder
            .exit_scope(scope_id, scope_end, scope_eff, failed);
        res
    }
}

impl ByteCursor for InspectByteReader {
    const TRACING: bool = true;

    type Sub = InspectByteReader;
    type MsbArray<const N: usize> = InspectBitReader<OwnedMsbBitReader<[u8; N]>>;
    type LsbArray<const N: usize> = InspectBitReader<OwnedLsbBitReader<[u8; N]>>;
    type MsbSlice = InspectBitReader<OwnedMsbBitReader<Bytes>>;
    type RbspSlice = InspectBitReader<OwnedRbspBitReader<Bytes>>;

    #[inline]
    fn remaining(&self) -> usize {
        self.limit.saturating_sub(self.pos)
    }

    #[inline]
    fn peek_up_to(&self, dst: &mut [u8]) -> usize {
        let n = self.remaining().min(dst.len());
        dst[..n].copy_from_slice(&self.root[self.pos..self.pos + n]);
        n
    }

    #[inline]
    fn peek_tail(&self, dst: &mut [u8]) -> usize {
        let n = self.remaining().min(dst.len());
        dst[..n].copy_from_slice(&self.root[self.limit - n..self.limit]);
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

    fn uleb128(&mut self, field: FieldSpec) -> WireCodecResult<u64> {
        let desc = field.descriptor();
        let start = self.pos;
        let mut r = ByteReader::from_slice(&self.root[self.pos..self.limit]);
        let before = r.remaining();
        match r.read_uleb128() {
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

    fn quic_varint(&mut self, field: FieldSpec) -> WireCodecResult<u64> {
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
                let end = self.limit;
                self.pos = end;
                self.logical_bits += ((end - start) * 8) as u32;
                let span = BitSpan::from_byte_range(start, end);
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

    fn array<const N: usize>(&mut self, field: FieldSpec) -> WireCodecResult<[u8; N]> {
        let desc = field.descriptor();
        let start = self.slice_raw(desc, None, BitCoding::Blob, N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(&self.root[start..start + N]);
        self.logical_bits += (N * 8) as u32;
        let span = BitSpan::from_byte_range(start, start + N);
        self.builder.push_node(
            desc,
            None,
            span,
            BitCoding::Blob,
            SyntaxValue::BytesRange {
                start: start as u32,
                len: N as u32,
            },
            None,
            NodeStatus::Ok,
        );
        Ok(out)
    }

    fn bytes(&mut self, field: FieldSpec, len: usize) -> WireCodecResult<Bytes> {
        let desc = field.descriptor();
        let start = self.slice_raw(desc, None, BitCoding::Blob, len)?;
        let sliced = self.root.slice(start..start + len);
        self.logical_bits += (len * 8) as u32;
        let span = BitSpan::from_byte_range(start, start + len);
        self.builder.push_node(
            desc,
            None,
            span,
            BitCoding::Blob,
            SyntaxValue::BytesRange {
                start: start as u32,
                len: len as u32,
            },
            None,
            NodeStatus::Ok,
        );
        Ok(sliced)
    }

    fn bytes_indexed(
        &mut self,
        field: FieldSpec,
        index: u32,
        len: usize,
    ) -> WireCodecResult<Bytes> {
        let desc = field.descriptor();
        let start = self.slice_raw(desc, Some(index), BitCoding::Blob, len)?;
        let sliced = self.root.slice(start..start + len);
        self.logical_bits += (len * 8) as u32;
        let span = BitSpan::from_byte_range(start, start + len);
        self.builder.push_node(
            desc,
            Some(index),
            span,
            BitCoding::Blob,
            SyntaxValue::BytesRange {
                start: start as u32,
                len: len as u32,
            },
            None,
            NodeStatus::Ok,
        );
        Ok(sliced)
    }

    fn remaining_bytes(&mut self, field: FieldSpec) -> Bytes {
        let desc = field.descriptor();
        let len = self.remaining();
        let start = self.pos;
        self.pos = self.limit;
        self.logical_bits += (len * 8) as u32;
        let span = BitSpan::from_byte_range(start, start + len);
        self.builder.push_node(
            desc,
            None,
            span,
            BitCoding::Blob,
            SyntaxValue::BytesRange {
                start: start as u32,
                len: len as u32,
            },
            None,
            NodeStatus::Ok,
        );
        self.root.slice(start..start + len)
    }

    fn advance(&mut self, field: FieldSpec, len: usize) -> WireCodecResult<()> {
        let desc = field.descriptor();
        let start = self.slice_raw(desc, None, BitCoding::Blob, len)?;
        self.logical_bits += (len * 8) as u32;
        let span = BitSpan::from_byte_range(start, start + len);
        self.builder.push_node(
            desc,
            None,
            span,
            BitCoding::Blob,
            SyntaxValue::BytesRange {
                start: start as u32,
                len: len as u32,
            },
            Some(Cow::Borrowed("padding/skipped")),
            NodeStatus::Ok,
        );
        Ok(())
    }

    fn try_map_u8<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u8) -> Result<T, E>,
    {
        let desc = field.descriptor();
        let start = match self.slice_raw(desc, None, BitCoding::BytesBe(1), 1) {
            Ok(s) => s,
            Err(e) => return Err(E::from(e)),
        };
        self.logical_bits += 8;
        let raw = self.root[start];
        let span = BitSpan::from_byte_range(start, start + 1);
        match f(raw) {
            Ok(val) => {
                let meaning = val.inspect_label();
                self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::BytesBe(1),
                    SyntaxValue::UInt(u64::from(raw)),
                    meaning,
                    NodeStatus::Ok,
                );
                Ok(val)
            }
            Err(err) => {
                let id = self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::BytesBe(1),
                    SyntaxValue::UInt(u64::from(raw)),
                    None,
                    NodeStatus::Invalid,
                );
                self.builder.push_diagnostic(id, span, err.to_string());
                Err(err)
            }
        }
    }

    fn try_map_u16_be<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u16) -> Result<T, E>,
    {
        let desc = field.descriptor();
        let start = match self.slice_raw(desc, None, BitCoding::BytesBe(2), 2) {
            Ok(s) => s,
            Err(e) => return Err(E::from(e)),
        };
        self.logical_bits += 16;
        let raw = u16::from_be_bytes([self.root[start], self.root[start + 1]]);
        let span = BitSpan::from_byte_range(start, start + 2);
        match f(raw) {
            Ok(val) => {
                let meaning = val.inspect_label();
                self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::BytesBe(2),
                    SyntaxValue::UInt(u64::from(raw)),
                    meaning,
                    NodeStatus::Ok,
                );
                Ok(val)
            }
            Err(err) => {
                let id = self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::BytesBe(2),
                    SyntaxValue::UInt(u64::from(raw)),
                    None,
                    NodeStatus::Invalid,
                );
                self.builder.push_diagnostic(id, span, err.to_string());
                Err(err)
            }
        }
    }

    fn try_map_i16_be<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i16) -> Result<T, E>,
    {
        let desc = field.descriptor();
        let start = match self.slice_raw(desc, None, BitCoding::SignedBits(16), 2) {
            Ok(s) => s,
            Err(e) => return Err(E::from(e)),
        };
        self.logical_bits += 16;
        let raw = i16::from_be_bytes([self.root[start], self.root[start + 1]]);
        let span = BitSpan::from_byte_range(start, start + 2);
        match f(raw) {
            Ok(val) => {
                let meaning = val.inspect_label();
                self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::SignedBits(16),
                    SyntaxValue::Int(i64::from(raw)),
                    meaning,
                    NodeStatus::Ok,
                );
                Ok(val)
            }
            Err(err) => {
                let id = self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::SignedBits(16),
                    SyntaxValue::Int(i64::from(raw)),
                    None,
                    NodeStatus::Invalid,
                );
                self.builder.push_diagnostic(id, span, err.to_string());
                Err(err)
            }
        }
    }

    fn try_map_i16_le<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i16) -> Result<T, E>,
    {
        let desc = field.descriptor();
        let start = match self.slice_raw(desc, None, BitCoding::SignedBits(16), 2) {
            Ok(s) => s,
            Err(e) => return Err(E::from(e)),
        };
        self.logical_bits += 16;
        let raw = i16::from_le_bytes([self.root[start], self.root[start + 1]]);
        let span = BitSpan::from_byte_range(start, start + 2);
        match f(raw) {
            Ok(val) => {
                let meaning = val.inspect_label();
                self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::SignedBits(16),
                    SyntaxValue::Int(i64::from(raw)),
                    meaning,
                    NodeStatus::Ok,
                );
                Ok(val)
            }
            Err(err) => {
                let id = self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::SignedBits(16),
                    SyntaxValue::Int(i64::from(raw)),
                    None,
                    NodeStatus::Invalid,
                );
                self.builder.push_diagnostic(id, span, err.to_string());
                Err(err)
            }
        }
    }

    fn try_map_u32_be<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u32) -> Result<T, E>,
    {
        let desc = field.descriptor();
        let start = match self.slice_raw(desc, None, BitCoding::BytesBe(4), 4) {
            Ok(s) => s,
            Err(e) => return Err(E::from(e)),
        };
        self.logical_bits += 32;
        let raw = u32::from_be_bytes([
            self.root[start],
            self.root[start + 1],
            self.root[start + 2],
            self.root[start + 3],
        ]);
        let span = BitSpan::from_byte_range(start, start + 4);
        match f(raw) {
            Ok(val) => {
                let meaning = val.inspect_label();
                self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::BytesBe(4),
                    SyntaxValue::UInt(u64::from(raw)),
                    meaning,
                    NodeStatus::Ok,
                );
                Ok(val)
            }
            Err(err) => {
                let id = self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::BytesBe(4),
                    SyntaxValue::UInt(u64::from(raw)),
                    None,
                    NodeStatus::Invalid,
                );
                self.builder.push_diagnostic(id, span, err.to_string());
                Err(err)
            }
        }
    }

    fn try_map_u32_le<T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u32) -> Result<T, E>,
    {
        let desc = field.descriptor();
        let start = match self.slice_raw(desc, None, BitCoding::BytesLe(4), 4) {
            Ok(s) => s,
            Err(e) => return Err(E::from(e)),
        };
        self.logical_bits += 32;
        let raw = u32::from_le_bytes([
            self.root[start],
            self.root[start + 1],
            self.root[start + 2],
            self.root[start + 3],
        ]);
        let span = BitSpan::from_byte_range(start, start + 4);
        match f(raw) {
            Ok(val) => {
                let meaning = val.inspect_label();
                self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::BytesLe(4),
                    SyntaxValue::UInt(u64::from(raw)),
                    meaning,
                    NodeStatus::Ok,
                );
                Ok(val)
            }
            Err(err) => {
                let id = self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::BytesLe(4),
                    SyntaxValue::UInt(u64::from(raw)),
                    None,
                    NodeStatus::Invalid,
                );
                self.builder.push_diagnostic(id, span, err.to_string());
                Err(err)
            }
        }
    }

    fn try_map_array<const N: usize, T, E, F>(&mut self, field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce([u8; N]) -> Result<T, E>,
    {
        let desc = field.descriptor();
        let start = match self.slice_raw(desc, None, BitCoding::Blob, N) {
            Ok(s) => s,
            Err(e) => return Err(E::from(e)),
        };
        self.logical_bits += (N * 8) as u32;
        let mut raw = [0u8; N];
        raw.copy_from_slice(&self.root[start..start + N]);
        let span = BitSpan::from_byte_range(start, start + N);
        let val = SyntaxValue::BytesRange {
            start: start as u32,
            len: N as u32,
        };
        match f(raw) {
            Ok(mapped) => {
                let meaning = mapped.inspect_label();
                self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::Blob,
                    val,
                    meaning,
                    NodeStatus::Ok,
                );
                Ok(mapped)
            }
            Err(err) => {
                let id = self.builder.push_node(
                    desc,
                    None,
                    span,
                    BitCoding::Blob,
                    val,
                    None,
                    NodeStatus::Invalid,
                );
                self.builder.push_diagnostic(id, span, err.to_string());
                Err(err)
            }
        }
    }

    fn scope<Sc, T, E, F>(&mut self, scope: Sc, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        let start = BitPos::from_byte(self.pos);
        let before_logical = self.logical_bits;
        let id = self
            .builder
            .enter_scope(scope.scope_descriptor(), None, start, BitOrder::Msb0);
        let res = f(self);
        let end = BitPos::from_byte(self.pos);
        let eff = self.logical_bits.saturating_sub(before_logical);
        let failed = if res.is_err() {
            Some(self.builder.latest_child_failure_since(id))
        } else {
            None
        };
        self.builder.exit_scope(id, end, eff, failed);
        res
    }

    fn scope_indexed<Sc, T, E, F>(&mut self, scope: Sc, index: u32, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: FnOnce(&mut Self) -> Result<T, E>,
    {
        let start = BitPos::from_byte(self.pos);
        let before_logical = self.logical_bits;
        let id =
            self.builder
                .enter_scope(scope.scope_descriptor(), Some(index), start, BitOrder::Msb0);
        let res = f(self);
        let end = BitPos::from_byte(self.pos);
        let eff = self.logical_bits.saturating_sub(before_logical);
        let failed = if res.is_err() {
            Some(self.builder.latest_child_failure_since(id))
        } else {
            None
        };
        self.builder.exit_scope(id, end, eff, failed);
        res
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
        let scope_id =
            self.builder
                .enter_scope(desc, None, BitPos::from_byte(start_byte), BitOrder::Msb0);

        let mut child = InspectByteReader {
            root: self.root.clone(),
            pos: start_byte,
            limit: end_byte,
            logical_bits: 0,
            builder: std::mem::take(&mut self.builder),
        };
        let res = f(&mut child);
        self.builder = child.builder;
        let eff = if res.is_ok() {
            (byte_len * 8) as u32
        } else {
            child.logical_bits
        };
        self.logical_bits += eff;
        let scope_end = if res.is_ok() {
            BitPos::from_byte(end_byte)
        } else {
            BitPos::from_byte(child.pos)
        };
        let failed = if res.is_err() {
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
            N,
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
            N,
            |this, start| {
                let mut arr = [0u8; N];
                arr.copy_from_slice(&this.root[start..start + N]);
                OwnedLsbBitReader::new(arr)
            },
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
            byte_len,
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
            byte_len,
            |this, start| OwnedRbspBitReader::new_traced(this.root.slice(start..start + byte_len)),
            f,
        )
    }

    #[inline]
    fn current_byte_offset(&self) -> usize {
        self.pos
    }

    fn mount_subtree_here(&mut self, base_byte_offset: u32, subtree: SyntaxTree) {
        self.builder
            .mount_at_current_scope(base_byte_offset, subtree);
    }

    fn attach_decoded_to_last(&mut self, label: &'static str, bytes: Bytes, tree: SyntaxTree) {
        self.builder.attach_to_last_node(label, bytes, tree);
    }

    fn annotate_field<F>(&mut self, field: FieldSpec, f: F)
    where
        F: FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    {
        if let Some(node) = self.builder.last_field_mut(field) {
            (node.value, node.meaning) = f();
        }
    }

    fn label_scope<F>(&mut self, label: F)
    where
        F: FnOnce() -> Cow<'static, str>,
    {
        if let Some(scope) = self.builder.current_scope_mut() {
            scope.meaning = Some(label());
        }
    }

    fn computed<F>(&mut self, spec: ComputedSpec, f: F)
    where
        F: FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(crate::WireSchema)]
    #[wire_transient(byte)]
    #[wire_transient(other)]
    #[wire_scope(group)]
    struct Packet;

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
}
