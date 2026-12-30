//! Publication, subscription acceptance and track property tails.
use wire_codec::{ByteCursor, ByteWriter, FieldSpec, WireSchema};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::{FullTrackName, Location, RequestId, TrackAlias},
    transport::{
        error_codes::PublishDoneCode,
        kvp::{RawKeyValuePair, encode_single_stream_kvps},
        messages::{
            MSG_FETCH, MSG_PUBLISH, MSG_PUBLISH_NAMESPACE, MSG_REQUEST_OK, MSG_REQUEST_UPDATE,
            MSG_SUBSCRIBE_NAMESPACE, MSG_SUBSCRIBE_TRACKS, MSG_TRACK_STATUS,
        },
        params::{MessageParameter, TrackPropertySummary},
    },
};

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "publish", spec = media_standards::MOQT_23, syntax = "9.8")]
pub struct PublishRequest {
    /// Publisher-assigned identifier of this subscription offer.
    #[wire(domain = Identifier, semantics = "6.4.2.1")]
    pub request_id: RequestId,
    /// Full name of the track being offered.
    #[wire(domain = Structure, semantics = "2.4")]
    pub track: FullTrackName,
    /// Publisher-assigned alias identifying the track on object data streams and datagrams.
    #[wire(domain = Identifier, semantics = "3.1.3")]
    pub track_alias: TrackAlias,
    /// Initial subscription parameters, optionally referencing a SUBSCRIBE_TRACKS request.
    #[wire(domain = Structure, syntax = "9.19")]
    pub parameters: Vec<MessageParameter>,
    /// Properties of the offered track in ascending key order.
    #[wire(domain = Structure, syntax = "8.4")]
    pub track_properties: Vec<RawKeyValuePair>,
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "subscribe_ok", spec = media_standards::MOQT_23, syntax = "9.7")]
pub struct SubscribeOkMessage {
    /// Alias used by the publisher for subsequent delivery of this track.
    #[wire(domain = Identifier, semantics = "3.1.3")]
    pub track_alias: TrackAlias,
    /// Accepted subscription parameters, including the largest object when known.
    #[wire(domain = Structure, syntax = "9.19")]
    pub parameters: Vec<MessageParameter>,
    /// Properties of the accepted track, independent of the subscription parameters.
    #[wire(domain = Structure, syntax = "8.4")]
    pub track_properties: Vec<RawKeyValuePair>,
}

#[derive(Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "request_ok", spec = media_standards::MOQT_23, syntax = "9.3")]
pub struct RequestOkMessage {
    /// Success parameters selected by the type of request being acknowledged.
    #[wire(domain = Structure, syntax = "9.19")]
    pub parameters: Vec<MessageParameter>,
    /// Track properties carried by responses that describe a track.
    #[wire(domain = Structure, syntax = "8.4")]
    pub track_properties: Vec<RawKeyValuePair>,
}

macro_rules! track_properties {
    ($($name:ident),*) => {$(
        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($name))
                    .field("parameter_count", &self.parameters.len())
                    .field("track_property_count", &self.track_properties.len())
                    .finish_non_exhaustive()
            }
        }

        impl $name {
            pub fn properties(&self) -> MoqFormatResult<TrackPropertySummary> {
                TrackPropertySummary::parse(&self.track_properties)
            }
        }
    )*};
}
track_properties!(PublishRequest, SubscribeOkMessage, RequestOkMessage);

impl RequestOkMessage {
    /// A stream owner's pending response queue determines which OK shape is valid.
    pub fn validate_for(&self, request_type: u64) -> MoqFormatResult<()> {
        if !matches!(
            request_type,
            MSG_FETCH
                | MSG_TRACK_STATUS
                | MSG_REQUEST_UPDATE
                | MSG_PUBLISH
                | MSG_PUBLISH_NAMESPACE
                | MSG_SUBSCRIBE_NAMESPACE
                | MSG_SUBSCRIBE_TRACKS
        ) {
            return Err(MoqFormatError::UnexpectedMessage(MSG_REQUEST_OK));
        }
        if !self.track_properties.is_empty()
            && !matches!(request_type, MSG_FETCH | MSG_TRACK_STATUS)
        {
            return Err(MoqFormatError::InvalidField("request_ok.track_properties"));
        }
        for p in &self.parameters {
            match p {
                MessageParameter::Expires(_) => {}
                MessageParameter::LargestObject(_)
                    if matches!(
                        request_type,
                        MSG_FETCH | MSG_TRACK_STATUS | MSG_REQUEST_UPDATE
                    ) => {}
                _ => return Err(MoqFormatError::InvalidParameter(p.parameter_type().into())),
            }
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "publish_state_notify", spec = media_standards::MOQT_23, syntax = "9.10")]
pub struct PublishStateNotifyMessage {
    /// Publisher changes to the active subscription state, without requesting a response.
    #[wire(domain = Structure, syntax = "9.19")]
    pub parameters: Vec<MessageParameter>,
}

macro_rules! largest {
    ($($name:ident),*) => {$(
        impl $name {
            pub fn largest_object(&self) -> Option<Location> {
                self.parameters.iter().find_map(|p| match p {
                    MessageParameter::LargestObject(location) => Some(*location),
                    _ => None,
                })
            }
        }
    )*};
}
largest!(
    PublishRequest,
    SubscribeOkMessage,
    RequestOkMessage,
    PublishStateNotifyMessage
);

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "publish_done", spec = media_standards::MOQT_23, syntax = "9.9")]
#[wire_transient(
    reason_len,
    domain = Numeric,
    doc = "Number of UTF-8 bytes in the following reason phrase.",
    unit = "bytes",
    syntax = "8.5"
)]
pub struct PublishDoneMessage {
    /// Reason the publisher stopped delivering this subscription.
    #[wire(values = PublishDoneCode, syntax = "12.4")]
    pub status_code: PublishDoneCode,
    /// u64::MAX indicates an unknown stream count.
    #[wire(domain = Numeric)]
    pub stream_count: u64,
    /// Human-readable explanation of the final publication status.
    #[wire(domain = Text, name = "reason", syntax = "8.5")]
    pub reason_phrase: String,
}

impl std::fmt::Debug for PublishDoneMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublishDoneMessage")
            .field("status_code", &self.status_code)
            .field("stream_count", &self.stream_count)
            .field("reason_length", &self.reason_phrase.len())
            .finish()
    }
}

impl PublishDoneMessage {
    pub(super) fn encode_body(&self, w: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        w.write_vi64(self.status_code.to_code());
        w.write_vi64(self.stream_count);
        super::error::write_reason(w, &self.reason_phrase)
    }

    pub(super) fn decode_body<C: ByteCursor>(c: &mut C) -> MoqFormatResult<Self> {
        let f = Self::F;
        Ok(Self {
            status_code: c.try_map_vi64(f.status_code, |code| {
                Ok::<_, MoqFormatError>(PublishDoneCode::from_code(code))
            })?,
            stream_count: c.vi64(f.stream_count)?,
            reason_phrase: super::error::read_reason(c, f.reason_len, f.reason_phrase)?,
        })
    }
}

pub(super) fn read_properties<C: ByteCursor>(
    c: &mut C,
    field: FieldSpec,
) -> MoqFormatResult<Vec<RawKeyValuePair>> {
    c.scope(field, TrackPropertySummary::decode)
}

pub(super) fn write_properties(
    w: &mut ByteWriter<'_>,
    pairs: &[RawKeyValuePair],
) -> MoqFormatResult<()> {
    if TrackPropertySummary::parse(pairs)?.malformed {
        return Err(MoqFormatError::InvalidField("malformed track properties"));
    }
    encode_single_stream_kvps(pairs, w)
}
