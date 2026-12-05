//! HTTP-FLV pull session runtime introspection (`HttpFlvSessionNode`, `KIND = "httpflv_session"`).

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use observability::{
    Counter, Introspectable, LatencyStats, LatencyWindow, NodeGuard, ObservabilityHub, RateWindow,
    StallStats, StallTracker, StateCell,
};
use serde::{Deserialize, Serialize};
use stream_center::gop::MediaFrame;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpFlvSessionSnapshot {
    pub stream_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribe_id: Option<String>,
    pub chunk_size: u32,
    pub has_video: bool,
    pub has_audio: bool,
    pub video_sh_sent: bool,
    pub audio_sh_sent: bool,
    pub tx_bitrate_kbps: f64,
    pub tx_bytes_total: u64,
    pub video_tags: u64,
    pub audio_tags: u64,
    pub script_tags: u64,
    pub pipeline_latency: LatencyStats,
    pub delivery_stall: StallStats,
    pub channel_closed_errors: u64,
}

#[derive(Debug)]
pub struct HttpFlvSessionNode {
    pub stream_id: String,
    pub chunk_size: u32,
    pub subscribe_info: StateCell<(String, bool, bool)>,
    pub video_sh_sent: AtomicBool,
    pub audio_sh_sent: AtomicBool,
    pub tx_bytes: RateWindow,
    pub video_tags: Counter,
    pub audio_tags: Counter,
    pub script_tags: Counter,
    pub pipeline_latency: LatencyWindow,
    pub delivery_stall: StallTracker,
    pub channel_closed_errors: Counter,
}

impl HttpFlvSessionNode {
    pub fn new(stream_id: String, chunk_size: u32) -> Self {
        Self {
            stream_id,
            chunk_size,
            subscribe_info: StateCell::new(),
            video_sh_sent: AtomicBool::new(false),
            audio_sh_sent: AtomicBool::new(false),
            tx_bytes: RateWindow::new(),
            video_tags: Counter::new(),
            audio_tags: Counter::new(),
            script_tags: Counter::new(),
            pipeline_latency: LatencyWindow::new(),
            delivery_stall: StallTracker::new(),
            channel_closed_errors: Counter::new(),
        }
    }
}

impl Introspectable for HttpFlvSessionNode {
    const KIND: &'static str = "httpflv_session";
    type Snapshot = HttpFlvSessionSnapshot;

    fn inspect(&self, now: Instant) -> Self::Snapshot {
        let rate = self.tx_bytes.snapshot(now);
        let (subscribe_id, has_video, has_audio) = self
            .subscribe_info
            .get_cloned()
            .map_or((None, true, true), |(id, hv, ha)| (Some(id), hv, ha));

        HttpFlvSessionSnapshot {
            stream_id: self.stream_id.clone(),
            subscribe_id,
            chunk_size: self.chunk_size,
            has_video,
            has_audio,
            video_sh_sent: self.video_sh_sent.load(Ordering::Relaxed),
            audio_sh_sent: self.audio_sh_sent.load(Ordering::Relaxed),
            tx_bitrate_kbps: rate.kbps(),
            tx_bytes_total: rate.total,
            video_tags: self.video_tags.get(),
            audio_tags: self.audio_tags.get(),
            script_tags: self.script_tags.get(),
            pipeline_latency: self.pipeline_latency.snapshot(),
            delivery_stall: self.delivery_stall.snapshot(now),
            channel_closed_errors: self.channel_closed_errors.get(),
        }
    }
}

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
    pub fn on_request_status(status: &'static str) {
        observability::counter!("yams.httpflv.requests_total", "status" => status).increment(1);
    }

    #[inline]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn on_connected(
        &self,
        stream_key: &str,
        subscribe_id: Uuid,
        has_video: bool,
        has_audio: bool,
    ) {
        if let Some(ref obs) = self.guard {
            obs.subscribe_info
                .set((subscribe_id.to_string(), has_video, has_audio));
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
        if let Some(ref obs) = self.guard {
            let now = Instant::now();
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
        if let Some(ref obs) = self.guard {
            obs.tx_bytes.add(chunk_len);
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
