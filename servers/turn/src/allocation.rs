//! Single-loop lock-free TURN Allocation runner backed by Sans-I/O [`TurnAllocationEngine`].

use std::{
    fmt,
    mem::MaybeUninit,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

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

use crate::{
    allocation_engine::TurnAllocationEngine, errors::TurnSessionResult, five_tuple::FiveTuple,
    obs::TurnAllocationObs,
};

#[derive(Debug)]
pub enum AllocationCommond {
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
}

impl fmt::Display for AllocationCommond {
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
}

#[derive(Debug)]
pub struct Allocation {
    fivetuple: FiveTuple,
    engine: TurnAllocationEngine,
    relay_endpoint: UdpSocket,
    relay_icmp_endpoint: Option<socket2::Socket>,
    obs: TurnAllocationObs,
}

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
        mut cmd_rx: mpsc::Receiver<AllocationCommond>,
        event_tx: mpsc::Sender<AllocationEvent>,
    ) -> TurnSessionResult<()> {
        let relayed_address = self.engine.relayed_addr();
        let is_ipv6 = relayed_address.is_ipv6();

        #[cfg(unix)]
        #[allow(deprecated)]
        let icmp_fd = self
            .relay_icmp_endpoint
            .take()
            .and_then(|sock| tokio::io::unix::AsyncFd::new(sock).ok());

        let mut icmp_buf = vec![MaybeUninit::uninit(); 1500];
        let mut recv_buf = vec![0u8; 65536];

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
                        AllocationCommond::CreatePermission { peer_ips, result_tx } => {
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
                            let _ = result_tx.send(res);
                        }
                        AllocationCommond::CreateChannelBinding {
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
                            let _ = result_tx.send(res);
                        }
                        AllocationCommond::Send {
                            peer_addr,
                            data,
                            require_no_fragment: _require_no_fragment,
                        } => {
                            if !self.engine.is_peer_permitted(now, peer_addr.ip()) {
                                self.obs.on_unauthorized_peer(peer_addr);
                                continue;
                            }
                            self.obs.on_client_send_bytes(data.len());
                            let _ = self.relay_endpoint.send_to(&data, peer_addr).await;
                        }
                        AllocationCommond::ChannelData(cd) => {
                            let Some(peer_addr) = self.engine.resolve_outbound_channel(now, cd.channel_number) else {
                                continue;
                            };
                            self.obs.on_client_channel_bytes(cd.application_data.len());
                            let _ = self.relay_endpoint.send_to(&cd.application_data, peer_addr).await;
                        }
                        AllocationCommond::Refresh {
                            lifetime,
                            address_family: _,
                            result_tx,
                        } => {
                            let granted = self.engine.refresh(now, lifetime);
                            self.obs.on_refreshed(self.engine.expiry(), granted);
                            let _ = result_tx.send(Ok(granted));
                            if granted.is_zero() {
                                break;
                            }
                        }
                    }
                }
                recv = self.relay_endpoint.recv_from(&mut recv_buf) => {
                    let (n, peer_addr) = recv?;
                    let now = Instant::now();
                    let Some(chan_opt) = self.engine.classify_inbound_peer(now, peer_addr) else {
                        self.obs.on_unauthorized_peer(peer_addr);
                        continue;
                    };
                    self.obs.on_peer_to_client_bytes(n);
                    let data = BytesMut::from(&recv_buf[..n]);
                    if event_tx
                        .send(AllocationEvent::RelayedPacket {
                            peer_addr,
                            relay_addr: relayed_address,
                            data,
                            channel_number: chan_opt,
                        })
                        .await
                        .is_err()
                    {
                        break;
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
                    if let Ok(mut guard) = icmp_ready
                        && let Ok(Ok((len, _))) = guard.try_io(|inner| inner.get_ref().recv_from(&mut icmp_buf))
                    {
                        let payload = unsafe {
                            std::slice::from_raw_parts(icmp_buf.as_ptr() as *const u8, len)
                        };
                        if let Ok(Some((source_addr, destination_addr, icmp_type, icmp_code, mtu))) =
                            Self::handle_icmp_packet(is_ipv6, payload)
                            && source_addr == relayed_address
                            && self.engine.is_peer_permitted(Instant::now(), destination_addr.ip())
                        {
                            let _ = event_tx
                                .send(AllocationEvent::ICMP {
                                    source_addr,
                                    destination_addr,
                                    icmp_type,
                                    icmp_code,
                                    mtu,
                                })
                                .await;
                        }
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

    fn handle_icmp_packet(
        is_ipv6: bool,
        buffer: &[u8],
    ) -> TurnSessionResult<Option<IcmpErrorTuple>> {
        if !is_ipv6 {
            return Self::handle_icmpv4_packet(buffer);
        }
        Self::handle_icmpv6_packet(buffer)
    }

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
        let Some(inner_ip) = Ipv6Packet::new(packet.payload()) else {
            return Ok(None);
        };
        if inner_ip.get_next_header() != IpNextHeaderProtocols::Udp {
            return Ok(None);
        }
        if let Some((source, dest)) = Self::handle_icmp_udp_packet(inner_ip.payload())? {
            return Ok(Some((
                SocketAddr::new(IpAddr::V6(inner_ip.get_source()), source),
                SocketAddr::new(IpAddr::V6(inner_ip.get_destination()), dest),
                icmp_type.0,
                icmp_code.0,
                mtu,
            )));
        }
        Ok(None)
    }

    fn handle_icmpv4_packet(buffer: &[u8]) -> TurnSessionResult<Option<IcmpErrorTuple>> {
        let Some(packet) = pnet::packet::icmp::IcmpPacket::new(buffer) else {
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
            && buffer.len() >= 8
        {
            mtu = Some(u16::from_be_bytes([buffer[6], buffer[7]]) as u32);
        }
        let Some(inner_ip) = Ipv4Packet::new(packet.payload()) else {
            return Ok(None);
        };
        if inner_ip.get_next_level_protocol() != IpNextHeaderProtocols::Udp {
            return Ok(None);
        }
        if let Some((source, dest)) = Self::handle_icmp_udp_packet(inner_ip.payload())? {
            return Ok(Some((
                SocketAddr::new(IpAddr::V4(inner_ip.get_source()), source),
                SocketAddr::new(IpAddr::V4(inner_ip.get_destination()), dest),
                icmp_type.0,
                icmp_code.0,
                mtu,
            )));
        }
        Ok(None)
    }

    fn handle_icmp_udp_packet(buffer: &[u8]) -> TurnSessionResult<Option<(u16, u16)>> {
        let Some(udp) = UdpPacket::new(buffer) else {
            return Ok(None);
        };
        Ok(Some((udp.get_source(), udp.get_destination())))
    }
}
