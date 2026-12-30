//! MOQT draft-23 data streams and object datagrams (§11).
mod fetch;
#[cfg(test)]
mod tests;

use std::{fmt, ops::Range};

use bytes::{Buf, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, DEFAULT_MAX_WIRE_FRAME_LEN, FieldSpec,
    InspectLabel, StructSchema, WireCodecError, WireDecode, WireDecodeWith, WireEncode,
    WireEncodeWith, WireFrame, WireInspect, WireInspectWith, WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    loc::LocProperty,
    primitives::{
        GroupId, Location, ObjectId, PublisherPriority, RequestId, SubgroupId, TrackAlias,
    },
    transport::kvp::decode_opaque_properties,
    varint::read_vi64_cursor,
};

pub use fetch::{FetchObjectRecord, FetchRangeKind, FetchStreamState};

/// Unidirectional Fetch stream header type identifier (`0x05`).
pub const STREAM_TYPE_FETCH_HEADER: u64 = 0x05;
/// Padding stream type (§11.5.1). Discard before dispatching data streams.
pub const STREAM_TYPE_PADDING: u64 = 0x132B_3E28;
/// Padding datagram type (§11.5.2). Discard before decoding objects.
pub const DATAGRAM_TYPE_PADDING: u64 = 0x132B_3E29;

// §8.1 permits non-minimal encodings. Peek through the shared vi64
// primitive to locate the low seven flag bits in the actual last octet.
const MAX_VI64_BYTES: usize = wire_codec::vi64_len(u64::MAX);

fn peek_type<C: ByteCursor>(cursor: &C) -> Option<(u64, usize)> {
    let mut bytes = [0; MAX_VI64_BYTES];
    let len = cursor.peek_up_to(&mut bytes);
    ByteReader::from_slice(&bytes[..len]).peek_vi64().ok()
}

fn read_flags<C: ByteCursor, T>(
    cursor: &mut C,
    (code, width): (u64, usize),
    field: FieldSpec,
    prefix: FieldSpec,
    read: impl for<'a> FnOnce(&mut C::MsbPrefix<'a>) -> MoqFormatResult<T>,
) -> MoqFormatResult<T> {
    cursor.msb_prefix::<MAX_VI64_BYTES, _, _, _, _>(field, |bits| {
        bits.bit_range(prefix, (width * 8 - 7) as u32)?;
        let fields = read(bits)?;
        bits.record_scope_uint(field, code);
        Ok(fields)
    })
}

/// Normative `SUBGROUP_ID_MODE` 2-bit field in `SUBGROUP_HEADER` (`bits 1..=2`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SubgroupIdMode {
    /// `0b00`: Subgroup ID omitted on wire and defaults to `SubgroupId(0)`.
    #[default]
    Zero,
    /// `0b01`: Subgroup ID omitted on wire and equals the `ObjectId` of the first object on stream.
    FirstObjectId,
    /// `0b10`: Subgroup ID is explicitly encoded in `SUBGROUP_HEADER`.
    Explicit(SubgroupId),
}

impl SubgroupIdMode {
    const ZERO: u8 = 0;
    const FIRST: u8 = 1;
    const EXPLICIT: u8 = 2;
}

// The low field-presence bits span eight blocks, one for each combination
// of FIRST_OBJECT, DEFAULT_PRIORITY and END_OF_GROUP. In every block the
// last two values select the reserved subgroup ID mode, with or without
// properties. Do not describe those two encodings as assigned.
impl wire_codec::InspectValues for UniStreamHeader {
    const TABLE: &'static wire_codec::ValueTable = {
        use wire_codec::{RefRole, ValueInfo, ValueKey, ValueStatus, ValueTable};
        const ROWS: [ValueInfo; 18] = {
            let mut rows = [ValueInfo {
                key: ValueKey::Exact(STREAM_TYPE_FETCH_HEADER),
                label: "FETCH_HEADER",
                summary: Some("Correlates this fetch stream with its request."),
                status: ValueStatus::Assigned,
                refs: &[],
            }; 18];
            let mut start = SubgroupHeader::BIT_SUBGROUP_MARKER;
            let mut i = 1;
            while start <= SubgroupHeader::KNOWN_BITS_MASK {
                let reserved = start | SubgroupHeader::MASK_SUBGROUP_ID_MODE;
                rows[i] = ValueInfo {
                    key: ValueKey::Range(start, reserved - 1),
                    label: "SUBGROUP_HEADER",
                    summary: Some(
                        "The subgroup flags select the identifier, priority and object fields.",
                    ),
                    status: ValueStatus::Assigned,
                    refs: &[],
                };
                rows[i + 1] = ValueInfo {
                    key: ValueKey::Range(reserved, reserved | SubgroupHeader::BIT_PROPERTIES),
                    label: "Reserved",
                    summary: Some("Subgroup ID mode 0b11 is reserved."),
                    status: ValueStatus::Reserved,
                    refs: &[],
                };
                start = (start + SubgroupHeader::BIT_END_OF_GROUP)
                    | SubgroupHeader::BIT_SUBGROUP_MARKER;
                i += 2;
            }
            rows[i] = ValueInfo {
                key: ValueKey::Exact(STREAM_TYPE_PADDING),
                label: "PADDING",
                summary: Some("Padding stream discarded before object dispatch."),
                status: ValueStatus::Assigned,
                refs: &[],
            };
            rows
        };
        static TABLE: ValueTable = ValueTable::new(
            "moqt.23.data_stream_type",
            &[media_standards::MOQT_23.reference(RefRole::ValueTable, Some("11"))],
            &ROWS,
        );
        &TABLE
    };
}

wire_codec::value_table! {
    SubscriptionSubgroupMode, "moqt.23.subgroup_id_mode", media_standards::MOQT_23, "11.3.1",
    [
        (Exact(SubgroupIdMode::ZERO as u64), Assigned, "Zero", "The subgroup identifier is zero."),
        (Exact(SubgroupIdMode::FIRST as u64), Assigned, "First Object ID", "Use the first transmitted object's identifier."),
        (Exact(SubgroupIdMode::EXPLICIT as u64), Assigned, "Explicit", "Read the subgroup identifier from the header."),
        (Exact(3), Reserved, "Reserved", "Reserved subgroup identifier encoding."),
    ]
}

/// `SUBGROUP_HEADER` flags and fields from MOQT draft-23, section 11.3.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, WireSchema)]
#[wire(name = "subgroup_header", spec = media_standards::MOQT_23, syntax = "11.3.1")]
#[wire_transient(vi64_prefix, domain = Contextual, doc = "The stream type's vi64 width determines how many high zero bits follow the width prefix before the seven flags.")]
#[wire_transient(
    default_priority,
    domain = Flag,
    doc = "A set bit omits the priority byte and selects the track default."
)]
#[wire_transient(subgroup_marker, domain = Fixed, doc = "The SUBGROUP_HEADER marker bit must be one.")]
#[wire_transient(
    subgroup_mode,
    values = SubscriptionSubgroupMode,
    doc = "Subgroup ID encoding selected by the two mode bits."
)]
pub struct SubgroupHeader {
    /// Track alias identifying the subscribed track.
    #[wire(domain = Identifier, direct_only, syntax = "11.3.1")]
    pub track_alias: TrackAlias,
    /// Group shared by all objects on this stream.
    #[wire(domain = Identifier, direct_only, syntax = "11.3.1")]
    pub group_id: GroupId,
    /// Explicit Subgroup ID when the mode bits equal 0b10.
    #[wire(domain = Identifier, name = "subgroup_id", direct_only, syntax = "11.3.1")]
    pub subgroup_id_mode: SubgroupIdMode,
    /// `None` when `DEFAULT_PRIORITY` bit (`0x20`) is set, inheriting track default priority.
    #[wire(domain = Numeric, direct_only, syntax = "11.3.1")]
    pub publisher_priority: Option<PublisherPriority>,
    /// `PROPERTIES` bit (`0x01`): Whether each object on this stream precedes its payload with a LOC/MOQT Properties block.
    #[wire(domain = Flag)]
    pub has_properties: bool,
    /// `END_OF_GROUP` bit (`0x08`): Whether stream FIN implicitly marks the end of `group_id`.
    #[wire(domain = Flag)]
    pub end_of_group_on_fin: bool,
    /// The first object in this stream is the first published in the subgroup.
    #[wire(domain = Flag)]
    pub first_object: bool,
}

impl SubgroupHeader {
    pub const BIT_PROPERTIES: u64 = 0x01;
    pub const MASK_SUBGROUP_ID_MODE: u64 = 0x06;
    pub const BIT_END_OF_GROUP: u64 = 0x08;
    pub const BIT_SUBGROUP_MARKER: u64 = 0x10;
    pub const BIT_DEFAULT_PRIORITY: u64 = 0x20;
    pub const BIT_FIRST_OBJECT: u64 = 0x40;
    pub const KNOWN_BITS_MASK: u64 = 0x7F;

    pub fn type_flags(&self) -> u64 {
        let mut flags = Self::BIT_SUBGROUP_MARKER;
        if self.has_properties {
            flags |= Self::BIT_PROPERTIES;
        }
        let mode = match self.subgroup_id_mode {
            SubgroupIdMode::Zero => SubgroupIdMode::ZERO,
            SubgroupIdMode::FirstObjectId => SubgroupIdMode::FIRST,
            SubgroupIdMode::Explicit(_) => SubgroupIdMode::EXPLICIT,
        };
        flags |= u64::from(mode) << 1;
        if self.first_object {
            flags |= Self::BIT_FIRST_OBJECT;
        }
        if self.end_of_group_on_fin {
            flags |= Self::BIT_END_OF_GROUP;
        }
        if self.publisher_priority.is_none() {
            flags |= Self::BIT_DEFAULT_PRIORITY;
        }
        flags
    }

    pub fn resolved_subgroup_id(&self, first_object_id: Option<ObjectId>) -> SubgroupId {
        match self.subgroup_id_mode {
            SubgroupIdMode::Zero => SubgroupId(0),
            SubgroupIdMode::FirstObjectId => SubgroupId(first_object_id.map_or(0, |o| o.0)),
            SubgroupIdMode::Explicit(id) => id,
        }
    }
}

impl WireEncode for SubgroupHeader {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_vi64(self.type_flags());
        writer.write_vi64(self.track_alias.0);
        writer.write_vi64(self.group_id.0);
        if let SubgroupIdMode::Explicit(sub_id) = self.subgroup_id_mode {
            writer.write_vi64(sub_id.0);
        }
        if let Some(prio) = self.publisher_priority {
            writer.write_u8(prio.0);
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        wire_codec::vi64_len(self.type_flags())
            + wire_codec::vi64_len(self.track_alias.0)
            + wire_codec::vi64_len(self.group_id.0)
            + match self.subgroup_id_mode {
                SubgroupIdMode::Explicit(sub_id) => wire_codec::vi64_len(sub_id.0),
                _ => 0,
            }
            + usize::from(self.publisher_priority.is_some())
    }
}

/// Unidirectional Fetch stream header (`0x05`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, WireSchema)]
#[wire(name = "fetch_header", spec = media_standards::MOQT_23, syntax = "11.4.1")]
pub struct FetchHeader {
    /// ID of the FETCH request, the subscription requesting an initial fill, or the update requesting a later fill.
    #[wire(domain = Identifier, direct_only, syntax = "11.4.1", semantics = "3.4")]
    pub request_id: RequestId,
}

impl WireEncode for FetchHeader {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_vi64(STREAM_TYPE_FETCH_HEADER);
        writer.write_vi64(self.request_id.0);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        1 + wire_codec::vi64_len(self.request_id.0)
    }
}

/// Opening header of any MOQT unidirectional data stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, WireSchema)]
#[wire(
    name = "uni_stream_header",
    spec = media_standards::MOQT_23,
    syntax = "11.3.1",
    reference(spec = media_standards::MOQT_23, clause = "11.4.1", role = syntax)
)]
#[wire_transient(
    stream_type,
    values = UniStreamHeader,
    hex,
    doc = "Unidirectional stream type varint (0x05 FETCH_HEADER, or 0b0XX1XXXX SUBGROUP_HEADER flags).",
    note = "Bit 0x10 identifies a subgroup, 0x40 signals First Object. Values above 0x7F and subgroup ID mode 0b11 are invalid."
)]
pub enum UniStreamHeader {
    Subgroup(SubgroupHeader),
    Fetch(FetchHeader),
}

impl UniStreamHeader {
    /// Non-blocking stream header parser for Sans-I/O buffers; leaves `buf` untouched if incomplete.
    #[inline]
    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        let mut reader = ByteReader::from_slice(buf);
        let Some(header) = partial_header(Self::decode_wire(&mut reader))? else {
            return Ok(None);
        };
        let len = buf.len() - reader.remaining();
        buf.advance(len);
        Ok(Some(header))
    }
}

impl WireEncode for UniStreamHeader {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::Subgroup(h) => h.encode(writer),
            Self::Fetch(h) => h.encode(writer),
        }
    }

    fn encoded_size_hint(&self) -> usize {
        match self {
            Self::Subgroup(h) => h.encoded_size_hint(),
            Self::Fetch(h) => h.encoded_size_hint(),
        }
    }
}

impl WireInspect for UniStreamHeader {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let Some((raw, width)) = peek_type(cursor).filter(|(value, _)| {
            *value != STREAM_TYPE_FETCH_HEADER && *value <= SubgroupHeader::KNOWN_BITS_MASK
        }) else {
            // A partial vi64 still goes through the cursor for a precise diagnostic.
            cursor
                .try_map_vi64(f.stream_type, |value| {
                    if value == STREAM_TYPE_FETCH_HEADER {
                        Ok(value)
                    } else {
                        Err(MoqFormatError::InvalidStreamHeader(value))
                    }
                })
                .map_err(|e| e.at_field("uni_stream.type"))?;
            let req_id =
                read_vi64_cursor(cursor, FetchHeader::F.request_id, "fetch_header.request_id")?;
            return Ok(Self::Fetch(FetchHeader {
                request_id: RequestId(req_id),
            }));
        };

        let s = &SubgroupHeader::F;
        let (first_object, default_priority, marker, end_of_group_on_fin, mode, has_properties) =
            read_flags(cursor, (raw, width), f.stream_type, s.vi64_prefix, |bits| {
                Ok((
                    bits.bit(s.first_object)?,
                    bits.bit(s.default_priority)?,
                    bits.bit(s.subgroup_marker)?,
                    bits.bit(s.end_of_group_on_fin)?,
                    bits.u8_bits(s.subgroup_mode, 2)?,
                    bits.bit(s.has_properties)?,
                ))
            })?;
        if !marker || mode > SubgroupIdMode::EXPLICIT {
            return Err(cursor.field_error(f.stream_type, MoqFormatError::InvalidStreamHeader(raw)));
        }
        let track_alias = read_vi64_cursor(cursor, s.track_alias, "subgroup_header.track_alias")?;
        let group_id = read_vi64_cursor(cursor, s.group_id, "subgroup_header.group_id")?;
        let subgroup_id_mode = match mode {
            SubgroupIdMode::ZERO => SubgroupIdMode::Zero,
            SubgroupIdMode::FIRST => SubgroupIdMode::FirstObjectId,
            SubgroupIdMode::EXPLICIT => {
                let id =
                    read_vi64_cursor(cursor, s.subgroup_id_mode, "subgroup_header.subgroup_id")?;
                SubgroupIdMode::Explicit(SubgroupId(id))
            }
            _ => unreachable!("validated subgroup mode"),
        };
        let publisher_priority = if default_priority {
            None
        } else {
            let p = cursor
                .u8(s.publisher_priority)
                .map_err(|e| MoqFormatError::wire_field("subgroup_header.priority", e))?;
            Some(PublisherPriority(p))
        };
        Ok(Self::Subgroup(SubgroupHeader {
            track_alias: TrackAlias(track_alias),
            group_id: GroupId(group_id),
            subgroup_id_mode,
            publisher_priority,
            has_properties,
            end_of_group_on_fin,
            first_object,
        }))
    }
}

impl WireDecode for UniStreamHeader {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireFrame for UniStreamHeader {
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        let mut peek = ByteReader::from_slice(buf);
        Ok(partial_header(Self::decode_wire(&mut peek))?.map(|_| buf.len() - peek.remaining()))
    }
}

// Only an incomplete outer field can be retried. A truncated KVP inside
// a fully delimited properties block is a malformed record.
fn partial_header<T>(result: MoqFormatResult<T>) -> MoqFormatResult<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(
            MoqFormatError::UnexpectedEof { .. }
            | MoqFormatError::Wire(WireCodecError::UnexpectedEof { .. }),
        ) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Subscription-only object status (§11.1.1). FETCH has its own indicators.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, InspectLabel,
)]
#[inspect(table = "moqt.23.object_status", spec = media_standards::MOQT_23, clause = "11.1.1")]
#[repr(u8)]
pub enum ObjectStatus {
    #[default]
    Normal = 0,
    #[inspect(label = "End of Group")]
    EndOfGroup = 3,
    #[inspect(label = "End of Track")]
    EndOfTrack = 4,
}

impl ObjectStatus {
    pub const fn to_wire(self) -> u64 {
        self as u64
    }

    fn checked(code: u64, properties: bool, payload: bool) -> MoqFormatResult<Self> {
        match code {
            code if code == Self::Normal.to_wire() => Ok(Self::Normal),
            code if !properties && !payload && code == Self::EndOfGroup.to_wire() => {
                Ok(Self::EndOfGroup)
            }
            code if !properties && !payload && code == Self::EndOfTrack.to_wire() => {
                Ok(Self::EndOfTrack)
            }
            _ => Err(MoqFormatError::InvalidObjectStatus {
                code,
                properties,
                payload,
            }),
        }
    }
}

/// Individual object record transmitted along an open `SUBGROUP_HEADER` stream.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "subgroup_object_record",
    spec = media_standards::MOQT_23,
    syntax = "11.3.1"
)]
#[wire_transient(
    prop_len,
    domain = Numeric,
    unit = "bytes",
    syntax = "11.1.2",
    doc = "Byte length of the object properties block (present when SUBGROUP_HEADER PROPERTIES bit is set)."
)]
#[wire_transient(
    payload_len,
    domain = Numeric,
    unit = "bytes",
    doc = "Object payload byte length (0 selects an explicit status varint instead of payload bytes)."
)]
pub struct SubgroupObjectRecord {
    /// Delta relative to `prev_object_id + 1` (or absolute `ObjectId` for the first object on stream).
    #[wire(domain = Numeric)]
    pub object_id_delta: u64,
    /// Object properties with delta-coded keys, including any LOC metadata.
    #[wire(domain = Structure, syntax = "11.1.2", reference(spec = media_standards::LOC_05, clause = "2.3", role = semantics))]
    pub properties: Vec<LocProperty>,
    /// Object status code encoded when `payload_len` is zero.
    #[wire(semantics = "11.1.1", values = ObjectStatus)]
    pub status: ObjectStatus,
    /// Raw object payload bytes (present when `payload_len > 0`).
    #[wire(domain = Opaque)]
    pub payload: Bytes,
}

impl fmt::Debug for SubgroupObjectRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubgroupObjectRecord")
            .field("object_id_delta", &self.object_id_delta)
            .field("property_count", &self.properties.len())
            .field("status", &self.status)
            .field("payload_len", &self.payload.len())
            .finish()
    }
}

pub(super) fn checked_object_len(prefix: usize, length: u64) -> MoqFormatResult<usize> {
    let max = DEFAULT_MAX_WIRE_FRAME_LEN as u64;
    let length = length.saturating_add(prefix as u64);
    if length > max {
        return Err(MoqFormatError::FieldLengthExceeded {
            field: "object",
            length,
            max,
        });
    }
    Ok(length as usize)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ObjectLayout {
    Subgroup,
    Fetch,
    Datagram,
}

/// Selects interpretation of the KVP values without changing MOQT framing.
/// Existing entry points use LOC. Relays preserve application metadata as
/// ordered [`LocProperty::Unknown`] pairs, even for keys recognized by LOC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectPropertyMode {
    Loc,
    Opaque,
}

/// Check a raw properties body against an absolute location. SUBGROUP
/// callers resolve the delta using the enclosing stream's history before
/// calling this. DATAGRAM and FETCH already carry that context internally.
pub fn validate_opaque_properties(raw: &Bytes, location: Location) -> MoqFormatResult<()> {
    super::kvp::ObjectPropertySummary::parse(raw, location).map(drop)
}

enum PropertyEncoding<'a> {
    Loc(&'a [LocProperty]),
    Opaque(&'a Bytes),
}

impl<'a> PropertyEncoding<'a> {
    fn opaque(
        raw: &'a Bytes,
        properties: &[LocProperty],
        location: Option<Location>,
    ) -> MoqFormatResult<Self> {
        checked_object_len(0, raw.len() as u64)?;
        let mismatch = || MoqFormatError::MalformedObject("properties disagree with raw KVPs");
        let mut expected = properties.iter();
        decode_opaque_properties(&mut ByteReader::new(raw.clone()), location, |pair| {
            if !properties.is_empty() && expected.next().ok_or_else(mismatch)?.to_raw()? != pair {
                return Err(mismatch());
            }
            Ok(())
        })?;
        if expected.next().is_some() {
            return Err(mismatch());
        }
        Ok(Self::Opaque(raw))
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Loc(properties) => properties.is_empty(),
            Self::Opaque(raw) => raw.is_empty(),
        }
    }

    fn write(&self, writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        match self {
            Self::Loc(properties) => LocProperty::encode_object_properties(properties, writer),
            Self::Opaque(raw) => {
                writer.write_vi64(raw.len() as u64);
                writer.write_slice(raw);
                Ok(())
            }
        }
    }
}

// Use the entire record (including the actual, possibly non-minimal vi64
// widths) for the framing budget, both in lookahead and during inspection.
fn bounded_length<C: ByteCursor>(
    cursor: &mut C,
    start: usize,
    field: FieldSpec,
    trailing: usize,
    context: &'static str,
) -> MoqFormatResult<usize> {
    let length = read_vi64_cursor(cursor, field, context)?;
    let prefix = start - cursor.remaining() + trailing;
    checked_object_len(prefix, length).map_err(|e| cursor.field_error(field, e))?;
    Ok(length as usize)
}

fn read_properties<C: ByteCursor>(
    cursor: &mut C,
    start: usize,
    layout: ObjectLayout,
    len_field: FieldSpec,
    body_field: FieldSpec,
    mode: ObjectPropertyMode,
    location: Option<Location>,
) -> MoqFormatResult<(Vec<LocProperty>, Range<usize>)> {
    let (length, body) = match layout {
        ObjectLayout::Subgroup => ("subgroup_object.prop_len", "subgroup_object.properties"),
        ObjectLayout::Fetch => ("fetch_object.prop_len", "fetch_object.properties"),
        ObjectLayout::Datagram => ("datagram.prop_len", "datagram.properties"),
    };
    let trailing = usize::from(layout != ObjectLayout::Datagram);
    let len = bounded_length(cursor, start, len_field, trailing, length)?;
    if layout == ObjectLayout::Datagram && len == 0 {
        return Err(cursor.field_error(
            len_field,
            MoqFormatError::MalformedObject("OBJECT_DATAGRAM has an empty properties block"),
        ));
    }
    let offset = start - cursor.remaining();
    let properties = cursor
        .sub_bytes(body_field, len, |body| match mode {
            ObjectPropertyMode::Loc => LocProperty::decode_object_properties_body(body),
            ObjectPropertyMode::Opaque => {
                decode_opaque_properties(body, location, |pair| Ok(LocProperty::Unknown(pair)))
                    .map(|(pairs, _)| pairs)
            }
        })
        .map_err(|e| e.at_field(body))?;
    Ok((properties, offset..offset + len))
}

// Do not reserve a full object on the strength of its length field alone.
// A properties block must leave room for at least the payload length.
fn peek_object_len(
    layout: ObjectLayout,
    mut peek: ByteReader<&[u8]>,
    size: usize,
    has_properties: bool,
) -> MoqFormatResult<Option<usize>> {
    if has_properties {
        let Some(prop_len) = peek.try_read_vi64() else {
            return Ok(None);
        };
        checked_object_len(size - peek.remaining() + 1, prop_len)?;
        if peek.advance(prop_len as usize).is_err() {
            return Ok(None);
        }
    }
    let Some(len) = peek.try_read_vi64() else {
        return Ok(None);
    };
    if layout == ObjectLayout::Subgroup && len == 0 {
        checked_object_len(size - peek.remaining(), 1)?;
        if peek.try_read_vi64().is_none() {
            return Ok(None);
        }
    }
    checked_object_len(size - peek.remaining(), len).map(Some)
}

// Keep the original property octets (including any non-minimal vi64s) for
// WireTap. Their range is captured by the very same bounded syntax cursor.
fn decode_object<T>(
    raw: &Bytes,
    decode: impl FnOnce(&mut ByteReader<Bytes>) -> MoqFormatResult<(T, Range<usize>)>,
) -> MoqFormatResult<(T, Bytes)> {
    let mut reader = ByteReader::new(raw.clone());
    let (record, properties) = decode(&mut reader)?;
    if reader.has_remaining() {
        return Err(WireCodecError::TrailingBytes(reader.remaining()).into());
    }
    Ok((record, raw.slice(properties)))
}

fn take_object<T>(
    buf: &mut BytesMut,
    len: Option<usize>,
    decode: impl FnOnce(&mut ByteReader<Bytes>) -> MoqFormatResult<(T, Range<usize>)>,
) -> MoqFormatResult<Option<(T, Bytes)>> {
    let Some(len) = len else {
        checked_object_len(buf.len(), 1)?;
        return Ok(None);
    };
    if buf.len() < len {
        return Ok(None);
    }
    let raw = buf.split_to(len).freeze();
    match decode_object(&raw, decode) {
        Ok(record) => Ok(Some(record)),
        Err(error) => {
            // Preserve the rejected frame and any suffix. Successful payloads
            // are slices of the original receive buffer.
            let mut restored = BytesMut::from(raw);
            restored.unsplit(std::mem::take(buf));
            *buf = restored;
            Err(error)
        }
    }
}

impl SubgroupObjectRecord {
    /// The first delta is absolute. Subsequent deltas count skipped Object IDs.
    pub fn object_id(&self, previous: Option<ObjectId>) -> MoqFormatResult<ObjectId> {
        Self::resolve_object_id(self.object_id_delta, previous)
    }

    fn resolve_object_id(delta: u64, previous: Option<ObjectId>) -> MoqFormatResult<ObjectId> {
        let Some(ObjectId(base)) = previous else {
            return Ok(ObjectId(delta));
        };
        base.checked_add(1)
            .and_then(|next| next.checked_add(delta))
            .map(ObjectId)
            .ok_or(MoqFormatError::DeltaEncodingOverflow { base, delta })
    }

    fn peek_header(has_properties: bool, buf: &[u8]) -> MoqFormatResult<Option<(u64, usize)>> {
        let mut peek = ByteReader::from_slice(buf);
        let Some(delta) = peek.try_read_vi64() else {
            return Ok(None);
        };
        Ok(
            peek_object_len(ObjectLayout::Subgroup, peek, buf.len(), has_properties)?
                .map(|len| (delta, len)),
        )
    }

    pub fn peek_frame_len_with(has_properties: bool, buf: &[u8]) -> MoqFormatResult<Option<usize>> {
        Ok(Self::peek_header(has_properties, buf)?.map(|(_, len)| len))
    }

    /// §3.1.4. Once a header identifies an incoming payload, the location
    /// is known even though no complete record can be consumed yet. A
    /// zero-length payload needs the entire status field before its header
    /// is complete, so an end marker can never look like an incoming object.
    pub fn pending_object_id(
        has_properties: bool,
        buf: &[u8],
        previous: Option<ObjectId>,
    ) -> MoqFormatResult<Option<ObjectId>> {
        match Self::peek_header(has_properties, buf)? {
            Some((delta, len)) if len > buf.len() => {
                Self::resolve_object_id(delta, previous).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// Non-blocking Subgroup Object parser for incremental stream buffers.
    pub fn try_decode(has_properties: bool, buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        Ok(Self::try_decode_with_raw_properties(has_properties, buf)?.map(|(record, _)| record))
    }

    /// Also retain the original properties body, excluding its length prefix.
    pub fn try_decode_with_raw_properties(
        has_properties: bool,
        buf: &mut BytesMut,
    ) -> MoqFormatResult<Option<(Self, Bytes)>> {
        Self::try_decode_mode(has_properties, buf, ObjectPropertyMode::Loc)
    }

    /// Decode one complete relay object and retain the exact properties body.
    /// Check ID gaps with [`validate_opaque_properties`] after resolving the ID.
    pub fn try_decode_opaque(
        has_properties: bool,
        buf: &mut BytesMut,
    ) -> MoqFormatResult<Option<(Self, Bytes)>> {
        Self::try_decode_mode(has_properties, buf, ObjectPropertyMode::Opaque)
    }

    fn try_decode_mode(
        has_properties: bool,
        buf: &mut BytesMut,
        mode: ObjectPropertyMode,
    ) -> MoqFormatResult<Option<(Self, Bytes)>> {
        let len = Self::peek_frame_len_with(has_properties, buf)?;
        take_object(buf, len, |reader| Self::read(reader, has_properties, mode))
    }

    /// Write a validated MOQT properties body verbatim, excluding the outer
    /// length prefix. A nonempty `properties` list must match the KVPs in order.
    pub fn encode_opaque(
        &self,
        writer: &mut ByteWriter<'_>,
        has_properties: bool,
        raw_properties: &Bytes,
    ) -> MoqFormatResult<()> {
        let properties = PropertyEncoding::opaque(raw_properties, &self.properties, None)?;
        self.write(writer, has_properties, properties)
    }
}

impl WireEncodeWith<bool> for SubgroupObjectRecord {
    type Error = MoqFormatError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        has_properties: bool,
    ) -> Result<(), Self::Error> {
        self.write(
            writer,
            has_properties,
            PropertyEncoding::Loc(&self.properties),
        )
    }
}

impl SubgroupObjectRecord {
    fn write(
        &self,
        writer: &mut ByteWriter<'_>,
        has_properties: bool,
        properties: PropertyEncoding<'_>,
    ) -> MoqFormatResult<()> {
        writer.transaction(|writer| {
            let start = writer.len();
            ObjectStatus::checked(
                self.status.to_wire(),
                !properties.is_empty(),
                !self.payload.is_empty(),
            )?;
            if !has_properties && !properties.is_empty() {
                return Err(MoqFormatError::MalformedObject(
                    "SUBGROUP_HEADER omits the properties block",
                ));
            }
            writer.write_vi64(self.object_id_delta);
            if has_properties {
                properties.write(writer)?;
            }
            writer.write_vi64(self.payload.len() as u64);
            checked_object_len(writer.len() - start, self.payload.len().max(1) as u64)?;
            if self.payload.is_empty() {
                writer.write_vi64(self.status.to_wire());
            } else {
                writer.write_slice(&self.payload);
            }
            Ok(())
        })
    }
}

impl WireInspectWith<bool> for SubgroupObjectRecord {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        has_properties: bool,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(cursor, (has_properties, ObjectPropertyMode::Loc))
    }
}

impl WireInspectWith<(bool, ObjectPropertyMode)> for SubgroupObjectRecord {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        (has_properties, mode): (bool, ObjectPropertyMode),
    ) -> MoqFormatResult<Self> {
        Self::read(cursor, has_properties, mode).map(|(record, _)| record)
    }
}

impl SubgroupObjectRecord {
    fn read<C: ByteCursor>(
        cursor: &mut C,
        has_properties: bool,
        mode: ObjectPropertyMode,
    ) -> MoqFormatResult<(Self, Range<usize>)> {
        let f = &Self::F;
        let start = cursor.remaining();
        let object_id_delta =
            read_vi64_cursor(cursor, f.object_id_delta, "subgroup_object.id_delta")?;
        let (properties, property_range) = if has_properties {
            read_properties(
                cursor,
                start,
                ObjectLayout::Subgroup,
                f.prop_len,
                f.properties,
                mode,
                None,
            )?
        } else {
            Default::default()
        };
        let payload_len = bounded_length(
            cursor,
            start,
            f.payload_len,
            0,
            "subgroup_object.payload_len",
        )?;
        let (status, payload) = if payload_len == 0 {
            checked_object_len(start - cursor.remaining(), 1)
                .map_err(|e| cursor.field_error(f.payload_len, e))?;
            let st = cursor.try_map_vi64(f.status, |code| {
                ObjectStatus::checked(code, !properties.is_empty(), false)
            })?;
            checked_object_len(start - cursor.remaining(), 0)
                .map_err(|e| cursor.field_error(f.status, e))?;
            (st, Bytes::new())
        } else {
            let data = cursor
                .bytes(f.payload, payload_len)
                .map_err(|e| MoqFormatError::wire_field("subgroup_object.payload", e))?;
            (ObjectStatus::Normal, data)
        };
        Ok((
            Self {
                object_id_delta,
                properties,
                status,
                payload,
            },
            property_range,
        ))
    }
}

impl WireDecodeWith<bool> for SubgroupObjectRecord {
    type Error = MoqFormatError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        has_properties: bool,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, has_properties)
    }
}

impl WireDecodeWith<(bool, ObjectPropertyMode)> for SubgroupObjectRecord {
    type Error = MoqFormatError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        context: (bool, ObjectPropertyMode),
    ) -> MoqFormatResult<Self> {
        Self::decode_wire_with(reader, context)
    }
}

/// Unreliable QUIC Datagram object framing (`OBJECT_DATAGRAM`, bitfield `0b00X0XXXX`).
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "object_datagram",
    spec = media_standards::MOQT_23,
    syntax = "11.2.1"
)]
#[wire_transient(vi64_prefix, domain = Contextual, doc = "The datagram type's vi64 width determines how many high zero bits follow the width prefix before the seven flags.")]
#[wire_transient(reserved_high, domain = Fixed, doc = "Fixed zero in bit 6.")]
#[wire_transient(
    status_mode,
    domain = Flag,
    doc = "The datagram carries a status instead of a payload."
)]
#[wire_transient(reserved_low, domain = Fixed, doc = "Fixed zero in bit 4.")]
#[wire_transient(default_priority, domain = Flag, doc = "The publisher priority is omitted.")]
#[wire_transient(zero_object_id, domain = Flag, doc = "Object ID zero does not occupy an ID field.")]
#[wire_transient(has_properties, domain = Flag, doc = "A nonempty properties block is present.")]
#[wire_transient(
    flags,
    domain = Bitmask,
    hex,
    doc = "OBJECT_DATAGRAM Type Flags bitfield (0x01 Properties, 0x02 EndOfGroup, 0x04 ZeroObjectId, 0x08 DefaultPriority, 0x20 Status).",
    constraint = "11.2.1",
    note = "Only bits 0x01, 0x02, 0x04, 0x08 and 0x20 may be set. Status and EndOfGroup are mutually exclusive."
)]
#[wire_transient(
    prop_len,
    domain = Numeric,
    unit = "bytes",
    syntax = "11.1.2",
    doc = "Byte length of the datagram properties block when the Properties flag is set."
)]
pub struct ObjectDatagram {
    /// Track alias identifying the subscribed track.
    #[wire(domain = Identifier)]
    pub track_alias: TrackAlias,
    /// Group identifier of the datagram object.
    #[wire(domain = Identifier)]
    pub group_id: GroupId,
    /// Object identifier (omitted on wire and implicitly 0 when ZeroObjectId bit 0x04 is set).
    #[wire(domain = Identifier)]
    pub object_id: Option<ObjectId>,
    /// Publisher delivery priority byte (0 highest .. 255 lowest), omitted when DefaultPriority bit 0x08 is set.
    #[wire(domain = Numeric)]
    pub publisher_priority: Option<PublisherPriority>,
    /// This datagram carries the last object in the group.
    #[wire(domain = Flag)]
    pub end_of_group: bool,
    /// Object properties with delta-coded keys, present when the Properties flag is set.
    #[wire(domain = Structure, syntax = "11.1.2", reference(spec = media_standards::LOC_05, clause = "2.3", role = semantics))]
    pub properties: Vec<LocProperty>,
    /// Object status code (present instead of payload when Status bit 0x20 is set).
    #[wire(semantics = "11.1.1", values = ObjectStatus)]
    pub status: ObjectStatus,
    /// Remaining datagram payload bytes (present when Status bit 0x20 is clear).
    #[wire(domain = Opaque)]
    pub payload: Bytes,
}

impl fmt::Debug for ObjectDatagram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectDatagram")
            .field("track_alias", &self.track_alias)
            .field("group_id", &self.group_id)
            .field("object_id", &self.object_id)
            .field("publisher_priority", &self.publisher_priority)
            .field("end_of_group", &self.end_of_group)
            .field("property_count", &self.properties.len())
            .field("status", &self.status)
            .field("payload_len", &self.payload.len())
            .finish()
    }
}

impl ObjectDatagram {
    pub const BIT_PROPERTIES: u64 = 0x01;
    pub const BIT_END_OF_GROUP: u64 = 0x02;
    pub const BIT_ZERO_OBJECT_ID: u64 = 0x04;
    pub const BIT_DEFAULT_PRIORITY: u64 = 0x08;
    pub const BIT_STATUS_MODE: u64 = 0x20;
    const KNOWN_BITS_MASK: u64 = Self::BIT_PROPERTIES
        | Self::BIT_END_OF_GROUP
        | Self::BIT_ZERO_OBJECT_ID
        | Self::BIT_DEFAULT_PRIORITY
        | Self::BIT_STATUS_MODE;

    fn validate_flags(flags: u64) -> MoqFormatResult<u64> {
        let conflict = Self::BIT_STATUS_MODE | Self::BIT_END_OF_GROUP;
        if flags & !Self::KNOWN_BITS_MASK != 0 || flags & conflict == conflict {
            return Err(MoqFormatError::InvalidStreamHeader(flags));
        }
        Ok(flags)
    }
}

impl WireEncode for ObjectDatagram {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.write(writer, PropertyEncoding::Loc(&self.properties))
    }
}

impl ObjectDatagram {
    /// Preserve a validated raw properties body exactly. When supplied,
    /// `self.properties` must describe the same ordered KVPs.
    pub fn encode_opaque(
        &self,
        writer: &mut ByteWriter<'_>,
        raw_properties: &Bytes,
    ) -> MoqFormatResult<()> {
        let location = Location {
            group: self.group_id,
            object: self.object_id.unwrap_or_default(),
        };
        let properties =
            PropertyEncoding::opaque(raw_properties, &self.properties, Some(location))?;
        self.write(writer, properties)
    }

    fn write(
        &self,
        writer: &mut ByteWriter<'_>,
        properties: PropertyEncoding<'_>,
    ) -> MoqFormatResult<()> {
        writer.transaction(|writer| {
            let start = writer.len();
            ObjectStatus::checked(
                self.status.to_wire(),
                !properties.is_empty(),
                !self.payload.is_empty(),
            )?;
            let is_status = self.payload.is_empty();
            let mut flags = 0u64;
            if !properties.is_empty() {
                flags |= Self::BIT_PROPERTIES;
            }
            if self.end_of_group {
                flags |= Self::BIT_END_OF_GROUP;
            }
            if self.object_id.is_none_or(|id| id.0 == 0) {
                flags |= Self::BIT_ZERO_OBJECT_ID;
            }
            if self.publisher_priority.is_none() {
                flags |= Self::BIT_DEFAULT_PRIORITY;
            }
            if is_status {
                flags |= Self::BIT_STATUS_MODE;
            }

            Self::validate_flags(flags)?;
            writer.write_vi64(flags);
            writer.write_vi64(self.track_alias.0);
            writer.write_vi64(self.group_id.0);
            if let Some(obj_id) = self.object_id
                && obj_id.0 != 0
            {
                writer.write_vi64(obj_id.0);
            }
            if let Some(prio) = self.publisher_priority {
                writer.write_u8(prio.0);
            }
            if !properties.is_empty() {
                properties.write(writer)?;
            }
            checked_object_len(writer.len() - start, self.payload.len().max(1) as u64)?;
            if is_status {
                writer.write_vi64(self.status.to_wire());
            } else {
                writer.write_slice(&self.payload);
            }
            Ok(())
        })
    }
}

impl WireInspect for ObjectDatagram {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Self::decode_wire_with(cursor, ObjectPropertyMode::Loc)
    }
}

impl WireInspectWith<ObjectPropertyMode> for ObjectDatagram {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        mode: ObjectPropertyMode,
    ) -> MoqFormatResult<Self> {
        Self::read(cursor, mode).map(|(record, _)| record)
    }
}

impl WireDecodeWith<ObjectPropertyMode> for ObjectDatagram {
    type Error = MoqFormatError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        mode: ObjectPropertyMode,
    ) -> MoqFormatResult<Self> {
        Self::decode_wire_with(reader, mode)
    }
}

impl ObjectDatagram {
    /// Decode one datagram and retain its original properties body without the length prefix.
    pub fn decode_with_raw_properties(data: Bytes) -> MoqFormatResult<(Self, Bytes)> {
        decode_object(&data, |reader| Self::read(reader, ObjectPropertyMode::Loc))
    }

    /// Decode one relay datagram without imposing an application format.
    pub fn decode_opaque(data: Bytes) -> MoqFormatResult<(Self, Bytes)> {
        decode_object(&data, |reader| {
            Self::read(reader, ObjectPropertyMode::Opaque)
        })
    }

    fn read<C: ByteCursor>(
        cursor: &mut C,
        mode: ObjectPropertyMode,
    ) -> MoqFormatResult<(Self, Range<usize>)> {
        let f = &Self::F;
        let start = cursor.remaining();
        checked_object_len(0, start as u64)?;
        let Some(flags) =
            peek_type(cursor).filter(|(value, _)| Self::validate_flags(*value).is_ok())
        else {
            let raw = read_vi64_cursor(cursor, f.flags, "datagram.flags")?;
            return Err(cursor.field_error(f.flags, MoqFormatError::InvalidStreamHeader(raw)));
        };
        let (status_mode, default_priority, zero_object_id, end_of_group, has_properties) =
            read_flags(cursor, flags, f.flags, f.vi64_prefix, |bits| {
                bits.bit(f.reserved_high)?;
                let status_mode = bits.bit(f.status_mode)?;
                bits.bit(f.reserved_low)?;
                Ok((
                    status_mode,
                    bits.bit(f.default_priority)?,
                    bits.bit(f.zero_object_id)?,
                    bits.bit(f.end_of_group)?,
                    bits.bit(f.has_properties)?,
                ))
            })?;
        let track_alias = TrackAlias(read_vi64_cursor(
            cursor,
            f.track_alias,
            "datagram.track_alias",
        )?);
        let group_id = GroupId(read_vi64_cursor(cursor, f.group_id, "datagram.group_id")?);
        let object_id = if zero_object_id {
            Some(ObjectId(0))
        } else {
            Some(ObjectId(read_vi64_cursor(
                cursor,
                f.object_id,
                "datagram.object_id",
            )?))
        };
        let publisher_priority = if default_priority {
            None
        } else {
            let p = cursor
                .u8(f.publisher_priority)
                .map_err(|e| MoqFormatError::wire_field("datagram.priority", e))?;
            Some(PublisherPriority(p))
        };
        let (properties, property_range) = if has_properties {
            read_properties(
                cursor,
                start,
                ObjectLayout::Datagram,
                f.prop_len,
                f.properties,
                mode,
                Some(Location {
                    group: group_id,
                    object: object_id.unwrap_or_default(),
                }),
            )
            .map_err(|mut error| {
                if let MoqFormatError::MalformedObjectProperty {
                    track_alias: alias, ..
                } = &mut error
                {
                    *alias = Some(track_alias);
                }
                error
            })?
        } else {
            Default::default()
        };
        let (status, payload) = if status_mode {
            let st = cursor.try_map_vi64(f.status, |code| {
                ObjectStatus::checked(code, !properties.is_empty(), false)
            })?;
            if cursor.has_remaining() {
                return Err(cursor.field_error(
                    f.status,
                    MoqFormatError::InvalidObjectStatus {
                        code: st.to_wire(),
                        properties: has_properties,
                        payload: true,
                    },
                ));
            }
            (st, Bytes::new())
        } else if !cursor.has_remaining() {
            return Err(cursor.field_error(
                f.flags,
                MoqFormatError::MalformedObject(
                    "zero-length OBJECT_DATAGRAM must carry an explicit status",
                ),
            ));
        } else {
            (ObjectStatus::Normal, cursor.remaining_bytes(f.payload))
        };

        Ok((
            Self {
                track_alias,
                group_id,
                object_id,
                publisher_priority,
                end_of_group,
                properties,
                status,
                payload,
            },
            property_range,
        ))
    }
}

impl WireDecode for ObjectDatagram {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}
