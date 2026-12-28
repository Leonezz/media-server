use std::{collections::HashMap, time::SystemTime};
use stream_types::{
    EndpointInfo, LayerId, PublicAttributes, PublicationId, PublicationKey, StreamIdentifier,
    TrackRevision, TrackState,
};
#[cfg(any(test, feature = "test-support"))]
use stream_types::{PlaybackOptions, SubscriptionId};

use codec_common::{
    audio::{AudioCodecCommon, AudioConfig},
    video::{VideoCodecCommon, VideoConfig},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::stream_source::PublishProtocol;
#[cfg(any(test, feature = "test-support"))]
use crate::stream_source::{PlayProtocol, PlayStat, SubscribeHandler};

/// Optional MediaStream / Track / Simulcast identification metadata carried from an upstream
/// publisher (such as WebRTC RFC 8830 `a=msid` and RFC 8851/8853 `a=rid` / `a=simulcast`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamTrackIds {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub video_msids: Vec<(String, Option<String>)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_msids: Vec<(String, Option<String>)>,
    /// Ordered Simulcast `rid` identifiers advertised by the publisher (e.g. `["h", "m", "l"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub simulcast_rids: Vec<String>,
    /// Video codec negotiated at signaling time (e.g. WHIP SDP Offer) before the first RTP keyframe arrives.
    #[serde(skip)]
    pub announced_video_codec: Option<VideoCodecCommon>,
    #[serde(skip)]
    pub announced_audio_codec: Option<AudioCodecCommon>,
    /// True when signaling supplies an exhaustive track list, including absent tracks.
    #[serde(skip)]
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerSelectionResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_layer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_layer: Option<String>,
    pub available_layers: Vec<String>,
    pub switch_count: u64,
}

/// One consistent observation under the same lock as replay and live reads.
#[derive(Debug, Clone, Copy)]
pub struct DeliveryStats {
    pub live_frames: usize,
    pub replay_frames: usize,
    pub retained_bytes: usize,
    pub oldest_live_age: Option<std::time::Duration>,
    pub recoveries: u64,
    pub waiting_for_keyframe: bool,
    pub last_sequence: u64,
}

mod data;
mod negotiation;
mod ownership;

pub(crate) use data::DataChannelHub;
pub use data::{
    DATA_SUBSCRIBER_QUEUE_CAP, MAX_DATA_LABEL_BYTES, MAX_DATA_MESSAGE_BYTES,
    MAX_DATA_PROTOCOL_BYTES, PublishDataError, SlowDataSubscriberPolicy, TimedDataMessage,
    TimedDataPayload,
};
pub(crate) use negotiation::SubscribeCondition;
pub use negotiation::{NegotiationSnapshot, RevisionPolicy};
pub(crate) use ownership::{Registration, RegistrationLayer};
mod ingress;
mod lifetime;
pub(crate) use ingress::{IngressFrame, IngressSender};
pub use ingress::{PublicationPermit, ReserveError};
pub use lifetime::ResourceLifetime;
pub(crate) use lifetime::ResourceOwner;
pub use ownership::{
    Publication, PublicationTracks, PublishError, PublishRequest, SubscribeRequest, Subscription,
    SubscriptionEvent, TryRecvError,
};

#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct SubscriberInfo {
    pub id: SubscriptionId,
    pub play_protocol: PlayProtocol,
    pub endpoint: EndpointInfo,
    pub attributes: PublicAttributes,
    pub options: PlaybackOptions,
    pub play_stat: PlayStat,
}

#[cfg(any(test, feature = "test-support"))]
impl From<&SubscribeHandler> for SubscriberInfo {
    fn from(value: &SubscribeHandler) -> Self {
        Self {
            id: value.id,
            play_protocol: value.play_protocol.clone(),
            endpoint: value.endpoint.clone(),
            attributes: value.attributes.clone(),
            options: value.options.clone(),
            play_stat: value.stat.clone(),
        }
    }
}

/// Session ownership is fixed when the center registers this generation,
/// before its publisher receives the successful admission reply.
#[derive(Clone)]
pub(crate) struct PublisherSession(pub(crate) std::sync::Arc<str>);

impl std::fmt::Debug for PublisherSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PublisherSession(..)")
    }
}

/// A read-only view of one publication generation. Clones observe that
/// generation through shutdown and never follow a replacement of the name.
/// Neither handle holds the source, its media queues or a cleanup permit.
#[derive(Clone)]
pub struct PublicationObservation {
    pub key: PublicationKey,
    pub tracks: PublicationTracks,
    pub lifetime: ResourceLifetime,
    pub(crate) publisher: Option<PublisherSession>,
}

impl PublicationObservation {
    /// Suppress reflection to the publishing session without opening an
    /// additional description request that could observe a replacement.
    pub fn is_published_by(&self, session_id: &str) -> bool {
        self.publisher
            .as_ref()
            .is_some_and(|id| id.0.as_ref() == session_id)
    }
}

impl std::fmt::Debug for PublicationObservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublicationObservation")
            .field("publication_id", &self.key.id)
            .field("active", &self.lifetime.is_active())
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct StreamDescription {
    pub snapshot: TrackSnapshot,
    pub selected_layer: Option<String>,
    pub publish_protocol: PublishProtocol,
    pub publisher_endpoint: EndpointInfo,
    pub publisher_attributes: PublicAttributes,
    pub track_ids: StreamTrackIds,
    pub stream_id: StreamIdentifier,
    pub video_config: Option<VideoConfig>,
    pub has_video: bool,
    pub audio_config: Option<AudioConfig>,
    pub has_audio: bool,
    pub publish_start_time: SystemTime,
    pub subscriber_count: usize,
    #[cfg(any(test, feature = "test-support"))]
    pub subscribers: HashMap<SubscriptionId, SubscriberInfo>,
}

impl StreamDescription {
    pub fn key(&self) -> PublicationKey {
        PublicationKey {
            stream_id: self.stream_id.clone(),
            id: self.snapshot.publication_id,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackSnapshot {
    pub publication_id: PublicationId,
    pub audio: TrackState<AudioCodecCommon>,
    pub video: TrackState<VideoCodecCommon>,
    pub layers: HashMap<String, TrackState<VideoCodecCommon>>,
}

/// Codecs on the current primary tracks of one publication. A codec change
/// is not authorization to expand an existing subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrimaryCodecs {
    pub audio: Option<AudioCodecCommon>,
    pub video: Option<VideoCodecCommon>,
}

/// Timeline facts for one publication. Signaling and sequence headers can
/// establish a codec before a usable sample reaches its decoder revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedTracks {
    /// Scope of the primary video codec and keyframe revision.
    pub primary_rid: Option<LayerId>,
    pub codecs: PrimaryCodecs,
    /// First usable sample on this timeline, independent of later track changes.
    pub first_sample_at: Option<std::time::Instant>,
    pub audio_sample: Option<TrackRevision>,
    pub video_key: Option<TrackRevision>,
}

impl AppliedTracks {
    pub fn ready_for(&self, tracks: stream_types::TrackSelection) -> bool {
        (tracks.audio() && self.audio_sample.is_some())
            || (tracks.video() && self.video_key.is_some())
    }
}

impl TrackSnapshot {
    pub fn primary_codecs(&self) -> PrimaryCodecs {
        PrimaryCodecs {
            audio: self.audio.codec(),
            video: self.video.codec(),
        }
    }

    pub fn for_layer(&self, rid: Option<&str>) -> TrackState<VideoCodecCommon> {
        match rid {
            Some(rid) => self.layers.get(rid).copied().unwrap_or(TrackState::Unknown),
            None => self.video,
        }
    }

    pub(crate) fn published(ids: &StreamTrackIds) -> Self {
        fn initial<C>(codec: Option<C>, complete: bool) -> TrackState<C> {
            match codec {
                Some(codec) => TrackState::Present {
                    codec,
                    revision: TrackRevision(0),
                },
                None if complete => TrackState::Absent,
                None => TrackState::Unknown,
            }
        }
        let video = initial(ids.announced_video_codec, ids.complete);
        Self {
            publication_id: PublicationId::from(Uuid::now_v7()),
            audio: initial(ids.announced_audio_codec, ids.complete),
            video,
            layers: ids
                .simulcast_rids
                .iter()
                .map(|rid| (rid.clone(), video))
                .collect(),
        }
    }
}
