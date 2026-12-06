use serde::{Deserialize, Serialize};
use tokio_util::bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    loc::LocProperty,
    primitives::{GroupId, ObjectId, PublisherPriority, RequestId, SubgroupId, TrackAlias},
    varint::QuicVarInt,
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

    pub fn encode<B: BufMut>(&self, buf: &mut B) -> MoqFormatResult<()> {
        QuicVarInt::new(self.type_flags())?.write_buf(buf)?;
        QuicVarInt::new(self.track_alias.0)?.write_buf(buf)?;
        QuicVarInt::new(self.group_id.0)?.write_buf(buf)?;
        if let SubgroupIdMode::Explicit(sub_id) = self.subgroup_id_mode {
            QuicVarInt::new(sub_id.0)?.write_buf(buf)?;
        }
        if let Some(prio) = self.publisher_priority {
            buf.put_u8(prio.0);
        }
        Ok(())
    }
}

/// Unidirectional Fetch stream header (`0x05`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FetchHeader {
    pub request_id: RequestId,
}

impl FetchHeader {
    pub fn encode<B: BufMut>(&self, buf: &mut B) -> MoqFormatResult<()> {
        QuicVarInt(STREAM_TYPE_FETCH_HEADER).write_buf(buf)?;
        QuicVarInt::new(self.request_id.0)?.write_buf(buf)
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
    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        let mut slice = buf.as_ref();
        let start_len = slice.len();

        let Some(stream_type) = QuicVarInt::try_read_buf(&mut slice) else {
            return Ok(None);
        };
        let raw_type = stream_type.0;

        if raw_type == STREAM_TYPE_FETCH_HEADER {
            let Some(req_id) = QuicVarInt::try_read_buf(&mut slice) else {
                return Ok(None);
            };
            let consumed = start_len - slice.len();
            buf.advance(consumed);
            return Ok(Some(Self::Fetch(FetchHeader {
                request_id: RequestId(req_id.0),
            })));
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
            let Some(track_alias) = QuicVarInt::try_read_buf(&mut slice) else {
                return Ok(None);
            };
            let Some(group_id) = QuicVarInt::try_read_buf(&mut slice) else {
                return Ok(None);
            };
            let subgroup_id_mode = match mode_bits {
                0b00 => SubgroupIdMode::Zero,
                0b01 => SubgroupIdMode::FirstObjectId,
                0b10 => {
                    let Some(sub_id) = QuicVarInt::try_read_buf(&mut slice) else {
                        return Ok(None);
                    };
                    SubgroupIdMode::Explicit(SubgroupId(sub_id.0))
                }
                _ => unreachable!(),
            };
            let publisher_priority = if (raw_type & SubgroupHeader::BIT_DEFAULT_PRIORITY) != 0 {
                None
            } else {
                if slice.is_empty() {
                    return Ok(None);
                }
                let p = slice[0];
                slice.advance(1);
                Some(PublisherPriority(p))
            };
            let consumed = start_len - slice.len();
            buf.advance(consumed);
            return Ok(Some(Self::Subgroup(SubgroupHeader {
                track_alias: TrackAlias(track_alias.0),
                group_id: GroupId(group_id.0),
                subgroup_id_mode,
                publisher_priority,
                has_properties: (raw_type & SubgroupHeader::BIT_PROPERTIES) != 0,
                end_of_group_on_fin: (raw_type & SubgroupHeader::BIT_END_OF_GROUP) != 0,
            })));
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
    pub fn encode<B: BufMut>(&self, has_properties: bool, buf: &mut B) -> MoqFormatResult<()> {
        if !self.payload.is_empty() && self.status != ObjectStatus::Normal {
            return Err(MoqFormatError::ProtocolViolation(
                "non-empty object payload must have ObjectStatus::Normal".to_owned(),
            ));
        }
        QuicVarInt::new(self.object_id_delta)?.write_buf(buf)?;
        if has_properties {
            LocProperty::encode_object_properties(&self.properties, buf)?;
        }
        QuicVarInt::new(self.payload.len() as u64)?.write_buf(buf)?;
        if self.payload.is_empty() {
            QuicVarInt::new(self.status.to_wire())?.write_buf(buf)?;
        } else {
            buf.put_slice(&self.payload);
        }
        Ok(())
    }

    /// Non-blocking Subgroup Object parser for incremental stream buffers.
    pub fn try_decode(has_properties: bool, buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        let mut slice = buf.as_ref();
        let start_len = slice.len();

        let Some(id_delta) = QuicVarInt::try_read_buf(&mut slice) else {
            return Ok(None);
        };

        let prop_bytes_slice: Option<&[u8]> = if has_properties {
            let Some(prop_len_vi) = QuicVarInt::try_read_buf(&mut slice) else {
                return Ok(None);
            };
            let prop_len = prop_len_vi.0 as usize;
            if slice.len() < prop_len {
                return Ok(None);
            }
            let p = &slice[..prop_len];
            slice.advance(prop_len);
            Some(p)
        } else {
            None
        };

        let Some(payload_len_vi) = QuicVarInt::try_read_buf(&mut slice) else {
            return Ok(None);
        };
        let payload_len = payload_len_vi.0 as usize;

        let status = if payload_len == 0 {
            let Some(st) = QuicVarInt::try_read_buf(&mut slice) else {
                return Ok(None);
            };
            ObjectStatus::from_wire(st.0)?
        } else {
            if slice.len() < payload_len {
                return Ok(None);
            }
            slice.advance(payload_len);
            ObjectStatus::Normal
        };

        // Parse LOC properties only after verifying complete frame availability.
        let properties = if let Some(raw_prop_body) = prop_bytes_slice {
            let mut tmp = BytesMut::with_capacity(
                QuicVarInt::encoded_len(raw_prop_body.len() as u64) + raw_prop_body.len(),
            );
            QuicVarInt::new(raw_prop_body.len() as u64)?.write_buf(&mut tmp)?;
            tmp.put_slice(raw_prop_body);
            let mut prop_bytes = tmp.freeze();
            LocProperty::decode_object_properties(&mut prop_bytes)?
        } else {
            Vec::new()
        };

        let total_consumed = start_len - slice.len();
        let header_consumed = total_consumed - payload_len;
        buf.advance(header_consumed);
        let payload = if payload_len > 0 {
            buf.split_to(payload_len).freeze()
        } else {
            Bytes::new()
        };

        Ok(Some(Self {
            object_id_delta: id_delta.0,
            properties,
            status,
            payload,
        }))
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
    pub fn encode<B: BufMut>(&self, buf: &mut B) -> MoqFormatResult<()> {
        QuicVarInt::new(self.group_id.0)?.write_buf(buf)?;
        QuicVarInt::new(self.subgroup_id.0)?.write_buf(buf)?;
        QuicVarInt::new(self.object_id.0)?.write_buf(buf)?;
        buf.put_u8(self.publisher_priority.0);
        LocProperty::encode_object_properties(&self.properties, buf)?;
        QuicVarInt::new(self.payload.len() as u64)?.write_buf(buf)?;
        if self.payload.is_empty() {
            QuicVarInt::new(self.status.to_wire())?.write_buf(buf)?;
        } else {
            buf.put_slice(&self.payload);
        }
        Ok(())
    }

    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        let mut slice = buf.as_ref();
        let start_len = slice.len();

        let Some(group_id) = QuicVarInt::try_read_buf(&mut slice) else {
            return Ok(None);
        };
        let Some(subgroup_id) = QuicVarInt::try_read_buf(&mut slice) else {
            return Ok(None);
        };
        let Some(object_id) = QuicVarInt::try_read_buf(&mut slice) else {
            return Ok(None);
        };
        if slice.is_empty() {
            return Ok(None);
        }
        let prio = PublisherPriority(slice[0]);
        slice.advance(1);

        let Some(prop_len_vi) = QuicVarInt::try_read_buf(&mut slice) else {
            return Ok(None);
        };
        let prop_len = prop_len_vi.0 as usize;
        if slice.len() < prop_len {
            return Ok(None);
        }
        let raw_prop_body = &slice[..prop_len];
        slice.advance(prop_len);

        let Some(payload_len_vi) = QuicVarInt::try_read_buf(&mut slice) else {
            return Ok(None);
        };
        let payload_len = payload_len_vi.0 as usize;

        let status = if payload_len == 0 {
            let Some(st) = QuicVarInt::try_read_buf(&mut slice) else {
                return Ok(None);
            };
            ObjectStatus::from_wire(st.0)?
        } else {
            if slice.len() < payload_len {
                return Ok(None);
            }
            slice.advance(payload_len);
            ObjectStatus::Normal
        };

        let mut tmp = BytesMut::with_capacity(QuicVarInt::encoded_len(prop_len as u64) + prop_len);
        QuicVarInt::new(prop_len as u64)?.write_buf(&mut tmp)?;
        tmp.put_slice(raw_prop_body);
        let mut prop_bytes = tmp.freeze();
        let properties = LocProperty::decode_object_properties(&mut prop_bytes)?;

        let total_consumed = start_len - slice.len();
        buf.advance(total_consumed - payload_len);
        let payload = if payload_len > 0 {
            buf.split_to(payload_len).freeze()
        } else {
            Bytes::new()
        };

        Ok(Some(Self {
            group_id: GroupId(group_id.0),
            subgroup_id: SubgroupId(subgroup_id.0),
            object_id: ObjectId(object_id.0),
            publisher_priority: prio,
            properties,
            status,
            payload,
        }))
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

    pub fn encode<B: BufMut>(&self, buf: &mut B) -> MoqFormatResult<()> {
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

        QuicVarInt::new(flags)?.write_buf(buf)?;
        QuicVarInt::new(self.track_alias.0)?.write_buf(buf)?;
        QuicVarInt::new(self.group_id.0)?.write_buf(buf)?;
        if let Some(obj_id) = self.object_id
            && obj_id.0 != 0
        {
            QuicVarInt::new(obj_id.0)?.write_buf(buf)?;
        }
        if let Some(prio) = self.publisher_priority {
            buf.put_u8(prio.0);
        }
        if !self.properties.is_empty() {
            LocProperty::encode_object_properties(&self.properties, buf)?;
        }
        if is_status {
            QuicVarInt::new(self.status.to_wire())?.write_buf(buf)?;
        } else {
            buf.put_slice(&self.payload);
        }
        Ok(())
    }

    pub fn decode(mut buf: Bytes) -> MoqFormatResult<Self> {
        let flags = QuicVarInt::read_buf(&mut buf, "datagram.flags")?.0;
        if (flags & 0x10) != 0 || (flags & !0x2F) != 0 {
            return Err(MoqFormatError::ProtocolViolation(format!(
                "invalid OBJECT_DATAGRAM flags {flags:#x}"
            )));
        }
        let track_alias = TrackAlias(QuicVarInt::read_buf(&mut buf, "datagram.track_alias")?.0);
        let group_id = GroupId(QuicVarInt::read_buf(&mut buf, "datagram.group_id")?.0);
        let object_id = if (flags & Self::BIT_ZERO_OBJECT_ID) != 0 {
            Some(ObjectId(0))
        } else {
            Some(ObjectId(
                QuicVarInt::read_buf(&mut buf, "datagram.object_id")?.0,
            ))
        };
        let publisher_priority = if (flags & Self::BIT_DEFAULT_PRIORITY) != 0 {
            None
        } else {
            if !buf.has_remaining() {
                return Err(MoqFormatError::UnexpectedEof("datagram.priority"));
            }
            Some(PublisherPriority(buf.get_u8()))
        };
        let properties = if (flags & Self::BIT_PROPERTIES) != 0 {
            LocProperty::decode_object_properties(&mut buf)?
        } else {
            Vec::new()
        };
        let (status, payload) = if (flags & Self::BIT_STATUS_MODE) != 0 {
            let st = ObjectStatus::from_wire(QuicVarInt::read_buf(&mut buf, "datagram.status")?.0)?;
            if buf.has_remaining() {
                return Err(MoqFormatError::ProtocolViolation(
                    "trailing bytes in status OBJECT_DATAGRAM".to_owned(),
                ));
            }
            (st, Bytes::new())
        } else {
            (ObjectStatus::Normal, buf)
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
