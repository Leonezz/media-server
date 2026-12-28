//! Thin single-loop Tokio TURN Server (UDP 5-tuple demux & TCP Framed) without `connection`.

use std::{
    collections::HashMap,
    net::{SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
    time::{Duration, Instant},
};

use futures::{SinkExt, StreamExt};
use iana_formats::protocol_numbers::ProtocolNumberStatic;
use observability::ObservabilityHub;
use server_utils::{
    auth::SharedStunProvider,
    dtls::{ServerDtlsSession, validate_dtls_certificate},
    tls::{DynamicServerCertResolver, ServerTlsAcceptor},
    udp::is_transient_udp_recv_error,
};
use stun_server::auth::StunAuthenticator;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::task::{Id, JoinSet};
use tokio::{
    net::{TcpListener, UdpSocket},
    sync::mpsc,
};
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;
use turn_formats::{
    attributes::rfc6062::ConnectionId,
    message::{Message, MessageFramed},
    methods,
};
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure, log_task_exit};

use crate::{
    allocation_engine::RelayPeerPolicy,
    errors::{TurnSessionError, TurnSessionResult},
    five_tuple::FiveTuple,
    pending::{RelayAddresses, Reservations},
    session::Session,
    tcp_allocation::PendingTcpConnections,
};

pub struct TurnServer {
    relays: RelayAddresses,
    reservations: Reservations,
    pending_tcp: PendingTcpConnections,
    auth: Arc<StunAuthenticator>,
    obs_hub: ObservabilityHub,
    peer_policy: RelayPeerPolicy,
    tls: Option<ServerTlsAcceptor>,
    dtls_cert: Option<dimpl::DtlsCertificate>,
    dtls_resolver: Option<Arc<DynamicServerCertResolver>>,
}

impl TurnServer {
    pub fn new(ipv4: SocketAddrV4, ipv6: SocketAddrV6, auth: SharedStunProvider) -> Self {
        Self {
            relays: RelayAddresses { ipv4, ipv6 },
            reservations: Reservations::default(),
            pending_tcp: PendingTcpConnections::default(),
            auth: Arc::new(StunAuthenticator::new(auth)),
            obs_hub: ObservabilityHub::noop(),
            peer_policy: RelayPeerPolicy::PublicOnly,
            tls: None,
            dtls_cert: None,
            dtls_resolver: None,
        }
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub fn with_peer_policy(mut self, policy: RelayPeerPolicy) -> Self {
        self.peer_policy = policy;
        self
    }

    pub fn with_tls(mut self, tls: ServerTlsAcceptor) -> Self {
        self.tls = Some(tls);
        self
    }

    pub fn with_dtls(mut self, cert: dimpl::DtlsCertificate) -> Self {
        self.dtls_cert = Some(cert);
        self
    }

    pub fn with_dtls_resolver(mut self, resolver: Arc<DynamicServerCertResolver>) -> Self {
        self.dtls_resolver = Some(resolver);
        self
    }

    pub async fn bind_udp(self, address: SocketAddr) -> TurnSessionResult<BoundTurnServer> {
        if let Some(ref resolver) = self.dtls_resolver {
            resolver.require_dtls_compatibility()?;
        } else if let Some(ref cert) = self.dtls_cert {
            validate_dtls_certificate(cert)?;
        }
        Ok(self.from_udp(UdpSocket::bind(address).await?))
    }
    pub async fn bind_tcp(self, address: SocketAddr) -> TurnSessionResult<BoundTurnServer> {
        Ok(self.from_tcp(TcpListener::bind(address).await?))
    }
    pub fn from_udp(self, socket: UdpSocket) -> BoundTurnServer {
        BoundTurnServer {
            config: self,
            listener: Listener::Udp(socket),
        }
    }
    pub fn from_tcp(self, listener: TcpListener) -> BoundTurnServer {
        BoundTurnServer {
            config: self,
            listener: Listener::Tcp(listener),
        }
    }
    async fn serve_udp(
        self,
        socket: UdpSocket,
        shutdown: CancellationToken,
    ) -> TurnSessionResult<()> {
        if self.dtls_resolver.is_some() || self.dtls_cert.is_some() {
            return self.serve_dtls_udp(socket, shutdown).await;
        }
        let socket = Arc::new(socket);
        let local_addr = socket.local_addr()?;
        let mut sessions = HashMap::new();
        let mut tasks = JoinSet::new();
        let mut failed_sessions = FailureCount::default();
        let mut overload = FailureCount::default();
        let mut recv_failures = FailureCount::default();
        let mut generation = HashMap::<SocketAddr, Id>::new();
        let mut peers = HashMap::<Id, SocketAddr>::new();
        let mut recv_buf = vec![0u8; 65536];
        let mut cleanup = tokio::time::interval(Duration::from_secs(1));
        let result = loop {
            tokio::select! {
                biased;
                _=shutdown.cancelled()=>break Ok(()),
                Some(done)=tasks.join_next_with_id()=>{
                    let id = observe_udp_exit(done, &mut failed_sessions);
                    if let Some(peer)=peers.remove(&id) && generation.get(&peer)==Some(&id){
                        generation.remove(&peer);
                        sessions.remove(&peer);
                    }
                }
                _=cleanup.tick()=>self.reservations.expire(Instant::now()),
                received=socket.recv_from(&mut recv_buf)=>{
                    let (n,peer)=match received{
                        Ok(pair)=>pair,
                        Err(err) if is_transient_udp_recv_error(&err)=>{
                            if let Some(count) = recv_failures.record_at(Instant::now()) {
                                log_failure!(WARN, "turn.udp.recv", &err,
                                    err.diagnostic_or("io.failure"),
                                    "transient TURN UDP recv error ignored", count = count);
                            }
                            continue;
                        }
                        Err(err)=>break Err(err.into()),
                    };
                    let Ok(msg)=Message::decode(&recv_buf[..n]) else{continue};
                    match try_dispatch_existing(&mut sessions,peer,&msg){
                        UdpDispatchDecision::Delivered=>continue,
                        UdpDispatchDecision::DroppedFull=>{
                            observability::counter!("yams_turn_dropped_total","reason"=>"queue_full").increment(1);
                            continue
                        }
                        UdpDispatchDecision::RemovedClosed|UdpDispatchDecision::NeedsNewSession=>{}
                    }
                    if tasks.len() >= 256 || peers.values().filter(|p| p.ip() == peer.ip()).count() >= 16 {
                        if let Some(count) = overload.record_at(Instant::now()) {
                            tracing::warn!(operation = "turn.admission", code = "turn.capacity", count,
                                sessions = tasks.len(), "TURN session limit reached");
                        }
                        continue;
                    }
                    let Message::Stun(request) = msg else { continue };
                    if request.message_class() != stun_formats::header::MessageClass::Request {
                        continue;
                    }
                    let persistent = match request.message_method() {
                        stun_formats::methods::StunMethod::BINDING => false,
                        turn_formats::methods::ALLOCATE => true,
                        _ => continue,
                    };
                    let tuple = FiveTuple::new(iana_formats::protocol_numbers::UDP::PROTOCOL, local_addr, peer);
                    let (in_tx, in_rx) = mpsc::channel(32);
                    let (out_tx, mut out_rx) = mpsc::channel(32);
                    let mut session = Session::new(tuple, self.auth.clone(), self.relays, self.reservations.clone(), self.pending_tcp.clone(), out_tx, in_rx)
                        .with_observability(self.obs_hub.clone())
                        .with_peer_policy(self.peer_policy);
                    let socket = socket.clone();
                    let task = tasks.spawn(async move {
                        let Some(reply) = session.process_message(&request).await? else {
                            return Ok(());
                        };
                        send_udp_reply(&socket, peer, reply.into()).await?;
                        // Challenges and rejections own no allocation after the reply.
                        if !session.has_allocations() {
                            return Ok(());
                        }
                        let writer = async {
                            let mut dropped = FailureCount::default();
                            while let Some(message) = out_rx.recv().await {
                                if let Err(error) = send_udp_reply(&socket, peer, message).await
                                    && let Some(count) = dropped.record_at(Instant::now())
                                {
                                    log_failure!(WARN, "turn.udp.write", &error, error.diagnostic_or("turn.udp"),
                                        "TURN datagram dropped", count = count);
                                }
                            }
                        };
                        let (outcome, ()) = tokio::join!(session.run(), writer);
                        outcome
                    });
                    peers.insert(task.id(), peer);
                    // Standalone Binding never reserves a persistent route.
                    if persistent {
                        generation.insert(peer, task.id());
                        sessions.insert(peer, in_tx);
                    }
                }
            }
        };
        tasks.abort_all();
        while let Some(done) = tasks.join_next_with_id().await {
            observe_udp_exit(done, &mut failed_sessions);
        }
        result
    }
    async fn serve_dtls_udp(
        self,
        socket: UdpSocket,
        shutdown: CancellationToken,
    ) -> TurnSessionResult<()> {
        const MAX_DTLS_HANDSHAKES: usize = 64;
        const MAX_DTLS_HANDSHAKES_PER_IP: usize = 8;
        const MAX_DTLS_ESTABLISHED: usize = 256;
        const MAX_DTLS_ESTABLISHED_PER_IP: usize = 16;

        if let Some(ref resolver) = self.dtls_resolver {
            resolver.require_dtls_compatibility()?;
        } else if let Some(ref cert) = self.dtls_cert {
            validate_dtls_certificate(cert)?;
        }

        struct DtlsSlot {
            dtls: ServerDtlsSession,
            in_tx: Option<mpsc::Sender<Message>>,
            generation: Option<Id>,
            created_at: Instant,
            last_seen: Instant,
        }

        let socket = Arc::new(socket);
        let local_addr = socket.local_addr()?;
        let mut peers: HashMap<SocketAddr, DtlsSlot> = HashMap::new();
        let mut task_to_peer: HashMap<Id, SocketAddr> = HashMap::new();
        let mut tasks = JoinSet::new();
        let (dtls_out_tx, mut dtls_out_rx) = mpsc::channel::<(SocketAddr, Message)>(256);
        let mut failed_sessions = FailureCount::default();
        let mut dtls_failures = FailureCount::default();
        let mut recv_failures = FailureCount::default();
        let mut recv_buf = vec![0u8; 65536];
        let mut cleanup = tokio::time::interval(Duration::from_secs(1));

        let result = loop {
            let earliest = peers.values().filter_map(|p| p.dtls.next_timeout()).min();
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break Ok(()),
                Some(done) = tasks.join_next_with_id() => {
                    let id = observe_udp_exit(done, &mut failed_sessions);
                    if let Some(peer) = task_to_peer.remove(&id)
                        && let Some(slot) = peers.get_mut(&peer)
                        && slot.generation == Some(id)
                    {
                        slot.generation = None;
                        slot.in_tx = None;
                    }
                }
                Some((peer, message)) = dtls_out_rx.recv() => {
                    if let Some(slot) = peers.get_mut(&peer)
                        && slot.dtls.is_connected()
                        && let Ok(raw) = message.encode()
                        && let Ok(pkts) = slot.dtls.send_app_data(&raw)
                    {
                        for pkt in pkts {
                            let _ = socket.send_to(&pkt, peer).await;
                        }
                    }
                }
                _ = async {
                    match earliest {
                        Some(d) => tokio::time::sleep_until(d.into()).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    let now = Instant::now();
                    let addrs: Vec<SocketAddr> = peers.keys().copied().collect();
                    for peer in addrs {
                        let Some(slot) = peers.get_mut(&peer) else { continue };
                        if slot.dtls.next_timeout().is_some_and(|d| now >= d) {
                            match slot.dtls.handle_timeout(now) {
                                Ok(out) => {
                                    for pkt in out.packets_to_send {
                                        let _ = socket.send_to(&pkt, peer).await;
                                    }
                                    if out.closed {
                                        peers.remove(&peer);
                                    }
                                }
                                Err(_) => {
                                    peers.remove(&peer);
                                }
                            }
                        }
                    }
                }
                _ = cleanup.tick() => {
                    let now = Instant::now();
                    self.reservations.expire(now);
                    self.pending_tcp.expire(now);
                    peers.retain(|_, slot| {
                        retain_dtls_slot(
                            slot.dtls.is_connected(),
                            slot.dtls.is_closed(),
                            slot.in_tx.is_some(),
                            slot.created_at,
                            slot.last_seen,
                            now,
                        )
                    });
                }
                received = socket.recv_from(&mut recv_buf) => {
                    let (n, peer) = match received {
                        Ok(pair) => pair,
                        Err(err) if is_transient_udp_recv_error(&err) => {
                            if let Some(count) = recv_failures.record_at(Instant::now()) {
                                log_failure!(WARN, "turn.dtls.recv", &err,
                                    err.diagnostic_or("io.failure"),
                                    "transient TURNS UDP recv error ignored", count = count);
                            }
                            continue;
                        }
                        Err(err) => break Err(err.into()),
                    };
                    let now = Instant::now();
                    let was_connected = peers.get(&peer).is_some_and(|s| s.dtls.is_connected());
                    let slot = if let Some(existing) = peers.get_mut(&peer) {
                        existing
                    } else {
                        let hs_total = peers.values().filter(|s| !s.dtls.is_connected()).count();
                        let hs_per_ip = peers
                            .iter()
                            .filter(|(addr, s)| addr.ip() == peer.ip() && !s.dtls.is_connected())
                            .count();
                        if hs_per_ip >= MAX_DTLS_HANDSHAKES_PER_IP {
                            if let Some(oldest) = peers
                                .iter()
                                .filter(|(addr, s)| addr.ip() == peer.ip() && !s.dtls.is_connected())
                                .min_by_key(|(_, s)| s.created_at)
                                .map(|(addr, _)| *addr)
                            {
                                peers.remove(&oldest);
                            }
                        } else if hs_total >= MAX_DTLS_HANDSHAKES
                            && let Some(oldest) = peers
                                .iter()
                                .filter(|(_, s)| !s.dtls.is_connected())
                                .min_by_key(|(_, s)| s.created_at)
                                .map(|(addr, _)| *addr)
                        {
                            peers.remove(&oldest);
                        }
                        let cert = if let Some(ref resolver) = self.dtls_resolver {
                            match resolver.current_dtls_certificate() {
                                Ok(c) => c,
                                Err(err) => {
                                    if let Some(count) = dtls_failures.record_at(Instant::now()) {
                                        log_failure!(DEBUG, "turn.dtls.cert", &err,
                                            err.diagnostic_or("dtls.config"),
                                            "TURNS DTLS certificate unavailable", count = count);
                                    }
                                    continue;
                                }
                            }
                        } else if let Some(ref c) = self.dtls_cert {
                            c.clone()
                        } else {
                            continue;
                        };
                        let Some(dtls) = init_dtls_session(cert, now, &mut dtls_failures) else {
                            continue;
                        };
                        peers.entry(peer).or_insert(DtlsSlot {
                            dtls,
                            in_tx: None,
                            generation: None,
                            created_at: now,
                            last_seen: now,
                        })
                    };
                    slot.last_seen = now;
                    let established_before = slot.dtls.is_connected() && !slot.dtls.is_closed();
                    let out = match slot.dtls.handle_packet(now, &recv_buf[..n]) {
                        Ok(out) => out,
                        Err(err) => {
                            if let Some(count) = dtls_failures.record_at(Instant::now()) {
                                log_failure!(DEBUG, "turn.dtls.packet", &err,
                                    err.diagnostic_or("dtls.packet"),
                                    "TURNS DTLS packet rejected",
                                    established = established_before,
                                    count = count);
                            }
                            // RFC 6347 §4.1.2.7: drop invalid packets on established sessions
                            // without tearing down the active DTLS session.
                            if !established_before {
                                peers.remove(&peer);
                            }
                            continue;
                        }
                    };
                    let now_connected = slot.dtls.is_connected();
                    if !was_connected && now_connected {
                        let est_total = peers
                            .iter()
                            .filter(|(addr, s)| **addr != peer && s.dtls.is_connected())
                            .count();
                        let est_per_ip = peers
                            .iter()
                            .filter(|(addr, s)| {
                                **addr != peer && addr.ip() == peer.ip() && s.dtls.is_connected()
                            })
                            .count();
                        if est_total >= MAX_DTLS_ESTABLISHED || est_per_ip >= MAX_DTLS_ESTABLISHED_PER_IP {
                            observability::counter!("yams_turn_dropped_total", "reason" => "dtls_capacity")
                                .increment(1);
                            peers.remove(&peer);
                            continue;
                        }
                    }
                    let Some(slot) = peers.get_mut(&peer) else {
                        continue;
                    };
                    for pkt in out.packets_to_send {
                        let _ = socket.send_to(&pkt, peer).await;
                    }
                    for app_pkt in out.app_packets {
                        let Ok(mut msg) = Message::decode(&app_pkt) else { continue };
                        if let Some(ref tx) = slot.in_tx {
                            match tx.try_send(msg) {
                                Ok(()) => continue,
                                Err(mpsc::error::TrySendError::Full(_)) => continue,
                                Err(mpsc::error::TrySendError::Closed(returned)) => {
                                    slot.in_tx = None;
                                    slot.generation = None;
                                    msg = returned;
                                }
                            }
                        }
                        let Message::Stun(request) = msg else { continue };
                        if request.message_class() != stun_formats::header::MessageClass::Request {
                            continue;
                        }
                        let persistent = match request.message_method() {
                            stun_formats::methods::StunMethod::BINDING => false,
                            turn_formats::methods::ALLOCATE => true,
                            _ => continue,
                        };
                        let tuple = FiveTuple::new(iana_formats::protocol_numbers::UDP::PROTOCOL, local_addr, peer);
                        let (in_tx, in_rx) = mpsc::channel(32);
                        let (sess_out_tx, mut sess_out_rx) = mpsc::channel::<Message>(32);
                        let mut session = Session::new(
                            tuple,
                            self.auth.clone(),
                            self.relays,
                            self.reservations.clone(),
                            self.pending_tcp.clone(),
                            sess_out_tx,
                            in_rx,
                        )
                        .with_observability(self.obs_hub.clone())
                        .with_peer_policy(self.peer_policy);
                        let dtls_out_tx = dtls_out_tx.clone();
                        let task = tasks.spawn(async move {
                            let Some(reply) = session.process_message(&request).await? else {
                                return Ok(());
                            };
                            let _ = dtls_out_tx.send((peer, reply.into())).await;
                            if !session.has_allocations() {
                                return Ok(());
                            }
                            let forward = async {
                                while let Some(m) = sess_out_rx.recv().await {
                                    if dtls_out_tx.send((peer, m)).await.is_err() {
                                        break;
                                    }
                                }
                            };
                            let (outcome, ()) = tokio::join!(session.run(), forward);
                            outcome
                        });
                        task_to_peer.insert(task.id(), peer);
                        if persistent {
                            slot.generation = Some(task.id());
                            slot.in_tx = Some(in_tx);
                        }
                    }
                    if out.closed {
                        peers.remove(&peer);
                    }
                }
            }
        };
        tasks.abort_all();
        while let Some(done) = tasks.join_next_with_id().await {
            observe_udp_exit(done, &mut failed_sessions);
        }
        result
    }

    async fn serve_tcp(
        self,
        listener: TcpListener,
        stop: CancellationToken,
    ) -> TurnSessionResult<()> {
        let local_addr = listener.local_addr()?;
        // Separate pre-auth, control, and RFC 6062 CONNECTION-BIND data semaphores so idle
        // unauthenticated sockets or full control slots never starve admission or data binds.
        let preauth_capacity = Arc::new(tokio::sync::Semaphore::new(256));
        let control_capacity = Arc::new(tokio::sync::Semaphore::new(256));
        let bind_capacity = Arc::new(tokio::sync::Semaphore::new(256));
        let reservations = self.reservations.clone();
        let pending_tcp = self.pending_tcp.clone();
        let peer_policy = self.peer_policy;
        let tls = self.tls.clone();
        let tls_failures = Arc::new(std::sync::Mutex::new(FailureCount::default()));
        let sessions =
            server_utils::tcp::serve_tcp(listener, stop, move |socket, peer, shutdown| {
                let tuple = FiveTuple::new(
                    iana_formats::protocol_numbers::TCP::PROTOCOL,
                    local_addr,
                    peer,
                );
                let (
                    relays,
                    reservations,
                    pending_tcp,
                    auth,
                    obs_hub,
                    preauth_capacity,
                    control_capacity,
                    bind_capacity,
                ) = (
                    self.relays,
                    self.reservations.clone(),
                    self.pending_tcp.clone(),
                    self.auth.clone(),
                    self.obs_hub.clone(),
                    preauth_capacity.clone(),
                    control_capacity.clone(),
                    bind_capacity.clone(),
                );
                let tls = tls.clone();
                let tls_failures = tls_failures.clone();
                async move {
                    match tls {
                        Some(acceptor) => match acceptor.accept(socket, &shutdown).await {
                            Ok(tls_stream) => {
                                run_tcp_or_bind(
                                    tls_stream,
                                    tuple,
                                    relays,
                                    reservations,
                                    pending_tcp,
                                    auth,
                                    obs_hub,
                                    peer_policy,
                                    preauth_capacity,
                                    control_capacity,
                                    bind_capacity,
                                    shutdown,
                                )
                                .await;
                            }
                            Err(server_utils::tls::ServerTlsError::Cancelled) => {}
                            Err(error) => {
                                let count = tls_failures
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .record_at(Instant::now());
                                if let Some(count) = count {
                                    log_failure!(
                                        DEBUG,
                                        "turns.handshake",
                                        &error,
                                        error.diagnostic_or("tls.handshake"),
                                        "TURNS handshake failed",
                                        count = count
                                    );
                                }
                            }
                        },
                        None => {
                            run_tcp_or_bind(
                                socket,
                                tuple,
                                relays,
                                reservations,
                                pending_tcp,
                                auth,
                                obs_hub,
                                peer_policy,
                                preauth_capacity,
                                control_capacity,
                                bind_capacity,
                                shutdown,
                            )
                            .await;
                        }
                    }
                }
            });
        tokio::pin!(sessions);
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                result = &mut sessions => return Ok(result?),
                _ = tick.tick() => {
                    let now = Instant::now();
                    reservations.expire(now);
                    pending_tcp.expire(now);
                }
            }
        }
    }
}

const DTLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const DTLS_IDLE: Duration = Duration::from_secs(120);
const INITIAL_TCP_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

fn init_dtls_session(
    cert: dimpl::DtlsCertificate,
    now: Instant,
    failures: &mut FailureCount,
) -> Option<ServerDtlsSession> {
    match ServerDtlsSession::new(cert, now) {
        Ok(session) => Some(session),
        Err(err) => {
            if let Some(count) = failures.record_at(now) {
                log_failure!(
                    WARN,
                    "turn.dtls.init",
                    &err,
                    err.diagnostic_or("dtls.config"),
                    "TURNS DTLS session initialization failed",
                    count = count
                );
            }
            None
        }
    }
}

fn retain_dtls_slot(
    connected: bool,
    closed: bool,
    has_active_allocation: bool,
    created_at: Instant,
    last_seen: Instant,
    now: Instant,
) -> bool {
    if closed {
        return false;
    }
    if !connected {
        return now.saturating_duration_since(created_at) < DTLS_HANDSHAKE_TIMEOUT;
    }
    has_active_allocation || now.saturating_duration_since(last_seen) < DTLS_IDLE
}

fn observe_udp_exit(
    done: Result<(Id, TurnSessionResult<()>), tokio::task::JoinError>,
    failed: &mut FailureCount,
) -> Id {
    match done {
        Ok((id, result)) => {
            if let Err(error) = result
                && let Some(count) = failed.record_at(Instant::now())
            {
                log_failure!(
                    WARN,
                    "turn.udp.session",
                    &error,
                    error.diagnostic_or("turn.session"),
                    "TURN session failed",
                    task_id = tracing::field::display(id),
                    count = count
                );
            }
            id
        }
        Err(error) => {
            if !error.is_cancelled() {
                log_task_exit!("turn.udp.session", &error);
            }
            error.id()
        }
    }
}

async fn send_udp_reply(
    socket: &UdpSocket,
    peer: SocketAddr,
    message: Message,
) -> TurnSessionResult<()> {
    let bytes = message.encode().ctx(TurnSessionError::Framing, |e| {
        frame!("turn.udp.encode").with_reason(e.diagnostic())
    })?;
    socket
        .send_to(&bytes, peer)
        .await
        .ctx(TurnSessionError::Io, |e| {
            frame!("turn.udp.send", bytes = bytes.len(), ipv6 = peer.is_ipv6())
                .with_reason(e.diagnostic())
        })?;
    Ok(())
}

enum Listener {
    Tcp(TcpListener),
    Udp(UdpSocket),
}
pub struct BoundTurnServer {
    config: TurnServer,
    listener: Listener,
}
impl BoundTurnServer {
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        match &self.listener {
            Listener::Udp(socket) => socket.local_addr(),
            Listener::Tcp(listener) => listener.local_addr(),
        }
    }
    pub async fn serve(self, shutdown: CancellationToken) -> TurnSessionResult<()> {
        match self.listener {
            Listener::Udp(socket) => self.config.serve_udp(socket, shutdown).await,
            Listener::Tcp(listener) => self.config.serve_tcp(listener, shutdown).await,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_tcp_or_bind<IO: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    stream: IO,
    tuple: FiveTuple,
    addresses: RelayAddresses,
    reservations: Reservations,
    pending_tcp: PendingTcpConnections,
    auth: Arc<StunAuthenticator>,
    obs_hub: ObservabilityHub,
    peer_policy: RelayPeerPolicy,
    preauth_capacity: Arc<tokio::sync::Semaphore>,
    control_capacity: Arc<tokio::sync::Semaphore>,
    bind_capacity: Arc<tokio::sync::Semaphore>,
    shutdown: CancellationToken,
) {
    let peer = tuple.remote_addr();
    tokio::select! {
        _ = shutdown.cancelled() => {}
        result = handle_tcp_session(
            stream,
            tuple,
            addresses,
            reservations,
            pending_tcp,
            auth,
            obs_hub,
            peer_policy,
            preauth_capacity,
            control_capacity,
            bind_capacity,
            shutdown.clone(),
        ) => {
            if let Err(error) = result {
                if matches!(error, TurnSessionError::Read(_)) {
                    log_failure!(DEBUG, "turn.tcp.session", &error, error.diagnostic_or("turn.session"),
                        "TURN connection ended", ipv6 = peer.is_ipv6());
                } else {
                    log_failure!(WARN, "turn.tcp.session", &error, error.diagnostic_or("turn.session"),
                        "TURN session failed", ipv6 = peer.is_ipv6());
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_tcp_session<IO: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    stream: IO,
    tuple: FiveTuple,
    addresses: RelayAddresses,
    reservations: Reservations,
    pending_tcp: PendingTcpConnections,
    auth: Arc<StunAuthenticator>,
    obs_hub: ObservabilityHub,
    peer_policy: RelayPeerPolicy,
    preauth_capacity: Arc<tokio::sync::Semaphore>,
    control_capacity: Arc<tokio::sync::Semaphore>,
    bind_capacity: Arc<tokio::sync::Semaphore>,
    shutdown: CancellationToken,
) -> TurnSessionResult<()> {
    let Ok(preauth_permit) = preauth_capacity.try_acquire_owned() else {
        return Ok(());
    };
    let mut framed = Framed::new(stream, MessageFramed);
    const IDLE: Duration = Duration::from_secs(120);
    let first = tokio::time::timeout(INITIAL_TCP_FRAME_TIMEOUT, framed.next())
        .await
        .ctx(TurnSessionError::Read, |_| {
            frame!(
                "turn.tcp.read",
                timeout_s = INITIAL_TCP_FRAME_TIMEOUT.as_secs()
            )
            .with_reason(yams_diagnostics::reason!("turn.initial_frame_timeout"))
        })?;
    let Some(first) = first else {
        return Ok(());
    };
    let first = first.ctx(TurnSessionError::Read, |e| {
        frame!("turn.tcp.read").with_reason(e.diagnostic())
    })?;

    // RFC 6062: a fresh control connection starting with CONNECTION-BIND becomes a raw byte splice.
    if let Message::Stun(ref req) = first
        && req.message_class() == stun_formats::header::MessageClass::Request
        && req.message_method() == methods::CONNECTION_BIND
    {
        let Ok(_bind_permit) = bind_capacity.try_acquire_owned() else {
            return Ok(());
        };
        drop(preauth_permit);
        let engine = crate::session_engine::TurnServerSessionEngine::new(tuple.clone())
            .with_peer_policy(peer_policy);
        let auth_req = match engine.build_auth_request(req, server_utils::auth::StunAction::Manage)
        {
            Ok(r) => r,
            Err(_) => return Ok(()),
        };
        let decision = auth.lookup(&auth_req).await?.and_then(|d| match d {
            server_utils::auth::StunDecision::Verify(secret) => Ok(secret),
            server_utils::auth::StunDecision::OpenBinding => {
                Err(server_utils::auth::StunAuthError::Forbidden)
            }
        });
        let (signing_key, username) = match engine.verify_authenticated_request(
            req,
            auth_req.credential.username,
            decision,
        )? {
            crate::session_engine::TurnAuthVerdict::Authorized {
                signing_key,
                username,
            } => (signing_key, username),
            crate::session_engine::TurnAuthVerdict::Reject(reply) => {
                let _ = framed.send(reply.into()).await;
                return Ok(());
            }
            crate::session_engine::TurnAuthVerdict::SilentDrop => return Ok(()),
        };
        let cid = match req.get_attr::<ConnectionId>().transpose()? {
            Some(c) => c.value(),
            None => {
                let err = TurnSessionError::InvalidAllocate.into_error_response(
                    req,
                    stun_formats::builder::Signing::fingerprint()
                        .with_optional_integrity_key(signing_key.as_deref()),
                )?;
                let _ = framed.send(err.into()).await;
                return Ok(());
            }
        };
        let mut entry = match pending_tcp.claim(
            cid,
            username.as_deref(),
            tuple.local_addr(),
            tuple.remote_addr().ip(),
        ) {
            Ok(entry) => entry,
            Err(err) => {
                let reply = err.into_error_response(
                    req,
                    stun_formats::builder::Signing::fingerprint()
                        .with_optional_integrity_key(signing_key.as_deref()),
                )?;
                let _ = framed.send(reply.into()).await;
                return Ok(());
            }
        };
        if entry.cancel.is_cancelled() {
            let reply = TurnSessionError::InvalidAllocate.into_error_response(
                req,
                stun_formats::builder::Signing::fingerprint()
                    .with_optional_integrity_key(signing_key.as_deref()),
            )?;
            let _ = framed.send(reply.into()).await;
            return Ok(());
        }
        let ok_reply = engine.build_empty_response(req, signing_key)?;
        framed
            .send(ok_reply.into())
            .await
            .ctx(TurnSessionError::Framing, |e| {
                frame!("turn.connection_bind.reply").with_reason(e.diagnostic())
            })?;
        framed.flush().await.ctx(TurnSessionError::Framing, |e| {
            frame!("turn.connection_bind.flush").with_reason(e.diagnostic())
        })?;
        let parts = framed.into_parts();
        let mut client_io = parts.io;
        if !parts.read_buf.is_empty() {
            const PREFIX_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
            tokio::select! {
                _ = entry.cancel.cancelled() => return Ok(()),
                _ = shutdown.cancelled() => return Ok(()),
                res = tokio::time::timeout(
                    PREFIX_WRITE_TIMEOUT,
                    entry.peer_stream.write_all(&parts.read_buf),
                ) => {
                    res.ctx(TurnSessionError::Timeout, |_| {
                        frame!("turn.connection_bind.prefix", timeout_s = PREFIX_WRITE_TIMEOUT.as_secs())
                    })?
                    .ctx(TurnSessionError::Io, |e| {
                        frame!("turn.connection_bind.prefix").with_reason(e.diagnostic())
                    })?;
                }
            }
        }
        tokio::select! {
            _ = entry.cancel.cancelled() => {}
            _ = shutdown.cancelled() => {}
            res = tokio::io::copy_bidirectional(&mut client_io, &mut entry.peer_stream) => {
                let _ = res;
            }
        }
        return Ok(());
    }

    let Ok(_control_permit) = control_capacity.try_acquire_owned() else {
        return Ok(());
    };
    drop(preauth_permit);
    let (in_tx, in_rx) = mpsc::channel(32);
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(32);
    let session = Session::new(
        tuple,
        auth,
        addresses,
        reservations,
        pending_tcp,
        out_tx,
        in_rx,
    )
    .with_observability(obs_hub)
    .with_peer_policy(peer_policy);
    if in_tx.send(first).await.is_err() {
        return Ok(());
    }
    let (mut sink, mut source) = framed.split();
    let reader = async move {
        while let Some(message) =
            tokio::time::timeout(IDLE, source.next())
                .await
                .ctx(TurnSessionError::Read, |_| {
                    frame!("turn.tcp.read", timeout_s = IDLE.as_secs())
                        .with_reason(yams_diagnostics::reason!("turn.idle_timeout"))
                })?
        {
            let message = message.ctx(TurnSessionError::Read, |e| {
                frame!("turn.tcp.read").with_reason(e.diagnostic())
            })?;
            // The session has already exited and owns the reason.
            if in_tx.send(message).await.is_err() {
                break;
            }
        }
        Ok(())
    };
    let writer = async move {
        const WRITE: Duration = Duration::from_secs(5);
        while let Some(message) = out_rx.recv().await {
            tokio::time::timeout(WRITE, sink.send(message))
                .await
                .ctx(TurnSessionError::Timeout, |_| {
                    frame!("turn.tcp.write", timeout_s = WRITE.as_secs())
                })?
                .ctx(TurnSessionError::Framing, |e| {
                    frame!("turn.tcp.write").with_reason(e.diagnostic())
                })?;
        }
        Ok(())
    };
    drive_tcp(reader, session.run(), writer).await
}

/// EOF and deallocation can both leave the final reply queued. Drain to
/// one absolute deadline while retaining the first observed failure.
async fn drive_tcp(
    reader: impl Future<Output = TurnSessionResult<()>>,
    session: impl Future<Output = TurnSessionResult<()>>,
    writer: impl Future<Output = TurnSessionResult<()>>,
) -> TurnSessionResult<()> {
    const DRAIN: Duration = Duration::from_secs(5);
    tokio::pin!(reader, session, writer);
    let mut first = Ok(());
    let mut reading = true;
    let mut running = true;
    let mut deadline = None;
    loop {
        let progress = async {
            tokio::select! {
                biased;
                result = &mut session, if running => {
                    running = false;
                    reading = false;
                    (false, result)
                }
                result = &mut writer => (true, result),
                result = &mut reader, if reading => {
                    reading = false;
                    (false, result)
                }
            }
        };
        let (finished, result) = match deadline {
            None => progress.await,
            Some(at) => match tokio::time::timeout_at(at, progress)
                .await
                .ctx(TurnSessionError::Timeout, |_| {
                    frame!("turn.tcp.drain", timeout_s = DRAIN.as_secs())
                }) {
                Ok(step) => step,
                Err(error) => (true, Err(error)),
            },
        };
        if let Err(error) = result {
            if first.is_ok() {
                first = Err(error);
            } else {
                log_failure!(
                    WARN,
                    "turn.tcp.drain",
                    &error,
                    error.diagnostic_or("turn.drain"),
                    "Additional TURN failure during shutdown"
                );
            }
        }
        if finished {
            return first;
        }
        deadline.get_or_insert_with(|| tokio::time::Instant::now() + DRAIN);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UdpDispatchDecision {
    Delivered,
    DroppedFull,
    RemovedClosed,
    NeedsNewSession,
}

fn try_dispatch_existing(
    sessions: &mut HashMap<SocketAddr, mpsc::Sender<Message>>,
    remote_addr: SocketAddr,
    msg: &Message,
) -> UdpDispatchDecision {
    let Some(tx) = sessions.get(&remote_addr) else {
        return UdpDispatchDecision::NeedsNewSession;
    };
    match tx.try_send(msg.clone()) {
        Ok(()) => UdpDispatchDecision::Delivered,
        Err(mpsc::error::TrySendError::Full(_)) => UdpDispatchDecision::DroppedFull,
        Err(mpsc::error::TrySendError::Closed(_)) => {
            sessions.remove(&remote_addr);
            UdpDispatchDecision::RemovedClosed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    #[tokio::test(start_paused = true)]
    async fn tcp_drain_is_bounded_and_preserves_a_prior_error() {
        use std::future::pending;
        use std::io;
        let error = drive_tcp(async { Ok(()) }, pending(), pending())
            .await
            .unwrap_err();
        assert!(matches!(error, TurnSessionError::Timeout(_)));
        assert_eq!(
            yams_diagnostics::DiagnosticReport::capture(&error).frames()[0].operation(),
            "turn.tcp.drain"
        );
        assert!(yams_diagnostics::find_source::<tokio::time::error::Elapsed>(&error).is_some());

        let error = drive_tcp(
            async { Err(io::Error::from(io::ErrorKind::ConnectionReset).into()) },
            pending(),
            pending(),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, TurnSessionError::Io(_)));
        assert_eq!(
            yams_diagnostics::find_source::<io::Error>(&error)
                .unwrap()
                .kind(),
            io::ErrorKind::ConnectionReset
        );
    }

    #[tokio::test(start_paused = true)]
    async fn tcp_half_close_still_drains_the_last_response() {
        use std::cell::Cell;
        let flushed = Cell::new(false);
        drive_tcp(
            async { Ok(()) },
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Ok(())
            },
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                flushed.set(true);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert!(flushed.get());
    }

    #[test]
    fn udp_dispatch_full_retains_live_session_and_closed_removes_stale_entry() {
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 40000));
        let msg = Message::ChannelData(turn_formats::channel_data::ChannelData {
            channel_number: 0x4000,
            length: 0,
            application_data: Vec::new(),
        });

        // Unknown peer needs a new session
        let mut sessions = HashMap::new();
        assert_eq!(
            try_dispatch_existing(&mut sessions, addr, &msg),
            UdpDispatchDecision::NeedsNewSession
        );

        // Full channel must keep the existing session entry intact
        let (tx, mut rx) = mpsc::channel(1);
        sessions.insert(addr, tx);
        assert_eq!(
            try_dispatch_existing(&mut sessions, addr, &msg),
            UdpDispatchDecision::Delivered
        );
        assert_eq!(
            try_dispatch_existing(&mut sessions, addr, &msg),
            UdpDispatchDecision::DroppedFull
        );
        assert!(sessions.contains_key(&addr));
        assert!(rx.try_recv().is_ok());

        // Closed channel removes stale entry and reports teardown without rebuilding immediately
        drop(rx);
        assert_eq!(
            try_dispatch_existing(&mut sessions, addr, &msg),
            UdpDispatchDecision::RemovedClosed
        );
        assert!(!sessions.contains_key(&addr));
    }

    #[tokio::test]
    async fn tcp_connect_rejects_loopback_under_default_public_only_policy() {
        use server_utils::auth::{
            StunAuthFuture, StunAuthRequest, StunCredentialProvider, StunSecret,
        };
        use stun_formats::{
            attributes::rfc8489::{Nonce, Realm, Username},
            builder::Signing,
            header::TransactionId,
        };
        use turn_formats::attributes::rfc8656::{RequestedTransport, XorPeerAddress};

        #[derive(Debug)]
        struct TestAuth;
        impl StunCredentialProvider for TestAuth {
            fn lookup<'a>(&'a self, _: &'a StunAuthRequest) -> StunAuthFuture<'a> {
                Box::pin(async {
                    Ok(server_utils::auth::StunDecision::Verify(
                        StunSecret::long_term_from_password("alice", "r", "n", "secret"),
                    ))
                })
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let srv = TurnServer::new(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            SocketAddrV6::new(std::net::Ipv6Addr::LOCALHOST, 0, 0, 0),
            Arc::new(TestAuth),
        );
        let task = tokio::spawn(srv.from_tcp(listener).serve(stop.clone()));

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut framed = Framed::new(stream, MessageFramed);
        let alloc =
            stun_formats::message::Message::request(methods::ALLOCATE, TransactionId::new_random())
                .attr(&RequestedTransport::new(
                    iana_formats::protocol_numbers::TCP::PROTOCOL,
                ))
                .unwrap()
                .attr(&Username("alice".into()))
                .unwrap()
                .attr(&Realm("r".into()))
                .unwrap()
                .attr(&Nonce("n".into()))
                .unwrap()
                .finish(Signing::fingerprint().with_long_term_integrity("alice", "r", "secret"))
                .unwrap();
        framed.send(alloc.into()).await.unwrap();
        let Some(Ok(Message::Stun(alloc_resp))) = framed.next().await else {
            panic!("expected allocate response");
        };
        assert_eq!(
            alloc_resp.message_class(),
            stun_formats::header::MessageClass::SuccessResponse
        );

        let peer_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer_listener.local_addr().unwrap();
        let connect =
            stun_formats::message::Message::request(methods::CONNECT, TransactionId::new_random())
                .attr(&XorPeerAddress::new(peer_addr))
                .unwrap()
                .attr(&Username("alice".into()))
                .unwrap()
                .attr(&Realm("r".into()))
                .unwrap()
                .attr(&Nonce("n".into()))
                .unwrap()
                .finish(Signing::fingerprint().with_long_term_integrity("alice", "r", "secret"))
                .unwrap();
        framed.send(connect.into()).await.unwrap();
        let Some(Ok(Message::Stun(connect_resp))) = framed.next().await else {
            panic!("expected connect response");
        };
        assert_eq!(
            connect_resp
                .get_attr::<stun_formats::attributes::rfc8489::ErrorCode>()
                .unwrap()
                .unwrap()
                .code,
            403
        );
        stop.cancel();
        let _ = task.await;
    }

    #[test]
    fn dtls_idle_sweep_retains_active_allocation_and_expires_half_open_handshake() {
        let now = Instant::now();
        assert!(retain_dtls_slot(
            true,
            false,
            true,
            now,
            now,
            now + DTLS_IDLE + Duration::from_secs(60),
        ));
        assert!(!retain_dtls_slot(
            true,
            false,
            false,
            now,
            now,
            now + DTLS_IDLE,
        ));
        assert!(!retain_dtls_slot(
            false,
            false,
            false,
            now,
            now + Duration::from_secs(9),
            now + DTLS_HANDSHAKE_TIMEOUT,
        ));
        assert!(!retain_dtls_slot(true, true, true, now, now, now));
    }

    #[tokio::test]
    async fn bind_udp_rejects_rsa_dtls_key_upfront_and_accepts_ecdsa() {
        use server_utils::tls::{CertificateSource, ServerTlsConfig, ServerTlsError};
        let dir = std::env::temp_dir().join(format!("yams-turn-rsa-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        let status = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                key_path.to_str().unwrap(),
                "-out",
                cert_path.to_str().unwrap(),
                "-subj",
                "/CN=localhost",
                "-days",
                "1",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("openssl required for RSA-2048 TURN DTLS test");
        assert!(status.success());

        let rsa_acceptor = ServerTlsConfig::new(
            CertificateSource::try_from((Some(cert_path), Some(key_path))).unwrap(),
        )
        .prepare()
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let auth: SharedStunProvider = Arc::new(server_utils::auth::OpenBinding);
        let mk = || {
            TurnServer::new(
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
                SocketAddrV6::new(std::net::Ipv6Addr::LOCALHOST, 0, 0, 0),
                auth.clone(),
            )
        };
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

        let err_resolver = mk()
            .with_dtls_resolver(rsa_acceptor.resolver().clone())
            .bind_udp(addr)
            .await
            .err()
            .unwrap();
        assert!(matches!(
            err_resolver,
            TurnSessionError::Dtls(src)
                if yams_diagnostics::find_source::<ServerTlsError>(&src)
                    .is_some_and(|e| matches!(e, ServerTlsError::UnsupportedDtlsKey))
        ));
        let rsa_cert = rsa_acceptor.resolver().current_dtls_certificate().unwrap();
        let err_direct = mk().with_dtls(rsa_cert).bind_udp(addr).await.err().unwrap();
        assert!(matches!(
            err_direct,
            TurnSessionError::Dtls(src)
                if yams_diagnostics::find_source::<ServerTlsError>(&src)
                    .is_some_and(|e| matches!(e, ServerTlsError::UnsupportedDtlsKey))
        ));

        let ec_acceptor = ServerTlsConfig::new(CertificateSource::Ephemeral)
            .prepare()
            .await
            .unwrap();
        assert!(
            mk().with_dtls_resolver(ec_acceptor.resolver().clone())
                .bind_udp(addr)
                .await
                .is_ok()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn tcp_preauth_first_frame_times_out_quickly_and_is_bounded() {
        let tuple = FiveTuple::new(
            iana_formats::protocol_numbers::TCP::PROTOCOL,
            "127.0.0.1:3478".parse().unwrap(),
            "127.0.0.1:50000".parse().unwrap(),
        );
        let relays = RelayAddresses {
            ipv4: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            ipv6: SocketAddrV6::new(std::net::Ipv6Addr::LOCALHOST, 0, 0, 0),
        };
        let auth = Arc::new(StunAuthenticator::new(Arc::new(
            server_utils::auth::OpenBinding,
        )));

        // Exhausted pre-auth semaphore returns immediately without blocking on read.
        let (srv_io, mut cli_io) = tokio::io::duplex(1024);
        let start = tokio::time::Instant::now();
        handle_tcp_session(
            srv_io,
            tuple.clone(),
            relays,
            Reservations::default(),
            PendingTcpConnections::default(),
            auth.clone(),
            ObservabilityHub::noop(),
            RelayPeerPolicy::PublicOnly,
            Arc::new(tokio::sync::Semaphore::new(0)),
            Arc::new(tokio::sync::Semaphore::new(1)),
            Arc::new(tokio::sync::Semaphore::new(1)),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(start.elapsed(), Duration::ZERO);
        let mut probe = [0u8; 1];
        assert_eq!(
            tokio::io::AsyncReadExt::read(&mut cli_io, &mut probe)
                .await
                .unwrap(),
            0
        );

        // Idle unauthenticated socket times out at INITIAL_TCP_FRAME_TIMEOUT (5s), not 120s.
        let (srv_io2, _cli_io2) = tokio::io::duplex(1024);
        let start2 = tokio::time::Instant::now();
        let err = handle_tcp_session(
            srv_io2,
            tuple,
            relays,
            Reservations::default(),
            PendingTcpConnections::default(),
            auth,
            ObservabilityHub::noop(),
            RelayPeerPolicy::PublicOnly,
            Arc::new(tokio::sync::Semaphore::new(1)),
            Arc::new(tokio::sync::Semaphore::new(1)),
            Arc::new(tokio::sync::Semaphore::new(1)),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(start2.elapsed(), INITIAL_TCP_FRAME_TIMEOUT);
        assert!(matches!(err, TurnSessionError::Read(_)));
        let report = yams_diagnostics::DiagnosticReport::capture(&err);
        assert_eq!(report.code(), "turn.initial_frame_timeout");
    }

    #[tokio::test]
    async fn turn_dtls_init_failure_logs_rate_limited_warning() {
        let mut failures = FailureCount::default();
        let invalid = dimpl::DtlsCertificate {
            certificate: Vec::new(),
            private_key: Vec::new(),
        };
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(logs.writer())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..4 {
                assert!(
                    init_dtls_session(invalid.clone(), Instant::now(), &mut failures).is_none()
                );
            }
        });
        let output = logs.contents();
        // FailureCount logs at powers of two (1, 2, 4 -> 3 lines for 4 failures).
        assert_eq!(output.lines().count(), 3, "{output}");
        for expected in ["WARN", "turn.dtls.init", "tls.empty_chain", "count=4"] {
            assert!(output.contains(expected), "{output}");
        }
    }

    #[tokio::test]
    async fn connection_bind_rejects_cancelled_pending_entry_with_400() {
        use server_utils::auth::{
            StunAuthFuture, StunAuthRequest, StunCredentialProvider, StunSecret,
        };
        use stun_formats::{
            attributes::rfc8489::{Nonce, Realm, Username},
            builder::Signing,
            header::TransactionId,
        };

        #[derive(Debug)]
        struct TestAuth;
        impl StunCredentialProvider for TestAuth {
            fn lookup<'a>(&'a self, _: &'a StunAuthRequest) -> StunAuthFuture<'a> {
                Box::pin(async {
                    Ok(server_utils::auth::StunDecision::Verify(
                        StunSecret::long_term_from_password("alice", "r", "n", "secret"),
                    ))
                })
            }
        }

        // Spin up a TCP allocation, open a peer connection to create a pending entry,
        // cancel the pending entry directly by dropping the allocation (Wait: use a real
        // peer listener + CONNECT + Refresh(0) to expire/cancel the allocation!).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let srv = TurnServer::new(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            SocketAddrV6::new(std::net::Ipv6Addr::LOCALHOST, 0, 0, 0),
            Arc::new(TestAuth),
        )
        .with_peer_policy(RelayPeerPolicy::AllowLoopback);
        let task = tokio::spawn(srv.from_tcp(listener).serve(stop.clone()));

        let ctrl_stream = tokio::net::TcpStream::connect(server_addr).await.unwrap();
        let mut ctrl = Framed::new(ctrl_stream, MessageFramed);
        let sign = || Signing::fingerprint().with_long_term_integrity("alice", "r", "secret");
        let alloc =
            stun_formats::message::Message::request(methods::ALLOCATE, TransactionId::new_random())
                .attr(&turn_formats::attributes::rfc8656::RequestedTransport::new(
                    iana_formats::protocol_numbers::TCP::PROTOCOL,
                ))
                .unwrap()
                .attr(&Username("alice".into()))
                .unwrap()
                .attr(&Realm("r".into()))
                .unwrap()
                .attr(&Nonce("n".into()))
                .unwrap()
                .finish(sign())
                .unwrap();
        ctrl.send(alloc.into()).await.unwrap();
        let Some(Ok(Message::Stun(alloc_resp))) = ctrl.next().await else {
            panic!("expected allocate response");
        };
        assert_eq!(
            alloc_resp.message_class(),
            stun_formats::header::MessageClass::SuccessResponse
        );

        let peer_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer_listener.local_addr().unwrap();
        let perm = stun_formats::message::Message::request(
            methods::CREATE_PERMISSION,
            TransactionId::new_random(),
        )
        .attr(&turn_formats::attributes::rfc8656::XorPeerAddress::new(
            SocketAddr::new(peer_addr.ip(), 0),
        ))
        .unwrap()
        .attr(&Username("alice".into()))
        .unwrap()
        .attr(&Realm("r".into()))
        .unwrap()
        .attr(&Nonce("n".into()))
        .unwrap()
        .finish(sign())
        .unwrap();
        ctrl.send(perm.into()).await.unwrap();
        let Some(Ok(Message::Stun(perm_resp))) = ctrl.next().await else {
            panic!("expected create-permission response");
        };
        assert_eq!(
            perm_resp.message_class(),
            stun_formats::header::MessageClass::SuccessResponse
        );
        let peer_accept = tokio::spawn(async move { peer_listener.accept().await.unwrap().0 });
        let connect =
            stun_formats::message::Message::request(methods::CONNECT, TransactionId::new_random())
                .attr(&turn_formats::attributes::rfc8656::XorPeerAddress::new(
                    peer_addr,
                ))
                .unwrap()
                .attr(&Username("alice".into()))
                .unwrap()
                .attr(&Realm("r".into()))
                .unwrap()
                .attr(&Nonce("n".into()))
                .unwrap()
                .finish(sign())
                .unwrap();
        ctrl.send(connect.into()).await.unwrap();
        let Some(Ok(Message::Stun(connect_resp))) = ctrl.next().await else {
            panic!("expected connect response");
        };
        assert_eq!(
            connect_resp.message_class(),
            stun_formats::header::MessageClass::SuccessResponse
        );
        let _peer_side = peer_accept.await.unwrap();
        let cid = connect_resp
            .get_attr::<ConnectionId>()
            .unwrap()
            .unwrap()
            .value();

        // Deallocate via REFRESH(LIFETIME=0), cancelling the allocation token.
        let refresh =
            stun_formats::message::Message::request(methods::REFRESH, TransactionId::new_random())
                .attr(&turn_formats::attributes::rfc8656::Lifetime::new(0))
                .unwrap()
                .attr(&Username("alice".into()))
                .unwrap()
                .attr(&Realm("r".into()))
                .unwrap()
                .attr(&Nonce("n".into()))
                .unwrap()
                .finish(sign())
                .unwrap();
        ctrl.send(refresh.into()).await.unwrap();
        let Some(Ok(Message::Stun(refresh_resp))) = ctrl.next().await else {
            panic!("expected refresh response");
        };
        assert_eq!(
            refresh_resp.message_class(),
            stun_formats::header::MessageClass::SuccessResponse
        );

        // Give the cancelled allocation task a tick to drop and cancel pending entries.
        tokio::task::yield_now().await;

        let data_stream = tokio::net::TcpStream::connect(server_addr).await.unwrap();
        let mut data = Framed::new(data_stream, MessageFramed);
        let bind_req = stun_formats::message::Message::request(
            methods::CONNECTION_BIND,
            TransactionId::new_random(),
        )
        .attr(&ConnectionId::new(cid))
        .unwrap()
        .attr(&Username("alice".into()))
        .unwrap()
        .attr(&Realm("r".into()))
        .unwrap()
        .attr(&Nonce("n".into()))
        .unwrap()
        .finish(sign())
        .unwrap();
        data.send(bind_req.into()).await.unwrap();
        let Some(Ok(Message::Stun(bind_resp))) = data.next().await else {
            panic!("expected CONNECTION-BIND error response");
        };
        assert_eq!(
            bind_resp.message_class(),
            stun_formats::header::MessageClass::ErrorResponse
        );
        assert_eq!(
            bind_resp
                .get_attr::<stun_formats::attributes::rfc8489::ErrorCode>()
                .unwrap()
                .unwrap()
                .code,
            400
        );
        stop.cancel();
        let _ = task.await;
    }
}
