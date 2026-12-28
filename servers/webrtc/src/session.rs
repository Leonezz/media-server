//! Thin async Tokio socket & `StreamCenter` driver around the pure Sans-I/O [`WebRtcPeerEngine`].

use std::{
    collections::HashMap,
    future::pending,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Instant,
};
use webrtc_signaling::{
    WebRtcPatchPayload, WebRtcPatchSessionResponse, WebRtcSelectLayerResponse, WebRtcSignalingError,
};

use dimpl::DtlsCertificate;
use futures::future::BoxFuture;
use rtp_session::clock::ClockAnchor;
use server_utils::auth::{AuthError, AuthorizedRequest, ResourceIntent};
use server_utils::playback::LiveSubscription;
use stream_center::{
    control::StreamControl,
    errors::{StreamCenterError, StreamCenterResult},
    events::{PrimaryCodecs, Publication, PublishError, TimedDataMessage},
    gop::MediaFrame,
};
use tokio::{net::UdpSocket, sync::mpsc, time};
use yams_diagnostics::{
    Diagnostic, FailureCount, Reason, ResultExt, frame, log_failure, reason, with_context,
};

use crate::{
    engine::{IcePatchCondition, WebRtcPeerEngine, WebRtcPeerEvent},
    errors::{WebRtcServerError, WebRtcServerResult},
    ice::IceAgent,
    negotiate::NegotiatedSession,
    obs::WebRtcSessionObs,
    transport::TransportId,
};
use webrtc_transport::{
    BoundUdpSockets, IceTunnelEvent, IceTunnelPool, TcpSend, TcpWrite, WriteError, WriteQueue,
};

mod answer;
mod diagnostics;
pub(crate) use diagnostics::report_peer_diagnostics;
mod selection;

use answer::PendingAnswer;
use selection::LayerSelections;

/// Incoming UDP or ICE-TCP packet delivered from `WebRtcServer` to a specific `WebRtcSession`.
pub struct IncomingPacket {
    pub transport_id: TransportId,
    pub src_addr: SocketAddr,
    pub tcp_tx: Option<mpsc::Sender<TcpWrite>>,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for IncomingPacket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IncomingPacket")
            .field("transport_id", &self.transport_id)
            .field("bytes", &self.data.len())
            .finish_non_exhaustive()
    }
}

/// Control messages sent from `WebRtcServer` to a running `WebRtcSession`.
pub enum SessionCommand {
    Packet(IncomingPacket),
    Patch {
        authorization: Box<AuthorizedRequest<ResourceIntent>>,
        if_match: Option<String>,
        payload: WebRtcPatchPayload,
        responder: webrtc_signaling::server::Responder<WebRtcPatchSessionResponse>,
    },
    SelectLayer {
        encoding_id: Option<String>,
        responder: webrtc_signaling::server::Responder<WebRtcSelectLayerResponse>,
    },
    Close,
}

impl SessionCommand {
    fn reject_closed(self) {
        let error = WebRtcSignalingError::NotFound("session closed".into());
        match self {
            Self::Patch { responder, .. } => {
                let _ = responder.send(Err(error));
            }
            Self::SelectLayer { responder, .. } => {
                let _ = responder.send(Err(error));
            }
            Self::Packet(_) | Self::Close => {}
        }
    }
}

// Command data can include a client-supplied If-Match value or a full packet.
impl std::fmt::Debug for SessionCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Packet(_) => "Packet(..)",
            Self::Patch { .. } => "Patch { .. }",
            Self::SelectLayer { .. } => "SelectLayer { .. }",
            Self::Close => "Close",
        })
    }
}

/// Notification sent by `WebRtcSession` back to `WebRtcServer` for routing table maintenance.
pub enum SessionNotify {
    PeerAddrBound {
        session_id: String,
        peer_addr: SocketAddr,
    },
    PeerAddrUnbound {
        session_id: String,
    },
    UfragRotated {
        session_id: String,
        new_ufrag: String,
        previous_udp: Option<(SocketAddr, Instant)>,
    },
    UfragRetired {
        session_id: String,
        old_ufrag: String,
    },
}

impl SessionNotify {
    fn kind(&self) -> &'static str {
        match self {
            Self::PeerAddrBound { .. } => "bind_peer",
            Self::PeerAddrUnbound { .. } => "unbind_peer",
            Self::UfragRotated { .. } => "rotate_ufrag",
            Self::UfragRetired { .. } => "retire_ufrag",
        }
    }
}

impl std::fmt::Debug for SessionNotify {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.kind())
    }
}

#[with_context]
#[derive(Debug, thiserror::Error)]
#[error("WebRTC session failed ({})", self.close_reason())]
enum SessionFailure {
    Write(#[from] WriteError),
    CloseNotify(#[source] WebRtcServerError),
    CloseRouteLost,
    Publish(#[from] PublishError),
    #[context]
    Routing,
    #[context]
    LayerReconciliation,
    MissingTurnSocket,
}

impl SessionFailure {
    fn close_reason(&self) -> &'static str {
        match self {
            Self::Write(error) => error.reason(),
            Self::CloseNotify(_) => "dtls_close_failed",
            Self::CloseRouteLost => "dtls_close_route_lost",
            Self::Publish(PublishError::Full(_)) => "publication_config_full",
            Self::Publish(PublishError::FrameTooLarge(_)) => "publication_frame_too_large",
            Self::Publish(PublishError::Closed(_)) => "publication_closed",
            Self::Routing(_) => "routing_overload",
            Self::LayerReconciliation(_) => "layer_selection_timeout",
            Self::MissingTurnSocket => "turn_socket_missing",
        }
    }

    fn report(self, session_id: &str) -> &'static str {
        let reason = self.close_reason();
        log_failure!(
            WARN,
            "webrtc.session",
            &self,
            Reason::new(reason),
            "WebRTC session failed",
            session_id = session_id,
            reason = reason
        );
        reason
    }
}

#[derive(Default)]
struct SessionFailures {
    packets: FailureCount,
    turn_packets: FailureCount,
    turn_reads: FailureCount,
    timers: FailureCount,
    egress: FailureCount,
    publisher_pli: FailureCount,
    upstream_pli: FailureCount,
    publish_drops: FailureCount,
}

/// Closing sends the cleanup command and waits for acknowledgement from
/// the owner of this exact publication or subscription. Bound that wait,
/// including the fallback after an unexpected session task exit.
#[with_context]
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReleaseError {
    #[context]
    #[error("WebRTC resource release failed")]
    Center,
    #[context]
    #[error("WebRTC resource release timed out")]
    Deadline,
}

pub(crate) async fn settle_release(
    release: impl Future<Output = StreamCenterResult<()>>,
) -> Result<(), ReleaseError> {
    const TIMEOUT_MS: u64 = 10_000;
    time::timeout(std::time::Duration::from_millis(TIMEOUT_MS), release)
        .await
        .ctx(ReleaseError::Deadline, |_| {
            frame!("webrtc.release", timeout_ms = TIMEOUT_MS)
                .with_reason(reason!("webrtc.release_timeout"))
        })?
        .ctx(ReleaseError::Center, |error| {
            frame!("webrtc.release").with_reason(error.reason())
        })
}

pub enum StreamHandle {
    Publish(Publication),
    Subscribe(Box<LiveSubscription>),
}

pub struct WebRtcSession {
    pub(crate) cancel: tokio_util::sync::CancellationToken,
    session_id: String,
    engine: WebRtcPeerEngine,
    udp_sockets: BoundUdpSockets,
    /// Dedicated per-session ephemeral UDP socket used only for `Client <-> TURN Server` legs
    /// in `IceMode::Full`, avoiding `437 Allocation Mismatch` across concurrent sessions.
    turn_udp_v4: Option<Arc<UdpSocket>>,
    turn_udp_v6: Option<Arc<UdpSocket>>,
    ice_tls: yams_net::tls::ClientTlsConfig,
    tunnels: IceTunnelPool,
    tcp_senders: HashMap<u64, mpsc::Sender<TcpWrite>>,
    notify_tx: mpsc::Sender<SessionNotify>,
    cmd_rx: mpsc::Receiver<SessionCommand>,
    stream_handle: StreamHandle,
    track_change: Option<BoxFuture<'static, Option<PrimaryCodecs>>>,
    failures: SessionFailures,
}

impl WebRtcSession {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: String,
        ice: IceAgent,
        cert: DtlsCertificate,
        negotiated: NegotiatedSession,
        udp_sockets: BoundUdpSockets,
        notify_tx: mpsc::Sender<SessionNotify>,
        cmd_rx: mpsc::Receiver<SessionCommand>,
        stream_handle: StreamHandle,
        obs: WebRtcSessionObs,
    ) -> WebRtcServerResult<Self> {
        let whep_initial_layers = match &stream_handle {
            StreamHandle::Subscribe(sub) => (
                sub.available_layers().to_vec(),
                sub.initial_target_layer().map(str::to_owned),
            ),
            StreamHandle::Publish(_) => (Vec::new(), None),
        };
        let mut turn_udp_v4 = None;
        let mut turn_udp_v6 = None;
        for addr in ice.turn_server_addresses() {
            let socket = if addr.is_ipv4() {
                &mut turn_udp_v4
            } else {
                &mut turn_udp_v6
            };
            if socket.is_none() {
                *socket = Some(Arc::new(bind_ephemeral_turn_udp(addr.is_ipv6())?));
            }
        }
        let mut engine = WebRtcPeerEngine::new(
            session_id.clone(),
            ClockAnchor::now(),
            ice,
            cert,
            negotiated,
            whep_initial_layers,
            obs,
        )?;
        // Drain any initial Opus `AudioConfig` queued at construction time.
        while let Some(ev) = engine.pop_event() {
            if let WebRtcPeerEvent::IngressMediaFrame(frame) = ev
                && let StreamHandle::Publish(ref publication) = stream_handle
            {
                publication.try_send(frame).map_err(|error| match error {
                    PublishError::Full(_) => StreamCenterError::Busy,
                    PublishError::FrameTooLarge(_) => StreamCenterError::RequestTooLarge,
                    PublishError::Closed(_) => StreamCenterError::Closed,
                })?;
            }
        }

        Ok(Self {
            cancel: tokio_util::sync::CancellationToken::new(),
            session_id,
            engine,
            udp_sockets,
            turn_udp_v4,
            turn_udp_v6,
            ice_tls: yams_net::tls::ClientTlsConfig::default(),
            tunnels: IceTunnelPool::empty(),
            tcp_senders: HashMap::new(),
            notify_tx,
            cmd_rx,
            stream_handle,
            track_change: None,
            failures: SessionFailures::default(),
        })
    }

    pub(crate) fn with_ice_tls(mut self, ice_tls: yams_net::tls::ClientTlsConfig) -> Self {
        self.ice_tls = ice_tls;
        self
    }

    pub(crate) fn follow_tracks(
        &mut self,
        change: impl Future<Output = Option<PrimaryCodecs>> + Send + 'static,
    ) {
        self.track_change = Some(Box::pin(change));
    }

    pub(crate) fn lifetime(&self) -> stream_center::events::ResourceLifetime {
        match &self.stream_handle {
            StreamHandle::Publish(p) => p.lifetime(),
            StreamHandle::Subscribe(s) => s.lifetime(),
        }
    }

    #[cfg(test)]
    pub(crate) async fn run(self) {
        self.run_until(tokio_util::sync::CancellationToken::new(), None)
            .await
            .unwrap();
    }
    pub(crate) async fn run_until(
        mut self,
        shutdown: tokio_util::sync::CancellationToken,
        expiry: Option<tokio::time::Instant>,
    ) -> Result<(), ReleaseError> {
        let expired = async move {
            match expiry {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(expired);
        let mut selections = LayerSelections::default();
        let mut answer = None;
        let mut outbound = WriteQueue::default();
        let mut track_change = self.track_change.take();

        if self.engine.ice().mode() == webrtc_proto::types::IceMode::Full
            && !self.engine.ice().ice_servers().is_empty()
        {
            let pool = IceTunnelPool::connect(self.engine.ice().ice_servers(), &self.ice_tls).await;
            if !pool.is_empty() {
                pool.register_on(self.engine.ice_mut());
                self.tunnels = pool;
            }
        }
        if let Err(err) = self.engine.start(Instant::now()) {
            log_failure!(
                WARN,
                "webrtc.start",
                &err,
                err.diagnostic_or("webrtc.start"),
                "Session engine failed to start",
                session_id = self.session_id.as_str()
            );
            self.reject_commands();
            return self.cleanup(Some("engine_start_failed")).await;
        }

        let mut turn_buf = if self.turn_udp_v4.is_some() || self.turn_udp_v6.is_some() {
            vec![0u8; 65536]
        } else {
            Vec::new()
        };

        let close_override = loop {
            if expiry.is_some_and(|d| d <= tokio::time::Instant::now()) {
                break Some("grant_expired");
            }
            if self.cancel.is_cancelled() {
                break Some("client_delete");
            }
            if shutdown.is_cancelled() {
                break Some("server_shutdown");
            }
            if let Err(error) = self.drain_engine(&mut outbound) {
                break Some(error.report(&self.session_id));
            }
            // The write above may have committed a source's first RTP
            // packet, making its initial SR due *now*. Do not race that SR
            // against another immediately-ready replay item or a freshly
            // registered Tokio timer. One bounded timer pass suffices.
            let now = Instant::now();
            if self.engine.poll_timeout().is_some_and(|due| due <= now) {
                self.drive_timers(now);
                if let Err(error) = self.drain_engine(&mut outbound) {
                    break Some(error.report(&self.session_id));
                }
            }
            if self.engine.is_closed() {
                break None;
            }
            let next_deadline = self.engine.poll_timeout();
            let turn_v4 = self.turn_udp_v4.clone();
            let turn_v6 = self.turn_udp_v6.clone();

            let continuing = self.engine.has_pending_egress();
            // Polling the subscription consumes its replay cursor. Keep it with
            // StreamCenter (including its Live limits and recovery) until the
            // peer can actually protect and route media. WHIP control, ICE,
            // DTLS, SCTP, PATCH, timers and cancellation remain independent.
            let writable = self.engine.can_send_media()
                && outbound.can_queue_media()
                && self.tunnels.can_queue_media();
            let receive_stream =
                matches!(self.stream_handle, StreamHandle::Publish(_)) || (!continuing && writable);
            // A continuously ready packet channel must not starve media or timers.
            tokio::select! {
                _=self.cancel.cancelled()=>break Some("client_delete"),
                _=shutdown.cancelled()=>break Some("server_shutdown"),
                _=&mut expired=>break Some("grant_expired"),
                change = async { track_change.as_mut().expect("armed track monitor").await },
                    if track_change.is_some() && self.engine.active_route().is_some() => {
                    track_change = None;
                    // Sender shutdown is handled by the ordinary media EOF.
                    if change.is_some() {
                        break Some(self.notify_whep_end(&mut outbound, &shutdown, &mut expired, "source_tracks_changed").await);
                    }
                }
                reply = selections.next() => {
                    if let Err(error) = selections.complete(&mut self, reply) {
                        break Some(error.report(&self.session_id));
                    }
                },
                result = PendingAnswer::wait(&mut answer) => {
                    answer.take().expect("validation has a pending answer").complete(&mut self, result);
                }
                result = outbound.flush_one() => {
                    if let Some((packet, at)) = outbound.take_sent_rtp() { self.engine.record_sent_rtp(&packet, at); }
                    // flush_one already retires unselected failures. A failed
                    // receipt on the selected writer can arrive before the
                    // writer drops its receiver. Do not mask it as a stale probe.
                    let result = match self.engine.selected_transport() {
                        Some(TransportId::Tcp(_)) => result,
                        _ => self.check_write(&mut outbound, result),
                    };
                    if let Err(error) = result {
                        break Some(SessionFailure::Write(error).report(&self.session_id));
                    }
                }
                cmd = self.cmd_rx.recv() => {
                    if self.cancel.is_cancelled() {
                        if let Some(cmd) = cmd { cmd.reject_closed(); }
                        break Some("client_delete");
                    }
                    match cmd {
                        Some(SessionCommand::Packet(pkt)) => {
                            if let (TransportId::Tcp(conn_id), Some(tx)) = (pkt.transport_id, pkt.tcp_tx) {
                                self.tcp_senders.retain(|_, tx| !tx.is_closed());
                                self.tcp_senders.insert(conn_id, tx);
                            }
                            if let Err(err) = self.engine.handle_packet(
                                Instant::now(),
                                pkt.transport_id,
                                pkt.src_addr,
                                &pkt.data,
                            ) {
                                report_engine_error(&self.session_id, &mut self.failures.packets,
                                    "packet", self.engine.is_closed(), err);
                            }
                        }
                        Some(SessionCommand::Patch { if_match, payload, responder, authorization }) => {
                            self.patch(&mut answer, &authorization, if_match.as_deref(), payload, responder);
                        }
                        Some(SessionCommand::SelectLayer { ref responder, .. }) if responder.is_closed() => continue,
                        Some(SessionCommand::SelectLayer { encoding_id, responder }) => {
                            selections.enqueue(&self, encoding_id, responder);
                        }
                        Some(SessionCommand::Close) => {
                            break Some("client_delete");
                        }
                        None => {
                            break Some("server_shutdown");
                        }
                    }
                }
                event = self.tunnels.recv() => {
                    match event {
                        Ok(IceTunnelEvent::Packet(tid, src_addr, data)) => {
                            if let Err(err) = self.engine.handle_packet(Instant::now(), tid, src_addr, &data) {
                                report_engine_error(&self.session_id, &mut self.failures.turn_packets, "tunnel", self.engine.is_closed(), err);
                            }
                        }
                        Ok(IceTunnelEvent::Written(history, at)) => {
                            if let Some(packet) = history {
                                self.engine.record_sent_rtp(&packet, at);
                            }
                        }
                        Err(error) => break Some(SessionFailure::Write(error).report(&self.session_id)),
                    }
                }
                turn_recv = recv_turn(turn_v4.as_deref(), turn_v6.as_deref(), &mut turn_buf) => {
                    let (n, src_addr) = match turn_recv {
                        Ok(packet) => packet,
                        Err(err) => {
                            if !matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted)
                                && let Some(count) = self.failures.turn_reads.record() {
                                log_failure!(WARN, "webrtc.turn.receive", &err, err.diagnostic_or("webrtc.turn_io"),
                                    "TURN socket receive failed", session_id = self.session_id.as_str(), count = count);
                            }
                            continue;
                        }
                    };
                    if self.engine.is_turn_server(src_addr)
                        && let Err(err) = self.engine.handle_packet(
                            Instant::now(),
                            if src_addr.is_ipv4() { TransportId::UdpV4 } else { TransportId::UdpV6 },
                            src_addr,
                            &turn_buf[..n],
                        )
                    {
                        report_engine_error(&self.session_id, &mut self.failures.turn_packets, "turn", self.engine.is_closed(), err);
                    }
                }
                _ = sleep_until_optional(next_deadline) => {
                    self.drive_timers(Instant::now());
                }
                // Never prefetch another sample over an unfinished frame. A ready
                // continuation competes fairly with inbound packets and control.
                () = std::future::ready(()), if continuing && writable => {
                    if let Err(err) = self.engine.advance_egress(Instant::now()) {
                        report_engine_error(&self.session_id, &mut self.failures.egress, "egress_batch", self.engine.is_closed(), err);
                    }
                    tokio::task::yield_now().await;
                }
                stream_ev = recv_stream_event(&mut self.stream_handle), if receive_stream => {
                    match stream_ev {
                        StreamLoopEvent::PublishControl(Some(StreamControl::RequestKeyFrame)) => {
                            if let Err(err) = self.engine.request_publisher_keyframe(Instant::now(), None) {
                                report_engine_error(&self.session_id, &mut self.failures.publisher_pli, "pli", self.engine.is_closed(), err);
                            }
                        }
                        StreamLoopEvent::PublishControl(Some(StreamControl::RequestLayerKeyFrame { layer_id })) => {
                            if let Err(err) = self.engine.request_publisher_keyframe(Instant::now(), Some(&layer_id)) {
                                report_engine_error(&self.session_id, &mut self.failures.publisher_pli, "layer_pli", self.engine.is_closed(), err);
                            }
                        }
                        StreamLoopEvent::PublishControl(None) => break Some("publication_closed"),
                        StreamLoopEvent::SubscribeFrame(Ok(Some(media_frame))) => {
                            if let Err(err) = self.engine.push_egress_frame(Instant::now(), media_frame) {
                                report_engine_error(&self.session_id, &mut self.failures.egress, "egress_frame", self.engine.is_closed(), err);
                            }
                        }
                        StreamLoopEvent::SubscribeFrame(Err(err)) => {
                            log_failure!(WARN, "whep.subscription", &err, err.reason(), "WHEP subscription failed",
                                session_id = self.session_id.as_str());
                            break Some("stream_error");
                        }
                        StreamLoopEvent::SubscribeFrame(Ok(None)) => {
                            tracing::info!(session_id = %self.session_id, "stream source closed, ending WHEP session");
                            break Some(self.notify_whep_end(&mut outbound, &shutdown, &mut expired, "stream_closed").await);
                        }
                        StreamLoopEvent::SubscribeData(msg) => {
                            if let Err(err) = self.engine.send_data_message(Instant::now(), &msg) {
                                report_engine_error(&self.session_id, &mut self.failures.egress, "datachannel_tx", self.engine.is_closed(), err);
                            }
                        }
                        StreamLoopEvent::SubscribeDataClosed => {
                            tracing::debug!(
                                session_id = %self.session_id,
                                "sidecar data channel closed"
                            );
                        }
                    }
                }
            }
        };

        outbound.record_completed_tcp(|packet, at| self.engine.record_sent_rtp(packet, at));
        drop(outbound);
        self.tcp_senders.clear();
        self.reject_commands();
        let closed = || WebRtcSignalingError::NotFound("session closed".into());
        selections.fail_all(closed);
        if let Some(answer) = answer {
            answer.complete(&mut self, Err(closed()));
        }
        self.cleanup(close_override).await
    }

    // Both a clean EOF and a track change end the current SDP session. A source
    // can also close before the handshake, when no authenticated route exists.
    async fn notify_whep_end(
        &mut self,
        outbound: &mut WriteQueue,
        shutdown: &tokio_util::sync::CancellationToken,
        expired: impl Future<Output = ()>,
        normal: &'static str,
    ) -> &'static str {
        let Some(route) = self.engine.active_route() else {
            return normal;
        };
        let cancel = self.cancel.clone();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => "client_delete",
            _ = shutdown.cancelled() => "server_shutdown",
            _ = expired => "grant_expired",
            result = self.send_whep_close(outbound, route) => match result {
                Ok(()) => normal,
                Err(error) => error.report(&self.session_id),
            },
        }
    }

    async fn send_whep_close(
        &mut self,
        outbound: &mut WriteQueue,
        route: (TransportId, SocketAddr),
    ) -> Result<(), SessionFailure> {
        const TIMEOUT_MS: u64 = 500;
        time::timeout(std::time::Duration::from_millis(TIMEOUT_MS), async {
            if matches!(route.0, TransportId::IceTunnel(_) | TransportId::Tcp(_)) {
                // The first successful RTP write can make the first SR due
                // during EOF. Send it before queuing the DTLS close alert.
                if matches!(route.0, TransportId::Tcp(_)) {
                    outbound
                        .finish(Some(route), |packet, at| {
                            self.engine.record_sent_rtp(packet, at)
                        })
                        .await?;
                } else {
                    self.tunnels
                        .drain(|packet, at| self.engine.record_sent_rtp(packet, at))
                        .await?;
                }
                let now = Instant::now();
                if self.engine.poll_timeout().is_some_and(|due| due <= now) {
                    self.drive_timers(now);
                    self.drain_engine(outbound)?;
                }
            }
            if !self
                .engine
                .send_close_notify(Instant::now())
                .map_err(SessionFailure::CloseNotify)?
            {
                return Err(SessionFailure::CloseRouteLost);
            }
            self.drain_engine(outbound)?;
            self.tunnels
                .drain(|packet, at| self.engine.record_sent_rtp(packet, at))
                .await?;
            outbound
                .finish(Some(route), |packet, at| {
                    self.engine.record_sent_rtp(packet, at)
                })
                .await?;
            Ok(())
        })
        .await
        .ctx(WriteError::Timeout, |_| {
            frame!("whep.close_notify", timeout_ms = TIMEOUT_MS)
                .with_reason(reason!("webrtc.notify_timeout"))
        })?
    }

    fn reject_commands(&mut self) {
        self.cmd_rx.close();
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            cmd.reject_closed();
        }
    }

    fn patch(
        &mut self,
        answer: &mut Option<PendingAnswer>,
        authorization: &AuthorizedRequest<ResourceIntent>,
        if_match: Option<&str>,
        payload: WebRtcPatchPayload,
        responder: webrtc_signaling::server::Responder<WebRtcPatchSessionResponse>,
    ) {
        if responder.is_closed() {
            return;
        }
        if authorization.grant().is_expired() {
            let _ = responder.send(Err(WebRtcSignalingError::Forbidden));
            return;
        }
        let (body, condition) = match payload {
            WebRtcPatchPayload::AnswerSdp(sdp) => {
                PendingAnswer::start(
                    answer,
                    self,
                    if_match,
                    &sdp,
                    authorization.grant().expires_at,
                    responder,
                );
                return;
            }
            WebRtcPatchPayload::TrickleIceSdpFrag(body) => {
                (body, IcePatchCondition::Http(if_match))
            }
            WebRtcPatchPayload::WebSocketTrickle(body) => {
                (body, IcePatchCondition::WebSocket(if_match))
            }
        };
        if !responder.begin_mutation() {
            return;
        }
        let result = self
            .engine
            .handle_trickle(Instant::now(), condition, &body, || {
                authorization
                    .authorize_restart()
                    .map_err(|error| match error {
                        AuthError::Unavailable { .. } => WebRtcSignalingError::Unavailable,
                        _ => WebRtcSignalingError::Forbidden,
                    })
            });
        let _ = responder.send(result);
    }

    fn notify(&self, message: SessionNotify) -> Result<(), SessionFailure> {
        let kind = message.kind();
        self.notify_tx
            .try_send(message)
            .ctx(SessionFailure::Routing, |e| {
                let reason = match e {
                    mpsc::error::TrySendError::Full(_) => reason!("queue.full"),
                    mpsc::error::TrySendError::Closed(_) => reason!("queue.closed"),
                };
                frame!("webrtc.route", kind).with_reason(reason)
            })
    }

    fn drive_timers(&mut self, now: Instant) {
        if let Err(err) = self.engine.handle_timeout(now) {
            report_engine_error(
                &self.session_id,
                &mut self.failures.timers,
                "timer",
                self.engine.is_closed(),
                err,
            );
        }
    }

    fn drain_engine(&mut self, outbound: &mut WriteQueue) -> Result<(), SessionFailure> {
        report_peer_diagnostics(self.engine.diagnostics());
        while let Some((count, error)) = self.engine.pop_ice_failure() {
            log_failure!(
                WARN,
                "webrtc.ice",
                &error,
                reason!("webrtc.ice"),
                "ICE candidate operation failed",
                session_id = self.session_id.as_str(),
                count = count
            );
        }
        while let Some(ev) = self.engine.pop_event() {
            match ev {
                WebRtcPeerEvent::IngressMediaFrame(frame) => {
                    if let StreamHandle::Publish(ref publication) = self.stream_handle {
                        match publication.try_send(frame) {
                            Ok(()) => {}
                            Err(PublishError::Full(frame)) if !frame.is_sequence_header() => {
                                if let Some(count) = self.failures.publish_drops.record() {
                                    tracing::debug!(session_id = %self.session_id, operation = "whip.publish",
                                        code = "publication.full", count, "WHIP frame dropped");
                                }
                            }
                            Err(error) => return Err(error.into()),
                        }
                    }
                }
                WebRtcPeerEvent::IngressDataMessage(msg) => {
                    if let StreamHandle::Publish(ref publication) = self.stream_handle
                        && let Err(err) = publication.send_data_message(msg)
                        && let Some(count) = self.failures.publish_drops.record()
                    {
                        log_failure!(
                            DEBUG,
                            "whip.datachannel",
                            &err,
                            err.reason(),
                            "WHIP DataChannel message dropped",
                            session_id = self.session_id.as_str(),
                            count = count
                        );
                    }
                }
                WebRtcPeerEvent::RequestKeyFrame => {
                    if let StreamHandle::Subscribe(ref sub) = self.stream_handle
                        && let Err(err) = sub.request_keyframe()
                        && !matches!(err, StreamCenterError::TrackUnavailable)
                        && let Some(count) = self.failures.upstream_pli.record()
                    {
                        log_failure!(
                            DEBUG,
                            "whep.request_keyframe",
                            &err,
                            err.reason(),
                            "Upstream keyframe request failed",
                            session_id = self.session_id.as_str(),
                            count = count
                        );
                    }
                }
                WebRtcPeerEvent::PeerAddrBound(peer_addr) => {
                    if self.udp_sockets.socket_for(peer_addr).is_some() {
                        self.notify(SessionNotify::PeerAddrBound {
                            session_id: self.session_id.clone(),
                            peer_addr,
                        })?;
                    }
                }
                WebRtcPeerEvent::PeerAddrUnbound => {
                    self.notify(SessionNotify::PeerAddrUnbound {
                        session_id: self.session_id.clone(),
                    })?;
                }
                WebRtcPeerEvent::UfragRotated(new_ufrag) => {
                    // Each input is followed by a synchronous event drain, so
                    // this is still the original absolute restart deadline.
                    self.notify(SessionNotify::UfragRotated {
                        session_id: self.session_id.clone(),
                        new_ufrag,
                        previous_udp: self.engine.restarting_udp_media(),
                    })?;
                }
                WebRtcPeerEvent::UfragRetired(old_ufrag) => {
                    self.notify(SessionNotify::UfragRetired {
                        session_id: self.session_id.clone(),
                        old_ufrag,
                    })?;
                }
                WebRtcPeerEvent::AppDataDropped { dropped, limit } => {
                    tracing::warn!(
                        operation = "webrtc.dtls.app_data",
                        dropped,
                        limit,
                        "dropping DTLS app_data because pending queue is full"
                    );
                }
                WebRtcPeerEvent::Closed(_) => {}
            }
        }
        if let Err(err) = self.engine.drain_sctp_outbound(Instant::now()) {
            report_engine_error(
                &self.session_id,
                &mut self.failures.egress,
                "sctp_drain",
                self.engine.is_closed(),
                err,
            );
        }
        outbound.select(
            self.engine.selected_transport(),
            self.engine.ice().restart_count(),
        );
        outbound.record_completed_tcp(|packet, at| self.engine.record_sent_rtp(packet, at));
        self.tunnels.select(self.engine.ice().selected_route())?;
        while let Some(tx) = self.engine.pop_transmit() {
            match tx.transport_id {
                TransportId::Tcp(id) => {
                    let sent = self
                        .tcp_senders
                        .get(&id)
                        .ok_or(WriteError::Closed)
                        .and_then(|sender| {
                            outbound.send_tcp(id, sender, tx.bytes, tx.is_media, tx.history)
                        });
                    match sent {
                        Ok(TcpSend::Queued) => {}
                        Ok(TcpSend::Dropped(history)) => {
                            self.engine.on_tcp_media_dropped(history.as_deref())
                        }
                        Err(error) => self.check_write(outbound, Err(error))?,
                    }
                }
                TransportId::IceTunnel(slot) => {
                    self.tunnels.send(slot, tx.bytes, tx.history)?;
                }
                TransportId::UdpV4 | TransportId::UdpV6 | TransportId::TurnRelay(_) => {
                    let socket = if self.engine.is_turn_server(tx.dst) {
                        Some(
                            self.turn_socket_for(tx.dst)
                                .ok_or(SessionFailure::MissingTurnSocket)?,
                        )
                    } else {
                        self.udp_sockets.socket_for(tx.dst)
                    };
                    if let Some(socket) = socket {
                        outbound.send_udp(socket, tx.dst, tx.bytes, tx.is_media, tx.history)?;
                        if let Some((packet, at)) = outbound.take_sent_rtp() {
                            self.engine.record_sent_rtp(&packet, at);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn check_write(
        &self,
        outbound: &mut WriteQueue,
        result: Result<(), WriteError>,
    ) -> Result<(), WriteError> {
        match result {
            Err(WriteError::Closed) => {
                outbound.reconcile_tcp(self.engine.selected_transport(), |id| {
                    self.tcp_senders
                        .get(&id)
                        .is_some_and(|sender| !sender.is_closed())
                })
            }
            other => other,
        }
    }

    fn turn_socket_for(&self, dst: SocketAddr) -> Option<&Arc<UdpSocket>> {
        if dst.is_ipv4() {
            self.turn_udp_v4.as_ref()
        } else {
            self.turn_udp_v6.as_ref()
        }
    }

    async fn cleanup(mut self, reason_override: Option<&'static str>) -> Result<(), ReleaseError> {
        // A failed, cancelled or expired session must not keep writing while
        // waiting for the stream owner to acknowledge its release.
        drop(self.tunnels);
        self.engine.finish(Instant::now(), reason_override);
        match self.stream_handle {
            StreamHandle::Publish(publication) => settle_release(publication.close()).await,
            StreamHandle::Subscribe(subscription) => settle_release(subscription.close()).await,
        }
    }
}

fn report_engine_error(
    session_id: &str,
    failures: &mut FailureCount,
    stage: &'static str,
    closed: bool,
    error: WebRtcServerError,
) {
    if closed {
        log_failure!(
            WARN,
            "webrtc.engine",
            &error,
            error.diagnostic_or("webrtc.engine"),
            "Engine closed the session",
            session_id = session_id,
            stage = stage
        );
    } else if let Some(count) = failures.record() {
        log_failure!(
            DEBUG,
            "webrtc.engine",
            &error,
            error.diagnostic_or("webrtc.engine"),
            "Engine discarded input or output",
            session_id = session_id,
            stage = stage,
            count = count
        );
    }
}

fn bind_ephemeral_turn_udp(ipv6: bool) -> std::io::Result<UdpSocket> {
    let addr = if ipv6 {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    };
    webrtc_transport::bind_udp_socket(addr)
}

async fn recv_turn(
    v4: Option<&UdpSocket>,
    v6: Option<&UdpSocket>,
    buf: &mut [u8],
) -> std::io::Result<(usize, SocketAddr)> {
    // Wait for either socket without duplicating the 64 KiB receive buffer.
    async fn ready(socket: Option<&UdpSocket>) -> std::io::Result<&UdpSocket> {
        let Some(socket) = socket else {
            return pending().await;
        };
        socket.readable().await?;
        Ok(socket)
    }
    let socket = tokio::select! { s = ready(v4) => s?, s = ready(v6) => s? };
    socket.try_recv_from(buf)
}

enum StreamLoopEvent {
    PublishControl(Option<StreamControl>),
    SubscribeFrame(StreamCenterResult<Option<MediaFrame>>),
    SubscribeData(TimedDataMessage),
    SubscribeDataClosed,
}

async fn recv_stream_event(handle: &mut StreamHandle) -> StreamLoopEvent {
    match handle {
        StreamHandle::Publish(publication) => {
            StreamLoopEvent::PublishControl(publication.recv_control().await)
        }
        StreamHandle::Subscribe(subscription) => match subscription.recv_media_or_data().await {
            stream_center::events::SubscriptionEvent::Media(frame) => {
                StreamLoopEvent::SubscribeFrame(frame)
            }
            stream_center::events::SubscriptionEvent::Data(msg) => {
                StreamLoopEvent::SubscribeData(msg)
            }
            stream_center::events::SubscriptionEvent::DataClosed => {
                StreamLoopEvent::SubscribeDataClosed
            }
        },
    }
}

async fn sleep_until_optional(deadline: Option<Instant>) {
    match deadline {
        Some(d) => time::sleep_until(time::Instant::from_std(d)).await,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests;
