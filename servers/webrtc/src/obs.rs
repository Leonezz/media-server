//! WebRTC WHIP/WHEP runtime introspection model (`WebRtcSessionNode`, `KIND = "webrtc_session"`),
//! covering Signaling (RFC 9725 / WHEP), ICE-Lite (RFC 8445), DTLS-SRTP (RFC 5764 / 8122),
//! SRTP/SRTCP (RFC 3711 / 7714), and directional RTP/RTCP track telemetry.

use std::{
    collections::BTreeMap,
    fmt,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use observability::{
    Counter, Introspectable, LatencyStats, LatencyWindow, NodeGuard, ObservabilityHub, RateWindow,
    StallStats, StallTracker, StateCell, ThrottledCell,
};
use rtp_session::{
    mux::RtpMuxedEngine,
    snapshot::{RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot},
};
use serde::{Deserialize, Serialize};

use crate::{
    demux::DemuxKind,
    negotiate::{NegotiatedSession, SessionRole},
};

const TRACK_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WebRtcExtMapSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mid: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abs_send_time: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_wide_cc: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebRtcSignalingSnapshot {
    pub etag: String,
    pub dtls_setup: String,
    pub transport_cc: bool,
    pub extmap: WebRtcExtMapSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_mid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_pt: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_ssrc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_fmtp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_mid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_pt: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_ssrc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_fmtp: Option<String>,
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
        twcc_pkts_rx: u64,
        twcc_feedback_tx: u64,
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
    pub twcc_pkts_rx: Counter,
    pub twcc_feedback_tx: Counter,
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
        let dtls_setup = match negotiated.dtls_setup {
            webrtc_formats::sdp_extension::rfc8122::SetupRole::Active => "active",
            webrtc_formats::sdp_extension::rfc8122::SetupRole::Passive => "passive",
            webrtc_formats::sdp_extension::rfc8122::SetupRole::Actpass => "actpass",
            webrtc_formats::sdp_extension::rfc8122::SetupRole::Holdconn => "holdconn",
        }
        .to_owned();
        let signaling = WebRtcSignalingSnapshot {
            etag: local_ufrag.clone(),
            dtls_setup,
            transport_cc: negotiated.transport_cc,
            extmap: WebRtcExtMapSnapshot {
                mid: negotiated.extmap.mid,
                abs_send_time: negotiated.extmap.abs_send_time,
                transport_wide_cc: negotiated.extmap.transport_wide_cc,
            },
            video_mid: negotiated.video.as_ref().map(|v| v.mid.clone()),
            video_pt: negotiated.video.as_ref().map(|v| v.payload_type),
            video_ssrc: negotiated.video.as_ref().map(|v| v.ssrc),
            video_fmtp: negotiated.video.as_ref().and_then(|v| v.fmtp.clone()),
            audio_mid: negotiated.audio.as_ref().map(|a| a.mid.clone()),
            audio_pt: negotiated.audio.as_ref().map(|a| a.payload_type),
            audio_ssrc: negotiated.audio.as_ref().map(|a| a.ssrc),
            audio_fmtp: negotiated.audio.as_ref().and_then(|a| a.fmtp.clone()),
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
            twcc_pkts_rx: Counter::new(),
            twcc_feedback_tx: Counter::new(),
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
                twcc_pkts_rx: self.twcc_pkts_rx.get(),
                twcc_feedback_tx: self.twcc_feedback_tx.get(),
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

/// Server-level UDP dispatch anomaly probe for `WebRtcServer`.
pub struct WebRtcServerObs;

impl WebRtcServerObs {
    pub fn on_unknown_ufrag(src_addr: SocketAddr, ufrag: &str) {
        observability::obs_event!(
            warn,
            domain = "webrtc",
            kind = "ice.unknown_ufrag",
            src = %src_addr,
            ufrag = %ufrag,
        );
    }

    pub fn on_missing_ufrag(src_addr: SocketAddr) {
        observability::obs_event!(
            warn,
            domain = "webrtc",
            kind = "ice.missing_ufrag",
            src = %src_addr,
        );
    }

    pub fn on_unbound_non_stun(src_addr: SocketAddr, packet_kind: DemuxKind) {
        observability::obs_event!(
            warn,
            domain = "webrtc",
            kind = "udp.unbound_non_stun",
            src = %src_addr,
            packet_kind = ?packet_kind,
        );
    }
}

/// Per-session domain probe encapsulating [`WebRtcSessionNode`], lifecycle RAII guard,
/// phase timers, track sampler, metrics, and `obs_event!` emission.
pub struct WebRtcSessionObs {
    session_id: String,
    stream_key: String,
    role: SessionRole,
    guard: Option<NodeGuard<WebRtcSessionNode>>,
    created_at: Instant,
    dtls_started_at: Option<Instant>,
    pending_pli_at: Option<Instant>,
    pub close_reason: &'static str,
}

impl WebRtcSessionObs {
    pub fn register(
        hub: &ObservabilityHub,
        session_id: String,
        stream_key: String,
        local_ufrag: String,
        negotiated: &NegotiatedSession,
        candidate_ips: &[IpAddr],
        udp_port: u16,
    ) -> Self {
        let role = negotiated.role;
        let role_label = WebRtcSessionNode::role_label(role);
        let formatted_candidates = candidate_ips
            .iter()
            .map(|ip| format!("{ip}:{udp_port}"))
            .collect();

        let mut labels = BTreeMap::new();
        labels.insert("role".to_owned(), role_label.to_owned());
        labels.insert("stream".to_owned(), stream_key.clone());
        let guard = hub.register(
            &session_id,
            labels,
            WebRtcSessionNode::new(
                stream_key.clone(),
                local_ufrag,
                negotiated,
                formatted_candidates,
            ),
        );

        Self {
            session_id,
            stream_key,
            role,
            guard: Some(guard),
            created_at: Instant::now(),
            dtls_started_at: None,
            pending_pli_at: None,
            close_reason: "closed",
        }
    }

    #[inline]
    fn node(&self) -> Option<&WebRtcSessionNode> {
        self.guard.as_deref()
    }

    pub fn on_session_start(&self) {
        observability::gauge!(
            "yams.sessions.active",
            "protocol" => "webrtc",
            "role" => WebRtcSessionNode::role_label(self.role)
        )
        .increment(1.0);
    }

    #[inline]
    pub fn on_stun_rx(&self) {
        if let Some(n) = self.node() {
            n.stun_rx.inc();
        }
    }

    #[inline]
    pub fn on_stun_tx(&self) {
        if let Some(n) = self.node() {
            n.stun_tx.inc();
        }
    }

    pub fn on_ice_auth_failed(&self, src_addr: SocketAddr) {
        if let Some(n) = self.node() {
            n.stun_auth_fail.inc();
        }
        observability::counter!("yams.webrtc.ice_auth_failures_total").increment(1);
        observability::obs_event!(
            warn,
            node = %self.session_id,
            stream = %self.stream_key,
            domain = "webrtc",
            kind = "ice.auth_failed",
            src = %src_addr,
        );
    }

    pub fn on_ice_peer_bound(&self, prev_addr: Option<SocketAddr>, peer_addr: SocketAddr) {
        let bind_ms = self.created_at.elapsed().as_secs_f64() * 1000.0;
        if let Some(n) = self.node() {
            n.ice_peer.set((peer_addr.to_string(), bind_ms));
        }
        if let Some(old) = prev_addr {
            observability::obs_event!(
                info,
                node = %self.session_id,
                stream = %self.stream_key,
                domain = "webrtc",
                kind = "ice.peer_migrated",
                old_peer = %old,
                new_peer = %peer_addr,
            );
        } else {
            observability::obs_event!(
                info,
                node = %self.session_id,
                stream = %self.stream_key,
                domain = "webrtc",
                kind = "ice.peer_bound",
                peer = %peer_addr,
                bind_ms = bind_ms,
            );
        }
    }

    pub fn on_dtls_packet_rx(&mut self) {
        if self.dtls_started_at.is_none() {
            self.dtls_started_at = Some(Instant::now());
            if let Some(n) = self.node() {
                n.dtls.set(DtlsStageSnapshot::Handshaking);
            }
        }
    }

    pub fn on_dtls_connected(
        &mut self,
        profile: impl fmt::Debug,
        peer_fp: Option<&str>,
        expected_fp: Option<&str>,
    ) {
        let handshake_ms = self
            .dtls_started_at
            .unwrap_or(self.created_at)
            .elapsed()
            .as_secs_f64()
            * 1000.0;
        let profile_str = format!("{profile:?}");
        let fp_verified = match (expected_fp, peer_fp) {
            (Some(expected), Some(actual)) => expected.eq_ignore_ascii_case(actual),
            _ => false,
        };
        if !fp_verified && expected_fp.is_some() {
            observability::obs_event!(
                warn,
                node = %self.session_id,
                stream = %self.stream_key,
                domain = "webrtc",
                kind = "dtls.fingerprint_mismatch",
                expected = ?expected_fp,
                actual = ?peer_fp,
            );
        }

        observability::histogram!("yams.webrtc.dtls_handshake_ms").record(handshake_ms);
        if let Some(n) = self.node() {
            n.dtls.set(DtlsStageSnapshot::Connected {
                profile: profile_str.clone(),
                peer_fingerprint: peer_fp.map(ToOwned::to_owned),
                fingerprint_verified: fp_verified,
                handshake_ms,
            });
            n.srtp_profile.set(profile_str.clone());
        }
        observability::obs_event!(
            info,
            node = %self.session_id,
            stream = %self.stream_key,
            domain = "webrtc",
            kind = "dtls.connected",
            profile = %profile_str,
            handshake_ms = handshake_ms,
            fingerprint_verified = fp_verified,
        );
    }

    pub fn on_dtls_closed(&self) {
        if let Some(n) = self.node() {
            n.dtls.set(DtlsStageSnapshot::Closed);
        }
        observability::obs_event!(
            info,
            node = %self.session_id,
            stream = %self.stream_key,
            domain = "webrtc",
            kind = "dtls.closed",
        );
    }

    #[inline]
    pub fn on_srtp_unprotect_ok(&self, is_rtcp: bool, raw_len: usize) {
        if let Some(n) = self.node() {
            if is_rtcp {
                n.srtp_rtcp_ok.inc();
            } else {
                n.srtp_rtp_ok.inc();
                if self.role == SessionRole::WhipPublish {
                    n.bytes_rate.add(raw_len as u64);
                }
            }
        }
    }

    pub fn on_srtp_unprotect_err(&self, is_rtcp: bool) {
        let kind_label = if is_rtcp { "rtcp" } else { "rtp" };
        if let Some(n) = self.node() {
            if is_rtcp {
                n.srtp_rtcp_fail.inc();
            } else {
                n.srtp_rtp_fail.inc();
            }
        }
        observability::counter!("yams.webrtc.srtp_auth_failures_total", "kind" => kind_label)
            .increment(1);
        observability::obs_event!(
            warn,
            node = %self.session_id,
            stream = %self.stream_key,
            domain = "webrtc",
            kind = "srtp.auth_failed",
            packet_kind = kind_label,
        );
    }

    #[inline]
    pub fn on_srtp_protect_rtp(&self, protected_len: usize) {
        if let Some(n) = self.node() {
            n.bytes_rate.add(protected_len as u64);
        }
    }

    #[inline]
    pub fn on_sps_pps_updated(&self) {
        if let Some(n) = self.node() {
            n.sps_pps_updates.inc();
        }
    }

    #[inline]
    pub fn on_twcc_pkt_rx(&self) {
        if let Some(n) = self.node() {
            n.twcc_pkts_rx.inc();
        }
    }

    #[inline]
    pub fn on_twcc_feedback_tx(&self) {
        if let Some(n) = self.node() {
            n.twcc_feedback_tx.inc();
        }
        observability::counter!(
            "yams.webrtc.rtcp_feedback_total",
            "type" => "twcc",
            "direction" => "tx"
        )
        .increment(1);
    }

    #[inline]
    pub fn on_nack_tx(&self) {
        observability::counter!(
            "yams.webrtc.rtcp_feedback_total",
            "type" => "nack",
            "direction" => "tx"
        )
        .increment(1);
    }

    #[inline]
    pub fn on_nack_rx(&self) {
        observability::counter!(
            "yams.webrtc.rtcp_feedback_total",
            "type" => "nack",
            "direction" => "rx"
        )
        .increment(1);
    }

    pub fn on_pli_rx(&mut self, media_ssrc: u32) {
        observability::counter!(
            "yams.webrtc.rtcp_feedback_total",
            "type" => "pli",
            "direction" => "rx"
        )
        .increment(1);
        if self.pending_pli_at.is_none() {
            self.pending_pli_at = Some(Instant::now());
        }
        observability::obs_event!(
            info,
            node = %self.session_id,
            stream = %self.stream_key,
            domain = "webrtc",
            kind = "rtcp.pli_received",
            media_ssrc = media_ssrc as u64,
        );
    }

    pub fn on_fir_rx(&mut self, media_ssrc: u32) {
        observability::counter!(
            "yams.webrtc.rtcp_feedback_total",
            "type" => "fir",
            "direction" => "rx"
        )
        .increment(1);
        if self.pending_pli_at.is_none() {
            self.pending_pli_at = Some(Instant::now());
        }
        observability::obs_event!(
            info,
            node = %self.session_id,
            stream = %self.stream_key,
            domain = "webrtc",
            kind = "rtcp.fir_received",
            media_ssrc = media_ssrc as u64,
        );
    }

    pub fn on_pli_tx(&self, media_ssrc: u32) {
        observability::counter!(
            "yams.webrtc.rtcp_feedback_total",
            "type" => "pli",
            "direction" => "tx"
        )
        .increment(1);
        observability::obs_event!(
            info,
            node = %self.session_id,
            stream = %self.stream_key,
            domain = "webrtc",
            kind = "rtcp.pli_sent",
            media_ssrc = media_ssrc as u64,
        );
    }

    pub fn on_egress_frame_sent(
        &mut self,
        ingested_at: Option<Instant>,
        is_coded_video: bool,
        is_keyframe: bool,
        mux: &RtpMuxedEngine,
        neg: &NegotiatedSession,
    ) {
        let now = Instant::now();
        let pli_t0 = if is_keyframe {
            self.pending_pli_at.take()
        } else {
            None
        };
        if let Some(n) = self.node() {
            if let Some(t0) = ingested_at {
                n.pipeline_latency.record(now.saturating_duration_since(t0));
            }
            if is_coded_video {
                n.delivery_stall.beat_at(now, 250);
            }
            if let Some(pli_start) = pli_t0 {
                n.pli_freeze_recovery
                    .record(now.saturating_duration_since(pli_start));
            }
        }
        self.sample_tracks(mux, neg, None, None);
    }

    pub fn sample_tracks(
        &self,
        mux: &RtpMuxedEngine,
        neg: &NegotiatedSession,
        rem_v: Option<u32>,
        rem_a: Option<u32>,
    ) {
        let Some(n) = self.node() else {
            return;
        };
        let now = Instant::now();
        match self.role {
            SessionRole::WhipPublish => {
                n.inbound_tracks.sample_at(now, TRACK_SAMPLE_INTERVAL, || {
                    let mut tracks = Vec::new();
                    if let Some(ref v) = neg.video
                        && let Some(snap) = mux.inspect_inbound_track(v.ssrc, rem_v, now)
                    {
                        tracks.push(snap);
                    }
                    if let Some(ref a) = neg.audio
                        && let Some(snap) = mux.inspect_inbound_track(a.ssrc, rem_a, now)
                    {
                        tracks.push(snap);
                    }
                    tracks
                });
            }
            SessionRole::WhepPlay => {
                n.outbound_tracks.sample_at(now, TRACK_SAMPLE_INTERVAL, || {
                    let mut tracks = Vec::new();
                    if let Some(ref v) = neg.video
                        && let Some(snap) = mux.inspect_outbound_track(v.ssrc, now)
                    {
                        tracks.push(snap);
                    }
                    if let Some(ref a) = neg.audio
                        && let Some(snap) = mux.inspect_outbound_track(a.ssrc, now)
                    {
                        tracks.push(snap);
                    }
                    tracks
                });
            }
        }
    }

    pub fn close(
        &mut self,
        mux: &RtpMuxedEngine,
        neg: &NegotiatedSession,
        rem_v: Option<u32>,
        rem_a: Option<u32>,
    ) {
        let role_label = WebRtcSessionNode::role_label(self.role);
        observability::gauge!(
            "yams.sessions.active",
            "protocol" => "webrtc",
            "role" => role_label
        )
        .decrement(1.0);
        self.sample_tracks(mux, neg, rem_v, rem_a);
        observability::obs_event!(
            info,
            node = %self.session_id,
            stream = %self.stream_key,
            domain = "webrtc",
            kind = "session.closed",
            role = role_label,
            reason = self.close_reason,
        );
        if let Some(guard) = self.guard.take() {
            guard.close_with(self.close_reason);
        }
    }
}
