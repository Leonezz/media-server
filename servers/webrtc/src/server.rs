//! Dual-Stack UDP + RFC 6544/4571 `ICE-TCP` `WebRtcServer` with 3-level routing
//! (`SocketAddr` / `TcpConnId`, `ufrag`, and `TransactionId` `session_tag`) and typed
//! `ServiceBus` handlers for WHIP, WHEP (client-offer & server-offer), PATCH (Trickle ICE,
//! ICE Restart, WHEP Answer), and DELETE.

use std::{
    future::pending,
    net::{IpAddr, SocketAddr},
};

use observability::ObservabilityHub;
use server_utils::{
    auth::ResourceAction,
    contracts::webrtc::{
        WebRtcDeleteSessionRequest, WebRtcDeleteSessionResponse, WebRtcPatchSessionRequest,
        WebRtcSelectLayerRequest, WhepPlayRequest, WhipPublishRequest,
    },
    service_bus::{ServiceBus, ServiceReceiver},
};
use stream_center::stream_center::StreamCenterHandle;
use stream_types::LayerSelection;
use tokio::{
    net::{TcpListener, UdpSocket},
    sync::mpsc,
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use crate::{
    cert::ServerCertificate,
    config::WebRtcServerConfig,
    errors::WebRtcServerResult,
    ice::ResolvedIceServer,
    session::{IncomingPacket, SessionCommand, SessionNotify},
    transport::{
        BoundUdpSockets, TransportId, bind_dual_stack_tcp, bind_dual_stack_udp, resolve_ice_servers,
    },
};

mod opening;
mod routes;
mod tcp;

use opening::{PendingOpens, SessionFactory};
use routes::SessionRoutes;
use tcp::{TcpMuxEvent, accept_tcp_opt, ice_tcp_connection};

pub struct WebRtcServer {
    config: WebRtcServerConfig,
    resolved_ice_servers: Vec<ResolvedIceServer>,
    cert: ServerCertificate,
    center: StreamCenterHandle,
    service_bus: ServiceBus,
    obs_hub: ObservabilityHub,
}

/// Owns the actual bound sockets and signaling registrations until serving starts.
pub struct PreparedWebRtcServer {
    server: WebRtcServer,
    bindings: WebRtcBindings,
}

struct WebRtcBindings {
    udp_sockets: BoundUdpSockets,
    tcp_v4: Option<TcpListener>,
    tcp_v6: Option<TcpListener>,
    tcp_port: Option<u16>,
    active_candidate_ips: Vec<IpAddr>,
    whip_rx: ServiceReceiver<WhipPublishRequest>,
    whep_rx: ServiceReceiver<WhepPlayRequest>,
    patch_rx: ServiceReceiver<WebRtcPatchSessionRequest>,
    layer_rx: ServiceReceiver<WebRtcSelectLayerRequest>,
    del_rx: ServiceReceiver<WebRtcDeleteSessionRequest>,
}

impl PreparedWebRtcServer {
    pub fn bound_port(&self) -> u16 {
        self.bindings.udp_sockets.port
    }

    pub async fn run_until(self, shutdown: CancellationToken) -> WebRtcServerResult<()> {
        self.server.serve_until(self.bindings, shutdown).await
    }
}

impl WebRtcServer {
    pub fn new(
        config: WebRtcServerConfig,
        center: StreamCenterHandle,
        service_bus: ServiceBus,
    ) -> WebRtcServerResult<Self> {
        let cert = ServerCertificate::generate()?;
        tracing::info!("WebRtcServer initialized");
        Ok(Self {
            config,
            resolved_ice_servers: Vec::new(),
            cert,
            center,
            service_bus,
            obs_hub: ObservabilityHub::noop(),
        })
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn run(self) -> WebRtcServerResult<()> {
        self.prepare()
            .await?
            .run_until(CancellationToken::new())
            .await
    }

    pub async fn prepare(mut self) -> WebRtcServerResult<PreparedWebRtcServer> {
        // The signaling and UDP dispatch loop must never wait on a per-session DNS lookup.
        self.resolved_ice_servers =
            resolve_ice_servers(self.config.ice_mode, &self.config.ice_servers).await;
        let udp_sockets = bind_dual_stack_udp(&self.config.address, self.config.port)?;
        let udp_port = udp_sockets.port;

        let (tcp_v4, tcp_v6, tcp_port) = if self.config.enable_tcp {
            match bind_dual_stack_tcp(&self.config.address, udp_port)
                .or_else(|_| bind_dual_stack_tcp(&self.config.address, 0))
            {
                Ok((l4, l6, port)) => (l4, l6, port),
                Err(err) => {
                    tracing::warn!("WebRtcServer failed to bind ICE-TCP listener: {}", err);
                    (None, None, None)
                }
            }
        } else {
            (None, None, None)
        };

        let active_candidate_ips: Vec<IpAddr> = self
            .config
            .effective_candidate_ips()
            .iter()
            .copied()
            .filter(|ip| {
                (ip.is_ipv4() && udp_sockets.v4.is_some())
                    || (ip.is_ipv6() && udp_sockets.v6.is_some())
            })
            .collect();

        let bindings = WebRtcBindings {
            udp_sockets,
            tcp_v4,
            tcp_v6,
            tcp_port,
            active_candidate_ips,
            whip_rx: self.service_bus.register().await?,
            whep_rx: self.service_bus.register().await?,
            patch_rx: self.service_bus.register().await?,
            layer_rx: self.service_bus.register().await?,
            del_rx: self.service_bus.register().await?,
        };
        Ok(PreparedWebRtcServer {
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
            udp_sockets,
            tcp_v4,
            tcp_v6,
            tcp_port,
            active_candidate_ips,
            mut whip_rx,
            mut whep_rx,
            mut patch_rx,
            mut layer_rx,
            mut del_rx,
        } = bindings;
        let udp_port = udp_sockets.port;
        tracing::info!(udp_port, ?tcp_port, ?active_candidate_ips, "WebRTC ready");
        let mut tcp_tasks = JoinSet::new();
        let (notify_tx, mut notify_rx) = mpsc::unbounded_channel::<SessionNotify>();
        let (tcp_ev_tx, mut tcp_ev_rx) = mpsc::channel::<TcpMuxEvent>(1024);

        let factory = SessionFactory {
            server: &self,
            candidate_ips: &active_candidate_ips,
            udp_sockets: &udp_sockets,
            tcp_port,
            notify_tx,
        };
        let mut pending_opens = PendingOpens::default();
        let mut routes = SessionRoutes::default();
        let mut session_tasks = JoinSet::new();
        let mut next_conn_id = 1u64;
        let mut alloc_tcp_conn_id = || {
            let id = next_conn_id;
            next_conn_id = next_conn_id.wrapping_add(1).max(1);
            id
        };
        let mut recv_buf_v4 = vec![0u8; 65536];
        let mut recv_buf_v6 = if udp_sockets.v6.is_some() {
            vec![0u8; 65536]
        } else {
            Vec::new()
        };

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                Some(result) = session_tasks.join_next() => {
                    if let Err(err) = result {
                        tracing::warn!(%err, "WebRTC session task failed");
                    }
                }
                Some(result) = tcp_tasks.join_next() => {
                    if let Err(err) = result {
                        tracing::warn!(%err, "ICE TCP task failed");
                    }
                }
                recv4 = recv_udp_opt(udp_sockets.v4.as_deref(), &mut recv_buf_v4) => {
                    match recv4 {
                        Ok((n, src_addr)) => {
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
                            tracing::warn!("WebRtcServer UDPv4 recv_from error: {}", err);
                        }
                    }
                }
                recv6 = recv_udp_opt(udp_sockets.v6.as_deref(), &mut recv_buf_v6) => {
                    match recv6 {
                        Ok((n, src_addr)) => {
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
                            tracing::warn!("WebRtcServer UDPv6 recv_from error: {}", err);
                        }
                    }
                }
                acc4 = accept_tcp_opt(tcp_v4.as_ref()) => {
                    if let Ok((stream, peer_addr)) = acc4 {
                        let conn_id = alloc_tcp_conn_id();
                        tcp_tasks.spawn(ice_tcp_connection(conn_id, stream, peer_addr, tcp_ev_tx.clone()));
                    }
                }
                acc6 = accept_tcp_opt(tcp_v6.as_ref()) => {
                    if let Ok((stream, peer_addr)) = acc6 {
                        let conn_id = alloc_tcp_conn_id();
                        tcp_tasks.spawn(ice_tcp_connection(conn_id, stream, peer_addr, tcp_ev_tx.clone()));
                    }
                }
                Some(tcp_ev) = tcp_ev_rx.recv() => {
                    match tcp_ev {
                        TcpMuxEvent::Packet(pkt) => routes.dispatch_packet(pkt, &mut notify_rx),
                        TcpMuxEvent::Closed(conn_id) => {
                            routes.tcp_closed(conn_id);
                        }
                    }
                }
                Some(call) = whip_rx.recv() => {
                    pending_opens.start(&routes, call, |req, tag| factory.publish(req, tag));
                }
                Some(call) = whep_rx.recv() => {
                    pending_opens.start(&routes, call, |req, tag| factory.play(req, tag));
                }
                (tag, ready) = pending_opens.next() => {
                    routes.register(tag, ready.session_id, ready.local_ufrag, ready.subject, ready.cmd_tx);
                    session_tasks.spawn(ready.session.run());
                }
                Some(call) = patch_rx.recv() => {
                    let (req, responder) = call.into_parts();
                    let session_id = match routes.authorized_session(req.authorization, ResourceAction::Patch) {
                        Ok(id) => id,
                        Err(err) => { let _ = responder.send(Err(err)); continue; }
                    };
                    routes.control(&session_id, responder, |responder| SessionCommand::Patch {
                        if_match: req.if_match,
                        payload: req.payload,
                        responder,
                    });
                }
                Some(call) = layer_rx.recv() => {
                    let (req, responder) = call.into_parts();
                    let (action, encoding_id) = match req.layer {
                        LayerSelection::Auto => (ResourceAction::ResetLayer, None),
                        LayerSelection::Fixed(id) => (ResourceAction::SelectLayer, Some(id.as_str().to_owned())),
                    };
                    let session_id = match routes.authorized_session(req.authorization, action) {
                        Ok(id) => id,
                        Err(err) => { let _ = responder.send(Err(err)); continue; }
                    };
                    routes.control(&session_id, responder, |responder| SessionCommand::SelectLayer {
                        encoding_id,
                        responder,
                    });
                }
                Some(call) = del_rx.recv() => {
                    let (req, responder) = call.into_parts();
                    let result = routes.authorized_session(req.authorization, ResourceAction::Delete)
                        .map(|id| WebRtcDeleteSessionResponse { deleted: routes.delete(&id) });
                    let _ = responder.send(result);
                }
                Some(notify) = notify_rx.recv() => {
                    routes.handle_session_notify(notify);
                }
            }
        }
        // Release signaling first, then close all command senders so session cleanup runs.
        drop((whip_rx, whep_rx, patch_rx, layer_rx, del_rx, tcp_v4, tcp_v6));
        drop(pending_opens);
        drop(routes);
        tcp_tasks.shutdown().await;
        while let Some(result) = session_tasks.join_next().await {
            if let Err(err) = result {
                tracing::warn!(%err, "WebRTC session shutdown failed");
            }
        }
        Ok(())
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
