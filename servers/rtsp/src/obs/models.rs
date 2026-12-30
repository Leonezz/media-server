use observability::{LatencyStats, StallStats};
use rtp_session::snapshot::{RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot};
use rtsp_formats::header::transport::TransportHeader;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RtspStandardState {
    Init,
    Ready,
    Playing,
    Recording,
    Closed,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RtspMethodCountersSnapshot {
    pub options: u64,
    pub describe: u64,
    pub announce: u64,
    pub setup: u64,
    pub play: u64,
    pub record: u64,
    pub teardown: u64,
    pub errors: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum RtspTrackTransportSnapshot {
    Udp {
        #[serde(skip_serializing_if = "Option::is_none")]
        client_rtp_port: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        client_rtcp_port: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        server_rtp_port: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        server_rtcp_port: Option<u16>,
    },
    TcpInterleaved {
        rtp_channel: u8,
        rtcp_channel: u8,
    },
}

impl RtspTrackTransportSnapshot {
    pub fn from_transport_header(th: &TransportHeader) -> Self {
        if th.profile.is_some_and(|p| p.is_tcp()) || th.interleaved.is_some() {
            let (rtp_channel, rtcp_channel) = th.interleaved.unwrap_or((0, 1));
            Self::TcpInterleaved {
                rtp_channel,
                rtcp_channel,
            }
        } else {
            Self::Udp {
                client_rtp_port: th.client_port.map(|ports| ports.rtp()),
                client_rtcp_port: th.client_port.and_then(|ports| ports.rtcp(th.rtcp_mux)),
                server_rtp_port: th.server_port.map(|ports| ports.rtp()),
                server_rtcp_port: th.server_port.and_then(|ports| ports.rtcp(th.rtcp_mux)),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RtspUdpDropReason {
    QueueExpired,
    SendTimeout,
    Short,
    Failed,
}

impl RtspUdpDropReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QueueExpired => "queue_expired",
            Self::SendTimeout => "send_timeout",
            Self::Short => "short",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtspUdpDropSample {
    pub reason: RtspUdpDropReason,
    pub track_index: usize,
    pub is_rtcp: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssrc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sequence_number: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtp_timestamp: Option<u32>,
    pub queue_age_ms: u64,
    pub queue_depth: usize,
    pub enqueued_depth: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtspUdpDropStats {
    pub queue_expired: u64,
    pub send_timeout: u64,
    pub short: u64,
    pub failed: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_drop: Option<RtspUdpDropSample>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "direction", rename_all = "snake_case")]
pub enum RtspTrackDirectionSnapshot {
    Record {
        #[serde(skip_serializing_if = "Option::is_none")]
        rtp: Option<RtpInboundTrackSnapshot>,
        inband_config_updates: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        udp_drops: Option<RtspUdpDropStats>,
    },
    Play {
        #[serde(skip_serializing_if = "Option::is_none")]
        rtp: Option<RtpOutboundTrackSnapshot>,
        pipeline_latency: LatencyStats,
        #[serde(skip_serializing_if = "Option::is_none")]
        delivery_stall: Option<StallStats>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        udp_drops: Option<RtspUdpDropStats>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtspTrackSnapshot {
    pub media_type: String,
    pub codec: String,
    pub payload_type: u8,
    pub transport: RtspTrackTransportSnapshot,
    pub media: RtspTrackDirectionSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtspSessionSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtsp_session_id: Option<String>,
    pub peer_addr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    pub state: RtspStandardState,
    pub methods: RtspMethodCountersSnapshot,
    pub tracks: Vec<RtspTrackSnapshot>,
}
