//! Thin single-loop Tokio driver for standalone RFC 8489 STUN Server (UDP & TCP)
//! backed by Sans-I/O [`StunServerEngine`], [`SharedStunProvider`], and [`StunServerObs`].

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

use futures::{SinkExt, StreamExt};
use observability::ObservabilityHub;
use server_utils::{
    auth::{AuthProtocol, RequestMeta, SharedStunProvider, StunAction, StunAuthRequest},
    dtls::{ServerDtlsSession, validate_dtls_certificate},
    tls::{DynamicServerCertResolver, ServerTlsAcceptor},
    udp::is_transient_udp_recv_error,
};
use stun_formats::message::{Message, MessageFramed};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, UdpSocket},
};
use tokio_util::codec::Framed;
use utils::net::protocol::Protocol;
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure, log_task_exit};

use crate::{
    auth::StunAuthenticator,
    engine::{StunDatagramAction, StunDiscardReason, StunServerEngine},
    errors::{STUNSessionError, STUNSessionResult, StunAuthFailure},
    obs::StunServerObs,
};

pub struct STUNServer {
    protocol: Protocol,
    address: SocketAddr,
    engine: StunServerEngine,
    auth: Arc<StunAuthenticator>,
    obs_hub: ObservabilityHub,
    tls: Option<ServerTlsAcceptor>,
    dtls_cert: Option<dimpl::DtlsCertificate>,
    dtls_resolver: Option<Arc<DynamicServerCertResolver>>,
}

impl STUNServer {
    pub fn new(protocol: Protocol, address: SocketAddr, auth: SharedStunProvider) -> Self {
        Self {
            protocol,
            address,
            engine: StunServerEngine::default(),
            auth: Arc::new(StunAuthenticator::new(auth)),
            obs_hub: ObservabilityHub::noop(),
            tls: None,
            dtls_cert: None,
            dtls_resolver: None,
        }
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

    pub fn with_require_fingerprint(mut self, require: bool) -> Self {
        self.engine.require_fingerprint = require;
        self
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn bind(self) -> STUNSessionResult<BoundStunServer> {
        if self.protocol == Protocol::Udp {
            if let Some(ref resolver) = self.dtls_resolver {
                let cert = resolver.current_dtls_certificate()?;
                validate_dtls_certificate(&cert)?;
            } else if let Some(ref cert) = self.dtls_cert {
                validate_dtls_certificate(cert)?;
            }
        }
        let listener = match self.protocol {
            Protocol::Udp => Listener::Udp(UdpSocket::bind(self.address).await?),
            Protocol::Tcp => Listener::Tcp(TcpListener::bind(self.address).await?),
        };
        Ok(BoundStunServer {
            listener,
            config: self,
        })
    }

    async fn run_udp(self, socket: UdpSocket, stop: CancellationToken) -> STUNSessionResult<()> {
        if self.dtls_resolver.is_some() || self.dtls_cert.is_some() {
            return self.run_dtls_udp(socket, stop).await;
        }
        use std::collections::HashMap;
        let (obs, guard) = StunServerObs::register(&self.obs_hub, socket.local_addr()?, "udp");
        let mut tasks = tokio::task::JoinSet::new();
        let mut peers = HashMap::new();
        let mut send_failures = FailureCount::default();
        let mut recv_failures = FailureCount::default();
        let engine = Arc::new(self.engine);
        // One extra byte distinguishes a truncated datagram from a complete request.
        let mut buf = [0u8; 4097];
        let result = loop {
            tokio::select! {
                biased;
                _=stop.cancelled()=>break Ok(()),
                Some(result)=tasks.join_next_with_id()=> {
                    match result {
                        Ok((id,(peer,action)))=>{
                            peers.remove(&id);
                            match action {
                                Ok(StunDatagramAction::Reply{bytes,error})=>{
                                    match socket.send_to(&bytes, peer).await {
                                        Ok(n) => obs.on_reply(n, error),
                                        Err(cause) => if let Some(count) = send_failures.record_at(Instant::now()) {
                                            log_failure!(WARN, "stun.udp.reply", &cause,
                                                cause.diagnostic_or("io.failure"),
                                                "STUN reply dropped", count = count, bytes = bytes.len());
                                        },
                                    }
                                }
                                Ok(StunDatagramAction::Discard(reason))=>obs.on_discard(reason),
                                Err(error) => drop_failed_request(&self.auth, &obs, &error),
                            }
                        }
                        Err(error) => {
                            peers.remove(&error.id());
                            log_task_exit!("stun.request", &error);
                        }
                    }
                }
                recv=socket.recv_from(&mut buf)=>{
                    let (n,peer)=match recv{
                        Ok(v)=>v,
                        Err(e) if is_transient_udp_recv_error(&e)=>{
                            if let Some(count) = recv_failures.record_at(Instant::now()) {
                                log_failure!(WARN, "stun.udp.recv", &e,
                                    e.diagnostic_or("io.failure"),
                                    "transient STUN UDP recv error ignored", count = count);
                            }
                            continue;
                        }
                        Err(e)=>break Err(e.into()),
                    };
                    obs.on_rx_bytes(n);
                    if n==buf.len(){obs.on_discard(StunDiscardReason::Malformed);continue;}
                    if tasks.len()>=128 || peers.values().filter(|ip|**ip==peer.ip()).count()>=8 {
                        observability::counter!("yams_stun_overload_total").increment(1);
                        continue;
                    }
                    let bytes=buf[..n].to_owned();
                    let engine=engine.clone();
                    let auth=self.auth.clone();
                    let handle=tasks.spawn(async move{
                        (peer,process_stun_packet(&bytes,peer,&engine,&auth).await)
                    });
                    peers.insert(handle.id(),peer.ip());
                }
            }
        };
        tasks.abort_all();
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result
                && !error.is_cancelled()
            {
                log_task_exit!("stun.request", &error);
            }
        }
        guard.close(if result.is_ok() { "stopped" } else { "failed" });
        result
    }

    async fn run_dtls_udp(
        self,
        socket: UdpSocket,
        stop: CancellationToken,
    ) -> STUNSessionResult<()> {
        use std::collections::HashMap;

        const MAX_DTLS_HANDSHAKES: usize = 64;
        const MAX_DTLS_HANDSHAKES_PER_IP: usize = 8;
        const MAX_DTLS_ESTABLISHED: usize = 256;
        const MAX_DTLS_ESTABLISHED_PER_IP: usize = 16;
        const DTLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
        const DTLS_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

        struct PeerSlot {
            session: ServerDtlsSession,
            created_at: Instant,
            last_seen: Instant,
        }

        let (obs, guard) = StunServerObs::register(&self.obs_hub, socket.local_addr()?, "dtls");
        let engine = Arc::new(self.engine);
        let mut peers_dtls: HashMap<SocketAddr, PeerSlot> = HashMap::new();
        let mut tasks = tokio::task::JoinSet::new();
        let mut send_failures = FailureCount::default();
        let mut recv_failures = FailureCount::default();
        let mut dtls_failures = FailureCount::default();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let mut buf = [0u8; 4097];

        let result = loop {
            let earliest = peers_dtls
                .values()
                .filter_map(|p| p.session.next_timeout())
                .min();
            tokio::select! {
                biased;
                _ = stop.cancelled() => break Ok(()),
                Some(res) = tasks.join_next() => {
                    match res {
                        Ok((peer, action)) => match action {
                            Ok(StunDatagramAction::Reply { bytes, error }) => {
                                if let Some(slot) = peers_dtls.get_mut(&peer)
                                    && slot.session.is_connected()
                                {
                                    match slot.session.send_app_data(&bytes) {
                                        Ok(out_pkts) => {
                                            let mut sent_ok = true;
                                            for pkt in out_pkts {
                                                if let Err(cause) = socket.send_to(&pkt, peer).await {
                                                    sent_ok = false;
                                                    if let Some(count) = send_failures.record_at(Instant::now()) {
                                                        log_failure!(WARN, "stun.dtls.reply", &cause,
                                                            cause.diagnostic_or("io.failure"),
                                                            "STUNS DTLS reply dropped", count = count);
                                                    }
                                                }
                                            }
                                            if sent_ok {
                                                obs.on_reply(bytes.len(), error);
                                            }
                                        }
                                        Err(err) => if let Some(count) = dtls_failures.record_at(Instant::now()) {
                                            log_failure!(DEBUG, "stun.dtls.encrypt", &err,
                                                err.diagnostic_or("dtls.write"),
                                                "STUNS DTLS encrypt failed", count = count);
                                        },
                                    }
                                }
                            }
                            Ok(StunDatagramAction::Discard(reason)) => obs.on_discard(reason),
                            Err(error) => drop_failed_request(&self.auth, &obs, &error),
                        },
                        Err(error) => log_task_exit!("stun.dtls.request", &error),
                    }
                }
                _ = async {
                    match earliest {
                        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    let now = Instant::now();
                    let expired_keys: Vec<SocketAddr> = peers_dtls.keys().copied().collect();
                    for peer in expired_keys {
                        let Some(slot) = peers_dtls.get_mut(&peer) else { continue };
                        if slot.session.next_timeout().is_some_and(|d| now >= d) {
                            match slot.session.handle_timeout(now) {
                                Ok(out) => {
                                    for pkt in out.packets_to_send {
                                        let _ = socket.send_to(&pkt, peer).await;
                                    }
                                    if out.closed {
                                        peers_dtls.remove(&peer);
                                    }
                                }
                                Err(_) => {
                                    peers_dtls.remove(&peer);
                                }
                            }
                        }
                    }
                }
                _ = tick.tick() => {
                    let now = Instant::now();
                    peers_dtls.retain(|_, slot| {
                        if slot.session.is_closed() {
                            return false;
                        }
                        if !slot.session.is_connected() {
                            return now.saturating_duration_since(slot.created_at)
                                < DTLS_HANDSHAKE_TIMEOUT;
                        }
                        now.saturating_duration_since(slot.last_seen) < DTLS_IDLE_TIMEOUT
                    });
                }
                recv = socket.recv_from(&mut buf) => {
                    let (n, peer) = match recv {
                        Ok(v) => v,
                        Err(e) if is_transient_udp_recv_error(&e) => {
                            if let Some(count) = recv_failures.record_at(Instant::now()) {
                                log_failure!(WARN, "stun.dtls.recv", &e,
                                    e.diagnostic_or("io.failure"),
                                    "transient STUNS UDP recv error ignored", count = count);
                            }
                            continue;
                        }
                        Err(e) => break Err(e.into()),
                    };
                    if n == buf.len() {
                        obs.on_discard(StunDiscardReason::Malformed);
                        continue;
                    }
                    let now = Instant::now();
                    let was_connected = peers_dtls
                        .get(&peer)
                        .is_some_and(|s| s.session.is_connected());
                    let slot = if let Some(existing) = peers_dtls.get_mut(&peer) {
                        existing
                    } else {
                        let hs_total = peers_dtls
                            .values()
                            .filter(|s| !s.session.is_connected())
                            .count();
                        let hs_per_ip = peers_dtls
                            .iter()
                            .filter(|(addr, s)| {
                                addr.ip() == peer.ip() && !s.session.is_connected()
                            })
                            .count();
                        if hs_per_ip >= MAX_DTLS_HANDSHAKES_PER_IP {
                            if let Some(oldest) = peers_dtls
                                .iter()
                                .filter(|(addr, s)| {
                                    addr.ip() == peer.ip() && !s.session.is_connected()
                                })
                                .min_by_key(|(_, s)| s.created_at)
                                .map(|(addr, _)| *addr)
                            {
                                peers_dtls.remove(&oldest);
                            }
                        } else if hs_total >= MAX_DTLS_HANDSHAKES
                            && let Some(oldest) = peers_dtls
                                .iter()
                                .filter(|(_, s)| !s.session.is_connected())
                                .min_by_key(|(_, s)| s.created_at)
                                .map(|(addr, _)| *addr)
                        {
                            peers_dtls.remove(&oldest);
                        }
                        let cert = if let Some(ref resolver) = self.dtls_resolver {
                            match resolver.current_dtls_certificate() {
                                Ok(c) => c,
                                Err(err) => {
                                    if let Some(count) = dtls_failures.record_at(Instant::now()) {
                                        log_failure!(DEBUG, "stun.dtls.cert", &err,
                                            err.diagnostic_or("dtls.config"),
                                            "STUNS DTLS certificate unavailable", count = count);
                                    }
                                    continue;
                                }
                            }
                        } else if let Some(ref c) = self.dtls_cert {
                            c.clone()
                        } else {
                            continue;
                        };
                        let session = match ServerDtlsSession::new(cert, now) {
                            Ok(s) => s,
                            Err(err) => {
                                if let Some(count) = dtls_failures.record_at(Instant::now()) {
                                    log_failure!(DEBUG, "stun.dtls.init", &err,
                                        err.diagnostic_or("dtls.config"),
                                        "STUNS DTLS init failed", count = count);
                                }
                                continue;
                            }
                        };
                        peers_dtls.entry(peer).or_insert(PeerSlot {
                            session,
                            created_at: now,
                            last_seen: now,
                        })
                    };
                    slot.last_seen = now;
                    let established_before =
                        slot.session.is_connected() && !slot.session.is_closed();
                    match slot.session.handle_packet(now, &buf[..n]) {
                        Ok(out) => {
                            let now_connected = slot.session.is_connected();
                            if !was_connected && now_connected {
                                let est_total = peers_dtls
                                    .iter()
                                    .filter(|(addr, s)| {
                                        **addr != peer && s.session.is_connected()
                                    })
                                    .count();
                                let est_per_ip = peers_dtls
                                    .iter()
                                    .filter(|(addr, s)| {
                                        **addr != peer
                                            && addr.ip() == peer.ip()
                                            && s.session.is_connected()
                                    })
                                    .count();
                                if est_total >= MAX_DTLS_ESTABLISHED
                                    || est_per_ip >= MAX_DTLS_ESTABLISHED_PER_IP
                                {
                                    observability::counter!("yams_stun_overload_total").increment(1);
                                    peers_dtls.remove(&peer);
                                    continue;
                                }
                            }
                            for pkt in out.packets_to_send {
                                if let Err(cause) = socket.send_to(&pkt, peer).await
                                    && let Some(count) = send_failures.record_at(Instant::now())
                                {
                                    log_failure!(WARN, "stun.dtls.send", &cause,
                                        cause.diagnostic_or("io.failure"),
                                        "STUNS DTLS packet dropped", count = count);
                                }
                            }
                            for app_pkt in out.app_packets {
                                obs.on_rx_bytes(app_pkt.len());
                                if tasks.len() >= 128 {
                                    observability::counter!("yams_stun_overload_total").increment(1);
                                    continue;
                                }
                                let engine = engine.clone();
                                let auth = self.auth.clone();
                                tasks.spawn(async move {
                                    (peer, process_stun_packet(&app_pkt, peer, &engine, &auth).await)
                                });
                            }
                            if out.closed {
                                peers_dtls.remove(&peer);
                            }
                        }
                        Err(err) => {
                            if let Some(count) = dtls_failures.record_at(Instant::now()) {
                                log_failure!(DEBUG, "stun.dtls.packet", &err,
                                    err.diagnostic_or("dtls.packet"),
                                    "STUNS DTLS handshake/record rejected",
                                    established = established_before,
                                    count = count);
                            }
                            // RFC 6347 §4.1.2.7: drop invalid packets on established sessions
                            // without removing the session.
                            if !established_before {
                                peers_dtls.remove(&peer);
                            }
                        }
                    }
                }
            }
        };
        tasks.abort_all();
        while let Some(res) = tasks.join_next().await {
            if let Err(err) = res
                && !err.is_cancelled()
            {
                log_task_exit!("stun.dtls.request", &err);
            }
        }
        guard.close(if result.is_ok() { "stopped" } else { "failed" });
        result
    }

    async fn run_tcp(
        self,
        listener: TcpListener,
        stop: CancellationToken,
    ) -> STUNSessionResult<()> {
        let proto = if self.tls.is_some() { "tls" } else { "tcp" };
        let (obs, guard) = StunServerObs::register(&self.obs_hub, listener.local_addr()?, proto);
        let engine = Arc::new(self.engine);
        let capacity = Arc::new(tokio::sync::Semaphore::new(128));
        let tls = self.tls;
        let tls_failures = Arc::new(std::sync::Mutex::new(FailureCount::default()));
        let result = server_utils::tcp::serve_tcp(listener, stop, move |stream, peer, shutdown| {
            let permit = capacity.clone().try_acquire_owned();
            let (engine, auth, obs) = (engine.clone(), self.auth.clone(), obs.clone());
            let tls = tls.clone();
            let tls_failures = tls_failures.clone();
            async move {
                let Ok(_permit) = permit else { return };
                match tls {
                    Some(acceptor) => match acceptor.accept(stream, &shutdown).await {
                        Ok(tls_stream) => {
                            tokio::select! {
                                _ = shutdown.cancelled() => {}
                                result = handle_tcp_client(tls_stream, peer, &engine, &auth, &obs) => {
                                    if let Err(error) = result {
                                        log_failure!(DEBUG, "stuns.tcp.session", &error,
                                            error.diagnostic_or("stun.session"),
                                            "STUNS connection closed", ipv6 = peer.is_ipv6());
                                    }
                                }
                            }
                        }
                        Err(server_utils::tls::ServerTlsError::Cancelled) => {}
                        Err(error) => {
                            let count = tls_failures
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .record_at(Instant::now());
                            if let Some(count) = count {
                                log_failure!(DEBUG, "stuns.handshake", &error,
                                    error.diagnostic_or("tls.handshake"),
                                    "STUNS handshake failed", count = count);
                            }
                        }
                    },
                    None => {
                        tokio::select! {
                            _ = shutdown.cancelled() => {}
                            result = handle_tcp_client(stream, peer, &engine, &auth, &obs) => {
                                if let Err(error) = result {
                                    log_failure!(DEBUG, "stun.tcp.session", &error,
                                        error.diagnostic_or("stun.session"),
                                        "STUN connection closed", ipv6 = peer.is_ipv6());
                                }
                            }
                        }
                    }
                }
            }
        })
        .await;
        guard.close(if result.is_ok() { "stopped" } else { "failed" });
        Ok(result?)
    }
}

enum Listener {
    Udp(UdpSocket),
    Tcp(TcpListener),
}
pub struct BoundStunServer {
    listener: Listener,
    config: STUNServer,
}
impl BoundStunServer {
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        match &self.listener {
            Listener::Udp(s) => s.local_addr(),
            Listener::Tcp(s) => s.local_addr(),
        }
    }
    pub async fn serve(self, stop: CancellationToken) -> STUNSessionResult<()> {
        match self.listener {
            Listener::Udp(s) => self.config.run_udp(s, stop).await,
            Listener::Tcp(s) => self.config.run_tcp(s, stop).await,
        }
    }
}

pub(crate) async fn process_stun_packet(
    raw: &[u8],
    peer_addr: SocketAddr,
    engine: &StunServerEngine,
    auth: &StunAuthenticator,
) -> Result<StunDatagramAction, StunAuthFailure> {
    let (msg, credential) =
        match StunServerEngine::decode_request_credential(raw, engine.require_fingerprint) {
            Ok(pair) => pair,
            Err(error) => {
                auth.invalid_credential("stun", StunAction::Bind, &error);
                return Ok(StunDatagramAction::Discard(error.discard_reason()));
            }
        };

    let request = StunAuthRequest {
        meta: RequestMeta::new(AuthProtocol::Stun, Some(peer_addr), None),
        action: StunAction::Bind,
        credential,
    };
    match auth.lookup(&request).await? {
        Ok(decision) => {
            let secret = match decision {
                server_utils::auth::StunDecision::OpenBinding => None,
                server_utils::auth::StunDecision::Verify(secret) => Some(secret),
            };
            let integrity =
                crate::engine::integrity_from_secret(request.credential.username, secret);
            Ok(engine.handle_binding_with_integrity(raw, peer_addr, &integrity)?)
        }
        Err(decision) => {
            let (kind, bytes) = StunServerEngine::build_auth_rejection(&msg, decision)?;
            Ok(StunDatagramAction::Reply {
                bytes,
                error: Some(kind),
            })
        }
    }
}

fn drop_failed_request(auth: &StunAuthenticator, obs: &StunServerObs, error: &StunAuthFailure) {
    obs.on_auth_failure(error);
    auth.failed("stun", StunAction::Bind, error);
}

async fn handle_tcp_client<IO: AsyncRead + AsyncWrite + Unpin>(
    stream: IO,
    peer_addr: SocketAddr,
    engine: &StunServerEngine,
    auth: &StunAuthenticator,
    obs: &StunServerObs,
) -> STUNSessionResult<()> {
    const READ_TIMEOUT: Duration = Duration::from_secs(15);
    const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
    let mut framed = Framed::new(stream, MessageFramed);
    while let Some(frame) = tokio::time::timeout(READ_TIMEOUT, framed.next())
        .await
        .ctx(STUNSessionError::Timeout, |_| {
            frame!("stun.tcp.receive", timeout_s = READ_TIMEOUT.as_secs())
        })?
    {
        let msg = match frame {
            Ok(m) => m,
            Err(error) => {
                if !matches!(error, stun_formats::errors::StunMessageError::IoError(_)) {
                    obs.on_discard(StunDiscardReason::Malformed);
                }
                return Err(error).ctx(STUNSessionError::MessageError, |e| {
                    frame!("stun.tcp.receive").with_reason(e.diagnostic())
                });
            }
        };
        let raw = msg.encode()?;
        obs.on_rx_bytes(raw.len());
        match process_stun_packet(&raw, peer_addr, engine, auth).await {
            Ok(StunDatagramAction::Reply { bytes, error }) => {
                let tx_len = bytes.len();
                let resp_msg = Message::decode(&bytes)?;
                tokio::time::timeout(WRITE_TIMEOUT, framed.send(resp_msg))
                    .await
                    .ctx(STUNSessionError::Timeout, |_| {
                        frame!("stun.tcp.reply", timeout_s = WRITE_TIMEOUT.as_secs())
                    })?
                    .ctx(STUNSessionError::MessageError, |e| {
                        frame!("stun.tcp.reply", bytes = tx_len).with_reason(e.diagnostic())
                    })?;
                obs.on_reply(tx_len, error);
            }
            Ok(StunDatagramAction::Discard(reason)) => obs.on_discard(reason),
            Err(error) => drop_failed_request(auth, obs, &error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use server_utils::auth::{
        StunAuthError, StunAuthFuture, StunCredential, StunCredentialProvider, StunSecret,
    };
    use stun_formats::{
        attributes::rfc8489::{ErrorCode, Nonce, Realm, Username, XorMappedAddress},
        builder::Signing,
        error_codes::{ERROR_CODE_FORBIDDEN, ERROR_CODE_UNAUTHENTICATED},
        header::TransactionId,
        methods::StunMethod,
    };

    use yams_diagnostics::{DiagnosticReport, find_source, testing::LogBuffer};

    fn capture_logs() -> (LogBuffer, impl Drop) {
        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        (logs, yams_diagnostics::testing::set_default!(subscriber))
    }

    #[derive(Debug)]
    struct UnexpectedLookup;

    impl StunCredentialProvider for UnexpectedLookup {
        fn lookup<'a>(&'a self, _: &'a StunAuthRequest) -> StunAuthFuture<'a> {
            panic!("invalid STUN credential reached the provider");
        }
    }

    #[tokio::test]
    async fn malformed_credentials_are_silent_and_never_anonymous() {
        use crate::errors::StunRequestError;
        use stun_formats::errors::StunMessageError;

        let (logs, _guard) = capture_logs();
        let auth = StunAuthenticator::new(Arc::new(UnexpectedLookup));
        let peer = "127.0.0.1:50000".parse().unwrap();
        let engine = StunServerEngine::default();
        let marker = "PRIVATE_CREDENTIAL";
        let request = || Message::request(StunMethod::BINDING, TransactionId::new_random());
        for (field, attribute) in [
            ("username", request().attr(&Username(marker.into()))),
            ("realm", request().attr(&Realm(marker.into()))),
            ("nonce", request().attr(&Nonce(marker.into()))),
        ] {
            let mut raw = attribute
                .unwrap()
                .finish(Signing::default())
                .unwrap()
                .encode()
                .unwrap();
            let start = raw
                .windows(marker.len())
                .position(|w| w == marker.as_bytes())
                .unwrap();
            raw[start + marker.len() - 1] = 0xff;
            let Err(error) = StunServerEngine::decode_request_credential(&raw, false) else {
                panic!("invalid {field} was accepted");
            };
            assert!(matches!(error, StunRequestError::Credential(_)));
            assert!(matches!(
                find_source::<StunMessageError>(&error),
                Some(StunMessageError::InvalidUtf8(source))
                    if source.utf8_error().valid_up_to() == marker.len() - 1
            ));
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "stun.invalid_utf8");
            let text = format!("{error} {error:#?} {report}");
            assert!(text.contains(&format!("field={field}")));
            assert!(!text.contains("PRIVATE_"));
            assert!(!text.contains("80, 82, 73, 86"));
            assert!(matches!(
                process_stun_packet(&raw, peer, &engine, &auth).await,
                Ok(StunDatagramAction::Discard(StunDiscardReason::Malformed))
            ));
        }
        let text = logs.contents();
        assert_eq!(
            text.lines()
                .filter(|line| line.contains("stun.invalid_utf8"))
                .count(),
            2
        );
        assert!(!text.contains("PRIVATE_"));
        assert!(!text.contains("80, 82, 73, 86"));
    }

    #[derive(Debug)]
    struct FailingLookup;

    impl StunCredentialProvider for FailingLookup {
        fn lookup<'a>(&'a self, request: &'a StunAuthRequest) -> StunAuthFuture<'a> {
            Box::pin(async move {
                match request.credential.username.as_deref() {
                    Some("PRIVATE_TIMEOUT") => std::future::pending().await,
                    Some("PRIVATE_UNAVAILABLE") => Err(StunAuthError::Unavailable),
                    Some("PRIVATE_OVERSIZED") => Err(StunAuthError::challenge(
                        "PRIVATE_REALM".repeat(6000),
                        "PRIVATE_NONCE",
                    )),
                    Some("PRIVATE_VERIFY") => Ok(server_utils::auth::StunDecision::Verify(
                        StunSecret::LongTerm {
                            realm: "PRIVATE_REALM".repeat(6000),
                            nonce: "PRIVATE_NONCE".into(),
                            integrity_key: vec![1; 16],
                        },
                    )),
                    _ => Err(StunAuthError::Unauthorized),
                }
            })
        }
    }

    #[tokio::test]
    async fn verified_credentials_keep_failed_challenges_out_of_malformed_counts() {
        use stun_formats::{error_codes::ERROR_CODE_STALE_NONCE, errors::StunMessageError};

        let (logs, _guard) = capture_logs();
        let hub = ObservabilityHub::with_defaults();
        let peer = "127.0.0.1:50000".parse().unwrap();
        let (obs, guard) = StunServerObs::register(&hub, peer, "udp");
        let engine = StunServerEngine::default();
        let failing = StunAuthenticator::new(Arc::new(FailingLookup));
        let valid = StunAuthenticator::new(Arc::new(TestStunAuth));
        for status in [ERROR_CODE_UNAUTHENTICATED, ERROR_CODE_STALE_NONCE] {
            let make_request = |user: &str| {
                let request = Message::request(StunMethod::BINDING, TransactionId::new_random())
                    .attr(&Username(user.into()))
                    .unwrap();
                if status == ERROR_CODE_STALE_NONCE {
                    request
                        .attr(&Realm("yams.local".into()))
                        .unwrap()
                        .attr(&Nonce("PRIVATE_OLD".into()))
                        .unwrap()
                        .finish(Signing::fingerprint().with_long_term_integrity(
                            user,
                            "yams.local",
                            "s3cr3t",
                        ))
                        .unwrap()
                } else {
                    request.finish(Signing::fingerprint()).unwrap()
                }
            };
            let raw = make_request("PRIVATE_VERIFY").encode().unwrap();
            let error = process_stun_packet(&raw, peer, &engine, &failing)
                .await
                .unwrap_err();
            let StunAuthFailure::Rejection(rejection) = &error else {
                panic!("expected a local rejection failure");
            };
            assert_eq!(rejection.status, status);
            assert!(matches!(
                find_source::<StunMessageError>(&error),
                Some(StunMessageError::MessageTooLong)
            ));
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "stun.message_too_long");
            assert!(report.to_string().contains(&format!("status={status}")));
            assert!(
                report
                    .frames()
                    .iter()
                    .any(|frame| frame.operation() == "stun.encode_rejection"
                        && frame.location().file().ends_with("validation.rs"))
            );
            assert!(!format!("{error} {error:?} {report}").contains("PRIVATE"));
            drop_failed_request(&failing, &obs, &error);

            // The same request shape with usable provider material still yields the wire challenge.
            let request = make_request("alice");
            let StunDatagramAction::Reply { bytes, .. } =
                process_stun_packet(&request.encode().unwrap(), peer, &engine, &valid)
                    .await
                    .unwrap()
            else {
                panic!("expected challenge");
            };
            let response = Message::decode(&bytes).unwrap();
            assert_eq!(response.transaction_id(), request.transaction_id());
            assert_eq!(
                response.get_attr::<ErrorCode>().unwrap().unwrap().code,
                status
            );
            assert_eq!(response.get_attr::<Nonce>().unwrap().unwrap().0, "nonce-1");
            assert!(response.check_fingerprint());
        }
        let snapshots = hub.list_nodes(Some("stun_server"), true);
        let stats = &snapshots[0].snapshot;
        assert_eq!(stats["rejection_failed"], 2);
        for field in [
            "dropped_malformed",
            "lookup_unavailable",
            "err_401",
            "err_438",
        ] {
            assert_eq!(stats[field], 0, "{field}");
        }
        let output = logs.contents();
        assert_eq!(
            output
                .lines()
                .filter(|line| line.contains("stun.message_too_long"))
                .count(),
            2
        );
        assert!(!output.contains("PRIVATE"));
        guard.close("stopped");
    }

    #[tokio::test(start_paused = true)]
    async fn local_auth_failures_are_sampled_independently_and_never_count_as_bad_packets() {
        use stun_formats::errors::StunMessageError;

        let (logs, _guard) = capture_logs();
        let hub = ObservabilityHub::with_defaults();
        let peer = "127.0.0.1:50000".parse().unwrap();
        let (obs, guard) = StunServerObs::register(&hub, peer, "udp");
        let engine = StunServerEngine::default();
        let auth = Arc::new(StunAuthenticator::new(Arc::new(FailingLookup)));
        let challenge = StunAuthError::challenge("PRIVATE_REALM", "PRIVATE_NONCE");
        assert!(!format!("{challenge} {challenge:#?}").contains("PRIVATE"));
        for (name, code) in [
            ("PRIVATE_TIMEOUT", "stun.lookup_timeout"),
            ("PRIVATE_UNAVAILABLE", "stun.provider_unavailable"),
            ("PRIVATE_OVERSIZED", "stun.message_too_long"),
        ] {
            let request = Message::request(StunMethod::BINDING, TransactionId::new_random())
                .attr(&Username(name.into()))
                .unwrap()
                .finish(Signing::fingerprint())
                .unwrap()
                .encode()
                .unwrap();
            for _ in 0..5 {
                let auth = auth.clone();
                let Err(error) = process_stun_packet(&request, peer, &engine, &auth).await else {
                    panic!("local authentication failure produced a wire action");
                };
                let report = DiagnosticReport::capture(&error);
                assert_eq!(report.code(), code);
                match &error {
                    StunAuthFailure::LookupTimeout(_) => {
                        assert!(find_source::<tokio::time::error::Elapsed>(&error).is_some());
                        assert!(report.to_string().contains("timeout_s=3"));
                    }
                    StunAuthFailure::Unavailable(_) => {
                        assert_eq!(
                            find_source::<StunAuthError>(&error),
                            Some(&StunAuthError::Unavailable)
                        );
                    }
                    StunAuthFailure::Rejection(_) => {
                        assert!(matches!(
                            find_source::<StunMessageError>(&error),
                            Some(StunMessageError::MessageTooLong)
                        ));
                        assert!(report.to_string().contains("status=401"));
                    }
                }
                assert!(!format!("{error} {error:#?} {report}").contains("PRIVATE"));
                drop_failed_request(&auth, &obs, &error);
            }
            let text = logs.contents();
            let sampled: Vec<_> = text.lines().filter(|line| line.contains(code)).collect();
            assert_eq!(sampled.len(), 3, "{text}");
            for (line, count) in sampled.into_iter().zip([1, 2, 4]) {
                assert!(line.contains(&format!("count={count}")), "{line}");
            }
            assert!(!text.contains("PRIVATE"));
        }
        let snapshots = hub.list_nodes(Some("stun_server"), true);
        assert_eq!(snapshots.len(), 1);
        let stats = &snapshots[0].snapshot;
        for field in ["lookup_timeout", "lookup_unavailable", "rejection_failed"] {
            assert_eq!(stats[field], 5, "{field}");
        }
        for field in ["dropped_malformed", "binding_ok", "err_401", "err_403"] {
            assert_eq!(stats[field], 0, "{field}");
        }
        guard.close("stopped");
    }

    #[derive(Debug)]
    struct SlowLookup(tokio::sync::Notify);

    impl StunCredentialProvider for SlowLookup {
        fn lookup<'a>(&'a self, req: &'a StunAuthRequest) -> StunAuthFuture<'a> {
            Box::pin(async move {
                if req.credential.username.as_deref() == Some("slow") {
                    self.0.notify_one();
                    return std::future::pending().await;
                }
                Ok(server_utils::auth::StunDecision::OpenBinding)
            })
        }
    }

    #[tokio::test]
    async fn pending_stun_lookup_never_blocks_other_clients_or_socket_shutdown() {
        let provider = Arc::new(SlowLookup(tokio::sync::Notify::new()));
        let bound = STUNServer::new(
            Protocol::Udp,
            "127.0.0.1:0".parse().unwrap(),
            provider.clone(),
        )
        .bind()
        .await
        .unwrap();
        let addr = bound.local_addr().unwrap();
        let stop = CancellationToken::new();
        let service = tokio::spawn(bound.serve(stop.clone()));
        let slow = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let fast = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let slow_request = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .attr(&Username("slow".into()))
            .unwrap()
            .finish(Signing::fingerprint())
            .unwrap()
            .encode()
            .unwrap();
        let fast_request = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .finish(Signing::fingerprint())
            .unwrap()
            .encode()
            .unwrap();
        slow.send_to(&slow_request, addr).await.unwrap();
        let deadline = Duration::from_secs(1);
        tokio::time::timeout(deadline, provider.0.notified())
            .await
            .unwrap();
        fast.send_to(&fast_request, addr).await.unwrap();
        let mut response = [0; 256];
        let (n, _) = tokio::time::timeout(deadline, fast.recv_from(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(
            Message::decode(&response[..n])
                .unwrap()
                .has_attr::<XorMappedAddress>()
        );
        stop.cancel();
        tokio::time::timeout(deadline, service)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        UdpSocket::bind(addr).await.unwrap();
    }

    #[derive(Debug)]
    struct TestStunAuth;

    impl StunCredentialProvider for TestStunAuth {
        fn lookup<'a>(&'a self, request: &'a StunAuthRequest) -> StunAuthFuture<'a> {
            Box::pin(async move {
                match &request.credential {
                    StunCredential {
                        username: Some(u), ..
                    } if u == "banned" => Err(StunAuthError::Forbidden),
                    StunCredential {
                        username: Some(u), ..
                    } if u == "alice" => Ok(server_utils::auth::StunDecision::Verify(
                        StunSecret::long_term_from_password(
                            "alice",
                            "yams.local",
                            "nonce-1",
                            "s3cr3t",
                        ),
                    )),
                    _ => Err(StunAuthError::challenge("yams.local", "nonce-1")),
                }
            })
        }
    }

    #[tokio::test]
    async fn test_stun_auth_middleware_challenge_success_and_forbidden() {
        let engine = StunServerEngine::default();
        let auth = StunAuthenticator::new(Arc::new(TestStunAuth));
        let peer: SocketAddr = "198.51.100.42:50000".parse().unwrap();

        // 1. Unauthenticated Binding request -> 401 with REALM + NONCE challenge
        let unauth_req = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .finish(Signing::fingerprint())
            .unwrap()
            .encode()
            .unwrap();
        let StunDatagramAction::Reply { bytes, error } =
            process_stun_packet(&unauth_req, peer, &engine, &auth)
                .await
                .unwrap()
        else {
            panic!("expected 401 reply");
        };
        assert!(error.is_some());
        let resp_401 = Message::decode(&bytes).unwrap();
        assert_eq!(
            resp_401.get_attr::<ErrorCode>().unwrap().unwrap().code,
            ERROR_CODE_UNAUTHENTICATED
        );
        assert_eq!(
            resp_401.get_attr::<Realm>().unwrap().unwrap().0,
            "yams.local"
        );
        assert_eq!(resp_401.get_attr::<Nonce>().unwrap().unwrap().0, "nonce-1");

        // 2. Banned user -> 403 Forbidden
        let banned_req = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .attr(&Username("banned".into()))
            .unwrap()
            .finish(Signing::fingerprint())
            .unwrap()
            .encode()
            .unwrap();
        let StunDatagramAction::Reply { bytes, .. } =
            process_stun_packet(&banned_req, peer, &engine, &auth)
                .await
                .unwrap()
        else {
            panic!("expected 403 reply");
        };
        let resp_403 = Message::decode(&bytes).unwrap();
        assert_eq!(
            resp_403.get_attr::<ErrorCode>().unwrap().unwrap().code,
            ERROR_CODE_FORBIDDEN
        );

        // 3. Valid long-term credential -> signed 200 Success + XOR-MAPPED-ADDRESS
        let ok_req = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .attr(&Username("alice".into()))
            .unwrap()
            .attr(&Realm("yams.local".into()))
            .unwrap()
            .attr(&Nonce("nonce-1".into()))
            .unwrap()
            .finish(Signing::fingerprint().with_long_term_integrity(
                "alice",
                "yams.local",
                "s3cr3t",
            ))
            .unwrap()
            .encode()
            .unwrap();
        let StunDatagramAction::Reply { bytes, error } =
            process_stun_packet(&ok_req, peer, &engine, &auth)
                .await
                .unwrap()
        else {
            panic!("expected 200 reply");
        };
        assert!(error.is_none());
        let resp_200 = Message::decode(&bytes).unwrap();
        assert_eq!(
            resp_200.get_attr::<XorMappedAddress>().unwrap().unwrap().0,
            peer
        );
    }

    #[tokio::test]
    async fn bind_rejects_rsa_dtls_key_upfront_while_accepting_rsa_tcp_and_ecdsa_dtls() {
        use server_utils::tls::{CertificateSource, ServerTlsConfig, ServerTlsError};
        let dir = std::env::temp_dir().join(format!("yams-stun-rsa-{}", uuid::Uuid::now_v7()));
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
            .expect("openssl required for RSA-2048 STUN DTLS test");
        assert!(status.success());

        let rsa_acceptor = ServerTlsConfig::new(
            CertificateSource::try_from((Some(cert_path), Some(key_path))).unwrap(),
        )
        .prepare()
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        // TCP TLS accepts RSA-2048.
        let tcp_res = STUNServer::new(Protocol::Tcp, addr, Arc::new(TestStunAuth))
            .with_tls(rsa_acceptor.clone())
            .bind()
            .await;
        assert!(tcp_res.is_ok());

        // UDP DTLS rejects RSA-2048 upfront via resolver and direct cert without panicking.
        let err_resolver = STUNServer::new(Protocol::Udp, addr, Arc::new(TestStunAuth))
            .with_dtls_resolver(rsa_acceptor.resolver().clone())
            .bind()
            .await
            .err()
            .unwrap();
        assert!(matches!(
            err_resolver,
            STUNSessionError::Dtls(src)
                if yams_diagnostics::find_source::<ServerTlsError>(&src)
                    .is_some_and(|e| matches!(e, ServerTlsError::UnsupportedDtlsKey))
        ));
        let rsa_cert = rsa_acceptor.resolver().current_dtls_certificate().unwrap();
        let err_direct = STUNServer::new(Protocol::Udp, addr, Arc::new(TestStunAuth))
            .with_dtls(rsa_cert)
            .bind()
            .await
            .err()
            .unwrap();
        assert!(matches!(
            err_direct,
            STUNSessionError::Dtls(src)
                if yams_diagnostics::find_source::<ServerTlsError>(&src)
                    .is_some_and(|e| matches!(e, ServerTlsError::UnsupportedDtlsKey))
        ));

        // Ephemeral ECDSA P-256 succeeds for UDP DTLS bind.
        let ec_acceptor = ServerTlsConfig::new(CertificateSource::Ephemeral)
            .prepare()
            .await
            .unwrap();
        let udp_ok = STUNServer::new(Protocol::Udp, addr, Arc::new(TestStunAuth))
            .with_dtls_resolver(ec_acceptor.resolver().clone())
            .bind()
            .await;
        assert!(udp_ok.is_ok());
    }
}
