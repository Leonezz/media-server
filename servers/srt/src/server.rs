//! SRT UDP listener dispatcher with stateless HMAC-SHA256 SYN-cookie validation and async admission.

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use observability::ObservabilityHub;
use server_utils::auth::{
    AdmissionService, AuthCredential, AuthProtocol, PlayIntent, PublishIntent, RequestMeta,
    authorize,
};
use srt_formats::{
    HandshakeCif, HandshakeType, SeqNumber, SrtControlCif, SrtPacket, SrtRejectReason, SrtStreamId,
    SrtStreamMode,
};
use srt_proto::{SrtSessionConfig, SrtSessionEngine, SynCookieGenerator};
use stream_center::stream_center::StreamCenterHandle;
use stream_types::{PlaybackOptions, StreamIdentifier};
use tokio::{
    net::UdpSocket,
    sync::{Mutex, mpsc},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wire_codec::WireDecode;

use crate::{
    config::SrtServerConfig,
    errors::SrtServerResult,
    obs::{record_handshake, record_queue_drop},
    session::{SessionMode, run_session, send_srt_packet},
};

const SESSION_CHANNEL_CAPACITY: usize = 2048;

type SessionMap = Arc<Mutex<HashMap<u32, mpsc::Sender<(Instant, SrtPacket)>>>>;

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn build_credential(sid: &SrtStreamId) -> AuthCredential {
    match (&sid.username, &sid.session_id) {
        (Some(u), Some(s)) => {
            let encoded = STANDARD.encode(format!("{u}:{s}"));
            AuthCredential::from_authorization_header(&format!("Basic {encoded}"))
                .unwrap_or(AuthCredential::None)
        }
        (None, Some(s)) => AuthCredential::Bearer(s.clone()),
        _ => AuthCredential::None,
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
        let next_socket_id = Arc::new(AtomicU32::new(1000));
        let sessions: SessionMap = Arc::new(Mutex::new(HashMap::new()));
        let pending: Arc<Mutex<HashSet<(SocketAddr, u32)>>> = Arc::new(Mutex::new(HashSet::new()));
        let mut join_set = tokio::task::JoinSet::new();
        let mut buf = vec![0u8; 2048];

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
                            tracing::debug!(operation = "srt.recv", kind = ?err.kind(), "UDP recv error");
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
                        let sender_opt = sessions.lock().await.get(&dst_id).cloned();
                        if let Some(tx) = sender_opt {
                            if tx.try_send((now, pkt)).is_err() {
                                record_queue_drop();
                            }
                            continue;
                        }
                    }

                    // Handshake path for dst_socket_id == 0 or unknown socket ID.
                    let SrtPacket::Control(ctrl) = pkt else {
                        continue;
                    };
                    let SrtControlCif::Handshake(hs) = ctrl.cif else {
                        continue;
                    };
                    match hs.handshake_type {
                        HandshakeType::Induction => {
                            let cookie = cookies.generate(peer_addr, unix_secs());
                            let listener_id = next_socket_id.fetch_add(1, Ordering::Relaxed).max(1);
                            let rsp = SrtSessionEngine::build_induction_response(
                                self.local_addr.ip(),
                                listener_id,
                                cookie,
                                hs.srt_socket_id,
                                hs.initial_packet_seq,
                                0,
                            );
                            if let Err(err) = send_srt_packet(&self.socket, peer_addr, &rsp).await {
                                tracing::debug!(operation = "srt.induction_rsp", kind = ?err.kind());
                            } else {
                                record_handshake("induction");
                            }
                        }
                        HandshakeType::Conclusion => {
                            if !cookies.verify(peer_addr, hs.syn_cookie, unix_secs()) {
                                record_handshake("bad_cookie");
                                let rej = SrtSessionEngine::build_rejection(
                                    0,
                                    hs.srt_socket_id,
                                    SrtRejectReason::Rogue,
                                    self.local_addr.ip(),
                                    0,
                                );
                                let _ = send_srt_packet(&self.socket, peer_addr, &rej).await;
                                continue;
                            }
                            let active_count = sessions.lock().await.len();
                            if active_count >= self.config.max_sessions {
                                record_handshake("backlog");
                                let rej = SrtSessionEngine::build_rejection(
                                    0,
                                    hs.srt_socket_id,
                                    SrtRejectReason::Backlog,
                                    self.local_addr.ip(),
                                    0,
                                );
                                let _ = send_srt_packet(&self.socket, peer_addr, &rej).await;
                                continue;
                            }
                            let key = (peer_addr, hs.srt_socket_id);
                            if !pending.lock().await.insert(key) {
                                continue;
                            }
                            let socket = self.socket.clone();
                            let local_ip = self.local_addr.ip();
                            let config = self.config.clone();
                            let center = self.center.clone();
                            let admission = self.admission.clone();
                            let obs_hub = self.obs_hub.clone();
                            let sessions = sessions.clone();
                            let pending = pending.clone();
                            let cancel = cancel.clone();
                            let local_socket_id = next_socket_id.fetch_add(1, Ordering::Relaxed).max(1);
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
                                    sessions,
                                    pending.clone(),
                                    key,
                                    cancel,
                                    now,
                                )
                                .await;
                                pending.lock().await.remove(&key);
                                if let Err(reason) = res {
                                    record_handshake("rejected");
                                    let rej = SrtSessionEngine::build_rejection(
                                        local_socket_id,
                                        key.1,
                                        reason,
                                        local_ip,
                                        0,
                                    );
                                    let _ = send_srt_packet(&socket, peer_addr, &rej).await;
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
    local_ip: std::net::IpAddr,
    peer_addr: SocketAddr,
    local_socket_id: u32,
    hs: HandshakeCif,
    config: SrtServerConfig,
    center: StreamCenterHandle,
    admission: AdmissionService,
    obs_hub: Option<ObservabilityHub>,
    sessions: SessionMap,
    pending: Arc<Mutex<HashSet<(SocketAddr, u32)>>>,
    pending_key: (SocketAddr, u32),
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
            }
        }
    };
    let (app, stream) = sid.split_app_stream().map_err(|_| SrtRejectReason::Peer)?;
    let stream_id = StreamIdentifier::new(app.to_owned(), stream.to_owned())
        .map_err(|_| SrtRejectReason::Peer)?;
    let credential = build_credential(&sid);
    let session_id = Uuid::now_v7().to_string();
    let meta = RequestMeta::new(AuthProtocol::Srt, Some(peer_addr), Some(session_id.clone()));

    let mode = match sid.mode {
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
            SessionMode::Publish { intent, grant }
        }
        SrtStreamMode::Request | SrtStreamMode::Bidirectional => {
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
            SessionMode::Play { intent, grant }
        }
    };

    let mut engine_cfg = SrtSessionConfig::listener(local_socket_id, local_ip, peer_addr.ip());
    engine_cfg.passphrase = config.passphrase;
    engine_cfg.require_encryption = config.require_encryption;
    engine_cfg.key_len = config.key_len;
    engine_cfg.latency_ms = config.latency_ms;
    engine_cfg.idle_timeout = config.idle_timeout;
    engine_cfg.tlpktdrop = config.tlpktdrop;
    let mut engine = SrtSessionEngine::new(
        engine_cfg,
        SeqNumber::from_masked(hs.initial_packet_seq),
        now,
    );
    let initial_actions = engine.accept_conclusion(&hs, now)?;
    record_handshake("established");

    let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
    sessions.lock().await.insert(local_socket_id, tx);
    pending.lock().await.remove(&pending_key);

    struct SessionDropGuard {
        id: u32,
        sessions: SessionMap,
    }
    impl Drop for SessionDropGuard {
        fn drop(&mut self) {
            if let Ok(mut map) = self.sessions.try_lock() {
                map.remove(&self.id);
            }
        }
    }
    let _guard = SessionDropGuard {
        id: local_socket_id,
        sessions: sessions.clone(),
    };

    run_session(
        socket,
        peer_addr,
        session_id,
        engine,
        initial_actions,
        rx,
        center,
        obs_hub,
        mode,
        cancel,
    )
    .await;

    sessions.lock().await.remove(&local_socket_id);
    Ok(())
}
