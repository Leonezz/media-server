use std::{collections::BTreeMap, sync::atomic::Ordering, time::Instant};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use observability::{NodeGuard, ObservabilityHub};
use stream_center::{
    events::{PublicationKey, SubscriptionId},
    gop::MediaFrame,
};
use uuid::Uuid;

use super::models::{CmafIngestSessionNode, HttpFmp4SessionNode};

/// Per-session domain probe for HTTP-fMP4 pull sessions.
#[derive(Debug)]
pub struct HttpFmp4SessionObs {
    session_id: String,
    stream_key: String,
    guard: Option<NodeGuard<HttpFmp4SessionNode>>,
}

impl HttpFmp4SessionObs {
    pub fn noop() -> Self {
        Self {
            session_id: Uuid::now_v7().to_string(),
            stream_key: String::new(),
            guard: None,
        }
    }

    pub fn register(hub: &ObservabilityHub, stream_key: String) -> Self {
        let session_id = Uuid::now_v7().to_string();
        let mut labels = BTreeMap::new();
        labels.insert("stream".to_owned(), stream_key.clone());
        labels.insert("role".to_owned(), "play".to_owned());
        let guard = hub.register(
            &session_id,
            labels,
            HttpFmp4SessionNode::new(stream_key.clone()),
        );
        Self {
            session_id,
            stream_key,
            guard: Some(guard),
        }
    }

    #[inline]
    pub fn on_request_status(status: axum::http::StatusCode) {
        observability::counter!(
            "yams.httpfmp4.requests_total",
            "status" => status.as_str().to_owned()
        )
        .increment(1);
    }

    #[inline]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn on_connected(
        &self,
        stream_key: &str,
        subscribe_id: SubscriptionId,
        has_video: bool,
        has_audio: bool,
    ) {
        if let Some(ref obs) = self.guard {
            obs.subscribe_info
                .set((subscribe_id.to_string(), has_video, has_audio));
            obs.activate(
                "httpfmp4",
                "play",
                "httpfmp4.disconnected",
                Some(stream_key),
            );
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
            "httpfmp4",
            "httpfmp4.connected",
            node = (self.session_id).to_string(),
            stream = (stream_ref).to_string(),
            subscribe_id = (subscribe_id).to_string(),
        );
    }

    #[inline]
    pub fn on_frame_observed(&self, frame: &MediaFrame) {
        if let Some(ref obs) = self.guard {
            match frame {
                MediaFrame::VideoConfig { config, .. } => {
                    let c: VideoCodecCommon = config.as_ref().into();
                    obs.video_codec.set(c.get_codec_name().to_owned());
                }
                MediaFrame::Video { frame_info, .. } => {
                    obs.video_frames.inc();
                    if obs.video_codec.get_cloned().is_none() {
                        obs.video_codec
                            .set(frame_info.codec_id.get_codec_name().to_owned());
                    }
                }
                MediaFrame::AudioConfig { config, .. } => {
                    let c: AudioCodecCommon = config.as_ref().into();
                    obs.audio_codec.set(c.get_codec_name().to_owned());
                }
                MediaFrame::Audio { frame_info, .. } => {
                    obs.audio_frames.inc();
                    if obs.audio_codec.get_cloned().is_none() {
                        obs.audio_codec
                            .set(frame_info.codec_id.get_codec_name().to_owned());
                    }
                }
                MediaFrame::Metadata { .. } => {}
            }
        }
    }

    #[inline]
    pub fn on_chunk_flushed(
        &self,
        chunk_len: u64,
        init_emitted: bool,
        ingested_at: Option<Instant>,
        is_coded_video: bool,
    ) {
        if let Some(ref obs) = self.guard {
            let now = Instant::now();
            if init_emitted {
                obs.init_sent.store(true, Ordering::Relaxed);
            }
            obs.chunks_sent.inc();
            obs.tx_bytes.add_at(chunk_len, now);
            observability::counter!("yams_transport_bytes_written_total", "protocol" => "httpfmp4")
                .increment(chunk_len);
            if let Some(t0) = ingested_at {
                obs.pipeline_latency
                    .record(now.saturating_duration_since(t0));
            }
            if is_coded_video {
                obs.delivery_stall.beat_at(now, 250);
            }
        }
    }

    #[inline]
    pub fn on_channel_closed(&self) {
        if let Some(ref obs) = self.guard {
            obs.channel_closed_errors.inc();
        }
    }

    pub fn close(&mut self, _stream_key: &str, reason: &str) {
        if let Some(guard) = self.guard.take() {
            guard.close_with(reason);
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
    pub fn on_request_status(status: axum::http::StatusCode) {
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
        if let Some(ref obs) = self.guard {
            match frame {
                MediaFrame::VideoConfig { config, .. } => {
                    let c: VideoCodecCommon = config.as_ref().into();
                    obs.video_codec.set(c.get_codec_name().to_owned());
                }
                MediaFrame::Video { frame_info, .. } => {
                    obs.video_frames.inc();
                    if obs.video_codec.get_cloned().is_none() {
                        obs.video_codec
                            .set(frame_info.codec_id.get_codec_name().to_owned());
                    }
                }
                MediaFrame::AudioConfig { config, .. } => {
                    let c: AudioCodecCommon = config.as_ref().into();
                    obs.audio_codec.set(c.get_codec_name().to_owned());
                }
                MediaFrame::Audio { frame_info, .. } => {
                    obs.audio_frames.inc();
                    if obs.audio_codec.get_cloned().is_none() {
                        obs.audio_codec
                            .set(frame_info.codec_id.get_codec_name().to_owned());
                    }
                }
                MediaFrame::Metadata { .. } => {}
            }
        }
    }

    pub fn close(&mut self, _stream_key: &str, reason: &str) {
        if let Some(guard) = self.guard.take() {
            guard.close_with(reason);
        }
    }
}
