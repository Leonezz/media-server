//! Bidirectional stream messages. The stream identifies the request when
//! decoding a response or notification (§6.4.2).
mod error;
mod fetch;
mod publish;

use bytes::{Buf, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, FramedWireCodec, StructSchema, WireDecode, WireEncode,
    WireFrame, WireInspect, WireSchema,
};

use super::{
    GoawayMessage, MSG_FETCH, MSG_GOAWAY, MSG_NAMESPACE, MSG_NAMESPACE_DONE, MSG_PUBLISH,
    MSG_PUBLISH_DONE, MSG_PUBLISH_NAMESPACE, MSG_PUBLISH_SKIPPED, MSG_PUBLISH_STATE_NOTIFY,
    MSG_REQUEST_ERROR, MSG_REQUEST_OK, MSG_REQUEST_UPDATE, MSG_SUBSCRIBE, MSG_SUBSCRIBE_NAMESPACE,
    MSG_SUBSCRIBE_OK, MSG_SUBSCRIBE_TRACKS, MSG_TRACK_STATUS, RequestStreamMessage,
    framing::{decode_framed_message, encode_framed_message, peek_framed_len},
};
use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::{FullTrackName, RequestId, TrackAlias, TrackNamespace},
    transport::{error_codes::RequestErrorCode, params::MessageParameter},
    varint::read_vi64_cursor,
};

pub use error::{ErrorDetail, Redirect, RequestErrorMessage};
pub use fetch::{FetchRequest, SubscribeRequest, SubscribeTracksRequest};
pub use publish::{
    PublishDoneMessage, PublishRequest, PublishStateNotifyMessage, RequestOkMessage,
    SubscribeOkMessage,
};

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "publish_namespace", spec = media_standards::MOQT_23, syntax = "9.13")]
pub struct PublishNamespaceRequest {
    /// Identifier assigned to this namespace announcement by its publisher.
    #[wire(domain = Identifier, semantics = "6.4.2.1")]
    pub request_id: RequestId,
    /// Namespace prefix under which the sender offers tracks.
    #[wire(domain = Structure, syntax = "8.7")]
    pub namespace: TrackNamespace,
    /// Parameters applying to this announcement, including any authorization tokens.
    #[wire(domain = Structure, syntax = "9.19")]
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "subscribe_namespace", spec = media_standards::MOQT_23, syntax = "9.14")]
pub struct SubscribeNamespaceRequest {
    /// Identifier of the namespace discovery subscription.
    #[wire(domain = Identifier, semantics = "6.4.2.1")]
    pub request_id: RequestId,
    /// Tuple prefix matched against advertised namespaces. An empty tuple matches all.
    #[wire(domain = Structure, syntax = "8.7")]
    pub namespace_prefix: TrackNamespace,
    /// Authorization and other parameters of this discovery subscription.
    #[wire(domain = Structure, syntax = "9.19")]
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "namespace", spec = media_standards::MOQT_23, syntax = "9.15")]
pub struct NamespaceMessage {
    /// Namespace fields remaining after the current subscription prefix.
    #[wire(domain = Structure, syntax = "8.7")]
    pub namespace_suffix: TrackNamespace,
    /// Parameters associated with this advertised namespace.
    #[wire(domain = Structure, syntax = "9.19")]
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "namespace_done", spec = media_standards::MOQT_23, syntax = "9.16")]
pub struct NamespaceDoneMessage {
    /// Suffix of the previously advertised namespace being withdrawn.
    #[wire(domain = Structure, syntax = "8.7")]
    pub namespace_suffix: TrackNamespace,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "publish_skipped", spec = media_standards::MOQT_23, syntax = "9.18")]
pub struct PublishSkippedMessage {
    /// Namespace suffix followed by the complete track name.
    #[wire(domain = Structure)]
    pub track_suffix: FullTrackName,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "track_status", spec = media_standards::MOQT_23, syntax = "9.12")]
pub struct TrackStatusRequest {
    /// Identifier of this one-shot track status query.
    #[wire(domain = Identifier, semantics = "6.4.2.1")]
    pub request_id: RequestId,
    /// Namespace and track name whose status is requested.
    #[wire(domain = Structure, semantics = "2.4")]
    pub track: FullTrackName,
    /// Parameters for this query, independent of any active subscription.
    #[wire(domain = Structure, syntax = "9.19")]
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "request_update", spec = media_standards::MOQT_23, syntax = "9.5")]
pub struct RequestUpdateMessage {
    /// Fresh identifier for this update on the original request stream.
    #[wire(domain = Identifier, semantics = "6.4.2.1")]
    pub request_id: RequestId,
    /// Changes to apply in order. Omitted parameters retain their prior values.
    #[wire(domain = Structure, syntax = "9.19")]
    pub parameters: Vec<MessageParameter>,
}

impl RequestUpdateMessage {
    /// A request stream accepts only the subset of updates in §9.5 for
    /// its initiating message. TRACK_STATUS is a single-shot request.
    pub fn validate_for(&self, request_type: u64) -> MoqFormatResult<()> {
        if !matches!(
            request_type,
            MSG_SUBSCRIBE
                | MSG_PUBLISH
                | MSG_FETCH
                | MSG_PUBLISH_NAMESPACE
                | MSG_SUBSCRIBE_NAMESPACE
                | MSG_SUBSCRIBE_TRACKS
        ) {
            return Err(MoqFormatError::UnexpectedMessage(MSG_REQUEST_UPDATE));
        }
        for parameter in &self.parameters {
            let kind = parameter.parameter_type();
            if !kind.allowed_in_update(request_type) {
                return Err(MoqFormatError::InvalidParameter(kind.into()));
            }
        }
        Ok(())
    }
}

impl RequestStreamMessage {
    const fn descriptor(&self) -> (u64, &'static str) {
        match self {
            Self::Subscribe(_) => (MSG_SUBSCRIBE, "SUBSCRIBE"),
            Self::SubscribeOk(_) => (MSG_SUBSCRIBE_OK, "SUBSCRIBE_OK"),
            Self::PublishNamespace(_) => (MSG_PUBLISH_NAMESPACE, "PUBLISH_NAMESPACE"),
            Self::SubscribeNamespace(_) => (MSG_SUBSCRIBE_NAMESPACE, "SUBSCRIBE_NAMESPACE"),
            Self::SubscribeTracks(_) => (MSG_SUBSCRIBE_TRACKS, "SUBSCRIBE_TRACKS"),
            Self::Namespace(_) => (MSG_NAMESPACE, "NAMESPACE"),
            Self::NamespaceDone(_) => (MSG_NAMESPACE_DONE, "NAMESPACE_DONE"),
            Self::PublishSkipped(_) => (MSG_PUBLISH_SKIPPED, "PUBLISH_SKIPPED"),
            Self::Publish(_) => (MSG_PUBLISH, "PUBLISH"),
            Self::PublishDone(_) => (MSG_PUBLISH_DONE, "PUBLISH_DONE"),
            Self::PublishStateNotify(_) => (MSG_PUBLISH_STATE_NOTIFY, "PUBLISH_STATE_NOTIFY"),
            Self::Fetch(_) => (MSG_FETCH, "FETCH"),
            Self::TrackStatus(_) => (MSG_TRACK_STATUS, "TRACK_STATUS"),
            Self::RequestUpdate(_) => (MSG_REQUEST_UPDATE, "REQUEST_UPDATE"),
            Self::RequestOk(_) => (MSG_REQUEST_OK, "REQUEST_OK"),
            Self::RequestError(_) => (MSG_REQUEST_ERROR, "REQUEST_ERROR"),
            Self::Goaway(_) => (MSG_GOAWAY, "GOAWAY"),
        }
    }

    pub const fn message_type(&self) -> u64 {
        self.descriptor().0
    }

    /// Stable MOQT name for control traces and the analyzer.
    pub const fn message_name(&self) -> &'static str {
        self.descriptor().1
    }

    pub const fn request_id(&self) -> Option<RequestId> {
        Some(match self {
            Self::Subscribe(m) => m.request_id,
            Self::PublishNamespace(m) => m.request_id,
            Self::SubscribeNamespace(m) => m.request_id,
            Self::SubscribeTracks(m) => m.request_id,
            Self::Publish(m) => m.request_id,
            Self::Fetch(m) => m.request_id,
            Self::TrackStatus(m) => m.request_id,
            Self::RequestUpdate(m) => m.request_id,
            _ => return None,
        })
    }

    pub const fn is_request_initiator(&self) -> bool {
        self.request_id().is_some() && !matches!(self, Self::RequestUpdate(_))
    }

    pub fn parameters(&self) -> &[MessageParameter] {
        match self {
            Self::Subscribe(m) => &m.parameters,
            Self::SubscribeOk(m) => &m.parameters,
            Self::PublishNamespace(m) => &m.parameters,
            Self::SubscribeNamespace(m) => &m.parameters,
            Self::SubscribeTracks(m) => &m.parameters,
            Self::Namespace(m) => &m.parameters,
            Self::Publish(m) => &m.parameters,
            Self::PublishStateNotify(m) => &m.parameters,
            Self::Fetch(m) => &m.parameters,
            Self::TrackStatus(m) => &m.parameters,
            Self::RequestUpdate(m) => &m.parameters,
            Self::RequestOk(m) => &m.parameters,
            Self::NamespaceDone(_)
            | Self::PublishSkipped(_)
            | Self::PublishDone(_)
            | Self::RequestError(_)
            | Self::Goaway(_) => &[],
        }
    }

    pub fn validate_filter_ranges(&self, max_ranges: u64) -> Result<(), RequestErrorCode> {
        MessageParameter::validate_filter_ranges(self.parameters(), max_ranges)
    }

    pub fn try_decode(buf: &mut BytesMut) -> MoqFormatResult<Option<Self>> {
        FramedWireCodec::<Self>::new().decode_frame(buf)
    }

    fn encode_body(&self, body: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        if let Some(id) = self.request_id() {
            body.write_vi64(id.0);
        }
        match self {
            Self::Subscribe(m) => m.track.encode(body)?,
            Self::SubscribeOk(m) => body.write_vi64(m.track_alias.0),
            Self::PublishNamespace(m) => m.namespace.encode(body)?,
            Self::SubscribeNamespace(m) => m.namespace_prefix.encode(body)?,
            Self::SubscribeTracks(m) => m.namespace_prefix.encode(body)?,
            Self::Namespace(m) => m.namespace_suffix.encode(body)?,
            Self::Publish(m) => {
                m.track.encode(body)?;
                body.write_vi64(m.track_alias.0);
            }
            Self::Fetch(m) => m.track.encode(body)?,
            Self::TrackStatus(m) => m.track.encode(body)?,
            Self::RequestUpdate(_) | Self::RequestOk(_) | Self::PublishStateNotify(_) => {}
            Self::NamespaceDone(m) => return m.namespace_suffix.encode(body),
            Self::PublishSkipped(m) => return m.track_suffix.encode(body),
            Self::PublishDone(m) => return m.encode_body(body),
            Self::RequestError(m) => return m.encode_body(body),
            Self::Goaway(m) => return m.encode_body(body),
        }
        self.validate_filter_ranges(u64::MAX)
            .map_err(|_| MoqFormatError::InvalidFilter)?;
        MessageParameter::encode_list(self.parameters(), self.message_type(), body)?;
        match self {
            Self::SubscribeOk(m) => publish::write_properties(body, &m.track_properties),
            Self::RequestOk(m) => publish::write_properties(body, &m.track_properties),
            Self::Publish(m) => publish::write_properties(body, &m.track_properties),
            _ => Ok(()),
        }
    }

    fn decode_payload<C: ByteCursor>(kind: u64, c: &mut C) -> MoqFormatResult<Self> {
        // These initiators all consist of a Request ID followed by one
        // structured target and an independently counted parameter list.
        macro_rules! targeted {
            ($message:ident, $target:ident, $ty:ty, $ctx:literal) => {{
                let f = $message::F;
                $message {
                    request_id: RequestId(read_vi64_cursor(
                        c,
                        f.request_id,
                        concat!($ctx, ".request_id"),
                    )?),
                    $target: c.scope(f.$target, <$ty>::decode_wire)?,
                    parameters: MessageParameter::decode_list(c, kind, f.parameters)?,
                }
            }};
        }

        Ok(match kind {
            MSG_SUBSCRIBE => Self::Subscribe(targeted!(
                SubscribeRequest,
                track,
                FullTrackName,
                "subscribe"
            )),
            MSG_FETCH => Self::Fetch(targeted!(FetchRequest, track, FullTrackName, "fetch")),
            MSG_TRACK_STATUS => Self::TrackStatus(targeted!(
                TrackStatusRequest,
                track,
                FullTrackName,
                "track_status"
            )),
            MSG_PUBLISH_NAMESPACE => Self::PublishNamespace(targeted!(
                PublishNamespaceRequest,
                namespace,
                TrackNamespace,
                "publish_namespace"
            )),
            MSG_SUBSCRIBE_NAMESPACE => Self::SubscribeNamespace(targeted!(
                SubscribeNamespaceRequest,
                namespace_prefix,
                TrackNamespace,
                "subscribe_namespace"
            )),
            MSG_SUBSCRIBE_TRACKS => Self::SubscribeTracks(targeted!(
                SubscribeTracksRequest,
                namespace_prefix,
                TrackNamespace,
                "subscribe_tracks"
            )),
            MSG_SUBSCRIBE_OK => {
                let f = SubscribeOkMessage::F;
                Self::SubscribeOk(SubscribeOkMessage {
                    track_alias: TrackAlias(c.vi64(f.track_alias)?),
                    parameters: MessageParameter::decode_list(c, kind, f.parameters)?,
                    track_properties: publish::read_properties(c, f.track_properties)?,
                })
            }
            MSG_PUBLISH => {
                let f = PublishRequest::F;
                Self::Publish(PublishRequest {
                    request_id: RequestId(read_vi64_cursor(c, f.request_id, "publish.request_id")?),
                    track: c.scope(f.track, FullTrackName::decode_wire)?,
                    track_alias: TrackAlias(c.vi64(f.track_alias)?),
                    parameters: MessageParameter::decode_list(c, kind, f.parameters)?,
                    track_properties: publish::read_properties(c, f.track_properties)?,
                })
            }
            MSG_NAMESPACE => {
                let f = NamespaceMessage::F;
                Self::Namespace(NamespaceMessage {
                    namespace_suffix: c.scope(f.namespace_suffix, TrackNamespace::decode_wire)?,
                    parameters: MessageParameter::decode_list(c, kind, f.parameters)?,
                })
            }
            MSG_NAMESPACE_DONE => Self::NamespaceDone(NamespaceDoneMessage {
                namespace_suffix: c.scope(
                    NamespaceDoneMessage::F.namespace_suffix,
                    TrackNamespace::decode_wire,
                )?,
            }),
            MSG_PUBLISH_SKIPPED => Self::PublishSkipped(PublishSkippedMessage {
                track_suffix: c.scope(
                    PublishSkippedMessage::F.track_suffix,
                    FullTrackName::decode_wire,
                )?,
            }),
            MSG_REQUEST_UPDATE => {
                let f = RequestUpdateMessage::F;
                Self::RequestUpdate(RequestUpdateMessage {
                    request_id: RequestId(read_vi64_cursor(
                        c,
                        f.request_id,
                        "request_update.request_id",
                    )?),
                    parameters: MessageParameter::decode_list(c, kind, f.parameters)?,
                })
            }
            MSG_REQUEST_OK => {
                let f = RequestOkMessage::F;
                Self::RequestOk(RequestOkMessage {
                    parameters: MessageParameter::decode_list(c, kind, f.parameters)?,
                    track_properties: publish::read_properties(c, f.track_properties)?,
                })
            }
            MSG_PUBLISH_STATE_NOTIFY => Self::PublishStateNotify(PublishStateNotifyMessage {
                parameters: MessageParameter::decode_list(
                    c,
                    kind,
                    PublishStateNotifyMessage::F.parameters,
                )?,
            }),
            MSG_PUBLISH_DONE => Self::PublishDone(PublishDoneMessage::decode_body(c)?),
            MSG_REQUEST_ERROR => Self::RequestError(RequestErrorMessage::decode_body(c)?),
            MSG_GOAWAY => Self::Goaway(GoawayMessage::decode_body(c)?),
            other => return Err(MoqFormatError::UnexpectedMessage(other)),
        })
    }
}

impl WireEncode for RequestStreamMessage {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        encode_framed_message(self.message_type(), writer, |body| self.encode_body(body))
    }
}

impl WireInspect for RequestStreamMessage {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> MoqFormatResult<Self> {
        let f = Self::F;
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

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MoqFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireFrame for RequestStreamMessage {
    fn peek_frame_len(buf: &[u8]) -> MoqFormatResult<Option<usize>> {
        peek_framed_len(buf)
    }
}
