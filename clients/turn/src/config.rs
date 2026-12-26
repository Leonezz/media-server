//! Transport policy for the standalone TURN driver.
use std::net::SocketAddr;

use client_utils::tls::ClientTlsConfig;
use turn_proto::engine::TurnParameters;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TurnControlTransport {
    #[default]
    Udp,
    Tcp,
    Tls,
    Dtls,
}

impl TurnControlTransport {
    pub fn is_reliable(self) -> bool {
        matches!(self, Self::Tcp | Self::Tls)
    }
}

#[derive(Clone)]
pub struct TurnClientConfig {
    pub parameters: TurnParameters,
    pub control_transport: TurnControlTransport,
    pub server_name: Option<String>,
    pub tls: ClientTlsConfig,
}

impl std::fmt::Debug for TurnClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnClientConfig")
            .field("parameters", &self.parameters)
            .field("control_transport", &self.control_transport)
            .finish_non_exhaustive()
    }
}

impl TurnClientConfig {
    pub fn new(
        server_addr: SocketAddr,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            parameters: TurnParameters::new(server_addr, username, password),
            control_transport: TurnControlTransport::Udp,
            server_name: None,
            tls: ClientTlsConfig::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TurnControlTransport::*;

    #[test]
    fn reliable_transactions_only_on_stream_transports() {
        assert!(Tcp.is_reliable() && Tls.is_reliable());
        assert!(!Udp.is_reliable() && !Dtls.is_reliable());
    }
}
