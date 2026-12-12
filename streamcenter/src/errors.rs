use thiserror::Error;

use crate::stream_source::StreamIdentifier;

#[derive(Debug, Error)]
pub enum StreamCenterError {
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

pub type StreamCenterResult<T> = Result<T, StreamCenterError>;
