//! Single-loop TURN 5-tuple Session driver backed by Sans-I/O [`TurnServerSessionEngine`].

use std::{collections::HashMap, sync::Arc, time::Duration};

use iana_formats::{
    address_family::{AddressFamily, AddressFamilyStatic, IPv6},
    protocol_numbers::{ProtocolNumberStatic, TCP},
};
use observability::ObservabilityHub;
use server_utils::auth::{StunAction, StunAuthError, StunDecision};
use stun_formats::{
    attributes::rfc8489::XorMappedAddress,
    builder::{MessageBuilder, Signing},
    message::Message as StunMessage,
    methods::StunMethod,
};
use stun_server::{auth::StunAuthenticator, errors::StunAuthFailure};
use tokio::sync::{mpsc, oneshot};
use turn_formats::{attributes::rfc8656::XorRelayedAddress, message::Message, methods};
use yams_diagnostics::{
    Diagnostic, FailureCount, ResultExt, frame, log_failure, log_task_exit, reason,
};

use crate::{
    allocation::{Allocation, AllocationCommand, AllocationEvent, Delivery, try_datagram},
    allocation_engine::RelayPeerPolicy,
    errors::{TurnSessionError, TurnSessionResult},
    five_tuple::FiveTuple,
    obs::TurnAllocationObs,
    pending::{PendingAllocations, Relay, RelayAddresses, Reservations},
    session_engine::{
        AllocateDecision, AllocationTarget, TurnAuthVerdict, TurnServerSessionEngine,
        lifetime_attribute,
    },
    tcp_allocation::{PendingTcpConnections, TcpAllocation},
};

pub struct Session {
    addresses: RelayAddresses,
    reservations: Reservations,
    pending_tcp: PendingTcpConnections,
    engine: TurnServerSessionEngine,
    message_tx: mpsc::Sender<Message>,
    message_rx: mpsc::Receiver<Message>,
    allocations: HashMap<AddressFamily, mpsc::Sender<AllocationCommand>>,
    alloc_event_tx: mpsc::Sender<AllocationEvent>,
    alloc_event_rx: mpsc::Receiver<AllocationEvent>,
    workers: tokio::task::JoinSet<AddressFamily>,
    auth: Arc<StunAuthenticator>,
    obs_hub: ObservabilityHub,
    to_allocation_dropped: FailureCount,
    to_client_dropped: FailureCount,
    invalid_indications: FailureCount,
}

/// A failed reservation has no effect. If the reply is lost after enqueue,
/// the request may have committed and must not be retried automatically.
async fn allocation_call<T>(
    sender: &mpsc::Sender<AllocationCommand>,
    method: &'static str,
    family: AddressFamily,
    command: impl FnOnce(oneshot::Sender<TurnSessionResult<T>>) -> AllocationCommand,
) -> TurnSessionResult<T> {
    let permit = sender
        .reserve()
        .await
        .ctx(TurnSessionError::CommandClosed, |_| {
            frame!("turn.command", method, family = family.inner())
        })?;
    let (reply, result) = oneshot::channel();
    permit.send(command(reply));
    result.await.ctx(TurnSessionError::ReplyLost, |_| {
        frame!("turn.reply", method, family = family.inner())
    })?
}

impl Session {
    pub(crate) fn new(
        fivetuple: FiveTuple,
        auth: Arc<StunAuthenticator>,
        addresses: RelayAddresses,
        reservations: Reservations,
        pending_tcp: PendingTcpConnections,
        message_tx: mpsc::Sender<Message>,
        message_rx: mpsc::Receiver<Message>,
    ) -> Self {
        let (alloc_event_tx, alloc_event_rx) = mpsc::channel(512);
        Self {
            addresses,
            reservations,
            pending_tcp,
            engine: TurnServerSessionEngine::new(fivetuple),
            message_tx,
            message_rx,
            allocations: HashMap::new(),
            alloc_event_tx,
            alloc_event_rx,
            workers: tokio::task::JoinSet::new(),
            auth,
            obs_hub: ObservabilityHub::noop(),
            to_allocation_dropped: FailureCount::default(),
            to_client_dropped: FailureCount::default(),
            invalid_indications: FailureCount::default(),
        }
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub fn with_peer_policy(mut self, policy: RelayPeerPolicy) -> Self {
        self.engine = self.engine.with_peer_policy(policy);
        self
    }

    pub(crate) fn has_allocations(&self) -> bool {
        self.engine.has_allocations()
    }

    pub async fn run(mut self) -> TurnSessionResult<()> {
        let result = self.drive().await;
        self.workers.abort_all();
        while let Some(joined) = self.workers.join_next().await {
            if let Err(error) = joined
                && !error.is_cancelled()
            {
                log_task_exit!("turn.allocation", &error);
            }
        }
        result
    }

    async fn drive(&mut self) -> TurnSessionResult<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            tokio::select! {
                _=tokio::time::sleep_until(deadline),if !self.engine.has_allocations()=>break,
                incoming = self.message_rx.recv() => {
                    let Some(incoming) = incoming else {
                        break;
                    };
                    match incoming {
                        Message::ChannelData(data) => {
                            if !self.engine.has_allocations() {
                                continue;
                            }
                            for tx in self.allocations.values() {
                                try_datagram(tx, AllocationCommand::ChannelData(data.clone()),
                                    &mut self.to_allocation_dropped, "turn.to_allocation");
                            }
                        }
                        Message::Stun(stun) => {
                            let response = self.process_message(&stun).await?;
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
                        } => TurnServerSessionEngine::wrap_relayed_packet(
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
                        } => TurnServerSessionEngine::wrap_icmp_indication(
                            destination_addr,
                            icmp_type,
                            icmp_code,
                            mtu,
                        )?,
                        AllocationEvent::ConnectionAttempt {
                            connection_id,
                            peer_addr,
                        } => TurnServerSessionEngine::wrap_connection_attempt(
                            connection_id,
                            peer_addr,
                        )?,
                    };
                    if try_datagram(&self.message_tx, response, &mut self.to_client_dropped,
                        "turn.to_client") == Delivery::Closed {
                        break;
                    }
                }
                Some(result) = self.workers.join_next() => {
                    let exited_family = result.ctx(TurnSessionError::Worker, |e|
                        frame!("turn.allocation", cancelled = e.is_cancelled(), panic = e.is_panic())
                            .with_reason(if e.is_cancelled() { reason!("task.cancelled") } else { reason!("task.panicked") }))?;
                    self.allocations.remove(&exited_family);
                    if self.engine.on_allocation_exited(exited_family) {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn process_message(
        &mut self,
        message: &StunMessage,
    ) -> TurnSessionResult<Option<StunMessage>> {
        use stun_formats::header::MessageClass;
        let method = message.message_method();
        match (message.message_class(), method) {
            (MessageClass::Indication, methods::SEND) => {
                // Indications never produce a response, even on malformed input.
                if let Err(error) = self.process_send(message)
                    && let Some(count) = self.invalid_indications.record()
                {
                    log_failure!(
                        DEBUG,
                        "turn.indication",
                        &error,
                        error.diagnostic_or("turn.indication"),
                        "Discarding malformed TURN indication",
                        count = count
                    );
                }
                return Ok(None);
            }
            (MessageClass::Request, methods::SEND) => return Ok(None),
            (MessageClass::Request, methods::ALLOCATE) => {
                return self.process_allocate(message).await;
            }
            (MessageClass::Request, _) => {}
            _ => return Ok(None),
        }
        let action = match method {
            StunMethod::BINDING => StunAction::Bind,
            methods::CREATE_PERMISSION
            | methods::CHANNEL_BIND
            | methods::REFRESH
            | methods::CONNECT => StunAction::Manage,
            _ => return Ok(None),
        };
        let key = match self.authenticate_turn_request(message, action).await? {
            TurnAuthVerdict::Authorized { signing_key, .. } => signing_key,
            TurnAuthVerdict::Reject(reply) => return Ok(Some(reply)),
            TurnAuthVerdict::SilentDrop => return Ok(None),
        };
        let result = match method {
            StunMethod::BINDING => self
                .engine
                .build_binding_response(message, key.as_deref())
                .map(Some),
            methods::CREATE_PERMISSION => {
                self.process_create_permission(message, key.clone()).await
            }
            methods::CHANNEL_BIND => self.process_channel_binding(message, key.clone()).await,
            methods::REFRESH => self.process_refresh(message, key.clone()).await,
            methods::CONNECT => self.process_connect(message, key.clone()).await,
            _ => unreachable!(),
        };
        match result {
            Err(err) => err
                .into_error_response(
                    message,
                    Signing::fingerprint().with_optional_integrity_key(key.as_deref()),
                )
                .map(Some),
            ok => ok,
        }
    }

    async fn authenticate_turn_request(
        &self,
        message: &StunMessage,
        action: StunAction,
    ) -> TurnSessionResult<TurnAuthVerdict> {
        let request = match self.engine.build_auth_request(message, action) {
            Ok(request) => request,
            Err(error) => {
                observability::counter!("yams_turn_invalid_credentials_total").increment(1);
                self.auth.invalid_credential("turn", action, &error);
                return Ok(TurnAuthVerdict::SilentDrop);
            }
        };
        let result = match self.auth.lookup(&request).await {
            Ok(decision) => {
                let material = decision.and_then(|policy| match policy {
                    StunDecision::Verify(secret) => Ok(secret),
                    StunDecision::OpenBinding => Err(StunAuthError::Forbidden),
                });
                self.engine.verify_authenticated_request(
                    message,
                    request.credential.username,
                    material,
                )
            }
            Err(error) => Err(TurnSessionError::Authentication(error)),
        };
        if let Err(TurnSessionError::Authentication(error)) = result {
            // A local lookup or reply failure affects this request, not an
            // existing allocation or its pinned username.
            if matches!(error, StunAuthFailure::Rejection(_)) {
                observability::counter!("yams_turn_auth_rejection_failed_total").increment(1);
            } else {
                observability::counter!("yams_turn_lookup_failed_total").increment(1);
            }
            self.auth.failed("turn", action, &error);
            return Ok(TurnAuthVerdict::SilentDrop);
        }
        result
    }

    fn process_send(&mut self, message: &StunMessage) -> TurnSessionResult<()> {
        if let Some(plan) = self.engine.prepare_send(message)?
            && let Some(tx) = self.allocations.get(&plan.family)
        {
            try_datagram(
                tx,
                AllocationCommand::Send {
                    peer_addr: plan.peer_addr,
                    data: plan.data,
                    require_no_fragment: plan.dont_fragment,
                },
                &mut self.to_allocation_dropped,
                "turn.to_allocation",
            );
        }
        Ok(())
    }

    async fn process_refresh(
        &mut self,
        message: &StunMessage,
        signing_key: Option<Vec<u8>>,
    ) -> TurnSessionResult<Option<StunMessage>> {
        let plan = self.engine.prepare_refresh(message)?;
        let mut granted = Duration::ZERO;
        for family in plan.target_families {
            if let Some(tx) = self.allocations.get(&family) {
                granted = allocation_call(tx, "refresh", family, |result_tx| {
                    AllocationCommand::Refresh {
                        lifetime: plan.lifetime,
                        address_family: plan.address_family,
                        result_tx,
                    }
                })
                .await?;
                if granted.is_zero() {
                    self.engine.invalidate_allocate_reply();
                }
            }
        }
        Ok(Some(self.engine.build_refresh_response(
            message,
            signing_key,
            granted,
        )?))
    }

    async fn process_channel_binding(
        &mut self,
        message: &StunMessage,
        signing_key: Option<Vec<u8>>,
    ) -> TurnSessionResult<Option<StunMessage>> {
        let plan = self.engine.prepare_channel_bind(message)?;
        let Some(tx) = self.allocations.get(&plan.family) else {
            return Err(TurnSessionError::PeerAddressFamilyNotMatch(plan.family));
        };
        allocation_call(tx, "channel_bind", plan.family, |result_tx| {
            AllocationCommand::CreateChannelBinding {
                channel_number: plan.channel_number,
                peer_addr: plan.peer_addr,
                result_tx,
            }
        })
        .await?;
        Ok(Some(
            self.engine.build_empty_response(message, signing_key)?,
        ))
    }

    async fn process_connect(
        &mut self,
        message: &StunMessage,
        signing_key: Option<Vec<u8>>,
    ) -> TurnSessionResult<Option<StunMessage>> {
        let (family, peer_addr) = self.engine.prepare_connect(message)?;
        let Some(tx) = self.allocations.get(&family) else {
            return Err(TurnSessionError::PeerAddressFamilyNotMatch(family));
        };
        let connection_id = allocation_call(tx, "connect", family, |result_tx| {
            AllocationCommand::Connect {
                peer_addr,
                result_tx,
            }
        })
        .await?;
        Ok(Some(self.engine.build_connect_response(
            message,
            signing_key,
            connection_id,
        )?))
    }

    async fn process_create_permission(
        &mut self,
        message: &StunMessage,
        signing_key: Option<Vec<u8>>,
    ) -> TurnSessionResult<Option<StunMessage>> {
        let plan = self.engine.prepare_create_permission(message)?;
        let Some(tx) = self.allocations.get(&plan.family) else {
            return Err(TurnSessionError::PeerAddressFamilyNotMatch(plan.family));
        };
        allocation_call(tx, "create_permission", plan.family, |result_tx| {
            AllocationCommand::CreatePermission {
                peer_ips: plan.peer_ips,
                result_tx,
            }
        })
        .await?;
        Ok(Some(
            self.engine.build_empty_response(message, signing_key)?,
        ))
    }

    async fn process_allocate(
        &mut self,
        message: &StunMessage,
    ) -> TurnSessionResult<Option<StunMessage>> {
        let (signing_key, auth_username) = match self
            .authenticate_turn_request(message, StunAction::Allocate)
            .await?
        {
            TurnAuthVerdict::Authorized {
                signing_key,
                username,
            } => (signing_key, username),
            TurnAuthVerdict::Reject(err_msg) => return Ok(Some(err_msg)),
            TurnAuthVerdict::SilentDrop => return Ok(None),
        };

        // A relay may have closed during authentication, before its exit
        // notification has been handled by the session loop.
        if self.allocations.values().any(mpsc::Sender::is_closed) {
            self.engine.invalidate_allocate_reply();
        }
        let key = signing_key.as_deref();
        let result = self.engine.prepare_allocate(message).and_then(|decision| {
            let plan = match decision {
                AllocateDecision::Prepare(plan) => plan,
                AllocateDecision::Replay(reply) => return Ok(reply),
            };
            if plan.transport == TCP::PROTOCOL {
                let relay_ip = match plan.target {
                    AllocationTarget::Single(family, _) if family == IPv6::ADDRESS_FAMILY => {
                        std::net::IpAddr::V6(*self.addresses.ipv6.ip())
                    }
                    _ => std::net::IpAddr::V4(*self.addresses.ipv4.ip()),
                };
                let alloc = TcpAllocation::bind(
                    self.engine.five_tuple().clone(),
                    auth_username.clone(),
                    relay_ip,
                    plan.lifetime,
                    self.engine.peer_policy(),
                    self.pending_tcp.clone(),
                )?;
                let relay_addr = alloc.relayed_transport_address();
                let relay_family = alloc.family();
                let response = StunMessage::success_response(message)
                    .attr(&XorRelayedAddress::new(relay_addr))?
                    .attr(&XorMappedAddress(self.engine.five_tuple().remote_addr()))?
                    .attr(&lifetime_attribute(plan.lifetime)?)?
                    .finish(Signing::fingerprint().with_optional_integrity_key(key))?;
                let (alloc_obs, obs_guard) = TurnAllocationObs::register(
                    &self.obs_hub,
                    self.engine.five_tuple().remote_addr(),
                    relay_addr,
                    alloc.five_tuple(),
                    alloc.current_expiry(),
                );
                let alloc = alloc.with_observability(alloc_obs);
                self.engine.commit_allocate_with_transport(
                    auth_username,
                    TCP::PROTOCOL,
                    std::iter::once(relay_addr),
                    &response,
                );
                let (command_tx, command_rx) = mpsc::channel(256);
                let event_tx = self.alloc_event_tx.clone();
                self.allocations.insert(relay_family, command_tx);
                self.workers.spawn(async move {
                    let reason = match alloc.run(command_rx, event_tx).await {
                        Ok(()) => "expired_or_closed",
                        Err(err) => {
                            log_failure!(
                                WARN,
                                "turn.tcp_allocation",
                                &err,
                                err.diagnostic_or("turn.allocation"),
                                "TURN TCP relay stopped unexpectedly",
                                family = relay_family.inner()
                            );
                            "error"
                        }
                    };
                    obs_guard.close(reason);
                    relay_family
                });
                return Ok(response);
            }
            let pending =
                PendingAllocations::prepare(plan, self.addresses, &self.reservations, Relay::bind)?;
            self.commit_allocate(
                pending,
                StunMessage::success_response(message),
                Signing::fingerprint().with_optional_integrity_key(key),
                auth_username,
            )
        });
        match result {
            Ok(response) => Ok(Some(response)),
            Err(err) => {
                if matches!(err, TurnSessionError::BindRelay(_)) {
                    log_failure!(
                        WARN,
                        "turn.allocate",
                        &err,
                        err.diagnostic_or("turn.capacity"),
                        "TURN allocation rejected after relay bind failure"
                    );
                }
                Ok(Some(err.into_error_response(
                    message,
                    Signing::fingerprint().with_optional_integrity_key(key),
                )?))
            }
        }
    }

    // No await between finalizing the response and installing every relay.
    fn commit_allocate(
        &mut self,
        pending: PendingAllocations,
        builder: MessageBuilder,
        signing: Signing<'_>,
        username: Option<String>,
    ) -> TurnSessionResult<StunMessage> {
        let (response, allocations) = pending.finish(
            builder,
            signing,
            self.engine.five_tuple(),
            &self.reservations,
        )?;
        self.engine.commit_allocate(
            username,
            allocations
                .iter()
                .map(Allocation::relayed_transport_address),
            &response,
        );
        for allocation in allocations {
            self.setup_allocation(allocation);
        }
        Ok(response)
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
            initial_expiry,
        );
        let allocation = allocation
            .with_observability(alloc_obs)
            .with_peer_policy(self.engine.peer_policy());

        let (command_tx, command_rx) = mpsc::channel(256);
        let event_tx = self.alloc_event_tx.clone();
        self.allocations.insert(relay_family, command_tx);

        self.workers.spawn(async move {
            let reason = match allocation.run(command_rx, event_tx).await {
                Ok(()) => "expired_or_closed",
                Err(err) => {
                    log_failure!(
                        WARN,
                        "turn.allocation",
                        &err,
                        err.diagnostic_or("turn.allocation"),
                        "TURN relay stopped unexpectedly",
                        family = relay_family.inner()
                    );
                    "error"
                }
            };
            obs_guard.close(reason);
            relay_family
        });
    }
}

#[cfg(test)]
mod tests;
