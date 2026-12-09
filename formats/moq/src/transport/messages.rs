use std::time::Duration;

use tokio_util::{
    bytes::{Buf, Bytes, BytesMut},
    codec::Decoder,
};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, FieldSpec, FramedWireCodec, StructSchema, WireCodecError,
    WireDecode, WireEncode, WireFrame, WireInspect, WireSchema,
};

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
    varint::{
        read_varint_string_cursor, read_varint_u64_cursor, write_varint_str, write_varint_u64,
    },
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

/// Single-pass MOQT message encoder (`Type (vi64) + Length (u16 BE) + Payload`) using
/// [`ByteWriter`] backpatching slots without an intermediate payload buffer.
pub fn encode_framed_message<F>(
    msg_type: u64,
    writer: &mut ByteWriter<'_>,
    write_body: F,
) -> MoqFormatResult<()>
where
    F: FnOnce(&mut ByteWriter<'_>) -> MoqFormatResult<()>,
{
    write_varint_u64(writer, msg_type)?;
    let slot = writer.reserve_u16_be();
    write_body(writer)?;
    writer.finish_u16_be(slot).map_err(|e| match e {
        WireCodecError::LengthOverflow { value, .. } => MoqFormatError::MessageTooLarge(value),
        other => MoqFormatError::Wire(other),
    })?;
    Ok(())
}

/// Non-destructively peek the total wire byte length of a `Type (vi64) + Length (u16 BE) + Payload`
/// MOQT message once its header is buffered.
#[inline]
fn peek_moqt_framed_len(buf: &[u8]) -> Option<usize> {
    let mut peek = ByteReader::from_slice(buf);
    let _msg_type = peek.try_read_quic_varint()?;
    let payload_len = peek.read_u16_be().ok()? as usize;
    let header_len = buf.len() - peek.remaining();
    Some(header_len + payload_len)
}

/// Non-blocking raw frame extractor for Sans-I/O stream buffers.
/// Returns `Ok(None)` if `buf` does not yet hold a complete `Type (vi64) + Length (16) + Payload`.
pub fn try_extract_raw_frame(buf: &mut BytesMut) -> MoqFormatResult<Option<(u64, Bytes)>> {
    let mut peek = ByteReader::from_slice(&buf[..]);
    let Some(msg_type) = peek.try_read_quic_varint() else {
        return Ok(None);
    };
    let Ok(payload_len_u16) = peek.read_u16_be() else {
        return Ok(None);
    };
    let payload_len = payload_len_u16 as usize;
    if peek.remaining() < payload_len {
        return Ok(None);
    }
    let header_len = buf.len() - peek.remaining();
    buf.advance(header_len);
    let payload = buf.split_to(payload_len).freeze();
    Ok(Some((msg_type, payload)))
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
    #[inline]
    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        FramedWireCodec::<Self>::new().decode(buf)
    }
}

impl WireEncode for ControlStreamMessage {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::Setup(setup) => encode_framed_message(MSG_SETUP, writer, |body| {
                let mut raw = Vec::with_capacity(setup.options.len());
                for opt in &setup.options {
                    raw.push(opt.to_raw()?);
                }
                encode_single_stream_kvps(&raw, body)
            }),
            Self::Goaway(goaway) => encode_framed_message(MSG_GOAWAY, writer, |body| {
                write_varint_str(body, &goaway.new_session_uri)?;
                if let Some(d) = goaway.timeout {
                    write_varint_u64(body, d.as_millis() as u64)?;
                }
                Ok(())
            }),
            Self::MaxRequestId(id) => encode_framed_message(MSG_MAX_REQUEST_ID, writer, |body| {
                write_varint_u64(body, id.0)
            }),
            Self::RequestsBlocked(id) => {
                encode_framed_message(MSG_REQUESTS_BLOCKED, writer, |body| {
                    write_varint_u64(body, id.0)
                })
            }
        }
    }
}

#[derive(WireSchema)]
#[wire(name = "control_stream_message")]
#[wire_transient(message_type, hex)]
#[wire_transient(message_length)]
#[wire_transient(message_payload)]
#[wire_transient(new_session_uri_len)]
#[wire_transient(new_session_uri)]
#[wire_transient(timeout)]
#[wire_transient(request_id)]
struct ControlStreamMessageSchema;

impl WireInspect for ControlStreamMessage {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &ControlStreamMessageSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &ControlStreamMessageSchema::F;
        let msg_type = read_varint_u64_cursor(cursor, f.message_type, "control.message_type")?;
        let payload_len = cursor
            .u16_be(f.message_length)
            .map_err(|_| MoqFormatError::UnexpectedEof("control.message_length"))?
            as usize;

        cursor
            .sub_bytes(f.message_payload, payload_len, |payload| {
                let msg = match msg_type {
                    MSG_SETUP => {
                        let bytes = payload.remaining_bytes(f.message_payload);
                        let mut r = ByteReader::new(bytes);
                        let raw_kvps = decode_single_stream_kvps(&mut r, "setup.options")?;
                        let options = raw_kvps
                            .into_iter()
                            .map(SetupOption::from_raw)
                            .collect::<MoqFormatResult<Vec<_>>>()?;
                        Self::Setup(SetupMessage { options })
                    }
                    MSG_GOAWAY => {
                        let new_session_uri = read_varint_string_cursor(
                            payload,
                            f.new_session_uri_len,
                            f.new_session_uri,
                            "goaway.new_session_uri",
                        )?;
                        let timeout = if payload.peek_up_to(&mut [0u8; 1]) > 0 {
                            Some(Duration::from_millis(read_varint_u64_cursor(
                                payload,
                                f.timeout,
                                "goaway.timeout",
                            )?))
                        } else {
                            None
                        };
                        Self::Goaway(GoawayMessage {
                            new_session_uri,
                            timeout,
                        })
                    }
                    MSG_MAX_REQUEST_ID => {
                        let id = RequestId(read_varint_u64_cursor(
                            payload,
                            f.request_id,
                            "max_request_id",
                        )?);
                        Self::MaxRequestId(id)
                    }
                    MSG_REQUESTS_BLOCKED => {
                        let id = RequestId(read_varint_u64_cursor(
                            payload,
                            f.request_id,
                            "requests_blocked",
                        )?);
                        Self::RequestsBlocked(id)
                    }
                    other => {
                        return Err(MoqFormatError::ProtocolViolation(format!(
                            "unexpected message type {other:#x} on MOQT control stream"
                        )));
                    }
                };

                if payload.peek_up_to(&mut [0u8; 1]) > 0 {
                    return Err(MoqFormatError::ProtocolViolation(format!(
                        "trailing bytes in control message {msg_type:#x}",
                    )));
                }
                Ok(msg)
            })
            .map_err(|e| match e {
                MoqFormatError::Wire(WireCodecError::UnexpectedEof { .. }) => {
                    MoqFormatError::UnexpectedEof("control.message_payload")
                }
                other => other,
            })
    }
}

impl WireDecode for ControlStreamMessage {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireFrame for ControlStreamMessage {
    #[inline]
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>, Self::Error> {
        Ok(peek_moqt_framed_len(buf))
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

    #[inline]
    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        FramedWireCodec::<Self>::new().decode(buf)
    }
}

impl WireEncode for RequestStreamMessage {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::Subscribe(m) => encode_framed_message(MSG_SUBSCRIBE, writer, |body| {
                write_varint_u64(body, m.request_id.0)?;
                m.track.encode(body)?;
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::SubscribeOk(m) => encode_framed_message(MSG_SUBSCRIBE_OK, writer, |body| {
                write_varint_u64(body, m.request_id.0)?;
                write_varint_u64(body, m.track_alias.0)?;
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::PublishNamespace(m) => {
                encode_framed_message(MSG_PUBLISH_NAMESPACE, writer, |body| {
                    write_varint_u64(body, m.request_id.0)?;
                    m.namespace.encode(body)?;
                    MessageParameter::encode_list(&m.parameters, body)
                })
            }
            Self::SubscribeNamespace(m) => {
                encode_framed_message(MSG_SUBSCRIBE_NAMESPACE, writer, |body| {
                    write_varint_u64(body, m.request_id.0)?;
                    m.namespace_prefix.encode(body)?;
                    MessageParameter::encode_list(&m.parameters, body)
                })
            }
            Self::Publish(m) => encode_framed_message(MSG_PUBLISH, writer, |body| {
                write_varint_u64(body, m.request_id.0)?;
                m.track.encode(body)?;
                write_varint_u64(body, m.track_alias.0)?;
                write_varint_u64(body, m.group_order.to_wire())?;
                match m.largest_location {
                    Some(loc) => {
                        body.write_u8(1);
                        loc.encode(body)?;
                    }
                    None => body.write_u8(0),
                }
                body.write_u8(u8::from(m.forward));
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::PublishOk(m) => encode_framed_message(MSG_PUBLISH_OK, writer, |body| {
                write_varint_u64(body, m.request_id.0)?;
                body.write_u8(u8::from(m.forward));
                body.write_u8(m.subscriber_priority.0);
                write_varint_u64(body, m.group_order.to_wire())?;
                m.filter.encode(body)?;
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::PublishDone(m) => encode_framed_message(MSG_PUBLISH_DONE, writer, |body| {
                write_varint_u64(body, m.request_id.0)?;
                write_varint_u64(body, m.status_code.to_code())?;
                write_varint_u64(body, m.stream_count)?;
                write_varint_str(body, &m.reason_phrase)
            }),
            Self::Fetch(m) => encode_framed_message(MSG_FETCH, writer, |body| {
                write_varint_u64(body, m.request_id.0)?;
                body.write_u8(m.subscriber_priority.0);
                write_varint_u64(body, m.group_order.to_wire())?;
                match &m.mode {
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
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::FetchOk(m) => encode_framed_message(MSG_FETCH_OK, writer, |body| {
                write_varint_u64(body, m.request_id.0)?;
                write_varint_u64(body, m.group_order.to_wire())?;
                body.write_u8(u8::from(m.end_of_track));
                m.end_location.encode(body)?;
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::TrackStatus(m) => encode_framed_message(MSG_TRACK_STATUS, writer, |body| {
                write_varint_u64(body, m.request_id.0)?;
                m.track.encode(body)?;
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::RequestUpdate(m) => encode_framed_message(MSG_REQUEST_UPDATE, writer, |body| {
                write_varint_u64(body, m.request_id.0)?;
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::RequestOk(m) => encode_framed_message(MSG_REQUEST_OK, writer, |body| {
                write_varint_u64(body, m.request_id.0)?;
                MessageParameter::encode_list(&m.parameters, body)
            }),
            Self::RequestError(m) => encode_framed_message(MSG_REQUEST_ERROR, writer, |body| {
                write_varint_u64(body, m.request_id.0)?;
                write_varint_u64(body, m.error_code.to_code())?;
                let retry_wire = m.retry_interval_ms.map_or(0, |ms| ms.saturating_add(1));
                write_varint_u64(body, retry_wire)?;
                write_varint_str(body, &m.reason_phrase)
            }),
        }
    }
}

#[derive(WireSchema)]
#[wire(name = "request_stream_message")]
#[wire_transient(message_type, hex)]
#[wire_transient(message_length)]
#[wire_transient(message_payload)]
#[wire_transient(request_id)]
#[wire_scope(track)]
#[wire_scope(namespace)]
#[wire_transient(track_alias)]
#[wire_transient(group_order)]
#[wire_transient(content_exists)]
#[wire_scope(location)]
#[wire_transient(forward)]
#[wire_transient(priority)]
#[wire_scope(filter)]
#[wire_transient(status_code)]
#[wire_transient(stream_count)]
#[wire_transient(reason_len)]
#[wire_transient(reason)]
#[wire_transient(fetch_type)]
#[wire_transient(joining_id)]
#[wire_transient(joining_offset)]
#[wire_transient(joining_group)]
#[wire_transient(end_of_track)]
#[wire_transient(retry_interval)]
#[wire_transient(parameters)]
struct RequestStreamMessageSchema;

fn decode_parameters_cursor<C: ByteCursor>(
    cursor: &mut C,
    field: FieldSpec,
) -> MoqFormatResult<Vec<MessageParameter>> {
    let bytes = cursor.remaining_bytes(field);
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

impl WireInspect for RequestStreamMessage {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &RequestStreamMessageSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &RequestStreamMessageSchema::F;
        let msg_type = read_varint_u64_cursor(cursor, f.message_type, "request.message_type")?;
        let payload_len = cursor
            .u16_be(f.message_length)
            .map_err(|_| MoqFormatError::UnexpectedEof("request.message_length"))?
            as usize;

        cursor
            .sub_bytes(f.message_payload, payload_len, |p| {
                let msg = match msg_type {
                    MSG_SUBSCRIBE => {
                        let request_id = RequestId(read_varint_u64_cursor(
                            p,
                            f.request_id,
                            "subscribe.request_id",
                        )?);
                        let track = p.scope(f.track, FullTrackName::decode_wire)?;
                        let parameters = decode_parameters_cursor(p, f.parameters)?;
                        Self::Subscribe(SubscribeRequest {
                            request_id,
                            track,
                            parameters,
                        })
                    }
                    MSG_SUBSCRIBE_OK => {
                        let request_id = RequestId(read_varint_u64_cursor(
                            p,
                            f.request_id,
                            "subscribe_ok.request_id",
                        )?);
                        let track_alias = TrackAlias(read_varint_u64_cursor(
                            p,
                            f.track_alias,
                            "subscribe_ok.track_alias",
                        )?);
                        let parameters = decode_parameters_cursor(p, f.parameters)?;
                        Self::SubscribeOk(SubscribeOkMessage {
                            request_id,
                            track_alias,
                            parameters,
                        })
                    }
                    MSG_PUBLISH_NAMESPACE => {
                        let request_id = RequestId(read_varint_u64_cursor(
                            p,
                            f.request_id,
                            "publish_namespace.request_id",
                        )?);
                        let namespace = p.scope(f.namespace, TrackNamespace::decode_wire)?;
                        let parameters = decode_parameters_cursor(p, f.parameters)?;
                        Self::PublishNamespace(PublishNamespaceRequest {
                            request_id,
                            namespace,
                            parameters,
                        })
                    }
                    MSG_SUBSCRIBE_NAMESPACE => {
                        let request_id = RequestId(read_varint_u64_cursor(
                            p,
                            f.request_id,
                            "subscribe_namespace.request_id",
                        )?);
                        let namespace_prefix = p.scope(f.namespace, TrackNamespace::decode_wire)?;
                        let parameters = decode_parameters_cursor(p, f.parameters)?;
                        Self::SubscribeNamespace(SubscribeNamespaceRequest {
                            request_id,
                            namespace_prefix,
                            parameters,
                        })
                    }
                    MSG_PUBLISH => {
                        let request_id = RequestId(read_varint_u64_cursor(
                            p,
                            f.request_id,
                            "publish.request_id",
                        )?);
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
                        let content_exists =
                            read_bool_u8_cursor(p, f.content_exists, "publish.content_exists")?;
                        let largest_location = if content_exists {
                            Some(p.scope(f.location, Location::decode_wire)?)
                        } else {
                            None
                        };
                        let forward = read_bool_u8_cursor(p, f.forward, "publish.forward")?;
                        let parameters = decode_parameters_cursor(p, f.parameters)?;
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
                        let request_id = RequestId(read_varint_u64_cursor(
                            p,
                            f.request_id,
                            "publish_ok.request_id",
                        )?);
                        let forward = read_bool_u8_cursor(p, f.forward, "publish_ok.forward")?;
                        let subscriber_priority =
                            SubscriberPriority(p.u8(f.priority).map_err(|_| {
                                MoqFormatError::UnexpectedEof("publish_ok.priority")
                            })?);
                        let group_order = GroupOrder::from_wire(read_varint_u64_cursor(
                            p,
                            f.group_order,
                            "publish_ok.group_order",
                        )?)?;
                        let filter = p.scope(f.filter, SubscriptionFilter::decode_wire)?;
                        let parameters = decode_parameters_cursor(p, f.parameters)?;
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
                        let request_id = RequestId(read_varint_u64_cursor(
                            p,
                            f.request_id,
                            "publish_done.request_id",
                        )?);
                        let status_code = RequestErrorCode::from_code(read_varint_u64_cursor(
                            p,
                            f.status_code,
                            "publish_done.status",
                        )?);
                        let stream_count =
                            read_varint_u64_cursor(p, f.stream_count, "publish_done.stream_count")?;
                        let reason_phrase = read_varint_string_cursor(
                            p,
                            f.reason_len,
                            f.reason,
                            "publish_done.reason",
                        )?;
                        Self::PublishDone(PublishDoneMessage {
                            request_id,
                            status_code,
                            stream_count,
                            reason_phrase,
                        })
                    }
                    MSG_FETCH => {
                        let request_id =
                            RequestId(read_varint_u64_cursor(p, f.request_id, "fetch.request_id")?);
                        let subscriber_priority = SubscriberPriority(
                            p.u8(f.priority)
                                .map_err(|_| MoqFormatError::UnexpectedEof("fetch.priority"))?,
                        );
                        let group_order = GroupOrder::from_wire(read_varint_u64_cursor(
                            p,
                            f.group_order,
                            "fetch.group_order",
                        )?)?;
                        let fetch_type = read_varint_u64_cursor(p, f.fetch_type, "fetch.type")?;
                        let mode = match fetch_type {
                            0x1 => {
                                let track = p.scope(f.track, FullTrackName::decode_wire)?;
                                let start = p.scope(f.location, Location::decode_wire)?;
                                let end = p.scope(f.location, Location::decode_wire)?;
                                FetchMode::Standalone { track, start, end }
                            }
                            0x2 => {
                                let joining_request_id = RequestId(read_varint_u64_cursor(
                                    p,
                                    f.joining_id,
                                    "fetch.joining_id",
                                )?);
                                let joining_start_offset = read_varint_u64_cursor(
                                    p,
                                    f.joining_offset,
                                    "fetch.joining_offset",
                                )?;
                                FetchMode::RelativeJoining {
                                    joining_request_id,
                                    joining_start_offset,
                                }
                            }
                            0x3 => {
                                let joining_request_id = RequestId(read_varint_u64_cursor(
                                    p,
                                    f.joining_id,
                                    "fetch.joining_id",
                                )?);
                                let joining_start_group = GroupId(read_varint_u64_cursor(
                                    p,
                                    f.joining_group,
                                    "fetch.joining_group",
                                )?);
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
                        let parameters = decode_parameters_cursor(p, f.parameters)?;
                        Self::Fetch(FetchRequest {
                            request_id,
                            subscriber_priority,
                            group_order,
                            mode,
                            parameters,
                        })
                    }
                    MSG_FETCH_OK => {
                        let request_id = RequestId(read_varint_u64_cursor(
                            p,
                            f.request_id,
                            "fetch_ok.request_id",
                        )?);
                        let group_order = GroupOrder::from_wire(read_varint_u64_cursor(
                            p,
                            f.group_order,
                            "fetch_ok.group_order",
                        )?)?;
                        let end_of_track =
                            read_bool_u8_cursor(p, f.end_of_track, "fetch_ok.end_of_track")?;
                        let end_location = p.scope(f.location, Location::decode_wire)?;
                        let parameters = decode_parameters_cursor(p, f.parameters)?;
                        Self::FetchOk(FetchOkMessage {
                            request_id,
                            group_order,
                            end_of_track,
                            end_location,
                            parameters,
                        })
                    }
                    MSG_TRACK_STATUS => {
                        let request_id = RequestId(read_varint_u64_cursor(
                            p,
                            f.request_id,
                            "track_status.request_id",
                        )?);
                        let track = p.scope(f.track, FullTrackName::decode_wire)?;
                        let parameters = decode_parameters_cursor(p, f.parameters)?;
                        Self::TrackStatus(TrackStatusRequest {
                            request_id,
                            track,
                            parameters,
                        })
                    }
                    MSG_REQUEST_UPDATE => {
                        let request_id = RequestId(read_varint_u64_cursor(
                            p,
                            f.request_id,
                            "request_update.request_id",
                        )?);
                        let parameters = decode_parameters_cursor(p, f.parameters)?;
                        Self::RequestUpdate(RequestUpdateMessage {
                            request_id,
                            parameters,
                        })
                    }
                    MSG_REQUEST_OK => {
                        let request_id = RequestId(read_varint_u64_cursor(
                            p,
                            f.request_id,
                            "request_ok.request_id",
                        )?);
                        let parameters = decode_parameters_cursor(p, f.parameters)?;
                        Self::RequestOk(RequestOkMessage {
                            request_id,
                            parameters,
                        })
                    }
                    MSG_REQUEST_ERROR => {
                        let request_id = RequestId(read_varint_u64_cursor(
                            p,
                            f.request_id,
                            "request_error.request_id",
                        )?);
                        let error_code = RequestErrorCode::from_code(read_varint_u64_cursor(
                            p,
                            f.status_code,
                            "request_error.code",
                        )?);
                        let retry_wire = read_varint_u64_cursor(
                            p,
                            f.retry_interval,
                            "request_error.retry_interval",
                        )?;
                        let retry_interval_ms = retry_wire.checked_sub(1);
                        let reason_phrase = read_varint_string_cursor(
                            p,
                            f.reason_len,
                            f.reason,
                            "request_error.reason",
                        )?;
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

                if p.peek_up_to(&mut [0u8; 1]) > 0 {
                    return Err(MoqFormatError::ProtocolViolation(format!(
                        "trailing bytes in request message {msg_type:#x}",
                    )));
                }
                Ok(msg)
            })
            .map_err(|e| match e {
                MoqFormatError::Wire(WireCodecError::UnexpectedEof { .. }) => {
                    MoqFormatError::UnexpectedEof("request.message_payload")
                }
                other => other,
            })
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
        Ok(peek_moqt_framed_len(buf))
    }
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

/// Helper used by `SETUP` where options span the entire payload without a leading count varint.
pub fn encode_setup_for_test(opts: &[SetupOption]) -> MoqFormatResult<Bytes> {
    ControlStreamMessage::Setup(SetupMessage {
        options: opts.to_vec(),
    })
    .encode_to_bytes()
}
