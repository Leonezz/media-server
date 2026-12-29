//! Stateful FETCH object serialization, draft-ietf-moq-transport-23 §§3.2, 11.4.
use std::{borrow::Cow, fmt, ops::Range};

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, SyntaxValue,
    WireDecodeWith, WireInspectWith, WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    loc::LocProperty,
    primitives::{GroupId, Location, ObjectId, PublisherPriority, SubgroupId},
    transport::params::GroupOrder,
    varint::read_vi64_cursor,
};

use super::{
    ObjectLayout, ObjectPropertyMode, PropertyEncoding, bounded_length, checked_object_len,
    partial_header, peek_object_len, read_flags, read_properties, take_object,
};

/// End-of-range indicators in Table 8. Each includes its decoded endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "moqt.23.fetch_range_kind", spec = media_standards::MOQT_23, clause = "11.4.2")]
#[repr(u64)]
pub enum FetchRangeKind {
    #[inspect(label = "End of Non-Existent Range")]
    NonExistent = 0x8C,
    #[inspect(label = "End of Unknown Range")]
    Unknown = 0x10C,
    #[inspect(label = "End of Timed-Out Range")]
    TimedOut = 0x20C,
    #[inspect(label = "End of Gone Range")]
    Gone = 0x40C,
}

impl TryFrom<u64> for FetchRangeKind {
    type Error = MoqFormatError;

    fn try_from(code: u64) -> MoqFormatResult<Self> {
        match code {
            x if x == Self::NonExistent as u64 => Ok(Self::NonExistent),
            x if x == Self::Unknown as u64 => Ok(Self::Unknown),
            x if x == Self::TimedOut as u64 => Ok(Self::TimedOut),
            x if x == Self::Gone as u64 => Ok(Self::Gone),
            _ => Err(MoqFormatError::MalformedObject(
                "unknown FETCH serialization indicator",
            )),
        }
    }
}

impl From<FetchRangeKind> for u64 {
    fn from(kind: FetchRangeKind) -> Self {
        kind as u64
    }
}

/// A complete FETCH entry. Positions are absolute, including after an explicit gap.
/// Unmarked gaps depend on the request's range filters and on stream FIN (§3.2.2).
#[derive(Clone, PartialEq, Eq)]
pub enum FetchObjectRecord {
    Object {
        group_id: GroupId,
        /// Datagram delivery has no Subgroup ID, even when the two low flag bits are nonzero.
        subgroup_id: Option<SubgroupId>,
        object_id: ObjectId,
        publisher_priority: PublisherPriority,
        properties: Vec<LocProperty>,
        payload: Bytes,
    },
    EndOfRange {
        kind: FetchRangeKind,
        end: Location,
    },
    EndOfGroup,
    EndOfTrack,
}

impl fmt::Debug for FetchObjectRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Object {
                group_id,
                subgroup_id,
                object_id,
                publisher_priority,
                properties,
                payload,
            } => f
                .debug_struct("Object")
                .field("group_id", group_id)
                .field("subgroup_id", subgroup_id)
                .field("object_id", object_id)
                .field("publisher_priority", publisher_priority)
                .field("property_count", &properties.len())
                .field("payload_len", &payload.len())
                .finish(),
            Self::EndOfRange { kind, end } => f
                .debug_struct("EndOfRange")
                .field("kind", kind)
                .field("end", end)
                .finish(),
            Self::EndOfGroup => f.write_str("EndOfGroup"),
            Self::EndOfTrack => f.write_str("EndOfTrack"),
        }
    }
}

/// An end-of-range indicator advances the position, but not these fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ObjectHistory {
    // A descending FETCH may continue into earlier groups after End of
    // Track, but cannot declare a lower group to be the end of the track.
    first_group: GroupId,
    subgroup_id: Option<SubgroupId>,
    publisher_priority: PublisherPriority,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Previous {
    Start,
    Object(Location),
    Range(Location),
    EndOfGroup(GroupId),
    EndOfTrack(GroupId),
}

impl Previous {
    fn location(self) -> Option<Location> {
        match self {
            Self::Start => None,
            Self::Object(loc) | Self::Range(loc) => Some(loc),
            Self::EndOfGroup(group) | Self::EndOfTrack(group) => Some(Location {
                group,
                object: ObjectId(u64::MAX),
            }),
        }
    }
}

/// Compression context for exactly one FETCH stream, initialized with the
/// requested order. It never retains the payload or properties of a prior object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchStreamState {
    order: GroupOrder,
    previous: Previous,
    last_object: Option<ObjectHistory>,
}

impl FetchStreamState {
    pub const fn new(order: GroupOrder) -> Self {
        Self {
            order,
            previous: Previous::Start,
            last_object: None,
        }
    }

    /// Consume one complete entry. Incomplete or invalid input leaves both
    /// the stream context and the buffered bytes unchanged.
    pub fn try_decode(&mut self, buf: &mut BytesMut) -> MoqFormatResult<Option<FetchObjectRecord>> {
        Ok(self
            .try_decode_with_raw_properties(buf)?
            .map(|(record, _)| record))
    }

    /// Also retain the original properties body (empty for indicators), excluding its byte length.
    pub fn try_decode_with_raw_properties(
        &mut self,
        buf: &mut BytesMut,
    ) -> MoqFormatResult<Option<(FetchObjectRecord, Bytes)>> {
        self.try_decode_mode(buf, ObjectPropertyMode::Loc)
    }

    /// Consume a complete relay entry and retain its raw properties body.
    /// Incomplete or invalid input leaves the buffer and history unchanged.
    pub fn try_decode_opaque(
        &mut self,
        buf: &mut BytesMut,
    ) -> MoqFormatResult<Option<(FetchObjectRecord, Bytes)>> {
        self.try_decode_mode(buf, ObjectPropertyMode::Opaque)
    }

    fn try_decode_mode(
        &mut self,
        buf: &mut BytesMut,
        mode: ObjectPropertyMode,
    ) -> MoqFormatResult<Option<(FetchObjectRecord, Bytes)>> {
        let mut peek = ByteReader::from_slice(buf);
        let Some(header) = partial_header(self.read_header(&mut peek))? else {
            return Ok(None);
        };
        let header_len = buf.len() - peek.remaining();
        let (record, raw_properties) = match header {
            Header::Indicator(record) => {
                buf.advance(header_len);
                (record, Bytes::new())
            }
            Header::Object(object) => {
                let len =
                    peek_object_len(ObjectLayout::Fetch, peek, buf.len(), object.has_properties)?;
                let Some(record) = take_object(buf, len, |reader| {
                    let start = reader.remaining();
                    reader.advance(header_len)?;
                    object.read_body(reader, start, mode)
                })?
                else {
                    return Ok(None);
                };
                record
            }
        };
        self.commit(&record);
        Ok(Some((record, raw_properties)))
    }

    /// Write one record and update compression history only on success.
    pub fn encode(
        &mut self,
        record: &FetchObjectRecord,
        writer: &mut ByteWriter<'_>,
    ) -> MoqFormatResult<()> {
        self.write(record, writer, None)
    }

    /// Write one entry preserving the validated properties body verbatim.
    /// Indicators require an empty body. A nonempty object properties list
    /// must match the raw KVPs in order.
    pub fn encode_opaque(
        &mut self,
        record: &FetchObjectRecord,
        writer: &mut ByteWriter<'_>,
        raw_properties: &Bytes,
    ) -> MoqFormatResult<()> {
        self.write(record, writer, Some(raw_properties))
    }

    /// Validate the next relay record and advance the same compression history
    /// as an encode, without assembling or copying its wire payload.
    pub fn validate_opaque(
        &mut self,
        record: &FetchObjectRecord,
        raw_properties: &Bytes,
    ) -> MoqFormatResult<()> {
        self.prepare(record, Some(raw_properties))?;
        self.commit(record);
        Ok(())
    }

    fn write(
        &mut self,
        record: &FetchObjectRecord,
        writer: &mut ByteWriter<'_>,
        raw_properties: Option<&Bytes>,
    ) -> MoqFormatResult<()> {
        let wire = self.prepare(record, raw_properties)?;
        writer.transaction(|writer| wire.write(writer))?;
        self.commit(record);
        Ok(())
    }

    fn prepare<'a>(
        &self,
        record: &'a FetchObjectRecord,
        raw_properties: Option<&'a Bytes>,
    ) -> MoqFormatResult<PreparedEntry<'a>> {
        if raw_properties.is_some_and(|raw| !raw.is_empty())
            && !matches!(record, FetchObjectRecord::Object { .. })
        {
            return Err(MoqFormatError::MalformedObject(
                "FETCH indicator with properties",
            ));
        }
        self.check_transition(match record {
            FetchObjectRecord::EndOfGroup => Some(Indicator::EndOfGroup),
            FetchObjectRecord::EndOfTrack => Some(Indicator::EndOfTrack),
            _ => None,
        })?;
        Ok(match record {
            FetchObjectRecord::Object {
                group_id,
                subgroup_id,
                object_id,
                publisher_priority,
                properties,
                payload,
            } => {
                let location = Location {
                    group: *group_id,
                    object: *object_id,
                };
                let (group_id_delta, object_id_delta) = self.object_deltas(location)?;
                let properties = match raw_properties {
                    Some(raw) => PropertyEncoding::opaque(raw, properties, Some(location))?,
                    None => PropertyEncoding::Loc(properties),
                };
                let previous = self.last_object;
                let subgroup_id =
                    Subgroup::select(*subgroup_id, previous.and_then(|p| p.subgroup_id));
                let publisher_priority = (previous.map(|p| p.publisher_priority)
                    != Some(*publisher_priority))
                .then_some(*publisher_priority);
                let wire = ObjectWire {
                    group_id_delta,
                    subgroup_id,
                    object_id_delta,
                    publisher_priority,
                    properties,
                    payload,
                };
                if let Some(raw) = raw_properties {
                    wire.check_opaque_len(raw)?;
                }
                PreparedEntry::Object(wire)
            }
            FetchObjectRecord::EndOfRange { kind, end } => {
                let (group, object) = self.range_deltas(*end)?;
                PreparedEntry::Range(*kind, group, object)
            }
            FetchObjectRecord::EndOfGroup => PreparedEntry::EndOfGroup,
            FetchObjectRecord::EndOfTrack => PreparedEntry::EndOfTrack,
        })
    }

    fn check_transition(&self, indicator: Option<Indicator>) -> MoqFormatResult<()> {
        if matches!(self.previous, Previous::EndOfTrack(_)) && self.order == GroupOrder::Ascending {
            return Err(MoqFormatError::MalformedObject(
                "FETCH continued beyond End of Track",
            ));
        }
        if matches!(
            indicator,
            Some(Indicator::EndOfGroup | Indicator::EndOfTrack)
        ) && !matches!(self.previous, Previous::Object(_))
        {
            return Err(MoqFormatError::MalformedObject(
                "FETCH end marker must follow an object",
            ));
        }
        if matches!(indicator, Some(Indicator::EndOfTrack))
            && let (Previous::Object(location), Some(history)) = (self.previous, self.last_object)
            && history.first_group > location.group
        {
            return Err(MoqFormatError::MalformedObject(
                "FETCH End of Track precedes a received group",
            ));
        }
        Ok(())
    }

    fn commit(&mut self, record: &FetchObjectRecord) {
        self.previous = match record {
            FetchObjectRecord::Object {
                group_id,
                subgroup_id,
                object_id,
                publisher_priority,
                ..
            } => {
                self.last_object = Some(ObjectHistory {
                    first_group: self
                        .last_object
                        .map_or(*group_id, |prior| prior.first_group),
                    subgroup_id: *subgroup_id,
                    publisher_priority: *publisher_priority,
                });
                Previous::Object(Location {
                    group: *group_id,
                    object: *object_id,
                })
            }
            FetchObjectRecord::EndOfRange { end, .. } => Previous::Range(*end),
            FetchObjectRecord::EndOfGroup | FetchObjectRecord::EndOfTrack => {
                let Previous::Object(location) = self.previous else {
                    unreachable!("end marker checked before commit")
                };
                if matches!(record, FetchObjectRecord::EndOfTrack) {
                    Previous::EndOfTrack(location.group)
                } else {
                    Previous::EndOfGroup(location.group)
                }
            }
        };
    }

    fn group_distance(&self, base: GroupId, next: GroupId) -> MoqFormatResult<u64> {
        match self.order {
            GroupOrder::Ascending => next.0.checked_sub(base.0),
            GroupOrder::Descending => base.0.checked_sub(next.0),
        }
        .ok_or(MoqFormatError::MalformedObject("FETCH groups out of order"))
    }

    fn object_deltas(&self, next: Location) -> MoqFormatResult<(Option<u64>, Option<u64>)> {
        let Some(prev) = self.previous.location() else {
            return Ok((Some(next.group.0), Some(next.object.0)));
        };
        let group = self.group_distance(prev.group, next.group)?.checked_sub(1);
        // The implicit +1 is valid even across a group change. An explicit
        // delta within the same group has a +2 bias instead (§11.4.1.1).
        let object = if prev.object.0.checked_add(1) == Some(next.object.0) {
            None
        } else if group.is_some() {
            Some(next.object.0)
        } else {
            Some(object_distance(prev.object, next.object, 2)?)
        };
        Ok((group, object))
    }

    fn range_deltas(&self, next: Location) -> MoqFormatResult<(u64, u64)> {
        let Some(prev) = self.previous.location() else {
            return Ok((next.group.0, next.object.0));
        };
        let group = self.group_distance(prev.group, next.group)?;
        let object = if group == 0 {
            object_distance(prev.object, next.object, 1)?
        } else {
            next.object.0
        };
        Ok((group, object))
    }

    fn resolve_group(&self, prev: GroupId, delta: u64, bias: u64) -> MoqFormatResult<u64> {
        let base = prev.0;
        delta
            .checked_add(bias)
            .and_then(|distance| match self.order {
                GroupOrder::Ascending => base.checked_add(distance),
                GroupOrder::Descending => base.checked_sub(distance),
            })
            .ok_or(MoqFormatError::DeltaEncodingOverflow { base, delta })
    }
}

fn object_distance(prev: ObjectId, next: ObjectId, bias: u64) -> MoqFormatResult<u64> {
    next.0
        .checked_sub(prev.0)
        .and_then(|d| d.checked_sub(bias))
        .ok_or(MoqFormatError::MalformedObject(
            "FETCH object IDs must increase within a group",
        ))
}

fn increment(base: u64, delta: u64, bias: u64) -> MoqFormatResult<u64> {
    base.checked_add(delta)
        .and_then(|v| v.checked_add(bias))
        .ok_or(MoqFormatError::DeltaEncodingOverflow { base, delta })
}

const END_OF_GROUP: u64 = 0x80;
const END_OF_TRACK: u64 = 0x81;

#[derive(Clone, Copy)]
enum Indicator {
    EndOfGroup,
    EndOfTrack,
    Range(FetchRangeKind),
}

impl InspectLabel for Indicator {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        match self {
            Self::EndOfGroup => Some(Cow::Borrowed("End of Group")),
            Self::EndOfTrack => Some(Cow::Borrowed("End of Track")),
            Self::Range(kind) => kind.inspect_label(),
        }
    }
}

/// Table 9, together with Table 10's datagram override.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Subgroup {
    Zero,
    Prior,
    Next,
    Explicit(SubgroupId),
    Datagram,
}

impl Subgroup {
    const ZERO: u8 = 0x00;
    const PRIOR: u8 = 0x01;
    const NEXT: u8 = 0x02;
    const EXPLICIT: u8 = 0x03;

    fn select(current: Option<SubgroupId>, prior: Option<SubgroupId>) -> Self {
        match current {
            None => Self::Datagram,
            Some(SubgroupId(0)) => Self::Zero,
            Some(id) if prior == Some(id) => Self::Prior,
            Some(id) if prior.and_then(|p| p.0.checked_add(1)) == Some(id.0) => Self::Next,
            Some(id) => Self::Explicit(id),
        }
    }
}

wire_codec::value_table! {
    SerializationType, "moqt.23.fetch_serialization", media_standards::MOQT_23, "11.4.1",
    [
        (Range(0, END_OF_GROUP - 1), Assigned, "Object", "Seven serialization bits describe which fields follow."),
        (Exact(END_OF_GROUP), Assigned, "End of Group", "No more objects in this group."),
        (Exact(END_OF_TRACK), Assigned, "End of Track", "No later objects in this track."),
        (Exact(FetchRangeKind::NonExistent as u64), Assigned, "End of Non-Existent Range", "Through this location the requested objects do not exist."),
        (Exact(FetchRangeKind::Unknown as u64), Assigned, "End of Unknown Range", "Availability is unknown through this location."),
        (Exact(FetchRangeKind::TimedOut as u64), Assigned, "End of Timed-Out Range", "Retrieval timed out through this location."),
        (Exact(FetchRangeKind::Gone as u64), Assigned, "End of Gone Range", "Objects through this location are no longer available."),
    ]
}

wire_codec::value_table! {
    FetchSubgroupMode, "moqt.23.fetch_subgroup_mode", media_standards::MOQT_23, "11.4.1.1",
    [
        (Exact(Subgroup::ZERO as u64), Assigned, "Zero", "Use subgroup zero unless the Datagram bit is set."),
        (Exact(Subgroup::PRIOR as u64), Assigned, "Prior", "Reuse the preceding subgroup unless the Datagram bit is set."),
        (Exact(Subgroup::NEXT as u64), Assigned, "Next", "Increment the preceding subgroup unless the Datagram bit is set."),
        (Exact(Subgroup::EXPLICIT as u64), Assigned, "Explicit", "Read the subgroup identifier unless the Datagram bit is set."),
    ]
}

#[derive(WireSchema)]
#[wire(name = "fetch_object_record", spec = media_standards::MOQT_23, syntax = "11.4.1")]
#[wire_transient(serialization_flags, values = SerializationType, hex, syntax = "11.4.1.1",
    reference(spec = media_standards::MOQT_23, clause = "11.4.2", role = syntax),
    doc = "Object field presence and subgroup coding, or a range or end indicator.")]
#[wire_transient(
    prop_len,
    domain = Numeric,
    unit = "bytes",
    syntax = "11.1.2",
    doc = "Length of the bounded properties block."
)]
#[wire_transient(
    payload_len,
    domain = Numeric,
    unit = "bytes",
    doc = "Payload length. An empty FETCH object ends at this field."
)]
#[wire_computed(
    group_id,
    domain = Identifier,
    semantics = "11.4.1.1",
    reference(spec = media_standards::MOQT_23, clause = "11.4.2.1", role = semantics),
    doc = "Absolute Group ID of the object or range endpoint, resolved in the requested group order."
)]
#[wire_computed(
    object_id,
    domain = Identifier,
    semantics = "11.4.1.1",
    reference(spec = media_standards::MOQT_23, clause = "11.4.2.1", role = semantics),
    doc = "Absolute Object ID of the object or range endpoint within its group."
)]
#[wire_computed(
    resolved_subgroup_id,
    domain = Identifier,
    semantics = "11.4.1.1",
    reference(spec = media_standards::MOQT_23, clause = "11.4.2.2", role = semantics),
    doc = "Subgroup ID after applying the serialization mode, absent for datagram delivery."
)]
#[wire_computed(
    resolved_priority,
    domain = Numeric,
    semantics = "11.4.1.1",
    reference(spec = media_standards::MOQT_23, clause = "11.4.2.2", role = semantics),
    doc = "Publisher priority carried by this object or inherited from the preceding object."
)]
struct ObjectWire<'a> {
    /// Group ID delta, or the absolute ID for the first entry.
    #[wire(domain = Numeric, syntax = "11.4.1.1", reference(spec = media_standards::MOQT_23, clause = "11.4.2.1", role = syntax))]
    group_id_delta: Option<u64>,
    /// Explicit Subgroup ID, only for mode 3 without the Datagram bit.
    #[wire(domain = Identifier, syntax = "11.4.1.1")]
    subgroup_id: Subgroup,
    /// Object ID delta, or the absolute ID at the start of a group.
    #[wire(domain = Numeric, syntax = "11.4.1.1", reference(spec = media_standards::MOQT_23, clause = "11.4.2.1", role = syntax))]
    object_id_delta: Option<u64>,
    /// Publisher priority octet present when the Priority flag is set.
    #[wire(domain = Numeric, syntax = "11.4.1.1")]
    publisher_priority: Option<PublisherPriority>,
    /// Object properties with delta-coded keys, including any LOC metadata.
    #[wire(domain = Structure, syntax = "11.1.2", reference(spec = media_standards::LOC_05, clause = "2.3", role = semantics))]
    properties: PropertyEncoding<'a>,
    /// Unmodified object payload.
    #[wire(domain = Opaque)]
    payload: &'a [u8],
}

enum PreparedEntry<'a> {
    Object(ObjectWire<'a>),
    Range(FetchRangeKind, u64, u64),
    EndOfGroup,
    EndOfTrack,
}

impl PreparedEntry<'_> {
    fn write(&self, writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        match self {
            Self::Object(wire) => wire.write(writer)?,
            Self::Range(kind, group, object) => {
                writer.write_vi64((*kind).into());
                writer.write_vi64(*group);
                writer.write_vi64(*object);
            }
            Self::EndOfGroup => writer.write_vi64(END_OF_GROUP),
            Self::EndOfTrack => writer.write_vi64(END_OF_TRACK),
        }
        Ok(())
    }
}

impl ObjectWire<'_> {
    fn deltas(&self) -> impl Iterator<Item = u64> {
        let subgroup = match self.subgroup_id {
            Subgroup::Explicit(id) => Some(id.0),
            _ => None,
        };
        [self.group_id_delta, subgroup, self.object_id_delta]
            .into_iter()
            .flatten()
    }

    fn check_opaque_len(&self, raw: &Bytes) -> MoqFormatResult<()> {
        use wire_codec::vi64_len;

        let properties = if raw.is_empty() {
            0
        } else {
            vi64_len(raw.len() as u64) + raw.len()
        };
        let header = vi64_len(self.flags().into())
            + self.deltas().map(vi64_len).sum::<usize>()
            + usize::from(self.publisher_priority.is_some())
            + properties
            + vi64_len(self.payload.len() as u64);
        checked_object_len(header, self.payload.len() as u64).map(drop)
    }

    fn flags(&self) -> u8 {
        let mut flags = match self.subgroup_id {
            Subgroup::Zero => Subgroup::ZERO,
            Subgroup::Prior => Subgroup::PRIOR,
            Subgroup::Next => Subgroup::NEXT,
            Subgroup::Explicit(_) => Subgroup::EXPLICIT,
            Subgroup::Datagram => ObjectFlags::DATAGRAM,
        };
        if self.object_id_delta.is_some() {
            flags |= ObjectFlags::OBJECT_DELTA;
        }
        if self.group_id_delta.is_some() {
            flags |= ObjectFlags::GROUP_DELTA;
        }
        if self.publisher_priority.is_some() {
            flags |= ObjectFlags::PRIORITY;
        }
        if !self.properties.is_empty() {
            flags |= ObjectFlags::PROPERTIES;
        }
        flags
    }

    fn write(&self, writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        let start = writer.len();
        writer.write_vi64(self.flags().into());
        for delta in self.deltas() {
            writer.write_vi64(delta);
        }
        if let Some(priority) = self.publisher_priority {
            writer.write_u8(priority.0);
        }
        if !self.properties.is_empty() {
            self.properties.write(writer)?;
        }
        writer.write_vi64(self.payload.len() as u64);
        checked_object_len(writer.len() - start, self.payload.len() as u64)?;
        writer.write_slice(self.payload);
        Ok(())
    }
}

#[derive(WireSchema)]
#[wire(name = "fetch_serialization_flags", spec = media_standards::MOQT_23, syntax = "11.4.1.1")]
#[wire_transient(
    vi64_prefix,
    domain = Contextual,
    doc = "The serialization flags' vi64 width determines how many high zero bits follow the width prefix before the seven flags."
)]
struct ObjectFlags {
    /// Datagram delivery overrides the two subgroup bits.
    #[wire(domain = Flag)]
    datagram: bool,
    /// A byte-delimited properties block precedes the payload length.
    #[wire(domain = Flag)]
    properties: bool,
    /// A priority octet is present.
    #[wire(domain = Flag)]
    priority: bool,
    /// A Group ID delta is present.
    #[wire(domain = Flag)]
    group_delta: bool,
    /// An Object ID delta is present.
    #[wire(domain = Flag)]
    object_delta: bool,
    /// Table 9 subgroup encoding, ignored for datagrams.
    #[wire(values = FetchSubgroupMode)]
    subgroup_mode: u8,
}

impl ObjectFlags {
    const OBJECT_DELTA: u8 = 0x04;
    const GROUP_DELTA: u8 = 0x08;
    const PRIORITY: u8 = 0x10;
    const PROPERTIES: u8 = 0x20;
    const DATAGRAM: u8 = 0x40;

    fn read<C: ByteCursor>(cursor: &mut C, width: usize) -> MoqFormatResult<Self> {
        let f = &Self::F;
        read_flags(
            cursor,
            width,
            ObjectWire::F.serialization_flags,
            f.vi64_prefix,
            |b| {
                Ok(Self {
                    datagram: b.bit(f.datagram)?,
                    properties: b.bit(f.properties)?,
                    priority: b.bit(f.priority)?,
                    group_delta: b.bit(f.group_delta)?,
                    object_delta: b.bit(f.object_delta)?,
                    subgroup_mode: b.u8_bits(f.subgroup_mode, 2)?,
                })
            },
        )
    }
}

enum Header {
    Object(ObjectHeader),
    Indicator(FetchObjectRecord),
}

struct ObjectHeader {
    location: Location,
    subgroup_id: Option<SubgroupId>,
    publisher_priority: PublisherPriority,
    has_properties: bool,
}

impl ObjectHeader {
    fn read_body<C: ByteCursor>(
        self,
        cursor: &mut C,
        start: usize,
        mode: ObjectPropertyMode,
    ) -> MoqFormatResult<(FetchObjectRecord, Range<usize>)> {
        let f = &ObjectWire::F;
        let (properties, property_range) = if self.has_properties {
            read_properties(
                cursor,
                start,
                ObjectLayout::Fetch,
                f.prop_len,
                f.properties,
                mode,
                Some(self.location),
            )?
        } else {
            Default::default()
        };
        let len = bounded_length(cursor, start, f.payload_len, 0, "fetch_object.payload_len")?;
        let payload = if len == 0 {
            Bytes::new()
        } else {
            cursor
                .bytes(f.payload, len)
                .map_err(|e| MoqFormatError::wire_field("fetch_object.payload", e))?
        };
        Ok((
            FetchObjectRecord::Object {
                group_id: self.location.group,
                subgroup_id: self.subgroup_id,
                object_id: self.location.object,
                publisher_priority: self.publisher_priority,
                properties,
                payload,
            },
            property_range,
        ))
    }
}

impl FetchStreamState {
    fn read_header<C: ByteCursor>(&self, cursor: &mut C) -> MoqFormatResult<Header> {
        let f = &ObjectWire::F;
        let Some((_, width)) = super::peek_type(cursor).filter(|(value, _)| *value < END_OF_GROUP)
        else {
            // Includes incomplete vi64s: the cursor retains their exact diagnostic span.
            let indicator = cursor
                .try_map_vi64(f.serialization_flags, |code| {
                    let indicator = match code {
                        END_OF_GROUP => Indicator::EndOfGroup,
                        END_OF_TRACK => Indicator::EndOfTrack,
                        _ => Indicator::Range(FetchRangeKind::try_from(code)?),
                    };
                    self.check_transition(Some(indicator))?;
                    Ok::<_, MoqFormatError>(indicator)
                })
                .map_err(|e| e.at_field("fetch_object.serialization_flags"))?;
            let record = match indicator {
                Indicator::EndOfGroup => FetchObjectRecord::EndOfGroup,
                Indicator::EndOfTrack => FetchObjectRecord::EndOfTrack,
                Indicator::Range(kind) => {
                    let group = self.read_group(cursor, 0)?;
                    let object = self.read_object(cursor, group, 1)?;
                    FetchObjectRecord::EndOfRange {
                        kind,
                        end: Location { group, object },
                    }
                }
            };
            return Ok(Header::Indicator(record));
        };

        let flags = ObjectFlags::read(cursor, width)?;
        let invalid_flags = |e| cursor.field_error(f.serialization_flags, e);
        self.validate_flags(&flags).map_err(invalid_flags)?;
        let previous = self.previous.location();
        let group = if flags.group_delta {
            self.read_group(cursor, 1)?
        } else {
            previous.expect("checked the group reference").group
        };
        let subgroup_id = self.read_subgroup(cursor, &flags)?;
        let object = if flags.object_delta {
            self.read_object(cursor, group, 2)?
        } else {
            let base = previous.expect("checked the object reference").object.0;
            let id =
                increment(base, 0, 1).map_err(|e| cursor.field_error(f.serialization_flags, e))?;
            cursor.computed(f.object_id, || (SyntaxValue::UInt(id), None));
            ObjectId(id)
        };
        let publisher_priority = if flags.priority {
            PublisherPriority(
                cursor
                    .u8(f.publisher_priority)
                    .map_err(|e| MoqFormatError::wire_field("fetch_object.priority", e))?,
            )
        } else {
            self.last_object
                .expect("checked the priority reference")
                .publisher_priority
        };
        if !flags.group_delta {
            cursor.computed(f.group_id, || (SyntaxValue::UInt(group.0), None));
        }
        if let Some(subgroup_id) = subgroup_id {
            cursor.computed(f.resolved_subgroup_id, || {
                (SyntaxValue::UInt(subgroup_id.0), None)
            });
        }
        cursor.computed(f.resolved_priority, || {
            (SyntaxValue::UInt(publisher_priority.0.into()), None)
        });
        Ok(Header::Object(ObjectHeader {
            location: Location { group, object },
            subgroup_id,
            publisher_priority,
            has_properties: flags.properties,
        }))
    }

    fn validate_flags(&self, flags: &ObjectFlags) -> MoqFormatResult<()> {
        self.check_transition(None)?;
        if self.previous == Previous::Start && !(flags.group_delta && flags.object_delta) {
            return Err(MoqFormatError::MalformedObject(
                "first FETCH entry needs both IDs",
            ));
        }
        if !flags.priority && self.last_object.is_none() {
            return Err(MoqFormatError::MalformedObject(
                "FETCH has no prior priority",
            ));
        }
        if !flags.datagram
            && matches!(flags.subgroup_mode, Subgroup::PRIOR | Subgroup::NEXT)
            && self.last_object.and_then(|p| p.subgroup_id).is_none()
        {
            return Err(MoqFormatError::MalformedObject(
                "FETCH has no prior subgroup",
            ));
        }
        Ok(())
    }

    fn read_group<C: ByteCursor>(&self, cursor: &mut C, bias: u64) -> MoqFormatResult<GroupId> {
        let f = &ObjectWire::F;
        let id = cursor
            .try_map_vi64(f.group_id_delta, |delta| match self.previous.location() {
                Some(prev) => self.resolve_group(prev.group, delta, bias),
                None => Ok(delta),
            })
            .map_err(|e| e.at_field("fetch_object.group_id_delta"))?;
        cursor.computed(f.group_id, || (SyntaxValue::UInt(id), None));
        Ok(GroupId(id))
    }

    fn read_object<C: ByteCursor>(
        &self,
        cursor: &mut C,
        group: GroupId,
        bias: u64,
    ) -> MoqFormatResult<ObjectId> {
        let f = &ObjectWire::F;
        let id = cursor
            .try_map_vi64(f.object_id_delta, |delta| match self.previous.location() {
                Some(prev) if prev.group == group => increment(prev.object.0, delta, bias),
                _ => Ok(delta),
            })
            .map_err(|e| e.at_field("fetch_object.object_id_delta"))?;
        cursor.computed(f.object_id, || (SyntaxValue::UInt(id), None));
        Ok(ObjectId(id))
    }

    fn read_subgroup<C: ByteCursor>(
        &self,
        cursor: &mut C,
        flags: &ObjectFlags,
    ) -> MoqFormatResult<Option<SubgroupId>> {
        if flags.datagram {
            return Ok(None);
        }
        let f = &ObjectWire::F;
        let id = match flags.subgroup_mode {
            Subgroup::ZERO => 0,
            Subgroup::EXPLICIT => {
                read_vi64_cursor(cursor, f.subgroup_id, "fetch_object.subgroup_id")?
            }
            Subgroup::PRIOR | Subgroup::NEXT => {
                let base = self
                    .last_object
                    .and_then(|p| p.subgroup_id)
                    .expect("checked the subgroup reference")
                    .0;
                increment(base, u64::from(flags.subgroup_mode == Subgroup::NEXT), 0)
                    .map_err(|e| cursor.field_error(f.serialization_flags, e))?
            }
            _ => unreachable!("two-bit subgroup encoding"),
        };
        Ok(Some(SubgroupId(id)))
    }
}

/// Borrowed context lets exact and prefix inspection validate without committing
/// history. Only FetchStreamState::try_decode commits the next stream position.
impl WireInspectWith<&FetchStreamState> for FetchObjectRecord {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &ObjectWire::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        state: &FetchStreamState,
    ) -> MoqFormatResult<Self> {
        Self::decode_wire_with(cursor, (state, ObjectPropertyMode::Loc))
    }
}

impl WireInspectWith<(&FetchStreamState, ObjectPropertyMode)> for FetchObjectRecord {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &ObjectWire::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        (state, mode): (&FetchStreamState, ObjectPropertyMode),
    ) -> MoqFormatResult<Self> {
        let start = cursor.remaining();
        match state.read_header(cursor)? {
            Header::Indicator(record) => Ok(record),
            Header::Object(object) => object
                .read_body(cursor, start, mode)
                .map(|(record, _)| record),
        }
    }
}

impl WireDecodeWith<&FetchStreamState> for FetchObjectRecord {
    type Error = MoqFormatError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        state: &FetchStreamState,
    ) -> MoqFormatResult<Self> {
        Self::decode_wire_with(reader, state)
    }
}

impl WireDecodeWith<(&FetchStreamState, ObjectPropertyMode)> for FetchObjectRecord {
    type Error = MoqFormatError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        context: (&FetchStreamState, ObjectPropertyMode),
    ) -> MoqFormatResult<Self> {
        Self::decode_wire_with(reader, context)
    }
}
