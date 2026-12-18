use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use observability::{
    Counter, Introspectable, LatencyStats, LatencyWindow, RateWindow, StallStats, StallTracker,
    StateCell,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpFlvSessionSnapshot {
    pub stream_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribe_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication_id: Option<String>,
    pub chunk_size: u32,
    pub has_video: bool,
    pub has_audio: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    #[serde(default)]
    pub enhanced_flv: bool,
    #[serde(default)]
    pub mod_ex_enabled: bool,
    pub video_sh_sent: bool,
    pub audio_sh_sent: bool,
    pub tx_bitrate_kbps: f64,
    pub tx_bytes_total: u64,
    pub video_tags: u64,
    pub audio_tags: u64,
    pub script_tags: u64,
    pub pipeline_latency: LatencyStats,
    /// Video progress at the mux, available after a measured coded-video interval.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_stall: Option<StallStats>,
    pub channel_closed_errors: u64,
}

#[derive(Debug)]
pub struct HttpFlvSessionNode {
    pub stream_id: String,
    pub chunk_size: u32,
    pub subscribe_info: StateCell<(String, String, bool, bool)>,
    pub video_codec: StateCell<String>,
    pub audio_codec: StateCell<String>,
    pub enhanced_flv: AtomicBool,
    pub mod_ex_enabled: AtomicBool,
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
            video_codec: StateCell::new(),
            audio_codec: StateCell::new(),
            enhanced_flv: AtomicBool::new(false),
            mod_ex_enabled: AtomicBool::new(false),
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
        let (subscribe_id, publication_id, has_video, has_audio) = self
            .subscribe_info
            .get_cloned()
            .map_or((None, None, false, false), |(id, pub_id, hv, ha)| {
                (Some(id), Some(pub_id), hv, ha)
            });

        HttpFlvSessionSnapshot {
            stream_id: self.stream_id.clone(),
            subscribe_id,
            publication_id,
            chunk_size: self.chunk_size,
            has_video,
            has_audio,
            video_codec: self.video_codec.get_cloned(),
            audio_codec: self.audio_codec.get_cloned(),
            enhanced_flv: self.enhanced_flv.load(Ordering::Relaxed),
            mod_ex_enabled: self.mod_ex_enabled.load(Ordering::Relaxed),
            video_sh_sent: self.video_sh_sent.load(Ordering::Relaxed),
            audio_sh_sent: self.audio_sh_sent.load(Ordering::Relaxed),
            tx_bitrate_kbps: rate.kbps(),
            tx_bytes_total: rate.total,
            video_tags: self.video_tags.get(),
            audio_tags: self.audio_tags.get(),
            script_tags: self.script_tags.get(),
            pipeline_latency: self.pipeline_latency.snapshot(),
            delivery_stall: self.delivery_stall.snapshot_if_started(now),
            channel_closed_errors: self.channel_closed_errors.get(),
        }
    }
}
