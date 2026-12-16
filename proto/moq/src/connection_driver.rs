use std::{
    any::Any,
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use moq_formats::{
    primitives::MoqtVersion,
    transport::{error_codes::SessionErrorCode, params::AuthToken},
};
use quinn_proto::{
    Connection, ConnectionError, Dir, EndpointEvent, Event, FinishError, ReadError, RttEstimator,
    StreamEvent, StreamId, Transmit, VarInt, WriteError,
    congestion::{Controller, ControllerFactory, ControllerMetrics, CubicConfig},
};
use tokio_util::bytes::{Buf, Bytes, BytesMut};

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
        self.chunks.is_empty() && !self.fin_pending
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

/// QUIC stream delivery observations. Packet counts alone include PINGs,
/// ACK-only traffic and retransmissions when the peer has gone away.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamProgress {
    pub stream_bytes_written: u64,
    pub acked_stream_packets: u64,
    pub finished_streams: u64,
    pub pending_fins: usize,
}

const MAX_TRACKED_STREAM_PACKETS: usize = 8192;

#[derive(Default)]
struct StreamAckState {
    prev_poll_buf_len: u64,
    poll_packets: Vec<(Instant, u64)>,
    in_flight_stream_packets: VecDeque<(Instant, u64)>,
    acked_stream_packets: u64,
}

#[derive(Clone, Default)]
pub(crate) struct StreamAckTracker(Arc<Mutex<StreamAckState>>);

impl StreamAckTracker {
    fn begin_poll_transmit(&self) {
        if let Ok(mut st) = self.0.lock() {
            st.prev_poll_buf_len = 0;
            st.poll_packets.clear();
        }
    }

    fn finish_poll_transmit(&self, stream_frames_sent: u64) {
        if let Ok(mut st) = self.0.lock() {
            st.prev_poll_buf_len = 0;
            if stream_frames_sent > 0 {
                let keep = (stream_frames_sent as usize).min(st.poll_packets.len());
                let start = st.poll_packets.len() - keep;
                let tail: Vec<(Instant, u64)> = st.poll_packets.drain(start..).collect();
                for item in tail {
                    if st.in_flight_stream_packets.len() >= MAX_TRACKED_STREAM_PACKETS {
                        st.in_flight_stream_packets.pop_front();
                    }
                    st.in_flight_stream_packets.push_back(item);
                }
            }
            st.poll_packets.clear();
        }
    }

    fn on_packet_sent(&self, now: Instant, cumulative_buf_len: u64) {
        if let Ok(mut st) = self.0.lock() {
            let pkt_size = cumulative_buf_len.saturating_sub(st.prev_poll_buf_len);
            st.prev_poll_buf_len = cumulative_buf_len;
            if pkt_size > 0 {
                st.poll_packets.push((now, pkt_size));
            }
        }
    }

    fn on_packet_acked(&self, sent: Instant, bytes: u64) {
        if let Ok(mut st) = self.0.lock()
            && let Some(pos) = st
                .in_flight_stream_packets
                .iter()
                .position(|&(t, sz)| t == sent && sz == bytes)
        {
            st.in_flight_stream_packets.remove(pos);
            st.acked_stream_packets = st.acked_stream_packets.saturating_add(1);
        }
    }

    fn acked_stream_packets(&self) -> u64 {
        self.0.lock().map_or(0, |st| st.acked_stream_packets)
    }
}

pub(crate) struct AckTrackingController {
    inner: Box<dyn Controller>,
    tracker: StreamAckTracker,
}

impl AckTrackingController {
    fn new(inner: Box<dyn Controller>) -> Self {
        Self {
            inner,
            tracker: StreamAckTracker::default(),
        }
    }

    fn tracker(&self) -> StreamAckTracker {
        self.tracker.clone()
    }
}

impl Controller for AckTrackingController {
    fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
        self.tracker.on_packet_sent(now, bytes);
        self.inner.on_sent(now, bytes, last_packet_number);
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.tracker.on_packet_acked(sent, bytes);
        self.inner.on_ack(now, sent, bytes, app_limited, rtt);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        self.inner
            .on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        self.inner
            .on_congestion_event(now, sent, is_persistent_congestion, lost_bytes);
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.inner.on_mtu_update(new_mtu);
    }

    fn window(&self) -> u64 {
        self.inner.window()
    }

    fn metrics(&self) -> ControllerMetrics {
        self.inner.metrics()
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Self {
            inner: self.inner.clone_box(),
            tracker: self.tracker.clone(),
        })
    }

    fn initial_window(&self) -> u64 {
        self.inner.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[derive(Default)]
pub(crate) struct AckTrackingCubicFactory(CubicConfig);

impl ControllerFactory for AckTrackingCubicFactory {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        let cubic = Arc::new(self.0.clone()).build(now, current_mtu);
        Box::new(AckTrackingController::new(cubic))
    }
}

#[derive(Debug, Default)]
pub struct DriverPoll {
    pub endpoint_events: Vec<EndpointEvent>,
    pub moqt_events: Vec<MoqtSessionEvent>,
    pub control_traces: Vec<MoqtControlTrace>,
    pub next_timeout: Option<Instant>,
    pub is_closed: bool,
    pub close_reason: Option<String>,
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
    stream_bytes_written: u64,
    finished_streams: u64,
    ack_tracker: Option<StreamAckTracker>,
    pending_h3_ctrl_uni: Option<Bytes>,
    pending_client_wt_connect_bi: Option<Bytes>,
    pending_bi_opens: VecDeque<PendingBiOpen>,
    pending_uni_opens: VecDeque<PendingUniOpen>,

    closed: bool,
    close_reason: Option<String>,
}

impl QuicMoqConnectionDriver {
    /// Construct a server-role connection driver.
    pub fn new(
        conn: Connection,
        wt_path_prefix: impl Into<String>,
        moqt_cfg: MoqtEngineConfig,
    ) -> Self {
        let ack_tracker = extract_ack_tracker(&conn);
        Self {
            role: MoqEndpointRole::Server,
            conn,
            wt_path_prefix: wt_path_prefix.into(),
            client_authority: String::new(),
            client_path: String::new(),
            client_setup_auth: None,
            record_wire_traces: false,
            moqt_cfg,
            underlay: None,
            moqt: None,
            alpn_string: String::new(),
            reads: ReadQueue::default(),
            send_buffers: HashMap::new(),
            in_flight_fin_streams: HashSet::new(),
            stream_bytes_written: 0,
            finished_streams: 0,
            ack_tracker,
            pending_h3_ctrl_uni: None,
            pending_client_wt_connect_bi: None,
            pending_bi_opens: VecDeque::new(),
            pending_uni_opens: VecDeque::new(),
            closed: false,
            close_reason: None,
        }
    }

    /// Construct a client-role connection driver.
    pub fn new_client(
        conn: Connection,
        authority: impl Into<String>,
        path: impl Into<String>,
        setup_auth_token: Option<AuthToken>,
        record_wire_traces: bool,
        moqt_cfg: MoqtEngineConfig,
    ) -> Self {
        let ack_tracker = extract_ack_tracker(&conn);
        Self {
            role: MoqEndpointRole::Client,
            conn,
            wt_path_prefix: String::new(),
            client_authority: authority.into(),
            client_path: path.into(),
            client_setup_auth: setup_auth_token,
            record_wire_traces,
            moqt_cfg,
            underlay: None,
            moqt: None,
            alpn_string: String::new(),
            reads: ReadQueue::default(),
            send_buffers: HashMap::new(),
            in_flight_fin_streams: HashSet::new(),
            stream_bytes_written: 0,
            finished_streams: 0,
            ack_tracker,
            pending_h3_ctrl_uni: None,
            pending_client_wt_connect_bi: None,
            pending_bi_opens: VecDeque::new(),
            pending_uni_opens: VecDeque::new(),
            closed: false,
            close_reason: None,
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

    pub fn stream_progress(&self) -> StreamProgress {
        let acked_stream_packets = self
            .ack_tracker
            .as_ref()
            .map_or(0, StreamAckTracker::acked_stream_packets);
        StreamProgress {
            stream_bytes_written: self.stream_bytes_written,
            acked_stream_packets,
            finished_streams: self.finished_streams,
            pending_fins: self.in_flight_fin_streams.len(),
        }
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
            .flat_map(|buf| buf.chunks.iter().map(Bytes::len))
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

    /// Returns `true` if any outbound stream data or `FIN` is still queued locally or awaiting peer QUIC `ACK`.
    pub fn has_pending_outbound_data(&self) -> bool {
        !self.send_buffers.is_empty()
            || self.pending_h3_ctrl_uni.is_some()
            || self.pending_client_wt_connect_bi.is_some()
            || !self.pending_bi_opens.is_empty()
            || !self.pending_uni_opens.is_empty()
            || !self.in_flight_fin_streams.is_empty()
    }

    pub fn close(&mut self, now: Instant, code: u64, reason: &str) {
        if self.closed {
            return;
        }
        self.conn.close(
            now,
            VarInt::from_u64(code).unwrap_or(VarInt::MAX),
            Bytes::copy_from_slice(reason.as_bytes()),
        );
        self.closed = true;
        self.close_reason = Some(reason.to_owned());
    }

    pub fn handle_connection_event(&mut self, ev: quinn_proto::ConnectionEvent) {
        self.conn.handle_event(ev);
    }

    pub fn handle_timeout(&mut self, now: Instant) {
        self.conn.handle_timeout(now);
        if let Some(moqt) = &mut self.moqt {
            moqt.handle_timeout(now);
        }
    }

    /// Poll next outgoing UDP datagram transmit from `quinn_proto::Connection`.
    pub fn poll_transmit(
        &mut self,
        now: Instant,
        max_datagrams: usize,
        buf: &mut Vec<u8>,
    ) -> Option<Transmit> {
        buf.clear();
        let prev_stream_frames = self.conn.stats().frame_tx.stream;
        if let Some(tracker) = &self.ack_tracker {
            tracker.begin_poll_transmit();
        }
        let tx = self.conn.poll_transmit(now, max_datagrams, buf);
        if let Some(tracker) = &self.ack_tracker {
            let cur_stream_frames = self.conn.stats().frame_tx.stream;
            tracker.finish_poll_transmit(cur_stream_frames.saturating_sub(prev_stream_frames));
        }
        tx
    }

    /// Advance all Sans-I/O state machines (`Connection` -> `Underlay` -> `MoqtSessionEngine` -> `Connection`)
    /// until quiescence and return high-level [`MoqtSessionEvent`]s and the earliest timer deadline.
    pub fn drive(&mut self, now: Instant) -> DriverPoll {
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
                    self.closed = true;
                    self.close_reason = Some(connection_error_label(&reason));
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
                        Dir::Uni => self.try_open_queued_uni_streams(),
                    },
                    StreamEvent::Finished { id } => {
                        if self.in_flight_fin_streams.remove(&id) {
                            self.finished_streams = self.finished_streams.saturating_add(1);
                        }
                    }
                    StreamEvent::Stopped { id, .. } => self.stop_outbound(id),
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
        if !self.closed && !self.within_send_budget() {
            self.close(
                now,
                SessionErrorCode::InternalError.to_code(),
                "QUIC send queue full",
            );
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

        // 5. Compute earliest next timeout across QUIC and MOQT engines
        out.next_timeout = self.next_timeout();
        out.is_closed = self.closed;
        out.close_reason = self.close_reason.clone();
        out
    }

    /// Query only after the caller has polled all transmits for this turn.
    /// Sending a packet can arm a new loss recovery or pacing deadline.
    pub fn next_timeout(&mut self) -> Option<Instant> {
        let quic = self.conn.poll_timeout();
        let moqt = self.moqt.as_ref().and_then(MoqtSessionEngine::next_timeout);
        quic.into_iter()
            .chain(moqt)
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
                let reason = e.to_string();
                self.conn.close(
                    now,
                    VarInt::from_u32(0x01),
                    Bytes::copy_from_slice(reason.as_bytes()),
                );
                self.closed = true;
                self.close_reason = Some(reason);
            }
        }
    }

    fn drain_readable_stream(&mut self, now: Instant, sid: StreamId) {
        let mut reset = false;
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
                                    Err(ReadError::Reset(_)) => reset = true,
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
                        Err(ReadError::Reset(_)) => {
                            reset = true;
                            break;
                        }
                    }
                }
                let _ = chunks.finalize();
            }
        }

        if reset {
            if self
                .underlay
                .as_mut()
                .is_some_and(|ul| ul.reset_stream(sid))
            {
                self.close(
                    now,
                    SessionErrorCode::ProtocolViolation.to_code(),
                    "critical stream reset",
                );
            } else if let Some(moqt) = &mut self.moqt {
                moqt.handle_stream_reset(sid);
                self.pump_moqt_actions(now);
            }
            return;
        }
        for (bytes, fin) in chunks_collected {
            if self.closed {
                break;
            }
            let Some(ul) = &mut self.underlay else {
                continue;
            };
            let poll = ul.handle_stream_data(sid, &bytes, fin);
            self.apply_underlay_poll(now, poll);
        }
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
                    self.conn.close(
                        now,
                        VarInt::from_u64(code).unwrap_or(VarInt::MAX),
                        Bytes::copy_from_slice(reason.as_bytes()),
                    );
                    self.closed = true;
                    self.close_reason = Some(reason);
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
                    self.conn.close(
                        now,
                        VarInt::from_u32(0),
                        Bytes::copy_from_slice(reason.as_bytes()),
                    );
                    self.closed = true;
                    self.close_reason = Some(reason);
                    return;
                }
            }
        }

        self.pump_moqt_actions(now);
    }

    fn pump_moqt_actions(&mut self, now: Instant) {
        while let Some(engine) = &mut self.moqt {
            let actions = engine.drain_actions();
            if actions.is_empty() {
                break;
            }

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
                        self.try_open_queued_uni_streams();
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
                        let _ = self.conn.send_stream(stream_id).set_priority(priority);
                    }
                    MoqtTransportAction::ResetStream { stream_id, code } => {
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
                    }
                    MoqtTransportAction::SendDatagram { bytes } => {
                        if let Some(ul) = &self.underlay
                            && let Ok(framed) = ul.wrap_outgoing_datagram(bytes)
                        {
                            let _ = self.conn.datagrams().send(framed, true);
                        }
                    }
                    MoqtTransportAction::CloseSession { code, reason } => {
                        self.conn.close(
                            now,
                            VarInt::from_u64(code.to_code()).unwrap_or(VarInt::MAX),
                            Bytes::copy_from_slice(reason.as_bytes()),
                        );
                        self.closed = true;
                        self.close_reason = Some(format!("{code}: {reason}"));
                        return;
                    }
                }
            }
        }
    }

    fn within_send_budget(&self) -> bool {
        let streams = self.send_buffers.len()
            + self.in_flight_fin_streams.len()
            + self.pending_bi_opens.len()
            + self.pending_uni_opens.len();
        let chunks = self
            .send_buffers
            .values()
            .flat_map(|buf| buf.chunks.iter().map(Bytes::len))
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

            if let Some(moqt) = &mut self.moqt {
                moqt.register_opened_uni_stream(&item.context, sid);
            }
            self.enqueue_stream_write(sid, full.freeze(), item.fin);
        }
    }

    fn stop_outbound(&mut self, sid: StreamId) {
        if self.in_flight_fin_streams.remove(&sid) {
            self.finished_streams = self.finished_streams.saturating_add(1);
        }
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

        while let Some(mut chunk) = buf.chunks.pop_front() {
            match send.write(&chunk) {
                Ok(written) => {
                    self.stream_bytes_written =
                        self.stream_bytes_written.saturating_add(written as u64);
                    if written < chunk.len() {
                        chunk.advance(written);
                        buf.chunks.push_front(chunk);
                        return;
                    }
                }
                Err(WriteError::Blocked) => {
                    buf.chunks.push_front(chunk);
                    return;
                }
                Err(WriteError::Stopped(_) | WriteError::ClosedStream) => {
                    self.stop_outbound(sid);
                    return;
                }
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
                Err(FinishError::ClosedStream | FinishError::Stopped(_)) => {
                    self.stop_outbound(sid);
                }
            }
        } else if buf.is_empty_and_no_fin() {
            self.send_buffers.remove(&sid);
        }
    }
}

fn extract_ack_tracker(conn: &Connection) -> Option<StreamAckTracker> {
    conn.congestion_state()
        .clone_box()
        .into_any()
        .downcast::<AckTrackingController>()
        .ok()
        .map(|ctrl| ctrl.tracker())
}

fn connection_error_label(err: &ConnectionError) -> String {
    match err {
        ConnectionError::ApplicationClosed(ac) => {
            format!(
                "app_close({:#x}: {})",
                ac.error_code.into_inner(),
                String::from_utf8_lossy(&ac.reason)
            )
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod read_tests {
    use super::*;
    use quinn_proto::Side;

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
