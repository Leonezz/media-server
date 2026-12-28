use std::fmt;

use media_core::delivery::DeliveryError;
use stream_types::StreamIdentifier;
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Error)]
pub enum StreamCenterError {
    #[error("invalid stream center limits")]
    InvalidLimits,
    #[error("request exceeds the command payload budget")]
    RequestTooLarge,
    #[error("matching publications exceed the observation limit")]
    ObservationLimitExceeded,
    #[error("delivery budget exhausted: {0}")]
    Delivery(#[from] DeliveryError),
    #[error("requested replay exceeds its budget")]
    ReplayTooLarge,
    #[error("stream is already publishing")]
    DuplicateStream(StreamIdentifier),
    #[error("stream not found")]
    StreamNotFound(StreamIdentifier),
    #[error("subscriber not found: {0}")]
    SubscriberNotFound(stream_types::SubscriptionId),
    #[error("stream control queue is busy")]
    Busy,
    #[error("stream center or subscription is closed")]
    Closed,
    #[error("source or subscription terminated unexpectedly")]
    SourceFailed,
    #[context]
    #[error("stream source failed")]
    Source,
    #[context]
    #[error("stream source task did not complete")]
    SourceTask,
    #[context]
    #[error("stream source drain deadline exceeded")]
    DrainTimeout,
    #[error("publication changed during negotiation")]
    PublicationChanged,
    #[error("negotiated track changed")]
    NegotiationStale,
    #[error("requested track is unavailable")]
    TrackUnavailable,
    #[error("invalid simulcast layer")]
    InvalidLayer(String),
    #[error(
        "mix queue full for {codec} ({frames}/{frame_limit} frames, {bytes} + {incoming} bytes with limit {byte_limit})"
    )]
    MixQueueFull {
        codec: &'static str,
        frames: usize,
        frame_limit: usize,
        bytes: usize,
        incoming: usize,
        byte_limit: usize,
    },
}

// The typed fields remain available to callers, including a stream key or RID.
// Neither renderer should include these peer-controlled identifiers.
impl fmt::Debug for StreamCenterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl StreamCenterError {
    /// Structured causes are shared by the source task and protocol boundaries.
    /// Neither stream keys nor client-selected layer names are log labels.
    pub fn reason(&self) -> Reason {
        match self {
            Self::InvalidLimits => reason!("stream.invalid_limits"),
            Self::RequestTooLarge => reason!("stream.request_too_large"),
            Self::ObservationLimitExceeded => reason!("stream.observation_limit_exceeded"),
            Self::Delivery(DeliveryError::FrameTooLarge) => reason!("stream.frame_too_large"),
            Self::Delivery(DeliveryError::RecoveryTimeout) => reason!("stream.recovery_timeout"),
            Self::Delivery(DeliveryError::Overloaded) => reason!("stream.overloaded"),
            Self::Delivery(DeliveryError::MissingVideoDependency) => {
                reason!("stream.missing_video_dependency")
            }
            Self::ReplayTooLarge => reason!("stream.replay_too_large"),
            Self::DuplicateStream(_) => reason!("stream.duplicate"),
            Self::StreamNotFound(_) => reason!("stream.not_found"),
            Self::SubscriberNotFound(_) => reason!("stream.subscriber_not_found"),
            Self::Busy => reason!("stream.busy"),
            Self::Closed => reason!("stream.closed"),
            Self::SourceFailed => reason!("stream.source_failed"),
            Self::Source(c) | Self::SourceTask(c) | Self::DrainTimeout(c) => {
                c.diagnostic_or("stream.source_failed")
            }
            Self::PublicationChanged => reason!("stream.publication_changed"),
            Self::NegotiationStale => reason!("stream.negotiation_stale"),
            Self::TrackUnavailable => reason!("stream.track_unavailable"),
            Self::InvalidLayer(_) => reason!("stream.invalid_layer"),
            Self::MixQueueFull {
                frames,
                frame_limit,
                bytes,
                incoming,
                byte_limit,
                ..
            } => {
                let code = if frames >= frame_limit {
                    "stream.mix_frames"
                } else {
                    "stream.mix_bytes"
                };
                Reason::new(code)
                    .field("frames", *frames)
                    .field("frame_limit", *frame_limit)
                    .field("bytes", *bytes)
                    .field("incoming", *incoming)
                    .field("byte_limit", *byte_limit)
            }
        }
    }
}

impl Diagnostic for StreamCenterError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(self.reason())
    }
}

pub type StreamCenterResult<T> = Result<T, StreamCenterError>;
