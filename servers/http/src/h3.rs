//! HTTP/3 (RFC 9114) listener built directly on `quinn-proto` and `moq-formats::webtransport`,
//! dispatching standard HTTP/3 requests into the shared Axum [`HttpServer`](crate::server::HttpServer) router.

use std::{
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{HeaderName, HeaderValue, Method, Request, StatusCode},
};
use http_body_util::BodyExt as _;
use moq_formats::{
    varint::read_varint_u64,
    webtransport::{H3Frame, H3UniStreamType, qpack::HeaderField},
};
use quinn_proto::{
    Connection, ConnectionEvent, ConnectionHandle, DatagramEvent, Dir, Endpoint, EndpointConfig,
    EndpointEvent, Event, ReadError, ServerConfig, StreamEvent, StreamId, TransportConfig, VarInt,
};
use rustls::{ServerConfig as RustlsServerConfig, server::ResolvesServerCert};
use server_utils::tls::ValidatedCertBundle;
use tokio::{net::UdpSocket, sync::mpsc, task::JoinSet, time};
use tokio_util::{
    bytes::{Buf, Bytes, BytesMut},
    sync::CancellationToken,
};
use tower::ServiceExt as _;
use wire_codec::{ByteReader, ByteWriter, WireEncode};
use yams_diagnostics::{ContextError, FailureCount, frame, reason};

use crate::{
    errors::{HttpServerError, HttpServerResult},
    server::{HttpServer, HttpServerContext},
};

const H3_ALPN: &[u8] = b"h3";
const H3_NO_ERROR: u32 = 0x0100;
const H3_INTERNAL_ERROR: u32 = 0x0102;
const H3_MESSAGE_ERROR: u32 = 0x010e;
const H3_FRAME_UNEXPECTED: u32 = 0x0105;

const MAX_H3_SESSIONS: usize = 1024;
const MAX_H3_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_H3_CONTROL_BUF_BYTES: usize = 64 * 1024;
const SESSION_CHANNEL_CAP: usize = 512;
const STREAM_RESP_CHANNEL_CAP: usize = 64;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

struct EndpointFeedback {
    handle: ConnectionHandle,
    generation: tokio::task::Id,
    event: EndpointEvent,
}

enum SessionInput {
    ConnectionEvent(Box<ConnectionEvent>),
}

struct SessionRoute {
    task: tokio::task::AbortHandle,
    events: mpsc::Sender<SessionInput>,
    dropped: FailureCount,
}

impl SessionRoute {
    fn forward(&mut self, input: SessionInput) {
        match self.events.try_send(input) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                if let Some(count) = self.dropped.record() {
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

enum StreamResponseMsg {
    Head { sid: StreamId, bytes: Bytes },
    Data { sid: StreamId, bytes: Bytes },
    End { sid: StreamId },
    Reset { sid: StreamId, code: u32 },
}

#[derive(Default)]
struct OutboundStreamBuf {
    pending: BytesMut,
    fin: bool,
    reset: Option<u32>,
}

struct RequestBuf {
    rx: BytesMut,
    method: Option<Method>,
    scheme: Option<String>,
    authority: Option<String>,
    path: Option<String>,
    headers: Vec<(HeaderName, HeaderValue)>,
    body: BytesMut,
    headers_done: bool,
    dispatched: bool,
}

impl Default for RequestBuf {
    fn default() -> Self {
        Self {
            rx: BytesMut::new(),
            method: None,
            scheme: None,
            authority: None,
            path: None,
            headers: Vec::new(),
            body: BytesMut::new(),
            headers_done: false,
            dispatched: false,
        }
    }
}

pub struct PreparedHttp3Server {
    quic_server_cfg: Arc<ServerConfig>,
    socket: Arc<UdpSocket>,
    local_addr: SocketAddr,
    context: HttpServerContext,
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
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub async fn run_until(self, shutdown: CancellationToken) -> HttpServerResult<()> {
        let mut discovery = self.context.protocols_info.clone();
        let app = HttpServer::build_router(self.context);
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
        let (ep_tx, mut ep_rx) = mpsc::channel::<EndpointFeedback>(SESSION_CHANNEL_CAP);
        let mut tasks = JoinSet::new();
        let mut sessions: HashMap<ConnectionHandle, SessionRoute> = HashMap::new();
        let conn_shutdown = CancellationToken::new();
        let mut recv_buf = vec![0u8; 65536];
        let mut resp_buf = Vec::with_capacity(4096);
        let mut refused = FailureCount::default();

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                Some(result) = tasks.join_next_with_id() => {
                    reap_session(&mut endpoint, &mut sessions, result);
                }
                recv = self.socket.recv_from(&mut recv_buf) => {
                    let (n, src_addr) = match recv {
                        Ok(pair) => pair,
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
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
                                if let Some(count) = refused.record() {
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
                Some(fb) = ep_rx.recv() => {
                    let Some(route) = sessions.get(&fb.handle).filter(|r| r.task.id() == fb.generation) else {
                        continue;
                    };
                    let drained = fb.event.is_drained();
                    if let Some(ev) = endpoint.handle_event(fb.handle, fb.event) {
                        route.events.try_send(SessionInput::ConnectionEvent(Box::new(ev))).ok();
                    }
                    if drained {
                        sessions.remove(&fb.handle);
                    }
                }
            }
        }

        conn_shutdown.cancel();
        let drain_deadline = time::Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
        while !tasks.is_empty() {
            match time::timeout_at(drain_deadline, tasks.join_next()).await {
                Ok(Some(Ok(()))) => {}
                Ok(Some(Err(err))) => yams_diagnostics::log_task_exit!("h3.session", &err),
                Ok(None) => break,
                Err(_) => {
                    tasks.abort_all();
                    while let Some(res) = tasks.join_next().await {
                        if let Err(err) = res {
                            yams_diagnostics::log_task_exit!("h3.session", &err);
                        }
                    }
                    break;
                }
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
    let mut peer_control_sid: Option<StreamId> = None;
    let mut peer_control_buf = BytesMut::new();
    let mut ignored_uni = HashSet::new();
    let mut requests: HashMap<StreamId, RequestBuf> = HashMap::new();
    let mut outbound: HashMap<StreamId, OutboundStreamBuf> = HashMap::new();
    let mut max_bi_seen: u64 = 0;
    let (resp_tx, mut resp_rx) = mpsc::channel::<StreamResponseMsg>(STREAM_RESP_CHANNEL_CAP);
    let mut handlers = JoinSet::new();
    let mut sent_goaway = false;
    let mut drain_until: Option<time::Instant> = None;

    loop {
        let now = Instant::now();
        if !control_stream_opened
            && !conn.is_closed()
            && let Some(sid) = conn.streams().open(Dir::Uni)
        {
            control_stream_opened = true;
            server_control_sid = Some(sid);
            let init = H3Frame::encode_http3_control_stream_init();
            let entry = outbound.entry(sid).or_default();
            entry.pending.extend_from_slice(&init);
        }

        // Flush queued bytes on all active send streams.
        let sids: Vec<StreamId> = outbound.keys().copied().collect();
        for sid in sids {
            let mut remove = false;
            if let Some(buf) = outbound.get_mut(&sid) {
                let mut send = conn.send_stream(sid);
                if let Some(code) = buf.reset.take() {
                    let _ = send.reset(VarInt::from_u32(code));
                    remove = true;
                } else {
                    while !buf.pending.is_empty() {
                        match send.write(&buf.pending) {
                            Ok(0) => break,
                            Ok(n) => buf.pending.advance(n),
                            Err(_) => {
                                remove = true;
                                break;
                            }
                        }
                    }
                    if !remove && buf.pending.is_empty() && buf.fin {
                        let _ = send.finish();
                        remove = true;
                    }
                }
            }
            if remove {
                outbound.remove(&sid);
            }
        }

        // Flush QUIC datagrams.
        while let Some(transmit) = conn.poll_transmit(now, 1, &mut tx_buf) {
            let _ = socket
                .send_to(&tx_buf[..transmit.size], transmit.destination)
                .await;
            tx_buf.clear();
        }

        // Forward EndpointEvents back to endpoint task.
        let mut drained = false;
        while let Some(ep_ev) = conn.poll_endpoint_events() {
            if ep_ev.is_drained() {
                drained = true;
            }
            let _ = ep_tx
                .send(EndpointFeedback {
                    handle,
                    generation,
                    event: ep_ev,
                })
                .await;
        }
        if drained {
            break;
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
        let wake_deadline = match (quic_deadline, drain_until) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };

        tokio::select! {
            _ = shutdown.cancelled(), if !sent_goaway => {
                sent_goaway = true;
                if let Some(csid) = server_control_sid {
                    let mut goaway_bytes = BytesMut::with_capacity(16);
                    let _ = H3Frame::Goaway(max_bi_seen.saturating_add(4)).encode(&mut ByteWriter::new(&mut goaway_bytes));
                    outbound.entry(csid).or_default().pending.extend_from_slice(&goaway_bytes);
                }
                drain_until = Some(time::Instant::now() + Duration::from_millis(1200));
            }
            msg = resp_rx.recv() => {
                if let Some(msg) = msg {
                    match msg {
                        StreamResponseMsg::Head { sid, bytes }
                        | StreamResponseMsg::Data { sid, bytes } => {
                            outbound.entry(sid).or_default().pending.extend_from_slice(&bytes);
                        }
                        StreamResponseMsg::End { sid } => {
                            outbound.entry(sid).or_default().fin = true;
                        }
                        StreamResponseMsg::Reset { sid, code } => {
                            outbound.entry(sid).or_default().reset = Some(code);
                        }
                    }
                }
            }
            Some(input) = ev_rx.recv() => {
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
            Some(_) = handlers.join_next(), if !handlers.is_empty() => {}
        }

        // Poll quinn connection events.
        while let Some(ev) = conn.poll() {
            match ev {
                Event::Stream(StreamEvent::Opened { dir: Dir::Uni }) => {
                    while let Some(sid) = conn.streams().accept(Dir::Uni) {
                        if (peer_control_sid.is_none() || !ignored_uni.contains(&sid))
                            && let Ok(mut chunks) = conn.recv_stream(sid).read(true)
                        {
                            if let Ok(Some(chunk)) = chunks.next(16) {
                                let mut reader = ByteReader::from_slice(&chunk.bytes);
                                if let Ok(stream_type) =
                                    read_varint_u64(&mut reader, "h3.uni_stream_type")
                                {
                                    match H3UniStreamType::from_wire(stream_type) {
                                        H3UniStreamType::Control => {
                                            peer_control_sid = Some(sid);
                                            let rem = reader.remaining();
                                            if rem > 0 {
                                                let bytes =
                                                    reader.read_bytes(rem).unwrap_or_default();
                                                peer_control_buf.extend_from_slice(&bytes);
                                            }
                                        }
                                        H3UniStreamType::QpackEncoder
                                        | H3UniStreamType::QpackDecoder => {
                                            ignored_uni.insert(sid);
                                        }
                                        _ => {
                                            ignored_uni.insert(sid);
                                        }
                                    }
                                }
                            }
                            let _ = chunks.finalize();
                        }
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
                            &app,
                            peer,
                            &shutdown,
                            &resp_tx,
                            &mut handlers,
                        );
                    }
                }
                Event::Stream(StreamEvent::Readable { id }) => {
                    if Some(id) == peer_control_sid {
                        let mut overflow = false;
                        if let Ok(mut chunks) = conn.recv_stream(id).read(true) {
                            while let Ok(Some(chunk)) = chunks.next(4096) {
                                if peer_control_buf.len().saturating_add(chunk.bytes.len())
                                    > MAX_H3_CONTROL_BUF_BYTES
                                {
                                    overflow = true;
                                    break;
                                }
                                peer_control_buf.extend_from_slice(&chunk.bytes);
                            }
                            let _ = chunks.finalize();
                        }
                        if overflow {
                            conn.close(
                                Instant::now(),
                                VarInt::from_u32(H3_FRAME_UNEXPECTED),
                                Bytes::from_static(b"control buffer overflow"),
                            );
                        } else {
                            while let Ok(Some(_frame)) = H3Frame::try_decode(&mut peer_control_buf)
                            {
                            }
                        }
                    } else if ignored_uni.contains(&id) {
                        if let Ok(mut chunks) = conn.recv_stream(id).read(true) {
                            while let Ok(Some(_)) = chunks.next(4096) {}
                            let _ = chunks.finalize();
                        }
                    } else if id.dir() == Dir::Bi {
                        drain_request_stream(
                            &mut conn,
                            id,
                            &mut requests,
                            &mut outbound,
                            &app,
                            peer,
                            &shutdown,
                            &resp_tx,
                            &mut handlers,
                        );
                    }
                }
                Event::ConnectionLost { .. } => {
                    handlers.abort_all();
                    return;
                }
                _ => {}
            }
        }
    }

    handlers.abort_all();
    while let Some(res) = handlers.join_next().await {
        if let Err(err) = res {
            yams_diagnostics::log_task_exit!("h3.request", &err);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_request_stream(
    conn: &mut Connection,
    sid: StreamId,
    requests: &mut HashMap<StreamId, RequestBuf>,
    outbound: &mut HashMap<StreamId, OutboundStreamBuf>,
    app: &axum::Router,
    peer: SocketAddr,
    shutdown: &CancellationToken,
    resp_tx: &mpsc::Sender<StreamResponseMsg>,
    handlers: &mut JoinSet<()>,
) {
    let Some(state) = requests.get_mut(&sid) else {
        return;
    };
    let mut fin = false;
    let mut reset = false;
    if let Ok(mut chunks) = conn.recv_stream(sid).read(true) {
        loop {
            match chunks.next(16 * 1024) {
                Ok(Some(chunk)) => {
                    if state.rx.len().saturating_add(chunk.bytes.len())
                        > MAX_H3_REQUEST_BODY_BYTES + 64 * 1024
                    {
                        reset = true;
                        break;
                    }
                    state.rx.extend_from_slice(&chunk.bytes);
                }
                Ok(None) => {
                    fin = true;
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
    if reset {
        requests.remove(&sid);
        return;
    }

    loop {
        match H3Frame::try_decode(&mut state.rx) {
            Ok(Some(H3Frame::Headers(fields))) => {
                if state.headers_done {
                    continue;
                }
                for field in fields {
                    match field.name.as_str() {
                        ":method" => match Method::from_bytes(field.value.as_bytes()) {
                            Ok(m) => state.method = Some(m),
                            Err(_) => {
                                outbound.entry(sid).or_default().reset = Some(H3_MESSAGE_ERROR);
                                requests.remove(&sid);
                                return;
                            }
                        },
                        ":scheme" => state.scheme = Some(field.value),
                        ":authority" => state.authority = Some(field.value),
                        ":path" => state.path = Some(field.value),
                        name if name.starts_with(':') => {
                            outbound.entry(sid).or_default().reset = Some(H3_MESSAGE_ERROR);
                            requests.remove(&sid);
                            return;
                        }
                        name => {
                            if let (Ok(hn), Ok(hv)) = (
                                HeaderName::from_bytes(name.as_bytes()),
                                HeaderValue::from_str(&field.value),
                            ) {
                                state.headers.push((hn, hv));
                            }
                        }
                    }
                }
                state.headers_done = true;
            }
            Ok(Some(H3Frame::Data(data))) => {
                if !state.headers_done
                    || state.body.len().saturating_add(data.len()) > MAX_H3_REQUEST_BODY_BYTES
                {
                    outbound.entry(sid).or_default().reset = Some(H3_MESSAGE_ERROR);
                    requests.remove(&sid);
                    return;
                }
                state.body.extend_from_slice(&data);
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => {
                outbound.entry(sid).or_default().reset = Some(H3_MESSAGE_ERROR);
                requests.remove(&sid);
                return;
            }
        }
    }

    let ready_to_dispatch = state.headers_done
        && !state.dispatched
        && (fin
            || matches!(
                state.method,
                Some(Method::GET | Method::HEAD | Method::OPTIONS | Method::DELETE)
            ));
    if !ready_to_dispatch {
        return;
    }
    state.dispatched = true;
    let Some(method) = state.method.clone() else {
        outbound.entry(sid).or_default().reset = Some(H3_MESSAGE_ERROR);
        requests.remove(&sid);
        return;
    };
    let path = state.path.clone().unwrap_or_else(|| "/".to_owned());
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(auth) = &state.authority
        && let Ok(hv) = HeaderValue::from_str(auth)
    {
        builder = builder.header(axum::http::header::HOST, hv);
    }
    for (k, v) in state.headers.drain(..) {
        builder = builder.header(k, v);
    }
    let body_bytes = state.body.split().freeze();
    let Ok(mut req) = builder.body(Body::from(body_bytes)) else {
        outbound.entry(sid).or_default().reset = Some(H3_MESSAGE_ERROR);
        requests.remove(&sid);
        return;
    };
    req.extensions_mut().insert(ConnectInfo(peer));
    req.extensions_mut().insert(shutdown.child_token());
    let app = app.clone();
    let resp_tx = resp_tx.clone();
    handlers.spawn(async move {
        let Ok(response) = app.oneshot(req).await;
        let (parts, mut body) = response.into_parts();
        let mut h3_headers = Vec::with_capacity(parts.headers.len() + 1);
        h3_headers.push(HeaderField::new(
            ":status",
            parts.status.as_u16().to_string(),
        ));
        for (k, v) in &parts.headers {
            let name = k.as_str();
            if name.eq_ignore_ascii_case("connection")
                || name.eq_ignore_ascii_case("keep-alive")
                || name.eq_ignore_ascii_case("transfer-encoding")
                || name.eq_ignore_ascii_case("upgrade")
            {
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
        {
            let _ = resp_tx
                .send(StreamResponseMsg::Reset {
                    sid,
                    code: H3_INTERNAL_ERROR,
                })
                .await;
            return;
        }
        if resp_tx
            .send(StreamResponseMsg::Head {
                sid,
                bytes: head_bytes.freeze(),
            })
            .await
            .is_err()
        {
            return;
        }
        while let Some(frame_res) = body.frame().await {
            match frame_res {
                Ok(frame) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                    {
                        let mut encoded = BytesMut::with_capacity(data.len() + 16);
                        if H3Frame::Data(data)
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
                        if resp_tx
                            .send(StreamResponseMsg::Data {
                                sid,
                                bytes: encoded.freeze(),
                            })
                            .await
                            .is_err()
                        {
                            return;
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
        let _ = resp_tx.send(StreamResponseMsg::End { sid }).await;
    });
    if fin {
        requests.remove(&sid);
    }
}

/// Silence unused import lint when `StatusCode` is only referenced by tests/callers.
#[allow(dead_code)]
const _: StatusCode = StatusCode::OK;
