//! Pure Sans-I/O RFC 8656 TURN 5-tuple control session engine (`TurnServerSessionEngine`).
//!
//! Encapsulates 5-tuple STUN/TURN request validation, long-term credential & pinned-`USERNAME`
//! enforcement (RFC 8656 §6.2 `441 Wrong Credentials`), duplicate-allocation guard (`437`),
//! `EVEN-PORT` / `RESERVATION-TOKEN` 60-second lifecycle, and response/indication construction
//! with zero async or socket dependencies.

use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use iana_formats::{
    address_family::{AddressFamily, AddressFamilyStatic, IPv4, IPv6},
    protocol_numbers::{Protocol, ProtocolNumberStatic, UDP},
};
use server_utils::auth::{
    AuthAction, AuthCredential, AuthDecision, AuthProtocol, AuthRequest, StunSecret,
};
use stun_formats::{
    attributes::{
        StunAttributeExt,
        rfc8489::{ErrorCode, MappedAddress, XorMappedAddress},
    },
    builder::MessageBuilder,
    header::{MessageClass, TransactionId},
};
use stun_server::engine::{StunIntegrityParams, StunServerEngine, StunValidationError};
use tokio_util::bytes::BytesMut;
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
    allocation::ALLOCATION_LIFETIME,
    errors::{TurnSessionError, TurnSessionResult},
    five_tuple::FiveTuple,
};

pub const RESERVATION_LIFETIME: Duration = Duration::from_secs(60);

pub const TURN_KNOWN_REQUIRED_ATTRS: &[u16] = &[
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

#[derive(Debug)]
pub enum TurnAuthVerdict {
    Authorized {
        signing_key: Option<Vec<u8>>,
        username: Option<String>,
    },
    Reject(stun_formats::message::Message),
    SilentDrop,
}

#[derive(Debug)]
pub enum TurnAllocatePlan<R> {
    FromReservation {
        reserved: R,
    },
    Fresh {
        protocol: Protocol,
        families: Vec<AddressFamily>,
        require_even_port: bool,
        reserve_next_higher_port: bool,
    },
}

#[derive(Debug, Clone)]
pub struct TurnRefreshPlan {
    pub lifetime: Option<Duration>,
    pub address_family: Option<AddressFamily>,
    pub target_families: Vec<AddressFamily>,
}

#[derive(Debug, Clone)]
pub struct TurnPermissionPlan {
    pub family: AddressFamily,
    pub peer_ips: Vec<IpAddr>,
}

#[derive(Debug, Clone)]
pub struct TurnChannelBindPlan {
    pub family: AddressFamily,
    pub channel_number: u16,
    pub peer_addr: SocketAddr,
}

#[derive(Debug, Clone)]
pub struct TurnSendPlan {
    pub family: AddressFamily,
    pub peer_addr: SocketAddr,
    pub data: Vec<u8>,
    pub dont_fragment: bool,
}

/// Pure Sans-I/O 5-tuple TURN server control state machine, parameterized over the
/// reserved-port handle `R` (e.g. `tokio::net::UdpSocket` in production, `u16` in unit tests).
#[derive(Debug)]
pub struct TurnServerSessionEngine<R> {
    fivetuple: FiveTuple,
    allocated_families: HashSet<AddressFamily>,
    authenticated_username: Option<String>,
    reservation: Option<(ReservationToken, R, Instant)>,
}

impl<R> TurnServerSessionEngine<R> {
    pub fn new(fivetuple: FiveTuple) -> Self {
        Self {
            fivetuple,
            allocated_families: HashSet::new(),
            authenticated_username: None,
            reservation: None,
        }
    }

    #[inline]
    pub fn five_tuple(&self) -> &FiveTuple {
        &self.fivetuple
    }

    #[inline]
    pub fn has_allocations(&self) -> bool {
        !self.allocated_families.is_empty()
    }

    #[inline]
    pub fn has_family(&self, family: AddressFamily) -> bool {
        self.allocated_families.contains(&family)
    }

    #[inline]
    pub fn authenticated_username(&self) -> Option<&str> {
        self.authenticated_username.as_deref()
    }

    /// Return the next monotonic deadline when a pending `EVEN-PORT` reservation expires.
    #[inline]
    pub fn poll_timeout(&self) -> Option<Instant> {
        self.reservation.as_ref().map(|(_, _, exp)| *exp)
    }

    /// Purge any expired `EVEN-PORT` reservation token at `now`.
    pub fn handle_timeout(&mut self, now: Instant) {
        if let Some((_, _, deadline)) = self.reservation
            && now >= deadline
        {
            self.reservation.take();
        }
    }

    /// Remove an exited allocation family; returns `true` when all allocations on this 5-tuple have exited.
    pub fn on_allocation_exited(&mut self, family: AddressFamily) -> bool {
        self.allocated_families.remove(&family);
        self.allocated_families.is_empty()
    }

    /// Build a `200 Binding Success` response carrying `XOR-MAPPED-ADDRESS`, `MAPPED-ADDRESS`, and `FINGERPRINT`.
    pub fn build_binding_response(
        &self,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<stun_formats::message::Message> {
        let remote_addr = self.fivetuple.remote_addr();
        Ok(MessageBuilder::new()
            .binding()
            .success()
            .transaction_id(*message.transaction_id())
            .attr(&XorMappedAddress(remote_addr))?
            .attr(&MappedAddress(remote_addr))?
            .with_fingerprint()
            .build()?)
    }

    /// Extract an [`AuthRequest`] and candidate `USERNAME` from an incoming STUN/TURN request.
    pub fn build_auth_request(
        &self,
        message: &stun_formats::message::Message,
        action: AuthAction,
    ) -> (AuthRequest, Option<String>) {
        let cred = StunServerEngine::extract_stun_credential(message);
        let req_username = match &cred {
            AuthCredential::Stun { username, .. } => username.clone(),
            _ => None,
        };
        let auth_req = AuthRequest::new(AuthProtocol::Turn, action)
            .with_peer_addr(Some(self.fivetuple.remote_addr()))
            .with_credential(cred);
        (auth_req, req_username)
    }

    /// Validate STUN message integrity, unknown comprehension-required attributes, and RFC 8656 §6.2
    /// pinned-username consistency given the `AuthMiddleware::authenticate_stun` result.
    pub fn verify_authenticated_request(
        &self,
        message: &stun_formats::message::Message,
        req_username: Option<String>,
        auth_result: Result<Option<StunSecret>, AuthDecision>,
    ) -> TurnSessionResult<TurnAuthVerdict> {
        let raw = message.encode()?;
        match auth_result {
            Err(decision) => {
                let (_, bytes) = StunServerEngine::build_auth_rejection(
                    message.message_method(),
                    *message.transaction_id(),
                    &decision,
                );
                let err_msg = stun_formats::message::Message::decode(&bytes)?;
                Ok(TurnAuthVerdict::Reject(err_msg))
            }
            Ok(secret) => {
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
                    return Ok(TurnAuthVerdict::Reject(err_msg));
                }

                let integrity = StunIntegrityParams::from_secret(req_username, secret);
                match StunServerEngine::validate_request(
                    &raw,
                    &integrity,
                    false,
                    TURN_KNOWN_REQUIRED_ATTRS,
                ) {
                    Ok(v) => Ok(TurnAuthVerdict::Authorized {
                        signing_key: v.signing_key,
                        username: v.username,
                    }),
                    Err(StunValidationError::ErrorResponse { response_bytes, .. }) => {
                        let err_msg = stun_formats::message::Message::decode(&response_bytes)?;
                        Ok(TurnAuthVerdict::Reject(err_msg))
                    }
                    Err(StunValidationError::SilentDiscard(_)) => Ok(TurnAuthVerdict::SilentDrop),
                }
            }
        }
    }

    /// Validate and plan an `ALLOCATE` request after authentication has succeeded.
    pub fn prepare_allocate(
        &mut self,
        now: Instant,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<TurnAllocatePlan<R>> {
        self.handle_timeout(now);

        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest(message.clone()));
        }
        if !self.allocated_families.is_empty() {
            return Err(TurnSessionError::AllocationMismatch {
                remote: self.fivetuple.remote_addr(),
                local: self.fivetuple.local_addr(),
            });
        }

        if let Some(token) = message.get_attr::<ReservationToken>().transpose()? {
            let matches_stored = self
                .reservation
                .as_ref()
                .is_some_and(|(stored, _, _)| stored.token() == token.token());
            if !matches_stored {
                return Err(TurnSessionError::InvalidReservationToken(token));
            }
            let (_, reserved, _) = self.reservation.take().unwrap();
            return Ok(TurnAllocatePlan::FromReservation { reserved });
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
        if protocol != UDP::PROTOCOL {
            return Err(TurnSessionError::UnsupportedProtocol(protocol));
        }

        let additional = message.has_attr::<AdditionalAddressFamily>();
        let required_family = message
            .get_attr::<RequestedAddressFamily>()
            .transpose()?
            .map(|item| item.family())
            .unwrap_or(IPv4::ADDRESS_FAMILY);
        if required_family != IPv4::ADDRESS_FAMILY && required_family != IPv6::ADDRESS_FAMILY {
            return Err(TurnSessionError::UnsupportedAddressFamily(required_family));
        }

        let even_port = message.get_attr::<EvenPort>().transpose()?;
        let require_even_port = even_port.is_some();
        let reserve_next_higher_port = even_port
            .map(|item| item.reserve_next_higher_port())
            .unwrap_or(false);

        let families = if additional {
            vec![IPv4::ADDRESS_FAMILY, IPv6::ADDRESS_FAMILY]
        } else {
            vec![required_family]
        };

        Ok(TurnAllocatePlan::Fresh {
            protocol,
            families,
            require_even_port,
            reserve_next_higher_port,
        })
    }

    /// Commit newly bound relay endpoint(s) for an `ALLOCATE` request and build the signed response.
    pub fn commit_allocate(
        &mut self,
        now: Instant,
        tid: TransactionId,
        signing_key: Option<Vec<u8>>,
        username: Option<String>,
        relay_addresses: &[(AddressFamily, SocketAddr)],
        new_reservation: Option<(ReservationToken, R)>,
    ) -> TurnSessionResult<stun_formats::message::Message> {
        for &(family, _) in relay_addresses {
            self.allocated_families.insert(family);
        }
        self.authenticated_username = username;

        if let Some((token, reserved)) = new_reservation {
            self.reservation = Some((token, reserved, now + RESERVATION_LIFETIME));
        }

        let mut builder = MessageBuilder::new()
            .method(methods::ALLOCATE)
            .success()
            .transaction_id(tid)
            .attr(&Lifetime::new(ALLOCATION_LIFETIME.as_secs() as u32))?;
        for &(_, relay_addr) in relay_addresses {
            builder = builder.attr(&XorRelayedAddress::new(relay_addr))?;
        }
        if let Some((ref token, _, _)) = self.reservation {
            builder = builder.attr(token)?;
        }
        builder = builder.attr(&XorMappedAddress(self.fivetuple.remote_addr()))?;
        if let Some(key) = signing_key {
            builder = builder.with_integrity_key(key);
        }
        Ok(builder.with_fingerprint().build()?)
    }

    /// Validate and plan a `REFRESH` request after authentication has succeeded.
    pub fn prepare_refresh(
        &self,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<TurnRefreshPlan> {
        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest(message.clone()));
        }
        if self.allocated_families.is_empty() {
            return Err(TurnSessionError::AllocationMismatch {
                remote: self.fivetuple.remote_addr(),
                local: self.fivetuple.local_addr(),
            });
        }
        let lifetime = message
            .get_attr::<Lifetime>()
            .transpose()?
            .map(|item| Duration::from_secs(u64::from(item.lifetime())));
        let address_family = message
            .get_attr::<RequestedAddressFamily>()
            .transpose()?
            .map(|item| item.family());

        let target_families: Vec<AddressFamily> = self
            .allocated_families
            .iter()
            .copied()
            .filter(|&f| address_family.is_none() || address_family == Some(f))
            .collect();
        if target_families.is_empty()
            && let Some(family) = address_family
        {
            return Err(TurnSessionError::UnsupportedAddressFamily(family));
        }

        Ok(TurnRefreshPlan {
            lifetime,
            address_family,
            target_families,
        })
    }

    pub fn build_refresh_response(
        &self,
        tid: TransactionId,
        signing_key: Option<Vec<u8>>,
        granted: Duration,
    ) -> TurnSessionResult<stun_formats::message::Message> {
        let mut builder = MessageBuilder::new()
            .method(methods::REFRESH)
            .success()
            .transaction_id(tid)
            .attr(&Lifetime::new(granted.as_secs() as u32))?;
        if let Some(key) = signing_key {
            builder = builder.with_integrity_key(key);
        }
        Ok(builder.with_fingerprint().build()?)
    }

    /// Validate and plan a `CREATE-PERMISSION` request after authentication has succeeded.
    pub fn prepare_create_permission(
        &self,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<TurnPermissionPlan> {
        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest(message.clone()));
        }
        if self.allocated_families.is_empty() {
            return Err(TurnSessionError::AllocationMismatch {
                remote: self.fivetuple.remote_addr(),
                local: self.fivetuple.local_addr(),
            });
        }
        let peer_ips: Vec<IpAddr> = message
            .get_all_attrs::<XorPeerAddress>()
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|item| item.address().ip())
            .collect();
        if peer_ips.is_empty() {
            return Err(stun_formats::errors::StunMessageError::InvalidMessage(
                "at least one XOR-PEER-ADDRESS attribute is required".into(),
            )
            .into());
        }
        let family = iana_formats::address_family::for_ip_address(&peer_ips[0]);
        if !self.allocated_families.contains(&family) {
            return Err(TurnSessionError::PeerAddressFamilyNotMatch(family));
        }
        Ok(TurnPermissionPlan { family, peer_ips })
    }

    pub fn build_create_permission_response(
        &self,
        tid: TransactionId,
        signing_key: Option<Vec<u8>>,
    ) -> TurnSessionResult<stun_formats::message::Message> {
        let mut builder = MessageBuilder::new()
            .method(methods::CREATE_PERMISSION)
            .success()
            .transaction_id(tid);
        if let Some(key) = signing_key {
            builder = builder.with_integrity_key(key);
        }
        Ok(builder.with_fingerprint().build()?)
    }

    /// Validate and plan a `CHANNEL-BIND` request after authentication has succeeded.
    pub fn prepare_channel_bind(
        &self,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<TurnChannelBindPlan> {
        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest(message.clone()));
        }
        if self.allocated_families.is_empty() {
            return Err(TurnSessionError::AllocationMismatch {
                remote: self.fivetuple.remote_addr(),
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

        let family = iana_formats::address_family::for_address(&peer_addr);
        if !self.allocated_families.contains(&family) {
            return Err(TurnSessionError::PeerAddressFamilyNotMatch(family));
        }
        Ok(TurnChannelBindPlan {
            family,
            channel_number,
            peer_addr,
        })
    }

    pub fn build_channel_bind_response(
        &self,
        tid: TransactionId,
        signing_key: Option<Vec<u8>>,
    ) -> TurnSessionResult<stun_formats::message::Message> {
        let mut builder = MessageBuilder::new()
            .method(methods::CHANNEL_BIND)
            .success()
            .transaction_id(tid);
        if let Some(key) = signing_key {
            builder = builder.with_integrity_key(key);
        }
        Ok(builder.with_fingerprint().build()?)
    }

    /// Validate and extract a `SEND` Indication payload for relay dispatch.
    pub fn prepare_send(
        &mut self,
        now: Instant,
        message: &stun_formats::message::Message,
    ) -> TurnSessionResult<Option<TurnSendPlan>> {
        self.handle_timeout(now);
        if !matches!(message.message_class(), MessageClass::Indication) {
            return Err(TurnSessionError::ExpectIndication(message.clone()));
        }
        if self.allocated_families.is_empty() {
            return Ok(None);
        }
        let peer_addr = message.get_attr::<XorPeerAddress>().transpose()?;
        let data = message.get_attr::<Data>().transpose()?;
        let (Some(peer_addr), Some(data)) = (peer_addr, data) else {
            return Ok(None);
        };
        let peer = peer_addr.address();
        let family = iana_formats::address_family::for_address(&peer);
        if !self.allocated_families.contains(&family) {
            return Ok(None);
        }
        Ok(Some(TurnSendPlan {
            family,
            peer_addr: peer,
            data: data.0,
            dont_fragment: message.has_attr::<DontFragment>(),
        }))
    }

    /// Wrap an inbound peer UDP datagram as either `ChannelData` or a `DATA` Indication.
    pub fn wrap_relayed_packet(
        peer_addr: SocketAddr,
        data: BytesMut,
        channel_number: Option<u16>,
    ) -> TurnSessionResult<Message> {
        if let Some(ch) = channel_number {
            Ok(Message::ChannelData(ChannelData::new(ch, data.into())))
        } else {
            let msg = MessageBuilder::new()
                .method(methods::DATA)
                .indication()
                .transaction_id(TransactionId::new_random())
                .attr(&Data::new(data.into()))?
                .attr(&XorPeerAddress::new(peer_addr))?
                .build()?;
            Ok(Message::Stun(msg))
        }
    }

    /// Wrap an inbound ICMP error packet as a TURN `DATA` Indication carrying `ICMP`.
    pub fn wrap_icmp_indication(
        destination_addr: SocketAddr,
        icmp_type: u8,
        icmp_code: u8,
        mtu: Option<u32>,
    ) -> TurnSessionResult<Message> {
        let msg = MessageBuilder::new()
            .method(methods::DATA)
            .indication()
            .transaction_id(TransactionId::new_random())
            .attr(&XorPeerAddress::new(destination_addr))?
            .attr(&Icmp::new(icmp_type, icmp_code, mtu.unwrap_or(0)))?
            .build()?;
        Ok(Message::Stun(msg))
    }
}

#[cfg(test)]
mod tests {
    use stun_formats::attributes::rfc8489::{Nonce, Realm, Username};
    use turn_formats::error_codes::{ALLOCATION_MISMATCH, WRONG_CREDENTIALS};

    use super::*;

    fn make_engine() -> TurnServerSessionEngine<u16> {
        TurnServerSessionEngine::new(FiveTuple::new(
            UDP::PROTOCOL,
            "127.0.0.1:3478".parse().unwrap(),
            "127.0.0.1:54000".parse().unwrap(),
        ))
    }

    #[test]
    fn sans_io_5tuple_challenge_allocate_wrong_user_441_duplicate_437_and_reservation_expiry() {
        let t0 = Instant::now();
        let mut engine = make_engine();

        // 1. Unauthenticated ALLOCATE -> 401 challenge rejection
        let unauth_alloc = MessageBuilder::new()
            .method(methods::ALLOCATE)
            .request()
            .transaction_id(TransactionId::new_random())
            .attr(&RequestedTransport::new(UDP::PROTOCOL))
            .unwrap()
            .build()
            .unwrap();
        let (_, req_user) = engine.build_auth_request(&unauth_alloc, AuthAction::Allocate);
        let verdict = engine
            .verify_authenticated_request(
                &unauth_alloc,
                req_user,
                Err(AuthDecision::Unauthorized {
                    reason: "missing credentials".into(),
                    challenge: Some("Nonce realm=\"yams.local\", nonce=\"n1\"".into()),
                }),
            )
            .unwrap();
        match verdict {
            TurnAuthVerdict::Reject(err_msg) => {
                assert_eq!(err_msg.get_attr::<ErrorCode>().unwrap().unwrap().code, 401);
            }
            other => panic!("expected 401 Reject, got {other:?}"),
        }

        // 2. Authenticated ALLOCATE with EVEN-PORT (R=1 reservation)
        let alloc_req = MessageBuilder::new()
            .method(methods::ALLOCATE)
            .request()
            .transaction_id(TransactionId::new_random())
            .attr(&RequestedTransport::new(UDP::PROTOCOL))
            .unwrap()
            .attr(&EvenPort::new(true))
            .unwrap()
            .attr(&Username("alice".into()))
            .unwrap()
            .attr(&Realm("yams.local".into()))
            .unwrap()
            .attr(&Nonce("n1".into()))
            .unwrap()
            .with_long_term_integrity("alice", "yams.local", "secret123")
            .with_fingerprint()
            .build()
            .unwrap();

        let (_, req_user) = engine.build_auth_request(&alloc_req, AuthAction::Allocate);
        let TurnAuthVerdict::Authorized {
            signing_key,
            username,
        } = engine
            .verify_authenticated_request(
                &alloc_req,
                req_user,
                Ok(Some(StunSecret::long_term_from_password(
                    "alice",
                    "yams.local",
                    "n1",
                    "secret123",
                ))),
            )
            .unwrap()
        else {
            panic!("expected Authorized");
        };

        let plan = engine.prepare_allocate(t0, &alloc_req).unwrap();
        match plan {
            TurnAllocatePlan::Fresh {
                require_even_port,
                reserve_next_higher_port,
                ..
            } => {
                assert!(require_even_port);
                assert!(reserve_next_higher_port);
            }
            other => panic!("expected Fresh allocate plan, got {other:?}"),
        }

        let relay_addr: SocketAddr = "127.0.0.1:49152".parse().unwrap();
        let token = ReservationToken::generate();
        let alloc_resp = engine
            .commit_allocate(
                t0,
                *alloc_req.transaction_id(),
                signing_key,
                username,
                &[(IPv4::ADDRESS_FAMILY, relay_addr)],
                Some((token, 49154u16)),
            )
            .unwrap();
        assert_eq!(
            alloc_resp
                .get_attr::<XorRelayedAddress>()
                .unwrap()
                .unwrap()
                .address(),
            relay_addr
        );
        assert_eq!(
            alloc_resp
                .get_attr::<ReservationToken>()
                .unwrap()
                .unwrap()
                .token(),
            token.token()
        );
        assert_eq!(engine.poll_timeout(), Some(t0 + RESERVATION_LIFETIME));

        // 3. Duplicate ALLOCATE on same 5-tuple -> 437 Allocation Mismatch
        let dup_err = engine
            .prepare_allocate(t0 + Duration::from_secs(1), &alloc_req)
            .unwrap_err();
        let err_resp = dup_err
            .into_error_response(methods::ALLOCATE, *alloc_req.transaction_id())
            .unwrap();
        assert_eq!(
            err_resp.get_attr::<ErrorCode>().unwrap().unwrap().code,
            ALLOCATION_MISMATCH
        );

        // 4. Subsequent REFRESH by a different user ("bob") on Alice's 5-tuple -> 441 Wrong Credentials
        let bob_refresh = MessageBuilder::new()
            .method(methods::REFRESH)
            .request()
            .transaction_id(TransactionId::new_random())
            .attr(&Username("bob".into()))
            .unwrap()
            .attr(&Realm("yams.local".into()))
            .unwrap()
            .attr(&Nonce("n1".into()))
            .unwrap()
            .with_long_term_integrity("bob", "yams.local", "bobsecret")
            .with_fingerprint()
            .build()
            .unwrap();
        let (_, bob_user) = engine.build_auth_request(&bob_refresh, AuthAction::Manage);
        match engine
            .verify_authenticated_request(
                &bob_refresh,
                bob_user,
                Ok(Some(StunSecret::long_term_from_password(
                    "bob",
                    "yams.local",
                    "n1",
                    "bobsecret",
                ))),
            )
            .unwrap()
        {
            TurnAuthVerdict::Reject(err_msg) => {
                assert_eq!(
                    err_msg.get_attr::<ErrorCode>().unwrap().unwrap().code,
                    WRONG_CREDENTIALS
                );
            }
            other => panic!("expected 441 Wrong Credentials, got {other:?}"),
        }

        // 5. Advancing virtual clock past 60s expires reservation token deterministically
        engine.handle_timeout(t0 + RESERVATION_LIFETIME);
        assert!(engine.poll_timeout().is_none());
    }
}
