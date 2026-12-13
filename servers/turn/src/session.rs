//! Single-loop TURN 5-tuple Session driver backed by Sans-I/O [`TurnServerSessionEngine`].

use std::{collections::HashMap, time::Duration};

use iana_formats::address_family::AddressFamily;
use observability::ObservabilityHub;
use server_utils::auth::{SharedStunProvider, StunAction};
use stun_formats::{
    builder::{MessageBuilder, Signing},
    message::Message as StunMessage,
    methods::StunMethod,
};
use tokio::sync::{mpsc, oneshot};
use turn_formats::{message::Message, methods};

use crate::{
    allocation::{Allocation, AllocationCommond, AllocationEvent},
    errors::{TurnSessionError, TurnSessionResult},
    five_tuple::FiveTuple,
    obs::TurnAllocationObs,
    pending::{PendingAllocations, Relay, RelayAddresses, Reservations},
    session_engine::{AllocateDecision, TurnAuthVerdict, TurnServerSessionEngine},
};

pub struct Session {
    addresses: RelayAddresses,
    reservations: Reservations,
    engine: TurnServerSessionEngine,
    message_tx: mpsc::Sender<Message>,
    message_rx: mpsc::Receiver<Message>,
    allocations: HashMap<AddressFamily, mpsc::Sender<AllocationCommond>>,
    alloc_event_tx: mpsc::Sender<AllocationEvent>,
    alloc_event_rx: mpsc::Receiver<AllocationEvent>,
    workers: tokio::task::JoinSet<AddressFamily>,
    auth: SharedStunProvider,
    obs_hub: ObservabilityHub,
}

impl Session {
    pub(crate) fn new(
        fivetuple: FiveTuple,
        auth: SharedStunProvider,
        addresses: RelayAddresses,
        reservations: Reservations,
        message_tx: mpsc::Sender<Message>,
        message_rx: mpsc::Receiver<Message>,
    ) -> Self {
        let (alloc_event_tx, alloc_event_rx) = mpsc::channel(512);
        Self {
            addresses,
            reservations,
            engine: TurnServerSessionEngine::new(fivetuple),
            message_tx,
            message_rx,
            allocations: HashMap::new(),
            alloc_event_tx,
            alloc_event_rx,
            workers: tokio::task::JoinSet::new(),
            auth,
            obs_hub: ObservabilityHub::noop(),
        }
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn run(mut self) -> TurnSessionResult<()> {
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
                                let _ = tx.try_send(AllocationCommond::ChannelData(data.clone()));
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
                    };
                    if let Err(mpsc::error::TrySendError::Closed(_))=self.message_tx.try_send(response){break}
                }
                Some(result) = self.workers.join_next() => {
                    let Ok(exited_family)=result else{break};
                    self.allocations.remove(&exited_family);
                    if self.engine.on_allocation_exited(exited_family) {
                        break;
                    }
                }
            }
        }
        self.workers.shutdown().await;
        Ok(())
    }

    pub(crate) async fn process_message(
        &mut self,
        message: &StunMessage,
    ) -> TurnSessionResult<Option<StunMessage>> {
        let method = message.message_method();
        let res = match method {
            StunMethod::BINDING => {
                return match self
                    .authenticate_turn_request(message, StunAction::Bind)
                    .await?
                {
                    TurnAuthVerdict::Authorized { signing_key, .. } => Ok(Some(
                        self.engine
                            .build_binding_response(message, signing_key.as_deref())?,
                    )),
                    TurnAuthVerdict::Reject(reply) => Ok(Some(reply)),
                    TurnAuthVerdict::SilentDrop => Ok(None),
                };
            }
            methods::ALLOCATE => self.process_allocate(message).await,
            methods::CREATE_PERMISSION => self.process_create_permission(message).await,
            methods::CHANNEL_BIND => self.process_channel_binding(message).await,
            methods::REFRESH => self.process_refresh(message).await,
            methods::SEND => self.process_send(message).await,
            _ => Ok(None),
        };
        match res {
            Err(err) => {
                let response = err.into_error_response(message, Signing::fingerprint())?;
                Ok(Some(response))
            }
            ok => ok,
        }
    }

    async fn authenticate_turn_request(
        &self,
        message: &StunMessage,
        action: StunAction,
    ) -> TurnSessionResult<TurnAuthVerdict> {
        let (auth_req, req_username) = self.engine.build_auth_request(message, action);
        let auth_res = match tokio::time::timeout(
            std::time::Duration::from_secs(3),
            self.auth.lookup(&auth_req),
        )
        .await
        {
            Ok(Ok(server_utils::auth::StunDecision::Verify(material))) => Ok(material),
            Ok(Ok(server_utils::auth::StunDecision::OpenBinding)) => {
                Err(server_utils::auth::StunAuthError::Forbidden)
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err(server_utils::auth::StunAuthError::Unavailable),
        };
        self.engine
            .verify_authenticated_request(message, req_username, auth_res)
    }

    async fn process_send(
        &mut self,
        message: &StunMessage,
    ) -> TurnSessionResult<Option<StunMessage>> {
        if let Some(plan) = self.engine.prepare_send(message)?
            && let Some(tx) = self.allocations.get(&plan.family)
        {
            let _ = tx.try_send(AllocationCommond::Send {
                peer_addr: plan.peer_addr,
                data: plan.data,
                require_no_fragment: plan.dont_fragment,
            });
        }
        Ok(None)
    }

    async fn process_refresh(
        &mut self,
        message: &StunMessage,
    ) -> TurnSessionResult<Option<StunMessage>> {
        let signing_key = match self
            .authenticate_turn_request(message, StunAction::Manage)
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
    ) -> TurnSessionResult<Option<StunMessage>> {
        let signing_key = match self
            .authenticate_turn_request(message, StunAction::Manage)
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
        Ok(Some(
            self.engine.build_empty_response(message, signing_key)?,
        ))
    }

    async fn process_create_permission(
        &mut self,
        message: &StunMessage,
    ) -> TurnSessionResult<Option<StunMessage>> {
        let signing_key = match self
            .authenticate_turn_request(message, StunAction::Manage)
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
            Err(err) => Ok(Some(err.into_error_response(
                message,
                Signing::fingerprint().with_optional_integrity_key(key),
            )?)),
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
        let allocation = allocation.with_observability(alloc_obs);

        let (command_tx, command_rx) = mpsc::channel(256);
        let event_tx = self.alloc_event_tx.clone();
        self.allocations.insert(relay_family, command_tx);

        self.workers.spawn(async move {
            let reason = match allocation.run(command_rx, event_tx).await {
                Ok(()) => "expired_or_closed",
                Err(err) => {
                    tracing::warn!("TURN allocation exited with error: {}", err);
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
