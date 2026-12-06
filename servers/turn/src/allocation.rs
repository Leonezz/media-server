//! Single-loop lock-free TURN Allocation runner backed by Sans-I/O [`TurnAllocationEngine`].

use std::{
    fmt,
    mem::MaybeUninit,
    net::{IpAddr, SocketAddr, SocketAddrV4, SocketAddrV6},
    time::{Duration, Instant},
};

use iana_formats::{address_family::AddressFamilyStatic, protocol_numbers::ProtocolNumberStatic};
use pnet::packet::{
    Packet,
    icmp::{IcmpTypes, destination_unreachable::IcmpCodes},
    icmpv6::Icmpv6Types,
    ip::IpNextHeaderProtocols,
    ipv4::Ipv4Packet,
    ipv6::Ipv6Packet,
    udp::UdpPacket,
};
use socket2::{Domain, Type};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
};
use tokio_util::bytes::BytesMut;
use turn_formats::channel_data::ChannelData;

use crate::{
    allocation_engine::{DEFAULT_ALLOCATION_LIFETIME, TurnAllocationEngine},
    authenticate_info::AuthenticateInfo,
    errors::{TurnSessionError, TurnSessionResult},
    five_tuple::FiveTuple,
    obs::TurnAllocationObs,
};

pub const ALLOCATION_LIFETIME: Duration = DEFAULT_ALLOCATION_LIFETIME;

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
    authenticate_info: AuthenticateInfo,
    obs: TurnAllocationObs,
}

type IcmpErrorTuple = (SocketAddr, SocketAddr, u8, u8, Option<u32>);

impl Allocation {
    pub fn new(
        five_tuple: FiveTuple,
        relay_endpoint: UdpSocket,
        relay_icmp_endpoint: Option<socket2::Socket>,
        time_to_expiry: Instant,
        authenticate_info: AuthenticateInfo,
    ) -> Self {
        let relayed_address = relay_endpoint.local_addr().expect("relay local_addr");
        Self {
            fivetuple: five_tuple,
            engine: TurnAllocationEngine::new(relayed_address, time_to_expiry),
            relay_endpoint,
            relay_icmp_endpoint,
            authenticate_info,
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

    pub fn username(&self) -> &str {
        self.authenticate_info.username()
    }

    pub fn current_expiry(&self) -> Instant {
        self.engine.expiry()
    }

    pub fn builder() -> AllocationBuilder {
        AllocationBuilder::new()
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

pub struct AllocationBuilder {
    protocol: iana_formats::protocol_numbers::Protocol,
    local_addr: Option<SocketAddr>,
    local_ipv4_address: Option<SocketAddrV4>,
    local_ipv6_address: Option<SocketAddrV6>,
    remote_addr: Option<SocketAddr>,
    requested_address_family: iana_formats::address_family::AddressFamily,
    lifetime: Duration,
    username: Option<String>,
    realm: Option<String>,
    nonce: Option<String>,
    key_hash: Option<String>,
    require_even_port: bool,
    reservation: Option<UdpSocket>,
}

impl Default for AllocationBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl AllocationBuilder {
    pub fn new() -> Self {
        Self {
            protocol: iana_formats::protocol_numbers::UDP::PROTOCOL,
            local_addr: None,
            local_ipv4_address: None,
            local_ipv6_address: None,
            remote_addr: None,
            requested_address_family: iana_formats::address_family::IPv4::ADDRESS_FAMILY,
            lifetime: ALLOCATION_LIFETIME,
            username: None,
            realm: None,
            nonce: None,
            key_hash: None,
            require_even_port: false,
            reservation: None,
        }
    }

    pub fn protocol(
        mut self,
        protocol: iana_formats::protocol_numbers::Protocol,
    ) -> TurnSessionResult<Self> {
        if protocol != iana_formats::protocol_numbers::UDP::PROTOCOL {
            return Err(TurnSessionError::UnsupportedProtocol(protocol));
        }
        self.protocol = protocol;
        Ok(self)
    }

    pub fn local_addr(mut self, addr: SocketAddr) -> Self {
        self.local_addr = Some(addr);
        self
    }

    pub fn local_ipv4_addr(mut self, addr: SocketAddrV4) -> Self {
        self.local_ipv4_address = Some(addr);
        self
    }

    pub fn local_ipv6_addr(mut self, addr: SocketAddrV6) -> Self {
        self.local_ipv6_address = Some(addr);
        self
    }

    pub fn remote_addr(mut self, addr: SocketAddr) -> Self {
        self.remote_addr = Some(addr);
        self
    }

    pub fn username(mut self, username: Option<String>) -> Self {
        self.username = username;
        self
    }

    pub fn relay_address_family(
        mut self,
        family: Option<iana_formats::address_family::AddressFamily>,
    ) -> TurnSessionResult<Self> {
        if let Some(f) = family {
            if f != iana_formats::address_family::IPv4::ADDRESS_FAMILY
                && f != iana_formats::address_family::IPv6::ADDRESS_FAMILY
            {
                return Err(TurnSessionError::UnsupportedAddressFamily(f));
            }
            self.requested_address_family = f;
        }
        Ok(self)
    }

    pub fn require_even_port(mut self, require: bool) -> Self {
        self.require_even_port = require;
        self
    }

    pub fn with_reservation(mut self, reservation: Option<UdpSocket>) -> Self {
        self.reservation = reservation;
        self
    }

    fn make_endpoint(
        address: SocketAddr,
        require_even_port: bool,
    ) -> TurnSessionResult<(UdpSocket, Option<socket2::Socket>)> {
        let mut count = 0;
        let mut socket;
        loop {
            socket = socket2::Socket::new(
                Domain::for_address(address),
                Type::DGRAM,
                Some(socket2::Protocol::UDP),
            )?;
            socket.set_reuse_address(true)?;
            socket.set_reuse_port(true)?;
            socket.set_nonblocking(true)?;
            socket.bind(&address.into())?;
            if !require_even_port {
                break;
            }
            let port = socket.local_addr()?.as_socket().unwrap().port();
            if port.is_multiple_of(2) {
                break;
            }
            count += 1;
            if count == 10 {
                return Err(TurnSessionError::NoEvenPortAvaliable);
            }
        }
        let std_socket: std::net::UdpSocket = socket.into();
        let udp_socket = UdpSocket::from_std(std_socket)?;
        let icmp_socket = Self::make_icmp_endpoint(address).ok();
        Ok((udp_socket, icmp_socket))
    }

    fn make_icmp_endpoint(address: SocketAddr) -> TurnSessionResult<socket2::Socket> {
        let ip_protocol = match address {
            SocketAddr::V4(_) => socket2::Protocol::ICMPV4,
            SocketAddr::V6(_) => socket2::Protocol::ICMPV6,
        };
        let icmp_socket =
            socket2::Socket::new(Domain::for_address(address), Type::RAW, Some(ip_protocol))?;
        icmp_socket.set_nonblocking(true)?;
        icmp_socket.bind(&address.into())?;
        Ok(icmp_socket)
    }

    pub async fn build(mut self) -> TurnSessionResult<Allocation> {
        let local_addr = self.local_addr.ok_or_else(|| {
            TurnSessionError::BuildAllocationError("local addr must be set".to_owned())
        })?;
        let remote_addr = self.remote_addr.ok_or_else(|| {
            TurnSessionError::BuildAllocationError("remote addr must be set".to_owned())
        })?;
        let five_tuple = FiveTuple::new(self.protocol, local_addr, remote_addr);

        let (udp_endpoint, icmp_endpoint) = if let Some(socket) = self.reservation.take() {
            let relay_address = socket.local_addr()?;
            self.requested_address_family =
                iana_formats::address_family::for_address(&relay_address);
            let icmp = Self::make_icmp_endpoint(relay_address).ok();
            (socket, icmp)
        } else if self.requested_address_family
            == iana_formats::address_family::IPv4::ADDRESS_FAMILY
        {
            let v4 = self
                .local_ipv4_address
                .ok_or(TurnSessionError::UnsupportedAddressFamily(
                    iana_formats::address_family::IPv4::ADDRESS_FAMILY,
                ))?;
            Self::make_endpoint(
                SocketAddr::new(IpAddr::V4(*v4.ip()), 0),
                self.require_even_port,
            )?
        } else if self.requested_address_family
            == iana_formats::address_family::IPv6::ADDRESS_FAMILY
        {
            let v6 = self
                .local_ipv6_address
                .ok_or(TurnSessionError::UnsupportedAddressFamily(
                    iana_formats::address_family::IPv6::ADDRESS_FAMILY,
                ))?;
            Self::make_endpoint(
                SocketAddr::new(IpAddr::V6(*v6.ip()), 0),
                self.require_even_port,
            )?
        } else {
            return Err(TurnSessionError::UnsupportedAddressFamily(
                self.requested_address_family,
            ));
        };

        let time_to_expiry = Instant::now() + self.lifetime;
        let auth_info = AuthenticateInfo {
            username: self.username.unwrap_or_default(),
            realm: self.realm.unwrap_or_default(),
            nonce: self.nonce.unwrap_or_default(),
            key_hash: self.key_hash.unwrap_or_default(),
        };

        Ok(Allocation::new(
            five_tuple,
            udp_endpoint,
            icmp_endpoint,
            time_to_expiry,
            auth_info,
        ))
    }
}
