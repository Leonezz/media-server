//! Select local ICE bases against the signaling destination before SDP is
//! created. Keep the route plan with the transport, including UDP restarts.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

use url::{Host, Url};
use webrtc_transport::BoundUdpSockets;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::WebRtcClientConfig;
use crate::errors::{WebRtcClientError, WebRtcClientResult};

// Bound work even if a resolver supplies many alternative records. A UDP
// connect here queries the kernel route. It never transmits a datagram.
const MAX_ROUTE_LOOKUPS: usize = 32;

pub(super) struct Interfaces {
    pub(super) bind: IpAddr,
    candidates: Vec<IpAddr>,
    explicit: bool,
}

impl Interfaces {
    pub(super) async fn resolve(
        config: &WebRtcClientConfig,
        target: &Url,
    ) -> WebRtcClientResult<Self> {
        let bind = config.bind_address.to_canonical();
        if !config.candidate_ips.is_empty() || !bind.is_unspecified() {
            let mut candidates = Vec::new();
            if config.candidate_ips.is_empty() {
                candidates.push(bind);
            } else {
                for ip in &config.candidate_ips {
                    let ip = ip.to_canonical();
                    if !candidates.contains(&ip) {
                        candidates.push(ip);
                    }
                }
            }
            let plan = Self {
                bind,
                candidates,
                explicit: true,
            };
            plan.active(None)?;
            return Ok(plan);
        }

        let port = target
            .port_or_known_default()
            .ok_or_else(|| WebRtcClientError::Protocol("signaling origin has no port".into()))?;
        let destinations = match target.host() {
            Some(Host::Ipv4(ip)) => vec![SocketAddr::new(ip.into(), port)],
            Some(Host::Ipv6(ip)) => vec![SocketAddr::new(IpAddr::V6(ip).to_canonical(), port)],
            Some(Host::Domain(host))
                if host.trim_end_matches('.').eq_ignore_ascii_case("localhost") =>
            {
                return Ok(Self::localhost());
            }
            Some(Host::Domain(host)) => tokio::net::lookup_host((host, port))
                .await
                .ctx(WebRtcClientError::Dial, |e| {
                    frame!("webrtc.ice.resolve").with_reason(e.diagnostic())
                })?
                .take(MAX_ROUTE_LOOKUPS)
                .collect(),
            None => {
                return Err(WebRtcClientError::Protocol(
                    "signaling origin has no host".into(),
                ));
            }
        };
        Self::routed(&destinations, route_source)
    }

    pub(super) fn localhost() -> Self {
        Self {
            bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            candidates: vec![
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            ],
            explicit: false,
        }
    }

    fn routed(
        destinations: &[SocketAddr],
        route: impl Fn(SocketAddr) -> Option<IpAddr>,
    ) -> WebRtcClientResult<Self> {
        let mut candidates = Vec::new();
        let mut ipv4 = false;
        let mut ipv6 = false;
        for dst in destinations {
            let ip = dst.ip().to_canonical();
            ipv4 |= ip.is_ipv4();
            ipv6 |= ip.is_ipv6();
            let local = if ip.is_loopback() {
                if ip.is_ipv4() {
                    IpAddr::V4(Ipv4Addr::LOCALHOST)
                } else {
                    IpAddr::V6(Ipv6Addr::LOCALHOST)
                }
            } else {
                if !unicast(ip) {
                    continue;
                }
                let Some(src) = route(SocketAddr::new(ip, dst.port())) else {
                    continue;
                };
                if src.is_loopback() || !unicast(src) || src.is_ipv4() != ip.is_ipv4() {
                    continue;
                }
                src
            };
            if !candidates.contains(&local) {
                candidates.push(local);
            }
        }
        // A name with remote addresses must never advertise loopback to
        // another host, even if the resolver also returned a local alias.
        if destinations
            .iter()
            .any(|d| !d.ip().to_canonical().is_loopback())
        {
            candidates.retain(|ip| !ip.is_loopback());
        }
        let first = candidates
            .first()
            .copied()
            .ok_or(WebRtcClientError::NoIceCandidates {
                ipv4,
                ipv6,
                explicit: false,
            })?;
        let bind = if candidates.len() == 1 {
            first
        } else if first.is_loopback() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            wildcard(first)
        };
        Ok(Self {
            bind,
            candidates,
            explicit: false,
        })
    }

    /// A failed optional socket must not leave SDP advertising a family
    /// that this ICE generation cannot actually use.
    pub(super) fn active(
        &self,
        sockets: Option<&BoundUdpSockets>,
    ) -> WebRtcClientResult<Vec<IpAddr>> {
        let mut ips = Vec::new();
        for &ip in &self.candidates {
            let allowed = self.bind.is_unspecified()
                || self.bind.is_ipv4() == ip.is_ipv4()
                || (!self.explicit && self.bind.is_loopback() && ip.is_loopback());
            let bound = sockets.is_none_or(|s| {
                (ip.is_ipv4() && s.v4.is_some()) || (ip.is_ipv6() && s.v6.is_some())
            });
            if allowed && bound && unicast(ip) {
                ips.push(ip);
            }
        }
        if ips.is_empty() {
            return Err(WebRtcClientError::NoIceCandidates {
                ipv4: self.candidates.iter().any(IpAddr::is_ipv4),
                ipv6: self.candidates.iter().any(IpAddr::is_ipv6),
                explicit: self.explicit,
            });
        }
        Ok(ips)
    }

    pub(super) fn tcp_bind(&self, peer: IpAddr) -> Option<SocketAddr> {
        if !self
            .candidates
            .iter()
            .any(|ip| ip.is_ipv4() == peer.is_ipv4() && unicast(*ip))
        {
            return None;
        }
        let bind = if self.bind.is_unspecified() {
            wildcard(peer)
        } else if self.bind.is_ipv4() == peer.is_ipv4() {
            self.bind
        } else if !self.explicit && self.bind.is_loopback() && peer.is_loopback() {
            if peer.is_ipv4() {
                Ipv4Addr::LOCALHOST.into()
            } else {
                Ipv6Addr::LOCALHOST.into()
            }
        } else {
            return None;
        };
        Some(SocketAddr::new(bind, 0))
    }
}

fn unicast(ip: IpAddr) -> bool {
    !ip.is_unspecified()
        && !ip.is_multicast()
        && match ip {
            IpAddr::V4(ip) => !ip.is_broadcast() && !ip.is_link_local(),
            IpAddr::V6(ip) => !ip.is_unicast_link_local(),
        }
}

fn wildcard(ip: IpAddr) -> IpAddr {
    if ip.is_ipv4() {
        Ipv4Addr::UNSPECIFIED.into()
    } else {
        Ipv6Addr::UNSPECIFIED.into()
    }
}

fn route_source(dst: SocketAddr) -> Option<IpAddr> {
    let socket = UdpSocket::bind(SocketAddr::new(wildcard(dst.ip()), 0)).ok()?;
    socket.connect(dst).ok()?;
    Some(socket.local_addr().ok()?.ip().to_canonical())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn automatic_routes_keep_localhost_and_mapped_literals_on_loopback() {
        for (host, ipv6) in [
            ("localhost", false),
            ("LocalHost.", false),
            ("127.0.0.2", false),
            ("[::ffff:127.0.0.1]", false),
            ("[::1]", true),
        ] {
            for role in ["whep", "whip"] {
                let url = Url::parse(&format!("http://{host}:18080/{role}/live/cam")).unwrap();
                let plan = Interfaces::resolve(&WebRtcClientConfig::default(), &url)
                    .await
                    .unwrap();
                assert!(plan.bind.is_loopback());
                assert_eq!(plan.bind.is_ipv6(), ipv6, "{host}");
                let active = plan.active(None).unwrap();
                assert!(active.iter().all(IpAddr::is_loopback));
                assert!(active.contains(&plan.bind));
            }
        }
    }

    #[test]
    fn dns_route_order_tracks_the_destination_and_rejects_unrelated_interfaces() {
        let destinations = [
            "[2001:db8::10]:443",
            "192.0.2.10:443",
            "192.0.2.11:443",
            "192.0.2.12:443",
            "127.0.0.1:443",
            "198.51.100.1:443",
            "198.51.100.2:443",
            "198.51.100.3:443",
        ]
        .map(|s| s.parse().unwrap());
        let preferred: IpAddr = "2001:db8:23::5".parse().unwrap();
        let nic1: IpAddr = "192.0.2.15".parse().unwrap();
        let nic2: IpAddr = "198.51.100.15".parse().unwrap();
        let plan = Interfaces::routed(&destinations, |dst| match dst {
            _ if dst == destinations[0] => Some(preferred),
            _ if dst == destinations[1] || dst == destinations[2] => Some(nic1),
            _ if dst == destinations[3] => None,
            _ if dst == destinations[5] => Some(nic2),
            _ if dst == destinations[6] => Some(Ipv4Addr::LOCALHOST.into()),
            _ if dst == destinations[7] => Some(preferred), // wrong family
            _ => panic!("a direct loopback address needs no route lookup"),
        })
        .unwrap();
        assert_eq!(plan.bind, IpAddr::V6(Ipv6Addr::UNSPECIFIED));
        assert_eq!(plan.active(None).unwrap(), [preferred, nic1, nic2]);
        let no_route = Interfaces::routed(&destinations, |_| None).err().unwrap();
        assert!(no_route.is_transport_interruption());
        assert_eq!(
            no_route.diagnostic().unwrap().code(),
            "webrtc.no_ice_candidates"
        );
        assert!(!format!("{no_route:?} {no_route}").contains("192.0.2."));
    }

    #[tokio::test]
    async fn explicit_interfaces_are_authoritative_and_missing_socket_families_are_not_advertised()
    {
        let target = Url::parse("https://unresolved.invalid/private?token=secret").unwrap();
        let pinned: IpAddr = "192.0.2.42".parse().unwrap();
        let alternate: IpAddr = "2001:db8::77".parse().unwrap();
        let mut config = WebRtcClientConfig {
            bind_address: pinned,
            ..Default::default()
        };
        let plan = Interfaces::resolve(&config, &target).await.unwrap();
        assert_eq!(plan.active(None).unwrap(), [pinned]);
        assert_eq!(plan.tcp_bind(pinned).unwrap().ip(), pinned);
        assert_eq!(plan.tcp_bind(alternate), None);
        config.candidate_ips = vec![alternate];
        let error = Interfaces::resolve(&config, &target).await.err().unwrap();
        assert!(!error.is_transport_interruption());
        assert!(!format!("{error:?} {error}").contains("secret"));
        config.bind_address = Ipv4Addr::LOCALHOST.into();
        config.candidate_ips = vec![config.bind_address, Ipv6Addr::LOCALHOST.into()];
        let plan = Interfaces::resolve(&config, &target).await.unwrap();
        assert_eq!(plan.active(None).unwrap(), [config.bind_address]);
        assert_eq!(plan.tcp_bind(Ipv6Addr::LOCALHOST.into()), None);

        config.bind_address = Ipv4Addr::UNSPECIFIED.into();
        config.candidate_ips = vec![pinned, alternate, pinned];
        let plan = Interfaces::resolve(&config, &target).await.unwrap();
        let socket = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let bound = BoundUdpSockets {
            port: socket.local_addr().unwrap().port(),
            v4: Some(std::sync::Arc::new(socket)),
            v6: None,
        };
        assert_eq!(plan.active(None).unwrap(), [pinned, alternate]);
        assert_eq!(plan.active(Some(&bound)).unwrap(), [pinned]);
    }
}
