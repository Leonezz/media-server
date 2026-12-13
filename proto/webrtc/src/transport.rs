//! Unified transport abstraction (`PeerTransport`) covering Dual-Stack UDP (`udp_v4` +
//! `IPV6_V6ONLY` `udp_v6`), RFC 6544 / RFC 4571 `ICE-TCP` with backpressure protection,
//! Full-ICE TURN relay paths, and host candidate NIC enumeration.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::{
    net::{TcpListener, UdpSocket},
    sync::mpsc,
};
use tokio_util::bytes::Bytes;

mod outbound;
mod resolver;
pub use outbound::{WriteError, WriteQueue};
pub use resolver::resolve_ice_servers;

/// Identifier distinguishing local transport endpoints inside `IceAgent` and WebRTC sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransportId {
    UdpV4,
    UdpV6,
    Tcp(u64),
    TurnRelay(usize),
}

impl TransportId {
    pub fn protocol_label(self) -> &'static str {
        match self {
            Self::UdpV4 | Self::UdpV6 => "udp",
            Self::Tcp(_) => "tcp",
            Self::TurnRelay(_) => "turn-udp",
        }
    }
}

/// Active transport sink used to transmit STUN, DTLS, SRTP, and SRTCP packets.
#[derive(Debug, Clone)]
pub enum PeerTransport {
    Udp {
        id: TransportId,
        socket: Arc<UdpSocket>,
        peer_addr: SocketAddr,
    },
    Tcp {
        id: TransportId,
        peer_addr: SocketAddr,
        tx: mpsc::Sender<Bytes>,
    },
    /// Packet is wrapped via `IceAgent`'s `TurnClientEngine[relay_index]` and sent over `socket` to `turn_server`.
    TurnRelay {
        relay_index: usize,
        socket: Arc<UdpSocket>,
        turn_server_addr: SocketAddr,
        peer_addr: SocketAddr,
    },
}

impl PeerTransport {
    pub fn peer_addr(&self) -> SocketAddr {
        match self {
            Self::Udp { peer_addr, .. }
            | Self::Tcp { peer_addr, .. }
            | Self::TurnRelay { peer_addr, .. } => *peer_addr,
        }
    }

    pub fn transport_id(&self) -> TransportId {
        match self {
            Self::Udp { id, .. } | Self::Tcp { id, .. } => *id,
            Self::TurnRelay { relay_index, .. } => TransportId::TurnRelay(*relay_index),
        }
    }

    /// Send control-plane datagram (STUN, DTLS flight, SRTCP feedback).
    pub async fn send_control_raw(&self, payload: &[u8]) {
        match self {
            Self::Udp {
                socket, peer_addr, ..
            } => {
                let _ = socket.send_to(payload, *peer_addr).await;
            }
            Self::Tcp { tx, .. } => {
                let _ = tx.send(Bytes::copy_from_slice(payload)).await;
            }
            Self::TurnRelay {
                socket,
                turn_server_addr,
                ..
            } => {
                let _ = socket.send_to(payload, *turn_server_addr).await;
            }
        }
    }

    /// Send media-plane SRTP packet without head-of-line blocking on congested TCP sockets.
    /// Returns `false` if dropped due to TCP send-buffer backpressure.
    pub async fn send_media_raw(&self, payload: &[u8]) -> bool {
        match self {
            Self::Udp {
                socket, peer_addr, ..
            } => {
                let _ = socket.send_to(payload, *peer_addr).await;
                true
            }
            Self::Tcp { tx, .. } => tx.try_send(Bytes::copy_from_slice(payload)).is_ok(),
            Self::TurnRelay {
                socket,
                turn_server_addr,
                ..
            } => {
                let _ = socket.send_to(payload, *turn_server_addr).await;
                true
            }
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

/// Bind explicit IPv4 and/or `IPV6_V6ONLY = true` IPv6 UDP sockets on the same port.
///
/// Avoiding `IPV6_V6ONLY = false` prevents IPv4 peers from appearing as `::ffff:x.x.x.x`
/// `SocketAddr::V6`, which would corrupt STUN `XOR-MAPPED-ADDRESS` address families.
pub fn bind_dual_stack_udp(address: IpAddr, port: u16) -> io::Result<BoundUdpSockets> {
    match address {
        IpAddr::V4(v4) if v4.is_unspecified() => {
            let s4 = bind_udp_v4(SocketAddr::new(IpAddr::V4(v4), port))?;
            let actual_port = s4.local_addr()?.port();
            let s6 = bind_udp_v6_only(SocketAddr::new(
                IpAddr::V6(Ipv6Addr::UNSPECIFIED),
                actual_port,
            ))
            .ok()
            .map(Arc::new);
            Ok(BoundUdpSockets {
                v4: Some(Arc::new(s4)),
                v6: s6,
                port: actual_port,
            })
        }
        IpAddr::V6(v6) if v6.is_unspecified() => {
            let s6 = bind_udp_v6_only(SocketAddr::new(IpAddr::V6(v6), port))?;
            let actual_port = s6.local_addr()?.port();
            let s4 = bind_udp_v4(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                actual_port,
            ))
            .ok()
            .map(Arc::new);
            Ok(BoundUdpSockets {
                v4: s4,
                v6: Some(Arc::new(s6)),
                port: actual_port,
            })
        }
        IpAddr::V4(v4) => {
            let s4 = bind_udp_v4(SocketAddr::new(IpAddr::V4(v4), port))?;
            let actual_port = s4.local_addr()?.port();
            let s6 = if v4.is_loopback() {
                bind_udp_v6_only(SocketAddr::new(
                    IpAddr::V6(Ipv6Addr::LOCALHOST),
                    actual_port,
                ))
                .ok()
                .map(Arc::new)
            } else {
                None
            };
            Ok(BoundUdpSockets {
                v4: Some(Arc::new(s4)),
                v6: s6,
                port: actual_port,
            })
        }
        IpAddr::V6(v6) => {
            let s6 = bind_udp_v6_only(SocketAddr::new(IpAddr::V6(v6), port))?;
            let actual_port = s6.local_addr()?.port();
            Ok(BoundUdpSockets {
                v4: None,
                v6: Some(Arc::new(s6)),
                port: actual_port,
            })
        }
    }
}

const WEBRTC_UDP_SOCKET_BUF_SIZE: usize = 4 * 1024 * 1024;

fn bind_udp_v4(addr: SocketAddr) -> io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_recv_buffer_size(WEBRTC_UDP_SOCKET_BUF_SIZE);
    let _ = sock.set_send_buffer_size(WEBRTC_UDP_SOCKET_BUF_SIZE);
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    UdpSocket::from_std(sock.into())
}

fn bind_udp_v6_only(addr: SocketAddr) -> io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_only_v6(true)?;
    let _ = sock.set_recv_buffer_size(WEBRTC_UDP_SOCKET_BUF_SIZE);
    let _ = sock.set_send_buffer_size(WEBRTC_UDP_SOCKET_BUF_SIZE);
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    UdpSocket::from_std(sock.into())
}

/// Bound passive ICE ports. A missing family must not appear in ICE or SDP.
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
                bind_tcp_v6_only(SocketAddr::new(IpAddr::V6(ip6), actual_port)).ok()
            });
            Ok((Some(l4), l6, Some(actual_port)))
        }
        IpAddr::V6(v6) => {
            let l6 = bind_tcp_v6_only(SocketAddr::new(IpAddr::V6(v6), port))?;
            let actual_port = l6.local_addr()?.port();
            let l4 = if v6.is_unspecified() {
                bind_tcp_v4(SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                    actual_port,
                ))
                .ok()
            } else {
                None
            };
            Ok((l4, Some(l6), Some(actual_port)))
        }
    }
}

fn bind_tcp_v4(addr: SocketAddr) -> io::Result<TcpListener> {
    let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    sock.set_reuse_address(true)?;
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    sock.listen(512)?;
    TcpListener::from_std(sock.into())
}

fn bind_tcp_v6_only(addr: SocketAddr) -> io::Result<TcpListener> {
    let sock = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    sock.set_only_v6(true)?;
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
}
