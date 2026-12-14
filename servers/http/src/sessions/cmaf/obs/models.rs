use std::time::Instant;

use observability::{Counter, Introspectable, RateWindow, StateCell};
use serde::{Deserialize, Serialize};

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
