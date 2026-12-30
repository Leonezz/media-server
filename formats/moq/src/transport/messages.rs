//! MOQT draft-23 §9. Stream roles are distinct even when their framing is shared.
mod control;
mod framing;
mod request;
#[cfg(test)]
mod tests;

use wire_codec::WireSchema;

pub use control::{GoawayMessage, SetupMessage};
pub use framing::{DEFAULT_MAX_CONTROL_MESSAGE_SIZE, encode_framed_message, try_extract_raw_frame};
pub use request::{
    ErrorDetail, FetchRequest, NamespaceDoneMessage, NamespaceMessage, PublishDoneMessage,
    PublishNamespaceRequest, PublishRequest, PublishSkippedMessage, PublishStateNotifyMessage,
    Redirect, RequestErrorMessage, RequestOkMessage, RequestUpdateMessage,
    SubscribeNamespaceRequest, SubscribeOkMessage, SubscribeRequest, SubscribeTracksRequest,
    TrackStatusRequest,
};

// Table 5. The obsolete success codes 0x18 and 0x1E are reserved.
pub const MSG_REQUEST_UPDATE: u64 = 0x02;
pub const MSG_SUBSCRIBE: u64 = 0x03;
pub const MSG_SUBSCRIBE_OK: u64 = 0x04;
pub const MSG_REQUEST_ERROR: u64 = 0x05;
pub const MSG_PUBLISH_NAMESPACE: u64 = 0x06;
pub const MSG_REQUEST_OK: u64 = 0x07;
pub const MSG_NAMESPACE: u64 = 0x08;
pub const MSG_PUBLISH_DONE: u64 = 0x0B;
pub const MSG_TRACK_STATUS: u64 = 0x0D;
pub const MSG_NAMESPACE_DONE: u64 = 0x0E;
pub const MSG_PUBLISH_SKIPPED: u64 = 0x0F;
pub const MSG_GOAWAY: u64 = 0x10;
pub const MSG_FETCH: u64 = 0x16;
pub const MSG_PUBLISH: u64 = 0x1D;
pub const MSG_PUBLISH_STATE_NOTIFY: u64 = 0x22;
pub const MSG_SUBSCRIBE_NAMESPACE: u64 = 0x50;
pub const MSG_SUBSCRIBE_TRACKS: u64 = 0x51;
pub const MSG_SETUP: u64 = 0x2F00;

wire_codec::value_table! {
    MessageType, "moqt.23.message_type", media_standards::MOQT_23, "9",
    [
        (Exact(0x01), Reserved, "Reserved", "Previously used by SETUP in draft-00."),
        (Exact(MSG_REQUEST_UPDATE), Assigned, "REQUEST_UPDATE", "Changes the parameters of an existing request."),
        (Exact(MSG_SUBSCRIBE), Assigned, "SUBSCRIBE", "Requests delivery of a track."),
        (Exact(MSG_SUBSCRIBE_OK), Assigned, "SUBSCRIBE_OK", "Accepts a subscription and supplies a track alias."),
        (Exact(MSG_REQUEST_ERROR), Assigned, "REQUEST_ERROR", "Rejects a request or update."),
        (Exact(MSG_PUBLISH_NAMESPACE), Assigned, "PUBLISH_NAMESPACE", "Advertises a track namespace."),
        (Exact(MSG_REQUEST_OK), Assigned, "REQUEST_OK", "Accepts a request or update."),
        (Exact(MSG_NAMESPACE), Assigned, "NAMESPACE", "Announces a matching namespace."),
        (Exact(MSG_PUBLISH_DONE), Assigned, "PUBLISH_DONE", "Ends publication of a track."),
        (Exact(MSG_TRACK_STATUS), Assigned, "TRACK_STATUS", "Requests the current state of a track."),
        (Exact(MSG_NAMESPACE_DONE), Assigned, "NAMESPACE_DONE", "Retracts a namespace announcement."),
        (Exact(MSG_PUBLISH_SKIPPED), Assigned, "PUBLISH_SKIPPED", "Reports a skipped track publication."),
        (Exact(MSG_GOAWAY), Assigned, "GOAWAY", "Signals that a session or request is winding down."),
        (Exact(MSG_FETCH), Assigned, "FETCH", "Requests a range of objects from a track."),
        (Exact(0x18), Reserved, "Reserved", "Previously used by FETCH_OK through draft-22."),
        (Exact(MSG_PUBLISH), Assigned, "PUBLISH", "Offers a track to the peer."),
        (Exact(0x1e), Reserved, "Reserved", "Previously used by PUBLISH_OK through draft-17."),
        (Exact(0x20), Reserved, "Reserved", "Previously used by CLIENT_SETUP through draft-16."),
        (Exact(0x21), Reserved, "Reserved", "Previously used by SERVER_SETUP through draft-16."),
        (Exact(MSG_PUBLISH_STATE_NOTIFY), Assigned, "PUBLISH_STATE_NOTIFY", "Reports a change in publication state."),
        (Exact(0x40), Reserved, "Reserved", "Previously used by CLIENT_SETUP through draft-10."),
        (Exact(0x41), Reserved, "Reserved", "Previously used by SERVER_SETUP through draft-10."),
        (Exact(MSG_SUBSCRIBE_NAMESPACE), Assigned, "SUBSCRIBE_NAMESPACE", "Requests namespace announcements under a prefix."),
        (Exact(MSG_SUBSCRIBE_TRACKS), Assigned, "SUBSCRIBE_TRACKS", "Requests matching tracks under a prefix."),
        (Exact(MSG_SETUP), Assigned, "SETUP", "Exchanges initial session options."),
    ]
}

/// Messages on the sender's unidirectional control stream.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "control_stream_message", spec = media_standards::MOQT_23, syntax = "9")]
#[wire_transient(message_type, values = MessageType, hex, doc = "Control message discriminator (vi64).")]
#[wire_transient(
    message_length,
    domain = Numeric,
    unit = "bytes",
    doc = "Length of the message body (vi64)."
)]
#[wire_scope(
    message_payload,
    doc = "Control message bounded by its declared length."
)]
pub enum ControlStreamMessage {
    Setup(SetupMessage),
    Goaway(GoawayMessage),
}

/// Each initiator opens a bidirectional stream. Only initiators and updates
/// carry their own Request ID. A response is correlated by the enclosing stream.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "request_stream_message", spec = media_standards::MOQT_23, syntax = "9")]
#[wire_transient(
    message_type,
    values = MessageType,
    hex,
    doc = "Request stream message discriminator (vi64)."
)]
#[wire_transient(
    message_length,
    domain = Numeric,
    unit = "bytes",
    doc = "Length of the message body (vi64)."
)]
#[wire_scope(
    message_payload,
    doc = "Request stream message bounded by its declared length."
)]
pub enum RequestStreamMessage {
    Subscribe(SubscribeRequest),
    SubscribeOk(SubscribeOkMessage),
    PublishNamespace(PublishNamespaceRequest),
    SubscribeNamespace(SubscribeNamespaceRequest),
    SubscribeTracks(SubscribeTracksRequest),
    Namespace(NamespaceMessage),
    NamespaceDone(NamespaceDoneMessage),
    PublishSkipped(PublishSkippedMessage),
    Publish(PublishRequest),
    PublishDone(PublishDoneMessage),
    PublishStateNotify(PublishStateNotifyMessage),
    Fetch(FetchRequest),
    TrackStatus(TrackStatusRequest),
    RequestUpdate(RequestUpdateMessage),
    RequestOk(RequestOkMessage),
    RequestError(RequestErrorMessage),
    Goaway(GoawayMessage),
}
