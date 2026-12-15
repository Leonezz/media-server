use std::{collections::BTreeMap, time::Instant};

use uuid::Uuid;

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use observability::{NodeGuard, ObservabilityHub};
use stream_center::{events::PublicationKey, gop::MediaFrame};

use super::models::CmafIngestSessionNode;

#[derive(Debug, Clone, Copy)]
pub(crate) enum PublishedFrameMeta {
    VideoConfig(VideoCodecCommon),
    VideoSample(VideoCodecCommon),
    AudioConfig(AudioCodecCommon),
    AudioSample(AudioCodecCommon),
    Other,
}

impl PublishedFrameMeta {
    #[inline]
    pub(crate) fn from_frame(frame: &MediaFrame) -> Self {
        match frame {
            MediaFrame::VideoConfig { config, .. } => Self::VideoConfig(config.as_ref().into()),
            MediaFrame::Video { frame_info, .. } => Self::VideoSample(frame_info.codec_id),
            MediaFrame::AudioConfig { config, .. } => Self::AudioConfig(config.as_ref().into()),
            MediaFrame::Audio { frame_info, .. } => Self::AudioSample(frame_info.codec_id),
            MediaFrame::Metadata { .. } => Self::Other,
        }
    }
}

/// Per-session domain probe for CMAF HTTP ingest push sessions.
#[derive(Debug)]
pub struct CmafIngestSessionObs {
    session_id: String,
    stream_key: String,
    guard: Option<NodeGuard<CmafIngestSessionNode>>,
}

impl CmafIngestSessionObs {
    pub fn noop() -> Self {
        Self {
            session_id: Uuid::now_v7().to_string(),
            stream_key: String::new(),
            guard: None,
        }
    }

    pub fn register(hub: &ObservabilityHub, stream_key: String) -> Self {
        if !hub.is_active() {
            return Self::noop();
        }
        let session_id = Uuid::now_v7().to_string();
        let mut labels = BTreeMap::new();
        labels.insert("stream".to_owned(), stream_key.clone());
        labels.insert("role".to_owned(), "publish".to_owned());
        let guard = hub.register(
            &session_id,
            labels,
            CmafIngestSessionNode::new(stream_key.clone()),
        );
        Self {
            session_id,
            stream_key,
            guard: Some(guard),
        }
    }

    #[inline]
    pub fn on_request_status(hub: &ObservabilityHub, status: axum::http::StatusCode) {
        if !hub.is_active() {
            return;
        }
        observability::counter!(
            "yams.cmaf_ingest.requests_total",
            "status" => status.as_str().to_owned()
        )
        .increment(1);
    }

    #[inline]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn on_connected(&self, stream_key: &str, key: &PublicationKey) {
        if let Some(ref obs) = self.guard {
            obs.publish_id.set(key.id.to_string());
            obs.activate("cmaf", "publish", "cmaf.disconnected", Some(stream_key));
        }
        let stream_ref = if self.stream_key.is_empty() {
            stream_key
        } else {
            &self.stream_key
        };
        observability::obs_event!(
            self.guard
                .as_ref()
                .map(NodeGuard::events)
                .unwrap_or_default(),
            Info,
            "cmaf",
            "cmaf.connected",
            node = (self.session_id).to_string(),
            stream = (stream_ref).to_string(),
            publication_id = (key.id).to_string(),
        );
    }

    #[inline]
    pub fn on_bytes_received(&self, bytes: u64) {
        if let Some(ref obs) = self.guard {
            obs.rx_bytes.add_at(bytes, Instant::now());
        }
    }

    #[inline]
    pub fn on_frame_published(&self, frame: &MediaFrame) {
        self.on_frame_published_meta(PublishedFrameMeta::from_frame(frame));
    }

    #[inline]
    pub(crate) fn on_frame_published_meta(&self, meta: PublishedFrameMeta) {
        if let Some(ref obs) = self.guard {
            match meta {
                PublishedFrameMeta::VideoConfig(c) => {
                    obs.video_codec.set(c.get_codec_name().to_owned());
                }
                PublishedFrameMeta::VideoSample(c) => {
                    obs.video_frames.inc();
                    if obs.video_codec.get_cloned().is_none() {
                        obs.video_codec.set(c.get_codec_name().to_owned());
                    }
                }
                PublishedFrameMeta::AudioConfig(c) => {
                    obs.audio_codec.set(c.get_codec_name().to_owned());
                }
                PublishedFrameMeta::AudioSample(c) => {
                    obs.audio_frames.inc();
                    if obs.audio_codec.get_cloned().is_none() {
                        obs.audio_codec.set(c.get_codec_name().to_owned());
                    }
                }
                PublishedFrameMeta::Other => {}
            }
        }
    }

    pub fn close(&mut self, _stream_key: &str, reason: &str) {
        if let Some(guard) = self.guard.take() {
            guard.close_with(reason);
        }
    }
}
