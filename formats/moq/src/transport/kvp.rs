use bytes::Bytes;
use wire_codec::{
    ByteCursor, ByteWriter, FieldSpec, InspectLabel, SyntaxValue, WireInspect, WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    loc::{LocProperty, VideoFrameMarking},
    varint::write_varint_u64,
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

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "moq_key_value_pair", spec = media_standards::MOQT_23, syntax = "8.3")]
#[wire_scope(entry, doc = "One ordered key and its parity-dependent value.")]
#[wire_transient(count, doc = "Number of parameters, present only for counted lists.")]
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
    /// Encoded key delta, or an absolute type in a FETCH extension.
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
    fn read<C: ByteCursor, T: InspectLabel>(
        self,
        reader: &mut C,
        field: FieldSpec,
        ctx: &'static str,
        map: impl FnOnce(u64) -> MoqFormatResult<T>,
    ) -> MoqFormatResult<T> {
        if self == Self::Properties {
            reader.try_map_vi64(field, map)
        } else {
            reader.try_map_quic_varint(field, map)
        }
        .map_err(|e| e.at_field(ctx))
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

    // The outer record owns the byte limit. This cursor never borrows the
    // following object or its status to complete an incomplete property.
    fn decode_entries<C: ByteCursor, T>(
        self,
        reader: &mut C,
        ctx: &'static str,
        value: impl Fn(&mut C, u64, Option<usize>) -> MoqFormatResult<T>,
    ) -> MoqFormatResult<Vec<T>> {
        let f = &RawKeyValuePair::F;
        let block_len = reader.remaining();
        let count = if self == Self::CountedParameters {
            Some(self.read(reader, f.count, ctx, |n| {
                if n > MAX_KVP_COUNT as u64 {
                    return Err(MoqFormatError::KeyValueFormatting(format!(
                        "parameter count {n} exceeds limit {MAX_KVP_COUNT} in {ctx}"
                    )));
                }
                Ok(n as usize)
            })?)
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
            let next = reader.scope_indexed(f.entry, out.len() as u32, |c| {
                let key = self
                    .read(c, f.key, ctx, |delta| {
                        base.checked_add(delta)
                            .ok_or(MoqFormatError::DeltaEncodingOverflow { base, delta })
                    })
                    .map_err(|error| match error {
                        MoqFormatError::UnexpectedEof { field, source }
                            if self != Self::FetchExtensions =>
                        {
                            MoqFormatError::TruncatedDeltaKey { field, source }
                        }
                        other => other,
                    })?;
                if self != Self::FetchExtensions {
                    base = key;
                    c.computed(f.resolved_key, || (SyntaxValue::UInt(key), None));
                }
                let length = if key & 1 == 0 {
                    Ok(None)
                } else {
                    self.read(c, f.length, ctx, |raw| self.check_length(raw))
                        .map(Some)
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

    fn value<C: ByteCursor, T: InspectLabel>(
        self,
        c: &mut C,
        ctx: &'static str,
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
            None => self.read(c, field, ctx, |v| {
                convert(RawKeyValuePair {
                    key,
                    value: RawParamValue::VarInt(v),
                })
            }),
        }
    }

    fn decode<C: ByteCursor>(
        self,
        reader: &mut C,
        ctx: &'static str,
    ) -> MoqFormatResult<Vec<RawKeyValuePair>> {
        self.decode_entries(reader, ctx, |c, key, len| self.value(c, ctx, key, len, Ok))
    }

    fn decode_loc<C: ByteCursor>(
        self,
        reader: &mut C,
        ctx: &'static str,
    ) -> MoqFormatResult<Vec<LocProperty>> {
        self.decode_entries(reader, ctx, |c, key, len| {
            // The fourth marking octet is reserved for future use. Preserve
            // the complete value as an unknown property, as in from_raw.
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
                self.value(c, ctx, key, len, LocProperty::from_raw)
            }
        })
    }
}

pub(crate) fn decode_loc_properties<C: ByteCursor>(
    reader: &mut C,
) -> MoqFormatResult<Vec<LocProperty>> {
    Layout::Properties.decode_loc(reader, "loc_object_properties")
}

pub(super) fn encode_fetch_extensions(
    pairs: &[RawKeyValuePair],
    writer: &mut ByteWriter<'_>,
) -> MoqFormatResult<()> {
    Layout::FetchExtensions.encode(pairs, writer, true)
}

pub(super) fn decode_fetch_extensions<C: ByteCursor>(
    reader: &mut C,
) -> MoqFormatResult<Vec<LocProperty>> {
    Layout::FetchExtensions.decode_loc(reader, "fetch_object.properties")
}

/// Encode `Num Parameters (i)` followed by delta-encoded `Key-Value-Pair` entries.
pub fn encode_counted_kvps(
    pairs: &[RawKeyValuePair],
    writer: &mut ByteWriter<'_>,
) -> MoqFormatResult<()> {
    Layout::CountedParameters.encode(pairs, writer, false)
}

/// Decode `Num Parameters (i)` followed by delta-encoded `Key-Value-Pair` entries.
pub fn decode_counted_kvps<C: ByteCursor>(
    reader: &mut C,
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
    let len = Layout::Properties.read(reader, f.block_len, ctx, |n| {
        usize::try_from(n).map_err(|_| MoqFormatError::FieldLengthExceeded {
            field: ctx,
            length: n,
            max: usize::MAX as u64,
        })
    })?;
    reader
        .sub_bytes(f.properties, len, decode)
        .map_err(|e| e.at_field(ctx))
}

/// Encode delta-encoded `Key-Value-Pair` entries spanning the entire target buffer (no leading count).
pub fn encode_single_stream_kvps(
    pairs: &[RawKeyValuePair],
    writer: &mut ByteWriter<'_>,
) -> MoqFormatResult<()> {
    Layout::Properties.encode(pairs, writer, false)
}

/// Decode delta-encoded `Key-Value-Pair` entries spanning until the end of `reader`.
pub fn decode_single_stream_kvps<C: ByteCursor>(
    reader: &mut C,
    ctx: &'static str,
) -> MoqFormatResult<Vec<RawKeyValuePair>> {
    Layout::Properties.decode(reader, ctx)
}

/// Exact encoded byte count of a delta-encoded KVP list with a leading `count` varint.
pub fn counted_kvps_encoded_len(pairs: &[RawKeyValuePair]) -> usize {
    let layout = Layout::CountedParameters;
    layout.width(pairs.len() as u64) + layout.body_len(&layout.ordered(pairs))
}
