//! Local ICE candidates and the sockets owned by one WHIP/WHEP session.
use std::{
    future::pending,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use client_utils::{http::HttpClientBackend, tap::WireTap};
use tokio::net::UdpSocket;
use webrtc_formats::sdp_extension::rfc8445::Candidate;
use webrtc_proto::{
    ice::{IceAgent, IceAgentConfig, IceRole},
    negotiate::build_client_local_candidates,
    transport::TransportId,
    types::{IceMode, IceServerConfig},
};
use webrtc_transport::{
    BoundUdpSockets, IceTunnelPool, WriteError, WriteQueue, bind_dual_stack_udp,
    detect_default_candidate_ips, resolve_ice_servers,
};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{IceTransportPolicy, WebRtcClient, WebRtcClientConfig, tcp::Tcp};
use crate::{
    engine::{ClientTransmit, WebRtcClientEngine},
    errors::{WebRtcClientError, WebRtcClientResult},
};

pub(super) struct Transport {
    current: Option<Udp>,
    previous: Option<Udp>,
    tunnels: IceTunnelPool,
    tcp: Tcp,
    outbound: WriteQueue,
    udp_bytes_received: u64,
}

impl Transport {
    pub(super) fn bind(config: &WebRtcClientConfig) -> WebRtcClientResult<Self> {
        let current = (config.transport_policy != IceTransportPolicy::TcpOnly)
            .then(|| Udp::bind(config))
            .transpose()?;
        Ok(Self {
            current,
            previous: None,
            tunnels: IceTunnelPool::empty(),
            tcp: Tcp::new(config.write_timeout),
            outbound: WriteQueue::with_timed_tcp_writer(config.write_timeout),
            udp_bytes_received: 0,
        })
    }

    pub(super) fn set_tunnels(&mut self, tunnels: IceTunnelPool) {
        self.tunnels = tunnels;
    }

    pub(super) fn bytes_received(&self) -> u64 {
        self.udp_bytes_received
            .saturating_add(self.tcp.bytes_received())
    }

    pub(super) fn bytes_sent(&self) -> u64 {
        self.outbound
            .udp_bytes_sent()
            .saturating_add(self.tcp.bytes_sent())
    }

    pub(super) fn rebind(
        &mut self,
        config: &WebRtcClientConfig,
    ) -> WebRtcClientResult<&BoundUdpSockets> {
        let udp = Udp::bind(config)?;
        self.previous = self.current.take();
        Ok(&self.current.insert(udp).sockets)
    }

    pub(super) fn can_queue_media(&self) -> bool {
        self.outbound.can_queue_media()
    }

    pub(super) fn sockets(&self) -> Option<&BoundUdpSockets> {
        self.current.as_ref().map(|u| &u.sockets)
    }

    pub(super) fn configure_tcp<T: WireTap>(
        &mut self,
        cfg: &WebRtcClientConfig,
        engine: &WebRtcClientEngine<T>,
    ) {
        self.tcp.configure(cfg, engine);
    }

    pub(super) async fn receive<T: WireTap>(
        &mut self,
        engine: &mut WebRtcClientEngine<T>,
    ) -> WebRtcClientResult<()> {
        // Honor the ICE agent's grace window for packets sent to the old port,
        // for both address families. Retire both sockets with the credentials.
        if self.previous.is_some() && !engine.ice().has_previous_credentials() {
            self.previous = None;
        }
        let (transport, peer, data) = tokio::select! {
            packet = Udp::receive(&mut self.current) => packet.ctx(WebRtcClientError::Socket, |e|
                frame!("webrtc.udp.receive", previous = false).with_reason(e.diagnostic()))?,
            packet = Udp::receive(&mut self.previous) => packet.ctx(WebRtcClientError::Socket, |e|
                frame!("webrtc.udp.receive", previous = true).with_reason(e.diagnostic()))?,
            Some((tid, peer, data)) = self.tunnels.recv() => {
                return engine.handle_packet(
                    tokio::time::Instant::now().into_std(),
                    tid,
                    peer,
                    &data,
                );
            }
            // A worker may have queued the final frames before EOF. Only
            // its ordered close notice or an actual failed write ends a path.
            result = self.tcp.receive(engine) => return result,
            result = self.outbound.flush_one() => {
                if let Some(packet) = self.outbound.take_sent_rtp() { engine.record_sent_rtp(&packet, tokio::time::Instant::now().into_std()); }
                return self.check_write(result, selected_path(engine));
            },
        };
        self.udp_bytes_received = self.udp_bytes_received.saturating_add(data.len() as u64);
        engine.handle_packet(
            tokio::time::Instant::now().into_std(),
            transport,
            peer,
            data,
        )
    }

    pub(super) fn flush<T: WireTap>(
        &mut self,
        engine: &mut WebRtcClientEngine<T>,
    ) -> WebRtcClientResult<()> {
        self.outbound.select(selected_path(engine));
        while let Some(packet) = engine.pop_transmit() {
            if let Some(sent) = self.send(packet, selected_path(engine))? {
                engine.record_sent_rtp(&sent, tokio::time::Instant::now().into_std());
            }
        }
        Ok(())
    }

    fn send(
        &mut self,
        packet: ClientTransmit,
        selected: Option<TransportId>,
    ) -> WebRtcClientResult<Option<Box<rtp_formats::packet::RtpTrivialPacket>>> {
        let ClientTransmit {
            transport_id,
            dst,
            is_media,
            history,
            bytes,
        } = packet;
        match transport_id {
            TransportId::IceTunnel(slot) => {
                let _ = self.tunnels.send(slot, bytes);
            }
            TransportId::UdpV4 | TransportId::UdpV6 | TransportId::TurnRelay(_) => {
                if let Some(sock) = self
                    .current
                    .as_ref()
                    .and_then(|u| u.sockets.socket_for(dst))
                {
                    self.outbound
                        .send_udp(sock, dst, bytes, is_media, history)
                        .ctx(WebRtcClientError::Write, |e| {
                            frame!(
                                "webrtc.send",
                                transport = transport_id.protocol_label(),
                                is_media
                            )
                            .with_reason(e.diagnostic())
                        })?;
                    return Ok(self.outbound.take_sent_rtp());
                }
            }
            TransportId::Tcp(conn_id) => {
                let result = self
                    .tcp
                    .sender(conn_id)
                    .ok_or(WriteError::Closed)
                    .and_then(|sender| self.outbound.send_tcp(conn_id, sender, bytes, is_media));
                match result {
                    Ok(true) => return Ok(history),
                    Ok(false) => {} // Shared queue already counted this drop.
                    Err(error) => self.check_write(Err(error), selected)?,
                }
            }
        }
        Ok(None)
    }

    fn check_write(
        &mut self,
        result: Result<(), WriteError>,
        selected: Option<TransportId>,
    ) -> WebRtcClientResult<()> {
        match result {
            Err(WriteError::Closed) => self.check_tcp(selected),
            other => other.ctx(WebRtcClientError::Write, |e| {
                frame!("webrtc.flush").with_reason(e.diagnostic())
            }),
        }
    }

    fn check_tcp(&mut self, selected: Option<TransportId>) -> WebRtcClientResult<()> {
        self.outbound
            .reconcile_tcp(selected, |id| self.tcp.sender(id).is_some())
            .ctx(WebRtcClientError::Write, |e| {
                frame!("webrtc.reconcile_tcp").with_reason(e.diagnostic())
            })
    }

    pub(super) async fn finish(
        &mut self,
        route: Option<(TransportId, SocketAddr)>,
    ) -> WebRtcClientResult<()> {
        self.tcp.stop_reading();
        self.outbound
            .finish(route)
            .await
            .ctx(WebRtcClientError::Write, |e| {
                frame!("webrtc.drain").with_reason(e.diagnostic())
            })?;
        self.tcp
            .finish(route.map(|(id, _)| id))
            .await
            .ctx(WebRtcClientError::Write, |e| {
                frame!("webrtc.tcp.finish").with_reason(e.diagnostic())
            })
    }
}

fn selected_path<T: WireTap>(engine: &WebRtcClientEngine<T>) -> Option<TransportId> {
    engine.ice().selected_pair().map(|pair| pair.transport_id)
}

struct Udp {
    sockets: BoundUdpSockets,
    v4: Vec<u8>,
    v6: Vec<u8>,
}

impl Udp {
    fn bind(config: &WebRtcClientConfig) -> WebRtcClientResult<Self> {
        let sockets =
            bind_dual_stack_udp(config.bind_address, 0).ctx(WebRtcClientError::Socket, |e| {
                frame!("webrtc.udp.bind", ipv6 = config.bind_address.is_ipv6())
                    .with_reason(e.diagnostic())
            })?;
        Ok(Self {
            v4: if sockets.v4.is_some() {
                vec![0; 65536]
            } else {
                Vec::new()
            },
            v6: if sockets.v6.is_some() {
                vec![0; 65536]
            } else {
                Vec::new()
            },
            sockets,
        })
    }

    async fn receive(udp: &mut Option<Self>) -> std::io::Result<(TransportId, SocketAddr, &[u8])> {
        let Some(udp) = udp else {
            return pending().await;
        };
        tokio::select! {
            result = recv_udp_opt(udp.sockets.v4.as_deref(), &mut udp.v4) => {
                let (len, addr) = result?;
                Ok((TransportId::UdpV4, addr, &udp.v4[..len]))
            }
            result = recv_udp_opt(udp.sockets.v6.as_deref(), &mut udp.v6) => {
                let (len, addr) = result?;
                Ok((TransportId::UdpV6, addr, &udp.v6[..len]))
            }
        }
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

impl<B: HttpClientBackend, T: WireTap> WebRtcClient<B, T> {
    pub(super) fn effective_ips_for_sockets(
        &self,
        udp_sockets: Option<&BoundUdpSockets>,
    ) -> Vec<IpAddr> {
        let base_ips = if self.config.candidate_ips.is_empty() {
            detect_default_candidate_ips()
        } else {
            self.config.candidate_ips.clone()
        };
        match udp_sockets {
            Some(socks) => base_ips
                .into_iter()
                .filter(|ip| {
                    (ip.is_ipv4() && socks.v4.is_some()) || (ip.is_ipv6() && socks.v6.is_some())
                })
                .collect(),
            None => base_ips,
        }
    }

    pub(super) async fn configure_ice_servers(
        &self,
        ice: &mut IceAgent,
        options: Vec<IceServerConfig>,
        post: Vec<IceServerConfig>,
    ) {
        if self.config.transport_policy == IceTransportPolicy::TcpOnly {
            return;
        }
        let mut servers = self.config.ice_servers.clone();
        for server in options.into_iter().chain(post) {
            if !servers.contains(&server) {
                servers.push(server);
            }
        }
        if self.config.transport_policy == IceTransportPolicy::RelayOnly {
            servers.retain(IceServerConfig::is_turn);
        }
        ice.set_ice_servers(resolve_ice_servers(ice.mode(), &servers).await);
    }

    pub(super) fn build_initial_ice_agent(
        &self,
        now: Instant,
        initial_role: IceRole,
        active_ips: &[IpAddr],
        udp_sockets: Option<&BoundUdpSockets>,
    ) -> IceAgent {
        let config = IceAgentConfig {
            mode: IceMode::Full,
            initial_role,
            establish_timeout: self.config.ice_timeout,
            consent_timeout: self.config.ice_timeout.max(Duration::from_secs(15)),
            ..Default::default()
        };
        let mut ice = match self.config.transport_policy {
            IceTransportPolicy::RelayOnly => IceAgent::new_relay_only(now, config),
            _ => IceAgent::new(now, config),
        };
        if let Some(sockets) = udp_sockets {
            ice.add_local_host_candidates(active_ips, sockets.port, None);
        }

        ice
    }

    pub(super) fn build_initial_sdp_candidates(
        &self,
        active_ips: &[IpAddr],
        udp_sockets: Option<&BoundUdpSockets>,
    ) -> Vec<Candidate> {
        match self.config.transport_policy {
            IceTransportPolicy::UdpAndTcp => {
                build_client_local_candidates(active_ips, udp_sockets.map(|s| s.port), true)
            }
            IceTransportPolicy::UdpOnly => {
                build_client_local_candidates(active_ips, udp_sockets.map(|s| s.port), false)
            }
            IceTransportPolicy::TcpOnly => build_client_local_candidates(active_ips, None, true),
            IceTransportPolicy::RelayOnly => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;
    use tokio_util::bytes::Bytes;

    use super::*;

    #[tokio::test]
    async fn late_tcp_checks_only_fail_if_the_closed_route_is_selected() {
        let mut transport = Transport::bind(&WebRtcClientConfig::default()).unwrap();
        let check = || ClientTransmit {
            transport_id: TransportId::Tcp(7),
            dst: "127.0.0.1:8000".parse().unwrap(),
            is_media: false,
            history: None,
            bytes: Bytes::from_static(b"check"),
        };
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(Bytes::new()).unwrap();
        transport
            .outbound
            .send_tcp(7, &tx, check().bytes, false)
            .unwrap();
        drop(rx);
        assert!(!transport.outbound.is_empty());
        transport.send(check(), Some(TransportId::UdpV4)).unwrap();
        assert!(transport.outbound.is_empty());
        transport.send(check(), None).unwrap();
        let error = transport
            .send(check(), Some(TransportId::Tcp(7)))
            .unwrap_err();
        assert!(matches!(error, WebRtcClientError::Write(_)));
        assert!(matches!(
            yams_diagnostics::find_source::<WriteError>(&error),
            Some(WriteError::Closed)
        ));
        assert_eq!(
            yams_diagnostics::DiagnosticReport::capture(&error).code(),
            "tcp_writer_closed"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn publication_drain_skips_closed_and_blocked_tcp_probes_when_udp_is_selected() {
        let mut transport = Transport::bind(&WebRtcClientConfig::default()).unwrap();
        let (old, closed) = mpsc::channel(1);
        let (live, mut rx) = mpsc::channel(1);
        for sender in [&old, &live] {
            sender.try_send(Bytes::new()).unwrap();
            transport
                .outbound
                .send_tcp(
                    if sender.same_channel(&old) { 1 } else { 2 },
                    sender,
                    Bytes::from_static(b"tail"),
                    false,
                )
                .unwrap();
        }
        drop(closed);
        let start = tokio::time::Instant::now();
        transport
            .finish(Some((
                TransportId::UdpV4,
                "127.0.0.1:8000".parse().unwrap(),
            )))
            .await
            .unwrap();
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(rx.try_recv().unwrap(), Bytes::new());
        assert!(rx.try_recv().is_err());
        assert!(transport.outbound.is_empty());
    }

    #[tokio::test]
    async fn rebinding_keeps_both_previous_udp_families_readable() {
        let config = WebRtcClientConfig::default();
        let mut transport = Transport::bind(&config).unwrap();
        let old_port = transport.sockets().unwrap().port;
        let has_ipv6 = transport.sockets().unwrap().v6.is_some();
        transport.rebind(&config).unwrap();
        assert_ne!(old_port, transport.sockets().unwrap().port);
        for (ip, tid) in [
            ("127.0.0.1", TransportId::UdpV4),
            ("::1", TransportId::UdpV6),
        ] {
            if tid == TransportId::UdpV6 && !has_ipv6 {
                continue;
            }
            let addr = SocketAddr::new(ip.parse().unwrap(), old_port);
            let sender = UdpSocket::bind(SocketAddr::new(addr.ip(), 0))
                .await
                .unwrap();
            sender.send_to(b"old", addr).await.unwrap();
            let (transport_id, source, bytes) = tokio::time::timeout(
                Duration::from_secs(1),
                Udp::receive(&mut transport.previous),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(transport_id, tid);
            assert_eq!(source, sender.local_addr().unwrap());
            assert_eq!(bytes, b"old");
        }
    }
}
