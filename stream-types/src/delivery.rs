//! Payload-free live queue facts. Frame identities are scoped to one driver.
//! A cached header can occupy a new queue slot after its old slot was removed.

use serde::{Deserialize, Serialize};

/// Local delivery observations. A successful flush is a receipt from the
/// selected sink only. A driver can replay a retained configuration frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStep {
    /// The offer returned success. A live policy may have discarded the
    /// frame or may trim it later. This does not establish queue residency.
    Offered,
    /// The delivery policy or a closed driver refused the offer.
    OfferRejected,
    /// The sink rejected start_send for this frame.
    SubmitFailed,
    /// The sink accepted start_send. The flush is still outstanding.
    Submitted,
    /// The sink completed poll_flush successfully.
    Flushed,
    /// The sink returned an error from poll_flush.
    FlushFailed,
    /// The driver's flush or drain deadline expired with a submission outstanding.
    FlushTimedOut,
    /// The driver was released before a flush result was observed.
    FlushCancelled,
}

/// The operation which made the decision. A timer has no input frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoConfigChange {
    Restart,
    InBand,
}

/// Effects on an individual frame. Removing a queue slot does not discard
/// the corresponding cached header. A skipped input never occupied a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveQueueDecision {
    pub trigger: QueueTrigger,
    pub effect: QueueEffect<u64>,
}

/// Which part of one queue decision refers to a particular driver input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueFrameRole {
    Trigger,
    Subject,
    TriggerAndSubject,
}

impl LiveQueueDecision {
    /// Index the trigger and subject, once if they name the same input.
    pub fn related_frames(self) -> impl Iterator<Item = u64> {
        self.related_frames_with_roles().map(|(seq, _)| seq)
    }

    /// A single offer can affect an older frame, its own frame, or the
    /// queue as a whole. Timer-driven effects can have a subject alone.
    pub fn related_frames_with_roles(self) -> impl Iterator<Item = (u64, QueueFrameRole)> {
        let trigger = match self.trigger {
            QueueTrigger::Offer { frame_seq } => Some(frame_seq),
            _ => None,
        };
        let subject = match self.effect {
            QueueEffect::Frame { frame, .. } => Some(frame),
            _ => None,
        };
        let trigger_role = if trigger == subject {
            QueueFrameRole::TriggerAndSubject
        } else {
            QueueFrameRole::Trigger
        };
        trigger
            .into_iter()
            .map(move |seq| (seq, trigger_role))
            .chain(
                subject
                    .filter(|&seq| Some(seq) != trigger)
                    .map(|seq| (seq, QueueFrameRole::Subject)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roles_preserve_both_sides_without_duplicate_links() {
        use QueueFrameRole::*;
        let offer = QueueTrigger::Offer { frame_seq: 8 };
        let frame = |frame| QueueEffect::Frame {
            frame,
            action: QueueFrameAction::HeaderScheduled,
        };
        for (trigger, effect, links) in [
            (offer, frame(3), vec![(8, Trigger), (3, Subject)]),
            (offer, frame(8), vec![(8, TriggerAndSubject)]),
            (offer, QueueEffect::WaitingForKeyframe, vec![(8, Trigger)]),
            (QueueTrigger::Deadline, frame(3), vec![(3, Subject)]),
            (
                QueueTrigger::Deadline,
                QueueEffect::RecoveryTimedOut,
                vec![],
            ),
        ] {
            let decision = LiveQueueDecision { trigger, effect };
            assert!(
                decision
                    .related_frames_with_roles()
                    .eq(links.iter().copied())
            );
            assert!(
                decision
                    .related_frames()
                    .eq(links.iter().map(|&(seq, _)| seq))
            );
        }
    }
}
