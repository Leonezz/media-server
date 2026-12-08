use observability::{LatencyStats, StallStats};
use rtp_session::snapshot::{RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot};
use serde::{Deserialize, Serialize};

use crate::ice::ChecklistSnapshot;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WebRtcExtMapSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mid: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abs_send_time: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_wide_cc: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtp_stream_id: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repaired_rtp_stream_id: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimulcastLayerSnapshot {
    pub rid: String,
    pub paused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssrc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtx_ssrc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    pub bitrate_kbps: f64,
    pub packets_rx: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebRtcSignalingSnapshot {
    pub etag: String,
    pub dtls_setup: String,
    pub transport_cc: bool,
    pub extmap: WebRtcExtMapSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msid_semantic: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub simulcast_rids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_mid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_pt: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_ssrc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_rtx_pt: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_rtx_ssrc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_msid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_fmtp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_mid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_pt: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_ssrc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_msid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_fmtp: Option<String>,
    pub candidate_ips: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IceLiteSnapshot {
    pub mode: String,
    pub role: String,
    pub state: String,
    pub local_ufrag: String,
    pub remote_ufrag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_addr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_transport: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_pair_types: Option<String>,
    pub nominated: bool,
    pub stun_rx: u64,
    pub stun_tx: u64,
    pub auth_fail: u64,
    pub restart_count: u64,
    pub tcp_tx_dropped: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_latency_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consent_age_ms: Option<f64>,
    pub stun_rtt: LatencyStats,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checklist: Option<ChecklistSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum DtlsStageSnapshot {
    New,
    Handshaking,
    Connected {
        profile: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        peer_fingerprint: Option<String>,
        fingerprint_verified: bool,
        handshake_ms: f64,
    },
    Closed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SrtpSnapshot {
    pub profile: String,
    pub rtp_ok: u64,
    pub rtp_auth_fail: u64,
    pub rtcp_ok: u64,
    pub rtcp_auth_fail: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum WebRtcMediaModeSnapshot {
    WhipPublish {
        rx_bitrate_kbps: f64,
        sps_pps_updates: u64,
        twcc_pkts_rx: u64,
        twcc_feedback_tx: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        simulcast_layers: Vec<SimulcastLayerSnapshot>,
        tracks: Vec<RtpInboundTrackSnapshot>,
    },
    WhepPlay {
        tx_bitrate_kbps: f64,
        pipeline_latency: LatencyStats,
        pli_freeze_recovery: LatencyStats,
        delivery_stall: StallStats,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        available_layers: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        active_layer: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        target_layer: Option<String>,
        #[serde(default)]
        layer_switches: u64,
        tracks: Vec<RtpOutboundTrackSnapshot>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebRtcSessionSnapshot {
    pub role: String,
    pub stream_id: String,
    pub signaling: WebRtcSignalingSnapshot,
    pub ice: IceLiteSnapshot,
    pub dtls: DtlsStageSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub srtp: Option<SrtpSnapshot>,
    pub media: WebRtcMediaModeSnapshot,
}
