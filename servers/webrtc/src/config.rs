use ice_formats::{IceMode, IceServerConfig};
use std::{
    net::{IpAddr, Ipv4Addr},
    str::FromStr,
};

use webrtc_proto::transport::detect_default_candidate_ips;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExplicitIps(Vec<IpAddr>);

impl TryFrom<Vec<IpAddr>> for ExplicitIps {
    type Error = &'static str;

    fn try_from(ips: Vec<IpAddr>) -> Result<Self, Self::Error> {
        if ips.is_empty()
            || ips
                .iter()
                .any(|ip| ip.is_unspecified() || ip.is_multicast())
        {
            return Err("expected one or more unicast IP addresses");
        }
        Ok(Self(ips))
    }
}

impl FromStr for ExplicitIps {
    type Err = &'static str;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        raw.split(',')
            .map(|s| s.trim().parse::<IpAddr>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "invalid IP address in list")?
            .try_into()
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum CandidateIps {
    #[default]
    Auto,
    Explicit(ExplicitIps),
}

impl FromStr for CandidateIps {
    type Err = &'static str;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if raw.trim().eq_ignore_ascii_case("auto") {
            Ok(Self::Auto)
        } else {
            raw.parse().map(Self::Explicit)
        }
    }
}

/// Validated before DNS resolution and before advertising any TURN credentials.
#[derive(Clone, Default)]
pub struct IceServers(Vec<IceServerConfig>);

impl IceServers {
    pub fn as_slice(&self) -> &[IceServerConfig] {
        &self.0
    }
}

impl TryFrom<Vec<IceServerConfig>> for IceServers {
    type Error = &'static str;

    fn try_from(entries: Vec<IceServerConfig>) -> Result<Self, Self::Error> {
        if entries.iter().any(|server| server.host_port().is_none()) {
            return Err("invalid STUN or TURN server");
        }
        Ok(Self(entries))
    }
}

impl FromStr for IceServers {
    type Err = &'static str;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if raw.trim().is_empty() {
            return Ok(Self::default());
        }
        raw.split(',')
            .map(IceServerConfig::parse_entry)
            .collect::<Option<Vec<_>>>()
            .ok_or("empty ICE server entry")?
            .try_into()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IceTcp {
    Disabled,
    #[default]
    BestEffort,
    Required,
}
impl FromStr for IceTcp {
    type Err = &'static str;
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "disabled" => Ok(Self::Disabled),
            "best-effort" => Ok(Self::BestEffort),
            "required" => Ok(Self::Required),
            _ => Err("expected disabled, best-effort or required"),
        }
    }
}

#[derive(Clone)]
pub struct WebRtcServerConfig {
    pub address: IpAddr,
    pub port: u16,
    pub candidate_ips: CandidateIps,
    /// NAT 1:1 addresses advertised instead of local interfaces.
    pub announced_ips: Option<ExplicitIps>,
    pub ice_mode: IceMode,
    pub ice_tcp: IceTcp,
    pub allow_tcp_fallback: bool,
    pub require_dual_stack: bool,
    pub ice_servers: IceServers,
    pub ice_timeout_ms: u64,
}

impl WebRtcServerConfig {
    pub(crate) fn resolve_candidate_ips(&self) -> Vec<IpAddr> {
        match (&self.announced_ips, &self.candidate_ips) {
            (Some(ips), _) | (None, CandidateIps::Explicit(ips)) => ips.0.clone(),
            (None, CandidateIps::Auto) if !self.address.is_unspecified() => vec![self.address],
            (None, CandidateIps::Auto) => detect_default_candidate_ips(),
        }
    }
}

impl Default for WebRtcServerConfig {
    fn default() -> Self {
        Self {
            address: Ipv4Addr::UNSPECIFIED.into(),
            port: 8000,
            candidate_ips: CandidateIps::Auto,
            announced_ips: None,
            ice_mode: IceMode::Lite,
            ice_tcp: IceTcp::BestEffort,
            allow_tcp_fallback: true,
            require_dual_stack: false,
            ice_servers: IceServers::default(),
            ice_timeout_ms: 30_000,
        }
    }
}
