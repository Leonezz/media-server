//! Multi-session RIST UDP listener (`Simple` dual-port RTP+RTCP or `Main` single-port GRE)
//! backed by `StreamCenter`, enforcing `max_sessions`, strict first-packet validation,
//! IP/port peer binding, unverified egress bounds, and per-session error containment.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsDemuxConfig, MpegTsStreamDemuxEngine, VideoRejection};
use observability::ObservabilityHub;
use rist_formats::GrePacket;
use rist_proto::{
    MainFirstPacket, RistAction, RistProfile, RistSessionConfig, RistSessionEngine,
    SimpleRtcpRoutes, SimpleSenderReport, rtp_timestamp_90khz, valid_initial_rtp_media,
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
use wire_codec::WireDecode;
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
            // librist waits for a GRE handshake before sending media.
            Some(MainFirstPacket::KeepAlive) => true,
            Some(MainFirstPacket::CompoundRtcp) => mode == RistServerMode::Egress,
            Some(MainFirstPacket::Media) => mode == RistServerMode::Ingest,
            None => false,
        },
        (RistProfile::Simple, false) => {
            if mode == RistServerMode::Egress {
                return false;
            }
            valid_initial_rtp_media(bytes)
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

// Match the engine's receive clock without running the session or sending
// replies before authorization. Valid GRE envelopes keep the tunnel alive
// even if their contents are unsupported (TR-06-2 §5.1).
fn ingest_activity(profile: RistProfile, bytes: &Bytes) -> bool {
    match profile {
        RistProfile::Simple => valid_initial_rtp_media(bytes),
        RistProfile::Main => GrePacket::decode_exact(bytes.clone()).is_ok(),
    }
}

/// A Simple receiver announces its destination pair on the control port.
/// An ingest sender's RTCP source is independent and is only identified
/// by SimpleRtcpRoutes after the media source has been accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PeerAddress {
    rtp: SocketAddr,
    rtcp: Option<SocketAddr>,
}

impl PeerAddress {
    fn from_datagram(profile: RistProfile, from: SocketAddr, is_rtcp: bool) -> Option<Self> {
        if is_rtcp {
            if profile != RistProfile::Simple {
                return None;
            }
            return Some(Self {
                rtp: rist_proto::simple_receiver_media(from)?,
                rtcp: Some(from),
            });
        }
        (from.port() != 0).then_some(Self {
            rtp: from,
            rtcp: None,
        })
    }
}

struct PeerQueue {
    tx: mpsc::Sender<InboundDatagram>,
    // Only while an ingest peer is awaiting admission or publication.
    pending_until: Option<Instant>,
}

impl PeerQueue {
    fn enqueue(
        &mut self,
        config: &RistServerConfig,
        datagram: InboundDatagram,
    ) -> Result<(), mpsc::error::TrySendError<()>> {
        let slot = self.tx.try_reserve()?;
        if let Some(until) = &mut self.pending_until
            && let InboundDatagram::RtpOrGre { now, bytes } = &datagram
            && *now < *until
            && ingest_activity(config.profile, bytes)
        {
            *until = *now + config.idle_timeout;
        }
        slot.send(datagram);
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Retry {
    AfterDelay,
    AfterSilence,
}

#[derive(Default)]
struct RistRegistry {
    routes: HashMap<SocketAddr, PeerQueue>,
    simple_ingest: SimpleRtcpRoutes,
    cooldowns: HashMap<SocketAddr, (Instant, Retry)>,
}

impl RistRegistry {
    fn in_cooldown(&mut self, peer: SocketAddr, now: Instant) -> bool {
        if let Some((until, retry)) = self.cooldowns.get_mut(&peer) {
            if now < *until {
                // A rejected receiver keeps sending RR/SDES. Challenging it
                // again would keep its read watchdog alive indefinitely.
                if matches!(retry, Retry::AfterSilence) {
                    *until = now + PEER_COOLDOWN;
                }
                return true;
            }
            self.cooldowns.remove(&peer);
        }
        false
    }

    fn set_cooldown(&mut self, peer: SocketAddr, now: Instant, retry: Retry) {
        if self.cooldowns.len() >= MAX_COOLDOWN_ENTRIES {
            self.cooldowns.retain(|_, (until, _)| now < *until);
        }
        if self.cooldowns.len() < MAX_COOLDOWN_ENTRIES {
            self.cooldowns.insert(peer, (now + PEER_COOLDOWN, retry));
        }
    }
}

type SharedRegistry = Arc<Mutex<RistRegistry>>;

fn lock_registry(reg: &SharedRegistry) -> std::sync::MutexGuard<'_, RistRegistry> {
    reg.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One route, queue and permit from validation through admission, handshake
/// and streaming. Registration only enables enqueueing, never delivery.
struct PeerRegistration {
    registry: SharedRegistry,
    peer: PeerAddress,
    generation: mpsc::WeakSender<InboundDatagram>,
    rx: mpsc::Receiver<InboundDatagram>,
    _permit: OwnedSemaphorePermit,
}

impl PeerRegistration {
    fn reserve(
        registry: &SharedRegistry,
        peer: PeerAddress,
        permit: OwnedSemaphorePermit,
        now: Instant,
        config: &RistServerConfig,
    ) -> Option<Self> {
        let mut reg = lock_registry(registry);
        if reg.routes.contains_key(&peer.rtp) || reg.in_cooldown(peer.rtp, now) {
            return None;
        }
        let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
        let generation = tx.downgrade();
        let pending_until =
            (config.mode == RistServerMode::Ingest).then(|| now + config.idle_timeout);
        reg.routes.insert(peer.rtp, PeerQueue { tx, pending_until });
        Some(Self {
            registry: registry.clone(),
            peer,
            generation,
            rx,
            _permit: permit,
        })
    }

    fn current<'a>(&self, reg: &'a mut RistRegistry) -> Option<&'a mut PeerQueue> {
        let tx = self.generation.upgrade()?;
        reg.routes
            .get_mut(&self.peer.rtp)
            .filter(|route| route.tx.same_channel(&tx))
    }

    async fn pending_idle(&self) {
        loop {
            // Arrivals can only move the deadline later. Recheck on the
            // old deadline, without waking the admission task on each packet.
            let deadline = self
                .current(&mut lock_registry(&self.registry))
                .and_then(|queue| queue.pending_until);
            let Some(until) = deadline.filter(|&until| Instant::now() < until) else {
                return;
            };
            tokio::time::sleep_until(until.into()).await;
        }
    }

    fn start_ingest(&self) -> Option<Instant> {
        self.current(&mut lock_registry(&self.registry))?
            .pending_until
            .take()
            .filter(|&until| Instant::now() < until)
    }

    fn cooldown(&self) {
        self.defer_retry(Retry::AfterDelay);
    }

    fn defer_retry(&self, retry: Retry) {
        let mut reg = lock_registry(&self.registry);
        if self.current(&mut reg).is_some() {
            reg.set_cooldown(self.peer.rtp, Instant::now(), retry);
        }
    }
}

impl Drop for PeerRegistration {
    fn drop(&mut self) {
        let mut reg = lock_registry(&self.registry);
        if self.current(&mut reg).is_some() {
            reg.simple_ingest.remove(self.peer.rtp);
            reg.routes.remove(&self.peer.rtp);
        }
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

            let (peer, report) = if is_rtcp && self.config.mode == RistServerMode::Ingest {
                let Some(sender) = SimpleSenderReport::parse(&raw) else {
                    continue;
                };
                let Some((rtp, report)) = lock_registry(&registry)
                    .simple_ingest
                    .route(from_addr, sender, now)
                else {
                    continue;
                };
                (PeerAddress { rtp, rtcp: None }, Some(report))
            } else {
                let Some(peer) =
                    PeerAddress::from_datagram(self.config.profile, from_addr, is_rtcp)
                else {
                    continue;
                };
                (peer, None)
            };
            // A pending publisher already owns its slot. Route its next
            // datagram before asking for another permit, even at capacity.
            {
                let mut reg = lock_registry(&registry);
                if let Some(queue) = reg.routes.get_mut(&peer.rtp) {
                    let sent = queue.enqueue(
                        &self.config,
                        if is_rtcp {
                            InboundDatagram::Rtcp {
                                now,
                                from: from_addr,
                                bytes: raw,
                                report,
                            }
                        } else {
                            InboundDatagram::RtpOrGre { now, bytes: raw }
                        },
                    );
                    drop(reg);
                    if let Err(mpsc::error::TrySendError::Full(_)) = sent
                        && let Some(count) = drop_failures.record_at(now)
                    {
                        tracing::debug!(
                            operation = "rist.session_queue_full",
                            count,
                            "dropped RIST packet due to full session channel"
                        );
                    }
                    continue;
                }
            }

            // Strictly validate first packet before allocating session or egress state.
            if !validate_first_packet(self.config.profile, self.config.mode, is_rtcp, &raw) {
                continue;
            }

            let Ok(permit) = session_sem.clone().try_acquire_owned() else {
                // A full listener must still observe reports from a cooling peer.
                if lock_registry(&registry).in_cooldown(peer.rtp, now) {
                    continue;
                }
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

            let Some(route) = PeerRegistration::reserve(&registry, peer, permit, now, &self.config)
            else {
                continue;
            };
            let rtp_or_gre = self.rtp_or_gre.clone();
            let rtcp = self.rtcp.clone();
            let config = self.config.clone();
            let stream_id = stream_id.clone();
            let center = self.center.clone();
            let playback = self.playback.clone();
            let admission = self.admission.clone();
            let obs_hub = self.obs_hub.clone();
            let cancel = cancel.clone();

            join_set.spawn(async move {
                match config.mode {
                    RistServerMode::Ingest => {
                        run_ingest_session(
                            rtp_or_gre, rtcp, config, stream_id, center, admission, obs_hub, route,
                            raw, now, cancel,
                        )
                        .await;
                    }
                    RistServerMode::Egress => {
                        run_egress_session(
                            rtp_or_gre, rtcp, config, stream_id, center, playback, admission,
                            obs_hub, route, now, cancel,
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
    mut route: PeerRegistration,
    first_bytes: Bytes,
    now: Instant,
    cancel: CancellationToken,
) {
    let peer_rtp = route.peer.rtp;
    let session_id = Uuid::now_v7().to_string();
    let meta = RequestMeta::new(AuthProtocol::Rist, Some(peer_rtp), Some(session_id.clone()));
    let authorized = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        _ = route.pending_idle() => return,
        result = authorize(
            &admission,
            meta,
            PublishIntent { stream: stream_id },
            &AuthCredential::None,
        ) => result,
    };
    let auth = match authorized {
        Ok(a) => a,
        Err(err) => {
            route.cooldown();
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
        _ = route.pending_idle() => return,
        published = center.publish(pub_req) => published,
    };
    let publication = match published {
        Ok(p) => p,
        Err(err) => {
            route.cooldown();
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

    let Some(queued_until) = route
        .start_ingest()
        .filter(|_| !cancel.is_cancelled() && !grant.is_expired())
    else {
        let _ = publication.close().await;
        return;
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
                peers.peer_rtcp = lock_registry(&route.registry).simple_ingest.on_media(
                    peer_rtp,
                    ssrc,
                    Instant::now(),
                );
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
        // Replay the FIFO with its original per-packet times. Until the
        // engine catches up, its receive clock trails the listener's.
        let idle = engine.idle_deadline().max(queued_until);
        if cancel.is_cancelled() || grant.is_expired() || Instant::now() >= idle {
            break;
        }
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
                if ingress.send(frame, idle).await.is_break() {
                    break 'ingest;
                }
            }
        }
        if closed {
            break;
        }
        obs.sync_engine_counters(engine.rexmit_packets, engine.repaired_packets);
        let deadline = if engine.idle_deadline() < queued_until {
            queued_until
        } else {
            engine.next_deadline(Instant::now())
        };
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = grant.expired() => break,
            msg = route.rx.recv() => {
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
                                peers.peer_rtcp = lock_registry(&route.registry).simple_ingest
                                    .on_media(peer_rtp, ssrc, Instant::now());
                            }
                            actions
                        }
                    },
                    InboundDatagram::Rtcp { now, from, bytes, report: Some(report) } => {
                        if !lock_registry(&route.registry).simple_ingest.accept(peer_rtp, from, report) {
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
            _ = tokio::time::sleep_until(deadline.into()) => {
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
    mut route: PeerRegistration,
    now: Instant,
    cancel: CancellationToken,
) {
    let peer_rtp = route.peer.rtp;
    let session_id = Uuid::now_v7().to_string();
    let meta = RequestMeta::new(AuthProtocol::Rist, Some(peer_rtp), Some(session_id.clone()));
    let authorized = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        result = authorize(
            &admission,
            meta,
            PlayIntent {
                stream: stream_id,
                options: PlaybackOptions::default(),
            },
            &AuthCredential::None,
        ) => result,
    };
    let auth = match authorized {
        Ok(a) => a,
        Err(err) => {
            route.cooldown();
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
            route.cooldown();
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
        peer_rtcp: route.peer.rtcp,
    };

    // Only the bound peer's periodic RR+SDES may trigger a bounded retry.
    // Neither a heartbeat nor a successful send authorizes media delivery.
    use rist_proto::engine::EchoProgress;

    let confirm_deadline = Instant::now() + HANDSHAKE_CONFIRM_TIMEOUT.min(config.idle_timeout);
    let mut pending = match engine.begin_echo_confirmation(echo_nonce, confirm_deadline) {
        Ok(c) => c,
        Err(err) => {
            route.cooldown();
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
            msg = route.rx.recv(), if !sending => {
                let Some(dgram) = msg else { obs.close("disconnected"); return; };
                obs.record_rx();
                let (received_at, bytes) = match dgram {
                    InboundDatagram::RtpOrGre { now, bytes }
                        if config.profile == RistProfile::Main => (now, bytes),
                    InboundDatagram::Rtcp { now, bytes, from, report: None }
                        if config.profile == RistProfile::Simple && Some(from) == route.peer.rtcp =>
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
        route.cooldown();
        tracing::debug!(
            operation = "rist.egress_unconfirmed",
            session_id,
            "dropped unconfirmed RIST egress peer before subscribing"
        );
        obs.close("unconfirmed");
        return;
    }

    let endpoint = EndpointInfo::new(Some(session_id.clone()), Some(peer_rtp));
    let wants_video = intent.options.tracks().video();
    let subscribed = tokio::select! {
        biased;
        _ = cancel.cancelled() => { obs.close("cancelled"); return; }
        _ = grant.expired() => { obs.close("expired"); return; }
        subscribed = playback.subscribe(&center, PlayProtocol::RIST, intent, endpoint, grant.attributes.clone()) => subscribed,
    };
    let mut sub = match subscribed {
        Ok(s) => s,
        Err(err) => {
            route.cooldown();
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
    let mut muxer = config.egress_mux.unwrap_or_default().muxer();
    if wants_video
        && let Some(codec) = sub.snapshot().for_layer(sub.selected_layer()).codec()
        && let Err(err) = muxer.check_video_assignment(codec)
    {
        if err.is_unmapped_av2() {
            route.defer_retry(Retry::AfterSilence);
        } else {
            // A fixed temporal plan may match again after the source switches codecs.
            route.cooldown();
        }
        if tracing::enabled!(tracing::Level::WARN) {
            let report =
                DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("rist.mux_init"));
            tracing::warn!(operation = "rist.mux_init", session_id, code = report.code(), error = %report);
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

    let mut close_reason = "ended";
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
                        ts_buf.clear();
                        if let Err(err) = muxer.push_frame(&frame, &mut ts_buf) {
                            let sample = mux_failures.record_at(Instant::now());
                            let rejection = muxer.video_rejection(&frame, &err);
                            observability::counter!(
                                "yams_mpegts_mux_failures_total", "protocol" => "rist",
                                "outcome" => if rejection.is_some() { "closed" } else { "skipped" }
                            ).increment(1);
                            if let Some(rejection) = rejection {
                                route.defer_retry(match rejection {
                                    VideoRejection::Transport => Retry::AfterSilence,
                                    VideoRejection::TemporalPlan => Retry::AfterDelay,
                                });
                                if tracing::enabled!(tracing::Level::WARN) {
                                    let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("rist.ts_mux"));
                                    tracing::warn!(operation = "rist.ts_mux", session_id, count = mux_failures.total(), code = report.code(), error = %report, "cannot deliver the selected MPEG-TS video track");
                                }
                                close_reason = "mux_failed";
                                break;
                            }
                            if let Some(count) = sample
                                && tracing::enabled!(tracing::Level::DEBUG)
                            {
                                let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("rist.ts_mux"));
                                tracing::debug!(operation = "rist.ts_mux", session_id, count, code = report.code(), error = %report);
                            }
                            continue;
                        }
                        if let Some(pts_ns) = frame_pts_ns(&frame) {
                            last_rtp_ts = rtp_timestamp_90khz(pts_ns, rtp_ts_offset);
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
            msg = route.rx.recv() => {
                let Some(dgram) = msg else { break; };
                obs.record_rx();
                let res = match dgram {
                    InboundDatagram::RtpOrGre { now, bytes } if config.profile == RistProfile::Main => {
                        engine.on_gre_datagram(bytes, now)
                    }
                    InboundDatagram::RtpOrGre { .. } => continue,
                    InboundDatagram::Rtcp { now, from, bytes, report: None }
                        if Some(from) == route.peer.rtcp => engine.on_rtcp_datagram(bytes, now),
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
    obs.close(close_reason);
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
    use std::net::{Ipv6Addr, SocketAddrV6};

    fn simple(port: u16, control: bool) -> Option<PeerAddress> {
        PeerAddress::from_datagram(RistProfile::Simple, ([127, 0, 0, 1], port).into(), control)
    }

    #[test]
    fn simple_receiver_announces_its_adjacent_media_port_but_sender_control_is_independent() {
        let registry = SharedRegistry::default();
        let slots = Arc::new(Semaphore::new(1));
        let peer = simple(5000, false).unwrap();
        let _owner = PeerRegistration::reserve(
            &registry,
            peer,
            slots.try_acquire_owned().unwrap(),
            Instant::now(),
            &RistServerConfig::default(),
        )
        .unwrap();
        let reg = lock_registry(&registry);
        let control = simple(5001, true).unwrap();
        assert_eq!(control.rtp, peer.rtp);
        assert_eq!(control.rtcp.unwrap().port(), 5001);
        assert!(peer.rtcp.is_none());
        assert!(reg.routes.contains_key(&control.rtp));
        for wrong in [
            simple(5000, true).unwrap(),
            simple(5002, true).unwrap(),
            PeerAddress::from_datagram(RistProfile::Simple, ([127, 0, 0, 2], 5001).into(), true)
                .unwrap(),
        ] {
            assert!(!reg.routes.contains_key(&wrong.rtp));
        }
        assert!(simple(0, true).is_none());
        assert!(simple(1, true).is_none());
        assert!(simple(u16::MAX, false).unwrap().rtcp.is_none());
        assert_eq!(simple(u16::MAX, true).unwrap().rtp.port(), u16::MAX - 1);
        let scoped =
            |port, scope| SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, port, 7, scope));
        let address = |port, scope, control| {
            PeerAddress::from_datagram(RistProfile::Simple, scoped(port, scope), control).unwrap()
        };
        assert_eq!(address(5001, 3, true).rtp, scoped(5000, 3));
        assert_eq!(address(5001, 3, true).rtcp, Some(scoped(5001, 3)));
        assert_ne!(address(5001, 3, true).rtp, address(5000, 4, false).rtp);
    }

    #[test]
    fn simple_bind_rejects_an_unrepresentable_control_port_before_opening_rtp() {
        for mode in [RistServerMode::Ingest, RistServerMode::Egress] {
            let config = RistServerConfig {
                mode,
                profile: RistProfile::Simple,
                port: u16::MAX,
                ..Default::default()
            };
            assert!(matches!(
                config.validate(),
                Err(RistServerError::InvalidConfig(_))
            ));
        }
    }

    #[test]
    fn only_primary_media_can_open_a_publisher_from_rtp() {
        use wire_codec::WireEncode;

        let primary = Bytes::from_static(&[
            0x80,
            rist_proto::MP2T_PAYLOAD_TYPE,
            0,
            1,
            0,
            0,
            0,
            0,
            1,
            2,
            3,
            4,
            0x47,
        ]);
        let mut repair = primary.to_vec();
        repair[11] |= 1;
        for (payload, accepted) in [
            (primary.slice(..12), false),
            (repair.into(), false),
            (primary, true),
        ] {
            let gre = GrePacket::reduced_overhead(5000, 1968, &payload)
                .encode_to_bytes()
                .unwrap();
            for (profile, bytes) in [(RistProfile::Simple, payload), (RistProfile::Main, gre)] {
                assert_eq!(
                    validate_first_packet(profile, RistServerMode::Ingest, false, &bytes),
                    accepted,
                    "{profile:?}"
                );
            }
        }
    }

    #[test]
    fn neither_bare_nor_tunnelled_rtcp_can_open_a_publisher() {
        use wire_codec::WireEncode;

        // Compound RR + SDES with a single CNAME.
        let control = Bytes::from_static(&[
            0x80, 201, 0, 1, 1, 2, 3, 4, 0x81, 202, 0, 3, 1, 2, 3, 4, 1, 4, b't', b'e', b's', b't',
            0, 0,
        ]);
        let valid = |profile, mode, rtcp| validate_first_packet(profile, mode, rtcp, &control);
        assert!(valid(RistProfile::Simple, RistServerMode::Egress, true));
        for rtcp in [true, false] {
            assert!(!valid(RistProfile::Simple, RistServerMode::Ingest, rtcp));
            assert!(!valid(RistProfile::Main, RistServerMode::Ingest, rtcp));
        }
        assert!(!valid(RistProfile::Simple, RistServerMode::Egress, false));
        let gre = GrePacket::reduced_overhead(5001, 1969, &control)
            .encode_to_bytes()
            .unwrap();
        let valid_gre = |mode| validate_first_packet(RistProfile::Main, mode, false, &gre);
        assert!(valid_gre(RistServerMode::Egress));
        assert!(!valid_gre(RistServerMode::Ingest));
        assert!(!ingest_activity(RistProfile::Simple, &control));
        assert!(ingest_activity(RistProfile::Main, &gre));

        let now = Instant::now();
        let mut routes = SimpleRtcpRoutes::default();
        let peer = simple(5000, false).unwrap().rtp;
        let sender: SocketAddr = ([127, 0, 0, 1], 6007).into();
        assert!(
            routes
                .route(sender, SimpleSenderReport::parse(&control).unwrap(), now)
                .is_none()
        );
        assert_eq!(routes.on_media(peer, 0x01020304, now), Some(sender));
    }

    #[test]
    fn admission_and_streaming_share_one_bounded_fifo_at_capacity() {
        use wire_codec::WireEncode;

        let config = RistServerConfig::default();
        let registry = SharedRegistry::default();
        let slots = Arc::new(Semaphore::new(1));
        let peer = PeerAddress::from_datagram(config.profile, ([127, 0, 0, 1], 5000).into(), false)
            .unwrap();
        let now = Instant::now();
        let mut owner = PeerRegistration::reserve(
            &registry,
            peer,
            slots.clone().try_acquire_owned().unwrap(),
            now,
            &config,
        )
        .unwrap();
        assert!(slots.clone().try_acquire_owned().is_err());
        let tx = lock_registry(&registry).routes[&peer.rtp].tx.clone();
        let time = |i: usize| now + Duration::from_micros(i as u64);
        let enqueue = |i: usize| {
            let bytes = GrePacket::keepalive(Bytes::copy_from_slice(&i.to_be_bytes()))
                .encode_to_bytes()
                .unwrap();
            lock_registry(&registry)
                .routes
                .get_mut(&peer.rtp)
                .unwrap()
                .enqueue(
                    &config,
                    InboundDatagram::RtpOrGre {
                        now: time(i),
                        bytes,
                    },
                )
        };
        for i in 0..SESSION_CHANNEL_CAPACITY {
            enqueue(i).unwrap();
        }
        assert!(matches!(
            enqueue(SESSION_CHANNEL_CAPACITY),
            Err(mpsc::error::TrySendError::Full(_))
        ));
        assert_eq!(
            owner.start_ingest(),
            Some(time(SESSION_CHANNEL_CAPACITY - 1) + config.idle_timeout)
        );
        for i in 0..=SESSION_CHANNEL_CAPACITY {
            let InboundDatagram::RtpOrGre {
                now: arrival,
                bytes,
            } = owner.rx.try_recv().unwrap()
            else {
                panic!("wrong datagram type");
            };
            assert_eq!(arrival, time(i));
            assert_eq!(
                GrePacket::decode_exact(bytes).unwrap().payload[..],
                i.to_be_bytes()
            );
            if i == 0 {
                enqueue(SESSION_CHANNEL_CAPACITY).unwrap();
            }
        }
        assert!(owner.rx.is_empty());
        drop(owner);
        assert!(tx.is_closed());
        assert_eq!(slots.available_permits(), 1);
    }

    #[test]
    fn invalid_or_late_input_cannot_revive_a_pending_ingest() {
        use wire_codec::WireEncode;

        let config = RistServerConfig::default();
        let now = Instant::now();
        let until = now + config.idle_timeout;
        let (tx, _rx) = mpsc::channel(2);
        let mut queue = PeerQueue {
            tx,
            pending_until: Some(until),
        };
        let probe = rist_formats::GrePacket::keepalive(Bytes::from_static(
            rist_formats::DEFAULT_KEEPALIVE_BODY,
        ))
        .encode_to_bytes()
        .unwrap();
        queue
            .enqueue(
                &config,
                InboundDatagram::RtpOrGre {
                    now: now + config.idle_timeout / 2,
                    bytes: Bytes::new(),
                },
            )
            .unwrap();
        // A new datagram at the expired deadline cannot revive the old route.
        queue
            .enqueue(
                &config,
                InboundDatagram::RtpOrGre {
                    now: until,
                    bytes: probe,
                },
            )
            .unwrap();
        assert_eq!(queue.pending_until, Some(until));
    }

    #[tokio::test]
    async fn cancellation_and_stale_cleanup_only_release_their_own_registration() {
        let registry = SharedRegistry::default();
        let slots = Arc::new(Semaphore::new(2));
        let peer = simple(5000, false).unwrap();
        let reserve = |now| {
            PeerRegistration::reserve(
                &registry,
                peer,
                slots.clone().try_acquire_owned().unwrap(),
                now,
                &RistServerConfig::default(),
            )
        };
        let now = Instant::now();
        let pending = reserve(now).unwrap();
        assert!(reserve(now).is_none());
        assert_eq!(slots.available_permits(), 1);
        let task = tokio::spawn(async move {
            let _pending = pending;
            std::future::pending::<()>().await
        });
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(lock_registry(&registry).routes.is_empty());
        assert_eq!(slots.available_permits(), 2);

        // Retire the old route while its task still holds a cleanup guard.
        let stale = reserve(now).unwrap();
        let retired = lock_registry(&registry)
            .routes
            .remove(&peer.rtp)
            .unwrap()
            .tx;
        let current = reserve(now).unwrap();
        let active = lock_registry(&registry).routes[&peer.rtp].tx.clone();
        assert!(!retired.same_channel(&active));
        assert!(stale.start_ingest().is_none());
        assert!(current.start_ingest().is_some());
        stale.cooldown();
        drop(stale);
        assert!(retired.is_closed());
        assert_eq!(slots.available_permits(), 1);
        assert!(active.same_channel(&lock_registry(&registry).routes[&peer.rtp].tx));
        assert!(lock_registry(&registry).cooldowns.is_empty());
        current.cooldown();
        drop(current);
        assert!(active.is_closed());
        let (until, _) = lock_registry(&registry).cooldowns[&peer.rtp];
        assert!(reserve(until - Duration::from_nanos(1)).is_none());
        drop(reserve(until).unwrap());
        assert_eq!(slots.available_permits(), 2);
    }

    #[test]
    fn receiver_reports_only_extend_cooldown_for_a_rejected_video_track() {
        let mut registry = RistRegistry::default();
        let peer = simple(5000, false).unwrap().rtp;
        let other = simple(5002, false).unwrap().rtp;
        let now = Instant::now();
        registry.set_cooldown(peer, now, Retry::AfterSilence);
        registry.set_cooldown(other, now, Retry::AfterDelay);
        let report = now + PEER_COOLDOWN / 2;
        assert!(registry.in_cooldown(peer, report));
        assert!(!registry.in_cooldown(simple(5004, false).unwrap().rtp, report));
        assert!(registry.in_cooldown(other, report));
        let first_deadline = now + PEER_COOLDOWN;
        assert!(!registry.in_cooldown(other, first_deadline));
        assert!(registry.in_cooldown(peer, first_deadline));
        assert!(!registry.in_cooldown(peer, first_deadline + PEER_COOLDOWN));
        assert!(registry.cooldowns.is_empty());
    }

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
