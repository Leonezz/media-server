//! Dual-Stack UDP + RFC 6544/4571 `ICE-TCP` `WebRtcServer` with 3-level routing
//! (`SocketAddr` / `TcpConnId`, `ufrag`, and `TransactionId` `session_tag`) and typed
//! handlers for WHIP, WHEP (client-offer & server-offer), PATCH (Trickle ICE,
//! ICE Restart, WHEP Answer), and DELETE.

use futures::StreamExt;
use std::{
    future::pending,
    net::{IpAddr, SocketAddr},
};
use webrtc_signaling::{
    WebRtcSignaling,
    server::{self as signaling, Dispatcher},
};

use observability::ObservabilityHub;
use server_utils::{playback::Playback, tcp::TcpAcceptor};
use stream_center::stream_center::StreamCenterHandle;
use tokio::{
    net::{TcpListener, UdpSocket},
    sync::mpsc,
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, FailureCount, log_failure};

use crate::{
    cert::ServerCertificate,
    config::WebRtcServerConfig,
    errors::WebRtcServerResult,
    ice::ResolvedIceServer,
    session::{IncomingPacket, SessionNotify},
    transport::TransportId,
};
use webrtc_transport::{
    BoundUdpSockets, bind_dual_stack_tcp, bind_dual_stack_udp, resolve_ice_servers,
};

mod opening;
mod routes;
mod sessions;
use sessions::Sessions;
mod tcp;

use opening::{PendingOpens, SessionFactory};
use routes::SessionRoutes;
use tcp::{TcpMuxEvent, accept_tcp_opt, ice_tcp_connection};

pub struct WebRtcServer {
    config: WebRtcServerConfig,
    center: StreamCenterHandle,
    playback: Playback,
    obs_hub: ObservabilityHub,
}

/// Owns the actual bound sockets and signaling registrations until serving starts.
pub struct PreparedWebRtcServer {
    signaling: WebRtcSignaling,
    server: WebRtcServer,
    bindings: WebRtcBindings,
}

struct WebRtcBindings {
    resolved_ice_servers: Vec<ResolvedIceServer>,
    cert: ServerCertificate,
    udp_sockets: BoundUdpSockets,
    tcp_v4: Option<TcpListener>,
    tcp_v6: Option<TcpListener>,
    tcp_port: Option<crate::transport::TcpPorts>,
    active_candidate_ips: Vec<IpAddr>,
    dispatcher: Dispatcher,
}

impl PreparedWebRtcServer {
    pub fn with_playback(mut self, playback: Playback) -> Self {
        self.server.playback = playback;
        self
    }

    pub fn signaling(&self) -> WebRtcSignaling {
        self.signaling.clone()
    }
    pub fn bound_port(&self) -> u16 {
        self.bindings.udp_sockets.port
    }

    pub async fn run_until(self, shutdown: CancellationToken) -> WebRtcServerResult<()> {
        self.server.serve_until(self.bindings, shutdown).await
    }
}

impl WebRtcServer {
    pub fn new(config: WebRtcServerConfig, center: StreamCenterHandle) -> Self {
        Self {
            config,
            center,
            playback: Playback::default(),
            obs_hub: ObservabilityHub::noop(),
        }
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn prepare(self) -> WebRtcServerResult<PreparedWebRtcServer> {
        let cert = ServerCertificate::generate()?;
        let resolved_ice_servers =
            resolve_ice_servers(self.config.ice_mode, self.config.ice_servers.as_slice()).await;
        let udp_sockets = bind_dual_stack_udp(self.config.address, self.config.port)?;
        let udp_port = udp_sockets.port;

        use crate::{config::IceTcp, errors::WebRtcServerError, transport::TcpPorts};
        if self.config.require_dual_stack && (udp_sockets.v4.is_none() || udp_sockets.v6.is_none())
        {
            return Err(WebRtcServerError::Ice(
                "required dual-stack UDP unavailable".into(),
            ));
        }
        let bind_tcp = |port| {
            let (v4, v6, port) = bind_dual_stack_tcp(self.config.address, port)?;
            if self.config.require_dual_stack && (v4.is_none() || v6.is_none()) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    "required dual-stack TCP unavailable",
                ));
            }
            let ports = TcpPorts {
                v4: v4.as_ref().and(port),
                v6: v6.as_ref().and(port),
            };
            Ok((v4, v6, Some(ports)))
        };
        let (tcp_v4, tcp_v6, tcp_port) = match self.config.ice_tcp {
            IceTcp::Disabled => (None, None, None),
            policy => match bind_tcp(udp_port).or_else(|e| {
                if self.config.allow_tcp_fallback && e.kind() == std::io::ErrorKind::AddrInUse {
                    bind_tcp(0)
                } else {
                    Err(e)
                }
            }) {
                Ok(bound) => bound,
                Err(e) if policy == IceTcp::Required => return Err(e.into()),
                Err(e) => {
                    log_failure!(
                        WARN,
                        "webrtc.tcp.bind",
                        &e,
                        e.diagnostic_or("webrtc.tcp"),
                        "Optional ICE-TCP unavailable",
                        port = udp_port
                    );
                    (None, None, None)
                }
            },
        };

        let active_candidate_ips: Vec<IpAddr> = self
            .config
            .resolve_candidate_ips()
            .into_iter()
            .filter(|ip| {
                (ip.is_ipv4() && udp_sockets.v4.is_some())
                    || (ip.is_ipv6() && udp_sockets.v6.is_some())
            })
            .collect();

        if self.config.ice_tcp == IceTcp::Required
            && !active_candidate_ips
                .iter()
                .any(|ip| tcp_port.and_then(|p| p.for_ip(*ip)).is_some())
        {
            return Err(WebRtcServerError::Ice(
                "required ICE-TCP has no candidate".into(),
            ));
        }
        if active_candidate_ips.is_empty() {
            return Err(crate::errors::WebRtcServerError::Ice(
                "no candidate IP matches the bound sockets".into(),
            ));
        }
        let (signaling, dispatcher) = signaling::channel();
        let bindings = WebRtcBindings {
            cert,
            resolved_ice_servers,
            udp_sockets,
            tcp_v4,
            tcp_v6,
            tcp_port,
            active_candidate_ips,
            dispatcher,
        };
        Ok(PreparedWebRtcServer {
            signaling,
            server: self,
            bindings,
        })
    }

    async fn serve_until(
        self,
        bindings: WebRtcBindings,
        shutdown: CancellationToken,
    ) -> WebRtcServerResult<()> {
        let WebRtcBindings {
            cert,
            resolved_ice_servers,
            udp_sockets,
            tcp_v4,
            tcp_v6,
            tcp_port,
            active_candidate_ips,
            mut dispatcher,
        } = bindings;
        let udp_port = udp_sockets.port;
        tracing::info!(udp_port, ?tcp_port, ?active_candidate_ips, "WebRTC ready");
        let mut tcp_tasks = JoinSet::new();
        let mut tcp_v4 = tcp_v4.map(TcpAcceptor::new);
        let mut tcp_v6 = tcp_v6.map(TcpAcceptor::new);
        let (notify_tx, mut notify_rx) = mpsc::channel::<SessionNotify>(1024);
        let (tcp_ev_tx, mut tcp_ev_rx) = mpsc::channel::<TcpMuxEvent>(1024);

        let factory = SessionFactory {
            server: &self,
            cert: &cert,
            resolved_ice_servers: &resolved_ice_servers,
            candidate_ips: &active_candidate_ips,
            udp_sockets: &udp_sockets,
            tcp_port,
            notify_tx,
        };
        let mut pending_opens = PendingOpens::default();
        let mut routes = SessionRoutes::default();
        routes.events = self.obs_hub.events();
        let mut sessions = Sessions::default();
        let mut next_conn_id = 1u64;
        let mut alloc_tcp_conn_id = || {
            let id = next_conn_id;
            next_conn_id = next_conn_id.wrapping_add(1).max(1);
            id
        };
        let mut read_failures_v4 = FailureCount::default();
        let mut read_failures_v6 = FailureCount::default();
        let mut recv_buf_v4 = vec![0u8; 65536];
        let mut recv_buf_v6 = if udp_sockets.v6.is_some() {
            vec![0u8; 65536]
        } else {
            Vec::new()
        };

        let shutdown = shutdown.child_token();
        let result = loop {
            tokio::select! {
                _ = shutdown.cancelled() => break Ok(()),
                Some(result) = sessions.tasks.join_next_with_id() => sessions.ended(&mut routes,result),
                Some(done) = sessions.cleanup.next() => sessions.released(&mut routes, done),
                Some(result) = tcp_tasks.join_next() => {
                    if let Err(err) = result {
                        yams_diagnostics::log_task_exit!("webrtc.ice_tcp", &err);
                    }
                }
                recv4 = recv_udp_opt(udp_sockets.v4.as_deref(), &mut recv_buf_v4) => {
                    match recv4 {
                        Ok((n, src_addr)) => {
                            sessions.install_ready(&mut routes, &mut pending_opens, &shutdown);
                            routes.dispatch_packet(
                                IncomingPacket {
                                    transport_id: TransportId::UdpV4,
                                    src_addr,
                                    tcp_tx: None,
                                    data: recv_buf_v4[..n].to_vec(),
                                },
                                &mut notify_rx,
                            );
                        }
                        Err(err) => {
                            if let Some(count) = read_failures_v4.record_at(std::time::Instant::now()) {
                                log_failure!(WARN, "webrtc.udp.receive", &err, err.diagnostic_or("webrtc.udp"),
                                    "UDP receive failed", ipv6 = false, count = count);
                            }
                        }
                    }
                }
                recv6 = recv_udp_opt(udp_sockets.v6.as_deref(), &mut recv_buf_v6) => {
                    match recv6 {
                        Ok((n, src_addr)) => {
                            sessions.install_ready(&mut routes, &mut pending_opens, &shutdown);
                            routes.dispatch_packet(
                                IncomingPacket {
                                    transport_id: TransportId::UdpV6,
                                    src_addr,
                                    tcp_tx: None,
                                    data: recv_buf_v6[..n].to_vec(),
                                },
                                &mut notify_rx,
                            );
                        }
                        Err(err) => {
                            if let Some(count) = read_failures_v6.record_at(std::time::Instant::now()) {
                                log_failure!(WARN, "webrtc.udp.receive", &err, err.diagnostic_or("webrtc.udp"),
                                    "UDP receive failed", ipv6 = true, count = count);
                            }
                        }
                    }
                }
                accepted = async {
                    tokio::select! {
                        v4 = accept_tcp_opt(tcp_v4.as_mut()) => v4,
                        v6 = accept_tcp_opt(tcp_v6.as_mut()) => v6,
                    }
                }, if tcp_tasks.len()<1024 => {
                    match accepted {
                        Ok((stream,peer_addr)) => {
                            let conn_id = alloc_tcp_conn_id();
                            tcp_tasks.spawn(ice_tcp_connection(conn_id,stream,peer_addr,tcp_ev_tx.clone()));
                        }
                        Err(err) => break Err(err.into()),
                    }
                }
                Some(tcp_ev) = tcp_ev_rx.recv() => {
                    match tcp_ev {
                        TcpMuxEvent::Packet(pkt) => {
                            sessions.install_ready(&mut routes, &mut pending_opens, &shutdown);
                            routes.dispatch_packet(pkt, &mut notify_rx);
                        }
                        TcpMuxEvent::Closed(conn_id) => {
                            routes.tcp_closed(conn_id);
                        }
                    }
                }
                (tag, ready) = pending_opens.next() => sessions.install(&mut routes,tag,ready,shutdown.clone()),
                Some(command) = dispatcher.recv() => {
                    sessions.install_ready(&mut routes, &mut pending_opens, &shutdown);
                    sessions.dispatch(command,&mut routes,&mut pending_opens,&factory,&shutdown);
                }
                Some(notify) = notify_rx.recv() => {
                    routes.handle_session_notify(notify);
                }
            }
        };
        shutdown.cancel();
        // Release signaling first, then close all command senders so session cleanup runs.
        drop((dispatcher, tcp_v4, tcp_v6));
        // Settle every offer before dropping its resources. An HTTP claim
        // that already won still gets the normal session shutdown path.
        while let Some((tag, ready)) = pending_opens.settle().await {
            sessions.install(&mut routes, tag, ready, shutdown.clone());
        }
        drop(pending_opens);
        tcp_tasks.shutdown().await;
        while let Some(result) = sessions.tasks.join_next_with_id().await {
            sessions.ended(&mut routes, result);
        }
        while let Some(done) = sessions.cleanup.next().await {
            sessions.released(&mut routes, done);
        }
        result
    }
}

async fn recv_udp_opt(
    sock: Option<&UdpSocket>,
    buf: &mut [u8],
) -> std::io::Result<(usize, SocketAddr)> {
    match sock {
        Some(s) => s.recv_from(buf).await,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::IceTcp;
    use stream_center::stream_center::StreamCenter;
    #[tokio::test]
    async fn tcp_fallback_is_explicit_and_uses_the_listener_port() {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let center = StreamCenter::new();
        let prepare = |allow_tcp_fallback| {
            WebRtcServer::new(
                WebRtcServerConfig {
                    ice_tcp: IceTcp::Required,
                    allow_tcp_fallback,
                    address: addr.ip(),
                    port: addr.port(),
                    ..Default::default()
                },
                center.handle(),
            )
            .prepare()
        };
        assert!(prepare(false).await.is_err());
        let prepared = prepare(true).await.unwrap();
        let bound = &prepared.bindings;
        assert_eq!(prepared.bound_port(), addr.port());
        let actual = bound.tcp_v4.as_ref().unwrap().local_addr().unwrap().port();
        assert_ne!(actual, addr.port());
        assert_eq!(bound.tcp_port.unwrap().v4, Some(actual));
    }
    #[tokio::test]
    async fn unavailable_secondary_family_never_advertises_tcp() {
        let Ok(tcp) = TcpListener::bind("[::1]:0").await else {
            return;
        };
        let port = tcp.local_addr().unwrap().port();
        let center = StreamCenter::new();
        let prepared = WebRtcServer::new(
            WebRtcServerConfig {
                address: "127.0.0.1".parse().unwrap(),
                port,
                candidate_ips: "127.0.0.1,::1".parse().unwrap(),
                ..Default::default()
            },
            center.handle(),
        )
        .prepare()
        .await
        .unwrap();
        let bound = &prepared.bindings;
        assert!(bound.tcp_v6.is_none());
        assert_eq!(bound.tcp_port.unwrap().v6, None);
        let candidates = crate::negotiate::build_local_candidates(
            &bound.active_candidate_ips,
            port,
            bound.tcp_port,
        );
        assert_eq!(candidates.len(), bound.active_candidate_ips.len() + 1);
    }
}
