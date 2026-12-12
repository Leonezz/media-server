use wire_codec::{ByteCursor, ByteWriter, WireEncode, WireInspect};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::{FullTrackName, GroupId, Location, RequestId, SubscriberPriority},
    transport::params::{GroupOrder, MessageParameter},
    varint::{read_varint_u64_cursor, write_varint_u64},
};

use super::{RequestStreamMessage, decode_parameters, read_bool_u8_cursor, read_request_id};

/// Strongly-typed `FETCH` mode (`Standalone` vs `RelativeJoining` vs `AbsoluteJoining`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchMode {
    /// `0x1`: Standalone range fetch on an explicit track.
    Standalone {
        track: FullTrackName,
        start: Location,
        end: Location,
    },
    /// `0x2`: Relative joining fetch attached to an active `SUBSCRIBE` request.
    RelativeJoining {
        joining_request_id: RequestId,
        joining_start_offset: u64,
    },
    /// `0x3`: Absolute joining fetch attached to an active `SUBSCRIBE` request.
    AbsoluteJoining {
        joining_request_id: RequestId,
        joining_start_group: GroupId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRequest {
    pub request_id: RequestId,
    pub subscriber_priority: SubscriberPriority,
    pub group_order: GroupOrder,
    pub mode: FetchMode,
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchOkMessage {
    pub request_id: RequestId,
    pub group_order: GroupOrder,
    pub end_of_track: bool,
    pub end_location: Location,
    pub parameters: Vec<MessageParameter>,
}

impl FetchMode {
    fn encode(&self, body: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        match self {
            FetchMode::Standalone { track, start, end } => {
                write_varint_u64(body, 0x1)?;
                track.encode(body)?;
                start.encode(body)?;
                end.encode(body)?;
            }
            FetchMode::RelativeJoining {
                joining_request_id,
                joining_start_offset,
            } => {
                write_varint_u64(body, 0x2)?;
                write_varint_u64(body, joining_request_id.0)?;
                write_varint_u64(body, *joining_start_offset)?;
            }
            FetchMode::AbsoluteJoining {
                joining_request_id,
                joining_start_group,
            } => {
                write_varint_u64(body, 0x3)?;
                write_varint_u64(body, joining_request_id.0)?;
                write_varint_u64(body, joining_start_group.0)?;
            }
        }

        Ok(())
    }

    fn decode<C: ByteCursor>(p: &mut C) -> MoqFormatResult<Self> {
        let f = &RequestStreamMessage::F;
        let fetch_type = read_varint_u64_cursor(p, f.fetch_type, "fetch.type")?;
        Ok(match fetch_type {
            0x1 => {
                let track = p.scope(f.track, FullTrackName::decode_wire)?;
                let start = p.scope(f.location, Location::decode_wire)?;
                let end = p.scope(f.location, Location::decode_wire)?;
                Self::Standalone { track, start, end }
            }
            0x2 => {
                let joining_request_id =
                    RequestId(read_varint_u64_cursor(p, f.joining_id, "fetch.joining_id")?);
                let joining_start_offset =
                    read_varint_u64_cursor(p, f.joining_offset, "fetch.joining_offset")?;
                Self::RelativeJoining {
                    joining_request_id,
                    joining_start_offset,
                }
            }
            0x3 => {
                let joining_request_id =
                    RequestId(read_varint_u64_cursor(p, f.joining_id, "fetch.joining_id")?);
                let joining_start_group = GroupId(read_varint_u64_cursor(
                    p,
                    f.joining_group,
                    "fetch.joining_group",
                )?);
                Self::AbsoluteJoining {
                    joining_request_id,
                    joining_start_group,
                }
            }
            other => {
                return Err(MoqFormatError::ProtocolViolation(format!(
                    "unknown fetch_type {other:#x}"
                )));
            }
        })
    }
}

impl FetchRequest {
    pub(super) fn encode_after_id(&self, body: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        body.write_u8(self.subscriber_priority.0);
        write_varint_u64(body, self.group_order.to_wire())?;
        self.mode.encode(body)?;
        MessageParameter::encode_list(&self.parameters, body)
    }

    pub(super) fn decode<C: ByteCursor>(p: &mut C) -> MoqFormatResult<Self> {
        let f = &RequestStreamMessage::F;
        let request_id = read_request_id(p, "fetch.request_id")?;
        let subscriber_priority = SubscriberPriority(
            p.u8(f.priority)
                .map_err(|_| MoqFormatError::UnexpectedEof("fetch.priority"))?,
        );
        let group_order = GroupOrder::from_wire(read_varint_u64_cursor(
            p,
            f.group_order,
            "fetch.group_order",
        )?)?;
        let mode = FetchMode::decode(p)?;
        let parameters = decode_parameters(p)?;
        Ok(Self {
            request_id,
            subscriber_priority,
            group_order,
            mode,
            parameters,
        })
    }
}

impl FetchOkMessage {
    pub(super) fn encode_after_id(&self, body: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        write_varint_u64(body, self.group_order.to_wire())?;
        body.write_u8(u8::from(self.end_of_track));
        self.end_location.encode(body)?;
        MessageParameter::encode_list(&self.parameters, body)
    }

    pub(super) fn decode<C: ByteCursor>(p: &mut C) -> MoqFormatResult<Self> {
        let f = &RequestStreamMessage::F;
        let request_id = read_request_id(p, "fetch_ok.request_id")?;
        let group_order = GroupOrder::from_wire(read_varint_u64_cursor(
            p,
            f.group_order,
            "fetch_ok.group_order",
        )?)?;
        let end_of_track = read_bool_u8_cursor(p, f.end_of_track, "fetch_ok.end_of_track")?;
        let end_location = p.scope(f.location, Location::decode_wire)?;
        let parameters = decode_parameters(p)?;
        Ok(Self {
            request_id,
            group_order,
            end_of_track,
            end_location,
            parameters,
        })
    }
}
