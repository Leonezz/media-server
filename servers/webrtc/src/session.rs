//! Thin async Tokio socket & `StreamCenter` driver around the pure Sans-I/O [`WebRtcPeerEngine`].

use std::{
    collections::HashMap,
    future::pending,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
    time::Instant,
};

use dimpl::DtlsCertificate;
use rtp_session::clock::ClockAnchor;
use server_utils::contracts::webrtc::{
    WebRtcPatchPayload, WebRtcPatchSessionResponse, WebRtcSelectLayerResponse, WebRtcSignalingError,
};
use socket2::{Domain, Protocol, Socket, Type};
use stream_center::{
    control::StreamControl,
    errors::StreamCenterError,
    events::{PublishResponse, StreamCenterEvent, SubscribeResponse},
    gop::MediaFrame,
    stream_source::StreamIdentifier,
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
    time,
};
use tokio_util::bytes::Bytes;
use uuid::Uuid;

use crate::{
    engine::{PeerTransmit, WebRtcPeerEngine, WebRtcPeerEvent},
    errors::WebRtcServerResult,
    ice::IceAgent,
    negotiate::NegotiatedSession,
    obs::WebRtcSessionObs,
    transport::{BoundUdpSockets, TransportId},
};

/// Incoming UDP or ICE-TCP packet delivered from `WebRtcServer` to a specific `WebRtcSession`.
#[derive(Debug)]
pub struct IncomingPacket {
    pub transport_id: TransportId,
    pub src_addr: SocketAddr,
    pub tcp_tx: Option<mpsc::Sender<Bytes>>,
    pub data: Vec<u8>,
}

/// Control messages sent from `WebRtcServer` to a running `WebRtcSession`.
#[derive(Debug)]
pub enum SessionCommand {
    Packet(IncomingPacket),
    Patch {
        if_match: Option<String>,
        payload: WebRtcPatchPayload,
        responder: oneshot::Sender<Result<WebRtcPatchSessionResponse, WebRtcSignalingError>>,
    },
    SelectLayer {
        encoding_id: Option<String>,
        responder: oneshot::Sender<Result<WebRtcSelectLayerResponse, WebRtcSignalingError>>,
    },
    Close,
}

/// Notification sent by `WebRtcSession` back to `WebRtcServer` for routing table maintenance.
#[derive(Debug)]
pub enum SessionNotify {
    PeerAddrBound {
        session_id: String,
        peer_addr: SocketAddr,
    },
    UfragRotated {
        session_id: String,
        new_ufrag: String,
    },
    UfragRetired {
        session_id: String,
        old_ufrag: String,
    },
    Closed {
        session_id: String,
        session_tag: u32,
        ufrags: Vec<String>,
        peer_addr: Option<SocketAddr>,
    },
}

pub enum StreamHandle {
    Publish(PublishResponse),
    Subscribe(SubscribeResponse),
}

pub struct WebRtcSession {
    session_id: String,
    stream_id: StreamIdentifier,
    engine: WebRtcPeerEngine,
    udp_sockets: BoundUdpSockets,
    /// Dedicated per-session ephemeral UDP socket used only for `Client <-> TURN Server` legs
    /// in `IceMode::Full`, avoiding `437 Allocation Mismatch` across concurrent sessions.
    turn_udp_v4: Option<Arc<UdpSocket>>,
    tcp_senders: HashMap<u64, mpsc::Sender<Bytes>>,
    stream_center_tx: mpsc::UnboundedSender<StreamCenterEvent>,
    notify_tx: mpsc::UnboundedSender<SessionNotify>,
    cmd_rx: mpsc::Receiver<SessionCommand>,
    stream_handle: StreamHandle,
}

impl WebRtcSession {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: String,
        stream_id: StreamIdentifier,
        ice: IceAgent,
        cert: DtlsCertificate,
        negotiated: NegotiatedSession,
        udp_sockets: BoundUdpSockets,
        stream_center_tx: mpsc::UnboundedSender<StreamCenterEvent>,
        notify_tx: mpsc::UnboundedSender<SessionNotify>,
        cmd_rx: mpsc::Receiver<SessionCommand>,
        stream_handle: StreamHandle,
        obs: WebRtcSessionObs,
    ) -> WebRtcServerResult<Self> {
        let whep_initial_layers = match &stream_handle {
            StreamHandle::Subscribe(sub) => {
                (sub.available_layers.clone(), sub.selected_layer.clone())
            }
            StreamHandle::Publish(_) => (Vec::new(), None),
        };
        let mut engine = WebRtcPeerEngine::new(
            session_id.clone(),
            ClockAnchor::now(),
            ice,
            cert,
            negotiated,
            whep_initial_layers,
            obs,
        )?;
        let turn_udp_v4 = if engine.has_turn_servers() {
            bind_ephemeral_turn_udp_v4().ok().map(Arc::new)
        } else {
            None
        };

        // Drain any initial Opus `AudioConfig` queued at construction time.
        while let Some(ev) = engine.pop_event() {
            if let WebRtcPeerEvent::IngressMediaFrame(frame) = ev
                && let StreamHandle::Publish(ref pub_resp) = stream_handle
            {
                let _ = pub_resp.frame_sender.try_send(frame);
            }
        }

        Ok(Self {
            session_id,
            stream_id,
            engine,
            udp_sockets,
            turn_udp_v4,
            tcp_senders: HashMap::new(),
            stream_center_tx,
            notify_tx,
            cmd_rx,
            stream_handle,
        })
    }

    pub async fn run(mut self) {
        let mut close_override: Option<&'static str> = None;

        if let Err(err) = self.engine.start(Instant::now()) {
            tracing::warn!(session_id = %self.session_id, "engine start error: {}", err);
        }
        self.drain_engine().await;

        let mut turn_buf = if self.turn_udp_v4.is_some() {
            vec![0u8; 65536]
        } else {
            Vec::new()
        };

        while !self.engine.is_closed() {
            let next_deadline = self.engine.poll_timeout();
            let turn_sock = self.turn_udp_v4.clone();

            tokio::select! {
                biased;

                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(SessionCommand::Packet(pkt)) => {
                            if let (TransportId::Tcp(conn_id), Some(tx)) = (pkt.transport_id, pkt.tcp_tx) {
                                self.tcp_senders.insert(conn_id, tx);
                            }
                            if let Err(err) = self.engine.handle_packet(
                                Instant::now(),
                                pkt.transport_id,
                                pkt.src_addr,
                                &pkt.data,
                            ) {
                                tracing::warn!(session_id = %self.session_id, "packet handling error: {}", err);
                            }
                            self.drain_engine().await;
                        }
                        Some(SessionCommand::Patch { if_match, payload, responder }) => {
                            let res = self.engine.handle_patch(Instant::now(), if_match, payload);
                            let _ = responder.send(res);
                            self.drain_engine().await;
                        }
                        Some(SessionCommand::SelectLayer { encoding_id, responder }) => {
                            let res = self.handle_select_layer(encoding_id).await;
                            let _ = responder.send(res);
                        }
                        Some(SessionCommand::Close) => {
                            close_override = Some("client_delete");
                            break;
                        }
                        None => {
                            close_override = Some("server_shutdown");
                            break;
                        }
                    }
                }
                turn_recv = recv_optional_udp(turn_sock.as_deref(), &mut turn_buf) => {
                    if let Ok((n, src_addr)) = turn_recv {
                        if let Err(err) = self.engine.handle_packet(
                            Instant::now(),
                            TransportId::UdpV4,
                            src_addr,
                            &turn_buf[..n],
                        ) {
                            tracing::debug!(session_id = %self.session_id, "turn packet error: {}", err);
                        }
                        self.drain_engine().await;
                    }
                }
                _ = sleep_until_optional(next_deadline) => {
                    if let Err(err) = self.engine.handle_timeout(Instant::now()) {
                        tracing::debug!(session_id = %self.session_id, "timeout error: {}", err);
                    }
                    self.drain_engine().await;
                }
                stream_ev = recv_stream_event(&mut self.stream_handle) => {
                    match stream_ev {
                        StreamLoopEvent::PublishControl(Some(StreamControl::RequestKeyFrame)) => {
                            if let Err(err) = self.engine.request_publisher_keyframe(Instant::now(), None) {
                                tracing::debug!(session_id = %self.session_id, "send PLI failed: {}", err);
                            }
                            self.drain_engine().await;
                        }
                        StreamLoopEvent::PublishControl(Some(StreamControl::RequestLayerKeyFrame { layer_id })) => {
                            if let Err(err) = self.engine.request_publisher_keyframe(Instant::now(), Some(&layer_id)) {
                                tracing::debug!(session_id = %self.session_id, "send layer PLI failed: {}", err);
                            }
                            self.drain_engine().await;
                        }
                        StreamLoopEvent::PublishControl(_) => {}
                        StreamLoopEvent::SubscribeFrame(Some(media_frame)) => {
                            self.handle_whep_egress_batch(media_frame).await;
                        }
                        StreamLoopEvent::SubscribeFrame(None) => {
                            tracing::info!(session_id = %self.session_id, "stream source closed, ending WHEP session");
                            close_override = Some("stream_closed");
                            break;
                        }
                    }
                }
            }
        }

        self.cleanup(close_override);
    }

    async fn drain_engine(&mut self) {
        while let Some(tx) = self.engine.pop_transmit() {
            self.send_transmit(tx).await;
        }
        while let Some(ev) = self.engine.pop_event() {
            match ev {
                WebRtcPeerEvent::IngressMediaFrame(frame) => {
                    if let StreamHandle::Publish(ref pub_resp) = self.stream_handle {
                        let _ = pub_resp.frame_sender.try_send(frame);
                    }
                }
                WebRtcPeerEvent::RequestKeyFrame => {
                    if let StreamHandle::Subscribe(ref sub) = self.stream_handle {
                        let _ = sub.control_sender.try_send(StreamControl::RequestKeyFrame);
                    }
                }
                WebRtcPeerEvent::PeerAddrBound(peer_addr) => {
                    if self.udp_sockets.socket_for(peer_addr).is_some() {
                        let _ = self.notify_tx.send(SessionNotify::PeerAddrBound {
                            session_id: self.session_id.clone(),
                            peer_addr,
                        });
                    }
                }
                WebRtcPeerEvent::UfragRotated(new_ufrag) => {
                    let _ = self.notify_tx.send(SessionNotify::UfragRotated {
                        session_id: self.session_id.clone(),
                        new_ufrag,
                    });
                }
                WebRtcPeerEvent::UfragRetired(old_ufrag) => {
                    let _ = self.notify_tx.send(SessionNotify::UfragRetired {
                        session_id: self.session_id.clone(),
                        old_ufrag,
                    });
                }
                WebRtcPeerEvent::Closed(_) => {}
            }
        }
    }

    fn turn_socket_for(&self, dst: SocketAddr) -> Option<&Arc<UdpSocket>> {
        if dst.is_ipv4() && self.engine.is_turn_server(dst) {
            self.turn_udp_v4.as_ref()
        } else {
            None
        }
    }

    async fn send_transmit(&self, tx: PeerTransmit) {
        match tx.transport_id {
            TransportId::UdpV4 | TransportId::UdpV6 | TransportId::TurnRelay(_) => {
                if let Some(sock) = self
                    .turn_socket_for(tx.dst)
                    .or_else(|| self.udp_sockets.socket_for(tx.dst))
                {
                    let _ = sock.send_to(&tx.bytes, tx.dst).await;
                }
            }
            TransportId::Tcp(conn_id) => {
                if let Some(tcp_tx) = self.tcp_senders.get(&conn_id) {
                    if tx.is_media {
                        if tcp_tx.try_send(tx.bytes).is_err() {
                            self.engine.on_tcp_media_dropped();
                        }
                    } else {
                        let _ = tcp_tx.send(tx.bytes).await;
                    }
                }
            }
        }
    }

    async fn handle_select_layer(
        &mut self,
        encoding_id: Option<String>,
    ) -> Result<WebRtcSelectLayerResponse, WebRtcSignalingError> {
        let StreamHandle::Subscribe(ref sub) = self.stream_handle else {
            return Err(WebRtcSignalingError::BadRequest(
                "layer selection is only supported on WHEP playback sessions".into(),
            ));
        };
        let subscribe_id = sub.subscribe_id;
        let (tx, rx) = oneshot::channel();
        self.stream_center_tx
            .send(StreamCenterEvent::SelectLayer {
                stream_id: self.stream_id.clone(),
                subscribe_id,
                target_layer: encoding_id,
                result_sender: tx,
            })
            .map_err(|_| WebRtcSignalingError::Internal("stream center channel closed".into()))?;
        let res = rx
            .await
            .map_err(|_| WebRtcSignalingError::Internal("stream center dropped response".into()))?
            .map_err(|err| match err {
                StreamCenterError::InvalidLayer(l) => {
                    WebRtcSignalingError::BadRequest(format!("invalid simulcast encodingId: {l}"))
                }
                StreamCenterError::StreamNotFound(id) => {
                    WebRtcSignalingError::NotFound(format!("stream not found: {id}"))
                }
                StreamCenterError::SubscriberNotFound(id) => {
                    WebRtcSignalingError::NotFound(format!("subscriber not found: {id}"))
                }
                other => WebRtcSignalingError::Internal(other.to_string()),
            })?;

        Ok(self.engine.apply_selected_layer_result(&res))
    }

    async fn handle_whep_egress_batch(&mut self, first_frame: MediaFrame) {
        const MAX_NORMAL_BATCH: usize = 16;
        const LAG_FAST_FORWARD_THRESHOLD: usize = 180;

        let mut frames = Vec::with_capacity(MAX_NORMAL_BATCH);
        frames.push(first_frame);

        if let StreamHandle::Subscribe(sub) = &mut self.stream_handle {
            let pending = sub.media_receiver.len();
            let drain_limit = if pending > LAG_FAST_FORWARD_THRESHOLD {
                pending.min(2048)
            } else {
                pending.min(MAX_NORMAL_BATCH - 1)
            };
            for _ in 0..drain_limit {
                match sub.media_receiver.try_recv() {
                    Ok(f) => frames.push(f),
                    Err(_) => break,
                }
            }
            if pending > LAG_FAST_FORWARD_THRESHOLD {
                if let Some(last_kf_idx) = frames.iter().rposition(MediaFrame::is_video_key_frame) {
                    let mut compacted = Vec::with_capacity(frames.len() - last_kf_idx + 4);
                    for (idx, f) in frames.into_iter().enumerate() {
                        if idx >= last_kf_idx || f.is_sequence_header() || f.is_metadata() {
                            compacted.push(f);
                        }
                    }
                    frames = compacted;
                } else if pending > LAG_FAST_FORWARD_THRESHOLD * 2 {
                    let _ = sub.control_sender.try_send(StreamControl::RequestKeyFrame);
                }
            }
        }

        let now = Instant::now();
        for media_frame in frames {
            if let Err(err) = self.engine.push_egress_frame(now, media_frame) {
                tracing::debug!(session_id = %self.session_id, "push_egress_frame error: {}", err);
            }
        }
        self.drain_engine().await;
    }

    fn cleanup(&mut self, reason_override: Option<&'static str>) {
        let summary = self.engine.finish(Instant::now(), reason_override);

        match &self.stream_handle {
            StreamHandle::Publish(_) => {
                let (tx, _rx) = oneshot::channel();
                let _ = self.stream_center_tx.send(StreamCenterEvent::Unpublish {
                    stream_id: self.stream_id.clone(),
                    result_sender: tx,
                });
            }
            StreamHandle::Subscribe(sub) => {
                let uuid: Uuid = sub.subscribe_id;
                let (tx, _rx) = oneshot::channel();
                let _ = self.stream_center_tx.send(StreamCenterEvent::Unsubscribe {
                    stream_id: self.stream_id.clone(),
                    uuid,
                    result_sender: tx,
                });
            }
        }
        let _ = self.notify_tx.send(SessionNotify::Closed {
            session_id: self.session_id.clone(),
            session_tag: summary.session_tag,
            ufrags: summary.ufrags,
            peer_addr: summary.bound_udp_peer,
        });
    }
}

fn bind_ephemeral_turn_udp_v4() -> std::io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_recv_buffer_size(4 * 1024 * 1024);
    let _ = sock.set_send_buffer_size(4 * 1024 * 1024);
    sock.set_nonblocking(true)?;
    sock.bind(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).into())?;
    UdpSocket::from_std(sock.into())
}

async fn recv_optional_udp(
    sock: Option<&UdpSocket>,
    buf: &mut [u8],
) -> std::io::Result<(usize, SocketAddr)> {
    match sock {
        Some(s) => s.recv_from(buf).await,
        None => pending().await,
    }
}

enum StreamLoopEvent {
    PublishControl(Option<StreamControl>),
    SubscribeFrame(Option<MediaFrame>),
}

async fn recv_stream_event(handle: &mut StreamHandle) -> StreamLoopEvent {
    match handle {
        StreamHandle::Publish(pub_resp) => {
            StreamLoopEvent::PublishControl(pub_resp.control_receiver.recv().await)
        }
        StreamHandle::Subscribe(sub_resp) => {
            StreamLoopEvent::SubscribeFrame(sub_resp.media_receiver.recv().await)
        }
    }
}

async fn sleep_until_optional(deadline: Option<Instant>) {
    match deadline {
        Some(d) => time::sleep_until(time::Instant::from_std(d)).await,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use server_utils::contracts::webrtc::IceMode;
    use stun_formats::{
        attributes::{
            rfc8445::{IceControlling, Priority, UseCandidate},
            rfc8489::Username,
        },
        builder::MessageBuilder,
        header::TransactionId,
    };
    use webrtc_formats::sdp_extension::rfc8122::SetupRole;

    use super::*;
    use crate::{
        cert::ServerCertificate,
        dtls::DtlsSession,
        ice::{IceAgentConfig, IceRole},
        negotiate::SessionRole,
        srtp::SrtpContextPair,
    };

    fn make_stun_binding(local_ufrag: &str, remote_ufrag: &str, local_pwd: &str) -> Vec<u8> {
        MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .attr(&Username(format!("{local_ufrag}:{remote_ufrag}")))
            .unwrap()
            .attr(&Priority(0x6e00_1eff))
            .unwrap()
            .attr(&IceControlling(7))
            .unwrap()
            .attr(&UseCandidate)
            .unwrap()
            .with_short_term_integrity(local_pwd)
            .with_fingerprint()
            .build()
            .unwrap()
            .encode()
            .unwrap()
            .to_vec()
    }

    fn build_test_session(
        t0: Instant,
        server_cert: &ServerCertificate,
        remote_fingerprint: Option<String>,
        dtls_setup: SetupRole,
    ) -> (
        WebRtcSession,
        SocketAddr,
        String,
        String,
        mpsc::Sender<SessionCommand>,
        mpsc::UnboundedReceiver<SessionNotify>,
    ) {
        let peer_addr: SocketAddr = "127.0.0.1:54321".parse().unwrap();
        let mut ice = IceAgent::new(t0, IceAgentConfig::default());
        ice.set_remote_credentials("remoteUfrag".into(), "remotePassword1234567890".into());
        let local_ufrag = ice.local_ufrag().to_owned();
        let local_pwd = ice.local_pwd().to_owned();

        let negotiated = NegotiatedSession {
            role: SessionRole::WhipPublish,
            remote_ufrag: "remoteUfrag".into(),
            remote_pwd: "remotePassword1234567890".into(),
            remote_fingerprint,
            remote_candidates: Vec::new(),
            dtls_setup,
            extmap: Default::default(),
            transport_cc: false,
            msid_semantic: webrtc_formats::sdp_extension::rfc8830::MsidSemantic::wms_empty(),
            video: None,
            audio: None,
            answer_sdp: String::new(),
        };

        let (sc_tx, _sc_rx) = mpsc::unbounded_channel();
        let (notify_tx, notify_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (frame_tx, _frame_rx) = mpsc::channel(8);
        let (_ctrl_tx, ctrl_rx) = mpsc::channel(8);

        let (hub, _layer) =
            observability::ObservabilityHub::new(observability::ObservabilityConfig::default());
        let obs = WebRtcSessionObs::register(
            &hub,
            "test-session".into(),
            "live/test".into(),
            IceMode::Lite,
            IceRole::Controlled,
            local_ufrag.clone(),
            &negotiated,
            &[],
            0,
        );

        let session = WebRtcSession::new(
            "test-session".into(),
            StreamIdentifier {
                app: "live".into(),
                stream_name: "test".into(),
            },
            ice,
            server_cert.dtls_cert.clone(),
            negotiated,
            BoundUdpSockets {
                v4: None,
                v6: None,
                port: 0,
            },
            sc_tx,
            notify_tx,
            cmd_rx,
            StreamHandle::Publish(PublishResponse {
                frame_sender: frame_tx,
                control_receiver: ctrl_rx,
            }),
            obs,
        )
        .unwrap();

        (
            session,
            peer_addr,
            local_ufrag,
            local_pwd,
            cmd_tx,
            notify_rx,
        )
    }

    #[test]
    fn test_dtls_fingerprint_mismatch_aborts_session() {
        let t0 = Instant::now();
        let server_cert = ServerCertificate::generate().unwrap();
        let client_cert = ServerCertificate::generate().unwrap();
        let wrong_cert = ServerCertificate::generate().unwrap();

        let (mut session, peer_addr, _ufrag, _pwd, _cmd_tx, _notify_rx) = build_test_session(
            t0,
            &server_cert,
            Some(wrong_cert.sha256_fingerprint.clone()),
            SetupRole::Passive,
        );

        let mut peer_dtls = DtlsSession::new_client(client_cert.dtls_cert.clone(), t0).unwrap();
        let mut to_server = peer_dtls.handle_timeout(t0).unwrap().outgoing_packets;
        let mut to_client = Vec::new();
        let mut mismatch_err = None;

        'handshake: for step in 1..=16u64 {
            let now = t0 + Duration::from_millis(step * 5);
            for pkt in to_server.drain(..) {
                if let Err(err) =
                    session
                        .engine
                        .handle_packet(now, TransportId::UdpV4, peer_addr, &pkt)
                {
                    mismatch_err = Some(err);
                    break 'handshake;
                }
                while let Some(tx) = session.engine.pop_transmit() {
                    to_client.push(tx.bytes.to_vec());
                }
            }
            for pkt in to_client.drain(..) {
                let poll = peer_dtls.handle_packet(now, &pkt).unwrap();
                to_server.extend(poll.outgoing_packets);
            }
        }

        assert!(
            mismatch_err.is_some(),
            "expected DTLS fingerprint mismatch error"
        );
        assert!(
            session.engine.is_closed(),
            "engine must be marked closed on mismatch"
        );
        assert!(
            !session.engine.is_srtp_ready(),
            "SRTP keys must not be installed on fingerprint mismatch"
        );
    }

    #[tokio::test]
    async fn test_session_close_command_emits_closed_notify() {
        let t0 = Instant::now();
        let server_cert = ServerCertificate::generate().unwrap();
        let (session, _peer_addr, _ufrag, _pwd, cmd_tx, mut notify_rx) =
            build_test_session(t0, &server_cert, None, SetupRole::Passive);

        let handle = tokio::spawn(session.run());
        cmd_tx.send(SessionCommand::Close).await.unwrap();
        let notify = time::timeout(Duration::from_secs(1), notify_rx.recv())
            .await
            .expect("notify timeout")
            .expect("notify channel closed");
        assert!(matches!(notify, SessionNotify::Closed { .. }));
        handle.await.unwrap();
    }

    #[test]
    fn test_dtls_active_role_for_passive_offer() {
        let t0 = Instant::now();
        let server_cert = ServerCertificate::generate().unwrap();
        let peer_cert = ServerCertificate::generate().unwrap();

        let (mut session, peer_addr, local_ufrag, local_pwd, _cmd_tx, _notify_rx) =
            build_test_session(
                t0,
                &server_cert,
                Some(peer_cert.sha256_fingerprint.clone()),
                SetupRole::Active,
            );
        assert!(!session.engine.is_dtls_server());

        // Feed STUN Binding -> nominates pair and automatically initiates active DTLS ClientHello!
        let stun = make_stun_binding(&local_ufrag, "remoteUfrag", &local_pwd);
        session
            .engine
            .handle_packet(t0, TransportId::UdpV4, peer_addr, &stun)
            .unwrap();

        let mut peer_dtls = DtlsSession::new_server(peer_cert.dtls_cert.clone(), t0).unwrap();
        let mut peer_keys = None;
        let mut to_peer = Vec::new();
        while let Some(tx) = session.engine.pop_transmit() {
            if crate::demux::demux_packet(&tx.bytes) == crate::demux::DemuxKind::Dtls {
                to_peer.push(tx.bytes.to_vec());
            }
        }
        assert!(
            !to_peer.is_empty(),
            "active DTLS engine must initiate ClientHello on ICE pair selection"
        );

        let mut to_session = Vec::new();
        for step in 1..=16u64 {
            let now = t0 + Duration::from_millis(step * 5);
            for pkt in to_peer.drain(..) {
                let poll = peer_dtls.handle_packet(now, &pkt).unwrap();
                if let Some(k) = poll.srtp_keys {
                    peer_keys = Some(k);
                }
                to_session.extend(poll.outgoing_packets);
            }
            for pkt in to_session.drain(..) {
                session
                    .engine
                    .handle_packet(now, TransportId::UdpV4, peer_addr, &pkt)
                    .unwrap();
                while let Some(tx) = session.engine.pop_transmit() {
                    to_peer.push(tx.bytes.to_vec());
                }
            }
            if session.engine.is_srtp_ready() && peer_keys.is_some() {
                break;
            }
        }

        assert!(session.engine.is_srtp_ready());
        assert!(!session.engine.is_closed());
        let (km, profile) = peer_keys.expect("peer exported SRTP keys");
        let _peer_srtp = SrtpContextPair::from_dtls_keying_material(&km, profile, true).unwrap();
    }
}
