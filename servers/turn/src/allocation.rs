//! Single-loop lock-free TURN Allocation runner backed by Sans-I/O [`TurnAllocationEngine`].

#[cfg(unix)]
use std::mem::MaybeUninit;
#[cfg(any(unix, test))]
use std::net::{Ipv4Addr, Ipv6Addr};
use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

#[cfg(any(unix, test))]
use pnet::packet::{
    Packet,
    icmp::{IcmpTypes, destination_unreachable::IcmpCodes},
    icmpv6::Icmpv6Types,
    ip::IpNextHeaderProtocols,
    ipv4::Ipv4Packet,
    ipv6::Ipv6Packet,
    udp::UdpPacket,
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
};
use tokio_util::bytes::BytesMut;
use turn_formats::channel_data::ChannelData;
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure};

use crate::{
    allocation_engine::{RelayPeerPolicy, TurnAllocationEngine},
    errors::{TurnSessionError, TurnSessionResult},
    five_tuple::FiveTuple,
    obs::TurnAllocationObs,
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    Queued,
    Dropped,
    Closed,
}

/// Datagrams may be dropped under pressure. Control requests and their
/// acknowledgements always use the reliable command path instead.
pub(crate) fn try_datagram<T>(
    sender: &mpsc::Sender<T>,
    message: T,
    dropped: &mut FailureCount,
    operation: &'static str,
) -> Delivery {
    match sender.try_send(message) {
        Ok(()) => Delivery::Queued,
        Err(mpsc::error::TrySendError::Closed(_)) => Delivery::Closed,
        Err(mpsc::error::TrySendError::Full(_)) => {
            if let Some(count) = dropped.record() {
                tracing::warn!(
                    operation,
                    code = "queue.full",
                    count,
                    capacity = sender.max_capacity(),
                    "TURN datagram dropped"
                );
            }
            Delivery::Dropped
        }
    }
}

fn reply<T>(
    tx: oneshot::Sender<TurnSessionResult<T>>,
    result: TurnSessionResult<T>,
    operation: &'static str,
) {
    // The requester can shut down after the operation commits. Never replay it.
    if let Err(abandoned) = tx.send(result) {
        match abandoned {
            Ok(_) => tracing::debug!(
                operation,
                code = "turn.reply_abandoned",
                "TURN requester left after commit"
            ),
            Err(error) => log_failure!(
                DEBUG,
                "turn.reply",
                &error,
                error.diagnostic_or("turn.request"),
                "TURN requester left before failure notification",
                method = operation
            ),
        }
    }
}

#[derive(Debug)]
pub enum AllocationCommand {
    CreatePermission {
        peer_ips: Vec<IpAddr>,
        result_tx: oneshot::Sender<TurnSessionResult<()>>,
    },
    CreateChannelBinding {
        channel_number: u16,
        peer_addr: SocketAddr,
        result_tx: oneshot::Sender<TurnSessionResult<()>>,
    },
    Send {
        peer_addr: SocketAddr,
        data: Vec<u8>,
        require_no_fragment: bool,
    },
    ChannelData(ChannelData),
    Refresh {
        lifetime: Option<Duration>,
        address_family: Option<iana_formats::address_family::AddressFamily>,
        result_tx: oneshot::Sender<TurnSessionResult<Duration>>,
    },
    Connect {
        peer_addr: SocketAddr,
        result_tx: oneshot::Sender<TurnSessionResult<u32>>,
    },
}

impl fmt::Display for AllocationCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreatePermission { peer_ips, .. } => {
                write!(f, "CreatePermission(peers={:?})", peer_ips)
            }
            Self::CreateChannelBinding {
                channel_number,
                peer_addr,
                ..
            } => write!(f, "ChannelBind(0x{:04x} -> {})", channel_number, peer_addr),
            Self::Send {
                peer_addr,
                data,
                require_no_fragment,
            } => write!(
                f,
                "Send(peer={}, len={}, df={})",
                peer_addr,
                data.len(),
                require_no_fragment
            ),
            Self::ChannelData(data) => write!(
                f,
                "ChannelData(0x{:04x}, len={})",
                data.channel_number,
                data.application_data.len()
            ),
            Self::Refresh { lifetime, .. } => write!(f, "Refresh(lifetime={:?})", lifetime),
            Self::Connect { peer_addr, .. } => write!(f, "Connect(peer={})", peer_addr),
        }
    }
}

#[derive(Debug)]
pub enum AllocationEvent {
    RelayedPacket {
        peer_addr: SocketAddr,
        relay_addr: SocketAddr,
        data: BytesMut,
        channel_number: Option<u16>,
    },
    ICMP {
        source_addr: SocketAddr,
        destination_addr: SocketAddr,
        icmp_type: u8,
        icmp_code: u8,
        mtu: Option<u32>,
    },
    ConnectionAttempt {
        connection_id: u32,
        peer_addr: SocketAddr,
    },
}

#[derive(Debug)]
pub struct Allocation {
    fivetuple: FiveTuple,
    engine: TurnAllocationEngine,
    relay_endpoint: UdpSocket,
    relay_icmp_endpoint: Option<socket2::Socket>,
    obs: TurnAllocationObs,
}

#[cfg(any(unix, test))]
type IcmpErrorTuple = (SocketAddr, SocketAddr, u8, u8, Option<u32>);

impl Allocation {
    pub(crate) fn new(
        five_tuple: FiveTuple,
        relay_address: SocketAddr,
        relay_endpoint: UdpSocket,
        relay_icmp_endpoint: Option<socket2::Socket>,
        time_to_expiry: Instant,
    ) -> Self {
        Self {
            fivetuple: five_tuple,
            engine: TurnAllocationEngine::new(relay_address, time_to_expiry),
            relay_endpoint,
            relay_icmp_endpoint,
            obs: TurnAllocationObs::noop(),
        }
    }

    pub fn with_observability(mut self, obs: TurnAllocationObs) -> Self {
        self.obs = obs;
        self
    }

    pub fn with_peer_policy(mut self, policy: RelayPeerPolicy) -> Self {
        self.engine = self.engine.with_peer_policy(policy);
        self
    }

    pub fn five_tuple(&self) -> &FiveTuple {
        &self.fivetuple
    }

    pub fn current_expiry(&self) -> Instant {
        self.engine.expiry()
    }

    pub fn relayed_transport_address(&self) -> SocketAddr {
        self.engine.relayed_addr()
    }

    pub async fn run(
        mut self,
        mut cmd_rx: mpsc::Receiver<AllocationCommand>,
        event_tx: mpsc::Sender<AllocationEvent>,
    ) -> TurnSessionResult<()> {
        let relayed_address = self.engine.relayed_addr();
        let is_ipv6 = relayed_address.is_ipv6();

        #[cfg(unix)]
        #[allow(deprecated)]
        let mut icmp_fd =
            self.relay_icmp_endpoint
                .take()
                .and_then(|socket| match tokio::io::unix::AsyncFd::new(socket) {
                    Ok(fd) => Some(fd),
                    Err(error) => {
                        log_failure!(
                            WARN,
                            "turn.icmp_register",
                            &error,
                            error.diagnostic_or("turn.icmp"),
                            "Continuing TURN allocation without ICMP feedback",
                            ipv6 = is_ipv6
                        );
                        None
                    }
                });

        #[cfg(not(unix))]
        drop(self.relay_icmp_endpoint.take());

        #[cfg(unix)]
        let mut icmp_buf = vec![MaybeUninit::<u8>::uninit(); 1500];
        let mut recv_buf = vec![0u8; 65536];
        let mut send_failures = FailureCount::default();
        let mut dropped = FailureCount::default();

        loop {
            let now = Instant::now();
            if self.engine.is_expired(now) {
                tracing::info!(relay = %relayed_address, "TURN allocation expired");
                break;
            }
            let next_deadline = self.engine.next_timeout();

            tokio::select! {
                cmd = cmd_rx.recv() => {
                    let Some(command) = cmd else {
                        break;
                    };
                    let now = Instant::now();
                    match command {
                        AllocationCommand::CreatePermission { peer_ips, result_tx } => {
                            let res = self.engine.create_permissions(now, &peer_ips);
                            if res.is_ok() {
                                let csv: String = peer_ips
                                    .iter()
                                    .map(|ip| ip.to_string())
                                    .collect::<Vec<_>>()
                                    .join(",");
                                self.obs.on_permission_created(
                                    &csv,
                                    self.engine.permissions(),
                                    self.engine.channel_bindings(),
                                );
                            }
                            reply(result_tx, res, "turn.create_permission");
                        }
                        AllocationCommand::CreateChannelBinding {
                            channel_number,
                            peer_addr,
                            result_tx,
                        } => {
                            let res = self.engine.bind_channel(now, channel_number, peer_addr);
                            if res.is_ok() {
                                self.obs.on_channel_bound(
                                    channel_number,
                                    peer_addr,
                                    self.engine.permissions(),
                                    self.engine.channel_bindings(),
                                );
                            }
                            reply(result_tx, res, "turn.channel_bind");
                        }
                        AllocationCommand::Send {
                            peer_addr,
                            data,
                            require_no_fragment: _require_no_fragment,
                        } => {
                            if !self.engine.is_peer_addr_permitted(now, peer_addr) {
                                self.obs.on_unauthorized_peer(peer_addr);
                                continue;
                            }
                            self.relay_to_peer(peer_addr, &data, false, &mut send_failures).await;
                        }
                        AllocationCommand::ChannelData(cd) => {
                            let Some(peer_addr) = self.engine.resolve_outbound_channel(now, cd.channel_number) else {
                                continue;
                            };
                            self.relay_to_peer(peer_addr, &cd.application_data, true, &mut send_failures).await;
                        }
                        AllocationCommand::Connect { result_tx, .. } => {
                            reply(
                                result_tx,
                                Err(TurnSessionError::InvalidAllocate),
                                "connect",
                            );
                        }
                        AllocationCommand::Refresh {
                            lifetime,
                            address_family: _,
                            result_tx,
                        } => {
                            let granted = self.engine.refresh(now, lifetime);
                            self.obs.on_refreshed(self.engine.expiry(), granted);
                            reply(result_tx, Ok(granted), "turn.refresh");
                            if granted.is_zero() {
                                break;
                            }
                        }
                    }
                }
                recv = self.relay_endpoint.recv_from(&mut recv_buf) => {
                    let (n, peer_addr) = recv.ctx(TurnSessionError::Io, |e|
                        frame!("turn.relay_receive", ipv6 = is_ipv6).with_reason(e.diagnostic()))?;
                    let now = Instant::now();
                    let Some(chan_opt) = self.engine.classify_inbound_peer(now, peer_addr) else {
                        self.obs.on_unauthorized_peer(peer_addr);
                        continue;
                    };
                    let event = AllocationEvent::RelayedPacket {
                        peer_addr, relay_addr: relayed_address,
                        data: BytesMut::from(&recv_buf[..n]), channel_number: chan_opt,
                    };
                    match try_datagram(&event_tx, event, &mut dropped, "turn.relay_to_session") {
                        Delivery::Queued => self.obs.on_peer_to_client_bytes(n),
                        Delivery::Closed => break,
                        Delivery::Dropped => {}
                    }
                }
                icmp_ready = async {
                    #[cfg(unix)]
                    {
                        if let Some(ref fd) = icmp_fd {
                            fd.readable().await
                        } else {
                            std::future::pending().await
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        std::future::pending::<std::io::Result<()>>().await
                    }
                } => {
                    #[cfg(unix)]
                    {
                        let result = match icmp_ready {
                            Ok(mut guard) => match guard.try_io(|inner| inner.get_ref().recv_from(&mut icmp_buf)) {
                                Ok(result) => result,
                                Err(_) => continue, // stale readiness, wait for the next notification
                            },
                            Err(error) => Err(error),
                        };
                        let len = match result {
                            Ok((len, _)) => len,
                            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(error) => {
                                log_failure!(WARN, "turn.icmp_receive", &error, error.diagnostic_or("turn.icmp"),
                                    "Disabling failed ICMP feedback socket", ipv6 = is_ipv6);
                                icmp_fd = None;
                                continue;
                            }
                        };
                        // recv_from initialized the first len bytes.
                        let payload = unsafe {
                            std::slice::from_raw_parts(icmp_buf.as_ptr() as *const u8, len)
                        };
                        if let Some((source_addr, destination_addr, icmp_type, icmp_code, mtu)) =
                            Self::handle_icmp_packet(is_ipv6, payload)?
                            && source_addr == relayed_address
                            && self.engine.is_peer_permitted(Instant::now(), destination_addr.ip())
                        {
                            let event = AllocationEvent::ICMP {
                                source_addr, destination_addr, icmp_type, icmp_code, mtu,
                            };
                            if try_datagram(&event_tx, event, &mut dropped, "turn.relay_to_session") == Delivery::Closed {
                                break;
                            }
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = icmp_ready;
                    }
                }
                _ = tokio::time::sleep_until(next_deadline.into()) => {
                    let now = Instant::now();
                    if self.engine.prune_expired(now) {
                        self.obs.on_sub_tables_pruned(
                            self.engine.permissions(),
                            self.engine.channel_bindings(),
                        );
                    }
                    if self.engine.is_expired(now) {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    async fn relay_to_peer(
        &self,
        peer: SocketAddr,
        payload: &[u8],
        channel: bool,
        failures: &mut FailureCount,
    ) {
        match self.relay_endpoint.send_to(payload, peer).await {
            Ok(bytes) if channel => self.obs.on_client_channel_bytes(bytes),
            Ok(bytes) => self.obs.on_client_send_bytes(bytes),
            Err(error) => {
                if let Some(count) = failures.record() {
                    log_failure!(
                        WARN,
                        "turn.relay_send",
                        &error,
                        error.diagnostic_or("turn.io"),
                        "TURN relay datagram dropped",
                        count = count,
                        bytes = payload.len(),
                        channel = channel,
                        ipv6 = peer.is_ipv6()
                    );
                }
            }
        }
    }

    #[cfg(any(unix, test))]
    fn handle_icmp_packet(
        is_ipv6: bool,
        buffer: &[u8],
    ) -> TurnSessionResult<Option<IcmpErrorTuple>> {
        if !is_ipv6 {
            return Self::handle_icmpv4_packet(buffer);
        }
        Self::handle_icmpv6_packet(buffer)
    }

    #[cfg(any(unix, test))]
    fn handle_icmpv6_packet(buffer: &[u8]) -> TurnSessionResult<Option<IcmpErrorTuple>> {
        let Some(packet) = pnet::packet::icmpv6::Icmpv6Packet::new(buffer) else {
            return Ok(None);
        };
        let icmp_type = packet.get_icmpv6_type();
        let icmp_code = packet.get_icmpv6_code();
        if icmp_type != Icmpv6Types::DestinationUnreachable
            && icmp_type != Icmpv6Types::PacketTooBig
            && icmp_type != Icmpv6Types::TimeExceeded
        {
            return Ok(None);
        }
        let mut mtu = None;
        if icmp_type == Icmpv6Types::PacketTooBig && buffer.len() >= 8 {
            mtu = Some(u32::from_be_bytes([
                buffer[4], buffer[5], buffer[6], buffer[7],
            ]));
        }
        // Skip the 4-byte ICMPv6 message-body header (Unused / MTU) before the invoking IPv6 header.
        let Some(inner_bytes) = packet.payload().get(4..) else {
            return Ok(None);
        };
        let Some(inner_ip) = Ipv6Packet::new(inner_bytes) else {
            return Ok(None);
        };
        if inner_ip.get_next_header() != IpNextHeaderProtocols::Udp {
            return Ok(None);
        }
        let Some(udp_bytes) = inner_bytes.get(40..) else {
            return Ok(None);
        };
        if let Some((source, dest)) = Self::handle_icmp_udp_packet(udp_bytes)? {
            return Ok(Some((
                SocketAddr::new(
                    IpAddr::V6(Ipv6Addr::from(inner_ip.get_source().octets())),
                    source,
                ),
                SocketAddr::new(
                    IpAddr::V6(Ipv6Addr::from(inner_ip.get_destination().octets())),
                    dest,
                ),
                icmp_type.0,
                icmp_code.0,
                mtu,
            )));
        }
        Ok(None)
    }

    #[cfg(any(unix, test))]
    fn handle_icmpv4_packet(buffer: &[u8]) -> TurnSessionResult<Option<IcmpErrorTuple>> {
        // Raw IPPROTO_ICMP sockets prepend the outer IPv4 header; strip it using IHL when present.
        let icmp_bytes = if buffer.first().is_some_and(|b| (b >> 4) == 4)
            && let Some(outer_ip) = Ipv4Packet::new(buffer)
            && outer_ip.get_next_level_protocol() == IpNextHeaderProtocols::Icmp
        {
            let ihl = (outer_ip.get_header_length() as usize) * 4;
            let Some(rest) = (ihl >= 20).then(|| buffer.get(ihl..)).flatten() else {
                return Ok(None);
            };
            rest
        } else {
            buffer
        };
        let Some(packet) = pnet::packet::icmp::IcmpPacket::new(icmp_bytes) else {
            return Ok(None);
        };
        let icmp_type = packet.get_icmp_type();
        let icmp_code = packet.get_icmp_code();
        if icmp_type != IcmpTypes::DestinationUnreachable && icmp_type != IcmpTypes::TimeExceeded {
            return Ok(None);
        }
        let mut mtu = None;
        if icmp_type == IcmpTypes::DestinationUnreachable
            && icmp_code == IcmpCodes::FragmentationRequiredAndDFFlagSet
            && icmp_bytes.len() >= 8
        {
            mtu = Some(u16::from_be_bytes([icmp_bytes[6], icmp_bytes[7]]) as u32);
        }
        // Skip the 4-byte ICMPv4 rest-of-header (unused / next-hop MTU) before the invoking IPv4 header.
        let Some(inner_bytes) = packet.payload().get(4..) else {
            return Ok(None);
        };
        let Some(inner_ip) = Ipv4Packet::new(inner_bytes) else {
            return Ok(None);
        };
        if inner_ip.get_next_level_protocol() != IpNextHeaderProtocols::Udp {
            return Ok(None);
        }
        let inner_ihl = (inner_ip.get_header_length() as usize) * 4;
        let Some(udp_bytes) = (inner_ihl >= 20)
            .then(|| inner_bytes.get(inner_ihl..))
            .flatten()
        else {
            return Ok(None);
        };
        if let Some((source, dest)) = Self::handle_icmp_udp_packet(udp_bytes)? {
            return Ok(Some((
                SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::from(inner_ip.get_source().octets())),
                    source,
                ),
                SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::from(inner_ip.get_destination().octets())),
                    dest,
                ),
                icmp_type.0,
                icmp_code.0,
                mtu,
            )));
        }
        Ok(None)
    }

    #[cfg(any(unix, test))]
    fn handle_icmp_udp_packet(buffer: &[u8]) -> TurnSessionResult<Option<(u16, u16)>> {
        let Some(udp) = UdpPacket::new(buffer) else {
            return Ok(None);
        };
        Ok(Some((udp.get_source(), udp.get_destination())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_icmpv4_fragmentation_needed_with_embedded_udp_tuple_and_mtu() {
        let mut icmp = Vec::new();
        // ICMPv4 header: type 3 (Dest Unreachable), code 4 (Frag Needed), csum, unused, next-hop MTU 1280
        icmp.extend_from_slice(&[3, 4, 0, 0, 0, 0]);
        icmp.extend_from_slice(&1280u16.to_be_bytes());
        // Embedded IPv4 header (20 bytes): IHL=5, truncated total_length=1400, proto=UDP(17), src=192.0.2.1, dst=198.51.100.2
        icmp.extend_from_slice(&[
            0x45, 0, 0x05, 0x78, 0, 0, 0, 0, 64, 17, 0, 0, 192, 0, 2, 1, 198, 51, 100, 2,
        ]);
        // Embedded UDP header (8 bytes): src port 49152, dst port 5000
        icmp.extend_from_slice(&49152u16.to_be_bytes());
        icmp.extend_from_slice(&5000u16.to_be_bytes());
        icmp.extend_from_slice(&8u16.to_be_bytes());
        icmp.extend_from_slice(&0u16.to_be_bytes());

        let mut with_outer_ip = vec![
            0x45, 0, 0, 0, 0, 0, 0, 0, 64, 1, 0, 0, 203, 0, 113, 1, 192, 0, 2, 1,
        ];
        with_outer_ip.extend_from_slice(&icmp);

        for pkt in [&icmp[..], &with_outer_ip[..]] {
            let parsed = Allocation::handle_icmp_packet(false, pkt).unwrap().unwrap();
            assert_eq!(parsed.0, "192.0.2.1:49152".parse().unwrap());
            assert_eq!(parsed.1, "198.51.100.2:5000".parse().unwrap());
            assert_eq!(parsed.2, 3);
            assert_eq!(parsed.3, 4);
            assert_eq!(parsed.4, Some(1280));
        }
    }

    #[test]
    fn parses_icmpv6_packet_too_big_with_embedded_udp_tuple_and_mtu() {
        let mut pkt = Vec::new();
        // ICMPv6 header: type 2 (Packet Too Big), code 0, csum, MTU 1280
        pkt.extend_from_slice(&[2, 0, 0, 0]);
        pkt.extend_from_slice(&1280u32.to_be_bytes());
        // Embedded IPv6 header (40 bytes): version=6, payload_len=8, next_header=UDP(17), hop=64
        pkt.extend_from_slice(&[0x60, 0, 0, 0, 0, 8, 17, 64]);
        pkt.extend_from_slice(&"2001:db8::1".parse::<Ipv6Addr>().unwrap().octets());
        pkt.extend_from_slice(&"2001:db8::2".parse::<Ipv6Addr>().unwrap().octets());
        // Embedded UDP header (8 bytes): src port 49153, dst port 5002
        pkt.extend_from_slice(&49153u16.to_be_bytes());
        pkt.extend_from_slice(&5002u16.to_be_bytes());
        pkt.extend_from_slice(&8u16.to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes());

        let parsed = Allocation::handle_icmp_packet(true, &pkt).unwrap().unwrap();
        assert_eq!(parsed.0, "[2001:db8::1]:49153".parse().unwrap());
        assert_eq!(parsed.1, "[2001:db8::2]:5002".parse().unwrap());
        assert_eq!(parsed.2, 2);
        assert_eq!(parsed.3, 0);
        assert_eq!(parsed.4, Some(1280));
    }
}
