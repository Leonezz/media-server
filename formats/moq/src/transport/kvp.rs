use std::time::Duration;

use bytes::Bytes;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, SyntaxValue, WireInspect, WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    loc::{LocProperty, VideoFrameMarking},
    primitives::Location,
    transport::params::TrackPropertySummary,
};

/// Bounded local resource limit. Includes every possible two-octet pair
/// in a default-size control message, including unrecognized setup options.
const MAX_KVP_COUNT: usize = super::messages::DEFAULT_MAX_CONTROL_MESSAGE_SIZE as usize / 2;
const MAX_VALUE_LENGTH: u64 = u16::MAX as u64;

/// Wire value of a MOQT `Key-Value-Pair`:
/// - Even keys (`key % 2 == 0`) carry a `vi64` integer.
/// - Odd keys (`key % 2 == 1`) carry a `vi64`-length-prefixed byte slice.
#[derive(Clone, PartialEq, Eq)]
pub enum RawParamValue {
    VarInt(u64),
    Bytes(Bytes),
}

impl std::fmt::Debug for RawParamValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VarInt(_) => f.write_str("VarInt(..)"),
            Self::Bytes(bytes) => f.debug_tuple("BytesLen").field(&bytes.len()).finish(),
        }
    }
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

/// Relay-visible object facts from both property lists (§§10.1–10.2, 10.7–10.9).
/// The immutable bytes are a slice of the received body, without its length.
#[derive(Default, Clone, PartialEq, Eq)]
pub struct ObjectPropertySummary {
    pub immutable: Option<Bytes>,
    /// Explicit zero overrides a nonzero track-level value (§5.2).
    pub object_delivery_timeout: Option<Duration>,
    pub subgroup_delivery_timeout: Option<Duration>,
    pub prior_group_id_gap: Option<u64>,
    pub prior_object_id_gap: Option<u64>,
}

impl std::fmt::Debug for ObjectPropertySummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectPropertySummary")
            .field("immutable_len", &self.immutable.as_ref().map(Bytes::len))
            .field("object_delivery_timeout", &self.object_delivery_timeout)
            .field("subgroup_delivery_timeout", &self.subgroup_delivery_timeout)
            .field("prior_group_id_gap", &self.prior_group_id_gap)
            .field("prior_object_id_gap", &self.prior_object_id_gap)
            .finish()
    }
}

impl ObjectPropertySummary {
    /// Check and summarize one already delimited body at its absolute location.
    pub fn parse(raw: &Bytes, location: Location) -> MoqFormatResult<Self> {
        super::data_streams::checked_object_len(0, raw.len() as u64)?;
        let (_, summary) = decode_opaque_properties(
            &mut ByteReader::new(raw.clone()),
            Some(location),
            |_| Ok(()),
        )?;
        Ok(summary)
    }
}

/// MOQT-23 §§8.4, 10.1–10.9. Mutable and immutable properties share
/// uniqueness and scope rules, but have independent delta-key histories.
/// Only the outer list is retained. A validation-only projection to `()`
/// lets the writer check a received body without allocating a second list.
pub(crate) fn decode_opaque_properties<C: ByteCursor, T>(
    reader: &mut C,
    location: Option<Location>,
    mut project: impl FnMut(RawKeyValuePair) -> MoqFormatResult<T>,
) -> MoqFormatResult<(Vec<T>, ObjectPropertySummary)> {
    let mut rules = ObjectPropertyRules {
        seen: 0,
        location,
        summary: ObjectPropertySummary::default(),
    };
    let pairs = decode_key_value_pairs(reader, "object_properties", |c, key, len| {
        if let (TrackPropertySummary::IMMUTABLE_PROPERTIES, Some(size)) = (key, len) {
            rules
                .record(key)
                .map_err(|e| c.field_error(RawKeyValuePair::F.key, e))?;
            let (bytes, _) = c.sub_bytes_with_raw(RawKeyValuePair::F.value, size, |nested| {
                // Never recurse on an inner wrapper. Keep malformed inner
                // KVPs local to the affected track (§10.7).
                decode_key_value_pairs(nested, "immutable.object_properties", |c, key, len| {
                    rules.read_value(c, key, len).map(drop)
                })
                .map_err(|error| match error {
                    MoqFormatError::MalformedObjectProperty { .. } => error,
                    source => MoqFormatError::MalformedObjectProperty {
                        key,
                        reason: "malformed immutable properties",
                        track_alias: None,
                        source: Some(Box::new(source)),
                    },
                })
            })?;
            rules.summary.immutable = Some(bytes.clone());
            project(RawKeyValuePair::odd(key, bytes)?)
        } else {
            project(rules.read_value(c, key, len)?)
        }
    })?;
    Ok((pairs, rules.summary))
}

struct ObjectPropertyRules {
    seen: u64,
    location: Option<Location>,
    summary: ObjectPropertySummary,
}

impl ObjectPropertyRules {
    fn invalid(key: u64, reason: &'static str) -> MoqFormatError {
        MoqFormatError::MalformedObjectProperty {
            key,
            reason,
            track_alias: None,
            source: None,
        }
    }

    fn record(&mut self, key: u64) -> MoqFormatResult<()> {
        use TrackPropertySummary as P;
        match key {
            P::DEFAULT_PUBLISHER_PRIORITY
            | P::DEFAULT_PUBLISHER_GROUP_ORDER
            | P::DYNAMIC_GROUPS
            | P::MAX_CACHE_DURATION => {
                return Err(Self::invalid(key, "track-only property on an object"));
            }
            P::OBJECT_DELIVERY_TIMEOUT
            | P::SUBGROUP_DELIVERY_TIMEOUT
            | P::IMMUTABLE_PROPERTIES
            | P::PRIOR_GROUP_ID_GAP
            | P::PRIOR_OBJECT_ID_GAP => {
                let mask = 1u64 << key;
                if self.seen & mask != 0 {
                    return Err(Self::invalid(key, "duplicate or nested object property"));
                }
                self.seen |= mask;
            }
            // Unknown (including application and LOC) keys can repeat.
            _ => {}
        }
        Ok(())
    }

    fn read_value<C: ByteCursor>(
        &mut self,
        c: &mut C,
        key: u64,
        length: Option<usize>,
    ) -> MoqFormatResult<RawKeyValuePair> {
        decode_value(c, key, length, |pair| {
            self.record(key)?;
            if let (Some(location), RawParamValue::VarInt(value)) = (self.location, &pair.value) {
                match key {
                    TrackPropertySummary::OBJECT_DELIVERY_TIMEOUT => {
                        self.summary.object_delivery_timeout = Some(Duration::from_millis(*value));
                    }
                    TrackPropertySummary::SUBGROUP_DELIVERY_TIMEOUT => {
                        self.summary.subgroup_delivery_timeout =
                            Some(Duration::from_millis(*value));
                    }
                    TrackPropertySummary::PRIOR_GROUP_ID_GAP => {
                        if *value > location.group.0 {
                            return Err(Self::invalid(key, "prior group gap exceeds Group ID"));
                        }
                        self.summary.prior_group_id_gap = Some(*value);
                    }
                    TrackPropertySummary::PRIOR_OBJECT_ID_GAP => {
                        if *value > location.object.0 {
                            return Err(Self::invalid(key, "prior object gap exceeds Object ID"));
                        }
                        self.summary.prior_object_id_gap = Some(*value);
                    }
                    _ => {}
                }
            }
            Ok(pair)
        })
    }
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
