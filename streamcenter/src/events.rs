use std::{collections::HashMap, fmt, net::SocketAddr, time::SystemTime};

use codec_common::{
    audio::{AudioCodecCommon, AudioConfig},
    video::{VideoCodecCommon, VideoConfig},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::stream_source::{
    ParsedContext, PlayProtocol, PlayStat, PublishProtocol, StreamIdentifier, SubscribeHandler,
};

/// Lightweight session/endpoint identity attached to publishers and subscribers in `StreamCenter`
/// so stream topology directly links to protocol session introspection nodes.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_addr: Option<SocketAddr>,
}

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

impl EndpointInfo {
    pub fn new(session_id: Option<String>, peer_addr: Option<SocketAddr>) -> Self {
        Self {
            session_id,
            peer_addr,
        }
    }
}

mod negotiation;
mod ownership;

pub use negotiation::{NegotiationSnapshot, RevisionPolicy, SubscribeCondition};
pub(crate) use ownership::Registration;
pub use ownership::{
    Publication, PublishError, PublishRequest, SubscribeRequest, Subscription, TryRecvError,
};

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default)]
pub struct PublicationId(Uuid);

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct SubscriptionId(Uuid);

impl SubscriptionId {
    pub(crate) fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl fmt::Display for SubscriptionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Display for PublicationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PublicationKey {
    pub stream_id: StreamIdentifier,
    pub id: PublicationId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackRevision(pub u64);

#[derive(Debug)]
pub struct SubscriberInfo {
    pub id: SubscriptionId,
    pub play_protocol: PlayProtocol,
    pub endpoint: EndpointInfo,
    pub context: HashMap<String, String>,
    pub parsed_context: ParsedContext,
    pub play_stat: PlayStat,
}

impl From<&SubscribeHandler> for SubscriberInfo {
    fn from(value: &SubscribeHandler) -> Self {
        Self {
            id: value.id,
            play_protocol: value.play_protocol.clone(),
            endpoint: value.endpoint.clone(),
            context: value.context.clone(),
            parsed_context: value.parsed_context.clone(),
            play_stat: value.stat.clone(),
        }
    }
}

#[derive(Debug)]
pub struct StreamDescription {
    pub snapshot: TrackSnapshot,
    pub selected_layer: Option<String>,
    pub publish_protocol: PublishProtocol,
    pub publisher_endpoint: EndpointInfo,
    pub track_ids: StreamTrackIds,
    pub stream_id: StreamIdentifier,
    pub video_config: Option<VideoConfig>,
    pub has_video: bool,
    pub audio_config: Option<AudioConfig>,
    pub has_audio: bool,
    pub publish_start_time: SystemTime,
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

/// Unknown is distinct from an explicitly absent track (e.g. a video-only offer).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TrackState<C> {
    #[default]
    Unknown,
    Absent,
    Present {
        codec: C,
        revision: TrackRevision,
    },
}

impl<C: Copy> TrackState<C> {
    pub fn codec(&self) -> Option<C> {
        match self {
            Self::Present { codec, .. } => Some(*codec),
            _ => None,
        }
    }

    pub(crate) fn observe(&mut self, codec: C, changed: bool) {
        let revision = match self {
            Self::Present { revision, .. } => revision.0,
            _ => 0,
        };
        *self = Self::Present {
            codec,
            revision: TrackRevision(revision + u64::from(changed)),
        };
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackSnapshot {
    pub publication_id: PublicationId,
    pub audio: TrackState<AudioCodecCommon>,
    pub video: TrackState<VideoCodecCommon>,
    pub layers: HashMap<String, TrackState<VideoCodecCommon>>,
}

impl TrackSnapshot {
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
            publication_id: PublicationId(Uuid::now_v7()),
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
