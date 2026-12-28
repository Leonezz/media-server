use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

use bytes::Bytes;
use moq_formats::{
    primitives::{ALPN_H3, Location, MoqtVersion, RequestId, TrackAlias},
    transport::{error_codes::SessionErrorCode, params::AuthToken},
    webtransport::error_code::WT_REQUIREMENTS_NOT_MET,
};
use moq_quinn_proto::{
    Connection, ConnectionError, Dir, EndpointEvent, Event, ReadError, SendDatagramError,
    StreamEvent, StreamId, Transmit, VarInt,
};
use utils::net::BrowserOrigins;
use yams_diagnostics::{Diagnostic, Reason, ResultExt, frame};

use crate::errors::{MoqProtoError, MoqProtoResult, QuicExtension};

mod close;
mod delivery;
mod priority;
mod reliable;
mod subgroups;
mod writes;
use delivery::DeliveryWrites;
use reliable::{DeferredReset, ReliableResets};
pub use subgroups::{StoppedSubgroup, StreamProgress};

use crate::{
    moqt_engine::{
        DatagramSource, MAX_PENDING_STREAMS, MoqtControlTrace, MoqtEngineConfig, MoqtSessionEngine,
        MoqtSessionEvent, MoqtTransportAction, OutboundUniContext,
    },
    underlay_engine::{
        MoqEndpointRole, MoqUnderlayKind, UnderlayAction, UnderlayEvent, UnderlayFramingEngine,
    },
};

#[derive(Default)]
struct OutboundStreamBuffer {
    chunks: VecDeque<Bytes>,
    // A partially accepted write already owns its release counter.
    partial: Option<Bytes>,
    fin_pending: bool,
    reset: Option<DeferredReset>,
}

impl OutboundStreamBuffer {
    fn push(&mut self, data: Bytes, fin: bool) {
        if !data.is_empty() {
            self.chunks.push_back(data);
        }
        if fin {
            self.fin_pending = true;
        }
    }
}

struct PendingBiOpen {
    request_id: RequestId,
    initial_bytes: Bytes,
}

struct PendingUniOpen {
    context: OutboundUniContext,
    initial_bytes: Bytes,
    fin: bool,
}

/// Only a peer application close with the agreed success code and reason
/// denotes a completed subscription. Other close paths remain failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.label())]
pub enum ConnectionClose {
    UpstreamEnded,
    UpstreamFailed,
    GrantExpired,
    ServerShutdown,
    PeerApplication(u64),
    PeerTransport(u64),
    Transport(u64),
    VersionMismatch,
    Reset,
    IdleTimeout,
    ConnectionIdLimit,
    Local(u64),
    WebTransport(u64),
    SetupTimeout,
    SendBudget,
}

impl ConnectionClose {
    /// Keep numeric QUIC codes, never the peer's unrestricted reason bytes.
    pub fn from_error(error: &ConnectionError) -> Self {
        match error {
            ConnectionError::ApplicationClosed(close) => {
                Self::peer_application(close.error_code.into_inner(), &close.reason)
            }
            ConnectionError::ConnectionClosed(close) => {
                Self::PeerTransport(close.error_code.into())
            }
            ConnectionError::TransportError(e) => Self::Transport(e.code.into()),
            ConnectionError::VersionMismatch => Self::VersionMismatch,
            ConnectionError::Reset => Self::Reset,
            ConnectionError::TimedOut => Self::IdleTimeout,
            ConnectionError::CidsExhausted => Self::ConnectionIdLimit,
            ConnectionError::LocallyClosed => Self::Local(0),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::UpstreamEnded => "moq.upstream_ended",
            Self::UpstreamFailed => "moq.upstream_failed",
            Self::GrantExpired => "moq.grant_expired",
            Self::ServerShutdown => "moq.server_shutdown",
            Self::PeerApplication(_) => "moq.peer_application",
            Self::PeerTransport(_) => "moq.peer_transport",
            Self::Transport(_) => "moq.transport",
            Self::VersionMismatch => "moq.version_mismatch",
            Self::Reset => "moq.reset",
            Self::IdleTimeout => "moq.idle_timeout",
            Self::ConnectionIdLimit => "moq.connection_id_limit",
            Self::Local(_) => "moq.local_close",
            Self::WebTransport(_) => "moq.webtransport_close",
            Self::SetupTimeout => "moq.setup_timeout",
            Self::SendBudget => "moq.send_budget",
        }
    }

    pub fn status(self) -> Option<u64> {
        match self {
            Self::PeerApplication(code)
            | Self::PeerTransport(code)
            | Self::Transport(code)
            | Self::Local(code)
            | Self::WebTransport(code) => Some(code),
            _ => None,
        }
    }

    pub fn reason(self) -> Reason {
        let label = Reason::new(self.label());
        match self.status() {
            Some(code) => label.field("status", code),
            None => label,
        }
    }

    fn peer_application(code: u64, reason: &[u8]) -> Self {
        match (code, reason) {
            (0, b"upstream_ended") => Self::UpstreamEnded,
            (0, b"upstream_failed") => Self::UpstreamFailed,
            (0, b"grant_expired") => Self::GrantExpired,
            (0, b"server_shutdown") => Self::ServerShutdown,
            _ => Self::PeerApplication(code),
        }
    }
}

#[derive(Debug, Default)]
pub struct DriverPoll {
    /// The first local protocol or transport failure is transferred once, alongside its close.
    pub failure: Option<MoqProtoError>,
    pub endpoint_events: Vec<EndpointEvent>,
    pub moqt_events: Vec<MoqtSessionEvent>,
    pub control_traces: Vec<MoqtControlTrace>,
    pub next_timeout: Option<Instant>,
    pub close_reason: Option<ConnectionClose>,
    pub stopped_subgroups: Vec<StoppedSubgroup>,
    /// Server decision for this turn's CONNECT. A 2xx still awaits stream credit.
    pub server_connect_status: Option<u16>,
}

// Keep readable streams queued across turns. Quinn only guarantees an edge
// when new data arrives, so a budget cut must schedule its own continuation.
const STREAMS_PER_DIRECTION: usize = 16;
const STREAM_READ_BYTES: usize = 64 * 1024;
const STREAM_READ_CHUNKS: usize = 32;
const EVENTS_PER_TURN: usize = 128;

// Include blocked opens, FINs awaiting acknowledgement, and chunks queued
// behind QUIC flow control. Bound tiny writes independently of their payloads.
const MAX_PENDING_CHUNKS: usize = 16384;

fn within_send_budget(streams: usize, chunks: impl Iterator<Item = usize>) -> bool {
    let mut remaining = crate::moqt_engine::MAX_QUEUED_STREAM_BYTES;
    if streams > MAX_PENDING_STREAMS {
        return false;
    }
    for (index, bytes) in chunks.enumerate() {
        if index >= MAX_PENDING_CHUNKS || bytes > remaining {
            return false;
        }
        remaining -= bytes;
    }
    true
}

#[derive(Default)]
struct ReadQueue {
    ids: HashSet<StreamId>,
    bi: VecDeque<StreamId>,
    uni: VecDeque<StreamId>,
    accept_bi: bool,
    accept_uni: bool,
    datagrams: bool,
    resume_at: Option<Instant>,
}

impl ReadQueue {
    fn insert(&mut self, id: StreamId) {
        if self.ids.insert(id) {
            match id.dir() {
                Dir::Bi => self.bi.push_back(id),
                Dir::Uni => self.uni.push_back(id),
            }
        }
    }

    fn batch(&mut self) -> Vec<StreamId> {
        let control = self.bi.drain(..self.bi.len().min(STREAMS_PER_DIRECTION));
        let data = self.uni.drain(..self.uni.len().min(STREAMS_PER_DIRECTION));
        control
            .chain(data)
            .inspect(|id| {
                self.ids.remove(id);
            })
            .collect()
    }
}

/// Unified Sans-I/O driver coupling `moq_quinn_proto::Connection` + [`UnderlayFramingEngine`] + [`MoqtSessionEngine`]
/// symmetrically for both server and client endpoints, with full QUIC flow-control backpressure buffering
/// (`Blocked` -> `Writable`) and stream-limit queuing.
pub struct QuicMoqConnectionDriver {
    role: MoqEndpointRole,
    conn: Connection,
    wt_path_prefix: String,
    browser_origins: BrowserOrigins,
    client_authority: String,
    client_path: String,
    client_setup_auth: Option<AuthToken>,
    record_wire_traces: bool,
    moqt_cfg: MoqtEngineConfig,
    underlay: Option<UnderlayFramingEngine>,
    moqt: Option<MoqtSessionEngine>,
    alpn_string: String,

    reads: ReadQueue,
    send_buffers: HashMap<StreamId, OutboundStreamBuffer>,
    delivery: DeliveryWrites,
    reliable: ReliableResets,
    pending_h3_ctrl_uni: Option<Bytes>,
    pending_client_wt_connect_bi: Option<Bytes>,
    pending_bi_opens: VecDeque<PendingBiOpen>,
    pending_uni_opens: VecDeque<PendingUniOpen>,

    setup_deadline: Option<Instant>,
    closing: Option<close::Closing>,
    close_reason: Option<ConnectionClose>,
    failure: Option<MoqProtoError>,
}

impl QuicMoqConnectionDriver {
    /// Construct a server-role connection driver.
    pub fn new(
        now: Instant,
        conn: Connection,
        wt_path_prefix: impl Into<String>,
        moqt_cfg: MoqtEngineConfig,
    ) -> Self {
        let mut driver = Self {
            role: MoqEndpointRole::Server,
            conn,
            wt_path_prefix: wt_path_prefix.into(),
            browser_origins: BrowserOrigins::Any,
            client_authority: String::new(),
            client_path: String::new(),
            client_setup_auth: None,
            record_wire_traces: false,
            setup_deadline: now.checked_add(moqt_cfg.setup_timeout),
            moqt_cfg,
            underlay: None,
            moqt: None,
            alpn_string: String::new(),
            reads: ReadQueue::default(),
            send_buffers: HashMap::new(),
            delivery: DeliveryWrites::default(),
            reliable: ReliableResets::default(),
            pending_h3_ctrl_uni: None,
            pending_client_wt_connect_bi: None,
            pending_bi_opens: VecDeque::new(),
            pending_uni_opens: VecDeque::new(),
            closing: None,
            close_reason: None,
            failure: None,
        };
        if driver.setup_deadline.is_none() {
            driver.close(
                now,
                SessionErrorCode::InternalError.to_code(),
                "invalid MoQ setup timeout",
            );
        }
        driver
    }

    pub fn with_browser_origins(mut self, origins: BrowserOrigins) -> Self {
        self.browser_origins = origins;
        self
    }

    /// Construct a client-role connection driver.
    pub fn new_client(
        now: Instant,
        conn: Connection,
        authority: impl Into<String>,
        path: impl Into<String>,
        setup_auth_token: Option<AuthToken>,
        record_wire_traces: bool,
        moqt_cfg: MoqtEngineConfig,
    ) -> Self {
        Self {
            role: MoqEndpointRole::Client,
            client_authority: authority.into(),
            client_path: path.into(),
            client_setup_auth: setup_auth_token,
            record_wire_traces,
            ..Self::new(now, conn, String::new(), moqt_cfg)
        }
    }

    pub const fn role(&self) -> MoqEndpointRole {
        self.role
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn moqt_mut(&mut self) -> Option<&mut MoqtSessionEngine> {
        if self.closing.is_some() {
            return None;
        }
        self.moqt.as_mut()
    }

    pub fn moqt(&self) -> Option<&MoqtSessionEngine> {
        self.moqt.as_ref()
    }

    pub fn underlay_kind(&self) -> Option<MoqUnderlayKind> {
        self.underlay.as_ref().map(UnderlayFramingEngine::kind)
    }

    pub fn alpn(&self) -> &str {
        &self.alpn_string
    }

    pub fn negotiated_version(&self) -> Option<MoqtVersion> {
        self.underlay
            .as_ref()
            .and_then(UnderlayFramingEngine::negotiated_version)
    }

    pub fn rtt(&self) -> Duration {
        self.conn.rtt()
    }

    /// Allow a peer to receive a bootstrap group, select tracks and send the
    /// corresponding SUBSCRIBEs independently of the group's FIN ACK. Use two
    /// round trips, each at least QUIC's default maximum ACK delay (25 ms).
    /// The session arms this window once and retains its own hard drain cap.
    pub fn subscription_handoff_window(&self) -> Duration {
        self.rtt().max(Duration::from_millis(25)).saturating_mul(2)
    }

    pub fn stream_progress(&self) -> StreamProgress {
        self.delivery.subgroups.progress()
    }

    /// Includes queued opens, reliable media (subgroups and FETCH/Fill)
    /// and final request replies through FIN or reliable reset acknowledgement. An unrelated
    /// idle request or a live control stream is not an outstanding delivery.
    pub fn has_pending_delivery(&self) -> bool {
        self.delivery.pending()
            || !self.reliable.awaiting_ack.is_empty()
            || self.send_buffers.values().any(|buf| buf.reset.is_some())
            || self
                .pending_uni_opens
                .iter()
                .any(|item| !matches!(item.context, OutboundUniContext::Control))
            || self
                .moqt
                .as_ref()
                .is_some_and(MoqtSessionEngine::has_queued_delivery_actions)
    }

    pub fn is_video_group_window_full(&self) -> bool {
        self.moqt
            .as_ref()
            .is_some_and(MoqtSessionEngine::is_video_group_window_full)
    }

    fn pending_send_streams(&self) -> usize {
        self.send_buffers.len()
            + self.delivery.unacknowledged_fins()
            + self.reliable.awaiting_ack.len()
            + self.pending_bi_opens.len()
            + self.pending_uni_opens.len()
    }

    /// Soft backpressure watermark below [`Self::within_send_budget`] so application producers
    /// pause reading input frames instead of overflowing the hard QUIC send queue limit.
    pub fn can_accept_application_send(&self) -> bool {
        if self.close_reason.is_some() || self.pending_send_streams() >= MAX_PENDING_STREAMS / 2 {
            return false;
        }
        let max_bytes = crate::moqt_engine::MAX_QUEUED_STREAM_BYTES / 4;
        let max_chunks = MAX_PENDING_CHUNKS / 2;
        let mut remaining = max_bytes;
        let chunks = self
            .send_buffers
            .values()
            .flat_map(|buf| buf.partial.iter().chain(&buf.chunks).map(Bytes::len))
            .chain(self.pending_bi_opens.iter().map(|p| p.initial_bytes.len()))
            .chain(self.pending_uni_opens.iter().map(|p| p.initial_bytes.len()))
            .chain(
                self.moqt
                    .iter()
                    .flat_map(MoqtSessionEngine::pending_subgroup_bytes),
            );
        for (index, bytes) in chunks.enumerate() {
            if index >= max_chunks || bytes > remaining {
                return false;
            }
            remaining -= bytes;
        }
        true
    }

    pub fn close(&mut self, now: Instant, code: u64, reason: &str) {
        if self.close_reason.is_some() {
            return;
        }
        if let Some(id) = self.active_connect() {
            self.close_wt_session(now, id, code, reason);
            return;
        }
        self.close_quic(now, code, reason);
        self.close_reason = Some(ConnectionClose::Local(code));
    }

    fn close_quic(&mut self, now: Instant, code: u64, reason: &str) {
        self.setup_deadline = None;
        self.conn.close(
            now,
            VarInt::from_u64(code).unwrap_or(VarInt::MAX),
            Bytes::copy_from_slice(reason.as_bytes()),
        );
    }

    fn close_webtransport(&mut self, now: Instant, code: u64, reason: &str) {
        if self.close_reason.is_none() {
            self.close_quic(now, code, reason);
            self.close_reason = Some(ConnectionClose::WebTransport(code));
        }
    }

    fn release_underlay_stream(&mut self, now: Instant, id: StreamId) -> bool {
        if let Some(code) = self.underlay.as_mut().and_then(|ul| ul.release_stream(id)) {
            self.close_webtransport(
                now,
                code,
                "HTTP/3 critical stream or WebTransport session ended",
            );
            return true;
        }
        false
    }

    // The absolute clock starts at connection creation and includes TLS and
    // Extended CONNECT. Never let a late readable SETUP disarm it.
    fn begin_turn(&mut self, now: Instant) -> bool {
        self.settle_wt_close(now);
        // One monotonic input drives all the connection events in this turn.
        if let Some(moqt) = &mut self.moqt {
            moqt.set_now(now);
        }
        if self.setup_deadline.is_some_and(|deadline| now >= deadline) {
            // An explicit local close already queued by the owning session wins.
            if self.moqt.as_ref().is_some_and(MoqtSessionEngine::is_closed) {
                self.pump_moqt_actions(now);
            } else {
                self.close(
                    now,
                    SessionErrorCode::ControlMessageTimeout.to_code(),
                    "MOQT SETUP handshake timed out",
                );
                self.close_reason = Some(ConnectionClose::SetupTimeout);
            }
        }
        self.close_reason.is_none() || self.closing.is_some()
    }

    pub fn handle_connection_event(&mut self, now: Instant, ev: moq_quinn_proto::ConnectionEvent) {
        if self.begin_turn(now) {
            self.conn.handle_event(ev);
        }
    }

    pub fn handle_timeout(&mut self, now: Instant) {
        if !self.begin_turn(now) {
            return;
        }
        self.conn.handle_timeout(now);
        if self.closing.is_some() {
            return;
        }
        self.expire_subgroup_acks(now);
        if let Some(moqt) = &mut self.moqt {
            // drive() settles the media timers after consuming ready reads.
            moqt.begin_turn(now);
        }
        self.pump_moqt_actions(now);
    }

    /// Poll next outgoing UDP datagram transmit from `moq_quinn_proto::Connection`.
    pub fn poll_transmit(
        &mut self,
        now: Instant,
        max_datagrams: usize,
        buf: &mut Vec<u8>,
    ) -> Option<Transmit> {
        self.begin_turn(now);
        buf.clear();
        self.conn.poll_transmit(now, max_datagrams, buf)
    }

    /// Advance all Sans-I/O state machines (`Connection` -> `Underlay` -> `MoqtSessionEngine` -> `Connection`)
    /// until quiescence and return high-level [`MoqtSessionEvent`]s and the earliest timer deadline.
    pub fn drive(&mut self, now: Instant) -> DriverPoll {
        if !self.begin_turn(now) {
            return DriverPoll {
                close_reason: self.close_reason,
                failure: self.failure.take(),
                endpoint_events: std::iter::from_fn(|| self.conn.poll_endpoint_events()).collect(),
                ..DriverPoll::default()
            };
        }
        // All receive streams processed in this pass share the same monotonic
        // clock. Continuous network activity must not starve a group deadline.
        if let Some(engine) = &mut self.moqt {
            engine.begin_turn(now);
        }
        // Credit may arrive after the application cancelled a request. Drop its
        // queued open before handling StreamEvent::Available or sending any bytes.
        if let Some(engine) = &self.moqt {
            self.pending_bi_opens
                .retain(|item| engine.awaiting_request_stream(item.request_id));
        }
        let mut out = DriverPoll::default();

        // 1. Drain `moq_quinn_proto::Connection` events
        self.reads.resume_at = None;
        for i in 0..EVENTS_PER_TURN {
            if self.close_reason.is_some() && self.closing.is_none() {
                break;
            }
            let Some(ev) = self.conn.poll() else { break };
            if i + 1 == EVENTS_PER_TURN {
                self.reads.resume_at = Some(now);
            }
            match ev {
                Event::HandshakeDataReady | Event::HandshakeConfirmed | Event::PathUpdated => {}
                Event::Connected => {
                    self.init_underlay_after_handshake(now);
                }
                Event::ConnectionLost { reason } => {
                    self.closing = None;
                    // On h3 only CONNECT carries a MOQT application result.
                    // An HTTP/3 connection error cannot signal a clean EOF.
                    let wt = self.underlay_kind() == Some(MoqUnderlayKind::WebTransport);
                    self.close_reason.get_or_insert_with(|| match &reason {
                        ConnectionError::ApplicationClosed(close) if wt => {
                            ConnectionClose::WebTransport(close.error_code.into_inner())
                        }
                        _ => ConnectionClose::from_error(&reason),
                    });
                }
                Event::Stream(sev) => match sev {
                    StreamEvent::Opened { dir } => match dir {
                        Dir::Bi => self.reads.accept_bi = true,
                        Dir::Uni => self.reads.accept_uni = true,
                    },
                    StreamEvent::Readable { id } => self.reads.insert(id),
                    StreamEvent::Writable { id } => {
                        self.flush_stream(now, id);
                    }
                    StreamEvent::Available { dir } => match dir {
                        Dir::Bi => self.try_open_queued_bi_streams(now),
                        // Pump after pending subgroup cancellations have run.
                        Dir::Uni => {}
                    },
                    StreamEvent::Finished { id } => {
                        if let Some(ul) = &mut self.underlay {
                            ul.release_send(id);
                        }
                        self.reliable.prefixes.remove(&id);
                        if let Some(request_id) = self.delivery.acknowledged(id)
                            && let Some(moqt) = &mut self.moqt
                        {
                            moqt.notify_fetch_finished(request_id);
                        }
                    }
                    StreamEvent::Stopped { id, error_code } => {
                        self.stop_outbound(now, id, Some(error_code))
                    }
                },
                Event::DatagramReceived => self.reads.datagrams = self.close_reason.is_none(),
                Event::DatagramsUnblocked => {}
                // Quinn may add further advisory connection events.
                _ => {}
            }
        }

        // A FIN acknowledgement in this event batch wins over a timer
        // with the same timestamp. A pending expiry cannot revive a stream.
        self.expire_subgroup_acks(now);
        self.poll_resets(now);

        // 2. A stream can be readable before TLS reports Connected. Leave
        // early bytes in Quinn until ALPN and the peer transport parameters
        // are known. Connected will wake the driver without a polling loop.
        if self.underlay.is_some() && (self.close_reason.is_none() || self.closing.is_some()) {
            self.drain_inbound(now);
        }
        self.settle_wt_close(now);

        // 3. A later read in this drive may cancel an earlier request. Deliver
        // application events only after all chunks (including FIN) are processed.
        if let Some(engine) = &mut self.moqt {
            engine.finish_turn();
        }
        self.pump_moqt_actions(now);
        if self.close_reason.is_none() && !self.within_send_budget() {
            self.close(
                now,
                SessionErrorCode::InternalError.to_code(),
                "QUIC send queue full",
            );
            self.close_reason = Some(ConnectionClose::SendBudget);
        }
        if let Some(moqt) = &mut self.moqt {
            let events = moqt.drain_events();
            if self.closing.is_none() || moqt.is_closed() {
                out.moqt_events = events;
            }
            if self.record_wire_traces {
                out.control_traces = moqt.drain_wire_traces();
            }
        }

        // 4. Collect EndpointEvents to feed back into `moq_quinn_proto::Endpoint`
        while let Some(ep_ev) = self.conn.poll_endpoint_events() {
            out.endpoint_events.push(ep_ev);
        }

        if self.close_reason.is_some()
            || self
                .moqt
                .as_ref()
                .is_some_and(MoqtSessionEngine::is_setup_completed)
        {
            self.setup_deadline = None;
        }

        // 5. Compute earliest next timeout across QUIC and MOQT engines
        out.next_timeout = self.next_timeout();
        out.close_reason = self.reported_close();
        out.failure = self.failure.take();
        out.stopped_subgroups = self.delivery.subgroups.take_stopped();
        out.server_connect_status = self
            .underlay
            .as_mut()
            .and_then(|ul| ul.take_server_connect_status());
        out
    }

    /// Query only after the caller has polled all transmits for this turn.
    /// Sending a packet can arm a new loss recovery or pacing deadline.
    pub fn next_timeout(&mut self) -> Option<Instant> {
        let quic = self.conn.poll_timeout();
        if let Some(deadline) = self.close_deadline() {
            return quic
                .into_iter()
                .chain(self.reads.resume_at)
                .chain([deadline])
                .min();
        }
        let moqt = self.moqt.as_ref().and_then(MoqtSessionEngine::next_timeout);
        quic.into_iter()
            .chain(moqt)
            .chain(self.delivery.subgroups.next_timeout())
            .chain(self.setup_deadline)
            .chain(self.reads.resume_at)
            .min()
    }

    fn init_underlay_after_handshake(&mut self, now: Instant) {
        if self.underlay.is_some() {
            return;
        }
        let alpn = self.conn.crypto_session().handshake_data().and_then(|hs| {
            hs.downcast_ref::<moq_quinn_proto::crypto::rustls::HandshakeData>()
                .and_then(|d| d.protocol.clone())
        });
        let max_datagram_size = self.conn.datagrams().max_size();
        self.negotiate_underlay(now, alpn.as_deref(), max_datagram_size);
    }

    /// Both local TLS builders enable DATAGRAM. Require usable peer credit
    /// before sending HTTP/3 SETTINGS or starting a raw MOQT session (§6).
    fn negotiate_underlay(
        &mut self,
        now: Instant,
        alpn: Option<&[u8]>,
        max_datagram_size: Option<usize>,
    ) {
        let Some(alpn_bytes) = alpn else {
            self.failure = Some(MoqProtoError::Protocol(
                "no application protocol negotiated",
            ));
            self.close(
                now,
                SessionErrorCode::ProtocolViolation.to_code(),
                "missing ALPN",
            );
            return;
        };
        // The native WT client offers only draft-17. A server must wait for
        // HTTP/3 SETTINGS before it knows which version the browser offered.
        let missing = if max_datagram_size.is_none_or(|n| n == 0) {
            Some(QuicExtension::Datagram)
        } else if self.role == MoqEndpointRole::Client
            && alpn_bytes == ALPN_H3
            && !self.conn.peer_supports_reset_stream_at()
        {
            Some(QuicExtension::ResetStreamAt)
        } else {
            None
        };
        if let Some(extension) = missing {
            self.failure = Some(MoqProtoError::MissingQuicExtension(extension));
            if alpn_bytes == ALPN_H3 {
                self.close_webtransport(now, WT_REQUIREMENTS_NOT_MET, extension.missing_reason());
            } else {
                self.close(
                    now,
                    SessionErrorCode::ProtocolViolation.to_code(),
                    extension.missing_reason(),
                );
            }
            return;
        }
        let ul_res = match self.role {
            MoqEndpointRole::Server => UnderlayFramingEngine::from_alpn(
                alpn_bytes,
                &self.wt_path_prefix,
                self.conn.peer_supports_reset_stream_at(),
            )
            .map(|engine| engine.with_browser_origins(self.browser_origins.clone())),
            MoqEndpointRole::Client => UnderlayFramingEngine::new_client_from_alpn(
                alpn_bytes,
                &self.client_authority,
                &self.client_path,
            ),
        };

        match ul_res {
            Ok(mut ul) => {
                self.alpn_string = String::from_utf8_lossy(alpn_bytes).into_owned();
                let poll = ul.on_connection_established();
                self.underlay = Some(ul);
                self.apply_underlay_poll(now, poll);
            }
            Err(e) => {
                self.failure = Some(MoqProtoError::decode(e, "moq.alpn"));
                self.close(
                    now,
                    SessionErrorCode::ProtocolViolation.to_code(),
                    "unsupported ALPN",
                );
            }
        }
    }

    fn drain_inbound(&mut self, now: Instant) {
        for (dir, mut more) in [
            (Dir::Bi, self.reads.accept_bi),
            (Dir::Uni, self.reads.accept_uni),
        ] {
            if !more {
                continue;
            }
            for _ in 0..STREAMS_PER_DIRECTION {
                let Some(id) = self.conn.streams().accept(dir) else {
                    more = false;
                    break;
                };
                self.reads.insert(id);
            }
            match dir {
                Dir::Bi => self.reads.accept_bi = more,
                Dir::Uni => self.reads.accept_uni = more,
            }
        }

        // Reserve a separate share for each stream direction.
        for sid in self.reads.batch() {
            if self.close_reason.is_some() && self.closing.is_none() {
                break;
            }
            self.drain_readable_stream(now, sid);
        }
        if self.reads.datagrams {
            for _ in 0..EVENTS_PER_TURN {
                if self.close_reason.is_some() {
                    break;
                }
                let Some(dgram) = self.conn.datagrams().recv() else {
                    self.reads.datagrams = false;
                    break;
                };
                self.on_raw_datagram(now, dgram);
            }
        }
        if self.reads.datagrams
            || self.reads.accept_bi
            || self.reads.accept_uni
            || !self.reads.ids.is_empty()
        {
            self.reads.resume_at = Some(now);
        }
    }

    fn drain_readable_stream(&mut self, now: Instant, sid: StreamId) {
        let mut reset = None;
        let mut chunks_collected: Vec<(Bytes, bool)> = Vec::new();
        {
            let mut recv = self.conn.recv_stream(sid);
            if let Ok(mut chunks) = recv.read(true) {
                let mut remaining = STREAM_READ_BYTES;
                for index in 0..STREAM_READ_CHUNKS {
                    match chunks.next(remaining) {
                        Ok(Some(chunk)) => {
                            remaining -= chunk.bytes.len();
                            chunks_collected.push((chunk.bytes, false));
                            if remaining == 0 || index + 1 == STREAM_READ_CHUNKS {
                                // Probe FIN at the budget boundary without consuming any
                                // of the next turn's data. Quinn returns an empty chunk if
                                // more bytes are already buffered.
                                match chunks.next(0) {
                                    Ok(None) => chunks_collected.push((Bytes::new(), true)),
                                    Ok(Some(_)) => self.reads.insert(sid),
                                    Err(ReadError::Reset {
                                        error_code: code, ..
                                    }) => reset = Some(code),
                                    Err(ReadError::Blocked) => {}
                                }
                                break;
                            }
                        }
                        Ok(None) => {
                            chunks_collected.push((Bytes::new(), true));
                            break;
                        }
                        Err(ReadError::Blocked) => break,
                        Err(ReadError::Reset {
                            error_code: code, ..
                        }) => {
                            reset = Some(code);
                            break;
                        }
                    }
                }
                let _ = chunks.finalize();
            }
        }

        // A RESET can follow several complete records in this same read.
        // Preserve that prefix before retiring the data stream. A reset
        // request stream, in contrast, never starts a new application action.
        if reset.is_some() && sid.dir() == Dir::Bi {
            chunks_collected.clear();
        }
        for (bytes, fin) in chunks_collected {
            if self.close_reason.is_some() && self.closing.is_none() {
                break;
            }
            let Some(ul) = &mut self.underlay else {
                continue;
            };
            let poll = ul.handle_stream_data(sid, &bytes, fin);
            let rejected = poll.actions.iter().any(|action| {
                matches!(action, UnderlayAction::RejectStream { stream_id, .. } if *stream_id == sid)
            });
            self.apply_underlay_poll(now, poll);
            if fin {
                self.peer_connect_finished(sid);
            }
            if rejected {
                return;
            }
        }
        if let Some(code) = reset
            && !self.wt_reset(now, sid, code)
            && self.close_reason.is_none()
        {
            let code = self.decode_stream_error(code);
            if !self.release_underlay_stream(now, sid)
                && let Some(moqt) = &mut self.moqt
            {
                moqt.handle_stream_reset(sid, code);
            }
        }
        // Process the complete read batch before acknowledging STOP_SENDING.
        // Buffered tail chunks from this turn must still see the retired ID.
        self.pump_moqt_actions(now);
    }

    fn on_raw_datagram(&mut self, now: Instant, dgram: Bytes) {
        let Some(ul) = &mut self.underlay else {
            return;
        };
        let poll = ul.handle_datagram(dgram);
        self.apply_underlay_poll(now, poll);
    }

    fn apply_underlay_poll(&mut self, now: Instant, poll: crate::underlay_engine::UnderlayPoll) {
        for act in poll.actions {
            if let UnderlayAction::RejectStream {
                stream_id,
                code: moq_formats::webtransport::error_code::H3_MESSAGE_ERROR,
            } = &act
                && let Some(error) = poll.failure
            {
                self.reject_connect(now, *stream_id, error);
                return;
            }
            if self.close_reason.is_some() && !matches!(act, UnderlayAction::RejectStream { .. }) {
                return;
            }
            match act {
                UnderlayAction::OpenH3ControlUni { initial_bytes } => {
                    if let Some(sid) = self.conn.streams().open(Dir::Uni) {
                        self.open_h3_control(now, sid, initial_bytes);
                    } else {
                        self.pending_h3_ctrl_uni = Some(initial_bytes);
                    }
                }
                UnderlayAction::OpenClientWtConnectBi { initial_bytes } => {
                    if let Some(sid) = self.conn.streams().open(Dir::Bi) {
                        let _ = self.conn.send_stream(sid).set_priority(i32::MAX);
                        if let Some(ul) = &mut self.underlay {
                            ul.register_client_wt_connect_stream(sid);
                        }
                        self.enqueue_stream_write(now, sid, initial_bytes, false);
                    } else {
                        self.pending_client_wt_connect_bi = Some(initial_bytes);
                    }
                }
                UnderlayAction::WriteRawQuicStream {
                    stream_id,
                    bytes,
                    fin,
                } => {
                    self.enqueue_stream_write(now, stream_id, bytes, fin);
                }
                UnderlayAction::RejectStream { stream_id, code } => {
                    // These are HTTP/3 stream errors, prior to MOQT dispatch.
                    let code = VarInt::from_u64(code).unwrap_or(VarInt::MAX);
                    let _ = self.conn.recv_stream(stream_id).stop(code);
                    if stream_id.dir() == Dir::Bi {
                        // No WT prefix is sent on the response direction.
                        self.submit_reset(now, stream_id, code);
                    }
                    self.release_underlay_stream(now, stream_id);
                }
                UnderlayAction::CloseConnection { code, reason } => {
                    if self.close_reason.is_none() {
                        self.failure = poll.failure;
                        self.close_webtransport(now, code, &reason);
                    }
                    return;
                }
            }
        }

        for ev in poll.events {
            if self.close_reason.is_some() && !matches!(ev, UnderlayEvent::SessionClosed { .. }) {
                return;
            }
            match ev {
                UnderlayEvent::SessionReady { kind, version } => {
                    if self.moqt.is_none() {
                        let engine = match self.role {
                            MoqEndpointRole::Server => MoqtSessionEngine::try_new(
                                now,
                                kind,
                                version,
                                self.moqt_cfg.clone(),
                            ),
                            MoqEndpointRole::Client => MoqtSessionEngine::try_new_client(
                                now,
                                kind,
                                version,
                                Some(self.client_authority.clone()),
                                Some(self.client_path.clone()),
                                self.client_setup_auth.take(),
                                self.record_wire_traces,
                                self.moqt_cfg.clone(),
                            ),
                        };
                        match engine {
                            Ok(engine) => self.moqt = Some(engine),
                            Err(error) => {
                                self.failure = Some(error);
                                self.close(
                                    now,
                                    SessionErrorCode::InternalError.to_code(),
                                    "could not initialize MOQT session",
                                );
                                return;
                            }
                        }
                    }
                }
                UnderlayEvent::AppBiStreamData {
                    stream_id,
                    data,
                    fin,
                } => {
                    if let Some(moqt) = &mut self.moqt {
                        moqt.handle_bi_stream_data(stream_id, &data, fin);
                    }
                }
                UnderlayEvent::AppUniStreamData {
                    stream_id,
                    data,
                    fin,
                } => {
                    if let Some(moqt) = &mut self.moqt {
                        moqt.handle_uni_stream_data(stream_id, &data, fin);
                    }
                }
                UnderlayEvent::AppDatagram { data } => {
                    if let Some(moqt) = &mut self.moqt {
                        moqt.handle_datagram(data);
                    }
                }
                UnderlayEvent::SessionClosed {
                    stream_id,
                    code,
                    reason,
                } => {
                    self.peer_wt_close(now, stream_id, code, &reason);
                    return;
                }
            }
        }
    }

    fn pump_moqt_actions(&mut self, now: Instant) {
        if self.close_reason.is_some() {
            return;
        }
        let mut actions = self
            .moqt
            .as_mut()
            .map(MoqtSessionEngine::drain_actions)
            .unwrap_or_default();
        loop {
            for act in actions {
                if self.close_reason.is_some() {
                    return;
                }
                match act {
                    MoqtTransportAction::OpenBiRequestStream {
                        request_id,
                        initial_bytes,
                    } => {
                        self.pending_bi_opens.push_back(PendingBiOpen {
                            request_id,
                            initial_bytes,
                        });
                        self.try_open_queued_bi_streams(now);
                        if self.close_reason.is_none()
                            && self
                                .pending_bi_opens
                                .back()
                                .is_some_and(|p| p.request_id == request_id)
                            && self
                                .moqt
                                .as_mut()
                                .is_some_and(|m| m.skip_blocked_publish(request_id))
                        {
                            self.pending_bi_opens.pop_back();
                        }
                    }
                    MoqtTransportAction::OpenUniDataStream {
                        context,
                        initial_bytes,
                        fin,
                    } => {
                        self.pending_uni_opens.push_back(PendingUniOpen {
                            context,
                            initial_bytes,
                            fin,
                        });
                    }
                    MoqtTransportAction::WriteStream {
                        stream_id,
                        bytes,
                        fin,
                    } => {
                        if self.reset_in_progress(stream_id) {
                            continue;
                        }
                        self.delivery.track_write(self.role, stream_id, &bytes, fin);
                        self.enqueue_stream_write(now, stream_id, bytes, fin);
                    }
                    MoqtTransportAction::SetStreamPriority {
                        stream_id,
                        priority,
                    } => {
                        // A closed send half has nothing left to schedule. The
                        // associated write handles ClosedStream and retires its buffer.
                        let _ = self.conn.send_stream(stream_id).set_priority(priority);
                    }
                    MoqtTransportAction::SetPendingSubgroupPriority {
                        track_alias,
                        subscriber,
                    } => {
                        for pending in &mut self.pending_uni_opens {
                            if let OutboundUniContext::Subgroup { key, priority, .. } =
                                &mut pending.context
                                && key.track_alias == track_alias
                            {
                                priority.subscriber = subscriber;
                            }
                        }
                    }
                    MoqtTransportAction::ResetStream { stream_id, code } => {
                        self.reset_outbound(now, stream_id, code);
                    }
                    MoqtTransportAction::CancelPendingSubgroup { key } => {
                        self.abandon_pending(|ctx| {
                            matches!(ctx,
                                OutboundUniContext::Subgroup { key: pending, .. } if *pending == key
                            )
                        });
                    }
                    MoqtTransportAction::CancelFetch { request_id } => {
                        self.cancel_fetch(now, request_id);
                    }
                    MoqtTransportAction::FailFetch { request_id } => {
                        self.fail_fetch(now, request_id);
                    }
                    MoqtTransportAction::StopSending { stream_id, code } => {
                        let Some(code) = self.checked_stream_error(now, code) else {
                            return;
                        };
                        let _ = self.conn.recv_stream(stream_id).stop(code);
                        // Quinn consumes subsequent FIN/RESET internally once stopped.
                        self.release_underlay_stream(now, stream_id);
                        if let Some(moqt) = &mut self.moqt {
                            moqt.notify_inbound_stopped(stream_id);
                        }
                    }
                    MoqtTransportAction::SendDatagram {
                        source,
                        track_alias,
                        location,
                        bytes,
                    } => {
                        // A terminal read may have queued a close behind this object.
                        if self.close_reason.is_some()
                            || self.moqt.as_ref().is_some_and(MoqtSessionEngine::is_closed)
                        {
                            continue;
                        }
                        if let Err(error) = self.send_datagram(source, track_alias, location, bytes)
                        {
                            self.failure = Some(error);
                            self.close(
                                now,
                                SessionErrorCode::InternalError.to_code(),
                                "MoQ datagram send failed",
                            );
                            return;
                        }
                    }
                    MoqtTransportAction::CloseSession { code, reason } => {
                        if self.close_reason.is_none() {
                            self.failure =
                                self.moqt.as_mut().and_then(MoqtSessionEngine::take_failure);
                            self.close(now, code.to_code(), &reason);
                        }
                        return;
                    }
                }
            }
            // An entire batch of GOPs may have been produced before QUIC gets
            // a turn. Cancel stale opens first: once the engine forgot the
            // subgroup, it could never enqueue a FIN for an opened stream.
            self.try_open_queued_uni_streams(now);
            let Some(engine) = &mut self.moqt else { break };
            actions = engine.drain_actions();
            if actions.is_empty() {
                break;
            }
        }
    }

    fn send_datagram(
        &mut self,
        source: DatagramSource,
        alias: TrackAlias,
        location: Location,
        bytes: Bytes,
    ) -> MoqProtoResult<()> {
        let underlay = self.underlay.as_ref();
        let context = |operation, bytes: usize| {
            frame!(
                operation,
                underlay = underlay.map_or("none", |ul| ul.kind().as_str()),
                alias = alias.0,
                group_id = location.group.0,
                object_id = location.object.0,
                bytes,
            )
        };
        let encoded_len = bytes.len();
        let framed = underlay
            .ok_or(MoqProtoError::Protocol(
                "datagram before MoQ transport setup",
            ))
            .and_then(|ul| {
                ul.wrap_outgoing_datagram(bytes)
                    .map_err(MoqProtoError::Format)
            })
            .ctx(MoqProtoError::WrapDatagram, |error| {
                context("moq.wrap_datagram", encoded_len).with_reason(error.diagnostic())
            })?;

        // Quinn checks the complete datagram (including the new alias and WT
        // context) against the current path and queue limits before enqueueing.
        // A relay drops only this object if it no longer fits (§11.2).
        let framed_len = framed.len();
        let mut datagrams = self.conn.datagrams();
        let result = datagrams.send(framed, true);
        if matches!(source, DatagramSource::Forwarded { .. })
            && matches!(result, Err(SendDatagramError::TooLarge))
        {
            return Ok(());
        }
        result.ctx(MoqProtoError::SendDatagram, |error| {
            let code = match error {
                SendDatagramError::TooLarge => "quic.datagram_too_large",
                SendDatagramError::Disabled => "quic.datagrams_disabled",
                SendDatagramError::UnsupportedByPeer => "quic.datagrams_unsupported",
                SendDatagramError::Blocked(_) => "quic.datagram_blocked",
            };
            let mut reason = Reason::new(code);
            if let Some(limit) = datagrams.max_size() {
                reason = reason.field("max_bytes", limit);
            }
            context("moq.send_datagram", framed_len).with_reason(reason)
        })
    }

    fn within_send_budget(&self) -> bool {
        let chunks = self
            .send_buffers
            .values()
            .flat_map(|buf| buf.partial.iter().chain(&buf.chunks).map(Bytes::len))
            .chain(self.pending_bi_opens.iter().map(|p| p.initial_bytes.len()))
            .chain(self.pending_uni_opens.iter().map(|p| p.initial_bytes.len()))
            .chain(
                self.moqt
                    .iter()
                    .flat_map(MoqtSessionEngine::pending_subgroup_bytes),
            );
        within_send_budget(self.pending_send_streams(), chunks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moq_formats::{
        errors::MoqFormatError,
        primitives::ALPN_MOQT,
        transport::error_codes::StreamResetErrorCode,
        webtransport::{
            H3Frame,
            error_code::{H3_CLOSED_CRITICAL_STREAM, WT_SESSION_GONE},
            wt_stream_error_to_h3,
        },
    };
    use moq_quinn_proto::Side;

    fn pending_webtransport_driver(now: Instant) -> QuicMoqConnectionDriver {
        use moq_quinn_proto::{Endpoint, EndpointConfig};

        use crate::tls::{MoqCertVerification, build_quic_client_config};

        let config = build_quic_client_config(
            &[ALPN_H3.to_vec()],
            MoqCertVerification::RootStore(rustls::RootCertStore::empty().into()),
            Duration::from_secs(5),
            None,
        )
        .unwrap();
        let mut endpoint = Endpoint::new(EndpointConfig::default().into(), None, true);
        let (_, conn) = endpoint
            .connect(now, config, "127.0.0.1:443".parse().unwrap(), "localhost")
            .unwrap();
        let mut driver = QuicMoqConnectionDriver::new_client(
            now,
            conn,
            "localhost",
            "/moq",
            None,
            false,
            Default::default(),
        );
        driver.underlay = Some(
            UnderlayFramingEngine::new_client_from_alpn(ALPN_H3, "localhost", "/moq").unwrap(),
        );
        driver
    }

    fn pending_fetch(id: u64) -> PendingUniOpen {
        PendingUniOpen {
            context: OutboundUniContext::Fetch {
                request_id: RequestId(id),
                priority: Default::default(),
                fill: None,
            },
            initial_bytes: Bytes::from_static(b"fetch"),
            fin: true,
        }
    }

    #[test]
    fn early_readiness_waits_for_tls_without_losing_the_quinn_edge() {
        let now = Instant::now();
        let mut driver = pending_webtransport_driver(now);
        driver.underlay = None;
        let stream = StreamId::new(Side::Server, Dir::Uni, 0);
        driver.reads.insert(stream);
        driver.reads.accept_uni = true;
        driver.reads.datagrams = true;
        let poll = driver.drive(now);
        assert!(poll.close_reason.is_none());
        assert!(poll.moqt_events.is_empty());
        assert!(driver.reads.ids.contains(&stream));
        assert!(driver.reads.datagrams && driver.reads.accept_uni);
        assert_eq!(driver.reads.resume_at, None);
    }

    #[test]
    fn missing_or_unusable_peer_datagrams_prevent_both_handshakes() {
        let now = Instant::now();
        for (alpn, expected) in [
            (
                ALPN_H3,
                ConnectionClose::WebTransport(WT_REQUIREMENTS_NOT_MET),
            ),
            (
                ALPN_MOQT,
                ConnectionClose::Local(SessionErrorCode::ProtocolViolation.to_code()),
            ),
        ] {
            for max_size in [None, Some(0)] {
                let mut driver = pending_webtransport_driver(now);
                driver.underlay = None;
                driver.negotiate_underlay(now, Some(alpn), max_size);
                assert_eq!(driver.close_reason, Some(expected));
                assert!(matches!(
                    driver.failure,
                    Some(MoqProtoError::MissingQuicExtension(QuicExtension::Datagram))
                ));
                assert_eq!(
                    driver
                        .failure
                        .as_ref()
                        .unwrap()
                        .diagnostic()
                        .unwrap()
                        .code(),
                    "moq.quic_datagram_required"
                );
                assert!(driver.pending_h3_ctrl_uni.is_none());
                assert!(driver.underlay_kind().is_none());
                assert!(driver.moqt().is_none());
            }
        }
    }

    #[test]
    fn no_alpn_or_an_unknown_version_cannot_fall_back_to_moqt() {
        let now = Instant::now();
        for alpn in [None, Some(&b""[..]), Some(&b"moqt-22"[..])] {
            let mut driver = pending_webtransport_driver(now);
            driver.underlay = None;
            driver.negotiate_underlay(now, alpn, Some(1_200));
            assert!(driver.failure.is_some());
            assert!(driver.close_reason.is_some());
            assert!(driver.alpn().is_empty());
            assert!(driver.underlay_kind().is_none());
            assert!(driver.moqt().is_none());
        }
    }

    #[test]
    fn an_unavailable_wt_prefix_fails_before_consuming_stream_credit() {
        let now = Instant::now();
        for dir in [Dir::Uni, Dir::Bi] {
            let mut driver = pending_webtransport_driver(now);
            match dir {
                Dir::Uni => {
                    driver.pending_uni_opens.push_back(pending_fetch(4));
                    driver.try_open_queued_uni_streams(now);
                    assert_eq!(driver.pending_uni_opens.len(), 1);
                }
                Dir::Bi => {
                    driver.pending_bi_opens.push_back(PendingBiOpen {
                        request_id: RequestId(4),
                        initial_bytes: Bytes::from_static(b"request"),
                    });
                    driver.try_open_queued_bi_streams(now);
                    assert_eq!(driver.pending_bi_opens.len(), 1);
                }
            }
            assert!(matches!(
                driver.failure,
                Some(MoqProtoError::Format(MoqFormatError::WebTransportFraming(
                    _
                )))
            ));
            assert!(driver.send_buffers.is_empty());
            assert_eq!(
                driver.close_reason,
                Some(ConnectionClose::Local(
                    SessionErrorCode::InternalError.to_code()
                ))
            );
        }
    }

    #[test]
    fn cancelled_fetch_retires_blocked_and_open_streams_including_submitted_fin() {
        let now = Instant::now();
        let mut driver = pending_webtransport_driver(now);
        // This synthetic connection has no peer transport parameters.
        driver.underlay = Some(
            UnderlayFramingEngine::new_client_from_alpn(ALPN_MOQT, "localhost", "/moq").unwrap(),
        );
        driver
            .pending_uni_opens
            .extend([pending_fetch(8), pending_fetch(12)]);
        driver.pending_uni_opens.push_back(PendingUniOpen {
            context: OutboundUniContext::Control,
            initial_bytes: Bytes::new(),
            fin: false,
        });
        let writing = StreamId::new(Side::Client, Dir::Uni, 2);
        let awaiting_ack = StreamId::new(Side::Client, Dir::Uni, 3);
        driver.delivery.open(writing, &pending_fetch(8).context);
        driver
            .delivery
            .open(awaiting_ack, &pending_fetch(8).context);
        driver.delivery.fin_sent(awaiting_ack);
        driver
            .send_buffers
            .entry(writing)
            .or_default()
            .push(Bytes::from_static(b"partial"), true);
        assert!(driver.has_pending_delivery());
        driver.cancel_fetch(now, RequestId(8));
        assert!(driver.send_buffers.is_empty());
        assert_eq!(driver.delivery.unacknowledged_fins(), 0);
        assert_eq!(driver.delivery.acknowledged(awaiting_ack), None);
        assert!(!driver.delivery.pending());
        assert!(driver.has_pending_delivery());
        assert_eq!(driver.pending_uni_opens.len(), 2);
        driver.cancel_fetch(now, RequestId(12));
        assert!(!driver.has_pending_delivery());
        assert_eq!(driver.pending_uni_opens.len(), 1);
        assert!(matches!(
            driver.pending_uni_opens[0].context,
            OutboundUniContext::Control
        ));
        assert!(driver.delivery.subgroups.take_stopped().is_empty());
        assert!(driver.close_reason.is_none());
    }

    #[test]
    fn stopping_h3_control_or_connect_terminates_wt_before_moqt_dispatch() {
        let now = Instant::now();
        for (dir, expected) in [
            (Dir::Uni, H3_CLOSED_CRITICAL_STREAM),
            (Dir::Bi, WT_SESSION_GONE),
        ] {
            let mut driver = pending_webtransport_driver(now);
            let ul = driver.underlay.as_mut().unwrap();
            let id = StreamId::new(Side::Client, dir, 0);
            match dir {
                Dir::Uni => ul.register_local_h3_control(id),
                Dir::Bi => {
                    let settings = ul.handle_stream_data(
                        StreamId::new(Side::Server, Dir::Uni, 0),
                        &H3Frame::encode_server_control_stream_init(true),
                        false,
                    );
                    assert!(matches!(
                        settings.actions.as_slice(),
                        [UnderlayAction::OpenClientWtConnectBi { .. }]
                    ));
                    ul.register_client_wt_connect_stream(id);
                }
            }
            driver.stop_outbound(now, id, Some(VarInt::from_u32(1)));
            assert_eq!(
                driver.close_reason,
                Some(ConnectionClose::WebTransport(expected))
            );
            assert!(driver.moqt().is_none());
            assert_eq!(driver.negotiated_version(), None);
        }
    }

    #[test]
    fn stop_and_reset_codes_use_the_negotiated_transport_domain() {
        let now = Instant::now();
        let mut driver = pending_webtransport_driver(now);
        let cancelled = StreamResetErrorCode::Cancelled;
        let wt = driver.checked_stream_error(now, cancelled).unwrap();
        assert_eq!(wt.into_inner(), wt_stream_error_to_h3(1));
        assert_eq!(driver.decode_stream_error(wt), cancelled);
        assert_eq!(
            driver.decode_stream_error(VarInt::from_u32(1)),
            StreamResetErrorCode::SessionClosed
        );
        let large = StreamResetErrorCode::Extension(u64::from(u32::MAX) + 1);
        assert!(driver.checked_stream_error(now, large).is_none());
        assert!(matches!(driver.failure, Some(MoqProtoError::Protocol(_))));

        let mut driver = pending_webtransport_driver(now);
        driver.underlay = Some(
            UnderlayFramingEngine::new_client_from_alpn(ALPN_MOQT, "localhost", "/moq").unwrap(),
        );
        assert_eq!(
            driver
                .checked_stream_error(now, cancelled)
                .unwrap()
                .into_inner(),
            1
        );
        let raw = driver.checked_stream_error(now, large).unwrap();
        assert_eq!(driver.decode_stream_error(raw), large);
        assert!(driver.close_reason.is_none());
    }

    #[test]
    fn datagram_before_webtransport_connect_keeps_the_framing_cause() {
        use yams_diagnostics::{DiagnosticReport, find_source};

        let mut driver = pending_webtransport_driver(Instant::now());
        let error = driver
            .send_datagram(
                DatagramSource::Media,
                TrackAlias(7),
                Location::ZERO,
                Bytes::from_static(b"PRIVATE"),
            )
            .unwrap_err();
        assert!(matches!(error, MoqProtoError::WrapDatagram(_)));
        assert!(matches!(
            find_source::<MoqFormatError>(&error),
            Some(MoqFormatError::WebTransportFraming(_))
        ));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "moq.webtransport");
        assert_eq!(report.frames()[0].operation(), "moq.wrap_datagram");
        assert!(report.to_string().contains("underlay=webtransport alias=7"));
        assert!(!report.to_string().contains("PRIVATE"));
    }

    #[test]
    fn clean_subscription_eof_requires_both_the_exact_reason_and_success_code() {
        use ConnectionClose::*;
        assert_eq!(
            ConnectionClose::peer_application(0, b"upstream_ended"),
            UpstreamEnded
        );
        assert_eq!(
            ConnectionClose::peer_application(1, b"upstream_ended"),
            PeerApplication(1)
        );
        assert_eq!(
            ConnectionClose::peer_application(0, b"upstream_ended "),
            PeerApplication(0)
        );
        assert_eq!(
            ConnectionClose::peer_application(0, b"upstream_failed"),
            UpstreamFailed
        );
        assert_eq!(
            ConnectionClose::peer_application(0, b"grant_expired"),
            GrantExpired
        );
        assert_eq!(
            ConnectionClose::peer_application(0, b"server_shutdown"),
            ServerShutdown
        );
    }

    #[test]
    fn blocked_streams_are_limited_by_bytes_and_count() {
        let max = crate::moqt_engine::MAX_QUEUED_STREAM_BYTES;
        assert!(within_send_budget(
            MAX_PENDING_STREAMS,
            [max - 1, 1].into_iter()
        ));
        assert!(!within_send_budget(2, [max, 1].into_iter()));
        assert!(!within_send_budget(
            MAX_PENDING_STREAMS + 1,
            std::iter::empty()
        ));
        assert!(!within_send_budget(
            1,
            std::iter::repeat_n(1, MAX_PENDING_CHUNKS + 1)
        ));
    }

    #[test]
    fn a_busy_stream_rotates_and_control_cannot_starve_media() {
        let mut queue = ReadQueue::default();
        let id = |dir, index| StreamId::new(Side::Client, dir, index);
        for index in 0..=STREAMS_PER_DIRECTION as u64 {
            for dir in [Dir::Bi, Dir::Uni] {
                queue.insert(id(dir, index));
                queue.insert(id(dir, index));
            }
        }
        let first = queue.batch();
        assert_eq!(first.len(), STREAMS_PER_DIRECTION * 2);
        assert_eq!(first[0], id(Dir::Bi, 0));
        assert_eq!(first[STREAMS_PER_DIRECTION], id(Dir::Uni, 0));
        queue.insert(first[0]);
        queue.insert(first[STREAMS_PER_DIRECTION]);
        let second = queue.batch();
        assert_eq!(
            second,
            [
                id(Dir::Bi, STREAMS_PER_DIRECTION as u64),
                first[0],
                id(Dir::Uni, STREAMS_PER_DIRECTION as u64),
                first[STREAMS_PER_DIRECTION]
            ]
        );
        assert!(queue.ids.is_empty());
    }
}
