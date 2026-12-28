//! Pure Sans-I/O full-stack WebRTC peer state machine (`WebRtcPeerEngine`).
//!
//! `TransportEngine` owns ICE, DTLS, SRTP and physical packet routing.
//! This engine drives RTP sessions, WHIP ingestion, WHEP playback and server events.

use std::{
    collections::VecDeque,
    net::SocketAddr,
    time::{Duration, Instant},
};

use dimpl::DtlsCertificate;
use rtp_formats::{packet::RtpTrivialPacket, rtcp::compound_packet::RtcpCompoundPacket};
use rtp_session::{clock::ClockAnchor, mux::RtpMuxedEngine};
use stream_center::{
    events::{TimedDataMessage, TimedDataPayload},
    gop::MediaFrame,
};
use webrtc_formats::sdp_extension::rfc8122::SetupRole;
use webrtc_proto::{
    peer::{CloseReason, ReceivedMedia, TransportEngine, TransportEvent, TransportInput},
    sctp::{DataChannelEvent, DataChannelPayload, SctpConfig, SctpDataChannelEngine},
};
use wire_codec::WireEncode;
use yams_diagnostics::{Diagnostic, ResultExt, frame, reason};

use crate::{
    dtls::DtlsSession,
    errors::WebRtcServerResult,
    ice::{IceAgent, IceEvent},
    negotiate::{NegotiatedSession, SessionRole},
    obs::WebRtcSessionObs,
    transport::TransportId,
};

mod diagnostics;
pub(crate) use diagnostics::{PeerDiagnostic, PeerDiagnostics};
mod egress;
mod ingress;
mod rtcp;
mod signaling;
pub(crate) use signaling::IcePatchCondition;
mod sync;
mod tracks;

use egress::WhepEgress;
use ingress::WhipIngress;

const MAINTENANCE_INTERVAL: Duration = Duration::from_millis(100);
const RTCP_REPORT_INTERVAL: Duration = Duration::from_secs(1);
const MAX_SCTP_BURST_PACKETS: usize = 8;
const MAX_SCTP_BURST_BYTES: usize = 8 * 1024;

pub use webrtc_proto::peer::Transmit as PeerTransmit;

/// High-level protocol & media events emitted by [`WebRtcPeerEngine`].
pub enum WebRtcPeerEvent {
    /// Depacketized `MediaFrame` (or initial Opus/in-band sequence config) ready for `StreamCenter`.
    IngressMediaFrame(MediaFrame),
    /// Timed DataChannel message received from a WHIP publisher over SCTP/DCEP.
    IngressDataMessage(TimedDataMessage),
    /// Downstream WHEP receiver requested an upstream keyframe (DTLS ready, RTCP PLI/FIR).
    RequestKeyFrame,
    /// Selected direct UDP peer address bound or migrated.
    PeerAddrBound(SocketAddr),
    /// The selected path left direct UDP.
    PeerAddrUnbound,
    /// ICE Restart rotated the local `ice-ufrag` (`SessionNotify::UfragRotated`).
    UfragRotated(String),
    /// Previous `ice-ufrag` grace window expired (`SessionNotify::UfragRetired`).
    UfragRetired(String),
    /// Peer session terminated internally (ICE timeout, consent expiry, DTLS `close_notify` or mismatch).
    AppDataDropped {
        dropped: u64,
        limit: usize,
    },
    Closed(CloseReason),
}

impl std::fmt::Debug for WebRtcPeerEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::IngressMediaFrame(_) => "IngressMediaFrame(..)",
            Self::IngressDataMessage(_) => "IngressDataMessage(..)",
            Self::RequestKeyFrame => "RequestKeyFrame",
            Self::PeerAddrBound(_) => "PeerAddrBound(..)",
            Self::PeerAddrUnbound => "PeerAddrUnbound",
            Self::UfragRotated(_) => "UfragRotated(..)",
            Self::UfragRetired(_) => "UfragRetired(..)",
            Self::AppDataDropped { .. } => "AppDataDropped",
            Self::Closed(_) => "Closed(..)",
        })
    }
}

/// Pure Sans-I/O WebRTC WHIP / WHEP peer engine.
pub struct WebRtcPeerEngine {
    session_id: String,
    role: SessionRole,
    clock_anchor: ClockAnchor,
    transport: TransportEngine,
    cert_for_reinit: DtlsCertificate,
    negotiated: NegotiatedSession,
    bound_udp_peer: Option<SocketAddr>,

    mux_engine: RtpMuxedEngine,
    sctp: Option<SctpDataChannelEngine>,
    sctp_drain_pending: Option<Instant>,
    diagnostics: PeerDiagnostics,
    sctp_failures: yams_diagnostics::FailureCount,
    ingress: WhipIngress,
    egress: WhepEgress,
    next_maintenance_at: Instant,
    next_rtcp_report_at: Instant,
    obs: WebRtcSessionObs,
    events: VecDeque<WebRtcPeerEvent>,
}

/// Reject unsupported format parameters before allocating a media resource.
pub(crate) fn validate_media(session: &NegotiatedSession) -> WebRtcServerResult<()> {
    use rtp_adapter::sdp::RtpTrackSpec;
    if let Some(track) = &session.video {
        RtpTrackSpec::negotiated(
            track.codec,
            track.payload_type,
            track.clock_rate,
            track.channels,
            track.fmtp.as_deref(),
        )
        .ctx(crate::errors::WebRtcServerError::MediaParameters, |_| {
            frame!(
                "webrtc.validate_rtp",
                pt = track.payload_type,
                clock_rate = track.clock_rate
            )
            .with_reason(reason!("webrtc.rtp_parameters"))
        })?;
    }
    if let Some(track) = &session.audio {
        RtpTrackSpec::negotiated(
            track.codec,
            track.payload_type,
            track.clock_rate,
            track.channels,
            track.fmtp.as_deref(),
        )
        .ctx(crate::errors::WebRtcServerError::MediaParameters, |_| {
            frame!(
                "webrtc.validate_rtp",
                pt = track.payload_type,
                clock_rate = track.clock_rate
            )
            .with_reason(reason!("webrtc.rtp_parameters"))
        })?;
    }
    Ok(())
}

impl WebRtcPeerEngine {
    pub fn new(
        session_id: String,
        clock_anchor: ClockAnchor,
        ice: IceAgent,
        cert: DtlsCertificate,
        negotiated: NegotiatedSession,
        whep_initial_layers: (Vec<String>, Option<String>),
        obs: WebRtcSessionObs,
    ) -> WebRtcServerResult<Self> {
        if let Some(track) = &negotiated.video {
            webrtc_proto::negotiate::webrtc_video_codec(track.codec.into())?;
        }
        let now = clock_anchor.mono;
        let dtls = match negotiated.dtls_setup {
            SetupRole::Active => DtlsSession::new_client(cert.clone(), now)?,
            _ => DtlsSession::new_server(cert.clone(), now)?,
        };
        let role = negotiated.role;
        let mut transport = TransportEngine::new(ice, dtls, negotiated.remote_fingerprint.clone());
        if role == SessionRole::WhepPlay && negotiated.remote_ufrag.is_empty() {
            transport.await_answer();
        }

        let mut mux_engine = RtpMuxedEngine::with_clock_anchor(clock_anchor);
        mux_engine.set_rtcp_rsize(negotiated.rtcp_rsize);

        let mut events = VecDeque::new();
        tracks::register_local_tracks(
            &mut mux_engine,
            &negotiated,
            tracks::outbound_rtx(&negotiated)?,
        );
        let ingress = WhipIngress::new(now, &negotiated, &mut mux_engine, &mut events)?;
        let egress = WhepEgress::new(&negotiated, whep_initial_layers, &obs)?;
        let sctp = negotiated.datachannel.as_ref().map(|dc| {
            let mut cfg = SctpConfig::new(
                dc.local_sctp_port,
                dc.remote_sctp_port,
                !dtls_is_server(&negotiated),
            );
            cfg.max_message_size = dc.max_message_size;
            SctpDataChannelEngine::new(cfg)
        });

        Ok(Self {
            session_id,
            role,
            clock_anchor,
            transport,
            cert_for_reinit: cert,
            negotiated,
            bound_udp_peer: None,
            mux_engine,
            sctp,
            sctp_drain_pending: None,
            diagnostics: PeerDiagnostics::default(),
            sctp_failures: yams_diagnostics::FailureCount::default(),

            ingress,
            egress,
            next_maintenance_at: now + MAINTENANCE_INTERVAL,
            next_rtcp_report_at: now + RTCP_REPORT_INTERVAL,
            obs,
            events,
        })
    }

    #[inline]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(crate) fn ice(&self) -> &IceAgent {
        self.transport.ice()
    }

    pub(crate) fn ice_mut(&mut self) -> &mut IceAgent {
        self.transport.ice_mut()
    }

    #[inline]
    pub fn role(&self) -> SessionRole {
        self.role
    }

    #[inline]
    pub fn is_closed(&self) -> bool {
        self.transport.is_closed()
    }

    #[inline]
    pub fn is_srtp_ready(&self) -> bool {
        self.transport.is_srtp_ready()
    }

    /// A key alone is insufficient while ICE has no nominated path.
    pub fn can_send_media(&self) -> bool {
        self.transport.can_send_media()
    }

    pub(crate) fn active_route(&self) -> Option<(TransportId, SocketAddr)> {
        if !self.is_srtp_ready() {
            return None;
        }
        self.transport.ice().selected_route()
    }

    /// Snapshot on credential rotation, before the next STUN input can
    /// retire the previous username. An established pair may already have
    /// carried media without USE-CANDIDATE, and restart clears nomination.
    pub(crate) fn restarting_udp_media(&self) -> Option<(SocketAddr, Instant)> {
        let (TransportId::UdpV4 | TransportId::UdpV6, peer) = self.active_route()? else {
            return None;
        };
        Some((peer, self.ice().previous_credentials_deadline()?))
    }

    pub(crate) fn send_close_notify(&mut self, now: Instant) -> WebRtcServerResult<bool> {
        Ok(self.transport.send_close_notify(now)?)
    }

    #[inline]
    pub fn is_dtls_server(&self) -> bool {
        self.transport.is_dtls_server()
    }

    #[inline]
    pub fn is_turn_server(&self, addr: SocketAddr) -> bool {
        self.transport.ice().is_turn_server(addr)
    }

    pub(crate) fn selected_transport(&self) -> Option<TransportId> {
        self.transport
            .ice()
            .selected_pair()
            .map(|pair| pair.transport_id)
    }

    #[inline]
    /// Acknowledge an accepted transport write before recording sender statistics and RTX history.
    pub fn record_sent_rtp(&mut self, packet: &RtpTrivialPacket, now: Instant) {
        if !self.mux_engine.has_sent_rtp(packet.header.ssrc) {
            // RFC 6051 §2.1: do not make receivers wait a reporting interval
            // for the RTP/NTP association during an unpaced GOP replay.
            self.next_rtcp_report_at = now;
        }
        self.mux_engine.on_outgoing_rtp(packet, now);
    }

    pub(crate) fn diagnostics(&mut self) -> &mut PeerDiagnostics {
        &mut self.diagnostics
    }

    pub fn pop_ice_failure(&mut self) -> Option<(u64, webrtc_proto::ice::IceFailure)> {
        self.transport.pop_ice_failure()
    }

    pub fn pop_transmit(&mut self) -> Option<PeerTransmit> {
        self.transport.pop_transmit()
    }

    #[inline]
    pub fn pop_event(&mut self) -> Option<WebRtcPeerEvent> {
        self.events.pop_front()
    }

    #[inline]
    pub fn on_tcp_media_dropped(&mut self, packet: Option<&RtpTrivialPacket>) {
        self.obs.on_tcp_tx_dropped();
        if let (Some(packet), Some(track)) = (packet, &self.negotiated.video)
            && packet.header.ssrc == track.ssrc
        {
            self.recover_egress_video();
        }
    }

    /// Kick off initial ICE candidate gathering and remote candidate checklist formation at `now`.
    pub fn start(&mut self, now: Instant) -> WebRtcServerResult<()> {
        self.obs.on_session_start();
        let candidates = self.negotiated.remote_candidates.clone();
        self.drive_transport(now, TransportInput::Start(&candidates))
    }

    /// Return the earliest monotonic deadline across ICE, DTLS flight retransmission,
    /// WHIP sequence-gap and A/V startup deadlines, NACK/TWCC maintenance and RTCP reports.
    pub fn poll_timeout(&self) -> Option<Instant> {
        if self.is_closed() {
            return None;
        }
        let maintenance = self
            .is_srtp_ready()
            .then(|| self.next_maintenance_at.min(self.next_rtcp_report_at));
        [
            self.transport.next_timeout(),
            self.ingress.next_gap_timeout(),
            self.ingress.sync.deadline(),
            self.sctp
                .as_ref()
                .and_then(SctpDataChannelEngine::next_timeout),
            self.sctp_drain_pending,
            maintenance,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Advance all due protocol timers at `now`.
    pub fn handle_timeout(&mut self, now: Instant) -> WebRtcServerResult<()> {
        self.drive_transport(now, TransportInput::Timeout)?;
        if self.is_closed() {
            return Ok(());
        }
        self.poll_ingress_gaps(now);
        if let Some(sctp) = self.sctp.as_mut()
            && let Err(err) = sctp.handle_timeout(now)
            && let Some(count) = self.sctp_failures.record()
        {
            self.diagnostics.push(PeerDiagnostic::SctpTimeout {
                report: yams_diagnostics::DiagnosticReport::capture(&err)
                    .with_fallback(reason!("webrtc.sctp_timeout")),
                count,
            });
        }
        self.drain_sctp_events(now);
        self.drain_sctp_outbound(now)?;

        if self.is_srtp_ready() && now >= self.next_maintenance_at {
            self.next_maintenance_at = now + MAINTENANCE_INTERVAL;
            if self.role == SessionRole::WhipPublish {
                self.maybe_send_all_video_nacks(now)?;
                self.maybe_send_twcc_feedback(now)?;
            }
            self.refresh_obs_tracks(now);
        }

        if self.is_srtp_ready() && now >= self.next_rtcp_report_at {
            self.next_rtcp_report_at = now + RTCP_REPORT_INTERVAL;
            self.send_periodic_rtcp_reports(now)?;
            self.refresh_obs_tracks(now);
        }

        Ok(())
    }

    /// Process an inbound UDP, ICE-TCP, or TURN server packet at `now`.
    pub fn handle_packet(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        src_addr: SocketAddr,
        data: &[u8],
    ) -> WebRtcServerResult<()> {
        self.drive_transport(
            now,
            TransportInput::Packet {
                transport_id,
                src_addr,
                data,
            },
        )?;
        while let Some(packet) = self.transport.pop_received() {
            self.handle_media(now, packet)?;
        }
        while let Some(app_data) = self.transport.pop_received_app_data() {
            if let Some(sctp) = self.sctp.as_mut()
                && let Err(err) = sctp.handle_packet(now, &app_data)
                && let Some(count) = self.sctp_failures.record()
            {
                self.diagnostics.push(PeerDiagnostic::SctpReceive {
                    report: yams_diagnostics::DiagnosticReport::capture(&err)
                        .with_fallback(reason!("webrtc.sctp_rx")),
                    count,
                });
            }
        }
        self.drain_sctp_events(now);
        self.drain_sctp_outbound(now)?;
        Ok(())
    }

    /// Send a timed DataChannel message to a WHEP subscriber (queuing during SCTP handshake).
    pub fn send_data_message(
        &mut self,
        now: Instant,
        msg: &TimedDataMessage,
    ) -> WebRtcServerResult<bool> {
        let Some(sctp) = self.sctp.as_mut() else {
            return Ok(false);
        };
        let payload = match &msg.payload {
            TimedDataPayload::Text(s) => DataChannelPayload::Text(s.clone()),
            TimedDataPayload::Binary(b) => DataChannelPayload::Binary(b.clone()),
        };
        let queued = sctp.send_or_queue(now, &msg.label, &msg.protocol, payload)?;
        if queued {
            self.obs.on_datachannel_tx(msg.payload.len());
        }
        self.drain_sctp_outbound(now)?;
        Ok(queued)
    }

    fn drain_sctp_events(&mut self, now: Instant) {
        let Some(sctp) = self.sctp.as_mut() else {
            return;
        };
        let ts_ms = now
            .saturating_duration_since(self.clock_anchor.mono)
            .as_millis() as u64;
        while let Some(ev) = sctp.pop_event() {
            if let DataChannelEvent::Message(msg) = ev {
                let payload = match msg.payload {
                    DataChannelPayload::Text(s) => TimedDataPayload::Text(s),
                    DataChannelPayload::Binary(b) => TimedDataPayload::Binary(b),
                };
                self.obs.on_datachannel_rx(payload.len());
                self.events
                    .push_back(WebRtcPeerEvent::IngressDataMessage(TimedDataMessage {
                        label: msg.label,
                        protocol: msg.protocol,
                        payload,
                        timestamp_ms: ts_ms,
                    }));
            }
        }
    }

    /// Cap outbound SCTP drain per poll cycle so DataChannel bursts never starve A/V media.
    /// When queued chunks remain after hitting the burst cap, schedule immediate continuation.
    pub(crate) fn drain_sctp_outbound(&mut self, now: Instant) -> WebRtcServerResult<()> {
        if !self.transport.can_send_media() {
            self.sctp_drain_pending = None;
            return Ok(());
        }
        let mut packets = 0usize;
        let mut bytes = 0usize;
        while packets < MAX_SCTP_BURST_PACKETS && bytes < MAX_SCTP_BURST_BYTES {
            let Some(pkt) = self
                .sctp
                .as_mut()
                .and_then(SctpDataChannelEngine::pop_outgoing)
            else {
                break;
            };
            bytes += pkt.len();
            packets += 1;
            let _ = self.transport.send_app_data(now, &pkt)?;
        }
        let has_more = self
            .sctp
            .as_ref()
            .is_some_and(SctpDataChannelEngine::has_pending_outbound);
        self.sctp_drain_pending = has_more.then_some(now);
        Ok(())
    }

    /// Finalize the peer and its observability metrics.
    pub fn finish(&mut self, now: Instant, reason_override: Option<&'static str>) {
        if let Some(reason) = reason_override {
            self.obs.close_reason = reason;
        }
        self.transport.close();
        let samples = self.ingress.simulcast_samples();
        self.obs.close(
            now,
            &self.mux_engine,
            &self.negotiated,
            self.ingress.remote_video_ssrc,
            self.ingress.remote_audio_ssrc,
            &samples,
        );
    }

    fn drive_transport(
        &mut self,
        now: Instant,
        input: TransportInput<'_>,
    ) -> WebRtcServerResult<()> {
        let was_ready = self.transport.can_send_media();
        self.transport.drive(now, input, |event| match event {
            TransportEvent::IceReceived { ice, .. } => self.obs.on_stun_rx(now, ice),
            TransportEvent::IcePoll { ice, poll } => {
                self.obs.on_stun_tx(poll.transmits.len());
                self.obs.on_ice_events(now, ice, &poll.events);
                for event in &poll.events {
                    match event {
                        IceEvent::SelectedPairUpdated { current, .. } => {
                            if matches!(
                                current.transport_id,
                                TransportId::UdpV4 | TransportId::UdpV6
                            ) {
                                // A same-address renomination ends the pending
                                // handoff without ever making a second route.
                                if self.bound_udp_peer != Some(current.peer_addr)
                                    || (current.nominated && ice.generation_nominated())
                                {
                                    self.bound_udp_peer = Some(current.peer_addr);
                                    self.events.push_back(WebRtcPeerEvent::PeerAddrBound(
                                        current.peer_addr,
                                    ));
                                }
                            } else if self.bound_udp_peer.take().is_some() {
                                self.events.push_back(WebRtcPeerEvent::PeerAddrUnbound);
                            }
                        }
                        IceEvent::PreviousUfragRetired(ufrag) => self
                            .events
                            .push_back(WebRtcPeerEvent::UfragRetired(ufrag.clone())),
                        _ => {}
                    }
                }
            }
            TransportEvent::TurnData { .. } => {}
            TransportEvent::DtlsReceived => self.obs.on_dtls_packet_rx(now),
            TransportEvent::Established {
                profile,
                peer_fingerprint,
                dtls_version,
                ..
            } => {
                self.obs.on_dtls_version(dtls_version.as_str());
                self.obs.on_dtls_connected(
                    now,
                    profile,
                    Some(peer_fingerprint),
                    self.negotiated.remote_fingerprint.as_deref(),
                );
                self.next_maintenance_at = now + MAINTENANCE_INTERVAL;
                self.next_rtcp_report_at = now + RTCP_REPORT_INTERVAL;
            }
            TransportEvent::AppDataDropped { dropped, limit } => {
                self.events
                    .push_back(WebRtcPeerEvent::AppDataDropped { dropped, limit });
            }
            TransportEvent::Closed(reason) => {
                if reason == CloseReason::CloseNotify {
                    // Drain accepted media while the publication still belongs
                    // to the driver. Cancellation and expiry skip this path.
                    self.ingress.sync.finish(&mut self.events);
                    self.obs.on_dtls_closed();
                }
                // Keep the pre-existing server diagnostics used by session observers.
                self.obs.close_reason = match reason {
                    CloseReason::IceTimeout => "ice_connect_timeout",
                    CloseReason::FingerprintUnverified => "dtls_fingerprint_mismatch",
                    other => other.as_str(),
                };
                self.events.push_back(WebRtcPeerEvent::Closed(reason));
            }
        })?;
        if !was_ready && self.transport.can_send_media() {
            if self.has_whep_video() {
                self.events.push_back(WebRtcPeerEvent::RequestKeyFrame);
            }
            if !self.transport.is_dtls_server()
                && let Some(sctp) = self.sctp.as_mut()
            {
                let _ = sctp.connect(now);
            }
            self.drain_sctp_outbound(now)?;
        }
        Ok(())
    }

    fn handle_media(&mut self, now: Instant, packet: ReceivedMedia) -> WebRtcServerResult<()> {
        let ReceivedMedia {
            is_rtcp,
            raw_len,
            plaintext: decrypt_res,
            ..
        } = packet;
        let plaintext = match decrypt_res {
            Ok(pt) => {
                self.obs.on_srtp_unprotect_ok(is_rtcp, raw_len);
                pt
            }
            Err(err) => {
                self.obs.on_srtp_unprotect_err(is_rtcp);
                return Err(err.into());
            }
        };

        if is_rtcp {
            let (compound, feedback_events) =
                match self.mux_engine.on_incoming_rtcp(&plaintext, now) {
                    Ok(out) => out,
                    Err(err) => {
                        let code = err.diagnostic().map_or("rtcp.parse_error", |r| r.code());
                        self.obs
                            .on_rtcp_parse_err(self.negotiated.rtcp_rsize, code, &plaintext);
                        return Err(err.into());
                    }
                };
            self.ingress
                .sync
                .observe(now, &compound, &mut self.events, &mut self.diagnostics);
            for ev in feedback_events {
                self.handle_rtcp_feedback(now, ev)?;
            }
            self.refresh_obs_tracks(now);
        } else if self.role == SessionRole::WhipPublish
            && let Some(rtp_pkt) = RtpMuxedEngine::parse_incoming_rtp(&plaintext)?
        {
            self.handle_incoming_whip_rtp(now, rtp_pkt);
            self.refresh_obs_tracks(now);
        }
        Ok(())
    }

    /// True once a protected packet is available to the driver. Transport
    /// writes and RTX history still commit separately in record_sent_rtp.
    fn send_rtp_packet(
        &mut self,
        now: Instant,
        pkt: &RtpTrivialPacket,
        record_history: bool,
    ) -> WebRtcServerResult<bool> {
        if !self.transport.can_send_media() {
            return Ok(false);
        }
        let raw = pkt.encode_to_bytes()?;
        let Some(len) = self.transport.send_media_packet(
            now,
            &raw,
            egress::WEBRTC_MTU,
            record_history.then_some(pkt),
        )?
        else {
            return Ok(false);
        };
        self.obs.on_srtp_protect_rtp(len);
        Ok(true)
    }

    fn send_rtcp_compound(
        &mut self,
        now: Instant,
        compound: &RtcpCompoundPacket,
    ) -> WebRtcServerResult<bool> {
        if !self.transport.can_send_media() {
            return Ok(false);
        }
        let raw = compound.encode_to_bytes()?;
        Ok(self.transport.send_rtcp(now, &raw)?)
    }

    fn refresh_obs_tracks(&self, now: Instant) {
        self.obs.sample_tracks(
            now,
            &self.mux_engine,
            &self.negotiated,
            self.ingress.remote_video_ssrc,
            self.ingress.remote_audio_ssrc,
            || self.ingress.simulcast_samples(),
        );
    }
}

fn dtls_is_server(negotiated: &NegotiatedSession) -> bool {
    !matches!(negotiated.dtls_setup, SetupRole::Active)
}

#[cfg(test)]
mod tests;
