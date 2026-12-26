use bytes::Bytes;
use wire_codec::{ByteCursor, ByteWriter, InspectLabel, SyntaxValue, WireInspect, WireSchema};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    loc::{LocProperty, VideoFrameMarking},
};

/// Bounded local resource limit. Includes every possible two-octet pair
/// in a default-size control message, including unrecognized setup options.
const MAX_KVP_COUNT: usize = super::messages::DEFAULT_MAX_CONTROL_MESSAGE_SIZE as usize / 2;
const MAX_VALUE_LENGTH: u64 = u16::MAX as u64;

/// Wire value of a MOQT `Key-Value-Pair`:
/// - Even keys (`key % 2 == 0`) carry a `vi64` integer.
/// - Odd keys (`key % 2 == 1`) carry a `vi64`-length-prefixed byte slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawParamValue {
    VarInt(u64),
    Bytes(Bytes),
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "moq_key_value_pair", spec = media_standards::MOQT_23, syntax = "8.3")]
#[wire_scope(entry, doc = "One ordered key and its parity-dependent value.")]
#[wire_transient(
    block_len,
    unit = "bytes",
    doc = "Byte length of the complete properties block."
)]
#[wire_scope(properties, doc = "Ordered properties associated with one object.")]
#[wire_transient(
    length,
    unit = "bytes",
    doc = "Length of the octet string for an odd key."
)]
#[wire_computed(
    resolved_key,
    doc = "Absolute key after adding the preceding key to the encoded delta."
)]
pub struct RawKeyValuePair {
    /// Absolute key. On the wire this field carries a delta from the preceding key.
    pub key: u64,
    /// Integer for an even absolute key, length-prefixed octets for an odd key.
    pub value: RawParamValue,
}

impl InspectLabel for RawKeyValuePair {}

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
        let bytes = bytes.into();
        value_length(bytes.len() as u64)?;
        Ok(Self {
            key,
            value: RawParamValue::Bytes(bytes),
        })
    }

    pub fn validate(&self) -> MoqFormatResult<()> {
        match (self.key & 1 == 0, &self.value) {
            (true, RawParamValue::VarInt(_)) => Ok(()),
            (false, RawParamValue::Bytes(b)) => value_length(b.len() as u64).map(|_| ()),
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

fn value_length(length: u64) -> MoqFormatResult<usize> {
    if length > MAX_VALUE_LENGTH {
        return Err(MoqFormatError::FieldLengthExceeded {
            field: "kvp.value",
            length,
            max: MAX_VALUE_LENGTH,
        });
    }
    Ok(length as usize)
}

fn check_count(count: usize) -> MoqFormatResult<()> {
    if count > MAX_KVP_COUNT {
        return Err(MoqFormatError::FieldLengthExceeded {
            field: "kvp.count",
            length: count as u64,
            max: MAX_KVP_COUNT as u64,
        });
    }
    Ok(())
}

/// §8.3 — byte-delimited pairs always use vi64 deltas. Message Parameters
/// have their own per-type grammar and are deliberately not accepted here.
pub fn encode_single_stream_kvps(
    pairs: &[RawKeyValuePair],
    writer: &mut ByteWriter<'_>,
) -> MoqFormatResult<()> {
    check_count(pairs.len())?;
    for pair in pairs {
        pair.validate()?;
    }
    // Preserve the order of repeated keys. The common, already ordered case
    // needs neither a second pass over the body nor a scratch buffer.
    if pairs.is_sorted_by_key(|p| p.key) {
        write_entries(pairs.iter(), writer);
    } else {
        let mut sorted: Vec<_> = pairs.iter().collect();
        sorted.sort_by_key(|p| p.key);
        write_entries(sorted, writer);
    }
    Ok(())
}

fn write_entries<'a>(
    entries: impl IntoIterator<Item = &'a RawKeyValuePair>,
    writer: &mut ByteWriter<'_>,
) {
    let mut previous = 0;
    for pair in entries {
        writer.write_vi64(pair.key - previous);
        previous = pair.key;
        match &pair.value {
            RawParamValue::VarInt(value) => writer.write_vi64(*value),
            RawParamValue::Bytes(value) => {
                writer.write_vi64(value.len() as u64);
                writer.write_slice(value);
            }
        }
    }
}

/// The enclosing object, message or immutable-properties block owns the byte
/// boundary. A malformed pair must never consume a byte from a following block.
pub(crate) fn decode_key_value_pairs<C: ByteCursor, T>(
    reader: &mut C,
    ctx: &'static str,
    mut value: impl FnMut(&mut C, u64, Option<usize>) -> MoqFormatResult<T>,
) -> MoqFormatResult<Vec<T>> {
    let f = &RawKeyValuePair::F;
    let block_len = reader.remaining();
    let mut out = Vec::new();
    let mut base = 0u64;
    while reader.has_remaining() {
        check_count(out.len() + 1)?;
        let next = reader.scope_indexed(f.entry, out.len() as u32, |c| {
            let key = c
                .try_map_vi64(f.key, |delta| {
                    base.checked_add(delta)
                        .ok_or(MoqFormatError::DeltaEncodingOverflow { base, delta })
                })
                .map_err(|error| match error.at_field(ctx) {
                    MoqFormatError::UnexpectedEof { field, source } => {
                        MoqFormatError::TruncatedDeltaKey { field, source }
                    }
                    other => other,
                })?;
            base = key;
            c.computed(f.resolved_key, || (SyntaxValue::UInt(key), None));
            let length = if key & 1 == 0 {
                Ok(None)
            } else {
                c.try_map_vi64(f.length, value_length).map(Some)
            };
            length
                .and_then(|size| value(c, key, size))
                .map_err(|error| match error.at_field(ctx) {
                    MoqFormatError::UnexpectedEof { field, source } => {
                        MoqFormatError::TruncatedKeyValue {
                            field,
                            key,
                            block_offset: block_len - c.remaining(),
                            source,
                        }
                    }
                    other => other,
                })
        })?;
        out.push(next);
    }
    Ok(out)
}

pub(crate) fn decode_value<C: ByteCursor, T: InspectLabel>(
    c: &mut C,
    key: u64,
    length: Option<usize>,
    convert: impl FnOnce(RawKeyValuePair) -> MoqFormatResult<T>,
) -> MoqFormatResult<T> {
    let field = RawKeyValuePair::F.value;
    match length {
        Some(len) => c.try_map_bytes(field, len, |bytes| {
            convert(RawKeyValuePair {
                key,
                value: RawParamValue::Bytes(bytes),
            })
        }),
        None => c.try_map_vi64(field, |v| {
            convert(RawKeyValuePair {
                key,
                value: RawParamValue::VarInt(v),
            })
        }),
    }
}

pub(crate) fn decode_loc_properties<C: ByteCursor>(
    reader: &mut C,
) -> MoqFormatResult<Vec<LocProperty>> {
    decode_key_value_pairs(reader, "loc_object_properties", |c, key, len| {
        // Preserve an extended (four-octet) frame marking as an unknown property.
        if key == LocProperty::ID_VIDEO_FRAME_MARKING
            && let Some(size) = len
            && size != 4
        {
            c.sub_bytes(
                RawKeyValuePair::F.value,
                size,
                VideoFrameMarking::decode_wire,
            )
            .map(LocProperty::VideoFrameMarking)
        } else {
            decode_value(c, key, len, LocProperty::from_raw)
        }
    })
}

pub fn decode_single_stream_kvps<C: ByteCursor>(
    reader: &mut C,
    ctx: &'static str,
) -> MoqFormatResult<Vec<RawKeyValuePair>> {
    decode_key_value_pairs(reader, ctx, |c, key, len| decode_value(c, key, len, Ok))
}

/// Object Properties have a byte length, not an element count (§11.1.2).
pub fn encode_length_prefixed_kvps(
    pairs: &[RawKeyValuePair],
    writer: &mut ByteWriter<'_>,
) -> MoqFormatResult<()> {
    writer.try_with_vi64_len(usize::MAX, |w| encode_single_stream_kvps(pairs, w))?;
    Ok(())
}

pub fn decode_length_prefixed_kvps<C: ByteCursor>(
    reader: &mut C,
    ctx: &'static str,
) -> MoqFormatResult<Vec<RawKeyValuePair>> {
    length_prefixed(reader, ctx, |sub| decode_single_stream_kvps(sub, ctx))
}

pub(crate) fn length_prefixed<C: ByteCursor, T>(
    reader: &mut C,
    ctx: &'static str,
    decode: impl FnOnce(&mut C::Sub) -> MoqFormatResult<T>,
) -> MoqFormatResult<T> {
    let f = &RawKeyValuePair::F;
    let len = reader
        .try_map_vi64(f.block_len, |n| {
            usize::try_from(n).map_err(|_| MoqFormatError::FieldLengthExceeded {
                field: ctx,
                length: n,
                max: usize::MAX as u64,
            })
        })
        .map_err(|e| e.at_field(ctx))?;
    reader
        .sub_bytes(f.properties, len, decode)
        .map_err(|e| e.at_field(ctx))
}
