//! Latest media state and committed facts for in-process consumers. No transport, queue, replay
//! or delivery policy. A consumer owns its projection and recovery strategy.
//!
//! Identities are local to a server. Use the complete publication key, or a
//! job ID and revision, to avoid applying a late fact to a replacement.
//! Payloads deliberately exclude peer addresses, custom protocol text, authorization
//! attributes, codec configurations, media bytes and diagnostic messages.

use std::{collections::HashMap, sync::Arc, time::SystemTime};

use codec_identity::{AudioCodecCommon, VideoCodecCommon};
use stream_types::{LayerId, PublicationKey, SubscriptionId, TrackRevision, TrackState};

pub mod relay;

/// A monotonic position within ONE owner, never a global event sequence or a
/// codec revision. Zero is the initial view. At saturation readers must always
/// refresh instead of using equality to suppress changes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StateRevision(pub u64);

impl StateRevision {
    pub fn advance(&mut self) -> Self {
        self.0 = self.0.saturating_add(1);
        *self
    }
}

/// The revision and value are sampled together at the owner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Versioned<T> {
    pub revision: StateRevision,
    pub value: T,
}

/// Immutable layer metadata only. Never retains codec configurations or frames.
pub type VideoLayers = Arc<HashMap<String, TrackState<VideoCodecCommon>>>;

/// Local to one publication generation. A subscription count includes internal
/// subscribers such as a packager, not the number of remote viewers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceState {
    pub tracks: PrimaryTracks,
    pub layers: VideoLayers,
    pub subscriptions: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationPhase {
    Active,
    Closing,
}

/// The directory owns identity and admission. The source independently owns
/// the latest committed track and subscription state, including during drain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationInfo {
    pub key: PublicationKey,
    pub publisher: Publisher,
    pub started_at: SystemTime,
    pub phase: PublicationPhase,
    pub source: Versioned<SourceState>,
    /// Sampled separately from committed membership, including reserved slots.
    pub subscription_slots: Capacity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriptionInfo {
    pub id: SubscriptionId,
    pub consumer: Consumer,
}

/// An instantaneous permit sample. Reservations and pending cleanup count
/// against availability even where they have no visible membership yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capacity {
    pub limit: usize,
    pub available: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamCapacity {
    pub publications: Capacity,
    pub subscriptions: Capacity,
    pub cache_bytes: Capacity,
    pub delivery_bytes: Capacity,
}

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
        catalog_revision: StateRevision,
        key: PublicationKey,
        publisher: Publisher,
        started_at: SystemTime,
        tracks: PrimaryTracks,
        layers: VideoLayers,
    },
    /// Admission has closed. The source may still drain accepted frames.
    Closing {
        catalog_revision: StateRevision,
        key: PublicationKey,
    },
    /// Invalidates all children, including those that did not leave individually.
    Unpublished {
        catalog_revision: StateRevision,
        key: PublicationKey,
        reason: PublicationEnd,
    },
    /// A complete current view on a decoder or readiness change. Revisions
    /// from different RIDs must never be compared.
    TracksChanged {
        state_revision: StateRevision,
        key: PublicationKey,
        tracks: PrimaryTracks,
        layers: VideoLayers,
    },
    /// Counts local subscriptions after this transition, including internal
    /// consumers. One packager can represent many downstream viewers.
    Subscribed {
        state_revision: StateRevision,
        key: PublicationKey,
        id: SubscriptionId,
        consumer: Consumer,
        count: usize,
    },
    Unsubscribed {
        state_revision: StateRevision,
        key: PublicationKey,
        id: SubscriptionId,
        reason: SubscriptionEnd,
        count: usize,
    },
    RelayChanged {
        state_revision: StateRevision,
        job: relay::Job,
        state: relay::State,
    },
    /// Explicit removal from the registry. A stopped job can still exist.
    RelayRemoved {
        catalog_revision: StateRevision,
        id: String,
        revision: uuid::Uuid,
    },
    Server(Versioned<ServerState>),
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
    MissingVideoDependency,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerState {
    Starting,
    Ready,
    Draining,
    Stopped,
    Failed,
}

/// Only bound service ports, never IP addresses, paths, URLs or certificate data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerProtocol {
    Http,
    Https,
    Http3,
    Rtmp,
    Rtmps,
    Rtsp,
    Rtsps,
    WebRtcUdp,
    MoqUdp,
    MoqObjectRelayUdp,
    SrtUdp,
    RistUdp,
    Gb28181Sip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listener {
    pub protocol: ListenerProtocol,
    pub port: std::num::NonZeroU16,
}

/// The instance scopes all owner-local revisions. A restart invalidates
/// every previous snapshot, including the publication and relay directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    pub instance_id: uuid::Uuid,
    pub started_at: SystemTime,
    pub state: Versioned<ServerState>,
    pub listeners: Arc<[Listener]>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use stream_types::{PublicationId, StreamIdentifier};
    use uuid::Uuid;

    #[test]
    fn same_name_different_generation_is_a_different_fact() {
        let end = |id| MediaEvent::Unpublished {
            catalog_revision: StateRevision(1),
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
    fn owner_revisions_never_wrap_into_a_previous_position() {
        let mut revision = StateRevision(u64::MAX - 1);
        assert_eq!(revision.advance(), StateRevision(u64::MAX));
        assert_eq!(revision.advance(), StateRevision(u64::MAX));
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
