use std::{collections::BTreeMap, sync::atomic::Ordering, time::Instant};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use observability::{NodeGuard, ObservabilityHub};
use stream_center::{events::SubscriptionId, gop::MediaFrame};
use uuid::Uuid;

use super::models::HttpFlvSessionNode;

/// Per-session domain probe for HTTP-FLV pull sessions.
#[derive(Debug)]
pub struct HttpFlvSessionObs {
    session_id: String,
    stream_key: String,
    guard: Option<NodeGuard<HttpFlvSessionNode>>,
}

impl HttpFlvSessionObs {
    pub fn noop() -> Self {
        Self {
            session_id: Uuid::now_v7().to_string(),
            stream_key: String::new(),
            guard: None,
        }
    }

    pub fn register(hub: &ObservabilityHub, stream_key: String, chunk_size: u32) -> Self {
        let session_id = Uuid::now_v7().to_string();
        let mut labels = BTreeMap::new();
        labels.insert("stream".to_owned(), stream_key.clone());
        labels.insert("role".to_owned(), "play".to_owned());
        let guard = hub.register(
            &session_id,
            labels,
            HttpFlvSessionNode::new(stream_key.clone(), chunk_size),
        );
        Self {
            session_id,
            stream_key,
            guard: Some(guard),
        }
    }

    #[inline]
    pub fn on_request_status(status: axum::http::StatusCode) {
        observability::counter!("yams.httpflv.requests_total", "status" => status.as_str().to_owned()).increment(1);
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
        mod_ex_enabled: bool,
    ) {
        if let Some(ref obs) = self.guard {
            obs.subscribe_info
                .set((subscribe_id.to_string(), has_video, has_audio));
            obs.mod_ex_enabled.store(mod_ex_enabled, Ordering::Relaxed);
        }
        observability::gauge!(
            "yams.sessions.active",
            "protocol" => "httpflv",
            "role" => "play"
        )
        .increment(1.0);
        let stream_ref = if self.stream_key.is_empty() {
            stream_key
        } else {
            &self.stream_key
        };
        observability::obs_event!(
            info,
            node = %self.session_id,
            stream = %stream_ref,
            domain = "httpflv",
            kind = "httpflv.connected",
            subscribe_id = %subscribe_id,
        );
    }

    #[inline]
    pub fn on_frame_observed(&self, frame: &MediaFrame) {
        if let Some(ref obs) = self.guard {
            match frame {
                MediaFrame::VideoConfig { config, .. } => {
                    let c: VideoCodecCommon = config.as_ref().into();
                    obs.video_codec.set(c.get_codec_name().to_owned());
                    if c != VideoCodecCommon::AVC {
                        obs.enhanced_flv.store(true, Ordering::Relaxed);
                    }
                }
                MediaFrame::Video { frame_info, .. } => {
                    let c = frame_info.codec_id;
                    if obs.video_codec.get_cloned().is_none() {
                        obs.video_codec.set(c.get_codec_name().to_owned());
                    }
                    if c != VideoCodecCommon::AVC {
                        obs.enhanced_flv.store(true, Ordering::Relaxed);
                    }
                }
                MediaFrame::AudioConfig { config, .. } => {
                    let c: AudioCodecCommon = config.as_ref().into();
                    obs.audio_codec.set(c.get_codec_name().to_owned());
                    if c == AudioCodecCommon::OPUS {
                        obs.enhanced_flv.store(true, Ordering::Relaxed);
                    }
                }
                MediaFrame::Audio { frame_info, .. } => {
                    let c = frame_info.codec_id;
                    if obs.audio_codec.get_cloned().is_none() {
                        obs.audio_codec.set(c.get_codec_name().to_owned());
                    }
                    if c == AudioCodecCommon::OPUS {
                        obs.enhanced_flv.store(true, Ordering::Relaxed);
                    }
                }
                MediaFrame::Metadata { .. } => {}
            }
        }
    }

    #[inline]
    pub fn on_tag_written(
        &self,
        is_video_seq: bool,
        is_audio_seq: bool,
        is_video: bool,
        is_audio: bool,
    ) {
        if let Some(ref obs) = self.guard {
            if is_video_seq {
                obs.video_sh_sent.store(true, Ordering::Relaxed);
            }
            if is_audio_seq {
                obs.audio_sh_sent.store(true, Ordering::Relaxed);
            }
            if is_video {
                obs.video_tags.inc();
            } else if is_audio {
                obs.audio_tags.inc();
            } else {
                obs.script_tags.inc();
            }
        }
    }

    #[inline]
    pub fn inspect_frame_meta(
        frame: &MediaFrame,
    ) -> (Option<Instant>, bool, bool, bool, bool, bool) {
        let ingested_at = frame.ingested_at();
        let is_video_seq = matches!(frame, MediaFrame::VideoConfig { .. });
        let is_audio_seq = matches!(frame, MediaFrame::AudioConfig { .. });
        let is_video = frame.is_video();
        let is_audio = frame.is_audio();
        let is_coded_video = is_video && !frame.is_sequence_header();
        (
            ingested_at,
            is_video_seq,
            is_audio_seq,
            is_video,
            is_audio,
            is_coded_video,
        )
    }

    #[inline]
    pub fn on_channel_closed(&self) {
        if let Some(ref obs) = self.guard {
            obs.channel_closed_errors.inc();
        }
    }

    #[inline]
    pub fn on_chunk_flushed(
        &self,
        chunk_len: u64,
        ingested_at: Option<Instant>,
        is_coded_video: bool,
    ) {
        self.on_chunk_flushed_at(Instant::now(), chunk_len, ingested_at, is_coded_video);
    }

    #[inline]
    pub fn on_chunk_flushed_at(
        &self,
        now: Instant,
        chunk_len: u64,
        ingested_at: Option<Instant>,
        is_coded_video: bool,
    ) {
        if let Some(ref obs) = self.guard {
            obs.tx_bytes.add_at(chunk_len, now);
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
    pub fn on_trailing_bytes_flushed(&self, chunk_len: u64) {
        self.on_trailing_bytes_flushed_at(Instant::now(), chunk_len);
    }

    #[inline]
    pub fn on_trailing_bytes_flushed_at(&self, now: Instant, chunk_len: u64) {
        if let Some(ref obs) = self.guard {
            obs.tx_bytes.add_at(chunk_len, now);
        }
    }

    pub fn close(&mut self, stream_key: &str, reason: &str) {
        observability::gauge!(
            "yams.sessions.active",
            "protocol" => "httpflv",
            "role" => "play"
        )
        .decrement(1.0);
        let stream_ref = if self.stream_key.is_empty() {
            stream_key
        } else {
            &self.stream_key
        };
        observability::obs_event!(
            info,
            node = %self.session_id,
            stream = %stream_ref,
            domain = "httpflv",
            kind = "httpflv.disconnected",
            reason = reason,
        );
        if let Some(guard) = self.guard.take() {
            guard.close_with(reason);
        }
    }
}
