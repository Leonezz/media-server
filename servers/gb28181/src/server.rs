//! Async driver for [`sip_proto::Gb28181ServerEngine`] managing UDP/TCP SIP sockets,
//! media PS-RTP receivers (UDP, RFC 4571 `TcpPassive`, and `TcpActive`), observability probes,
//! typed control commands, and RAII cleanup.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use bytes::BytesMut;
use media_core::MediaFrame;
use mpegps_adapter::{MpegPsAdapterError, PsRtpDepacketizer, Rfc4571Framer};
use observability::ObservabilityHub;
use rtp_formats::packet::RtpTrivialPacket;
use server_utils::auth::{
    AdmissionService, AuthCredential, AuthProtocol, PublishIntent, RequestMeta, authorize,
};
use sip_formats::{
    CatalogItem, GbDeviceId, GbMediaTransport, GbPtzCommand, SipFrameStatus, SipKeepAlive,
    SipMessage, extract_sip_frame,
};
use sip_proto::{
    Gb28181ServerEngine, Gb28181ServerEngineConfig, Gb28181ServerEvent, OutboundSipMessage,
    RegisteredDevice,
};
use stream_center::{
    events::PublishRequest, stream_center::StreamCenterHandle, stream_source::PublishProtocol,
};
use stream_types::{EndpointInfo, PublicationId, StreamIdentifier};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{mpsc, oneshot, watch},
};
use tokio_util::sync::CancellationToken;
use wire_codec::{TextInspect, WireDecode};
use yams_diagnostics::{Diagnostic, FailureCount, log_failure, reason};

use crate::{
    config::Gb28181ServerConfig,
    errors::{Gb28181ServerError, Gb28181ServerResult},
};

const CONTROL_CHANNEL_CAPACITY: usize = 64;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_TCP_SIP_CONNECTIONS: usize = 128;
const TCP_SIP_READ_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const TCP_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MEDIA_READ_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MEDIA_EXIT_CHANNEL_CAPACITY: usize = 128;
const MAX_AUTO_INVITES_PER_CATALOG: usize = 16;

#[derive(Debug, Clone)]
pub struct LiveInviteInfo {
    pub call_id: String,
    pub stream_id: StreamIdentifier,
    pub ssrc: String,
    pub media_port: u16,
    pub transport: GbMediaTransport,
}

enum ControlCommand {
    ListDevices(oneshot::Sender<Vec<RegisteredDevice>>),
    QueryCatalog {
        device_id: GbDeviceId,
        reply: oneshot::Sender<Gb28181ServerResult<Vec<CatalogItem>>>,
    },
    InviteLive {
        device_id: GbDeviceId,
        channel_id: GbDeviceId,
        transport: Option<GbMediaTransport>,
        reply: oneshot::Sender<Gb28181ServerResult<LiveInviteInfo>>,
    },
    StopLive {
        call_id: String,
        reply: oneshot::Sender<Gb28181ServerResult<()>>,
    },
    SendPtz {
        device_id: GbDeviceId,
        channel_id: GbDeviceId,
        command: GbPtzCommand,
        reply: oneshot::Sender<Gb28181ServerResult<()>>,
    },
    NotifyBroadcast {
        device_id: GbDeviceId,
        source_id: GbDeviceId,
        target_id: GbDeviceId,
        reply: oneshot::Sender<Gb28181ServerResult<()>>,
    },
}

/// Bounded typed command handle for querying and controlling a running [`PreparedGb28181Server`].
#[derive(Clone)]
pub struct Gb28181ControlHandle {
    tx: mpsc::Sender<ControlCommand>,
}

impl Gb28181ControlHandle {
    async fn call<T>(
        &self,
        cmd: ControlCommand,
        rx: oneshot::Receiver<T>,
    ) -> Gb28181ServerResult<T> {
        tokio::time::timeout(COMMAND_TIMEOUT, self.tx.send(cmd))
            .await
            .map_err(|_| Gb28181ServerError::Timeout)?
            .map_err(|_| Gb28181ServerError::ControlClosed)?;
        tokio::time::timeout(COMMAND_TIMEOUT, rx)
            .await
            .map_err(|_| Gb28181ServerError::Timeout)?
            .map_err(|_| Gb28181ServerError::ControlClosed)
    }

    pub async fn list_devices(&self) -> Gb28181ServerResult<Vec<RegisteredDevice>> {
        let (reply, rx) = oneshot::channel();
        self.call(ControlCommand::ListDevices(reply), rx).await
    }

    pub async fn query_catalog(
        &self,
        device_id: GbDeviceId,
    ) -> Gb28181ServerResult<Vec<CatalogItem>> {
        let (reply, rx) = oneshot::channel();
        self.call(ControlCommand::QueryCatalog { device_id, reply }, rx)
            .await?
    }

    pub async fn invite_live(
        &self,
        device_id: GbDeviceId,
        channel_id: GbDeviceId,
        transport: Option<GbMediaTransport>,
    ) -> Gb28181ServerResult<LiveInviteInfo> {
        let (reply, rx) = oneshot::channel();
        self.call(
            ControlCommand::InviteLive {
                device_id,
                channel_id,
                transport,
                reply,
            },
            rx,
        )
        .await?
    }

    pub async fn stop_live(&self, call_id: String) -> Gb28181ServerResult<()> {
        let (reply, rx) = oneshot::channel();
        self.call(ControlCommand::StopLive { call_id, reply }, rx)
            .await?
    }

    pub async fn send_ptz(
        &self,
        device_id: GbDeviceId,
        channel_id: GbDeviceId,
        command: GbPtzCommand,
    ) -> Gb28181ServerResult<()> {
        let (reply, rx) = oneshot::channel();
        self.call(
            ControlCommand::SendPtz {
                device_id,
                channel_id,
                command,
                reply,
            },
            rx,
        )
        .await?
    }

    pub async fn notify_broadcast(
        &self,
        device_id: GbDeviceId,
        source_id: GbDeviceId,
        target_id: GbDeviceId,
    ) -> Gb28181ServerResult<()> {
        let (reply, rx) = oneshot::channel();
        self.call(
            ControlCommand::NotifyBroadcast {
                device_id,
                source_id,
                target_id,
                reply,
            },
            rx,
        )
        .await?
    }
}

pub struct Gb28181Server {
    cfg: Gb28181ServerConfig,
    center: StreamCenterHandle,
    auth: AdmissionService,
    obs: ObservabilityHub,
}

impl Gb28181Server {
    pub fn new(
        cfg: Gb28181ServerConfig,
        center: StreamCenterHandle,
        auth: AdmissionService,
    ) -> Self {
        Self {
            cfg,
            center,
            auth,
            obs: ObservabilityHub::noop(),
        }
    }

    pub fn with_observability(mut self, obs: ObservabilityHub) -> Self {
        self.obs = obs;
        self
    }

    pub async fn prepare(self) -> Gb28181ServerResult<PreparedGb28181Server> {
        self.cfg.validate()?;
        self.auth.check_listener(self.cfg.address)?;
        let (tcp_listener, udp_socket) = bind_sip_pair(self.cfg.address, self.cfg.sip_port).await?;
        let bound_addr = tcp_listener.local_addr()?;
        let (ctrl_tx, ctrl_rx) = mpsc::channel(CONTROL_CHANNEL_CAPACITY);
        Ok(PreparedGb28181Server {
            tcp_listener,
            runtime: SipRuntime {
                cfg: self.cfg,
                center: self.center,
                auth: self.auth,
                obs: self.obs,
                udp_socket: Arc::new(udp_socket),
                bound_addr,
                ctrl_tx,
                ctrl_rx,
            },
        })
    }
}

async fn bind_sip_pair(ip: IpAddr, port: u16) -> Gb28181ServerResult<(TcpListener, UdpSocket)> {
    if port != 0 {
        let addr = SocketAddr::new(ip, port);
        let tcp = TcpListener::bind(addr).await?;
        let udp = UdpSocket::bind(addr).await?;
        return Ok((tcp, udp));
    }
    for _ in 0..16 {
        let tcp = TcpListener::bind(SocketAddr::new(ip, 0)).await?;
        let chosen = tcp.local_addr()?.port();
        if let Ok(udp) = UdpSocket::bind(SocketAddr::new(ip, chosen)).await {
            return Ok((tcp, udp));
        }
    }
    Err(Gb28181ServerError::Io(std::io::Error::other(
        "failed to bind matching TCP and UDP SIP ephemeral ports",
    )))
}

#[derive(Debug, Clone)]
struct MediaEstablished {
    remote_ip: IpAddr,
    remote_port: u16,
    expected_ssrc: u32,
}

// A node lives exactly as long as the corresponding media receiver. Its
// key is the publication endpoint's Call-ID, not a mutable device route.
struct MediaNode {
    stream_id: String,
    publication_id: String,
    peer_addr: SocketAddr,
    transport: GbMediaTransport,
    // Inspection must never count as a receiver of the negotiated media route.
    established_ssrc: OnceLock<u32>,
}

#[derive(serde::Serialize)]
struct MediaSnapshot {
    stream_id: String,
    publication_id: String,
    peer_addr: SocketAddr,
    role: &'static str,
    transport: &'static str,
    established: bool,
    ssrc: Option<u32>,
}

impl observability::Introspectable for MediaNode {
    const KIND: &'static str = "gb28181_session";
    type Snapshot = MediaSnapshot;
    fn inspect(&self, _now: Instant) -> MediaSnapshot {
        let expected_ssrc = self.established_ssrc.get().copied();
        MediaSnapshot {
            stream_id: self.stream_id.clone(),
            publication_id: self.publication_id.clone(),
            peer_addr: self.peer_addr,
            role: "publish",
            transport: match self.transport {
                GbMediaTransport::Udp => "udp",
                GbMediaTransport::TcpActive => "tcp-active",
                GbMediaTransport::TcpPassive => "tcp-passive",
            },
            established: expected_ssrc.is_some(),
            ssrc: expected_ssrc.filter(|&s| s != 0),
        }
    }
}

type MediaSession = observability::NodeGuard<MediaNode>;

impl MediaNode {
    fn register(
        obs: &ObservabilityHub,
        call_id: &str,
        stream_id: &StreamIdentifier,
        publication_id: PublicationId,
        peer_addr: SocketAddr,
        transport: GbMediaTransport,
    ) -> Option<MediaSession> {
        obs.is_active().then(|| {
            obs.register_simple(
                call_id,
                MediaNode {
                    stream_id: stream_id.to_string(),
                    publication_id: publication_id.to_string(),
                    peer_addr,
                    transport,
                    established_ssrc: OnceLock::new(),
                },
            )
        })
    }
}

/// The worker must still be listening when the SIP driver commits the route.
fn establish_media(
    established_tx: &watch::Sender<Option<MediaEstablished>>,
    session: Option<&MediaSession>,
    media: MediaEstablished,
) {
    // Retransmitted answers must not reactivate or replace a committed route.
    let ssrc = media.expected_ssrc;
    if established_tx.borrow().is_some() || established_tx.send(Some(media)).is_err() {
        return;
    }
    if let Some(guard) = session {
        let _ = guard.established_ssrc.set(ssrc);
        guard.activate(
            "gb28181",
            "publish",
            "gb28181.closed",
            Some(&guard.stream_id),
        );
        observability::obs_event!(
            guard.events(),
            Info,
            "gb28181",
            "gb28181.dialog_established"
        );
    }
}

fn close_media_session(guard: MediaSession) {
    let reason = if guard.established_ssrc.get().is_some() {
        "media_ended"
    } else {
        "negotiation_failed"
    };
    guard.close_with(reason);
}

struct MediaTaskEntry {
    session: Option<MediaSession>,
    generation: u64,
    stream_id: StreamIdentifier,
    stop: CancellationToken,
    established_tx: watch::Sender<Option<MediaEstablished>>,
    handle: tokio::task::JoinHandle<()>,
}

/// The channel identifies a single accepted socket, including when an address is reused.
/// Weak identities on queued input never keep an abandoned writer alive.
#[derive(Clone)]
struct TcpIdentity {
    peer: SocketAddr,
    sender: mpsc::WeakSender<String>,
}

impl TcpIdentity {
    fn matches(&self, current: &mpsc::Sender<String>) -> bool {
        self.sender
            .upgrade()
            .is_some_and(|tx| tx.same_channel(current))
    }
}

struct TcpPeer {
    sender: mpsc::Sender<String>,
    stop: CancellationToken,
}

impl Drop for TcpPeer {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

enum TcpEvent {
    Opened(SocketAddr, TcpPeer),
    Message(TcpIdentity, Box<SipMessage>),
    Closed(TcpIdentity),
}

/// A dropped worker must not leave a routable registration behind, even at capacity.
struct TcpClose(Option<(mpsc::OwnedPermit<TcpEvent>, TcpIdentity)>);
impl Drop for TcpClose {
    fn drop(&mut self) {
        if let Some((permit, id)) = self.0.take() {
            permit.send(TcpEvent::Closed(id));
        }
    }
}

/// The SIP runtime is the only owner of both the routing table and registrations.
#[derive(Default)]
struct TcpPeerMap(HashMap<SocketAddr, TcpPeer>);

impl TcpPeerMap {
    fn current(&self, id: &TcpIdentity) -> bool {
        self.0
            .get(&id.peer)
            .is_some_and(|connection| id.matches(&connection.sender))
    }

    fn send(&self, peer: SocketAddr, raw: String) -> Gb28181ServerResult<()> {
        let conn = self.0.get(&peer).ok_or(Gb28181ServerError::ControlClosed)?;
        if conn.stop.is_cancelled() || conn.sender.try_send(raw).is_err() {
            conn.stop.cancel();
            return Err(Gb28181ServerError::ControlClosed);
        }
        Ok(())
    }

    fn close(&mut self, id: &TcpIdentity) -> bool {
        if !self.current(id) {
            return false;
        }
        self.0.remove(&id.peer);
        true
    }
}

type CatalogWaiterMap = HashMap<
    (GbDeviceId, u32),
    (
        Instant,
        oneshot::Sender<Gb28181ServerResult<Vec<CatalogItem>>>,
    ),
>;

// Dropping a reply would make a registration transition look like a stopped driver.
fn fail_catalog_queries(
    waiters: &mut CatalogWaiterMap,
    device_id: &GbDeviceId,
    error: fn() -> Gb28181ServerError,
) {
    for (_, (_, reply)) in waiters.extract_if(|(id, _), _| id == device_id) {
        let _ = reply.send(Err(error()));
    }
}

pub struct PreparedGb28181Server {
    tcp_listener: TcpListener,
    runtime: SipRuntime,
}

#[derive(Default)]
struct SipFailures {
    handle: FailureCount,
    catalog_query: FailureCount,
    catalog_limit: FailureCount,
    auto_invite: FailureCount,
}

struct SipRuntime {
    cfg: Gb28181ServerConfig,
    center: StreamCenterHandle,
    auth: AdmissionService,
    obs: ObservabilityHub,
    udp_socket: Arc<UdpSocket>,
    bound_addr: SocketAddr,
    ctrl_tx: mpsc::Sender<ControlCommand>,
    ctrl_rx: mpsc::Receiver<ControlCommand>,
}

impl PreparedGb28181Server {
    pub fn bound_sip_port(&self) -> u16 {
        self.runtime.bound_addr.port()
    }

    pub fn control_handle(&self) -> Gb28181ControlHandle {
        Gb28181ControlHandle {
            tx: self.runtime.ctrl_tx.clone(),
        }
    }

    pub async fn run_until(self, shutdown: CancellationToken) -> Gb28181ServerResult<()> {
        self.runtime.run(self.tcp_listener, shutdown).await
    }
}

impl SipRuntime {
    async fn run(
        mut self,
        listener: TcpListener,
        shutdown: CancellationToken,
    ) -> Gb28181ServerResult<()> {
        let media_ip = self.cfg.media_ip_for(self.bound_addr.ip());
        let mut engine_cfg = Gb28181ServerEngineConfig::new(
            self.cfg.server_id.clone(),
            self.cfg.domain.clone(),
            media_ip.to_string(),
            self.bound_addr.port(),
        );
        engine_cfg.realm = self.cfg.realm.clone();
        engine_cfg.shared_password = self.cfg.shared_password.clone();
        engine_cfg.digest_algorithm = self.cfg.digest_algorithm;
        engine_cfg.nonce_ttl = self.cfg.nonce_ttl;
        engine_cfg.keepalive_timeout = self.cfg.keepalive_timeout;
        engine_cfg.gb35114_verifier = self.cfg.gb35114_verifier.clone();

        let mut engine = Gb28181ServerEngine::new(engine_cfg);
        let mut tcp_peers = TcpPeerMap::default();
        // Reserve room for a terminal event per live connection, in addition to input.
        let (tcp_in_tx, mut tcp_in_rx) = mpsc::channel::<TcpEvent>(128 + MAX_TCP_SIP_CONNECTIONS);
        let slots = Arc::new(tokio::sync::Semaphore::new(MAX_TCP_SIP_CONNECTIONS));
        let tcp_stop = CancellationToken::new();
        let tcp =
            server_utils::tcp::serve_tcp(listener, tcp_stop.clone(), move |stream, peer, stop| {
                let incoming = tcp_in_tx.clone();
                let slot = slots.clone().try_acquire_owned();
                async move {
                    let Ok(_slot) = slot else {
                        return;
                    };
                    let Ok(closed) = incoming.clone().try_reserve_owned() else {
                        return;
                    };
                    let (sender, outgoing) = mpsc::channel(32);
                    let id = TcpIdentity {
                        peer,
                        sender: sender.downgrade(),
                    };
                    let conn = TcpPeer {
                        sender,
                        stop: stop.clone(),
                    };
                    if incoming.try_send(TcpEvent::Opened(peer, conn)).is_err() {
                        return;
                    }
                    let _closed = TcpClose(Some((closed, id.clone())));
                    tokio::select! {
                        _ = stop.cancelled() => {}
                        _ = run_tcp_sip_conn(stream, &id, incoming, outgoing) => {}
                    }
                }
            });
        tokio::pin!(tcp);
        let (media_exit_tx, mut media_exit_rx) =
            mpsc::channel::<(String, u64)>(MEDIA_EXIT_CHANNEL_CAPACITY);
        let mut media_tasks: HashMap<String, MediaTaskEntry> = HashMap::new();
        let mut stream_calls: HashMap<StreamIdentifier, String> = HashMap::new();
        let mut catalog_waiters: CatalogWaiterMap = HashMap::new();
        let mut next_generation = 1u64;
        let mut udp_parse_failures = FailureCount::default();
        let mut udp_recv_failures = FailureCount::default();
        let mut sip_failures = SipFailures::default();
        let mut sip_send_failures = FailureCount::default();

        let mut udp_buf = vec![0u8; 64 * 1024];
        let mut timeout_tick = tokio::time::interval(Duration::from_secs(1));
        timeout_tick.tick().await;
        let events_sink = self.obs.events();

        let tcp_result = loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break None,
                result = &mut tcp => break Some(result),
                Some((call_id, generation)) = media_exit_rx.recv() => {
                    if media_tasks.get(&call_id).is_some_and(|e| e.generation == generation) {
                        if let Ok(bye) = engine.stop_live_bye(&call_id) {
                            send_sip_logged(&self.udp_socket, &tcp_peers, &bye, &mut sip_send_failures).await;
                        }
                        stop_media_task(&call_id, &mut media_tasks, &mut stream_calls).await;
                    }
                }
                _ = timeout_tick.tick() => {
                    let now = Instant::now();
                    let expired = engine.poll_timeouts(now);
                    Self::settle_sip_events(
                        expired, &events_sink, &mut media_tasks, &mut stream_calls, &mut catalog_waiters,
                    ).await;
                    // Evict timed-out catalog waiters so entries cannot accumulate.
                    let timed_out_keys: Vec<(GbDeviceId, u32)> = catalog_waiters
                        .iter()
                        .filter(|(_, (deadline, _))| now >= *deadline)
                        .map(|(k, _)| k.clone())
                        .collect();
                    for key in timed_out_keys {
                        if let Some((_, waiter)) = catalog_waiters.remove(&key) {
                            let _ = waiter.send(Err(Gb28181ServerError::Timeout));
                        }
                    }
                    // Reap any finished media tasks even if the exit channel saturated.
                    let finished: Vec<String> = media_tasks
                        .iter()
                        .filter(|(_, entry)| entry.handle.is_finished())
                        .map(|(cid, _)| cid.clone())
                        .collect();
                    for call_id in finished {
                        if let Ok(bye) = engine.stop_live_bye(&call_id) {
                            send_sip_logged(&self.udp_socket, &tcp_peers, &bye, &mut sip_send_failures).await;
                        }
                        stop_media_task(&call_id, &mut media_tasks, &mut stream_calls).await;
                    }
                }
                udp = self.udp_socket.recv_from(&mut udp_buf) => {
                    match udp {
                        Ok((len, peer)) => {
                            match std::str::from_utf8(&udp_buf[..len]).map_err(|_| sip_formats::SipFormatError::InvalidUtf8)
                                .and_then(SipMessage::parse_text)
                            {
                                Ok(msg) => {
                                    self.process_sip(
                                        &mut engine,
                                        peer,
                                        "UDP",
                                        msg,
                                        media_ip,
                                        &tcp_peers,
                                        &mut media_tasks,
                                        &mut stream_calls,
                                        &mut catalog_waiters,
                                        &media_exit_tx,
                                        &mut next_generation,
                                        &mut sip_failures,
                                        &mut sip_send_failures,
                                        &shutdown,
                                    ).await;
                                }
                                Err(error) => {
                                    if let Some(count) = udp_parse_failures.record_at(Instant::now()) {
                                        log_failure!(
                                            DEBUG,
                                            "gb28181.udp.parse",
                                            &error,
                                            error.diagnostic_or("sip.parse"),
                                            "dropped malformed GB/T 28181 UDP SIP datagram",
                                            count = count
                                        );
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            if let Some(count) = udp_recv_failures.record_at(Instant::now()) {
                                log_failure!(WARN, "gb28181.udp.recv", &error, reason!("gb28181.udp_recv"), "UDP SIP recv failed", count = count);
                            }
                        }
                    }
                }
                Some(event) = tcp_in_rx.recv() => {
                    let ended = match event {
                        TcpEvent::Opened(peer, connection) => {
                            tcp_peers.0.insert(peer, connection).map(|_| peer)
                        }
                        TcpEvent::Closed(id) => tcp_peers.close(&id).then_some(id.peer),
                        TcpEvent::Message(identity, msg) => {
                            if !tcp_peers.current(&identity) { continue; }
                            let peer = identity.peer;
                            self.process_sip(
                                &mut engine,
                                peer,
                                "TCP",
                                *msg,
                                media_ip,
                                &tcp_peers,
                                &mut media_tasks,
                                &mut stream_calls,
                                &mut catalog_waiters,
                                &media_exit_tx,
                                &mut next_generation,
                                &mut sip_failures,
                                &mut sip_send_failures,
                                &shutdown,
                            ).await;
                            None
                        }
                    };
                    if let Some(peer) = ended {
                        Self::settle_sip_events(
                            engine.disconnect_tcp(peer), &events_sink, &mut media_tasks, &mut stream_calls, &mut catalog_waiters,
                        ).await;
                    }
                }
                Some(cmd) = self.ctrl_rx.recv() => {
                    self.handle_control(
                        cmd,
                        &mut engine,
                        media_ip,
                        &tcp_peers,
                        &mut media_tasks,
                        &mut stream_calls,
                        &mut catalog_waiters,
                        &media_exit_tx,
                        &mut next_generation,
                        &mut sip_send_failures,
                        &shutdown,
                    ).await;
                }
            }
        };

        // Shutdown: send BYE for active dialogs and await all media tasks to release Publications.
        let active_ids: Vec<String> = media_tasks.keys().cloned().collect();
        for call_id in active_ids {
            if let Ok(bye) = engine.stop_live_bye(&call_id) {
                send_sip_logged(&self.udp_socket, &tcp_peers, &bye, &mut sip_send_failures).await;
            }
            stop_media_task(&call_id, &mut media_tasks, &mut stream_calls).await;
        }
        tcp_stop.cancel();
        match tcp_result {
            Some(result) => result?,
            None => tcp.await?,
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_sip(
        &self,
        engine: &mut Gb28181ServerEngine,
        peer: SocketAddr,
        transport: &str,
        msg: SipMessage,
        media_ip: IpAddr,
        tcp_peers: &TcpPeerMap,
        media_tasks: &mut HashMap<String, MediaTaskEntry>,
        stream_calls: &mut HashMap<StreamIdentifier, String>,
        catalog_waiters: &mut CatalogWaiterMap,
        media_exit_tx: &mpsc::Sender<(String, u64)>,
        next_generation: &mut u64,
        sip_failures: &mut SipFailures,
        sip_send_failures: &mut FailureCount,
        shutdown: &CancellationToken,
    ) {
        let events_sink = self.obs.events();
        let events = match engine.handle_message(
            Instant::now(),
            std::time::SystemTime::now(),
            peer,
            transport,
            msg,
        ) {
            Ok(ev) => ev,
            Err(error) => {
                if let Some(count) = sip_failures.handle.record_at(Instant::now()) {
                    log_failure!(
                        WARN,
                        "gb28181.sip.handle",
                        &error,
                        error.diagnostic_or("sip.handle"),
                        "rejected GB/T 28181 SIP message",
                        count = count
                    );
                }
                return;
            }
        };
        for ev in events {
            match ev {
                Gb28181ServerEvent::Send(out) => {
                    send_sip_logged(&self.udp_socket, tcp_peers, &out, sip_send_failures).await;
                }
                Gb28181ServerEvent::DeviceRegistered { device_id, .. } => {
                    if events_sink.enabled() {
                        observability::obs_event!(
                            events_sink,
                            Info,
                            "gb28181",
                            "gb28181.device_registered"
                        );
                    }
                    if self.cfg.auto_invite_channels {
                        match engine.build_catalog_query(&device_id) {
                            Ok((_, query)) => {
                                send_sip_logged(
                                    &self.udp_socket,
                                    tcp_peers,
                                    &query,
                                    sip_send_failures,
                                )
                                .await;
                            }
                            Err(error) => {
                                if let Some(count) =
                                    sip_failures.catalog_query.record_at(Instant::now())
                                {
                                    log_failure!(
                                        WARN,
                                        "gb28181.catalog_query",
                                        &error,
                                        error.diagnostic_or("sip.catalog_query"),
                                        "failed to build catalog query",
                                        count = count
                                    );
                                }
                            }
                        }
                    }
                }
                Gb28181ServerEvent::CatalogUpdated {
                    device_id,
                    sn,
                    items,
                } => {
                    if let Some((_, waiter)) = catalog_waiters.remove(&(device_id.clone(), sn)) {
                        let _ = waiter.send(Ok(items.clone()));
                    }
                    if self.cfg.auto_invite_channels {
                        let mut invited = 0usize;
                        for item in items {
                            if invited >= MAX_AUTO_INVITES_PER_CATALOG {
                                if let Some(count) =
                                    sip_failures.catalog_limit.record_at(Instant::now())
                                {
                                    tracing::warn!(
                                                                       %device_id,
                                    count,
                                                                       limit = MAX_AUTO_INVITES_PER_CATALOG,
                                                                       "capped auto-invite channels for single catalog response"
                                                                   );
                                }
                                break;
                            }
                            if item.status.eq_ignore_ascii_case("ON")
                                && let Ok(ch_id) = GbDeviceId::try_new(&item.device_id)
                            {
                                let stream_name = format!("{device_id}_{ch_id}");
                                if let Ok(stream_id) =
                                    StreamIdentifier::new(self.cfg.app_name.clone(), stream_name)
                                    && stream_calls.contains_key(&stream_id)
                                {
                                    continue;
                                }
                                invited += 1;
                                if let Err(error) = self
                                    .launch_invite(
                                        engine,
                                        &device_id,
                                        &ch_id,
                                        self.cfg.preferred_media_transport,
                                        media_ip,
                                        tcp_peers,
                                        media_tasks,
                                        stream_calls,
                                        media_exit_tx,
                                        next_generation,
                                        sip_send_failures,
                                        shutdown,
                                    )
                                    .await
                                    && let Some(count) =
                                        sip_failures.auto_invite.record_at(Instant::now())
                                {
                                    log_failure!(
                                        WARN,
                                        "gb28181.auto_invite",
                                        &error,
                                        error.diagnostic_or("gb28181.auto_invite"),
                                        "GB/T 28181 auto-invite failed",
                                        count = count
                                    );
                                }
                            }
                        }
                    }
                }
                Gb28181ServerEvent::MediaDialogEstablished {
                    call_id,
                    ssrc,
                    remote_sdp,
                    ..
                } => {
                    if let Ok(remote_ip) = remote_sdp.connection_ip.parse::<IpAddr>()
                        && let Ok(expected_ssrc) = ssrc.parse::<u32>()
                        && let Some(entry) = media_tasks.get(&call_id)
                    {
                        establish_media(
                            &entry.established_tx,
                            entry.session.as_ref(),
                            MediaEstablished {
                                remote_ip,
                                remote_port: remote_sdp.media_port,
                                expected_ssrc,
                            },
                        );
                    }
                }
                ev @ (Gb28181ServerEvent::MediaDialogClosed { .. }
                | Gb28181ServerEvent::DeviceExpired { .. }
                | Gb28181ServerEvent::DeviceUnregistered { .. }) => {
                    Self::settle_sip_events(
                        [ev],
                        &events_sink,
                        media_tasks,
                        stream_calls,
                        catalog_waiters,
                    )
                    .await;
                }
                Gb28181ServerEvent::Keepalive { .. }
                | Gb28181ServerEvent::DeviceInfoUpdated { .. }
                | Gb28181ServerEvent::BroadcastAck { .. } => {}
            }
        }
    }

    // A BYE, timeout or TCP disconnect may end the same dialog or registration.
    // Release its resources and emit each transition in the engine's order.
    async fn settle_sip_events(
        events: impl IntoIterator<Item = Gb28181ServerEvent>,
        events_sink: &observability::EventSink,
        media_tasks: &mut HashMap<String, MediaTaskEntry>,
        stream_calls: &mut HashMap<StreamIdentifier, String>,
        catalog_waiters: &mut CatalogWaiterMap,
    ) {
        for event in events {
            match event {
                Gb28181ServerEvent::MediaDialogClosed { call_id, .. } => {
                    if let Some(guard) = media_tasks
                        .get(&call_id)
                        .and_then(|entry| entry.session.as_ref())
                    {
                        observability::obs_event!(
                            guard.events(),
                            Info,
                            "gb28181",
                            "gb28181.dialog_closed"
                        );
                    }
                    stop_media_task(&call_id, media_tasks, stream_calls).await;
                }
                Gb28181ServerEvent::DeviceExpired { device_id } => {
                    if events_sink.enabled() {
                        observability::obs_event!(
                            events_sink,
                            Info,
                            "gb28181",
                            "gb28181.device_expired"
                        );
                    }
                    fail_catalog_queries(catalog_waiters, &device_id, || {
                        Gb28181ServerError::DeviceExpired
                    });
                    tracing::info!(%device_id, "GB/T 28181 device registration expired");
                }
                Gb28181ServerEvent::DeviceUnregistered { device_id } => {
                    if events_sink.enabled() {
                        observability::obs_event!(
                            events_sink,
                            Info,
                            "gb28181",
                            "gb28181.device_unregistered"
                        );
                    }
                    fail_catalog_queries(catalog_waiters, &device_id, || {
                        Gb28181ServerError::DeviceUnregistered
                    });
                    tracing::info!(%device_id, "GB/T 28181 device unregistered");
                }
                _ => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_control(
        &self,
        cmd: ControlCommand,
        engine: &mut Gb28181ServerEngine,
        media_ip: IpAddr,
        tcp_peers: &TcpPeerMap,
        media_tasks: &mut HashMap<String, MediaTaskEntry>,
        stream_calls: &mut HashMap<StreamIdentifier, String>,
        catalog_waiters: &mut CatalogWaiterMap,
        media_exit_tx: &mpsc::Sender<(String, u64)>,
        next_generation: &mut u64,
        sip_send_failures: &mut FailureCount,
        shutdown: &CancellationToken,
    ) {
        match cmd {
            ControlCommand::ListDevices(reply) => {
                let _ = reply.send(engine.devices());
            }
            ControlCommand::QueryCatalog { device_id, reply } => {
                match engine.build_catalog_query(&device_id) {
                    Ok((sn, out)) => {
                        if let Err(err) = send_sip(&self.udp_socket, tcp_peers, &out).await {
                            let _ = reply.send(Err(err));
                        } else {
                            catalog_waiters
                                .insert((device_id, sn), (Instant::now() + COMMAND_TIMEOUT, reply));
                        }
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err.into()));
                    }
                }
            }
            ControlCommand::InviteLive {
                device_id,
                channel_id,
                transport,
                reply,
            } => {
                let res = self
                    .launch_invite(
                        engine,
                        &device_id,
                        &channel_id,
                        transport.unwrap_or(self.cfg.preferred_media_transport),
                        media_ip,
                        tcp_peers,
                        media_tasks,
                        stream_calls,
                        media_exit_tx,
                        next_generation,
                        sip_send_failures,
                        shutdown,
                    )
                    .await;
                let _ = reply.send(res);
            }
            ControlCommand::StopLive { call_id, reply } => {
                if let Ok(bye) = engine.stop_live_bye(&call_id) {
                    send_sip_logged(&self.udp_socket, tcp_peers, &bye, sip_send_failures).await;
                }
                stop_media_task(&call_id, media_tasks, stream_calls).await;
                let _ = reply.send(Ok(()));
            }
            ControlCommand::SendPtz {
                device_id,
                channel_id,
                command,
                reply,
            } => {
                let res = match engine.build_ptz_control(&device_id, &channel_id, command) {
                    Ok(out) => send_sip(&self.udp_socket, tcp_peers, &out).await,
                    Err(err) => Err(err.into()),
                };
                let _ = reply.send(res);
            }
            ControlCommand::NotifyBroadcast {
                device_id,
                source_id,
                target_id,
                reply,
            } => {
                let res = match engine.build_broadcast_notify(&device_id, &source_id, &target_id) {
                    Ok((_, out)) => send_sip(&self.udp_socket, tcp_peers, &out).await,
                    Err(err) => Err(err.into()),
                };
                let _ = reply.send(res);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn launch_invite(
        &self,
        engine: &mut Gb28181ServerEngine,
        device_id: &GbDeviceId,
        channel_id: &GbDeviceId,
        media_transport: GbMediaTransport,
        media_ip: IpAddr,
        tcp_peers: &TcpPeerMap,
        media_tasks: &mut HashMap<String, MediaTaskEntry>,
        stream_calls: &mut HashMap<StreamIdentifier, String>,
        media_exit_tx: &mpsc::Sender<(String, u64)>,
        next_generation: &mut u64,
        sip_send_failures: &mut FailureCount,
        shutdown: &CancellationToken,
    ) -> Gb28181ServerResult<LiveInviteInfo> {
        let dev = engine
            .device(device_id)
            .ok_or(sip_proto::SipProtoError::UnknownDevice)?
            .clone();
        let stream_name = format!("{device_id}_{channel_id}");
        let stream_id = StreamIdentifier::new(self.cfg.app_name.clone(), stream_name)?;
        let meta = RequestMeta::new(AuthProtocol::Gb28181, Some(dev.contact_addr), None);
        let intent = PublishIntent {
            stream: stream_id.clone(),
        };
        let auth_req = if let Some(ref cred) = self.cfg.publish_credential {
            authorize(&self.auth, meta, intent, cred).await?
        } else if dev.authenticated {
            self.auth.authorize_gb28181_publish(
                meta,
                intent,
                device_id.as_str(),
                Some(tokio::time::Instant::from_std(dev.expires_at)),
            )?
        } else {
            authorize(&self.auth, meta, intent, &AuthCredential::None).await?
        };
        let grant_expires_at = auth_req.grant().expires_at;

        // Replace any previous active generation for the same stream cleanly.
        if let Some(old_call_id) = stream_calls.remove(&stream_id) {
            if let Ok(bye) = engine.stop_live_bye(&old_call_id) {
                send_sip_logged(&self.udp_socket, tcp_peers, &bye, sip_send_failures).await;
            }
            stop_media_task(&old_call_id, media_tasks, stream_calls).await;
        }

        // Bind media socket on the server's configured interface IP before sending INVITE.
        let bind_ip = self.bound_addr.ip();
        let (media_port, receiver) = match media_transport {
            GbMediaTransport::Udp => {
                let sock = UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?;
                let port = sock.local_addr()?.port();
                (port, MediaReceiver::Udp(sock))
            }
            GbMediaTransport::TcpPassive => {
                let listener = TcpListener::bind(SocketAddr::new(bind_ip, 0)).await?;
                let port = listener.local_addr()?.port();
                (port, MediaReceiver::TcpPassive(listener))
            }
            GbMediaTransport::TcpActive => {
                // RFC 4145: port 9 discard placeholder when offering a=setup:active.
                (9, MediaReceiver::TcpActive)
            }
        };

        let (dialog, inv) = engine.start_live_invite(
            Instant::now(),
            device_id,
            channel_id,
            &media_ip.to_string(),
            media_port,
            media_transport,
        )?;
        let expected_ssrc = dialog.ssrc.parse::<u32>().unwrap_or(0);
        let mut pub_req = PublishRequest::new(PublishProtocol::Gb28181, stream_id.clone());
        pub_req.attributes = auth_req.grant().attributes.clone();
        pub_req.endpoint = EndpointInfo::new(Some(dialog.call_id.clone()), Some(dev.contact_addr));
        let publication = self.center.publish(pub_req).await?;

        let generation = *next_generation;
        *next_generation = next_generation.wrapping_add(1).max(1);
        let stop = shutdown.child_token();
        let stop_clone = stop.clone();
        let call_id_log = dialog.call_id.clone();
        let exit_tx = media_exit_tx.clone();
        let peer_ip = dev.contact_addr.ip();
        let (established_tx, established_rx) = watch::channel(None);
        let session = MediaNode::register(
            &self.obs,
            &dialog.call_id,
            &stream_id,
            publication.id(),
            dev.contact_addr,
            media_transport,
        );
        let handle = tokio::spawn(async move {
            run_media_receiver(
                receiver,
                peer_ip,
                expected_ssrc,
                established_rx,
                grant_expires_at,
                publication,
                call_id_log.clone(),
                stop_clone,
            )
            .await;
            let _ = exit_tx.try_send((call_id_log, generation));
        });

        media_tasks.insert(
            dialog.call_id.clone(),
            MediaTaskEntry {
                session,
                generation,
                stream_id: stream_id.clone(),
                stop,
                established_tx,
                handle,
            },
        );
        stream_calls.insert(stream_id.clone(), dialog.call_id.clone());
        if let Err(err) = send_sip(&self.udp_socket, tcp_peers, &inv).await {
            if let Ok(bye) = engine.stop_live_bye(&dialog.call_id) {
                let _ = send_sip(&self.udp_socket, tcp_peers, &bye).await;
            }
            stop_media_task(&dialog.call_id, media_tasks, stream_calls).await;
            return Err(err);
        }

        Ok(LiveInviteInfo {
            call_id: dialog.call_id,
            stream_id,
            ssrc: dialog.ssrc,
            media_port,
            transport: media_transport,
        })
    }
}

enum MediaReceiver {
    Udp(UdpSocket),
    TcpPassive(TcpListener),
    TcpActive,
}

#[allow(clippy::too_many_arguments)]
async fn run_media_receiver(
    receiver: MediaReceiver,
    expected_peer_ip: IpAddr,
    mut expected_ssrc: u32,
    mut established_rx: watch::Receiver<Option<MediaEstablished>>,
    grant_expires_at: Option<tokio::time::Instant>,
    publication: stream_center::events::Publication,
    call_id: String,
    stop: CancellationToken,
) {
    let mut ingest = PsIngest::new(&call_id);
    let mut peer_ip_filter = expected_peer_ip;
    let grant_sleep = async {
        match grant_expires_at {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(grant_sleep);

    match receiver {
        MediaReceiver::Udp(sock) => {
            let mut buf = vec![0u8; 64 * 1024];
            let mut established_done = false;
            loop {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    _ = &mut grant_sleep => {
                        tracing::info!(call_id = %call_id, "GB/T 28181 publish grant expired");
                        break;
                    }
                    res = established_rx.changed(), if !established_done => {
                        if res.is_err() {
                            established_done = true;
                        } else if let Some(info) = established_rx.borrow_and_update().clone() {
                            established_done = true;
                            peer_ip_filter = info.remote_ip;
                            if info.expected_ssrc != 0 {
                                expected_ssrc = info.expected_ssrc;
                            }
                        }
                    }
                    recv = tokio::time::timeout(MEDIA_READ_IDLE_TIMEOUT, sock.recv_from(&mut buf)) => match recv {
                        Ok(Ok((len, from))) => {
                            if from.ip() != peer_ip_filter {
                                continue;
                            }
                            if !forward_rtp_packet(&buf[..len], expected_ssrc, &mut ingest, &publication).await {
                                break;
                            }
                        }
                        Ok(Err(error)) => {
                            log_failure!(WARN, "gb28181.media.udp", &error, reason!("gb28181.media_udp"), "UDP PS-RTP recv failed", call_id = call_id.as_str());
                            break;
                        }
                        Err(_) => {
                            tracing::info!(call_id = %call_id, "GB/T 28181 UDP media read-idle timeout");
                            break;
                        }
                    }
                }
            }
        }
        MediaReceiver::TcpPassive(listener) => {
            let accept_deadline = tokio::time::Instant::now() + TCP_ACCEPT_TIMEOUT;
            let accepted = accept_tcp_passive_peer(
                &listener,
                accept_deadline,
                &mut peer_ip_filter,
                &mut expected_ssrc,
                &mut established_rx,
                &call_id,
                &stop,
                &mut grant_sleep,
            )
            .await;
            if let Some(stream) = accepted {
                // Wait for SIP 200 OK established signal (up to accept_deadline) so an early
                // TCP connect before 200 OK never misses an updated y= SSRC or remote IP.
                let mut peer_ok = true;
                if established_rx.borrow().is_none() {
                    let wait = tokio::select! {
                        biased;
                        _ = stop.cancelled() => None,
                        _ = &mut grant_sleep => None,
                        res = tokio::time::timeout_at(accept_deadline, established_rx.wait_for(Option::is_some)) => {
                            match res {
                                Ok(Ok(val)) => val.clone(),
                                _ => None,
                            }
                        }
                    };
                    if let Some(info) = wait {
                        peer_ip_filter = info.remote_ip;
                        if info.expected_ssrc != 0 {
                            expected_ssrc = info.expected_ssrc;
                        }
                        if stream.peer_addr().is_ok_and(|a| a.ip() != peer_ip_filter) {
                            tracing::warn!(call_id = %call_id, expected = %peer_ip_filter, "rejected early TCP media peer after SIP 200 OK IP mismatch");
                            peer_ok = false;
                        }
                    }
                }
                if peer_ok {
                    drive_tcp_media_stream(
                        stream,
                        expected_ssrc,
                        &mut ingest,
                        &publication,
                        &stop,
                        grant_sleep,
                    )
                    .await;
                }
            }
        }
        MediaReceiver::TcpActive => {
            let target = tokio::select! {
                biased;
                _ = stop.cancelled() => None,
                _ = &mut grant_sleep => None,
                res = tokio::time::timeout(TCP_CONNECT_TIMEOUT, established_rx.wait_for(Option::is_some)) => match res {
                    Ok(Ok(info)) => info.clone(),
                    _ => None,
                }
            };
            if let Some(info) = target
                && info.remote_ip == peer_ip_filter
                && info.remote_port > 0
            {
                if info.expected_ssrc != 0 {
                    expected_ssrc = info.expected_ssrc;
                }
                let addr = SocketAddr::new(info.remote_ip, info.remote_port);
                let connected = tokio::select! {
                    biased;
                    _ = stop.cancelled() => None,
                    _ = &mut grant_sleep => None,
                    res = tokio::time::timeout(TCP_CONNECT_TIMEOUT, TcpStream::connect(addr)) => match res {
                        Ok(Ok(stream)) => Some(stream),
                        Ok(Err(error)) => {
                            log_failure!(WARN, "gb28181.media.tcp_connect", &error, reason!("gb28181.media_tcp"), "TCP active media connect failed", call_id = call_id.as_str());
                            None
                        }
                        Err(_) => {
                            tracing::info!(call_id = %call_id, "GB/T 28181 TCP active connect timed out");
                            None
                        }
                    }
                };
                if let Some(stream) = connected {
                    drive_tcp_media_stream(
                        stream,
                        expected_ssrc,
                        &mut ingest,
                        &publication,
                        &stop,
                        grant_sleep,
                    )
                    .await;
                }
            }
        }
    }

    match ingest.depacketizer.flush_eof() {
        Ok(tail) => {
            for frame in tail {
                if publication.send(frame).await.is_err() {
                    break;
                }
            }
        }
        Err(error) => {
            log_failure!(
                DEBUG,
                "gb28181.media.eof",
                &error,
                error.diagnostic_or("gb28181.media_eof"),
                "Invalid final PS access unit",
                call_id = call_id.as_str()
            );
        }
    }
    if let Err(error) = publication.close().await {
        log_failure!(
            WARN,
            "gb28181.publication.close",
            &error,
            error.reason(),
            "failed closing GB/T 28181 publication",
            call_id = call_id.as_str()
        );
    }
}

#[allow(clippy::too_many_arguments)]
async fn accept_tcp_passive_peer(
    listener: &TcpListener,
    accept_deadline: tokio::time::Instant,
    peer_ip_filter: &mut IpAddr,
    expected_ssrc: &mut u32,
    established_rx: &mut watch::Receiver<Option<MediaEstablished>>,
    call_id: &str,
    stop: &CancellationToken,
    grant_sleep: &mut std::pin::Pin<&mut impl std::future::Future<Output = ()>>,
) -> Option<TcpStream> {
    let mut established_done = established_rx.borrow().is_some();
    loop {
        let got = tokio::select! {
            biased;
            _ = stop.cancelled() => None,
            _ = &mut *grant_sleep => None,
            res = established_rx.changed(), if !established_done => {
                if res.is_err() {
                    established_done = true;
                } else if let Some(info) = established_rx.borrow_and_update().clone() {
                    established_done = true;
                    *peer_ip_filter = info.remote_ip;
                    if info.expected_ssrc != 0 {
                        *expected_ssrc = info.expected_ssrc;
                    }
                }
                continue;
            }
            res = tokio::time::timeout_at(accept_deadline, listener.accept()) => match res {
                Ok(Ok((stream, addr))) => Some((stream, addr)),
                Ok(Err(error)) => {
                    log_failure!(WARN, "gb28181.media.tcp_accept", &error, reason!("gb28181.media_tcp"), "TCP passive media accept failed", call_id = call_id);
                    None
                }
                Err(_) => {
                    tracing::info!(call_id = %call_id, "GB/T 28181 TCP passive accept timed out");
                    None
                }
            }
        };
        let (stream, addr) = got?;
        if let Some(info) = established_rx.borrow_and_update().clone() {
            established_done = true;
            *peer_ip_filter = info.remote_ip;
            if info.expected_ssrc != 0 {
                *expected_ssrc = info.expected_ssrc;
            }
        }
        if addr.ip() != *peer_ip_filter {
            tracing::warn!(call_id = %call_id, %addr, expected = %*peer_ip_filter, "rejected TCP media peer IP mismatch");
            drop(stream);
            continue;
        }
        return Some(stream);
    }
}

async fn drive_tcp_media_stream(
    mut stream: TcpStream,
    expected_ssrc: u32,
    ingest: &mut PsIngest<'_>,
    publication: &stream_center::events::Publication,
    stop: &CancellationToken,
    mut grant_sleep: std::pin::Pin<&mut impl std::future::Future<Output = ()>>,
) {
    let call_id = ingest.call_id;
    let mut framer = Rfc4571Framer::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = &mut grant_sleep => {
                tracing::info!(call_id, "GB/T 28181 publish grant expired");
                break;
            }
            res = tokio::time::timeout(MEDIA_READ_IDLE_TIMEOUT, stream.read(&mut buf)) => match res {
                Ok(Ok(0)) => break,
                Ok(Ok(len)) => match framer.push(&buf[..len]) {
                    Ok(packets) => {
                        let mut keep = true;
                        for pkt in packets {
                            if !forward_rtp_packet(&pkt, expected_ssrc, ingest, publication).await {
                                keep = false;
                                break;
                            }
                        }
                        if !keep {
                            break;
                        }
                    }
                    Err(error) => {
                        log_failure!(WARN, "gb28181.media.tcp", &error, error.diagnostic_or("gb28181.rfc4571"), "invalid RFC 4571 stream", call_id = call_id);
                        break;
                    }
                },
                Ok(Err(error)) => {
                    log_failure!(WARN, "gb28181.media.tcp_read", &error, reason!("gb28181.media_tcp"), "TCP PS-RTP read failed", call_id = call_id);
                    break;
                }
                Err(_) => {
                    tracing::info!(call_id, "GB/T 28181 TCP media read-idle timeout");
                    break;
                }
            }
        }
    }
}

/// One per publication. UDP and both TCP modes share the same SSRC gate,
/// depacketizer and rate-limited diagnostics.
struct PsIngest<'a> {
    call_id: &'a str,
    depacketizer: PsRtpDepacketizer,
    failures: FailureCount,
}

impl<'a> PsIngest<'a> {
    fn new(call_id: &'a str) -> Self {
        Self {
            call_id,
            depacketizer: PsRtpDepacketizer::new(),
            failures: FailureCount::default(),
        }
    }

    fn receive(&mut self, raw: &[u8], expected_ssrc: u32) -> Vec<MediaFrame> {
        let mut frames = Vec::new();
        let result = RtpTrivialPacket::decode_exact(raw)
            .map_err(MpegPsAdapterError::from)
            .and_then(|packet| {
                if expected_ssrc != 0 && packet.header.ssrc != expected_ssrc {
                    return Ok(());
                }
                self.depacketizer.push_packet(&packet, &mut frames)
            });
        if let Err(error) = result
            && let Some(count) = self.failures.record()
        {
            log_failure!(
                DEBUG,
                "gb28181.media.packet",
                &error,
                error.diagnostic_or("gb28181.media_packet"),
                "Invalid PS-RTP packet",
                call_id = self.call_id,
                count = count
            );
        }
        // A later corrupt record does not undo prior configuration or media.
        frames
    }
}

async fn forward_rtp_packet(
    raw: &[u8],
    expected_ssrc: u32,
    ingest: &mut PsIngest<'_>,
    publication: &stream_center::events::Publication,
) -> bool {
    for frame in ingest.receive(raw, expected_ssrc) {
        if publication.send(frame).await.is_err() {
            return false;
        }
    }
    true
}

async fn stop_media_task(
    call_id: &str,
    media_tasks: &mut HashMap<String, MediaTaskEntry>,
    stream_calls: &mut HashMap<StreamIdentifier, String>,
) {
    let mut session = None;
    if let Some(entry) = media_tasks.remove(call_id) {
        session = entry.session;
        if stream_calls.get(&entry.stream_id).map(String::as_str) == Some(call_id) {
            stream_calls.remove(&entry.stream_id);
        }
        entry.stop.cancel();
        let _ = entry.handle.await;
    }
    if let Some(guard) = session {
        close_media_session(guard);
    }
}

async fn send_sip_logged(
    udp: &UdpSocket,
    tcp_peers: &TcpPeerMap,
    out: &OutboundSipMessage,
    failures: &mut FailureCount,
) {
    if let Err(error) = send_sip(udp, tcp_peers, out).await
        && let Some(count) = failures.record_at(Instant::now())
    {
        log_failure!(
            WARN,
            "gb28181.sip.send",
            &error,
            error.diagnostic_or("sip.send"),
            "failed sending GB/T 28181 SIP message",
            count = count
        );
    }
}

async fn send_sip(
    udp: &UdpSocket,
    tcp_peers: &TcpPeerMap,
    out: &OutboundSipMessage,
) -> Gb28181ServerResult<()> {
    let raw = out.message.try_to_wire_string()?;
    if out.transport.eq_ignore_ascii_case("TCP") {
        return tcp_peers.send(out.peer, raw);
    }
    udp.send_to(raw.as_bytes(), out.peer).await?;
    Ok(())
}

async fn run_tcp_sip_conn(
    mut stream: TcpStream,
    id: &TcpIdentity,
    in_tx: mpsc::Sender<TcpEvent>,
    mut out_rx: mpsc::Receiver<String>,
) {
    let mut deadline = tokio::time::Instant::now() + TCP_SIP_READ_IDLE_TIMEOUT;
    let mut read_buf = BytesMut::new();
    let mut scratch = [0u8; 8192];
    loop {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => break,
            outbound = out_rx.recv() => {
                let Some(outbound) = outbound else { break; };
                if !matches!(tokio::time::timeout_at(deadline, stream.write_all(outbound.as_bytes())).await, Ok(Ok(()))) {
                    break;
                }
            }
            res = stream.read(&mut scratch) => match res {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    deadline = tokio::time::Instant::now() + TCP_SIP_READ_IDLE_TIMEOUT;
                    read_buf.extend_from_slice(&scratch[..n]);
                    loop {
                        match extract_sip_frame(&read_buf) {
                            Ok(SipFrameStatus::NeedMoreData) => break,
                            Ok(SipFrameStatus::KeepAlive(signal)) => {
                                bytes::Buf::advance(&mut read_buf, signal.as_bytes().len());
                                if signal == SipKeepAlive::Ping && !matches!(
                                    tokio::time::timeout_at(deadline, stream.write_all(SipKeepAlive::Pong.as_bytes())).await,
                                    Ok(Ok(()))
                                ) {
                                    return;
                                }
                            }
                            Ok(SipFrameStatus::Frame { len }) => {
                                let frame = read_buf.split_to(len);
                                if let Ok(text) = std::str::from_utf8(&frame)
                                    && let Ok(msg) = SipMessage::parse_text(text)
                                    && !matches!(tokio::time::timeout_at(deadline, in_tx.send(TcpEvent::Message(id.clone(), Box::new(msg)))).await, Ok(Ok(())))
                                {
                                    return;
                                }
                            }
                            Err(_) => return,
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tcp_peer_tests {
    use super::*;

    #[tokio::test]
    async fn registration_end_releases_only_its_waiters_and_preserves_event_order() {
        let hub = ObservabilityHub::with_defaults();
        let expired = GbDeviceId::try_new("34020000001180000001").unwrap();
        let removed = GbDeviceId::try_new("34020000001180000002").unwrap();
        let active = GbDeviceId::try_new("34020000001180000003").unwrap();
        let (tx_expired, rx_expired) = oneshot::channel();
        let (tx_removed, rx_removed) = oneshot::channel();
        let (tx_active, mut rx_active) = oneshot::channel();
        let mut waiters = CatalogWaiterMap::from([
            ((expired.clone(), 1), (Instant::now(), tx_expired)),
            ((removed.clone(), 1), (Instant::now(), tx_removed)),
            ((active.clone(), 1), (Instant::now(), tx_active)),
        ]);
        SipRuntime::settle_sip_events(
            [
                Gb28181ServerEvent::DeviceUnregistered { device_id: removed },
                Gb28181ServerEvent::DeviceExpired { device_id: expired },
            ],
            &hub.events(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut waiters,
        )
        .await;
        assert_eq!(waiters.len(), 1);
        assert!(waiters.contains_key(&(active, 1)));
        let expired = rx_expired
            .await
            .expect("expiration must reply to the query")
            .unwrap_err();
        let removed = rx_removed
            .await
            .expect("unregistration must reply to the query")
            .unwrap_err();
        assert_eq!(
            expired.diagnostic().unwrap().code(),
            "gb28181.device_expired"
        );
        assert_eq!(
            removed.diagnostic().unwrap().code(),
            "gb28181.device_unregistered"
        );
        assert_eq!(
            rx_active.try_recv().unwrap_err(),
            oneshot::error::TryRecvError::Empty
        );
        let page = hub.read_events(&observability::EventQuery::default());
        let kinds: Vec<_> = page
            .events
            .iter()
            .map(|event| event.kind.as_str())
            .collect();
        assert_eq!(
            kinds,
            ["gb28181.device_unregistered", "gb28181.device_expired"]
        );
    }

    #[tokio::test]
    async fn losing_registration_finishes_all_queries_without_closing_control() {
        let (tx, mut commands) = mpsc::channel(2);
        let control = Gb28181ControlHandle { tx };
        let device = GbDeviceId::try_new("34020000001180000001").unwrap();
        let client = async {
            let (first, second) = tokio::join!(
                control.query_catalog(device.clone()),
                control.query_catalog(device.clone())
            );
            for result in [first, second] {
                assert!(matches!(
                    result,
                    Err(Gb28181ServerError::DeviceUnregistered)
                ));
            }
            assert!(control.list_devices().await.unwrap().is_empty());
        };
        let driver = async {
            let mut waiters = CatalogWaiterMap::new();
            for sn in [1, 2] {
                let Some(ControlCommand::QueryCatalog { device_id, reply }) = commands.recv().await
                else {
                    panic!("expected a catalog query");
                };
                waiters.insert((device_id, sn), (Instant::now() + COMMAND_TIMEOUT, reply));
            }
            SipRuntime::settle_sip_events(
                [Gb28181ServerEvent::DeviceUnregistered {
                    device_id: device.clone(),
                }],
                &observability::EventSink::default(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut waiters,
            )
            .await;
            assert!(waiters.is_empty());
            let Some(ControlCommand::ListDevices(reply)) = commands.recv().await else {
                panic!("control should still accept commands");
            };
            reply.send(Vec::new()).unwrap();
        };
        tokio::join!(client, driver);
    }

    #[tokio::test]
    async fn tcp_sip_answers_split_ping_and_delivers_only_the_following_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (stream, peer) = listener.accept().await.unwrap();
        let (in_tx, mut messages) = mpsc::channel(2);
        let (out_tx, out_rx) = mpsc::channel(1);
        let id = TcpIdentity {
            peer,
            sender: out_tx.downgrade(),
        };
        let driver = tokio::spawn(async move {
            run_tcp_sip_conn(stream, &id, in_tx, out_rx).await;
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            client.write_all(b"\r\n").await.unwrap();
            client.write_all(b"\r\nOPTIONS sip:a@127.0.0.1 SIP/2.0\r\nCall-ID: c1\r\nContent-Length: 0\r\n\r\n").await.unwrap();
            let mut pong = [0; 2];
            client.read_exact(&mut pong).await.unwrap();
            assert_eq!(&pong, b"\r\n");
            let TcpEvent::Message(from, msg) = messages.recv().await.unwrap() else { panic!("expected SIP message") };
            assert!(from.matches(&out_tx));
            assert_eq!(from.peer, peer);
            assert_eq!(msg.header("Call-ID"), Some("c1"));
            assert!(messages.try_recv().is_err());
            drop(out_tx);
            driver.await.unwrap();
        }).await.unwrap();
    }

    #[test]
    fn late_tcp_cleanup_and_queued_input_cannot_replace_a_new_socket() {
        let mut peers = TcpPeerMap::default();
        let peer = "127.0.0.1:5060".parse().unwrap();
        let mut register = || {
            let (sender, rx) = mpsc::channel(2);
            let id = TcpIdentity {
                peer,
                sender: sender.downgrade(),
            };
            let stop = CancellationToken::new();
            peers.0.insert(
                peer,
                TcpPeer {
                    sender,
                    stop: stop.clone(),
                },
            );
            (id, rx, stop)
        };
        let (old, old_rx, old_stop) = register();
        let (current, mut rx, _stop) = register();
        assert!(!peers.close(&old));
        assert!(old_rx.is_closed());
        assert!(old_stop.is_cancelled());
        assert!(peers.current(&current));
        peers.send(peer, "current".into()).unwrap();
        assert_eq!(rx.try_recv().unwrap(), "current");
        assert!(peers.close(&current));
        assert!(peers.send(peer, "closed".into()).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_rtp_keeps_the_audio_prefix_and_counts_only_accepted_packet_errors() {
        use mpegps_adapter::PsRtpPacketizer;
        use wire_codec::WireEncode;

        // Two PES records. The second ADTS frame has no payload.
        let records = bytes::Bytes::from_static(&[
            0, 0, 1, 0xc0, 0, 11, 0x80, 0, 0, 0xff, 0xf1, 0x4c, 0x80, 1, 0x1f, 0xfc, 0x21, 0, 0, 1,
            0xc0, 0, 10, 0x80, 0, 0, 0xff, 0xf1, 0x4c, 0x80, 0, 0xff, 0xfc,
        ]);
        let mut packetizer = PsRtpPacketizer::try_new(96, 42, 0, 1200).unwrap();
        let packet = packetizer.packetize(&records, 0).unwrap()[0]
            .encode_to_bytes()
            .unwrap();
        let mut ingest = PsIngest::new("prefix-test");
        assert!(ingest.receive(&packet, 41).is_empty());
        assert_eq!(ingest.failures.total(), 0);
        assert!(matches!(ingest.receive(&packet, 42).as_slice(),
            [MediaFrame::AudioConfig { .. }, MediaFrame::Audio { payload, .. }]
            if payload.as_ref() == [0x21]));
        assert_eq!(ingest.failures.total(), 1);
        assert!(ingest.receive(&[], 42).is_empty());
        assert_eq!(ingest.failures.total(), 2);
    }

    #[test]
    fn malformed_ps_syntax_counts_once_and_drops_unaligned_pes() {
        use mpegps_adapter::PsRtpPacketizer;
        use wire_codec::WireEncode;

        let mut packetizer = PsRtpPacketizer::try_new(96, 42, 0, 1200).unwrap();
        let mut ingest = PsIngest::new("damaged-ps");
        for bytes in [
            &[0, 0, 1, 0xe0, 0, 0][..],
            &[
                0, 0, 1, 0xc0, 0, 11, 0x80, 0, 0, 0xff, 0xf1, 0x4c, 0x80, 1, 0x1f, 0xfc, 0x21,
            ],
        ] {
            let data = bytes::Bytes::copy_from_slice(bytes);
            let raw = packetizer.packetize(&data, 0).unwrap()[0]
                .encode_to_bytes()
                .unwrap();
            assert!(ingest.receive(&raw, 42).is_empty());
            assert_eq!(ingest.failures.total(), 1);
        }
    }

    #[tokio::test]
    async fn tcp_passive_rejects_unauthorized_peer_and_waits_for_established_ssrc() {
        let listener = TcpListener::bind((IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (est_tx, mut est_rx) = watch::channel(None);
        let stop = CancellationToken::new();
        let mut peer_ip = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 10));
        let mut expected_ssrc = 111u32;
        let grant_sleep = std::future::pending::<()>();
        tokio::pin!(grant_sleep);

        let connector = tokio::spawn(async move {
            // First connect from loopback while peer_ip_filter is 192.0.2.10 -> must be dropped,
            // NOT abort accept loop before timeout.
            let unauthorized = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(unauthorized);

            // SIP 200 OK arrives updating remote_ip to loopback and y= SSRC to 222.
            est_tx
                .send(Some(MediaEstablished {
                    remote_ip: IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                    remote_port: 40000,
                    expected_ssrc: 222,
                }))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap()
        });

        let stream = accept_tcp_passive_peer(
            &listener,
            tokio::time::Instant::now() + Duration::from_secs(3),
            &mut peer_ip,
            &mut expected_ssrc,
            &mut est_rx,
            "call-passive-test",
            &stop,
            &mut grant_sleep,
        )
        .await
        .expect("accept must survive unauthorized peer and accept authorized peer");
        assert_eq!(peer_ip, IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        assert_eq!(expected_ssrc, 222);
        drop(stream);
        let _ = connector.await.unwrap();
    }
}

#[cfg(test)]
mod media_observation_tests {
    use super::*;

    fn offer(hub: &ObservabilityHub) -> Option<MediaSession> {
        MediaNode::register(
            hub,
            "invite",
            &StreamIdentifier::new("gb".to_owned(), "camera".to_owned()).unwrap(),
            PublicationId::default(),
            "127.0.0.1:5060".parse().unwrap(),
            GbMediaTransport::Udp,
        )
    }

    fn answer(expected_ssrc: u32) -> MediaEstablished {
        MediaEstablished {
            remote_ip: std::net::Ipv4Addr::LOCALHOST.into(),
            remote_port: 6000,
            expected_ssrc,
        }
    }

    #[test]
    fn rejected_or_abandoned_invite_never_counts_as_an_active_session() {
        for receiver_exited in [false, true] {
            let hub = ObservabilityHub::with_defaults();
            let session = offer(&hub);
            let (tx, rx) = watch::channel(None);
            let pending = hub
                .get_node(Some("gb28181_session"), "invite", false)
                .unwrap();
            assert_eq!(pending.snapshot["established"], false);
            assert!(pending.recent_events.is_empty());
            if receiver_exited {
                drop(rx);
                establish_media(&tx, session.as_ref(), answer(123));
            }
            if let Some(guard) = session {
                close_media_session(guard);
            }
            let archived = hub.get_instance(&pending.meta.instance_id).unwrap();
            assert_eq!(archived.snapshot["established"], false);
            assert!(matches!(
                archived.lifecycle,
                observability::NodeLifecycle::Closed { reason, .. } if reason == "negotiation_failed"
            ));
            // A session terminal event is armed only by NodeGuard::activate.
            assert!(archived.recent_events.is_empty());
        }
    }

    #[test]
    fn only_the_first_delivered_answer_commits_the_media_route_and_activation() {
        for hub in [ObservabilityHub::with_defaults(), ObservabilityHub::noop()] {
            let session = offer(&hub);
            let (tx, rx) = watch::channel(None);
            establish_media(&tx, session.as_ref(), answer(123));
            establish_media(&tx, session.as_ref(), answer(456));
            assert_eq!(rx.borrow().as_ref().unwrap().expected_ssrc, 123);
            drop(rx);
            if let Some(guard) = session {
                close_media_session(guard);
            }
            if hub.is_active() {
                let archived = hub
                    .get_node(Some("gb28181_session"), "invite", true)
                    .unwrap();
                assert_eq!(archived.snapshot["established"], true);
                assert_eq!(archived.snapshot["ssrc"], 123);
                assert!(matches!(
                    archived.lifecycle,
                    observability::NodeLifecycle::Closed { reason, .. } if reason == "media_ended"
                ));
                assert_eq!(
                    archived
                        .recent_events
                        .iter()
                        .map(|e| e.kind.as_str())
                        .collect::<Vec<_>>(),
                    ["gb28181.dialog_established", "gb28181.closed"]
                );
            }
        }
    }
}
