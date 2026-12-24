use std::{
    net::{IpAddr, Ipv4Addr},
    str::FromStr,
};

use ice_formats::{IceMode, IceServerConfig};
use webrtc_proto::transport::detect_default_candidate_ips;
use yams_diagnostics::{Diagnostic, Reason, ResultExt, frame, reason, with_context};

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum WebRtcConfigError {
    #[error("expected one or more IP addresses")]
    EmptyIps,
    #[error("expected a unicast address at entry {number}")]
    NotUnicast { number: usize },
    #[context]
    #[error("invalid IP address in list")]
    Address,
    #[context]
    #[error("invalid STUN or TURN server")]
    Server,
    #[error("expected disabled, best-effort or required")]
    IceTcp,
}

impl Diagnostic for WebRtcConfigError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::EmptyIps => reason!("webrtc.empty_ips"),
            Self::NotUnicast { number } => reason!("webrtc.not_unicast", number = *number),
            Self::Address(source) => source.diagnostic_or("webrtc.invalid_address"),
            Self::Server(source) => source.diagnostic_or("webrtc.ice_server"),
            Self::IceTcp => reason!("webrtc.ice_tcp"),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExplicitIps(Vec<IpAddr>);

impl TryFrom<Vec<IpAddr>> for ExplicitIps {
    type Error = WebRtcConfigError;

    fn try_from(ips: Vec<IpAddr>) -> Result<Self, Self::Error> {
        if ips.is_empty() {
            return Err(WebRtcConfigError::EmptyIps);
        }
        if let Some(index) = ips
            .iter()
            .position(|ip| ip.is_unspecified() || ip.is_multicast())
        {
            return Err(WebRtcConfigError::NotUnicast { number: index + 1 });
        }
        Ok(Self(ips))
    }
}

impl FromStr for ExplicitIps {
    type Err = WebRtcConfigError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        raw.split(',')
            .enumerate()
            .map(|(index, s)| {
                s.trim()
                    .parse::<IpAddr>()
                    .ctx(WebRtcConfigError::Address, |_| {
                        frame!("webrtc.parse_address", number = index + 1)
                            .with_reason(reason!("webrtc.invalid_address"))
                    })
            })
            .collect::<Result<Vec<_>, _>>()?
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
    type Err = WebRtcConfigError;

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
    type Error = WebRtcConfigError;

    fn try_from(entries: Vec<IceServerConfig>) -> Result<Self, Self::Error> {
        for (index, server) in entries.iter().enumerate() {
            server.host_port().ctx(WebRtcConfigError::Server, |error| {
                frame!("webrtc.ice_server", number = index + 1).with_reason(error.diagnostic())
            })?;
        }
        Ok(Self(entries))
    }
}

impl FromStr for IceServers {
    type Err = WebRtcConfigError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if raw.trim().is_empty() {
            return Ok(Self::default());
        }
        raw.split(',')
            .enumerate()
            .map(|(index, value)| {
                IceServerConfig::parse_entry(value).ctx(WebRtcConfigError::Server, |error| {
                    frame!("webrtc.ice_server", number = index + 1).with_reason(error.diagnostic())
                })
            })
            .collect::<Result<_, _>>()
            .map(Self)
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
    type Err = WebRtcConfigError;
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "disabled" => Ok(Self::Disabled),
            "best-effort" => Ok(Self::BestEffort),
            "required" => Ok(Self::Required),
            _ => Err(WebRtcConfigError::IceTcp),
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
    pub ice_tls: client_utils::tls::ClientTlsConfig,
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
            ice_tls: client_utils::tls::ClientTlsConfig::default(),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programmatic_and_text_ice_servers_reject_the_same_invalid_endpoint() {
        let raw = "turn:PRIVATE_HOST:bad";
        let programmatic = IceServers::try_from(vec![
            IceServerConfig::stun("stun:host"),
            IceServerConfig::turn(raw, "PRIVATE_USER", "PRIVATE_CREDENTIAL"),
        ]);
        let parsed = "stun:host,turn:PRIVATE_USER:PRIVATE_CREDENTIAL@PRIVATE_HOST:bad".parse();
        for result in [programmatic, parsed] {
            let Err(error) = result else {
                panic!("bad ICE server accepted")
            };
            assert!(matches!(error, WebRtcConfigError::Server(_)));
            assert!(yams_diagnostics::find_source::<std::num::ParseIntError>(&error).is_some());
            let report = yams_diagnostics::DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "ice.port");
            assert!(report.to_string().contains("number=2"));
            assert!(!format!("{error} {error:?} {report}").contains("PRIVATE"));
        }
    }
}
