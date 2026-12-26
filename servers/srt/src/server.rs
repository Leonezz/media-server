//! SRT UDP listener dispatcher with stateless HMAC-SHA256 SYN-cookie validation,
//! bounded handshake/session semaphores, CSPRNG socket IDs, peer-address binding,
//! offloaded PBKDF2 derivation, and async admission.

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, PoisonError},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use mpegts_adapter::{MpegTsMuxConfig, MpegTsMuxer};
use observability::ObservabilityHub;
use server_utils::auth::{
    AdmissionService, AuthCredential, AuthProtocol, PlayIntent, PublishIntent, RequestMeta,
    authorize,
};
use srt_formats::{
    HandshakeCif, HandshakeType, SeqNumber, SrtControlCif, SrtPacket, SrtRejectReason, SrtStreamId,
    SrtStreamMode,
};
use srt_proto::{SrtSessionConfig, SrtSessionEngine, SynCookieGenerator, csprng_socket_id};
use stream_center::{
    events::{PublishRequest, SubscribeRequest},
    stream_center::StreamCenterHandle,
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::{EndpointInfo, PlaybackOptions, StreamIdentifier};
use tokio::{
    net::UdpSocket,
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wire_codec::WireDecode;
use yams_diagnostics::{DiagnosticReport, FailureCount};

use crate::{
    config::SrtServerConfig,
    errors::SrtServerResult,
    obs::{record_handshake, record_queue_drop},
    session::{PreparedMediaResource, run_session, send_srt_packet},
};

const SESSION_CHANNEL_CAPACITY: usize = 2048;
const MAX_PENDING_PER_IP: usize = 8;

type SessionEntry = (SocketAddr, mpsc::Sender<(Instant, SrtPacket)>);

#[derive(Default)]
struct SessionRegistry {
    sessions: HashMap<u32, SessionEntry>,
    reserved_ids: HashSet<u32>,
    pending: HashSet<(SocketAddr, u32)>,
    pending_by_ip: HashMap<IpAddr, usize>,
}

type SharedRegistry = Arc<Mutex<SessionRegistry>>;

fn lock_registry(reg: &SharedRegistry) -> std::sync::MutexGuard<'_, SessionRegistry> {
    reg.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn build_credential(sid: &SrtStreamId) -> Result<AuthCredential, SrtRejectReason> {
    match (&sid.username, &sid.session_id) {
        (Some(u), Some(s)) => AuthCredential::basic(u, s).map_err(|_| SrtRejectReason::BadSecret),
        (Some(_), None) => Err(SrtRejectReason::BadSecret),
        (None, Some(s)) => AuthCredential::bearer(s).map_err(|_| SrtRejectReason::BadSecret),
        (None, None) => Ok(AuthCredential::None),
    }
}

fn allocate_socket_id(reg: &mut SessionRegistry, listener_socket_id: u32) -> Option<u32> {
    for _ in 0..32 {
        let Ok(candidate) = csprng_socket_id() else {
            return None;
        };
        if candidate != listener_socket_id
            && !reg.sessions.contains_key(&candidate)
            && reg.reserved_ids.insert(candidate)
        {
            return Some(candidate);
        }
    }
    None
}

struct PendingGuard {
    registry: SharedRegistry,
    key: (SocketAddr, u32),
    local_socket_id: u32,
    ip: IpAddr,
    active: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut reg = lock_registry(&self.registry);
        reg.pending.remove(&self.key);
        reg.reserved_ids.remove(&self.local_socket_id);
        if let Some(count) = reg.pending_by_ip.get_mut(&self.ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                reg.pending_by_ip.remove(&self.ip);
            }
        }
    }
}

struct SessionDropGuard {
    id: u32,
    registry: SharedRegistry,
}

impl Drop for SessionDropGuard {
    fn drop(&mut self) {
        let mut reg = lock_registry(&self.registry);
        reg.sessions.remove(&self.id);
    }
}

pub struct PreparedSrtServer {
    config: SrtServerConfig,
    socket: Arc<UdpSocket>,
    local_addr: SocketAddr,
    center: StreamCenterHandle,
    admission: AdmissionService,
    obs_hub: Option<ObservabilityHub>,
}

impl PreparedSrtServer {
    pub async fn bind(
        config: SrtServerConfig,
        center: StreamCenterHandle,
        admission: AdmissionService,
        obs_hub: Option<ObservabilityHub>,
    ) -> SrtServerResult<Self> {
        config.validate()?;
        let bind_addr = SocketAddr::new(config.address, config.port);
        admission.check_listener(bind_addr.ip())?;
        let socket = UdpSocket::bind(bind_addr).await?;
        let local_addr = socket.local_addr()?;
        Ok(Self {
            config,
            socket: Arc::new(socket),
            local_addr,
            center,
            admission,
            obs_hub,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn bound_port(&self) -> u16 {
        self.local_addr.port()
    }

    pub async fn run_until(self, cancel: CancellationToken) -> SrtServerResult<()> {
        let cookies = SynCookieGenerator::random();
        let listener_socket_id = csprng_socket_id().unwrap_or(1);
        let registry: SharedRegistry = Arc::new(Mutex::new(SessionRegistry::default()));
        let session_sem = Arc::new(Semaphore::new(self.config.max_sessions));
        let max_inflight_hs = self.config.max_sessions.clamp(16, 128);
        let handshake_sem = Arc::new(Semaphore::new(max_inflight_hs));
        let mut join_set = tokio::task::JoinSet::new();
        let mut buf = vec![0u8; 2048];
        let mut recv_failures = FailureCount::default();
        let mut send_failures = FailureCount::default();
        let mut peer_mismatch_drops = FailureCount::default();

        tracing::info!(
            operation = "srt.server_listen",
            addr = %self.local_addr,
            encrypted = self.config.passphrase.is_some(),
            "SRT server listening"
        );

        loop {
            while join_set.try_join_next().is_some() {}
            tokio::select! {
                _ = cancel.cancelled() => {
                    break;
                }
                recv = self.socket.recv_from(&mut buf) => {
                    let (n, peer_addr) = match recv {
                        Ok(pair) => pair,
                        Err(err) => {
                            if let Some(count) = recv_failures.record() {
                                tracing::debug!(
                                    operation = "srt.recv",
                                    count,
                                    kind = ?err.kind(),
                                    "UDP recv error"
                                );
                            }
                            continue;
                        }
                    };
                    let now = Instant::now();
                    let raw = Bytes::copy_from_slice(&buf[..n]);
                    let Ok(pkt) = SrtPacket::decode_exact(raw) else {
                        continue;
                    };
                    let dst_id = pkt.dst_socket_id();
                    if dst_id != 0 {
                        let entry = lock_registry(&registry).sessions.get(&dst_id).cloned();
                        if let Some((bound_peer, tx)) = entry {
                            if peer_addr != bound_peer {
                                if let Some(count) = peer_mismatch_drops.record() {
                                    tracing::debug!(
                                        operation = "srt.peer_mismatch",
                                        count,
                                        "dropped SRT packet from unbound peer address"
                                    );
                                }
                                continue;
                            }
                            if tx.try_send((now, pkt)).is_err() {
                                record_queue_drop();
                            }
                            continue;
                        }
                    }

                    // Handshake path for dst_socket_id == 0 or listener_socket_id.
                    let SrtPacket::Control(ctrl) = pkt else {
                        continue;
                    };
                    let SrtControlCif::Handshake(hs) = ctrl.cif else {
                        continue;
                    };
                    match hs.handshake_type {
                        HandshakeType::Induction => {
                            let cookie = cookies.generate(peer_addr, unix_secs());
                            let rsp = SrtSessionEngine::build_induction_response(
                                self.local_addr.ip(),
                                listener_socket_id,
                                cookie,
                                hs.srt_socket_id,
                                hs.initial_packet_seq,
                                0,
                            );
                            match send_srt_packet(&self.socket, peer_addr, &rsp).await {
                                Ok(()) => record_handshake("induction"),
                                Err(err) => {
                                    if let Some(count) = send_failures.record() {
                                        tracing::debug!(
                                            operation = "srt.induction_rsp",
                                            count,
                                            kind = ?err.kind(),
                                            "failed to send SRT induction response"
                                        );
                                    }
                                }
                            }
                        }
                        HandshakeType::Conclusion => {
                            if !cookies.verify(peer_addr, hs.syn_cookie, unix_secs()) {
                                record_handshake("bad_cookie");
                                let rej = SrtSessionEngine::build_rejection(
                                    listener_socket_id,
                                    hs.srt_socket_id,
                                    SrtRejectReason::Rogue,
                                    self.local_addr.ip(),
                                    0,
                                );
                                if let Err(err) =
                                    send_srt_packet(&self.socket, peer_addr, &rej).await
                                    && let Some(count) = send_failures.record()
                                {
                                    tracing::debug!(
                                        operation = "srt.reject_bad_cookie",
                                        count,
                                        kind = ?err.kind(),
                                        "failed to send bad-cookie rejection"
                                    );
                                }
                                continue;
                            }
                            let Ok(session_permit) = session_sem.clone().try_acquire_owned()
                            else {
                                record_handshake("backlog");
                                let rej = SrtSessionEngine::build_rejection(
                                    listener_socket_id,
                                    hs.srt_socket_id,
                                    SrtRejectReason::Backlog,
                                    self.local_addr.ip(),
                                    0,
                                );
                                if let Err(err) =
                                    send_srt_packet(&self.socket, peer_addr, &rej).await
                                    && let Some(count) = send_failures.record()
                                {
                                    tracing::debug!(
                                        operation = "srt.reject_backlog",
                                        count,
                                        kind = ?err.kind(),
                                        "failed to send backlog rejection"
                                    );
                                }
                                continue;
                            };
                            let Ok(hs_permit) = handshake_sem.clone().try_acquire_owned() else {
                                record_handshake("backlog");
                                let rej = SrtSessionEngine::build_rejection(
                                    listener_socket_id,
                                    hs.srt_socket_id,
                                    SrtRejectReason::Backlog,
                                    self.local_addr.ip(),
                                    0,
                                );
                                if let Err(err) =
                                    send_srt_packet(&self.socket, peer_addr, &rej).await
                                    && let Some(count) = send_failures.record()
                                {
                                    tracing::debug!(
                                        operation = "srt.reject_hs_backlog",
                                        count,
                                        kind = ?err.kind(),
                                        "failed to send handshake-backlog rejection"
                                    );
                                }
                                continue;
                            };
                            let key = (peer_addr, hs.srt_socket_id);
                            let local_socket_id = {
                                let mut reg = lock_registry(&registry);
                                let ip_pending =
                                    reg.pending_by_ip.get(&peer_addr.ip()).copied().unwrap_or(0);
                                if ip_pending >= MAX_PENDING_PER_IP || reg.pending.contains(&key) {
                                    None
                                } else if let Some(sid) =
                                    allocate_socket_id(&mut reg, listener_socket_id)
                                {
                                    reg.pending.insert(key);
                                    *reg.pending_by_ip.entry(peer_addr.ip()).or_insert(0) += 1;
                                    Some(sid)
                                } else {
                                    None
                                }
                            };
                            let Some(local_socket_id) = local_socket_id else {
                                drop(hs_permit);
                                drop(session_permit);
                                continue;
                            };
                            let socket = self.socket.clone();
                            let local_ip = self.local_addr.ip();
                            let config = self.config.clone();
                            let center = self.center.clone();
                            let admission = self.admission.clone();
                            let obs_hub = self.obs_hub.clone();
                            let registry = registry.clone();
                            let cancel = cancel.clone();
                            let pending_guard = PendingGuard {
                                registry: registry.clone(),
                                key,
                                local_socket_id,
                                ip: peer_addr.ip(),
                                active: true,
                            };
                            join_set.spawn(async move {
                                let res = handle_conclusion(
                                    socket.clone(),
                                    local_ip,
                                    peer_addr,
                                    local_socket_id,
                                    *hs,
                                    config,
                                    center,
                                    admission,
                                    obs_hub,
                                    registry,
                                    pending_guard,
                                    session_permit,
                                    hs_permit,
                                    cancel,
                                    now,
                                )
                                .await;
                                if let Err(reason) = res {
                                    record_handshake("rejected");
                                    let rej = SrtSessionEngine::build_rejection(
                                        local_socket_id,
                                        key.1,
                                        reason,
                                        local_ip,
                                        0,
                                    );
                                    if let Err(err) = send_srt_packet(&socket, peer_addr, &rej).await
                                    {
                                        tracing::debug!(
                                            operation = "srt.reject_conclusion",
                                            kind = ?err.kind(),
                                            "failed to send SRT rejection"
                                        );
                                    }
                                }
                            });
                        }
                        _ => {}
                    }
                }
            }
        }

        while join_set.join_next().await.is_some() {}
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_conclusion(
    socket: Arc<UdpSocket>,
    local_ip: IpAddr,
    peer_addr: SocketAddr,
    local_socket_id: u32,
    hs: HandshakeCif,
    config: SrtServerConfig,
    center: StreamCenterHandle,
    admission: AdmissionService,
    obs_hub: Option<ObservabilityHub>,
    registry: SharedRegistry,
    mut pending_guard: PendingGuard,
    session_permit: OwnedSemaphorePermit,
    hs_permit: OwnedSemaphorePermit,
    cancel: CancellationToken,
    now: Instant,
) -> Result<(), SrtRejectReason> {
    let sid = match hs.stream_id() {
        Some(raw) => SrtStreamId::parse(raw).map_err(|_| SrtRejectReason::Peer)?,
        None => {
            let Some(default_stream) = &config.default_stream else {
                return Err(SrtRejectReason::Peer);
            };
            SrtStreamId {
                resource: format!("{}/{default_stream}", config.default_app),
                mode: SrtStreamMode::Publish,
                username: None,
                session_id: None,
                host: None,
                extensions: Vec::new(),
            }
        }
    };
    let (app, stream) = sid.split_app_stream().map_err(|_| SrtRejectReason::Peer)?;
    let stream_id = StreamIdentifier::new(app.to_owned(), stream.to_owned())
        .map_err(|_| SrtRejectReason::Peer)?;
    if sid.mode == SrtStreamMode::Bidirectional {
        return Err(SrtRejectReason::Peer);
    }
    let credential = build_credential(&sid)?;
    let session_id = Uuid::now_v7().to_string();
    let meta = RequestMeta::new(AuthProtocol::Srt, Some(peer_addr), Some(session_id.clone()));

    // Authorize first so unauthenticated callers cannot force PBKDF2 work.
    enum AuthorizedAction {
        Publish {
            stream: StreamIdentifier,
            grant: server_utils::auth::Grant,
        },
        Play {
            stream: StreamIdentifier,
            options: PlaybackOptions,
            grant: server_utils::auth::Grant,
        },
    }
    let authorized = match sid.mode {
        SrtStreamMode::Publish => {
            let auth = authorize(
                &admission,
                meta,
                PublishIntent { stream: stream_id },
                &credential,
            )
            .await
            .map_err(|_| SrtRejectReason::Peer)?;
            let (_, intent, grant) = auth.into_parts();
            AuthorizedAction::Publish {
                stream: intent.stream,
                grant,
            }
        }
        SrtStreamMode::Request => {
            let auth = authorize(
                &admission,
                meta,
                PlayIntent {
                    stream: stream_id,
                    options: PlaybackOptions::default(),
                },
                &credential,
            )
            .await
            .map_err(|_| SrtRejectReason::Peer)?;
            let (_, intent, grant) = auth.into_parts();
            AuthorizedAction::Play {
                stream: intent.stream,
                options: intent.options,
                grant,
            }
        }
        SrtStreamMode::Bidirectional => return Err(SrtRejectReason::Peer),
    };

    let mut engine_cfg = SrtSessionConfig::listener(local_socket_id, local_ip, peer_addr.ip());
    engine_cfg.passphrase = config.passphrase;
    engine_cfg.require_encryption = config.require_encryption;
    engine_cfg.key_len = config.key_len;
    engine_cfg.latency_ms = config.latency_ms;
    engine_cfg.idle_timeout = config.idle_timeout;
    engine_cfg.tlpktdrop = config.tlpktdrop;
    let initial_seq = SeqNumber::from_masked(hs.initial_packet_seq);

    // Validate HaiCrypt passphrase and KMREQ parameters BEFORE touching StreamCenter.
    let (engine, initial_actions) = tokio::task::spawn_blocking(move || {
        let mut engine = SrtSessionEngine::new(engine_cfg, initial_seq, now);
        match engine.accept_conclusion(&hs, now) {
            Ok(actions) => Ok((engine, actions)),
            Err(reason) => Err(reason),
        }
    })
    .await
    .map_err(|_| SrtRejectReason::System)??;

    // Acquire StreamCenter resource only after authentication and crypto negotiation succeed.
    let (resource, stream_key) = match authorized {
        AuthorizedAction::Publish { stream, grant } => {
            let stream_key = stream.to_string();
            let mut req = PublishRequest::new(PublishProtocol::SRT, stream);
            req.endpoint = EndpointInfo::new(Some(session_id.clone()), Some(peer_addr));
            let publication = match center.publish(req).await {
                Ok(p) => p,
                Err(err) => {
                    if tracing::enabled!(tracing::Level::WARN) {
                        let report = DiagnosticReport::capture(&err);
                        tracing::warn!(
                            operation = "srt.publish_register",
                            session_id,
                            code = report.code(),
                            truncated = report.truncated(),
                            error = %report,
                            "failed to register SRT publication before Conclusion"
                        );
                    }
                    return Err(SrtRejectReason::Resource);
                }
            };
            (
                PreparedMediaResource::Publish { publication, grant },
                stream_key,
            )
        }
        AuthorizedAction::Play {
            stream,
            options,
            grant,
        } => {
            let stream_key = stream.to_string();
            let mut req = SubscribeRequest::current(PlayProtocol::SRT, stream, options);
            req.endpoint = EndpointInfo::new(Some(session_id.clone()), Some(peer_addr));
            let subscription = match center.subscribe(req).await {
                Ok(s) => s,
                Err(err) => {
                    if tracing::enabled!(tracing::Level::WARN) {
                        let report = DiagnosticReport::capture(&err);
                        tracing::warn!(
                            operation = "srt.subscribe",
                            session_id,
                            code = report.code(),
                            truncated = report.truncated(),
                            error = %report,
                            "failed to subscribe for SRT playback before Conclusion"
                        );
                    }
                    return Err(SrtRejectReason::Resource);
                }
            };
            let muxer = match MpegTsMuxer::new(MpegTsMuxConfig::default()) {
                Ok(m) => m,
                Err(err) => {
                    if tracing::enabled!(tracing::Level::ERROR) {
                        let report = DiagnosticReport::capture(&err);
                        tracing::error!(
                            operation = "srt.mux_init",
                            session_id,
                            code = report.code(),
                            truncated = report.truncated(),
                            error = %report,
                            "failed to initialize MPEG-TS muxer"
                        );
                    }
                    if let Err(close_err) = subscription.close().await {
                        tracing::debug!(
                            operation = "srt.subscription_close",
                            session_id,
                            code = close_err.reason().code(),
                            "failed to close subscription after mux init error"
                        );
                    }
                    return Err(SrtRejectReason::System);
                }
            };
            (
                PreparedMediaResource::Play {
                    subscription: Box::new(subscription),
                    muxer: Box::new(muxer),
                    grant,
                },
                stream_key,
            )
        }
    };
    record_handshake("established");

    let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
    {
        let mut reg = lock_registry(&registry);
        reg.pending.remove(&pending_guard.key);
        reg.reserved_ids.remove(&local_socket_id);
        if let Some(count) = reg.pending_by_ip.get_mut(&pending_guard.ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                reg.pending_by_ip.remove(&pending_guard.ip);
            }
        }
        pending_guard.active = false;
        reg.sessions.insert(local_socket_id, (peer_addr, tx));
    }
    drop(hs_permit);

    let _session_guard = SessionDropGuard {
        id: local_socket_id,
        registry: registry.clone(),
    };
    let _session_permit = session_permit;

    run_session(
        socket,
        peer_addr,
        session_id,
        stream_key,
        engine,
        initial_actions,
        rx,
        obs_hub,
        resource,
        cancel,
    )
    .await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_credential_fails_closed_on_partial_or_invalid_credentials() {
        let mk = |u: Option<&str>, s: Option<&str>| SrtStreamId {
            resource: "live/cam".to_owned(),
            mode: SrtStreamMode::Publish,
            username: u.map(str::to_owned),
            session_id: s.map(str::to_owned),
            host: None,
            extensions: Vec::new(),
        };
        assert_eq!(build_credential(&mk(None, None)), Ok(AuthCredential::None));
        assert!(matches!(
            build_credential(&mk(Some("alice"), Some("secret123"))),
            Ok(AuthCredential::RawAuthorization(_))
        ));
        assert!(matches!(
            build_credential(&mk(None, Some("SECRET_TOK"))),
            Ok(AuthCredential::Bearer(_))
        ));
        assert_eq!(
            build_credential(&mk(Some("alice"), None)),
            Err(SrtRejectReason::BadSecret)
        );
        assert_eq!(
            build_credential(&mk(Some("al:ice"), Some("secret"))),
            Err(SrtRejectReason::BadSecret)
        );
        assert_eq!(
            build_credential(&mk(Some("alice\n"), Some("secret"))),
            Err(SrtRejectReason::BadSecret)
        );
        assert_eq!(
            build_credential(&mk(None, Some("bad token"))),
            Err(SrtRejectReason::BadSecret)
        );
    }

    #[tokio::test]
    async fn failed_passphrase_leaves_no_stream_center_side_effects() {
        use srt_proto::SrtAction;

        let (handle, mut center_rx) = stream_center::test_support::channel();
        let stop = CancellationToken::new();

        let local_ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let peer_addr = SocketAddr::new(local_ip, 55555);
        let now = Instant::now();

        let mut caller_cfg = SrtSessionConfig::caller(101, local_ip, local_ip);
        caller_cfg.passphrase = Some(srt_proto::Passphrase::try_new("caller-secret-pass").unwrap());
        caller_cfg.stream_id = Some("#!::r=live/check,m=publish".to_owned());
        let mut caller = SrtSessionEngine::new(caller_cfg, SeqNumber::new(1).unwrap(), now);
        let _ = caller.start(now).unwrap();
        let ind = SrtSessionEngine::build_induction_response(local_ip, 202, 0x1234, 101, 1, 0);
        let SrtAction::SendPacket(SrtPacket::Control(ctrl)) =
            caller.on_packet(ind, now).unwrap().remove(0)
        else {
            panic!("expected conclusion");
        };
        let SrtControlCif::Handshake(hs) = ctrl.cif else {
            panic!("expected handshake");
        };

        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let registry: SharedRegistry = Arc::new(Mutex::new(SessionRegistry::default()));
        let session_sem = Arc::new(Semaphore::new(2));
        let hs_sem = Arc::new(Semaphore::new(2));
        let pending_guard = PendingGuard {
            registry: registry.clone(),
            key: (peer_addr, 101),
            local_socket_id: 202,
            ip: local_ip,
            active: true,
        };
        let config = SrtServerConfig {
            address: local_ip,
            port: 0,
            ..Default::default()
        }
        .with_passphrase(srt_proto::Passphrase::try_new("server-secret-pass").unwrap());

        let res = handle_conclusion(
            sock,
            local_ip,
            peer_addr,
            202,
            *hs,
            config,
            handle,
            AdmissionService::local_development(),
            None,
            registry,
            pending_guard,
            session_sem.try_acquire_owned().unwrap(),
            hs_sem.try_acquire_owned().unwrap(),
            stop.clone(),
            now,
        )
        .await;
        assert_eq!(res, Err(SrtRejectReason::BadSecret));
        assert!(
            center_rx.try_recv().is_err(),
            "rejected Conclusion must send zero Publish/Subscribe commands to StreamCenter"
        );
    }
}
