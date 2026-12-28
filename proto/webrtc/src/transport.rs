//! Transport identities and advertised ICE-TCP capabilities supplied by the driver.

use std::net::IpAddr;

/// Identifier distinguishing local transport endpoints inside `IceAgent` and WebRTC sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransportId {
    UdpV4,
    UdpV6,
    Tcp(u64),
    TurnRelay(usize),
    IceTunnel(usize),
}

impl TransportId {
    pub fn protocol_label(self) -> &'static str {
        match self {
            Self::UdpV4 | Self::UdpV6 => "udp",
            Self::Tcp(_) => "tcp",
            Self::TurnRelay(_) => "turn-udp",
            Self::IceTunnel(_) => "ice-tunnel",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpPorts {
    pub v4: Option<u16>,
    pub v6: Option<u16>,
}
impl TcpPorts {
    pub fn for_ip(self, ip: IpAddr) -> Option<u16> {
        if ip.is_ipv4() { self.v4 } else { self.v6 }
    }
}
