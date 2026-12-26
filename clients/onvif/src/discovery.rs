//! Opt-in ONVIF WS-Discovery client with `RelatesTo` validation and bounded response budgets.

use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::{Duration, Instant},
};

use onvif_formats::{
    ProbeMatch, ProbeMatchesDocument, WS_DISCOVERY_MULTICAST_ADDR, WS_DISCOVERY_PORT,
};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use uuid::Uuid;

use crate::errors::{OnvifClientError, OnvifClientResult};

pub const MAX_DISCOVERY_DATAGRAM_BYTES: usize = 64 * 1024;
pub const MAX_DISCOVERED_DEVICES: usize = 64;

#[derive(Debug, Clone)]
pub struct DiscoveryOptions {
    /// Must be explicitly enabled before transmitting multicast UDP probes.
    pub allow_lan_multicast: bool,
    pub target: SocketAddr,
    pub interface: Ipv4Addr,
    pub timeout: Duration,
    pub max_devices: usize,
}

impl Default for DiscoveryOptions {
    fn default() -> Self {
        let addr: Ipv4Addr = WS_DISCOVERY_MULTICAST_ADDR
            .parse()
            .expect("valid multicast IP");
        Self {
            allow_lan_multicast: false,
            target: SocketAddr::V4(SocketAddrV4::new(addr, WS_DISCOVERY_PORT)),
            interface: Ipv4Addr::UNSPECIFIED,
            timeout: Duration::from_secs(2),
            max_devices: MAX_DISCOVERED_DEVICES,
        }
    }
}

pub async fn discover_onvif_devices(opts: &DiscoveryOptions) -> OnvifClientResult<Vec<ProbeMatch>> {
    if !opts.allow_lan_multicast {
        return Err(OnvifClientError::MulticastDisabled);
    }
    let max_devices = opts.max_devices.min(MAX_DISCOVERED_DEVICES);
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_nonblocking(true)?;
    if let SocketAddr::V4(v4) = opts.target
        && v4.ip().is_multicast()
    {
        sock.set_multicast_if_v4(&opts.interface)?;
        sock.set_multicast_loop_v4(opts.interface.is_loopback())?;
        sock.set_multicast_ttl_v4(1)?;
    }
    sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())?;
    let udp = UdpSocket::from_std(sock.into())?;

    let message_id = format!("urn:uuid:{}", Uuid::now_v7());
    let probe_xml = ProbeMatchesDocument::build_probe_xml(&message_id)?;
    udp.send_to(probe_xml.as_bytes(), opts.target).await?;

    let deadline = Instant::now() + opts.timeout;
    let mut buf = vec![0u8; MAX_DISCOVERY_DATAGRAM_BYTES];
    let mut found = Vec::new();
    while found.len() < max_devices {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let Ok(res) = tokio::time::timeout(remaining, udp.recv_from(&mut buf)).await else {
            break;
        };
        let Ok((len, _)) = res else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&buf[..len]) else {
            continue;
        };
        let Ok(doc) = ProbeMatchesDocument::parse(text) else {
            continue;
        };
        // Reject spoofed/unsolicited responses not correlated to this Probe's MessageID.
        if doc.relates_to.as_deref() != Some(message_id.as_str()) {
            continue;
        }
        for m in doc.matches {
            if found.len() >= max_devices {
                break;
            }
            if !found
                .iter()
                .any(|existing: &ProbeMatch| existing.endpoint_address == m.endpoint_address)
            {
                found.push(m);
            }
        }
    }
    Ok(found)
}
