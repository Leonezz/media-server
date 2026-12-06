use tokio_util::bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    varint::{
        QUIC_VARINT_MAX, QuicVarInt, read_varint_bytes, varint_bytes_encoded_len,
        write_varint_bytes,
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

fn encode_sorted_delta_kvps<B: BufMut>(
    pairs: &[RawKeyValuePair],
    buf: &mut B,
) -> MoqFormatResult<()> {
    let mut sorted: Vec<&RawKeyValuePair> = pairs.iter().collect();
    sorted.sort_by_key(|p| p.key);

    let mut prev_key = 0u64;
    for pair in sorted {
        pair.validate()?;
        let delta = pair.key.checked_sub(prev_key).ok_or_else(|| {
            MoqFormatError::KeyValueFormatting("non-monotonic key order".to_owned())
        })?;
        QuicVarInt::new(delta)?.write_buf(buf)?;
        match &pair.value {
            RawParamValue::VarInt(v) => QuicVarInt::new(*v)?.write_buf(buf)?,
            RawParamValue::Bytes(b) => write_varint_bytes(buf, b)?,
        }
        prev_key = pair.key;
    }
    Ok(())
}

fn decode_single_delta_kvp(
    buf: &mut Bytes,
    prev_key: &mut u64,
    ctx: &'static str,
) -> MoqFormatResult<RawKeyValuePair> {
    let delta = QuicVarInt::read_buf(buf, ctx)
        .map_err(|e| match e {
            MoqFormatError::UnexpectedEof(_) => {
                MoqFormatError::KeyValueFormatting(format!("truncated delta key in {ctx}"))
            }
            other => other,
        })?
        .0;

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
        let v = QuicVarInt::read_buf(buf, ctx)
            .map_err(|_| {
                MoqFormatError::KeyValueFormatting(format!("truncated varint value for {key:#x}"))
            })?
            .0;
        RawParamValue::VarInt(v)
    } else {
        let b = read_varint_bytes(buf, ctx).map_err(|_| {
            MoqFormatError::KeyValueFormatting(format!("truncated bytes value for {key:#x}"))
        })?;
        RawParamValue::Bytes(b)
    };

    Ok(RawKeyValuePair { key, value })
}

/// Encode `Num Parameters (i)` followed by delta-encoded `Key-Value-Pair` entries.
pub fn encode_counted_kvps<B: BufMut>(
    pairs: &[RawKeyValuePair],
    buf: &mut B,
) -> MoqFormatResult<()> {
    if pairs.len() > MAX_KVP_COUNT {
        return Err(MoqFormatError::KeyValueFormatting(format!(
            "parameter count {} exceeds limit {MAX_KVP_COUNT}",
            pairs.len()
        )));
    }
    QuicVarInt::new(pairs.len() as u64)?.write_buf(buf)?;
    encode_sorted_delta_kvps(pairs, buf)
}

/// Decode `Num Parameters (i)` followed by delta-encoded `Key-Value-Pair` entries.
pub fn decode_counted_kvps(
    buf: &mut Bytes,
    ctx: &'static str,
) -> MoqFormatResult<Vec<RawKeyValuePair>> {
    let count = QuicVarInt::read_buf(buf, ctx)?.0 as usize;
    if count > MAX_KVP_COUNT {
        return Err(MoqFormatError::KeyValueFormatting(format!(
            "parameter count {count} exceeds limit {MAX_KVP_COUNT} in {ctx}"
        )));
    }
    let mut out = Vec::with_capacity(count);
    let mut prev_key = 0u64;
    for _ in 0..count {
        out.push(decode_single_delta_kvp(buf, &mut prev_key, ctx)?);
    }
    Ok(out)
}

/// Encode `Properties Length (i)` (byte length) followed by delta-encoded `Key-Value-Pair` entries.
pub fn encode_length_prefixed_kvps<B: BufMut>(
    pairs: &[RawKeyValuePair],
    buf: &mut B,
) -> MoqFormatResult<()> {
    if pairs.is_empty() {
        QuicVarInt::ZERO.write_buf(buf)?;
        return Ok(());
    }
    let mut inner = BytesMut::with_capacity(pairs.len() * 8);
    encode_sorted_delta_kvps(pairs, &mut inner)?;
    write_varint_bytes(buf, &inner)
}

/// Decode `Properties Length (i)` (byte length) followed by delta-encoded `Key-Value-Pair` entries.
pub fn decode_length_prefixed_kvps(
    buf: &mut Bytes,
    ctx: &'static str,
) -> MoqFormatResult<Vec<RawKeyValuePair>> {
    let mut block = read_varint_bytes(buf, ctx)?;
    decode_single_stream_kvps(&mut block, ctx)
}

/// Encode delta-encoded `Key-Value-Pair` entries spanning the entire target buffer (no leading count).
pub fn encode_single_stream_kvps<B: BufMut>(
    pairs: &[RawKeyValuePair],
    buf: &mut B,
) -> MoqFormatResult<()> {
    if pairs.len() > MAX_KVP_COUNT {
        return Err(MoqFormatError::KeyValueFormatting(format!(
            "parameter count {} exceeds limit {MAX_KVP_COUNT}",
            pairs.len()
        )));
    }
    encode_sorted_delta_kvps(pairs, buf)
}

/// Decode delta-encoded `Key-Value-Pair` entries spanning until the end of `buf`.
pub fn decode_single_stream_kvps(
    buf: &mut Bytes,
    ctx: &'static str,
) -> MoqFormatResult<Vec<RawKeyValuePair>> {
    let mut out = Vec::new();
    let mut prev_key = 0u64;
    while buf.has_remaining() {
        if out.len() >= MAX_KVP_COUNT {
            return Err(MoqFormatError::KeyValueFormatting(format!(
                "property count exceeds limit {MAX_KVP_COUNT} in {ctx}"
            )));
        }
        out.push(decode_single_delta_kvp(buf, &mut prev_key, ctx)?);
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
