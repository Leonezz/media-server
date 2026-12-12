//! Unified Sans-I/O `IceAgent` supporting both `IceMode::Lite` and `IceMode::Full`
//! (RFC 8445, RFC 8489, RFC 7675 Consent Freshness, RFC 8838 Trickle ICE, RFC 6544 ICE-TCP, and TURN Relay).

use std::{
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use rand::Rng;
use serde::{Deserialize, Serialize};
use stun_formats::{
    attributes::{
        StunAttributeExt,
        rfc8445::{IceControlled, IceControlling, Priority, UseCandidate},
        rfc8489::{ErrorCode, Username, XorMappedAddress},
    },
    builder::MessageBuilder,
    error_codes::ERROR_CODE_ROLE_CONFLICT,
    header::{MessageClass, TransactionId},
    message::Message as StunMessage,
    methods::StunMethod,
};
use stun_proto::{
    tx_pool::{
        StunTransactionPool, StunTxConfig, StunTxTimeoutEvent, encode_tagged_transaction_id,
    },
    validation::{
        StunDiscardReason, StunErrorKind, StunIntegrityParams, StunValidationError,
        validate_stun_request,
    },
};
use tokio_util::bytes::Bytes;
use turn_client::engine::{TurnClientConfig, TurnClientEngine, TurnClientEvent};
use utils::random::random_fill;
use webrtc_formats::sdp_extension::rfc8445::{
    Candidate, CandidateTcpType, CandidateType, TYPE_PREF_PRFLX, compute_candidate_priority,
    compute_local_preference,
};

use crate::{
    demux::{DemuxKind, demux_packet},
    ice::checklist::{Checklist, ChecklistSnapshot, LocalIceCandidate, PairState},
    transport::TransportId,
    types::{IceMode, IceServerConfig},
};

const ICE_KNOWN_REQUIRED_ATTRS: &[u16] = &[Priority::ATTR_TYPE, UseCandidate::ATTR_TYPE];
const TA_PACING_INTERVAL: Duration = Duration::from_millis(50);
const OUTBOUND_CONSENT_INTERVAL: Duration = Duration::from_secs(5);
const ICE_RESTART_GRACE_WINDOW: Duration = Duration::from_secs(10);

/// Generate a random alphanumeric ICE credential string (`ufrag` or `pwd`).
pub fn random_ice_token(len: usize) -> String {
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::rng();
    (0..len)
        .map(|_| CHARSET[rng.random_range(0..CHARSET.len())] as char)
        .collect()
}

/// Extract the `<local_ufrag>` prefix from an incoming STUN `USERNAME` attribute (`<local>:<remote>`).
pub fn extract_local_ufrag(raw_stun: &[u8]) -> Option<String> {
    let msg = StunMessage::decode(raw_stun).ok()?;
    if msg.message_class() != MessageClass::Request {
        return None;
    }
    let username = msg.get_attr::<Username>()?.ok()?;
    let local = username.0.split(':').next()?;
    if local.is_empty() {
        None
    } else {
        Some(local.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IceRole {
    Controlling,
    Controlled,
}

impl IceRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Controlling => "controlling",
            Self::Controlled => "controlled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IceState {
    New,
    Checking,
    Connected,
    Completed,
    Disconnected,
    Failed,
}

impl IceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Checking => "checking",
            Self::Connected => "connected",
            Self::Completed => "completed",
            Self::Disconnected => "disconnected",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceCredentials {
    pub ufrag: String,
    pub pwd: String,
}

impl IceCredentials {
    pub fn generate() -> Self {
        Self {
            ufrag: random_ice_token(8),
            pwd: random_ice_token(24),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedPair {
    pub transport_id: TransportId,
    pub peer_addr: SocketAddr,
    pub local_type: CandidateType,
    pub remote_type: CandidateType,
    pub nominated: bool,
}

#[derive(Debug, Clone)]
pub struct IceTransmit {
    /// Physical local socket (`UdpV4`, `UdpV6`, or `Tcp(conn_id)`) to transmit on.
    pub transport_id: TransportId,
    pub dst: SocketAddr,
    pub bytes: Bytes,
}

#[derive(Debug, Clone)]
pub enum IceEvent {
    LocalCandidateGathered(Candidate),
    SelectedPairUpdated {
        prev: Option<SelectedPair>,
        current: SelectedPair,
    },
    StateChanged(IceState),
    RoleConflictFlipped(IceRole),
    StunRttSample(Duration),
    AuthFailed {
        src_addr: SocketAddr,
        kind: StunErrorKind,
    },
    PreviousUfragRetired(String),
    EstablishTimedOut,
    ConsentExpired,
}

#[derive(Debug, Default)]
pub struct IcePoll {
    pub transmits: Vec<IceTransmit>,
    pub events: Vec<IceEvent>,
}

/// Result of feeding an incoming packet on `(transport_id, src_addr)` into `IceAgent`.
#[derive(Debug, Default)]
pub struct IcePacketOutput {
    pub poll: IcePoll,
    /// Non-STUN inner datagrams (DTLS / SRTP / SRTCP) unwrapped from a TURN `ChannelData` or `DATA` packet.
    pub unwrapped_turn_packets: Vec<(
        usize,      /* relay_idx */
        SocketAddr, /* peer_addr */
        Vec<u8>,
    )>,
}

/// One UDP gather destination, resolved by the owner of the ICE session.
/// The original server configuration keeps its identity and credentials intact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedIceServer {
    pub addr: SocketAddr,
    pub config: IceServerConfig,
}

#[derive(Debug, Clone)]
pub struct IceAgentConfig {
    pub mode: IceMode,
    pub initial_role: IceRole,
    pub session_tag: u32,
    pub establish_timeout: Duration,
    /// RFC 7675 §5.1 consent freshness timeout (30s by default).
    pub consent_timeout: Duration,
    pub ice_servers: Vec<ResolvedIceServer>,
}

impl Default for IceAgentConfig {
    fn default() -> Self {
        let mut tag_bytes = [0u8; 4];
        random_fill(&mut tag_bytes);
        Self {
            mode: IceMode::Lite,
            initial_role: IceRole::Controlled,
            session_tag: u32::from_be_bytes(tag_bytes),
            establish_timeout: Duration::from_secs(15),
            consent_timeout: Duration::from_secs(30),
            ice_servers: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
enum FullTxTag {
    GatherSrflx {
        base_transport: TransportId,
        base_addr: SocketAddr,
    },
    ConnectivityCheck {
        pair_id: u64,
        transport_id: TransportId,
        remote_addr: SocketAddr,
        nominate: bool,
        sent_role: IceRole,
    },
    ConsentProbe {
        transport_id: TransportId,
    },
}

#[derive(Debug)]
struct TurnClientSlot {
    base_transport: TransportId,
    base_addr: SocketAddr,
    engine: TurnClientEngine,
}

#[derive(Debug)]
struct FullIceEngine {
    remote_candidates: Vec<Candidate>,
    checklist: Checklist,
    tx_pool: StunTransactionPool<FullTxTag>,
    turn_clients: Vec<TurnClientSlot>,
    next_ta_at: Option<Instant>,
    next_consent_probe_at: Option<Instant>,
}

#[derive(Debug)]
pub struct IceAgent {
    mode: IceMode,
    role: IceRole,
    state: IceState,
    tie_breaker: u64,
    session_tag: u32,
    local_creds: IceCredentials,
    prev_local_creds: Option<(IceCredentials, Instant)>,
    remote_creds: Option<IceCredentials>,
    local_candidates: Vec<LocalIceCandidate>,
    udp_gather_bases: Vec<(TransportId, SocketAddr)>,
    selected_pair: Option<SelectedPair>,
    establish_timeout: Duration,
    establish_deadline: Instant,
    consent_timeout: Duration,
    last_consent_at: Option<Instant>,
    restart_count: u64,
    ice_servers: Vec<ResolvedIceServer>,
    full: Option<FullIceEngine>,
}

impl IceAgent {
    pub fn new(now: Instant, config: IceAgentConfig) -> Self {
        let role = match config.mode {
            IceMode::Lite => IceRole::Controlled,
            IceMode::Full => config.initial_role,
        };
        let mut tb = [0u8; 8];
        random_fill(&mut tb);
        let tie_breaker = u64::from_be_bytes(tb);

        let full = match config.mode {
            IceMode::Lite => None,
            IceMode::Full => Some(FullIceEngine {
                remote_candidates: Vec::new(),
                checklist: Checklist::new(),
                tx_pool: StunTransactionPool::new(StunTxConfig::default()),
                turn_clients: Vec::new(),
                next_ta_at: None,
                next_consent_probe_at: None,
            }),
        };

        Self {
            mode: config.mode,
            role,
            state: IceState::New,
            tie_breaker,
            session_tag: config.session_tag,
            local_creds: IceCredentials::generate(),
            prev_local_creds: None,
            remote_creds: None,
            local_candidates: Vec::new(),
            udp_gather_bases: Vec::new(),
            selected_pair: None,
            establish_timeout: config.establish_timeout,
            establish_deadline: now + config.establish_timeout,
            consent_timeout: config.consent_timeout,
            last_consent_at: None,
            restart_count: 0,
            ice_servers: config.ice_servers,
            full,
        }
    }

    pub fn mode(&self) -> IceMode {
        self.mode
    }

    pub fn role(&self) -> IceRole {
        self.role
    }

    pub fn state(&self) -> IceState {
        self.state
    }

    pub fn session_tag(&self) -> u32 {
        self.session_tag
    }

    pub fn local_ufrag(&self) -> &str {
        &self.local_creds.ufrag
    }

    pub fn local_pwd(&self) -> &str {
        &self.local_creds.pwd
    }

    pub fn remote_credentials(&self) -> Option<&IceCredentials> {
        self.remote_creds.as_ref()
    }

    pub fn selected_pair(&self) -> Option<&SelectedPair> {
        self.selected_pair.as_ref()
    }

    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.selected_pair.as_ref().map(|p| p.peer_addr)
    }

    pub fn local_addr_for(&self, transport_id: TransportId) -> Option<SocketAddr> {
        self.local_candidates
            .iter()
            .find(|c| c.transport_id == transport_id)
            .and_then(|c| c.candidate.socket_addr().or(Some(c.base_addr)))
    }

    pub fn restart_count(&self) -> u64 {
        self.restart_count
    }

    pub fn consent_age(&self, now: Instant) -> Option<Duration> {
        self.last_consent_at
            .map(|t| now.saturating_duration_since(t))
    }

    pub fn local_candidates(&self) -> impl Iterator<Item = &Candidate> {
        self.local_candidates.iter().map(|c| &c.candidate)
    }

    pub fn remote_tcp_passive_addrs(&self) -> Vec<SocketAddr> {
        self.full
            .as_ref()
            .map(|f| {
                f.remote_candidates
                    .iter()
                    .filter(|rc| rc.is_tcp() && rc.tcp_type() == Some(CandidateTcpType::Passive))
                    .filter_map(Candidate::socket_addr)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn active_local_ufrags(&self) -> Vec<String> {
        let mut out = vec![self.local_creds.ufrag.clone()];
        if let Some((ref prev, _)) = self.prev_local_creds {
            out.push(prev.ufrag.clone());
        }
        out
    }

    pub fn has_turn_servers(&self) -> bool {
        self.mode == IceMode::Full && self.ice_servers.iter().any(|s| s.config.is_turn())
    }

    pub fn is_turn_server(&self, addr: SocketAddr) -> bool {
        self.full.as_ref().is_some_and(|f| {
            f.turn_clients
                .iter()
                .any(|s| s.engine.server_addr() == addr)
        })
    }

    pub fn turn_relay_endpoint(&self, relay_index: usize) -> Option<(TransportId, SocketAddr)> {
        self.full
            .as_ref()?
            .turn_clients
            .get(relay_index)
            .map(|s| (s.base_transport, s.engine.server_addr()))
    }

    pub fn checklist_snapshot(&self) -> Option<ChecklistSnapshot> {
        self.full.as_ref().map(|f| f.checklist.snapshot())
    }

    /// Install the complete resolved set before starting candidate gathering.
    pub fn set_ice_servers(&mut self, servers: Vec<ResolvedIceServer>) {
        self.ice_servers = servers;
    }

    pub fn set_remote_credentials(&mut self, ufrag: String, pwd: String) {
        if !ufrag.is_empty() && !pwd.is_empty() {
            self.remote_creds = Some(IceCredentials { ufrag, pwd });
        }
    }

    pub fn set_role(&mut self, role: IceRole) {
        if self.mode == IceMode::Full && self.role != role {
            self.role = role;
            if let Some(ref mut f) = self.full {
                f.checklist
                    .recompute_priorities(self.role == IceRole::Controlling);
            }
        }
    }

    /// Register local host candidates (`UDP` v4/v6 and optional `ICE-TCP` `tcptype passive`).
    pub fn add_local_host_candidates(
        &mut self,
        candidate_ips: &[IpAddr],
        udp_port: u16,
        tcp_port: Option<u16>,
    ) {
        for (idx, &ip) in candidate_ips.iter().enumerate() {
            let tid = if ip.is_ipv4() {
                TransportId::UdpV4
            } else {
                TransportId::UdpV6
            };
            let cand = Candidate::udp_host_indexed(idx, ip, udp_port);
            let addr = SocketAddr::new(ip, udp_port);
            if !self.udp_gather_bases.contains(&(tid, addr)) {
                self.udp_gather_bases.push((tid, addr));
            }
            self.local_candidates.push(LocalIceCandidate {
                candidate: cand,
                transport_id: tid,
                base_addr: addr,
                pinned_remote_addr: None,
            });
            if let Some(tp) = tcp_port {
                let tcp_cand = Candidate::tcp_passive_host(idx, ip, tp);
                self.local_candidates.push(LocalIceCandidate {
                    candidate: tcp_cand,
                    transport_id: TransportId::Tcp(0),
                    base_addr: SocketAddr::new(ip, tp),
                    pinned_remote_addr: None,
                });
            }
        }
    }

    /// Register an active outbound RFC 6544 / RFC 4571 TCP connection (`TransportId::Tcp(conn_id)`)
    /// connected to `remote_passive_addr`, pair it against matching remote passive TCP candidates,
    /// and schedule a STUN connectivity check if remote credentials are set.
    pub fn register_tcp_active_connection(
        &mut self,
        now: Instant,
        conn_id: u64,
        local_addr: SocketAddr,
        remote_passive_addr: SocketAddr,
    ) -> IcePoll {
        let mut poll = IcePoll::default();
        let idx = self.local_candidates.len();
        let cand = Candidate::tcp_active_host(idx, local_addr.ip(), local_addr.port());
        let lc = LocalIceCandidate {
            candidate: cand.clone(),
            transport_id: TransportId::Tcp(conn_id),
            base_addr: local_addr,
            pinned_remote_addr: Some(remote_passive_addr),
        };
        self.local_candidates.push(lc.clone());
        poll.events.push(IceEvent::LocalCandidateGathered(cand));

        let mut added_any = false;
        if let Some(ref mut full) = self.full {
            let is_ctrl = self.role == IceRole::Controlling;
            for rc in &full.remote_candidates {
                if full.checklist.upsert_pair(idx, &lc, rc, is_ctrl).is_some() {
                    added_any = true;
                }
            }
            if added_any && self.remote_creds.is_some() {
                if self.state == IceState::New {
                    self.state = IceState::Checking;
                    poll.events.push(IceEvent::StateChanged(IceState::Checking));
                }
                if full.next_ta_at.is_none() {
                    full.next_ta_at = Some(now);
                }
            }
        }
        if added_any && self.remote_creds.is_some() {
            self.drive_ta_step(now, &mut poll);
        }
        poll
    }

    /// Replace local UDP `host` candidates with a newly bound `new_udp_port` (e.g. across a NAT rebinding + ICE Restart).
    pub fn replace_local_udp_host_candidates(
        &mut self,
        candidate_ips: &[IpAddr],
        new_udp_port: u16,
    ) {
        self.local_candidates.retain(|c| {
            !(c.candidate.is_udp() && c.candidate.candidate_type == CandidateType::Host)
        });
        self.udp_gather_bases.clear();
        self.add_local_host_candidates(candidate_ips, new_udp_port, None);
    }

    /// Register a local UDP socket base for STUN/TURN gathering without advertising a `host`
    /// candidate (used for `iceTransportPolicy: "relay"`).
    pub fn add_udp_gather_base(&mut self, transport_id: TransportId, base_addr: SocketAddr) {
        if !self.udp_gather_bases.contains(&(transport_id, base_addr)) {
            self.udp_gather_bases.push((transport_id, base_addr));
        }
    }

    /// Start STUN (`srflx`) and TURN (`relay`) candidate gathering when in `IceMode::Full`.
    pub fn start_gathering(&mut self, now: Instant) -> IcePoll {
        let mut poll = IcePoll::default();
        let Some(ref mut full) = self.full else {
            return poll;
        };

        let mut host_bases: Vec<(TransportId, SocketAddr)> = self
            .local_candidates
            .iter()
            .filter(|c| c.candidate.is_udp() && c.candidate.candidate_type == CandidateType::Host)
            .map(|c| (c.transport_id, c.base_addr))
            .collect();
        for &base in &self.udp_gather_bases {
            if !host_bases.contains(&base) {
                host_bases.push(base);
            }
        }

        for endpoint in &self.ice_servers {
            let server_addr = endpoint.addr;
            let server = &endpoint.config;
            let Some(&(base_tid, base_addr)) = host_bases
                .iter()
                .find(|(_, b)| b.is_ipv4() == server_addr.is_ipv4())
            else {
                continue;
            };

            if server.is_turn() {
                if full
                    .turn_clients
                    .iter()
                    .any(|s| s.engine.server_addr() == server_addr)
                {
                    continue;
                }
                let cfg = TurnClientConfig {
                    server_addr,
                    username: server.username.clone().unwrap_or_default(),
                    password: server.credential.clone().unwrap_or_default(),
                    requested_lifetime_secs: 600,
                    reliable_transport: false,
                    session_tag: Some(self.session_tag),
                    tx_config: StunTxConfig::default(),
                };
                let mut turn_cli = TurnClientEngine::new(cfg);
                let alloc_bytes = turn_cli.start_allocate(now);
                full.turn_clients.push(TurnClientSlot {
                    base_transport: base_tid,
                    base_addr,
                    engine: turn_cli,
                });
                poll.transmits.push(IceTransmit {
                    transport_id: base_tid,
                    dst: server_addr,
                    bytes: alloc_bytes,
                });
            } else if server.is_stun() {
                let tx_id = new_tagged_tx_id(self.session_tag);
                let req = MessageBuilder::new()
                    .binding()
                    .request()
                    .transaction_id(tx_id)
                    .with_fingerprint()
                    .build()
                    .expect("build STUN gather")
                    .encode()
                    .expect("encode STUN gather");
                let transmit = full.tx_pool.start_request(
                    now,
                    tx_id,
                    server_addr,
                    req,
                    false,
                    FullTxTag::GatherSrflx {
                        base_transport: base_tid,
                        base_addr,
                    },
                );
                poll.transmits.push(IceTransmit {
                    transport_id: base_tid,
                    dst: server_addr,
                    bytes: transmit.bytes,
                });
            }
        }

        poll
    }

    /// Add remote candidates from initial SDP Offer/Answer or Trickle ICE `PATCH`.
    pub fn add_remote_candidates(&mut self, now: Instant, candidates: &[Candidate]) -> IcePoll {
        let mut poll = IcePoll::default();
        let Some(ref mut full) = self.full else {
            return poll;
        };
        let is_controlling = self.role == IceRole::Controlling;
        let mut added_any = false;

        for rc in candidates {
            let is_supported =
                rc.is_udp() || (rc.is_tcp() && rc.tcp_type() == Some(CandidateTcpType::Passive));
            if !is_supported || rc.socket_addr().is_none() {
                continue;
            }
            if !full.remote_candidates.contains(rc) {
                full.remote_candidates.push(rc.clone());
            }
            for (idx, lc) in self.local_candidates.iter().enumerate() {
                if full
                    .checklist
                    .upsert_pair(idx, lc, rc, is_controlling)
                    .is_some()
                {
                    added_any = true;
                }
            }
        }

        if added_any && self.remote_creds.is_some() {
            if self.state == IceState::New {
                self.state = IceState::Checking;
                poll.events.push(IceEvent::StateChanged(IceState::Checking));
            }
            if full.next_ta_at.is_none() {
                full.next_ta_at = Some(now);
            }
            self.drive_ta_step(now, &mut poll);
        }

        poll
    }

    /// Initiate a client-side zero-downtime ICE Restart (RFC 8445 §4.4 / RFC 9725 §4.2) before
    /// sending the Trickle ICE `PATCH` request: rotates local `ufrag`/`pwd` (retaining old local
    /// credentials for a 10s grace window), keeps the active `selected_pair` warm for zero-drop
    /// media continuity while the HTTP `PATCH` round-trip is in flight, and clears the checklist
    /// awaiting [`Self::complete_ice_restart`] once the server's `200 OK` `sdpfrag` arrives.
    pub fn begin_ice_restart(&mut self, now: Instant) -> IceCredentials {
        let old_creds = std::mem::replace(&mut self.local_creds, IceCredentials::generate());
        self.prev_local_creds = Some((old_creds, now + ICE_RESTART_GRACE_WINDOW));
        self.remote_creds = None;
        self.restart_count += 1;
        self.establish_deadline = now + self.establish_timeout;

        if let Some(ref mut sel) = self.selected_pair {
            sel.nominated = false;
        }

        if let Some(ref mut full) = self.full {
            full.remote_candidates.clear();
            full.checklist.clear();
            full.tx_pool
                .cancel_by(|tag| matches!(tag, FullTxTag::ConnectivityCheck { .. }));
            full.next_ta_at = None;
        }

        self.local_creds.clone()
    }

    /// Complete a client-initiated ICE Restart after receiving the server's `200 OK`
    /// `application/trickle-ice-sdpfrag` response carrying new remote credentials & candidates.
    pub fn complete_ice_restart(
        &mut self,
        now: Instant,
        new_remote_ufrag: String,
        new_remote_pwd: String,
        new_candidates: &[Candidate],
    ) -> IcePoll {
        self.remote_creds = Some(IceCredentials {
            ufrag: new_remote_ufrag,
            pwd: new_remote_pwd,
        });
        self.add_remote_candidates(now, new_candidates)
    }

    /// Perform a responder-side zero-downtime ICE Restart (RFC 8445 §4.4 / RFC 9725 §4.2):
    /// rotates local `ufrag`/`pwd`, keeps previous local credentials valid for a 10s grace
    /// window, preserves existing `selected_pair` so DTLS/SRTP media keeps flowing until a
    /// new pair is nominated, and resets the Full-ICE checklist if active.
    pub fn restart_ice(
        &mut self,
        now: Instant,
        new_remote_ufrag: String,
        new_remote_pwd: String,
        new_candidates: &[Candidate],
    ) -> (IceCredentials, IcePoll) {
        let creds = self.begin_ice_restart(now);
        let poll = self.complete_ice_restart(now, new_remote_ufrag, new_remote_pwd, new_candidates);
        (creds, poll)
    }

    /// Wrap an outbound packet (DTLS / SRTP / SRTCP) through TURN relay `relay_index`.
    pub fn wrap_turn_payload(
        &mut self,
        now: Instant,
        relay_index: usize,
        peer_addr: SocketAddr,
        payload: &[u8],
    ) -> Option<(TransportId, SocketAddr, Vec<Bytes>)> {
        let full = self.full.as_mut()?;
        let slot = full.turn_clients.get_mut(relay_index)?;
        let pkts = slot.engine.send_to_peer(now, peer_addr, payload);
        Some((slot.base_transport, slot.engine.server_addr(), pkts))
    }

    /// Process an inbound packet arriving on `(transport_id, src_addr)`.
    pub fn handle_packet(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        src_addr: SocketAddr,
        raw: &[u8],
    ) -> IcePacketOutput {
        let mut out = IcePacketOutput::default();

        if let Some(turn_idx) = self.full.as_ref().and_then(|f| {
            f.turn_clients
                .iter()
                .position(|s| s.engine.server_addr() == src_addr)
        }) {
            self.handle_turn_server_packet(now, turn_idx, src_addr, raw, &mut out);
            return out;
        }

        self.handle_stun_packet_inner(now, transport_id, src_addr, raw, &mut out.poll);
        out
    }

    fn handle_turn_server_packet(
        &mut self,
        now: Instant,
        turn_idx: usize,
        src_addr: SocketAddr,
        raw: &[u8],
        out: &mut IcePacketOutput,
    ) {
        let (base_transport, base_addr, turn_poll) = {
            let full = self.full.as_mut().expect("full engine");
            let slot = &mut full.turn_clients[turn_idx];
            let p = slot.engine.handle_packet(now, src_addr, raw);
            (slot.base_transport, slot.base_addr, p)
        };

        for bytes in turn_poll.transmits {
            out.poll.transmits.push(IceTransmit {
                transport_id: base_transport,
                dst: src_addr,
                bytes,
            });
        }

        let mut peer_packets = Vec::new();
        for ev in turn_poll.events {
            match ev {
                TurnClientEvent::Allocated {
                    relayed_addr, rtt, ..
                } => {
                    if let Some(d) = rtt {
                        out.poll.events.push(IceEvent::StunRttSample(d));
                    }
                    let idx = self.local_candidates.len();
                    let cand = Candidate::udp_relay(idx, relayed_addr, base_addr);
                    let lc = LocalIceCandidate {
                        candidate: cand.clone(),
                        transport_id: TransportId::TurnRelay(turn_idx),
                        base_addr: relayed_addr,
                        pinned_remote_addr: None,
                    };
                    self.local_candidates.push(lc.clone());
                    out.poll.events.push(IceEvent::LocalCandidateGathered(cand));

                    if let Some(ref mut full) = self.full {
                        let is_ctrl = self.role == IceRole::Controlling;
                        for rc in &full.remote_candidates {
                            full.checklist.upsert_pair(idx, &lc, rc, is_ctrl);
                        }
                        if self.remote_creds.is_some()
                            && full.checklist.has_pending_checks()
                            && full.next_ta_at.is_none()
                        {
                            full.next_ta_at = Some(now);
                        }
                    }
                    if self.remote_creds.is_some() {
                        self.drive_ta_step(now, &mut out.poll);
                    }
                }
                TurnClientEvent::PeerData { peer_addr, data } => {
                    peer_packets.push((peer_addr, data));
                }
                _ => {}
            }
        }

        for (peer_addr, data) in peer_packets {
            if demux_packet(&data) == DemuxKind::Stun {
                self.handle_stun_packet_inner(
                    now,
                    TransportId::TurnRelay(turn_idx),
                    peer_addr,
                    &data,
                    &mut out.poll,
                );
            } else {
                out.unwrapped_turn_packets.push((turn_idx, peer_addr, data));
            }
        }
    }

    fn handle_stun_packet_inner(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        src_addr: SocketAddr,
        raw: &[u8],
        poll: &mut IcePoll,
    ) {
        let Ok(peek_msg) = StunMessage::decode(raw) else {
            return;
        };

        match peek_msg.message_class() {
            MessageClass::Request => {
                self.handle_inbound_stun_request(now, transport_id, src_addr, raw, poll);
            }
            MessageClass::SuccessResponse | MessageClass::ErrorResponse => {
                self.handle_inbound_stun_response(now, transport_id, src_addr, raw, peek_msg, poll);
            }
            MessageClass::Indication => {}
        }
    }

    fn handle_inbound_stun_request(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        src_addr: SocketAddr,
        raw: &[u8],
        poll: &mut IcePoll,
    ) {
        let remote_ufrag = self.remote_creds.as_ref().map(|c| c.ufrag.as_str());
        let primary_policy = build_short_term_policy(&self.local_creds, remote_ufrag);

        let mut used_signing_pwd = self.local_creds.pwd.clone();
        let validated =
            match validate_stun_request(raw, &primary_policy, false, ICE_KNOWN_REQUIRED_ATTRS) {
                Ok(v) => {
                    if let Some((old, _)) = self.prev_local_creds.take() {
                        poll.events.push(IceEvent::PreviousUfragRetired(old.ufrag));
                    }
                    v
                }
                Err(StunValidationError::ErrorResponse {
                    kind: StunErrorKind::Unauthenticated401,
                    response_bytes,
                }) => {
                    if let Some((ref prev_creds, grace_until)) = self.prev_local_creds
                        && now < grace_until
                    {
                        let prev_policy = StunIntegrityParams::ShortTerm {
                            expected_username: None,
                            local_ufrag_prefix: Some(prev_creds.ufrag.clone()),
                            password: prev_creds.pwd.as_bytes().to_vec(),
                        };
                        if let Ok(v) = validate_stun_request(
                            raw,
                            &prev_policy,
                            false,
                            ICE_KNOWN_REQUIRED_ATTRS,
                        ) {
                            used_signing_pwd = prev_creds.pwd.clone();
                            v
                        } else {
                            poll.events.push(IceEvent::AuthFailed {
                                src_addr,
                                kind: StunErrorKind::Unauthenticated401,
                            });
                            self.emit_stun_reply(now, transport_id, src_addr, response_bytes, poll);
                            return;
                        }
                    } else {
                        poll.events.push(IceEvent::AuthFailed {
                            src_addr,
                            kind: StunErrorKind::Unauthenticated401,
                        });
                        self.emit_stun_reply(now, transport_id, src_addr, response_bytes, poll);
                        return;
                    }
                }
                Err(StunValidationError::ErrorResponse {
                    kind,
                    response_bytes,
                }) => {
                    poll.events.push(IceEvent::AuthFailed { src_addr, kind });
                    self.emit_stun_reply(now, transport_id, src_addr, response_bytes, poll);
                    return;
                }
                Err(StunValidationError::SilentDiscard(StunDiscardReason::BadFingerprint)) => {
                    return;
                }
                Err(StunValidationError::SilentDiscard(_)) => {
                    return;
                }
            };

        let msg = &validated.message;
        if msg.message_method() != StunMethod::BINDING {
            return;
        }

        // Role conflict resolution per RFC 8445 §7.3.1.1
        if let Some(Ok(peer_controlled)) = msg.get_attr::<IceControlled>()
            && self.role == IceRole::Controlled
        {
            if self.mode == IceMode::Lite || self.tie_breaker < peer_controlled.0 {
                let err_resp = build_role_conflict_error(*msg.transaction_id(), &used_signing_pwd);
                self.emit_stun_reply(now, transport_id, src_addr, err_resp, poll);
                return;
            } else {
                self.set_role(IceRole::Controlling);
                poll.events
                    .push(IceEvent::RoleConflictFlipped(IceRole::Controlling));
            }
        }
        if let Some(Ok(peer_controlling)) = msg.get_attr::<IceControlling>()
            && self.role == IceRole::Controlling
        {
            if self.tie_breaker >= peer_controlling.0 {
                let err_resp = build_role_conflict_error(*msg.transaction_id(), &used_signing_pwd);
                self.emit_stun_reply(now, transport_id, src_addr, err_resp, poll);
                return;
            } else {
                self.set_role(IceRole::Controlled);
                poll.events
                    .push(IceEvent::RoleConflictFlipped(IceRole::Controlled));
            }
        }

        // Valid authenticated STUN Binding Request refreshes RFC 7675 consent!
        self.last_consent_at = Some(now);

        let mut remote_cand_type = CandidateType::Host;
        if let Some(ref mut full) = self.full {
            if let Some(existing_rc) = full
                .remote_candidates
                .iter()
                .find(|c| c.socket_addr() == Some(src_addr))
            {
                remote_cand_type = existing_rc.candidate_type.clone();
            } else if matches!(
                transport_id,
                TransportId::UdpV4 | TransportId::UdpV6 | TransportId::TurnRelay(_)
            ) {
                let peer_prio = msg
                    .get_attr::<Priority>()
                    .and_then(Result::ok)
                    .map(|p| p.0)
                    .unwrap_or_else(|| {
                        compute_candidate_priority(
                            TYPE_PREF_PRFLX,
                            compute_local_preference(src_addr.ip(), 0),
                            1,
                        )
                    });
                let prflx = Candidate::udp_prflx(peer_prio, src_addr);
                remote_cand_type = CandidateType::Prflx;
                full.remote_candidates.push(prflx.clone());
                let is_ctrl = self.role == IceRole::Controlling;
                for (idx, lc) in self.local_candidates.iter().enumerate() {
                    if lc.transport_id == transport_id {
                        full.checklist.upsert_pair(idx, lc, &prflx, is_ctrl);
                    }
                }
            }

            if let Some(pair_id) = full.checklist.find_pair_id(transport_id, src_addr) {
                full.checklist.push_triggered(pair_id);
                if self.remote_creds.is_some() && full.next_ta_at.is_none() {
                    full.next_ta_at = Some(now);
                }
            }
        }

        let nominated_flag = msg.has_attr::<UseCandidate>() && self.role == IceRole::Controlled;
        let should_select = match &self.selected_pair {
            None => true,
            Some(cur) if !cur.nominated => {
                nominated_flag || (cur.peer_addr == src_addr && cur.transport_id == transport_id)
            }
            Some(cur) => {
                nominated_flag && (cur.peer_addr != src_addr || cur.transport_id != transport_id)
            }
        };

        if should_select {
            let local_type = self.local_type_for(transport_id);
            self.update_selected_pair(
                now,
                SelectedPair {
                    transport_id,
                    peer_addr: src_addr,
                    local_type,
                    remote_type: remote_cand_type,
                    nominated: nominated_flag
                        || self
                            .selected_pair
                            .as_ref()
                            .is_some_and(|c| c.nominated && c.peer_addr == src_addr),
                },
                poll,
            );
        } else if nominated_flag
            && let Some(ref mut cur) = self.selected_pair
            && cur.peer_addr == src_addr
            && cur.transport_id == transport_id
            && !cur.nominated
        {
            cur.nominated = true;
            if self.state != IceState::Completed {
                self.state = IceState::Completed;
                poll.events
                    .push(IceEvent::StateChanged(IceState::Completed));
            }
        }

        let resp_bytes = MessageBuilder::new()
            .binding()
            .success()
            .transaction_id(*msg.transaction_id())
            .attr(&XorMappedAddress(src_addr))
            .expect("encode XorMappedAddress")
            .with_short_term_integrity(&used_signing_pwd)
            .with_fingerprint()
            .build()
            .expect("build Binding Success")
            .encode()
            .expect("encode Binding Success");

        self.emit_stun_reply(now, transport_id, src_addr, resp_bytes, poll);

        if self.mode == IceMode::Full && self.remote_creds.is_some() {
            self.drive_ta_step(now, poll);
        }
    }

    fn handle_inbound_stun_response(
        &mut self,
        now: Instant,
        _transport_id: TransportId,
        src_addr: SocketAddr,
        raw: &[u8],
        msg: StunMessage,
        poll: &mut IcePoll,
    ) {
        let Some(ref mut full) = self.full else {
            return;
        };

        if msg.has_attr::<stun_formats::attributes::rfc8489::Fingerprint>()
            && !StunMessage::verify_fingerprint(raw)
        {
            return;
        }

        let tx_id = *msg.transaction_id();
        let Some(peek_tag) = full.tx_pool.get_tag(&tx_id).cloned() else {
            return;
        };

        if matches!(
            peek_tag,
            FullTxTag::ConnectivityCheck { .. } | FullTxTag::ConsentProbe { .. }
        ) && msg.message_class() == MessageClass::SuccessResponse
            && let Some(ref rem) = self.remote_creds
            && !StunMessage::verify_integrity(raw, rem.pwd.as_bytes())
        {
            return;
        }

        let Some(done) = full.tx_pool.on_response(now, src_addr, msg) else {
            return;
        };
        if let Some(rtt) = done.rtt {
            poll.events.push(IceEvent::StunRttSample(rtt));
        }

        match (done.tag, done.response.message_class()) {
            (
                FullTxTag::GatherSrflx {
                    base_transport,
                    base_addr,
                },
                MessageClass::SuccessResponse,
            ) => {
                if let Some(Ok(XorMappedAddress(mapped))) =
                    done.response.get_attr::<XorMappedAddress>()
                    && mapped != base_addr
                    && !self
                        .local_candidates
                        .iter()
                        .any(|c| c.candidate.socket_addr() == Some(mapped))
                {
                    let idx = self.local_candidates.len();
                    let cand = Candidate::udp_srflx(idx, mapped, base_addr);
                    let lc = LocalIceCandidate {
                        candidate: cand.clone(),
                        transport_id: base_transport,
                        base_addr,
                        pinned_remote_addr: None,
                    };
                    self.local_candidates.push(lc.clone());
                    poll.events.push(IceEvent::LocalCandidateGathered(cand));

                    if let Some(ref mut f) = self.full {
                        let is_ctrl = self.role == IceRole::Controlling;
                        for rc in &f.remote_candidates {
                            f.checklist.upsert_pair(idx, &lc, rc, is_ctrl);
                        }
                        if self.remote_creds.is_some()
                            && f.checklist.has_pending_checks()
                            && f.next_ta_at.is_none()
                        {
                            f.next_ta_at = Some(now);
                        }
                    }
                    if self.remote_creds.is_some() {
                        self.drive_ta_step(now, poll);
                    }
                }
            }
            (
                FullTxTag::ConnectivityCheck {
                    pair_id,
                    transport_id: pair_tid,
                    remote_addr,
                    nominate,
                    ..
                },
                MessageClass::SuccessResponse,
            ) => {
                self.last_consent_at = Some(now);

                let mut pair_snapshot = None;
                if let Some(ref mut f) = self.full
                    && let Some(pair) = f.checklist.pair_mut(pair_id)
                {
                    pair.state = PairState::Succeeded;
                    if nominate {
                        pair.nominated = true;
                    }
                    pair.nomination_in_flight = None;
                    pair_snapshot = Some((
                        pair.local_type.clone(),
                        pair.remote_type.clone(),
                        pair.nominated,
                    ));
                }

                if let Some((local_type, remote_type, is_nominated)) = pair_snapshot {
                    let should_select = match &self.selected_pair {
                        None => true,
                        Some(cur) if !cur.nominated => true,
                        Some(_) => is_nominated,
                    };
                    if should_select {
                        self.update_selected_pair(
                            now,
                            SelectedPair {
                                transport_id: pair_tid,
                                peer_addr: remote_addr,
                                local_type,
                                remote_type,
                                nominated: is_nominated,
                            },
                            poll,
                        );
                    }

                    if self.role == IceRole::Controlling && !is_nominated {
                        if let Some(ref mut f) = self.full {
                            f.checklist.push_triggered(pair_id);
                        }
                        self.send_check_for_pair(now, pair_id, true, poll);
                    }
                }
            }
            (
                FullTxTag::ConnectivityCheck {
                    pair_id, sent_role, ..
                },
                MessageClass::ErrorResponse,
            ) => {
                let code = done
                    .response
                    .get_attr::<ErrorCode>()
                    .and_then(Result::ok)
                    .map(|e| e.code)
                    .unwrap_or(0);
                if code == ERROR_CODE_ROLE_CONFLICT {
                    if self.role == sent_role {
                        let next_role = match sent_role {
                            IceRole::Controlling => IceRole::Controlled,
                            IceRole::Controlled => IceRole::Controlling,
                        };
                        self.set_role(next_role);
                        poll.events.push(IceEvent::RoleConflictFlipped(next_role));
                    }
                    if let Some(ref mut f) = self.full
                        && let Some(pair) = f.checklist.pair_mut(pair_id)
                    {
                        pair.state = PairState::Waiting;
                        pair.nomination_in_flight = None;
                        f.checklist.push_triggered(pair_id);
                        if f.next_ta_at.is_none() {
                            f.next_ta_at = Some(now);
                        }
                    }
                    self.drive_ta_step(now, poll);
                } else if let Some(ref mut f) = self.full
                    && let Some(pair) = f.checklist.pair_mut(pair_id)
                {
                    pair.state = PairState::Failed;
                }
            }
            (FullTxTag::ConsentProbe { .. }, MessageClass::SuccessResponse) => {
                self.last_consent_at = Some(now);
            }
            _ => {}
        }
    }

    fn update_selected_pair(&mut self, now: Instant, next: SelectedPair, poll: &mut IcePoll) {
        let is_nominated = next.nominated;
        let prev = self.selected_pair.replace(next.clone());
        if prev.as_ref() != Some(&next) {
            poll.events.push(IceEvent::SelectedPairUpdated {
                prev,
                current: next,
            });
        }

        let target_state = if is_nominated {
            IceState::Completed
        } else {
            IceState::Connected
        };
        if self.state != target_state && self.state != IceState::Completed {
            self.state = target_state;
            poll.events.push(IceEvent::StateChanged(target_state));
        }

        if let Some(ref mut full) = self.full
            && full.next_consent_probe_at.is_none()
        {
            full.next_consent_probe_at = Some(now + OUTBOUND_CONSENT_INTERVAL);
        }
    }

    fn local_type_for(&self, transport_id: TransportId) -> CandidateType {
        self.local_candidates
            .iter()
            .find(|c| c.transport_id == transport_id)
            .map(|c| c.candidate.candidate_type.clone())
            .unwrap_or(CandidateType::Host)
    }

    fn emit_stun_reply(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        dst: SocketAddr,
        bytes: Vec<u8>,
        poll: &mut IcePoll,
    ) {
        if let TransportId::TurnRelay(relay_idx) = transport_id {
            if let Some((base_tid, turn_srv, wrapped)) =
                self.wrap_turn_payload(now, relay_idx, dst, &bytes)
            {
                for pkt in wrapped {
                    poll.transmits.push(IceTransmit {
                        transport_id: base_tid,
                        dst: turn_srv,
                        bytes: pkt,
                    });
                }
            }
        } else {
            poll.transmits.push(IceTransmit {
                transport_id,
                dst,
                bytes: Bytes::from(bytes),
            });
        }
    }

    fn drive_ta_step(&mut self, now: Instant, poll: &mut IcePoll) {
        if self.remote_creds.is_none() {
            return;
        }
        let pair_id = {
            let Some(ref mut full) = self.full else {
                return;
            };
            let Some(next_ta) = full.next_ta_at else {
                return;
            };
            if now < next_ta {
                return;
            }
            let pid = full.checklist.pop_next_check().map(|p| p.id);
            full.next_ta_at = if pid.is_some() && full.checklist.has_pending_checks() {
                Some(now + TA_PACING_INTERVAL)
            } else {
                None
            };
            pid
        };

        if let Some(pid) = pair_id {
            let nominate = self.role == IceRole::Controlling;
            self.send_check_for_pair(now, pid, nominate, poll);
        }
    }

    fn send_check_for_pair(
        &mut self,
        now: Instant,
        pair_id: u64,
        nominate: bool,
        poll: &mut IcePoll,
    ) {
        let Some(ref rem_creds) = self.remote_creds else {
            return;
        };
        let username = format!("{}:{}", rem_creds.ufrag, self.local_creds.ufrag);
        let remote_pwd = rem_creds.pwd.clone();
        let role = self.role;
        let tie_breaker = self.tie_breaker;
        let tx_id = new_tagged_tx_id(self.session_tag);

        let (pair_tid, remote_addr, local_prio) = {
            let Some(ref mut full) = self.full else {
                return;
            };
            let Some(pair) = full.checklist.pair_mut(pair_id) else {
                return;
            };
            pair.state = PairState::InProgress;
            if nominate {
                pair.nomination_in_flight = Some(tx_id);
            }
            (pair.local_transport, pair.remote_addr, pair.local_priority)
        };

        let mut builder = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(tx_id)
            .attr(&Username(username))
            .expect("encode Username")
            .attr(&Priority(local_prio))
            .expect("encode Priority");

        builder = match role {
            IceRole::Controlling => builder
                .attr(&IceControlling(tie_breaker))
                .expect("encode IceControlling"),
            IceRole::Controlled => builder
                .attr(&IceControlled(tie_breaker))
                .expect("encode IceControlled"),
        };

        if nominate && role == IceRole::Controlling {
            builder = builder.attr(&UseCandidate).expect("encode UseCandidate");
        }

        let raw_req = builder
            .with_short_term_integrity(&remote_pwd)
            .with_fingerprint()
            .build()
            .expect("build ICE check")
            .encode()
            .expect("encode ICE check");

        if let Some(ref mut full) = self.full {
            let _ = full.tx_pool.start_request(
                now,
                tx_id,
                remote_addr,
                raw_req.clone(),
                matches!(pair_tid, TransportId::Tcp(_)),
                FullTxTag::ConnectivityCheck {
                    pair_id,
                    transport_id: pair_tid,
                    remote_addr,
                    nominate,
                    sent_role: role,
                },
            );
        }

        self.emit_stun_reply(now, pair_tid, remote_addr, raw_req, poll);
    }

    fn send_consent_probe(&mut self, now: Instant, poll: &mut IcePoll) {
        let Some(sel) = self.selected_pair.clone() else {
            return;
        };
        let Some(ref rem_creds) = self.remote_creds else {
            return;
        };
        let tx_id = new_tagged_tx_id(self.session_tag);
        let username = format!("{}:{}", rem_creds.ufrag, self.local_creds.ufrag);
        let remote_pwd = rem_creds.pwd.clone();

        let mut builder = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(tx_id)
            .attr(&Username(username))
            .expect("encode Username")
            .attr(&Priority(compute_candidate_priority(
                TYPE_PREF_PRFLX,
                65535,
                1,
            )))
            .expect("encode Priority");

        builder = match self.role {
            IceRole::Controlling => builder
                .attr(&IceControlling(self.tie_breaker))
                .expect("encode IceControlling"),
            IceRole::Controlled => builder
                .attr(&IceControlled(self.tie_breaker))
                .expect("encode IceControlled"),
        };

        let raw_req = builder
            .with_short_term_integrity(&remote_pwd)
            .with_fingerprint()
            .build()
            .expect("build consent probe")
            .encode()
            .expect("encode consent probe");

        if let Some(ref mut full) = self.full {
            let _ = full.tx_pool.start_request(
                now,
                tx_id,
                sel.peer_addr,
                raw_req.clone(),
                matches!(sel.transport_id, TransportId::Tcp(_)),
                FullTxTag::ConsentProbe {
                    transport_id: sel.transport_id,
                },
            );
        }

        self.emit_stun_reply(now, sel.transport_id, sel.peer_addr, raw_req, poll);
    }

    /// Earliest timer deadline across establishment guard, RFC 7675 consent expiry,
    /// ICE Restart grace window, Full-ICE `Ta` pacer, STUN RTOs, and TURN client timers.
    pub fn next_timeout(&self) -> Option<Instant> {
        if matches!(self.state, IceState::Failed | IceState::Disconnected) {
            return None;
        }
        let mut earliest: Option<Instant> = None;
        let mut consider = |t: Instant| {
            earliest = Some(earliest.map_or(t, |cur| cur.min(t)));
        };

        if self.selected_pair.is_none() {
            consider(self.establish_deadline);
        } else if let Some(last_consent) = self.last_consent_at {
            consider(last_consent + self.consent_timeout);
        }

        if let Some((_, grace_until)) = self.prev_local_creds {
            consider(grace_until);
        }

        if let Some(ref full) = self.full {
            if let Some(ta) = full.next_ta_at {
                consider(ta);
            }
            if let Some(cp) = full.next_consent_probe_at {
                consider(cp);
            }
            if let Some(tx_t) = full.tx_pool.next_timeout() {
                consider(tx_t);
            }
            for slot in &full.turn_clients {
                if let Some(turn_t) = slot.engine.next_timeout() {
                    consider(turn_t);
                }
            }
        }

        earliest
    }

    /// Advance all Sans-I/O timers to `now`.
    pub fn handle_timeout(&mut self, now: Instant) -> IcePoll {
        let mut poll = IcePoll::default();
        if matches!(self.state, IceState::Failed | IceState::Disconnected) {
            return poll;
        }

        if let Some((_, grace_until)) = self.prev_local_creds
            && now >= grace_until
            && let Some((old, _)) = self.prev_local_creds.take()
        {
            poll.events.push(IceEvent::PreviousUfragRetired(old.ufrag));
        }

        if self.selected_pair.is_none() {
            if now >= self.establish_deadline {
                self.state = IceState::Failed;
                poll.events.push(IceEvent::StateChanged(IceState::Failed));
                poll.events.push(IceEvent::EstablishTimedOut);
                return poll;
            }
        } else if let Some(last_consent) = self.last_consent_at
            && now.saturating_duration_since(last_consent) >= self.consent_timeout
        {
            self.state = IceState::Disconnected;
            self.selected_pair = None;
            poll.events
                .push(IceEvent::StateChanged(IceState::Disconnected));
            poll.events.push(IceEvent::ConsentExpired);
            return poll;
        }

        let mut retransmits_to_send = Vec::new();
        let mut should_send_consent = false;

        if let Some(ref mut full) = self.full {
            for ev in full.tx_pool.handle_timeout(now) {
                match ev {
                    StunTxTimeoutEvent::Retransmit(transmit) => {
                        if let Some(tag) = full.tx_pool.get_tag(&transmit.tx_id).cloned() {
                            let tid = match tag {
                                FullTxTag::GatherSrflx { base_transport, .. } => base_transport,
                                FullTxTag::ConnectivityCheck { transport_id, .. } => transport_id,
                                FullTxTag::ConsentProbe { transport_id, .. } => transport_id,
                            };
                            retransmits_to_send.push((tid, transmit.dst, transmit.bytes.to_vec()));
                        }
                    }
                    StunTxTimeoutEvent::TimedOut {
                        tag: FullTxTag::ConnectivityCheck { pair_id, .. },
                        ..
                    } => {
                        if let Some(pair) = full.checklist.pair_mut(pair_id) {
                            pair.state = PairState::Failed;
                        }
                    }
                    StunTxTimeoutEvent::TimedOut { .. } => {}
                }
            }

            for slot in &mut full.turn_clients {
                let tp = slot.engine.handle_timeout(now);
                for bytes in tp.transmits {
                    poll.transmits.push(IceTransmit {
                        transport_id: slot.base_transport,
                        dst: slot.engine.server_addr(),
                        bytes,
                    });
                }
            }

            if let Some(cp_at) = full.next_consent_probe_at
                && now >= cp_at
            {
                if self.selected_pair.is_some() {
                    should_send_consent = true;
                    full.next_consent_probe_at = Some(now + OUTBOUND_CONSENT_INTERVAL);
                } else {
                    full.next_consent_probe_at = None;
                }
            }
        }

        for (tid, dst, raw) in retransmits_to_send {
            self.emit_stun_reply(now, tid, dst, raw, &mut poll);
        }

        if should_send_consent {
            self.send_consent_probe(now, &mut poll);
        }

        if self.mode == IceMode::Full && self.remote_creds.is_some() {
            self.drive_ta_step(now, &mut poll);
        }

        poll
    }
}

fn new_tagged_tx_id(session_tag: u32) -> TransactionId {
    let mut tail = [0u8; 8];
    random_fill(&mut tail);
    encode_tagged_transaction_id(session_tag, tail)
}

fn build_short_term_policy(
    creds: &IceCredentials,
    remote_ufrag: Option<&str>,
) -> StunIntegrityParams {
    let expected_username = remote_ufrag
        .filter(|r| !r.is_empty())
        .map(|rem| format!("{}:{}", creds.ufrag, rem));
    StunIntegrityParams::ShortTerm {
        expected_username,
        local_ufrag_prefix: Some(creds.ufrag.clone()),
        password: creds.pwd.as_bytes().to_vec(),
    }
}

fn build_role_conflict_error(tx_id: TransactionId, signing_pwd: &str) -> Vec<u8> {
    MessageBuilder::new()
        .binding()
        .error()
        .transaction_id(tx_id)
        .attr(&ErrorCode::new(ERROR_CODE_ROLE_CONFLICT))
        .expect("encode 487 ErrorCode")
        .with_short_term_integrity(signing_pwd)
        .with_fingerprint()
        .build()
        .expect("build 487 response")
        .encode()
        .expect("encode 487 response")
}
