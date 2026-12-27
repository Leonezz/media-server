//! HTTP/3 (RFC 9114) listener built directly on `quinn-proto` and `moq-formats::webtransport`,
//! dispatching standard HTTP/3 requests into the shared Axum [`HttpServer`](crate::server::HttpServer) router.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{HeaderName, HeaderValue, Method, Request, StatusCode, header::HOST},
};
use http_body_util::BodyExt as _;
use moq_formats::{
    varint::read_varint_u64,
    webtransport::{H3Frame, H3UniStreamType, qpack::HeaderField},
};
use quinn_proto::{
    Connection, ConnectionEvent, ConnectionHandle, DatagramEvent, Dir, Endpoint, EndpointConfig,
    EndpointEvent, Event, ReadError, ServerConfig, StreamEvent, StreamId, TransportConfig, VarInt,
    WriteError,
};
use rustls::{ServerConfig as RustlsServerConfig, server::ResolvesServerCert};
use server_utils::{tls::ValidatedCertBundle, udp::is_transient_udp_recv_error};
use tokio::{
    net::UdpSocket,
    sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::{AbortHandle, JoinSet},
    time,
};
use tokio_util::{
    bytes::{Buf, Bytes, BytesMut},
    sync::CancellationToken,
};
use tower::ServiceExt as _;
use wire_codec::{ByteReader, ByteWriter, WireEncode};
use yams_diagnostics::{ContextError, Diagnostic, FailureCount, frame, log_failure, reason};

use crate::{
    errors::{HttpServerError, HttpServerResult},
    server::{Capacity, HttpServer, HttpServerContext, watch_delivery},
};

const H3_ALPN: &[u8] = b"h3";
const H3_NO_ERROR: u32 = 0x0100;
const H3_INTERNAL_ERROR: u32 = 0x0102;
const H3_STREAM_CREATION_ERROR: u32 = 0x0103;
const H3_FRAME_UNEXPECTED: u32 = 0x0105;
const H3_FRAME_ERROR: u32 = 0x0106;
const H3_MISSING_SETTINGS: u32 = 0x010a;
const H3_REQUEST_CANCELLED: u32 = 0x010c;
const H3_MESSAGE_ERROR: u32 = 0x010e;

const MAX_H3_SESSIONS: usize = 1024;
const MAX_H3_HEADERS_BYTES: usize = 64 * 1024;
const MAX_H3_CONTROL_BUF_BYTES: usize = 64 * 1024;
const MAX_H3_IGNORED_UNI_STREAMS: usize = 64;
const MAX_H3_PENDING_UNI_STREAMS: usize = 64;
const MAX_H3_UNI_TYPE_BYTES: usize = 8;
const MAX_H3_STREAM_OUTBOUND_BYTES: usize = 256 * 1024;
const MAX_H3_CONN_OUTBOUND_BYTES: usize = 2 * 1024 * 1024;
const H3_REQUEST_CHUNK_BYTES: usize = 16 * 1024;
const H3_REQUEST_BODY_QUEUE_CAP: usize = 4;
const H3_RESPONSE_CHUNK_BYTES: usize = 64 * 1024;
const SESSION_CHANNEL_CAP: usize = 512;
const ENDPOINT_FEEDBACK_CHANNEL_CAP: usize = MAX_H3_SESSIONS;
const STREAM_RESP_CHANNEL_CAP: usize = 64;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

struct EndpointFeedback {
    handle: ConnectionHandle,
    generation: tokio::task::Id,
    event: EndpointEvent,
    reply: oneshot::Sender<Option<Box<ConnectionEvent>>>,
}

enum FeedbackResult {
    Resume(Option<Box<ConnectionEvent>>),
    Finished,
}

// Only UDP datagrams may be dropped on overload. Each task keeps at most one
// endpoint exchange alive across select! rounds, including the return channel
// for connection ID updates. Never pop the next event before this one completes.
async fn exchange_feedback(
    tx: &mpsc::Sender<EndpointFeedback>,
    handle: ConnectionHandle,
    generation: tokio::task::Id,
    event: EndpointEvent,
) -> FeedbackResult {
    let drained = event.is_drained();
    let (reply, response) = oneshot::channel();
    if tx
        .send(EndpointFeedback {
            handle,
            generation,
            event,
            reply,
        })
        .await
        .is_err()
    {
        return FeedbackResult::Finished;
    }
    match response.await {
        Ok(event) if !drained => FeedbackResult::Resume(event),
        _ => FeedbackResult::Finished,
    }
}

fn handle_feedback(
    endpoint: &mut Endpoint,
    sessions: &mut HashMap<ConnectionHandle, SessionRoute>,
    fb: EndpointFeedback,
) {
    if sessions
        .get(&fb.handle)
        .is_none_or(|route| route.task.id() != fb.generation)
    {
        return;
    }
    let drained = fb.event.is_drained();
    let response = endpoint.handle_event(fb.handle, fb.event);
    if drained {
        sessions.remove(&fb.handle);
    }
    let _ = fb.reply.send(response.map(Box::new));
}

enum SessionInput {
    ConnectionEvent(Box<ConnectionEvent>),
}

struct SessionRoute {
    task: AbortHandle,
    events: mpsc::Sender<SessionInput>,
    dropped: FailureCount,
}

impl SessionRoute {
    fn forward(&mut self, input: SessionInput) {
        match self.events.try_send(input) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                if let Some(count) = self.dropped.record_at(Instant::now()) {
                    tracing::warn!(
                        operation = "h3.route",
                        code = "h3.event_queue_full",
                        count,
                        "HTTP/3 session event queue full"
                    );
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }
}

struct OutboundChunk {
    bytes: Bytes,
    watch: Option<watch_delivery::Progress>,
    _stream_permit: Option<OwnedSemaphorePermit>,
    _conn_permit: Option<OwnedSemaphorePermit>,
}

enum HandlerExit {
    Finished,
    WatchExpired,
}

enum StreamResponseMsg {
    Data { sid: StreamId, chunk: OutboundChunk },
    End { sid: StreamId },
    Reset { sid: StreamId, code: u32 },
}

#[derive(Default)]
struct OutboundStreamBuf {
    pending: VecDeque<OutboundChunk>,
    queued_bytes: usize,
    fin: bool,
    reset: Option<u32>,
}

impl OutboundStreamBuf {
    fn push(&mut self, chunk: OutboundChunk, total_bytes: &mut usize) {
        let len = chunk.bytes.len();
        if len == 0 {
            return;
        }
        self.queued_bytes = self.queued_bytes.saturating_add(len);
        *total_bytes = total_bytes.saturating_add(len);
        self.pending.push_back(chunk);
    }

    fn push_control(&mut self, bytes: Bytes, total_bytes: &mut usize) {
        self.push(
            OutboundChunk {
                bytes,
                watch: None,
                _stream_permit: None,
                _conn_permit: None,
            },
            total_bytes,
        );
    }

    fn clear_bytes(&mut self, total_bytes: &mut usize) {
        *total_bytes = total_bytes.saturating_sub(self.queued_bytes);
        self.queued_bytes = 0;
        self.pending.clear();
    }
}

struct H3RequestBody {
    rx: mpsc::Receiver<Result<Bytes, io::Error>>,
    demand: Arc<Notify>,
    ended: bool,
}

impl Drop for H3RequestBody {
    fn drop(&mut self) {
        self.rx.close();
        self.demand.notify_one();
    }
}

impl http_body::Body for H3RequestBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        if self.ended {
            return Poll::Ready(None);
        }
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(Ok(data))) => {
                self.demand.notify_one();
                Poll::Ready(Some(Ok(http_body::Frame::data(data))))
            }
            Poll::Ready(Some(Err(err))) => {
                self.ended = true;
                self.demand.notify_one();
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                self.ended = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

enum ReqFrameParse {
    Header,
    DataRemaining(u64),
    TrailersRemaining(u64),
    SkipRemaining(u64),
}

struct RequestBuf {
    rx: BytesMut,
    parse: ReqFrameParse,
    headers_done: bool,
    trailers_done: bool,
    fin: bool,
    blocked: bool,
    body_tx: Option<mpsc::Sender<Result<Bytes, io::Error>>>,
}

impl Default for RequestBuf {
    fn default() -> Self {
        Self {
            rx: BytesMut::new(),
            parse: ReqFrameParse::Header,
            headers_done: false,
            trailers_done: false,
            fin: false,
            blocked: false,
            body_tx: None,
        }
    }
}

struct ActiveStreamHandler {
    cancel: CancellationToken,
    abort: AbortHandle,
    task_id: tokio::task::Id,
}

pub struct PreparedHttp3Server {
    quic_server_cfg: Arc<ServerConfig>,
    socket: Arc<UdpSocket>,
    local_addr: SocketAddr,
    context: HttpServerContext,
    capacity: Capacity,
}

impl PreparedHttp3Server {
    pub fn bind(
        addr: SocketAddr,
        cert_bundle: &ValidatedCertBundle,
        context: HttpServerContext,
    ) -> HttpServerResult<Self> {
        let std_sock = std::net::UdpSocket::bind(addr)?;
        std_sock.set_nonblocking(true)?;
        let socket = UdpSocket::from_std(std_sock)?;
        Self::from_socket(socket, cert_bundle, context)
    }

    pub fn from_socket(
        socket: UdpSocket,
        cert_bundle: &ValidatedCertBundle,
        context: HttpServerContext,
    ) -> HttpServerResult<Self> {
        let local_addr = socket.local_addr()?;
        context.auth.check_listener(local_addr.ip())?;
        let quic_server_cfg = build_h3_quic_config(cert_bundle.certified_key.clone())?;
        Ok(Self {
            quic_server_cfg: Arc::new(quic_server_cfg),
            socket: Arc::new(socket),
            local_addr,
            context,
            capacity: HttpServer::default_capacity(),
        })
    }

    pub fn from_resolver(
        socket: UdpSocket,
        resolver: Arc<dyn ResolvesServerCert>,
        context: HttpServerContext,
    ) -> HttpServerResult<Self> {
        let local_addr = socket.local_addr()?;
        context.auth.check_listener(local_addr.ip())?;
        let quic_server_cfg = build_h3_quic_config_with_resolver(resolver)?;
        Ok(Self {
            quic_server_cfg: Arc::new(quic_server_cfg),
            socket: Arc::new(socket),
            local_addr,
            context,
            capacity: HttpServer::default_capacity(),
        })
    }

    pub fn with_capacity(mut self, capacity: Capacity) -> Self {
        self.capacity = capacity;
        self
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub async fn run_until(self, shutdown: CancellationToken) -> HttpServerResult<()> {
        let mut discovery = self.context.protocols_info.clone();
        let app = HttpServer::build_router_with_capacity(self.context, self.capacity);
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            published = discovery.wait_for(|info| info.http3.enabled || info.https.enabled || info.http.enabled) => {
                drop(published?);
            }
        }
        drop(discovery);

        let mut endpoint = Endpoint::new(
            Arc::new(EndpointConfig::default()),
            Some(self.quic_server_cfg),
            true,
            None,
        );
        let (ep_tx, mut ep_rx) = mpsc::channel::<EndpointFeedback>(ENDPOINT_FEEDBACK_CHANNEL_CAP);
        let mut tasks = JoinSet::new();
        let mut sessions: HashMap<ConnectionHandle, SessionRoute> = HashMap::new();
        let conn_shutdown = CancellationToken::new();
        let mut recv_buf = vec![0u8; 65536];
        let mut resp_buf = Vec::with_capacity(4096);
        let mut refused = FailureCount::default();
        let mut recv_failures = FailureCount::default();

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                Some(result) = tasks.join_next_with_id() => {
                    reap_session(&mut endpoint, &mut sessions, result);
                }
                recv = self.socket.recv_from(&mut recv_buf) => {
                    let (n, src_addr) = match recv {
                        Ok(pair) => pair,
                        Err(err) if is_transient_udp_recv_error(&err) => {
                            if let Some(count) = recv_failures.record_at(Instant::now()) {
                                log_failure!(
                                    WARN,
                                    "h3.udp.recv",
                                    &err,
                                    err.diagnostic_or("io.failure"),
                                    "transient HTTP/3 UDP recv error ignored",
                                    count = count
                                );
                            }
                            continue;
                        }
                        Err(err) => return Err(err.into()),
                    };
                    let now = Instant::now();
                    resp_buf.clear();
                    let Some(event) = endpoint.handle(
                        now,
                        src_addr,
                        Some(self.local_addr.ip()),
                        None,
                        BytesMut::from(&recv_buf[..n]),
                        &mut resp_buf,
                    ) else {
                        continue;
                    };
                    match event {
                        DatagramEvent::Response(transmit) => {
                            let _ = self.socket.send_to(&resp_buf[..transmit.size], transmit.destination).await;
                        }
                        DatagramEvent::ConnectionEvent(ch, ev) => {
                            if let Some(route) = sessions.get_mut(&ch) {
                                route.forward(SessionInput::ConnectionEvent(Box::new(ev)));
                            }
                        }
                        DatagramEvent::NewConnection(incoming) => {
                            if tasks.len() >= MAX_H3_SESSIONS {
                                resp_buf.clear();
                                if let Some(count) = refused.record_at(now) {
                                    tracing::warn!(
                                        operation = "h3.accept",
                                        code = "h3.session_limit",
                                        count,
                                        limit = MAX_H3_SESSIONS,
                                        "HTTP/3 connection refused"
                                    );
                                }
                                let transmit = endpoint.refuse(incoming, &mut resp_buf);
                                let _ = self.socket.send_to(&resp_buf[..transmit.size], transmit.destination).await;
                                continue;
                            }
                            resp_buf.clear();
                            if let Ok((ch, conn)) = endpoint.accept(incoming, now, &mut resp_buf, None) {
                                let (ev_tx, ev_rx) = mpsc::channel(SESSION_CHANNEL_CAP);
                                let handle = tasks.spawn(run_h3_connection(
                                    ch,
                                    src_addr,
                                    conn,
                                    self.socket.clone(),
                                    ev_rx,
                                    ep_tx.clone(),
                                    app.clone(),
                                    conn_shutdown.child_token(),
                                ));
                                sessions.insert(
                                    ch,
                                    SessionRoute {
                                        task: handle,
                                        events: ev_tx,
                                        dropped: FailureCount::default(),
                                    },
                                );
                            }
                        }
                    }
                }
                Some(fb) = ep_rx.recv() => handle_feedback(&mut endpoint, &mut sessions, fb),
            }
        }

        conn_shutdown.cancel();
        let drain_deadline = time::Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
        while !tasks.is_empty() {
            tokio::select! {
                biased;
                _ = time::sleep_until(drain_deadline) => {
                    tasks.abort_all();
                    while let Some(result) = tasks.join_next_with_id().await {
                        reap_session(&mut endpoint, &mut sessions, result);
                    }
                    break;
                }
                Some(result) = tasks.join_next_with_id() => reap_session(&mut endpoint, &mut sessions, result),
                Some(fb) = ep_rx.recv() => handle_feedback(&mut endpoint, &mut sessions, fb),
            }
        }
        Ok(())
    }
}

fn reap_session(
    endpoint: &mut Endpoint,
    sessions: &mut HashMap<ConnectionHandle, SessionRoute>,
    result: Result<(tokio::task::Id, ()), tokio::task::JoinError>,
) {
    let id = match result {
        Ok((id, ())) => id,
        Err(err) => {
            yams_diagnostics::log_task_exit!("h3.session", &err);
            err.id()
        }
    };
    if let Some(handle) = sessions
        .iter()
        .find_map(|(h, r)| (r.task.id() == id).then_some(*h))
    {
        sessions.remove(&handle);
        endpoint.handle_event(handle, EndpointEvent::drained());
    }
}

fn build_h3_quic_config(
    certified_key: Arc<rustls::sign::CertifiedKey>,
) -> HttpServerResult<ServerConfig> {
    struct StaticCert(Arc<rustls::sign::CertifiedKey>);
    impl std::fmt::Debug for StaticCert {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("StaticCert")
        }
    }
    impl ResolvesServerCert for StaticCert {
        fn resolve(
            &self,
            _hello: rustls::server::ClientHello<'_>,
        ) -> Option<Arc<rustls::sign::CertifiedKey>> {
            Some(self.0.clone())
        }
    }
    build_h3_quic_config_with_resolver(Arc::new(StaticCert(certified_key)))
}

#[allow(deprecated)]
fn build_h3_quic_config_with_resolver(
    resolver: Arc<dyn ResolvesServerCert>,
) -> HttpServerResult<ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls_cfg = RustlsServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| {
            HttpServerError::Serve(ContextError::with_frame(
                io::Error::other(err),
                frame!("h3.tls_config").with_reason(reason!("tls.config")),
            ))
        })?
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    tls_cfg.alpn_protocols = vec![H3_ALPN.to_vec()];
    let quic_crypto = quinn_proto::crypto::rustls::QuicServerConfig::try_from(Arc::new(tls_cfg))
        .map_err(|err| {
            HttpServerError::Serve(ContextError::with_frame(
                io::Error::other(err),
                frame!("h3.quic_config").with_reason(reason!("h3.quic_config")),
            ))
        })?;
    let mut server_cfg = ServerConfig::with_crypto(Arc::new(quic_crypto));
    let mut transport = TransportConfig::default();
    transport.max_concurrent_bidi_streams(VarInt::from_u32(128));
    transport.max_concurrent_uni_streams(VarInt::from_u32(16));
    transport.send_window(8 * 1024 * 1024);
    transport.receive_window(VarInt::from_u32(4 * 1024 * 1024));
    transport.stream_receive_window(VarInt::from_u32(2 * 1024 * 1024));
    transport.max_idle_timeout(Some(
        Duration::from_secs(30).try_into().expect("valid timeout"),
    ));
    transport.keep_alive_interval(Some(Duration::from_secs(10)));
    server_cfg.transport = Arc::new(transport);
    Ok(server_cfg)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlushOutcome {
    Keep,
    Done,
    Aborted,
}

trait StreamWriteOps {
    fn write_bytes(&mut self, bytes: &[u8]) -> Result<usize, WriteError>;
    fn finish_stream(&mut self) -> Result<(), quinn_proto::FinishError>;
    fn reset_stream(&mut self, code: VarInt);
}

impl StreamWriteOps for quinn_proto::SendStream<'_> {
    fn write_bytes(&mut self, bytes: &[u8]) -> Result<usize, WriteError> {
        self.write(bytes)
    }
    fn finish_stream(&mut self) -> Result<(), quinn_proto::FinishError> {
        self.finish()
    }
    fn reset_stream(&mut self, code: VarInt) {
        let _ = self.reset(code);
    }
}

fn flush_outbound_buf(
    buf: &mut OutboundStreamBuf,
    total_bytes: &mut usize,
    ops: &mut impl StreamWriteOps,
) -> FlushOutcome {
    if let Some(code) = buf.reset.take() {
        buf.clear_bytes(total_bytes);
        ops.reset_stream(VarInt::from_u32(code));
        return FlushOutcome::Aborted;
    }
    while let Some(front) = buf.pending.front_mut() {
        match ops.write_bytes(&front.bytes) {
            Ok(0) => return FlushOutcome::Keep,
            Ok(n) => {
                if let Some(progress) = &front.watch {
                    progress.accepted();
                }
                front.bytes.advance(n);
                buf.queued_bytes = buf.queued_bytes.saturating_sub(n);
                *total_bytes = total_bytes.saturating_sub(n);
                if front.bytes.is_empty() {
                    buf.pending.pop_front();
                }
            }
            Err(WriteError::Blocked) => return FlushOutcome::Keep,
            Err(WriteError::Stopped(_)) | Err(WriteError::ClosedStream) => {
                buf.clear_bytes(total_bytes);
                return FlushOutcome::Aborted;
            }
        }
    }
    if buf.fin {
        let _ = ops.finish_stream();
        return FlushOutcome::Done;
    }
    FlushOutcome::Keep
}

fn abort_stream(
    sid: StreamId,
    conn: &mut Connection,
    requests: &mut HashMap<StreamId, RequestBuf>,
    outbound: &mut HashMap<StreamId, OutboundStreamBuf>,
    active_handlers: &mut HashMap<StreamId, ActiveStreamHandler>,
    total_outbound_bytes: &mut usize,
) {
    if let Some(mut req) = requests.remove(&sid)
        && let Some(tx) = req.body_tx.take()
    {
        let _ = tx.try_send(Err(io::Error::from(io::ErrorKind::ConnectionReset)));
    }
    if let Some(mut out) = outbound.remove(&sid) {
        out.clear_bytes(total_outbound_bytes);
    }
    if let Some(handler) = active_handlers.remove(&sid) {
        handler.cancel.cancel();
        handler.abort.abort();
    }
    let _ = conn.recv_stream(sid).stop(VarInt::from_u32(H3_NO_ERROR));
}

enum UniStreamAction {
    Continue,
    StopSending(u32),
    CloseConnection { code: u32, reason: &'static [u8] },
}

#[derive(Default)]
struct PeerUniStreams {
    control_sid: Option<StreamId>,
    control_buf: BytesMut,
    control_settings_seen: bool,
    qpack_enc_sid: Option<StreamId>,
    qpack_dec_sid: Option<StreamId>,
    pending_uni: HashMap<StreamId, BytesMut>,
    ignored_uni: HashSet<StreamId>,
}

impl PeerUniStreams {
    fn feed_stream(&mut self, sid: StreamId, data: &[u8]) -> UniStreamAction {
        if Some(sid) == self.control_sid {
            return self.feed_control(data);
        }
        if Some(sid) == self.qpack_enc_sid || Some(sid) == self.qpack_dec_sid {
            return UniStreamAction::Continue;
        }
        if self.ignored_uni.contains(&sid) {
            return UniStreamAction::Continue;
        }

        let Some(stream_type_and_rest) = self.read_stream_type(sid, data) else {
            return if self.pending_uni.contains_key(&sid) {
                UniStreamAction::Continue
            } else {
                UniStreamAction::StopSending(H3_STREAM_CREATION_ERROR)
            };
        };
        match stream_type_and_rest {
            Err(action) => action,
            Ok((stream_type, remainder)) => match H3UniStreamType::from_wire(stream_type) {
                H3UniStreamType::Control => {
                    if self.control_sid.is_some() {
                        return UniStreamAction::CloseConnection {
                            code: H3_STREAM_CREATION_ERROR,
                            reason: b"duplicate control stream",
                        };
                    }
                    self.control_sid = Some(sid);
                    self.feed_control(&remainder)
                }
                H3UniStreamType::QpackEncoder => {
                    if self.qpack_enc_sid.is_some() {
                        return UniStreamAction::CloseConnection {
                            code: H3_STREAM_CREATION_ERROR,
                            reason: b"duplicate qpack encoder stream",
                        };
                    }
                    self.qpack_enc_sid = Some(sid);
                    UniStreamAction::Continue
                }
                H3UniStreamType::QpackDecoder => {
                    if self.qpack_dec_sid.is_some() {
                        return UniStreamAction::CloseConnection {
                            code: H3_STREAM_CREATION_ERROR,
                            reason: b"duplicate qpack decoder stream",
                        };
                    }
                    self.qpack_dec_sid = Some(sid);
                    UniStreamAction::Continue
                }
                H3UniStreamType::Push => UniStreamAction::CloseConnection {
                    code: H3_STREAM_CREATION_ERROR,
                    reason: b"client push stream not allowed",
                },
                H3UniStreamType::WebTransport | H3UniStreamType::Unknown(_) => {
                    if self.ignored_uni.len() < MAX_H3_IGNORED_UNI_STREAMS {
                        self.ignored_uni.insert(sid);
                    }
                    UniStreamAction::StopSending(H3_STREAM_CREATION_ERROR)
                }
            },
        }
    }

    fn read_stream_type(
        &mut self,
        sid: StreamId,
        data: &[u8],
    ) -> Option<Result<(u64, Bytes), UniStreamAction>> {
        if let Some(buf) = self.pending_uni.get_mut(&sid) {
            let take = data
                .len()
                .min(MAX_H3_UNI_TYPE_BYTES.saturating_sub(buf.len()));
            buf.extend_from_slice(&data[..take]);
            let mut reader = ByteReader::from_slice(buf);
            let Some(stream_type) = reader.try_read_quic_varint() else {
                if buf.len() >= MAX_H3_UNI_TYPE_BYTES {
                    self.pending_uni.remove(&sid);
                    return Some(Err(UniStreamAction::CloseConnection {
                        code: H3_STREAM_CREATION_ERROR,
                        reason: b"invalid uni stream type",
                    }));
                }
                return None;
            };
            let consumed = buf.len() - reader.remaining();
            let mut remainder = buf.split_off(consumed);
            remainder.extend_from_slice(&data[take..]);
            self.pending_uni.remove(&sid);
            return Some(Ok((stream_type, remainder.freeze())));
        }

        let mut reader = ByteReader::from_slice(data);
        if let Some(stream_type) = reader.try_read_quic_varint() {
            let consumed = data.len() - reader.remaining();
            return Some(Ok((stream_type, Bytes::copy_from_slice(&data[consumed..]))));
        }
        if data.is_empty() {
            if self.pending_uni.len() < MAX_H3_PENDING_UNI_STREAMS {
                self.pending_uni.entry(sid).or_default();
            }
            return None;
        }
        if data.len() >= MAX_H3_UNI_TYPE_BYTES {
            return Some(Err(UniStreamAction::CloseConnection {
                code: H3_STREAM_CREATION_ERROR,
                reason: b"invalid uni stream type",
            }));
        }
        if self.pending_uni.len() < MAX_H3_PENDING_UNI_STREAMS {
            self.pending_uni.insert(sid, BytesMut::from(data));
        }
        None
    }

    fn feed_control(&mut self, data: &[u8]) -> UniStreamAction {
        if self.control_buf.len().saturating_add(data.len()) > MAX_H3_CONTROL_BUF_BYTES {
            return UniStreamAction::CloseConnection {
                code: H3_FRAME_ERROR,
                reason: b"control buffer overflow",
            };
        }
        self.control_buf.extend_from_slice(data);

        loop {
            // Guard against huge declared frame lengths overflowing usize addition in `H3Frame::try_decode`.
            let mut peek = ByteReader::from_slice(&self.control_buf);
            if peek.try_read_quic_varint().is_none() {
                break;
            }
            let Some(frame_len) = peek.try_read_quic_varint() else {
                break;
            };
            let header_len = self.control_buf.len() - peek.remaining();
            let max_payload = MAX_H3_CONTROL_BUF_BYTES.saturating_sub(header_len) as u64;
            if frame_len > max_payload {
                return UniStreamAction::CloseConnection {
                    code: H3_FRAME_ERROR,
                    reason: b"control frame exceeds buffer limit",
                };
            }
            let frame = match H3Frame::try_decode(&mut self.control_buf) {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(_) => {
                    return UniStreamAction::CloseConnection {
                        code: H3_FRAME_ERROR,
                        reason: b"invalid control frame",
                    };
                }
            };
            if !self.control_settings_seen {
                if matches!(frame, H3Frame::Settings(_)) {
                    self.control_settings_seen = true;
                } else {
                    return UniStreamAction::CloseConnection {
                        code: H3_MISSING_SETTINGS,
                        reason: b"expected SETTINGS frame first",
                    };
                }
            } else {
                match frame {
                    H3Frame::Settings(_) => {
                        return UniStreamAction::CloseConnection {
                            code: H3_FRAME_UNEXPECTED,
                            reason: b"duplicate SETTINGS frame",
                        };
                    }
                    H3Frame::Data(_) | H3Frame::Headers(_) => {
                        return UniStreamAction::CloseConnection {
                            code: H3_FRAME_UNEXPECTED,
                            reason: b"unexpected frame on control stream",
                        };
                    }
                    H3Frame::Goaway(_) | H3Frame::Unknown { .. } => {}
                }
            }
        }
        UniStreamAction::Continue
    }

    fn is_tracked_non_request(&self, sid: StreamId) -> bool {
        Some(sid) == self.control_sid
            || Some(sid) == self.qpack_enc_sid
            || Some(sid) == self.qpack_dec_sid
            || self.pending_uni.contains_key(&sid)
            || self.ignored_uni.contains(&sid)
    }

    fn remove_finished_or_reset(&mut self, sid: StreamId) {
        self.pending_uni.remove(&sid);
        self.ignored_uni.remove(&sid);
    }
}

fn apply_uni_stream_action(
    conn: &mut Connection,
    peer_uni: &mut PeerUniStreams,
    sid: StreamId,
    action: UniStreamAction,
) {
    match action {
        UniStreamAction::Continue => {}
        UniStreamAction::StopSending(code) => {
            peer_uni.remove_finished_or_reset(sid);
            let _ = conn.recv_stream(sid).stop(VarInt::from_u32(code));
        }
        UniStreamAction::CloseConnection { code, reason } => {
            conn.close(
                Instant::now(),
                VarInt::from_u32(code),
                Bytes::from_static(reason),
            );
        }
    }
}

fn drain_peer_uni_stream(conn: &mut Connection, peer_uni: &mut PeerUniStreams, sid: StreamId) {
    let mut finished = false;
    let mut action = UniStreamAction::Continue;
    if let Ok(mut chunks) = conn.recv_stream(sid).read(true) {
        let mut saw_chunk = false;
        loop {
            match chunks.next(4096) {
                Ok(Some(chunk)) => {
                    saw_chunk = true;
                    action = peer_uni.feed_stream(sid, &chunk.bytes);
                    if !matches!(action, UniStreamAction::Continue) {
                        break;
                    }
                }
                Ok(None) => {
                    finished = true;
                    break;
                }
                Err(ReadError::Blocked) => break,
                Err(ReadError::Reset(_)) => {
                    finished = true;
                    break;
                }
            }
        }
        let _ = chunks.finalize();
        if !saw_chunk && !finished && !peer_uni.is_tracked_non_request(sid) {
            // Ensure streams whose type varint hasn't arrived yet stay tracked (bounded).
            action = peer_uni.feed_stream(sid, &[]);
        }
    } else {
        finished = true;
    }
    if finished {
        peer_uni.remove_finished_or_reset(sid);
    }
    apply_uni_stream_action(conn, peer_uni, sid, action);
}

#[allow(clippy::too_many_arguments)]
async fn run_h3_connection(
    handle: ConnectionHandle,
    peer: SocketAddr,
    mut conn: Connection,
    socket: Arc<UdpSocket>,
    mut ev_rx: mpsc::Receiver<SessionInput>,
    ep_tx: mpsc::Sender<EndpointFeedback>,
    app: axum::Router,
    shutdown: CancellationToken,
) {
    let generation = tokio::task::id();
    let mut tx_buf = Vec::with_capacity(1500);
    let mut control_stream_opened = false;
    let mut server_control_sid: Option<StreamId> = None;
    let mut peer_uni = PeerUniStreams::default();
    let mut requests: HashMap<StreamId, RequestBuf> = HashMap::new();
    let mut outbound: HashMap<StreamId, OutboundStreamBuf> = HashMap::new();
    let mut total_outbound_bytes: usize = 0;
    let conn_budget = Arc::new(Semaphore::new(MAX_H3_CONN_OUTBOUND_BYTES));
    let body_demand = Arc::new(Notify::new());
    let mut max_bi_seen: u64 = 0;
    let (resp_tx, mut resp_rx) = mpsc::channel::<StreamResponseMsg>(STREAM_RESP_CHANNEL_CAP);
    let mut handlers = JoinSet::new();
    let mut active_handlers: HashMap<StreamId, ActiveStreamHandler> = HashMap::new();
    let mut sent_goaway = false;
    let mut drain_until: Option<time::Instant> = None;
    let mut feedback = None;

    loop {
        let now = Instant::now();
        if !control_stream_opened
            && !conn.is_closed()
            && let Some(sid) = conn.streams().open(Dir::Uni)
        {
            control_stream_opened = true;
            server_control_sid = Some(sid);
            let init = H3Frame::encode_http3_control_stream_init();
            outbound
                .entry(sid)
                .or_default()
                .push_control(init, &mut total_outbound_bytes);
        }

        // Flush queued bytes on all active send streams.
        let sids: Vec<StreamId> = outbound.keys().copied().collect();
        for sid in sids {
            let outcome = if let Some(buf) = outbound.get_mut(&sid) {
                let mut send = conn.send_stream(sid);
                flush_outbound_buf(buf, &mut total_outbound_bytes, &mut send)
            } else {
                FlushOutcome::Done
            };
            match outcome {
                FlushOutcome::Keep => {}
                FlushOutcome::Done => {
                    if let Some(mut out) = outbound.remove(&sid) {
                        out.clear_bytes(&mut total_outbound_bytes);
                    }
                }
                FlushOutcome::Aborted => {
                    if Some(sid) != server_control_sid {
                        abort_stream(
                            sid,
                            &mut conn,
                            &mut requests,
                            &mut outbound,
                            &mut active_handlers,
                            &mut total_outbound_bytes,
                        );
                    } else if let Some(mut out) = outbound.remove(&sid) {
                        out.clear_bytes(&mut total_outbound_bytes);
                    }
                }
            }
        }

        // Flush QUIC datagrams.
        while let Some(transmit) = conn.poll_transmit(now, 1, &mut tx_buf) {
            let _ = socket
                .send_to(&tx_buf[..transmit.size], transmit.destination)
                .await;
            tx_buf.clear();
        }

        if feedback.is_none()
            && let Some(event) = conn.poll_endpoint_events()
        {
            feedback = Some(Box::pin(exchange_feedback(
                &ep_tx, handle, generation, event,
            )));
        }

        if let Some(deadline) = drain_until
            && time::Instant::now() >= deadline
        {
            conn.close(
                now,
                VarInt::from_u32(H3_NO_ERROR),
                Bytes::from_static(b"shutdown"),
            );
            drain_until = None;
        }

        let quic_deadline = conn.poll_timeout().map(time::Instant::from_std);
        let wake_deadline = [quic_deadline, drain_until].into_iter().flatten().min();

        let demand_fut = body_demand.notified();
        tokio::pin!(demand_fut);
        demand_fut.as_mut().enable();

        let resp_paused = total_outbound_bytes >= MAX_H3_CONN_OUTBOUND_BYTES;
        tokio::select! {
            _ = shutdown.cancelled(), if !sent_goaway => {
                sent_goaway = true;
                if let Some(csid) = server_control_sid {
                    let mut goaway_bytes = BytesMut::with_capacity(16);
                    let _ = H3Frame::Goaway(max_bi_seen.saturating_add(4)).encode(&mut ByteWriter::new(&mut goaway_bytes));
                    outbound
                        .entry(csid)
                        .or_default()
                        .push_control(goaway_bytes.freeze(), &mut total_outbound_bytes);
                }
                for handler in active_handlers.values() {
                    handler.cancel.cancel();
                }
                drain_until = Some(time::Instant::now() + Duration::from_millis(1200));
            }
            msg = resp_rx.recv(), if !resp_paused => {
                if let Some(msg) = msg {
                    match msg {
                        StreamResponseMsg::Data { sid, chunk } => {
                            if active_handlers.contains_key(&sid) {
                                outbound
                                    .entry(sid)
                                    .or_default()
                                    .push(chunk, &mut total_outbound_bytes);
                            }
                        }
                        StreamResponseMsg::End { sid } => {
                            if active_handlers.remove(&sid).is_some() {
                                outbound.entry(sid).or_default().fin = true;
                            }
                        }
                        StreamResponseMsg::Reset { sid, code } => {
                            if active_handlers.remove(&sid).is_some() {
                                outbound.entry(sid).or_default().reset = Some(code);
                            }
                        }
                    }
                }
            }
            () = &mut demand_fut => {
                let sids: Vec<StreamId> = requests
                    .iter()
                    .filter(|(_, st)| !st.blocked)
                    .map(|(sid, _)| *sid)
                    .collect();
                for sid in sids {
                    drain_request_stream(
                        &mut conn,
                        sid,
                        &mut requests,
                        &mut outbound,
                        &mut active_handlers,
                        &mut total_outbound_bytes,
                        &app,
                        peer,
                        &shutdown,
                        &resp_tx,
                        &conn_budget,
                        &body_demand,
                        &mut handlers,
                    );
                }
            }
            result = async { feedback.as_mut().expect("guarded feedback").await }, if feedback.is_some() => {
                feedback = None;
                match result {
                    FeedbackResult::Resume(Some(event)) => conn.handle_event(*event),
                    FeedbackResult::Resume(None) => {}
                    FeedbackResult::Finished => break,
                }
            }
            Some(input) = ev_rx.recv(), if feedback.is_none() => {
                match input {
                    SessionInput::ConnectionEvent(ev) => conn.handle_event(*ev),
                }
            }
            _ = async {
                match wake_deadline {
                    Some(d) => time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                conn.handle_timeout(Instant::now());
            }
            Some(done) = handlers.join_next_with_id(), if !handlers.is_empty() => {
                match done {
                    Ok((task_id, (sid, HandlerExit::WatchExpired))) => {
                        // The response queue itself may be blocked. Reset from
                        // the driver and discard any late queued DATA for sid.
                        if active_handlers.get(&sid).is_some_and(|h| h.task_id == task_id) {
                            conn.send_stream(sid).reset_stream(VarInt::from_u32(H3_REQUEST_CANCELLED));
                            abort_stream(sid, &mut conn, &mut requests, &mut outbound, &mut active_handlers, &mut total_outbound_bytes);
                        }
                    }
                    Ok((_done_id, (_sid, HandlerExit::Finished))) => {
                        // Normal exit keeps `active_handlers` entry until `End`/`Reset` is drained
                        // from `resp_rx`, preventing fast responses from being dropped.
                    }
                    Err(err) => {
                        yams_diagnostics::log_task_exit!("h3.request", &err);
                        let task_id = err.id();
                        if let Some(sid) = active_handlers
                            .iter()
                            .find_map(|(sid, h)| (h.task_id == task_id).then_some(*sid))
                        {
                            active_handlers.remove(&sid);
                        }
                    }
                }
            }
        }

        // Poll quinn connection events.
        while let Some(ev) = conn.poll() {
            match ev {
                Event::Stream(StreamEvent::Opened { dir: Dir::Uni }) => {
                    while let Some(sid) = conn.streams().accept(Dir::Uni) {
                        drain_peer_uni_stream(&mut conn, &mut peer_uni, sid);
                    }
                }
                Event::Stream(StreamEvent::Opened { dir: Dir::Bi }) => {
                    while let Some(sid) = conn.streams().accept(Dir::Bi) {
                        max_bi_seen = max_bi_seen.max(sid.index() * 4);
                        requests.entry(sid).or_default();
                        drain_request_stream(
                            &mut conn,
                            sid,
                            &mut requests,
                            &mut outbound,
                            &mut active_handlers,
                            &mut total_outbound_bytes,
                            &app,
                            peer,
                            &shutdown,
                            &resp_tx,
                            &conn_budget,
                            &body_demand,
                            &mut handlers,
                        );
                    }
                }
                Event::Stream(StreamEvent::Readable { id }) => {
                    if peer_uni.is_tracked_non_request(id) {
                        drain_peer_uni_stream(&mut conn, &mut peer_uni, id);
                    } else if id.dir() == Dir::Bi {
                        if let Some(st) = requests.get_mut(&id) {
                            st.blocked = false;
                        }
                        drain_request_stream(
                            &mut conn,
                            id,
                            &mut requests,
                            &mut outbound,
                            &mut active_handlers,
                            &mut total_outbound_bytes,
                            &app,
                            peer,
                            &shutdown,
                            &resp_tx,
                            &conn_budget,
                            &body_demand,
                            &mut handlers,
                        );
                    }
                }
                Event::Stream(StreamEvent::Stopped { id, .. }) => {
                    peer_uni.remove_finished_or_reset(id);
                    if Some(id) != server_control_sid {
                        abort_stream(
                            id,
                            &mut conn,
                            &mut requests,
                            &mut outbound,
                            &mut active_handlers,
                            &mut total_outbound_bytes,
                        );
                    }
                }
                Event::ConnectionLost { .. } => {
                    for handler in active_handlers.values() {
                        handler.cancel.cancel();
                    }
                    handlers.abort_all();
                    while let Some(res) = handlers.join_next().await {
                        if let Err(err) = res {
                            yams_diagnostics::log_task_exit!("h3.request", &err);
                        }
                    }
                    return;
                }
                _ => {}
            }
        }
    }

    for handler in active_handlers.values() {
        handler.cancel.cancel();
    }
    handlers.abort_all();
    while let Some(res) = handlers.join_next().await {
        if let Err(err) = res {
            yams_diagnostics::log_task_exit!("h3.request", &err);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ValidatedRequestHeaders {
    method: Method,
    path: String,
    authority: Option<String>,
    headers: Vec<(HeaderName, HeaderValue)>,
}

fn is_forbidden_connection_header(name: &str) -> bool {
    matches!(
        name,
        "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding" | "upgrade"
    )
}

/// Strict RFC 9114 §4.1.2 / §4.2 / §4.3.1 request pseudo-header and header validation.
fn validate_h3_request_headers(fields: Vec<HeaderField>) -> Result<ValidatedRequestHeaders, u32> {
    let mut saw_regular = false;
    let mut method: Option<Method> = None;
    let mut scheme: Option<String> = None;
    let mut authority: Option<String> = None;
    let mut path: Option<String> = None;
    let mut host_header: Option<String> = None;
    let mut headers = Vec::with_capacity(fields.len());

    for field in fields {
        if field.name.is_empty() {
            return Err(H3_MESSAGE_ERROR);
        }
        if field.name.starts_with(':') {
            if saw_regular {
                return Err(H3_MESSAGE_ERROR);
            }
            match field.name.as_str() {
                ":method" => {
                    if method.is_some() || field.value.is_empty() {
                        return Err(H3_MESSAGE_ERROR);
                    }
                    method = Some(
                        Method::from_bytes(field.value.as_bytes()).map_err(|_| H3_MESSAGE_ERROR)?,
                    );
                }
                ":scheme" => {
                    if scheme.is_some()
                        || (!field.value.eq_ignore_ascii_case("https")
                            && !field.value.eq_ignore_ascii_case("http"))
                    {
                        return Err(H3_MESSAGE_ERROR);
                    }
                    scheme = Some(field.value);
                }
                ":authority" => {
                    if authority.is_some() || field.value.is_empty() {
                        return Err(H3_MESSAGE_ERROR);
                    }
                    HeaderValue::from_str(&field.value).map_err(|_| H3_MESSAGE_ERROR)?;
                    authority = Some(field.value);
                }
                ":path" => {
                    if path.is_some() || field.value.is_empty() {
                        return Err(H3_MESSAGE_ERROR);
                    }
                    path = Some(field.value);
                }
                _ => return Err(H3_MESSAGE_ERROR),
            }
            continue;
        }
        saw_regular = true;
        if field.name.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(H3_MESSAGE_ERROR);
        }
        if is_forbidden_connection_header(&field.name) {
            return Err(H3_MESSAGE_ERROR);
        }
        if field.name == "te" && !field.value.eq_ignore_ascii_case("trailers") {
            return Err(H3_MESSAGE_ERROR);
        }
        let hn = HeaderName::from_bytes(field.name.as_bytes()).map_err(|_| H3_MESSAGE_ERROR)?;
        let hv = HeaderValue::from_str(&field.value).map_err(|_| H3_MESSAGE_ERROR)?;
        if hn == HOST {
            if let Some(existing) = &host_header {
                if !existing.eq_ignore_ascii_case(&field.value) {
                    return Err(H3_MESSAGE_ERROR);
                }
            } else {
                host_header = Some(field.value);
            }
        }
        headers.push((hn, hv));
    }

    let (Some(method), Some(_scheme), Some(path)) = (method, scheme, path) else {
        return Err(H3_MESSAGE_ERROR);
    };
    if !path.starts_with('/') && !(method == Method::OPTIONS && path == "*") {
        return Err(H3_MESSAGE_ERROR);
    }
    if let (Some(auth), Some(host)) = (&authority, &host_header)
        && !auth.eq_ignore_ascii_case(host)
    {
        return Err(H3_MESSAGE_ERROR);
    }
    let set_host = if host_header.is_none() {
        authority
    } else {
        None
    };

    Ok(ValidatedRequestHeaders {
        method,
        path,
        authority: set_host,
        headers,
    })
}

fn validate_h3_trailers(fields: Vec<HeaderField>) -> Result<(), u32> {
    for field in fields {
        if field.name.is_empty()
            || field.name.starts_with(':')
            || field.name.bytes().any(|b| b.is_ascii_uppercase())
            || is_forbidden_connection_header(&field.name)
            || (field.name == "te" && !field.value.eq_ignore_ascii_case("trailers"))
        {
            return Err(H3_MESSAGE_ERROR);
        }
        HeaderName::from_bytes(field.name.as_bytes()).map_err(|_| H3_MESSAGE_ERROR)?;
        HeaderValue::from_str(&field.value).map_err(|_| H3_MESSAGE_ERROR)?;
    }
    Ok(())
}

#[inline]
fn quic_varint_len(first: u8) -> usize {
    1usize << (first >> 6)
}

fn try_decode_frame_header(buf: &mut BytesMut) -> Result<Option<(u64, u64)>, u32> {
    if buf.is_empty() {
        return Ok(None);
    }
    let t_len = quic_varint_len(buf[0]);
    if buf.len() < t_len {
        return Ok(None);
    }
    let l_len = match buf.get(t_len) {
        Some(&b) => quic_varint_len(b),
        None => return Ok(None),
    };
    if buf.len() < t_len + l_len {
        return Ok(None);
    }
    let mut reader = ByteReader::from_slice(&buf[..t_len + l_len]);
    let frame_type = read_varint_u64(&mut reader, "h3.frame_type").map_err(|_| H3_MESSAGE_ERROR)?;
    let frame_len = read_varint_u64(&mut reader, "h3.frame_len").map_err(|_| H3_MESSAGE_ERROR)?;
    buf.advance(t_len + l_len);
    Ok(Some((frame_type, frame_len)))
}

async fn send_h3_chunk(
    sid: StreamId,
    encoded: Bytes,
    resp_tx: &mpsc::Sender<StreamResponseMsg>,
    stream_budget: &Arc<Semaphore>,
    conn_budget: &Arc<Semaphore>,
    cancel: &CancellationToken,
) -> bool {
    let permit_count = u32::try_from(encoded.len()).unwrap_or(u32::MAX);
    let stream_permit = tokio::select! {
        biased;
        _ = cancel.cancelled() => return false,
        res = stream_budget.clone().acquire_many_owned(permit_count) => match res {
            Ok(p) => p,
            Err(_) => return false,
        },
    };
    let conn_permit = tokio::select! {
        biased;
        _ = cancel.cancelled() => return false,
        res = conn_budget.clone().acquire_many_owned(permit_count) => match res {
            Ok(p) => p,
            Err(_) => return false,
        },
    };
    let msg = StreamResponseMsg::Data {
        sid,
        chunk: OutboundChunk {
            bytes: encoded,
            watch: watch_delivery::current(),
            _stream_permit: Some(stream_permit),
            _conn_permit: Some(conn_permit),
        },
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        res = resp_tx.send(msg) => res.is_ok(),
    }
}

async fn deliver_response(
    sid: StreamId,
    app: axum::Router,
    req: Request<Body>,
    resp_tx: mpsc::Sender<StreamResponseMsg>,
    conn_budget: Arc<Semaphore>,
    handler_cancel: CancellationToken,
) -> HandlerExit {
    let transfer = async {
        let Ok(response) = app.oneshot(req).await;
        let (parts, mut body) =
            watch_delivery::protect(response, false, &handler_cancel).into_parts();
        let mut h3_headers = Vec::with_capacity(parts.headers.len() + 1);
        h3_headers.push(HeaderField::new(
            ":status",
            parts.status.as_u16().to_string(),
        ));
        for (k, v) in &parts.headers {
            let name = k.as_str();
            if is_forbidden_connection_header(name) || name == "te" {
                continue;
            }
            if let Ok(val) = v.to_str() {
                h3_headers.push(HeaderField::new(name, val));
            }
        }
        let mut head_bytes = BytesMut::with_capacity(128);
        if H3Frame::Headers(h3_headers)
            .encode(&mut ByteWriter::new(&mut head_bytes))
            .is_err()
            || head_bytes.len() > MAX_H3_HEADERS_BYTES
        {
            let _ = resp_tx
                .send(StreamResponseMsg::Reset {
                    sid,
                    code: H3_INTERNAL_ERROR,
                })
                .await;
            return;
        }
        let stream_budget = Arc::new(Semaphore::new(MAX_H3_STREAM_OUTBOUND_BYTES));
        if !send_h3_chunk(
            sid,
            head_bytes.freeze(),
            &resp_tx,
            &stream_budget,
            &conn_budget,
            &handler_cancel,
        )
        .await
        {
            return;
        }
        while let Some(frame_res) = body.frame().await {
            match frame_res {
                Ok(frame) => {
                    if let Ok(mut data) = frame.into_data() {
                        while !data.is_empty() {
                            let take = data.len().min(H3_RESPONSE_CHUNK_BYTES);
                            let slice = data.split_to(take);
                            let mut encoded = BytesMut::with_capacity(slice.len() + 16);
                            if H3Frame::Data(slice)
                                .encode(&mut ByteWriter::new(&mut encoded))
                                .is_err()
                            {
                                let _ = resp_tx
                                    .send(StreamResponseMsg::Reset {
                                        sid,
                                        code: H3_INTERNAL_ERROR,
                                    })
                                    .await;
                                return;
                            }
                            if !send_h3_chunk(
                                sid,
                                encoded.freeze(),
                                &resp_tx,
                                &stream_budget,
                                &conn_budget,
                                &handler_cancel,
                            )
                            .await
                            {
                                return;
                            }
                        }
                    }
                }
                Err(_) => {
                    let _ = resp_tx
                        .send(StreamResponseMsg::Reset {
                            sid,
                            code: H3_INTERNAL_ERROR,
                        })
                        .await;
                    return;
                }
            }
        }
        drop(body);
        let _ = resp_tx.send(StreamResponseMsg::End { sid }).await;
    };
    match watch_delivery::drive(transfer).await {
        Some(()) => HandlerExit::Finished,
        None => HandlerExit::WatchExpired,
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_request_stream(
    conn: &mut Connection,
    sid: StreamId,
    requests: &mut HashMap<StreamId, RequestBuf>,
    outbound: &mut HashMap<StreamId, OutboundStreamBuf>,
    active_handlers: &mut HashMap<StreamId, ActiveStreamHandler>,
    total_outbound_bytes: &mut usize,
    app: &axum::Router,
    peer: SocketAddr,
    shutdown: &CancellationToken,
    resp_tx: &mpsc::Sender<StreamResponseMsg>,
    conn_budget: &Arc<Semaphore>,
    body_demand: &Arc<Notify>,
    handlers: &mut JoinSet<(StreamId, HandlerExit)>,
) {
    let mut reset_error: Option<u32> = None;
    let mut peer_reset = false;
    let mut drop_stream_early = false;
    let mut dispatch_headers: Option<ValidatedRequestHeaders> = None;

    {
        let Some(state) = requests.get_mut(&sid) else {
            return;
        };

        // 1. Before headers complete, pull bytes up to MAX_H3_HEADERS_BYTES so AdmissionService runs before body buffering.
        if !state.headers_done && !state.fin && !state.blocked {
            let max_read = MAX_H3_HEADERS_BYTES.saturating_sub(state.rx.len());
            if max_read > 0
                && let Ok(mut chunks) = conn.recv_stream(sid).read(true)
            {
                let mut budget = max_read;
                while budget > 0 {
                    match chunks.next(budget.min(H3_REQUEST_CHUNK_BYTES)) {
                        Ok(Some(chunk)) => {
                            budget = budget.saturating_sub(chunk.bytes.len());
                            state.rx.extend_from_slice(&chunk.bytes);
                        }
                        Ok(None) => {
                            state.fin = true;
                            break;
                        }
                        Err(ReadError::Blocked) => {
                            state.blocked = true;
                            break;
                        }
                        Err(ReadError::Reset(_)) => {
                            peer_reset = true;
                            break;
                        }
                    }
                }
                let _ = chunks.finalize();
            }
        }

        if peer_reset {
            drop_stream_early = true;
        } else if !state.headers_done {
            match H3Frame::try_decode(&mut state.rx) {
                Ok(Some(H3Frame::Headers(fields))) => match validate_h3_request_headers(fields) {
                    Ok(validated) => {
                        state.headers_done = true;
                        dispatch_headers = Some(validated);
                    }
                    Err(code) => reset_error = Some(code),
                },
                Ok(Some(H3Frame::Data(_))) => reset_error = Some(H3_FRAME_UNEXPECTED),
                Ok(Some(_)) => {}
                Ok(None) => {
                    if state.fin || state.rx.len() >= MAX_H3_HEADERS_BYTES {
                        reset_error = Some(H3_MESSAGE_ERROR);
                    }
                }
                Err(_) => reset_error = Some(H3_MESSAGE_ERROR),
            }
        }
    }

    if drop_stream_early {
        abort_stream(
            sid,
            conn,
            requests,
            outbound,
            active_handlers,
            total_outbound_bytes,
        );
        return;
    }
    if let Some(code) = reset_error {
        outbound.entry(sid).or_default().reset = Some(code);
        requests.remove(&sid);
        return;
    }

    // 2. Dispatch request immediately after headers with a bounded demand-driven streaming body.
    if let Some(validated) = dispatch_headers {
        let mut builder = Request::builder()
            .method(validated.method)
            .uri(validated.path);
        if let Some(auth) = validated.authority
            && let Ok(hv) = HeaderValue::from_str(&auth)
        {
            builder = builder.header(HOST, hv);
        }
        for (k, v) in validated.headers {
            builder = builder.header(k, v);
        }
        let (body_tx, body_rx) = mpsc::channel(H3_REQUEST_BODY_QUEUE_CAP);
        let req_body = Body::new(H3RequestBody {
            rx: body_rx,
            demand: body_demand.clone(),
            ended: false,
        });
        let Ok(mut req) = builder.body(req_body) else {
            outbound.entry(sid).or_default().reset = Some(H3_MESSAGE_ERROR);
            requests.remove(&sid);
            return;
        };
        let stream_cancel = shutdown.child_token();
        req.extensions_mut().insert(ConnectInfo(peer));
        req.extensions_mut().insert(stream_cancel.clone());
        if let Some(state) = requests.get_mut(&sid) {
            state.body_tx = Some(body_tx);
        }

        let app = app.clone();
        let resp_tx = resp_tx.clone();
        let conn_budget = conn_budget.clone();
        let handler_cancel = stream_cancel.clone();
        let abort = handlers.spawn(async move {
            let exit = deliver_response(sid, app, req, resp_tx, conn_budget, handler_cancel).await;
            (sid, exit)
        });
        let task_id = abort.id();
        active_handlers.insert(
            sid,
            ActiveStreamHandler {
                cancel: stream_cancel,
                abort,
                task_id,
            },
        );
    }

    // 3. Incrementally forward request body bytes ONLY when downstream has queued capacity.
    let mut stop_recv = false;
    let mut finished = false;
    {
        let Some(state) = requests.get_mut(&sid) else {
            return;
        };
        if !state.headers_done {
            return;
        }
        let body_closed = state.body_tx.as_ref().is_some_and(mpsc::Sender::is_closed);
        if body_closed {
            state.body_tx.take();
            state.rx.clear();
            stop_recv = true;
            finished = true;
        } else {
            loop {
                // First flush any already-buffered bytes in `state.rx` into `body_tx`.
                match state.parse {
                    ReqFrameParse::Header => match try_decode_frame_header(&mut state.rx) {
                        Ok(Some((H3Frame::TYPE_DATA, len))) => {
                            if state.trailers_done {
                                reset_error = Some(H3_FRAME_UNEXPECTED);
                                break;
                            }
                            state.parse = ReqFrameParse::DataRemaining(len);
                            continue;
                        }
                        Ok(Some((H3Frame::TYPE_HEADERS, len))) => {
                            if state.trailers_done || len as usize > MAX_H3_HEADERS_BYTES {
                                reset_error = Some(H3_MESSAGE_ERROR);
                                break;
                            }
                            state.parse = ReqFrameParse::TrailersRemaining(len);
                            continue;
                        }
                        Ok(Some((t, len))) => {
                            // SETTINGS (0x04), GOAWAY (0x07), CANCEL_PUSH (0x03), MAX_PUSH_ID (0x0d)
                            if matches!(t, 0x03 | 0x04 | 0x07 | 0x0d) {
                                reset_error = Some(H3_FRAME_UNEXPECTED);
                                break;
                            }
                            state.parse = ReqFrameParse::SkipRemaining(len);
                            continue;
                        }
                        Ok(None) => {}
                        Err(code) => {
                            reset_error = Some(code);
                            break;
                        }
                    },
                    ReqFrameParse::DataRemaining(0) | ReqFrameParse::SkipRemaining(0) => {
                        state.parse = ReqFrameParse::Header;
                        continue;
                    }
                    ReqFrameParse::DataRemaining(rem) => {
                        if !state.rx.is_empty() {
                            let Some(ref tx) = state.body_tx else {
                                break;
                            };
                            let Ok(permit) = tx.try_reserve() else {
                                break;
                            };
                            let take = (state.rx.len() as u64)
                                .min(rem)
                                .min(H3_REQUEST_CHUNK_BYTES as u64)
                                as usize;
                            let chunk = state.rx.split_to(take).freeze();
                            permit.send(Ok(chunk));
                            state.parse = ReqFrameParse::DataRemaining(rem - take as u64);
                            continue;
                        }
                    }
                    ReqFrameParse::TrailersRemaining(len) => {
                        let need = len as usize;
                        if state.rx.len() >= need {
                            let mut full = BytesMut::with_capacity(need + 16);
                            let mut w = ByteWriter::new(&mut full);
                            let _ = moq_formats::varint::write_varint_u64(
                                &mut w,
                                H3Frame::TYPE_HEADERS,
                            );
                            let _ = moq_formats::varint::write_varint_u64(&mut w, len);
                            w.write_slice(&state.rx.split_to(need));
                            match H3Frame::try_decode(&mut full) {
                                Ok(Some(H3Frame::Headers(fields))) => {
                                    if validate_h3_trailers(fields).is_err() {
                                        reset_error = Some(H3_MESSAGE_ERROR);
                                        break;
                                    }
                                    state.trailers_done = true;
                                    state.parse = ReqFrameParse::Header;
                                    continue;
                                }
                                _ => {
                                    reset_error = Some(H3_MESSAGE_ERROR);
                                    break;
                                }
                            }
                        }
                    }
                    ReqFrameParse::SkipRemaining(rem) => {
                        if !state.rx.is_empty() {
                            let take = (state.rx.len() as u64).min(rem) as usize;
                            state.rx.advance(take);
                            state.parse = ReqFrameParse::SkipRemaining(rem - take as u64);
                            continue;
                        }
                    }
                }

                // Pull at most one chunk from QUIC only when downstream body has room (or we're parsing headers/skip).
                if state.fin || state.blocked {
                    break;
                }
                let can_pull = match state.parse {
                    ReqFrameParse::DataRemaining(_) => {
                        state.body_tx.as_ref().is_some_and(|tx| tx.capacity() > 0)
                    }
                    ReqFrameParse::Header | ReqFrameParse::TrailersRemaining(_) => {
                        state.rx.len() < MAX_H3_HEADERS_BYTES
                    }
                    ReqFrameParse::SkipRemaining(_) => state.rx.len() < H3_REQUEST_CHUNK_BYTES,
                };
                if !can_pull {
                    break;
                }
                let pull_cap = match state.parse {
                    ReqFrameParse::DataRemaining(rem) => {
                        rem.min(H3_REQUEST_CHUNK_BYTES as u64) as usize
                    }
                    ReqFrameParse::TrailersRemaining(rem) => {
                        (rem.saturating_sub(state.rx.len() as u64)).min(MAX_H3_HEADERS_BYTES as u64)
                            as usize
                    }
                    ReqFrameParse::Header => MAX_H3_HEADERS_BYTES
                        .saturating_sub(state.rx.len())
                        .min(H3_REQUEST_CHUNK_BYTES),
                    ReqFrameParse::SkipRemaining(rem) => {
                        rem.min(H3_REQUEST_CHUNK_BYTES as u64) as usize
                    }
                };
                if pull_cap == 0 {
                    break;
                }
                let mut pulled = false;
                if let Ok(mut chunks) = conn.recv_stream(sid).read(true) {
                    match chunks.next(pull_cap) {
                        Ok(Some(chunk)) => {
                            state.rx.extend_from_slice(&chunk.bytes);
                            pulled = true;
                        }
                        Ok(None) => {
                            state.fin = true;
                        }
                        Err(ReadError::Blocked) => {
                            state.blocked = true;
                        }
                        Err(ReadError::Reset(_)) => {
                            peer_reset = true;
                        }
                    }
                    let _ = chunks.finalize();
                }
                if peer_reset {
                    break;
                }
                if !pulled {
                    break;
                }
            }

            if !peer_reset && reset_error.is_none() && state.fin && state.rx.is_empty() {
                if !matches!(state.parse, ReqFrameParse::Header) {
                    reset_error = Some(H3_MESSAGE_ERROR);
                } else {
                    state.body_tx.take();
                    finished = true;
                }
            }
        }
    }

    if peer_reset {
        abort_stream(
            sid,
            conn,
            requests,
            outbound,
            active_handlers,
            total_outbound_bytes,
        );
        return;
    }
    if let Some(code) = reset_error {
        abort_stream(
            sid,
            conn,
            requests,
            outbound,
            active_handlers,
            total_outbound_bytes,
        );
        outbound.entry(sid).or_default().reset = Some(code);
        return;
    }
    if stop_recv {
        let _ = conn.recv_stream(sid).stop(VarInt::from_u32(H3_NO_ERROR));
    }
    if finished {
        requests.remove(&sid);
    }
}

/// Silence unused import lint when `StatusCode` is only referenced by tests/callers.
#[allow(dead_code)]
const _: StatusCode = StatusCode::OK;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn saturated_feedback_resumes_in_order_and_waits_for_drained_ack() {
        let (tx, mut rx) = mpsc::channel(1);
        let generation = tokio::spawn(async {}).id();
        let (reply, _response) = oneshot::channel();
        tx.try_send(EndpointFeedback {
            handle: ConnectionHandle(1),
            generation,
            event: EndpointEvent::drained(),
            reply,
        })
        .unwrap();
        let mut pending = Box::pin(exchange_feedback(
            &tx,
            ConnectionHandle(2),
            generation,
            EndpointEvent::drained(),
        ));
        assert!(futures::poll!(&mut pending).is_pending());
        assert_eq!(rx.recv().await.unwrap().handle, ConnectionHandle(1));
        assert!(futures::poll!(&mut pending).is_pending());
        let next = rx.recv().await.unwrap();
        assert_eq!(next.handle, ConnectionHandle(2));
        assert_eq!(next.generation, generation);
        assert!(next.event.is_drained());
        assert!(futures::poll!(&mut pending).is_pending());
        next.reply.send(None).unwrap();
        assert!(matches!(pending.await, FeedbackResult::Finished));
        assert!(rx.try_recv().is_err());

        drop(rx);
        assert!(matches!(
            exchange_feedback(
                &tx,
                ConnectionHandle(3),
                generation,
                EndpointEvent::drained()
            )
            .await,
            FeedbackResult::Finished
        ));
    }

    #[test]
    fn write_error_blocked_preserves_pending_bytes_and_fin() {
        struct MockWrite {
            calls: usize,
            block_after_first: bool,
            stopped: bool,
            finished: bool,
            reset: bool,
        }
        impl StreamWriteOps for MockWrite {
            fn write_bytes(&mut self, data: &[u8]) -> Result<usize, WriteError> {
                self.calls += 1;
                if self.stopped {
                    return Err(WriteError::Stopped(VarInt::from_u32(0)));
                }
                if self.block_after_first && self.calls > 1 {
                    return Err(WriteError::Blocked);
                }
                if self.block_after_first {
                    Ok(5.min(data.len()))
                } else {
                    Ok(data.len())
                }
            }
            fn finish_stream(&mut self) -> Result<(), quinn_proto::FinishError> {
                self.finished = true;
                Ok(())
            }
            fn reset_stream(&mut self, _code: VarInt) {
                self.reset = true;
            }
        }

        let mut buf = OutboundStreamBuf::default();
        let mut total = 0usize;
        buf.push_control(Bytes::from_static(b"hello world"), &mut total);
        buf.fin = true;

        let mut mock = MockWrite {
            calls: 0,
            block_after_first: true,
            stopped: false,
            finished: false,
            reset: false,
        };
        assert_eq!(
            flush_outbound_buf(&mut buf, &mut total, &mut mock),
            FlushOutcome::Keep
        );
        assert_eq!(total, 6);
        assert_eq!(buf.queued_bytes, 6);
        assert!(buf.fin);
        assert!(!mock.finished);
        assert!(!mock.reset);
        assert_eq!(buf.pending.front().unwrap().bytes.as_ref(), b" world");

        mock.block_after_first = false;
        assert_eq!(
            flush_outbound_buf(&mut buf, &mut total, &mut mock),
            FlushOutcome::Done
        );
        assert_eq!(total, 0);
        assert!(mock.finished);
        assert!(!mock.reset);

        // Stopped clears bytes and signals abort.
        buf.push_control(Bytes::from_static(b"abc"), &mut total);
        buf.fin = true;
        mock.stopped = true;
        assert_eq!(
            flush_outbound_buf(&mut buf, &mut total, &mut mock),
            FlushOutcome::Aborted
        );
        assert_eq!(total, 0);
        assert!(buf.pending.is_empty());
    }

    #[test]
    fn pseudo_header_validation_enforces_rfc9114_rules() {
        let ok = validate_h3_request_headers(vec![
            HeaderField::new(":method", "GET"),
            HeaderField::new(":scheme", "https"),
            HeaderField::new(":authority", "example.com"),
            HeaderField::new(":path", "/live/test"),
            HeaderField::new("host", "example.com"),
            HeaderField::new("te", "trailers"),
        ])
        .unwrap();
        assert_eq!(ok.method, Method::GET);
        assert_eq!(ok.path, "/live/test");
        assert!(ok.authority.is_none());

        let cases: Vec<Vec<(&str, &str)>> = vec![
            // Pseudo-header after regular header
            vec![
                (":method", "GET"),
                (":scheme", "https"),
                ("accept", "*/*"),
                (":path", "/"),
            ],
            // Duplicate :method
            vec![
                (":method", "GET"),
                (":method", "POST"),
                (":scheme", "https"),
                (":path", "/"),
            ],
            // Missing :scheme
            vec![(":method", "GET"), (":path", "/")],
            // Missing :path
            vec![(":method", "GET"), (":scheme", "https")],
            // Unknown pseudo-header
            vec![
                (":method", "GET"),
                (":scheme", "https"),
                (":path", "/"),
                (":status", "200"),
            ],
            // Uppercase header name
            vec![
                (":method", "GET"),
                (":scheme", "https"),
                (":path", "/"),
                ("User-Agent", "yams"),
            ],
            // Forbidden connection-specific headers
            vec![
                (":method", "GET"),
                (":scheme", "https"),
                (":path", "/"),
                ("connection", "keep-alive"),
            ],
            vec![
                (":method", "GET"),
                (":scheme", "https"),
                (":path", "/"),
                ("transfer-encoding", "chunked"),
            ],
            vec![
                (":method", "GET"),
                (":scheme", "https"),
                (":path", "/"),
                ("te", "gzip"),
            ],
            // :authority / host mismatch
            vec![
                (":method", "GET"),
                (":scheme", "https"),
                (":authority", "a.example"),
                (":path", "/"),
                ("host", "b.example"),
            ],
        ];
        for fields in cases {
            let hdrs = fields
                .into_iter()
                .map(|(k, v)| HeaderField::new(k, v))
                .collect();
            assert_eq!(validate_h3_request_headers(hdrs), Err(H3_MESSAGE_ERROR));
        }
    }

    #[tokio::test]
    async fn send_h3_chunk_applies_stream_and_conn_backpressure() {
        let (resp_tx, mut resp_rx) = mpsc::channel(4);
        let stream_budget = Arc::new(Semaphore::new(8));
        let conn_budget = Arc::new(Semaphore::new(16));
        let cancel = CancellationToken::new();
        let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 0);

        assert!(
            send_h3_chunk(
                sid,
                Bytes::from_static(b"12345678"),
                &resp_tx,
                &stream_budget,
                &conn_budget,
                &cancel,
            )
            .await
        );
        assert_eq!(stream_budget.available_permits(), 0);
        assert_eq!(conn_budget.available_permits(), 8);

        // Second chunk must block until the queued chunk is dropped (simulating socket drain).
        let tx2 = resp_tx.clone();
        let sb2 = stream_budget.clone();
        let cb2 = conn_budget.clone();
        let c2 = cancel.clone();
        let blocked = tokio::spawn(async move {
            send_h3_chunk(sid, Bytes::from_static(b"abcd"), &tx2, &sb2, &cb2, &c2).await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!blocked.is_finished());

        let first = resp_rx.recv().await.unwrap();
        drop(first);
        assert!(blocked.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn h3_watch_expires_even_when_the_response_queue_cannot_accept_a_reset() {
        use crate::routes::tests::node::{service, short_grant};
        use crate::server::NODE_WATCH_LIMIT;

        let capacity = Capacity::new(1, 1);
        let (mut center, app) = service(short_grant(), capacity.clone()).await;
        let stop = CancellationToken::new();
        let check = async {
            let sid = StreamId::new(quinn_proto::Side::Client, Dir::Bi, 0);
            let (tx, mut rx) = mpsc::channel(1);
            let budget = Arc::new(Semaphore::new(MAX_H3_CONN_OUTBOUND_BYTES));
            let mut req = Request::get(crate::routes::NODE_WATCH_PATH)
                .body(Body::empty())
                .unwrap();
            req.extensions_mut()
                .insert(ConnectInfo("127.0.0.1:42".parse::<SocketAddr>().unwrap()));
            req.extensions_mut().insert(stop.clone());
            let handler = deliver_response(sid, app, req, tx, budget.clone(), stop.clone());
            tokio::pin!(handler);
            let headers = tokio::select! {
                msg = rx.recv() => msg.unwrap(),
                _ = &mut handler => panic!("watch terminated before headers"),
            };
            assert!(matches!(headers, StreamResponseMsg::Data { .. }));
            assert!(futures::poll!(&mut handler).is_pending());
            assert_eq!(rx.len(), 1);
            assert_eq!(capacity.available_node_watches(), NODE_WATCH_LIMIT - 1);
            tokio::time::advance(Duration::from_millis(50)).await;
            assert!(matches!(
                futures::poll!(&mut handler),
                Poll::Ready(HandlerExit::WatchExpired)
            ));
            assert_eq!(capacity.available_node_watches(), NODE_WATCH_LIMIT);
            drop((headers, rx));
            assert_eq!(budget.available_permits(), MAX_H3_CONN_OUTBOUND_BYTES);
            stop.cancel();
        };
        let (_, exit) = tokio::join!(check, center.run_until(stop.cancelled()));
        exit.unwrap();
    }

    #[tokio::test]
    async fn h3_request_body_drop_signals_demand_and_stops_buffering() {
        let demand = Arc::new(Notify::new());
        let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(2);
        let body = H3RequestBody {
            rx,
            demand: demand.clone(),
            ended: false,
        };
        let wait = demand.notified();
        tokio::pin!(wait);
        wait.as_mut().enable();
        drop(body);
        assert!(tx.is_closed());
        tokio::time::timeout(Duration::from_millis(100), wait)
            .await
            .expect("dropping H3RequestBody must notify connection loop immediately");
    }

    #[test]
    fn peer_uni_streams_reject_duplicates_stop_unknown_and_enforce_control_grammar() {
        let uni = |i: u64| StreamId::new(quinn_proto::Side::Client, Dir::Uni, i);

        // 1. Unknown uni-streams emit STOP_SENDING(H3_STREAM_CREATION_ERROR), stay bounded, and clear on finish/reset.
        let mut state = PeerUniStreams::default();
        for i in 0..(MAX_H3_IGNORED_UNI_STREAMS as u64 + 16) {
            let sid = uni(i);
            let mut buf = BytesMut::new();
            moq_formats::varint::write_varint_u64(&mut ByteWriter::new(&mut buf), 0x2f).unwrap();
            assert!(matches!(
                state.feed_stream(sid, &buf),
                UniStreamAction::StopSending(H3_STREAM_CREATION_ERROR)
            ));
            assert!(state.ignored_uni.len() <= MAX_H3_IGNORED_UNI_STREAMS);
        }
        state.remove_finished_or_reset(uni(0));
        assert!(!state.ignored_uni.contains(&uni(0)));

        // 2. Duplicate Control, QPACK Encoder, and QPACK Decoder fail with H3_STREAM_CREATION_ERROR
        //    without overwriting the original stream ID.
        let mut state = PeerUniStreams::default();
        let ctrl1 = uni(0);
        let ctrl2 = uni(1);
        let qenc1 = uni(2);
        let qenc2 = uni(3);
        let qdec1 = uni(4);
        let qdec2 = uni(5);
        assert!(matches!(
            state.feed_stream(ctrl1, &[H3UniStreamType::ID_CONTROL as u8]),
            UniStreamAction::Continue
        ));
        assert_eq!(state.control_sid, Some(ctrl1));
        assert!(matches!(
            state.feed_stream(ctrl2, &[H3UniStreamType::ID_CONTROL as u8]),
            UniStreamAction::CloseConnection {
                code: H3_STREAM_CREATION_ERROR,
                ..
            }
        ));
        assert_eq!(state.control_sid, Some(ctrl1));

        assert!(matches!(
            state.feed_stream(qenc1, &[H3UniStreamType::ID_QPACK_ENCODER as u8]),
            UniStreamAction::Continue
        ));
        assert!(matches!(
            state.feed_stream(qenc2, &[H3UniStreamType::ID_QPACK_ENCODER as u8]),
            UniStreamAction::CloseConnection {
                code: H3_STREAM_CREATION_ERROR,
                ..
            }
        ));
        assert_eq!(state.qpack_enc_sid, Some(qenc1));

        assert!(matches!(
            state.feed_stream(qdec1, &[H3UniStreamType::ID_QPACK_DECODER as u8]),
            UniStreamAction::Continue
        ));
        assert!(matches!(
            state.feed_stream(qdec2, &[H3UniStreamType::ID_QPACK_DECODER as u8]),
            UniStreamAction::CloseConnection {
                code: H3_STREAM_CREATION_ERROR,
                ..
            }
        ));
        assert_eq!(state.qpack_dec_sid, Some(qdec1));

        // Client push stream is rejected with H3_STREAM_CREATION_ERROR.
        assert!(matches!(
            state.feed_stream(uni(6), &[H3UniStreamType::ID_PUSH as u8]),
            UniStreamAction::CloseConnection {
                code: H3_STREAM_CREATION_ERROR,
                ..
            }
        ));

        // 3. Split multi-byte stream type varint classifies cleanly and processes trailing SETTINGS immediately.
        let mut state = PeerUniStreams::default();
        let init = H3Frame::encode_http3_control_stream_init();
        assert!(matches!(
            state.feed_stream(uni(10), &[]),
            UniStreamAction::Continue
        ));
        assert!(matches!(
            state.feed_stream(uni(10), &init),
            UniStreamAction::Continue
        ));
        assert!(state.control_settings_seen);

        // GOAWAY and unknown extension frames after SETTINGS are allowed.
        let mut goaway = BytesMut::new();
        H3Frame::Goaway(4)
            .encode(&mut ByteWriter::new(&mut goaway))
            .unwrap();
        assert!(matches!(
            state.feed_stream(uni(10), &goaway),
            UniStreamAction::Continue
        ));

        // Duplicate SETTINGS, DATA, and HEADERS after SETTINGS close with H3_FRAME_UNEXPECTED.
        let mut settings = BytesMut::new();
        H3Frame::Settings(vec![])
            .encode(&mut ByteWriter::new(&mut settings))
            .unwrap();
        assert!(matches!(
            state.feed_stream(uni(10), &settings),
            UniStreamAction::CloseConnection {
                code: H3_FRAME_UNEXPECTED,
                ..
            }
        ));
        for bad_frame in [
            H3Frame::Data(Bytes::from_static(b"x")),
            H3Frame::Headers(vec![HeaderField::new(":method", "GET")]),
        ] {
            let mut st = PeerUniStreams::default();
            assert!(matches!(
                st.feed_stream(uni(0), &init),
                UniStreamAction::Continue
            ));
            let mut encoded = BytesMut::new();
            bad_frame
                .encode(&mut ByteWriter::new(&mut encoded))
                .unwrap();
            assert!(matches!(
                st.feed_stream(uni(0), &encoded),
                UniStreamAction::CloseConnection {
                    code: H3_FRAME_UNEXPECTED,
                    ..
                }
            ));
        }

        // 4. First frame other than SETTINGS fails with H3_MISSING_SETTINGS.
        let mut st = PeerUniStreams::default();
        assert!(matches!(
            st.feed_stream(uni(0), &[H3UniStreamType::ID_CONTROL as u8]),
            UniStreamAction::Continue
        ));
        assert!(matches!(
            st.feed_stream(uni(0), &goaway),
            UniStreamAction::CloseConnection {
                code: H3_MISSING_SETTINGS,
                ..
            }
        ));

        // 5. Malformed control frame (reserved HTTP/2 setting 0x02) fails with H3_FRAME_ERROR.
        let mut st = PeerUniStreams::default();
        let mut bad_settings = BytesMut::new();
        H3Frame::Settings(vec![(0x02, 0)])
            .encode(&mut ByteWriter::new(&mut bad_settings))
            .unwrap();
        assert!(matches!(
            st.feed_stream(uni(0), &[H3UniStreamType::ID_CONTROL as u8]),
            UniStreamAction::Continue
        ));
        assert!(matches!(
            st.feed_stream(uni(0), &bad_settings),
            UniStreamAction::CloseConnection {
                code: H3_FRAME_ERROR,
                ..
            }
        ));

        // 6. Declared control frame length overflowing buffer limit fails with H3_FRAME_ERROR without panicking.
        let mut st = PeerUniStreams::default();
        let mut huge = BytesMut::new();
        let mut w = ByteWriter::new(&mut huge);
        moq_formats::varint::write_varint_u64(&mut w, H3Frame::TYPE_SETTINGS).unwrap();
        moq_formats::varint::write_varint_u64(&mut w, moq_formats::varint::QUIC_VARINT_MAX)
            .unwrap();
        assert!(matches!(
            st.feed_stream(uni(0), &[H3UniStreamType::ID_CONTROL as u8]),
            UniStreamAction::Continue
        ));
        assert!(matches!(
            st.feed_stream(uni(0), &huge),
            UniStreamAction::CloseConnection {
                code: H3_FRAME_ERROR,
                ..
            }
        ));
    }
}
