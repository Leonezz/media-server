//! Reusable RFC 3550 / RFC 4585 / RFC 4588 RTX / REMB per-track snapshots shared by WebRTC and RTSP sessions.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RtpInboundTrackSnapshot {
    pub ssrc: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload_type: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    pub clock_rate: u64,
    pub packets_rx: u64,
    pub bytes_rx: u64,
    pub bitrate_kbps: f64,
    pub fraction_lost: f64,
    pub cumulative_lost: i64,
    pub extended_max_seq: u64,
    pub jitter_ms: f64,
    pub rr_tx_count: u64,
    pub sr_rx_count: u64,
    pub nack_tx_count: u64,
    pub pli_tx_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remb_tx_bps: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtx_ssrc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtx_payload_type: Option<u8>,
    #[serde(default)]
    pub rtx_packets_rx: u64,
    #[serde(default)]
    pub rtx_bytes_rx: u64,
    #[serde(default)]
    pub rtx_repaired_pkts: u64,
    #[serde(default)]
    pub rtx_padding_pkts: u64,
    #[serde(default)]
    pub fec_packets_rx: u64,
    #[serde(default)]
    pub fec_bytes_rx: u64,
    #[serde(default)]
    pub fec_repaired_pkts: u64,
    #[serde(default)]
    pub nack_suppressed_by_fec: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RtpOutboundTrackSnapshot {
    pub ssrc: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload_type: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    pub clock_rate: u64,
    pub packets_tx: u64,
    pub bytes_tx: u64,
    pub bitrate_kbps: f64,
    pub history_buffered_pkts: usize,
    pub sr_tx_count: u64,
    pub rr_rx_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_reported_fraction_lost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_reported_cumulative_lost: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<f64>,
    pub nack_rx_count: u64,
    pub retransmitted_pkts: u64,
    pub pli_rx_count: u64,
    pub fir_rx_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtx_ssrc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtx_payload_type: Option<u8>,
    #[serde(default)]
    pub rtx_packets_tx: u64,
    #[serde(default)]
    pub rtx_bytes_tx: u64,
    #[serde(default)]
    pub fec_packets_tx: u64,
    #[serde(default)]
    pub fec_bytes_tx: u64,
}
