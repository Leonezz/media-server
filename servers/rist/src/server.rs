//! Multi-session RIST UDP listener (`Simple` dual-port RTP+RTCP or `Main` single-port GRE)
//! backed by `StreamCenter`, enforcing `max_sessions`, strict first-packet validation,
//! IP/port peer binding, unverified egress bounds, and per-session error containment.

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsDemuxConfig, MpegTsMuxConfig, MpegTsMuxer, MpegTsStreamDemuxEngine};
use observability::ObservabilityHub;
use rist_proto::{
    MainFirstPacket, RistAction, RistProfile, RistSessionConfig, RistSessionEngine,
    SimpleRtcpRoutes, SimpleSenderReport, rtp_timestamp_90khz, valid_initial_simple_media,
};
use rtp_formats::rtcp::compound_packet::{RtcpCompoundPacket, RtcpValidationMode};
use server_utils::auth::{
    AdmissionService, AuthCredential, AuthProtocol, PlayIntent, PublishIntent, RequestMeta,
    authorize,
};
use server_utils::playback::Playback;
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
use yams_diagnostics::{Diagnostic, DiagnosticReport, FailureCount, ResultExt, frame};

use crate::{
    config::{RistServerConfig, RistServerMode},
    errors::{RistServerError, RistServerResult},
    obs::RistSessionObs,
};

const MAX_TS_CHUNK: usize = 7 * 188;
const SESSION_CHANNEL_CAPACITY: usize = 1024;
const PEER_COOLDOWN: Duration = Duration::from_millis(500);
const MAX_COOLDOWN_ENTRIES: usize = 4096;
const HANDSHAKE_CONFIRM_TIMEOUT: Duration = Duration::from_secs(2);

fn profile_label(profile: RistProfile) -> &'static str {
    match profile {
        RistProfile::Simple => "simple",
        RistProfile::Main => "main",
    }
}

fn random_csprng<const N: usize>() -> RistServerResult<[u8; N]> {
    let mut buf = [0u8; N];
    let rng = ring::rand::SystemRandom::new();
    ring::rand::SecureRandom::fill(&rng, &mut buf).map_err(|_| {
        RistServerError::Proto(rist_proto::RistProtoError::InvalidPacket("CSPRNG failure"))
    })?;
    Ok(buf)
}

fn random_even_ssrc() -> RistServerResult<u32> {
    let raw = u32::from_be_bytes(random_csprng::<4>()?) & !1;
    Ok(if raw == 0 { 2 } else { raw })
}

fn frame_pts_ns(frame: &MediaFrame) -> Option<i128> {
    match frame {
        MediaFrame::Video { frame_info, .. } => Some(i128::from(frame_info.timestamp.pts())),
        MediaFrame::Audio { frame_info, .. } => Some(i128::from(frame_info.timestamp_nano)),
        MediaFrame::VideoConfig { .. }
        | MediaFrame::AudioConfig { .. }
        | MediaFrame::Metadata { .. } => None,
    }
}

/// Strictly validate the first packet from an unknown peer before authorizing or allocating egress state.
fn validate_first_packet(
    profile: RistProfile,
    mode: RistServerMode,
    is_rtcp: bool,
    bytes: &Bytes,
) -> bool {
    match (profile, is_rtcp) {
        (RistProfile::Main, true) => false,
        (RistProfile::Main, false) => match MainFirstPacket::classify(bytes.clone()) {
            Some(MainFirstPacket::KeepAlive | MainFirstPacket::CompoundRtcp) => true,
            Some(MainFirstPacket::Media) => mode == RistServerMode::Ingest,
            None => false,
        },
        (RistProfile::Simple, false) => {
            if mode == RistServerMode::Egress {
                return false;
            }
            valid_initial_simple_media(bytes)
        }
        (RistProfile::Simple, true) => {
            if mode == RistServerMode::Ingest {
                return false;
            }
            RtcpCompoundPacket::decode_exact_with_mode(bytes.clone(), RtcpValidationMode::Compound)
                .is_ok()
        }
    }
}

enum InboundDatagram {
    RtpOrGre {
        now: Instant,
        bytes: Bytes,
    },
    Rtcp {
        now: Instant,
        from: SocketAddr,
        bytes: Bytes,
        report: Option<SimpleSenderReport>,
    },
}

struct PeerSessionEntry {
    tx: mpsc::Sender<InboundDatagram>,
    locked_rtcp: Option<SocketAddr>,
}

#[derive(Default)]
struct RistRegistry {
    sessions: HashMap<SocketAddr, PeerSessionEntry>,
    egress_rtcp: HashMap<SocketAddr, SocketAddr>,
    simple_ingest: SimpleRtcpRoutes,
    pending: HashSet<SocketAddr>,
    cooldown_until: HashMap<SocketAddr, Instant>,
}

impl RistRegistry {
    fn in_cooldown(&mut self, peer: SocketAddr, now: Instant) -> bool {
        if let Some(&until) = self.cooldown_until.get(&peer) {
            if now < until {
                return true;
            }
            self.cooldown_until.remove(&peer);
        }
        false
    }

    fn set_cooldown(&mut self, peer: SocketAddr, now: Instant) {
        if self.cooldown_until.len() >= MAX_COOLDOWN_ENTRIES {
            self.cooldown_until.retain(|_, &mut until| now < until);
        }
        if self.cooldown_until.len() < MAX_COOLDOWN_ENTRIES {
            self.cooldown_until.insert(peer, now + PEER_COOLDOWN);
        }
    }

    fn remove_session(&mut self, peer_rtp: SocketAddr) {
        self.simple_ingest.remove(peer_rtp);
        if let Some(entry) = self.sessions.remove(&peer_rtp)
            && let Some(rtcp) = entry.locked_rtcp
        {
            self.egress_rtcp.remove(&rtcp);
        }
    }
}

type SharedRegistry = Arc<Mutex<RistRegistry>>;

fn lock_registry(reg: &SharedRegistry) -> std::sync::MutexGuard<'_, RistRegistry> {
    reg.lock().unwrap_or_else(PoisonError::into_inner)
}

struct PendingGuard {
    registry: SharedRegistry,
    peer_rtp: SocketAddr,
    active: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.active {
            lock_registry(&self.registry).pending.remove(&self.peer_rtp);
        }
    }
}

struct SessionDropGuard {
    registry: SharedRegistry,
    peer_rtp: SocketAddr,
}

impl Drop for SessionDropGuard {
    fn drop(&mut self) {
        lock_registry(&self.registry).remove_session(self.peer_rtp);
    }
}

async fn bind_simple_pair(ip: IpAddr, port: u16) -> RistServerResult<(UdpSocket, UdpSocket)> {
    match utils::net::bind_udp_pair(port, |p| UdpSocket::bind(SocketAddr::new(ip, p))).await {
        Ok(pair) => Ok(pair),
        Err(failure) => Err(failure.source).ctx(RistServerError::Bind, |error| {
            frame!(
                "rist.udp.bind",
                profile = "simple",
                rtcp = failure.failed_port != failure.first,
                port = failure.failed_port,
                attempt = failure.attempt,
                ipv6 = ip.is_ipv6()
            )
            .with_reason(error.diagnostic())
        }),
    }
}

pub struct PreparedRistServer {
    config: RistServerConfig,
    rtp_or_gre: Arc<UdpSocket>,
    rtcp: Option<Arc<UdpSocket>>,
    local_addr: SocketAddr,
    rtcp_local_addr: Option<SocketAddr>,
    center: StreamCenterHandle,
    playback: Playback,
    admission: AdmissionService,
    obs_hub: Option<ObservabilityHub>,
}

impl PreparedRistServer {
    pub async fn bind(
        config: RistServerConfig,
        center: StreamCenterHandle,
        admission: AdmissionService,
        obs_hub: Option<ObservabilityHub>,
    ) -> RistServerResult<Self> {
        config.validate()?;
        admission.check_listener(config.address)?;
        let (rtp_or_gre, rtcp) = match config.profile {
            RistProfile::Main => {
                let s = UdpSocket::bind(SocketAddr::new(config.address, config.port)).await?;
                (Arc::new(s), None)
            }
            RistProfile::Simple => {
                let (rtp, rtcp) = bind_simple_pair(config.address, config.port).await?;
                (Arc::new(rtp), Some(Arc::new(rtcp)))
            }
        };
        let local_addr = rtp_or_gre.local_addr()?;
        let rtcp_local_addr = rtcp.as_ref().and_then(|s| s.local_addr().ok());
        Ok(Self {
            config,
            rtp_or_gre,
            rtcp,
            local_addr,
            rtcp_local_addr,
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

    pub fn rtcp_local_addr(&self) -> Option<SocketAddr> {
        self.rtcp_local_addr
    }

    pub fn bound_port(&self) -> u16 {
        self.local_addr.port()
    }

    pub async fn run_until(self, cancel: CancellationToken) -> RistServerResult<()> {
        let stream_id = StreamIdentifier::new(self.config.app.clone(), self.config.stream.clone())
            .map_err(|_| RistServerError::InvalidConfig("invalid app or stream identifier"))?;
        let registry: SharedRegistry = Arc::new(Mutex::new(RistRegistry::default()));
        let session_sem = Arc::new(Semaphore::new(self.config.max_sessions));
        let mut join_set = tokio::task::JoinSet::new();
        let mut buf_rtp = vec![0u8; 2048];
        let mut buf_rtcp = vec![0u8; 2048];
        let mut recv_failures = FailureCount::default();
        let mut drop_failures = FailureCount::default();

        tracing::info!(
            operation = "rist.server_listen",
            addr = %self.local_addr,
            profile = profile_label(self.config.profile),
            max_sessions = self.config.max_sessions,
            "RIST server listening"
        );

        loop {
            while join_set.try_join_next().is_some() {}
            let (raw, from_addr, is_rtcp) = tokio::select! {
                _ = cancel.cancelled() => break,
                r = self.rtp_or_gre.recv_from(&mut buf_rtp) => {
                    match r {
                        Ok((n, peer)) => (Bytes::copy_from_slice(&buf_rtp[..n]), peer, false),
                        Err(err) => {
                            if let Some(count) = recv_failures.record_at(Instant::now()) {
                                tracing::debug!(operation = "rist.recv_rtp", count, kind = ?err.kind(), "UDP recv error");
                            }
                            continue;
                        }
                    }
                }
                r = async {
                    match &self.rtcp {
                        Some(s) => s.recv_from(&mut buf_rtcp).await,
                        None => std::future::pending().await,
                    }
                } => {
                    match r {
                        Ok((n, peer)) => (Bytes::copy_from_slice(&buf_rtcp[..n]), peer, true),
                        Err(err) => {
                            if let Some(count) = recv_failures.record_at(Instant::now()) {
                                tracing::debug!(operation = "rist.recv_rtcp", count, kind = ?err.kind(), "UDP recv error");
                            }
                            continue;
                        }
                    }
                }
            };
            let now = Instant::now();

            // A Simple sender can use independent RTP and RTCP source ports.
            // Its control packets never create sessions or reserve admission capacity.
            let mut report = None;
            let existing = if is_rtcp && self.config.mode == RistServerMode::Ingest {
                let Some(sender) = SimpleSenderReport::parse(&raw) else {
                    continue;
                };
                let mut reg = lock_registry(&registry);
                let Some((rtp, sender)) = reg.simple_ingest.route(from_addr, sender, now) else {
                    continue;
                };
                report = Some(sender);
                reg.sessions.get(&rtp).map(|entry| entry.tx.clone())
            } else {
                let reg = lock_registry(&registry);
                let peer = if is_rtcp {
                    reg.egress_rtcp.get(&from_addr)
                } else {
                    Some(&from_addr)
                };
                peer.and_then(|rtp| reg.sessions.get(rtp))
                    .map(|entry| entry.tx.clone())
            };
            if let Some(tx) = existing {
                let msg = if is_rtcp {
                    InboundDatagram::Rtcp {
                        now,
                        from: from_addr,
                        bytes: raw,
                        report,
                    }
                } else {
                    InboundDatagram::RtpOrGre { now, bytes: raw }
                };
                if tx.try_send(msg).is_err()
                    && let Some(count) = drop_failures.record_at(Instant::now())
                {
                    tracing::debug!(
                        operation = "rist.session_queue_full",
                        count,
                        "dropped RIST packet due to full session channel"
                    );
                }
                continue;
            }

            // Strictly validate first packet before allocating session or egress state.
            if !validate_first_packet(self.config.profile, self.config.mode, is_rtcp, &raw) {
                continue;
            }

            let (peer_rtp, peer_rtcp) = if is_rtcp {
                // Only an egress receiver announces a P/P+1 pair this way.
                let Some(media) = rist_proto::simple_receiver_media(from_addr) else {
                    continue;
                };
                (media, Some(from_addr))
            } else {
                (from_addr, None)
            };

            let Ok(permit) = session_sem.clone().try_acquire_owned() else {
                if let Some(count) = drop_failures.record_at(Instant::now()) {
                    tracing::debug!(
                        operation = "rist.max_sessions",
                        count,
                        limit = self.config.max_sessions,
                        "rejected new RIST peer due to max_sessions"
                    );
                }
                continue;
            };

            let accepted = {
                let mut reg = lock_registry(&registry);
                if reg.sessions.contains_key(&peer_rtp)
                    || reg.pending.contains(&peer_rtp)
                    || reg.in_cooldown(peer_rtp, now)
                {
                    false
                } else {
                    reg.pending.insert(peer_rtp);
                    true
                }
            };
            if !accepted {
                drop(permit);
                continue;
            }

            let pending_guard = PendingGuard {
                registry: registry.clone(),
                peer_rtp,
                active: true,
            };
            let rtp_or_gre = self.rtp_or_gre.clone();
            let rtcp = self.rtcp.clone();
            let config = self.config.clone();
            let stream_id = stream_id.clone();
            let center = self.center.clone();
            let playback = self.playback.clone();
            let admission = self.admission.clone();
            let obs_hub = self.obs_hub.clone();
            let registry = registry.clone();
            let cancel = cancel.clone();

            join_set.spawn(async move {
                match config.mode {
                    RistServerMode::Ingest => {
                        run_ingest_session(
                            rtp_or_gre,
                            rtcp,
                            config,
                            stream_id,
                            center,
                            admission,
                            obs_hub,
                            registry,
                            pending_guard,
                            permit,
                            peer_rtp,
                            raw,
                            now,
                            cancel,
                        )
                        .await;
                    }
                    RistServerMode::Egress => {
                        run_egress_session(
                            rtp_or_gre,
                            rtcp,
                            config,
                            stream_id,
                            center,
                            playback,
                            admission,
                            obs_hub,
                            registry,
                            pending_guard,
                            permit,
                            peer_rtp,
                            peer_rtcp,
                            is_rtcp,
                            now,
                            cancel,
                        )
                        .await;
                    }
                }
            });
        }

        while join_set.join_next().await.is_some() {}
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct PeerSockets<'a> {
    rtp_or_gre: &'a UdpSocket,
    rtcp: Option<&'a UdpSocket>,
    peer_rtp_or_gre: SocketAddr,
    peer_rtcp: Option<SocketAddr>,
}

async fn exec_actions(
    peers: PeerSockets<'_>,
    actions: Vec<RistAction>,
    obs: &RistSessionObs,
    ts_out: &mut Vec<Bytes>,
    send_failures: &mut FailureCount,
) -> bool {
    let mut closed = false;
    for act in actions {
        match act {
            RistAction::SendGre(b) | RistAction::SendRtp(b) => {
                match peers.rtp_or_gre.send_to(&b, peers.peer_rtp_or_gre).await {
                    Ok(_) => obs.record_tx(),
                    Err(err) => {
                        if let Some(count) = send_failures.record_at(Instant::now()) {
                            tracing::debug!(
                                operation = "rist.send_rtp",
                                count,
                                kind = ?err.kind(),
                                "UDP send failed"
                            );
                        }
                    }
                }
            }
            RistAction::SendRtcp(b) => {
                if let (Some(sock), Some(peer)) = (peers.rtcp, peers.peer_rtcp) {
                    match sock.send_to(&b, peer).await {
                        Ok(_) => obs.record_tx(),
                        Err(err) => {
                            if let Some(count) = send_failures.record_at(Instant::now()) {
                                tracing::debug!(
                                    operation = "rist.send_rtcp",
                                    count,
                                    kind = ?err.kind(),
                                    "UDP send failed"
                                );
                            }
                        }
                    }
                }
            }
            RistAction::DeliverTs(ts) => ts_out.push(ts),
            RistAction::Closed => closed = true,
        }
    }
    closed
}

#[allow(clippy::too_many_arguments)]
async fn run_ingest_session(
    rtp_or_gre: Arc<UdpSocket>,
    rtcp: Option<Arc<UdpSocket>>,
    config: RistServerConfig,
    stream_id: StreamIdentifier,
    center: StreamCenterHandle,
    admission: AdmissionService,
    obs_hub: Option<ObservabilityHub>,
    registry: SharedRegistry,
    mut pending_guard: PendingGuard,
    _permit: OwnedSemaphorePermit,
    peer_rtp: SocketAddr,
    first_bytes: Bytes,
    now: Instant,
    cancel: CancellationToken,
) {
    let session_id = Uuid::now_v7().to_string();
    let meta = RequestMeta::new(AuthProtocol::Rist, Some(peer_rtp), Some(session_id.clone()));
    let auth = match authorize(
        &admission,
        meta,
        PublishIntent { stream: stream_id },
        &AuthCredential::None,
    )
    .await
    {
        Ok(a) => a,
        Err(err) => {
            lock_registry(&registry).set_cooldown(peer_rtp, Instant::now());
            if tracing::enabled!(tracing::Level::WARN) {
                let report = DiagnosticReport::capture(&err);
                tracing::warn!(
                    operation = "rist.ingest_auth_denied",
                    session_id,
                    code = report.code(),
                    error = %report,
                    "RIST ingest authorization denied"
                );
            }
            return;
        }
    };
    let (_, intent, grant) = auth.into_parts();
    let mut pub_req = PublishRequest::new(PublishProtocol::RIST, intent.stream);
    pub_req.endpoint = EndpointInfo::new(Some(session_id.clone()), Some(peer_rtp));
    pub_req.attributes = grant.attributes.clone();
    let published = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        _ = grant.expired() => return,
        published = center.publish(pub_req) => published,
    };
    let publication = match published {
        Ok(p) => p,
        Err(err) => {
            lock_registry(&registry).set_cooldown(peer_rtp, Instant::now());
            if tracing::enabled!(tracing::Level::WARN) {
                let report = DiagnosticReport::capture(&err);
                tracing::warn!(
                    operation = "rist.publish_register",
                    session_id,
                    code = report.code(),
                    truncated = report.truncated(),
                    error = %report,
                    "RIST ingest publication conflict or error"
                );
            }
            return;
        }
    };

    let (tx, mut rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
    {
        let mut reg = lock_registry(&registry);
        reg.pending.remove(&peer_rtp);
        pending_guard.active = false;
        reg.sessions.insert(
            peer_rtp,
            PeerSessionEntry {
                tx,
                locked_rtcp: None,
            },
        );
    }
    let _drop_guard = SessionDropGuard {
        registry: registry.clone(),
        peer_rtp,
    };

    let obs = RistSessionObs::register(
        obs_hub.as_ref(),
        &session_id,
        peer_rtp,
        &publication.key().stream_id,
        profile_label(config.profile),
        "publish",
    );
    obs.bind_publication(publication.id());
    let mut cfg = RistSessionConfig::new(config.profile, 0x5249_5354);
    cfg.virt_dst_port = config.virt_dst_port;
    cfg.buffer_ms = config.buffer_ms;
    cfg.idle_timeout = config.idle_timeout;
    let mut engine = RistSessionEngine::new(cfg, 1, now);
    let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
    let mut ts_out = Vec::new();
    let mut frames = Vec::new();
    let mut send_failures = FailureCount::default();
    let mut pkt_failures = FailureCount::default();

    obs.record_rx();
    let first_acts = match config.profile {
        RistProfile::Main => engine.on_gre_datagram(first_bytes, now),
        RistProfile::Simple => engine.on_rtp_datagram(first_bytes, now),
    };
    let mut peers = PeerSockets {
        rtp_or_gre: &rtp_or_gre,
        rtcp: rtcp.as_deref(),
        peer_rtp_or_gre: peer_rtp,
        peer_rtcp: None,
    };
    let mut closed = match first_acts {
        Ok(acts) => {
            if config.profile == RistProfile::Simple
                && let Some(ssrc) = engine.media_ssrc()
            {
                peers.peer_rtcp =
                    lock_registry(&registry)
                        .simple_ingest
                        .on_media(peer_rtp, ssrc, Instant::now());
            }
            exec_actions(peers, acts, &obs, &mut ts_out, &mut send_failures).await
        }
        Err(err) => {
            if tracing::enabled!(tracing::Level::DEBUG) {
                let report = DiagnosticReport::capture(&err)
                    .with_fallback(err.diagnostic_or("rist.first_packet"));
                tracing::debug!(operation = "rist.first_packet", session_id, code = report.code(), error = %report);
            }
            true
        }
    };

    let mut ingress = server_utils::ingress::LiveIngress::new(
        &publication,
        &cancel,
        grant.expires_at,
        &session_id,
    );
    'ingest: while !closed {
        for ts in ts_out.drain(..) {
            if let Err(err) = demux.push_bytes(&ts, &mut frames) {
                if tracing::enabled!(tracing::Level::WARN) {
                    let report = DiagnosticReport::capture(&err)
                        .with_fallback(err.diagnostic_or("rist.ts_demux"));
                    tracing::warn!(
                        operation = "rist.ts_demux",
                        session_id,
                        code = report.code(),
                        truncated = report.truncated(),
                        error = %report,
                        "MPEG-TS demux error in RIST ingest session"
                    );
                }
                closed = true;
                break;
            }
            for frame in frames.drain(..) {
                if ingress.send(frame, engine.idle_deadline()).await.is_break() {
                    break 'ingest;
                }
            }
        }
        if closed {
            break;
        }
        obs.sync_engine_counters(engine.rexmit_packets, engine.repaired_packets);
        let deadline = tokio::time::Instant::from_std(engine.next_deadline(Instant::now()));
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = grant.expired() => break,
            msg = rx.recv() => {
                let Some(dgram) = msg else { break; };
                obs.record_rx();
                let res = match dgram {
                    InboundDatagram::RtpOrGre { now, bytes } => match config.profile {
                        RistProfile::Main => engine.on_gre_datagram(bytes, now),
                        RistProfile::Simple => {
                            let previous_ssrc = engine.media_ssrc();
                            let actions = engine.on_rtp_datagram(bytes, now);
                            if actions.is_ok() && engine.media_ssrc() != previous_ssrc
                                && let Some(ssrc) = engine.media_ssrc()
                            {
                                peers.peer_rtcp = lock_registry(&registry).simple_ingest
                                    .on_media(peer_rtp, ssrc, Instant::now());
                            }
                            actions
                        }
                    },
                    InboundDatagram::Rtcp { now, from, bytes, report: Some(report) } => {
                        if !lock_registry(&registry).simple_ingest.accept(peer_rtp, from, report) {
                            continue;
                        }
                        peers.peer_rtcp = Some(from);
                        engine.on_rtcp_datagram(bytes, now)
                    }
                    InboundDatagram::Rtcp { .. } => continue,
                };
                match res {
                    Ok(acts) => {
                        closed = exec_actions(
                            peers,
                            acts,
                            &obs,
                            &mut ts_out,
                            &mut send_failures,
                        )
                        .await;
                    }
                    Err(err) => {
                        if let Some(count) = pkt_failures.record_at(Instant::now())
                            && tracing::enabled!(tracing::Level::DEBUG)
                        {
                            let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("rist.ingest_packet"));
                            tracing::debug!(
                                operation = "rist.ingest_packet",
                                session_id,
                                count,
                                code = report.code(),
                                error = %report,
                                "dropped invalid RIST ingest packet"
                            );
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                match engine.poll(Instant::now()) {
                    Ok(acts) => {
                        closed = exec_actions(
                            peers,
                            acts,
                            &obs,
                            &mut ts_out,
                            &mut send_failures,
                        )
                        .await;
                    }
                    Err(err) => {
                        if tracing::enabled!(tracing::Level::WARN) {
                            let report = DiagnosticReport::capture(&err);
                            tracing::warn!(operation = "rist.poll", session_id, code = report.code(), error = %report);
                        }
                        closed = true;
                    }
                }
            }
        }
    }
    obs.sync_engine_counters(engine.rexmit_packets, engine.repaired_packets);
    obs.close("ended");
    if let Err(err) = publication.close().await
        && tracing::enabled!(tracing::Level::DEBUG)
    {
        let report = DiagnosticReport::capture(&err);
        tracing::debug!(operation = "rist.publication_close", session_id, code = report.code(), error = %report);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_egress_session(
    rtp_or_gre: Arc<UdpSocket>,
    rtcp: Option<Arc<UdpSocket>>,
    config: RistServerConfig,
    stream_id: StreamIdentifier,
    center: StreamCenterHandle,
    playback: Playback,
    admission: AdmissionService,
    obs_hub: Option<ObservabilityHub>,
    registry: SharedRegistry,
    mut pending_guard: PendingGuard,
    _permit: OwnedSemaphorePermit,
    peer_rtp: SocketAddr,
    peer_rtcp: Option<SocketAddr>,
    from_rtcp: bool,
    now: Instant,
    cancel: CancellationToken,
) {
    let session_id = Uuid::now_v7().to_string();
    let meta = RequestMeta::new(AuthProtocol::Rist, Some(peer_rtp), Some(session_id.clone()));
    let auth = match authorize(
        &admission,
        meta,
        PlayIntent {
            stream: stream_id,
            options: PlaybackOptions::default(),
        },
        &AuthCredential::None,
    )
    .await
    {
        Ok(a) => a,
        Err(err) => {
            lock_registry(&registry).set_cooldown(peer_rtp, Instant::now());
            if tracing::enabled!(tracing::Level::WARN) {
                let report = DiagnosticReport::capture(&err);
                tracing::warn!(
                    operation = "rist.egress_auth_denied",
                    session_id,
                    code = report.code(),
                    error = %report,
                    "RIST egress authorization denied"
                );
            }
            return;
        }
    };
    let (_, intent, grant) = auth.into_parts();

    let (tx, mut rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
    {
        let mut reg = lock_registry(&registry);
        reg.pending.remove(&peer_rtp);
        pending_guard.active = false;
        let locked_rtcp = from_rtcp.then_some(peer_rtcp).flatten();
        if let Some(rtcp_addr) = locked_rtcp {
            reg.egress_rtcp.insert(rtcp_addr, peer_rtp);
        }
        reg.sessions
            .insert(peer_rtp, PeerSessionEntry { tx, locked_rtcp });
    }
    let _drop_guard = SessionDropGuard {
        registry: registry.clone(),
        peer_rtp,
    };

    let obs = RistSessionObs::register(
        obs_hub.as_ref(),
        &session_id,
        peer_rtp,
        &intent.stream,
        profile_label(config.profile),
        "play",
    );
    let (sender_ssrc, initial_seq, rtp_ts_offset, echo_nonce) = match (
        random_even_ssrc(),
        random_csprng::<2>(),
        random_csprng::<4>(),
        random_csprng::<8>(),
    ) {
        (Ok(ssrc), Ok(seq), Ok(ts), Ok(nonce)) => {
            (ssrc, u16::from_be_bytes(seq), u32::from_be_bytes(ts), nonce)
        }
        (Err(err), _, _, _) | (_, Err(err), _, _) | (_, _, Err(err), _) | (_, _, _, Err(err)) => {
            lock_registry(&registry).set_cooldown(peer_rtp, Instant::now());
            if tracing::enabled!(tracing::Level::ERROR) {
                let report = DiagnosticReport::capture(&err);
                tracing::error!(
                    operation = "rist.egress_rng",
                    session_id,
                    code = report.code(),
                    error = %report,
                    "failed to generate CSPRNG tokens for RIST egress session"
                );
            }
            obs.close("randomness_failed");
            return;
        }
    };
    let mut cfg = RistSessionConfig::new(config.profile, sender_ssrc);
    cfg.virt_dst_port = config.virt_dst_port;
    cfg.buffer_ms = config.buffer_ms;
    cfg.idle_timeout = config.idle_timeout;
    let mut engine = RistSessionEngine::new(cfg, initial_seq, now);
    let mut last_rtp_ts = rtp_ts_offset;
    let mut ts_out = Vec::new();
    let mut ts_buf = BytesMut::new();
    let mut send_failures = FailureCount::default();
    let mut confirmation_failures = FailureCount::default();
    let mut mux_failures = FailureCount::default();
    let mut pkt_failures = FailureCount::default();
    let peers = PeerSockets {
        rtp_or_gre: &rtp_or_gre,
        rtcp: rtcp.as_deref(),
        peer_rtp_or_gre: peer_rtp,
        peer_rtcp,
    };

    // Only the bound peer's periodic RR+SDES may trigger a bounded retry.
    // Neither a heartbeat nor a successful send authorizes media delivery.
    use rist_proto::engine::EchoProgress;

    let confirm_deadline = Instant::now() + HANDSHAKE_CONFIRM_TIMEOUT.min(config.idle_timeout);
    let mut pending = match engine.begin_echo_confirmation(echo_nonce, confirm_deadline) {
        Ok(c) => c,
        Err(err) => {
            lock_registry(&registry).set_cooldown(peer_rtp, Instant::now());
            if tracing::enabled!(tracing::Level::WARN) {
                let report = DiagnosticReport::capture(&err);
                tracing::warn!(
                    operation = "rist.egress_challenge",
                    session_id,
                    code = report.code(),
                    error = %report,
                    "failed to build RIST egress echo challenge"
                );
            }
            obs.close("challenge_failed");
            return;
        }
    };
    let confirmed = loop {
        let now = Instant::now();
        if now >= confirm_deadline {
            break false;
        }
        let action = pending.pending_challenge(now).cloned();
        let sending = action.is_some();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => { obs.close("cancelled"); return; }
            _ = grant.expired() => { obs.close("expired"); return; }
            _ = tokio::time::sleep_until(confirm_deadline.into()) => break false,
            closed = exec_actions(
                peers, action.into_iter().collect(), &obs, &mut ts_out, &mut send_failures,
            ), if sending => {
                if closed {
                    obs.close("send_failed");
                    return;
                }
                pending.on_attempt_finished(Instant::now());
            }
            msg = rx.recv(), if !sending => {
                let Some(dgram) = msg else { obs.close("disconnected"); return; };
                obs.record_rx();
                let (received_at, bytes) = match dgram {
                    InboundDatagram::RtpOrGre { now, bytes }
                        if config.profile == RistProfile::Main => (now, bytes),
                    InboundDatagram::Rtcp { now, bytes, from, report: None }
                        if config.profile == RistProfile::Simple && Some(from) == peer_rtcp =>
                        (now, bytes),
                    _ => continue,
                };
                match pending.on_datagram(bytes, received_at, Instant::now()) {
                    EchoProgress::Confirmed => break true,
                    EchoProgress::Expired => break false,
                    EchoProgress::Waiting => continue,
                    EchoProgress::Rejected => {}
                }
                if let Some(count) = confirmation_failures.record_at(Instant::now()) {
                    tracing::debug!(
                        operation = "rist.egress_confirm",
                        session_id,
                        count,
                        "rejected non-matching RIST egress handshake response"
                    );
                }
            }
        }
    };
    if !confirmed || Instant::now() >= confirm_deadline {
        lock_registry(&registry).set_cooldown(peer_rtp, Instant::now());
        tracing::debug!(
            operation = "rist.egress_unconfirmed",
            session_id,
            "dropped unconfirmed RIST egress peer before subscribing"
        );
        obs.close("unconfirmed");
        return;
    }

    let endpoint = EndpointInfo::new(Some(session_id.clone()), Some(peer_rtp));
    let subscribed = tokio::select! {
        biased;
        _ = cancel.cancelled() => { obs.close("cancelled"); return; }
        _ = grant.expired() => { obs.close("expired"); return; }
        subscribed = playback.subscribe(&center, PlayProtocol::RIST, intent, endpoint, grant.attributes.clone()) => subscribed,
    };
    let mut sub = match subscribed {
        Ok(s) => s,
        Err(err) => {
            lock_registry(&registry).set_cooldown(peer_rtp, Instant::now());
            if tracing::enabled!(tracing::Level::WARN) {
                let report = DiagnosticReport::capture(&err);
                tracing::warn!(
                    operation = "rist.subscribe",
                    session_id,
                    code = report.code(),
                    error = %report,
                    "failed to subscribe for RIST egress"
                );
            }
            obs.close("subscribe_failed");
            return;
        }
    };
    obs.bind_publication(sub.publication().id);
    let mut muxer = match MpegTsMuxer::new(MpegTsMuxConfig::default()) {
        Ok(m) => m,
        Err(err) => {
            if tracing::enabled!(tracing::Level::ERROR) {
                let report = DiagnosticReport::capture(&err)
                    .with_fallback(err.diagnostic_or("rist.mux_init"));
                tracing::error!(operation = "rist.mux_init", session_id, code = report.code(), error = %report);
            }
            if let Err(close_err) = sub.close().await
                && tracing::enabled!(tracing::Level::DEBUG)
            {
                let report = DiagnosticReport::capture(&close_err);
                tracing::debug!(operation = "rist.subscription_close", session_id, code = report.code(), error = %report);
            }
            obs.close("mux_failed");
            return;
        }
    };

    let mut closed = false;
    while !closed {
        obs.sync_engine_counters(engine.rexmit_packets, engine.repaired_packets);
        let deadline = tokio::time::Instant::from_std(engine.next_deadline(Instant::now()));
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = grant.expired() => break,
            frame_res = sub.recv() => {
                match frame_res {
                    Ok(Some(frame)) => {
                        if let Some(pts_ns) = frame_pts_ns(&frame) {
                            last_rtp_ts = rtp_timestamp_90khz(pts_ns, rtp_ts_offset);
                        }
                        ts_buf.clear();
                        if let Err(err) = muxer.push_frame(&frame, &mut ts_buf) {
                            if let Some(count) = mux_failures.record_at(Instant::now())
                                && tracing::enabled!(tracing::Level::DEBUG)
                            {
                                let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("rist.ts_mux"));
                                tracing::debug!(operation = "rist.ts_mux", session_id, count, code = report.code(), error = %report);
                            }
                            continue;
                        }
                        let now = Instant::now();
                        while !ts_buf.is_empty() {
                            let take = ts_buf.len().min(MAX_TS_CHUNK);
                            let chunk = ts_buf.split_to(take).freeze();
                            match engine.send_ts_payload(chunk, last_rtp_ts, now) {
                                Ok(acts) => {
                                    closed = exec_actions(
                                        peers,
                                        acts,
                                        &obs,
                                        &mut ts_out,
                                        &mut send_failures,
                                    )
                                    .await;
                                }
                                Err(err) => {
                                    if tracing::enabled!(tracing::Level::WARN) {
                                        let report = DiagnosticReport::capture(&err);
                                        tracing::warn!(operation = "rist.send_ts", session_id, code = report.code(), error = %report);
                                    }
                                    closed = true;
                                    break;
                                }
                            }
                        }
                    }
                    Ok(None) => closed = true,
                    Err(err) => {
                        if tracing::enabled!(tracing::Level::WARN) {
                            let report = DiagnosticReport::capture(&err);
                            tracing::warn!(operation = "rist.sub_recv", session_id, code = report.code(), error = %report);
                        }
                        closed = true;
                    }
                }
            }
            msg = rx.recv() => {
                let Some(dgram) = msg else { break; };
                obs.record_rx();
                let res = match dgram {
                    InboundDatagram::RtpOrGre { now, bytes } if config.profile == RistProfile::Main => {
                        engine.on_gre_datagram(bytes, now)
                    }
                    InboundDatagram::RtpOrGre { .. } => continue,
                    InboundDatagram::Rtcp { now, from, bytes, report: None }
                        if Some(from) == peer_rtcp => engine.on_rtcp_datagram(bytes, now),
                    InboundDatagram::Rtcp { .. } => continue,
                };
                match res {
                    Ok(acts) => {
                        closed = exec_actions(
                            peers,
                            acts,
                            &obs,
                            &mut ts_out,
                            &mut send_failures,
                        )
                        .await;
                    }
                    Err(err) => {
                        if let Some(count) = pkt_failures.record_at(Instant::now())
                            && tracing::enabled!(tracing::Level::DEBUG)
                        {
                            let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("rist.egress_packet"));
                            tracing::debug!(operation = "rist.egress_packet", session_id, count, code = report.code(), error = %report);
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                match engine.poll(Instant::now()) {
                    Ok(acts) => {
                        closed = exec_actions(
                            peers,
                            acts,
                            &obs,
                            &mut ts_out,
                            &mut send_failures,
                        )
                        .await;
                    }
                    Err(err) => {
                        if tracing::enabled!(tracing::Level::WARN) {
                            let report = DiagnosticReport::capture(&err);
                            tracing::warn!(operation = "rist.poll", session_id, code = report.code(), error = %report);
                        }
                        closed = true;
                    }
                }
            }
        }
        ts_out.clear();
    }
    obs.sync_engine_counters(engine.rexmit_packets, engine.repaired_packets);
    obs.close("ended");
    if let Err(err) = sub.close().await
        && tracing::enabled!(tracing::Level::DEBUG)
    {
        let report = DiagnosticReport::capture(&err);
        tracing::debug!(operation = "rist.subscription_close", session_id, code = report.code(), error = %report);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_first_packet_checks_the_vsf_protocol_and_subtype_before_admission() {
        for mode in [RistServerMode::Ingest, RistServerMode::Egress] {
            let accepts = |raw: &'static [u8]| {
                validate_first_packet(RistProfile::Main, mode, false, &Bytes::from_static(raw))
            };
            assert!(!accepts(&[0, 0x10, 0xcc, 0xe0, 0, 0, 0x80, 1, 1, 2, 3, 4]));
            assert!(!accepts(&[0, 0x10, 0xcc, 0xe0, 0, 0, 0x80, 2, 1, 2, 3, 4]));
            assert!(!accepts(&[
                0, 0x10, 0xcc, 0xe0, 0, 1, 0x80, 0, 2, 0, 0, 0, 0, 0, 0x25, 0x20
            ]));
            assert!(!accepts(&[0, 0x10, 0xcc, 0xe0, 0, 0, 0x80]));
            assert!(accepts(&[
                0, 0x10, 0xcc, 0xe0, 0, 0, 0x80, 0, 2, 0, 0, 0, 0, 0, 0x25, 0x20
            ]));
            assert!(accepts(&[0, 0, 0x88, 0xb5, 2, 0, 0, 0, 0, 0, 0x25, 0x20]));
            // RV=100 is compatible, RV=101 has an unknown packet format.
            assert!(accepts(&[
                0, 0x20, 0x88, 0xb5, 2, 0, 0, 0, 0, 0, 0x25, 0x20
            ]));
            assert!(!accepts(&[
                0, 0x28, 0x88, 0xb5, 2, 0, 0, 0, 0, 0, 0x25, 0x20
            ]));
            // A reduced-overhead MP2T packet can only start ingest.
            assert_eq!(
                accepts(&[
                    0, 0x10, 0xcc, 0xe0, 0, 0, 0, 0, 0x13, 0x88, 7, 0xb0, 0x80, 33, 0, 1, 0, 0, 0,
                    1, 0, 0, 0, 2, 0x47,
                ]),
                mode == RistServerMode::Ingest
            );
        }
    }
}
