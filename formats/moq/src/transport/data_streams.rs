use serde::{Deserialize, Serialize};
use tokio_util::{
    bytes::{Buf, Bytes, BytesMut},
    codec::Decoder,
};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, DEFAULT_MAX_WIRE_FRAME_LEN, FramedWireCodec, StructSchema,
    WireCodecError, WireDecode, WireDecodeWith, WireEncode, WireEncodeWith, WireFrame, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    loc::LocProperty,
    primitives::{GroupId, ObjectId, PublisherPriority, RequestId, SubgroupId, TrackAlias},
    varint::{QuicVarInt, read_varint_u64_cursor, write_varint_u64},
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

/// Strongly-typed `SUBGROUP_HEADER` (`0b0XX1XXXX` bitfield, `draft-ietf-moq-transport` main branch).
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
}

impl SubgroupHeader {
    pub const BIT_PROPERTIES: u64 = 0x01;
    pub const MASK_SUBGROUP_ID_MODE: u64 = 0x06;
    pub const BIT_END_OF_GROUP: u64 = 0x08;
    pub const BIT_SUBGROUP_MARKER: u64 = 0x10;
    pub const BIT_DEFAULT_PRIORITY: u64 = 0x20;
    pub const KNOWN_BITS_MASK: u64 = 0x3F;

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
        write_varint_u64(writer, self.type_flags())?;
        write_varint_u64(writer, self.track_alias.0)?;
        write_varint_u64(writer, self.group_id.0)?;
        if let SubgroupIdMode::Explicit(sub_id) = self.subgroup_id_mode {
            write_varint_u64(writer, sub_id.0)?;
        }
        if let Some(prio) = self.publisher_priority {
            writer.write_u8(prio.0);
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        QuicVarInt::encoded_len(self.type_flags())
            + QuicVarInt::encoded_len(self.track_alias.0)
            + QuicVarInt::encoded_len(self.group_id.0)
            + match self.subgroup_id_mode {
                SubgroupIdMode::Explicit(sub_id) => QuicVarInt::encoded_len(sub_id.0),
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
        write_varint_u64(writer, STREAM_TYPE_FETCH_HEADER)?;
        write_varint_u64(writer, self.request_id.0)
    }

    fn encoded_size_hint(&self) -> usize {
        1 + QuicVarInt::encoded_len(self.request_id.0)
    }
}

/// Opening header of any MOQT unidirectional data stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

#[derive(WireSchema)]
#[wire(name = "uni_stream_header")]
#[wire_transient(stream_type, hex)]
#[wire_transient(request_id)]
#[wire_transient(track_alias)]
#[wire_transient(group_id)]
#[wire_transient(subgroup_id)]
#[wire_transient(publisher_priority)]
struct UniStreamHeaderSchema;

impl WireInspect for UniStreamHeader {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &UniStreamHeaderSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &UniStreamHeaderSchema::F;
        let raw_type = read_varint_u64_cursor(cursor, f.stream_type, "uni_stream.type")?;
        if raw_type == STREAM_TYPE_FETCH_HEADER {
            let req_id = read_varint_u64_cursor(cursor, f.request_id, "fetch_header.request_id")?;
            return Ok(Self::Fetch(FetchHeader {
                request_id: RequestId(req_id),
            }));
        }

        if (raw_type & SubgroupHeader::BIT_SUBGROUP_MARKER) != 0 {
            if (raw_type & !SubgroupHeader::KNOWN_BITS_MASK) != 0 {
                return Err(MoqFormatError::ProtocolViolation(format!(
                    "reserved bits set in SUBGROUP_HEADER type {raw_type:#x}"
                )));
            }
            let mode_bits = (raw_type & SubgroupHeader::MASK_SUBGROUP_ID_MODE) >> 1;
            if mode_bits == 0b11 {
                return Err(MoqFormatError::ProtocolViolation(format!(
                    "reserved SUBGROUP_ID_MODE 0b11 in SUBGROUP_HEADER {raw_type:#x}"
                )));
            }
            let track_alias =
                read_varint_u64_cursor(cursor, f.track_alias, "subgroup_header.track_alias")?;
            let group_id = read_varint_u64_cursor(cursor, f.group_id, "subgroup_header.group_id")?;
            let subgroup_id_mode = match mode_bits {
                0b00 => SubgroupIdMode::Zero,
                0b01 => SubgroupIdMode::FirstObjectId,
                0b10 => {
                    let sub_id = read_varint_u64_cursor(
                        cursor,
                        f.subgroup_id,
                        "subgroup_header.subgroup_id",
                    )?;
                    SubgroupIdMode::Explicit(SubgroupId(sub_id))
                }
                _ => unreachable!(),
            };
            let publisher_priority = if (raw_type & SubgroupHeader::BIT_DEFAULT_PRIORITY) != 0 {
                None
            } else {
                let p = cursor
                    .u8(f.publisher_priority)
                    .map_err(|_| MoqFormatError::UnexpectedEof("subgroup_header.priority"))?;
                Some(PublisherPriority(p))
            };
            return Ok(Self::Subgroup(SubgroupHeader {
                track_alias: TrackAlias(track_alias),
                group_id: GroupId(group_id),
                subgroup_id_mode,
                publisher_priority,
                has_properties: (raw_type & SubgroupHeader::BIT_PROPERTIES) != 0,
                end_of_group_on_fin: (raw_type & SubgroupHeader::BIT_END_OF_GROUP) != 0,
            }));
        }

        Err(MoqFormatError::ProtocolViolation(format!(
            "unknown MOQT unidirectional stream type {raw_type:#x}"
        )))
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
        let Some(raw_type) = peek.try_read_quic_varint() else {
            return Ok(None);
        };
        if raw_type == STREAM_TYPE_FETCH_HEADER {
            if peek.try_read_quic_varint().is_none() {
                return Ok(None);
            }
            return Ok(Some(buf.len() - peek.remaining()));
        }
        if (raw_type & SubgroupHeader::BIT_SUBGROUP_MARKER) != 0 {
            if (raw_type & !SubgroupHeader::KNOWN_BITS_MASK) != 0 {
                return Err(MoqFormatError::ProtocolViolation(format!(
                    "reserved bits set in SUBGROUP_HEADER type {raw_type:#x}"
                )));
            }
            let mode_bits = (raw_type & SubgroupHeader::MASK_SUBGROUP_ID_MODE) >> 1;
            if mode_bits == 0b11 {
                return Err(MoqFormatError::ProtocolViolation(format!(
                    "reserved SUBGROUP_ID_MODE 0b11 in SUBGROUP_HEADER {raw_type:#x}"
                )));
            }
            if peek.try_read_quic_varint().is_none() || peek.try_read_quic_varint().is_none() {
                return Ok(None);
            }
            if mode_bits == 0b10 && peek.try_read_quic_varint().is_none() {
                return Ok(None);
            }
            if (raw_type & SubgroupHeader::BIT_DEFAULT_PRIORITY) == 0 && peek.advance(1).is_err() {
                return Ok(None);
            }
            return Ok(Some(buf.len() - peek.remaining()));
        }
        Err(MoqFormatError::ProtocolViolation(format!(
            "unknown MOQT unidirectional stream type {raw_type:#x}"
        )))
    }
}

/// Normative `Object Status` values when `Payload Length == 0`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ObjectStatus {
    #[default]
    Normal,
    ObjectDoesNotExist,
    GroupDoesNotExist,
    EndOfGroup,
    EndOfTrack,
}

impl ObjectStatus {
    pub const fn to_wire(self) -> u64 {
        match self {
            Self::Normal => 0x0,
            Self::ObjectDoesNotExist => 0x1,
            Self::GroupDoesNotExist => 0x3,
            Self::EndOfGroup => 0x4,
            Self::EndOfTrack => 0x5,
        }
    }

    pub fn from_wire(v: u64) -> MoqFormatResult<Self> {
        match v {
            0x0 => Ok(Self::Normal),
            0x1 => Ok(Self::ObjectDoesNotExist),
            0x3 => Ok(Self::GroupDoesNotExist),
            0x4 => Ok(Self::EndOfGroup),
            0x5 => Ok(Self::EndOfTrack),
            other => Err(MoqFormatError::ProtocolViolation(format!(
                "unknown object_status {other:#x}"
            ))),
        }
    }
}

/// Individual object record transmitted along an open `SUBGROUP_HEADER` stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubgroupObjectRecord {
    /// Delta relative to `prev_object_id + 1` (or absolute `ObjectId` for the first object on stream).
    pub object_id_delta: u64,
    pub properties: Vec<LocProperty>,
    pub status: ObjectStatus,
    pub payload: Bytes,
}

impl SubgroupObjectRecord {
    pub fn peek_frame_len_with(has_properties: bool, buf: &[u8]) -> MoqFormatResult<Option<usize>> {
        let mut peek = ByteReader::from_slice(buf);
        if peek.try_read_quic_varint().is_none() {
            return Ok(None);
        }
        if has_properties {
            let Some(prop_len) = peek.try_read_quic_varint() else {
                return Ok(None);
            };
            if peek.advance(prop_len as usize).is_err() {
                return Ok(None);
            }
        }
        let Some(payload_len_u64) = peek.try_read_quic_varint() else {
            return Ok(None);
        };
        let payload_len = payload_len_u64 as usize;
        if payload_len == 0 {
            if peek.try_read_quic_varint().is_none() {
                return Ok(None);
            }
            Ok(Some(buf.len() - peek.remaining()))
        } else {
            let header_len = buf.len() - peek.remaining();
            Ok(Some(header_len + payload_len))
        }
    }

    /// Non-blocking Subgroup Object parser for incremental stream buffers.
    pub fn try_decode(has_properties: bool, buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        if buf.is_empty() {
            return Ok(None);
        }
        let Some(frame_len) = Self::peek_frame_len_with(has_properties, &buf[..])? else {
            return Ok(None);
        };
        if frame_len > DEFAULT_MAX_WIRE_FRAME_LEN {
            return Err(MoqFormatError::Wire(WireCodecError::LengthOverflow {
                value: frame_len,
                max: DEFAULT_MAX_WIRE_FRAME_LEN,
            }));
        }
        if buf.len() < frame_len {
            buf.reserve(frame_len - buf.len());
            return Ok(None);
        }
        let raw = buf.split_to(frame_len).freeze();
        Self::decode_with_from_bytes(raw, has_properties).map(Some)
    }
}

impl WireEncodeWith<bool> for SubgroupObjectRecord {
    type Error = MoqFormatError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        has_properties: bool,
    ) -> Result<(), Self::Error> {
        if !self.payload.is_empty() && self.status != ObjectStatus::Normal {
            return Err(MoqFormatError::ProtocolViolation(
                "non-empty object payload must have ObjectStatus::Normal".to_owned(),
            ));
        }
        write_varint_u64(writer, self.object_id_delta)?;
        if has_properties {
            LocProperty::encode_object_properties(&self.properties, writer)?;
        }
        write_varint_u64(writer, self.payload.len() as u64)?;
        if self.payload.is_empty() {
            write_varint_u64(writer, self.status.to_wire())?;
        } else {
            writer.write_slice(&self.payload);
        }
        Ok(())
    }
}

#[derive(WireSchema)]
#[wire(name = "subgroup_object_record")]
#[wire_transient(object_id_delta)]
#[wire_transient(prop_len)]
#[wire_transient(properties)]
#[wire_transient(payload_len)]
#[wire_transient(status)]
#[wire_transient(payload)]
struct SubgroupObjectRecordSchema;

impl WireInspectWith<bool> for SubgroupObjectRecord {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &SubgroupObjectRecordSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        has_properties: bool,
    ) -> Result<Self, Self::Error> {
        let f = &SubgroupObjectRecordSchema::F;
        let object_id_delta =
            read_varint_u64_cursor(cursor, f.object_id_delta, "subgroup_object.id_delta")?;
        let properties = if has_properties {
            let prop_len =
                read_varint_u64_cursor(cursor, f.prop_len, "subgroup_object.prop_len")? as usize;
            cursor
                .sub_bytes(f.properties, prop_len, |sub| {
                    let bytes = sub.remaining_bytes(f.properties);
                    let mut prop_reader = ByteReader::new(bytes);
                    LocProperty::decode_object_properties_body(&mut prop_reader)
                })
                .map_err(|e| match e {
                    MoqFormatError::Wire(WireCodecError::UnexpectedEof { .. }) => {
                        MoqFormatError::UnexpectedEof("subgroup_object.properties")
                    }
                    other => other,
                })?
        } else {
            Vec::new()
        };
        let payload_len =
            read_varint_u64_cursor(cursor, f.payload_len, "subgroup_object.payload_len")? as usize;
        let (status, payload) = if payload_len == 0 {
            let st = ObjectStatus::from_wire(read_varint_u64_cursor(
                cursor,
                f.status,
                "subgroup_object.status",
            )?)?;
            (st, Bytes::new())
        } else {
            let data = cursor
                .bytes(f.payload, payload_len)
                .map_err(|_| MoqFormatError::UnexpectedEof("subgroup_object.payload"))?;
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchObjectRecord {
    pub group_id: GroupId,
    pub subgroup_id: SubgroupId,
    pub object_id: ObjectId,
    pub publisher_priority: PublisherPriority,
    pub properties: Vec<LocProperty>,
    pub status: ObjectStatus,
    pub payload: Bytes,
}

impl FetchObjectRecord {
    #[inline]
    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        FramedWireCodec::<Self>::new().decode(buf)
    }
}

impl WireEncode for FetchObjectRecord {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        write_varint_u64(writer, self.group_id.0)?;
        write_varint_u64(writer, self.subgroup_id.0)?;
        write_varint_u64(writer, self.object_id.0)?;
        writer.write_u8(self.publisher_priority.0);
        LocProperty::encode_object_properties(&self.properties, writer)?;
        write_varint_u64(writer, self.payload.len() as u64)?;
        if self.payload.is_empty() {
            write_varint_u64(writer, self.status.to_wire())?;
        } else {
            writer.write_slice(&self.payload);
        }
        Ok(())
    }
}

#[derive(WireSchema)]
#[wire(name = "fetch_object_record")]
#[wire_transient(group_id)]
#[wire_transient(subgroup_id)]
#[wire_transient(object_id)]
#[wire_transient(publisher_priority)]
#[wire_transient(prop_len)]
#[wire_transient(properties)]
#[wire_transient(payload_len)]
#[wire_transient(status)]
#[wire_transient(payload)]
struct FetchObjectRecordSchema;

impl WireInspect for FetchObjectRecord {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &FetchObjectRecordSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &FetchObjectRecordSchema::F;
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
                .map_err(|_| MoqFormatError::UnexpectedEof("fetch_object.priority"))?,
        );
        let prop_len =
            read_varint_u64_cursor(cursor, f.prop_len, "fetch_object.prop_len")? as usize;
        let properties = cursor
            .sub_bytes(f.properties, prop_len, |sub| {
                let bytes = sub.remaining_bytes(f.properties);
                let mut prop_reader = ByteReader::new(bytes);
                LocProperty::decode_object_properties_body(&mut prop_reader)
            })
            .map_err(|e| match e {
                MoqFormatError::Wire(WireCodecError::UnexpectedEof { .. }) => {
                    MoqFormatError::UnexpectedEof("fetch_object.properties")
                }
                other => other,
            })?;

        let payload_len =
            read_varint_u64_cursor(cursor, f.payload_len, "fetch_object.payload_len")? as usize;
        let (status, payload) = if payload_len == 0 {
            let st = ObjectStatus::from_wire(read_varint_u64_cursor(
                cursor,
                f.status,
                "fetch_object.status",
            )?)?;
            (st, Bytes::new())
        } else {
            let data = cursor
                .bytes(f.payload, payload_len)
                .map_err(|_| MoqFormatError::UnexpectedEof("fetch_object.payload"))?;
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
        let Some(prop_len) = peek.try_read_quic_varint() else {
            return Ok(None);
        };
        if peek.advance(prop_len as usize).is_err() {
            return Ok(None);
        }
        let Some(payload_len_u64) = peek.try_read_quic_varint() else {
            return Ok(None);
        };
        let payload_len = payload_len_u64 as usize;
        if payload_len == 0 {
            if peek.try_read_quic_varint().is_none() {
                return Ok(None);
            }
            Ok(Some(buf.len() - peek.remaining()))
        } else {
            let header_len = buf.len() - peek.remaining();
            Ok(Some(header_len + payload_len))
        }
    }
}

/// Unreliable QUIC Datagram object framing (`OBJECT_DATAGRAM`, bitfield `0b00X0XXXX`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectDatagram {
    pub track_alias: TrackAlias,
    pub group_id: GroupId,
    pub object_id: Option<ObjectId>,
    pub publisher_priority: Option<PublisherPriority>,
    pub end_of_group: bool,
    pub properties: Vec<LocProperty>,
    pub status: ObjectStatus,
    pub payload: Bytes,
}

impl ObjectDatagram {
    pub const BIT_PROPERTIES: u64 = 0x01;
    pub const BIT_END_OF_GROUP: u64 = 0x02;
    pub const BIT_ZERO_OBJECT_ID: u64 = 0x04;
    pub const BIT_DEFAULT_PRIORITY: u64 = 0x08;
    pub const BIT_STATUS_MODE: u64 = 0x20;
}

impl WireEncode for ObjectDatagram {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let is_status = self.payload.is_empty() && self.status != ObjectStatus::Normal;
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

        write_varint_u64(writer, flags)?;
        write_varint_u64(writer, self.track_alias.0)?;
        write_varint_u64(writer, self.group_id.0)?;
        if let Some(obj_id) = self.object_id
            && obj_id.0 != 0
        {
            write_varint_u64(writer, obj_id.0)?;
        }
        if let Some(prio) = self.publisher_priority {
            writer.write_u8(prio.0);
        }
        if !self.properties.is_empty() {
            LocProperty::encode_object_properties(&self.properties, writer)?;
        }
        if is_status {
            write_varint_u64(writer, self.status.to_wire())?;
        } else {
            writer.write_slice(&self.payload);
        }
        Ok(())
    }
}

#[derive(WireSchema)]
#[wire(name = "object_datagram")]
#[wire_transient(flags, hex)]
#[wire_transient(track_alias)]
#[wire_transient(group_id)]
#[wire_transient(object_id)]
#[wire_transient(publisher_priority)]
#[wire_transient(properties)]
#[wire_transient(status)]
#[wire_transient(payload)]
struct ObjectDatagramSchema;

impl WireInspect for ObjectDatagram {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &ObjectDatagramSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &ObjectDatagramSchema::F;
        let flags = read_varint_u64_cursor(cursor, f.flags, "datagram.flags")?;
        if (flags & 0x10) != 0 || (flags & !0x2F) != 0 {
            return Err(MoqFormatError::ProtocolViolation(format!(
                "invalid OBJECT_DATAGRAM flags {flags:#x}"
            )));
        }
        let track_alias = TrackAlias(read_varint_u64_cursor(
            cursor,
            f.track_alias,
            "datagram.track_alias",
        )?);
        let group_id = GroupId(read_varint_u64_cursor(
            cursor,
            f.group_id,
            "datagram.group_id",
        )?);
        let object_id = if (flags & Self::BIT_ZERO_OBJECT_ID) != 0 {
            Some(ObjectId(0))
        } else {
            Some(ObjectId(read_varint_u64_cursor(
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
                .map_err(|_| MoqFormatError::UnexpectedEof("datagram.priority"))?;
            Some(PublisherPriority(p))
        };
        let properties = if (flags & Self::BIT_PROPERTIES) != 0 {
            let prop_len =
                read_varint_u64_cursor(cursor, f.properties, "datagram.prop_len")? as usize;
            cursor
                .sub_bytes(f.properties, prop_len, |sub| {
                    let bytes = sub.remaining_bytes(f.properties);
                    let mut prop_reader = ByteReader::new(bytes);
                    LocProperty::decode_object_properties_body(&mut prop_reader)
                })
                .map_err(|e| match e {
                    MoqFormatError::Wire(WireCodecError::UnexpectedEof { .. }) => {
                        MoqFormatError::UnexpectedEof("datagram.properties")
                    }
                    other => other,
                })?
        } else {
            Vec::new()
        };
        let (status, payload) = if (flags & Self::BIT_STATUS_MODE) != 0 {
            let st = ObjectStatus::from_wire(read_varint_u64_cursor(
                cursor,
                f.status,
                "datagram.status",
            )?)?;
            if cursor.peek_up_to(&mut [0u8; 1]) > 0 {
                return Err(MoqFormatError::ProtocolViolation(
                    "trailing bytes in status OBJECT_DATAGRAM".to_owned(),
                ));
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
