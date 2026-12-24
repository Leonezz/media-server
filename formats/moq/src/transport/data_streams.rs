use serde::{Deserialize, Serialize};
use tokio_util::{
    bytes::{Buf, Bytes, BytesMut},
    codec::Decoder,
};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, DEFAULT_MAX_WIRE_FRAME_LEN, FramedWireCodec, InspectLabel,
    InspectValues, StructSchema, ValueInfo, ValueKey, ValueStatus, ValueTable, WireCodecError,
    WireDecode, WireDecodeWith, WireEncode, WireEncodeWith, WireFrame, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    loc::LocProperty,
    primitives::{GroupId, ObjectId, PublisherPriority, RequestId, SubgroupId, TrackAlias},
    varint::{read_varint_u64_cursor, read_vi64_cursor, write_varint_u64},
};

/// Unidirectional Fetch stream header type identifier (`0x05`).
pub const STREAM_TYPE_FETCH_HEADER: u64 = 0x05;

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

/// `SUBGROUP_HEADER` flags and fields from MOQT draft-23, section 11.3.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SubgroupHeader {
    pub track_alias: TrackAlias,
    pub group_id: GroupId,
    pub subgroup_id_mode: SubgroupIdMode,
    /// `None` when `DEFAULT_PRIORITY` bit (`0x20`) is set, inheriting track default priority.
    pub publisher_priority: Option<PublisherPriority>,
    /// `PROPERTIES` bit (`0x01`): Whether each object on this stream precedes its payload with a LOC/MOQT Properties block.
    pub has_properties: bool,
    /// `END_OF_GROUP` bit (`0x08`): Whether stream FIN implicitly marks the end of `group_id`.
    pub end_of_group_on_fin: bool,
    /// The first object in this stream is the first published in the subgroup.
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

    fn mode_bits(raw_type: u64) -> MoqFormatResult<u64> {
        let mode = (raw_type & Self::MASK_SUBGROUP_ID_MODE) >> 1;
        if raw_type & !Self::KNOWN_BITS_MASK != 0 || mode == 0b11 {
            return Err(MoqFormatError::InvalidStreamHeader(raw_type));
        }
        Ok(mode)
    }

    pub fn type_flags(&self) -> u64 {
        let mut flags = Self::BIT_SUBGROUP_MARKER;
        if self.has_properties {
            flags |= Self::BIT_PROPERTIES;
        }
        flags |= match self.subgroup_id_mode {
            SubgroupIdMode::Zero => 0x00,
            SubgroupIdMode::FirstObjectId => 0x02,
            SubgroupIdMode::Explicit(_) => 0x04,
        };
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FetchHeader {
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
    hex,
    doc = "Unidirectional stream type varint (0x05 FETCH_HEADER, or 0b0XX1XXXX SUBGROUP_HEADER flags).",
    note = "Bit 0x10 identifies a subgroup, 0x40 signals First Object. Values above 0x7F and subgroup ID mode 0b11 are invalid."
)]
#[wire_transient(
    request_id,
    direct_only,
    syntax = "11.4.1",
    doc = "Request ID correlating a FETCH_HEADER stream to its FETCH request."
)]
#[wire_transient(
    track_alias,
    direct_only,
    syntax = "11.3.1",
    doc = "Track alias identifying the subscribed track for a SUBGROUP_HEADER stream."
)]
#[wire_transient(
    group_id,
    direct_only,
    syntax = "11.3.1",
    doc = "Group ID for all objects delivered on this SUBGROUP_HEADER stream."
)]
#[wire_transient(
    subgroup_id,
    direct_only,
    syntax = "11.3.1",
    doc = "Explicit Subgroup ID present when SUBGROUP_ID_MODE bits equal 0b10."
)]
#[wire_transient(
    publisher_priority,
    direct_only,
    syntax = "11.3.1",
    doc = "Publisher delivery priority byte (0 highest .. 255 lowest), omitted when DEFAULT_PRIORITY (0x20) is set."
)]
pub enum UniStreamHeader {
    Subgroup(SubgroupHeader),
    Fetch(FetchHeader),
}

impl UniStreamHeader {
    /// Non-blocking stream header parser for Sans-I/O buffers; leaves `buf` untouched if incomplete.
    #[inline]
    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        FramedWireCodec::<Self>::new().decode(buf)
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
        let raw_type = read_vi64_cursor(cursor, f.stream_type, "uni_stream.type")?;
        if raw_type == STREAM_TYPE_FETCH_HEADER {
            let req_id = read_vi64_cursor(cursor, f.request_id, "fetch_header.request_id")?;
            return Ok(Self::Fetch(FetchHeader {
                request_id: RequestId(req_id),
            }));
        }

        if (raw_type & SubgroupHeader::BIT_SUBGROUP_MARKER) != 0 {
            let mode_bits = SubgroupHeader::mode_bits(raw_type)?;
            let track_alias =
                read_vi64_cursor(cursor, f.track_alias, "subgroup_header.track_alias")?;
            let group_id = read_vi64_cursor(cursor, f.group_id, "subgroup_header.group_id")?;
            let subgroup_id_mode = match mode_bits {
                0b00 => SubgroupIdMode::Zero,
                0b01 => SubgroupIdMode::FirstObjectId,
                0b10 => {
                    let sub_id =
                        read_vi64_cursor(cursor, f.subgroup_id, "subgroup_header.subgroup_id")?;
                    SubgroupIdMode::Explicit(SubgroupId(sub_id))
                }
                _ => unreachable!(),
            };
            let publisher_priority = if (raw_type & SubgroupHeader::BIT_DEFAULT_PRIORITY) != 0 {
                None
            } else {
                let p = cursor
                    .u8(f.publisher_priority)
                    .map_err(|e| MoqFormatError::wire_field("subgroup_header.priority", e))?;
                Some(PublisherPriority(p))
            };
            return Ok(Self::Subgroup(SubgroupHeader {
                track_alias: TrackAlias(track_alias),
                group_id: GroupId(group_id),
                subgroup_id_mode,
                publisher_priority,
                has_properties: (raw_type & SubgroupHeader::BIT_PROPERTIES) != 0,
                end_of_group_on_fin: (raw_type & SubgroupHeader::BIT_END_OF_GROUP) != 0,
                first_object: (raw_type & SubgroupHeader::BIT_FIRST_OBJECT) != 0,
            }));
        }

        Err(MoqFormatError::InvalidStreamHeader(raw_type))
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
        let Some(raw_type) = peek.try_read_vi64() else {
            return Ok(None);
        };
        if raw_type == STREAM_TYPE_FETCH_HEADER {
            if peek.try_read_vi64().is_none() {
                return Ok(None);
            }
            return Ok(Some(buf.len() - peek.remaining()));
        }
        if (raw_type & SubgroupHeader::BIT_SUBGROUP_MARKER) != 0 {
            let mode_bits = SubgroupHeader::mode_bits(raw_type)?;
            if peek.try_read_vi64().is_none() || peek.try_read_vi64().is_none() {
                return Ok(None);
            }
            if mode_bits == 0b10 && peek.try_read_vi64().is_none() {
                return Ok(None);
            }
            if (raw_type & SubgroupHeader::BIT_DEFAULT_PRIORITY) == 0 && peek.advance(1).is_err() {
                return Ok(None);
            }
            return Ok(Some(buf.len() - peek.remaining()));
        }
        Err(MoqFormatError::InvalidStreamHeader(raw_type))
    }
}

/// Object Status as carried in SUBGROUP, DATAGRAM and fixed-layout FETCH records.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum ObjectStatus {
    #[default]
    Normal = 0,
    /// FETCH only (draft-14 §10.2.1.1).
    ObjectDoesNotExist = 1,
    EndOfGroup = 3,
    EndOfTrack = 4,
}

impl InspectLabel for ObjectStatus {}

impl ObjectStatus {
    pub const fn to_wire(self) -> u64 {
        self as u64
    }

    const fn entry(self) -> ValueInfo {
        let label = match self {
            Self::Normal => "Normal",
            Self::ObjectDoesNotExist => "Object Does Not Exist",
            Self::EndOfGroup => "End of Group",
            Self::EndOfTrack => "End of Track",
        };
        ValueInfo {
            key: ValueKey::Exact(self.to_wire()),
            label,
            status: ValueStatus::Assigned,
            summary: None,
            refs: &[],
        }
    }
}

struct SubscriptionStatus;
struct FetchStatus;

const SUBSCRIPTION_CODES: [ObjectStatus; 3] = [
    ObjectStatus::Normal,
    ObjectStatus::EndOfGroup,
    ObjectStatus::EndOfTrack,
];
const FETCH_CODES: [ObjectStatus; 4] = [
    ObjectStatus::Normal,
    ObjectStatus::ObjectDoesNotExist,
    ObjectStatus::EndOfGroup,
    ObjectStatus::EndOfTrack,
];

const fn status_entries<const N: usize>(codes: [ObjectStatus; N]) -> [ValueInfo; N] {
    let mut entries = [ObjectStatus::Normal.entry(); N];
    let mut index = 0;
    while index < N {
        entries[index] = codes[index].entry();
        index += 1;
    }
    entries
}

impl InspectValues for SubscriptionStatus {
    const TABLE: &'static ValueTable = &ValueTable::new(
        "moqt.23.object_status",
        &[],
        &status_entries(SUBSCRIPTION_CODES),
    );
}

impl InspectValues for FetchStatus {
    const TABLE: &'static ValueTable =
        &ValueTable::new("moqt.14.object_status", &[], &status_entries(FETCH_CODES));
}

#[derive(Clone, Copy)]
enum ObjectLayout {
    Subscription,
    Fetch,
}

impl ObjectLayout {
    // The fixed-layout FETCH allows extension headers on end markers. In a
    // SUBGROUP or DATAGRAM only Normal objects can carry properties.
    fn status(self, code: u64, properties: bool, payload: bool) -> MoqFormatResult<ObjectStatus> {
        use ObjectStatus::*;
        let invalid = || match self {
            Self::Subscription => MoqFormatError::InvalidObjectStatus {
                code,
                properties,
                payload,
            },
            Self::Fetch => MoqFormatError::InvalidFetchStatus {
                code,
                properties,
                payload,
            },
        };
        let status = match self {
            Self::Subscription => SUBSCRIPTION_CODES.as_slice(),
            Self::Fetch => FETCH_CODES.as_slice(),
        }
        .iter()
        .copied()
        .find(|status| status.to_wire() == code)
        .ok_or_else(invalid)?;
        if status != Normal
            && (payload
                || (properties
                    && (matches!(self, Self::Subscription) || status == ObjectDoesNotExist)))
        {
            return Err(invalid());
        }
        Ok(status)
    }
}

/// Individual object record transmitted along an open `SUBGROUP_HEADER` stream.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "subgroup_object_record",
    spec = media_standards::MOQT_23,
    syntax = "11.3.1"
)]
#[wire_transient(
    prop_len,
    unit = "bytes",
    syntax = "11.1.2",
    doc = "Byte length of the object properties block (present when SUBGROUP_HEADER PROPERTIES bit is set)."
)]
#[wire_transient(
    payload_len,
    unit = "bytes",
    doc = "Object payload byte length (0 selects an explicit status varint instead of payload bytes)."
)]
pub struct SubgroupObjectRecord {
    /// Delta relative to `prev_object_id + 1` (or absolute `ObjectId` for the first object on stream).
    pub object_id_delta: u64,
    /// Delta-encoded Key-Value-Pair object properties block (such as LOC properties).
    #[wire(syntax = "11.1.2", reference(spec = media_standards::LOC_05, role = semantics))]
    pub properties: Vec<LocProperty>,
    /// Object status code encoded when `payload_len` is zero.
    #[wire(semantics = "11.1.1", values = SubscriptionStatus)]
    pub status: ObjectStatus,
    /// Raw object payload bytes (present when `payload_len > 0`).
    pub payload: Bytes,
}

fn checked_object_len(prefix: usize, length: u64) -> MoqFormatResult<usize> {
    let value = usize::try_from(length)
        .ok()
        .and_then(|n| prefix.checked_add(n))
        .unwrap_or(usize::MAX);
    if value > DEFAULT_MAX_WIRE_FRAME_LEN {
        return Err(WireCodecError::LengthOverflow {
            value,
            max: DEFAULT_MAX_WIRE_FRAME_LEN,
        }
        .into());
    }
    Ok(value)
}

// Validate each advertised length before waiting for the corresponding bytes.
// A properties block must also leave room for at least the payload length.
fn peek_object_len(
    layout: ObjectLayout,
    mut peek: ByteReader<&[u8]>,
    size: usize,
    has_properties: bool,
) -> MoqFormatResult<Option<usize>> {
    let read = match layout {
        ObjectLayout::Subscription => ByteReader::try_read_vi64,
        ObjectLayout::Fetch => ByteReader::try_read_quic_varint,
    };
    if has_properties {
        let Some(prop_len) = read(&mut peek) else {
            return Ok(None);
        };
        let offset = size - peek.remaining();
        let end = checked_object_len(offset, prop_len)?;
        checked_object_len(end, 1)?;
        if peek.advance(end - offset).is_err() {
            return Ok(None);
        }
    }
    let Some(len) = read(&mut peek) else {
        return Ok(None);
    };
    if len == 0 && read(&mut peek).is_none() {
        return Ok(None);
    }
    checked_object_len(size - peek.remaining(), len).map(Some)
}

fn take_object(buf: &mut BytesMut, len: Option<usize>) -> MoqFormatResult<Option<Bytes>> {
    match len {
        Some(len) if buf.len() >= len => Ok(Some(buf.split_to(len).freeze())),
        None if buf.len() >= DEFAULT_MAX_WIRE_FRAME_LEN => Err(WireCodecError::LengthOverflow {
            value: buf.len(),
            max: DEFAULT_MAX_WIRE_FRAME_LEN,
        }
        .into()),
        // Do not reserve a full object on the strength of its length field alone.
        _ => Ok(None),
    }
}

impl SubgroupObjectRecord {
    /// The first delta is absolute. Subsequent deltas count skipped Object IDs.
    pub fn object_id(&self, previous: Option<ObjectId>) -> MoqFormatResult<ObjectId> {
        let Some(ObjectId(base)) = previous else {
            return Ok(ObjectId(self.object_id_delta));
        };
        base.checked_add(1)
            .and_then(|next| next.checked_add(self.object_id_delta))
            .map(ObjectId)
            .ok_or(MoqFormatError::DeltaEncodingOverflow {
                base,
                delta: self.object_id_delta,
            })
    }

    pub fn peek_frame_len_with(has_properties: bool, buf: &[u8]) -> MoqFormatResult<Option<usize>> {
        let mut peek = ByteReader::from_slice(buf);
        if peek.try_read_vi64().is_none() {
            return Ok(None);
        }
        peek_object_len(ObjectLayout::Subscription, peek, buf.len(), has_properties)
    }

    /// Non-blocking Subgroup Object parser for incremental stream buffers.
    pub fn try_decode(has_properties: bool, buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        let len = Self::peek_frame_len_with(has_properties, buf)?;
        let Some(raw) = take_object(buf, len)? else {
            return Ok(None);
        };
        Self::decode_with_exact(raw, has_properties).map(Some)
    }
}

impl WireEncodeWith<bool> for SubgroupObjectRecord {
    type Error = MoqFormatError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        has_properties: bool,
    ) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            ObjectLayout::Subscription.status(
                self.status.to_wire(),
                !self.properties.is_empty(),
                !self.payload.is_empty(),
            )?;
            if !has_properties && !self.properties.is_empty() {
                return Err(MoqFormatError::ProtocolViolation(
                    "SUBGROUP_HEADER omits the properties block".to_owned(),
                ));
            }
            writer.write_vi64(self.object_id_delta);
            if has_properties {
                LocProperty::encode_object_properties(&self.properties, writer)?;
            }
            writer.write_vi64(self.payload.len() as u64);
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
        let f = &Self::F;
        let object_id_delta =
            read_vi64_cursor(cursor, f.object_id_delta, "subgroup_object.id_delta")?;
        let properties = if has_properties {
            let prop_len = checked_object_len(
                0,
                read_vi64_cursor(cursor, f.prop_len, "subgroup_object.prop_len")?,
            )?;
            cursor
                .sub_bytes(f.properties, prop_len, |sub| {
                    let bytes = sub.remaining_bytes(f.properties);
                    let mut prop_reader = ByteReader::new(bytes);
                    LocProperty::decode_object_properties_body(&mut prop_reader)
                })
                .map_err(|e| e.at_field("subgroup_object.properties"))?
        } else {
            Vec::new()
        };
        let payload_len = checked_object_len(
            0,
            read_vi64_cursor(cursor, f.payload_len, "subgroup_object.payload_len")?,
        )?;
        let (status, payload) = if payload_len == 0 {
            let st = cursor.try_map_vi64(f.status, |code| {
                ObjectLayout::Subscription.status(code, !properties.is_empty(), false)
            })?;
            (st, Bytes::new())
        } else {
            let data = cursor
                .bytes(f.payload, payload_len)
                .map_err(|e| MoqFormatError::wire_field("subgroup_object.payload", e))?;
            (ObjectStatus::Normal, data)
        };
        Ok(Self {
            object_id_delta,
            properties,
            status,
            payload,
        })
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

/// Individual object record transmitted along an open `FETCH_HEADER` (`0x05`) stream.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "fetch_object_record",
    spec = media_standards::MOQT_14,
    syntax = "10.4.4",
)]
#[wire_transient(
    prop_len,
    unit = "bytes",
    direct_only,
    syntax = "10.4.4",
    doc = "Byte length of the FETCH object extension headers."
)]
#[wire_transient(
    payload_len,
    unit = "bytes",
    doc = "Object payload byte length (0 selects an explicit status varint instead of payload bytes)."
)]
pub struct FetchObjectRecord {
    /// Group identifier of the fetched object.
    pub group_id: GroupId,
    /// Subgroup identifier of the fetched object.
    pub subgroup_id: SubgroupId,
    /// Object identifier within the group.
    pub object_id: ObjectId,
    /// Publisher delivery priority byte (0 highest .. 255 lowest).
    pub publisher_priority: PublisherPriority,
    /// Object extension headers, each carrying an absolute type followed by its value.
    #[wire(
        direct_only,
        syntax = "1.4.2",
        semantics = "10.2.1.2",
        reference(spec = media_standards::LOC_05, role = semantics)
    )]
    pub properties: Vec<LocProperty>,
    /// Object status code encoded when `payload_len` is zero.
    #[wire(semantics = "10.2.1.1", values = FetchStatus)]
    pub status: ObjectStatus,
    /// Raw object payload bytes (present when `payload_len > 0`).
    pub payload: Bytes,
}

impl FetchObjectRecord {
    #[inline]
    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        let len = Self::peek_frame_len(buf)?;
        take_object(buf, len)?.map(Self::decode_exact).transpose()
    }
}

impl WireEncode for FetchObjectRecord {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            ObjectLayout::Fetch.status(
                self.status.to_wire(),
                !self.properties.is_empty(),
                !self.payload.is_empty(),
            )?;
            write_varint_u64(writer, self.group_id.0)?;
            write_varint_u64(writer, self.subgroup_id.0)?;
            write_varint_u64(writer, self.object_id.0)?;
            writer.write_u8(self.publisher_priority.0);
            let raw = self
                .properties
                .iter()
                .map(LocProperty::to_raw)
                .collect::<MoqFormatResult<Vec<_>>>()?;
            super::kvp::encode_fetch_extensions(&raw, writer)?;
            write_varint_u64(writer, self.payload.len() as u64)?;
            if self.payload.is_empty() {
                write_varint_u64(writer, self.status.to_wire())?;
            } else {
                writer.write_slice(&self.payload);
            }
            Ok(())
        })
    }
}

impl WireInspect for FetchObjectRecord {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let group_id = GroupId(read_varint_u64_cursor(
            cursor,
            f.group_id,
            "fetch_object.group_id",
        )?);
        let subgroup_id = SubgroupId(read_varint_u64_cursor(
            cursor,
            f.subgroup_id,
            "fetch_object.subgroup_id",
        )?);
        let object_id = ObjectId(read_varint_u64_cursor(
            cursor,
            f.object_id,
            "fetch_object.object_id",
        )?);
        let publisher_priority = PublisherPriority(
            cursor
                .u8(f.publisher_priority)
                .map_err(|e| MoqFormatError::wire_field("fetch_object.priority", e))?,
        );
        let prop_len = checked_object_len(
            0,
            read_varint_u64_cursor(cursor, f.prop_len, "fetch_object.prop_len")?,
        )?;
        let properties = cursor
            .sub_bytes(f.properties, prop_len, |sub| {
                let bytes = sub.remaining_bytes(f.properties);
                let mut prop_reader = ByteReader::new(bytes);
                super::kvp::decode_fetch_extensions(&mut prop_reader)?
                    .into_iter()
                    .map(LocProperty::from_raw)
                    .collect::<MoqFormatResult<Vec<_>>>()
            })
            .map_err(|e| e.at_field("fetch_object.properties"))?;

        let payload_len = checked_object_len(
            0,
            read_varint_u64_cursor(cursor, f.payload_len, "fetch_object.payload_len")?,
        )?;
        let (status, payload) = if payload_len == 0 {
            let st = cursor.try_map_quic_varint(f.status, |code| {
                ObjectLayout::Fetch.status(code, !properties.is_empty(), false)
            })?;
            (st, Bytes::new())
        } else {
            let data = cursor
                .bytes(f.payload, payload_len)
                .map_err(|e| MoqFormatError::wire_field("fetch_object.payload", e))?;
            (ObjectStatus::Normal, data)
        };

        Ok(Self {
            group_id,
            subgroup_id,
            object_id,
            publisher_priority,
            properties,
            status,
            payload,
        })
    }
}

impl WireDecode for FetchObjectRecord {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireFrame for FetchObjectRecord {
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        let mut peek = ByteReader::from_slice(buf);
        if peek.try_read_quic_varint().is_none()
            || peek.try_read_quic_varint().is_none()
            || peek.try_read_quic_varint().is_none()
        {
            return Ok(None);
        }
        if peek.advance(1).is_err() {
            return Ok(None);
        }
        peek_object_len(ObjectLayout::Fetch, peek, buf.len(), true)
    }
}

/// Unreliable QUIC Datagram object framing (`OBJECT_DATAGRAM`, bitfield `0b00X0XXXX`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "object_datagram",
    spec = media_standards::MOQT_23,
    syntax = "11.2.1"
)]
#[wire_transient(
    flags,
    hex,
    doc = "OBJECT_DATAGRAM Type Flags bitfield (0x01 Properties, 0x02 EndOfGroup, 0x04 ZeroObjectId, 0x08 DefaultPriority, 0x20 Status).",
    constraint = "11.2.1",
    note = "Only bits 0x01, 0x02, 0x04, 0x08 and 0x20 may be set. Status and EndOfGroup are mutually exclusive."
)]
#[wire_transient(
    prop_len,
    unit = "bytes",
    syntax = "11.1.2",
    doc = "Byte length of the datagram properties block when the Properties flag is set."
)]
pub struct ObjectDatagram {
    /// Track alias identifying the subscribed track.
    pub track_alias: TrackAlias,
    /// Group identifier of the datagram object.
    pub group_id: GroupId,
    /// Object identifier (omitted on wire and implicitly 0 when ZeroObjectId bit 0x04 is set).
    pub object_id: Option<ObjectId>,
    /// Publisher delivery priority byte (0 highest .. 255 lowest), omitted when DefaultPriority bit 0x08 is set.
    pub publisher_priority: Option<PublisherPriority>,
    #[wire(skip)]
    pub end_of_group: bool,
    /// Length-prefixed object properties block (present when Properties bit 0x01 is set).
    #[wire(syntax = "11.1.2", reference(spec = media_standards::LOC_05, role = semantics))]
    pub properties: Vec<LocProperty>,
    /// Object status code (present instead of payload when Status bit 0x20 is set).
    #[wire(semantics = "11.1.1", values = SubscriptionStatus)]
    pub status: ObjectStatus,
    /// Remaining datagram payload bytes (present when Status bit 0x20 is clear).
    pub payload: Bytes,
}

impl ObjectDatagram {
    pub const BIT_PROPERTIES: u64 = 0x01;
    pub const BIT_END_OF_GROUP: u64 = 0x02;
    pub const BIT_ZERO_OBJECT_ID: u64 = 0x04;
    pub const BIT_DEFAULT_PRIORITY: u64 = 0x08;
    pub const BIT_STATUS_MODE: u64 = 0x20;

    fn validate_flags(flags: u64) -> MoqFormatResult<u64> {
        let conflict = Self::BIT_STATUS_MODE | Self::BIT_END_OF_GROUP;
        if flags & !0x2f != 0 || flags & conflict == conflict {
            return Err(MoqFormatError::InvalidStreamHeader(flags));
        }
        Ok(flags)
    }
}

impl WireEncode for ObjectDatagram {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            ObjectLayout::Subscription.status(
                self.status.to_wire(),
                !self.properties.is_empty(),
                !self.payload.is_empty(),
            )?;
            let is_status = self.status != ObjectStatus::Normal;
            let mut flags = 0u64;
            if !self.properties.is_empty() {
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
            if !self.properties.is_empty() {
                LocProperty::encode_object_properties(&self.properties, writer)?;
            }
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
        let f = &Self::F;
        let flags = cursor.try_map_vi64(f.flags, Self::validate_flags)?;
        let track_alias = TrackAlias(read_vi64_cursor(
            cursor,
            f.track_alias,
            "datagram.track_alias",
        )?);
        let group_id = GroupId(read_vi64_cursor(cursor, f.group_id, "datagram.group_id")?);
        let object_id = if (flags & Self::BIT_ZERO_OBJECT_ID) != 0 {
            Some(ObjectId(0))
        } else {
            Some(ObjectId(read_vi64_cursor(
                cursor,
                f.object_id,
                "datagram.object_id",
            )?))
        };
        let publisher_priority = if (flags & Self::BIT_DEFAULT_PRIORITY) != 0 {
            None
        } else {
            let p = cursor
                .u8(f.publisher_priority)
                .map_err(|e| MoqFormatError::wire_field("datagram.priority", e))?;
            Some(PublisherPriority(p))
        };
        let properties = if (flags & Self::BIT_PROPERTIES) != 0 {
            let prop_len = checked_object_len(
                0,
                read_vi64_cursor(cursor, f.prop_len, "datagram.prop_len")?,
            )?;
            cursor
                .sub_bytes(f.properties, prop_len, |sub| {
                    let bytes = sub.remaining_bytes(f.properties);
                    let mut prop_reader = ByteReader::new(bytes);
                    LocProperty::decode_object_properties_body(&mut prop_reader)
                })
                .map_err(|e| e.at_field("datagram.properties"))?
        } else {
            Vec::new()
        };
        let (status, payload) = if (flags & Self::BIT_STATUS_MODE) != 0 {
            let st = cursor.try_map_vi64(f.status, |code| {
                ObjectLayout::Subscription.status(code, flags & Self::BIT_PROPERTIES != 0, false)
            })?;
            if cursor.has_remaining() {
                return Err(MoqFormatError::InvalidObjectStatus {
                    code: st.to_wire(),
                    properties: flags & Self::BIT_PROPERTIES != 0,
                    payload: true,
                });
            }
            (st, Bytes::new())
        } else {
            (ObjectStatus::Normal, cursor.remaining_bytes(f.payload))
        };

        Ok(Self {
            track_alias,
            group_id,
            object_id,
            publisher_priority,
            end_of_group: (flags & Self::BIT_END_OF_GROUP) != 0,
            properties,
            status,
            payload,
        })
    }
}

impl WireDecode for ObjectDatagram {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}
