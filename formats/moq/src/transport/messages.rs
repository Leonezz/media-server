//! MOQT control and request stream messages, transport type IDs and framing helpers.
mod control;
mod framing;
mod request;
#[cfg(test)]
mod tests;

use wire_codec::WireSchema;

use crate::primitives::RequestId;

pub use control::{GoawayMessage, SetupMessage, encode_setup_for_test};
pub use framing::{encode_framed_message, try_extract_raw_frame};
pub use request::fetch::{FetchMode, FetchOkMessage, FetchRequest};
pub use request::publish::{PublishDoneMessage, PublishOkMessage, PublishRequest};
pub use request::{
    PublishNamespaceRequest, RequestErrorMessage, RequestOkMessage, RequestUpdateMessage,
    SubscribeNamespaceRequest, SubscribeOkMessage, SubscribeRequest, TrackStatusRequest,
};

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

/// Messages permitted on the primary session Control Stream.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "control_stream_message")]
#[wire_transient(message_type, hex)]
#[wire_transient(message_length)]
#[wire_transient(message_payload)]
#[wire_transient(new_session_uri_len)]
#[wire_transient(new_session_uri)]
#[wire_transient(timeout)]
#[wire_transient(request_id)]
pub enum ControlStreamMessage {
    Setup(SetupMessage),
    Goaway(GoawayMessage),
    MaxRequestId(RequestId),
    RequestsBlocked(RequestId),
}

/// Strongly-typed message union carried over per-transaction Bidirectional Request Streams.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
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
