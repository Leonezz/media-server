use wire_codec::{ByteCursor, ByteWriter, WireEncode, WireInspect};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::{FullTrackName, Location, RequestId, SubscriberPriority, TrackAlias},
    transport::{
        error_codes::RequestErrorCode,
        params::{GroupOrder, MessageParameter, SubscriptionFilter},
    },
    varint::{
        read_varint_string_cursor, read_varint_u64_cursor, write_varint_str, write_varint_u64,
    },
};

use super::{RequestStreamMessage, decode_parameters, read_bool_u8_cursor, read_request_id};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishRequest {
    pub request_id: RequestId,
    pub track: FullTrackName,
    pub track_alias: TrackAlias,
    pub group_order: GroupOrder,
    pub largest_location: Option<Location>,
    pub forward: bool,
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishOkMessage {
    pub request_id: RequestId,
    pub forward: bool,
    pub subscriber_priority: SubscriberPriority,
    pub group_order: GroupOrder,
    pub filter: SubscriptionFilter,
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishDoneMessage {
    pub request_id: RequestId,
    pub status_code: RequestErrorCode,
    pub stream_count: u64,
    pub reason_phrase: String,
}

impl PublishRequest {
    pub(super) fn encode_after_id(&self, body: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        self.track.encode(body)?;
        write_varint_u64(body, self.track_alias.0)?;
        write_varint_u64(body, self.group_order.to_wire())?;
        match self.largest_location {
            Some(loc) => {
                body.write_u8(1);
                loc.encode(body)?;
            }
            None => body.write_u8(0),
        }
        body.write_u8(u8::from(self.forward));
        MessageParameter::encode_list(&self.parameters, body)
    }

    pub(super) fn decode<C: ByteCursor>(p: &mut C) -> MoqFormatResult<Self> {
        let f = &RequestStreamMessage::F;
        let request_id = read_request_id(p, "publish.request_id")?;
        let track = p.scope(f.track, FullTrackName::decode_wire)?;
        let track_alias = TrackAlias(read_varint_u64_cursor(
            p,
            f.track_alias,
            "publish.track_alias",
        )?);
        let group_order = GroupOrder::from_wire(read_varint_u64_cursor(
            p,
            f.group_order,
            "publish.group_order",
        )?)?;
        let content_exists = read_bool_u8_cursor(p, f.content_exists, "publish.content_exists")?;
        let largest_location = if content_exists {
            Some(p.scope(f.location, Location::decode_wire)?)
        } else {
            None
        };
        let forward = read_bool_u8_cursor(p, f.forward, "publish.forward")?;
        let parameters = decode_parameters(p)?;
        Ok(Self {
            request_id,
            track,
            track_alias,
            group_order,
            largest_location,
            forward,
            parameters,
        })
    }
}

impl PublishOkMessage {
    pub(super) fn encode_after_id(&self, body: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        body.write_u8(u8::from(self.forward));
        body.write_u8(self.subscriber_priority.0);
        write_varint_u64(body, self.group_order.to_wire())?;
        self.filter.encode(body)?;
        MessageParameter::encode_list(&self.parameters, body)
    }

    pub(super) fn decode<C: ByteCursor>(p: &mut C) -> MoqFormatResult<Self> {
        let f = &RequestStreamMessage::F;
        let request_id = read_request_id(p, "publish_ok.request_id")?;
        let forward = read_bool_u8_cursor(p, f.forward, "publish_ok.forward")?;
        let subscriber_priority = SubscriberPriority(
            p.u8(f.priority)
                .map_err(|_| MoqFormatError::UnexpectedEof("publish_ok.priority"))?,
        );
        let group_order = GroupOrder::from_wire(read_varint_u64_cursor(
            p,
            f.group_order,
            "publish_ok.group_order",
        )?)?;
        let filter = p.scope(f.filter, SubscriptionFilter::decode_wire)?;
        let parameters = decode_parameters(p)?;
        Ok(Self {
            request_id,
            forward,
            subscriber_priority,
            group_order,
            filter,
            parameters,
        })
    }
}

impl PublishDoneMessage {
    pub(super) fn encode_after_id(&self, body: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        write_varint_u64(body, self.status_code.to_code())?;
        write_varint_u64(body, self.stream_count)?;
        write_varint_str(body, &self.reason_phrase)
    }

    pub(super) fn decode<C: ByteCursor>(p: &mut C) -> MoqFormatResult<Self> {
        let f = &RequestStreamMessage::F;
        let request_id = read_request_id(p, "publish_done.request_id")?;
        let status_code = RequestErrorCode::from_code(read_varint_u64_cursor(
            p,
            f.status_code,
            "publish_done.status",
        )?);
        let stream_count = read_varint_u64_cursor(p, f.stream_count, "publish_done.stream_count")?;
        let reason_phrase =
            read_varint_string_cursor(p, f.reason_len, f.reason, "publish_done.reason")?;
        Ok(Self {
            request_id,
            status_code,
            stream_count,
            reason_phrase,
        })
    }
}
