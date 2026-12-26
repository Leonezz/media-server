//! WebRTC sockets and the shared write queue for dual-stack UDP (`udp_v4` +
//! `IPV6_V6ONLY` `udp_v6`), RFC 6544 / RFC 4571 `ICE-TCP` with backpressure protection,
//! Full-ICE TURN relay paths, and host candidate NIC enumeration.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::{TcpListener, UdpSocket};
use yams_diagnostics::{Diagnostic, log_failure};

mod outbound;
mod resolver;
mod tunnel;
pub use outbound::{WriteError, WriteQueue};
pub use resolver::resolve_ice_servers;
pub use tunnel::IceTunnelPool;

/// Identifier distinguishing local transport endpoints inside `IceAgent` and WebRTC sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransportId {
    UdpV4,
    UdpV6,
    Tcp(u64),
    TurnRelay(usize),
    IceTunnel(usize),
}

impl TransportId {
    pub fn protocol_label(self) -> &'static str {
        match self {
            Self::UdpV4 | Self::UdpV6 => "udp",
            Self::Tcp(_) => "tcp",
            Self::TurnRelay(_) => "turn-udp",
            Self::IceTunnel(_) => "ice-tunnel",
        }
    }
}

#[derive(Clone)]
pub struct BoundUdpSockets {
    pub v4: Option<Arc<UdpSocket>>,
    pub v6: Option<Arc<UdpSocket>>,
    pub port: u16,
}

impl BoundUdpSockets {
    pub fn socket_for(&self, dst: SocketAddr) -> Option<&Arc<UdpSocket>> {
        match dst {
            SocketAddr::V4(_) => self.v4.as_ref(),
            SocketAddr::V6(_) => self.v6.as_ref(),
        }
    }
}

/// Detect default ICE host candidate IPs (both IPv4 and global/ULA IPv6).
///
/// On Unix, enumerates active non-loopback, non-point-to-point `AF_INET` and `AF_INET6`
/// network interfaces via `getifaddrs` (filtering unspecified, loopback, multicast, and
/// scoped/link-local `fe80::/10` addresses), and appends `127.0.0.1` as fallback.
pub fn detect_default_candidate_ips() -> Vec<IpAddr> {
    let mut ips = Vec::new();

    #[cfg(unix)]
    {
        // SAFETY: `getifaddrs` allocates a linked list of interface addresses freed by `freeifaddrs`.
        unsafe {
            let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
            if libc::getifaddrs(&mut ifap) == 0 {
                let mut cur = ifap;
                while !cur.is_null() {
                    let ifa = &*cur;
                    let flags = ifa.ifa_flags as i32;
                    let is_up = (flags & libc::IFF_UP) != 0;
                    let is_loopback = (flags & libc::IFF_LOOPBACK) != 0;
                    let is_ptp = (flags & libc::IFF_POINTOPOINT) != 0;
                    if is_up && !is_loopback && !is_ptp && !ifa.ifa_addr.is_null() {
                        let family = (*ifa.ifa_addr).sa_family as i32;
                        if family == libc::AF_INET {
                            let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                            if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() {
                                let addr = IpAddr::V4(ip);
                                if !ips.contains(&addr) {
                                    ips.push(addr);
                                }
                            }
                        } else if family == libc::AF_INET6 {
                            let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                            let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                            let is_unicast_link_local = (ip.segments()[0] & 0xffc0) == 0xfe80;
                            if sin6.sin6_scope_id == 0
                                && !ip.is_loopback()
                                && !ip.is_unspecified()
                                && !ip.is_multicast()
                                && !is_unicast_link_local
                                && ip.to_ipv4_mapped().is_none()
                            {
                                let addr = IpAddr::V6(ip);
                                if !ips.contains(&addr) {
                                    ips.push(addr);
                                }
                            }
                        }
                    }
                    cur = ifa.ifa_next;
                }
                libc::freeifaddrs(ifap);
            } else {
                let error = io::Error::last_os_error();
                log_failure!(
                    WARN,
                    "webrtc.interfaces",
                    &error,
                    error.diagnostic_or("webrtc.interfaces"),
                    "Could not enumerate ICE candidates, keeping loopback"
                );
            }
        }
    }

    #[cfg(not(unix))]
    {
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0")
            && sock.connect("8.8.8.8:80").is_ok()
            && let Ok(local) = sock.local_addr()
        {
            let ip = local.ip();
            if !ip.is_loopback() && !ip.is_unspecified() {
                ips.push(ip);
            }
        }
    }

    let localhost = IpAddr::V4(Ipv4Addr::LOCALHOST);
    if !ips.contains(&localhost) {
        ips.push(localhost);
    }
    ips
}

fn optional_listener<T>(result: io::Result<T>, transport: &'static str, ipv6: bool) -> Option<T> {
    match result {
        Ok(socket) => Some(socket),
        Err(error) => {
            log_failure!(
                DEBUG,
                "webrtc.bind_secondary",
                &error,
                error.diagnostic_or("webrtc.bind"),
                "Continuing ICE with one address family",
                transport = transport,
                ipv6 = ipv6
            );
            None
        }
    }
}

/// Bind explicit IPv4 and/or `IPV6_V6ONLY = true` IPv6 UDP sockets on the same port.
///
/// Avoiding `IPV6_V6ONLY = false` prevents IPv4 peers from appearing as `::ffff:x.x.x.x`
/// `SocketAddr::V6`, which would corrupt STUN `XOR-MAPPED-ADDRESS` address families.
pub fn bind_dual_stack_udp(address: IpAddr, port: u16) -> io::Result<BoundUdpSockets> {
    let primary = bind_udp_socket(SocketAddr::new(address, port))?;
    let port = primary.local_addr()?.port();
    let other = match address {
        IpAddr::V4(v4) if v4.is_unspecified() => Some(IpAddr::V6(Ipv6Addr::UNSPECIFIED)),
        IpAddr::V6(v6) if v6.is_unspecified() => Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
        IpAddr::V4(v4) if v4.is_loopback() => Some(IpAddr::V6(Ipv6Addr::LOCALHOST)),
        _ => None,
    };
    let secondary = other
        .and_then(|ip| {
            optional_listener(
                bind_udp_socket(SocketAddr::new(ip, port)),
                "udp",
                ip.is_ipv6(),
            )
        })
        .map(Arc::new);
    let primary = Some(Arc::new(primary));
    let (v4, v6) = if address.is_ipv4() {
        (primary, secondary)
    } else {
        (secondary, primary)
    };
    Ok(BoundUdpSockets { v4, v6, port })
}

const WEBRTC_UDP_SOCKET_BUF_SIZE: usize = 4 * 1024 * 1024;

/// Bind a single-family socket, including per-session TURN sockets. A buffer
/// tuning failure keeps the platform default without losing the usable path.
pub fn bind_udp_socket(addr: SocketAddr) -> io::Result<UdpSocket> {
    let sock = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        sock.set_only_v6(true)?;
    }
    for (direction, result) in [
        (
            "receive",
            sock.set_recv_buffer_size(WEBRTC_UDP_SOCKET_BUF_SIZE),
        ),
        (
            "send",
            sock.set_send_buffer_size(WEBRTC_UDP_SOCKET_BUF_SIZE),
        ),
    ] {
        if let Err(error) = result {
            log_failure!(
                DEBUG,
                "webrtc.socket_buffer",
                &error,
                error.diagnostic_or("webrtc.socket_buffer"),
                "Using default UDP socket buffer",
                direction = direction,
                bytes = WEBRTC_UDP_SOCKET_BUF_SIZE
            );
        }
    }
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    UdpSocket::from_std(sock.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpPorts {
    pub v4: Option<u16>,
    pub v6: Option<u16>,
}
impl TcpPorts {
    pub fn for_ip(self, ip: IpAddr) -> Option<u16> {
        if ip.is_ipv4() { self.v4 } else { self.v6 }
    }
}

/// Bind dual-stack TCP listeners (`tcp_v4` + `IPV6_V6ONLY` `tcp_v6`) for RFC 6544 ICE-TCP.
pub fn bind_dual_stack_tcp(
    address: IpAddr,
    port: u16,
) -> io::Result<(Option<TcpListener>, Option<TcpListener>, Option<u16>)> {
    match address {
        IpAddr::V4(v4) => {
            let l4 = bind_tcp_v4(SocketAddr::new(IpAddr::V4(v4), port))?;
            let actual_port = l4.local_addr()?.port();
            let v6_target = if v4.is_unspecified() {
                Some(Ipv6Addr::UNSPECIFIED)
            } else if v4.is_loopback() {
                Some(Ipv6Addr::LOCALHOST)
            } else {
                None
            };
            let l6 = v6_target.and_then(|ip6| {
                optional_listener(
                    bind_tcp_v6_only(SocketAddr::new(IpAddr::V6(ip6), actual_port)),
                    "tcp",
                    true,
                )
            });
            Ok((Some(l4), l6, Some(actual_port)))
        }
        IpAddr::V6(v6) => {
            let l6 = bind_tcp_v6_only(SocketAddr::new(IpAddr::V6(v6), port))?;
            let actual_port = l6.local_addr()?.port();
            let l4 = if v6.is_unspecified() {
                optional_listener(
                    bind_tcp_v4(SocketAddr::new(
                        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                        actual_port,
                    )),
                    "tcp",
                    false,
                )
            } else {
                None
            };
            Ok((l4, Some(l6), Some(actual_port)))
        }
    }
}

fn bind_tcp_v4(addr: SocketAddr) -> io::Result<TcpListener> {
    let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    #[cfg(not(windows))]
    sock.set_reuse_address(true)?;
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    sock.listen(512)?;
    TcpListener::from_std(sock.into())
}

fn bind_tcp_v6_only(addr: SocketAddr) -> io::Result<TcpListener> {
    let sock = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    sock.set_only_v6(true)?;
    #[cfg(not(windows))]
    sock.set_reuse_address(true)?;
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    sock.listen(512)?;
    TcpListener::from_std(sock.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dual_stack_udp_port_belongs_to_one_dispatcher() {
        let bound = bind_dual_stack_udp(Ipv4Addr::UNSPECIFIED.into(), 0).unwrap();
        let port = bound.port;
        for address in ["0.0.0.0", "::"] {
            if address == "::" && bound.v6.is_none() {
                continue;
            }
            assert!(matches!(
                bind_dual_stack_udp(address.parse().unwrap(), port),
                Err(err) if err.kind() == io::ErrorKind::AddrInUse
            ));
        }
        drop(bound);
        assert_eq!(
            bind_dual_stack_udp(Ipv4Addr::UNSPECIFIED.into(), port)
                .unwrap()
                .port,
            port
        );
    }

    #[tokio::test]
    async fn dual_stack_tcp_port_belongs_to_one_listener() {
        let std_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let std_port = std_listener.local_addr().unwrap().port();
        assert!(matches!(
            bind_dual_stack_tcp(Ipv4Addr::LOCALHOST.into(), std_port),
            Err(err) if err.kind() == io::ErrorKind::AddrInUse
        ));
        drop(std_listener);

        let (v4, v6, port) = bind_dual_stack_tcp(Ipv4Addr::UNSPECIFIED.into(), 0).unwrap();
        let port = port.unwrap();
        assert!(matches!(
            bind_dual_stack_tcp(Ipv4Addr::UNSPECIFIED.into(), port),
            Err(err) if err.kind() == io::ErrorKind::AddrInUse
        ));
        drop((v4, v6));
    }
}
