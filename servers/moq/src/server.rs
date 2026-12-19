use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Instant,
};

use observability::ObservabilityHub;
use quinn_proto::{ConnectionHandle, DatagramEvent, Endpoint, EndpointConfig, ServerConfig};
use server_utils::auth::AdmissionService;
use socket2::{Domain, Protocol, Socket, Type};
use stream_center::stream_center::StreamCenterHandle;
use tokio::{net::UdpSocket, sync::mpsc, task::JoinSet, time};
use tokio_util::{bytes::BytesMut, sync::CancellationToken};

use crate::{
    cert::{DynamicMoqCertResolver, MoqCertHashesHandle, Rotation, build_quic_server_config},
    config::MoqServerConfig,
    engine::moqt_engine::MoqtEngineConfig,
    errors::{MoqServerError, MoqServerResult},
    session::{EndpointFeedback, MoqSessionTask, SessionInput},
};

const SESSION_CHANNEL_CAPACITY: usize = 1024;
const UDP_SOCKET_BUF_SIZE: usize = 4 * 1024 * 1024;

struct SessionRoute {
    task: tokio::task::AbortHandle,
    datagrams: mpsc::Sender<SessionInput>,
    control: mpsc::Sender<quinn_proto::ConnectionEvent>,
    dropped: u64,
}

impl SessionRoute {
    fn forward(&mut self, input: SessionInput) {
        match self.datagrams.try_send(input) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.dropped = self.dropped.saturating_add(1);
                if self.dropped.is_power_of_two() {
                    tracing::warn!(dropped = self.dropped, "MoQ session datagram queue full");
                }
            }
            // The task's join owns teardown, even when its receiver has closed.
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }
}

type SessionRoutes = HashMap<ConnectionHandle, SessionRoute>;

fn reap_session(
    endpoint: &mut Endpoint,
    sessions: &mut SessionRoutes,
    result: Result<(tokio::task::Id, ()), tokio::task::JoinError>,
) {
    let generation = match result {
        Ok((id, ())) => id,
        Err(error) => {
            yams_diagnostics::log_task_exit!("moq.session", &error);
            error.id()
        }
    };
    if let Some(handle) = sessions
        .iter()
        .find_map(|(handle, route)| (route.task.id() == generation).then_some(*handle))
    {
        sessions.remove(&handle);
        // Join confirms that the old Connection was destroyed. A queued Drained
        // carrying the same task id is henceforth stale, even after handle reuse.
        endpoint.handle_event(handle, quinn_proto::EndpointEvent::drained());
    }
}

struct BoundMoqSockets {
    v4: Option<Arc<UdpSocket>>,
    v6: Option<Arc<UdpSocket>>,
    port: u16,
}

pub struct MoqServer {
    config: MoqServerConfig,
    center: StreamCenterHandle,
    obs_hub: ObservabilityHub,
    auth: AdmissionService,
}

pub struct PreparedMoqServer {
    server: MoqServer,
    quic_server_cfg: Arc<ServerConfig>,
    cert_resolver: Arc<DynamicMoqCertResolver>,
    sockets: BoundMoqSockets,
}

impl MoqServer {
    pub fn new(
        config: MoqServerConfig,
        center: StreamCenterHandle,
        auth: AdmissionService,
    ) -> Self {
        Self {
            config,
            center,
            obs_hub: ObservabilityHub::noop(),
            auth,
        }
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn prepare(self, startup: &CancellationToken) -> MoqServerResult<PreparedMoqServer> {
        let (quic, cert_resolver) = tokio::select! {
            biased;
            _ = startup.cancelled() => return Err(MoqServerError::Cancelled),
            prepared = build_quic_server_config(&self.config) => prepared?,
        };
        Instant::now()
            .checked_add(self.config.setup_timeout)
            .ok_or_else(|| MoqServerError::QuicConfig("setup timeout overflow".into()))?;
        let sockets = bind_dual_stack_udp(self.config.address, self.config.port)?;
        if startup.is_cancelled() {
            return Err(MoqServerError::Cancelled);
        }
        Ok(PreparedMoqServer {
            server: self,
            quic_server_cfg: Arc::new(quic),
            cert_resolver,
            sockets,
        })
    }
}

impl PreparedMoqServer {
    pub fn bound_port(&self) -> u16 {
        self.sockets.port
    }

    pub fn cert_hashes_handle(&self) -> MoqCertHashesHandle {
        self.cert_resolver.hashes_handle()
    }

    pub async fn run_until(self, shutdown: CancellationToken) -> MoqServerResult<()> {
        let sockets = &self.sockets;

        tracing::info!(
            "MoqServer listening on UDP port={} (ephemeral_cert={}, sha256={:?})",
            sockets.port,
            self.cert_resolver.is_ephemeral(),
            self.cert_resolver.hashes_handle().current_sha256_hashes()
        );

        let mut endpoint = Endpoint::new(
            Arc::new(EndpointConfig::default()),
            Some(self.quic_server_cfg.clone()),
            true,
            None,
        );

        let (ep_tx, mut ep_rx) = mpsc::channel::<EndpointFeedback>(SESSION_CHANNEL_CAPACITY);
        let mut tasks = JoinSet::new();
        let mut sessions: SessionRoutes = HashMap::new();

        let mut recv_buf_v4 = vec![0u8; 65536];
        let mut recv_buf_v6 = if sockets.v6.is_some() {
            vec![0u8; 65536]
        } else {
            Vec::new()
        };
        let mut resp_buf = Vec::with_capacity(4096);

        let mut rotation = Rotation::default();
        let mut maintain_at = time::Instant::now()
            + rotation.maintain(&self.cert_resolver, std::time::SystemTime::now())?;
        let mut shutdown_result = Ok(());
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                Some(result) = tasks.join_next_with_id() => reap_session(&mut endpoint,&mut sessions,result),
                res4 = recv_udp_opt(sockets.v4.as_deref(), &mut recv_buf_v4) => {
                    if let Ok((n, src_addr)) = res4 {
                        self.handle_incoming_datagram(
                            &mut endpoint,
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
                    let Some(route) = sessions.get(&fb.handle).filter(|r|r.task.id()==fb.generation) else {
                        continue;
                    };
                    let drained = fb.event.is_drained();
                    if let Some(event) = endpoint.handle_event(fb.handle, fb.event)
                        && route.control.try_send(event).is_err()
                    {
                        tracing::warn!("terminating congested MoQ control path");
                        route.task.abort();
                    }
                    if drained {
                        sessions.remove(&fb.handle);
                    }
                }
                _ = time::sleep_until(maintain_at) => {
                    match rotation.maintain(&self.cert_resolver,std::time::SystemTime::now()) {
                        Ok(delay) => maintain_at = time::Instant::now()+delay,
                        Err(error) => {shutdown_result=Err(error);break;}
                    }
                }
            }
        }
        // Closing each session input lets its own task release stream subscriptions.
        drop(sessions);
        drop(ep_rx);
        while let Some(result) = tasks.join_next().await {
            if let Err(err) = result {
                yams_diagnostics::log_task_exit!("moq.shutdown", &err);
            }
        }
        shutdown_result
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_incoming_datagram(
        &self,
        endpoint: &mut Endpoint,
        sessions: &mut SessionRoutes,
        tasks: &mut JoinSet<()>,
        ep_tx: &mpsc::Sender<EndpointFeedback>,
        src_addr: SocketAddr,
        local_ip: Option<IpAddr>,
        packet: &[u8],
        resp_buf: &mut Vec<u8>,
    ) {
        let sockets = &self.sockets;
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
                if let Some(route) = sessions.get_mut(&ch) {
                    route.forward(SessionInput::ConnectionEvent(Box::new(conn_ev)));
                }
            }
            DatagramEvent::NewConnection(incoming) => {
                if tasks.len() >= self.server.config.max_concurrent_sessions.get() {
                    resp_buf.clear();
                    let transmit = endpoint.refuse(incoming, resp_buf);
                    send_raw_transmit(sockets, &transmit, resp_buf).await;
                    return;
                }

                resp_buf.clear();
                match endpoint.accept(incoming, now, resp_buf, None) {
                    Ok((ch, conn)) => {
                        let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
                        let (control, control_rx) = mpsc::channel(32);

                        let moqt_cfg = MoqtEngineConfig {
                            setup_timeout: self.server.config.setup_timeout,
                            max_auth_token_cache_size: 16 * 1024,
                            max_pending_video_groups: self.server.config.max_pending_video_groups,
                            ..Default::default()
                        };

                        let task = MoqSessionTask::new(
                            now,
                            ch,
                            src_addr,
                            conn,
                            self.server.config.webtransport_path.clone(),
                            moqt_cfg,
                            sockets.v4.clone(),
                            sockets.v6.clone(),
                            rx,
                            control_rx,
                            ep_tx.clone(),
                            self.server.center.clone(),
                            self.server.auth.clone(),
                            self.server.obs_hub.clone(),
                        );
                        let task = tasks.spawn(task.run());
                        sessions.insert(
                            ch,
                            SessionRoute {
                                task,
                                datagrams: tx,
                                control,
                                dropped: 0,
                            },
                        );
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

fn bind_dual_stack_udp(address: IpAddr, port: u16) -> io::Result<BoundMoqSockets> {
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
