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
use observability::ObservabilityHub;
use server_utils::auth::{
    AdmissionService, AuthCredential, AuthProtocol, PlayIntent, PublishIntent, RequestMeta,
    authorize,
};
use server_utils::playback::Playback;
use srt_formats::{
    HandshakeCif, HandshakeType, SeqNumber, SrtControlCif, SrtPacket, SrtRejectReason, SrtStreamId,
    SrtStreamMode,
};
use srt_proto::{SrtSessionConfig, SrtSessionEngine, SynCookieGenerator, csprng_socket_id};
use stream_center::{
    events::PublishRequest,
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
    session::{PreparedMediaResource, encode_srt_packet, run_session, send_srt_packet},
};

const SESSION_CHANNEL_CAPACITY: usize = 2048;
const MAX_PENDING_PER_IP: usize = 8;

type SessionEntry = (SocketAddr, mpsc::Sender<(Instant, SrtPacket)>);

type HandshakeKey = (SocketAddr, u32);

enum HandshakeState {
    Pending,
    Established {
        local_socket_id: u32,
        cookie: u32,
        initial_sequence: u32,
        response: Bytes,
    },
}

enum Conclusion {
    New,
    Ignore,
    Replay(Bytes),
}

#[derive(Default)]
struct SessionRegistry {
    sessions: HashMap<u32, SessionEntry>,
    reserved_ids: HashSet<u32>,
    handshakes: HashMap<HandshakeKey, HandshakeState>,
    pending_by_ip: HashMap<IpAddr, usize>,
}

impl SessionRegistry {
    fn conclusion(&self, key: HandshakeKey, cookie: u32, initial_sequence: u32) -> Conclusion {
        match self.handshakes.get(&key) {
            None => Conclusion::New,
            Some(HandshakeState::Established {
                cookie: expected,
                initial_sequence: initial,
                response,
                ..
            }) if cookie == *expected && initial_sequence == *initial => {
                Conclusion::Replay(response.clone())
            }
            // An admission already in progress owns this key. A conflicting offer
            // must neither replace the running session nor receive its response.
            Some(_) => Conclusion::Ignore,
        }
    }

    fn release_pending(&mut self, key: HandshakeKey, local_socket_id: u32) {
        self.reserved_ids.remove(&local_socket_id);
        if let Some(count) = self.pending_by_ip.get_mut(&key.0.ip()) {
            *count -= 1;
            if *count == 0 {
                self.pending_by_ip.remove(&key.0.ip());
            }
        }
    }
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
    key: HandshakeKey,
    local_socket_id: u32,
}

impl PendingGuard {
    fn establish(
        self,
        cookie: u32,
        initial_sequence: u32,
        response: Bytes,
        tx: mpsc::Sender<(Instant, SrtPacket)>,
    ) -> SessionDropGuard {
        let id = self.local_socket_id;
        let mut reg = lock_registry(&self.registry);
        reg.release_pending(self.key, id);
        reg.handshakes.insert(
            self.key,
            HandshakeState::Established {
                local_socket_id: id,
                cookie,
                initial_sequence,
                response,
            },
        );
        reg.sessions.insert(id, (self.key.0, tx));
        SessionDropGuard {
            id,
            key: self.key,
            registry: self.registry.clone(),
        }
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let mut reg = lock_registry(&self.registry);
        if matches!(reg.handshakes.get(&self.key), Some(HandshakeState::Pending)) {
            reg.handshakes.remove(&self.key);
            reg.release_pending(self.key, self.local_socket_id);
        }
    }
}

struct SessionDropGuard {
    id: u32,
    key: HandshakeKey,
    registry: SharedRegistry,
}

impl Drop for SessionDropGuard {
    fn drop(&mut self) {
        let mut reg = lock_registry(&self.registry);
        if matches!(reg.handshakes.get(&self.key), Some(HandshakeState::Established { local_socket_id, .. }) if *local_socket_id == self.id)
        {
            reg.handshakes.remove(&self.key);
            reg.sessions.remove(&self.id);
        }
    }
}

pub struct PreparedSrtServer {
    config: SrtServerConfig,
    socket: Arc<UdpSocket>,
    local_addr: SocketAddr,
    center: StreamCenterHandle,
    playback: Playback,
    admission: AdmissionService,
    obs_hub: Option<ObservabilityHub>,
}

#[derive(Default)]
struct HandshakeFailures {
    induction: FailureCount,
    cookie_rejection: FailureCount,
    conclusion_replay: FailureCount,
    session_limit: FailureCount,
    handshake_limit: FailureCount,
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
            playback: Playback::default(),
            admission,
            obs_hub,
        })
    }

    pub fn with_playback(mut self, playback: Playback) -> Self {
        self.playback = playback;
        self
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
        let mut replies = HandshakeFailures::default();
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
                            if let Some(count) = recv_failures.record_at(Instant::now()) {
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
                                if let Some(count) = peer_mismatch_drops.record_at(now) {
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
                                    if let Some(count) = replies.induction.record_at(now) {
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
                                    && let Some(count) = replies.cookie_rejection.record_at(now)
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
                            // Check before either semaphore. The running session may
                            // own the last permit and its first answer may have been lost.
                            let key = (peer_addr, hs.srt_socket_id);
                            let disposition = lock_registry(&registry)
                                .conclusion(key, hs.syn_cookie, hs.initial_packet_seq);
                            match disposition {
                                Conclusion::New => {}
                                Conclusion::Ignore => continue,
                                Conclusion::Replay(response) => {
                                    if let Err(err) = self.socket.send_to(&response, peer_addr).await
                                        && let Some(count) = replies.conclusion_replay.record_at(now)
                                    {
                                        tracing::debug!(operation = "srt.conclusion_replay", count,
                                            kind = ?err.kind(), "failed to repeat the SRT handshake response");
                                    }
                                    continue;
                                }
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
                                    && let Some(count) = replies.session_limit.record_at(now)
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
                                    && let Some(count) = replies.handshake_limit.record_at(now)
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
                            let local_socket_id = {
                                let mut reg = lock_registry(&registry);
                                let ip_pending =
                                    reg.pending_by_ip.get(&peer_addr.ip()).copied().unwrap_or(0);
                                if ip_pending >= MAX_PENDING_PER_IP || reg.handshakes.contains_key(&key) {
                                    None
                                } else if let Some(sid) =
                                    allocate_socket_id(&mut reg, listener_socket_id)
                                {
                                    reg.handshakes.insert(key, HandshakeState::Pending);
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
                            let playback = self.playback.clone();
                            let admission = self.admission.clone();
                            let obs_hub = self.obs_hub.clone();
                            let cancel = cancel.clone();
                            let pending_guard = PendingGuard {
                                registry: registry.clone(),
                                key,
                                local_socket_id,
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
                                    playback,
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
    playback: Playback,
    pending_guard: PendingGuard,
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
    let cookie = hs.syn_cookie;
    let initial_sequence = hs.initial_packet_seq;
    let initial_seq = SeqNumber::from_masked(initial_sequence);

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

    let response = initial_actions
        .iter()
        .find_map(|action| match action {
            srt_proto::SrtAction::SendPacket(packet) => Some(encode_srt_packet(packet)),
            _ => None,
        })
        .ok_or(SrtRejectReason::System)?
        .map_err(|_| SrtRejectReason::System)?;

    // Acquire StreamCenter resource only after authentication and crypto negotiation succeed.
    let (resource, stream_key) = match authorized {
        AuthorizedAction::Publish { stream, grant } => {
            let stream_key = stream.to_string();
            let mut req = PublishRequest::new(PublishProtocol::SRT, stream);
            req.endpoint = EndpointInfo::new(Some(session_id.clone()), Some(peer_addr));
            req.attributes = grant.attributes.clone();
            let published = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(SrtRejectReason::Close),
                _ = grant.expired() => return Err(SrtRejectReason::Peer),
                published = center.publish(req) => published,
            };
            let publication = match published {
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
            let endpoint = EndpointInfo::new(Some(session_id.clone()), Some(peer_addr));
            let wants_video = options.tracks().video();
            let subscribed = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(SrtRejectReason::Close),
                _ = grant.expired() => return Err(SrtRejectReason::Peer),
                subscribed = playback.subscribe(&center, PlayProtocol::SRT, PlayIntent {stream, options}, endpoint, grant.attributes.clone()) => subscribed,
            };
            let subscription = match subscribed {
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
            let muxer = config.egress_mux.muxer();
            if wants_video
                && let Some(codec) = subscription
                    .snapshot()
                    .for_layer(subscription.selected_layer())
                    .codec()
                && let Err(err) = muxer.check_video_assignment(codec)
            {
                if tracing::enabled!(tracing::Level::WARN) {
                    let report = DiagnosticReport::capture(&err);
                    tracing::warn!(
                        operation = "srt.mux_init",
                        session_id,
                        code = report.code(),
                        truncated = report.truncated(),
                        error = %report,
                        "video track conflicts with the selected MPEG-TS layout"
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
                return Err(SrtRejectReason::Resource);
            }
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
    let grant = match &resource {
        PreparedMediaResource::Publish { grant, .. }
        | PreparedMediaResource::Play { grant, .. } => grant,
    };
    if cancel.is_cancelled() || grant.is_expired() {
        resource.close(&session_id).await;
        return Err(SrtRejectReason::Peer);
    }
    record_handshake("established");

    let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
    let _session_guard = pending_guard.establish(cookie, initial_sequence, response, tx);
    drop(hs_permit);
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
    fn one_conclusion_owns_the_reservation_and_cached_response_until_session_drop() {
        let key: HandshakeKey = ("127.0.0.1:4123".parse().unwrap(), 101);
        let registry = SharedRegistry::default();
        let mut reg = lock_registry(&registry);
        reg.handshakes.insert(key, HandshakeState::Pending);
        reg.reserved_ids.insert(202);
        reg.pending_by_ip.insert(key.0.ip(), 1);
        assert!(matches!(reg.conclusion(key, 7, 9), Conclusion::Ignore));
        drop(reg);
        let pending = PendingGuard {
            registry: registry.clone(),
            key,
            local_socket_id: 202,
        };
        let (tx, _rx) = mpsc::channel(1);
        let guard = pending.establish(7, 9, Bytes::from_static(b"response"), tx);
        let reg = lock_registry(&registry);
        assert!(reg.pending_by_ip.is_empty() && reg.reserved_ids.is_empty());
        assert!(
            matches!(reg.conclusion(key, 7, 9), Conclusion::Replay(bytes) if bytes.as_ref() == b"response")
        );
        assert!(matches!(reg.conclusion(key, 8, 9), Conclusion::Ignore));
        assert!(matches!(reg.conclusion(key, 7, 10), Conclusion::Ignore));
        assert_eq!(reg.sessions.len(), 1);
        drop(reg);
        drop(guard);
        let reg = lock_registry(&registry);
        assert!(reg.sessions.is_empty());
        assert!(matches!(reg.conclusion(key, 7, 9), Conclusion::New));
    }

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
            Playback::default(),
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
