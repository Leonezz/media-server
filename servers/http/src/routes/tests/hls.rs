use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    body::{Body, Bytes, to_bytes},
    extract::ConnectInfo,
    http::{Method, StatusCode, header},
};
use tokio::sync::Notify;
use tower::ServiceExt;

use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
};
use mp4_adapter::{
    cmaf::CmafSegmenterConfig,
    live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine},
};
use observability::ObservabilityHub;
use server_utils::auth::{
    AccessPolicy, Action, AdmissionService, Approval, AuthCredential, AuthError, AuthFuture,
    AuthProtocol, AuthRequest, Authenticator, Decision, Identity, PlayIntent, PolicyInput,
    RequestMeta, authorize,
};
use stream_center::{
    events::{PublishRequest, StreamTrackIds},
    gop::MediaFrame,
    stream_source::PublishProtocol,
};
use stream_types::{
    PlaybackOptions, PublicAttributes, ReplayPolicy, StreamIdentifier, TrackSelection,
};

use crate::sessions::cmaf_packager::{CmafPackagerConfig, CmafPackagerManager};

use super::{
    Policy, cmaf_app, cmaf_router, extract_hls_instance_prefix, inspect_fmp4_fragments, request,
    spawn_center, vp8_sample,
};

mod access;
mod lifecycle;
mod low_latency;
mod retention;
mod segmentation;
mod simulcast;
mod transport;
