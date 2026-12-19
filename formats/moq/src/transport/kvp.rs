use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{ByteReader, ByteWriter};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    varint::{
        QUIC_VARINT_MAX, QuicVarInt, read_varint_bytes, read_varint_u64, varint_bytes_encoded_len,
        write_varint_bytes, write_varint_u64,
    },
};

/// Maximum number of Key-Value-Pairs allowed in a single parameter or property block.
pub const MAX_KVP_COUNT: usize = 128;

/// Wire value of a MOQT `Key-Value-Pair`:
/// - Even keys (`key % 2 == 0`) carry a `vi64` integer.
/// - Odd keys (`key % 2 == 1`) carry a `vi64`-length-prefixed byte slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawParamValue {
    VarInt(u64),
    Bytes(Bytes),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawKeyValuePair {
    pub key: u64,
    pub value: RawParamValue,
}

impl RawKeyValuePair {
    pub fn even(key: u64, val: u64) -> MoqFormatResult<Self> {
        if key & 1 != 0 {
            return Err(MoqFormatError::KeyValueFormatting(format!(
                "expected even key for VarInt value, got {key:#x}"
            )));
        }
        if val > QUIC_VARINT_MAX {
            return Err(MoqFormatError::VarIntOverflow(val));
        }
        Ok(Self {
            key,
            value: RawParamValue::VarInt(val),
        })
    }

    pub fn odd(key: u64, bytes: impl Into<Bytes>) -> MoqFormatResult<Self> {
        if key & 1 != 1 {
            return Err(MoqFormatError::KeyValueFormatting(format!(
                "expected odd key for Bytes value, got {key:#x}"
            )));
        }
        Ok(Self {
            key,
            value: RawParamValue::Bytes(bytes.into()),
        })
    }

    pub fn validate(&self) -> MoqFormatResult<()> {
        if self.key > QUIC_VARINT_MAX {
            return Err(MoqFormatError::VarIntOverflow(self.key));
        }
        match (self.key & 1 == 0, &self.value) {
            (true, RawParamValue::VarInt(v)) => {
                if *v > QUIC_VARINT_MAX {
                    return Err(MoqFormatError::VarIntOverflow(*v));
                }
                Ok(())
            }
            (false, RawParamValue::Bytes(_)) => Ok(()),
            (true, RawParamValue::Bytes(_)) => Err(MoqFormatError::KeyValueFormatting(format!(
                "even key {:#x} cannot hold Bytes value",
                self.key
            ))),
            (false, RawParamValue::VarInt(_)) => Err(MoqFormatError::KeyValueFormatting(format!(
                "odd key {:#x} cannot hold VarInt value",
                self.key
            ))),
        }
    }
}

fn sorted_delta_kvps_encoded_len(sorted: &[&RawKeyValuePair]) -> MoqFormatResult<usize> {
    let mut len = 0usize;
    let mut prev_key = 0u64;
    for pair in sorted {
        pair.validate()?;
        let delta = pair.key.checked_sub(prev_key).ok_or_else(|| {
            MoqFormatError::KeyValueFormatting("non-monotonic key order".to_owned())
        })?;
        len += QuicVarInt::encoded_len(delta);
        len += match &pair.value {
            RawParamValue::VarInt(v) => QuicVarInt::encoded_len(*v),
            RawParamValue::Bytes(b) => varint_bytes_encoded_len(b),
        };
        prev_key = pair.key;
    }
    Ok(len)
}

fn write_sorted_delta_kvps(
    sorted: &[&RawKeyValuePair],
    writer: &mut ByteWriter<'_>,
) -> MoqFormatResult<()> {
    let mut prev_key = 0u64;
    for pair in sorted {
        pair.validate()?;
        let delta = pair.key.checked_sub(prev_key).ok_or_else(|| {
            MoqFormatError::KeyValueFormatting("non-monotonic key order".to_owned())
        })?;
        write_varint_u64(writer, delta)?;
        match &pair.value {
            RawParamValue::VarInt(v) => write_varint_u64(writer, *v)?,
            RawParamValue::Bytes(b) => write_varint_bytes(writer, b)?,
        }
        prev_key = pair.key;
    }
    Ok(())
}

fn encode_sorted_delta_kvps(
    pairs: &[RawKeyValuePair],
    writer: &mut ByteWriter<'_>,
) -> MoqFormatResult<()> {
    let mut sorted: Vec<&RawKeyValuePair> = pairs.iter().collect();
    sorted.sort_by_key(|p| p.key);
    write_sorted_delta_kvps(&sorted, writer)
}

fn decode_single_delta_kvp<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    prev_key: &mut u64,
    ctx: &'static str,
    block_len: usize,
) -> MoqFormatResult<RawKeyValuePair> {
    let delta = read_varint_u64(reader, ctx).map_err(|e| match e {
        MoqFormatError::UnexpectedEof { field, source } => {
            MoqFormatError::TruncatedDeltaKey { field, source }
        }
        other => other,
    })?;

    let key = prev_key.checked_add(delta).ok_or_else(|| {
        MoqFormatError::KeyValueFormatting(format!("delta key overflow in {ctx}"))
    })?;
    if key > QUIC_VARINT_MAX {
        return Err(MoqFormatError::KeyValueFormatting(format!(
            "key {key:#x} exceeds 62-bit max in {ctx}"
        )));
    }
    *prev_key = key;

    let value = if key & 1 == 0 {
        read_varint_u64(reader, ctx).map(RawParamValue::VarInt)
    } else {
        read_varint_bytes(reader, ctx).map(RawParamValue::Bytes)
    }
    .map_err(|error| match error {
        MoqFormatError::UnexpectedEof { field, source } => MoqFormatError::TruncatedKeyValue {
            field,
            key,
            block_offset: block_len - reader.remaining(),
            source,
        },
        other => other,
    })?;

    Ok(RawKeyValuePair { key, value })
}

/// Encode `Num Parameters (i)` followed by delta-encoded `Key-Value-Pair` entries.
pub fn encode_counted_kvps(
    pairs: &[RawKeyValuePair],
    writer: &mut ByteWriter<'_>,
) -> MoqFormatResult<()> {
    if pairs.len() > MAX_KVP_COUNT {
        return Err(MoqFormatError::KeyValueFormatting(format!(
            "parameter count {} exceeds limit {MAX_KVP_COUNT}",
            pairs.len()
        )));
    }
    write_varint_u64(writer, pairs.len() as u64)?;
    encode_sorted_delta_kvps(pairs, writer)
}

/// Decode `Num Parameters (i)` followed by delta-encoded `Key-Value-Pair` entries.
pub fn decode_counted_kvps<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    ctx: &'static str,
) -> MoqFormatResult<Vec<RawKeyValuePair>> {
    let block_len = reader.remaining();
    let count = read_varint_u64(reader, ctx)? as usize;
    if count > MAX_KVP_COUNT {
        return Err(MoqFormatError::KeyValueFormatting(format!(
            "parameter count {count} exceeds limit {MAX_KVP_COUNT} in {ctx}"
        )));
    }
    let mut out = Vec::with_capacity(count);
    let mut prev_key = 0u64;
    for _ in 0..count {
        let pair = decode_single_delta_kvp(reader, &mut prev_key, ctx, block_len)?;
        out.push(pair);
    }
    Ok(out)
}

/// Encode `Properties Length (i)` (byte length) followed by delta-encoded `Key-Value-Pair` entries
/// in a single pass without allocating an intermediate scratch buffer.
pub fn encode_length_prefixed_kvps(
    pairs: &[RawKeyValuePair],
    writer: &mut ByteWriter<'_>,
) -> MoqFormatResult<()> {
    if pairs.is_empty() {
        write_varint_u64(writer, 0)?;
        return Ok(());
    }
    let mut sorted: Vec<&RawKeyValuePair> = pairs.iter().collect();
    sorted.sort_by_key(|p| p.key);
    let body_len = sorted_delta_kvps_encoded_len(&sorted)?;
    writer.reserve(QuicVarInt::encoded_len(body_len as u64) + body_len);
    write_varint_u64(writer, body_len as u64)?;
    write_sorted_delta_kvps(&sorted, writer)
}

/// Decode `Properties Length (i)` (byte length) followed by delta-encoded `Key-Value-Pair` entries.
pub fn decode_length_prefixed_kvps<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    ctx: &'static str,
) -> MoqFormatResult<Vec<RawKeyValuePair>> {
    let len = read_varint_u64(reader, ctx)? as usize;
    let mut sub = reader
        .split_sub_reader(len)
        .map_err(|e| MoqFormatError::wire_field(ctx, e))?;
    decode_single_stream_kvps(&mut sub, ctx)
}

/// Encode delta-encoded `Key-Value-Pair` entries spanning the entire target buffer (no leading count).
pub fn encode_single_stream_kvps(
    pairs: &[RawKeyValuePair],
    writer: &mut ByteWriter<'_>,
) -> MoqFormatResult<()> {
    if pairs.len() > MAX_KVP_COUNT {
        return Err(MoqFormatError::KeyValueFormatting(format!(
            "parameter count {} exceeds limit {MAX_KVP_COUNT}",
            pairs.len()
        )));
    }
    encode_sorted_delta_kvps(pairs, writer)
}

/// Decode delta-encoded `Key-Value-Pair` entries spanning until the end of `reader`.
pub fn decode_single_stream_kvps<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    ctx: &'static str,
) -> MoqFormatResult<Vec<RawKeyValuePair>> {
    let block_len = reader.remaining();
    let mut out = Vec::new();
    let mut prev_key = 0u64;
    while reader.has_remaining() {
        if out.len() >= MAX_KVP_COUNT {
            return Err(MoqFormatError::KeyValueFormatting(format!(
                "property count exceeds limit {MAX_KVP_COUNT} in {ctx}"
            )));
        }
        let pair = decode_single_delta_kvp(reader, &mut prev_key, ctx, block_len)?;
        out.push(pair);
    }
    Ok(out)
}

/// Exact encoded byte count of a delta-encoded KVP list with a leading `count` varint.
pub fn counted_kvps_encoded_len(pairs: &[RawKeyValuePair]) -> usize {
    let mut sorted: Vec<&RawKeyValuePair> = pairs.iter().collect();
    sorted.sort_by_key(|p| p.key);
    let mut len = QuicVarInt::encoded_len(sorted.len() as u64);
    let mut prev = 0u64;
    for p in sorted {
        let delta = p.key.saturating_sub(prev);
        len += QuicVarInt::encoded_len(delta);
        len += match &p.value {
            RawParamValue::VarInt(v) => QuicVarInt::encoded_len(*v),
            RawParamValue::Bytes(b) => varint_bytes_encoded_len(b),
        };
        prev = p.key;
    }
    len
}
