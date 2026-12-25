//! Pure Sans-I/O RFC 8656 TURN 5-tuple control session engine (`TurnServerSessionEngine`).
//!
//! Encapsulates 5-tuple STUN/TURN request validation, long-term credential & pinned-`USERNAME`
//! enforcement (RFC 8656 §6.2 `441 Wrong Credentials`), duplicate-allocation guard (`437`),
//! `EVEN-PORT` / `RESERVATION-TOKEN` constraints, and response/indication construction
//! with zero async or socket dependencies.

use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use iana_formats::{
    address_family::{AddressFamily, AddressFamilyStatic, IPv4, IPv6},
    protocol_numbers::{Protocol, ProtocolNumberStatic, TCP, UDP},
};
use server_utils::auth::{
    AuthProtocol, RequestMeta, StunAction, StunAuthError, StunAuthRequest, StunSecret,
};
use stun_formats::{
    attributes::{
        StunAttributeExt,
        rfc8489::{ErrorCode, MappedAddress, XorMappedAddress},
    },
    builder::Signing,
    header::{MessageClass, TransactionId},
    message::Message as StunMessage,
};
use stun_server::engine::{StunServerEngine, StunValidationError};
use tokio_util::bytes::BytesMut;
use turn_formats::{
    attributes::{
        rfc6062::ConnectionId,
        rfc8656::{
            AdditionalAddressFamily, ChannelNumber, Data, DontFragment, EvenPort, Icmp, Lifetime,
            RequestedAddressFamily, RequestedTransport, ReservationToken, XorPeerAddress,
        },
    },
    channel_data::ChannelData,
    message::Message,
    methods,
};

use crate::{
    allocation_engine::{DEFAULT_ALLOCATION_LIFETIME, MAX_ALLOCATION_LIFETIME, RelayPeerPolicy},
    errors::{TurnSessionError, TurnSessionResult},
    five_tuple::FiveTuple,
};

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
    ConnectionId::ATTR_TYPE,
];

pub enum TurnAuthVerdict {
    Authorized {
        signing_key: Option<Vec<u8>>,
        username: Option<String>,
    },
    Reject(StunMessage),
    SilentDrop,
}

pub(crate) fn lifetime_attribute(duration: Duration) -> TurnSessionResult<Lifetime> {
    let seconds = u32::try_from(duration.as_secs()).map_err(|_| {
        stun_formats::errors::StunMessageError::InvalidAttribute("LIFETIME exceeds 32 bits".into())
    })?;
    Ok(Lifetime::new(seconds))
}

pub(crate) enum AllocateDecision {
    Prepare(TurnAllocatePlan),
    Replay(StunMessage),
}

pub(crate) struct TurnAllocatePlan {
    pub transport: Protocol,
    pub target: AllocationTarget,
    pub lifetime: Duration,
}

pub(crate) enum AllocationTarget {
    Reserved(ReservationToken),
    Single(AddressFamily, PortPolicy),
    Dual { even: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PortPolicy {
    Any,
    Even,
    EvenAndNext,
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

/// Only committed allocations affect the five-tuple. Reserved ports belong to the server.
pub struct TurnServerSessionEngine {
    fivetuple: FiveTuple,
    allocated_families: HashSet<AddressFamily>,
    allocated_transport: Option<Protocol>,
    // One successful Allocate per five-tuple. Keep the signed reply, never the key.
    allocate_reply: Option<StunMessage>,
    authenticated_username: Option<String>,
    peer_policy: RelayPeerPolicy,
}

impl TurnServerSessionEngine {
    pub fn new(fivetuple: FiveTuple) -> Self {
        Self {
            fivetuple,
            allocated_families: HashSet::new(),
            allocated_transport: None,
            allocate_reply: None,
            authenticated_username: None,
            peer_policy: RelayPeerPolicy::PublicOnly,
        }
    }

    pub fn with_peer_policy(mut self, policy: RelayPeerPolicy) -> Self {
        self.peer_policy = policy;
        self
    }

    #[inline]
    pub fn peer_policy(&self) -> RelayPeerPolicy {
        self.peer_policy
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

    pub(crate) fn invalidate_allocate_reply(&mut self) {
        self.allocate_reply = None;
    }

    /// Remove an exited allocation family; returns `true` when all allocations on this 5-tuple have exited.
    pub fn on_allocation_exited(&mut self, family: AddressFamily) -> bool {
        if self.allocated_families.remove(&family) {
            // A dual-stack reply is stale as soon as either relay exits.
            self.invalidate_allocate_reply();
        }
        if self.allocated_families.is_empty() {
            self.authenticated_username = None;
            self.allocated_transport = None;
            return true;
        }
        false
    }

    /// Build a `200 Binding Success` response carrying `XOR-MAPPED-ADDRESS`, `MAPPED-ADDRESS`, and `FINGERPRINT`.
    pub fn build_binding_response(
        &self,
        message: &StunMessage,
        key: Option<&[u8]>,
    ) -> TurnSessionResult<StunMessage> {
        let remote_addr = self.fivetuple.remote_addr();
        let mut signing = Signing::fingerprint();
        if let Some(key) = key {
            signing = signing.with_integrity_key(key);
        }
        Ok(StunMessage::success_response(message)
            .attr(&XorMappedAddress(remote_addr))?
            .attr(&MappedAddress(remote_addr))?
            .finish(signing)?)
    }

    /// Only an absent credential attribute may be represented by `None`.
    pub fn build_auth_request(
        &self,
        message: &StunMessage,
        action: StunAction,
    ) -> Result<StunAuthRequest, stun_server::errors::StunRequestError> {
        Ok(StunAuthRequest {
            meta: RequestMeta::new(AuthProtocol::Turn, Some(self.fivetuple.remote_addr()), None),
            action,
            credential: StunServerEngine::extract_stun_credential(message)?,
        })
    }

    /// Validate STUN message integrity, unknown comprehension-required attributes, and RFC 8656 §6.2
    /// pinned-username consistency given the `StunCredentialProvider::lookup` result.
    pub fn verify_authenticated_request(
        &self,
        message: &StunMessage,
        req_username: Option<String>,
        auth_result: Result<StunSecret, StunAuthError>,
    ) -> TurnSessionResult<TurnAuthVerdict> {
        match auth_result {
            Err(decision) => {
                let (_, bytes) = StunServerEngine::build_auth_rejection(message, decision)?;
                let err_msg = StunMessage::decode(&bytes)?;
                Ok(TurnAuthVerdict::Reject(err_msg))
            }
            Ok(secret) => {
                let raw = message.encode()?;
                let integrity =
                    stun_server::engine::integrity_from_secret(req_username, Some(secret));
                match StunServerEngine::validate_request(
                    &raw,
                    &integrity,
                    false,
                    TURN_KNOWN_REQUIRED_ATTRS,
                ) {
                    Ok(v) => {
                        if let Some(ref alloc_user) = self.authenticated_username
                            && (v.username.as_ref() != Some(alloc_user))
                        {
                            let err_msg = StunMessage::error_response(message)
                                .attr(&ErrorCode::new(
                                    turn_formats::error_codes::WRONG_CREDENTIALS,
                                ))?
                                .finish(
                                    Signing::fingerprint()
                                        .with_optional_integrity_key(v.signing_key.as_deref()),
                                )?;
                            return Ok(TurnAuthVerdict::Reject(err_msg));
                        }

                        Ok(TurnAuthVerdict::Authorized {
                            signing_key: v.signing_key,
                            username: v.username,
                        })
                    }
                    Err(StunValidationError::ErrorResponse { response_bytes, .. }) => {
                        let err_msg = StunMessage::decode(&response_bytes)?;
                        Ok(TurnAuthVerdict::Reject(err_msg))
                    }
                    Err(StunValidationError::RejectionFailed(error)) => {
                        Err(TurnSessionError::Authentication(error.into()))
                    }
                    Err(StunValidationError::SilentDiscard(_)) => Ok(TurnAuthVerdict::SilentDrop),
                }
            }
        }
    }

    /// Validate the request without claiming a reservation or changing the session.
    pub(crate) fn prepare_allocate(
        &self,
        message: &StunMessage,
    ) -> TurnSessionResult<AllocateDecision> {
        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest);
        }
        if let Some(reply) = &self.allocate_reply
            && reply.transaction_id() == message.transaction_id()
        {
            return Ok(AllocateDecision::Replay(reply.clone()));
        }
        if self.has_allocations() {
            return Err(TurnSessionError::AllocationMismatch {
                remote: self.fivetuple.remote_addr(),
                local: self.fivetuple.local_addr(),
            });
        }
        let protocol = message
            .get_attr::<RequestedTransport>()
            .transpose()?
            .ok_or(TurnSessionError::InvalidAllocate)?
            .protocol();
        if protocol != UDP::PROTOCOL && protocol != TCP::PROTOCOL {
            return Err(TurnSessionError::UnsupportedProtocol(protocol));
        }
        let token = message.get_attr::<ReservationToken>().transpose()?;
        let required = message.get_attr::<RequestedAddressFamily>().transpose()?;
        let additional = message.get_attr::<AdditionalAddressFamily>().transpose()?;
        let even = message.get_attr::<EvenPort>().transpose()?;
        if protocol == TCP::PROTOCOL
            && (self.fivetuple.protocol() != TCP::PROTOCOL
                || message.has_attr::<DontFragment>()
                || token.is_some()
                || even.is_some()
                || additional.is_some())
        {
            return Err(TurnSessionError::InvalidAllocate);
        }
        let target = match (token, required, additional, even) {
            (Some(token), None, None, None) => AllocationTarget::Reserved(token),
            (None, None, Some(extra), even) => {
                if extra.family() != IPv4::ADDRESS_FAMILY && extra.family() != IPv6::ADDRESS_FAMILY
                {
                    return Err(TurnSessionError::UnsupportedAddressFamily(extra.family()));
                }
                if extra.family() != IPv6::ADDRESS_FAMILY
                    || even.is_some_and(|p| p.reserve_next_higher_port())
                {
                    return Err(TurnSessionError::InvalidAllocate);
                }
                AllocationTarget::Dual {
                    even: even.is_some(),
                }
            }
            (None, family, None, even) => {
                let family = family
                    .map(|item| item.family())
                    .unwrap_or(IPv4::ADDRESS_FAMILY);
                if family != IPv4::ADDRESS_FAMILY && family != IPv6::ADDRESS_FAMILY {
                    return Err(TurnSessionError::UnsupportedAddressFamily(family));
                }
                let ports = match even {
                    Some(p) if p.reserve_next_higher_port() => PortPolicy::EvenAndNext,
                    Some(_) => PortPolicy::Even,
                    None => PortPolicy::Any,
                };
                AllocationTarget::Single(family, ports)
            }
            _ => return Err(TurnSessionError::InvalidAllocate),
        };
        let lifetime = message
            .get_attr::<Lifetime>()
            .transpose()?
            .map(|l| Duration::from_secs(u64::from(l.lifetime())))
            .unwrap_or(DEFAULT_ALLOCATION_LIFETIME)
            .clamp(DEFAULT_ALLOCATION_LIFETIME, MAX_ALLOCATION_LIFETIME);
        Ok(AllocateDecision::Prepare(TurnAllocatePlan {
            transport: protocol,
            target,
            lifetime,
        }))
    }

    pub(crate) fn commit_allocate(
        &mut self,
        username: Option<String>,
        addresses: impl Iterator<Item = SocketAddr>,
        reply: &StunMessage,
    ) {
        self.commit_allocate_with_transport(username, UDP::PROTOCOL, addresses, reply);
    }

    pub(crate) fn commit_allocate_with_transport(
        &mut self,
        username: Option<String>,
        transport: Protocol,
        addresses: impl Iterator<Item = SocketAddr>,
        reply: &StunMessage,
    ) {
        self.allocate_reply = Some(reply.clone());
        self.allocated_families
            .extend(addresses.map(|a| iana_formats::address_family::for_address(&a)));
        self.allocated_transport = Some(transport);
        self.authenticated_username = username;
    }

    /// Validate and plan a `REFRESH` request after authentication has succeeded.
    pub fn prepare_refresh(&self, message: &StunMessage) -> TurnSessionResult<TurnRefreshPlan> {
        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest);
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
        request: &StunMessage,
        signing_key: Option<Vec<u8>>,
        granted: Duration,
    ) -> TurnSessionResult<StunMessage> {
        Ok(StunMessage::success_response(request)
            .attr(&lifetime_attribute(granted)?)?
            .finish(Signing::fingerprint().with_optional_integrity_key(signing_key.as_deref()))?)
    }

    /// Validate and plan a `CREATE-PERMISSION` request after authentication has succeeded.
    pub fn prepare_create_permission(
        &self,
        message: &StunMessage,
    ) -> TurnSessionResult<TurnPermissionPlan> {
        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest);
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
        for &ip in &peer_ips {
            if !self.peer_policy.check_ip(ip) {
                return Err(TurnSessionError::Forbidden);
            }
            let ip_family = iana_formats::address_family::for_ip_address(&ip);
            if ip_family != family {
                return Err(TurnSessionError::PeerAddressFamilyNotMatch(ip_family));
            }
        }
        if !self.allocated_families.contains(&family) {
            return Err(TurnSessionError::PeerAddressFamilyNotMatch(family));
        }
        Ok(TurnPermissionPlan { family, peer_ips })
    }

    /// Validate and plan a `CHANNEL-BIND` request after authentication has succeeded.
    pub fn prepare_channel_bind(
        &self,
        message: &StunMessage,
    ) -> TurnSessionResult<TurnChannelBindPlan> {
        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest);
        }
        if self.allocated_families.is_empty() {
            return Err(TurnSessionError::AllocationMismatch {
                remote: self.fivetuple.remote_addr(),
                local: self.fivetuple.local_addr(),
            });
        }
        if self.allocated_transport == Some(TCP::PROTOCOL) {
            return Err(TurnSessionError::InvalidAllocate);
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

        if !self.peer_policy.check_addr(peer_addr) {
            return Err(TurnSessionError::Forbidden);
        }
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

    pub fn build_empty_response(
        &self,
        request: &StunMessage,
        signing_key: Option<Vec<u8>>,
    ) -> TurnSessionResult<StunMessage> {
        Ok(StunMessage::success_response(request)
            .finish(Signing::fingerprint().with_optional_integrity_key(signing_key.as_deref()))?)
    }

    pub fn prepare_connect(
        &self,
        message: &StunMessage,
    ) -> TurnSessionResult<(AddressFamily, SocketAddr)> {
        if !matches!(message.message_class(), MessageClass::Request) {
            return Err(TurnSessionError::ExpectRequest);
        }
        if self.allocated_families.is_empty() {
            return Err(TurnSessionError::AllocationMismatch {
                remote: self.fivetuple.remote_addr(),
                local: self.fivetuple.local_addr(),
            });
        }
        if self.allocated_transport != Some(TCP::PROTOCOL) {
            return Err(TurnSessionError::InvalidAllocate);
        }
        let peer_addr = message
            .get_attr::<XorPeerAddress>()
            .transpose()?
            .ok_or(TurnSessionError::InvalidAllocate)?
            .address();
        if !self.peer_policy.check_addr(peer_addr) {
            return Err(TurnSessionError::Forbidden);
        }
        let family = iana_formats::address_family::for_address(&peer_addr);
        if !self.allocated_families.contains(&family) {
            return Err(TurnSessionError::PeerAddressFamilyNotMatch(family));
        }
        Ok((family, peer_addr))
    }

    pub fn build_connect_response(
        &self,
        request: &StunMessage,
        signing_key: Option<Vec<u8>>,
        connection_id: u32,
    ) -> TurnSessionResult<StunMessage> {
        Ok(StunMessage::success_response(request)
            .attr(&ConnectionId::new(connection_id))?
            .finish(Signing::fingerprint().with_optional_integrity_key(signing_key.as_deref()))?)
    }

    pub fn wrap_connection_attempt(
        connection_id: u32,
        peer_addr: SocketAddr,
    ) -> TurnSessionResult<Message> {
        let msg = StunMessage::indication(methods::CONNECTION_ATTEMPT, TransactionId::new_random())
            .attr(&ConnectionId::new(connection_id))?
            .attr(&XorPeerAddress::new(peer_addr))?
            .finish(Signing::default())?;
        Ok(Message::Stun(msg))
    }

    /// Validate and extract a `SEND` Indication payload for relay dispatch.
    pub fn prepare_send(&self, message: &StunMessage) -> TurnSessionResult<Option<TurnSendPlan>> {
        if !matches!(message.message_class(), MessageClass::Indication) {
            return Err(TurnSessionError::ExpectIndication);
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
        if !self.allocated_families.contains(&family) || !self.peer_policy.check_addr(peer) {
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
            let msg = StunMessage::indication(methods::DATA, TransactionId::new_random())
                .attr(&Data::new(data.into()))?
                .attr(&XorPeerAddress::new(peer_addr))?
                .finish(Signing::default())?;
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
        let msg = StunMessage::indication(methods::DATA, TransactionId::new_random())
            .attr(&XorPeerAddress::new(destination_addr))?
            .attr(&Icmp::new(icmp_type, icmp_code, mtu.unwrap_or(0)))?
            .finish(Signing::default())?;
        Ok(Message::Stun(msg))
    }
}

#[cfg(test)]
mod tests {
    use stun_formats::attributes::rfc8489::{Nonce, Realm, Username};
    use turn_formats::error_codes::{ALLOCATION_MISMATCH, WRONG_CREDENTIALS};

    use super::*;

    fn make_engine() -> TurnServerSessionEngine {
        TurnServerSessionEngine::new(FiveTuple::new(
            UDP::PROTOCOL,
            "127.0.0.1:3478".parse().unwrap(),
            "127.0.0.1:54000".parse().unwrap(),
        ))
    }

    #[test]
    fn sans_io_5tuple_challenge_allocate_wrong_user_441_duplicate_437() {
        let mut engine = make_engine();

        // 1. Unauthenticated ALLOCATE -> 401 challenge rejection
        let unauth_alloc = StunMessage::request(methods::ALLOCATE, TransactionId::new_random())
            .attr(&RequestedTransport::new(UDP::PROTOCOL))
            .unwrap()
            .finish(Signing::default())
            .unwrap();
        let req_user = engine
            .build_auth_request(&unauth_alloc, StunAction::Allocate)
            .unwrap()
            .credential
            .username;
        let verdict = engine
            .verify_authenticated_request(
                &unauth_alloc,
                req_user,
                Err(StunAuthError::challenge("yams.local", "n1")),
            )
            .unwrap();
        match verdict {
            TurnAuthVerdict::Reject(err_msg) => {
                assert_eq!(err_msg.get_attr::<ErrorCode>().unwrap().unwrap().code, 401);
            }
            _ => panic!("expected 401 Reject"),
        }

        // 2. Authenticated ALLOCATE with EVEN-PORT (R=1 reservation)
        let alloc_req = StunMessage::request(methods::ALLOCATE, TransactionId::new_random())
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
            .finish(Signing::fingerprint().with_long_term_integrity(
                "alice",
                "yams.local",
                "secret123",
            ))
            .unwrap();

        let req_user = engine
            .build_auth_request(&alloc_req, StunAction::Allocate)
            .unwrap()
            .credential
            .username;
        let TurnAuthVerdict::Authorized {
            signing_key,
            username,
        } = engine
            .verify_authenticated_request(
                &alloc_req,
                req_user,
                Ok(StunSecret::long_term_from_password(
                    "alice",
                    "yams.local",
                    "n1",
                    "secret123",
                )),
            )
            .unwrap()
        else {
            panic!("expected Authorized");
        };

        let AllocateDecision::Prepare(plan) = engine.prepare_allocate(&alloc_req).unwrap() else {
            panic!("first Allocate returned a cached response");
        };
        assert!(matches!(
            plan.target,
            AllocationTarget::Single(_, PortPolicy::EvenAndNext)
        ));
        assert!(signing_key.is_some());
        assert!(!engine.has_allocations());
        let reply = StunMessage::success_response(&alloc_req)
            .finish(Signing::fingerprint().with_optional_integrity_key(signing_key.as_deref()))
            .unwrap();
        engine.commit_allocate(
            username,
            std::iter::once("127.0.0.1:49152".parse().unwrap()),
            &reply,
        );
        assert!(
            matches!(engine.prepare_allocate(&alloc_req), Ok(AllocateDecision::Replay(r)) if r == reply)
        );

        // 3. A different ALLOCATE transaction on the same 5-tuple -> 437.
        let Err(dup_err) = engine.prepare_allocate(&unauth_alloc) else {
            panic!("duplicate allocation was accepted");
        };
        let err_resp = dup_err
            .into_error_response(
                &unauth_alloc,
                Signing::fingerprint().with_optional_integrity_key(signing_key.as_deref()),
            )
            .unwrap();
        assert_eq!(
            err_resp.get_attr::<ErrorCode>().unwrap().unwrap().code,
            ALLOCATION_MISMATCH
        );

        // 4. Subsequent REFRESH by a different user ("bob") on Alice's 5-tuple -> 441 Wrong Credentials
        let bob_refresh = StunMessage::request(methods::REFRESH, TransactionId::new_random())
            .attr(&Username("bob".into()))
            .unwrap()
            .attr(&Realm("yams.local".into()))
            .unwrap()
            .attr(&Nonce("n1".into()))
            .unwrap()
            .finish(Signing::fingerprint().with_long_term_integrity(
                "bob",
                "yams.local",
                "bobsecret",
            ))
            .unwrap();
        let bob_user = engine
            .build_auth_request(&bob_refresh, StunAction::Manage)
            .unwrap()
            .credential
            .username;
        match engine
            .verify_authenticated_request(
                &bob_refresh,
                bob_user,
                Ok(StunSecret::long_term_from_password(
                    "bob",
                    "yams.local",
                    "n1",
                    "bobsecret",
                )),
            )
            .unwrap()
        {
            TurnAuthVerdict::Reject(err_msg) => {
                assert_eq!(
                    err_msg.get_attr::<ErrorCode>().unwrap().unwrap().code,
                    WRONG_CREDENTIALS
                );
            }
            _ => panic!("expected 441 Wrong Credentials"),
        }
    }

    #[test]
    fn unknown_requested_address_family_returns_440_and_ssrf_returns_403() {
        let mut engine = make_engine();
        let unknown_req = StunMessage::request(methods::ALLOCATE, TransactionId::new_random())
            .attr(&RequestedTransport::new(UDP::PROTOCOL))
            .unwrap()
            .attr(&RequestedAddressFamily::new(AddressFamily::from_wire(0x99)))
            .unwrap()
            .finish(Signing::default())
            .unwrap();
        let wire = unknown_req.encode().unwrap();
        let decoded = StunMessage::decode(&wire).unwrap();
        let err = match engine.prepare_allocate(&decoded) {
            Err(e) => e,
            Ok(_) => panic!("expected 440 UnsupportedAddressFamily"),
        };
        assert!(matches!(err, TurnSessionError::UnsupportedAddressFamily(_)));
        let resp = err
            .into_error_response(&decoded, Signing::fingerprint())
            .unwrap();
        assert_eq!(
            resp.get_attr::<ErrorCode>().unwrap().unwrap().code,
            turn_formats::error_codes::ADDRESS_FAMILY_NOT_SUPPORTED
        );

        let reply = StunMessage::success_response(&unknown_req)
            .finish(Signing::default())
            .unwrap();
        engine.commit_allocate_with_transport(
            Some("alice".into()),
            TCP::PROTOCOL,
            std::iter::once("93.184.216.10:49152".parse().unwrap()),
            &reply,
        );
        for blocked in [
            "127.0.0.1:80",
            "169.254.169.254:80",
            "[::ffff:127.0.0.1]:80",
        ] {
            let addr: SocketAddr = blocked.parse().unwrap();
            let perm_req =
                StunMessage::request(methods::CREATE_PERMISSION, TransactionId::new_random())
                    .attr(&XorPeerAddress::new(addr))
                    .unwrap()
                    .finish(Signing::default())
                    .unwrap();
            assert!(matches!(
                engine.prepare_create_permission(&perm_req),
                Err(TurnSessionError::Forbidden)
            ));
            let conn_req = StunMessage::request(methods::CONNECT, TransactionId::new_random())
                .attr(&XorPeerAddress::new(addr))
                .unwrap()
                .finish(Signing::default())
                .unwrap();
            assert!(matches!(
                engine.prepare_connect(&conn_req),
                Err(TurnSessionError::Forbidden)
            ));
            let send_ind = StunMessage::indication(methods::SEND, TransactionId::new_random())
                .attr(&XorPeerAddress::new(addr))
                .unwrap()
                .attr(&Data::new(b"x".to_vec()))
                .unwrap()
                .finish(Signing::default())
                .unwrap();
            assert!(engine.prepare_send(&send_ind).unwrap().is_none());
        }
    }
}
