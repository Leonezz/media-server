use stream_types::StreamIdentifier;
use thiserror::Error;
use yams_diagnostics::{Reason, reason};

#[derive(Debug, Error)]
pub enum StreamCenterError {
    #[error("invalid stream center limits")]
    InvalidLimits,
    #[error("request exceeds the command payload budget")]
    RequestTooLarge,
    #[error("delivery budget exhausted: {0}")]
    Delivery(#[from] media_core::delivery::DeliveryError),
    #[error("requested replay exceeds its budget")]
    ReplayTooLarge,
    #[error("stream is already publishing {0:?}")]
    DuplicateStream(StreamIdentifier),
    #[error("stream not found: {0:?}")]
    StreamNotFound(StreamIdentifier),
    #[error("subscriber not found: {0}")]
    SubscriberNotFound(crate::events::SubscriptionId),
    #[error("stream control queue is busy")]
    Busy,
    #[error("stream center or subscription is closed")]
    Closed,
    #[error("source or subscription terminated unexpectedly")]
    SourceFailed,
    #[error("publication changed during negotiation")]
    PublicationChanged,
    #[error("negotiated track changed")]
    NegotiationStale,
    #[error("requested track is unavailable")]
    TrackUnavailable,
    #[error("invalid simulcast layer: {0}")]
    InvalidLayer(String),
    #[error("mix queue full: {0} {1}")]
    MixQueueFull(String, usize),
}

impl StreamCenterError {
    /// Structured causes are shared by the source task and protocol boundaries.
    /// Neither stream keys nor client-selected layer names are log labels.
    pub fn reason(&self) -> Reason {
        match self {
            Self::InvalidLimits => reason!("stream.invalid_limits"),
            Self::RequestTooLarge => reason!("stream.request_too_large"),
            Self::Delivery(_) => reason!("stream.delivery_budget"),
            Self::ReplayTooLarge => reason!("stream.replay_too_large"),
            Self::DuplicateStream(_) => reason!("stream.duplicate"),
            Self::StreamNotFound(_) => reason!("stream.not_found"),
            Self::SubscriberNotFound(_) => reason!("stream.subscriber_not_found"),
            Self::Busy => reason!("stream.busy"),
            Self::Closed => reason!("stream.closed"),
            Self::SourceFailed => reason!("stream.source_failed"),
            Self::PublicationChanged => reason!("stream.publication_changed"),
            Self::NegotiationStale => reason!("stream.negotiation_stale"),
            Self::TrackUnavailable => reason!("stream.track_unavailable"),
            Self::InvalidLayer(_) => reason!("stream.invalid_layer"),
            Self::MixQueueFull(_, count) => reason!("stream.mix_queue_full", count = *count),
        }
    }
}

pub type StreamCenterResult<T> = Result<T, StreamCenterError>;
