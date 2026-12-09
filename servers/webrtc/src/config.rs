use std::net::IpAddr;

use serde::Deserialize;
use server_utils::contracts::webrtc::{IceMode, IceServerConfig};
pub use webrtc_proto::transport::detect_default_candidate_ips;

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
