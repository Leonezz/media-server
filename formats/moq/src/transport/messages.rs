use std::time::Duration;

use tokio_util::bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::{
        FullTrackName, GroupId, Location, RequestId, SubscriberPriority, TrackAlias, TrackNamespace,
    },
    transport::{
        error_codes::RequestErrorCode,
        kvp::{decode_single_stream_kvps, encode_single_stream_kvps},
        params::{GroupOrder, MessageParameter, SetupOption, SubscriptionFilter},
    },
    varint::{QuicVarInt, read_varint_string, write_varint_str},
};

// ============================================================================
// Normative Message Type Identifiers (draft-ietf-moq-transport main branch)
// ============================================================================
pub const MSG_REQUEST_UPDATE: u64 = 0x02;
pub const MSG_SUBSCRIBE: u64 = 0x03;
pub const MSG_SUBSCRIBE_OK: u64 = 0x04;
pub const MSG_REQUEST_ERROR: u64 = 0x05;
pub const MSG_PUBLISH_NAMESPACE: u64 = 0x06;
pub const MSG_REQUEST_OK: u64 = 0x07;
pub const MSG_PUBLISH_DONE: u64 = 0x0B;
pub const MSG_TRACK_STATUS: u64 = 0x0D;
pub const MSG_GOAWAY: u64 = 0x10;
pub const MSG_SUBSCRIBE_NAMESPACE: u64 = 0x11;
pub const MSG_MAX_REQUEST_ID: u64 = 0x15;
pub const MSG_FETCH: u64 = 0x16;
pub const MSG_FETCH_OK: u64 = 0x18;
pub const MSG_REQUESTS_BLOCKED: u64 = 0x1A;
pub const MSG_PUBLISH: u64 = 0x1D;
pub const MSG_PUBLISH_OK: u64 = 0x1E;
pub const MSG_SETUP: u64 = 0x2F00;

/// Encode a MOQT control or request-stream message using `Type (vi64) + Length (u16 BE) + Payload`.
pub fn encode_framed_message<F, B>(msg_type: u64, buf: &mut B, write_body: F) -> MoqFormatResult<()>
where
    B: BufMut,
    F: FnOnce(&mut BytesMut) -> MoqFormatResult<()>,
{
    let mut payload = BytesMut::with_capacity(64);
    write_body(&mut payload)?;
    let len =
        u16::try_from(payload.len()).map_err(|_| MoqFormatError::MessageTooLarge(payload.len()))?;
    QuicVarInt::new(msg_type)?.write_buf(buf)?;
    buf.put_u16(len);
    buf.put_slice(&payload);
    Ok(())
}

/// Non-blocking frame extractor for Sans-I/O stream buffers.
/// Returns `Ok(None)` if `buf` does not yet hold a complete `Type (vi64) + Length (16) + Payload`.
pub fn try_extract_raw_frame(buf: &mut BytesMut) -> MoqFormatResult<Option<(u64, Bytes)>> {
    let mut peek = CursorSlice {
        slice: buf.as_ref(),
        pos: 0,
    };
    let Some(msg_type) = QuicVarInt::try_read_buf(&mut peek) else {
        return Ok(None);
    };
    if peek.remaining() < 2 {
        return Ok(None);
    }
    let payload_len = peek.get_u16() as usize;
    if peek.remaining() < payload_len {
        return Ok(None);
    }
    let header_len = peek.pos;
    buf.advance(header_len);
    let payload = buf.split_to(payload_len).freeze();
    Ok(Some((msg_type.0, payload)))
}

struct CursorSlice<'a> {
    slice: &'a [u8],
    pos: usize,
}

impl Buf for CursorSlice<'_> {
    fn remaining(&self) -> usize {
        self.slice.len().saturating_sub(self.pos)
    }

    fn chunk(&self) -> &[u8] {
        &self.slice[self.pos..]
    }

    fn advance(&mut self, cnt: usize) {
        self.pos += cnt;
    }
}

// ============================================================================
// Control Stream Messages (Session-Level)
// ============================================================================

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SetupMessage {
    pub options: Vec<SetupOption>,
}

impl SetupMessage {
    pub fn path(&self) -> Option<&str> {
        self.options.iter().find_map(|o| match o {
            SetupOption::Path(p) => Some(p.as_str()),
            _ => None,
        })
    }

    pub fn max_request_id(&self) -> Option<RequestId> {
        self.options.iter().find_map(|o| match o {
            SetupOption::MaxRequestId(id) => Some(*id),
            _ => None,
        })
    }

    pub fn implementation(&self) -> Option<&str> {
        self.options.iter().find_map(|o| match o {
            SetupOption::MoqtImplementation(s) => Some(s.as_str()),
            _ => None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoawayMessage {
    pub new_session_uri: String,
    pub timeout: Option<Duration>,
}

/// Messages permitted on the primary session Control Stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlStreamMessage {
    Setup(SetupMessage),
    Goaway(GoawayMessage),
    MaxRequestId(RequestId),
    RequestsBlocked(RequestId),
}

impl ControlStreamMessage {
    pub fn encode<B: BufMut>(&self, buf: &mut B) -> MoqFormatResult<()> {
        match self {
            Self::Setup(setup) => encode_framed_message(MSG_SETUP, buf, |body| {
                let mut raw = Vec::with_capacity(setup.options.len());
                for opt in &setup.options {
                    raw.push(opt.to_raw()?);
                }
                encode_single_stream_kvps(&raw, body)
            }),
            Self::Goaway(goaway) => encode_framed_message(MSG_GOAWAY, buf, |body| {
                write_varint_str(body, &goaway.new_session_uri)?;
                if let Some(d) = goaway.timeout {
                    QuicVarInt::new(d.as_millis() as u64)?.write_buf(body)?;
                }
                Ok(())
            }),
            Self::MaxRequestId(id) => encode_framed_message(MSG_MAX_REQUEST_ID, buf, |body| {
                QuicVarInt::new(id.0)?.write_buf(body)
            }),
            Self::RequestsBlocked(id) => encode_framed_message(MSG_REQUESTS_BLOCKED, buf, |body| {
                QuicVarInt::new(id.0)?.write_buf(body)
            }),
        }
    }

    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        let Some((msg_type, mut payload)) = try_extract_raw_frame(buf)? else {
            return Ok(None);
        };
        let msg = match msg_type {
            MSG_SETUP => {
                let raw_kvps = decode_single_stream_kvps(&mut payload, "setup.options")?;
                let options = raw_kvps
                    .into_iter()
                    .map(SetupOption::from_raw)
                    .collect::<MoqFormatResult<Vec<_>>>()?;
                Self::Setup(SetupMessage { options })
            }
            MSG_GOAWAY => {
                let new_session_uri = read_varint_string(&mut payload, "goaway.new_session_uri")?;
                let timeout = if payload.has_remaining() {
                    Some(Duration::from_millis(
                        QuicVarInt::read_buf(&mut payload, "goaway.timeout")?.0,
                    ))
                } else {
                    None
                };
                Self::Goaway(GoawayMessage {
                    new_session_uri,
                    timeout,
                })
            }
            MSG_MAX_REQUEST_ID => {
                let id = RequestId(QuicVarInt::read_buf(&mut payload, "max_request_id")?.0);
                Self::MaxRequestId(id)
            }
            MSG_REQUESTS_BLOCKED => {
                let id = RequestId(QuicVarInt::read_buf(&mut payload, "requests_blocked")?.0);
                Self::RequestsBlocked(id)
            }
            other => {
                return Err(MoqFormatError::ProtocolViolation(format!(
                    "unexpected message type {other:#x} on MOQT control stream"
                )));
            }
        };
        if payload.has_remaining() {
            return Err(MoqFormatError::ProtocolViolation(format!(
                "trailing {} bytes in control message {msg_type:#x}",
                payload.remaining()
            )));
        }
        Ok(Some(msg))
    }
}

// ============================================================================
// Bidirectional Request Stream Messages
// ============================================================================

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

/// Strongly-typed message union carried over per-transaction Bidirectional Request Streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestStreamMessage {
    Subscribe(SubscribeRequest),
    SubscribeOk(SubscribeOkMessage),
    PublishNamespace(PublishNamespaceRequest),
    SubscribeNamespace(SubscribeNamespaceRequest),
    Publish(PublishRequest),
    PublishOk(PublishOkMessage),
    PublishDone(PublishDoneMessage),
    Fetch(FetchRequest),
    FetchOk(FetchOkMessage),
    TrackStatus(TrackStatusRequest),
    RequestUpdate(RequestUpdateMessage),
    RequestOk(RequestOkMessage),
    RequestError(RequestErrorMessage),
}

impl RequestStreamMessage {
    pub fn request_id(&self) -> RequestId {
        match self {
            Self::Subscribe(m) => m.request_id,
            Self::SubscribeOk(m) => m.request_id,
            Self::PublishNamespace(m) => m.request_id,
            Self::SubscribeNamespace(m) => m.request_id,
            Self::Publish(m) => m.request_id,
            Self::PublishOk(m) => m.request_id,
            Self::PublishDone(m) => m.request_id,
            Self::Fetch(m) => m.request_id,
            Self::FetchOk(m) => m.request_id,
            Self::TrackStatus(m) => m.request_id,
            Self::RequestUpdate(m) => m.request_id,
            Self::RequestOk(m) => m.request_id,
            Self::RequestError(m) => m.request_id,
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

    pub fn encode<B: BufMut>(&self, buf: &mut B) -> MoqFormatResult<()> {
        match self {
            Self::Subscribe(m) => encode_framed_message(MSG_SUBSCRIBE, buf, |body| {
                QuicVarInt::new(m.request_id.0)?.write_buf(body)?;
                m.track.write_buf(body)?;
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::SubscribeOk(m) => encode_framed_message(MSG_SUBSCRIBE_OK, buf, |body| {
                QuicVarInt::new(m.request_id.0)?.write_buf(body)?;
                QuicVarInt::new(m.track_alias.0)?.write_buf(body)?;
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::PublishNamespace(m) => {
                encode_framed_message(MSG_PUBLISH_NAMESPACE, buf, |body| {
                    QuicVarInt::new(m.request_id.0)?.write_buf(body)?;
                    m.namespace.write_buf(body)?;
                    MessageParameter::encode_list(&m.parameters, body)
                })
            }
            Self::SubscribeNamespace(m) => {
                encode_framed_message(MSG_SUBSCRIBE_NAMESPACE, buf, |body| {
                    QuicVarInt::new(m.request_id.0)?.write_buf(body)?;
                    m.namespace_prefix.write_buf(body)?;
                    MessageParameter::encode_list(&m.parameters, body)
                })
            }
            Self::Publish(m) => encode_framed_message(MSG_PUBLISH, buf, |body| {
                QuicVarInt::new(m.request_id.0)?.write_buf(body)?;
                m.track.write_buf(body)?;
                QuicVarInt::new(m.track_alias.0)?.write_buf(body)?;
                QuicVarInt::new(m.group_order.to_wire())?.write_buf(body)?;
                match m.largest_location {
                    Some(loc) => {
                        body.put_u8(1);
                        loc.write_buf(body)?;
                    }
                    None => body.put_u8(0),
                }
                body.put_u8(u8::from(m.forward));
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::PublishOk(m) => encode_framed_message(MSG_PUBLISH_OK, buf, |body| {
                QuicVarInt::new(m.request_id.0)?.write_buf(body)?;
                body.put_u8(u8::from(m.forward));
                body.put_u8(m.subscriber_priority.0);
                QuicVarInt::new(m.group_order.to_wire())?.write_buf(body)?;
                m.filter.write_buf(body)?;
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::PublishDone(m) => encode_framed_message(MSG_PUBLISH_DONE, buf, |body| {
                QuicVarInt::new(m.request_id.0)?.write_buf(body)?;
                QuicVarInt::new(m.status_code.to_code())?.write_buf(body)?;
                QuicVarInt::new(m.stream_count)?.write_buf(body)?;
                write_varint_str(body, &m.reason_phrase)
            }),
            Self::Fetch(m) => encode_framed_message(MSG_FETCH, buf, |body| {
                QuicVarInt::new(m.request_id.0)?.write_buf(body)?;
                body.put_u8(m.subscriber_priority.0);
                QuicVarInt::new(m.group_order.to_wire())?.write_buf(body)?;
                match &m.mode {
                    FetchMode::Standalone { track, start, end } => {
                        QuicVarInt(0x1).write_buf(body)?;
                        track.write_buf(body)?;
                        start.write_buf(body)?;
                        end.write_buf(body)?;
                    }
                    FetchMode::RelativeJoining {
                        joining_request_id,
                        joining_start_offset,
                    } => {
                        QuicVarInt(0x2).write_buf(body)?;
                        QuicVarInt::new(joining_request_id.0)?.write_buf(body)?;
                        QuicVarInt::new(*joining_start_offset)?.write_buf(body)?;
                    }
                    FetchMode::AbsoluteJoining {
                        joining_request_id,
                        joining_start_group,
                    } => {
                        QuicVarInt(0x3).write_buf(body)?;
                        QuicVarInt::new(joining_request_id.0)?.write_buf(body)?;
                        QuicVarInt::new(joining_start_group.0)?.write_buf(body)?;
                    }
                }
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::FetchOk(m) => encode_framed_message(MSG_FETCH_OK, buf, |body| {
                QuicVarInt::new(m.request_id.0)?.write_buf(body)?;
                QuicVarInt::new(m.group_order.to_wire())?.write_buf(body)?;
                body.put_u8(u8::from(m.end_of_track));
                m.end_location.write_buf(body)?;
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::TrackStatus(m) => encode_framed_message(MSG_TRACK_STATUS, buf, |body| {
                QuicVarInt::new(m.request_id.0)?.write_buf(body)?;
                m.track.write_buf(body)?;
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::RequestUpdate(m) => encode_framed_message(MSG_REQUEST_UPDATE, buf, |body| {
                QuicVarInt::new(m.request_id.0)?.write_buf(body)?;
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::RequestOk(m) => encode_framed_message(MSG_REQUEST_OK, buf, |body| {
                QuicVarInt::new(m.request_id.0)?.write_buf(body)?;
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::RequestError(m) => encode_framed_message(MSG_REQUEST_ERROR, buf, |body| {
                QuicVarInt::new(m.request_id.0)?.write_buf(body)?;
                QuicVarInt::new(m.error_code.to_code())?.write_buf(body)?;
                let retry_wire = m.retry_interval_ms.map_or(0, |ms| ms.saturating_add(1));
                QuicVarInt::new(retry_wire)?.write_buf(body)?;
                write_varint_str(body, &m.reason_phrase)
            }),
        }
    }

    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        let Some((msg_type, mut payload)) = try_extract_raw_frame(buf)? else {
            return Ok(None);
        };
        let p = &mut payload;
        let msg = match msg_type {
            MSG_SUBSCRIBE => {
                let request_id = RequestId(QuicVarInt::read_buf(p, "subscribe.request_id")?.0);
                let track = FullTrackName::read_buf(p)?;
                let parameters = MessageParameter::decode_list(p)?;
                Self::Subscribe(SubscribeRequest {
                    request_id,
                    track,
                    parameters,
                })
            }
            MSG_SUBSCRIBE_OK => {
                let request_id = RequestId(QuicVarInt::read_buf(p, "subscribe_ok.request_id")?.0);
                let track_alias =
                    TrackAlias(QuicVarInt::read_buf(p, "subscribe_ok.track_alias")?.0);
                let parameters = MessageParameter::decode_list(p)?;
                Self::SubscribeOk(SubscribeOkMessage {
                    request_id,
                    track_alias,
                    parameters,
                })
            }
            MSG_PUBLISH_NAMESPACE => {
                let request_id =
                    RequestId(QuicVarInt::read_buf(p, "publish_namespace.request_id")?.0);
                let namespace = TrackNamespace::read_buf(p)?;
                let parameters = MessageParameter::decode_list(p)?;
                Self::PublishNamespace(PublishNamespaceRequest {
                    request_id,
                    namespace,
                    parameters,
                })
            }
            MSG_SUBSCRIBE_NAMESPACE => {
                let request_id =
                    RequestId(QuicVarInt::read_buf(p, "subscribe_namespace.request_id")?.0);
                let namespace_prefix = TrackNamespace::read_buf(p)?;
                let parameters = MessageParameter::decode_list(p)?;
                Self::SubscribeNamespace(SubscribeNamespaceRequest {
                    request_id,
                    namespace_prefix,
                    parameters,
                })
            }
            MSG_PUBLISH => {
                let request_id = RequestId(QuicVarInt::read_buf(p, "publish.request_id")?.0);
                let track = FullTrackName::read_buf(p)?;
                let track_alias = TrackAlias(QuicVarInt::read_buf(p, "publish.track_alias")?.0);
                let group_order =
                    GroupOrder::from_wire(QuicVarInt::read_buf(p, "publish.group_order")?.0)?;
                if p.remaining() < 1 {
                    return Err(MoqFormatError::UnexpectedEof("publish.content_exists"));
                }
                let content_exists = read_bool_u8(p, "publish.content_exists")?;
                let largest_location = if content_exists {
                    Some(Location::read_buf(p, "publish.largest_location")?)
                } else {
                    None
                };
                let forward = read_bool_u8(p, "publish.forward")?;
                let parameters = MessageParameter::decode_list(p)?;
                Self::Publish(PublishRequest {
                    request_id,
                    track,
                    track_alias,
                    group_order,
                    largest_location,
                    forward,
                    parameters,
                })
            }
            MSG_PUBLISH_OK => {
                let request_id = RequestId(QuicVarInt::read_buf(p, "publish_ok.request_id")?.0);
                let forward = read_bool_u8(p, "publish_ok.forward")?;
                if p.remaining() < 1 {
                    return Err(MoqFormatError::UnexpectedEof("publish_ok.priority"));
                }
                let subscriber_priority = SubscriberPriority(p.get_u8());
                let group_order =
                    GroupOrder::from_wire(QuicVarInt::read_buf(p, "publish_ok.group_order")?.0)?;
                let filter = SubscriptionFilter::read_buf(p)?;
                let parameters = MessageParameter::decode_list(p)?;
                Self::PublishOk(PublishOkMessage {
                    request_id,
                    forward,
                    subscriber_priority,
                    group_order,
                    filter,
                    parameters,
                })
            }
            MSG_PUBLISH_DONE => {
                let request_id = RequestId(QuicVarInt::read_buf(p, "publish_done.request_id")?.0);
                let status_code =
                    RequestErrorCode::from_code(QuicVarInt::read_buf(p, "publish_done.status")?.0);
                let stream_count = QuicVarInt::read_buf(p, "publish_done.stream_count")?.0;
                let reason_phrase = read_varint_string(p, "publish_done.reason")?;
                Self::PublishDone(PublishDoneMessage {
                    request_id,
                    status_code,
                    stream_count,
                    reason_phrase,
                })
            }
            MSG_FETCH => {
                let request_id = RequestId(QuicVarInt::read_buf(p, "fetch.request_id")?.0);
                if p.remaining() < 1 {
                    return Err(MoqFormatError::UnexpectedEof("fetch.priority"));
                }
                let subscriber_priority = SubscriberPriority(p.get_u8());
                let group_order =
                    GroupOrder::from_wire(QuicVarInt::read_buf(p, "fetch.group_order")?.0)?;
                let fetch_type = QuicVarInt::read_buf(p, "fetch.type")?.0;
                let mode = match fetch_type {
                    0x1 => {
                        let track = FullTrackName::read_buf(p)?;
                        let start = Location::read_buf(p, "fetch.start")?;
                        let end = Location::read_buf(p, "fetch.end")?;
                        FetchMode::Standalone { track, start, end }
                    }
                    0x2 => {
                        let joining_request_id =
                            RequestId(QuicVarInt::read_buf(p, "fetch.joining_id")?.0);
                        let joining_start_offset =
                            QuicVarInt::read_buf(p, "fetch.joining_offset")?.0;
                        FetchMode::RelativeJoining {
                            joining_request_id,
                            joining_start_offset,
                        }
                    }
                    0x3 => {
                        let joining_request_id =
                            RequestId(QuicVarInt::read_buf(p, "fetch.joining_id")?.0);
                        let joining_start_group =
                            GroupId(QuicVarInt::read_buf(p, "fetch.joining_group")?.0);
                        FetchMode::AbsoluteJoining {
                            joining_request_id,
                            joining_start_group,
                        }
                    }
                    other => {
                        return Err(MoqFormatError::ProtocolViolation(format!(
                            "unknown fetch_type {other:#x}"
                        )));
                    }
                };
                let parameters = MessageParameter::decode_list(p)?;
                Self::Fetch(FetchRequest {
                    request_id,
                    subscriber_priority,
                    group_order,
                    mode,
                    parameters,
                })
            }
            MSG_FETCH_OK => {
                let request_id = RequestId(QuicVarInt::read_buf(p, "fetch_ok.request_id")?.0);
                let group_order =
                    GroupOrder::from_wire(QuicVarInt::read_buf(p, "fetch_ok.group_order")?.0)?;
                let end_of_track = read_bool_u8(p, "fetch_ok.end_of_track")?;
                let end_location = Location::read_buf(p, "fetch_ok.end_location")?;
                let parameters = MessageParameter::decode_list(p)?;
                Self::FetchOk(FetchOkMessage {
                    request_id,
                    group_order,
                    end_of_track,
                    end_location,
                    parameters,
                })
            }
            MSG_TRACK_STATUS => {
                let request_id = RequestId(QuicVarInt::read_buf(p, "track_status.request_id")?.0);
                let track = FullTrackName::read_buf(p)?;
                let parameters = MessageParameter::decode_list(p)?;
                Self::TrackStatus(TrackStatusRequest {
                    request_id,
                    track,
                    parameters,
                })
            }
            MSG_REQUEST_UPDATE => {
                let request_id = RequestId(QuicVarInt::read_buf(p, "request_update.request_id")?.0);
                let parameters = MessageParameter::decode_list(p)?;
                Self::RequestUpdate(RequestUpdateMessage {
                    request_id,
                    parameters,
                })
            }
            MSG_REQUEST_OK => {
                let request_id = RequestId(QuicVarInt::read_buf(p, "request_ok.request_id")?.0);
                let parameters = MessageParameter::decode_list(p)?;
                Self::RequestOk(RequestOkMessage {
                    request_id,
                    parameters,
                })
            }
            MSG_REQUEST_ERROR => {
                let request_id = RequestId(QuicVarInt::read_buf(p, "request_error.request_id")?.0);
                let error_code =
                    RequestErrorCode::from_code(QuicVarInt::read_buf(p, "request_error.code")?.0);
                let retry_wire = QuicVarInt::read_buf(p, "request_error.retry_interval")?.0;
                let retry_interval_ms = retry_wire.checked_sub(1);
                let reason_phrase = read_varint_string(p, "request_error.reason")?;
                Self::RequestError(RequestErrorMessage {
                    request_id,
                    error_code,
                    retry_interval_ms,
                    reason_phrase,
                })
            }
            other => {
                return Err(MoqFormatError::ProtocolViolation(format!(
                    "unknown request stream message type {other:#x}"
                )));
            }
        };
        if p.has_remaining() {
            return Err(MoqFormatError::ProtocolViolation(format!(
                "trailing {} bytes in request message {msg_type:#x}",
                p.remaining()
            )));
        }
        Ok(Some(msg))
    }
}

fn read_bool_u8(buf: &mut Bytes, field: &'static str) -> MoqFormatResult<bool> {
    if !buf.has_remaining() {
        return Err(MoqFormatError::UnexpectedEof(field));
    }
    match buf.get_u8() {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(MoqFormatError::ProtocolViolation(format!(
            "invalid boolean byte {other:#x} in {field}"
        ))),
    }
}

/// Helper used by `SETUP` where options span the entire payload without a leading count varint.
pub fn encode_setup_for_test(opts: &[SetupOption]) -> MoqFormatResult<Bytes> {
    let mut b = BytesMut::new();
    ControlStreamMessage::Setup(SetupMessage {
        options: opts.to_vec(),
    })
    .encode(&mut b)?;
    Ok(b.freeze())
}
