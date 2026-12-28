//! Local ICE candidates and the sockets owned by one WHIP/WHEP session.
use std::{
    future::pending,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use client_utils::{http::HttpClientBackend, tap::WireTap};
use tokio::{net::UdpSocket, time};
use webrtc_formats::sdp_extension::{rfc8445::Candidate, rfc8840::TrickleIceSdpFrag};
use webrtc_proto::{
    ice::{IceAgent, IceAgentConfig, IceRole},
    negotiate::build_client_local_candidates,
    transport::TransportId,
    types::{IceMode, IceServerConfig},
};
use webrtc_transport::{
    BoundUdpSockets, IceTunnelEvent, IceTunnelPool, WriteError, WriteQueue, bind_dual_stack_udp,
    resolve_ice_servers,
};

use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame};

use super::{
    IceTransportPolicy, WebRtcClient, WebRtcClientConfig, interfaces::Interfaces, tcp::Tcp,
};
use crate::{
    engine::{ClientTransmit, WebRtcClientEngine},
    errors::{WebRtcClientError, WebRtcClientResult},
};

pub(super) struct Transport {
    interfaces: Interfaces,
    current: Option<Udp>,
    previous: Option<PreviousUdp>,
    tunnels: IceTunnelPool,
    tcp: Tcp,
    outbound: WriteQueue,
    udp_bytes_received: u64,
    retired_udp: FailureCount,
}

impl Transport {
    pub(super) fn bind(
        config: &WebRtcClientConfig,
        interfaces: Interfaces,
    ) -> WebRtcClientResult<Self> {
        let current = (config.transport_policy != IceTransportPolicy::TcpOnly)
            .then(|| Udp::bind(interfaces.bind))
            .transpose()?;
        Ok(Self {
            interfaces,
            current,
            previous: None,
            tunnels: IceTunnelPool::empty(),
            tcp: Tcp::new(config.write_timeout),
            outbound: WriteQueue::with_timed_tcp_writer(config.write_timeout),
            udp_bytes_received: 0,
            retired_udp: FailureCount::default(),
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

    pub(super) fn active_ips(&self) -> WebRtcClientResult<Vec<IpAddr>> {
        self.interfaces.active(self.sockets())
    }

    pub(super) fn rebind(
        &mut self,
        engine: &mut WebRtcClientEngine<impl WireTap>,
    ) -> WebRtcClientResult<TrickleIceSdpFrag> {
        let udp = Udp::bind(self.interfaces.bind)?;
        let ips = self.interfaces.active(Some(&udp.sockets))?;
        let frag = engine.prepare_ice_restart(
            time::Instant::now().into_std(),
            Some((&ips, udp.sockets.port)),
        );
        self.replace_udp(
            udp,
            engine.ice().previous_credentials_deadline(),
            engine.ice().restart_count(),
        );
        self.attach_udp(engine);
        Ok(frag)
    }

    pub(super) fn attach_udp(&self, engine: &mut WebRtcClientEngine<impl WireTap>) {
        if let Some(udp) = &self.current {
            engine.set_bound_udp(udp.local_v4, udp.local_v6);
        }
    }

    fn retire_previous(&mut self) {
        if let Some(old) = self.previous.take() {
            let discarded = old
                .udp
                .sockets
                .v4
                .iter()
                .chain(&old.udp.sockets.v6)
                .map(|socket| self.outbound.retire_udp(socket))
                .sum();
            self.report_retired(discarded);
        }
    }

    fn report_retired(&mut self, datagrams: usize) {
        if datagrams != 0
            && let Some(count) = self.retired_udp.record_at(time::Instant::now().into_std())
        {
            tracing::debug!(
                operation = "webrtc.udp.retire",
                code = "ice.retired_udp",
                count,
                datagrams,
                "Discarded unsent datagrams pinned to a retired socket"
            );
        }
    }

    fn expire_previous(&mut self) {
        if self
            .previous
            .as_ref()
            .is_some_and(|old| time::Instant::now() >= old.until)
        {
            self.retire_previous();
        }
    }

    fn replace_udp(&mut self, udp: Udp, deadline: Option<Instant>, restart: u64) {
        // A Full peer can check the new port before switching media. Capture
        // this restart's limit once, independent of later credential changes.
        self.retire_previous();
        self.previous = self.current.replace(udp).map(|udp| PreviousUdp {
            udp,
            restart,
            until: deadline.map_or_else(time::Instant::now, time::Instant::from_std),
        });
        self.expire_previous();
    }

    pub(super) fn can_queue_media(&self) -> bool {
        self.outbound.can_queue_media() && self.tunnels.can_queue_media()
    }

    pub(super) fn sockets(&self) -> Option<&BoundUdpSockets> {
        self.current.as_ref().map(|u| &u.sockets)
    }

    pub(super) fn configure_tcp<T: WireTap>(
        &mut self,
        cfg: &WebRtcClientConfig,
        engine: &WebRtcClientEngine<T>,
    ) {
        self.tcp.configure(cfg, &self.interfaces, engine);
    }

    pub(super) async fn receive<T: WireTap>(
        &mut self,
        engine: &mut WebRtcClientEngine<T>,
    ) -> WebRtcClientResult<()> {
        self.expire_previous();
        let until = self.previous.as_ref().map(|old| old.until);
        let ((transport, local, peer, data), previous) = tokio::select! {
            packet = Udp::receive(self.current.as_mut()) => (packet.ctx(WebRtcClientError::Socket, |e|
                frame!("webrtc.udp.receive", previous = false).with_reason(e.diagnostic()))?, None),
            result = async {
                let Some(old) = &mut self.previous else { return pending().await };
                let packet = Udp::receive(Some(&mut old.udp)).await;
                (old.restart, old.until, packet)
            } => match result {
                (restart, until, packet) if time::Instant::now() < until => (
                    packet.ctx(WebRtcClientError::Socket, |e|
                        frame!("webrtc.udp.receive", previous = true).with_reason(e.diagnostic()))?,
                    Some(restart),
                ),
                _ => {
                    self.retire_previous();
                    return Ok(());
                }
            },
            event = self.tunnels.recv() => {
                match event.ctx(WebRtcClientError::Write, |e| frame!("webrtc.tunnel").with_reason(e.diagnostic()))? {
                    IceTunnelEvent::Packet(tid, peer, data) => return engine.handle_packet(
                        tokio::time::Instant::now().into_std(), tid, peer, &data,
                    ),
                    IceTunnelEvent::Written(history, at) => {
                        if let Some(packet) = history {
                            engine.record_sent_rtp(&packet, at);
                        }
                        return Ok(());
                    }
                }
            }
            // A worker may have queued the final frames before EOF. Only
            // its ordered close notice or an actual failed write ends a path.
            result = self.tcp.receive(engine) => {
                if result.is_err() {
                    self.outbound.record_completed_tcp(|packet, at| engine.record_sent_rtp(packet, at));
                }
                return result;
            }
            result = before_udp_retirement(until, self.outbound.flush_one()) => {
                let Some(result) = result else {
                    self.retire_previous();
                    return Ok(());
                };
                if let Some((packet, at)) = self.outbound.take_sent_rtp() { engine.record_sent_rtp(&packet, at); }
                return self.check_write(result, selected_path(engine));
            },
        };
        self.udp_bytes_received = self.udp_bytes_received.saturating_add(data.len() as u64);
        engine.handle_udp_packet(
            time::Instant::now().into_std(),
            transport,
            local,
            peer,
            data,
            previous,
        )
    }

    pub(super) fn flush<T: WireTap>(
        &mut self,
        engine: &mut WebRtcClientEngine<T>,
    ) -> WebRtcClientResult<()> {
        self.expire_previous();
        self.outbound
            .select(selected_path(engine), engine.ice().restart_count());
        self.outbound
            .record_completed_tcp(|packet, at| engine.record_sent_rtp(packet, at));
        self.tunnels
            .select(engine.ice().selected_route())
            .ctx(WebRtcClientError::Write, |e| {
                frame!("webrtc.tunnel.select").with_reason(e.diagnostic())
            })?;
        while let Some(packet) = engine.pop_transmit() {
            self.send(packet, selected_path(engine))?;
            if let Some((sent, at)) = self.outbound.take_sent_rtp() {
                engine.record_sent_rtp(&sent, at);
            }
        }
        Ok(())
    }

    fn send(
        &mut self,
        packet: ClientTransmit,
        selected: Option<TransportId>,
    ) -> WebRtcClientResult<()> {
        let ClientTransmit {
            transport_id,
            udp_source_port,
            dst,
            is_media,
            history,
            bytes,
        } = packet;
        match transport_id {
            TransportId::IceTunnel(slot) => {
                self.tunnels
                    .send(slot, bytes, history)
                    .ctx(WebRtcClientError::Write, |e| {
                        frame!("webrtc.tunnel.queue", slot, is_media).with_reason(e.diagnostic())
                    })?;
            }
            TransportId::UdpV4 | TransportId::UdpV6 | TransportId::TurnRelay(_) => {
                let udp = self
                    .current
                    .as_ref()
                    .filter(|udp| udp_source_port.is_none_or(|port| udp.sockets.port == port))
                    .or_else(|| {
                        self.previous
                            .as_ref()
                            .filter(|old| {
                                Some(old.udp.sockets.port) == udp_source_port
                                    && time::Instant::now() < old.until
                            })
                            .map(|old| &old.udp)
                    });
                // The driver can yield between packetizing and flushing.
                // Retire an already queued old write just like a WouldBlock
                // write, without rerouting it or acknowledging RTP history.
                if udp.is_none() && udp_source_port.is_some() && self.current.is_some() {
                    self.report_retired(1);
                    return Ok(());
                }
                if let Some(sock) = udp.and_then(|u| u.sockets.socket_for(dst)) {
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
                    return Ok(());
                }
                if is_media {
                    return Err(WebRtcClientError::Protocol(
                        "no socket for selected UDP media route".into(),
                    ));
                }
            }
            TransportId::Tcp(conn_id) => {
                let result =
                    self.tcp
                        .sender(conn_id)
                        .ok_or(WriteError::Closed)
                        .and_then(|sender| {
                            self.outbound
                                .send_tcp(conn_id, sender, bytes, is_media, history)
                        });
                if let Err(error) = result {
                    self.check_write(Err(error), selected)?;
                }
            }
        }
        Ok(())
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
            .reconcile_tcp(selected, |id| self.tcp.owns(id))
            .ctx(WebRtcClientError::Write, |e| {
                frame!("webrtc.reconcile_tcp").with_reason(e.diagnostic())
            })
    }

    pub(super) async fn finish_publication<T: WireTap>(
        &mut self,
        engine: &mut WebRtcClientEngine<T>,
    ) -> WebRtcClientResult<()> {
        let route = engine.ice().selected_route();
        self.tcp.stop_reading();
        if matches!(
            route,
            Some((TransportId::IceTunnel(_) | TransportId::Tcp(_), _))
        ) {
            if matches!(route, Some((TransportId::Tcp(_), _))) {
                self.drain_writes(route, |packet, at| engine.record_sent_rtp(packet, at))
                    .await?;
            } else {
                self.drain_tunnel(engine).await?;
            }
            // A one-frame publisher may reach EOF before the first write
            // completes. Its first SR still belongs before transport shutdown.
            if engine.send_due_rtcp(tokio::time::Instant::now().into_std())? {
                self.flush(engine)?;
                self.drain_tunnel(engine).await?;
            }
        }
        self.drain_writes(route, |packet, at| engine.record_sent_rtp(packet, at))
            .await?;
        self.tcp
            .finish(route.map(|(id, _)| id))
            .await
            .ctx(WebRtcClientError::Write, |e| {
                frame!("webrtc.tcp.finish").with_reason(e.diagnostic())
            })
    }

    async fn drain_tunnel<T: WireTap>(
        &mut self,
        engine: &mut WebRtcClientEngine<T>,
    ) -> WebRtcClientResult<()> {
        self.tunnels
            .drain(|packet, at| engine.record_sent_rtp(packet, at))
            .await
            .ctx(WebRtcClientError::Write, |e| {
                frame!("webrtc.tunnel.drain").with_reason(e.diagnostic())
            })
    }

    async fn drain_writes(
        &mut self,
        route: Option<(TransportId, SocketAddr)>,
        mut record: impl FnMut(&rtp_formats::packet::RtpTrivialPacket, Instant),
    ) -> WebRtcClientResult<()> {
        self.expire_previous();
        let until = self.previous.as_ref().map(|old| old.until);
        let drained =
            match before_udp_retirement(until, self.outbound.finish(route, &mut record)).await {
                Some(result) => result,
                None => {
                    self.retire_previous();
                    self.outbound.finish(route, record).await
                }
            };
        self.retire_previous();
        if matches!(drained, Err(WriteError::Closed)) {
            // A dropped receipt signals failure. The worker owns the original
            // I/O error and the exact cursor reached before it failed.
            self.tcp
                .finish(route.map(|(id, _)| id))
                .await
                .ctx(WebRtcClientError::Write, |e| {
                    frame!("webrtc.tcp.finish").with_reason(e.diagnostic())
                })?;
        }
        drained.ctx(WebRtcClientError::Write, |e| {
            frame!("webrtc.drain").with_reason(e.diagnostic())
        })
    }
}

// The deadline must beat an already writable datagram. Cancelling a write
// future here leaves every other path in WriteQueue for the next iteration.
async fn before_udp_retirement<T>(
    until: Option<time::Instant>,
    operation: impl Future<Output = T>,
) -> Option<T> {
    let Some(until) = until else {
        return Some(operation.await);
    };
    tokio::select! {
        biased;
        () = time::sleep_until(until) => None,
        result = operation => Some(result),
    }
}

fn selected_path<T: WireTap>(engine: &WebRtcClientEngine<T>) -> Option<TransportId> {
    engine.ice().selected_pair().map(|pair| pair.transport_id)
}

struct PreviousUdp {
    udp: Udp,
    restart: u64,
    until: time::Instant,
}

struct Udp {
    sockets: BoundUdpSockets,
    local_v4: SocketAddr,
    local_v6: SocketAddr,
    v4: Vec<u8>,
    v6: Vec<u8>,
}

impl Udp {
    fn bind(bind_address: IpAddr) -> WebRtcClientResult<Self> {
        let sockets = bind_dual_stack_udp(bind_address, 0).ctx(WebRtcClientError::Socket, |e| {
            frame!("webrtc.udp.bind", ipv6 = bind_address.is_ipv6()).with_reason(e.diagnostic())
        })?;
        // A wildcard bind identifies the port, not the destination interface.
        // Never substitute the advertised host candidate for the socket address.
        let local_v4 = sockets
            .v4
            .as_ref()
            .and_then(|s| s.local_addr().ok())
            .unwrap_or_else(|| SocketAddr::from(([0; 4], sockets.port)));
        let local_v6 = sockets
            .v6
            .as_ref()
            .and_then(|s| s.local_addr().ok())
            .unwrap_or_else(|| SocketAddr::from(([0; 8], sockets.port)));
        Ok(Self {
            local_v4,
            local_v6,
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

    async fn receive(
        udp: Option<&mut Self>,
    ) -> std::io::Result<(TransportId, SocketAddr, SocketAddr, &[u8])> {
        let Some(udp) = udp else {
            return pending().await;
        };
        tokio::select! {
            result = recv_udp_opt(udp.sockets.v4.as_deref(), &mut udp.v4) => {
                let (len, addr) = result?;
                Ok((TransportId::UdpV4, udp.local_v4, addr, &udp.v4[..len]))
            }
            result = recv_udp_opt(udp.sockets.v6.as_deref(), &mut udp.v6) => {
                let (len, addr) = result?;
                Ok((TransportId::UdpV6, udp.local_v6, addr, &udp.v6[..len]))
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

    #[tokio::test(start_paused = true)]
    async fn udp_rebind_deadline_wins_over_a_ready_deferred_write() {
        let deadline = time::Instant::now() + Duration::from_secs(1);
        let result = before_udp_retirement(Some(deadline), async {
            time::sleep_until(deadline).await;
            panic!("expired UDP write was polled before retirement")
        })
        .await;
        assert_eq!(result, None::<()>);
    }

    #[tokio::test]
    async fn late_tcp_checks_only_fail_if_the_closed_route_is_selected() {
        let mut transport =
            Transport::bind(&WebRtcClientConfig::default(), Interfaces::localhost()).unwrap();
        let check = || ClientTransmit {
            transport_id: TransportId::Tcp(7),
            udp_source_port: None,
            dst: "127.0.0.1:8000".parse().unwrap(),
            is_media: false,
            history: None,
            bytes: Bytes::from_static(b"check"),
        };
        let (tx, rx) = mpsc::channel(1);
        WriteQueue::default()
            .send_tcp(7, &tx, Bytes::new(), false, None)
            .unwrap();
        transport
            .outbound
            .send_tcp(7, &tx, check().bytes, false, None)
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
        let mut transport =
            Transport::bind(&WebRtcClientConfig::default(), Interfaces::localhost()).unwrap();
        let (old, closed) = mpsc::channel(1);
        let (live, mut rx) = mpsc::channel(1);
        for sender in [&old, &live] {
            WriteQueue::default()
                .send_tcp(1, sender, Bytes::new(), false, None)
                .unwrap();
            transport
                .outbound
                .send_tcp(
                    if sender.same_channel(&old) { 1 } else { 2 },
                    sender,
                    Bytes::from_static(b"tail"),
                    false,
                    None,
                )
                .unwrap();
        }
        drop(closed);
        let start = tokio::time::Instant::now();
        transport
            .drain_writes(
                Some((TransportId::UdpV4, "127.0.0.1:8000".parse().unwrap())),
                |_, _| unreachable!(),
            )
            .await
            .unwrap();
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert!(rx.try_recv().unwrap().bytes().is_empty());
        assert!(rx.try_recv().is_err());
        assert!(transport.outbound.is_empty());
    }

    #[tokio::test]
    async fn udp_rebind_without_a_representable_deadline_does_not_retain_sockets() {
        let mut transport =
            Transport::bind(&WebRtcClientConfig::default(), Interfaces::localhost()).unwrap();
        let next = Udp::bind(transport.interfaces.bind).unwrap();
        let port = next.sockets.port;
        transport.replace_udp(next, None, 1);
        assert!(transport.previous.is_none());
        assert_eq!(transport.sockets().unwrap().port, port);
    }

    #[tokio::test]
    async fn rebinding_keeps_both_previous_udp_families_readable() {
        let config = WebRtcClientConfig::default();
        let mut transport = Transport::bind(&config, Interfaces::localhost()).unwrap();
        let old_port = transport.sockets().unwrap().port;
        let has_ipv6 = transport.sockets().unwrap().v6.is_some();
        let next = Udp::bind(transport.interfaces.bind).unwrap();
        let ips = transport.interfaces.active(Some(&next.sockets)).unwrap();
        let port = next.sockets.port;
        transport.replace_udp(next, Instant::now().checked_add(config.ice_timeout), 1);
        assert_eq!(ips, transport.active_ips().unwrap());
        assert_eq!(transport.sockets().unwrap().port, port);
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
            let (transport_id, local, source, bytes) = tokio::time::timeout(
                Duration::from_secs(1),
                Udp::receive(transport.previous.as_mut().map(|old| &mut old.udp)),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(transport_id, tid);
            assert_eq!(local, addr);
            assert_eq!(source, sender.local_addr().unwrap());
            assert_eq!(bytes, b"old");
        }
    }
}
