use std::time::Instant;

use observability::{
    Counter, Introspectable, LatencyWindow, RateWindow, StallTracker, StateCell, ThrottledCell,
};
use rtp_session::snapshot::{RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot};
use server_utils::contracts::webrtc::IceMode;

use crate::{
    ice::{ChecklistSnapshot, IceRole, IceState},
    negotiate::{NegotiatedSession, SessionRole},
};

use super::models::{
    DtlsStageSnapshot, IceLiteSnapshot, SimulcastLayerSnapshot, SrtpSnapshot, WebRtcExtMapSnapshot,
    WebRtcMediaModeSnapshot, WebRtcSessionSnapshot, WebRtcSignalingSnapshot,
};

#[derive(Debug, Clone, Default)]
pub struct WhepLayerStateCell {
    pub available_layers: Vec<String>,
    pub active_layer: Option<String>,
    pub target_layer: Option<String>,
    pub layer_switches: u64,
}

#[derive(Debug, Clone)]
pub struct IcePeerCell {
    pub peer_addr: String,
    pub transport: String,
    pub pair_types: String,
    pub nominated: bool,
    pub bind_ms: f64,
}

#[derive(Debug)]
pub struct WebRtcSessionNode {
    pub role: SessionRole,
    pub ice_mode: IceMode,
    pub stream_id: String,
    pub signaling: StateCell<WebRtcSignalingSnapshot>,
    pub local_ufrag: StateCell<String>,
    pub remote_ufrag: StateCell<String>,
    pub ice_role: StateCell<String>,
    pub ice_state: StateCell<String>,

    pub stun_rx: Counter,
    pub stun_tx: Counter,
    pub stun_auth_fail: Counter,
    pub ice_restarts: Counter,
    pub tcp_tx_dropped: Counter,
    pub ice_peer: StateCell<IcePeerCell>,
    pub last_consent_at: StateCell<Instant>,
    pub stun_rtt: LatencyWindow,
    pub checklist: ThrottledCell<ChecklistSnapshot>,

    pub dtls: StateCell<DtlsStageSnapshot>,
    pub srtp_profile: StateCell<String>,
    pub srtp_rtp_ok: Counter,
    pub srtp_rtp_fail: Counter,
    pub srtp_rtcp_ok: Counter,
    pub srtp_rtcp_fail: Counter,

    pub bytes_rate: RateWindow,
    pub sps_pps_updates: Counter,
    pub twcc_pkts_rx: Counter,
    pub twcc_feedback_tx: Counter,
    pub pipeline_latency: LatencyWindow,
    pub pli_freeze_recovery: LatencyWindow,
    pub delivery_stall: StallTracker,
    pub inbound_tracks: ThrottledCell<Vec<RtpInboundTrackSnapshot>>,
    pub outbound_tracks: ThrottledCell<Vec<RtpOutboundTrackSnapshot>>,
    pub simulcast_layers: ThrottledCell<Vec<SimulcastLayerSnapshot>>,
    pub whep_layer_state: StateCell<WhepLayerStateCell>,
}

impl WebRtcSessionNode {
    pub fn build_signaling_snapshot(
        etag: String,
        negotiated: &NegotiatedSession,
        candidate_ips: Vec<String>,
    ) -> WebRtcSignalingSnapshot {
        let dtls_setup = match negotiated.dtls_setup {
            webrtc_formats::sdp_extension::rfc8122::SetupRole::Active => "active",
            webrtc_formats::sdp_extension::rfc8122::SetupRole::Passive => "passive",
            webrtc_formats::sdp_extension::rfc8122::SetupRole::Actpass => "actpass",
            webrtc_formats::sdp_extension::rfc8122::SetupRole::Holdconn => "holdconn",
        }
        .to_owned();
        WebRtcSignalingSnapshot {
            etag,
            dtls_setup,
            transport_cc: negotiated.transport_cc,
            extmap: WebRtcExtMapSnapshot {
                mid: negotiated.extmap.mid,
                abs_send_time: negotiated.extmap.abs_send_time,
                transport_wide_cc: negotiated.extmap.transport_wide_cc,
                rtp_stream_id: negotiated.extmap.rtp_stream_id,
                repaired_rtp_stream_id: negotiated.extmap.repaired_rtp_stream_id,
            },
            msid_semantic: Some(negotiated.msid_semantic.to_summary_string()),
            simulcast_rids: negotiated
                .video
                .as_ref()
                .map(|v| v.simulcast_layers.iter().map(|l| l.rid.clone()).collect())
                .unwrap_or_default(),
            video_mid: negotiated.video.as_ref().map(|v| v.mid.clone()),
            video_codec: negotiated
                .video
                .as_ref()
                .map(|v| v.codec.as_sdp_name().to_owned()),
            video_pt: negotiated.video.as_ref().map(|v| v.payload_type),
            video_ssrc: negotiated.video.as_ref().map(|v| v.ssrc),
            video_rtx_pt: negotiated
                .video
                .as_ref()
                .and_then(|v| v.rtx.map(|r| r.payload_type)),
            video_rtx_ssrc: negotiated.video.as_ref().and_then(|v| {
                v.rtx.map(|r| match negotiated.role {
                    SessionRole::WhepPlay => r.ssrc,
                    SessionRole::WhipPublish => r.remote_ssrc.unwrap_or(r.ssrc),
                })
            }),
            video_msid: negotiated.video.as_ref().and_then(|v| v.msid_summary()),
            video_fmtp: negotiated.video.as_ref().and_then(|v| v.fmtp.clone()),
            audio_mid: negotiated.audio.as_ref().map(|a| a.mid.clone()),
            audio_codec: negotiated
                .audio
                .as_ref()
                .map(|a| a.codec.as_sdp_name().to_owned()),
            audio_pt: negotiated.audio.as_ref().map(|a| a.payload_type),
            audio_ssrc: negotiated.audio.as_ref().map(|a| a.ssrc),
            audio_msid: negotiated.audio.as_ref().and_then(|a| a.msid_summary()),
            audio_fmtp: negotiated.audio.as_ref().and_then(|a| a.fmtp.clone()),
            candidate_ips,
        }
    }

    pub fn new(
        stream_id: String,
        ice_mode: IceMode,
        initial_ice_role: IceRole,
        local_ufrag: String,
        negotiated: &NegotiatedSession,
        candidate_ips: Vec<String>,
    ) -> Self {
        let signaling =
            Self::build_signaling_snapshot(local_ufrag.clone(), negotiated, candidate_ips);
        Self {
            role: negotiated.role,
            ice_mode,
            stream_id,
            signaling: StateCell::with_initial(signaling),
            local_ufrag: StateCell::with_initial(local_ufrag),
            remote_ufrag: StateCell::with_initial(negotiated.remote_ufrag.clone()),
            ice_role: StateCell::with_initial(initial_ice_role.as_str().to_owned()),
            ice_state: StateCell::with_initial(IceState::New.as_str().to_owned()),
            stun_rx: Counter::new(),
            stun_tx: Counter::new(),
            stun_auth_fail: Counter::new(),
            ice_restarts: Counter::new(),
            tcp_tx_dropped: Counter::new(),
            ice_peer: StateCell::new(),
            last_consent_at: StateCell::new(),
            stun_rtt: LatencyWindow::new(),
            checklist: ThrottledCell::new(),
            dtls: StateCell::with_initial(DtlsStageSnapshot::New),
            srtp_profile: StateCell::new(),
            srtp_rtp_ok: Counter::new(),
            srtp_rtp_fail: Counter::new(),
            srtp_rtcp_ok: Counter::new(),
            srtp_rtcp_fail: Counter::new(),
            bytes_rate: RateWindow::new(),
            sps_pps_updates: Counter::new(),
            twcc_pkts_rx: Counter::new(),
            twcc_feedback_tx: Counter::new(),
            pipeline_latency: LatencyWindow::new(),
            pli_freeze_recovery: LatencyWindow::new(),
            delivery_stall: StallTracker::new(),
            inbound_tracks: ThrottledCell::new(),
            outbound_tracks: ThrottledCell::new(),
            simulcast_layers: ThrottledCell::new(),
            whep_layer_state: StateCell::with_initial(WhepLayerStateCell::default()),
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
        let consent_age_ms = self
            .last_consent_at
            .get_cloned()
            .map(|t| now.saturating_duration_since(t).as_secs_f64() * 1000.0);

        let ice = IceLiteSnapshot {
            mode: self.ice_mode.as_str().to_owned(),
            role: self
                .ice_role
                .get_cloned()
                .unwrap_or_else(|| "controlled".to_owned()),
            state: self
                .ice_state
                .get_cloned()
                .unwrap_or_else(|| "new".to_owned()),
            local_ufrag: self.local_ufrag.get_cloned().unwrap_or_default(),
            remote_ufrag: self.remote_ufrag.get_cloned().unwrap_or_default(),
            peer_addr: peer_info.as_ref().map(|p| p.peer_addr.clone()),
            selected_transport: peer_info.as_ref().map(|p| p.transport.clone()),
            selected_pair_types: peer_info.as_ref().map(|p| p.pair_types.clone()),
            nominated: peer_info.as_ref().is_some_and(|p| p.nominated),
            stun_rx: self.stun_rx.get(),
            stun_tx: self.stun_tx.get(),
            auth_fail: self.stun_auth_fail.get(),
            restart_count: self.ice_restarts.get(),
            tcp_tx_dropped: self.tcp_tx_dropped.get(),
            bind_latency_ms: peer_info.map(|p| p.bind_ms),
            consent_age_ms,
            stun_rtt: self.stun_rtt.snapshot(),
            checklist: self.checklist.get_cloned(),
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
                twcc_pkts_rx: self.twcc_pkts_rx.get(),
                twcc_feedback_tx: self.twcc_feedback_tx.get(),
                simulcast_layers: self.simulcast_layers.get_cloned().unwrap_or_default(),
                tracks: self.inbound_tracks.get_cloned().unwrap_or_default(),
            },
            SessionRole::WhepPlay => {
                let ls = self.whep_layer_state.get_cloned().unwrap_or_default();
                WebRtcMediaModeSnapshot::WhepPlay {
                    tx_bitrate_kbps: rate_kbps,
                    pipeline_latency: self.pipeline_latency.snapshot(),
                    pli_freeze_recovery: self.pli_freeze_recovery.snapshot(),
                    delivery_stall: self.delivery_stall.snapshot(now),
                    available_layers: ls.available_layers,
                    active_layer: ls.active_layer,
                    target_layer: ls.target_layer,
                    layer_switches: ls.layer_switches,
                    tracks: self.outbound_tracks.get_cloned().unwrap_or_default(),
                }
            }
        };

        let signaling = self
            .signaling
            .get_cloned()
            .expect("signaling snapshot initialized");

        WebRtcSessionSnapshot {
            role: Self::role_label(self.role).to_owned(),
            stream_id: self.stream_id.clone(),
            signaling,
            ice,
            dtls,
            srtp,
            media,
        }
    }
}
