//! Async driver for [`sip_proto::Gb28181ServerEngine`] managing UDP/TCP SIP sockets,
//! media PS-RTP receivers (UDP and RFC 4571 TCP), typed control commands, and RAII cleanup.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::BytesMut;
use mpegps_adapter::{PsRtpDepacketizer, Rfc4571Framer};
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
use yams_diagnostics::{Diagnostic, log_failure, reason};

use crate::{
    config::Gb28181ServerConfig,
    errors::{Gb28181ServerError, Gb28181ServerResult},
};

const CONTROL_CHANNEL_CAPACITY: usize = 64;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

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
    pub async fn list_devices(&self) -> Gb28181ServerResult<Vec<RegisteredDevice>> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(ControlCommand::ListDevices(reply))
            .await
            .map_err(|_| Gb28181ServerError::ControlClosed)?;
        rx.await.map_err(|_| Gb28181ServerError::ControlClosed)
    }

    pub async fn query_catalog(
        &self,
        device_id: GbDeviceId,
    ) -> Gb28181ServerResult<Vec<CatalogItem>> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(ControlCommand::QueryCatalog { device_id, reply })
            .await
            .map_err(|_| Gb28181ServerError::ControlClosed)?;
        tokio::time::timeout(COMMAND_TIMEOUT, rx)
            .await
            .map_err(|_| Gb28181ServerError::Timeout)?
            .map_err(|_| Gb28181ServerError::ControlClosed)?
    }

    pub async fn invite_live(
        &self,
        device_id: GbDeviceId,
        channel_id: GbDeviceId,
        transport: Option<GbMediaTransport>,
    ) -> Gb28181ServerResult<LiveInviteInfo> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(ControlCommand::InviteLive {
                device_id,
                channel_id,
                transport,
                reply,
            })
            .await
            .map_err(|_| Gb28181ServerError::ControlClosed)?;
        tokio::time::timeout(COMMAND_TIMEOUT, rx)
            .await
            .map_err(|_| Gb28181ServerError::Timeout)?
            .map_err(|_| Gb28181ServerError::ControlClosed)?
    }

    pub async fn stop_live(&self, call_id: String) -> Gb28181ServerResult<()> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(ControlCommand::StopLive { call_id, reply })
            .await
            .map_err(|_| Gb28181ServerError::ControlClosed)?;
        rx.await.map_err(|_| Gb28181ServerError::ControlClosed)?
    }

    pub async fn send_ptz(
        &self,
        device_id: GbDeviceId,
        channel_id: GbDeviceId,
        command: GbPtzCommand,
    ) -> Gb28181ServerResult<()> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(ControlCommand::SendPtz {
                device_id,
                channel_id,
                command,
                reply,
            })
            .await
            .map_err(|_| Gb28181ServerError::ControlClosed)?;
        rx.await.map_err(|_| Gb28181ServerError::ControlClosed)?
    }

    pub async fn notify_broadcast(
        &self,
        device_id: GbDeviceId,
        source_id: GbDeviceId,
        target_id: GbDeviceId,
    ) -> Gb28181ServerResult<()> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(ControlCommand::NotifyBroadcast {
                device_id,
                source_id,
                target_id,
                reply,
            })
            .await
            .map_err(|_| Gb28181ServerError::ControlClosed)?;
        rx.await.map_err(|_| Gb28181ServerError::ControlClosed)?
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

struct MediaTaskEntry {
    stream_id: StreamIdentifier,
    stop: CancellationToken,
    handle: tokio::task::JoinHandle<()>,
}

type TcpPeerMap = Arc<Mutex<HashMap<SocketAddr, mpsc::Sender<String>>>>;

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
        let mut media_tasks: HashMap<String, MediaTaskEntry> = HashMap::new();
        let mut stream_calls: HashMap<StreamIdentifier, String> = HashMap::new();
        let mut catalog_waiters: HashMap<
            (GbDeviceId, u32),
            oneshot::Sender<Gb28181ServerResult<Vec<CatalogItem>>>,
        > = HashMap::new();

        let mut udp_buf = vec![0u8; 64 * 1024];
        let mut timeout_tick = tokio::time::interval(Duration::from_secs(1));
        timeout_tick.tick().await;
        let _obs = &self.obs;

        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                _ = timeout_tick.tick() => {
                    let expired = engine.poll_timeouts(Instant::now());
                    for ev in expired {
                        if let Gb28181ServerEvent::MediaDialogClosed { call_id, .. } = ev {
                            stop_media_task(&call_id, &mut media_tasks, &mut stream_calls).await;
                        }
                    }
                }
                accept = self.tcp_listener.accept() => {
                    if let Ok((stream, peer)) = accept {
                        let (out_tx, out_rx) = mpsc::channel::<String>(32);
                        tcp_peers.lock().await.insert(peer, out_tx);
                        let in_tx = tcp_in_tx.clone();
                        let peers = Arc::clone(&tcp_peers);
                        let stop = shutdown.child_token();
                        tokio::spawn(async move {
                            run_tcp_sip_conn(stream, peer, in_tx, out_rx, stop).await;
                            peers.lock().await.remove(&peer);
                        });
                    }
                }
                udp = self.udp_socket.recv_from(&mut udp_buf) => {
                    if let Ok((len, peer)) = udp {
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
                                    &shutdown,
                                ).await;
                            }
                            Err(error) => {
                                log_failure!(
                                    DEBUG,
                                    "gb28181.udp.parse",
                                    &error,
                                    error.diagnostic_or("sip.parse"),
                                    "dropped malformed GB/T 28181 UDP SIP datagram"
                                );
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
                        &shutdown,
                    ).await;
                }
            }
        }

        // Shutdown: send BYE for active dialogs and await all media tasks to release Publications.
        let active_ids: Vec<String> = media_tasks.keys().cloned().collect();
        for call_id in active_ids {
            if let Ok(bye) = engine.stop_live_bye(&call_id) {
                let _ = send_sip(&self.udp_socket, &tcp_peers, &bye).await;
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
        catalog_waiters: &mut HashMap<
            (GbDeviceId, u32),
            oneshot::Sender<Gb28181ServerResult<Vec<CatalogItem>>>,
        >,
        shutdown: &CancellationToken,
    ) {
        let events = match engine.handle_message(Instant::now(), peer, transport, msg) {
            Ok(ev) => ev,
            Err(error) => {
                log_failure!(
                    WARN,
                    "gb28181.sip.handle",
                    &error,
                    error.diagnostic_or("sip.handle"),
                    "rejected GB/T 28181 SIP message"
                );
                return;
            }
        };
        for ev in events {
            match ev {
                Gb28181ServerEvent::Send(out) => {
                    let _ = send_sip(&self.udp_socket, tcp_peers, &out).await;
                }
                Gb28181ServerEvent::DeviceRegistered { device_id, .. } => {
                    if self.cfg.auto_invite_channels
                        && let Ok((_, query)) = engine.build_catalog_query(&device_id)
                    {
                        let _ = send_sip(&self.udp_socket, tcp_peers, &query).await;
                    }
                }
                Gb28181ServerEvent::CatalogUpdated {
                    device_id,
                    sn,
                    items,
                } => {
                    if let Some(waiter) = catalog_waiters.remove(&(device_id.clone(), sn)) {
                        let _ = waiter.send(Ok(items.clone()));
                    }
                    if self.cfg.auto_invite_channels {
                        for item in items {
                            if item.status.eq_ignore_ascii_case("ON")
                                && let Ok(ch_id) = GbDeviceId::try_new(&item.device_id)
                            {
                                let _ = self
                                    .launch_invite(
                                        engine,
                                        &device_id,
                                        &ch_id,
                                        self.cfg.preferred_media_transport,
                                        media_ip,
                                        tcp_peers,
                                        media_tasks,
                                        stream_calls,
                                        shutdown,
                                    )
                                    .await;
                            }
                        }
                    }
                }
                Gb28181ServerEvent::MediaDialogClosed { call_id, .. } => {
                    stop_media_task(&call_id, media_tasks, stream_calls).await;
                }
                Gb28181ServerEvent::DeviceExpired { device_id } => {
                    tracing::info!(%device_id, "GB/T 28181 device registration expired");
                }
                Gb28181ServerEvent::DeviceUnregistered { device_id } => {
                    tracing::info!(%device_id, "GB/T 28181 device unregistered");
                }
                Gb28181ServerEvent::Keepalive { .. }
                | Gb28181ServerEvent::DeviceInfoUpdated { .. }
                | Gb28181ServerEvent::BroadcastAck { .. }
                | Gb28181ServerEvent::MediaDialogEstablished { .. } => {}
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
        catalog_waiters: &mut HashMap<
            (GbDeviceId, u32),
            oneshot::Sender<Gb28181ServerResult<Vec<CatalogItem>>>,
        >,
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
                            catalog_waiters.insert((device_id, sn), reply);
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
                        shutdown,
                    )
                    .await;
                let _ = reply.send(res);
            }
            ControlCommand::StopLive { call_id, reply } => {
                if let Ok(bye) = engine.stop_live_bye(&call_id) {
                    let _ = send_sip(&self.udp_socket, tcp_peers, &bye).await;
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
        shutdown: &CancellationToken,
    ) -> Gb28181ServerResult<LiveInviteInfo> {
        let dev = engine
            .device(device_id)
            .ok_or(sip_proto::SipProtoError::UnknownDevice)?
            .clone();
        let stream_name = format!("{device_id}_{channel_id}");
        let stream_id = StreamIdentifier::new(self.cfg.app_name.clone(), stream_name)?;
        let auth_req = authorize(
            &self.auth,
            RequestMeta::new(AuthProtocol::Gb28181, Some(dev.contact_addr), None),
            PublishIntent {
                stream: stream_id.clone(),
            },
            &AuthCredential::None,
        )
        .await?;

        // Replace any previous active generation for the same stream cleanly.
        if let Some(old_call_id) = stream_calls.remove(&stream_id) {
            if let Ok(bye) = engine.stop_live_bye(&old_call_id) {
                let _ = send_sip(&self.udp_socket, tcp_peers, &bye).await;
            }
            stop_media_task(&old_call_id, media_tasks, stream_calls).await;
        }

        // Bind media socket before sending INVITE so zero early packets are lost.
        let bind_ip = if media_ip.is_ipv6() {
            IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
        } else {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        };
        let (media_port, receiver) = match media_transport {
            GbMediaTransport::Udp => {
                let sock = UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?;
                let port = sock.local_addr()?.port();
                (port, MediaReceiver::Udp(sock))
            }
            GbMediaTransport::TcpPassive | GbMediaTransport::TcpActive => {
                let listener = TcpListener::bind(SocketAddr::new(bind_ip, 0)).await?;
                let port = listener.local_addr()?.port();
                (port, MediaReceiver::TcpPassive(listener))
            }
        };

        let (dialog, inv) = engine.start_live_invite(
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

        let stop = shutdown.child_token();
        let stop_clone = stop.clone();
        let call_id_log = dialog.call_id.clone();
        let handle = tokio::spawn(async move {
            run_media_receiver(
                receiver,
                expected_ssrc,
                publication,
                call_id_log,
                stop_clone,
            )
            .await;
        });

        media_tasks.insert(
            dialog.call_id.clone(),
            MediaTaskEntry {
                stream_id: stream_id.clone(),
                stop,
                handle,
            },
        );
        stream_calls.insert(stream_id.clone(), dialog.call_id.clone());
        send_sip(&self.udp_socket, tcp_peers, &inv).await?;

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
}

async fn run_media_receiver(
    receiver: MediaReceiver,
    expected_ssrc: u32,
    publication: stream_center::events::Publication,
    call_id: String,
    stop: CancellationToken,
) {
    let mut depkt = PsRtpDepacketizer::new();
    match receiver {
        MediaReceiver::Udp(sock) => {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    recv = sock.recv_from(&mut buf) => match recv {
                        Ok((len, _)) => {
                            if !forward_rtp_packet(&buf[..len], expected_ssrc, &mut depkt, &publication).await {
                                break;
                            }
                        }
                        Err(error) => {
                            log_failure!(WARN, "gb28181.media.udp", &error, reason!("gb28181.media_udp"), "UDP PS-RTP recv failed", call_id = call_id.as_str());
                            break;
                        }
                    }
                }
            }
        }
        MediaReceiver::TcpPassive(listener) => {
            let accept = tokio::select! {
                biased;
                _ = stop.cancelled() => None,
                res = listener.accept() => res.ok(),
            };
            if let Some((mut stream, _)) = accept {
                let mut framer = Rfc4571Framer::new();
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    tokio::select! {
                        biased;
                        _ = stop.cancelled() => break,
                        res = stream.read(&mut buf) => match res {
                            Ok(0) => break,
                            Ok(len) => match framer.push(&buf[..len]) {
                                Ok(packets) => {
                                    let mut keep = true;
                                    for pkt in packets {
                                        if !forward_rtp_packet(&pkt, expected_ssrc, &mut depkt, &publication).await {
                                            keep = false;
                                            break;
                                        }
                                    }
                                    if !keep {
                                        break;
                                    }
                                }
                                Err(error) => {
                                    log_failure!(WARN, "gb28181.media.tcp", &error, error.diagnostic_or("gb28181.rfc4571"), "invalid RFC 4571 stream", call_id = call_id.as_str());
                                    break;
                                }
                            },
                            Err(_) => break,
                        }
                    }
                }
            }
        }
    }
    if let Ok(tail) = depkt.flush_eof() {
        for frame in tail {
            if publication.send(frame).await.is_err() {
                break;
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

async fn forward_rtp_packet(
    raw: &[u8],
    expected_ssrc: u32,
    depkt: &mut PsRtpDepacketizer,
    publication: &stream_center::events::Publication,
) -> bool {
    let Ok(pkt) = RtpTrivialPacket::decode_exact(raw) else {
        return true;
    };
    if expected_ssrc != 0 && pkt.header.ssrc != expected_ssrc {
        return true;
    }
    let Ok(frames) = depkt.push_packet(&pkt) else {
        return true;
    };
    for frame in frames {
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

async fn send_sip(
    udp: &UdpSocket,
    tcp_peers: &TcpPeerMap,
    out: &OutboundSipMessage,
) -> Gb28181ServerResult<()> {
    let raw = out.message.to_wire_string();
    if out.transport.eq_ignore_ascii_case("TCP") {
        let sender = tcp_peers.lock().await.get(&out.peer).cloned();
        if let Some(tx) = sender {
            tx.send(raw)
                .await
                .map_err(|_| Gb28181ServerError::ControlClosed)?;
            return Ok(());
        }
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
            Some(outbound) = out_rx.recv() => {
                if stream.write_all(outbound.as_bytes()).await.is_err() {
                    break;
                }
                let _ = stream.flush().await;
            }
            res = stream.read(&mut scratch) => match res {
                Ok(0) | Err(_) => break,
                Ok(n) => {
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
