//! Unified Sans-I/O `IceAgent` supporting both `IceMode::Lite` and `IceMode::Full`
//! (RFC 8445, RFC 8489, RFC 7675 Consent Freshness, RFC 8838 Trickle ICE, RFC 6544 ICE-TCP, and TURN Relay).

use std::{
    fmt,
    net::SocketAddr,
    time::{Duration, Instant},
};

use bytes::Bytes;
use rand::Rng;
use serde::{Deserialize, Serialize};
use stun_proto::{tx_pool::StunTransactionPool, validation::StunErrorKind};
use utils::random::random_fill;
use webrtc_formats::sdp_extension::rfc8445::{Candidate, CandidateType};

use crate::{
    ice::checklist::{Checklist, ChecklistSnapshot, LocalIceCandidate},
    transport::TransportId,
    types::{IceMode, IceServerConfig},
};

mod checks;
mod gathering;
mod stun;
mod timers;

use checks::FullTxTag;
use gathering::TurnClientSlot;
pub use stun::extract_local_ufrag;

const ICE_RESTART_GRACE_WINDOW: Duration = Duration::from_secs(10);

/// Generate a random alphanumeric ICE credential string (`ufrag` or `pwd`).
pub fn random_ice_token(len: usize) -> String {
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::rng();
    (0..len)
        .map(|_| CHARSET[rng.random_range(0..CHARSET.len())] as char)
        .collect()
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

#[derive(Clone, PartialEq, Eq)]
pub struct IceCredentials {
    pub ufrag: String,
    pub pwd: String,
}

impl std::fmt::Debug for IceCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IceCredentials").finish_non_exhaustive()
    }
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

#[derive(Clone)]
pub struct IceTransmit {
    /// Physical local socket (`UdpV4`, `UdpV6`, or `Tcp(conn_id)`) to transmit on.
    pub transport_id: TransportId,
    pub dst: SocketAddr,
    pub bytes: Bytes,
}

impl fmt::Debug for IceTransmit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IceTransmit")
            .field("transport_id", &self.transport_id)
            .field("bytes", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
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

impl fmt::Debug for IceEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalCandidateGathered(_) => f.write_str("LocalCandidateGathered"),
            Self::SelectedPairUpdated { .. } => f.write_str("SelectedPairUpdated"),
            Self::StateChanged(state) => f.debug_tuple("StateChanged").field(state).finish(),
            Self::RoleConflictFlipped(role) => {
                f.debug_tuple("RoleConflictFlipped").field(role).finish()
            }
            Self::StunRttSample(rtt) => f.debug_tuple("StunRttSample").field(rtt).finish(),
            Self::AuthFailed { kind, .. } => f
                .debug_struct("AuthFailed")
                .field("kind", kind)
                .finish_non_exhaustive(),
            Self::PreviousUfragRetired(_) => f.write_str("PreviousUfragRetired"),
            Self::EstablishTimedOut => f.write_str("EstablishTimedOut"),
            Self::ConsentExpired => f.write_str("ConsentExpired"),
        }
    }
}

/// An individual candidate or relay can fail while other routes remain usable.
#[yams_diagnostics::with_context]
#[derive(Debug, thiserror::Error)]
pub enum IceFailure {
    #[error("ICE could not encode a STUN rejection")]
    StunRejection(#[from] stun_proto::validation::StunRejectionError),
    #[context]
    #[error("ICE candidate gathering failed")]
    Gather,
    #[context]
    #[error("TURN transaction failed")]
    Transaction,
    #[context]
    #[error("TURN payload encoding failed")]
    Relay,
}

#[derive(Debug, Default)]
pub struct IcePoll {
    pub failures: Vec<IceFailure>,
    pub transmits: Vec<IceTransmit>,
    pub events: Vec<IceEvent>,
}

/// Result of feeding an incoming packet on `(transport_id, src_addr)` into `IceAgent`.
#[derive(Default)]
pub struct IcePacketOutput {
    pub poll: IcePoll,
    /// Non-STUN inner datagrams (DTLS / SRTP / SRTCP) unwrapped from a TURN `ChannelData` or `DATA` packet.
    pub unwrapped_turn_packets: Vec<(
        usize,      /* relay_idx */
        SocketAddr, /* peer_addr */
        Vec<u8>,
    )>,
}

impl fmt::Debug for IcePacketOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IcePacketOutput")
            .field("poll", &self.poll)
            .field("unwrapped_packet_count", &self.unwrapped_turn_packets.len())
            .finish_non_exhaustive()
    }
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

#[derive(Debug, Default)]
struct FullIceEngine {
    remote_candidates: Vec<Candidate>,
    checklist: Checklist,
    tx_pool: StunTransactionPool<FullTxTag>,
    turn_clients: Vec<TurnClientSlot>,
    next_ta_at: Option<Instant>,
    next_consent_probe_at: Option<Instant>,
}

pub struct IceAgent {
    mode: IceMode,
    role: IceRole,
    state: IceState,
    tie_breaker: u64,
    session_tag: u32,
    local_creds: IceCredentials,
    prev_local_creds: Option<(IceCredentials, Option<Instant>)>,
    remote_creds: Option<IceCredentials>,
    local_candidates: Vec<LocalIceCandidate>,
    udp_gather_bases: Vec<(TransportId, SocketAddr)>,
    tunnel_gather_bases: Vec<(SocketAddr, TransportId, SocketAddr, bool)>,
    relay_only: bool,
    selected_pair: Option<SelectedPair>,
    establish_timeout: Duration,
    establish_deadline: Option<Instant>,
    consent_timeout: Duration,
    last_consent_at: Option<Instant>,
    restart_count: u64,
    generation_nominated: bool,
    ice_servers: Vec<ResolvedIceServer>,
    full: Option<FullIceEngine>,
}

impl fmt::Debug for IceAgent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IceAgent")
            .field("mode", &self.mode)
            .field("role", &self.role)
            .field("state", &self.state)
            .field("relay_only", &self.relay_only)
            .field("restart_count", &self.restart_count)
            .finish_non_exhaustive()
    }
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

        let full = (config.mode == IceMode::Full).then(FullIceEngine::default);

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
            tunnel_gather_bases: Vec::new(),
            relay_only: false,
            selected_pair: None,
            establish_timeout: config.establish_timeout,
            establish_deadline: now.checked_add(config.establish_timeout),
            consent_timeout: config.consent_timeout,
            last_consent_at: None,
            restart_count: 0,
            generation_nominated: false,
            ice_servers: config.ice_servers,
            full,
        }
    }

    /// Bind the relay policy to the association, including periods with no
    /// local addresses. Only the full ICE implementation can allocate TURN.
    pub fn new_relay_only(now: Instant, config: IceAgentConfig) -> Self {
        Self {
            relay_only: true,
            ..Self::new(
                now,
                IceAgentConfig {
                    mode: IceMode::Full,
                    ..config
                },
            )
        }
    }

    pub(crate) fn is_relay_only(&self) -> bool {
        self.relay_only
    }

    pub fn mode(&self) -> IceMode {
        self.mode
    }

    pub fn ice_servers(&self) -> &[ResolvedIceServer] {
        &self.ice_servers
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

    /// Physical route for the active pair. Queued TURN datagrams have
    /// already been wrapped and must be flushed to the relay endpoint.
    pub fn selected_route(&self) -> Option<(TransportId, SocketAddr)> {
        let pair = self.selected_pair()?;
        match pair.transport_id {
            TransportId::TurnRelay(index) => self.turn_relay_endpoint(index),
            id => Some((id, pair.peer_addr)),
        }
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

    /// Whether a nomination has succeeded with the current ICE credentials.
    /// The selected pair and Completed state can outlive a credential change.
    pub fn generation_nominated(&self) -> bool {
        self.generation_nominated
    }

    pub fn consent_age(&self, now: Instant) -> Option<Duration> {
        self.last_consent_at
            .map(|t| now.saturating_duration_since(t))
    }

    pub fn local_candidates(&self) -> impl Iterator<Item = &Candidate> {
        self.local_candidates.iter().map(|c| &c.candidate)
    }

    /// Whether the previous ICE credentials are still retained for STUN.
    pub fn has_previous_credentials(&self) -> bool {
        self.prev_local_creds.is_some()
    }

    /// Absolute limit for the previous credentials, if still active and representable.
    /// A rebinding driver can snapshot it at restart to drain the previous socket
    /// even if a new check retires the credentials before the media route changes.
    pub fn previous_credentials_deadline(&self) -> Option<Instant> {
        self.prev_local_creds.as_ref().and_then(|(_, until)| *until)
    }

    pub fn active_local_ufrags(&self) -> Vec<String> {
        let mut out = vec![self.local_creds.ufrag.clone()];
        if let Some((ref prev, _)) = self.prev_local_creds {
            out.push(prev.ufrag.clone());
        }
        out
    }

    pub fn checklist_snapshot(&self) -> Option<ChecklistSnapshot> {
        self.full.as_ref().map(|f| f.checklist.snapshot())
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

    /// Initiate a client-side zero-downtime ICE Restart (RFC 8445 §4.4 / RFC 9725 §4.2) before
    /// sending the Trickle ICE `PATCH` request: rotates local `ufrag`/`pwd` (retaining old local
    /// credentials for a 10s grace window), keeps the active `selected_pair` warm for zero-drop
    /// media continuity while the HTTP `PATCH` round-trip is in flight, and clears the checklist
    /// awaiting [`Self::complete_ice_restart`] once the server's `200 OK` `sdpfrag` arrives.
    pub fn begin_ice_restart(&mut self, now: Instant) -> IceCredentials {
        let old_creds = std::mem::replace(&mut self.local_creds, IceCredentials::generate());
        self.prev_local_creds = Some((old_creds, now.checked_add(ICE_RESTART_GRACE_WINDOW)));
        self.remote_creds = None;
        self.restart_count += 1;
        self.generation_nominated = false;
        self.establish_deadline = now.checked_add(self.establish_timeout);

        if let Some(ref mut sel) = self.selected_pair {
            sel.nominated = false;
        }

        if let Some(ref mut full) = self.full {
            full.reset_checklist();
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
        let mut poll = self.add_remote_candidates(now, new_candidates);
        // Trickle may have built the checklist before the remote answer supplied credentials.
        if self
            .full
            .as_ref()
            .is_some_and(|full| full.next_ta_at.is_none() && full.checklist.has_pending_checks())
        {
            self.start_checks(now, &mut poll);
        }
        poll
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

    /// Process an inbound packet arriving on `(transport_id, src_addr)`.
    pub fn handle_packet(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        src_addr: SocketAddr,
        raw: &[u8],
    ) -> IcePacketOutput {
        let mut out = IcePacketOutput::default();

        if let Some(turn_idx) = self.turn_index(src_addr) {
            self.handle_turn_server_packet(now, turn_idx, src_addr, raw, &mut out);
            return out;
        }

        if !self.relay_only {
            self.handle_stun_packet_inner(now, transport_id, src_addr, raw, &mut out.poll);
        }
        out
    }
}
