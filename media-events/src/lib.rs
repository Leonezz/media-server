//! Committed media facts for in-process consumers. No transport, queue, replay
//! or delivery policy. A consumer owns its projection and recovery strategy.
//!
//! Identities are local to a server. Use the complete publication key, or a
//! job ID and revision, to avoid applying a late fact to a replacement.
//! Payloads deliberately exclude endpoints, custom protocol text, authorization
//! attributes, codec configurations, media bytes and diagnostic messages.

use std::collections::HashMap;

use codec_identity::{AudioCodecCommon, VideoCodecCommon};
use stream_types::{LayerId, PublicationKey, SubscriptionId, TrackRevision, TrackState};

pub mod relay;

/// Independent groups for routing. Publication includes the terminal event
/// that invalidates every track and subscription of that generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventKind {
    Publication,
    Tracks,
    Subscription,
    Relay,
    Server,
}

/// Only committed transitions are events. No total order is implied between
/// different owners. For example a pull can publish before its job binds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaEvent {
    Published {
        key: PublicationKey,
        publisher: Publisher,
        tracks: PrimaryTracks,
    },
    /// Admission has closed. The source may still drain accepted frames.
    Closing {
        key: PublicationKey,
    },
    /// Invalidates all children, including those that did not leave individually.
    Unpublished {
        key: PublicationKey,
        reason: PublicationEnd,
    },
    /// A complete current view on a decoder or readiness change. Revisions
    /// from different RIDs must never be compared.
    TracksChanged {
        key: PublicationKey,
        tracks: PrimaryTracks,
        layers: HashMap<String, TrackState<VideoCodecCommon>>,
    },
    /// Counts local subscriptions after this transition, including internal
    /// consumers. One packager can represent many downstream viewers.
    Subscribed {
        key: PublicationKey,
        id: SubscriptionId,
        consumer: Consumer,
        count: usize,
    },
    Unsubscribed {
        key: PublicationKey,
        id: SubscriptionId,
        reason: SubscriptionEnd,
        count: usize,
    },
    RelayChanged {
        job: relay::Job,
        state: relay::State,
    },
    /// Explicit removal from the registry. A stopped job can still exist.
    RelayRemoved {
        id: String,
        revision: uuid::Uuid,
    },
    Server(ServerState),
}

impl MediaEvent {
    pub const fn kind(&self) -> EventKind {
        match self {
            Self::Published { .. } | Self::Closing { .. } | Self::Unpublished { .. } => {
                EventKind::Publication
            }
            Self::TracksChanged { .. } => EventKind::Tracks,
            Self::Subscribed { .. } | Self::Unsubscribed { .. } => EventKind::Subscription,
            Self::RelayChanged { .. } | Self::RelayRemoved { .. } => EventKind::Relay,
            Self::Server(_) => EventKind::Server,
        }
    }
}

/// A signaled codec alone does not mean that a usable sample has arrived.
/// A new decoder configuration invalidates readiness for its track.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrimaryTracks {
    /// The automatically selected video layer. Revisions are local to this RID.
    pub primary_rid: Option<LayerId>,
    pub audio: TrackState<AudioCodecCommon>,
    pub video: TrackState<VideoCodecCommon>,
    pub audio_sample: Option<TrackRevision>,
    pub video_key: Option<TrackRevision>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publisher {
    Rtmp,
    Rtsp,
    WebRtc,
    Moq,
    CmafIngest,
    Srt,
    Rist,
    Gb28181,
    RelayPull(relay::Session),
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consumer {
    Rtmp,
    HttpFlv,
    HttpFmp4,
    CmafPackager,
    Rtsp,
    WebRtc,
    Moq,
    Srt,
    Rist,
    RelayPush(relay::Session),
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationEnd {
    Unpublished,
    SourceEnded,
    SourceFailed,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionEnd {
    Released,
    FrameTooLarge,
    RecoveryTimeout,
    Overloaded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerState {
    Ready,
    Draining,
    Stopped,
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;
    use stream_types::{PublicationId, StreamIdentifier};
    use uuid::Uuid;

    #[test]
    fn same_name_different_generation_is_a_different_fact() {
        let end = |id| MediaEvent::Unpublished {
            key: PublicationKey {
                stream_id: StreamIdentifier::new("live".into(), "cam".into()).unwrap(),
                id: PublicationId::from(Uuid::from_u128(id)),
            },
            reason: PublicationEnd::SourceEnded,
        };
        assert_eq!(end(1).kind(), EventKind::Publication);
        assert_ne!(end(1), end(2));
    }

    #[test]
    fn announcement_is_distinct_from_absence_and_readiness() {
        let mut tracks = PrimaryTracks::default();
        assert_eq!(tracks.audio, TrackState::Unknown);
        tracks.audio = TrackState::Absent;
        tracks.video.observe(VideoCodecCommon::AVC, false);
        assert_eq!(tracks.video.revision(), Some(TrackRevision(0)));
        assert_eq!(tracks.video_key, None);
        tracks.video.observe(VideoCodecCommon::AVC, true);
        assert_eq!(tracks.video.revision(), Some(TrackRevision(1)));
        assert_eq!(tracks.audio, TrackState::Absent);
    }
}
