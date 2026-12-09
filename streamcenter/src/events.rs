use std::{collections::HashMap, net::SocketAddr, time::SystemTime};

use codec_common::{
    audio::AudioConfig,
    video::{VideoCodecCommon, VideoConfig},
};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::{
    control::StreamControl,
    errors::StreamCenterResult,
    gop::MediaFrame,
    stream_source::{
        ParsedContext, PlayProtocol, PlayStat, PublishProtocol, StreamIdentifier, SubscribeHandler,
    },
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

    pub fn from_context(context: &HashMap<String, String>) -> Self {
        let session_id = context.get("session_id").cloned();
        let peer_addr = context.get("peer_addr").and_then(|s| s.parse().ok());
        Self {
            session_id,
            peer_addr,
        }
    }
}

#[derive(Debug)]
pub enum StreamCenterEvent {
    Publish {
        protocol: PublishProtocol,
        stream_id: StreamIdentifier,
        endpoint: EndpointInfo,
        track_ids: Box<StreamTrackIds>,
        context: HashMap<String, String>,
        result_sender: oneshot::Sender<StreamCenterResult<PublishResponse>>,
    },
    Unpublish {
        stream_id: StreamIdentifier,
        result_sender: oneshot::Sender<StreamCenterResult<()>>,
    },
    Subscribe {
        stream_id: StreamIdentifier,
        protocol: PlayProtocol,
        endpoint: EndpointInfo,
        context: HashMap<String, String>,
        result_sender: oneshot::Sender<StreamCenterResult<SubscribeResponse>>,
    },
    Unsubscribe {
        stream_id: StreamIdentifier,
        uuid: Uuid,
        result_sender: oneshot::Sender<StreamCenterResult<()>>,
    },
    Describe {
        stream_id: StreamIdentifier,
        result_sender: oneshot::Sender<StreamCenterResult<StreamDescription>>,
    },
    SelectLayer {
        stream_id: StreamIdentifier,
        subscribe_id: Uuid,
        target_layer: Option<String>,
        result_sender: oneshot::Sender<StreamCenterResult<LayerSelectionResult>>,
    },
}

#[derive(Debug)]
pub struct PublishResponse {
    pub frame_sender: mpsc::Sender<MediaFrame>,
    pub control_receiver: mpsc::Receiver<StreamControl>,
}

#[derive(Debug)]
pub struct SubscriberInfo {
    pub id: Uuid,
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
    pub publish_protocol: PublishProtocol,
    pub publisher_endpoint: EndpointInfo,
    pub track_ids: StreamTrackIds,
    pub stream_id: StreamIdentifier,
    pub video_config: Option<VideoConfig>,
    pub has_video: bool,
    pub audio_conifg: Option<AudioConfig>,
    pub has_audio: bool,
    pub publish_start_time: SystemTime,
    pub subscribers: HashMap<Uuid, SubscriberInfo>,
}

#[derive(Debug)]
pub struct SubscribeResponse {
    pub subscribe_id: Uuid,
    pub has_video: bool,
    pub has_audio: bool,
    pub available_layers: Vec<String>,
    pub selected_layer: Option<String>,
    pub media_receiver: mpsc::Receiver<MediaFrame>,
    pub control_sender: mpsc::Sender<StreamControl>,
}
