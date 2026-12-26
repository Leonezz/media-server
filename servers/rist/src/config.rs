use std::{
    net::{IpAddr, Ipv4Addr},
    time::Duration,
};

use rist_proto::{DEFAULT_RIST_BUFFER_MS, DEFAULT_RIST_VIRT_DST_PORT, RistProfile};

use crate::errors::{RistServerError, RistServerResult};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RistServerMode {
    #[default]
    Ingest,
    Egress,
}

#[derive(Debug, Clone)]
pub struct RistServerConfig {
    pub address: IpAddr,
    pub port: u16,
    pub profile: RistProfile,
    pub mode: RistServerMode,
    pub app: String,
    pub stream: String,
    pub virt_dst_port: u16,
    pub buffer_ms: u32,
    pub max_sessions: usize,
    pub idle_timeout: Duration,
}

impl Default for RistServerConfig {
    fn default() -> Self {
        Self {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 1968,
            profile: RistProfile::Main,
            mode: RistServerMode::Ingest,
            app: "live".to_owned(),
            stream: "rist".to_owned(),
            virt_dst_port: DEFAULT_RIST_VIRT_DST_PORT,
            buffer_ms: DEFAULT_RIST_BUFFER_MS,
            max_sessions: 64,
            idle_timeout: Duration::from_secs(5),
        }
    }
}

impl RistServerConfig {
    pub fn validate(&self) -> RistServerResult<()> {
        if self.app.is_empty() || self.stream.is_empty() {
            return Err(RistServerError::InvalidConfig(
                "app and stream cannot be empty",
            ));
        }
        if self.buffer_ms == 0 {
            return Err(RistServerError::InvalidConfig("buffer_ms must be > 0"));
        }
        if self.max_sessions == 0 {
            return Err(RistServerError::InvalidConfig("max_sessions must be > 0"));
        }
        if self.idle_timeout.is_zero() {
            return Err(RistServerError::InvalidConfig("idle_timeout must be > 0"));
        }
        Ok(())
    }
}
