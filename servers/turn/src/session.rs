//! Lock-free single-loop TURN 5-tuple Session driver backed by Sans-I/O [`TurnServerSessionEngine`].

use std::{
    collections::HashMap,
    future::pending,
    net::{IpAddr, SocketAddr, SocketAddrV4, SocketAddrV6},
    time::{Duration, Instant},
};

use iana_formats::{
    address_family::{AddressFamily, AddressFamilyStatic, IPv4},
    protocol_numbers::Protocol,
};
use observability::ObservabilityHub;
use server_utils::auth::{AuthAction, SharedAuthMiddleware, noop_auth_middleware};
use socket2::{Domain, Type};
use stun_formats::methods::StunMethod;
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
    time,
};
use turn_formats::{attributes::rfc8656::ReservationToken, message::Message, methods};

use crate::{
    allocation::{Allocation, AllocationCommond, AllocationEvent},
    errors::{TurnSessionError, TurnSessionResult},
    five_tuple::FiveTuple,
    obs::TurnAllocationObs,
    session_engine::{TurnAllocatePlan, TurnAuthVerdict, TurnServerSessionEngine},
};

pub struct Session {
    local_ipv4_address: SocketAddrV4,
    local_ipv6_address: SocketAddrV6,
    engine: TurnServerSessionEngine<UdpSocket>,
    message_tx: mpsc::Sender<Message>,
    message_rx: mpsc::Receiver<Message>,
    allocations: HashMap<AddressFamily, mpsc::Sender<AllocationCommond>>,
    alloc_event_tx: mpsc::Sender<AllocationEvent>,
    alloc_event_rx: mpsc::Receiver<AllocationEvent>,
    alloc_exit_tx: mpsc::UnboundedSender<AddressFamily>,
    alloc_exit_rx: mpsc::UnboundedReceiver<AddressFamily>,
    auth: SharedAuthMiddleware,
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
        let fivetuple = FiveTuple::new(protocol, local_addr, remote_addr);
        Self {
            local_ipv4_address: local_ipv4_addr,
            local_ipv6_address: local_ipv6_addr,
            engine: TurnServerSessionEngine::new(fivetuple),
            message_tx,
            message_rx,
            allocations: HashMap::new(),
            alloc_event_tx,
            alloc_event_rx,
            alloc_exit_tx,
            alloc_exit_rx,
            auth: noop_auth_middleware(),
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
        loop {
            let next_deadline = self.engine.poll_timeout();

            tokio::select! {
                incoming = self.message_rx.recv() => {
                    let Some(incoming) = incoming else {
                        break;
                    };
                    let now = Instant::now();
                    self.engine.handle_timeout(now);
                    match incoming {
                        Message::ChannelData(data) => {
                            if !self.engine.has_allocations() {
                                continue;
                            }
                            for tx in self.allocations.values() {
                                let _ = tx.send(AllocationCommond::ChannelData(data.clone())).await;
                            }
                        }
                        Message::Stun(stun) => {
                            let response = self.process_message(now, &stun).await?;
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
                        } => TurnServerSessionEngine::<UdpSocket>::wrap_relayed_packet(
                            peer_addr,
                            data,
                            channel_number,
                        )?,
                        AllocationEvent::ICMP {
                            source_addr: _,
                            destination_addr,
                            icmp_type,
                            icmp_code,
                            mtu,
                        } => TurnServerSessionEngine::<UdpSocket>::wrap_icmp_indication(
                            destination_addr,
                            icmp_type,
                            icmp_code,
                            mtu,
                        )?,
                    };
                    if self.message_tx.send(response).await.is_err() {
                        break;
                    }
                }
                Some(exited_family) = self.alloc_exit_rx.recv() => {
                    self.allocations.remove(&exited_family);
                    if self.engine.on_allocation_exited(exited_family) {
                        break;
                    }
                }
                _ = sleep_until_opt(next_deadline) => {
                    self.engine.handle_timeout(Instant::now());
                }
            }
        }
        Ok(())
    }

    async fn process_message(
        &mut self,
        now: Instant,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<stun_formats::message::Message>> {
        let method = message.message_method();
        let res = match method {
            StunMethod::BINDING => return Ok(Some(self.engine.build_binding_response(message)?)),
            methods::ALLOCATE => self.process_allocate(now, message).await,
            methods::CREATE_PERMISSION => self.process_create_permission(message).await,
            methods::CHANNEL_BIND => self.process_channel_binding(message).await,
            methods::REFRESH => self.process_refresh(message).await,
            methods::SEND => self.process_send(now, message).await,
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

    async fn authenticate_turn_request(
        &self,
        message: &stun_formats::message::Message,
        action: AuthAction,
    ) -> TurnSessionResult<TurnAuthVerdict> {
        let (auth_req, req_username) = self.engine.build_auth_request(message, action);
        let auth_res = self.auth.authenticate_stun(&auth_req).await;
        self.engine
            .verify_authenticated_request(message, req_username, auth_res)
    }

    async fn process_send(
        &mut self,
        now: Instant,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<stun_formats::message::Message>> {
        if let Some(plan) = self.engine.prepare_send(now, message)?
            && let Some(tx) = self.allocations.get(&plan.family)
        {
            let _ = tx
                .send(AllocationCommond::Send {
                    peer_addr: plan.peer_addr,
                    data: plan.data,
                    require_no_fragment: plan.dont_fragment,
                })
                .await;
        }
        Ok(None)
    }

    async fn process_refresh(
        &mut self,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<stun_formats::message::Message>> {
        let signing_key = match self
            .authenticate_turn_request(message, AuthAction::Manage)
            .await?
        {
            TurnAuthVerdict::Authorized { signing_key, .. } => signing_key,
            TurnAuthVerdict::Reject(err_msg) => return Ok(Some(err_msg)),
            TurnAuthVerdict::SilentDrop => return Ok(None),
        };
        let plan = self.engine.prepare_refresh(message)?;
        let mut granted = Duration::ZERO;
        for family in plan.target_families {
            if let Some(tx) = self.allocations.get(&family) {
                let (result_tx, result_rx) = oneshot::channel();
                tx.send(AllocationCommond::Refresh {
                    lifetime: plan.lifetime,
                    address_family: plan.address_family,
                    result_tx,
                })
                .await
                .map_err(|err| {
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, err.to_string())
                })?;
                granted = result_rx.await.map_err(|err| {
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, err.to_string())
                })??;
            }
        }
        Ok(Some(self.engine.build_refresh_response(
            *message.transaction_id(),
            signing_key,
            granted,
        )?))
    }

    async fn process_channel_binding(
        &mut self,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<stun_formats::message::Message>> {
        let signing_key = match self
            .authenticate_turn_request(message, AuthAction::Manage)
            .await?
        {
            TurnAuthVerdict::Authorized { signing_key, .. } => signing_key,
            TurnAuthVerdict::Reject(err_msg) => return Ok(Some(err_msg)),
            TurnAuthVerdict::SilentDrop => return Ok(None),
        };
        let plan = self.engine.prepare_channel_bind(message)?;
        let Some(tx) = self.allocations.get(&plan.family) else {
            return Err(TurnSessionError::PeerAddressFamilyNotMatch(plan.family));
        };
        let (result_tx, result_rx) = oneshot::channel();
        tx.send(AllocationCommond::CreateChannelBinding {
            channel_number: plan.channel_number,
            peer_addr: plan.peer_addr,
            result_tx,
        })
        .await
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::BrokenPipe, err.to_string()))?;
        result_rx.await.map_err(|err| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, err.to_string())
        })??;
        Ok(Some(self.engine.build_channel_bind_response(
            *message.transaction_id(),
            signing_key,
        )?))
    }

    async fn process_create_permission(
        &mut self,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<stun_formats::message::Message>> {
        let signing_key = match self
            .authenticate_turn_request(message, AuthAction::Manage)
            .await?
        {
            TurnAuthVerdict::Authorized { signing_key, .. } => signing_key,
            TurnAuthVerdict::Reject(err_msg) => return Ok(Some(err_msg)),
            TurnAuthVerdict::SilentDrop => return Ok(None),
        };
        let plan = self.engine.prepare_create_permission(message)?;
        let Some(tx) = self.allocations.get(&plan.family) else {
            return Err(TurnSessionError::PeerAddressFamilyNotMatch(plan.family));
        };
        let (result_tx, result_rx) = oneshot::channel();
        tx.send(AllocationCommond::CreatePermission {
            peer_ips: plan.peer_ips,
            result_tx,
        })
        .await
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::BrokenPipe, err.to_string()))?;
        result_rx.await.map_err(|err| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, err.to_string())
        })??;
        Ok(Some(self.engine.build_create_permission_response(
            *message.transaction_id(),
            signing_key,
        )?))
    }

    async fn process_allocate(
        &mut self,
        now: Instant,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<stun_formats::message::Message>> {
        let (signing_key, auth_username) = match self
            .authenticate_turn_request(message, AuthAction::Allocate)
            .await?
        {
            TurnAuthVerdict::Authorized {
                signing_key,
                username,
            } => (signing_key, username),
            TurnAuthVerdict::Reject(err_msg) => return Ok(Some(err_msg)),
            TurnAuthVerdict::SilentDrop => return Ok(None),
        };

        let local_addr = self.engine.five_tuple().local_addr();
        let remote_addr = self.engine.five_tuple().remote_addr();
        let plan = self.engine.prepare_allocate(now, message)?;

        match plan {
            TurnAllocatePlan::FromReservation { reserved } => {
                let allocation = Allocation::builder()
                    .local_addr(local_addr)
                    .local_ipv4_addr(self.local_ipv4_address)
                    .local_ipv6_addr(self.local_ipv6_address)
                    .remote_addr(remote_addr)
                    .username(auth_username.clone())
                    .with_reservation(Some(reserved))
                    .build()
                    .await?;
                let relay_addr = allocation.relayed_transport_address();
                let family = iana_formats::address_family::for_address(&relay_addr);
                self.setup_allocation(allocation);
                let resp = self.engine.commit_allocate(
                    now,
                    *message.transaction_id(),
                    signing_key,
                    auth_username,
                    &[(family, relay_addr)],
                    None,
                )?;
                Ok(Some(resp))
            }
            TurnAllocatePlan::Fresh {
                protocol,
                families,
                require_even_port,
                reserve_next_higher_port,
            } => {
                let mut relay_addresses = Vec::with_capacity(families.len());
                let mut new_reservation = None;

                for family in families {
                    let allocation = Allocation::builder()
                        .local_addr(local_addr)
                        .local_ipv4_addr(self.local_ipv4_address)
                        .local_ipv6_addr(self.local_ipv6_address)
                        .remote_addr(remote_addr)
                        .username(auth_username.clone())
                        .relay_address_family(Some(family))?
                        .protocol(protocol)?
                        .require_even_port(require_even_port)
                        .build()
                        .await?;
                    let relay_addr = allocation.relayed_transport_address();
                    if reserve_next_higher_port {
                        let reserved_sock = self.try_make_reservation(relay_addr.port(), family)?;
                        new_reservation = Some((ReservationToken::generate(), reserved_sock));
                    }
                    relay_addresses.push((family, relay_addr));
                    self.setup_allocation(allocation);
                }

                let resp = self.engine.commit_allocate(
                    now,
                    *message.transaction_id(),
                    signing_key,
                    auth_username,
                    &relay_addresses,
                    new_reservation,
                )?;
                Ok(Some(resp))
            }
        }
    }

    fn setup_allocation(&mut self, allocation: Allocation) {
        let relay_address = allocation.relayed_transport_address();
        let relay_family = iana_formats::address_family::for_address(&relay_address);
        let initial_expiry = allocation.current_expiry();
        let (alloc_obs, obs_guard) = TurnAllocationObs::register(
            &self.obs_hub,
            self.engine.five_tuple().remote_addr(),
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

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(d) => time::sleep_until(time::Instant::from_std(d)).await,
        None => pending().await,
    }
}
