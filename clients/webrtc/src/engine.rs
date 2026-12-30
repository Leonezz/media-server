//! Pure Sans-I/O WebRTC client media & transport state machine (`WebRtcClientEngine`).
//!
//! Composes `webrtc_proto::peer::TransportEngine`,
//! `rtp_session::{RtpMuxedEngine, TwccReceiver, ClockAnchor}`, and
//! `rtp_adapter::engine::{RtpIngestTrackEngine, RtpEgressTrackEngine}` with zero sockets,
//! zero spawned tasks, zero wall-clock syscalls, and zero-cost [`WireTap`] telemetry.

use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

use client_utils::{
    rtp::new_rtp_negotiation,
    sink::{RtpPlayout, RtpPlayoutTrack, SequencedMediaFrame},
    tap::{
        NoopTap, RtpWireTransport, TapDir, TapEvent, TapHandshakeEvent, TapRtpNegotiationId,
        TapSequencer, TapTransportKind, TapUnitId, WireTap,
    },
};
use rtp_formats::{packet::RtpTrivialPacket, rtcp::compound_packet::RtcpCompoundPacket};
use rtp_session::{clock::ClockAnchor, mux::RtpMuxedEngine};
use tokio_util::bytes::Bytes;
use webrtc_formats::sdp_extension::{
    rfc8122::SetupRole, rfc8445::Candidate, rfc8840::TrickleIceSdpFrag,
};
use webrtc_proto::{
    cert::WebRtcCertificate,
    demux::{DemuxKind, demux_packet},
    dtls::DtlsSession,
    ice::{IceAgent, IceEvent},
    negotiate::{ClientNegotiatedSession, SessionRole},
    peer::{CloseReason, ReceivedMedia, TransportEngine, TransportEvent, TransportInput},
    sctp::{
        DataChannelEvent, DataChannelMessage, DataChannelPayload, SctpConfig, SctpDataChannelEngine,
    },
    srtp::srtp_profile_name,
    transport::TransportId,
};
use wire_codec::WireEncode;
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure};

use crate::errors::{WebRtcClientError, WebRtcClientResult};

mod feedback;
mod tracks;
mod whep;
mod whip;
use tracks::ClientMedia;

const DEFAULT_CLIENT_MTU: usize = 1200;
const MAINTENANCE_INTERVAL: Duration = Duration::from_millis(50);
const RTCP_REPORT_INTERVAL: Duration = Duration::from_secs(1);
const MAX_SCTP_BURST_PACKETS: usize = 8;
const MAX_SCTP_BURST_BYTES: usize = 8 * 1024;

pub use webrtc_proto::peer::Transmit as ClientTransmit;

/// First missing and next admitted RTP sequence numbers, modulo 2^16.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpSequenceGap {
    /// Next sequence number expected by the track's ordered input cursor.
    pub expected: u16,
    /// First sequence number admitted after the gap.
    pub received: u16,
}

/// Bounded diagnostics for one WHEP track over the lifetime of the session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RtpGapSummary {
    /// Permanent gap events after reordering and repair. A single event can
    /// span multiple missing sequence numbers.
    pub events: u64,
    /// Most recently dequeued gap on this track, if any.
    pub last: Option<RtpSequenceGap>,
}

/// An address-free projection of the most recently selected ICE pair.
/// Unknown extension tokens are untrusted SDP text and must not leak into
/// CLI reports, live captures, tracing or derived Debug output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectedIcePair {
    pub transport: &'static str,
    pub family: &'static str,
    pub local_type: &'static str,
    pub remote_type: &'static str,
    pub nominated: bool,
}

impl From<&webrtc_proto::ice::SelectedPair> for SelectedIcePair {
    fn from(pair: &webrtc_proto::ice::SelectedPair) -> Self {
        use webrtc_formats::sdp_extension::rfc8445::CandidateType;
        let kind = |candidate: &CandidateType| match candidate {
            CandidateType::Host => "host",
            CandidateType::Srflx => "srflx",
            CandidateType::Prflx => "prflx",
            CandidateType::Relay => "relay",
            CandidateType::Unknown(_) => "unknown",
        };
        Self {
            transport: pair.transport_id.protocol_label(),
            family: if pair.peer_addr.is_ipv4() {
                "ipv4"
            } else {
                "ipv6"
            },
            local_type: kind(&pair.local_type),
            remote_type: kind(&pair.remote_type),
            nominated: pair.nominated,
        }
    }
}

/// High-level protocol & media events emitted by [`WebRtcClientEngine`].
pub enum WebRtcClientEvent {
    /// Local candidate gathered asynchronously (STUN `srflx`, TURN `relay`, or active `ICE-TCP`)
    /// ready to be sent via Trickle ICE `PATCH application/trickle-ice-sdpfrag`.
    TrickleLocalCandidate(Candidate),
    /// DTLS-SRTP handshake completed and peer certificate SHA-256 fingerprint verified.
    MediaEstablished,
    /// Depacketized & timestamp-sequenced `MediaFrame` received on a WHEP session.
    MediaFrame(Box<SequencedMediaFrame>),
    /// A WHEP track's reorder window committed a gap, before any subsequent media.
    RtpDiscontinuity {
        video: bool,
        cause: rtp_formats::errors::ReassemblyError,
    },
    /// DataChannel message received over SCTP/DCEP.
    DataMessage(DataChannelMessage),
    /// Upstream server requested an immediate video keyframe (`PLI` or `FIR`) on a WHIP session.
    KeyframeRequested {
        media_ssrc: u32,
        rid: Option<String>,
    },
    /// Session closed with static diagnostic reason.
    AppDataDropped {
        dropped: u64,
        limit: usize,
    },
    Closed(CloseReason),
}

impl From<SequencedMediaFrame> for WebRtcClientEvent {
    fn from(frame: SequencedMediaFrame) -> Self {
        Self::MediaFrame(Box::new(frame))
    }
}

impl std::fmt::Debug for WebRtcClientEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TrickleLocalCandidate(_) => "TrickleLocalCandidate(..)",
            Self::MediaEstablished => "MediaEstablished",
            Self::MediaFrame(_) => "MediaFrame(..)",
            Self::RtpDiscontinuity { .. } => "RtpDiscontinuity(..)",
            Self::DataMessage(_) => "DataMessage(..)",
            Self::KeyframeRequested { .. } => "KeyframeRequested(..)",
            Self::AppDataDropped { .. } => "AppDataDropped",
            Self::Closed(_) => "Closed(..)",
        })
    }
}

/// Pure Sans-I/O WebRTC client session engine (WHIP publish or WHEP play).
pub struct WebRtcClientEngine<T: WireTap = NoopTap> {
    transport: TransportEngine,
    bound_udp: Option<(SocketAddr, SocketAddr)>,
    cert: WebRtcCertificate,
    negotiated: ClientNegotiatedSession,
    clock_anchor: ClockAnchor,
    mux_engine: RtpMuxedEngine,
    sctp: Option<SctpDataChannelEngine>,
    sctp_drain_pending: Option<Instant>,
    media: ClientMedia,
    pub(crate) received: webrtc_proto::negotiate::MediaKinds,
    pub(crate) audio_rtp_gaps: RtpGapSummary,
    pub(crate) video_rtp_gaps: RtpGapSummary,
    pub(crate) packetized: webrtc_proto::negotiate::MediaKinds,
    pub(crate) selected_ice_pair: Option<SelectedIcePair>,
    playout: RtpPlayout,
    mtu: usize,
    next_maintenance_at: Option<Instant>,
    next_rtcp_report_at: Option<Instant>,

    tap: T,
    tap_seq: TapSequencer,
    events: VecDeque<WebRtcClientEvent>,
    invalid_srtp: FailureCount,
    invalid_rtp: FailureCount,
    invalid_rtcp: FailureCount,
    sctp_rx_failures: FailureCount,
    sctp_timeout_failures: FailureCount,
}

impl<T: WireTap> WebRtcClientEngine<T> {
    /// Construct a new Sans-I/O client media engine after SDP negotiation completes.
    pub fn new(
        now: Instant,
        clock_anchor: ClockAnchor,
        ice: IceAgent,
        cert: WebRtcCertificate,
        negotiated: ClientNegotiatedSession,
        mtu: usize,
        tap: T,
    ) -> WebRtcClientResult<Self> {
        // A standalone engine has no captured signaling. Keep its installed
        // receivers distinct even if the same tap observes a later engine.
        let negotiation = match negotiated.role {
            SessionRole::WhepPlay => new_rtp_negotiation::<T>(),
            SessionRole::WhipPublish => None,
        };
        Self::with_negotiation(
            now,
            clock_anchor,
            ice,
            cert,
            negotiated,
            mtu,
            (tap, negotiation),
        )
    }

    pub(crate) fn with_negotiation(
        now: Instant,
        clock_anchor: ClockAnchor,
        mut ice: IceAgent,
        cert: WebRtcCertificate,
        negotiated: ClientNegotiatedSession,
        mtu: usize,
        (tap, negotiation): (T, Option<TapRtpNegotiationId>),
    ) -> WebRtcClientResult<Self> {
        // Even on ICE-TCP, one RTP datagram must fit a 16-bit frame.
        let mtu = if mtu == 0 {
            DEFAULT_CLIENT_MTU
        } else {
            mtu.min(u16::MAX as usize)
        };
        let dtls = match negotiated.dtls_setup {
            SetupRole::Passive => DtlsSession::new_server(cert.dtls_cert.clone(), now)?,
            _ => DtlsSession::new_client(cert.dtls_cert.clone(), now)?,
        };

        let mut mux_engine = RtpMuxedEngine::with_clock_anchor(clock_anchor);
        mux_engine.set_rtcp_rsize(negotiated.rtcp_rsize);
        let media = ClientMedia::new(now, &negotiated, &mut mux_engine, mtu)?;
        let sctp = negotiated.datachannel.as_ref().map(|dc| {
            let mut cfg = SctpConfig::new(
                dc.local_sctp_port,
                dc.remote_sctp_port,
                !matches!(negotiated.dtls_setup, SetupRole::Passive),
            );
            cfg.max_message_size = dc.max_message_size;
            SctpDataChannelEngine::new(cfg)
        });

        ice.set_remote_credentials(
            negotiated.remote_ufrag.clone(),
            negotiated.remote_pwd.clone(),
        );

        let mut engine = Self {
            transport: TransportEngine::new(ice, dtls, negotiated.remote_fingerprint.clone()),
            bound_udp: None,
            cert,
            playout: match (negotiated.role, &negotiated.audio, &negotiated.video) {
                (SessionRole::WhepPlay, Some(audio), Some(video)) => RtpPlayout::new(
                    RtpPlayoutTrack::new(audio.remote_ssrc, u64::from(audio.clock_rate)),
                    RtpPlayoutTrack::new(video.remote_ssrc, u64::from(video.clock_rate)),
                    RTCP_REPORT_INTERVAL,
                ),
                _ => RtpPlayout::default(),
            },
            negotiated,
            clock_anchor,
            mux_engine,
            sctp,
            sctp_drain_pending: None,
            media,
            received: Default::default(),
            audio_rtp_gaps: RtpGapSummary::default(),
            video_rtp_gaps: RtpGapSummary::default(),
            packetized: Default::default(),
            selected_ice_pair: None,
            mtu,
            next_maintenance_at: None,
            next_rtcp_report_at: None,
            tap_seq: TapSequencer::for_tap(&tap),
            tap,
            events: VecDeque::new(),
            invalid_srtp: FailureCount::default(),
            invalid_rtp: FailureCount::default(),
            invalid_rtcp: FailureCount::default(),
            sctp_rx_failures: FailureCount::default(),
            sctp_timeout_failures: FailureCount::default(),
        };

        let candidates = engine.negotiated.remote_candidates.clone();
        engine.drive_transport(now, TransportInput::Start(&candidates))?;
        if T::ENABLED
            && let Some(negotiation) = negotiation
            && let ClientMedia::Play(receiver) = &mut engine.media
        {
            receiver.observe_config(now, negotiation, &engine.negotiated, &mut engine.tap);
        }
        Ok(engine)
    }

    #[inline]
    pub fn ice(&self) -> &IceAgent {
        self.transport.ice()
    }

    #[inline]
    pub fn negotiated(&self) -> &ClientNegotiatedSession {
        &self.negotiated
    }

    #[inline]
    pub fn is_srtp_ready(&self) -> bool {
        self.transport.is_srtp_ready()
    }

    #[inline]
    pub(crate) fn can_send_media(&self) -> bool {
        self.transport.can_send_media()
    }

    #[inline]
    pub fn is_closed(&self) -> bool {
        self.transport.is_closed()
    }

    #[inline]
    pub fn close_reason(&self) -> Option<CloseReason> {
        self.transport.close_reason()
    }

    #[inline]
    pub fn tap(&self) -> &T {
        &self.tap
    }

    #[inline]
    pub fn tap_mut(&mut self) -> &mut T {
        &mut self.tap
    }

    #[inline]
    pub fn mtu(&self) -> usize {
        self.mtu
    }

    #[cfg(test)]
    pub(crate) fn has_sent_rtp(&self, ssrc: u32) -> bool {
        self.mux_engine.has_sent_rtp(ssrc)
    }

    /// Acknowledge an accepted transport write before recording sender statistics and RTX history.
    pub fn record_sent_rtp(&mut self, packet: &RtpTrivialPacket, now: Instant) {
        if !self.mux_engine.has_sent_rtp(packet.header.ssrc) {
            self.next_rtcp_report_at = Some(now);
        }
        self.mux_engine.on_outgoing_rtp(packet, now);
    }

    pub fn pop_ice_failure(&mut self) -> Option<(u64, webrtc_proto::ice::IceFailure)> {
        self.transport.pop_ice_failure()
    }

    pub fn pop_transmit(&mut self) -> Option<ClientTransmit> {
        self.transport.pop_transmit()
    }

    pub fn pop_event(&mut self) -> Option<WebRtcClientEvent> {
        let event = self.events.pop_front()?;
        if let WebRtcClientEvent::MediaFrame(item) = &event {
            self.received.audio |= matches!(item.frame, media_core::MediaFrame::Audio { .. });
            self.received.video |= matches!(item.frame, media_core::MediaFrame::Video { .. });
        } else if let WebRtcClientEvent::RtpDiscontinuity {
            video,
            cause: rtp_formats::errors::ReassemblyError::SequenceGap { expected, received },
        } = event
        {
            let gaps = if video {
                &mut self.video_rtp_gaps
            } else {
                &mut self.audio_rtp_gaps
            };
            gaps.events = gaps.events.saturating_add(1);
            gaps.last = Some(RtpSequenceGap { expected, received });
        }
        Some(event)
    }

    pub(crate) fn rtp_sequence_gaps(&self) -> u64 {
        self.audio_rtp_gaps
            .events
            .saturating_add(self.video_rtp_gaps.events)
    }

    pub(crate) fn frame_cursor(&self) -> u64 {
        self.tap_seq.frame_cursor()
    }

    pub(crate) fn rtp_sync(&self) -> Option<client_utils::sink::RtpSync> {
        self.playout.sync()
    }

    pub fn remote_tcp_passive_addrs(&self) -> Vec<SocketAddr> {
        self.ice().remote_tcp_passive_addrs()
    }

    /// Register an active outbound RFC 6544 / RFC 4571 TCP stream (`TransportId::Tcp(conn_id)`).
    pub fn register_tcp_active_connection(
        &mut self,
        now: Instant,
        conn_id: u64,
        local_addr: SocketAddr,
        remote_passive_addr: SocketAddr,
    ) -> WebRtcClientResult<()> {
        self.drive_transport(
            now,
            TransportInput::TcpConnected {
                conn_id,
                local: local_addr,
                remote: remote_passive_addr,
            },
        )
    }

    /// Prepare an RFC 9725 §4.3.3 client-initiated ICE restart fragment.
    ///
    /// Optionally replaces local UDP `host` candidates when rebinding to a new local UDP port.
    pub fn prepare_ice_restart(
        &mut self,
        now: Instant,
        rebind_udp: Option<(&[IpAddr], u16)>,
    ) -> TrickleIceSdpFrag {
        self.transport.begin_restart(now, rebind_udp);
        self.negotiated.local_ice.restart_fragment(self.ice())
    }

    /// Complete a client-initiated ICE Restart using the server's `200 OK`
    /// `application/trickle-ice-sdpfrag` response body.
    pub fn apply_ice_restart_response(
        &mut self,
        now: Instant,
        sdpfrag_body: &str,
    ) -> WebRtcClientResult<()> {
        let frag = self
            .negotiated
            .local_ice
            .parse_remote_fragment(sdpfrag_body)
            .ctx(WebRtcClientError::InvalidIceRestartFragment, |e| {
                frame!("ice.restart_response", bytes = sdpfrag_body.len())
                    .with_reason(e.diagnostic())
            })?;
        let credentials = frag.credentials.into_effective();
        let new_rem_ufrag = credentials.ice_ufrag.ok_or_else(|| {
            WebRtcClientError::Protocol("ICE restart response missing a=ice-ufrag".into())
        })?;
        let new_rem_pwd = credentials.ice_pwd.ok_or_else(|| {
            WebRtcClientError::Protocol("ICE restart response missing a=ice-pwd".into())
        })?;
        self.negotiated.remote_ufrag = new_rem_ufrag.clone();
        self.negotiated.remote_pwd = new_rem_pwd.clone();
        self.negotiated.remote_candidates = frag.candidates.clone();

        self.drive_transport(
            now,
            TransportInput::RemoteIce {
                ufrag: new_rem_ufrag,
                pwd: new_rem_pwd,
                candidates: &frag.candidates,
            },
        )
    }

    /// Earliest monotonic timer deadline across ICE, DTLS, RTP gap watchdogs, NACK/TWCC maintenance, and RTCP.
    pub fn poll_timeout(&self) -> Option<Instant> {
        if self.is_closed() {
            return None;
        }
        [
            self.transport.next_timeout(),
            self.media_deadline(),
            self.playout.deadline(),
            self.sctp
                .as_ref()
                .and_then(SctpDataChannelEngine::next_timeout),
            self.sctp_drain_pending,
            self.next_maintenance_at,
            self.next_rtcp_report_at,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Drive all Sans-I/O timers at `now`.
    pub fn handle_timeout(&mut self, now: Instant) -> WebRtcClientResult<()> {
        self.drive_transport(now, TransportInput::Timeout)?;
        if self.is_closed() {
            return Ok(());
        }

        self.playout.expire(now, &mut self.events);
        self.poll_watchdogs(now)?;
        if let Some(sctp) = self.sctp.as_mut()
            && let Err(err) = sctp.handle_timeout(now)
            && let Some(count) = self.sctp_timeout_failures.record_at(now)
        {
            log_failure!(
                WARN,
                "webrtc.client.sctp.timeout",
                &err,
                yams_diagnostics::reason!("webrtc.sctp_timeout"),
                "SCTP timer handling failed",
                count = count
            );
        }
        self.drain_sctp_events();
        self.drain_sctp_outbound(now)?;

        if let Some(maint_at) = self.next_maintenance_at
            && now >= maint_at
        {
            self.next_maintenance_at = Some(now + MAINTENANCE_INTERVAL);
            if self.negotiated.role == SessionRole::WhepPlay {
                self.maybe_send_video_nack(now)?;
                self.maybe_send_twcc_feedback(now)?;
            }
        }

        self.send_due_rtcp(now)?;
        Ok(())
    }

    pub(crate) fn send_due_rtcp(&mut self, now: Instant) -> WebRtcClientResult<bool> {
        if let Some(rtcp_at) = self.next_rtcp_report_at
            && now >= rtcp_at
        {
            self.next_rtcp_report_at = Some(now + RTCP_REPORT_INTERVAL);
            if !self.transport.can_send_media_at(now) {
                return Ok(false);
            }
            self.send_periodic_rtcp_reports(now)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn set_bound_udp(&mut self, v4: SocketAddr, v6: SocketAddr) {
        self.bound_udp = Some((v4, v6));
    }

    pub(crate) fn handle_udp_packet(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        local: SocketAddr,
        src_addr: SocketAddr,
        data: &[u8],
        previous: Option<u64>,
    ) -> WebRtcClientResult<()> {
        let input = match previous {
            Some(restart) => TransportInput::DrainingUdp {
                restart,
                local,
                src_addr,
                data,
            },
            None => TransportInput::Packet {
                transport_id,
                src_addr,
                data,
            },
        };
        self.handle_packet_input(now, input, Some(local))
    }

    /// Process an incoming UDP datagram or RFC 4571 TCP frame on `(transport_id, src_addr)`.
    pub fn handle_packet(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        src_addr: SocketAddr,
        data: &[u8],
    ) -> WebRtcClientResult<()> {
        self.handle_packet_input(
            now,
            TransportInput::Packet {
                transport_id,
                src_addr,
                data,
            },
            None,
        )
    }

    fn handle_packet_input(
        &mut self,
        now: Instant,
        input: TransportInput<'_>,
        local: Option<SocketAddr>,
    ) -> WebRtcClientResult<()> {
        self.drive_transport(now, input)?;
        while let Some(packet) = self.transport.pop_received() {
            if let Some(local) = local
                && matches!(packet.transport_id, TransportId::UdpV4 | TransportId::UdpV6)
            {
                let wire = RtpWireTransport::Udp {
                    local,
                    remote: packet.src_addr,
                };
                self.handle_media_on(now, packet, wire)?;
            } else {
                self.handle_media(now, packet)?;
            }
        }
        while let Some(app_data) = self.transport.pop_received_app_data() {
            if T::ENABLED
                && let Some(dc) = &self.negotiated.datachannel
            {
                self.tap.on_event(
                    now,
                    TapEvent::TransportUnit {
                        id: self.tap_seq.next_unit_id(),
                        direction: TapDir::Rx,
                        kind: TapTransportKind::Sctp {
                            local_port: dc.local_sctp_port,
                            remote_port: dc.remote_sctp_port,
                        },
                        payload: app_data.clone(),
                    },
                );
            }
            if let Some(sctp) = self.sctp.as_mut()
                && let Err(err) = sctp.handle_packet(now, &app_data)
                && let Some(count) = self.sctp_rx_failures.record_at(now)
            {
                log_failure!(
                    WARN,
                    "webrtc.client.sctp.rx",
                    &err,
                    yams_diagnostics::reason!("webrtc.sctp_rx"),
                    "SCTP packet handling failed",
                    count = count
                );
            }
        }
        self.drain_sctp_events();
        self.drain_sctp_outbound(now)?;
        Ok(())
    }

    /// Send a DataChannel message (lazily opening/queuing across the SCTP handshake).
    pub fn send_datachannel_message(
        &mut self,
        now: Instant,
        label: &str,
        protocol: &str,
        payload: DataChannelPayload,
    ) -> WebRtcClientResult<bool> {
        let Some(sctp) = self.sctp.as_mut() else {
            return Ok(false);
        };
        let queued = sctp.send_or_queue(now, label, protocol, payload)?;
        self.drain_sctp_outbound(now)?;
        Ok(queued)
    }

    fn drain_sctp_events(&mut self) {
        let Some(sctp) = self.sctp.as_mut() else {
            return;
        };
        while let Some(ev) = sctp.pop_event() {
            if let DataChannelEvent::Message(msg) = ev {
                self.events.push_back(WebRtcClientEvent::DataMessage(msg));
            }
        }
    }

    pub(crate) fn drain_sctp_outbound(&mut self, now: Instant) -> WebRtcClientResult<()> {
        if !self.transport.can_send_media_at(now) {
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
            if T::ENABLED
                && let Some(dc) = &self.negotiated.datachannel
            {
                self.tap.on_event(
                    now,
                    TapEvent::TransportUnit {
                        id: self.tap_seq.next_unit_id(),
                        direction: TapDir::Tx,
                        kind: TapTransportKind::Sctp {
                            local_port: dc.local_sctp_port,
                            remote_port: dc.remote_sctp_port,
                        },
                        payload: pkt.clone(),
                    },
                );
            }
            let _ = self.transport.send_app_data(now, &pkt)?;
        }
        let has_more = self
            .sctp
            .as_ref()
            .is_some_and(SctpDataChannelEngine::has_pending_outbound);
        self.sctp_drain_pending = has_more.then_some(now);
        Ok(())
    }

    fn drive_transport(
        &mut self,
        now: Instant,
        input: TransportInput<'_>,
    ) -> WebRtcClientResult<()> {
        let was_ready = self.can_send_media();
        let mut closed = None;
        let result = self.transport.drive(now, input, |event| match event {
            TransportEvent::IceReceived {
                src_addr,
                data,
                from_turn: false,
                ..
            } if T::ENABLED => {
                trace_stun(&mut self.tap, now, TapDir::Rx, src_addr, data);
            }
            TransportEvent::IcePoll { poll, .. } => {
                if T::ENABLED {
                    for tx in &poll.transmits {
                        trace_stun(&mut self.tap, now, TapDir::Tx, tx.dst, &tx.bytes);
                    }
                }
                let mut rtt = None;
                for event in &poll.events {
                    match event {
                        IceEvent::StunRttSample(sample) => rtt = Some(*sample),
                        IceEvent::LocalCandidateGathered(candidate) => {
                            self.events
                                .push_back(WebRtcClientEvent::TrickleLocalCandidate(
                                    candidate.clone(),
                                ));
                        }
                        IceEvent::SelectedPairUpdated { current, .. } => {
                            let selected = SelectedIcePair::from(current);
                            self.selected_ice_pair = Some(selected);
                            if !T::ENABLED {
                                continue;
                            }
                            self.tap.on_event(
                                now,
                                TapEvent::Handshake(TapHandshakeEvent::IcePairCheck {
                                    local_cand: format!(
                                        "{} {} ({})",
                                        selected.transport, selected.family, selected.local_type
                                    ),
                                    remote_cand: format!(
                                        "{} ({})",
                                        selected.family, selected.remote_type
                                    ),
                                    direction: TapDir::Rx,
                                    rtt,
                                    nominated: current.nominated,
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            }
            TransportEvent::TurnData { peer_addr, data } if T::ENABLED => {
                self.tap.on_event(
                    now,
                    TapEvent::TransportUnit {
                        id: self.tap_seq.next_unit_id(),
                        direction: TapDir::Rx,
                        kind: TapTransportKind::TurnData {
                            peer_addr,
                            channel_number: None,
                        },
                        payload: Bytes::copy_from_slice(data),
                    },
                );
            }
            TransportEvent::Established {
                protocol_version,
                profile,
                peer_fingerprint,
                peer_cert_len,
                keying_material,
                ..
            } => {
                if T::ENABLED {
                    let srtp_keying_material =
                        self.tap.wants_keylog().then(|| keying_material.to_vec());
                    self.tap.on_event(
                        now,
                        TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished {
                            protocol_version,
                            srtp_profile: srtp_profile_name(profile).to_owned(),
                            peer_fingerprint: peer_fingerprint.to_owned(),
                            peer_cert_len,
                            srtp_keying_material,
                        }),
                    );
                }
                self.events.push_back(WebRtcClientEvent::MediaEstablished);
            }
            TransportEvent::AppDataDropped { dropped, limit } => {
                self.events
                    .push_back(WebRtcClientEvent::AppDataDropped { dropped, limit });
            }
            TransportEvent::Closed(reason) => closed = Some(reason),
            _ => {}
        });
        if let Some(reason) = closed {
            self.on_transport_closed(now, reason);
        }
        result?;
        if !was_ready && self.can_send_media() {
            self.next_maintenance_at = Some(now + MAINTENANCE_INTERVAL);
            self.next_rtcp_report_at = Some(now + RTCP_REPORT_INTERVAL);
            self.request_initial_keyframe(now);
            if !self.transport.is_dtls_server()
                && let Some(sctp) = self.sctp.as_mut()
            {
                let _ = sctp.connect(now);
            }
            self.drain_sctp_outbound(now)?;
        }
        Ok(())
    }

    /// HTTP and socket errors can end playback before a transport close
    /// event. Only complete access units preceding any gap may be delivered.
    pub(crate) fn take_playout_prefix(&mut self) -> VecDeque<SequencedMediaFrame> {
        self.playout.finish(&mut self.events);
        self.events
            .drain(..)
            .take_while(|event| !matches!(event, WebRtcClientEvent::RtpDiscontinuity { .. }))
            .filter_map(|event| match event {
                WebRtcClientEvent::MediaFrame(item) => Some(*item),
                _ => None,
            })
            .collect()
    }

    fn on_transport_closed(&mut self, now: Instant, reason: CloseReason) {
        if reason == CloseReason::CloseNotify {
            self.finish_whep_ingest(now);
        }
        self.playout.finish(&mut self.events);
        self.events.push_back(WebRtcClientEvent::Closed(reason));
    }

    fn wire_transport_for(
        &self,
        transport_id: TransportId,
        peer_addr: SocketAddr,
    ) -> RtpWireTransport {
        match transport_id {
            TransportId::Tcp(conn_id) => RtpWireTransport::TcpInterleaved {
                channel: (conn_id & 0xFF) as u8,
            },
            other => {
                let local = match (other, self.bound_udp) {
                    (TransportId::UdpV4, Some((v4, _))) => v4,
                    (TransportId::UdpV6, Some((_, v6))) => v6,
                    // A Sans-I/O caller without socket metadata has not
                    // established which advertised IP was actually used.
                    (TransportId::UdpV4, None) => SocketAddr::from(([0; 4], 0)),
                    (TransportId::UdpV6, None) => SocketAddr::from(([0; 8], 0)),
                    _ => self
                        .ice()
                        .local_addr_for(other)
                        .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)),
                };
                RtpWireTransport::Udp {
                    local,
                    remote: peer_addr,
                }
            }
        }
    }

    fn active_wire_transport(&self) -> RtpWireTransport {
        match self.ice().selected_pair() {
            Some(sel) => {
                let mut wire = self.wire_transport_for(sel.transport_id, sel.peer_addr);
                if let RtpWireTransport::Udp { local, .. } = &mut wire
                    && let Some(port) = self.transport.media_udp_port()
                {
                    // Rebinding preserves the bind interface but rotates the port.
                    local.set_port(port);
                }
                wire
            }
            None => RtpWireTransport::Udp {
                local: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                remote: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            },
        }
    }

    fn handle_media(&mut self, now: Instant, packet: ReceivedMedia) -> WebRtcClientResult<()> {
        let wire = self.wire_transport_for(packet.transport_id, packet.src_addr);
        self.handle_media_on(now, packet, wire)
    }

    fn handle_media_on(
        &mut self,
        now: Instant,
        packet: ReceivedMedia,
        wire_transport: RtpWireTransport,
    ) -> WebRtcClientResult<()> {
        let ReceivedMedia {
            is_rtcp, plaintext, ..
        } = packet;
        let plaintext = match plaintext {
            Ok(pt) => pt,
            Err(e) => {
                if let Some(count) = self.invalid_srtp.record_at(now) {
                    log_failure!(
                        DEBUG,
                        "webrtc.unprotect",
                        &e,
                        e.diagnostic_or("webrtc.srtp"),
                        "Dropping invalid or replayed packet",
                        is_rtcp = is_rtcp,
                        count = count
                    );
                }
                return Ok(());
            }
        };
        if is_rtcp && T::ENABLED {
            let id = self.tap_seq.next_unit_id();
            self.tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Rx,
                    kind: TapTransportKind::Rtcp {
                        transport: wire_transport,
                    },
                    payload: Bytes::copy_from_slice(&plaintext),
                },
            );
        }

        if is_rtcp {
            let (compound, feedback_events) =
                match self.mux_engine.on_incoming_rtcp(&plaintext, now) {
                    Ok(out) => out,
                    Err(e) => {
                        if let Some(count) = self.invalid_rtcp.record_at(now) {
                            log_failure!(
                                DEBUG,
                                "webrtc.demux",
                                &e,
                                e.diagnostic_or("webrtc.rtcp"),
                                "Dropping malformed decrypted packet",
                                is_rtcp = true,
                                bytes = plaintext.len(),
                                count = count
                            );
                        }
                        return Ok(());
                    }
                };
            self.playout.on_report(now, &compound, &mut self.events);
            for ev in feedback_events {
                self.handle_rtcp_feedback(now, ev)?;
            }
        } else {
            // The transport SSRC alone cannot identify the primary on BUNDLE.
            // Admit media and repair traffic before touching loss detection.
            let rtp_pkt = match RtpMuxedEngine::parse_incoming_rtp(&plaintext) {
                Ok(Some(pkt)) => pkt,
                Ok(None) => return Ok(()),
                Err(e) => {
                    if let Some(count) = self.invalid_rtp.record_at(now) {
                        log_failure!(
                            DEBUG,
                            "webrtc.demux",
                            &e,
                            e.diagnostic_or("webrtc.rtp"),
                            "Dropping malformed decrypted packet",
                            is_rtcp = false,
                            bytes = plaintext.len(),
                            count = count
                        );
                    }
                    return Ok(());
                }
            };
            let is_rtx = self
                .negotiated
                .video
                .as_ref()
                .and_then(|v| v.rtx)
                .is_some_and(|r| rtp_pkt.header.payload_type() == r.payload_type);

            let unit_id = if T::ENABLED {
                let id = self.tap_seq.next_unit_id();
                self.tap.on_event(
                    now,
                    TapEvent::TransportUnit {
                        id,
                        direction: TapDir::Rx,
                        kind: TapTransportKind::Rtp {
                            transport: wire_transport,
                            ssrc: rtp_pkt.header.ssrc,
                            payload_type: rtp_pkt.header.payload_type(),
                            seq: rtp_pkt.header.sequence_number,
                            timestamp: rtp_pkt.header.timestamp,
                            marker: rtp_pkt.header.marker,
                            is_rtx,
                        },
                        payload: Bytes::copy_from_slice(&plaintext),
                    },
                );
                id
            } else {
                TapUnitId(0)
            };

            if self.negotiated.role == SessionRole::WhepPlay {
                self.handle_incoming_whep_rtp(now, rtp_pkt, is_rtx, unit_id)?;
            }
        }

        Ok(())
    }

    fn send_rtp_packet(
        &mut self,
        now: Instant,
        pkt: &RtpTrivialPacket,
        record_history: bool,
        is_rtx: bool,
    ) -> WebRtcClientResult<(bool, Option<TapUnitId>)> {
        if !self.can_send_media() {
            return Ok((false, None));
        }
        let raw = pkt.encode_to_bytes()?;
        if self
            .transport
            .send_media_packet(now, &raw, self.mtu, record_history.then_some(pkt))?
            .is_none()
        {
            return Ok((false, None));
        }
        let unit_id = if T::ENABLED {
            let id = self.tap_seq.next_unit_id();
            let transport = self.active_wire_transport();
            self.tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Tx,
                    kind: TapTransportKind::Rtp {
                        transport,
                        ssrc: pkt.header.ssrc,
                        payload_type: pkt.header.payload_type(),
                        seq: pkt.header.sequence_number,
                        timestamp: pkt.header.timestamp,
                        marker: pkt.header.marker,
                        is_rtx,
                    },
                    payload: raw.clone(),
                },
            );
            Some(id)
        } else {
            None
        };

        Ok((true, unit_id))
    }

    fn send_rtcp_compound(
        &mut self,
        now: Instant,
        compound: &RtcpCompoundPacket,
    ) -> WebRtcClientResult<bool> {
        if !self.can_send_media() {
            return Ok(false);
        }
        let raw = compound.encode_to_bytes()?;
        let sent = self.transport.send_rtcp(now, &raw)?;
        if sent && T::ENABLED {
            let id = self.tap_seq.next_unit_id();
            let transport = self.active_wire_transport();
            self.tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Tx,
                    kind: TapTransportKind::Rtcp { transport },
                    payload: raw,
                },
            );
        }
        Ok(sent)
    }

    /// Reference to the session's self-signed DTLS certificate.
    #[inline]
    pub fn certificate(&self) -> &WebRtcCertificate {
        &self.cert
    }
}

fn trace_stun(
    tap: &mut impl WireTap,
    now: Instant,
    direction: TapDir,
    peer_addr: SocketAddr,
    data: &[u8],
) {
    if data.len() < 20 || demux_packet(data) != DemuxKind::Stun {
        return;
    }
    let mut tx_id = [0; 12];
    tx_id.copy_from_slice(&data[8..20]);
    tap.on_event(
        now,
        TapEvent::Handshake(TapHandshakeEvent::StunTransaction {
            tx_id,
            direction,
            peer_addr,
            is_retransmit: false,
            rtt: None,
            raw: Bytes::copy_from_slice(data),
        }),
    );
}

#[cfg(test)]
mod tests;
