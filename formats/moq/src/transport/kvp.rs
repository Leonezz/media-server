use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{ByteReader, ByteWriter};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    varint::{read_varint_u64, write_varint_u64},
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
        match (self.key & 1 == 0, &self.value) {
            (true, RawParamValue::VarInt(_)) => Ok(()),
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

/// Draft-14 FETCH carries absolute extension types. Draft-16 parameters and
/// draft-23 properties use deltas but differ in their integer encoding.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    FetchExtensions,
    CountedParameters,
    Properties,
}

impl Layout {
    fn read<B: Buf + Clone>(
        self,
        reader: &mut ByteReader<B>,
        ctx: &'static str,
    ) -> MoqFormatResult<u64> {
        if self == Self::Properties {
            reader
                .read_vi64()
                .map_err(|e| MoqFormatError::wire_field(ctx, e))
        } else {
            read_varint_u64(reader, ctx)
        }
    }

    fn write(self, writer: &mut ByteWriter<'_>, value: u64) -> MoqFormatResult<()> {
        if self == Self::Properties {
            writer.write_vi64(value);
            Ok(())
        } else {
            write_varint_u64(writer, value)
        }
    }

    fn width(self, value: u64) -> usize {
        if self == Self::Properties {
            wire_codec::vi64_len(value)
        } else {
            wire_codec::quic_varint_len(value)
        }
    }

    fn check_length(self, length: u64) -> MoqFormatResult<usize> {
        let max = u64::from(u16::MAX);
        if length > max {
            return Err(if self == Self::Properties {
                MoqFormatError::FieldLengthExceeded {
                    field: "kvp.value",
                    length,
                    max,
                }
            } else {
                MoqFormatError::MessageTooLarge(usize::try_from(length).unwrap_or(usize::MAX))
            });
        }
        Ok(length as usize)
    }

    fn ordered(self, pairs: &[RawKeyValuePair]) -> Vec<&RawKeyValuePair> {
        let mut items: Vec<_> = pairs.iter().collect();
        if self != Self::FetchExtensions {
            items.sort_by_key(|p| p.key);
        }
        items
    }

    fn entries<'a>(
        self,
        items: &'a [&'a RawKeyValuePair],
    ) -> impl Iterator<Item = (u64, &'a RawParamValue)> {
        let mut prev = 0;
        items.iter().map(move |pair| {
            let key = pair.key - prev;
            if self != Self::FetchExtensions {
                prev = pair.key;
            }
            (key, &pair.value)
        })
    }

    fn body_len(self, items: &[&RawKeyValuePair]) -> usize {
        self.entries(items)
            .map(|(key, value)| {
                self.width(key)
                    + match value {
                        RawParamValue::VarInt(v) => self.width(*v),
                        RawParamValue::Bytes(b) => self.width(b.len() as u64) + b.len(),
                    }
            })
            .sum()
    }

    fn encode(
        self,
        pairs: &[RawKeyValuePair],
        writer: &mut ByteWriter<'_>,
        with_length: bool,
    ) -> MoqFormatResult<()> {
        if pairs.len() > MAX_KVP_COUNT {
            return Err(MoqFormatError::KeyValueFormatting(format!(
                "too many pairs: {}",
                pairs.len()
            )));
        }
        for pair in pairs {
            pair.validate()?;
            if let RawParamValue::Bytes(b) = &pair.value {
                self.check_length(b.len() as u64)?;
            }
        }
        let items = self.ordered(pairs);
        writer.transaction(|writer| {
            if with_length {
                self.write(writer, self.body_len(&items) as u64)?;
            } else if self == Self::CountedParameters {
                self.write(writer, items.len() as u64)?;
            }
            for (key, value) in self.entries(&items) {
                self.write(writer, key)?;
                match value {
                    RawParamValue::VarInt(v) => self.write(writer, *v)?,
                    RawParamValue::Bytes(b) => {
                        self.write(writer, b.len() as u64)?;
                        writer.write_slice(b);
                    }
                }
            }
            Ok(())
        })
    }

    fn decode<B: Buf + Clone>(
        self,
        reader: &mut ByteReader<B>,
        ctx: &'static str,
    ) -> MoqFormatResult<Vec<RawKeyValuePair>> {
        let block_len = reader.remaining();
        let count = if self == Self::CountedParameters {
            let n = self.read(reader, ctx)?;
            if n > MAX_KVP_COUNT as u64 {
                return Err(MoqFormatError::KeyValueFormatting(format!(
                    "parameter count {n} exceeds limit {MAX_KVP_COUNT} in {ctx}"
                )));
            }
            Some(n as usize)
        } else {
            None
        };
        let mut out = Vec::with_capacity(count.unwrap_or(0));
        let mut base = 0u64;
        while count.map_or_else(|| reader.has_remaining(), |n| out.len() < n) {
            if out.len() >= MAX_KVP_COUNT {
                return Err(MoqFormatError::KeyValueFormatting(format!(
                    "property count exceeds limit {MAX_KVP_COUNT} in {ctx}"
                )));
            }
            let delta = self.read(reader, ctx).map_err(|e| match e {
                MoqFormatError::UnexpectedEof { field, source }
                    if self != Self::FetchExtensions =>
                {
                    MoqFormatError::TruncatedDeltaKey { field, source }
                }
                other => other,
            })?;
            let key = base
                .checked_add(delta)
                .ok_or(MoqFormatError::DeltaEncodingOverflow { base, delta })?;
            if self != Self::FetchExtensions {
                base = key;
            }
            let value = if key & 1 == 0 {
                self.read(reader, ctx).map(RawParamValue::VarInt)
            } else {
                self.read(reader, ctx).and_then(|length| {
                    let len = self.check_length(length)?;
                    reader
                        .read_bytes(len)
                        .map(RawParamValue::Bytes)
                        .map_err(|e| MoqFormatError::wire_field(ctx, e))
                })
            }
            .map_err(|error| match error {
                MoqFormatError::UnexpectedEof { field, source } => {
                    MoqFormatError::TruncatedKeyValue {
                        field,
                        key,
                        block_offset: block_len - reader.remaining(),
                        source,
                    }
                }
                other => other,
            })?;
            out.push(RawKeyValuePair { key, value });
        }
        Ok(out)
    }
}

pub(super) fn encode_fetch_extensions(
    pairs: &[RawKeyValuePair],
    writer: &mut ByteWriter<'_>,
) -> MoqFormatResult<()> {
    Layout::FetchExtensions.encode(pairs, writer, true)
}

pub(super) fn decode_fetch_extensions<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
) -> MoqFormatResult<Vec<RawKeyValuePair>> {
    Layout::FetchExtensions.decode(reader, "fetch_object.properties")
}

/// Encode `Num Parameters (i)` followed by delta-encoded `Key-Value-Pair` entries.
pub fn encode_counted_kvps(
    pairs: &[RawKeyValuePair],
    writer: &mut ByteWriter<'_>,
) -> MoqFormatResult<()> {
    Layout::CountedParameters.encode(pairs, writer, false)
}

/// Decode `Num Parameters (i)` followed by delta-encoded `Key-Value-Pair` entries.
pub fn decode_counted_kvps<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    ctx: &'static str,
) -> MoqFormatResult<Vec<RawKeyValuePair>> {
    Layout::CountedParameters.decode(reader, ctx)
}

/// Encode `Properties Length (vi64)` (byte length) followed by delta-encoded `Key-Value-Pair` entries
/// in a single pass without allocating an intermediate scratch buffer.
pub fn encode_length_prefixed_kvps(
    pairs: &[RawKeyValuePair],
    writer: &mut ByteWriter<'_>,
) -> MoqFormatResult<()> {
    Layout::Properties.encode(pairs, writer, true)
}

/// Decode `Properties Length (vi64)` (byte length) followed by delta-encoded `Key-Value-Pair` entries.
pub fn decode_length_prefixed_kvps<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    ctx: &'static str,
) -> MoqFormatResult<Vec<RawKeyValuePair>> {
    let n = Layout::Properties.read(reader, ctx)?;
    let len = usize::try_from(n).map_err(|_| MoqFormatError::FieldLengthExceeded {
        field: ctx,
        length: n,
        max: usize::MAX as u64,
    })?;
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
    Layout::Properties.encode(pairs, writer, false)
}

/// Decode delta-encoded `Key-Value-Pair` entries spanning until the end of `reader`.
pub fn decode_single_stream_kvps<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    ctx: &'static str,
) -> MoqFormatResult<Vec<RawKeyValuePair>> {
    Layout::Properties.decode(reader, ctx)
}

/// Exact encoded byte count of a delta-encoded KVP list with a leading `count` varint.
pub fn counted_kvps_encoded_len(pairs: &[RawKeyValuePair]) -> usize {
    let layout = Layout::CountedParameters;
    layout.width(pairs.len() as u64) + layout.body_len(&layout.ordered(pairs))
}
