use std::{sync::atomic::AtomicBool, sync::atomic::Ordering, time::Instant};

use observability::{
    Counter, Introspectable, LatencyStats, LatencyWindow, RateWindow, StallStats, StallTracker,
    StateCell,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpFmp4SessionSnapshot {
    pub stream_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribe_id: Option<String>,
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
    pub delivery_stall: StallStats,
    pub channel_closed_errors: u64,
}

#[derive(Debug)]
pub struct HttpFmp4SessionNode {
    pub stream_id: String,
    pub subscribe_info: StateCell<(String, bool, bool)>,
    pub video_codec: StateCell<String>,
    pub audio_codec: StateCell<String>,
    pub init_sent: AtomicBool,
    pub tx_bytes: RateWindow,
    pub video_frames: Counter,
    pub audio_frames: Counter,
    pub chunks_sent: Counter,
    pub pipeline_latency: LatencyWindow,
    pub delivery_stall: StallTracker,
    pub channel_closed_errors: Counter,
}

impl HttpFmp4SessionNode {
    pub fn new(stream_id: String) -> Self {
        Self {
            stream_id,
            subscribe_info: StateCell::new(),
            video_codec: StateCell::new(),
            audio_codec: StateCell::new(),
            init_sent: AtomicBool::new(false),
            tx_bytes: RateWindow::new(),
            video_frames: Counter::new(),
            audio_frames: Counter::new(),
            chunks_sent: Counter::new(),
            pipeline_latency: LatencyWindow::new(),
            delivery_stall: StallTracker::new(),
            channel_closed_errors: Counter::new(),
        }
    }
}

impl Introspectable for HttpFmp4SessionNode {
    const KIND: &'static str = "httpfmp4_session";
    type Snapshot = HttpFmp4SessionSnapshot;

    fn inspect(&self, now: Instant) -> Self::Snapshot {
        let rate = self.tx_bytes.snapshot(now);
        let (subscribe_id, has_video, has_audio) = self
            .subscribe_info
            .get_cloned()
            .map_or((None, true, true), |(id, hv, ha)| (Some(id), hv, ha));

        HttpFmp4SessionSnapshot {
            stream_id: self.stream_id.clone(),
            subscribe_id,
            has_video,
            has_audio,
            video_codec: self.video_codec.get_cloned(),
            audio_codec: self.audio_codec.get_cloned(),
            init_sent: self.init_sent.load(Ordering::Relaxed),
            tx_bitrate_kbps: rate.kbps(),
            tx_bytes_total: rate.total,
            video_frames: self.video_frames.get(),
            audio_frames: self.audio_frames.get(),
            chunks_sent: self.chunks_sent.get(),
            pipeline_latency: self.pipeline_latency.snapshot(),
            delivery_stall: self.delivery_stall.snapshot(now),
            channel_closed_errors: self.channel_closed_errors.get(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CmafIngestSessionSnapshot {
    pub stream_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    pub rx_bitrate_kbps: f64,
    pub rx_bytes_total: u64,
    pub video_frames: u64,
    pub audio_frames: u64,
}

#[derive(Debug)]
pub struct CmafIngestSessionNode {
    pub stream_id: String,
    pub publish_id: StateCell<String>,
    pub video_codec: StateCell<String>,
    pub audio_codec: StateCell<String>,
    pub rx_bytes: RateWindow,
    pub video_frames: Counter,
    pub audio_frames: Counter,
}

impl CmafIngestSessionNode {
    pub fn new(stream_id: String) -> Self {
        Self {
            stream_id,
            publish_id: StateCell::new(),
            video_codec: StateCell::new(),
            audio_codec: StateCell::new(),
            rx_bytes: RateWindow::new(),
            video_frames: Counter::new(),
            audio_frames: Counter::new(),
        }
    }
}

impl Introspectable for CmafIngestSessionNode {
    const KIND: &'static str = "cmaf_ingest_session";
    type Snapshot = CmafIngestSessionSnapshot;

    fn inspect(&self, now: Instant) -> Self::Snapshot {
        let rate = self.rx_bytes.snapshot(now);
        CmafIngestSessionSnapshot {
            stream_id: self.stream_id.clone(),
            publication_id: self.publish_id.get_cloned(),
            video_codec: self.video_codec.get_cloned(),
            audio_codec: self.audio_codec.get_cloned(),
            rx_bitrate_kbps: rate.kbps(),
            rx_bytes_total: rate.total,
            video_frames: self.video_frames.get(),
            audio_frames: self.audio_frames.get(),
        }
    }
}
