use std::{
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoqServerConfig {
    pub enable: bool,
    pub address: IpAddr,
    pub port: u16,
    pub webtransport_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<PathBuf>,
    pub max_concurrent_sessions: usize,
    pub max_pending_video_groups: usize,
    pub setup_timeout_ms: u64,
    pub idle_timeout_ms: u64,
}

impl Default for MoqServerConfig {
    fn default() -> Self {
        Self {
            enable: false,
            address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: 4443,
            webtransport_path: "/moq".to_owned(),
            cert_path: None,
            key_path: None,
            max_concurrent_sessions: 2048,
            max_pending_video_groups: 2,
            setup_timeout_ms: 5_000,
            idle_timeout_ms: 30_000,
        }
    }
}
