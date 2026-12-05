//! WebRTC WHIP/WHEP runtime introspection model (`WebRtcSessionNode`, `KIND = "webrtc_session"`),
//! covering Signaling (RFC 9725 / WHEP), ICE-Lite (RFC 8445), DTLS-SRTP (RFC 5764 / 8122),
//! SRTP/SRTCP (RFC 3711 / 7714), and directional RTP/RTCP track telemetry.

use std::time::Instant;

use observability::{
    Counter, Introspectable, LatencyStats, LatencyWindow, RateWindow, StallStats, StallTracker,
    StateCell, ThrottledCell,
};
use rtp_session::snapshot::{RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot};
use serde::{Deserialize, Serialize};

use crate::negotiate::{NegotiatedSession, SessionRole};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebRtcSignalingSnapshot {
    pub etag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_mid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_pt: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_ssrc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_mid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_pt: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_ssrc: Option<u32>,
    pub candidate_ips: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IceLiteSnapshot {
    pub local_ufrag: String,
    pub remote_ufrag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_addr: Option<String>,
    pub stun_rx: u64,
    pub stun_tx: u64,
    pub auth_fail: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_latency_ms: Option<f64>,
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
        tracks: Vec<RtpInboundTrackSnapshot>,
    },
    WhepPlay {
        tx_bitrate_kbps: f64,
        pipeline_latency: LatencyStats,
        pli_freeze_recovery: LatencyStats,
        delivery_stall: StallStats,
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

#[derive(Debug)]
pub struct WebRtcSessionNode {
    pub role: SessionRole,
    pub stream_id: String,
    pub signaling: WebRtcSignalingSnapshot,
    pub local_ufrag: String,
    pub remote_ufrag: String,

    pub stun_rx: Counter,
    pub stun_tx: Counter,
    pub stun_auth_fail: Counter,
    pub ice_peer: StateCell<(String, f64)>,

    pub dtls: StateCell<DtlsStageSnapshot>,
    pub srtp_profile: StateCell<String>,
    pub srtp_rtp_ok: Counter,
    pub srtp_rtp_fail: Counter,
    pub srtp_rtcp_ok: Counter,
    pub srtp_rtcp_fail: Counter,

    pub bytes_rate: RateWindow,
    pub sps_pps_updates: Counter,
    pub pipeline_latency: LatencyWindow,
    pub pli_freeze_recovery: LatencyWindow,
    pub delivery_stall: StallTracker,
    pub inbound_tracks: ThrottledCell<Vec<RtpInboundTrackSnapshot>>,
    pub outbound_tracks: ThrottledCell<Vec<RtpOutboundTrackSnapshot>>,
}

impl WebRtcSessionNode {
    pub fn new(
        stream_id: String,
        local_ufrag: String,
        negotiated: &NegotiatedSession,
        candidate_ips: Vec<String>,
    ) -> Self {
        let signaling = WebRtcSignalingSnapshot {
            etag: local_ufrag.clone(),
            video_mid: negotiated.video.as_ref().map(|v| v.mid.clone()),
            video_pt: negotiated.video.as_ref().map(|v| v.payload_type),
            video_ssrc: negotiated.video.as_ref().map(|v| v.ssrc),
            audio_mid: negotiated.audio.as_ref().map(|a| a.mid.clone()),
            audio_pt: negotiated.audio.as_ref().map(|a| a.payload_type),
            audio_ssrc: negotiated.audio.as_ref().map(|a| a.ssrc),
            candidate_ips,
        };
        Self {
            role: negotiated.role,
            stream_id,
            signaling,
            local_ufrag,
            remote_ufrag: negotiated.remote_ufrag.clone(),
            stun_rx: Counter::new(),
            stun_tx: Counter::new(),
            stun_auth_fail: Counter::new(),
            ice_peer: StateCell::new(),
            dtls: StateCell::with_initial(DtlsStageSnapshot::New),
            srtp_profile: StateCell::new(),
            srtp_rtp_ok: Counter::new(),
            srtp_rtp_fail: Counter::new(),
            srtp_rtcp_ok: Counter::new(),
            srtp_rtcp_fail: Counter::new(),
            bytes_rate: RateWindow::new(),
            sps_pps_updates: Counter::new(),
            pipeline_latency: LatencyWindow::new(),
            pli_freeze_recovery: LatencyWindow::new(),
            delivery_stall: StallTracker::new(),
            inbound_tracks: ThrottledCell::new(),
            outbound_tracks: ThrottledCell::new(),
        }
    }

    pub fn role_label(role: SessionRole) -> &'static str {
        match role {
            SessionRole::WhipPublish => "whip_publish",
            SessionRole::WhepPlay => "whep_play",
        }
    }
}

impl Introspectable for WebRtcSessionNode {
    const KIND: &'static str = "webrtc_session";
    type Snapshot = WebRtcSessionSnapshot;

    fn inspect(&self, now: Instant) -> Self::Snapshot {
        let peer_info = self.ice_peer.get_cloned();
        let ice = IceLiteSnapshot {
            local_ufrag: self.local_ufrag.clone(),
            remote_ufrag: self.remote_ufrag.clone(),
            peer_addr: peer_info.as_ref().map(|(addr, _)| addr.clone()),
            stun_rx: self.stun_rx.get(),
            stun_tx: self.stun_tx.get(),
            auth_fail: self.stun_auth_fail.get(),
            bind_latency_ms: peer_info.map(|(_, ms)| ms),
        };

        let dtls = self.dtls.get_cloned().unwrap_or(DtlsStageSnapshot::New);
        let srtp = self.srtp_profile.get_cloned().map(|profile| SrtpSnapshot {
            profile,
            rtp_ok: self.srtp_rtp_ok.get(),
            rtp_auth_fail: self.srtp_rtp_fail.get(),
            rtcp_ok: self.srtp_rtcp_ok.get(),
            rtcp_auth_fail: self.srtp_rtcp_fail.get(),
        });

        let rate_kbps = self.bytes_rate.snapshot(now).kbps();
        let media = match self.role {
            SessionRole::WhipPublish => WebRtcMediaModeSnapshot::WhipPublish {
                rx_bitrate_kbps: rate_kbps,
                sps_pps_updates: self.sps_pps_updates.get(),
                tracks: self.inbound_tracks.get_cloned().unwrap_or_default(),
            },
            SessionRole::WhepPlay => WebRtcMediaModeSnapshot::WhepPlay {
                tx_bitrate_kbps: rate_kbps,
                pipeline_latency: self.pipeline_latency.snapshot(),
                pli_freeze_recovery: self.pli_freeze_recovery.snapshot(),
                delivery_stall: self.delivery_stall.snapshot(now),
                tracks: self.outbound_tracks.get_cloned().unwrap_or_default(),
            },
        };

        WebRtcSessionSnapshot {
            role: Self::role_label(self.role).to_owned(),
            stream_id: self.stream_id.clone(),
            signaling: self.signaling.clone(),
            ice,
            dtls,
            srtp,
            media,
        }
    }
}
