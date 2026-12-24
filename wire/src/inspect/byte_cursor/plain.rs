//! Non-tracing path. All reads delegate directly to the underlying byte reader.
use std::fmt;

use bytes::{Buf, Bytes};

use crate::{
    byte_reader::ByteReader,
    errors::{WireCodecError, WireCodecResult},
    inspect::{
        bit_cursor::{OwnedLsbBitReader, OwnedMsbBitReader, OwnedRbspBitReader},
        tree::{FieldSpec, InspectLabel, ScopeTarget},
    },
};

use super::ByteCursor;

impl<B: Buf + Clone> ByteCursor for ByteReader<B> {
    const TRACING: bool = false;

    type Sub = ByteReader<Bytes>;
    type MsbArray<const N: usize> = OwnedMsbBitReader<[u8; N]>;
    type LsbArray<const N: usize> = OwnedLsbBitReader<[u8; N]>;
    type MsbPrefix<'a> = crate::MsbBitReader<'a>;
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
    fn u16_be_indexed(&mut self, _field: FieldSpec, _index: u32) -> WireCodecResult<u16> {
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
    fn i32_be(&mut self, _field: FieldSpec) -> WireCodecResult<i32> {
        self.read_i32_be()
    }

    #[inline(always)]
    fn i32_be_indexed(&mut self, _field: FieldSpec, _index: u32) -> WireCodecResult<i32> {
        self.read_i32_be()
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
    fn u64_be_indexed(&mut self, _field: FieldSpec, _index: u32) -> WireCodecResult<u64> {
        self.read_u64_be()
    }

    #[inline(always)]
    fn i64_be(&mut self, _field: FieldSpec) -> WireCodecResult<i64> {
        self.read_i64_be()
    }

    #[inline(always)]
    fn u64_le(&mut self, _field: FieldSpec) -> WireCodecResult<u64> {
        self.read_u64_le()
    }

    #[inline(always)]
    fn f64_be(&mut self, _field: FieldSpec) -> WireCodecResult<f64> {
        self.read_f64_be()
    }

    #[inline(always)]
    fn uleb128_bounded(&mut self, _field: FieldSpec, max_bytes: usize) -> WireCodecResult<u64> {
        self.read_uleb128_bounded(max_bytes)
    }

    #[inline(always)]
    fn vi64(&mut self, _field: FieldSpec) -> WireCodecResult<u64> {
        self.read_vi64()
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
    fn try_map_u16_le<T, E, F>(&mut self, _field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(u16) -> Result<T, E>,
    {
        f(self.read_u16_le()?)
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
    fn try_map_i32_be<T, E, F>(&mut self, _field: FieldSpec, f: F) -> Result<T, E>
    where
        T: InspectLabel,
        E: From<WireCodecError> + fmt::Display,
        F: FnOnce(i32) -> Result<T, E>,
    {
        f(self.read_i32_be()?)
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

    #[inline]
    fn table_entries<Sc, T, E, F>(
        &mut self,
        _entry_target: Sc,
        count: usize,
        decode_entry: F,
    ) -> Result<Vec<T>, E>
    where
        Sc: ScopeTarget,
        E: fmt::Display,
        F: Fn(&mut Self, u32) -> Result<T, E>,
    {
        let mut out = Vec::with_capacity(count.min(self.remaining()));
        for idx in 0..count {
            out.push(decode_entry(self, idx as u32)?);
        }
        Ok(out)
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
            let raw = child.clone().into_inner();
            Ok((raw, f(child)?))
        })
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

    #[inline]
    fn msb_prefix<const N: usize, Sc, T, E, F>(&mut self, _scope: Sc, f: F) -> Result<T, E>
    where
        Sc: ScopeTarget,
        E: From<WireCodecError> + fmt::Display,
        F: for<'a> FnOnce(&mut Self::MsbPrefix<'a>) -> Result<T, E>,
    {
        let mut bytes = [0; N];
        let len = self.peek_up_to(&mut bytes);
        let mut bits = crate::MsbBitReader::new(&bytes[..len]);
        let value = f(&mut bits)?;
        self.advance(bits.position_bits().div_ceil(8))?;
        Ok(value)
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
