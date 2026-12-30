use std::{
    net::{IpAddr, Ipv4Addr},
    time::Duration,
};

use mpegts_adapter::MpegTsMuxPlan;
use rist_proto::{DEFAULT_RIST_BUFFER_MS, DEFAULT_RIST_VIRT_DST_PORT, RistProfile};
use utils::net::UdpPairAlignment;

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
    /// Optional MPEG-TS output layout for egress only. Ingest follows the PMT.
    pub egress_mux: Option<MpegTsMuxPlan>,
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
            egress_mux: None,
            max_sessions: 64,
            idle_timeout: Duration::from_secs(5),
        }
    }
}

impl RistServerConfig {
    pub fn validate(&self) -> RistServerResult<()> {
        if self.mode == RistServerMode::Ingest && self.egress_mux.is_some() {
            return Err(RistServerError::InvalidConfig(
                "egress_mux is only valid for RIST egress",
            ));
        }
        if self.profile == RistProfile::Simple && self.port != 0 {
            // VSF TR-06-1:2020 §5.1.1 constrains the receiver's destination
            // pair. YAMS egress uses two consecutive source ports by choice.
            let alignment = match self.mode {
                RistServerMode::Ingest => UdpPairAlignment::Even,
                RistServerMode::Egress => UdpPairAlignment::Any,
            };
            if alignment.second_port(self.port).is_none() {
                return Err(RistServerError::InvalidConfig(match self.mode {
                    RistServerMode::Ingest => "Simple receiver needs an even RTP port in 2..=65534",
                    RistServerMode::Egress => "Simple sender needs a free adjacent RTCP port",
                }));
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_receive_alignment_does_not_restrict_main_or_source_ports() {
        let mut config = RistServerConfig {
            profile: RistProfile::Simple,
            ..Default::default()
        };
        for port in [0, 2, 65534] {
            config.port = port;
            config.validate().unwrap();
        }
        for port in [1, 5001, 65535] {
            config.port = port;
            assert!(config.validate().is_err());
        }
        config.mode = RistServerMode::Egress;
        assert!(config.validate().is_err());
        config.port = 5001;
        config.validate().unwrap();
        config.profile = RistProfile::Main;
        config.port = u16::MAX;
        config.validate().unwrap();
    }
}
