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
#[wire(
    name = "control_stream_message",
    spec = media_standards::MOQT_23,
    syntax = "9",
    note = "Combines draft-23 SETUP with draft-16 framing and request limits."
)]
#[wire_transient(
    message_type,
    hex,
    reference(spec = media_standards::MOQT_16, clause = "9", role = table),
    doc = "MOQT control message type varint (SETUP 0x2F00, GOAWAY 0x10, MAX_REQUEST_ID 0x15, REQUESTS_BLOCKED 0x1A)."
)]
#[wire_transient(
    message_length,
    direct_only,
    spec = media_standards::MOQT_16,
    syntax = "9",
    unit = "bytes",
    doc = "16-bit big-endian byte length of message_payload.",
    note = "Draft-23 uses a variable-length integer instead."
)]
#[wire_transient(
    message_payload,
    doc = "Message-type-specific body bounded by message_length."
)]
#[wire_transient(
    new_session_uri_len,
    unit = "bytes",
    syntax = "9.2",
    doc = "Byte length of the GOAWAY New Session URI."
)]
#[wire_transient(
    new_session_uri,
    syntax = "9.2",
    doc = "GOAWAY target URI for session migration (empty to reuse the current URI)."
)]
#[wire_transient(
    timeout,
    unit = "ms",
    syntax = "9.2",
    doc = "GOAWAY drain timeout in milliseconds before forced session close.",
    note = "Parser treats timeout as optional if omitted; MOQT draft-23 always includes Timeout (vi64)."
)]
#[wire_transient(
    request_id,
    direct_only,
    spec = media_standards::MOQT_16,
    syntax = "9.5",
    syntax = "9.6",
    doc = "Exclusive request ID limit sent in MAX_REQUEST_ID or REQUESTS_BLOCKED.",
    note = "Neither message is defined in draft-23."
)]
pub enum ControlStreamMessage {
    Setup(SetupMessage),
    Goaway(GoawayMessage),
    MaxRequestId(RequestId),
    RequestsBlocked(RequestId),
}

/// Strongly-typed message union carried over per-transaction Bidirectional Request Streams.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "request_stream_message",
    spec = media_standards::MOQT_23,
    syntax = "9",
    note = "Combines request streams with draft-16 framing and several draft-14 message bodies. The references describe individual fields, not conformance to a single draft."
)]
#[wire_transient(
    message_type,
    hex,
    direct_only,
    spec = media_standards::MOQT_16,
    table = "9",
    doc = "MOQT request stream message type varint.",
    note = "Uses SUBSCRIBE_NAMESPACE 0x11, PUBLISH_OK 0x1E and FETCH_OK 0x18. Draft-23 moves SUBSCRIBE_NAMESPACE to 0x50 and reserves the two response codes."
)]
#[wire_transient(
    message_length,
    direct_only,
    spec = media_standards::MOQT_16,
    syntax = "9",
    unit = "bytes",
    doc = "16-bit big-endian byte length of message_payload.",
    note = "Draft-23 uses a variable-length integer instead."
)]
#[wire_transient(
    message_payload,
    doc = "Message-type-specific body bounded by message_length."
)]
#[wire_transient(
    request_id,
    semantics = "6.4.2.1",
    reference(spec = media_standards::MOQT_16, clause = "9.1", role = semantics),
    doc = "Session-scoped request identifier (even for client, odd for server)."
)]
#[wire_scope(
    track,
    semantics = "2.4",
    doc = "Target Full Track Name (namespace and track name) for SUBSCRIBE, PUBLISH, FETCH, or TRACK_STATUS."
)]
#[wire_scope(
    namespace,
    syntax = "8.7",
    doc = "Track Namespace or prefix for PUBLISH_NAMESPACE or SUBSCRIBE_NAMESPACE."
)]
#[wire_transient(
    track_alias,
    syntax = "9.7",
    syntax = "9.8",
    doc = "Short numeric track alias assigned in SUBSCRIBE_OK or PUBLISH."
)]
#[wire_transient(
    group_order,
    direct_only,
    spec = media_standards::MOQT_14,
    semantics = "9.7",
    doc = "Group delivery order preference (0x0 Default, 0x1 Ascending, 0x2 Descending).",
    note = "The implementation reads this as a varint. Draft-14 uses a single byte."
)]
#[wire_transient(
    content_exists,
    direct_only,
    spec = media_standards::MOQT_14,
    syntax = "9.13",
    doc = "Boolean byte indicating whether a largest_location follows in PUBLISH.",
    note = "Must be 0 or 1."
)]
#[wire_scope(
    location,
    syntax = "8.2",
    doc = "Object coordinate (Group, Object) for largest_location, FETCH bounds, or FETCH_OK end_location."
)]
#[wire_transient(
    forward,
    direct_only,
    spec = media_standards::MOQT_14,
    syntax = "9.13",
    syntax = "9.14",
    doc = "Boolean byte controlling immediate object forwarding in PUBLISH or PUBLISH_OK.",
    note = "Must be 0 or 1."
)]
#[wire_transient(
    priority,
    direct_only,
    spec = media_standards::MOQT_14,
    syntax = "9.14",
    syntax = "9.16.3",
    doc = "Subscriber delivery priority byte (0 highest urgency .. 255 lowest urgency)."
)]
#[wire_scope(
    filter,
    direct_only,
    spec = media_standards::MOQT_14,
    syntax = "9.14",
    doc = "Inline subscription filter in PUBLISH_OK."
)]
#[wire_transient(
    status_code,
    syntax = "9.4.1",
    reference(spec = media_standards::MOQT_23, clause = "9.9", role = syntax),
    doc = "Error code in REQUEST_ERROR or completion status code in PUBLISH_DONE."
)]
#[wire_transient(
    stream_count,
    syntax = "9.9",
    doc = "Total number of subgroup data streams opened for the publication in PUBLISH_DONE."
)]
#[wire_transient(
    reason_len,
    unit = "bytes",
    syntax = "8.5",
    doc = "Byte length of the UTF-8 reason phrase in REQUEST_ERROR or PUBLISH_DONE."
)]
#[wire_transient(
    reason,
    syntax = "8.5",
    doc = "Human-readable UTF-8 diagnostic reason phrase in REQUEST_ERROR or PUBLISH_DONE."
)]
#[wire_transient(
    fetch_type,
    direct_only,
    spec = media_standards::MOQT_14,
    table = "9.16",
    syntax = "9.16.3",
    doc = "FETCH mode discriminator (0x1 Standalone, 0x2 RelativeJoining, 0x3 AbsoluteJoining).",
    note = "Joining FETCH types 0x2 and 0x3 are from pre-draft-23; MOQT draft-23 uses FILL_PARAMETERS."
)]
#[wire_transient(
    joining_id,
    direct_only,
    spec = media_standards::MOQT_14,
    syntax = "9.16.2",
    doc = "Request ID of the active subscription targeted by a Joining FETCH."
)]
#[wire_transient(
    joining_offset,
    direct_only,
    spec = media_standards::MOQT_14,
    syntax = "9.16.2",
    doc = "Relative group offset from the joined subscription in a Relative Joining FETCH."
)]
#[wire_transient(
    joining_group,
    direct_only,
    spec = media_standards::MOQT_14,
    syntax = "9.16.2",
    doc = "Absolute starting Group ID in an Absolute Joining FETCH."
)]
#[wire_transient(
    end_of_track,
    direct_only,
    spec = media_standards::MOQT_14,
    syntax = "9.17",
    doc = "Boolean byte indicating end-of-track in FETCH_OK.",
    note = "Draft-23 replaces FETCH_OK with REQUEST_OK."
)]
#[wire_transient(
    retry_interval,
    unit = "ms",
    syntax = "9.4.1",
    doc = "REQUEST_ERROR retry interval. Zero discourages retry and a positive N encodes N - 1 milliseconds."
)]
#[wire_transient(
    parameters,
    syntax = "8.3",
    syntax = "9.19",
    doc = "Counted delta-encoded Key-Value-Pair message parameter block."
)]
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
