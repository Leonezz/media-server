use observability::{LatencyStats, StallStats};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RtmpHandshakeSnapshot {
    pub completed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handshake_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtmpChunkSnapshot {
    pub in_chunk_size: u32,
    pub out_chunk_size: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_ack_size: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_bandwidth: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtmpConnectSnapshot {
    pub app: String,
    pub object_encoding: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub four_cc_list: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum RtmpModeRole {
    Idle,
    Publish {
        stream_id: String,
    },
    Play {
        stream_id: String,
        subscribe_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RtmpModeSnapshot {
    Idle,
    Publish {
        stream_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        video_codec: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        audio_codec: Option<String>,
        #[serde(default)]
        enhanced_flv: bool,
        video_sh_rx: u64,
        audio_sh_rx: u64,
        metadata_rx: u64,
        video_fps_rx: f64,
        audio_fps_rx: f64,
    },
    Play {
        stream_id: String,
        subscribe_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        video_codec: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        audio_codec: Option<String>,
        #[serde(default)]
        enhanced_flv: bool,
        video_fps_tx: f64,
        audio_fps_tx: f64,
        pipeline_latency: LatencyStats,
        #[serde(skip_serializing_if = "Option::is_none")]
        delivery_stall: Option<StallStats>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtmpSessionSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_addr: Option<String>,
    pub handshake: RtmpHandshakeSnapshot,
    pub chunk: RtmpChunkSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect: Option<RtmpConnectSnapshot>,
    pub io_rx_kbps: f64,
    pub io_tx_kbps: f64,
    pub mode: RtmpModeSnapshot,
}
