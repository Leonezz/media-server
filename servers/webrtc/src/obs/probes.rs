use ice_formats::IceMode;
use std::{
    collections::BTreeMap,
    fmt,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use observability::{NodeGuard, ObservabilityHub, VideoProgress};
use rtp_formats::rtcp::compound_packet::RtcpCompoundPacket;
use rtp_session::mux::RtpMuxedEngine;
use stream_center::gop::CodedVideoTiming;
use yams_diagnostics::FailureCount;

use crate::{
    demux::DemuxKind,
    ice::{IceAgent, IceEvent, IceRole},
    negotiate::{NegotiatedSession, SessionRole},
};

use super::{
    models::{DtlsStageSnapshot, SimulcastLayerSnapshot},
    node::{IcePeerCell, WebRtcSessionNode, WhepLayerStateCell},
};

#[derive(Debug, Clone)]
pub struct SimulcastLayerSample {
    pub rid: String,
    pub paused: bool,
    pub local_rx_ssrc: u32,
    pub remote_ssrc: Option<u32>,
    pub remote_rtx_ssrc: Option<u32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

const TRACK_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

/// Server-level dispatch anomaly probe for `WebRtcServer`.
pub struct WebRtcServerObs;

impl WebRtcServerObs {
    pub fn on_unknown_ufrag(events: &observability::EventSink, src_addr: SocketAddr) {
        observability::obs_event!(
            events,
            Warn,
            "webrtc",
            "ice.unknown_ufrag",
            src = (src_addr).to_string(),
        );
    }

    pub fn on_missing_ufrag(events: &observability::EventSink, src_addr: SocketAddr) {
        observability::obs_event!(
            events,
            Warn,
            "webrtc",
            "ice.missing_ufrag",
            src = (src_addr).to_string(),
        );
    }

    pub fn on_unbound_non_stun(
        events: &observability::EventSink,
        src_addr: SocketAddr,
        packet_kind: DemuxKind,
    ) {
        observability::obs_event!(
            events,
            Warn,
            "webrtc",
            "udp.unbound_non_stun",
            src = (src_addr).to_string(),
            packet_kind = format!("{packet_kind:?}"),
        );
    }
}

/// Per-session domain probe encapsulating [`WebRtcSessionNode`], lifecycle RAII guard,
/// phase timers, track sampler, metrics, and `obs_event!` emission.
pub struct WebRtcSessionObs {
    session_id: String,
    stream_key: String,
    role: SessionRole,
    candidate_ips: Vec<String>,
    guard: Option<NodeGuard<WebRtcSessionNode>>,
    created_at: Instant,
    dtls_started_at: Option<Instant>,
    pending_pli_at: Option<Instant>,
    video_progress: VideoProgress,
    rtcp_parse_failures: FailureCount,
    pub close_reason: &'static str,
}

impl WebRtcSessionObs {
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        hub: &ObservabilityHub,
        session_id: String,
        stream_key: String,
        ice_mode: IceMode,
        initial_ice_role: IceRole,
        negotiated: &NegotiatedSession,
        candidate_ips: &[IpAddr],
        udp_port: u16,
    ) -> Self {
        let role = negotiated.role;
        let role_label = WebRtcSessionNode::role_label(role);
        let formatted_candidates: Vec<String> = candidate_ips
            .iter()
            .map(|ip| format!("{ip}:{udp_port}"))
            .collect();

        let mut labels = BTreeMap::new();
        labels.insert("role".to_owned(), role_label.to_owned());
        labels.insert("stream".to_owned(), stream_key.clone());
        labels.insert("ice_mode".to_owned(), ice_mode.as_str().to_owned());
        let guard = hub.register(
            &session_id,
            labels,
            WebRtcSessionNode::new(
                stream_key.clone(),
                ice_mode,
                initial_ice_role,
                negotiated,
                formatted_candidates.clone(),
            ),
        );

        Self {
            session_id,
            stream_key,
            role,
            candidate_ips: formatted_candidates,
            guard: Some(guard),
            created_at: Instant::now(),
            dtls_started_at: None,
            pending_pli_at: None,
            video_progress: VideoProgress::default(),
            rtcp_parse_failures: FailureCount::default(),
            close_reason: "closed",
        }
    }

    #[inline]
    fn node(&self) -> Option<&WebRtcSessionNode> {
        self.guard.as_deref()
    }

    pub fn on_session_start(&self) {
        if let Some(guard) = &self.guard {
            guard.activate(
                "webrtc",
                WebRtcSessionNode::role_label(self.role),
                "session.closed",
                Some(&self.stream_key),
            );
        }
    }

    #[inline]
    pub fn on_stun_rx(&self, now: Instant, ice: &IceAgent) {
        if let Some(n) = self.node() {
            n.stun_rx.inc();
            if let Some(confirmed) = ice.consent_age(now).and_then(|age| now.checked_sub(age)) {
                n.last_consent_at.set(confirmed);
            }
        }
    }

    #[inline]
    pub fn on_stun_tx(&self, count: usize) {
        if count > 0
            && let Some(n) = self.node()
        {
            for _ in 0..count {
                n.stun_tx.inc();
            }
        }
    }

    #[inline]
    pub fn on_tcp_tx_dropped(&self) {
        if let Some(n) = self.node() {
            n.tcp_tx_dropped.inc();
        }
        observability::counter!("yams.webrtc.tcp_tx_dropped_total").increment(1);
    }

    pub fn on_signaling_updated(&self, negotiated: &NegotiatedSession) {
        if let Some(n) = self.node() {
            n.signaling.set(WebRtcSessionNode::build_signaling_snapshot(
                negotiated,
                self.candidate_ips.clone(),
            ));
        }
    }

    pub fn on_ice_restarted(&self) {
        if let Some(n) = self.node() {
            n.ice_restarts.inc();
        }
        observability::counter!("yams.ice.restarts_total").increment(1);
        observability::obs_event!(
            self.guard
                .as_ref()
                .map(NodeGuard::events)
                .unwrap_or_default(),
            Info,
            "webrtc",
            "ice.restarted",
            node = (self.session_id).to_string(),
            stream = (self.stream_key).to_string(),
        );
    }

    pub fn on_ice_events(&self, now: Instant, ice: &IceAgent, events: &[IceEvent]) {
        for ev in events {
            match ev {
                IceEvent::LocalCandidateGathered(cand) => {
                    observability::obs_event!(
                        self.guard
                            .as_ref()
                            .map(NodeGuard::events)
                            .unwrap_or_default(),
                        Info,
                        "webrtc",
                        "ice.candidate_gathered",
                        node = (self.session_id).to_string(),
                        stream = (self.stream_key).to_string(),
                        cand_type = (cand.candidate_type).to_string(),
                        addr = (cand.connection_address).to_string(),
                        port = cand.port as u64,
                    );
                }
                IceEvent::SelectedPairUpdated { prev, current } => {
                    let bind_ms =
                        now.saturating_duration_since(self.created_at).as_secs_f64() * 1000.0;
                    let pair_types = format!("{}->{}", current.local_type, current.remote_type);
                    let transport_label = current.transport_id.protocol_label().to_owned();
                    if let Some(n) = self.node() {
                        n.ice_peer.set(IcePeerCell {
                            peer_addr: current.peer_addr.to_string(),
                            transport: transport_label.clone(),
                            pair_types: pair_types.clone(),
                            nominated: current.nominated,
                            bind_ms,
                        });
                    }
                    observability::histogram!(
                        "yams.ice.bind_duration_ms",
                        "mode" => ice.mode().as_str(),
                        "transport" => current.transport_id.protocol_label()
                    )
                    .record(bind_ms);
                    if let Some(old) = prev {
                        observability::obs_event!(
                            self.guard
                                .as_ref()
                                .map(NodeGuard::events)
                                .unwrap_or_default(),
                            Info,
                            "webrtc",
                            "ice.peer_migrated",
                            node = (self.session_id).to_string(),
                            stream = (self.stream_key).to_string(),
                            old_peer = (old.peer_addr).to_string(),
                            new_peer = (current.peer_addr).to_string(),
                            nominated = current.nominated,
                            pair_types = (pair_types).to_string(),
                        );
                    } else {
                        observability::obs_event!(
                            self.guard
                                .as_ref()
                                .map(NodeGuard::events)
                                .unwrap_or_default(),
                            Info,
                            "webrtc",
                            "ice.peer_bound",
                            node = (self.session_id).to_string(),
                            stream = (self.stream_key).to_string(),
                            peer = (current.peer_addr).to_string(),
                            transport = (transport_label).to_string(),
                            nominated = current.nominated,
                            bind_ms = bind_ms,
                        );
                    }
                }
                IceEvent::StateChanged(st) => {
                    if let Some(n) = self.node() {
                        n.ice_state.set(st.as_str().to_owned());
                    }
                }
                IceEvent::RoleConflictFlipped(new_role) => {
                    if let Some(n) = self.node() {
                        n.ice_role.set(new_role.as_str().to_owned());
                    }
                    observability::counter!("yams.ice.role_conflicts_total").increment(1);
                    observability::obs_event!(
                        self.guard
                            .as_ref()
                            .map(NodeGuard::events)
                            .unwrap_or_default(),
                        Info,
                        "webrtc",
                        "ice.role_conflict_flipped",
                        node = (self.session_id).to_string(),
                        stream = (self.stream_key).to_string(),
                        new_role = (new_role.as_str()).to_string(),
                    );
                }
                IceEvent::StunRttSample(rtt) => {
                    if let Some(n) = self.node() {
                        n.stun_rtt.record(*rtt);
                    }
                    observability::histogram!("yams.ice.stun_rtt_ms")
                        .record(rtt.as_secs_f64() * 1000.0);
                }
                IceEvent::AuthFailed { src_addr, .. } => {
                    if let Some(n) = self.node() {
                        n.stun_auth_fail.inc();
                    }
                    observability::counter!("yams.webrtc.ice_auth_failures_total").increment(1);
                    observability::obs_event!(
                        self.guard
                            .as_ref()
                            .map(NodeGuard::events)
                            .unwrap_or_default(),
                        Warn,
                        "webrtc",
                        "ice.auth_failed",
                        node = (self.session_id).to_string(),
                        stream = (self.stream_key).to_string(),
                        src = (src_addr).to_string(),
                    );
                }
                IceEvent::ConsentExpired => {
                    observability::counter!("yams.ice.consent_expirations_total").increment(1);
                    observability::obs_event!(
                        self.guard
                            .as_ref()
                            .map(NodeGuard::events)
                            .unwrap_or_default(),
                        Warn,
                        "webrtc",
                        "ice.consent_expired",
                        node = (self.session_id).to_string(),
                        stream = (self.stream_key).to_string(),
                    );
                }
                IceEvent::EstablishTimedOut => {
                    observability::obs_event!(
                        self.guard
                            .as_ref()
                            .map(NodeGuard::events)
                            .unwrap_or_default(),
                        Warn,
                        "webrtc",
                        "ice.establish_timeout",
                        node = (self.session_id).to_string(),
                        stream = (self.stream_key).to_string(),
                    );
                }
                IceEvent::PreviousUfragRetired(_) => {}
            }
        }

        if let Some(n) = self.node()
            && ice.mode() == IceMode::Full
        {
            n.checklist.sample_at(now, TRACK_SAMPLE_INTERVAL, || {
                ice.checklist_snapshot().unwrap_or_default()
            });
        }
    }

    pub fn on_dtls_packet_rx(&mut self, now: Instant) {
        if self.dtls_started_at.is_none() {
            self.dtls_started_at = Some(now);
            if let Some(n) = self.node() {
                n.dtls.set(DtlsStageSnapshot::Handshaking);
            }
        }
    }

    pub fn on_dtls_connected(
        &mut self,
        now: Instant,
        profile: impl fmt::Debug,
        peer_fp: Option<&str>,
        expected_fp: Option<&str>,
    ) {
        let handshake_ms = now
            .saturating_duration_since(self.dtls_started_at.unwrap_or(self.created_at))
            .as_secs_f64()
            * 1000.0;
        let profile_str = format!("{profile:?}");
        let fp_verified = match (expected_fp, peer_fp) {
            (Some(expected), Some(actual)) => expected.eq_ignore_ascii_case(actual),
            _ => false,
        };
        if !fp_verified && expected_fp.is_some() {
            observability::obs_event!(
                self.guard
                    .as_ref()
                    .map(NodeGuard::events)
                    .unwrap_or_default(),
                Warn,
                "webrtc",
                "dtls.fingerprint_mismatch",
                node = (self.session_id).to_string(),
                stream = (self.stream_key).to_string(),
            );
        }

        observability::histogram!("yams.webrtc.dtls_handshake_ms").record(handshake_ms);
        if let Some(n) = self.node() {
            n.dtls.set(DtlsStageSnapshot::Connected {
                profile: profile_str.clone(),
                fingerprint_verified: fp_verified,
                handshake_ms,
            });
            n.srtp_profile.set(profile_str.clone());
        }
        observability::obs_event!(
            self.guard
                .as_ref()
                .map(NodeGuard::events)
                .unwrap_or_default(),
            Info,
            "webrtc",
            "dtls.connected",
            node = (self.session_id).to_string(),
            stream = (self.stream_key).to_string(),
            profile = (profile_str).to_string(),
            handshake_ms = handshake_ms,
            fingerprint_verified = fp_verified,
        );
    }

    pub fn on_dtls_closed(&self) {
        if let Some(n) = self.node() {
            n.dtls.set(DtlsStageSnapshot::Closed);
        }
        observability::obs_event!(
            self.guard
                .as_ref()
                .map(NodeGuard::events)
                .unwrap_or_default(),
            Info,
            "webrtc",
            "dtls.closed",
            node = (self.session_id).to_string(),
            stream = (self.stream_key).to_string(),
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
            self.guard
                .as_ref()
                .map(NodeGuard::events)
                .unwrap_or_default(),
            Warn,
            "webrtc",
            "srtp.auth_failed",
            node = (self.session_id).to_string(),
            stream = (self.stream_key).to_string(),
            packet_kind = kind_label,
        );
    }

    pub fn on_rtcp_parse_err(&mut self, rtcp_rsize: bool, code: &'static str, raw_rtcp: &[u8]) {
        if let Some(n) = self.node() {
            n.rtcp_parse_fail.inc();
        }
        let rsize_label = if rtcp_rsize { "true" } else { "false" };
        observability::counter!(
            "yams.webrtc.rtcp_parse_failures_total",
            "code" => code,
            "rtcp_rsize" => rsize_label
        )
        .increment(1);
        if let Some(count) = self.rtcp_parse_failures.record()
            && let Some(guard) = self.guard.as_ref()
            && guard.events().enabled()
        {
            let packet_types = RtcpCompoundPacket::summarize_raw_packet_types(raw_rtcp);
            observability::obs_event!(
                guard.events(),
                Warn,
                "webrtc",
                "rtcp.parse_failed",
                node = (self.session_id).to_string(),
                stream = (self.stream_key).to_string(),
                code = code,
                rtcp_rsize = rtcp_rsize,
                packet_types = packet_types,
                count = count,
            );
        }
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

    #[inline]
    pub fn on_rtx_rx(&self, is_padding: bool) {
        let kind = if is_padding { "padding" } else { "retransmit" };
        observability::counter!(
            "yams.webrtc.rtx_packets_total",
            "direction" => "rx",
            "kind" => kind
        )
        .increment(1);
    }

    #[inline]
    pub fn on_rtx_tx(&self, count: u64) {
        if count > 0 {
            observability::counter!(
                "yams.webrtc.rtx_packets_total",
                "direction" => "tx",
                "kind" => "retransmit"
            )
            .increment(count);
        }
    }

    #[inline]
    pub fn on_fec_recovered(&self, count: u64) {
        if count > 0 {
            observability::counter!("yams_webrtc_fec_recovered_packets_total").increment(count);
        }
    }

    #[inline]
    pub fn on_dtls_version(&self, version: &'static str) {
        observability::counter!("yams_webrtc_dtls_established_total", "version" => version)
            .increment(1);
    }

    #[inline]
    pub fn on_datachannel_rx(&self, bytes: usize) {
        observability::counter!("yams_webrtc_datachannel_messages_total", "direction" => "rx")
            .increment(1);
        observability::counter!("yams_webrtc_datachannel_bytes_total", "direction" => "rx")
            .increment(bytes as u64);
    }

    #[inline]
    pub fn on_datachannel_tx(&self, bytes: usize) {
        observability::counter!("yams_webrtc_datachannel_messages_total", "direction" => "tx")
            .increment(1);
        observability::counter!("yams_webrtc_datachannel_bytes_total", "direction" => "tx")
            .increment(bytes as u64);
    }

    pub fn on_pli_rx(&mut self, now: Instant, media_ssrc: u32) {
        observability::counter!(
            "yams.webrtc.rtcp_feedback_total",
            "type" => "pli",
            "direction" => "rx"
        )
        .increment(1);
        if self.pending_pli_at.is_none() {
            self.pending_pli_at = Some(now);
        }
        observability::obs_event!(
            self.guard
                .as_ref()
                .map(NodeGuard::events)
                .unwrap_or_default(),
            Info,
            "webrtc",
            "rtcp.pli_received",
            node = (self.session_id).to_string(),
            stream = (self.stream_key).to_string(),
            media_ssrc = media_ssrc as u64,
        );
    }

    pub fn on_fir_rx(&mut self, now: Instant, media_ssrc: u32) {
        observability::counter!(
            "yams.webrtc.rtcp_feedback_total",
            "type" => "fir",
            "direction" => "rx"
        )
        .increment(1);
        if self.pending_pli_at.is_none() {
            self.pending_pli_at = Some(now);
        }
        observability::obs_event!(
            self.guard
                .as_ref()
                .map(NodeGuard::events)
                .unwrap_or_default(),
            Info,
            "webrtc",
            "rtcp.fir_received",
            node = (self.session_id).to_string(),
            stream = (self.stream_key).to_string(),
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
            self.guard
                .as_ref()
                .map(NodeGuard::events)
                .unwrap_or_default(),
            Info,
            "webrtc",
            "rtcp.pli_sent",
            node = (self.session_id).to_string(),
            stream = (self.stream_key).to_string(),
            media_ssrc = media_ssrc as u64,
        );
    }

    pub fn on_egress_frame_sent(
        &mut self,
        now: Instant,
        ingested_at: Option<Instant>,
        video: Option<CodedVideoTiming>,
        mux: &RtpMuxedEngine,
        neg: &NegotiatedSession,
    ) {
        let pli_t0 = if video.is_some_and(|v| v.keyframe) {
            self.pending_pli_at.take()
        } else {
            None
        };
        if let Some(n) = self.guard.as_ref() {
            if let Some(t0) = ingested_at {
                n.pipeline_latency.record(now.saturating_duration_since(t0));
            }
            if let Some(video) = video {
                self.video_progress.observe_at(
                    now,
                    video.dts_ns,
                    video.keyframe,
                    &n.delivery_stall,
                );
            }
            if let Some(pli_start) = pli_t0 {
                n.pli_freeze_recovery
                    .record(now.saturating_duration_since(pli_start));
            }
        }
        self.sample_tracks(now, mux, neg, None, None, Vec::new);
    }

    pub fn on_whep_layer_state(
        &self,
        available_layers: Vec<String>,
        active_layer: Option<String>,
        target_layer: Option<String>,
        layer_switches: u64,
        switched: bool,
    ) {
        if switched {
            observability::counter!("yams.webrtc.simulcast_layer_switches_total").increment(1);
        }
        if let Some(n) = self.node() {
            n.whep_layer_state.set(WhepLayerStateCell {
                available_layers,
                active_layer,
                target_layer,
                layer_switches,
            });
        }
    }

    pub fn sample_tracks(
        &self,
        now: Instant,
        mux: &RtpMuxedEngine,
        neg: &NegotiatedSession,
        rem_v: Option<u32>,
        rem_a: Option<u32>,
        layers: impl FnOnce() -> Vec<SimulcastLayerSample>,
    ) {
        let Some(n) = self.guard.as_ref().filter(|g| g.events().enabled()) else {
            return;
        };
        match self.role {
            SessionRole::WhipPublish => {
                n.inbound_tracks.sample_at(now, TRACK_SAMPLE_INTERVAL, || {
                    let layers = layers();
                    let mut tracks = Vec::new();
                    if !layers.is_empty() {
                        let mut summary = Vec::with_capacity(layers.len());
                        for layer in layers {
                            let snap = mux.inspect_inbound_track(
                                layer.local_rx_ssrc,
                                layer.remote_ssrc,
                                now,
                            );
                            summary.push(SimulcastLayerSnapshot {
                                rid: layer.rid,
                                paused: layer.paused && layer.remote_ssrc.is_none(),
                                ssrc: layer.remote_ssrc,
                                rtx_ssrc: layer.remote_rtx_ssrc,
                                width: layer.width,
                                height: layer.height,
                                bitrate_kbps: snap.as_ref().map_or(0.0, |s| s.bitrate_kbps),
                                packets_rx: snap.as_ref().map_or(0, |s| s.packets_rx),
                            });
                            if layer.remote_ssrc.is_some()
                                && let Some(snap) = snap
                            {
                                tracks.push(snap);
                            }
                        }
                        n.simulcast_layers.set(summary);
                    } else if let Some(ref v) = neg.video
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
        now: Instant,
        mux: &RtpMuxedEngine,
        neg: &NegotiatedSession,
        rem_v: Option<u32>,
        rem_a: Option<u32>,
        sim_layers: &[SimulcastLayerSample],
    ) {
        self.sample_tracks(now, mux, neg, rem_v, rem_a, || sim_layers.to_vec());

        if let Some(guard) = self.guard.take() {
            guard.close_with(self.close_reason);
        }
    }
}
