//! Sans-I/O RFC 8656 TURN Client Engine (`TurnClientEngine`).
//!
//! Drives `ALLOCATE` (including `401` / `438` long-term credential challenge-response),
//! automatic 80%-lifetime `REFRESH`, per-peer `CREATE-PERMISSION` & `CHANNEL-BIND`
//! (`0x4000..=0x4FFF`), and `ChannelData` / `SEND` / `DATA` relay framing.
//! Designed to be embedded directly inside `IceAgent` (`IceMode::Full`) or driven standalone
//! by the standalone TURN driver.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use bytes::Bytes;

use iana_formats::protocol_numbers::{Protocol, ProtocolNumberStatic, UDP};
use stun_formats::{
    attributes::{
        StunAttributeExt,
        rfc8489::{ErrorCode, Nonce, Realm, Username, XorMappedAddress},
    },
    builder::{MessageBuilder, Signing},
    error_codes::{ERROR_CODE_STALE_NONCE, ERROR_CODE_UNAUTHENTICATED},
    errors::StunMessageError,
    header::{MessageClass, TransactionId},
    message::Message as StunMessage,
};
use stun_proto::tx_pool::{
    StunTransactionPool, StunTransmit, StunTxConfig, StunTxTimeoutEvent,
    encode_tagged_transaction_id,
};
use turn_formats::{
    attributes::{
        rfc6062::ConnectionId,
        rfc8656::{
            ChannelNumber, Data, Lifetime, RequestedTransport, XorPeerAddress, XorRelayedAddress,
        },
    },
    channel_data::{
        ChannelData, TURN_CHANNEL_DATA_FIRST_BYTE_MAX, TURN_CHANNEL_DATA_FIRST_BYTE_MIN,
    },
    error_codes::ALLOCATION_MISMATCH,
    errors::TurnMessageResult,
    message::Message as TurnMessage,
    methods,
};
use utils::random::random_fill;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::errors::{TurnFailure, TurnOperation, TurnResult};

const CHANNEL_RENEW_INTERVAL: Duration = Duration::from_secs(240);
const PERMISSION_RENEW_INTERVAL: Duration = Duration::from_secs(240);

#[derive(Clone)]
pub struct TurnParameters {
    pub server_addr: SocketAddr,
    pub username: String,
    pub password: String,
    pub requested_lifetime_secs: u32,
    pub requested_transport: Protocol,
    /// Optional 32-bit tag encoded into upper 4 bytes of outbound STUN `TransactionId`s.
    pub session_tag: Option<u32>,
    pub tx_config: StunTxConfig,
}

impl std::fmt::Debug for TurnParameters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnParameters")
            .field("ipv6", &self.server_addr.is_ipv6())
            .field("requested_lifetime_secs", &self.requested_lifetime_secs)
            .finish_non_exhaustive()
    }
}

impl TurnParameters {
    pub fn new(
        server_addr: SocketAddr,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            server_addr,
            username: username.into(),
            password: password.into(),
            requested_lifetime_secs: 600,
            requested_transport: UDP::PROTOCOL,
            session_tag: None,
            tx_config: StunTxConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnClientState {
    Idle,
    Allocating,
    Active,
    Refreshing,
    Deallocating,
    Closed,
    Failed,
}

impl TurnClientState {
    fn can_relay(self) -> bool {
        matches!(self, Self::Active | Self::Refreshing)
    }

    fn require_allocation(self) -> TurnMessageResult<()> {
        if self.can_relay() {
            return Ok(());
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::NotConnected,
            "TURN allocation is not active",
        )
        .into())
    }
}

#[derive(Debug, Clone)]
enum TurnTxTag {
    Allocate {
        auth_retried: bool,
    },
    Refresh {
        lifetime_secs: u32,
        auth_retried: bool,
    },
    CreatePermission {
        peer_ip: IpAddr,
        auth_retried: bool,
    },
    ChannelBind {
        channel: u16,
        peer_addr: SocketAddr,
        auth_retried: bool,
    },
    Connect {
        peer_addr: SocketAddr,
        auth_retried: bool,
    },
}

impl TurnTxTag {
    fn operation(&self) -> TurnOperation {
        match self {
            Self::Allocate { .. } => TurnOperation::Allocate,
            Self::Refresh {
                lifetime_secs: 0, ..
            } => TurnOperation::Deallocate,
            Self::Refresh { .. } => TurnOperation::Refresh,
            Self::CreatePermission { .. } => TurnOperation::CreatePermission,
            Self::ChannelBind { .. } => TurnOperation::ChannelBind,
            Self::Connect { .. } => TurnOperation::Connect,
        }
    }
}

#[track_caller]
fn attribute<A: StunAttributeExt>(
    response: &StunMessage,
    operation: TurnOperation,
) -> TurnResult<Option<A>> {
    response
        .get_attr::<A>()
        .transpose()
        .ctx(TurnFailure::Attribute, |error| {
            frame!(
                "turn.response",
                method = operation.label(),
                attribute = A::ATTR_TYPE
            )
            .with_reason(error.diagnostic())
        })
}

/// The result of an explicit REFRESH(LIFETIME=0), distinct from local expiry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnRelease {
    Confirmed,
    AlreadyAbsent,
}

impl TurnRelease {
    pub fn label(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::AlreadyAbsent => "already_absent",
        }
    }
}

#[derive(Debug)]
pub enum TurnClientEvent {
    Allocated {
        relayed_addr: SocketAddr,
        mapped_addr: Option<SocketAddr>,
        lifetime: Duration,
        rtt: Option<Duration>,
    },
    Refreshed {
        lifetime: Duration,
        rtt: Option<Duration>,
    },
    PermissionCreated {
        peer_ip: IpAddr,
    },
    ChannelBound {
        channel_number: u16,
        peer_addr: SocketAddr,
    },
    PeerData {
        peer_addr: SocketAddr,
        data: Vec<u8>,
    },
    Connected {
        connection_id: u32,
        peer_addr: SocketAddr,
        rtt: Option<Duration>,
    },
    ConnectionAttempt {
        connection_id: u32,
        peer_addr: SocketAddr,
    },
    Deallocated(TurnRelease),
    Closed,
    ConnectFailed {
        peer_addr: SocketAddr,
        error: TurnFailure,
    },
    PermissionFailed {
        peer_ip: IpAddr,
        error: TurnFailure,
    },
    Failed {
        error: TurnFailure,
    },
}

#[derive(Debug, Default)]
pub struct TurnClientPoll {
    pub transmits: Vec<Bytes>,
    pub events: Vec<TurnClientEvent>,
}

#[derive(Debug, Clone)]
struct BoundPeerChannel {
    channel_number: u16,
    confirmed: bool,
    renew_at: Instant,
}

pub struct TurnClientEngine {
    config: TurnParameters,
    reliable_transport: bool,
    state: TurnClientState,
    realm: Option<String>,
    nonce: Option<String>,
    relayed_addr: Option<SocketAddr>,
    mapped_addr: Option<SocketAddr>,
    expiry_at: Option<Instant>,
    refresh_at: Option<Instant>,
    next_channel_number: u16,
    peer_channels: HashMap<SocketAddr, BoundPeerChannel>,
    channel_to_peer: HashMap<u16, SocketAddr>,
    permitted_ips: HashMap<IpAddr, Instant>,
    tx_pool: StunTransactionPool<TurnTxTag>,
}

// Credentials, challenge material and signed retransmit buffers are private.
impl std::fmt::Debug for TurnClientEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnClientEngine")
            .field("state", &self.state)
            .field("channels", &self.peer_channels.len())
            .field("pending", &self.tx_pool.in_flight_count())
            .finish_non_exhaustive()
    }
}

impl TurnClientEngine {
    pub fn new(config: TurnParameters, reliable_transport: bool) -> Self {
        let tx_pool = StunTransactionPool::new(config.tx_config);
        Self {
            config,
            reliable_transport,
            state: TurnClientState::Idle,
            realm: None,
            nonce: None,
            relayed_addr: None,
            mapped_addr: None,
            expiry_at: None,
            refresh_at: None,
            next_channel_number: ChannelNumber::MIN,
            peer_channels: HashMap::new(),
            channel_to_peer: HashMap::new(),
            permitted_ips: HashMap::new(),
            tx_pool,
        }
    }

    pub fn server_addr(&self) -> SocketAddr {
        self.config.server_addr
    }

    pub fn username(&self) -> &str {
        &self.config.username
    }

    pub fn config(&self) -> &TurnParameters {
        &self.config
    }

    pub fn realm_nonce(&self) -> (Option<&str>, Option<&str>) {
        (self.realm.as_deref(), self.nonce.as_deref())
    }

    pub fn state(&self) -> TurnClientState {
        self.state
    }

    pub fn relayed_addr(&self) -> Option<SocketAddr> {
        self.relayed_addr
    }

    pub fn mapped_addr(&self) -> Option<SocketAddr> {
        self.mapped_addr
    }

    pub fn expiry_at(&self) -> Option<Instant> {
        self.expiry_at
    }

    pub fn confirmed_channel_for_peer(&self, peer_addr: SocketAddr) -> Option<u16> {
        self.peer_channels
            .get(&peer_addr)
            .and_then(|c| c.confirmed.then_some(c.channel_number))
    }

    pub fn bound_channels(&self) -> impl Iterator<Item = (u16, SocketAddr)> + '_ {
        self.peer_channels
            .iter()
            .filter(|(_, c)| c.confirmed)
            .map(|(&peer, c)| (c.channel_number, peer))
    }

    fn new_tx_id(&self) -> TransactionId {
        if let Some(tag) = self.config.session_tag {
            let mut tail = [0u8; 8];
            random_fill(&mut tail);
            encode_tagged_transaction_id(tag, tail)
        } else {
            TransactionId::new_random()
        }
    }

    fn finish_request(&self, mut builder: MessageBuilder) -> TurnMessageResult<Bytes> {
        let mut signing = Signing::fingerprint();
        if let (Some(realm), Some(nonce)) = (&self.realm, &self.nonce)
            && !self.config.username.is_empty()
        {
            builder = builder
                .attr(&Username(self.config.username.clone()))?
                .attr(&Realm(realm.clone()))?
                .attr(&Nonce(nonce.clone()))?;
            signing = signing.with_long_term_integrity(
                &self.config.username,
                realm,
                &self.config.password,
            );
        }
        Ok(Bytes::from(builder.finish(signing)?.encode()?))
    }

    fn build_allocate_bytes(&self, tx_id: TransactionId) -> TurnMessageResult<Bytes> {
        self.finish_request(
            StunMessage::request(methods::ALLOCATE, tx_id)
                .attr(&RequestedTransport::new(self.config.requested_transport))?
                .attr(&Lifetime::new(self.config.requested_lifetime_secs))?,
        )
    }

    fn build_connect_bytes(
        &self,
        tx_id: TransactionId,
        peer_addr: SocketAddr,
    ) -> TurnMessageResult<Bytes> {
        self.finish_request(
            StunMessage::request(methods::CONNECT, tx_id).attr(&XorPeerAddress::new(peer_addr))?,
        )
    }

    /// Initiate an RFC 6062 `CONNECT` request on an active TCP relay allocation.
    pub fn start_connect(
        &mut self,
        now: Instant,
        peer_addr: SocketAddr,
    ) -> TurnMessageResult<Bytes> {
        self.state.require_allocation()?;
        let tx_id = self.new_tx_id();
        let bytes = self.build_connect_bytes(tx_id, peer_addr)?;
        let transmit = self.tx_pool.start_request(
            now,
            tx_id,
            self.config.server_addr,
            bytes,
            true,
            TurnTxTag::Connect {
                peer_addr,
                auth_retried: false,
            },
        );
        Ok(transmit.bytes)
    }

    fn build_refresh_bytes(
        &self,
        tx_id: TransactionId,
        lifetime_secs: u32,
    ) -> TurnMessageResult<Bytes> {
        self.finish_request(
            StunMessage::request(methods::REFRESH, tx_id).attr(&Lifetime::new(lifetime_secs))?,
        )
    }

    fn build_permission_bytes(
        &self,
        tx_id: TransactionId,
        peer_ip: IpAddr,
    ) -> TurnMessageResult<Bytes> {
        self.finish_request(
            StunMessage::request(methods::CREATE_PERMISSION, tx_id)
                .attr(&XorPeerAddress::new(SocketAddr::new(peer_ip, 0)))?,
        )
    }

    fn build_channel_bind_bytes(
        &self,
        tx_id: TransactionId,
        channel: u16,
        peer_addr: SocketAddr,
    ) -> TurnMessageResult<Bytes> {
        let ch = ChannelNumber::new(channel).ok_or_else(|| {
            StunMessageError::InvalidAttribute("invalid TURN channel number".into())
        })?;
        self.finish_request(
            StunMessage::request(methods::CHANNEL_BIND, tx_id)
                .attr(&ch)?
                .attr(&XorPeerAddress::new(peer_addr))?,
        )
    }

    /// Initiate TURN `ALLOCATE` transaction.
    pub fn start_allocate(&mut self, now: Instant) -> TurnMessageResult<Bytes> {
        // One engine owns one allocation generation. Starting over here
        // would mix a pending release and the next allocation's transactions.
        if self.state != TurnClientState::Idle {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "TURN allocation already started",
            )
            .into());
        }
        let tx_id = self.new_tx_id();
        let bytes = self.build_allocate_bytes(tx_id)?;
        self.state = TurnClientState::Allocating;
        let transmit = self.tx_pool.start_request(
            now,
            tx_id,
            self.config.server_addr,
            bytes,
            self.reliable_transport,
            TurnTxTag::Allocate {
                auth_retried: false,
            },
        );
        Ok(transmit.bytes)
    }

    /// Gracefully deallocate (`REFRESH` with `LIFETIME = 0`).
    pub fn start_deallocate(&mut self, now: Instant) -> TurnMessageResult<Option<Bytes>> {
        if !self.state.can_relay() {
            return Ok(None);
        }
        let tx_id = self.new_tx_id();
        let bytes = self.build_refresh_bytes(tx_id, 0)?;
        // A late ordinary REFRESH must never acknowledge a deletion. Retire all
        // maintenance work only after the final request has encoded successfully.
        self.tx_pool.clear();
        self.refresh_at = None;
        self.expiry_at = None;
        self.state = TurnClientState::Deallocating;
        let transmit = self.tx_pool.start_request(
            now,
            tx_id,
            self.config.server_addr,
            bytes,
            self.reliable_transport,
            TurnTxTag::Refresh {
                lifetime_secs: 0,
                auth_retried: false,
            },
        );
        Ok(Some(transmit.bytes))
    }

    /// Ensure an IP permission exists on the TURN server for `peer_ip`.
    pub fn ensure_permission(
        &mut self,
        now: Instant,
        peer_ip: IpAddr,
    ) -> TurnMessageResult<Option<Bytes>> {
        if !self.state.can_relay() {
            return Ok(None);
        }
        if let Some(&renew_at) = self.permitted_ips.get(&peer_ip)
            && now < renew_at
        {
            return Ok(None);
        }
        let tx_id = self.new_tx_id();
        let bytes = self.build_permission_bytes(tx_id, peer_ip)?;
        self.permitted_ips
            .insert(peer_ip, now + PERMISSION_RENEW_INTERVAL);
        let transmit = self.tx_pool.start_request(
            now,
            tx_id,
            self.config.server_addr,
            bytes,
            self.reliable_transport,
            TurnTxTag::CreatePermission {
                peer_ip,
                auth_retried: false,
            },
        );
        Ok(Some(transmit.bytes))
    }

    /// Ensure a `ChannelBind` (`0x4000..=0x4FFF`) is established for `peer_addr`.
    pub fn ensure_channel(
        &mut self,
        now: Instant,
        peer_addr: SocketAddr,
    ) -> TurnMessageResult<Option<Bytes>> {
        if !self.state.can_relay() {
            return Ok(None);
        }
        let channel = if let Some(existing) = self.peer_channels.get(&peer_addr) {
            if now < existing.renew_at {
                return Ok(None);
            }
            existing.channel_number
        } else {
            if self.next_channel_number > ChannelNumber::MAX {
                return self.ensure_permission(now, peer_addr.ip());
            }
            self.next_channel_number
        };

        let tx_id = self.new_tx_id();
        let bytes = self.build_channel_bind_bytes(tx_id, channel, peer_addr)?;
        if let Some(entry) = self.peer_channels.get_mut(&peer_addr) {
            entry.renew_at = now + CHANNEL_RENEW_INTERVAL;
        } else {
            self.next_channel_number += 1;
            self.peer_channels.insert(
                peer_addr,
                BoundPeerChannel {
                    channel_number: channel,
                    confirmed: false,
                    renew_at: now + CHANNEL_RENEW_INTERVAL,
                },
            );
            self.channel_to_peer.insert(channel, peer_addr);
        }
        self.permitted_ips
            .insert(peer_addr.ip(), now + PERMISSION_RENEW_INTERVAL);

        let transmit = self.tx_pool.start_request(
            now,
            tx_id,
            self.config.server_addr,
            bytes,
            self.reliable_transport,
            TurnTxTag::ChannelBind {
                channel,
                peer_addr,
                auth_retried: false,
            },
        );
        Ok(Some(transmit.bytes))
    }

    /// Wrap an application/ICE/DTLS/SRTP packet destined for `peer_addr` via the TURN server.
    ///
    /// Uses 4-byte `ChannelData` framing if the channel is already confirmed; otherwise initiates
    /// `ChannelBind` and sends the payload immediately via `SEND Indication`.
    pub fn send_to_peer(
        &mut self,
        now: Instant,
        peer_addr: SocketAddr,
        payload: &[u8],
    ) -> TurnMessageResult<Vec<Bytes>> {
        self.state.require_allocation()?;
        if payload.len() > usize::from(u16::MAX) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "TURN payload exceeds 65535 bytes",
            )
            .into());
        }
        if let Some(ch) = self.peer_channels.get(&peer_addr)
            && ch.confirmed
        {
            let cd = ChannelData::new(ch.channel_number, payload.to_vec());
            return Ok(vec![cd.encode()?]);
        }

        // Validate the indication before scheduling a bind or reserving a channel.
        let ind = StunMessage::indication(methods::SEND, self.new_tx_id())
            .attr(&XorPeerAddress::new(peer_addr))?
            .attr(&Data::new(payload.to_vec()))?
            .finish(Signing::default())?
            .encode()?;
        let mut out = Vec::new();
        if let Some(bind_pkt) = self.ensure_channel(now, peer_addr)? {
            out.push(bind_pkt);
        }
        out.push(Bytes::from(ind));
        Ok(out)
    }

    /// Process an inbound packet received from the TURN server.
    pub fn handle_packet(&mut self, now: Instant, src: SocketAddr, raw: &[u8]) -> TurnClientPoll {
        let mut poll = TurnClientPoll::default();
        if src != self.config.server_addr
            || matches!(
                self.state,
                TurnClientState::Closed | TurnClientState::Failed
            )
        {
            return poll;
        }
        let Some(&first) = raw.first() else {
            return poll;
        };

        if (TURN_CHANNEL_DATA_FIRST_BYTE_MIN..=TURN_CHANNEL_DATA_FIRST_BYTE_MAX).contains(&first) {
            if self.state != TurnClientState::Deallocating
                && let Ok(TurnMessage::ChannelData(cd)) = TurnMessage::decode(raw)
                && let Some(&peer_addr) = self.channel_to_peer.get(&cd.channel_number)
            {
                poll.events.push(TurnClientEvent::PeerData {
                    peer_addr,
                    data: cd.application_data,
                });
            }
            return poll;
        }

        let Ok(msg) = StunMessage::decode(raw) else {
            return poll;
        };

        if self.state == TurnClientState::Deallocating {
            if msg.message_method() != methods::REFRESH
                || !matches!(
                    self.tx_pool.get_tag(msg.transaction_id()),
                    Some(TurnTxTag::Refresh {
                        lifetime_secs: 0,
                        ..
                    })
                )
            {
                return poll;
            }
            // Verify an authenticated result before consuming the transaction.
            // A 401/438 challenge can be unsigned and is retried at most once.
            let challenge = msg.message_class() == MessageClass::ErrorResponse
                && matches!(msg.get_attr::<ErrorCode>(), Some(Ok(code)) if matches!(code.code, ERROR_CODE_UNAUTHENTICATED | ERROR_CODE_STALE_NONCE));
            if !challenge
                && !self.config.username.is_empty()
                && let Some(realm) = &self.realm
                && !StunMessage::verify_integrity(
                    raw,
                    &Signing::long_term_key(&self.config.username, realm, &self.config.password),
                )
            {
                return poll;
            }
        }

        if msg.message_class() == MessageClass::Indication && msg.message_method() == methods::DATA
        {
            let peer = msg.get_attr::<XorPeerAddress>().and_then(Result::ok);
            let data = msg.get_attr::<Data>().and_then(Result::ok);
            if let (Some(p), Some(d)) = (peer, data) {
                poll.events.push(TurnClientEvent::PeerData {
                    peer_addr: p.address(),
                    data: d.0,
                });
            }
            return poll;
        }
        if msg.message_class() == MessageClass::Indication
            && msg.message_method() == methods::CONNECTION_ATTEMPT
        {
            let cid = msg.get_attr::<ConnectionId>().and_then(Result::ok);
            let peer = msg.get_attr::<XorPeerAddress>().and_then(Result::ok);
            if let (Some(c), Some(p)) = (cid, peer) {
                poll.events.push(TurnClientEvent::ConnectionAttempt {
                    connection_id: c.value(),
                    peer_addr: p.address(),
                });
            }
            return poll;
        }

        let Some(done) = self.tx_pool.on_response(now, src, msg) else {
            return poll;
        };

        let operation = done.tag.operation();
        let connect_peer = match done.tag {
            TurnTxTag::Connect { peer_addr, .. } => Some(peer_addr),
            _ => None,
        };
        let perm_ip = match done.tag {
            TurnTxTag::CreatePermission { peer_ip, .. } => Some(peer_ip),
            _ => None,
        };
        let result = match done.response.message_class() {
            MessageClass::SuccessResponse => {
                self.on_success_response(now, done.response, done.rtt, done.tag, &mut poll)
            }
            MessageClass::ErrorResponse => {
                self.on_error_response(now, done.response, done.tag, &mut poll)
            }
            _ => Ok(()),
        };
        if let Err(error) = result {
            if matches!(
                operation,
                TurnOperation::Allocate | TurnOperation::Deallocate
            ) {
                self.state = TurnClientState::Failed;
            }
            poll.events.push(match (connect_peer, perm_ip) {
                (Some(peer_addr), _) => TurnClientEvent::ConnectFailed { peer_addr, error },
                (_, Some(peer_ip)) => TurnClientEvent::PermissionFailed { peer_ip, error },
                _ => TurnClientEvent::Failed { error },
            });
        }

        poll
    }

    fn on_success_response(
        &mut self,
        now: Instant,
        resp: StunMessage,
        rtt: Option<Duration>,
        tag: TurnTxTag,
        poll: &mut TurnClientPoll,
    ) -> TurnResult<()> {
        let operation = tag.operation();
        match tag {
            TurnTxTag::Allocate { .. } => {
                let relayed = attribute::<XorRelayedAddress>(&resp, operation)?.ok_or(
                    TurnFailure::MissingAttribute {
                        operation,
                        attribute: "XOR-RELAYED-ADDRESS",
                    },
                )?;
                let mapped = attribute::<XorMappedAddress>(&resp, operation)?.map(|a| a.0);
                let lifetime_secs = attribute::<Lifetime>(&resp, operation)?
                    .map(|l| l.lifetime())
                    .unwrap_or(self.config.requested_lifetime_secs);
                let lifetime = Duration::from_secs(lifetime_secs as u64);
                let refresh_delay = lifetime.mul_f64(0.8);

                self.relayed_addr = Some(relayed.address());
                self.mapped_addr = mapped;
                self.expiry_at = Some(now + lifetime);
                self.refresh_at = Some(now + refresh_delay);
                self.state = TurnClientState::Active;

                poll.events.push(TurnClientEvent::Allocated {
                    relayed_addr: relayed.address(),
                    mapped_addr: mapped,
                    lifetime,
                    rtt,
                });
            }
            TurnTxTag::Refresh {
                lifetime_secs: 0, ..
            } => {
                let seconds = attribute::<Lifetime>(&resp, operation)?
                    .ok_or(TurnFailure::MissingAttribute {
                        operation,
                        attribute: "LIFETIME",
                    })?
                    .lifetime();
                if seconds != 0 {
                    return Err(TurnFailure::ReleaseLifetime { seconds });
                }
                self.state = TurnClientState::Closed;
                poll.events
                    .push(TurnClientEvent::Deallocated(TurnRelease::Confirmed));
            }
            TurnTxTag::Refresh { lifetime_secs, .. } => {
                let actual_secs = attribute::<Lifetime>(&resp, operation)?
                    .map(|l| l.lifetime())
                    .unwrap_or(lifetime_secs);
                if actual_secs == 0 {
                    self.state = TurnClientState::Closed;
                    self.expiry_at = None;
                    self.refresh_at = None;
                    poll.events.push(TurnClientEvent::Closed);
                } else {
                    let lifetime = Duration::from_secs(actual_secs as u64);
                    self.state = TurnClientState::Active;
                    self.expiry_at = Some(now + lifetime);
                    self.refresh_at = Some(now + lifetime.mul_f64(0.8));
                    poll.events
                        .push(TurnClientEvent::Refreshed { lifetime, rtt });
                }
            }
            TurnTxTag::CreatePermission { peer_ip, .. } => {
                poll.events
                    .push(TurnClientEvent::PermissionCreated { peer_ip });
            }
            TurnTxTag::ChannelBind {
                channel, peer_addr, ..
            } => {
                if let Some(entry) = self.peer_channels.get_mut(&peer_addr) {
                    entry.confirmed = true;
                }
                poll.events.push(TurnClientEvent::ChannelBound {
                    channel_number: channel,
                    peer_addr,
                });
            }
            TurnTxTag::Connect { peer_addr, .. } => {
                let cid = attribute::<ConnectionId>(&resp, operation)?.ok_or(
                    TurnFailure::MissingAttribute {
                        operation,
                        attribute: "CONNECTION-ID",
                    },
                )?;
                poll.events.push(TurnClientEvent::Connected {
                    connection_id: cid.value(),
                    peer_addr,
                    rtt,
                });
            }
        }
        Ok(())
    }

    fn on_error_response(
        &mut self,
        now: Instant,
        resp: StunMessage,
        tag: TurnTxTag,
        poll: &mut TurnClientPoll,
    ) -> TurnResult<()> {
        let operation = tag.operation();
        let status = attribute::<ErrorCode>(&resp, operation)?
            .ok_or(TurnFailure::MissingAttribute {
                operation,
                attribute: "ERROR-CODE",
            })?
            .code;

        // RFC 8656 §8.3: if the response to the original delete was lost,
        // the retransmission can legitimately find no allocation.
        if status == ALLOCATION_MISMATCH && operation == TurnOperation::Deallocate {
            self.state = TurnClientState::Closed;
            poll.events
                .push(TurnClientEvent::Deallocated(TurnRelease::AlreadyAbsent));
            return Ok(());
        }
        if matches!(status, ERROR_CODE_UNAUTHENTICATED | ERROR_CODE_STALE_NONCE)
            && !self.config.username.is_empty()
            && let (Some(realm), Some(nonce)) = (
                attribute::<Realm>(&resp, operation)?,
                attribute::<Nonce>(&resp, operation)?,
            )
        {
            let previous_realm = self.realm.replace(realm.0);
            let previous_nonce = self.nonce.replace(nonce.0);
            let retry = self.retry_with_updated_auth(now, &tag);
            if let Ok(Some(retry)) = retry {
                poll.transmits.push(retry.bytes);
                return Ok(());
            }
            // Restore the prior challenge both on exhaustion and on a failed encode.
            self.realm = previous_realm;
            self.nonce = previous_nonce;
            retry.ctx(TurnFailure::Encoding, |error| {
                frame!("turn.auth_retry", method = operation.label(), status)
                    .with_reason(error.diagnostic())
            })?;
        }
        Err(TurnFailure::Rejected { operation, status })
    }

    fn retry_with_updated_auth(
        &mut self,
        now: Instant,
        tag: &TurnTxTag,
    ) -> TurnMessageResult<Option<StunTransmit>> {
        let tx_id = self.new_tx_id();
        let (bytes, next_tag) = match *tag {
            TurnTxTag::Allocate {
                auth_retried: false,
            } => (
                self.build_allocate_bytes(tx_id)?,
                TurnTxTag::Allocate { auth_retried: true },
            ),
            TurnTxTag::Refresh {
                lifetime_secs,
                auth_retried: false,
            } => (
                self.build_refresh_bytes(tx_id, lifetime_secs)?,
                TurnTxTag::Refresh {
                    lifetime_secs,
                    auth_retried: true,
                },
            ),
            TurnTxTag::CreatePermission {
                peer_ip,
                auth_retried: false,
            } => (
                self.build_permission_bytes(tx_id, peer_ip)?,
                TurnTxTag::CreatePermission {
                    peer_ip,
                    auth_retried: true,
                },
            ),
            TurnTxTag::ChannelBind {
                channel,
                peer_addr,
                auth_retried: false,
            } => (
                self.build_channel_bind_bytes(tx_id, channel, peer_addr)?,
                TurnTxTag::ChannelBind {
                    channel,
                    peer_addr,
                    auth_retried: true,
                },
            ),
            TurnTxTag::Connect {
                peer_addr,
                auth_retried: false,
            } => (
                self.build_connect_bytes(tx_id, peer_addr)?,
                TurnTxTag::Connect {
                    peer_addr,
                    auth_retried: true,
                },
            ),
            _ => return Ok(None),
        };

        Ok(Some(self.tx_pool.start_request(
            now,
            tx_id,
            self.config.server_addr,
            bytes,
            self.reliable_transport,
            next_tag,
        )))
    }

    /// Earliest timer deadline across STUN retransmits, allocation refresh, and channel renewals.
    pub fn next_timeout(&self) -> Option<Instant> {
        let mut earliest = self.tx_pool.next_timeout();
        let mut consider = |opt: Option<Instant>| {
            if let Some(t) = opt {
                earliest = Some(earliest.map_or(t, |cur| cur.min(t)));
            }
        };
        if self.state.can_relay() {
            consider(self.refresh_at);
            consider(self.expiry_at);
            for ch in self.peer_channels.values() {
                consider(Some(ch.renew_at));
            }
        }
        earliest
    }

    /// Advance client timers to `now`.
    pub fn handle_timeout(&mut self, now: Instant) -> TurnClientPoll {
        let mut poll = TurnClientPoll::default();

        for ev in self.tx_pool.handle_timeout(now) {
            match ev {
                StunTxTimeoutEvent::Retransmit(transmit) => {
                    poll.transmits.push(transmit.bytes);
                }
                StunTxTimeoutEvent::TimedOut { tag, .. } => {
                    let error = TurnFailure::Timeout {
                        operation: tag.operation(),
                    };
                    match tag {
                        TurnTxTag::Refresh {
                            lifetime_secs: 0, ..
                        } => {
                            self.state = TurnClientState::Failed;
                            poll.events.push(TurnClientEvent::Failed {
                                error: TurnFailure::ReleaseUnconfirmed,
                            });
                        }
                        TurnTxTag::Allocate { .. } => {
                            self.state = TurnClientState::Failed;
                            poll.events.push(TurnClientEvent::Failed { error });
                        }
                        TurnTxTag::Connect { peer_addr, .. } => {
                            poll.events
                                .push(TurnClientEvent::ConnectFailed { peer_addr, error });
                        }
                        TurnTxTag::CreatePermission { peer_ip, .. } => {
                            poll.events
                                .push(TurnClientEvent::PermissionFailed { peer_ip, error });
                        }
                        _ => poll.events.push(TurnClientEvent::Failed { error }),
                    }
                }
            }
        }

        if let Some(exp) = self.expiry_at
            && now >= exp
        {
            self.state = TurnClientState::Closed;
            self.expiry_at = None;
            self.refresh_at = None;
            poll.events.push(TurnClientEvent::Closed);
            return poll;
        }

        if self.state == TurnClientState::Active
            && let Some(ref_at) = self.refresh_at
            && now >= ref_at
        {
            self.state = TurnClientState::Refreshing;
            self.refresh_at = None;
            let tx_id = self.new_tx_id();
            let secs = self.config.requested_lifetime_secs;
            let bytes = match self
                .build_refresh_bytes(tx_id, secs)
                .ctx(TurnFailure::Encoding, |error| {
                    frame!("turn.refresh", lifetime_s = secs).with_reason(error.diagnostic())
                }) {
                Ok(bytes) => bytes,
                Err(error) => {
                    self.state = TurnClientState::Failed;
                    poll.events.push(TurnClientEvent::Failed { error });
                    return poll;
                }
            };
            let transmit = self.tx_pool.start_request(
                now,
                tx_id,
                self.config.server_addr,
                bytes,
                self.reliable_transport,
                TurnTxTag::Refresh {
                    lifetime_secs: secs,
                    auth_retried: false,
                },
            );
            poll.transmits.push(transmit.bytes);
        }

        if self.state.can_relay() {
            let due_peers: Vec<SocketAddr> = self
                .peer_channels
                .iter()
                .filter(|(_, ch)| now >= ch.renew_at)
                .map(|(&peer, _)| peer)
                .collect();
            for peer in due_peers {
                match self
                    .ensure_channel(now, peer)
                    .ctx(TurnFailure::Encoding, |error| {
                        frame!("turn.channel_renew", ipv6 = peer.is_ipv6())
                            .with_reason(error.diagnostic())
                    }) {
                    Ok(Some(pkt)) => poll.transmits.push(pkt),
                    Ok(None) => {}
                    Err(error) => {
                        self.state = TurnClientState::Failed;
                        poll.events.push(TurnClientEvent::Failed { error });
                        return poll;
                    }
                }
            }
        }

        poll
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active_client() -> TurnClientEngine {
        let server = "127.0.0.1:3478".parse().unwrap();
        let mut client =
            TurnClientEngine::new(TurnParameters::new(server, "alice", "secret"), false);
        client.state = TurnClientState::Active;
        client.realm = Some("yams.turn".into());
        client.nonce = Some("nonce".into());
        client
    }

    fn response(builder: MessageBuilder) -> Vec<u8> {
        builder
            .finish(Signing::fingerprint().with_long_term_integrity("alice", "yams.turn", "secret"))
            .unwrap()
            .encode()
            .unwrap()
            .to_vec()
    }

    #[test]
    fn late_renewal_expiry_and_duplicate_delete_do_not_acknowledge_release() {
        let mut client = active_client();
        let server = client.server_addr();
        let now = Instant::now();
        client.refresh_at = Some(now);
        client.expiry_at = Some(now + Duration::from_millis(2));
        let renew = StunMessage::decode(&client.handle_timeout(now).transmits[0]).unwrap();
        let positive = response(
            StunMessage::success_response(&renew)
                .attr(&Lifetime::new(600))
                .unwrap(),
        );
        let delete = StunMessage::decode(&client.start_deallocate(now).unwrap().unwrap()).unwrap();
        assert!(client.start_deallocate(now).unwrap().is_none());
        assert_eq!(client.state(), TurnClientState::Deallocating);
        assert!(
            client
                .handle_packet(now, server, &positive)
                .events
                .is_empty()
        );
        assert!(
            client
                .handle_timeout(now + Duration::from_millis(3))
                .events
                .is_empty()
        );
        let reply = || {
            StunMessage::success_response(&delete)
                .attr(&Lifetime::new(0))
                .unwrap()
        };
        let unsigned = reply()
            .finish(Signing::fingerprint())
            .unwrap()
            .encode()
            .unwrap();
        assert!(
            client
                .handle_packet(now, server, &unsigned)
                .events
                .is_empty()
        );
        let valid = response(reply());
        assert!(
            client
                .handle_packet(now, "127.0.0.1:4567".parse().unwrap(), &valid)
                .events
                .is_empty()
        );
        let result = client.handle_packet(now, server, &valid);
        assert!(matches!(
            result.events.as_slice(),
            [TurnClientEvent::Deallocated(TurnRelease::Confirmed)]
        ));
        assert!(client.handle_packet(now, server, &valid).events.is_empty());
        assert_eq!(client.state(), TurnClientState::Closed);
        assert_eq!(client.next_timeout(), None);
    }

    #[test]
    fn deleting_an_allocation_fences_both_relay_data_and_new_transactions() {
        let now = Instant::now();
        let peer: SocketAddr = "198.51.100.99:9000".parse().unwrap();
        let mut client = active_client();
        client.ensure_channel(now, peer).unwrap().unwrap();
        client.peer_channels.get_mut(&peer).unwrap().confirmed = true;
        let request = StunMessage::decode(&client.start_deallocate(now).unwrap().unwrap()).unwrap();
        let deadline = client.next_timeout();
        let fresh: SocketAddr = "198.51.100.100:9001".parse().unwrap();
        for target in [peer, fresh] {
            assert!(client.send_to_peer(now, target, b"after release").is_err());
            assert!(client.start_connect(now, target).is_err());
            assert!(client.ensure_channel(now, target).unwrap().is_none());
            assert!(
                client
                    .ensure_permission(now, target.ip())
                    .unwrap()
                    .is_none()
            );
        }
        assert!(client.start_allocate(now).is_err());
        assert_eq!(client.next_timeout(), deadline);
        let ack = response(
            StunMessage::success_response(&request)
                .attr(&Lifetime::new(0))
                .unwrap(),
        );
        let events = client.handle_packet(now, client.server_addr(), &ack).events;
        assert!(matches!(
            events.as_slice(),
            [TurnClientEvent::Deallocated(TurnRelease::Confirmed)]
        ));
        assert!(client.next_timeout().is_none());
        assert!(client.send_to_peer(now, peer, b"closed").is_err());
    }

    #[test]
    fn delete_requires_an_explicit_zero_lifetime() {
        let now = Instant::now();
        for lifetime in [None, Some(60)] {
            let mut client = active_client();
            let req = StunMessage::decode(&client.start_deallocate(now).unwrap().unwrap()).unwrap();
            let mut reply = StunMessage::success_response(&req);
            if let Some(seconds) = lifetime {
                reply = reply.attr(&Lifetime::new(seconds)).unwrap();
            }
            let poll = client.handle_packet(now, client.server_addr(), &response(reply));
            assert!(matches!(
                poll.events.as_slice(),
                [TurnClientEvent::Failed {
                    error: TurnFailure::MissingAttribute { .. }
                        | TurnFailure::ReleaseLifetime { .. }
                }]
            ));
            assert_eq!(client.state(), TurnClientState::Failed);
        }
    }

    #[test]
    fn only_a_delete_accepts_allocation_mismatch_after_lost_reply() {
        let now = Instant::now();
        for delete in [true, false] {
            let mut client = active_client();
            let bytes = if delete {
                client.start_deallocate(now).unwrap().unwrap()
            } else {
                client.refresh_at = Some(now);
                client.handle_timeout(now).transmits.remove(0)
            };
            let req = StunMessage::decode(&bytes).unwrap();
            let retry = client.next_timeout().unwrap();
            assert_eq!(client.handle_timeout(retry).transmits, [bytes]);
            let reply = response(
                StunMessage::error_response(&req)
                    .attr(&ErrorCode::new(ALLOCATION_MISMATCH))
                    .unwrap(),
            );
            let poll = client.handle_packet(retry, client.server_addr(), &reply);
            if delete {
                assert!(matches!(
                    poll.events.as_slice(),
                    [TurnClientEvent::Deallocated(TurnRelease::AlreadyAbsent)]
                ));
            } else {
                assert!(matches!(
                    poll.events.as_slice(),
                    [TurnClientEvent::Failed {
                        error: TurnFailure::Rejected {
                            operation: TurnOperation::Refresh,
                            status: ALLOCATION_MISMATCH
                        }
                    }]
                ));
            }
        }
    }

    #[test]
    fn delete_nonce_retry_is_bounded_and_silence_is_unconfirmed() {
        let now = Instant::now();
        for second_challenge in [true, false] {
            let mut client = active_client();
            let challenge = |bytes: &[u8]| {
                let req = StunMessage::decode(bytes).unwrap();
                response(
                    StunMessage::error_response(&req)
                        .attr(&ErrorCode::new(ERROR_CODE_STALE_NONCE))
                        .unwrap()
                        .attr(&Realm("yams.turn".into()))
                        .unwrap()
                        .attr(&Nonce("new".into()))
                        .unwrap(),
                )
            };
            let first = client.start_deallocate(now).unwrap().unwrap();
            let retried = client.handle_packet(now, client.server_addr(), &challenge(&first));
            assert_eq!(retried.transmits.len(), 1);
            if second_challenge {
                let poll = client.handle_packet(
                    now,
                    client.server_addr(),
                    &challenge(&retried.transmits[0]),
                );
                assert!(poll.transmits.is_empty());
                assert!(matches!(
                    poll.events.as_slice(),
                    [TurnClientEvent::Failed {
                        error: TurnFailure::Rejected {
                            status: ERROR_CODE_STALE_NONCE,
                            ..
                        }
                    }]
                ));
            } else {
                for _ in 1..client.config.tx_config.max_transmissions {
                    let poll = client.handle_timeout(client.next_timeout().unwrap());
                    assert_eq!(poll.transmits, retried.transmits);
                }
                let poll = client.handle_timeout(client.next_timeout().unwrap());
                assert!(matches!(
                    poll.events.as_slice(),
                    [TurnClientEvent::Failed {
                        error: TurnFailure::ReleaseUnconfirmed
                    }]
                ));
            }
            assert_eq!(client.next_timeout(), None);
        }
    }

    #[test]
    fn rejected_missing_and_expired_transactions_have_distinct_public_reasons() {
        let server = "127.0.0.1:3478".parse().unwrap();
        let now = Instant::now();
        for (code, expected) in [
            (Some(403), "turn.rejected"),
            (None, "turn.missing_attribute"),
        ] {
            let config = TurnParameters::new(server, "PRIVATE_USER", "PRIVATE_PASSWORD");
            assert!(!format!("{config:?}").contains("PRIVATE_"));
            let mut engine = TurnClientEngine::new(config, false);
            let request = StunMessage::decode(&engine.start_allocate(now).unwrap()).unwrap();
            let builder = match code {
                Some(code) => StunMessage::error_response(&request)
                    .attr(&ErrorCode::with_reason(code, "PRIVATE_REASON"))
                    .unwrap(),
                None => StunMessage::success_response(&request),
            };
            let raw = builder
                .finish(Signing::fingerprint())
                .unwrap()
                .encode()
                .unwrap();
            let poll = engine.handle_packet(now, server, &raw);
            let [TurnClientEvent::Failed { error }] = poll.events.as_slice() else {
                panic!("expected failure")
            };
            let reason = error.diagnostic().unwrap();
            assert_eq!(reason.code(), expected);
            assert!(!format!("{engine:?} {error:?} {reason:?}").contains("PRIVATE_"));
            assert_eq!(engine.state(), TurnClientState::Failed);
        }

        let mut cfg = TurnParameters::new(server, "", "");
        cfg.tx_config.max_transmissions = 1;
        let mut engine = TurnClientEngine::new(cfg, false);
        engine.start_allocate(now).unwrap();
        let poll = engine.handle_timeout(engine.next_timeout().unwrap());
        assert!(matches!(
            poll.events.as_slice(),
            [TurnClientEvent::Failed {
                error: TurnFailure::Timeout {
                    operation: TurnOperation::Allocate
                }
            }]
        ));
    }

    #[test]
    fn oversized_challenge_does_not_install_credentials_or_start_a_retry() {
        let now = Instant::now();
        let server = "203.0.113.1:3478".parse().unwrap();
        let mut client =
            TurnClientEngine::new(TurnParameters::new(server, "alice", "secret"), false);
        let request = StunMessage::decode(&client.start_allocate(now).unwrap()).unwrap();
        let challenge = StunMessage::error_response(&request)
            .attr(&ErrorCode::new(ERROR_CODE_UNAUTHENTICATED))
            .unwrap()
            .attr(&Realm("x".repeat(65480)))
            .unwrap()
            .attr(&Nonce("nonce".into()))
            .unwrap()
            .finish(Signing::fingerprint())
            .unwrap()
            .encode()
            .unwrap();
        let poll = client.handle_packet(now, server, &challenge);
        assert!(poll.transmits.is_empty());
        let [TurnClientEvent::Failed { error }] = poll.events.as_slice() else {
            panic!("challenge must fail with the retry's actual cause");
        };
        assert!(matches!(error, TurnFailure::Encoding(_)));
        assert!(matches!(
            yams_diagnostics::find_source::<StunMessageError>(error),
            Some(StunMessageError::MessageTooLong)
        ));
        let report = yams_diagnostics::DiagnosticReport::capture(error);
        assert_eq!(report.code(), "stun.message_too_long");
        assert_eq!(report.frames()[0].operation(), "turn.auth_retry");
        assert!(report.to_string().contains("status=401"));
        assert_eq!(client.state(), TurnClientState::Failed);
        assert!(client.realm.is_none() && client.nonce.is_none());
        assert!(client.next_timeout().is_none());
    }

    #[test]
    fn rejected_indication_does_not_reserve_a_channel() {
        let server = "203.0.113.1:3478".parse().unwrap();
        let peer = "198.51.100.99:9000".parse().unwrap();
        let mut client =
            TurnClientEngine::new(TurnParameters::new(server, "alice", "secret"), false);
        client.state = TurnClientState::Active;
        for size in [65528, 65536] {
            assert!(
                client
                    .send_to_peer(Instant::now(), peer, &vec![0; size])
                    .is_err()
            );
        }
        assert!(client.peer_channels.is_empty());
        assert!(client.permitted_ips.is_empty());
        assert!(client.next_timeout().is_none());
    }

    #[test]
    fn test_turn_client_401_challenge_allocate_channel_bind_and_relay_data() {
        let t0 = Instant::now();
        let server: SocketAddr = "203.0.113.1:3478".parse().unwrap();
        let relay: SocketAddr = "203.0.113.1:51000".parse().unwrap();
        let mapped: SocketAddr = "198.51.100.5:40000".parse().unwrap();
        let peer: SocketAddr = "198.51.100.99:9000".parse().unwrap();

        let mut client =
            TurnClientEngine::new(TurnParameters::new(server, "alice", "secret"), false);

        let alloc1 = client.start_allocate(t0).unwrap();
        let msg1 = StunMessage::decode(&alloc1).unwrap();
        assert!(!msg1.has_authentication());

        let challenge = StunMessage::error_response(&msg1)
            .attr(&ErrorCode::new(ERROR_CODE_UNAUTHENTICATED))
            .unwrap()
            .attr(&Realm("yams.turn".into()))
            .unwrap()
            .attr(&Nonce("nonce-1".into()))
            .unwrap()
            .finish(Signing::fingerprint())
            .unwrap()
            .encode()
            .unwrap();

        let poll1 = client.handle_packet(t0 + Duration::from_millis(10), server, &challenge);
        assert_eq!(poll1.transmits.len(), 1);
        let msg2 = StunMessage::decode(&poll1.transmits[0]).unwrap();
        let key = utils::crypto::hash::md5_hash(b"alice:yams.turn:secret");
        assert!(StunMessage::verify_integrity(&poll1.transmits[0], &key));

        let alloc_ok = StunMessage::success_response(&msg2)
            .attr(&XorRelayedAddress::new(relay))
            .unwrap()
            .attr(&XorMappedAddress(mapped))
            .unwrap()
            .attr(&Lifetime::new(600))
            .unwrap()
            .finish(Signing::fingerprint().with_integrity_key(&key))
            .unwrap()
            .encode()
            .unwrap();

        let poll2 = client.handle_packet(t0 + Duration::from_millis(25), server, &alloc_ok);
        assert_eq!(client.state(), TurnClientState::Active);
        assert_eq!(client.relayed_addr(), Some(relay));
        assert!(matches!(
            poll2.events.as_slice(),
            [TurnClientEvent::Allocated { rtt: Some(_), .. }]
        ));

        let pkts = client
            .send_to_peer(t0 + Duration::from_millis(30), peer, b"hello")
            .unwrap();
        assert_eq!(pkts.len(), 2);
        let ch_req = StunMessage::decode(&pkts[0]).unwrap();
        assert_eq!(ch_req.message_method(), methods::CHANNEL_BIND);

        let ch_ok = StunMessage::success_response(&ch_req)
            .finish(Signing::fingerprint().with_integrity_key(&key))
            .unwrap()
            .encode()
            .unwrap();
        client.handle_packet(t0 + Duration::from_millis(40), server, &ch_ok);

        let cd_pkts = client
            .send_to_peer(t0 + Duration::from_millis(45), peer, b"world")
            .unwrap();
        assert_eq!(cd_pkts.len(), 1);
        assert_eq!(&cd_pkts[0][..4], &[0x40, 0x00, 0x00, 0x05]);

        let poll_rx = client.handle_packet(t0 + Duration::from_millis(50), server, &cd_pkts[0]);
        assert!(matches!(
            poll_rx.events.as_slice(),
            [TurnClientEvent::PeerData { peer_addr, data }] if *peer_addr == peer && data == b"world"
        ));
    }
}
