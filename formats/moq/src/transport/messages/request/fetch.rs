//! FETCH, SUBSCRIBE and SUBSCRIBE_TRACKS select the same typed filters.
//! Their default ordering and permitted parameters differ (§§9.6, 9.11, 9.17).
use wire_codec::WireSchema;

use crate::{
    primitives::{FullTrackName, RequestId, SubscriberPriority, TrackNamespace},
    transport::params::{GroupOrder, LocationFilter, MessageParameter},
};

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "fetch", spec = media_standards::MOQT_23, syntax = "9.11")]
pub struct FetchRequest {
    /// Identifier that links this standalone request to its FETCH stream.
    #[wire(domain = Identifier, semantics = "6.4.2.1")]
    pub request_id: RequestId,
    /// Namespace and track name of the objects to retrieve.
    #[wire(domain = Structure, semantics = "2.4")]
    pub track: FullTrackName,
    /// Selection, ordering, priority and authorization for the finite response.
    #[wire(domain = Structure, syntax = "9.19")]
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "subscribe", spec = media_standards::MOQT_23, syntax = "9.6")]
pub struct SubscribeRequest {
    /// Identifier of the subscription and any initial fill it requests.
    #[wire(domain = Identifier, semantics = "6.4.2.1")]
    pub request_id: RequestId,
    /// Full name of the track to which the subscriber requests access.
    #[wire(domain = Structure, semantics = "2.4")]
    pub track: FullTrackName,
    /// Initial delivery parameters and credentials, including any fill selection.
    #[wire(domain = Structure, syntax = "9.19")]
    pub parameters: Vec<MessageParameter>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "subscribe_tracks", spec = media_standards::MOQT_23, syntax = "9.17")]
pub struct SubscribeTracksRequest {
    /// Identifier referenced by each PUBLISH resulting from this request.
    #[wire(domain = Identifier, semantics = "6.4.2.1")]
    pub request_id: RequestId,
    /// Namespace fields shared by matching tracks. An empty tuple matches all.
    #[wire(domain = Structure, syntax = "8.7")]
    pub namespace_prefix: TrackNamespace,
    /// Discovery credentials and filters plus initial parameters for matching tracks.
    #[wire(domain = Structure, syntax = "9.19")]
    pub parameters: Vec<MessageParameter>,
}

// Preserve the distinction between parameter omission and an explicit value.
// Only a new subscription or fetch has defaults. Updates leave absent fields alone.
macro_rules! selection {
    ($($message:ty),*) => {$(
        impl $message {
            pub fn subscriber_priority(&self) -> SubscriberPriority {
                self.parameters.iter().find_map(|p| match p {
                    MessageParameter::SubscriberPriority(priority) => Some(*priority),
                    _ => None,
                }).unwrap_or_default()
            }

            pub fn filter(&self) -> LocationFilter {
                self.parameters.iter().find_map(|p| match p {
                    MessageParameter::LocationFilter(filter) => Some(*filter),
                    _ => None,
                }).unwrap_or_default()
            }
        }
    )*};
}

selection!(
    SubscribeRequest,
    SubscribeTracksRequest,
    FetchRequest,
    super::PublishRequest
);

macro_rules! properties {
    ($($message:ty),*) => {$(
        impl $message {
            pub fn include_properties(&self) -> bool {
                !self.parameters.iter().any(|p| matches!(p, MessageParameter::IncludeProperties(false)))
            }
        }
    )*};
}

properties!(
    SubscribeRequest,
    SubscribeTracksRequest,
    FetchRequest,
    super::TrackStatusRequest
);

fn requested_order(parameters: &[MessageParameter]) -> Option<GroupOrder> {
    parameters.iter().find_map(|p| match p {
        MessageParameter::GroupOrder(order) => Some(*order),
        _ => None,
    })
}

macro_rules! subscription {
    ($($message:ty),*) => {$(
        impl $message {
            pub fn paused(&self) -> bool {
                self.parameters.iter().any(|p| matches!(p, MessageParameter::Paused(true)))
            }

            /// None means the track's DEFAULT_PUBLISHER_GROUP_ORDER applies.
            pub fn group_order(&self) -> Option<GroupOrder> {
                requested_order(&self.parameters)
            }
        }
    )*};
}

subscription!(
    SubscribeRequest,
    SubscribeTracksRequest,
    super::PublishRequest
);

macro_rules! fill {
    ($($message:ty),*) => {$(
        impl $message {
            pub fn fill_parameters(&self) -> Option<&[MessageParameter]> {
                self.parameters.iter().find_map(|p| match p {
                    MessageParameter::FillParameters(inner) => Some(inner.as_slice()),
                    _ => None,
                })
            }
        }
    )*};
}

fill!(
    SubscribeRequest,
    SubscribeTracksRequest,
    super::PublishRequest,
    super::RequestUpdateMessage
);

impl FetchRequest {
    pub fn group_order(&self) -> GroupOrder {
        requested_order(&self.parameters).unwrap_or(GroupOrder::Ascending)
    }
}
