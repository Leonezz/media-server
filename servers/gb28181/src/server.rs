//! Async driver for [`sip_proto::Gb28181ServerEngine`] managing UDP/TCP SIP sockets,
//! media PS-RTP receivers (UDP, RFC 4571 `TcpPassive`, and `TcpActive`), observability probes,
//! typed control commands, and RAII cleanup.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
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
    CatalogItem, GbDeviceId, GbMediaTransport, GbPtzCommand, SipFrameStatus, SipMessage,
    extract_sip_frame,
};
use sip_proto::{
    Gb28181ServerEngine, Gb28181ServerEngineConfig, Gb28181ServerEvent, OutboundSipMessage,
    RegisteredDevice,
};
use stream_center::{
    events::PublishRequest, stream_center::StreamCenterHandle, stream_source::PublishProtocol,
};
use stream_types::{EndpointInfo, StreamIdentifier};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{Mutex, mpsc, oneshot},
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
            cfg: self.cfg,
            center: self.center,
            auth: self.auth,
            obs: self.obs,
            tcp_listener,
            udp_socket: Arc::new(udp_socket),
            bound_addr,
            ctrl_tx,
            ctrl_rx,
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

#[derive(Debug)]
struct MediaEstablished {
    remote_addr: SocketAddr,
    expected_ssrc: u32,
}

struct MediaTaskEntry {
    generation: u64,
    stream_id: StreamIdentifier,
    stop: CancellationToken,
    established_tx: Option<oneshot::Sender<MediaEstablished>>,
    handle: tokio::task::JoinHandle<()>,
}

type TcpPeerMap = Arc<Mutex<HashMap<SocketAddr, mpsc::Sender<String>>>>;
type CatalogWaiterMap = HashMap<
    (GbDeviceId, u32),
    (
        Instant,
        oneshot::Sender<Gb28181ServerResult<Vec<CatalogItem>>>,
    ),
>;

pub struct PreparedGb28181Server {
    cfg: Gb28181ServerConfig,
    center: StreamCenterHandle,
    auth: AdmissionService,
    obs: ObservabilityHub,
    tcp_listener: TcpListener,
    udp_socket: Arc<UdpSocket>,
    bound_addr: SocketAddr,
    ctrl_tx: mpsc::Sender<ControlCommand>,
    ctrl_rx: mpsc::Receiver<ControlCommand>,
}

impl PreparedGb28181Server {
    pub fn bound_sip_port(&self) -> u16 {
        self.bound_addr.port()
    }

    pub fn control_handle(&self) -> Gb28181ControlHandle {
        Gb28181ControlHandle {
            tx: self.ctrl_tx.clone(),
        }
    }

    pub async fn run_until(mut self, shutdown: CancellationToken) -> Gb28181ServerResult<()> {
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
        let tcp_peers: TcpPeerMap = Arc::new(Mutex::new(HashMap::new()));
        let (tcp_in_tx, mut tcp_in_rx) = mpsc::channel::<(SocketAddr, SipMessage)>(128);
        let (media_exit_tx, mut media_exit_rx) =
            mpsc::channel::<(String, u64)>(MEDIA_EXIT_CHANNEL_CAPACITY);
        let mut media_tasks: HashMap<String, MediaTaskEntry> = HashMap::new();
        let mut stream_calls: HashMap<StreamIdentifier, String> = HashMap::new();
        let mut catalog_waiters: CatalogWaiterMap = HashMap::new();
        let mut next_generation = 1u64;
        let mut udp_parse_failures = FailureCount::default();
        let mut sip_handle_failures = FailureCount::default();
        let mut sip_send_failures = FailureCount::default();

        let mut udp_buf = vec![0u8; 64 * 1024];
        let mut timeout_tick = tokio::time::interval(Duration::from_secs(1));
        timeout_tick.tick().await;
        let events_sink = self.obs.events();

        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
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
                    for ev in expired {
                        match ev {
                            Gb28181ServerEvent::MediaDialogClosed { call_id, .. } => {
                                stop_media_task(&call_id, &mut media_tasks, &mut stream_calls).await;
                            }
                            Gb28181ServerEvent::DeviceExpired { device_id } => {
                                if events_sink.enabled() {
                                    observability::obs_event!(events_sink, Info, "gb28181", "gb28181.device_expired");
                                }
                                tracing::info!(%device_id, "GB/T 28181 device registration expired");
                            }
                            _ => {}
                        }
                    }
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
                accept = self.tcp_listener.accept() => {
                    match accept {
                        Ok((stream, peer)) => {
                            let mut peers = tcp_peers.lock().await;
                            if peers.len() >= MAX_TCP_SIP_CONNECTIONS {
                                tracing::warn!(%peer, limit = MAX_TCP_SIP_CONNECTIONS, "dropped TCP SIP connection at limit");
                                drop(stream);
                            } else {
                                let (out_tx, out_rx) = mpsc::channel::<String>(32);
                                peers.insert(peer, out_tx);
                                drop(peers);
                                let in_tx = tcp_in_tx.clone();
                                let peers = Arc::clone(&tcp_peers);
                                let stop = shutdown.child_token();
                                tokio::spawn(async move {
                                    run_tcp_sip_conn(stream, peer, in_tx, out_rx, stop).await;
                                    peers.lock().await.remove(&peer);
                                });
                            }
                        }
                        Err(error) => {
                            if let Some(count) = sip_send_failures.record() {
                                log_failure!(WARN, "gb28181.tcp.accept", &error, reason!("gb28181.tcp_accept"), "TCP SIP accept failed", count = count);
                            }
                        }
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
                                        &mut sip_handle_failures,
                                        &mut sip_send_failures,
                                        &shutdown,
                                    ).await;
                                }
                                Err(error) => {
                                    if let Some(count) = udp_parse_failures.record() {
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
                            if let Some(count) = udp_parse_failures.record() {
                                log_failure!(WARN, "gb28181.udp.recv", &error, reason!("gb28181.udp_recv"), "UDP SIP recv failed", count = count);
                            }
                        }
                    }
                }
                Some((peer, msg)) = tcp_in_rx.recv() => {
                    self.process_sip(
                        &mut engine,
                        peer,
                        "TCP",
                        msg,
                        media_ip,
                        &tcp_peers,
                        &mut media_tasks,
                        &mut stream_calls,
                        &mut catalog_waiters,
                        &media_exit_tx,
                        &mut next_generation,
                        &mut sip_handle_failures,
                        &mut sip_send_failures,
                        &shutdown,
                    ).await;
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
        }

        // Shutdown: send BYE for active dialogs and await all media tasks to release Publications.
        let active_ids: Vec<String> = media_tasks.keys().cloned().collect();
        for call_id in active_ids {
            if let Ok(bye) = engine.stop_live_bye(&call_id) {
                send_sip_logged(&self.udp_socket, &tcp_peers, &bye, &mut sip_send_failures).await;
            }
            stop_media_task(&call_id, &mut media_tasks, &mut stream_calls).await;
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
        sip_handle_failures: &mut FailureCount,
        sip_send_failures: &mut FailureCount,
        shutdown: &CancellationToken,
    ) {
        let events_sink = self.obs.events();
        let events = match engine.handle_message(Instant::now(), peer, transport, msg) {
            Ok(ev) => ev,
            Err(error) => {
                if let Some(count) = sip_handle_failures.record() {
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
                                log_failure!(
                                    WARN,
                                    "gb28181.catalog_query",
                                    &error,
                                    error.diagnostic_or("sip.catalog_query"),
                                    "failed to build catalog query"
                                );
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
                                tracing::warn!(
                                    %device_id,
                                    limit = MAX_AUTO_INVITES_PER_CATALOG,
                                    "capped auto-invite channels for single catalog response"
                                );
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
                                {
                                    log_failure!(
                                        WARN,
                                        "gb28181.auto_invite",
                                        &error,
                                        error.diagnostic_or("gb28181.auto_invite"),
                                        "GB/T 28181 auto-invite failed"
                                    );
                                }
                            }
                        }
                    }
                }
                Gb28181ServerEvent::MediaDialogEstablished {
                    call_id,
                    ssrc,
                    remote_addr,
                    ..
                } => {
                    if events_sink.enabled() {
                        observability::obs_event!(
                            events_sink,
                            Info,
                            "gb28181",
                            "gb28181.dialog_established"
                        );
                    }
                    if let Some(entry) = media_tasks.get_mut(&call_id)
                        && let Some(ready) = entry.established_tx.take()
                    {
                        let _ = ready.send(MediaEstablished {
                            remote_addr,
                            expected_ssrc: ssrc,
                        });
                    }
                }
                Gb28181ServerEvent::MediaDialogClosed { call_id, .. } => {
                    if events_sink.enabled() {
                        observability::obs_event!(
                            events_sink,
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
                    tracing::info!(%device_id, "GB/T 28181 device unregistered");
                }
                Gb28181ServerEvent::Keepalive { .. }
                | Gb28181ServerEvent::DeviceInfoUpdated { .. }
                | Gb28181ServerEvent::BroadcastAck { .. } => {}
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
        } else if self.cfg.shared_password.is_some() || self.cfg.gb35114_verifier.is_some() {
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
        let (established_tx, established_rx) = oneshot::channel();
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
        let handle = tokio::spawn(async move {
            run_media_receiver(
                receiver,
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
                generation,
                stream_id: stream_id.clone(),
                stop,
                established_tx: Some(established_tx),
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
            ssrc: format!("{:010}", dialog.ssrc),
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

/// Only a confirmed SIP answer can create a media reader. The sockets
/// remain bound while awaiting the answer, with their bounded OS buffers.
enum MediaInput {
    Udp(UdpSocket, IpAddr),
    Tcp(TcpStream),
}

impl MediaReceiver {
    async fn establish(
        self,
        answer: oneshot::Receiver<MediaEstablished>,
        call_id: &str,
    ) -> Option<(MediaInput, u32)> {
        // The SIP engine owns the INVITE timeout and cancels the media task
        // on expiry. The TCP establishment budget starts with its answer.
        let info = answer.await.ok()?;
        let peer = info.remote_addr;
        let input = match self {
            Self::Udp(socket) => MediaInput::Udp(socket, peer.ip()),
            Self::TcpPassive(listener) => {
                let deadline = tokio::time::Instant::now() + TCP_ACCEPT_TIMEOUT;
                MediaInput::Tcp(
                    accept_tcp_passive_peer(&listener, deadline, peer.ip(), call_id).await?,
                )
            }
            Self::TcpActive => {
                match tokio::time::timeout(TCP_CONNECT_TIMEOUT, TcpStream::connect(peer)).await {
                    Ok(Ok(stream)) => MediaInput::Tcp(stream),
                    Ok(Err(error)) => {
                        log_failure!(
                            WARN,
                            "gb28181.media.tcp_connect",
                            &error,
                            reason!("gb28181.media_tcp"),
                            "TCP active media connect failed",
                            call_id = call_id
                        );
                        return None;
                    }
                    Err(_) => {
                        tracing::info!(call_id, "GB/T 28181 TCP active connect timed out");
                        return None;
                    }
                }
            }
        };
        Some((input, info.expected_ssrc))
    }
}

async fn run_media_receiver(
    receiver: MediaReceiver,
    established_rx: oneshot::Receiver<MediaEstablished>,
    grant_expires_at: Option<tokio::time::Instant>,
    publication: stream_center::events::Publication,
    call_id: String,
    stop: CancellationToken,
) {
    let grant_sleep = async {
        match grant_expires_at {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(grant_sleep);
    let binding = tokio::select! {
        biased;
        _ = stop.cancelled() => None,
        _ = &mut grant_sleep => {
            tracing::info!(call_id, "GB/T 28181 publish grant expired during negotiation");
            None
        }
        result = receiver.establish(established_rx, &call_id) => result,
    };

    if let Some((input, ssrc)) = binding {
        let mut ingest = PsIngest::new(&call_id, ssrc);
        match input {
            MediaInput::Udp(socket, peer_ip) => {
                drive_udp_media_stream(
                    socket,
                    peer_ip,
                    &mut ingest,
                    &publication,
                    &stop,
                    grant_sleep,
                )
                .await;
            }
            MediaInput::Tcp(stream) => {
                drive_tcp_media_stream(stream, &mut ingest, &publication, &stop, grant_sleep).await;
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

async fn accept_tcp_passive_peer(
    listener: &TcpListener,
    accept_deadline: tokio::time::Instant,
    peer_ip: IpAddr,
    call_id: &str,
) -> Option<TcpStream> {
    loop {
        match tokio::time::timeout_at(accept_deadline, listener.accept()).await {
            Ok(Ok((stream, addr))) if addr.ip() == peer_ip => return Some(stream),
            Ok(Ok((_, addr))) => {
                tracing::warn!(call_id, %addr, expected = %peer_ip, "rejected TCP media peer IP mismatch");
            }
            Ok(Err(error)) => {
                log_failure!(
                    WARN,
                    "gb28181.media.tcp_accept",
                    &error,
                    reason!("gb28181.media_tcp"),
                    "TCP passive media accept failed",
                    call_id = call_id
                );
                return None;
            }
            Err(_) => {
                tracing::info!(call_id, "GB/T 28181 TCP passive accept timed out");
                return None;
            }
        }
    }
}

async fn drive_udp_media_stream(
    sock: UdpSocket,
    peer_ip: IpAddr,
    ingest: &mut PsIngest<'_>,
    publication: &stream_center::events::Publication,
    stop: &CancellationToken,
    mut grant_sleep: std::pin::Pin<&mut impl std::future::Future<Output = ()>>,
) {
    let call_id = ingest.call_id;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = &mut grant_sleep => {
                tracing::info!(call_id, "GB/T 28181 publish grant expired");
                break;
            }
            recv = tokio::time::timeout(MEDIA_READ_IDLE_TIMEOUT, sock.recv_from(&mut buf)) => match recv {
                Ok(Ok((len, from))) => {
                    if from.ip() != peer_ip {
                        continue;
                    }
                    if !forward_rtp_packet(&buf[..len], ingest, publication).await {
                        break;
                    }
                }
                Ok(Err(error)) => {
                    log_failure!(WARN, "gb28181.media.udp", &error, reason!("gb28181.media_udp"), "UDP PS-RTP recv failed", call_id = call_id);
                    break;
                }
                Err(_) => {
                    tracing::info!(call_id, "GB/T 28181 UDP media read-idle timeout");
                    break;
                }
            }
        }
    }
}

async fn drive_tcp_media_stream(
    mut stream: TcpStream,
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
                            if !forward_rtp_packet(&pkt, ingest, publication).await {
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
    fn new(call_id: &'a str, ssrc: u32) -> Self {
        Self {
            call_id,
            depacketizer: PsRtpDepacketizer::new(ssrc),
            failures: FailureCount::default(),
        }
    }

    fn receive(&mut self, raw: &[u8]) -> Vec<MediaFrame> {
        let mut frames = Vec::new();
        let result = RtpTrivialPacket::decode_exact(raw)
            .map_err(MpegPsAdapterError::from)
            .and_then(|packet| self.depacketizer.push_packet(&packet, &mut frames));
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
    ingest: &mut PsIngest<'_>,
    publication: &stream_center::events::Publication,
) -> bool {
    for frame in ingest.receive(raw) {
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
    if let Some(entry) = media_tasks.remove(call_id) {
        if stream_calls.get(&entry.stream_id).map(String::as_str) == Some(call_id) {
            stream_calls.remove(&entry.stream_id);
        }
        entry.stop.cancel();
        let _ = entry.handle.await;
    }
}

async fn send_sip_logged(
    udp: &UdpSocket,
    tcp_peers: &TcpPeerMap,
    out: &OutboundSipMessage,
    failures: &mut FailureCount,
) {
    if let Err(error) = send_sip(udp, tcp_peers, out).await
        && let Some(count) = failures.record()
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
    let raw = out.message.to_wire_string();
    if out.transport.eq_ignore_ascii_case("TCP") {
        let mut peers = tcp_peers.lock().await;
        if let Some(tx) = peers.get(&out.peer) {
            match tx.try_send(raw) {
                Ok(()) => return Ok(()),
                Err(_) => {
                    // Drop slow or disconnected TCP peer so the main loop never deadlocks.
                    peers.remove(&out.peer);
                    return Err(Gb28181ServerError::ControlClosed);
                }
            }
        }
        return Err(Gb28181ServerError::ControlClosed);
    }
    udp.send_to(raw.as_bytes(), out.peer).await?;
    Ok(())
}

async fn run_tcp_sip_conn(
    mut stream: TcpStream,
    peer: SocketAddr,
    in_tx: mpsc::Sender<(SocketAddr, SipMessage)>,
    mut out_rx: mpsc::Receiver<String>,
    stop: CancellationToken,
) {
    let mut read_buf = BytesMut::new();
    let mut scratch = [0u8; 8192];
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            outbound = out_rx.recv() => {
                let Some(outbound) = outbound else { break; };
                if stream.write_all(outbound.as_bytes()).await.is_err() {
                    break;
                }
                if stream.flush().await.is_err() {
                    break;
                }
            }
            res = tokio::time::timeout(TCP_SIP_READ_IDLE_TIMEOUT, stream.read(&mut scratch)) => match res {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => {
                    read_buf.extend_from_slice(&scratch[..n]);
                    loop {
                        match extract_sip_frame(&read_buf) {
                            Ok(SipFrameStatus::NeedMoreData) => break,
                            Ok(SipFrameStatus::Frame { len }) => {
                                let frame = read_buf.split_to(len);
                                if let Ok(text) = std::str::from_utf8(&frame)
                                    && let Ok(msg) = SipMessage::parse_text(text)
                                    && in_tx.send((peer, msg)).await.is_err()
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
        let mut ingest = PsIngest::new("prefix-test", 41);
        assert!(ingest.receive(&packet).is_empty());
        assert_eq!(ingest.failures.total(), 0);
        let mut ingest = PsIngest::new("prefix-test", 42);
        assert!(matches!(ingest.receive(&packet).as_slice(),
            [MediaFrame::AudioConfig { .. }, MediaFrame::Audio { payload, .. }]
            if payload.as_ref() == [0x21]));
        assert_eq!(ingest.failures.total(), 1);
        assert!(ingest.receive(&[]).is_empty());
        assert_eq!(ingest.failures.total(), 2);
    }

    #[test]
    fn zero_is_an_exact_source_even_when_sequence_numbers_match() {
        let mut ingest = PsIngest::new("zero-source", 0);
        assert!(ingest.receive(&audio_packet(42, 0, 0x11)).is_empty());
        assert!(
            matches!(ingest.receive(&audio_packet(0, 0, 0x22)).as_slice(),
            [MediaFrame::AudioConfig { .. }, MediaFrame::Audio { payload, .. }]
            if payload.as_ref() == [0x22])
        );
        assert!(ingest.receive(&audio_packet(42, 1, 0x33)).is_empty());
        assert!(
            matches!(ingest.receive(&audio_packet(0, 1, 0x44)).as_slice(),
            [MediaFrame::Audio { payload, .. }] if payload.as_ref() == [0x44])
        );
        assert_eq!(ingest.failures.total(), 0);
    }

    #[test]
    fn malformed_ps_syntax_counts_once_and_drops_unaligned_pes() {
        use mpegps_adapter::PsRtpPacketizer;
        use wire_codec::WireEncode;

        let mut packetizer = PsRtpPacketizer::try_new(96, 42, 0, 1200).unwrap();
        let mut ingest = PsIngest::new("damaged-ps", 42);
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
            assert!(ingest.receive(&raw).is_empty());
            assert_eq!(ingest.failures.total(), 1);
        }
    }

    fn audio_packet(ssrc: u32, seq: u16, marker: u8) -> bytes::Bytes {
        use mpegps_adapter::PsRtpPacketizer;
        use wire_codec::WireEncode;

        let pes = bytes::Bytes::from(vec![
            0, 0, 1, 0xc0, 0, 11, 0x80, 0, 0, 0xff, 0xf1, 0x4c, 0x80, 1, 0x1f, 0xfc, marker,
        ]);
        let mut tx = PsRtpPacketizer::try_new(96, ssrc, seq, 1200).unwrap();
        tx.packetize(&pes, 0).unwrap()[0].encode_to_bytes().unwrap()
    }

    #[tokio::test]
    async fn media_delivery_waits_for_one_answer_even_with_queued_packets() {
        use stream_center::{
            events::SubscribeRequest, stream_center::StreamCenter, stream_source::PlayProtocol,
        };
        use tokio::time::timeout;
        const LOCALHOST: std::net::Ipv4Addr = std::net::Ipv4Addr::LOCALHOST;

        for tcp in [false, true] {
            let mut center = StreamCenter::new();
            let handle = center.handle();
            let shutdown = CancellationToken::new();
            let run = shutdown.clone();
            let center_task =
                tokio::spawn(async move { center.run_until(run.cancelled()).await.unwrap() });
            let id = StreamIdentifier::new("live".to_owned(), "negotiation".to_owned()).unwrap();
            let publication = handle
                .publish(PublishRequest::new(PublishProtocol::Gb28181, id.clone()))
                .await
                .unwrap();
            let mut sub = handle
                .subscribe(SubscribeRequest::current(
                    PlayProtocol::RTMP,
                    id,
                    Default::default(),
                ))
                .await
                .unwrap();
            let (tx, rx) = oneshot::channel();
            let stop = CancellationToken::new();
            let (receiver, addr) = if tcp {
                let listener = TcpListener::bind((LOCALHOST, 0)).await.unwrap();
                let addr = listener.local_addr().unwrap();
                (MediaReceiver::TcpPassive(listener), addr)
            } else {
                let socket = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
                let addr = socket.local_addr().unwrap();
                (MediaReceiver::Udp(socket), addr)
            };
            let media = tokio::spawn(run_media_receiver(
                receiver,
                rx,
                None,
                publication,
                "queued".to_owned(),
                stop.clone(),
            ));
            // Send both the offered and the negotiated source before SIP completes.
            // The winner must be selected by the answer, independently of packet order.
            let early = [audio_packet(42, 1, 0x11), audio_packet(0, 1, 0x22)];
            let mut peer = None;
            if tcp {
                let mut client = TcpStream::connect(addr).await.unwrap();
                for packet in &early {
                    client
                        .write_all(&Rfc4571Framer::encode_bytes(packet).unwrap())
                        .await
                        .unwrap();
                }
                peer = Some(client);
            } else {
                let socket = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
                for packet in &early {
                    socket.send_to(packet, addr).await.unwrap();
                }
            }
            assert!(
                timeout(Duration::from_millis(250), sub.recv())
                    .await
                    .is_err(),
                "a pre-answer packet reached the publication (tcp={tcp})"
            );
            tx.send(MediaEstablished {
                remote_addr: addr,
                expected_ssrc: 0,
            })
            .unwrap();
            let first = timeout(Duration::from_secs(3), sub.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(matches!(first, MediaFrame::AudioConfig { .. }));
            let frame = timeout(Duration::from_secs(3), sub.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(matches!(frame, MediaFrame::Audio { payload, .. } if payload.as_ref()==[0x22]));
            stop.cancel();
            timeout(Duration::from_secs(2), media)
                .await
                .unwrap()
                .unwrap();
            drop(peer);
            assert!(sub.recv().await.unwrap().is_none());
            sub.close().await.unwrap();
            shutdown.cancel();
            center_task.await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn passive_accept_gets_its_full_budget_after_a_late_answer() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let remote_addr = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel();
        let setup = MediaReceiver::TcpPassive(listener).establish(rx, "late-answer");
        tokio::pin!(setup);
        let late = TCP_ACCEPT_TIMEOUT - Duration::from_millis(250);
        tokio::select! {
            biased;
            _ = &mut setup => panic!("no answer yet"),
            _ = tokio::time::sleep(late) => {}
        }
        tx.send(MediaEstablished {
            remote_addr,
            expected_ssrc: 42,
        })
        .unwrap();
        let answered_at = tokio::time::Instant::now();
        // No client connects. The timeout must be relative to this answer,
        // even if negotiation consumed most of an accept timeout already.
        assert!(setup.await.is_none());
        assert_eq!(answered_at.elapsed(), TCP_ACCEPT_TIMEOUT);
    }

    #[tokio::test]
    async fn tcp_passive_rejects_mismatched_peers_until_the_original_deadline() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let mut first = TcpStream::connect(addr).await.unwrap();
        let mut second = TcpStream::connect(addr).await.unwrap();
        let peer_ip = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 10));
        let deadline = tokio::time::Instant::now() + Duration::from_millis(150);
        assert!(
            accept_tcp_passive_peer(&listener, deadline, peer_ip, "mismatch")
                .await
                .is_none()
        );
        assert!(tokio::time::Instant::now() >= deadline);
        for client in [&mut first, &mut second] {
            let mut data = [0u8];
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), client.read(&mut data))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
        }
    }

    #[tokio::test]
    async fn a_closed_answer_never_activates_a_bound_socket() {
        let socket = UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let (tx, rx) = oneshot::channel();
        drop(tx);
        assert!(
            MediaReceiver::Udp(socket)
                .establish(rx, "no-answer")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn active_tcp_uses_the_answer_even_when_it_precedes_polling() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let (tx, rx) = oneshot::channel();
        tx.send(MediaEstablished {
            remote_addr: listener.local_addr().unwrap(),
            expected_ssrc: 0,
        })
        .unwrap();
        let (input, ssrc) = MediaReceiver::TcpActive
            .establish(rx, "active")
            .await
            .unwrap();
        assert_eq!(ssrc, 0);
        let MediaInput::Tcp(stream) = input else {
            panic!("expected a TCP stream")
        };
        assert_eq!(stream.peer_addr().unwrap(), listener.local_addr().unwrap());
    }
}
