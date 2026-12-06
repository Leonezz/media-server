use observability::{LatencyStats, StallStats};
use serde::{Deserialize, Serialize};

use crate::engine::underlay_engine::MoqUnderlayKind;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoqSessionRole {
    #[default]
    Connecting,
    Publish,
    Play,
    Bidirectional,
}

impl MoqSessionRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Publish => "publish",
            Self::Play => "play",
            Self::Bidirectional => "bidirectional",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoqTransportSnapshot {
    pub underlay: MoqUnderlayKind,
    pub alpn: String,
    pub negotiated_version: String,
    pub peer_addr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_implementation: Option<String>,
    pub rtt_ms: f64,
    pub cwnd_bytes: u64,
    pub lost_packets: u64,
    pub sent_packets: u64,
    pub congestion_events: u64,
    pub udp_rx_bytes: u64,
    pub udp_tx_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MoqControlSnapshot {
    pub setup_completed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup_ms: Option<f64>,
    pub requests_rx: u64,
    pub requests_tx: u64,
    pub active_subscriptions: usize,
    pub active_publications: usize,
    pub announced_namespaces: Vec<String>,
    pub groups_reset_dropped: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoqTrackSnapshot {
    pub name: String,
    pub direction: String,
    pub alias: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    pub groups_total: u64,
    pub objects_total: u64,
    pub bytes_total: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoqSessionSnapshot {
    pub role: MoqSessionRole,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    pub transport: MoqTransportSnapshot,
    pub control: MoqControlSnapshot,
    pub bitrate_kbps: f64,
    pub pipeline_latency: LatencyStats,
    pub delivery_stall: StallStats,
    pub tracks: Vec<MoqTrackSnapshot>,
}
