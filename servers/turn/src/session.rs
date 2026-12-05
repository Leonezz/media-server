use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
    time::{Duration, Instant},
};

use iana_formats::{
    address_family::{AddressFamily, AddressFamilyStatic, IPv4, IPv6},
    protocol_numbers::Protocol,
};
use observability::ObservabilityHub;
use socket2::{Domain, Type};
use stun_formats::{
    attributes::rfc8489::{MappedAddress, XorMappedAddress},
    builder::MessageBuilder,
    header::{MessageClass, TransactionId},
    methods::StunMethod,
};
use tokio::{
    net::UdpSocket,
    sync::{RwLock, mpsc, oneshot},
};
use turn_formats::{
    attributes::rfc8656::{
        AdditionalAddressFamily, ChannelNumber, Data, DontFragment, EvenPort, Icmp, Lifetime,
        RequestedAddressFamily, RequestedTransport, ReservationToken, XorPeerAddress,
        XorRelayedAddress,
    },
    channel_data::ChannelData,
    message::Message,
    methods,
};

use crate::{
    allocation::{ALLOCATION_LIFETIME, Allocation, AllocationCommond, AllocationEvent},
    errors::{TurnSessionError, TurnSessionResult},
    five_tuple::FiveTuple,
    obs::TurnAllocationNode,
};

const RESERVATION_LIFETIME: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub struct Session {
    local_ipv4_address: SocketAddrV4,
    local_ipv6_address: SocketAddrV6,
    fivetuple: FiveTuple,
    message_tx: mpsc::Sender<(Message, Option<oneshot::Sender<()>>)>,
    message_rx: mpsc::Receiver<Message>,

    allocation_set: bool,

    allocation_command_tx: Arc<RwLock<HashMap<AddressFamily, mpsc::Sender<AllocationCommond>>>>,
    reservation: Option<(ReservationToken, UdpSocket, Instant)>,
    obs_hub: ObservabilityHub,
}

impl Session {
    pub fn new(
        protocol: Protocol,
        local_addr: SocketAddr,
        remote_addr: SocketAddr,
        local_ipv4_addr: SocketAddrV4,
        local_ipv6_addr: SocketAddrV6,
        message_tx: mpsc::Sender<(Message, Option<oneshot::Sender<()>>)>,
        message_rx: mpsc::Receiver<Message>,
    ) -> Self {
        Self {
            fivetuple: FiveTuple::new(protocol, local_addr, remote_addr),
            allocation_set: false,
            allocation_command_tx: Default::default(),
            local_ipv4_address: local_ipv4_addr,
            local_ipv6_address: local_ipv6_addr,
            message_rx,
            message_tx,
            reservation: None,
            obs_hub: ObservabilityHub::noop(),
        }
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn run(mut self) -> TurnSessionResult<()> {
        let remote_addr = self.fivetuple.remote_addr();
        while let Some(incoming) = self.message_rx.recv().await {
            tracing::debug!("got incoming: {}", incoming);
            let now = Instant::now();
            if let Some((_, _, deadline)) = self.reservation
                && now > deadline
            {
                let (token, _, _) = self.reservation.take().unwrap();
                tracing::info!("reservation expired, {}", token);
            }
            match incoming {
                Message::ChannelData(data) => {
                    if self.allocation_command_tx.read().await.is_empty() {
                        tracing::warn!(
                            "got channel data while no allocation is set, data: {}, remote: {}",
                            data,
                            remote_addr
                        );
                        continue;
                    }

                    let guard = self.allocation_command_tx.read().await;
                    for (family, tx) in &*guard {
                        tx.send(AllocationCommond::ChannelData(data.clone()))
                            .await
                            .map_err(|err| {
                                std::io::Error::new(
                                    std::io::ErrorKind::BrokenPipe,
                                    format!(
                                        "send command to allocation failed: {}, relay ip family: {}",
                                        err, family
                                    ),
                                )
                            })?;
                    }
                }
                Message::Stun(stun) => {
                    tracing::info!("process turn message: {}", stun);
                    let response =
                        self.process_message(remote_addr, &stun)
                            .await
                            .inspect_err(|err| {
                                tracing::error!(
                                    "process turn message: {} failed, err: {}",
                                    stun,
                                    err
                                );
                            })?;
                    if let Some(response) = response {
                        tracing::info!("response for {}: {}", stun, response);
                        if let Err(err) = self.message_tx.send((response.into(), None)).await {
                            tracing::error!("connection reset by peer, err: {}", err);
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::ConnectionReset,
                                "connection reset by peer",
                            )
                            .into());
                        }
                    }
                }
            }
        }
        tracing::info!("session closed");
        Ok(())
    }

    async fn allocation_event_loop(
        mut allocation_event_rx: mpsc::Receiver<AllocationEvent>,
        message_tx: mpsc::Sender<(Message, Option<oneshot::Sender<()>>)>,
    ) -> TurnSessionResult<()> {
        while let Some(event) = allocation_event_rx.recv().await {
            let response = match event {
                AllocationEvent::RelayedPacket {
                    peer_addr,
                    relay_addr,
                    data,
                    channel_number,
                } => {
                    tracing::debug!(
                        "got relayed packet from peer: {}, relay addr: {}, channel_number: {:?}, data len: {}",
                        peer_addr,
                        relay_addr,
                        channel_number,
                        data.len()
                    );
                    if let Some(channel_number) = channel_number {
                        Message::ChannelData(ChannelData::new(channel_number, data.into()))
                    } else {
                        let message = MessageBuilder::new()
                            .method(methods::DATA)
                            .indication()
                            .transaction_id(TransactionId::new_random())
                            .attr(&Data::new(data.into()))?
                            .attr(&XorPeerAddress::new(peer_addr))?
                            .build()?;
                        Message::Stun(message)
                    }
                }
                AllocationEvent::ICMP {
                    source_addr: _,
                    destination_addr,
                    icmp_type,
                    icmp_code,
                    mtu,
                } => {
                    let message = MessageBuilder::new()
                        .method(methods::DATA)
                        .indication()
                        .transaction_id(TransactionId::new_random())
                        .attr(&XorPeerAddress::new(destination_addr))?
                        .attr(&Icmp::new(icmp_type, icmp_code, mtu.unwrap_or(0)))?
                        .build()?;
                    Message::Stun(message)
                }
            };
            tracing::debug!("send relayed message to client: {}", response);
            if let Err(err) = message_tx.send((response, None)).await {
                let io_err = std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    format!(
                        "send message to turn connection failed: {}, the connection must have been ended",
                        err
                    ),
                );
                tracing::error!("{}", io_err);
                return Err(io_err.into());
            }
        }
        tracing::warn!(
            "allocation event sender has been closed, the allocation must have been ended"
        );
        Ok(())
    }

    async fn process_message(
        &mut self,
        remote_addr: SocketAddr,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<stun_formats::message::Message>> {
        let method = message.message_method();
        let res = match method {
            StunMethod::BINDING => {
                let response = MessageBuilder::new()
                    .binding()
                    .success()
                    .transaction_id(*message.transaction_id())
                    .attr(&XorMappedAddress(remote_addr))?
                    .attr(&MappedAddress(remote_addr))?
                    .with_fingerprint()
                    .build()?;
                return Ok(Some(response));
            }
            methods::ALLOCATE => self.process_allocate(remote_addr, message).await,
            methods::CREATE_PERMISSION => {
                self.process_create_permission(remote_addr, message).await
            }
            methods::CHANNEL_BIND => self.process_channel_binding(remote_addr, message).await,
            methods::REFRESH => self.process_refresh(remote_addr, message).await,
            methods::SEND => self.process_send(remote_addr, message).await,
            _ => Ok(None),
        };
        match res {
            Err(err) => {
                tracing::warn!(
                    "trying to convert err into stun error response, err: {}",
                    err
                );
                let response = err.into_error_response(method, *message.transaction_id())?;
                Ok(Some(response))
            }
            ok => ok,
        }
    }

    async fn process_send(
        &mut self,
        _remote_addr: SocketAddr,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<stun_formats::message::Message>> {
        if !matches!(message.message_class(), MessageClass::Indication) {
            return Err(TurnSessionError::ExpectIndication(message.clone()));
        }
        debug_assert_eq!(message.message_method(), methods::SEND);
        if !self.allocation_set {
            tracing::warn!(
                "got send message while no allocation is set, message: {}",
                message
            );
            return Ok(None);
        }
        debug_assert!(!self.allocation_command_tx.read().await.is_empty());
        let peer_addr = message.get_attr::<XorPeerAddress>().transpose()?;
        let data = message.get_attr::<Data>().transpose()?;
        let (Some(peer_addr), Some(data)) = (peer_addr, data) else {
            tracing::warn!("got ill formed send message: {}", message);
            return Ok(None);
        };
        let dont_fragment = message.has_attr::<DontFragment>();
        let peer = peer_addr.address();
        tracing::debug!("send indication with peer_addr: {}", peer);
        let family = iana_formats::address_family::for_address(&peer);
        if let Some(tx) = self.allocation_command_tx.read().await.get(&family) {
            tx.send(AllocationCommond::Send {
                peer_addr: peer,
                data: data.0,
                require_no_fragment: dont_fragment,
            })
            .await
            .map_err(|err| {
                std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    format!("send command to allocation failed: {}", err),
                )
            })?;
        } else {
            tracing::warn!(
                "got send indication but requested peer addr family is not supported, message: {}, peer: {}",
                message,
                peer
            );
        }
        Ok(None)
    }

    async fn process_refresh(
        &mut self,
        remote_addr: SocketAddr,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<stun_formats::message::Message>> {
        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest(message.clone()));
        }
        debug_assert_eq!(message.message_method(), methods::REFRESH);
        if !self.allocation_set {
            return Err(TurnSessionError::AllocationMismatch {
                remote: remote_addr,
                local: self.fivetuple.local_addr(),
            });
        }
        debug_assert!(!self.allocation_command_tx.read().await.is_empty());
        let lifetime = message
            .get_attr::<Lifetime>()
            .transpose()?
            .map(|item| Duration::from_secs(item.lifetime() as u64));
        let address_family = message
            .get_attr::<RequestedAddressFamily>()
            .transpose()?
            .map(|item| item.family());
        let mut duration = None;
        for (family, tx) in &*self.allocation_command_tx.read().await {
            if address_family.is_none() || address_family == Some(*family) {
                let (result_tx, result_rx) = oneshot::channel();
                let command = AllocationCommond::Refresh {
                    lifetime,
                    address_family,
                    result_tx,
                };
                tx.send(command).await.map_err(|err| {
                    std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        format!("send command to allocation failed: {}", err),
                    )
                })?;
                duration = Some(result_rx.await.map_err(|err| {
                    std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        format!("error recv command result from allocation: {}", err),
                    )
                })??);
            }
        }
        if duration.is_none()
            && let Some(family) = address_family
        {
            return Err(TurnSessionError::UnsupportedAddressFamily(family));
        }
        let secs = duration.unwrap_or(Duration::ZERO).as_secs() as u32;
        Ok(Some(
            MessageBuilder::new()
                .method(methods::REFRESH)
                .success()
                .transaction_id(*message.transaction_id())
                .attr(&Lifetime::new(secs))?
                .build()?,
        ))
    }

    async fn process_channel_binding(
        &mut self,
        remote_addr: SocketAddr,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<stun_formats::message::Message>> {
        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest(message.clone()));
        }
        debug_assert_eq!(message.message_method(), methods::CHANNEL_BIND);
        if !self.allocation_set {
            return Err(TurnSessionError::AllocationMismatch {
                remote: remote_addr,
                local: self.fivetuple.local_addr(),
            });
        }
        debug_assert!(!self.allocation_command_tx.read().await.is_empty());
        let channel_number = message
            .get_attr::<ChannelNumber>()
            .transpose()?
            .ok_or_else(|| {
                stun_formats::errors::StunMessageError::InvalidMessage(
                    "CHANNEL-NUMBER attribute is required".into(),
                )
            })?
            .channel_number();
        let peer_addr = message
            .get_attr::<XorPeerAddress>()
            .transpose()?
            .ok_or_else(|| {
                stun_formats::errors::StunMessageError::InvalidMessage(
                    "XOR-PEER-ADDRESS attribute is required".into(),
                )
            })?
            .address();

        let peer_family = iana_formats::address_family::for_address(&peer_addr);
        if let Some(tx) = self.allocation_command_tx.read().await.get(&peer_family) {
            let (result_tx, result_rx) = oneshot::channel();
            let command = AllocationCommond::CreateChannelBinding {
                channel_number,
                peer_addr,
                result_tx,
            };
            tx.send(command).await.map_err(|err| {
                std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    format!("send command to allocation failed: {}", err),
                )
            })?;
            result_rx.await.map_err(|err| {
                std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    format!("error recv command result from allocation: {}", err),
                )
            })??;
            Ok(Some(
                MessageBuilder::new()
                    .method(methods::CHANNEL_BIND)
                    .success()
                    .transaction_id(*message.transaction_id())
                    .build()?,
            ))
        } else {
            Err(TurnSessionError::PeerAddressFamilyNotMatch(peer_family))
        }
    }

    async fn process_create_permission(
        &mut self,
        remote_addr: SocketAddr,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<stun_formats::message::Message>> {
        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest(message.clone()));
        }
        debug_assert_eq!(message.message_method(), methods::CREATE_PERMISSION);
        if !self.allocation_set {
            return Err(TurnSessionError::AllocationMismatch {
                remote: remote_addr,
                local: self.fivetuple.local_addr(),
            });
        }
        debug_assert!(!self.allocation_command_tx.read().await.is_empty());

        let address: Vec<_> = message
            .get_all_attrs::<XorPeerAddress>()
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|item| item.address().ip())
            .collect();
        if address.is_empty() {
            return Err(stun_formats::errors::StunMessageError::InvalidMessage(
                "at least one XOR-PEER-ADDRESS attribute is required".into(),
            )
            .into());
        }
        let probe_address_family = iana_formats::address_family::for_ip_address(&address[0]);
        if let Some(tx) = self
            .allocation_command_tx
            .read()
            .await
            .get(&probe_address_family)
        {
            let (result_tx, result_rx) = oneshot::channel();
            let command = AllocationCommond::CreatePermission {
                peer_ips: address,
                result_tx,
            };
            tx.send(command).await.map_err(|err| {
                std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    format!("send command to allocation failed: {}", err),
                )
            })?;
            result_rx.await.map_err(|err| {
                std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    format!("error recv command result from allocation: {}", err),
                )
            })??;
            Ok(Some(
                MessageBuilder::new()
                    .method(methods::CREATE_PERMISSION)
                    .success()
                    .transaction_id(*message.transaction_id())
                    .build()?,
            ))
        } else {
            Err(TurnSessionError::PeerAddressFamilyNotMatch(
                probe_address_family,
            ))
        }
    }

    async fn process_allocate(
        &mut self,
        remote_addr: SocketAddr,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<stun_formats::message::Message>> {
        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest(message.clone()));
        }
        debug_assert_eq!(message.message_method(), methods::ALLOCATE);

        let reservation_token = message.get_attr::<ReservationToken>().transpose()?;
        if let Some(token) = reservation_token {
            let reservation_match = self
                .reservation
                .as_ref()
                .is_some_and(|(stored, _, _)| stored.token() == token.token());
            if !reservation_match {
                return Err(TurnSessionError::InvalidReservationToken(token));
            }
            let (_, socket, _) = self.reservation.take().unwrap();
            let allocation = Allocation::builder()
                .local_addr(self.fivetuple.local_addr())
                .local_ipv4_addr(self.local_ipv4_address)
                .local_ipv6_addr(self.local_ipv6_address)
                .remote_addr(remote_addr)
                .with_reservation(Some(socket))
                .build()
                .await?;
            let relay_addr = allocation.relayed_transport_address();
            self.setup_allocation(allocation).await?;
            let response = MessageBuilder::new()
                .method(methods::ALLOCATE)
                .success()
                .transaction_id(*message.transaction_id())
                .attr(&Lifetime::new(ALLOCATION_LIFETIME.as_secs() as u32))?
                .attr(&XorRelayedAddress::new(relay_addr))?
                .attr(&XorMappedAddress(remote_addr))?
                .build()?;
            return Ok(Some(response));
        }

        let requested_transport = message
            .get_attr::<RequestedTransport>()
            .transpose()?
            .ok_or_else(|| {
                stun_formats::errors::StunMessageError::InvalidMessage(
                    "REQUESTED-TRANSPORT attribute is required".into(),
                )
            })?;
        let protocol = requested_transport.protocol();

        let additional = message.has_attr::<AdditionalAddressFamily>();
        let required_address_family = message
            .get_attr::<RequestedAddressFamily>()
            .transpose()?
            .map(|item| item.family())
            .unwrap_or(IPv4::ADDRESS_FAMILY);
        let even_port = message.get_attr::<EvenPort>().transpose()?;
        let require_even_port = even_port.is_some();
        let require_reservation = even_port
            .map(|item| item.reserve_next_higher_port())
            .unwrap_or(false);

        let all_address_families = [IPv4::ADDRESS_FAMILY, IPv6::ADDRESS_FAMILY];
        let mut relay_addresses = vec![];
        for family in all_address_families {
            if additional || required_address_family == family {
                let allocation = Allocation::builder()
                    .local_addr(self.fivetuple.local_addr())
                    .local_ipv4_addr(self.local_ipv4_address)
                    .local_ipv6_addr(self.local_ipv6_address)
                    .remote_addr(remote_addr)
                    .relay_address_family(Some(family))?
                    .protocol(protocol)?
                    .require_even_port(require_even_port)
                    .build()
                    .await?;
                let relay_address = allocation.relayed_transport_address();
                if require_reservation {
                    debug_assert!(!additional);
                    let max_port = relay_address.port();
                    let reservation = self.try_make_reservation(max_port, family)?;

                    self.reservation = Some((
                        ReservationToken::generate(),
                        reservation,
                        Instant::now().checked_add(RESERVATION_LIFETIME).unwrap(),
                    ));
                }
                relay_addresses.push(relay_address);
                self.setup_allocation(allocation).await?;
            }
        }

        debug_assert!(!relay_addresses.is_empty());

        let mut response = MessageBuilder::new()
            .method(methods::ALLOCATE)
            .success()
            .transaction_id(*message.transaction_id())
            .attr(&Lifetime::new(ALLOCATION_LIFETIME.as_secs() as u32))?;
        for relay_addr in relay_addresses {
            response = response.attr(&XorRelayedAddress::new(relay_addr))?;
        }
        if let Some((token, ..)) = self.reservation.as_ref() {
            response = response.attr(token)?;
        }

        let response = response.attr(&XorMappedAddress(remote_addr))?.build()?;
        Ok(Some(response))
    }

    async fn setup_allocation(&mut self, allocation: Allocation) -> TurnSessionResult<()> {
        let relay_address = allocation.relayed_transport_address();
        let relay_family = iana_formats::address_family::for_address(&relay_address);
        let obs_id = uuid::Uuid::now_v7().to_string();
        let initial_expiry = allocation.current_expiry().await;
        let mut labels = BTreeMap::new();
        labels.insert("peer".to_owned(), self.fivetuple.remote_addr().to_string());
        labels.insert("relay".to_owned(), relay_address.to_string());
        let obs_guard = self.obs_hub.register(
            &obs_id,
            labels,
            TurnAllocationNode::new(
                format!("{:?}", allocation.five_tuple()),
                relay_address.to_string(),
                allocation.username().to_owned(),
                initial_expiry,
            ),
        );
        let obs_node = obs_guard.arc();
        let allocation = allocation.with_observability(obs_id.clone(), obs_node);
        observability::gauge!(
            "yams.sessions.active",
            "protocol" => "turn",
            "role" => "allocation"
        )
        .increment(1.0);
        observability::obs_event!(
            info,
            node = %obs_id,
            domain = "turn",
            kind = "turn.allocated",
            relayed_addr = %relay_address,
            peer = %self.fivetuple.remote_addr(),
        );

        let (command_tx, command_rx) = mpsc::channel(100);
        let (event_tx, event_rx) = mpsc::channel(100);
        self.allocation_command_tx
            .write()
            .await
            .insert(relay_family, command_tx);
        let command_tx_for_allocation = self.allocation_command_tx.clone();
        tokio::spawn(async move {
            let reason = match allocation
                .run(command_rx, event_tx)
                .await
                .inspect_err(|err| tracing::warn!("allocation exit with err: {}", err))
            {
                Ok(()) => "expired_or_closed",
                Err(_) => "error",
            };
            command_tx_for_allocation
                .write()
                .await
                .remove(&relay_family);
            observability::gauge!(
                "yams.sessions.active",
                "protocol" => "turn",
                "role" => "allocation"
            )
            .decrement(1.0);
            observability::obs_event!(
                info,
                node = %obs_id,
                domain = "turn",
                kind = "turn.closed",
                relayed_addr = %relay_address,
                reason = %reason,
            );
            obs_guard.close_with(reason);
            tracing::info!("allocation ended");
        });
        let message_tx_for_allocation_event = self.message_tx.clone();
        tokio::spawn(async move {
            let res = Self::allocation_event_loop(event_rx, message_tx_for_allocation_event).await;
            tracing::info!("allocation event handle loop ended: {:?}", res);
        });
        self.allocation_set = true;
        Ok(())
    }

    fn try_make_reservation(
        &self,
        maxport: u16,
        family: AddressFamily,
    ) -> TurnSessionResult<UdpSocket> {
        debug_assert!(maxport.is_multiple_of(2));
        let next_port = maxport + 2;
        let addr = if family == IPv4::ADDRESS_FAMILY {
            SocketAddr::new(IpAddr::V4(*self.local_ipv4_address.ip()), next_port)
        } else {
            SocketAddr::new(IpAddr::V6(*self.local_ipv6_address.ip()), next_port)
        };
        let socket = socket2::Socket::new(
            Domain::for_address(addr),
            Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;
        socket.set_reuse_address(true)?;
        socket.set_reuse_port(true)?;
        socket.set_nonblocking(true)?;
        socket.bind(&addr.into())?;
        let port = socket.local_addr()?.as_socket().unwrap().port();
        if port != next_port {
            return Err(TurnSessionError::MakeReservationFailed(next_port));
        }
        let std_socket: std::net::UdpSocket = socket.into();
        let udp_socket = tokio::net::UdpSocket::from_std(std_socket)?;
        Ok(udp_socket)
    }
}
