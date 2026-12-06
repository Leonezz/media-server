use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    time::{Duration, Instant},
};

use moq_formats::primitives::MoqtVersion;
use quinn_proto::{
    Connection, ConnectionError, Dir, EndpointEvent, Event, FinishError, ReadError, StreamEvent,
    StreamId, Transmit, VarInt, WriteError,
};
use tokio_util::bytes::{Buf, Bytes, BytesMut};

use crate::engine::{
    moqt_engine::{
        MoqtEngineConfig, MoqtSessionEngine, MoqtSessionEvent, MoqtTransportAction,
        OutboundUniContext,
    },
    underlay_engine::{MoqUnderlayKind, UnderlayAction, UnderlayEvent, UnderlayFramingEngine},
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
struct PendingBiOpen {
    request_id: moq_formats::primitives::RequestId,
    initial_bytes: Bytes,
}

#[derive(Debug)]
struct PendingUniOpen {
    context: OutboundUniContext,
    initial_bytes: Bytes,
    fin: bool,
}

#[derive(Debug, Default)]
pub struct DriverPoll {
    pub endpoint_events: Vec<EndpointEvent>,
    pub moqt_events: Vec<MoqtSessionEvent>,
    pub next_timeout: Option<Instant>,
    pub is_closed: bool,
    pub close_reason: Option<String>,
}

/// Unified Sans-I/O driver coupling `quinn_proto::Connection` + [`UnderlayFramingEngine`] + [`MoqtSessionEngine`]
/// with full QUIC flow-control backpressure buffering (`Blocked` -> `Writable`) and stream-limit queuing.
pub struct QuicMoqConnectionDriver {
    conn: Connection,
    wt_path_prefix: String,
    moqt_cfg: MoqtEngineConfig,
    underlay: Option<UnderlayFramingEngine>,
    moqt: Option<MoqtSessionEngine>,
    alpn_string: String,

    readable_streams: BTreeSet<StreamId>,
    send_buffers: HashMap<StreamId, OutboundStreamBuffer>,
    pending_server_h3_ctrl: Option<Bytes>,
    pending_bi_opens: VecDeque<PendingBiOpen>,
    pending_uni_opens: VecDeque<PendingUniOpen>,

    closed: bool,
    close_reason: Option<String>,
}

impl QuicMoqConnectionDriver {
    pub fn new(
        conn: Connection,
        wt_path_prefix: impl Into<String>,
        moqt_cfg: MoqtEngineConfig,
    ) -> Self {
        Self {
            conn,
            wt_path_prefix: wt_path_prefix.into(),
            moqt_cfg,
            underlay: None,
            moqt: None,
            alpn_string: String::new(),
            readable_streams: BTreeSet::new(),
            send_buffers: HashMap::new(),
            pending_server_h3_ctrl: None,
            pending_bi_opens: VecDeque::new(),
            pending_uni_opens: VecDeque::new(),
            closed: false,
            close_reason: None,
        }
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
        self.conn.poll_transmit(now, max_datagrams, buf)
    }

    /// Advance all Sans-I/O state machines (`Connection` -> `Underlay` -> `MoqtSessionEngine` -> `Connection`)
    /// until quiescence and return high-level [`MoqtSessionEvent`]s and the earliest timer deadline.
    pub fn drive(&mut self, now: Instant) -> DriverPoll {
        let mut out = DriverPoll::default();

        // 1. Drain `quinn_proto::Connection` events
        while let Some(ev) = self.conn.poll() {
            match ev {
                Event::HandshakeDataReady => {}
                Event::Connected => {
                    self.init_underlay_after_handshake(now, &mut out);
                }
                Event::ConnectionLost { reason } => {
                    self.closed = true;
                    self.close_reason = Some(connection_error_label(&reason));
                }
                Event::Stream(sev) => match sev {
                    StreamEvent::Opened { dir } => {
                        while let Some(sid) = self.conn.streams().accept(dir) {
                            self.readable_streams.insert(sid);
                        }
                    }
                    StreamEvent::Readable { id } => {
                        self.readable_streams.insert(id);
                    }
                    StreamEvent::Writable { id } => {
                        self.flush_stream(id);
                    }
                    StreamEvent::Available { dir } => match dir {
                        Dir::Bi => self.try_open_queued_bi_streams(),
                        Dir::Uni => self.try_open_queued_uni_streams(),
                    },
                    StreamEvent::Finished { .. } | StreamEvent::Stopped { .. } => {}
                },
                Event::DatagramReceived => {
                    while let Some(dgram) = self.conn.datagrams().recv() {
                        self.on_raw_datagram(now, dgram, &mut out);
                    }
                }
                Event::DatagramsUnblocked => {}
            }
        }

        // 2. Drain all readable QUIC streams into UnderlayFramingEngine in deterministic StreamId order
        let ready_ids: Vec<StreamId> = std::mem::take(&mut self.readable_streams)
            .into_iter()
            .collect();
        for sid in ready_ids {
            self.drain_readable_stream(now, sid, &mut out);
        }

        // 3. Drain any pending actions/events produced by MoqtSessionEngine (including caller mutations)
        self.pump_moqt_engine(now, &mut out);

        // 4. Collect EndpointEvents to feed back into `quinn_proto::Endpoint`
        while let Some(ep_ev) = self.conn.poll_endpoint_events() {
            out.endpoint_events.push(ep_ev);
        }

        // 5. Compute earliest next timeout across QUIC and MOQT engines
        let quic_to = self.conn.poll_timeout();
        let moqt_to = self.moqt.as_ref().and_then(MoqtSessionEngine::next_timeout);
        out.next_timeout = match (quic_to, moqt_to) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        out.is_closed = self.closed;
        out.close_reason = self.close_reason.clone();
        out
    }

    fn init_underlay_after_handshake(&mut self, now: Instant, out: &mut DriverPoll) {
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

        match UnderlayFramingEngine::from_alpn(&alpn_bytes, &self.wt_path_prefix) {
            Ok(mut ul) => {
                let poll = ul.on_connection_established();
                self.underlay = Some(ul);
                self.apply_underlay_poll(now, poll, out);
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

    fn drain_readable_stream(&mut self, now: Instant, sid: StreamId, out: &mut DriverPoll) {
        let mut chunks_collected: Vec<(Bytes, bool)> = Vec::new();
        {
            let mut recv = self.conn.recv_stream(sid);
            if let Ok(mut chunks) = recv.read(true) {
                loop {
                    match chunks.next(65536) {
                        Ok(Some(chunk)) => {
                            chunks_collected.push((chunk.bytes, false));
                        }
                        Ok(None) => {
                            chunks_collected.push((Bytes::new(), true));
                            break;
                        }
                        Err(ReadError::Blocked | ReadError::Reset(_)) => break,
                    }
                }
                let _ = chunks.finalize();
            }
        }

        for (bytes, fin) in chunks_collected {
            if self.closed {
                break;
            }
            let Some(ul) = &mut self.underlay else {
                continue;
            };
            let poll = ul.handle_stream_data(sid, &bytes, fin);
            self.apply_underlay_poll(now, poll, out);
        }
    }

    fn on_raw_datagram(&mut self, now: Instant, dgram: Bytes, out: &mut DriverPoll) {
        let Some(ul) = &mut self.underlay else {
            return;
        };
        let poll = ul.handle_datagram(dgram);
        self.apply_underlay_poll(now, poll, out);
    }

    fn apply_underlay_poll(
        &mut self,
        now: Instant,
        poll: crate::engine::underlay_engine::UnderlayPoll,
        out: &mut DriverPoll,
    ) {
        for act in poll.actions {
            match act {
                UnderlayAction::OpenServerControlUni { initial_bytes } => {
                    if let Some(sid) = self.conn.streams().open(Dir::Uni) {
                        let _ = self.conn.send_stream(sid).set_priority(i32::MAX);
                        self.enqueue_stream_write(sid, initial_bytes, false);
                    } else {
                        self.pending_server_h3_ctrl = Some(initial_bytes);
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
                UnderlayEvent::SessionReady {
                    kind: _,
                    version,
                    path,
                } => {
                    if self.moqt.is_none() {
                        self.moqt = Some(MoqtSessionEngine::new(
                            now,
                            version,
                            path,
                            self.moqt_cfg.clone(),
                        ));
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

        self.pump_moqt_engine(now, out);
    }

    fn pump_moqt_engine(&mut self, now: Instant, out: &mut DriverPoll) {
        while let Some(poll) = self.moqt.as_mut().map(MoqtSessionEngine::poll) {
            if poll.actions.is_empty() && poll.events.is_empty() {
                break;
            }
            out.moqt_events.extend(poll.events);

            for act in poll.actions {
                match act {
                    MoqtTransportAction::OpenBiRequestStream {
                        request_id,
                        initial_bytes,
                    } => {
                        self.pending_bi_opens.push_back(PendingBiOpen {
                            request_id,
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

    fn try_open_queued_bi_streams(&mut self) {
        while !self.pending_bi_opens.is_empty() {
            let Some(sid) = self.conn.streams().open(Dir::Bi) else {
                break;
            };
            let item = self.pending_bi_opens.pop_front().unwrap();
            let prefix = self
                .underlay
                .as_ref()
                .and_then(|u| u.encode_local_stream_open_prefix(Dir::Bi).ok().flatten());
            let mut full = BytesMut::new();
            if let Some(p) = prefix {
                full.extend_from_slice(&p);
            }
            full.extend_from_slice(&item.initial_bytes);
            if let Some(moqt) = &mut self.moqt {
                moqt.register_opened_bi_stream(item.request_id, sid);
            }
            self.enqueue_stream_write(sid, full.freeze(), false);
        }
    }

    fn try_open_queued_uni_streams(&mut self) {
        if let Some(h3_ctrl) = self.pending_server_h3_ctrl.take() {
            if let Some(sid) = self.conn.streams().open(Dir::Uni) {
                let _ = self.conn.send_stream(sid).set_priority(i32::MAX);
                self.enqueue_stream_write(sid, h3_ctrl, false);
            } else {
                self.pending_server_h3_ctrl = Some(h3_ctrl);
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

            self.enqueue_stream_write(sid, full.freeze(), item.fin);
            if let Some(moqt) = &mut self.moqt {
                moqt.register_opened_uni_stream(&item.context, sid);
            }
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
                    self.send_buffers.remove(&sid);
                    if let Some(moqt) = &mut self.moqt {
                        moqt.notify_uni_stream_flushed(sid);
                    }
                    return;
                }
            }
        }

        if buf.fin_pending {
            match send.finish() {
                Ok(()) | Err(FinishError::ClosedStream | FinishError::Stopped(_)) => {
                    self.send_buffers.remove(&sid);
                    if let Some(moqt) = &mut self.moqt {
                        moqt.notify_uni_stream_flushed(sid);
                    }
                }
            }
        } else if buf.is_empty_and_no_fin() {
            self.send_buffers.remove(&sid);
        }
    }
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
