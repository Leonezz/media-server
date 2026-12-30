//! Thin single-loop Tokio TURN client session (`UDP`, `TCP`, `TLS`, `DTLS`) driving
//! [`TurnClientEngine`] with RFC 6062 TCP relay support and zero-cost [`WireTap`] telemetry.

use std::{
    collections::VecDeque,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use client_utils::{
    dial::{Dialer, TransportStream},
    dtls::ClientDtlsEndpoint,
    tap::{NoopTap, TapDir, TapEvent, TapHandshakeEvent, TapSequencer, TapTransportKind, WireTap},
    tls::ClientTlsConfig,
};
use futures::{SinkExt, StreamExt};
use stun_formats::{
    attributes::rfc8489::{ErrorCode, Nonce, Realm, Username},
    builder::Signing,
    error_codes::{ERROR_CODE_STALE_NONCE, ERROR_CODE_UNAUTHENTICATED},
    header::{MessageClass, TransactionId},
    message::Message as StunMessage,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::UdpSocket,
    sync::{mpsc, oneshot},
};
use tokio_util::{
    bytes::{Buf, Bytes},
    codec::Framed,
};
use turn_formats::{
    attributes::rfc6062::ConnectionId,
    message::{Message as TurnMessage, MessageFramed},
    methods,
};
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure};

use crate::{
    config::{TurnClientConfig, TurnControlTransport},
    errors::{TurnClientError, TurnClientResult},
    obs::TurnClientObs,
};
use turn_proto::{
    engine::{TurnClientEngine, TurnClientEvent, TurnClientPoll, TurnRelease},
    errors::{TurnFailure, TurnOperation},
};

/// A raw peer TCP stream returned by RFC 6062 `CONNECTION-BIND`, preserving any
/// trailing peer bytes buffered immediately after the `200 ConnectionBind Success` frame.
pub struct TurnTcpStream {
    inner: TransportStream,
    prefix: Bytes,
}

impl AsyncRead for TurnTcpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.prefix.is_empty() {
            let take = self.prefix.len().min(buf.remaining());
            buf.put_slice(&self.prefix[..take]);
            self.prefix.advance(take);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for TurnTcpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TcpConnectionAttempt {
    pub connection_id: u32,
    pub peer_addr: SocketAddr,
}

enum ControlIo {
    Udp(UdpSocket),
    Dtls {
        socket: UdpSocket,
        dtls: Box<ClientDtlsEndpoint>,
        pending_rx: VecDeque<Vec<u8>>,
    },
    Stream(Framed<TransportStream, MessageFramed>),
}

impl ControlIo {
    async fn send_bytes<T: WireTap>(
        &mut self,
        server_addr: SocketAddr,
        bytes: &[u8],
        tap: &mut T,
    ) -> TurnClientResult<()> {
        match self {
            Self::Udp(socket) => {
                socket
                    .send_to(bytes, server_addr)
                    .await
                    .ctx(TurnClientError::Io, |e| {
                        frame!("turn.control_send", bytes = bytes.len()).with_reason(e.diagnostic())
                    })?;
            }
            Self::Dtls { socket, dtls, .. } => {
                for pkt in dtls.send_app_data(Instant::now(), bytes, tap)? {
                    socket.send(&pkt).await.ctx(TurnClientError::Io, |e| {
                        frame!("turn.dtls_send", bytes = pkt.len()).with_reason(e.diagnostic())
                    })?;
                }
            }
            Self::Stream(framed) => {
                let msg = TurnMessage::decode(bytes)?;
                framed.send(msg).await.ctx(TurnClientError::Encoding, |e| {
                    frame!("turn.stream_send", bytes = bytes.len()).with_reason(e.diagnostic())
                })?;
            }
        }
        Ok(())
    }

    async fn recv_packet<T: WireTap>(
        &mut self,
        buf: &mut [u8],
        server_addr: SocketAddr,
        tap: &mut T,
    ) -> TurnClientResult<(SocketAddr, Vec<u8>)> {
        match self {
            Self::Udp(socket) => {
                let (n, src) = socket.recv_from(buf).await.ctx(TurnClientError::Io, |e| {
                    frame!("turn.receive").with_reason(e.diagnostic())
                })?;
                Ok((src, buf[..n].to_vec()))
            }
            Self::Dtls {
                socket,
                dtls,
                pending_rx,
            } => loop {
                if let Some(pkt) = pending_rx.pop_front() {
                    return Ok((server_addr, pkt));
                }
                let n = socket.recv(buf).await.ctx(TurnClientError::Io, |e| {
                    frame!("turn.dtls_receive").with_reason(e.diagnostic())
                })?;
                let out = dtls.handle_packet(Instant::now(), &buf[..n], tap)?;
                for pkt in out.packets_to_send {
                    let _ = socket.send(&pkt).await;
                }
                pending_rx.extend(out.app_packets);
                if let Some(pkt) = pending_rx.pop_front() {
                    return Ok((server_addr, pkt));
                }
                if out.closed {
                    return Err(TurnClientError::Closed);
                }
            },
            Self::Stream(framed) => {
                let msg = framed
                    .next()
                    .await
                    .ok_or(TurnClientError::Closed)?
                    .ctx(TurnClientError::Encoding, |e| {
                        frame!("turn.stream_receive").with_reason(e.diagnostic())
                    })?;
                let raw = msg.encode()?;
                Ok((server_addr, raw.to_vec()))
            }
        }
    }
}

#[derive(Debug)]
pub enum TurnSessionCommand {
    SendToPeer {
        peer_addr: SocketAddr,
        payload: Bytes,
    },
    CreatePermission {
        peer_ip: std::net::IpAddr,
        reply: oneshot::Sender<TurnClientResult<()>>,
    },
    Connect {
        peer_addr: SocketAddr,
        reply: oneshot::Sender<TurnClientResult<u32>>,
    },
    Deallocate {
        deadline: tokio::time::Instant,
        reply: oneshot::Sender<TurnRelease>,
    },
}

#[derive(Debug, Clone)]
pub struct RelayedPeerDatagram {
    pub peer_addr: SocketAddr,
    pub payload: Bytes,
}

/// Handle to a running [`TurnClientSession`].
#[derive(Clone)]
pub struct TurnClientHandle {
    relayed_addr: SocketAddr,
    mapped_addr: Option<SocketAddr>,
    server_addr: SocketAddr,
    control_transport: TurnControlTransport,
    username: String,
    password: String,
    server_name: Option<String>,
    tls: ClientTlsConfig,
    connect_timeout: Duration,
    realm_nonce: Arc<Mutex<(Option<String>, Option<String>)>>,
    cmd_tx: mpsc::Sender<TurnSessionCommand>,
}

impl std::fmt::Debug for TurnClientHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnClientHandle")
            .field("relayed_addr", &self.relayed_addr)
            .field("mapped_addr", &self.mapped_addr)
            .field("control_transport", &self.control_transport)
            .finish_non_exhaustive()
    }
}

impl TurnClientHandle {
    pub fn relayed_addr(&self) -> SocketAddr {
        self.relayed_addr
    }

    pub fn mapped_addr(&self) -> Option<SocketAddr> {
        self.mapped_addr
    }

    pub async fn send_to_peer(
        &self,
        peer_addr: SocketAddr,
        payload: impl Into<Bytes>,
    ) -> TurnClientResult<()> {
        self.cmd_tx
            .send(TurnSessionCommand::SendToPeer {
                peer_addr,
                payload: payload.into(),
            })
            .await
            .map_err(|_| TurnClientError::Closed)
    }

    pub async fn create_permission(&self, peer_ip: std::net::IpAddr) -> TurnClientResult<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(TurnSessionCommand::CreatePermission { peer_ip, reply: tx })
            .await
            .map_err(|_| TurnClientError::Closed)?;
        rx.await.map_err(|_| TurnClientError::Closed)?
    }

    /// Initiate RFC 6062 `CONNECT` and `CONNECTION-BIND`, returning a ready raw TCP stream to `peer_addr`.
    pub async fn connect_peer(&self, peer_addr: SocketAddr) -> TurnClientResult<TurnTcpStream> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(TurnSessionCommand::Connect {
                peer_addr,
                reply: tx,
            })
            .await
            .map_err(|_| TurnClientError::Closed)?;
        let cid = rx.await.map_err(|_| TurnClientError::Closed)??;
        self.bind_tcp_peer(cid).await
    }

    /// Open a fresh TCP/TLS data connection and bind it to an RFC 6062 `CONNECTION-ID`.
    pub async fn bind_tcp_peer(&self, connection_id: u32) -> TurnClientResult<TurnTcpStream> {
        let host = self
            .server_name
            .clone()
            .unwrap_or_else(|| self.server_addr.ip().to_string());
        let tls_opt = match self.control_transport {
            TurnControlTransport::Tls => Some(&self.tls),
            TurnControlTransport::Tcp => None,
            _ => return Err(TurnClientError::Closed),
        };
        let mut tap = NoopTap;
        let conn = Dialer::new(self.connect_timeout, tls_opt)
            .connect(&host, self.server_addr.port(), &mut tap)
            .await?;
        let mut framed = Framed::new(conn.stream, MessageFramed);
        let (mut realm, mut nonce) = self
            .realm_nonce
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        for attempt in 0..2 {
            let req = (|| -> turn_formats::errors::TurnMessageResult<StunMessage> {
                let mut builder =
                    StunMessage::request(methods::CONNECTION_BIND, TransactionId::new_random())
                        .attr(&ConnectionId::new(connection_id))?;
                let mut signing = Signing::fingerprint();
                if let (Some(r), Some(n)) = (&realm, &nonce)
                    && !self.username.is_empty()
                {
                    builder = builder
                        .attr(&Username(self.username.clone()))?
                        .attr(&Realm(r.clone()))?
                        .attr(&Nonce(n.clone()))?;
                    signing = signing.with_long_term_integrity(&self.username, r, &self.password);
                }
                Ok(builder.finish(signing)?)
            })()?;
            framed
                .send(req.into())
                .await
                .ctx(TurnClientError::Encoding, |e| {
                    frame!("turn.connection_bind.send").with_reason(e.diagnostic())
                })?;
            let resp = tokio::time::timeout(self.connect_timeout, framed.next())
                .await
                .map_err(|_| TurnFailure::Timeout {
                    operation: TurnOperation::ConnectionBind,
                })?
                .ok_or(TurnClientError::Closed)?
                .ctx(TurnClientError::Encoding, |e| {
                    frame!("turn.connection_bind.recv").with_reason(e.diagnostic())
                })?;
            let TurnMessage::Stun(stun) = resp else {
                return Err(TurnClientError::Closed);
            };
            match stun.message_class() {
                MessageClass::SuccessResponse => {
                    let parts = framed.into_parts();
                    return Ok(TurnTcpStream {
                        inner: parts.io,
                        prefix: parts.read_buf.freeze(),
                    });
                }
                MessageClass::ErrorResponse => {
                    let (code, challenge) = (|| -> turn_formats::errors::TurnMessageResult<_> {
                        let code = stun
                            .get_attr::<ErrorCode>()
                            .transpose()?
                            .map_or(0, |c| c.code);
                        let challenge = if let (Some(r), Some(n)) = (
                            stun.get_attr::<Realm>().transpose()?,
                            stun.get_attr::<Nonce>().transpose()?,
                        ) {
                            Some((r.0, n.0))
                        } else {
                            None
                        };
                        Ok((code, challenge))
                    })()?;
                    if attempt == 0
                        && matches!(code, ERROR_CODE_UNAUTHENTICATED | ERROR_CODE_STALE_NONCE)
                        && let Some((r, n)) = challenge
                    {
                        realm = Some(r);
                        nonce = Some(n);
                        *self.realm_nonce.lock().unwrap_or_else(|e| e.into_inner()) =
                            (realm.clone(), nonce.clone());
                        continue;
                    }
                    return Err(TurnFailure::Rejected {
                        operation: TurnOperation::ConnectionBind,
                        status: code,
                    }
                    .into());
                }
                _ => return Err(TurnClientError::Closed),
            }
        }
        Err(TurnClientError::Closed)
    }

    /// Wait for a matching REFRESH response. Drive the session concurrently.
    /// The driver preserves the underlying error if confirmation is lost.
    pub async fn deallocate(&self) -> TurnClientResult<TurnRelease> {
        let deadline = tokio::time::Instant::now() + self.connect_timeout;
        let (reply, response) = oneshot::channel();
        tokio::time::timeout_at(
            deadline,
            self.cmd_tx
                .send(TurnSessionCommand::Deallocate { deadline, reply }),
        )
        .await
        .map_err(|_| TurnFailure::Timeout {
            operation: TurnOperation::Deallocate,
        })?
        .map_err(|_| TurnClientError::Closed)?;
        tokio::time::timeout_at(deadline, response)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| TurnFailure::ReleaseUnconfirmed.into())
    }
}

enum SessionProgress {
    Active,
    Expired,
    Released(TurnRelease),
}

/// A terminal driver result and the sole owner of its control connection.
/// Stop polling competing application work before finishing this exit.
#[must_use = "finish the session to release any allocation left by a rejected channel"]
pub struct TurnSessionExit<T: WireTap> {
    session: TurnClientSession<T>,
    result: TurnClientResult<()>,
    recv_buf: Vec<u8>,
}

impl<T: WireTap> TurnSessionExit<T> {
    /// A rejected CHANNEL-BIND ends the driver but leaves the allocation active.
    /// Bound its cleanup and always return the original rejection. No further
    /// writes are attempted after a transport failure or an explicit deletion.
    pub async fn finish(mut self, budget: Duration) -> TurnClientResult<()> {
        if matches!(
            self.result,
            Err(TurnClientError::Protocol(TurnFailure::Rejected {
                operation: TurnOperation::ChannelBind,
                ..
            }))
        ) {
            let budget = budget.min(self.session.engine.config().tx_config.reliable_timeout);
            let cleanup = tokio::time::timeout(budget, self.session.release(&mut self.recv_buf))
                .await
                .unwrap_or(Err(TurnFailure::ReleaseUnconfirmed.into()));
            if let Err(error) = cleanup {
                log_failure!(
                    WARN,
                    "turn.release",
                    &error,
                    error.diagnostic_or("turn.release"),
                    "TURN release also failed after channel rejection"
                );
            }
        }
        self.session.obs.close(if self.result.is_ok() {
            "turn.client_closed"
        } else {
            "turn.client_failed"
        });
        self.result
    }
}

/// Thin single-loop Tokio TURN client session (zero internal spawned tasks; caller drives `run().await`).
pub struct TurnClientSession<T: WireTap = NoopTap> {
    control: ControlIo,
    engine: TurnClientEngine,
    cmd_rx: mpsc::Receiver<TurnSessionCommand>,
    inbound_tx: mpsc::Sender<RelayedPeerDatagram>,
    attempts_tx: Option<mpsc::Sender<TcpConnectionAttempt>>,
    pending_connects: VecDeque<(SocketAddr, oneshot::Sender<TurnClientResult<u32>>)>,
    pending_perms: VecDeque<(std::net::IpAddr, oneshot::Sender<TurnClientResult<()>>)>,
    realm_nonce: Arc<Mutex<(Option<String>, Option<String>)>>,
    tap: T,
    obs: TurnClientObs,
    seq: TapSequencer,
    dropped: FailureCount,
}

impl TurnClientSession<NoopTap> {
    pub async fn allocate(
        local_bind: SocketAddr,
        config: TurnClientConfig,
    ) -> TurnClientResult<(TurnClientHandle, mpsc::Receiver<RelayedPeerDatagram>, Self)> {
        Self::allocate_with_tap(local_bind, config, NoopTap).await
    }
}

impl<T: WireTap> TurnClientSession<T> {
    /// Bind `local_bind`, complete TURN `ALLOCATE` (including `401` challenge-response),
    /// and return `(TurnClientHandle, inbound_peer_rx, TurnClientSession)` ready for `session.run().await`.
    pub async fn allocate_with_tap(
        local_bind: SocketAddr,
        config: TurnClientConfig,
        tap: T,
    ) -> TurnClientResult<(TurnClientHandle, mpsc::Receiver<RelayedPeerDatagram>, Self)> {
        Self::allocate_with_tap_and_obs(local_bind, config, tap, TurnClientObs::noop()).await
    }

    /// Like [`Self::allocate_with_tap`], also returning inbound RFC 6062 `CONNECTION-ATTEMPT` events.
    pub async fn allocate_tcp_with_tap(
        local_bind: SocketAddr,
        config: TurnClientConfig,
        tap: T,
    ) -> TurnClientResult<(TurnClientHandle, mpsc::Receiver<TcpConnectionAttempt>, Self)> {
        let (attempts_tx, attempts_rx) = mpsc::channel(32);
        let (handle, _dgram_rx, mut session) =
            Self::allocate_with_tap_and_obs(local_bind, config, tap, TurnClientObs::noop()).await?;
        session.attempts_tx = Some(attempts_tx);
        Ok((handle, attempts_rx, session))
    }

    /// Like [`Self::allocate_with_tap`], reporting lifecycle, RTT, and byte counters to `obs`.
    pub async fn allocate_with_tap_and_obs(
        local_bind: SocketAddr,
        config: TurnClientConfig,
        mut tap: T,
        mut obs: TurnClientObs,
    ) -> TurnClientResult<(TurnClientHandle, mpsc::Receiver<RelayedPeerDatagram>, Self)> {
        let TurnClientConfig {
            parameters: config,
            control_transport,
            server_name,
            tls,
        } = config;
        let reliable = control_transport.is_reliable();
        if !config.tx_config.is_representable(reliable) || !config.tx_config.is_representable(true)
        {
            return Err(TurnClientError::InvalidTimeout);
        }
        let server_addr = config.server_addr;
        let connect_timeout = config.tx_config.reliable_timeout;
        let username = config.username.clone();
        let password = config.password.clone();

        let mut control = match control_transport {
            TurnControlTransport::Udp => {
                let socket = UdpSocket::bind(local_bind)
                    .await
                    .ctx(TurnClientError::Io, |e| {
                        frame!(
                            "turn.bind",
                            port = local_bind.port(),
                            ipv6 = local_bind.is_ipv6()
                        )
                        .with_reason(e.diagnostic())
                    })?;
                ControlIo::Udp(socket)
            }
            TurnControlTransport::Dtls => {
                let socket = UdpSocket::bind(local_bind)
                    .await
                    .ctx(TurnClientError::Io, |e| {
                        frame!(
                            "turn.dtls.bind",
                            port = local_bind.port(),
                            ipv6 = local_bind.is_ipv6()
                        )
                        .with_reason(e.diagnostic())
                    })?;
                socket
                    .connect(server_addr)
                    .await
                    .ctx(TurnClientError::Io, |e| {
                        frame!("turn.dtls.connect").with_reason(e.diagnostic())
                    })?;
                let host = server_name
                    .as_deref()
                    .map(str::to_owned)
                    .unwrap_or_else(|| server_addr.ip().to_string());
                let mut dtls = ClientDtlsEndpoint::new(&host, &tls, Instant::now())?;
                let deadline = tokio::time::Instant::now() + connect_timeout;
                let init = dtls.handle_timeout(Instant::now(), &mut tap)?;
                for pkt in init.packets_to_send {
                    socket.send(&pkt).await.ctx(TurnClientError::Io, |e| {
                        frame!("turn.dtls.handshake_send").with_reason(e.diagnostic())
                    })?;
                }
                let mut hbuf = [0u8; 4096];
                while !dtls.is_connected() {
                    let step = dtls
                        .next_timeout()
                        .map(|d| tokio::time::Instant::from_std(d).min(deadline))
                        .unwrap_or(deadline);
                    tokio::select! {
                        _ = tokio::time::sleep_until(step) => {
                            if tokio::time::Instant::now() >= deadline {
                                return Err(TurnFailure::Timeout { operation: TurnOperation::Allocate }.into());
                            }
                            for pkt in dtls.handle_timeout(Instant::now(), &mut tap)?.packets_to_send {
                                let _ = socket.send(&pkt).await;
                            }
                        }
                        recv = socket.recv(&mut hbuf) => {
                            let n = recv.ctx(TurnClientError::Io, |e| {
                                frame!("turn.dtls.handshake_recv").with_reason(e.diagnostic())
                            })?;
                            let out = dtls.handle_packet(Instant::now(), &hbuf[..n], &mut tap)?;
                            for pkt in out.packets_to_send {
                                let _ = socket.send(&pkt).await;
                            }
                            if out.closed {
                                return Err(TurnClientError::Closed);
                            }
                        }
                    }
                }
                ControlIo::Dtls {
                    socket,
                    dtls: Box::new(dtls),
                    pending_rx: VecDeque::new(),
                }
            }
            TurnControlTransport::Tcp | TurnControlTransport::Tls => {
                let host = server_name
                    .as_deref()
                    .map(str::to_owned)
                    .unwrap_or_else(|| server_addr.ip().to_string());
                let tls_opt = (control_transport == TurnControlTransport::Tls).then_some(&tls);
                let conn = Dialer::new(connect_timeout, tls_opt)
                    .connect(&host, server_addr.port(), &mut tap)
                    .await?;
                ControlIo::Stream(Framed::new(conn.stream, MessageFramed))
            }
        };

        let mut engine = TurnClientEngine::new(config, reliable);
        let seq = TapSequencer::for_tap(&tap);

        let initial_pkt = engine
            .start_allocate(Instant::now())
            .ctx(TurnClientError::Encoding, |e| {
                frame!("turn.allocate").with_reason(e.diagnostic())
            })?;
        control
            .send_bytes(server_addr, &initial_pkt, &mut tap)
            .await?;
        obs.on_tx_bytes(initial_pkt.len());
        if T::ENABLED {
            tap.on_event(
                Instant::now(),
                TapEvent::Handshake(TapHandshakeEvent::TurnLifecycle {
                    stage: "allocate_tx",
                    server_addr,
                    relayed_addr: None,
                    detail: format!("len={}", initial_pkt.len()),
                }),
            );
        }

        let mut recv_buf = vec![0u8; 4096];
        let (relayed_addr, mapped_addr) = loop {
            let next_deadline = engine
                .next_timeout()
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(5));
            let poll = tokio::select! {
                recv = control.recv_packet(&mut recv_buf, server_addr, &mut tap) => {
                    let (src, bytes) = recv?;
                    obs.on_rx_bytes(bytes.len());
                    engine.handle_packet(Instant::now(), src, &bytes)
                }
                _ = tokio::time::sleep_until(next_deadline.into()) =>
                    engine.handle_timeout(Instant::now()),
            };
            for tx in &poll.transmits {
                control.send_bytes(server_addr, tx, &mut tap).await?;
                obs.on_tx_bytes(tx.len());
            }
            let mut allocated = None;
            for ev in poll.events {
                obs.on_event(Instant::now(), &engine, &ev);
                match ev {
                    TurnClientEvent::Allocated {
                        relayed_addr,
                        mapped_addr,
                        lifetime,
                        ..
                    } => {
                        if T::ENABLED {
                            tap.on_event(
                                Instant::now(),
                                TapEvent::Handshake(TapHandshakeEvent::TurnLifecycle {
                                    stage: "allocated",
                                    server_addr,
                                    relayed_addr: Some(relayed_addr),
                                    detail: format!("lifetime={}s", lifetime.as_secs()),
                                }),
                            );
                        }
                        allocated = Some((relayed_addr, mapped_addr));
                    }
                    TurnClientEvent::Failed { error } => {
                        obs.close("turn.client_failed");
                        return Err(error.into());
                    }
                    _ => {}
                }
            }
            if let Some(res) = allocated {
                break res;
            }
        };

        let (r, n) = engine.realm_nonce();
        let realm_nonce = Arc::new(Mutex::new((r.map(str::to_owned), n.map(str::to_owned))));
        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let (inbound_tx, inbound_rx) = mpsc::channel(128);
        let handle = TurnClientHandle {
            relayed_addr,
            mapped_addr,
            server_addr,
            control_transport,
            username,
            password,
            server_name,
            tls,
            connect_timeout,
            realm_nonce: realm_nonce.clone(),
            cmd_tx,
        };
        let session = Self {
            control,
            engine,
            cmd_rx,
            inbound_tx,
            attempts_tx: None,
            pending_connects: VecDeque::new(),
            pending_perms: VecDeque::new(),
            realm_nonce,
            tap,
            obs,
            seq,
            dropped: FailureCount::default(),
        };
        Ok((handle, inbound_rx, session))
    }

    /// Run the single-loop TURN relay & maintenance driver until deallocation or error.
    pub async fn run(self) -> TurnClientResult<()> {
        let budget = self.engine.config().tx_config.reliable_timeout;
        self.drive().await.finish(budget).await
    }

    /// Split shutdown from driving when racing the driver against a probe.
    /// Once this completes, retain its result and finish cleanup outside the race.
    pub async fn drive(mut self) -> TurnSessionExit<T> {
        let mut recv_buf = vec![0; 65_536];
        let result = self.run_inner(&mut recv_buf).await;
        TurnSessionExit {
            session: self,
            result,
            recv_buf,
        }
    }

    async fn run_inner(&mut self, recv_buf: &mut [u8]) -> TurnClientResult<()> {
        let server_addr = self.engine.server_addr();

        loop {
            let next_deadline = self
                .engine
                .next_timeout()
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(30));

            tokio::select! {
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(TurnSessionCommand::SendToPeer { peer_addr, payload }) => {
                            let now = Instant::now();
                            let ch = self.engine.confirmed_channel_for_peer(peer_addr);
                            let pkts = self.engine.send_to_peer(now, peer_addr, &payload)
                                .ctx(TurnClientError::Encoding, |e|
                                    frame!("turn.relay", bytes = payload.len(), channel_bound = ch.is_some()).with_reason(e.diagnostic()))?;
                            for pkt in &pkts {
                                self.control.send_bytes(server_addr, pkt, &mut self.tap).await?;
                                self.obs.on_tx_bytes(pkt.len());
                            }
                            if T::ENABLED {
                                let id = self.seq.next_unit_id();
                                self.tap.on_event(
                                    now,
                                    TapEvent::TransportUnit {
                                        id,
                                        direction: TapDir::Tx,
                                        kind: TapTransportKind::TurnData {
                                            peer_addr,
                                            channel_number: ch,
                                        },
                                        payload,
                                    },
                                );
                            }
                        }
                        Some(TurnSessionCommand::CreatePermission { peer_ip, reply }) => {
                            let now = Instant::now();
                            match self.engine.ensure_permission(now, peer_ip) {
                                Ok(Some(pkt)) => {
                                    self.control.send_bytes(server_addr, &pkt, &mut self.tap).await?;
                                    self.obs.on_tx_bytes(pkt.len());
                                    self.pending_perms.push_back((peer_ip, reply));
                                }
                                Ok(None) => {
                                    let _ = reply.send(Ok(()));
                                }
                                Err(err) => {
                                    let _ = reply.send(Err(err.into()));
                                }
                            }
                        }
                        Some(TurnSessionCommand::Connect { peer_addr, reply }) => {
                            let now = Instant::now();
                            match self.engine.start_connect(now, peer_addr) {
                                Ok(pkt) => {
                                    self.control.send_bytes(server_addr, &pkt, &mut self.tap).await?;
                                    self.obs.on_tx_bytes(pkt.len());
                                    self.pending_connects.push_back((peer_addr, reply));
                                }
                                Err(err) => {
                                    let _ = reply.send(Err(err.into()));
                                }
                            }
                        }
                        Some(TurnSessionCommand::Deallocate { deadline, reply }) => {
                            self.cmd_rx.close();
                            self.pending_perms.clear();
                            self.pending_connects.clear();
                            let outcome = tokio::time::timeout_at(deadline, self.release(recv_buf))
                                .await.map_err(|_| TurnFailure::ReleaseUnconfirmed)??;
                            let _ = reply.send(outcome);
                            return Ok(());
                        }
                        None => {
                            // Last handle dropped. Best effort only, with no orphan task.
                            let budget = self.engine.config().tx_config.reliable_timeout;
                            return tokio::time::timeout(budget, self.send_release())
                                .await.map_err(|_| TurnFailure::ReleaseUnconfirmed)?;
                        }
                    }
                }
                recv = self.control.recv_packet(recv_buf, server_addr, &mut self.tap) => {
                    let (src, bytes) = recv?;
                    self.obs.on_rx_bytes(bytes.len());
                    let now = Instant::now();
                    let poll = self.engine.handle_packet(now, src, &bytes);
                    if !matches!(self.dispatch_poll(now, server_addr, poll).await?, SessionProgress::Active) {
                        return Ok(());
                    }
                }
                _ = tokio::time::sleep_until(next_deadline.into()) => {
                    let now = Instant::now();
                    let poll = self.engine.handle_timeout(now);
                    if !matches!(self.dispatch_poll(now, server_addr, poll).await?, SessionProgress::Active) {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn send_release(&mut self) -> TurnClientResult<()> {
        let server_addr = self.engine.server_addr();
        let now = Instant::now();
        let pkt = self
            .engine
            .start_deallocate(now)
            .ctx(TurnClientError::Encoding, |e| {
                frame!("turn.deallocate").with_reason(e.diagnostic())
            })?
            .ok_or(TurnClientError::Closed)?;
        self.control
            .send_bytes(server_addr, &pkt, &mut self.tap)
            .await?;
        self.obs.on_tx_bytes(pkt.len());
        if T::ENABLED {
            self.tap.on_event(
                now,
                TapEvent::Handshake(TapHandshakeEvent::TurnLifecycle {
                    stage: "deallocate_tx",
                    server_addr,
                    relayed_addr: self.engine.relayed_addr(),
                    detail: String::new(),
                }),
            );
        }
        Ok(())
    }

    async fn release(&mut self, recv_buf: &mut [u8]) -> TurnClientResult<TurnRelease> {
        let server_addr = self.engine.server_addr();
        self.send_release().await?;
        loop {
            let deadline = self
                .engine
                .next_timeout()
                .ok_or(TurnFailure::ReleaseUnconfirmed)?;
            let poll = tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline.into()) => self.engine.handle_timeout(Instant::now()),
                recv = self.control.recv_packet(recv_buf, server_addr, &mut self.tap) => {
                    let (src, bytes) = recv?;
                    self.obs.on_rx_bytes(bytes.len());
                    self.engine.handle_packet(Instant::now(), src, &bytes)
                }
            };
            match self
                .dispatch_poll(Instant::now(), server_addr, poll)
                .await?
            {
                SessionProgress::Released(outcome) => return Ok(outcome),
                SessionProgress::Expired => return Err(TurnFailure::ReleaseUnconfirmed.into()),
                SessionProgress::Active => {}
            }
        }
    }

    async fn dispatch_poll(
        &mut self,
        now: Instant,
        server_addr: SocketAddr,
        poll: TurnClientPoll,
    ) -> TurnClientResult<SessionProgress> {
        for tx in &poll.transmits {
            self.control
                .send_bytes(server_addr, tx, &mut self.tap)
                .await?;
            self.obs.on_tx_bytes(tx.len());
        }
        let (r, n) = self.engine.realm_nonce();
        if r.is_some() || n.is_some() {
            *self.realm_nonce.lock().unwrap_or_else(|e| e.into_inner()) =
                (r.map(str::to_owned), n.map(str::to_owned));
        }
        for ev in poll.events {
            self.obs.on_event(now, &self.engine, &ev);
            match ev {
                TurnClientEvent::PermissionCreated { peer_ip } => {
                    if let Some(pos) = self.pending_perms.iter().position(|(ip, _)| *ip == peer_ip)
                        && let Some((_, reply)) = self.pending_perms.remove(pos)
                    {
                        let _ = reply.send(Ok(()));
                    }
                }
                TurnClientEvent::Connected {
                    connection_id,
                    peer_addr,
                    ..
                } => {
                    if let Some(pos) = self
                        .pending_connects
                        .iter()
                        .position(|(addr, _)| *addr == peer_addr)
                        && let Some((_, reply)) = self.pending_connects.remove(pos)
                    {
                        let _ = reply.send(Ok(connection_id));
                    }
                }
                TurnClientEvent::ConnectionAttempt {
                    connection_id,
                    peer_addr,
                } => {
                    if let Some(ref tx) = self.attempts_tx {
                        let _ = tx.try_send(TcpConnectionAttempt {
                            connection_id,
                            peer_addr,
                        });
                    }
                }
                TurnClientEvent::PeerData { peer_addr, data } => {
                    let payload = Bytes::from(data);
                    if T::ENABLED {
                        let id = self.seq.next_unit_id();
                        let ch = self.engine.confirmed_channel_for_peer(peer_addr);
                        self.tap.on_event(
                            now,
                            TapEvent::TransportUnit {
                                id,
                                direction: TapDir::Rx,
                                kind: TapTransportKind::TurnData {
                                    peer_addr,
                                    channel_number: ch,
                                },
                                payload: payload.clone(),
                            },
                        );
                    }
                    // UDP delivery is lossy. A stalled consumer must not block
                    // refreshes, channel renewal, or explicit deallocation.
                    match self
                        .inbound_tx
                        .try_send(RelayedPeerDatagram { peer_addr, payload })
                    {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(packet)) => {
                            if let Some(count) = self.dropped.record() {
                                tracing::warn!(
                                    operation = "turn.deliver",
                                    code = "queue.full",
                                    count,
                                    capacity = self.inbound_tx.max_capacity(),
                                    bytes = packet.payload.len(),
                                    "TURN consumer is behind, dropping relayed datagram"
                                );
                            }
                        }
                        // A send-only user can drop the receive half independently.
                        Err(mpsc::error::TrySendError::Closed(_)) => {}
                    }
                }
                TurnClientEvent::ChannelBound {
                    channel_number,
                    peer_addr,
                } => {
                    if T::ENABLED {
                        self.tap.on_event(
                            now,
                            TapEvent::Handshake(TapHandshakeEvent::TurnLifecycle {
                                stage: "channel_bound",
                                server_addr,
                                relayed_addr: self.engine.relayed_addr(),
                                detail: format!("ch=0x{channel_number:04x} peer={peer_addr}"),
                            }),
                        );
                    }
                }
                TurnClientEvent::Closed => return Ok(SessionProgress::Expired),
                TurnClientEvent::Deallocated(outcome) => {
                    if T::ENABLED {
                        self.tap.on_event(
                            now,
                            TapEvent::Handshake(TapHandshakeEvent::TurnLifecycle {
                                stage: "deallocated",
                                server_addr,
                                relayed_addr: self.engine.relayed_addr(),
                                detail: outcome.label().to_owned(),
                            }),
                        );
                    }
                    return Ok(SessionProgress::Released(outcome));
                }
                TurnClientEvent::ConnectFailed { peer_addr, error } => {
                    if let Some(pos) = self
                        .pending_connects
                        .iter()
                        .position(|(addr, _)| *addr == peer_addr)
                        && let Some((_, reply)) = self.pending_connects.remove(pos)
                    {
                        let _ = reply.send(Err(error.into()));
                        continue;
                    }
                    return Err(error.into());
                }
                TurnClientEvent::PermissionFailed { peer_ip, error } => {
                    if let Some(pos) = self.pending_perms.iter().position(|(ip, _)| *ip == peer_ip)
                        && let Some((_, reply)) = self.pending_perms.remove(pos)
                    {
                        let _ = reply.send(Err(error.into()));
                        continue;
                    }
                    return Err(error.into());
                }
                TurnClientEvent::Failed { error } => return Err(error.into()),
                _ => {}
            }
        }
        Ok(SessionProgress::Active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use client_utils::tap::MemoryTap;
    use stun_formats::{
        attributes::rfc8489::{Nonce, Realm, XorMappedAddress},
        builder::Signing,
        message::Message as StunMessage,
    };
    use turn_formats::{
        attributes::rfc8656::{Data, Lifetime, XorPeerAddress, XorRelayedAddress},
        methods,
    };

    #[tokio::test]
    async fn test_turn_client_session_allocate_relay_and_wire_tap() {
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_sock.local_addr().unwrap();
        let relay_addr: SocketAddr = "127.0.0.1:55111".parse().unwrap();
        let peer_addr: SocketAddr = "127.0.0.1:59999".parse().unwrap();

        let server_task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let key = utils::crypto::hash::md5_hash(b"bob:yams.turn:pass");

            // 1. Unauthed ALLOCATE -> 401
            let (n1, client_addr) = server_sock.recv_from(&mut buf).await.unwrap();
            let req1 = StunMessage::decode(&buf[..n1]).unwrap();
            let err401 = StunMessage::error_response(&req1)
                .attr(&stun_formats::attributes::rfc8489::ErrorCode::new(
                    stun_formats::error_codes::ERROR_CODE_UNAUTHENTICATED,
                ))
                .unwrap()
                .attr(&Realm("yams.turn".into()))
                .unwrap()
                .attr(&Nonce("n1".into()))
                .unwrap()
                .finish(Signing::fingerprint())
                .unwrap()
                .encode()
                .unwrap();
            server_sock.send_to(&err401, client_addr).await.unwrap();

            // 2. Authed ALLOCATE -> 200 OK
            let (n2, _) = server_sock.recv_from(&mut buf).await.unwrap();
            let req2 = StunMessage::decode(&buf[..n2]).unwrap();
            let ok200 = StunMessage::success_response(&req2)
                .attr(&XorRelayedAddress::new(relay_addr))
                .unwrap()
                .attr(&XorMappedAddress(client_addr))
                .unwrap()
                .attr(&Lifetime::new(600))
                .unwrap()
                .finish(Signing::fingerprint().with_integrity_key(&key))
                .unwrap()
                .encode()
                .unwrap();
            server_sock.send_to(&ok200, client_addr).await.unwrap();

            // 3. Receive CHANNEL-BIND + SEND Indication -> reply CHANNEL-BIND OK + DATA Indication
            let (n3, _) = server_sock.recv_from(&mut buf).await.unwrap();
            let ch_req = StunMessage::decode(&buf[..n3]).unwrap();
            assert_eq!(ch_req.message_method(), methods::CHANNEL_BIND);
            let (_n4, _) = server_sock.recv_from(&mut buf).await.unwrap();

            let ch_ok = StunMessage::success_response(&ch_req)
                .finish(Signing::fingerprint().with_integrity_key(&key))
                .unwrap()
                .encode()
                .unwrap();
            server_sock.send_to(&ch_ok, client_addr).await.unwrap();

            let data_ind = StunMessage::indication(
                methods::DATA,
                stun_formats::header::TransactionId::new_random(),
            )
            .attr(&XorPeerAddress::new(peer_addr))
            .unwrap()
            .attr(&Data::new(b"pong-from-peer".to_vec()))
            .unwrap()
            .finish(Signing::default())
            .unwrap()
            .encode()
            .unwrap();
            server_sock.send_to(&data_ind, client_addr).await.unwrap();

            let (n, _) = server_sock.recv_from(&mut buf).await.unwrap();
            let delete = StunMessage::decode(&buf[..n]).unwrap();
            assert_eq!(delete.message_method(), methods::REFRESH);
            assert_eq!(
                delete.get_attr::<Lifetime>().unwrap().unwrap().lifetime(),
                0
            );
            let response = StunMessage::success_response(&delete)
                .attr(&Lifetime::new(0))
                .unwrap()
                .finish(Signing::fingerprint().with_integrity_key(&key))
                .unwrap()
                .encode()
                .unwrap();
            server_sock.send_to(&response, client_addr).await.unwrap();
        });

        let tap = MemoryTap::new();
        let hub = observability::ObservabilityHub::with_defaults();
        let obs = TurnClientObs::register(&hub, server_addr);
        let cfg = TurnClientConfig::new(server_addr, "bob", "pass");
        let (handle, mut rx, mut session) = TurnClientSession::allocate_with_tap_and_obs(
            "127.0.0.1:0".parse().unwrap(),
            cfg,
            tap.clone(),
            obs,
        )
        .await
        .unwrap();
        assert_eq!(handle.relayed_addr(), relay_addr);

        let capacity = session.inbound_tx.max_capacity();
        let flood = TurnClientPoll {
            events: (0..=capacity)
                .map(|_| TurnClientEvent::PeerData {
                    peer_addr,
                    data: vec![],
                })
                .collect(),
            ..Default::default()
        };
        tokio::time::timeout(
            Duration::from_secs(1),
            session.dispatch_poll(Instant::now(), server_addr, flood),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(rx.len(), capacity);
        assert_eq!(session.dropped.total(), 1);
        for _ in 0..capacity {
            rx.try_recv().unwrap();
        }
        let runner = tokio::spawn(session.run());
        handle
            .send_to_peer(peer_addr, Bytes::from_static(b"ping-to-peer"))
            .await
            .unwrap();

        let inbound = rx.recv().await.unwrap();
        assert_eq!(inbound.peer_addr, peer_addr);
        assert_eq!(&inbound.payload[..], b"pong-from-peer");

        assert_eq!(handle.deallocate().await.unwrap(), TurnRelease::Confirmed);
        assert!(matches!(
            handle.deallocate().await,
            Err(TurnClientError::Closed)
        ));
        runner.await.unwrap().unwrap();
        server_task.await.unwrap();

        let nodes = hub.list_nodes(Some("turn_client"), true);
        assert_eq!(nodes.len(), 1);
        let snap = &nodes[0].snapshot;
        assert_eq!(
            snap.get("relayed_addr").and_then(|v| v.as_str()),
            Some("127.0.0.1:55111")
        );
        assert!(
            snap.get("tx_total_bytes")
                .and_then(|v| v.as_u64())
                .is_some_and(|n| n > 0)
        );
        assert!(
            snap.get("rx_total_bytes")
                .and_then(|v| v.as_u64())
                .is_some_and(|n| n > 0)
        );

        let events = tap.snapshot();
        assert!(events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Handshake(TapHandshakeEvent::TurnLifecycle {
                stage: "allocated",
                ..
            })
        )));
        assert!(events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::TransportUnit {
                direction: TapDir::Rx,
                kind: TapTransportKind::TurnData { .. },
                ..
            }
        )));
    }

    #[tokio::test]
    async fn channel_rejection_releases_the_allocation_and_keeps_the_original_error() {
        use turn_formats::error_codes::FORBIDDEN;

        for acknowledge in [true, false] {
            let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let address = server.local_addr().unwrap();
            let tap = MemoryTap::new();
            let relay = async {
                let mut buf = [0; 2048];
                let (n, src) = server.recv_from(&mut buf).await.unwrap();
                let request = StunMessage::decode(&buf[..n]).unwrap();
                assert_eq!(request.message_method(), methods::ALLOCATE);
                let allocated = StunMessage::success_response(&request)
                    .attr(&XorRelayedAddress::new("127.0.0.1:55111".parse().unwrap()))
                    .unwrap()
                    .attr(&Lifetime::new(600))
                    .unwrap()
                    .finish(Signing::fingerprint())
                    .unwrap();
                server
                    .send_to(&allocated.encode().unwrap(), src)
                    .await
                    .unwrap();
                loop {
                    let (n, from) = server.recv_from(&mut buf).await.unwrap();
                    assert_eq!(src, from);
                    let request = StunMessage::decode(&buf[..n]).unwrap();
                    let response = match request.message_method() {
                        methods::SEND => continue,
                        methods::CHANNEL_BIND => StunMessage::error_response(&request)
                            .attr(&ErrorCode::new(FORBIDDEN))
                            .unwrap()
                            .finish(Signing::fingerprint())
                            .unwrap(),
                        methods::REFRESH => {
                            assert_eq!(
                                request.get_attr::<Lifetime>().unwrap().unwrap().lifetime(),
                                0
                            );
                            if !acknowledge {
                                return;
                            }
                            let reply = StunMessage::success_response(&request)
                                .attr(&Lifetime::new(0))
                                .unwrap()
                                .finish(Signing::fingerprint())
                                .unwrap();
                            server.send_to(&reply.encode().unwrap(), src).await.unwrap();
                            return;
                        }
                        other => panic!("unexpected request: {other:?}"),
                    };
                    server
                        .send_to(&response.encode().unwrap(), src)
                        .await
                        .unwrap();
                }
            };
            let client = async {
                let mut config = TurnClientConfig::new(address, "", "");
                config.parameters.tx_config.reliable_timeout = Duration::from_millis(500);
                let (handle, _rx, session) = TurnClientSession::allocate_with_tap(
                    "127.0.0.1:0".parse().unwrap(),
                    config,
                    tap.clone(),
                )
                .await
                .unwrap();
                handle
                    .send_to_peer(
                        "127.0.0.1:59999".parse().unwrap(),
                        Bytes::from_static(b"echo"),
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    session.run().await,
                    Err(TurnClientError::Protocol(TurnFailure::Rejected {
                        operation: TurnOperation::ChannelBind,
                        status: FORBIDDEN
                    }))
                ));
            };
            tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(client, relay)
            })
            .await
            .expect("cleanup must use the existing allocation and a bounded deadline");
            let events = tap.snapshot();
            let count = |name: &str| {
                events
                    .iter()
                    .filter(|(_, event)| {
                        matches!(event, TapEvent::Handshake(
                        TapHandshakeEvent::TurnLifecycle { stage, .. }
                    ) if *stage == name)
                    })
                    .count()
            };
            assert_eq!(count("deallocate_tx"), 1);
            assert_eq!(count("deallocated"), usize::from(acknowledge));
        }
    }

    #[tokio::test]
    async fn unrepresentable_tx_config_fails_before_binding_socket() {
        let occupied = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for tx_config in [
            stun_proto::tx_pool::StunTxConfig {
                initial_rto: Duration::ZERO,
                ..Default::default()
            },
            stun_proto::tx_pool::StunTxConfig {
                initial_rto: Duration::from_millis(500),
                max_transmissions: 1,
                rm_multiplier: 0,
                ..Default::default()
            },
            stun_proto::tx_pool::StunTxConfig {
                initial_rto: Duration::from_secs(250_000_000),
                max_transmissions: 7,
                rm_multiplier: 16,
                ..Default::default()
            },
            stun_proto::tx_pool::StunTxConfig {
                initial_rto: Duration::MAX,
                ..Default::default()
            },
        ] {
            let mut cfg = TurnClientConfig::new("127.0.0.1:3478".parse().unwrap(), "u", "p");
            cfg.parameters.tx_config = tx_config;
            let Err(err) = TurnClientSession::allocate(occupied.local_addr().unwrap(), cfg).await
            else {
                panic!("expected InvalidTimeout");
            };
            assert!(matches!(err, TurnClientError::InvalidTimeout), "{err:?}");
        }
    }

    #[tokio::test]
    async fn concurrent_connect_and_permission_failures_route_to_exact_caller() {
        let server_addr: SocketAddr = "127.0.0.1:3478".parse().unwrap();
        let peer_a: SocketAddr = "93.184.216.1:4000".parse().unwrap();
        let peer_b: SocketAddr = "93.184.216.2:4000".parse().unwrap();
        let (tx_a, mut rx_a) = oneshot::channel();
        let (tx_b, rx_b) = oneshot::channel();
        let (p_tx_a, mut p_rx_a) = oneshot::channel();
        let (p_tx_b, p_rx_b) = oneshot::channel();

        let (cmd_tx, cmd_rx) = mpsc::channel(4);
        let (inbound_tx, _inbound_rx) = mpsc::channel(4);
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut session = TurnClientSession {
            control: ControlIo::Udp(sock),
            engine: TurnClientEngine::new(
                turn_proto::engine::TurnParameters::new(server_addr, "u", "p"),
                false,
            ),
            cmd_rx,
            inbound_tx,
            attempts_tx: None,
            pending_connects: VecDeque::from([(peer_a, tx_a), (peer_b, tx_b)]),
            pending_perms: VecDeque::from([(peer_a.ip(), p_tx_a), (peer_b.ip(), p_tx_b)]),
            realm_nonce: Arc::new(Mutex::new((None, None))),
            tap: NoopTap,
            obs: TurnClientObs::noop(),
            seq: TapSequencer::new(),
            dropped: FailureCount::default(),
        };
        drop(cmd_tx);

        // Out-of-order failure for peer_b must NOT reply to peer_a.
        let poll = TurnClientPoll {
            events: vec![
                TurnClientEvent::ConnectFailed {
                    peer_addr: peer_b,
                    error: TurnFailure::Rejected {
                        operation: TurnOperation::Connect,
                        status: 403,
                    },
                },
                TurnClientEvent::PermissionFailed {
                    peer_ip: peer_b.ip(),
                    error: TurnFailure::Rejected {
                        operation: TurnOperation::CreatePermission,
                        status: 403,
                    },
                },
            ],
            ..Default::default()
        };
        session
            .dispatch_poll(Instant::now(), server_addr, poll)
            .await
            .unwrap();
        assert!(matches!(
            rx_b.await.unwrap(),
            Err(TurnClientError::Protocol(TurnFailure::Rejected {
                status: 403,
                ..
            }))
        ));
        assert!(rx_a.try_recv().is_err());
        assert!(matches!(
            p_rx_b.await.unwrap(),
            Err(TurnClientError::Protocol(TurnFailure::Rejected {
                status: 403,
                ..
            }))
        ));
        assert!(p_rx_a.try_recv().is_err());
    }
}
