//! Request stream routing, subscriptions and request lifecycle messages.
pub(super) mod fetch;
pub(super) mod publish;

use tokio_util::{
    bytes::{Buf, BytesMut},
    codec::Decoder,
};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, FieldSpec, FramedWireCodec, StructSchema, WireDecode,
    WireEncode, WireFrame, WireInspect,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::{FullTrackName, RequestId, SubscriberPriority, TrackAlias, TrackNamespace},
    transport::{
        error_codes::RequestErrorCode,
        params::{GroupOrder, MessageParameter, SubscriptionFilter},
    },
    varint::{
        read_varint_string_cursor, read_varint_u64_cursor, write_varint_str, write_varint_u64,
    },
};

use fetch::{FetchOkMessage, FetchRequest};
use publish::{PublishDoneMessage, PublishOkMessage, PublishRequest};

use super::{
    MSG_FETCH, MSG_FETCH_OK, MSG_PUBLISH, MSG_PUBLISH_DONE, MSG_PUBLISH_NAMESPACE, MSG_PUBLISH_OK,
    MSG_REQUEST_ERROR, MSG_REQUEST_OK, MSG_REQUEST_UPDATE, MSG_SUBSCRIBE, MSG_SUBSCRIBE_NAMESPACE,
    MSG_SUBSCRIBE_OK, MSG_TRACK_STATUS, RequestStreamMessage,
    framing::{decode_framed_message, encode_framed_message, peek_framed_len},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscribeRequest {
    pub request_id: RequestId,
    pub track: FullTrackName,
    pub parameters: Vec<MessageParameter>,
}

impl SubscribeRequest {
    pub fn subscriber_priority(&self) -> SubscriberPriority {
        self.parameters
            .iter()
            .find_map(|p| match p {
                MessageParameter::SubscriberPriority(prio) => Some(*prio),
                _ => None,
            })
            .unwrap_or_default()
    }

    pub fn group_order(&self) -> GroupOrder {
        self.parameters
            .iter()
            .find_map(|p| match p {
                MessageParameter::GroupOrder(order) => Some(*order),
                _ => None,
            })
            .unwrap_or_default()
    }

    pub fn filter(&self) -> SubscriptionFilter {
        self.parameters
            .iter()
            .find_map(|p| match p {
                MessageParameter::SubscriptionFilter(f) => Some(*f),
                _ => None,
            })
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscribeOkMessage {
    pub request_id: RequestId,
    pub track_alias: TrackAlias,
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishNamespaceRequest {
    pub request_id: RequestId,
    pub namespace: TrackNamespace,
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscribeNamespaceRequest {
    pub request_id: RequestId,
    pub namespace_prefix: TrackNamespace,
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackStatusRequest {
    pub request_id: RequestId,
    pub track: FullTrackName,
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestUpdateMessage {
    pub request_id: RequestId,
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestOkMessage {
    pub request_id: RequestId,
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestErrorMessage {
    pub request_id: RequestId,
    pub error_code: RequestErrorCode,
    pub retry_interval_ms: Option<u64>,
    pub reason_phrase: String,
}

impl RequestStreamMessage {
    pub fn request_id(&self) -> RequestId {
        self.header().1
    }

    fn header(&self) -> (u64, RequestId) {
        match self {
            Self::Subscribe(m) => (MSG_SUBSCRIBE, m.request_id),
            Self::SubscribeOk(m) => (MSG_SUBSCRIBE_OK, m.request_id),
            Self::PublishNamespace(m) => (MSG_PUBLISH_NAMESPACE, m.request_id),
            Self::SubscribeNamespace(m) => (MSG_SUBSCRIBE_NAMESPACE, m.request_id),
            Self::Publish(m) => (MSG_PUBLISH, m.request_id),
            Self::PublishOk(m) => (MSG_PUBLISH_OK, m.request_id),
            Self::PublishDone(m) => (MSG_PUBLISH_DONE, m.request_id),
            Self::Fetch(m) => (MSG_FETCH, m.request_id),
            Self::FetchOk(m) => (MSG_FETCH_OK, m.request_id),
            Self::TrackStatus(m) => (MSG_TRACK_STATUS, m.request_id),
            Self::RequestUpdate(m) => (MSG_REQUEST_UPDATE, m.request_id),
            Self::RequestOk(m) => (MSG_REQUEST_OK, m.request_id),
            Self::RequestError(m) => (MSG_REQUEST_ERROR, m.request_id),
        }
    }

    pub const fn is_request_initiator(&self) -> bool {
        matches!(
            self,
            Self::Subscribe(_)
                | Self::PublishNamespace(_)
                | Self::SubscribeNamespace(_)
                | Self::Publish(_)
                | Self::Fetch(_)
                | Self::TrackStatus(_)
        )
    }

    #[inline]
    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        FramedWireCodec::<Self>::new().decode(buf)
    }

    fn decode_payload<C: ByteCursor>(msg_type: u64, p: &mut C) -> MoqFormatResult<Self> {
        let f = &Self::F;
        Ok(match msg_type {
            MSG_SUBSCRIBE => Self::Subscribe(SubscribeRequest {
                request_id: read_request_id(p, "subscribe.request_id")?,
                track: p.scope(f.track, FullTrackName::decode_wire)?,
                parameters: decode_parameters(p)?,
            }),
            MSG_SUBSCRIBE_OK => Self::SubscribeOk(SubscribeOkMessage {
                request_id: read_request_id(p, "subscribe_ok.request_id")?,
                track_alias: TrackAlias(read_varint_u64_cursor(
                    p,
                    f.track_alias,
                    "subscribe_ok.track_alias",
                )?),
                parameters: decode_parameters(p)?,
            }),
            MSG_PUBLISH_NAMESPACE => Self::PublishNamespace(PublishNamespaceRequest {
                request_id: read_request_id(p, "publish_namespace.request_id")?,
                namespace: p.scope(f.namespace, TrackNamespace::decode_wire)?,
                parameters: decode_parameters(p)?,
            }),
            MSG_SUBSCRIBE_NAMESPACE => Self::SubscribeNamespace(SubscribeNamespaceRequest {
                request_id: read_request_id(p, "subscribe_namespace.request_id")?,
                namespace_prefix: p.scope(f.namespace, TrackNamespace::decode_wire)?,
                parameters: decode_parameters(p)?,
            }),
            MSG_TRACK_STATUS => Self::TrackStatus(TrackStatusRequest {
                request_id: read_request_id(p, "track_status.request_id")?,
                track: p.scope(f.track, FullTrackName::decode_wire)?,
                parameters: decode_parameters(p)?,
            }),
            MSG_REQUEST_UPDATE => Self::RequestUpdate(RequestUpdateMessage {
                request_id: read_request_id(p, "request_update.request_id")?,
                parameters: decode_parameters(p)?,
            }),
            MSG_REQUEST_OK => Self::RequestOk(RequestOkMessage {
                request_id: read_request_id(p, "request_ok.request_id")?,
                parameters: decode_parameters(p)?,
            }),
            MSG_PUBLISH => Self::Publish(PublishRequest::decode(p)?),
            MSG_PUBLISH_OK => Self::PublishOk(PublishOkMessage::decode(p)?),
            MSG_PUBLISH_DONE => Self::PublishDone(PublishDoneMessage::decode(p)?),
            MSG_FETCH => Self::Fetch(FetchRequest::decode(p)?),
            MSG_FETCH_OK => Self::FetchOk(FetchOkMessage::decode(p)?),
            MSG_REQUEST_ERROR => Self::RequestError(RequestErrorMessage::decode(p)?),
            other => {
                return Err(MoqFormatError::ProtocolViolation(format!(
                    "unknown request stream message type {other:#x}"
                )));
            }
        })
    }
}

impl WireEncode for RequestStreamMessage {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let (kind, request_id) = self.header();
        encode_framed_message(kind, writer, |body| {
            write_varint_u64(body, request_id.0)?;
            let parameters = match self {
                Self::Subscribe(m) => {
                    m.track.encode(body)?;
                    &m.parameters
                }
                Self::SubscribeOk(m) => {
                    write_varint_u64(body, m.track_alias.0)?;
                    &m.parameters
                }
                Self::PublishNamespace(m) => {
                    m.namespace.encode(body)?;
                    &m.parameters
                }
                Self::SubscribeNamespace(m) => {
                    m.namespace_prefix.encode(body)?;
                    &m.parameters
                }
                Self::TrackStatus(m) => {
                    m.track.encode(body)?;
                    &m.parameters
                }
                Self::RequestOk(m) => &m.parameters,
                Self::RequestUpdate(m) => &m.parameters,
                Self::Publish(m) => return m.encode_after_id(body),
                Self::PublishOk(m) => return m.encode_after_id(body),
                Self::PublishDone(m) => return m.encode_after_id(body),
                Self::Fetch(m) => return m.encode_after_id(body),
                Self::FetchOk(m) => return m.encode_after_id(body),
                Self::RequestError(m) => return m.encode_after_id(body),
            };
            MessageParameter::encode_list(parameters, body)
        })
    }
}

impl RequestErrorMessage {
    fn encode_after_id(&self, body: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        write_varint_u64(body, self.error_code.to_code())?;
        let retry_wire = self.retry_interval_ms.map_or(0, |ms| ms.saturating_add(1));
        write_varint_u64(body, retry_wire)?;
        write_varint_str(body, &self.reason_phrase)
    }

    fn decode<C: ByteCursor>(p: &mut C) -> MoqFormatResult<Self> {
        let f = &RequestStreamMessage::F;
        let request_id = read_request_id(p, "request_error.request_id")?;
        let error_code = RequestErrorCode::from_code(read_varint_u64_cursor(
            p,
            f.status_code,
            "request_error.code",
        )?);
        let retry_wire =
            read_varint_u64_cursor(p, f.retry_interval, "request_error.retry_interval")?;
        let retry_interval_ms = retry_wire.checked_sub(1);
        let reason_phrase =
            read_varint_string_cursor(p, f.reason_len, f.reason, "request_error.reason")?;
        Ok(Self {
            request_id,
            error_code,
            retry_interval_ms,
            reason_phrase,
        })
    }
}

impl WireInspect for RequestStreamMessage {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        decode_framed_message(
            cursor,
            "request",
            (f.message_type, "request.message_type"),
            (f.message_length, "request.message_length"),
            (f.message_payload, "request.message_payload"),
            Self::decode_payload,
        )
    }
}

impl WireDecode for RequestStreamMessage {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireFrame for RequestStreamMessage {
    #[inline]
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        Ok(peek_framed_len(buf))
    }
}

fn read_request_id<C: ByteCursor>(p: &mut C, context: &'static str) -> MoqFormatResult<RequestId> {
    read_varint_u64_cursor(p, RequestStreamMessage::F.request_id, context).map(RequestId)
}

fn decode_parameters<C: ByteCursor>(cursor: &mut C) -> MoqFormatResult<Vec<MessageParameter>> {
    let bytes = cursor.remaining_bytes(RequestStreamMessage::F.parameters);
    let mut r = ByteReader::new(bytes);
    let params = MessageParameter::decode_list(&mut r)?;
    if r.has_remaining() {
        return Err(MoqFormatError::ProtocolViolation(format!(
            "trailing {} bytes after parameters",
            r.remaining()
        )));
    }
    Ok(params)
}

fn read_bool_u8_cursor<C: ByteCursor>(
    cursor: &mut C,
    field_spec: FieldSpec,
    field: &'static str,
) -> MoqFormatResult<bool> {
    let b = cursor
        .u8(field_spec)
        .map_err(|_| MoqFormatError::UnexpectedEof(field))?;
    match b {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(MoqFormatError::ProtocolViolation(format!(
            "invalid boolean byte {other:#x} in {field}"
        ))),
    }
}
