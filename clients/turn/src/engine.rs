//! Sans-I/O RFC 8656 TURN Client Engine (`TurnClientEngine`).
//!
//! Drives `ALLOCATE` (including `401` / `438` long-term credential challenge-response),
//! automatic 80%-lifetime `REFRESH`, per-peer `CREATE-PERMISSION` & `CHANNEL-BIND`
//! (`0x4000..=0x4FFF`), and `ChannelData` / `SEND` / `DATA` relay framing.
//! Designed to be embedded directly inside `IceAgent` (`IceMode::Full`) or driven standalone
//! via [`crate::session::TurnClientSession`].

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use tokio_util::bytes::Bytes;

use iana_formats::protocol_numbers::{ProtocolNumberStatic, UDP};
use stun_formats::{
    attributes::rfc8489::{ErrorCode, Nonce, Realm, Username, XorMappedAddress},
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
    attributes::rfc8656::{
        ChannelNumber, Data, Lifetime, RequestedTransport, XorPeerAddress, XorRelayedAddress,
    },
    channel_data::{
        ChannelData, TURN_CHANNEL_DATA_FIRST_BYTE_MAX, TURN_CHANNEL_DATA_FIRST_BYTE_MIN,
    },
    errors::TurnMessageResult,
    message::Message as TurnMessage,
    methods,
};
use utils::random::random_fill;

const CHANNEL_RENEW_INTERVAL: Duration = Duration::from_secs(240);
const PERMISSION_RENEW_INTERVAL: Duration = Duration::from_secs(240);

#[derive(Debug, Clone)]
pub struct TurnClientConfig {
    pub server_addr: SocketAddr,
    pub username: String,
    pub password: String,
    pub requested_lifetime_secs: u32,
    pub reliable_transport: bool,
    /// Optional 32-bit tag encoded into upper 4 bytes of outbound STUN `TransactionId`s.
    pub session_tag: Option<u32>,
    pub tx_config: StunTxConfig,
}

impl TurnClientConfig {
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
            reliable_transport: false,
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
}

#[derive(Debug, Clone)]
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
    Closed,
    Failed {
        reason: String,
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

#[derive(Debug)]
pub struct TurnClientEngine {
    config: TurnClientConfig,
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

impl TurnClientEngine {
    pub fn new(config: TurnClientConfig) -> Self {
        let tx_pool = StunTransactionPool::new(config.tx_config);
        Self {
            config,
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
                .attr(&RequestedTransport::new(UDP::PROTOCOL))?
                .attr(&Lifetime::new(self.config.requested_lifetime_secs))?,
        )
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
        let tx_id = self.new_tx_id();
        let bytes = self.build_allocate_bytes(tx_id)?;
        self.state = TurnClientState::Allocating;
        let transmit = self.tx_pool.start_request(
            now,
            tx_id,
            self.config.server_addr,
            bytes,
            self.config.reliable_transport,
            TurnTxTag::Allocate {
                auth_retried: false,
            },
        );
        Ok(transmit.bytes)
    }

    /// Gracefully deallocate (`REFRESH` with `LIFETIME = 0`).
    pub fn start_deallocate(&mut self, now: Instant) -> TurnMessageResult<Option<Bytes>> {
        if !matches!(
            self.state,
            TurnClientState::Active | TurnClientState::Refreshing
        ) {
            self.state = TurnClientState::Closed;
            return Ok(None);
        }
        let tx_id = self.new_tx_id();
        let bytes = self.build_refresh_bytes(tx_id, 0)?;
        self.state = TurnClientState::Deallocating;
        let transmit = self.tx_pool.start_request(
            now,
            tx_id,
            self.config.server_addr,
            bytes,
            self.config.reliable_transport,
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
        if self.state != TurnClientState::Active && self.state != TurnClientState::Refreshing {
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
            self.config.reliable_transport,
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
        if self.state != TurnClientState::Active && self.state != TurnClientState::Refreshing {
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
            self.config.reliable_transport,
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
        let Some(&first) = raw.first() else {
            return poll;
        };

        if (TURN_CHANNEL_DATA_FIRST_BYTE_MIN..=TURN_CHANNEL_DATA_FIRST_BYTE_MAX).contains(&first) {
            if let Ok(TurnMessage::ChannelData(cd)) = TurnMessage::decode(raw)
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

        let Some(done) = self.tx_pool.on_response(now, src, msg) else {
            return poll;
        };

        match done.response.message_class() {
            MessageClass::SuccessResponse => {
                self.on_success_response(now, done.response, done.rtt, done.tag, &mut poll);
            }
            MessageClass::ErrorResponse => {
                self.on_error_response(now, done.response, done.tag, &mut poll);
            }
            _ => {}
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
    ) {
        match tag {
            TurnTxTag::Allocate { .. } => {
                let Some(Ok(relayed)) = resp.get_attr::<XorRelayedAddress>() else {
                    self.state = TurnClientState::Failed;
                    poll.events.push(TurnClientEvent::Failed {
                        reason: "ALLOCATE response missing XOR-RELAYED-ADDRESS".into(),
                    });
                    return;
                };
                let mapped = resp
                    .get_attr::<XorMappedAddress>()
                    .and_then(Result::ok)
                    .map(|a| a.0);
                let lifetime_secs = resp
                    .get_attr::<Lifetime>()
                    .and_then(Result::ok)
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
            TurnTxTag::Refresh { lifetime_secs, .. } => {
                let actual_secs = resp
                    .get_attr::<Lifetime>()
                    .and_then(Result::ok)
                    .map(|l| l.lifetime())
                    .unwrap_or(lifetime_secs);
                if actual_secs == 0 || self.state == TurnClientState::Deallocating {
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
        }
    }

    fn on_error_response(
        &mut self,
        now: Instant,
        resp: StunMessage,
        tag: TurnTxTag,
        poll: &mut TurnClientPoll,
    ) {
        let code = resp
            .get_attr::<ErrorCode>()
            .and_then(Result::ok)
            .map(|e| e.code)
            .unwrap_or(0);

        if (code == ERROR_CODE_UNAUTHENTICATED || code == ERROR_CODE_STALE_NONCE)
            && !self.config.username.is_empty()
        {
            let new_realm = resp.get_attr::<Realm>().and_then(Result::ok).map(|r| r.0);
            let new_nonce = resp.get_attr::<Nonce>().and_then(Result::ok).map(|n| n.0);
            if let (Some(r), Some(n)) = (new_realm, new_nonce) {
                let previous_realm = self.realm.replace(r);
                let previous_nonce = self.nonce.replace(n);
                if let Some(retry) = self.retry_with_updated_auth(now, &tag) {
                    poll.transmits.push(retry.bytes);
                    return;
                }
                // Failed construction must not replace usable credentials.
                self.realm = previous_realm;
                self.nonce = previous_nonce;
            }
        }

        let reason = format!("TURN transaction {:?} failed with error {}", tag, code);
        if matches!(tag, TurnTxTag::Allocate { .. }) {
            self.state = TurnClientState::Failed;
        }
        poll.events.push(TurnClientEvent::Failed { reason });
    }

    fn retry_with_updated_auth(&mut self, now: Instant, tag: &TurnTxTag) -> Option<StunTransmit> {
        let tx_id = self.new_tx_id();
        let (bytes, next_tag) = match *tag {
            TurnTxTag::Allocate {
                auth_retried: false,
            } => (
                self.build_allocate_bytes(tx_id).ok()?,
                TurnTxTag::Allocate { auth_retried: true },
            ),
            TurnTxTag::Refresh {
                lifetime_secs,
                auth_retried: false,
            } => (
                self.build_refresh_bytes(tx_id, lifetime_secs).ok()?,
                TurnTxTag::Refresh {
                    lifetime_secs,
                    auth_retried: true,
                },
            ),
            TurnTxTag::CreatePermission {
                peer_ip,
                auth_retried: false,
            } => (
                self.build_permission_bytes(tx_id, peer_ip).ok()?,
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
                self.build_channel_bind_bytes(tx_id, channel, peer_addr)
                    .ok()?,
                TurnTxTag::ChannelBind {
                    channel,
                    peer_addr,
                    auth_retried: true,
                },
            ),
            _ => return None,
        };

        Some(self.tx_pool.start_request(
            now,
            tx_id,
            self.config.server_addr,
            bytes,
            self.config.reliable_transport,
            next_tag,
        ))
    }

    /// Earliest timer deadline across STUN retransmits, allocation refresh, and channel renewals.
    pub fn next_timeout(&self) -> Option<Instant> {
        let mut earliest = self.tx_pool.next_timeout();
        let mut consider = |opt: Option<Instant>| {
            if let Some(t) = opt {
                earliest = Some(earliest.map_or(t, |cur| cur.min(t)));
            }
        };
        if matches!(
            self.state,
            TurnClientState::Active | TurnClientState::Refreshing
        ) {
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
                    if matches!(tag, TurnTxTag::Allocate { .. }) {
                        self.state = TurnClientState::Failed;
                    }
                    poll.events.push(TurnClientEvent::Failed {
                        reason: format!("TURN transaction timed out: {:?}", tag),
                    });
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
            let Ok(bytes) = self.build_refresh_bytes(tx_id, secs) else {
                self.state = TurnClientState::Failed;
                poll.events.push(TurnClientEvent::Failed {
                    reason: "could not encode TURN refresh".into(),
                });
                return poll;
            };
            let transmit = self.tx_pool.start_request(
                now,
                tx_id,
                self.config.server_addr,
                bytes,
                self.config.reliable_transport,
                TurnTxTag::Refresh {
                    lifetime_secs: secs,
                    auth_retried: false,
                },
            );
            poll.transmits.push(transmit.bytes);
        }

        if matches!(
            self.state,
            TurnClientState::Active | TurnClientState::Refreshing
        ) {
            let due_peers: Vec<SocketAddr> = self
                .peer_channels
                .iter()
                .filter(|(_, ch)| now >= ch.renew_at)
                .map(|(&peer, _)| peer)
                .collect();
            for peer in due_peers {
                match self.ensure_channel(now, peer) {
                    Ok(Some(pkt)) => poll.transmits.push(pkt),
                    Ok(None) => {}
                    Err(_) => {
                        self.state = TurnClientState::Failed;
                        poll.events.push(TurnClientEvent::Failed {
                            reason: "could not encode TURN channel renewal".into(),
                        });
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

    #[test]
    fn oversized_challenge_does_not_install_credentials_or_start_a_retry() {
        let now = Instant::now();
        let server = "203.0.113.1:3478".parse().unwrap();
        let mut client = TurnClientEngine::new(TurnClientConfig::new(server, "alice", "secret"));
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
        assert!(matches!(
            poll.events.as_slice(),
            [TurnClientEvent::Failed { .. }]
        ));
        assert_eq!(client.state(), TurnClientState::Failed);
        assert!(client.realm.is_none() && client.nonce.is_none());
        assert!(client.next_timeout().is_none());
    }

    #[test]
    fn rejected_indication_does_not_reserve_a_channel() {
        let server = "203.0.113.1:3478".parse().unwrap();
        let peer = "198.51.100.99:9000".parse().unwrap();
        let mut client = TurnClientEngine::new(TurnClientConfig::new(server, "alice", "secret"));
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

        let mut client = TurnClientEngine::new(TurnClientConfig::new(server, "alice", "secret"));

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
