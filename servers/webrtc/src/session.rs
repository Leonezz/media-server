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
    errors::{StreamCenterError, StreamCenterResult},
    events::{Publication, PublishError, Subscription, TryRecvError},
    gop::MediaFrame,
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
    time,
};
use tokio_util::bytes::Bytes;

use crate::{
    engine::{WebRtcPeerEngine, WebRtcPeerEvent},
    errors::WebRtcServerResult,
    ice::IceAgent,
    negotiate::NegotiatedSession,
    obs::WebRtcSessionObs,
    transport::{BoundUdpSockets, TransportId, WriteError, WriteQueue},
};

mod answer;
mod selection;

use answer::PendingAnswer;
use selection::LayerSelections;

/// Incoming UDP or ICE-TCP packet delivered from `WebRtcServer` to a specific `WebRtcSession`.
#[derive(Debug)]
pub struct IncomingPacket {
    pub transport_id: TransportId,
    pub src_addr: SocketAddr,
    pub tcp_tx: Option<mpsc::Sender<Bytes>>,
    pub data: Vec<u8>,
}

/// Control messages sent from `WebRtcServer` to a running `WebRtcSession`.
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
    Publish(Publication),
    Subscribe(Box<Subscription>),
}

pub struct WebRtcSession {
    session_id: String,
    engine: WebRtcPeerEngine,
    udp_sockets: BoundUdpSockets,
    /// Dedicated per-session ephemeral UDP socket used only for `Client <-> TURN Server` legs
    /// in `IceMode::Full`, avoiding `437 Allocation Mismatch` across concurrent sessions.
    turn_udp_v4: Option<Arc<UdpSocket>>,
    tcp_senders: HashMap<u64, mpsc::Sender<Bytes>>,
    notify_tx: mpsc::UnboundedSender<SessionNotify>,
    cmd_rx: mpsc::Receiver<SessionCommand>,
    stream_handle: StreamHandle,
}

impl WebRtcSession {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: String,
        ice: IceAgent,
        cert: DtlsCertificate,
        negotiated: NegotiatedSession,
        udp_sockets: BoundUdpSockets,
        notify_tx: mpsc::UnboundedSender<SessionNotify>,
        cmd_rx: mpsc::Receiver<SessionCommand>,
        stream_handle: StreamHandle,
        obs: WebRtcSessionObs,
    ) -> WebRtcServerResult<Self> {
        let whep_initial_layers = match &stream_handle {
            StreamHandle::Subscribe(sub) => (
                sub.available_layers().to_vec(),
                sub.selected_layer().map(str::to_owned),
            ),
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
                && let StreamHandle::Publish(ref publication) = stream_handle
            {
                publication.try_send(frame).map_err(|error| match error {
                    PublishError::Full(_) => StreamCenterError::Busy,
                    PublishError::Closed(_) => StreamCenterError::Closed,
                })?;
            }
        }

        Ok(Self {
            session_id,
            engine,
            udp_sockets,
            turn_udp_v4,
            tcp_senders: HashMap::new(),
            notify_tx,
            cmd_rx,
            stream_handle,
        })
    }

    pub async fn run(mut self) {
        let mut selections = LayerSelections::default();
        let mut answer = None;
        let mut outbound = WriteQueue::default();

        if let Err(err) = self.engine.start(Instant::now()) {
            tracing::warn!(session_id = %self.session_id, "engine start error: {}", err);
        }

        let mut turn_buf = if self.turn_udp_v4.is_some() {
            vec![0u8; 65536]
        } else {
            Vec::new()
        };

        let close_override = loop {
            if let Err(reason) = self.drain_engine(&mut outbound) {
                tracing::warn!(session_id = %self.session_id, reason, "session transport failed");
                break Some(reason);
            }
            if self.engine.is_closed() {
                break None;
            }
            let next_deadline = self.engine.poll_timeout();
            let turn_sock = self.turn_udp_v4.clone();

            // A continuously ready packet channel must not starve media or timers.
            tokio::select! {
                reply = selections.next() => selections.complete(&mut self, reply),
                result = PendingAnswer::wait(&mut answer) => {
                    answer.take().expect("validation has a pending answer").complete(&mut self.engine, result);
                }
                result = outbound.flush_one() => {
                    if let Err(reason) = self.check_write(&mut outbound, result) {
                        tracing::warn!(session_id = %self.session_id, reason, "session transport failed");
                        break Some(reason);
                    }
                }
                cmd = self.cmd_rx.recv() => {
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
                                tracing::warn!(session_id = %self.session_id, "packet handling error: {}", err);
                            }
                        }
                        Some(SessionCommand::Patch { if_match, payload, responder }) => match payload {
                            WebRtcPatchPayload::AnswerSdp(sdp) => {
                                PendingAnswer::start(&mut answer, &self, if_match.as_deref(), &sdp, responder);
                            }
                            WebRtcPatchPayload::TrickleIceSdpFrag(body) => {
                                let res = self.engine.handle_trickle(Instant::now(), if_match.as_deref(), &body);
                                let _ = responder.send(res);
                            }
                        },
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
                turn_recv = recv_optional_udp(turn_sock.as_deref(), &mut turn_buf) => {
                    if let Ok((n, src_addr)) = turn_recv
                        && let Err(err) = self.engine.handle_packet(
                            Instant::now(),
                            TransportId::UdpV4,
                            src_addr,
                            &turn_buf[..n],
                        )
                    {
                        tracing::debug!(session_id = %self.session_id, "turn packet error: {}", err);
                    }
                }
                _ = sleep_until_optional(next_deadline) => {
                    if let Err(err) = self.engine.handle_timeout(Instant::now()) {
                        tracing::debug!(session_id = %self.session_id, "timeout error: {}", err);
                    }
                }
                stream_ev = recv_stream_event(&mut self.stream_handle) => {
                    match stream_ev {
                        StreamLoopEvent::PublishControl(Some(StreamControl::RequestKeyFrame)) => {
                            if let Err(err) = self.engine.request_publisher_keyframe(Instant::now(), None) {
                                tracing::debug!(session_id = %self.session_id, "send PLI failed: {}", err);
                            }
                        }
                        StreamLoopEvent::PublishControl(Some(StreamControl::RequestLayerKeyFrame { layer_id })) => {
                            if let Err(err) = self.engine.request_publisher_keyframe(Instant::now(), Some(&layer_id)) {
                                tracing::debug!(session_id = %self.session_id, "send layer PLI failed: {}", err);
                            }
                        }
                        StreamLoopEvent::PublishControl(None) => break Some("publication_closed"),
                        StreamLoopEvent::PublishControl(Some(_)) => {}
                        StreamLoopEvent::SubscribeFrame(Ok(Some(media_frame))) => {
                            if let Err(err) = self.handle_whep_egress_batch(media_frame) {
                                tracing::warn!(session_id = %self.session_id, %err, "WHEP subscription failed");
                                break Some("stream_error");
                            }
                        }
                        StreamLoopEvent::SubscribeFrame(Err(err)) => {
                            tracing::warn!(session_id = %self.session_id, %err, "WHEP subscription failed");
                            break Some("stream_error");
                        }
                        StreamLoopEvent::SubscribeFrame(Ok(None)) => {
                            tracing::info!(session_id = %self.session_id, "stream source closed, ending WHEP session");
                            break Some("stream_closed");
                        }
                    }
                }
            }
        };

        let closed = WebRtcSignalingError::NotFound("session closed".into());
        selections.fail_all(closed.clone());
        if let Some(answer) = answer {
            answer.complete(&mut self.engine, Err(closed));
        }
        self.cleanup(close_override).await;
    }

    fn drain_engine(&mut self, outbound: &mut WriteQueue) -> Result<(), &'static str> {
        while let Some(ev) = self.engine.pop_event() {
            match ev {
                WebRtcPeerEvent::IngressMediaFrame(frame) => {
                    if let StreamHandle::Publish(ref publication) = self.stream_handle {
                        match publication.try_send(frame) {
                            Ok(()) => {}
                            Err(PublishError::Full(frame)) if !frame.is_sequence_header() => {
                                tracing::debug!(session_id = %self.session_id, "WHIP publisher queue full, frame dropped");
                            }
                            Err(PublishError::Full(_)) => return Err("publication_config_full"),
                            Err(PublishError::Closed(_)) => return Err("publication_closed"),
                        }
                    }
                }
                WebRtcPeerEvent::RequestKeyFrame => {
                    if let StreamHandle::Subscribe(ref sub) = self.stream_handle {
                        let _ = sub.request_keyframe();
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
        while let Some(tx) = self.engine.pop_transmit() {
            match tx.transport_id {
                TransportId::Tcp(id) => {
                    let sent = self
                        .tcp_senders
                        .get(&id)
                        .ok_or(WriteError::Closed)
                        .and_then(|sender| outbound.send_tcp(sender, tx.bytes, tx.is_media));
                    match sent {
                        Ok(true) => {}
                        Ok(false) => self.engine.on_tcp_media_dropped(),
                        Err(error) => self.check_write(outbound, Err(error))?,
                    }
                }
                TransportId::UdpV4 | TransportId::UdpV6 | TransportId::TurnRelay(_) => {
                    if let Some(socket) = self
                        .turn_socket_for(tx.dst)
                        .or_else(|| self.udp_sockets.socket_for(tx.dst))
                    {
                        outbound
                            .send_udp(socket, tx.dst, tx.bytes, tx.is_media)
                            .map_err(|e| e.reason())?;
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
    ) -> Result<(), &'static str> {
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
        .map_err(|error| error.reason())
    }

    fn turn_socket_for(&self, dst: SocketAddr) -> Option<&Arc<UdpSocket>> {
        if dst.is_ipv4() && self.engine.is_turn_server(dst) {
            self.turn_udp_v4.as_ref()
        } else {
            None
        }
    }

    fn handle_whep_egress_batch(&mut self, first_frame: MediaFrame) -> StreamCenterResult<()> {
        const MAX_NORMAL_BATCH: usize = 16;
        const LAG_FAST_FORWARD_THRESHOLD: usize = 180;

        let mut frames = Vec::with_capacity(MAX_NORMAL_BATCH);
        frames.push(first_frame);

        if let StreamHandle::Subscribe(sub) = &mut self.stream_handle {
            let pending = sub.len();
            // Skipping ahead to a video keyframe would also discard audio from
            // an audio-only answer if the subscription still carries both tracks.
            let fast_forward = self.engine.has_whep_video() && pending > LAG_FAST_FORWARD_THRESHOLD;
            let drain_limit = if fast_forward {
                pending.min(2048)
            } else {
                pending.min(MAX_NORMAL_BATCH - 1)
            };
            for _ in 0..drain_limit {
                match sub.try_recv() {
                    Ok(Some(f)) => frames.push(f),
                    Ok(None) | Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Failed(err)) => return Err(err),
                }
            }
            if fast_forward {
                if let Some(last_kf_idx) = frames.iter().rposition(MediaFrame::is_video_key_frame) {
                    let mut compacted = Vec::with_capacity(frames.len() - last_kf_idx + 4);
                    for (idx, f) in frames.into_iter().enumerate() {
                        if idx >= last_kf_idx || f.is_sequence_header() || f.is_metadata() {
                            compacted.push(f);
                        }
                    }
                    frames = compacted;
                } else if pending > LAG_FAST_FORWARD_THRESHOLD * 2 {
                    let _ = sub.request_keyframe();
                }
            }
        }

        let now = Instant::now();
        for media_frame in frames {
            if let Err(err) = self.engine.push_egress_frame(now, media_frame) {
                tracing::debug!(session_id = %self.session_id, "push_egress_frame error: {}", err);
            }
        }
        Ok(())
    }

    async fn cleanup(mut self, reason_override: Option<&'static str>) {
        let summary = self.engine.finish(Instant::now(), reason_override);

        // Do not advertise a closed session while the source still owns its subscription.
        let result = match self.stream_handle {
            StreamHandle::Publish(publication) => publication.close().await,
            StreamHandle::Subscribe(subscription) => subscription.close().await,
        };
        if let Err(error) = result {
            tracing::warn!(session_id = %self.session_id, %error, "failed to release WebRTC stream");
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
    SubscribeFrame(StreamCenterResult<Option<MediaFrame>>),
}

async fn recv_stream_event(handle: &mut StreamHandle) -> StreamLoopEvent {
    match handle {
        StreamHandle::Publish(publication) => {
            StreamLoopEvent::PublishControl(publication.recv_control().await)
        }
        StreamHandle::Subscribe(subscription) => {
            StreamLoopEvent::SubscribeFrame(subscription.recv().await)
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
mod tests;
