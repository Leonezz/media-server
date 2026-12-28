use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Instant,
};

use moq_quinn_proto::{ConnectionHandle, DatagramEvent, Endpoint, EndpointConfig, ServerConfig};
use observability::ObservabilityHub;
use server_utils::{auth::AdmissionService, playback::Playback};
use socket2::{Domain, Protocol, Socket, Type};
use stream_center::stream_center::StreamCenterHandle;
use tokio::{
    net::UdpSocket,
    sync::{Semaphore, mpsc},
    task::JoinSet,
    time,
};
use tokio_util::{bytes::BytesMut, sync::CancellationToken};
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure, reason};

use crate::{
    cert::{DynamicMoqCertResolver, MoqCertHashesHandle, Rotation, build_quic_server_config},
    config::MoqServerConfig,
    engine::moqt_engine::MoqtEngineConfig,
    errors::{DatagramError, MoqServerError, MoqServerResult},
    session::{EndpointFeedback, MoqSessionTask, ObjectRouter, SessionInput, Timelines},
};

const SESSION_CHANNEL_CAPACITY: usize = 1024;
const UDP_SOCKET_BUF_SIZE: usize = 4 * 1024 * 1024;

struct SessionRoute {
    task: tokio::task::AbortHandle,
    datagrams: mpsc::Sender<SessionInput>,
    control: mpsc::Sender<moq_quinn_proto::ConnectionEvent>,
    dropped: FailureCount,
}

impl SessionRoute {
    fn forward(&mut self, input: SessionInput) {
        match self.datagrams.try_send(input) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                if let Some(dropped) = self.dropped.record() {
                    tracing::warn!(
                        operation = "moq.route",
                        code = "moq.datagram_queue_full",
                        dropped,
                        "MoQ session datagram queue full"
                    );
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
        endpoint.handle_event(handle, moq_quinn_proto::EndpointEvent::drained());
    }
}

#[derive(Clone)]
pub(crate) struct BoundMoqSockets {
    v4: Option<Arc<UdpSocket>>,
    v6: Option<Arc<UdpSocket>>,
    port: u16,
}

pub struct MoqServer {
    config: MoqServerConfig,
    center: StreamCenterHandle,
    obs_hub: ObservabilityHub,
    auth: AdmissionService,
    playback: Playback,
    timelines: Timelines,
}

pub struct PreparedMoqServer {
    server: MoqServer,
    quic_server_cfg: Arc<ServerConfig>,
    cert_resolver: Arc<DynamicMoqCertResolver>,
    sockets: BoundMoqSockets,
    object_sockets: Option<BoundMoqSockets>,
    capacity: Arc<Semaphore>,
}

impl MoqServer {
    pub fn new(
        config: MoqServerConfig,
        center: StreamCenterHandle,
        auth: AdmissionService,
    ) -> Self {
        Self {
            timelines: Timelines::new(config.max_concurrent_sessions),
            config,
            center,
            obs_hub: ObservabilityHub::noop(),
            playback: Playback::default(),
            auth,
        }
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn prepare(self, startup: &CancellationToken) -> MoqServerResult<PreparedMoqServer> {
        if self.config.has_port_conflict() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "duplicate MoQ ports",
            ))
            .ctx(MoqServerError::Bind, |error| {
                frame!("moq.udp.bind", port = self.config.port).with_reason(error.diagnostic())
            });
        }
        let (quic, cert_resolver) = tokio::select! {
            biased;
            _ = startup.cancelled() => return Err(MoqServerError::Cancelled),
            prepared = build_quic_server_config(&self.config) => prepared?,
        };
        Instant::now()
            .checked_add(self.config.setup_timeout)
            .ok_or(moq_proto::errors::MoqProtoError::TimeoutOverflow("setup"))
            .ctx(MoqServerError::QuicConfig, |_| {
                frame!("moq.setup").with_reason(reason!("moq.setup_overflow"))
            })?;
        let bind = |port| {
            let result = bind_dual_stack_udp(self.config.address, port);
            result.ctx(MoqServerError::Bind, |error| {
                frame!(
                    "moq.udp.bind",
                    ipv6 = self.config.address.is_ipv6(),
                    port = port
                )
                .with_reason(error.diagnostic())
            })
        };
        // Bind fixed ports first so an ephemeral allocation cannot claim the other listener.
        let (sockets, object_sockets) = match (self.config.port, self.config.object_relay_port) {
            (0, Some(port)) => {
                let objects = bind(port)?;
                (bind(0)?, Some(objects))
            }
            (port, objects) => (bind(port)?, objects.map(bind).transpose()?),
        };
        let capacity = Arc::new(Semaphore::new(
            self.config
                .max_concurrent_sessions
                .get()
                .min(Semaphore::MAX_PERMITS),
        ));
        if startup.is_cancelled() {
            return Err(MoqServerError::Cancelled);
        }
        Ok(PreparedMoqServer {
            server: self,
            quic_server_cfg: Arc::new(quic),
            cert_resolver,
            sockets,
            object_sockets,
            capacity,
        })
    }
}

impl PreparedMoqServer {
    pub fn with_playback(mut self, playback: Playback) -> Self {
        self.server.playback = playback;
        self
    }

    pub fn bound_port(&self) -> u16 {
        self.sockets.port
    }

    /// The actual UDP port for opaque MOQT objects, if enabled.
    pub fn object_relay_port(&self) -> Option<u16> {
        self.object_sockets.as_ref().map(|sockets| sockets.port)
    }

    pub fn cert_hashes_handle(&self) -> MoqCertHashesHandle {
        self.cert_resolver.hashes_handle()
    }

    pub async fn run_until(self, shutdown: CancellationToken) -> MoqServerResult<()> {
        // Only the MoQ endpoints share this cancellation scope. A listener
        // failure must not cancel the supervisor's other protocol services.
        let stop = shutdown.child_token();
        let result = if let Some(objects) = &self.object_sockets {
            let router = ObjectRouter::new(
                self.server.auth.clone(),
                self.server.config.max_concurrent_sessions,
            );
            let (media, objects) = tokio::join!(
                self.run_endpoint(&self.sockets, None, &stop),
                self.run_endpoint(objects, Some(router), &stop),
            );
            media.and(objects)
        } else {
            self.run_endpoint(&self.sockets, None, &stop).await
        };
        self.server.timelines.shutdown().await;
        result
    }

    async fn run_endpoint(
        &self,
        sockets: &BoundMoqSockets,
        mut router: Option<ObjectRouter>,
        shutdown: &CancellationToken,
    ) -> MoqServerResult<()> {
        // Also stop the sibling if the initial certificate check fails.
        let stop_receiving = shutdown.drop_guard_ref();
        tracing::info!(
            object_relay = router.is_some(),
            "MoqServer listening on UDP port={} (ephemeral_cert={}, sha256={:?})",
            sockets.port,
            self.cert_resolver.is_ephemeral(),
            self.cert_resolver.hashes_handle().current_sha256_hashes()
        );

        let mut endpoint = Endpoint::new(
            Arc::new(EndpointConfig::default()),
            Some(self.quic_server_cfg.clone()),
            true,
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
        let mut failures = EndpointFailures::default();
        let mut recv4 = ReceiveFailures::default();
        let mut recv6 = ReceiveFailures::default();

        let mut rotation = Rotation::default();
        // The media listener alone rotates the shared certificate.
        let mut maintain_at = time::Instant::now();
        if router.is_none() {
            maintain_at += rotation.maintain(&self.cert_resolver, std::time::SystemTime::now())?;
        }
        let shutdown_result = loop {
            let result = tokio::select! {
                _ = shutdown.cancelled() => break Ok(()),
                Some(result) = tasks.join_next_with_id() => {
                    reap_session(&mut endpoint, &mut sessions, result);
                    continue;
                }
                result = recv4.recv(sockets.v4.as_deref(), &mut recv_buf_v4, false) => {
                    result.map(|(n, peer)| (peer, IpAddr::V4(Ipv4Addr::UNSPECIFIED), &recv_buf_v4[..n]))
                }
                result = recv6.recv(sockets.v6.as_deref(), &mut recv_buf_v6, true) => {
                    result.map(|(n, peer)| (peer, IpAddr::V6(Ipv6Addr::UNSPECIFIED), &recv_buf_v6[..n]))
                }
                Some(fb) = ep_rx.recv() => {
                    let Some(route) = sessions.get(&fb.handle).filter(|r| r.task.id() == fb.generation) else {
                        continue;
                    };
                    let drained = fb.event.is_drained();
                    if let Some(event) = endpoint.handle_event(fb.handle, fb.event)
                        && let Err(mpsc::error::TrySendError::Full(_)) = route.control.try_send(event)
                    {
                        tracing::warn!(operation = "moq.route", code = "moq.control_queue_full",
                            task_id = %fb.generation, "Terminating congested MoQ control path");
                        route.task.abort();
                    }
                    if drained {
                        sessions.remove(&fb.handle);
                    }
                    continue;
                }
                () = async {
                    if let Some(router) = &mut router {
                        router.advance().await;
                    }
                }, if router.is_some() => continue,
                _ = time::sleep_until(maintain_at), if router.is_none() => {
                    match rotation.maintain(&self.cert_resolver, std::time::SystemTime::now()) {
                        Ok(delay) => maintain_at = time::Instant::now() + delay,
                        Err(error) => break Err(error),
                    }
                    continue;
                }
            };
            let (peer, local_ip, packet) = match result {
                Ok(packet) => packet,
                Err(error) => break Err(error),
            };
            // A datagram and the sibling's stop signal can be ready together.
            if shutdown.is_cancelled() {
                break Ok(());
            }
            self.handle_incoming_datagram(
                sockets,
                router.as_mut(),
                &mut endpoint,
                &mut sessions,
                &mut tasks,
                &ep_tx,
                peer,
                Some(local_ip),
                packet,
                &mut resp_buf,
                &mut failures,
            )
            .await;
        };
        // Session cleanup can wait for the stream center. Stop both listeners
        // before waiting for either endpoint to drain.
        drop(stop_receiving);
        // Closing each session input lets its own task release stream subscriptions.
        drop(sessions);
        drop(ep_rx);
        while let Some(result) = tasks.join_next().await {
            if let Err(err) = result {
                yams_diagnostics::log_task_exit!("moq.shutdown", &err);
            }
        }
        if let Some(router) = router {
            router.shutdown().await;
        }
        shutdown_result
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_incoming_datagram(
        &self,
        sockets: &BoundMoqSockets,
        router: Option<&mut ObjectRouter>,
        endpoint: &mut Endpoint,
        sessions: &mut SessionRoutes,
        tasks: &mut JoinSet<()>,
        ep_tx: &mpsc::Sender<EndpointFeedback>,
        src_addr: SocketAddr,
        local_ip: Option<IpAddr>,
        packet: &[u8],
        resp_buf: &mut Vec<u8>,
        failures: &mut EndpointFailures,
    ) {
        let now = Instant::now();
        resp_buf.clear();
        let data = BytesMut::from(packet);

        let Some(event) = endpoint.handle(now, src_addr, local_ip, None, data, resp_buf) else {
            return;
        };

        match event {
            DatagramEvent::Response(transmit) => {
                sockets.send(&transmit, resp_buf, &mut failures.sends).await;
            }
            DatagramEvent::ConnectionEvent(ch, conn_ev) => {
                if let Some(route) = sessions.get_mut(&ch) {
                    route.forward(SessionInput::ConnectionEvent(Box::new(conn_ev)));
                }
            }
            DatagramEvent::NewConnection(incoming) => {
                let permit = self
                    .capacity
                    .clone()
                    .try_acquire_owned()
                    .ok()
                    .filter(|_| router.as_ref().is_none_or(|r| r.has_capacity()));
                let Some(permit) = permit else {
                    resp_buf.clear();
                    if let Some(count) = failures.refused.record() {
                        tracing::warn!(
                            operation = "moq.accept",
                            code = "moq.session_limit",
                            count,
                            limit = self.server.config.max_concurrent_sessions.get(),
                            "MoQ connection refused"
                        );
                    }
                    let transmit = endpoint.refuse(incoming, resp_buf);
                    sockets.send(&transmit, resp_buf, &mut failures.sends).await;
                    return;
                };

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
                            sockets.clone(),
                            rx,
                            control_rx,
                            ep_tx.clone(),
                            self.server.center.clone(),
                            self.server.auth.clone(),
                            self.server.playback.clone(),
                            self.server.timelines.clone(),
                            self.server.obs_hub.clone(),
                            router.map(|r| r.register(src_addr)),
                        );
                        let task = tasks.spawn(async move {
                            let _permit = permit;
                            task.run().await;
                        });
                        sessions.insert(
                            ch,
                            SessionRoute {
                                task,
                                datagrams: tx,
                                control,
                                dropped: FailureCount::default(),
                            },
                        );
                    }
                    Err(err) => {
                        if let Some(count) = failures.accept.record() {
                            log_failure!(
                                DEBUG,
                                "moq.accept",
                                &err.cause,
                                moq_proto::connection_driver::ConnectionClose::from_error(
                                    &err.cause
                                )
                                .reason(),
                                "QUIC connection not accepted",
                                count = count
                            );
                        }
                        if let Some(transmit) = err.response {
                            sockets.send(&transmit, resp_buf, &mut failures.sends).await;
                        }
                    }
                }
            }
        }
    }
}

impl BoundMoqSockets {
    // Quinn retries lost data. A failed datagram must not take down unrelated
    // connections or be mistaken for a successful socket write.
    pub(crate) async fn send(
        &self,
        transmit: &moq_quinn_proto::Transmit,
        buf: &[u8],
        failures: &mut FailureCount,
    ) {
        if let Err(error) = self.send_one(transmit, buf).await
            && let Some(count) = failures.record()
        {
            log_failure!(
                WARN,
                "moq.udp.send",
                &error,
                error.reason(),
                "MoQ datagram was not sent",
                ipv6 = transmit.destination.is_ipv6(),
                bytes = transmit.size,
                count = count
            );
        }
    }

    async fn send_one(
        &self,
        transmit: &moq_quinn_proto::Transmit,
        buf: &[u8],
    ) -> Result<(), DatagramError> {
        let socket = if transmit.destination.is_ipv6() {
            &self.v6
        } else {
            &self.v4
        };
        let socket = socket.as_ref().ok_or(DatagramError::MissingSocket)?;
        let payload = buf
            .get(..transmit.size)
            .ok_or(DatagramError::InvalidBuffer)?;
        let sent = socket.send_to(payload, transmit.destination).await?;
        DatagramError::check_size(sent, transmit.size)
    }
}

#[derive(Default)]
struct EndpointFailures {
    sends: FailureCount,
    refused: FailureCount,
    accept: FailureCount,
}

#[derive(Default)]
struct ReceiveFailures {
    errors: FailureCount,
    retry_at: Option<time::Instant>,
}

impl ReceiveFailures {
    fn handle(&mut self, error: io::Error, ipv6: bool) -> MoqServerResult<()> {
        use io::ErrorKind::*;
        if !matches!(
            error.kind(),
            WouldBlock
                | Interrupted
                | TimedOut
                | ConnectionRefused
                | ConnectionReset
                | ConnectionAborted
                | NetworkUnreachable
                | HostUnreachable
                | NetworkDown
        ) {
            return Err(error).ctx(MoqServerError::Receive, |e| {
                frame!("moq.udp.receive", ipv6).with_reason(e.diagnostic())
            });
        }
        if let Some(count) = self.errors.record() {
            log_failure!(
                WARN,
                "moq.udp.receive",
                &error,
                error.diagnostic_or("moq.receive"),
                "Transient MoQ socket failure",
                ipv6 = ipv6,
                count = count
            );
        }
        // Keep the retry deadline outside the select future so another ready
        // socket cannot restart the delay or induce a hot error loop.
        self.retry_at = Some(time::Instant::now() + std::time::Duration::from_millis(10));
        Ok(())
    }

    async fn recv(
        &mut self,
        socket: Option<&UdpSocket>,
        buf: &mut [u8],
        ipv6: bool,
    ) -> MoqServerResult<(usize, SocketAddr)> {
        let Some(socket) = socket else {
            return std::future::pending().await;
        };
        loop {
            if let Some(deadline) = self.retry_at {
                time::sleep_until(deadline).await;
                self.retry_at = None;
            }
            match socket.recv_from(buf).await {
                Ok(packet) => return Ok(packet),
                Err(error) => self.handle(error, ipv6)?,
            }
        }
    }
}

fn optional_socket(addr: SocketAddr) -> Option<Arc<UdpSocket>> {
    match bind_single_udp(addr) {
        Ok(socket) => Some(Arc::new(socket)),
        Err(error) => {
            log_failure!(
                WARN,
                "moq.udp.optional_bind",
                &error,
                error.diagnostic_or("moq.bind"),
                "MoQ listener is serving only the primary address family",
                ipv6 = addr.is_ipv6(),
                port = addr.port()
            );
            None
        }
    }
}

fn bind_single_udp(addr: SocketAddr) -> io::Result<UdpSocket> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        sock.set_only_v6(true)?;
    }
    for (receive, result) in [
        (true, sock.set_recv_buffer_size(UDP_SOCKET_BUF_SIZE)),
        (false, sock.set_send_buffer_size(UDP_SOCKET_BUF_SIZE)),
    ] {
        if let Err(error) = result {
            log_failure!(
                WARN,
                "moq.udp.buffer",
                &error,
                error.diagnostic_or("moq.socket_buffer"),
                "Using the OS socket buffer size",
                ipv6 = addr.is_ipv6(),
                receive = receive,
                requested = UDP_SOCKET_BUF_SIZE
            );
        }
    }
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    UdpSocket::from_std(sock.into())
}

fn bind_dual_stack_udp(address: IpAddr, port: u16) -> io::Result<BoundMoqSockets> {
    let primary = Arc::new(bind_single_udp(SocketAddr::new(address, port))?);
    let port = primary.local_addr()?.port();
    let secondary = if address.is_unspecified() {
        let other = if address.is_ipv4() {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        } else {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        };
        optional_socket(SocketAddr::new(other, port))
    } else {
        None
    };
    let (v4, v6) = if address.is_ipv4() {
        (Some(primary), secondary)
    } else {
        (secondary, Some(primary))
    };
    Ok(BoundMoqSockets { v4, v6, port })
}

#[cfg(test)]
mod datagram_tests {
    use super::*;

    #[tokio::test]
    async fn losing_a_listener_stops_its_sibling_without_cancelling_the_supervisor() {
        let supervisor = CancellationToken::new();
        let stop = supervisor.child_token();
        let center = stream_center::stream_center::StreamCenter::new();
        let config = MoqServerConfig {
            address: Ipv4Addr::LOCALHOST.into(),
            port: 0,
            object_relay_port: Some(0),
            ..Default::default()
        };
        let auth = AdmissionService::local_development();
        let router = ObjectRouter::new(auth.clone(), config.max_concurrent_sessions);
        let server = MoqServer::new(config, center.handle(), auth)
            .prepare(&supervisor)
            .await
            .unwrap();
        let objects =
            server.run_endpoint(server.object_sockets.as_ref().unwrap(), Some(router), &stop);
        tokio::pin!(objects);
        {
            let media = server.run_endpoint(&server.sockets, None, &stop);
            tokio::select! {
                biased;
                result = &mut objects => panic!("object listener exited early: {result:?}"),
                result = media => panic!("media listener exited early: {result:?}"),
                // Drop just the media receive loop after polling both endpoints.
                () = std::future::ready(()) => {}
            }
        }
        assert!(stop.is_cancelled());
        assert!(!supervisor.is_cancelled());
        time::timeout(std::time::Duration::from_secs(1), objects)
            .await
            .expect("object listener did not stop")
            .unwrap();
    }

    #[tokio::test]
    async fn unavailable_secondary_keeps_the_primary_socket_usable() {
        let Ok(occupied) = bind_single_udp((Ipv6Addr::UNSPECIFIED, 0).into()) else {
            return;
        };
        let port = occupied.local_addr().unwrap().port();
        let sockets = bind_dual_stack_udp(Ipv4Addr::UNSPECIFIED.into(), port).unwrap();
        assert!(sockets.v6.is_none());
        assert_eq!(
            sockets.v4.as_ref().unwrap().local_addr().unwrap().port(),
            port
        );
        drop((sockets, occupied));
        let sockets = bind_dual_stack_udp(Ipv6Addr::UNSPECIFIED.into(), port).unwrap();
        assert!(sockets.v6.is_some() && sockets.v4.is_some());
    }

    #[tokio::test]
    async fn transmit_validates_family_buffer_and_actual_length() {
        let sockets = bind_dual_stack_udp(Ipv4Addr::LOCALHOST.into(), 0).unwrap();
        let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut tx = moq_quinn_proto::Transmit {
            destination: peer.local_addr().unwrap(),
            ecn: None,
            size: 3,
            segment_size: None,
            src_ip: None,
        };
        assert!(matches!(
            sockets.send_one(&tx, b"x").await,
            Err(DatagramError::InvalidBuffer)
        ));
        assert!(matches!(
            DatagramError::check_size(2, 3),
            Err(DatagramError::ShortWrite(2))
        ));
        sockets.send_one(&tx, b"abc-not-sent").await.unwrap();
        let mut buf = [0; 16];
        let (n, _) = time::timeout(std::time::Duration::from_secs(1), peer.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..n], b"abc");

        tx.destination = (Ipv6Addr::LOCALHOST, tx.destination.port()).into();
        assert!(matches!(
            sockets.send_one(&tx, b"abc").await,
            Err(DatagramError::MissingSocket)
        ));
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);
        let mut failures = FailureCount::default();
        for _ in 0..7 {
            sockets.send(&tx, b"abc", &mut failures).await;
        }
        assert_eq!(failures.total(), 7);
        let output = logs.contents();
        assert_eq!(
            output
                .lines()
                .filter(|s| s.contains("moq.udp.missing_socket"))
                .count(),
            3,
            "{output}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn transient_receive_retry_survives_select_cancellation_and_fatal_errors_propagate() {
        let mut failures = ReceiveFailures::default();
        failures
            .handle(io::ErrorKind::ConnectionReset.into(), false)
            .unwrap();
        let retry = failures.retry_at.unwrap();
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut buf = [0; 8];
        tokio::select! {
            biased;
            _ = failures.recv(Some(&socket), &mut buf, false) => panic!("retry ran too early"),
            _ = std::future::ready(()) => {}
        }
        assert!(retry > time::Instant::now());
        assert_eq!(failures.retry_at, Some(retry));
        let error = failures
            .handle(
                io::Error::new(io::ErrorKind::PermissionDenied, "PRIVATE"),
                true,
            )
            .unwrap_err();
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "io.permission_denied");
        assert!(report.to_string().contains("ipv6=true"));
        assert!(!format!("{error:?} {report}").contains("PRIVATE"));
        assert!(yams_diagnostics::find_source::<io::Error>(&error).is_some());
    }
}
