use std::{
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use serde::{Deserialize, Serialize};

use observability::{
    Counter, Introspectable, LatencyStats, LatencyWindow, RateWindow, StallStats, StallTracker,
    StateCell,
};
use stream_center::events::{PublicationId, SubscriptionId};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpFmp4SessionSnapshot {
    pub stream_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribe_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication_id: Option<String>,
    pub has_video: bool,
    pub has_audio: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    pub init_sent: bool,
    pub tx_bitrate_kbps: f64,
    pub tx_bytes_total: u64,
    pub video_frames: u64,
    pub audio_frames: u64,
    pub chunks_sent: u64,
    pub pipeline_latency: LatencyStats,
    /// Video progress in this pull-driven mux, available after a video chunk
    /// and a measured DTS interval. This does not measure client playback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_stall: Option<StallStats>,
    pub channel_closed_errors: u64,
}

#[derive(Debug)]
pub(super) struct SubscriptionInfo {
    pub subscribe_id: SubscriptionId,
    pub publication_id: PublicationId,
    pub has_video: bool,
    pub has_audio: bool,
}

#[derive(Debug)]
pub struct HttpFmp4SessionNode {
    pub stream_id: String,
    pub(super) subscribe_info: OnceLock<SubscriptionInfo>,
    pub video_codec: StateCell<String>,
    pub audio_codec: StateCell<String>,
    pub init_sent: AtomicBool,
    pub tx_bytes: RateWindow,
    pub video_frames: Counter,
    pub audio_frames: Counter,
    pub chunks_sent: Counter,
    pub pipeline_latency: LatencyWindow,
    pub(super) video_emitted: AtomicBool,
    pub(super) delivery_stall: StallTracker,
    pub channel_closed_errors: Counter,
}

impl HttpFmp4SessionNode {
    pub fn new(stream_id: String) -> Self {
        Self {
            stream_id,
            subscribe_info: OnceLock::new(),
            video_codec: StateCell::new(),
            audio_codec: StateCell::new(),
            init_sent: AtomicBool::new(false),
            tx_bytes: RateWindow::new(),
            video_frames: Counter::new(),
            audio_frames: Counter::new(),
            chunks_sent: Counter::new(),
            pipeline_latency: LatencyWindow::new(),
            video_emitted: AtomicBool::new(false),
            delivery_stall: StallTracker::default(),
            channel_closed_errors: Counter::new(),
        }
    }
}

impl Introspectable for HttpFmp4SessionNode {
    const KIND: &'static str = "httpfmp4_session";
    type Snapshot = HttpFmp4SessionSnapshot;

    fn inspect(&self, now: Instant) -> Self::Snapshot {
        let rate = self.tx_bytes.snapshot(now);
        let info = self.subscribe_info.get();

        HttpFmp4SessionSnapshot {
            stream_id: self.stream_id.clone(),
            subscribe_id: info.map(|s| s.subscribe_id.to_string()),
            publication_id: info.map(|s| s.publication_id.to_string()),
            has_video: info.is_some_and(|s| s.has_video),
            has_audio: info.is_some_and(|s| s.has_audio),
            video_codec: self.video_codec.get_cloned(),
            audio_codec: self.audio_codec.get_cloned(),
            init_sent: self.init_sent.load(Ordering::Relaxed),
            tx_bitrate_kbps: rate.kbps(),
            tx_bytes_total: rate.total,
            video_frames: self.video_frames.get(),
            audio_frames: self.audio_frames.get(),
            chunks_sent: self.chunks_sent.get(),
            pipeline_latency: self.pipeline_latency.snapshot(),
            delivery_stall: if self.video_emitted.load(Ordering::Relaxed) {
                self.delivery_stall.snapshot_if_started(now)
            } else {
                None
            },
            channel_closed_errors: self.channel_closed_errors.get(),
        }
    }
}
