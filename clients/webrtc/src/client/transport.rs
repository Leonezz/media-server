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
    transport::{
        BoundUdpSockets, TransportId, bind_dual_stack_udp, detect_default_candidate_ips,
        resolve_ice_servers,
    },
    types::{IceMode, IceServerConfig},
};

use super::{IceTransportPolicy, WebRtcClient, WebRtcClientConfig, tcp::Tcp};
use crate::{
    engine::{ClientTransmit, WebRtcClientEngine},
    errors::WebRtcClientResult,
};

pub(super) struct Transport {
    current: Option<Udp>,
    previous: Option<Udp>,
    tcp: Tcp,
}

impl Transport {
    pub(super) fn bind(config: &WebRtcClientConfig) -> WebRtcClientResult<Self> {
        let current = (config.transport_policy != IceTransportPolicy::TcpOnly)
            .then(|| Udp::bind(config))
            .transpose()?;
        Ok(Self {
            current,
            previous: None,
            tcp: Tcp::new(),
        })
    }

    pub(super) fn rebind(
        &mut self,
        config: &WebRtcClientConfig,
    ) -> WebRtcClientResult<&BoundUdpSockets> {
        let udp = Udp::bind(config)?;
        self.previous = self.current.take();
        Ok(&self.current.insert(udp).sockets)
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
            packet = Udp::receive(&mut self.current) => packet?,
            packet = Udp::receive(&mut self.previous) => packet?,
            result = self.tcp.receive(engine) => return result,
        };
        engine.handle_packet(Instant::now(), transport, peer, data)
    }

    pub(super) async fn flush<T: WireTap>(&mut self, engine: &mut WebRtcClientEngine<T>) {
        while let Some(ClientTransmit {
            transport_id,
            dst,
            is_media,
            bytes,
        }) = engine.pop_transmit()
        {
            match transport_id {
                TransportId::UdpV4 | TransportId::UdpV6 | TransportId::TurnRelay(_) => {
                    if let Some(sock) = self.sockets().and_then(|s| s.socket_for(dst)) {
                        let _ = sock.send_to(&bytes, dst).await;
                    }
                }
                TransportId::Tcp(conn_id) => self.tcp.send(conn_id, bytes, is_media).await,
            }
        }
    }
}

struct Udp {
    sockets: BoundUdpSockets,
    v4: Vec<u8>,
    v6: Vec<u8>,
}

impl Udp {
    fn bind(config: &WebRtcClientConfig) -> std::io::Result<Self> {
        let sockets = bind_dual_stack_udp(&config.bind_address, 0)?;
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
    use super::*;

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
