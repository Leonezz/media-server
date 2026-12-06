use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::Deserialize;
use server_utils::contracts::webrtc::{IceMode, IceServerConfig};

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
                            // Exclude link-local (`fe80::/10` or non-zero scope_id), loopback, unspecified, multicast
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

#[derive(Debug, Clone, Deserialize)]
pub struct WebRtcServerConfig {
    #[serde(default = "default_enable")]
    pub enable: bool,
    #[serde(default = "default_address")]
    pub address: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "detect_default_candidate_ips")]
    pub candidate_ips: Vec<IpAddr>,
    /// Optional NAT 1:1 public EIPs advertised in SDP `a=candidate` instead of private NIC IPs.
    #[serde(default)]
    pub announced_ips: Vec<IpAddr>,
    /// Default ICE operating mode (`Lite` or `Full`).
    #[serde(default)]
    pub ice_mode: IceMode,
    /// Enable RFC 6544 / RFC 4571 `ICE-TCP` (`tcptype passive`) listener on the same port.
    #[serde(default = "default_enable_tcp")]
    pub enable_tcp: bool,
    /// Configured STUN/TURN servers (used for `Link` headers and Full-ICE `srflx`/`relay` gathering).
    #[serde(default)]
    pub ice_servers: Vec<IceServerConfig>,
    /// RFC 7675 ICE consent freshness timeout (ms) and fallback session timeout (default 30_000ms).
    #[serde(default = "default_ice_timeout_ms")]
    pub ice_timeout_ms: u64,
}

impl WebRtcServerConfig {
    /// Effective candidate IPs advertised in local SDP (`announced_ips` if non-empty, else `candidate_ips`).
    pub fn effective_candidate_ips(&self) -> &[IpAddr] {
        if !self.announced_ips.is_empty() {
            &self.announced_ips
        } else {
            &self.candidate_ips
        }
    }
}

fn default_enable() -> bool {
    true
}

fn default_enable_tcp() -> bool {
    true
}

fn default_address() -> String {
    "0.0.0.0".to_string()
}

fn default_port() -> u16 {
    8000
}

fn default_ice_timeout_ms() -> u64 {
    30_000
}

impl Default for WebRtcServerConfig {
    fn default() -> Self {
        Self {
            enable: default_enable(),
            address: default_address(),
            port: default_port(),
            candidate_ips: detect_default_candidate_ips(),
            announced_ips: Vec::new(),
            ice_mode: IceMode::Lite,
            enable_tcp: default_enable_tcp(),
            ice_servers: Vec::new(),
            ice_timeout_ms: default_ice_timeout_ms(),
        }
    }
}
