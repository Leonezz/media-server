use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

use moq_formats::{
    primitives::{Location, MoqtVersion, TrackAlias},
    transport::{
        error_codes::{SessionErrorCode, StreamResetErrorCode},
        params::AuthToken,
    },
};
use quinn_proto::{
    Connection, ConnectionError, Dir, EndpointEvent, Event, FinishError, ReadError,
    SendDatagramError, StreamEvent, StreamId, Transmit, VarInt, WriteError,
};
use tokio_util::bytes::{Bytes, BytesMut};
use utils::net::BrowserOrigins;
use yams_diagnostics::{Diagnostic, Reason, ResultExt, frame};

use crate::errors::{MoqProtoError, MoqProtoResult};

mod subgroups;
use subgroups::SubgroupWrites;
pub use subgroups::{StoppedSubgroup, StreamProgress};

use crate::{
    moqt_engine::{
        MAX_PENDING_STREAMS, MoqtControlTrace, MoqtEngineConfig, MoqtSessionEngine,
        MoqtSessionEvent, MoqtTransportAction, OutboundUniContext,
    },
    underlay_engine::{
        MoqEndpointRole, MoqUnderlayKind, UnderlayAction, UnderlayEvent, UnderlayFramingEngine,
    },
};

#[derive(Debug, Default)]
struct OutboundStreamBuffer {
    chunks: VecDeque<Bytes>,
    // A partially accepted write already owns its release counter.
    partial: Option<Bytes>,
    fin_pending: bool,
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

    fn is_empty_and_no_fin(&self) -> bool {
        self.partial.is_none() && self.chunks.is_empty() && !self.fin_pending
    }
}

#[derive(Debug)]
enum PendingBiOpenKind {
    Control,
    Request(moq_formats::primitives::RequestId),
}

#[derive(Debug)]
struct PendingBiOpen {
    kind: PendingBiOpenKind,
    initial_bytes: Bytes,
}

#[derive(Debug)]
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

    pub fn reason(self) -> Reason {
        let label = Reason::new(self.label());
        match self {
            Self::PeerApplication(code)
            | Self::PeerTransport(code)
            | Self::Transport(code)
            | Self::Local(code)
            | Self::WebTransport(code) => label.field("status", code),
            _ => label,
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

/// Unified Sans-I/O driver coupling `quinn_proto::Connection` + [`UnderlayFramingEngine`] + [`MoqtSessionEngine`]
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
    in_flight_fin_streams: HashSet<StreamId>,
    subgroups: SubgroupWrites,
    pending_h3_ctrl_uni: Option<Bytes>,
    pending_client_wt_connect_bi: Option<Bytes>,
    pending_bi_opens: VecDeque<PendingBiOpen>,
    pending_uni_opens: VecDeque<PendingUniOpen>,

    setup_deadline: Option<Instant>,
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
            in_flight_fin_streams: HashSet::new(),
            subgroups: SubgroupWrites::default(),
            pending_h3_ctrl_uni: None,
            pending_client_wt_connect_bi: None,
            pending_bi_opens: VecDeque::new(),
            pending_uni_opens: VecDeque::new(),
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
            .map(UnderlayFramingEngine::negotiated_version)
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
        self.subgroups.progress()
    }

    /// Published subgroup streams only. A peer's control request or FETCH
    /// cannot prolong the lifetime of a finished media publication.
    pub fn has_pending_subgroups(&self) -> bool {
        self.subgroups.pending()
            || self
                .pending_uni_opens
                .iter()
                .any(|item| matches!(item.context, OutboundUniContext::Subgroup { .. }))
            || self
                .moqt
                .as_ref()
                .is_some_and(MoqtSessionEngine::has_queued_subgroup_actions)
    }

    pub fn is_video_group_window_full(&self) -> bool {
        self.moqt
            .as_ref()
            .is_some_and(MoqtSessionEngine::is_video_group_window_full)
    }

    /// Soft backpressure watermark below [`Self::within_send_budget`] so application producers
    /// pause reading input frames instead of overflowing the hard QUIC send queue limit.
    pub fn can_accept_application_send(&self) -> bool {
        let streams = self.send_buffers.len()
            + self.in_flight_fin_streams.len()
            + self.pending_bi_opens.len()
            + self.pending_uni_opens.len();
        if streams >= MAX_PENDING_STREAMS / 2 {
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
        self.setup_deadline = None;
        if self.close_reason.is_some() {
            return;
        }
        self.conn.close(
            now,
            VarInt::from_u64(code).unwrap_or(VarInt::MAX),
            Bytes::copy_from_slice(reason.as_bytes()),
        );
        self.close_reason = Some(ConnectionClose::Local(code));
    }

    // The absolute clock starts at connection creation and includes TLS and
    // Extended CONNECT. Never let a late readable SETUP disarm it.
    fn check_setup(&mut self, now: Instant) -> bool {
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
        self.close_reason.is_none()
    }

    pub fn handle_connection_event(&mut self, now: Instant, ev: quinn_proto::ConnectionEvent) {
        if self.check_setup(now) {
            self.conn.handle_event(ev);
        }
    }

    pub fn handle_timeout(&mut self, now: Instant) {
        if !self.check_setup(now) {
            return;
        }
        self.conn.handle_timeout(now);
        if let Some(moqt) = &mut self.moqt {
            moqt.handle_timeout(now);
        }
        self.pump_moqt_actions(now);
    }

    /// Poll next outgoing UDP datagram transmit from `quinn_proto::Connection`.
    pub fn poll_transmit(
        &mut self,
        now: Instant,
        max_datagrams: usize,
        buf: &mut Vec<u8>,
    ) -> Option<Transmit> {
        self.check_setup(now);
        buf.clear();
        self.conn.poll_transmit(now, max_datagrams, buf)
    }

    /// Advance all Sans-I/O state machines (`Connection` -> `Underlay` -> `MoqtSessionEngine` -> `Connection`)
    /// until quiescence and return high-level [`MoqtSessionEvent`]s and the earliest timer deadline.
    pub fn drive(&mut self, now: Instant) -> DriverPoll {
        if !self.check_setup(now) {
            return DriverPoll {
                close_reason: self.close_reason,
                failure: self.failure.take(),
                endpoint_events: std::iter::from_fn(|| self.conn.poll_endpoint_events()).collect(),
                ..DriverPoll::default()
            };
        }
        // Credit may arrive after the application cancelled a request. Drop its
        // queued open before handling StreamEvent::Available or sending any bytes.
        if let Some(engine) = &self.moqt {
            self.pending_bi_opens.retain(|item| match item.kind {
                PendingBiOpenKind::Control => true,
                PendingBiOpenKind::Request(id) => engine.awaiting_request_stream(id),
            });
        }
        let mut out = DriverPoll::default();

        // 1. Drain `quinn_proto::Connection` events
        self.reads.resume_at = None;
        for i in 0..EVENTS_PER_TURN {
            let Some(ev) = self.conn.poll() else { break };
            if i + 1 == EVENTS_PER_TURN {
                self.reads.resume_at = Some(now);
            }
            match ev {
                Event::HandshakeDataReady => {}
                Event::Connected => {
                    self.init_underlay_after_handshake(now);
                }
                Event::ConnectionLost { reason } => {
                    self.close_reason
                        .get_or_insert_with(|| ConnectionClose::from_error(&reason));
                }
                Event::Stream(sev) => match sev {
                    StreamEvent::Opened { dir } => match dir {
                        Dir::Bi => self.reads.accept_bi = true,
                        Dir::Uni => self.reads.accept_uni = true,
                    },
                    StreamEvent::Readable { id } => self.reads.insert(id),
                    StreamEvent::Writable { id } => {
                        self.flush_stream(id);
                    }
                    StreamEvent::Available { dir } => match dir {
                        Dir::Bi => self.try_open_queued_bi_streams(),
                        // Pump after pending subgroup cancellations have run.
                        Dir::Uni => {}
                    },
                    StreamEvent::Finished { id } => {
                        if self.in_flight_fin_streams.remove(&id) {
                            self.subgroups.finished(id);
                        }
                    }
                    StreamEvent::Stopped { id, error_code } => {
                        self.stop_outbound(id, error_code.into_inner().into())
                    }
                },
                Event::DatagramReceived => self.reads.datagrams = true,
                Event::DatagramsUnblocked => {}
            }
        }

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

        // 2. Prioritize control, reserving a separate share for media.
        for sid in self.reads.batch() {
            self.drain_readable_stream(now, sid);
        }
        if self.reads.datagrams {
            for _ in 0..EVENTS_PER_TURN {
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

        // 3. A later read in this drive may cancel an earlier request. Deliver
        // application events only after all chunks (including FIN) are processed.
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
            out.moqt_events = moqt.drain_events();
            if self.record_wire_traces {
                out.control_traces = moqt.drain_wire_traces();
            }
        }

        // 4. Collect EndpointEvents to feed back into `quinn_proto::Endpoint`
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
        out.close_reason = self.close_reason;
        out.failure = self.failure.take();
        out.stopped_subgroups = self.subgroups.take_stopped();
        out
    }

    /// Query only after the caller has polled all transmits for this turn.
    /// Sending a packet can arm a new loss recovery or pacing deadline.
    pub fn next_timeout(&mut self) -> Option<Instant> {
        let quic = self.conn.poll_timeout();
        let moqt = self.moqt.as_ref().and_then(MoqtSessionEngine::next_timeout);
        quic.into_iter()
            .chain(moqt)
            .chain(self.setup_deadline)
            .chain(self.reads.resume_at)
            .min()
    }

    fn init_underlay_after_handshake(&mut self, now: Instant) {
        if self.underlay.is_some() {
            return;
        }
        let alpn_bytes = self
            .conn
            .crypto_session()
            .handshake_data()
            .and_then(|hs| {
                hs.downcast_ref::<quinn_proto::crypto::rustls::HandshakeData>()
                    .and_then(|d| d.protocol.clone())
            })
            .unwrap_or_else(|| moq_formats::primitives::ALPN_MOQT_DRAFT23.to_vec());

        self.alpn_string = String::from_utf8_lossy(&alpn_bytes).into_owned();

        let ul_res = match self.role {
            MoqEndpointRole::Server => {
                UnderlayFramingEngine::from_alpn(&alpn_bytes, &self.wt_path_prefix)
                    .map(|engine| engine.with_browser_origins(self.browser_origins.clone()))
            }
            MoqEndpointRole::Client => UnderlayFramingEngine::new_client_from_alpn(
                &alpn_bytes,
                &self.client_authority,
                &self.client_path,
            ),
        };

        match ul_res {
            Ok(mut ul) => {
                let poll = ul.on_connection_established();
                self.underlay = Some(ul);
                self.apply_underlay_poll(now, poll);
            }
            Err(e) => {
                self.failure = Some(MoqProtoError::decode(e, "moq.alpn"));
                self.close(now, 0x01, "unsupported ALPN");
            }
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
                                    Err(ReadError::Reset(code)) => reset = Some(code),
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
                        Err(ReadError::Reset(code)) => {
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
            if self.close_reason.is_some() {
                break;
            }
            let Some(ul) = &mut self.underlay else {
                continue;
            };
            let poll = ul.handle_stream_data(sid, &bytes, fin);
            self.apply_underlay_poll(now, poll);
        }
        if let Some(code) = reset
            && self.close_reason.is_none()
        {
            if self
                .underlay
                .as_mut()
                .is_some_and(|ul| ul.release_stream(sid))
            {
                self.close(
                    now,
                    SessionErrorCode::ProtocolViolation.to_code(),
                    "critical stream reset",
                );
            } else if let Some(moqt) = &mut self.moqt {
                moqt.handle_stream_reset(sid, StreamResetErrorCode::from_code(code.into_inner()));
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
            match act {
                UnderlayAction::OpenH3ControlUni { initial_bytes } => {
                    if let Some(sid) = self.conn.streams().open(Dir::Uni) {
                        let _ = self.conn.send_stream(sid).set_priority(i32::MAX);
                        self.enqueue_stream_write(sid, initial_bytes, false);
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
                        self.enqueue_stream_write(sid, initial_bytes, false);
                    } else {
                        self.pending_client_wt_connect_bi = Some(initial_bytes);
                    }
                }
                UnderlayAction::WriteRawQuicStream {
                    stream_id,
                    bytes,
                    fin,
                } => {
                    self.enqueue_stream_write(stream_id, bytes, fin);
                }
                UnderlayAction::CloseConnection { code, reason } => {
                    if self.close_reason.is_none() {
                        self.failure = poll.failure;
                        self.close(now, code, &reason);
                        self.close_reason = Some(ConnectionClose::WebTransport(code));
                    }
                    return;
                }
            }
        }

        for ev in poll.events {
            match ev {
                UnderlayEvent::SessionReady { kind, version } => {
                    if self.moqt.is_none() {
                        let engine = match self.role {
                            MoqEndpointRole::Server => {
                                MoqtSessionEngine::try_new(now, version, self.moqt_cfg.clone())
                            }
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
                            Err(_) => {
                                self.close(
                                    now,
                                    SessionErrorCode::InternalError.to_code(),
                                    "invalid MoQ setup timeout",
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
                UnderlayEvent::SessionClosed { reason } => {
                    if self.close_reason.is_none() {
                        self.close(now, 0, &reason);
                        self.close_reason = Some(ConnectionClose::WebTransport(0));
                    }
                    return;
                }
            }
        }
    }

    fn pump_moqt_actions(&mut self, now: Instant) {
        let mut actions = self
            .moqt
            .as_mut()
            .map(MoqtSessionEngine::drain_actions)
            .unwrap_or_default();
        loop {
            for act in actions {
                match act {
                    MoqtTransportAction::OpenControlBiStream { initial_bytes } => {
                        self.pending_bi_opens.push_front(PendingBiOpen {
                            kind: PendingBiOpenKind::Control,
                            initial_bytes,
                        });
                        self.try_open_queued_bi_streams();
                    }
                    MoqtTransportAction::OpenBiRequestStream {
                        request_id,
                        initial_bytes,
                    } => {
                        self.pending_bi_opens.push_back(PendingBiOpen {
                            kind: PendingBiOpenKind::Request(request_id),
                            initial_bytes,
                        });
                        self.try_open_queued_bi_streams();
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
                        self.enqueue_stream_write(stream_id, bytes, fin);
                    }
                    MoqtTransportAction::SetStreamPriority {
                        stream_id,
                        priority,
                    } => {
                        // A closed send half has nothing left to schedule. The
                        // associated write handles ClosedStream and retires its buffer.
                        let _ = self.conn.send_stream(stream_id).set_priority(priority);
                    }
                    MoqtTransportAction::ResetStream { stream_id, code } => {
                        self.subgroups.evicted(stream_id);
                        self.send_buffers.remove(&stream_id);
                        self.in_flight_fin_streams.remove(&stream_id);
                        let _ = self
                            .conn
                            .send_stream(stream_id)
                            .reset(VarInt::from_u64(code.to_code()).unwrap_or(VarInt::MAX));
                    }
                    MoqtTransportAction::CancelPendingSubgroup { key } => {
                        self.pending_uni_opens.retain(|item| {
                            !matches!(
                                item.context,
                                OutboundUniContext::Subgroup { key: k, .. } if k == key
                            )
                        });
                    }
                    MoqtTransportAction::StopSending { stream_id, code } => {
                        let _ = self
                            .conn
                            .recv_stream(stream_id)
                            .stop(VarInt::from_u64(code.to_code()).unwrap_or(VarInt::MAX));
                        // Quinn consumes subsequent FIN/RESET internally once stopped.
                        if let Some(ul) = &mut self.underlay {
                            ul.release_stream(stream_id);
                        }
                        if let Some(moqt) = &mut self.moqt {
                            moqt.notify_inbound_stopped(stream_id);
                        }
                    }
                    MoqtTransportAction::SendDatagram {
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
                        if let Err(error) = self.send_datagram(track_alias, location, bytes) {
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
            self.try_open_queued_uni_streams();
            let Some(engine) = &mut self.moqt else { break };
            actions = engine.drain_actions();
            if actions.is_empty() {
                break;
            }
        }
    }

    fn send_datagram(
        &mut self,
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

        // Keep the live queue's eviction policy. A local rejection means this
        // object never entered QUIC and cannot count towards a successful drain.
        let framed_len = framed.len();
        let mut datagrams = self.conn.datagrams();
        datagrams
            .send(framed, true)
            .ctx(MoqProtoError::SendDatagram, |error| {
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
        let streams = self.send_buffers.len()
            + self.in_flight_fin_streams.len()
            + self.pending_bi_opens.len()
            + self.pending_uni_opens.len();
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
        within_send_budget(streams, chunks)
    }

    fn try_open_queued_bi_streams(&mut self) {
        if let Some(wt_req) = self.pending_client_wt_connect_bi.take() {
            if let Some(sid) = self.conn.streams().open(Dir::Bi) {
                let _ = self.conn.send_stream(sid).set_priority(i32::MAX);
                if let Some(ul) = &mut self.underlay {
                    ul.register_client_wt_connect_stream(sid);
                }
                self.enqueue_stream_write(sid, wt_req, false);
            } else {
                self.pending_client_wt_connect_bi = Some(wt_req);
                return;
            }
        }

        while !self.pending_bi_opens.is_empty() {
            let Some(sid) = self.conn.streams().open(Dir::Bi) else {
                break;
            };
            let item = self.pending_bi_opens.pop_front().unwrap();
            let prefix = if let Some(ul) = &mut self.underlay {
                ul.register_local_app_bi_stream(sid);
                ul.encode_local_stream_open_prefix(Dir::Bi).ok().flatten()
            } else {
                None
            };
            let mut full = BytesMut::new();
            if let Some(p) = prefix {
                full.extend_from_slice(&p);
            }
            full.extend_from_slice(&item.initial_bytes);
            if let Some(moqt) = &mut self.moqt {
                match item.kind {
                    PendingBiOpenKind::Control => {
                        let _ = self.conn.send_stream(sid).set_priority(i32::MAX);
                        moqt.register_opened_control_stream(sid);
                    }
                    PendingBiOpenKind::Request(req_id) => {
                        moqt.register_opened_bi_stream(req_id, sid);
                    }
                }
            }
            self.enqueue_stream_write(sid, full.freeze(), false);
        }
    }

    fn try_open_queued_uni_streams(&mut self) {
        if let Some(h3_ctrl) = self.pending_h3_ctrl_uni.take() {
            if let Some(sid) = self.conn.streams().open(Dir::Uni) {
                let _ = self.conn.send_stream(sid).set_priority(i32::MAX);
                self.enqueue_stream_write(sid, h3_ctrl, false);
            } else {
                self.pending_h3_ctrl_uni = Some(h3_ctrl);
                return;
            }
        }

        while !self.pending_uni_opens.is_empty() {
            let Some(sid) = self.conn.streams().open(Dir::Uni) else {
                break;
            };
            let item = self.pending_uni_opens.pop_front().unwrap();
            let prio = match &item.context {
                OutboundUniContext::Subgroup { priority, .. }
                | OutboundUniContext::Fetch { priority, .. } => *priority,
            };
            let _ = self.conn.send_stream(sid).set_priority(prio);

            let prefix = self
                .underlay
                .as_ref()
                .and_then(|u| u.encode_local_stream_open_prefix(Dir::Uni).ok().flatten());
            let mut full = BytesMut::new();
            if let Some(p) = prefix {
                full.extend_from_slice(&p);
            }
            full.extend_from_slice(&item.initial_bytes);

            if let OutboundUniContext::Subgroup { key, .. } = item.context {
                self.subgroups.open(sid, key);
            }
            if let Some(moqt) = &mut self.moqt {
                moqt.register_opened_uni_stream(&item.context, sid);
            }
            self.enqueue_stream_write(sid, full.freeze(), item.fin);
        }
    }

    fn stop_outbound(&mut self, sid: StreamId, code: StreamResetErrorCode) {
        self.subgroups.stopped(sid, code);
        self.in_flight_fin_streams.remove(&sid);
        let _ = self
            .conn
            .send_stream(sid)
            .reset(VarInt::from_u64(code.to_code()).unwrap_or(VarInt::MAX));
        self.send_buffers.remove(&sid);
        if let Some(moqt) = &mut self.moqt {
            moqt.notify_stream_stopped(sid);
        }
    }

    fn enqueue_stream_write(&mut self, sid: StreamId, bytes: Bytes, fin: bool) {
        self.send_buffers.entry(sid).or_default().push(bytes, fin);
        self.flush_stream(sid);
    }

    fn flush_stream(&mut self, sid: StreamId) {
        let Some(buf) = self.send_buffers.get_mut(&sid) else {
            return;
        };
        let mut send = self.conn.send_stream(sid);

        while let Some(mut chunk) = buf.partial.take().or_else(|| {
            let front = buf.chunks.front_mut()?;
            let part = self.subgroups.take_chunk(sid, front);
            if front.is_empty() {
                buf.chunks.pop_front();
            }
            Some(part)
        }) {
            match send.write_chunks(std::slice::from_mut(&mut chunk)) {
                Ok(written) => self.subgroups.written(sid, written.bytes),
                Err(WriteError::Blocked) => {}
                Err(WriteError::Stopped(code)) => {
                    self.stop_outbound(sid, code.into_inner().into());
                    return;
                }
                Err(WriteError::ClosedStream) => {
                    self.stop_outbound(sid, StreamResetErrorCode::SessionClosed);
                    return;
                }
            }
            if !chunk.is_empty() {
                buf.partial = Some(chunk);
                return;
            }
        }

        if buf.fin_pending {
            match send.finish() {
                Ok(()) => {
                    self.in_flight_fin_streams.insert(sid);
                    self.send_buffers.remove(&sid);
                    if let Some(moqt) = &mut self.moqt {
                        moqt.notify_uni_stream_flushed(sid);
                    }
                }
                Err(FinishError::Stopped(code)) => {
                    self.stop_outbound(sid, code.into_inner().into())
                }
                Err(FinishError::ClosedStream) => {
                    self.stop_outbound(sid, StreamResetErrorCode::SessionClosed)
                }
            }
        } else if buf.is_empty_and_no_fin() {
            self.send_buffers.remove(&sid);
        }
    }
}

#[cfg(test)]
mod read_tests {
    use super::*;
    use quinn_proto::Side;

    #[test]
    fn datagram_before_webtransport_connect_keeps_the_framing_cause() {
        use moq_formats::{errors::MoqFormatError, primitives::ALPN_H3};
        use quinn_proto::{Endpoint, EndpointConfig};
        use yams_diagnostics::{DiagnosticReport, find_source};

        use crate::tls::{MoqCertVerification, build_quic_client_config};

        let now = Instant::now();
        let config = build_quic_client_config(
            &[ALPN_H3.to_vec()],
            MoqCertVerification::RootStore(rustls::RootCertStore::empty().into()),
            Duration::from_secs(5),
            None,
        )
        .unwrap();
        let mut endpoint = Endpoint::new(EndpointConfig::default().into(), None, true, None);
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
        let error = driver
            .send_datagram(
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
