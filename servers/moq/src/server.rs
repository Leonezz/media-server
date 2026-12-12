use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use observability::ObservabilityHub;
use quinn_proto::{ConnectionHandle, DatagramEvent, Endpoint, EndpointConfig, ServerConfig};
use server_utils::auth::{SharedAuthMiddleware, noop_auth_middleware};
use socket2::{Domain, Protocol, Socket, Type};
use stream_center::events::StreamCenterEvent;
use tokio::{net::UdpSocket, sync::mpsc, task::JoinSet, time};
use tokio_util::{bytes::BytesMut, sync::CancellationToken};

use crate::{
    cert::{
        DynamicMoqCertResolver, EPHEMERAL_CERT_ROTATION_INTERVAL, MoqCertHashesHandle,
        build_quic_server_config,
    },
    config::MoqServerConfig,
    engine::moqt_engine::MoqtEngineConfig,
    errors::MoqServerResult,
    session::{EndpointFeedback, MoqSessionTask, SessionInput},
};

const SESSION_CHANNEL_CAPACITY: usize = 1024;
const UDP_SOCKET_BUF_SIZE: usize = 4 * 1024 * 1024;

pub struct BoundMoqSockets {
    pub v4: Option<Arc<UdpSocket>>,
    pub v6: Option<Arc<UdpSocket>>,
    pub port: u16,
}

pub struct MoqServer {
    config: MoqServerConfig,
    quic_server_cfg: Arc<ServerConfig>,
    cert_resolver: Arc<DynamicMoqCertResolver>,
    sockets: Option<BoundMoqSockets>,
    stream_center_tx: mpsc::UnboundedSender<StreamCenterEvent>,
    obs_hub: ObservabilityHub,
    auth: SharedAuthMiddleware,
}

impl MoqServer {
    pub fn new(
        config: MoqServerConfig,
        stream_center_tx: mpsc::UnboundedSender<StreamCenterEvent>,
    ) -> MoqServerResult<Self> {
        let (quic_cfg, cert_resolver) = build_quic_server_config(&config)?;
        Ok(Self {
            config,
            quic_server_cfg: Arc::new(quic_cfg),
            cert_resolver,
            sockets: None,
            stream_center_tx,
            obs_hub: ObservabilityHub::noop(),
            auth: noop_auth_middleware(),
        })
    }

    /// Pre-bind the dual-stack UDP socket(s) eagerly (useful when `port == 0` in tests so callers
    /// can read [`Self::bound_port`] before spawning [`Self::run`]).
    pub fn bind(&mut self) -> MoqServerResult<u16> {
        if let Some(s) = &self.sockets {
            return Ok(s.port);
        }
        let bound = bind_dual_stack_udp(self.config.address, self.config.port)?;
        let port = bound.port;
        self.sockets = Some(bound);
        Ok(port)
    }

    pub fn bound_port(&self) -> u16 {
        self.sockets.as_ref().map_or(self.config.port, |s| s.port)
    }

    pub fn cert_hashes_handle(&self) -> MoqCertHashesHandle {
        self.cert_resolver.hashes_handle()
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub fn with_auth(mut self, auth: SharedAuthMiddleware) -> Self {
        self.auth = auth;
        self
    }

    pub async fn run(self) -> MoqServerResult<()> {
        self.run_until(CancellationToken::new()).await
    }

    pub async fn run_until(mut self, shutdown: CancellationToken) -> MoqServerResult<()> {
        let sockets = match self.sockets.take() {
            Some(s) => s,
            None => bind_dual_stack_udp(self.config.address, self.config.port)?,
        };

        tracing::info!(
            "MoqServer listening on UDP port={} (WebTransport path='{}', ephemeral_cert={}, sha256={:?})",
            sockets.port,
            self.config.webtransport_path,
            self.cert_resolver.is_ephemeral(),
            self.cert_resolver.hashes_handle().current_sha256_hashes()
        );

        let mut endpoint = Endpoint::new(
            Arc::new(EndpointConfig::default()),
            Some(self.quic_server_cfg.clone()),
            true,
            None,
        );

        let (ep_tx, mut ep_rx) = mpsc::unbounded_channel::<EndpointFeedback>();
        let mut tasks = JoinSet::new();
        let mut sessions: HashMap<ConnectionHandle, mpsc::Sender<SessionInput>> = HashMap::new();

        let mut recv_buf_v4 = vec![0u8; 65536];
        let mut recv_buf_v6 = if sockets.v6.is_some() {
            vec![0u8; 65536]
        } else {
            Vec::new()
        };
        let mut resp_buf = Vec::with_capacity(4096);

        let mut rotate_tick = time::interval(EPHEMERAL_CERT_ROTATION_INTERVAL);
        rotate_tick.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        rotate_tick.tick().await; // consume initial immediate tick

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                Some(result) = tasks.join_next() => {
                    if let Err(err) = result {
                        tracing::warn!(%err, "MoQ session task failed");
                    }
                }
                res4 = recv_udp_opt(sockets.v4.as_deref(), &mut recv_buf_v4) => {
                    if let Ok((n, src_addr)) = res4 {
                        self.handle_incoming_datagram(
                            &mut endpoint,
                            &sockets,
                            &mut sessions,
                            &mut tasks,
                            &ep_tx,
                            src_addr,
                            Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
                            &recv_buf_v4[..n],
                            &mut resp_buf,
                        ).await;
                    }
                }
                res6 = recv_udp_opt(sockets.v6.as_deref(), &mut recv_buf_v6) => {
                    if let Ok((n, src_addr)) = res6 {
                        self.handle_incoming_datagram(
                            &mut endpoint,
                            &sockets,
                            &mut sessions,
                            &mut tasks,
                            &ep_tx,
                            src_addr,
                            Some(IpAddr::V6(Ipv6Addr::UNSPECIFIED)),
                            &recv_buf_v6[..n],
                            &mut resp_buf,
                        ).await;
                    }
                }
                Some(fb) = ep_rx.recv() => {
                    let is_drained = fb.event.is_drained();
                    if let Some(resp_ev) = endpoint.handle_event(fb.handle, fb.event)
                        && let Some(tx) = sessions.get(&fb.handle)
                    {
                        let _ = tx.try_send(SessionInput::ConnectionEvent(Box::new(resp_ev)));
                    }
                    if is_drained {
                        sessions.remove(&fb.handle);
                    }
                }
                _ = rotate_tick.tick() => {
                    if let Ok(new_hash) = self.cert_resolver.rotate_ephemeral()
                        && self.cert_resolver.is_ephemeral()
                    {
                        tracing::info!("MoqServer rotated ephemeral ECDSA P-256 certificate, new sha256={}", new_hash);
                    }
                }
            }
        }
        // Closing each session input lets its own task release stream subscriptions.
        drop(sessions);
        while let Some(result) = tasks.join_next().await {
            if let Err(err) = result {
                tracing::warn!(%err, "MoQ session shutdown failed");
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_incoming_datagram(
        &self,
        endpoint: &mut Endpoint,
        sockets: &BoundMoqSockets,
        sessions: &mut HashMap<ConnectionHandle, mpsc::Sender<SessionInput>>,
        tasks: &mut JoinSet<()>,
        ep_tx: &mpsc::UnboundedSender<EndpointFeedback>,
        src_addr: SocketAddr,
        local_ip: Option<IpAddr>,
        packet: &[u8],
        resp_buf: &mut Vec<u8>,
    ) {
        let now = Instant::now();
        resp_buf.clear();
        let data = BytesMut::from(packet);

        let Some(event) = endpoint.handle(now, src_addr, local_ip, None, data, resp_buf) else {
            return;
        };

        match event {
            DatagramEvent::Response(transmit) => {
                send_raw_transmit(sockets, &transmit, resp_buf).await;
            }
            DatagramEvent::ConnectionEvent(ch, conn_ev) => {
                if let Some(tx) = sessions.get(&ch)
                    && tx
                        .try_send(SessionInput::ConnectionEvent(Box::new(conn_ev)))
                        .is_err()
                {
                    sessions.remove(&ch);
                }
            }
            DatagramEvent::NewConnection(incoming) => {
                if sessions.len() >= self.config.max_concurrent_sessions {
                    resp_buf.clear();
                    let transmit = endpoint.refuse(incoming, resp_buf);
                    send_raw_transmit(sockets, &transmit, resp_buf).await;
                    return;
                }

                resp_buf.clear();
                match endpoint.accept(incoming, now, resp_buf, None) {
                    Ok((ch, conn)) => {
                        let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
                        sessions.insert(ch, tx);

                        let moqt_cfg = MoqtEngineConfig {
                            setup_timeout: Duration::from_millis(self.config.setup_timeout_ms),
                            max_pending_video_groups: self.config.max_pending_video_groups,
                            ..Default::default()
                        };

                        let task = MoqSessionTask::new(
                            ch,
                            src_addr,
                            conn,
                            self.config.webtransport_path.clone(),
                            moqt_cfg,
                            sockets.v4.clone(),
                            sockets.v6.clone(),
                            rx,
                            ep_tx.clone(),
                            self.stream_center_tx.clone(),
                            self.auth.clone(),
                            self.obs_hub.clone(),
                        );
                        tasks.spawn(task.run());
                    }
                    Err(err) => {
                        if let Some(transmit) = err.response {
                            send_raw_transmit(sockets, &transmit, resp_buf).await;
                        }
                    }
                }
            }
        }
    }
}

async fn send_raw_transmit(
    sockets: &BoundMoqSockets,
    transmit: &quinn_proto::Transmit,
    buf: &[u8],
) {
    let payload = &buf[..transmit.size];
    match transmit.destination.ip() {
        IpAddr::V4(_) => {
            if let Some(s) = &sockets.v4 {
                let _ = s.send_to(payload, transmit.destination).await;
            }
        }
        IpAddr::V6(_) => {
            if let Some(s) = &sockets.v6 {
                let _ = s.send_to(payload, transmit.destination).await;
            } else if let Some(s) = &sockets.v4 {
                let _ = s.send_to(payload, transmit.destination).await;
            }
        }
    }
}

async fn recv_udp_opt(sock: Option<&UdpSocket>, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
    match sock {
        Some(s) => s.recv_from(buf).await,
        None => std::future::pending().await,
    }
}

fn bind_single_udp(addr: SocketAddr, v6_only: bool) -> io::Result<UdpSocket> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        let _ = sock.set_only_v6(v6_only);
    }
    let _ = sock.set_recv_buffer_size(UDP_SOCKET_BUF_SIZE);
    let _ = sock.set_send_buffer_size(UDP_SOCKET_BUF_SIZE);
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    UdpSocket::from_std(sock.into())
}

pub fn bind_dual_stack_udp(address: IpAddr, port: u16) -> io::Result<BoundMoqSockets> {
    match address {
        IpAddr::V4(v4) if v4.is_unspecified() => {
            let s4 = bind_single_udp(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port),
                false,
            )?;
            let actual_port = s4.local_addr()?.port();
            let s6 = bind_single_udp(
                SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), actual_port),
                true,
            )
            .ok()
            .map(Arc::new);
            Ok(BoundMoqSockets {
                v4: Some(Arc::new(s4)),
                v6: s6,
                port: actual_port,
            })
        }
        IpAddr::V6(v6) if v6.is_unspecified() => {
            let s6 = bind_single_udp(
                SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port),
                true,
            )?;
            let actual_port = s6.local_addr()?.port();
            let s4 = bind_single_udp(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), actual_port),
                false,
            )
            .ok()
            .map(Arc::new);
            Ok(BoundMoqSockets {
                v4: s4,
                v6: Some(Arc::new(s6)),
                port: actual_port,
            })
        }
        IpAddr::V4(v4) => {
            let s4 = bind_single_udp(SocketAddr::new(IpAddr::V4(v4), port), false)?;
            let actual_port = s4.local_addr()?.port();
            Ok(BoundMoqSockets {
                v4: Some(Arc::new(s4)),
                v6: None,
                port: actual_port,
            })
        }
        IpAddr::V6(v6) => {
            let s6 = bind_single_udp(SocketAddr::new(IpAddr::V6(v6), port), true)?;
            let actual_port = s6.local_addr()?.port();
            Ok(BoundMoqSockets {
                v4: None,
                v6: Some(Arc::new(s6)),
                port: actual_port,
            })
        }
    }
}
