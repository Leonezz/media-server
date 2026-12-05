use std::net::{IpAddr, Ipv4Addr};

use serde::Deserialize;

/// Detect default ICE host candidate IPs.
///
/// On Unix, enumerates active non-loopback, non-point-to-point (excluding VPN TUN interfaces)
/// IPv4 network interfaces via `getifaddrs`, and appends `127.0.0.1` as fallback.
/// On non-Unix, falls back to an unconnected `UdpSocket::connect` routing-table lookup.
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
    #[serde(default = "default_ice_timeout_ms")]
    pub ice_timeout_ms: u64,
}

fn default_enable() -> bool {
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
            ice_timeout_ms: default_ice_timeout_ms(),
        }
    }
}
