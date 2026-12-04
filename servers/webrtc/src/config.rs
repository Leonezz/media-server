use std::net::{IpAddr, Ipv4Addr};

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct WebRtcServerConfig {
    #[serde(default = "default_enable")]
    pub enable: bool,
    #[serde(default = "default_address")]
    pub address: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_candidate_ips")]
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

fn default_candidate_ips() -> Vec<IpAddr> {
    vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]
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
            candidate_ips: default_candidate_ips(),
            ice_timeout_ms: default_ice_timeout_ms(),
        }
    }
}
