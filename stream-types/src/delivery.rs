//! Payload-free live queue facts. Frame identities are scoped to one driver.
//! A cached header can occupy a new queue slot after its old slot was removed.

use serde::Serialize;

/// The operation which made the decision. A timer has no input frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueueTrigger {
    Offer { frame_seq: u64 },
    Deadline,
    VideoSelected,
    VideoWithdrawn,
    KeyframeRequired,
    SourceChanged,
}

/// Why the queue rebuilt its readable prefix. This describes the triggering
/// condition, not an assertion that each individual removed frame was old.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryCause {
    FrameLimit,
    ByteLimit,
    AgeLimit,
    RestoreHeaders,
    WaitingForKeyframe,
    IncompatibleVideo,
    MissingDependency,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoConfigChange {
    Restart,
    InBand,
}

/// Effects on an individual frame. Removing a queue slot does not discard
/// the corresponding cached header. A skipped input never occupied a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueueFrameAction {
    SkippedWaitingForKeyframe,
    SkippedIncompatibleVideo,
    SkippedMissingDependency,
    Trimmed {
        cause: RecoveryCause,
    },
    TrackRemoved,
    Configuration {
        change: VideoConfigChange,
    },
    HeaderDeferred,
    PendingHeaderReplaced,
    /// Inserted a cached header into a readable slot. A rebuild may remove
    /// and schedule it again before the sink sees any frame.
    HeaderScheduled,
    KeyframeResumed,
    RecoveryPoint {
        cause: RecoveryCause,
    },
}

/// The producer may borrow a frame while deciding. Only the projected
/// session-local sequence number crosses the observation boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueueEffect<F> {
    Frame { frame: F, action: QueueFrameAction },
    WaitingForKeyframe,
    WaitCancelled,
    RecoveryTimedOut,
}

impl<F> QueueEffect<F> {
    pub fn map<G>(self, identify: impl FnOnce(F) -> G) -> QueueEffect<G> {
        match self {
            Self::Frame { frame, action } => QueueEffect::Frame {
                frame: identify(frame),
                action,
            },
            Self::WaitingForKeyframe => QueueEffect::WaitingForKeyframe,
            Self::WaitCancelled => QueueEffect::WaitCancelled,
            Self::RecoveryTimedOut => QueueEffect::RecoveryTimedOut,
        }
    }
}

/// One committed queue effect. Neither queue admission nor recovery proves
/// a sink submission or flush. An operation can affect several older inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LiveQueueDecision {
    pub trigger: QueueTrigger,
    pub effect: QueueEffect<u64>,
}

impl LiveQueueDecision {
    /// Index the trigger and subject, once if they name the same input.
    pub fn related_frames(self) -> impl Iterator<Item = u64> {
        let trigger = match self.trigger {
            QueueTrigger::Offer { frame_seq } => Some(frame_seq),
            _ => None,
        };
        let subject = match self.effect {
            QueueEffect::Frame { frame, .. } if Some(frame) != trigger => Some(frame),
            _ => None,
        };
        trigger.into_iter().chain(subject)
    }
}
