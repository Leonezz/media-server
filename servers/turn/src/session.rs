//! Lock-free single-loop TURN 5-tuple Session runner.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr, SocketAddrV4, SocketAddrV6},
    time::{Duration, Instant},
};

use iana_formats::{
    address_family::{AddressFamily, AddressFamilyStatic, IPv4, IPv6},
    protocol_numbers::Protocol,
};
use observability::ObservabilityHub;
use server_utils::auth::{
    AuthAction, AuthCredential, AuthProtocol, AuthRequest, SharedAuthMiddleware,
    noop_auth_middleware,
};
use socket2::{Domain, Type};
use stun_formats::{
    attributes::{
        StunAttributeExt,
        rfc8489::{ErrorCode, MappedAddress, XorMappedAddress},
    },
    builder::MessageBuilder,
    header::{MessageClass, TransactionId},
    methods::StunMethod,
};
use stun_server::engine::{StunIntegrityParams, StunServerEngine, StunValidationError};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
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
    obs::TurnAllocationObs,
};

const RESERVATION_LIFETIME: Duration = Duration::from_secs(60);

const TURN_KNOWN_REQUIRED_ATTRS: &[u16] = &[
    ChannelNumber::ATTR_TYPE,
    Lifetime::ATTR_TYPE,
    XorPeerAddress::ATTR_TYPE,
    Data::ATTR_TYPE,
    RequestedAddressFamily::ATTR_TYPE,
    EvenPort::ATTR_TYPE,
    RequestedTransport::ATTR_TYPE,
    DontFragment::ATTR_TYPE,
    ReservationToken::ATTR_TYPE,
];

enum TurnAuthOutcome {
    Authorized {
        signing_key: Option<Vec<u8>>,
        username: Option<String>,
    },
    Reject(stun_formats::message::Message),
    SilentDrop,
}

pub struct Session {
    local_ipv4_address: SocketAddrV4,
    local_ipv6_address: SocketAddrV6,
    fivetuple: FiveTuple,
    message_tx: mpsc::Sender<Message>,
    message_rx: mpsc::Receiver<Message>,
    allocations: HashMap<AddressFamily, mpsc::Sender<AllocationCommond>>,
    alloc_event_tx: mpsc::Sender<AllocationEvent>,
    alloc_event_rx: mpsc::Receiver<AllocationEvent>,
    alloc_exit_tx: mpsc::UnboundedSender<AddressFamily>,
    alloc_exit_rx: mpsc::UnboundedReceiver<AddressFamily>,
    reservation: Option<(ReservationToken, UdpSocket, Instant)>,
    auth: SharedAuthMiddleware,
    authenticated_username: Option<String>,
    obs_hub: ObservabilityHub,
}

impl Session {
    pub fn new(
        protocol: Protocol,
        local_addr: SocketAddr,
        remote_addr: SocketAddr,
        local_ipv4_addr: SocketAddrV4,
        local_ipv6_addr: SocketAddrV6,
        message_tx: mpsc::Sender<Message>,
        message_rx: mpsc::Receiver<Message>,
    ) -> Self {
        let (alloc_event_tx, alloc_event_rx) = mpsc::channel(512);
        let (alloc_exit_tx, alloc_exit_rx) = mpsc::unbounded_channel();
        Self {
            fivetuple: FiveTuple::new(protocol, local_addr, remote_addr),
            allocations: HashMap::new(),
            alloc_event_tx,
            alloc_event_rx,
            alloc_exit_tx,
            alloc_exit_rx,
            local_ipv4_address: local_ipv4_addr,
            local_ipv6_address: local_ipv6_addr,
            message_rx,
            message_tx,
            reservation: None,
            auth: noop_auth_middleware(),
            authenticated_username: None,
            obs_hub: ObservabilityHub::noop(),
        }
    }

    pub fn with_auth(mut self, auth: SharedAuthMiddleware) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn run(mut self) -> TurnSessionResult<()> {
        let remote_addr = self.fivetuple.remote_addr();
        loop {
            tokio::select! {
                incoming = self.message_rx.recv() => {
                    let Some(incoming) = incoming else {
                        break;
                    };
                    let now = Instant::now();
                    if let Some((_, _, deadline)) = self.reservation
                        && now > deadline
                    {
                        self.reservation.take();
                    }
                    match incoming {
                        Message::ChannelData(data) => {
                            if self.allocations.is_empty() {
                                continue;
                            }
                            for tx in self.allocations.values() {
                                let _ = tx.send(AllocationCommond::ChannelData(data.clone())).await;
                            }
                        }
                        Message::Stun(stun) => {
                            let response = self.process_message(remote_addr, &stun).await?;
                            if let Some(response) = response
                                && self.message_tx.send(response.into()).await.is_err()
                            {
                                break;
                            }
                        }
                    }
                }
                Some(event) = self.alloc_event_rx.recv() => {
                    let response = match event {
                        AllocationEvent::RelayedPacket {
                            peer_addr,
                            relay_addr: _,
                            data,
                            channel_number,
                        } => {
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
                    if self.message_tx.send(response).await.is_err() {
                        break;
                    }
                }
                Some(exited_family) = self.alloc_exit_rx.recv() => {
                    self.allocations.remove(&exited_family);
                    if self.allocations.is_empty() {
                        break;
                    }
                }
            }
        }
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
        if self.allocations.is_empty() {
            return Ok(None);
        }
        let peer_addr = message.get_attr::<XorPeerAddress>().transpose()?;
        let data = message.get_attr::<Data>().transpose()?;
        let (Some(peer_addr), Some(data)) = (peer_addr, data) else {
            return Ok(None);
        };
        let dont_fragment = message.has_attr::<DontFragment>();
        let peer = peer_addr.address();
        let family = iana_formats::address_family::for_address(&peer);
        if let Some(tx) = self.allocations.get(&family) {
            let _ = tx
                .send(AllocationCommond::Send {
                    peer_addr: peer,
                    data: data.0,
                    require_no_fragment: dont_fragment,
                })
                .await;
        }
        Ok(None)
    }

    async fn authenticate_turn_request(
        &self,
        remote_addr: SocketAddr,
        message: &stun_formats::message::Message,
        action: AuthAction,
    ) -> TurnSessionResult<TurnAuthOutcome> {
        let raw = message.encode()?;
        let cred = StunServerEngine::extract_stun_credential(message);
        let req_username = match &cred {
            AuthCredential::Stun { username, .. } => username.clone(),
            _ => None,
        };

        let auth_req = AuthRequest::new(AuthProtocol::Turn, action)
            .with_peer_addr(Some(remote_addr))
            .with_credential(cred);

        match self.auth.authenticate_stun(&auth_req).await {
            Err(decision) => {
                let (_, bytes) = StunServerEngine::build_auth_rejection(
                    message.message_method(),
                    *message.transaction_id(),
                    &decision,
                );
                let err_msg = stun_formats::message::Message::decode(&bytes)?;
                Ok(TurnAuthOutcome::Reject(err_msg))
            }
            Ok(secret) => {
                // RFC 8656 §6.2: subsequent requests on an existing allocation must use the same USERNAME
                if secret.is_some()
                    && let Some(ref alloc_user) = self.authenticated_username
                    && let Some(ref req_u) = req_username
                    && req_u != alloc_user
                {
                    let err_msg = MessageBuilder::new()
                        .method(message.message_method())
                        .error()
                        .transaction_id(*message.transaction_id())
                        .attr(&ErrorCode::new(
                            turn_formats::error_codes::WRONG_CREDENTIALS,
                        ))?
                        .with_fingerprint()
                        .build()?;
                    return Ok(TurnAuthOutcome::Reject(err_msg));
                }

                let integrity = StunIntegrityParams::from_secret(req_username, secret);
                match StunServerEngine::validate_request(
                    &raw,
                    &integrity,
                    false,
                    TURN_KNOWN_REQUIRED_ATTRS,
                ) {
                    Ok(v) => Ok(TurnAuthOutcome::Authorized {
                        signing_key: v.signing_key,
                        username: v.username,
                    }),
                    Err(StunValidationError::ErrorResponse { response_bytes, .. }) => {
                        let err_msg = stun_formats::message::Message::decode(&response_bytes)?;
                        Ok(TurnAuthOutcome::Reject(err_msg))
                    }
                    Err(StunValidationError::SilentDiscard(_)) => Ok(TurnAuthOutcome::SilentDrop),
                }
            }
        }
    }

    async fn process_refresh(
        &mut self,
        remote_addr: SocketAddr,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<stun_formats::message::Message>> {
        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest(message.clone()));
        }
        let signing_key = match self
            .authenticate_turn_request(remote_addr, message, AuthAction::Manage)
            .await?
        {
            TurnAuthOutcome::Authorized { signing_key, .. } => signing_key,
            TurnAuthOutcome::Reject(err_msg) => return Ok(Some(err_msg)),
            TurnAuthOutcome::SilentDrop => return Ok(None),
        };
        if self.allocations.is_empty() {
            return Err(TurnSessionError::AllocationMismatch {
                remote: remote_addr,
                local: self.fivetuple.local_addr(),
            });
        }
        let lifetime = message
            .get_attr::<Lifetime>()
            .transpose()?
            .map(|item| Duration::from_secs(item.lifetime() as u64));
        let address_family = message
            .get_attr::<RequestedAddressFamily>()
            .transpose()?
            .map(|item| item.family());
        let mut duration = None;
        for (&family, tx) in &self.allocations {
            if address_family.is_none() || address_family == Some(family) {
                let (result_tx, result_rx) = oneshot::channel();
                tx.send(AllocationCommond::Refresh {
                    lifetime,
                    address_family,
                    result_tx,
                })
                .await
                .map_err(|err| {
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, err.to_string())
                })?;
                duration = Some(result_rx.await.map_err(|err| {
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, err.to_string())
                })??);
            }
        }
        if duration.is_none()
            && let Some(family) = address_family
        {
            return Err(TurnSessionError::UnsupportedAddressFamily(family));
        }
        let secs = duration.unwrap_or(Duration::ZERO).as_secs() as u32;
        let mut builder = MessageBuilder::new()
            .method(methods::REFRESH)
            .success()
            .transaction_id(*message.transaction_id())
            .attr(&Lifetime::new(secs))?;
        if let Some(key) = signing_key {
            builder = builder.with_integrity_key(key);
        }
        Ok(Some(builder.with_fingerprint().build()?))
    }

    async fn process_channel_binding(
        &mut self,
        remote_addr: SocketAddr,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<stun_formats::message::Message>> {
        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest(message.clone()));
        }
        let signing_key = match self
            .authenticate_turn_request(remote_addr, message, AuthAction::Manage)
            .await?
        {
            TurnAuthOutcome::Authorized { signing_key, .. } => signing_key,
            TurnAuthOutcome::Reject(err_msg) => return Ok(Some(err_msg)),
            TurnAuthOutcome::SilentDrop => return Ok(None),
        };
        if self.allocations.is_empty() {
            return Err(TurnSessionError::AllocationMismatch {
                remote: remote_addr,
                local: self.fivetuple.local_addr(),
            });
        }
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
        if let Some(tx) = self.allocations.get(&peer_family) {
            let (result_tx, result_rx) = oneshot::channel();
            tx.send(AllocationCommond::CreateChannelBinding {
                channel_number,
                peer_addr,
                result_tx,
            })
            .await
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::BrokenPipe, err.to_string()))?;
            result_rx.await.map_err(|err| {
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, err.to_string())
            })??;
            let mut builder = MessageBuilder::new()
                .method(methods::CHANNEL_BIND)
                .success()
                .transaction_id(*message.transaction_id());
            if let Some(key) = signing_key {
                builder = builder.with_integrity_key(key);
            }
            Ok(Some(builder.with_fingerprint().build()?))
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
        let signing_key = match self
            .authenticate_turn_request(remote_addr, message, AuthAction::Manage)
            .await?
        {
            TurnAuthOutcome::Authorized { signing_key, .. } => signing_key,
            TurnAuthOutcome::Reject(err_msg) => return Ok(Some(err_msg)),
            TurnAuthOutcome::SilentDrop => return Ok(None),
        };
        if self.allocations.is_empty() {
            return Err(TurnSessionError::AllocationMismatch {
                remote: remote_addr,
                local: self.fivetuple.local_addr(),
            });
        }
        let addresses: Vec<_> = message
            .get_all_attrs::<XorPeerAddress>()
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|item| item.address().ip())
            .collect();
        if addresses.is_empty() {
            return Err(stun_formats::errors::StunMessageError::InvalidMessage(
                "at least one XOR-PEER-ADDRESS attribute is required".into(),
            )
            .into());
        }
        let probe_family = iana_formats::address_family::for_ip_address(&addresses[0]);
        if let Some(tx) = self.allocations.get(&probe_family) {
            let (result_tx, result_rx) = oneshot::channel();
            tx.send(AllocationCommond::CreatePermission {
                peer_ips: addresses,
                result_tx,
            })
            .await
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::BrokenPipe, err.to_string()))?;
            result_rx.await.map_err(|err| {
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, err.to_string())
            })??;
            let mut builder = MessageBuilder::new()
                .method(methods::CREATE_PERMISSION)
                .success()
                .transaction_id(*message.transaction_id());
            if let Some(key) = signing_key {
                builder = builder.with_integrity_key(key);
            }
            Ok(Some(builder.with_fingerprint().build()?))
        } else {
            Err(TurnSessionError::PeerAddressFamilyNotMatch(probe_family))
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
        let (signing_key, auth_username) = match self
            .authenticate_turn_request(remote_addr, message, AuthAction::Allocate)
            .await?
        {
            TurnAuthOutcome::Authorized {
                signing_key,
                username,
            } => (signing_key, username),
            TurnAuthOutcome::Reject(err_msg) => return Ok(Some(err_msg)),
            TurnAuthOutcome::SilentDrop => return Ok(None),
        };
        if !self.allocations.is_empty() {
            return Err(TurnSessionError::AllocationMismatch {
                remote: remote_addr,
                local: self.fivetuple.local_addr(),
            });
        }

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
                .username(auth_username.clone())
                .with_reservation(Some(socket))
                .build()
                .await?;
            let relay_addr = allocation.relayed_transport_address();
            self.authenticated_username = auth_username;
            self.setup_allocation(allocation);
            let mut builder = MessageBuilder::new()
                .method(methods::ALLOCATE)
                .success()
                .transaction_id(*message.transaction_id())
                .attr(&Lifetime::new(ALLOCATION_LIFETIME.as_secs() as u32))?
                .attr(&XorRelayedAddress::new(relay_addr))?
                .attr(&XorMappedAddress(remote_addr))?;
            if let Some(key) = signing_key {
                builder = builder.with_integrity_key(key);
            }
            let response = builder.with_fingerprint().build()?;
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
        let mut relay_addresses = Vec::new();
        for family in all_address_families {
            if additional || required_address_family == family {
                let allocation = Allocation::builder()
                    .local_addr(self.fivetuple.local_addr())
                    .local_ipv4_addr(self.local_ipv4_address)
                    .local_ipv6_addr(self.local_ipv6_address)
                    .remote_addr(remote_addr)
                    .username(auth_username.clone())
                    .relay_address_family(Some(family))?
                    .protocol(protocol)?
                    .require_even_port(require_even_port)
                    .build()
                    .await?;
                let relay_address = allocation.relayed_transport_address();
                if require_reservation {
                    let reservation = self.try_make_reservation(relay_address.port(), family)?;
                    self.reservation = Some((
                        ReservationToken::generate(),
                        reservation,
                        Instant::now() + RESERVATION_LIFETIME,
                    ));
                }
                relay_addresses.push(relay_address);
                self.setup_allocation(allocation);
            }
        }
        self.authenticated_username = auth_username;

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

        let mut response = response.attr(&XorMappedAddress(remote_addr))?;
        if let Some(key) = signing_key {
            response = response.with_integrity_key(key);
        }
        Ok(Some(response.with_fingerprint().build()?))
    }

    fn setup_allocation(&mut self, allocation: Allocation) {
        let relay_address = allocation.relayed_transport_address();
        let relay_family = iana_formats::address_family::for_address(&relay_address);
        let initial_expiry = allocation.current_expiry();
        let (alloc_obs, obs_guard) = TurnAllocationObs::register(
            &self.obs_hub,
            self.fivetuple.remote_addr(),
            relay_address,
            allocation.five_tuple(),
            allocation.username(),
            initial_expiry,
        );
        let allocation = allocation.with_observability(alloc_obs);

        let (command_tx, command_rx) = mpsc::channel(256);
        let event_tx = self.alloc_event_tx.clone();
        let exit_tx = self.alloc_exit_tx.clone();
        self.allocations.insert(relay_family, command_tx);

        tokio::spawn(async move {
            let reason = match allocation.run(command_rx, event_tx).await {
                Ok(()) => "expired_or_closed",
                Err(err) => {
                    tracing::warn!("TURN allocation exited with error: {}", err);
                    "error"
                }
            };
            let _ = exit_tx.send(relay_family);
            obs_guard.close(reason);
        });
    }

    fn try_make_reservation(
        &self,
        maxport: u16,
        family: AddressFamily,
    ) -> TurnSessionResult<UdpSocket> {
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
        Ok(UdpSocket::from_std(std_socket)?)
    }
}
