//! `hyper`-backed HTTP client backend (`#[cfg(feature = "hyper-client")]`).
//!
//! Drives `hyper::client::conn::http1::Connection` inline via cooperative `poll_fn` polling
//! (zero detached `tokio::spawn` background tasks) while preserving verbatim wire header capture
//! through [`TapHttpHeadIo`].

use std::{
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use http::{HeaderName, HeaderValue, Method, Request};
use http_body::{Body as _, Frame};
use http_body_util::Full;
use hyper::{
    body::Incoming,
    client::conn::{http1, http2},
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::bytes::{Bytes, BytesMut};

use yams_diagnostics::{ContextError, ResultExt, frame, reason};

use crate::{
    errors::{ClientUtilsError, ClientUtilsResult, HttpProtocolError},
    http::{
        HttpClientBackend, HttpClientConnection, HttpEndpoint, HttpMethod, HttpRequest,
        HttpResponseHead, HttpStreamingUpload, UploadProgress, message::response_header_value,
    },
    tap::{TapHttpHeadIo, WireTap},
    tls::ClientTlsConfig,
};

fn checked_header(
    index: usize,
    name: &str,
    value: &str,
) -> Result<(HeaderName, HeaderValue), HttpProtocolError> {
    let name = HeaderName::from_bytes(name.as_bytes()).ctx(HttpProtocolError::Header, |_| {
        frame!("http.header_name", index).with_reason(reason!("http.invalid_header_name"))
    })?;
    let value = HeaderValue::from_str(value).ctx(HttpProtocolError::Header, |_| {
        frame!("http.header_value", index).with_reason(reason!("http.invalid_header_value"))
    })?;
    Ok((name, value))
}

#[track_caller]
fn hyper_failure(
    variant: fn(ContextError) -> HttpProtocolError,
    operation: &'static str,
    error: hyper::Error,
) -> ClientUtilsError {
    let reason = if error.is_incomplete_message() {
        reason!("http.incomplete")
    } else if error.is_parse() {
        reason!("http.parse")
    } else if error.is_timeout() {
        reason!("http.timeout")
    } else if error.is_closed() {
        reason!("http.closed")
    } else {
        reason!("http.transport")
    };
    variant(ContextError::with_frame(
        error,
        frame!(operation).with_reason(reason),
    ))
    .into()
}

#[test]
fn invalid_headers_do_not_disclose_keys_or_values() {
    use yams_diagnostics::{DiagnosticReport, find_source};
    let err = checked_header(2, "PRIVATE_NAME bad", "ok").unwrap_err();
    assert!(find_source::<http::header::InvalidHeaderName>(&err).is_some());
    let value = checked_header(3, "authorization", "PRIVATE_VALUE\n").unwrap_err();
    assert!(find_source::<http::header::InvalidHeaderValue>(&value).is_some());
    for (error, index) in [(err, 2), (value, 3)] {
        let report = DiagnosticReport::capture(&error);
        assert!(report.to_string().contains(&format!("index={index}")));
        assert!(!format!("{error} {error:?} {report}").contains("PRIVATE_"));
    }
}

/// Allows resetting [`TapHttpHeadIo`]'s per-exchange header sniffers across Keep-Alive requests
/// while `hyper::client::conn::http1::Connection` owns the inner I/O stream.
struct ResettableTapIo<S, T: WireTap> {
    inner: TapHttpHeadIo<S, T>,
    reset_flag: Arc<AtomicBool>,
}

impl<S, T: WireTap> ResettableTapIo<S, T> {
    fn check_reset(&mut self) {
        if T::ENABLED && self.reset_flag.swap(false, Ordering::AcqRel) {
            self.inner.prepare_next_exchange();
        }
    }
}

impl<S: AsyncRead + Unpin, T: WireTap> AsyncRead for ResettableTapIo<S, T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.check_reset();
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin, T: WireTap> AsyncWrite for ResettableTapIo<S, T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.check_reset();
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

enum HyperSender<B> {
    Http1(http1::SendRequest<B>),
    Http2(http2::SendRequest<B>),
}

impl<B> HyperSender<B>
where
    B: http_body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<hyper::Result<()>> {
        match self {
            Self::Http1(s) => s.poll_ready(cx),
            Self::Http2(s) => s.poll_ready(cx),
        }
    }

    fn send_request(&mut self, req: Request<B>) -> RespFuture {
        match self {
            Self::Http1(s) => Box::pin(s.send_request(req)),
            Self::Http2(s) => Box::pin(s.send_request(req)),
        }
    }
}

fn effective_tls_for_hyper<'a>(
    endpoint: &HttpEndpoint,
    tls_cfg: &'a ClientTlsConfig,
) -> Option<std::borrow::Cow<'a, ClientTlsConfig>> {
    if !endpoint.is_tls {
        return None;
    }
    if tls_cfg.alpn_protocols.is_empty() {
        Some(std::borrow::Cow::Owned(
            tls_cfg
                .clone()
                .with_alpn(vec![b"h2".to_vec(), b"http/1.1".to_vec()]),
        ))
    } else {
        Some(std::borrow::Cow::Borrowed(tls_cfg))
    }
}

fn is_forbidden_h2_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("host")
        || name.eq_ignore_ascii_case("connection")
        || name.eq_ignore_ascii_case("keep-alive")
        || name.eq_ignore_ascii_case("transfer-encoding")
        || name.eq_ignore_ascii_case("proxy-connection")
        || name.eq_ignore_ascii_case("upgrade")
}

fn format_h2_uri(authority: &str, target: &str) -> String {
    if target.starts_with("https://") || target.starts_with("http://") {
        target.to_owned()
    } else if target.starts_with('/') {
        format!("https://{authority}{target}")
    } else {
        format!("https://{authority}/{target}")
    }
}

/// Tracks request header flush completion, interim `100 Continue`, and early final HTTP response
/// arrival for [`HyperHttpBackend::start_streaming_upload`].
struct UploadTransportIo<S, T: WireTap> {
    inner: TapHttpHeadIo<S, T>,
    progress: UploadProgress,
    skip_h1_sniff: bool,
    tx_crlf_state: u8,
    req_head_flushed: Arc<AtomicBool>,
    rx_probe: Vec<u8>,
    rx_probe_done: bool,
    saw_continue: Arc<AtomicBool>,
    sniffed_final_head: Arc<Mutex<Option<HttpResponseHead>>>,
}

impl<S, T: WireTap> UploadTransportIo<S, T> {
    fn new(
        inner: TapHttpHeadIo<S, T>,
        skip_h1_sniff: bool,
        req_head_flushed: Arc<AtomicBool>,
        saw_continue: Arc<AtomicBool>,
        sniffed_final_head: Arc<Mutex<Option<HttpResponseHead>>>,
    ) -> Self {
        Self {
            inner,
            progress: UploadProgress::default(),
            skip_h1_sniff,
            tx_crlf_state: 0,
            req_head_flushed,
            rx_probe: Vec::new(),
            rx_probe_done: skip_h1_sniff,
            saw_continue,
            sniffed_final_head,
        }
    }

    fn advance_tx_crlf(&mut self, written: &[u8]) {
        if self.skip_h1_sniff || self.tx_crlf_state == 4 {
            return;
        }
        for &b in written {
            self.tx_crlf_state = match (self.tx_crlf_state, b) {
                (0, b'\r') => 1,
                (1, b'\n') => 2,
                (1, b'\r') => 1,
                (2, b'\r') => 3,
                (3, b'\n') => {
                    self.tx_crlf_state = 4;
                    return;
                }
                (3, b'\r') => 1,
                _ => 0,
            };
        }
    }

    fn inspect_rx_probe(&mut self, newly_read: &[u8]) {
        if self.rx_probe_done || newly_read.is_empty() {
            return;
        }
        const MAX_FINAL_HEAD_PROBE_BYTES: usize = 16 * 1024;
        let take = newly_read
            .len()
            .min(MAX_FINAL_HEAD_PROBE_BYTES.saturating_sub(self.rx_probe.len()));
        self.rx_probe.extend_from_slice(&newly_read[..take]);
        while let Some(end) = crate::tap::find_crlf_crlf(&self.rx_probe) {
            let head_bytes = &self.rx_probe[..end + 4];
            if let Some(code) = crate::tap::parse_status_code_from_raw_head(head_bytes) {
                if (100..200).contains(&code) && code != 101 {
                    self.saw_continue.store(true, Ordering::Release);
                    self.rx_probe.drain(..end + 4);
                    continue;
                }
                if code >= 200
                    && let Ok(parsed) = crate::http::native::parse_response_head(&head_bytes[..end])
                    && let Ok(mut slot) = self.sniffed_final_head.lock()
                {
                    *slot = Some(parsed);
                }
            }
            self.rx_probe_done = true;
            self.rx_probe.clear();
            return;
        }
        if self.rx_probe.len() >= MAX_FINAL_HEAD_PROBE_BYTES {
            self.rx_probe_done = true;
            self.rx_probe.clear();
        }
    }
}

impl<S: AsyncRead + Unpin, T: WireTap> AsyncRead for UploadTransportIo<S, T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(&res, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            let newly_read = buf.filled()[before..].to_vec();
            self.inspect_rx_probe(&newly_read);
        }
        res
    }
}

impl<S: AsyncWrite + Unpin, T: WireTap> AsyncWrite for UploadTransportIo<S, T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let res = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &res
            && *n > 0
        {
            self.progress.note_write();
            self.advance_tx_crlf(&buf[..*n]);
        }
        res
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let res = Pin::new(&mut self.inner).poll_flush(cx);
        if matches!(&res, Poll::Ready(Ok(()))) && self.tx_crlf_state == 4 {
            self.req_head_flushed.store(true, Ordering::Release);
        }
        res
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct HyperHttpBackend;

type HyperConnFuture = Pin<Box<dyn Future<Output = hyper::Result<()>> + Send>>;

pub struct HyperHttpConnection<T: WireTap> {
    sender: HyperSender<Full<Bytes>>,
    h2_authority: Option<String>,
    conn: HyperConnFuture,
    conn_done: bool,
    active_body: Option<Incoming>,
    sniffer_reset: Arc<AtomicBool>,
    _tap_marker: std::marker::PhantomData<T>,
}

impl HttpClientBackend for HyperHttpBackend {
    type Connection<T: WireTap> = HyperHttpConnection<T>;
    type Upload<T: WireTap> = HyperHttpUpload<T>;

    async fn connect<T: WireTap>(
        endpoint: &HttpEndpoint,
        tls_cfg: &ClientTlsConfig,
        connect_timeout: Duration,
        tap: Arc<Mutex<T>>,
    ) -> ClientUtilsResult<Self::Connection<T>> {
        let tls_opt = effective_tls_for_hyper(endpoint, tls_cfg);
        let stream = crate::dial::Dialer::new(connect_timeout, tls_opt.as_deref())
            .connect(&endpoint.host, endpoint.port, &mut tap.clone())
            .await?
            .stream;
        let is_h2 = stream.alpn_protocol() == Some(b"h2");
        let sniffer_reset = Arc::new(AtomicBool::new(false));
        let tap_io = ResettableTapIo {
            inner: TapHttpHeadIo::new(stream, tap),
            reset_flag: sniffer_reset.clone(),
        };

        let (sender, conn, h2_authority): (
            HyperSender<Full<Bytes>>,
            HyperConnFuture,
            Option<String>,
        ) = if is_h2 {
            let (sender, conn) = http2::Builder::new(TokioExecutor::new())
                .handshake(TokioIo::new(tap_io))
                .await
                .map_err(|e| hyper_failure(HttpProtocolError::Handshake, "http.h2_handshake", e))?;
            (
                HyperSender::Http2(sender),
                Box::pin(conn),
                Some(endpoint.host_header.clone()),
            )
        } else {
            let (sender, conn) = http1::Builder::new()
                .preserve_header_case(true)
                .title_case_headers(true)
                .handshake(TokioIo::new(tap_io))
                .await
                .map_err(|e| hyper_failure(HttpProtocolError::Handshake, "http.handshake", e))?;
            (HyperSender::Http1(sender), Box::pin(conn), None)
        };

        Ok(HyperHttpConnection {
            sender,
            h2_authority,
            conn,
            conn_done: false,
            active_body: None,
            sniffer_reset,
            _tap_marker: std::marker::PhantomData,
        })
    }

    async fn start_streaming_upload<T: WireTap>(
        endpoint: &HttpEndpoint,
        req_head: HttpRequest,
        tls_cfg: &ClientTlsConfig,
        connect_timeout: Duration,
        tap: Arc<Mutex<T>>,
    ) -> ClientUtilsResult<Self::Upload<T>> {
        let deadline = tokio::time::Instant::now()
            .checked_add(connect_timeout)
            .ok_or(ClientUtilsError::InvalidTimeout)?;
        let tls_opt = effective_tls_for_hyper(endpoint, tls_cfg);
        let stream = crate::dial::Dialer::new(connect_timeout, tls_opt.as_deref())
            .connect(&endpoint.host, endpoint.port, &mut tap.clone())
            .await?
            .stream;
        let is_h2 = stream.alpn_protocol() == Some(b"h2");
        let req_head_flushed = Arc::new(AtomicBool::new(false));
        let saw_continue = Arc::new(AtomicBool::new(false));
        let sniffed_final_head = Arc::new(Mutex::new(None));
        let tap_io = UploadTransportIo::new(
            TapHttpHeadIo::new(stream, tap),
            is_h2,
            req_head_flushed.clone(),
            saw_continue.clone(),
            sniffed_final_head.clone(),
        );

        let progress = tap_io.progress.clone();
        let method = to_hyper_method(req_head.method);
        let uri = if is_h2 {
            format_h2_uri(&endpoint.host_header, &req_head.target)
        } else {
            req_head.target.clone()
        };
        let mut builder = Request::builder().method(method).uri(&uri);
        for (index, (k, v)) in req_head.headers.iter().enumerate() {
            if k.eq_ignore_ascii_case("content-length") || (is_h2 && is_forbidden_h2_header(k)) {
                continue;
            }
            let (name, value) = checked_header(index, k, v)?;
            builder = builder.header(name, value);
        }

        let state = Arc::new(Mutex::new(ChannelBodyState {
            pending_chunk: None,
            closed: false,
            rx_waker: None,
        }));
        let hyper_req = builder
            .body(ChannelBody {
                state: state.clone(),
            })
            .ctx(HttpProtocolError::Request, |_| {
                frame!("http.build_request", upload = true)
            })?;

        tokio::time::timeout_at(deadline, async move {
            let (mut sender, mut conn): (HyperSender<ChannelBody>, HyperConnFuture) = if is_h2 {
                let (sender, conn) = http2::Builder::new(TokioExecutor::new())
                    .handshake::<_, ChannelBody>(TokioIo::new(tap_io))
                    .await
                    .map_err(|e| {
                        hyper_failure(HttpProtocolError::Handshake, "http.h2_upload_handshake", e)
                    })?;
                (HyperSender::Http2(sender), Box::pin(conn))
            } else {
                let (sender, conn) = http1::Builder::new()
                    .preserve_header_case(true)
                    .title_case_headers(true)
                    .handshake::<_, ChannelBody>(TokioIo::new(tap_io))
                    .await
                    .map_err(|e| {
                        hyper_failure(HttpProtocolError::Handshake, "http.upload_handshake", e)
                    })?;
                (HyperSender::Http1(sender), Box::pin(conn))
            };
            let mut conn_done = false;

            std::future::poll_fn(|cx| {
                if let Poll::Ready(res) = sender.poll_ready(cx) {
                    return Poll::Ready(res.map_err(|e| {
                        hyper_failure(HttpProtocolError::Connection, "http.upload_ready", e)
                    }));
                }
                if !conn_done {
                    match conn.as_mut().poll(cx) {
                        Poll::Ready(Ok(())) => conn_done = true,
                        Poll::Ready(Err(e)) => {
                            conn_done = true;
                            return Poll::Ready(Err(hyper_failure(
                                HttpProtocolError::Connection,
                                "http.upload_connection",
                                e,
                            )));
                        }
                        Poll::Pending => {}
                    }
                }
                if let Poll::Ready(res) = sender.poll_ready(cx) {
                    return Poll::Ready(res.map_err(|e| {
                        hyper_failure(HttpProtocolError::Connection, "http.upload_closed", e)
                    }));
                }
                Poll::Pending
            })
            .await?;

            let resp_fut: RespFuture = sender.send_request(hyper_req);
            if is_h2 {
                req_head_flushed.store(true, Ordering::Release);
            }
            let mut upload = HyperHttpUpload {
                progress,
                _sender: sender,
                state,
                conn,
                conn_done,
                resp_fut: Some(resp_fut),
                early_resp: None,
                saw_continue,
                sniffed_final_head,
                _tap_marker: std::marker::PhantomData,
            };

            std::future::poll_fn(|cx| {
                if upload.poll_conn_and_harvest_resp(cx)?.is_some() {
                    return Poll::Ready(Ok(()));
                }
                if req_head_flushed.load(Ordering::Acquire) {
                    return Poll::Ready(Ok(()));
                }
                if upload.conn_done {
                    return Poll::Ready(Err(ClientUtilsError::HttpProtocol(
                        "hyper upload connection closed before flushing request headers".into(),
                    )));
                }
                Poll::Pending
            })
            .await?;

            Ok::<HyperHttpUpload<T>, ClientUtilsError>(upload)
        })
        .await
        .map_err(|_| {
            ClientUtilsError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "HTTP upload header flush timed out",
            ))
        })?
    }
}

fn to_hyper_method(method: HttpMethod) -> Method {
    match method {
        HttpMethod::Get => Method::GET,
        HttpMethod::Post => Method::POST,
        HttpMethod::Patch => Method::PATCH,
        HttpMethod::Delete => Method::DELETE,
        HttpMethod::Head => Method::HEAD,
        HttpMethod::Options => Method::OPTIONS,
        HttpMethod::Put => Method::PUT,
    }
}

fn parse_hyper_response_head(parts: &http::response::Parts) -> ClientUtilsResult<HttpResponseHead> {
    let version = format!("{:?}", parts.version);
    let status = parts.status.as_u16();
    let reason = parts.status.canonical_reason().unwrap_or("").to_owned();
    let mut headers = Vec::with_capacity(parts.headers.len());
    for (name, val) in &parts.headers {
        let name = name.as_str();
        headers.push((
            name.to_owned(),
            response_header_value(name, val.as_bytes())?,
        ));
    }
    Ok(HttpResponseHead {
        version,
        status,
        reason,
        headers,
    })
}

struct ChannelBodyState {
    pending_chunk: Option<Bytes>,
    closed: bool,
    rx_waker: Option<Waker>,
}

struct PendingChunkGuard {
    state: Arc<Mutex<ChannelBodyState>>,
    disarmed: bool,
}

impl Drop for PendingChunkGuard {
    fn drop(&mut self) {
        if !self.disarmed
            && let Ok(mut st) = self.state.lock()
        {
            st.pending_chunk = None;
        }
    }
}

struct ChannelBody {
    state: Arc<Mutex<ChannelBodyState>>,
}

impl http_body::Body for ChannelBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let mut st = self.state.lock().expect("channel body lock");
        if let Some(chunk) = st.pending_chunk.take() {
            return Poll::Ready(Some(Ok(Frame::data(chunk))));
        }
        if st.closed {
            return Poll::Ready(None);
        }
        st.rx_waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

type RespFuture = Pin<Box<dyn Future<Output = hyper::Result<hyper::Response<Incoming>>> + Send>>;

pub struct HyperHttpUpload<T: WireTap> {
    progress: UploadProgress,
    _sender: HyperSender<ChannelBody>,
    state: Arc<Mutex<ChannelBodyState>>,
    conn: HyperConnFuture,
    conn_done: bool,
    resp_fut: Option<RespFuture>,
    early_resp: Option<(HttpResponseHead, Incoming)>,
    saw_continue: Arc<AtomicBool>,
    sniffed_final_head: Arc<Mutex<Option<HttpResponseHead>>>,
    _tap_marker: std::marker::PhantomData<T>,
}

impl<T: WireTap> HyperHttpUpload<T> {
    fn poll_conn(&mut self, cx: &mut Context<'_>) -> ClientUtilsResult<()> {
        if !self.conn_done {
            match self.conn.as_mut().poll(cx) {
                Poll::Ready(Ok(())) => self.conn_done = true,
                Poll::Ready(Err(e)) => {
                    self.conn_done = true;
                    return Err(hyper_failure(
                        HttpProtocolError::Connection,
                        "http.upload_connection",
                        e,
                    ));
                }
                Poll::Pending => {}
            }
        }
        Ok(())
    }

    fn take_sniffed_final_head(&self) -> Option<HttpResponseHead> {
        self.sniffed_final_head
            .lock()
            .ok()
            .and_then(|mut g| g.take())
    }

    /// Drives `self.conn` and ALWAYS polls `self.resp_fut` afterwards so an early HTTP status
    /// (`200`/`204`/`401`/`403`/`404`/`409`/`413`) is never lost behind a simultaneous connection-abort error.
    fn poll_conn_and_harvest_resp(
        &mut self,
        cx: &mut Context<'_>,
    ) -> ClientUtilsResult<Option<HttpResponseHead>> {
        let conn_err = self.poll_conn(cx).err();

        if let Some(resp_fut) = &mut self.resp_fut
            && let Poll::Ready(res) = resp_fut.as_mut().poll(cx)
        {
            self.resp_fut = None;
            match res {
                Ok(resp) => {
                    let (parts, body) = resp.into_parts();
                    let head = parse_hyper_response_head(&parts)?;
                    let head_clone = head.clone();
                    self.early_resp = Some((head, body));
                    return Ok(Some(head_clone));
                }
                Err(e) => {
                    if let Some(head) = self.take_sniffed_final_head() {
                        return Ok(Some(head));
                    }
                    return Err(conn_err.unwrap_or_else(|| {
                        hyper_failure(HttpProtocolError::Response, "http.upload_response", e)
                    }));
                }
            }
        }

        if let Some(err) = conn_err {
            if let Some(head) = self.take_sniffed_final_head() {
                return Ok(Some(head));
            }
            return Err(err);
        }
        Ok(None)
    }
}

impl<T: WireTap> HttpStreamingUpload for HyperHttpUpload<T> {
    fn write_progress(&self) -> UploadProgress {
        self.progress.clone()
    }

    fn early_response(&self) -> Option<&HttpResponseHead> {
        self.early_resp.as_ref().map(|(head, _)| head)
    }

    fn poll_early_response(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<ClientUtilsResult<HttpResponseHead>> {
        if let Some((head, _)) = &self.early_resp {
            return Poll::Ready(Ok(head.clone()));
        }
        match self.poll_conn_and_harvest_resp(cx) {
            Ok(Some(head)) => Poll::Ready(Ok(head)),
            Ok(None) => Poll::Pending,
            Err(err) => Poll::Ready(Err(err)),
        }
    }

    async fn poll_continue_or_response(
        &mut self,
        wait_timeout: Duration,
    ) -> ClientUtilsResult<Option<HttpResponseHead>> {
        if let Some((head, _)) = &self.early_resp {
            return Ok(Some(head.clone()));
        }
        if self.saw_continue.load(Ordering::Acquire) {
            return Ok(None);
        }

        match tokio::time::timeout(
            wait_timeout,
            std::future::poll_fn(|cx| {
                if let Some(head) = self.poll_conn_and_harvest_resp(cx)? {
                    return Poll::Ready(Ok(Some(head)));
                }
                if self.saw_continue.load(Ordering::Acquire) {
                    return Poll::Ready(Ok(None));
                }
                if self.conn_done {
                    return Poll::Ready(Err(ClientUtilsError::HttpProtocol(
                        "hyper upload connection closed while awaiting 100-continue".into(),
                    )));
                }
                Poll::Pending
            }),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Ok(None),
        }
    }

    async fn write_chunk(&mut self, chunk: Bytes) -> ClientUtilsResult<Option<HttpResponseHead>> {
        if let Some((head, _)) = &self.early_resp {
            return Ok(Some(head.clone()));
        }
        if chunk.is_empty() {
            return Ok(None);
        }

        // Probe `conn` once before queueing `chunk` so any already-arrived early HTTP response
        // (`200`/`409`/etc.) is read cleanly without triggering a concurrent body-write error.
        if let Some(head) =
            std::future::poll_fn(|cx| Poll::Ready(self.poll_conn_and_harvest_resp(cx))).await?
        {
            return Ok(Some(head));
        }

        {
            let mut st = self.state.lock().expect("channel body lock");
            st.pending_chunk = Some(chunk);
            if let Some(waker) = st.rx_waker.take() {
                waker.wake();
            }
        }

        let mut guard = PendingChunkGuard {
            state: self.state.clone(),
            disarmed: false,
        };

        std::future::poll_fn(|cx| {
            if let Some(head) = self.poll_conn_and_harvest_resp(cx)? {
                return Poll::Ready(Ok(Some(head)));
            }

            let consumed = {
                let st = self.state.lock().expect("channel body lock");
                st.pending_chunk.is_none()
            };
            if consumed {
                guard.disarmed = true;
                return Poll::Ready(Ok(None));
            }
            if self.conn_done {
                return Poll::Ready(Err(ClientUtilsError::HttpProtocol(
                    "hyper upload connection closed while writing chunk".into(),
                )));
            }
            Poll::Pending
        })
        .await
    }

    async fn finish(mut self) -> ClientUtilsResult<(HttpResponseHead, Bytes)> {
        {
            let mut st = self.state.lock().expect("channel body lock");
            st.closed = true;
            if let Some(waker) = st.rx_waker.take() {
                waker.wake();
            }
        }

        let (head, mut body) = if let Some((head, body)) = self.early_resp.take() {
            (head, body)
        } else {
            if self.resp_fut.is_none() {
                return Err(ClientUtilsError::HttpProtocol(
                    "missing hyper upload response future".into(),
                ));
            }
            std::future::poll_fn(|cx| {
                if self.poll_conn_and_harvest_resp(cx)?.is_some() {
                    return Poll::Ready(Ok(()));
                }
                if let Some(resp_fut) = &mut self.resp_fut
                    && let Poll::Ready(res) = resp_fut.as_mut().poll(cx)
                {
                    self.resp_fut = None;
                    let resp = res.map_err(|e| {
                        hyper_failure(HttpProtocolError::Response, "http.upload_response", e)
                    })?;
                    let (parts, body) = resp.into_parts();
                    let head = parse_hyper_response_head(&parts)?;
                    self.early_resp = Some((head, body));
                    return Poll::Ready(Ok(()));
                }
                if self.conn_done {
                    return Poll::Ready(Err(ClientUtilsError::HttpProtocol(
                        "hyper upload connection closed before response headers arrived".into(),
                    )));
                }
                Poll::Pending
            })
            .await?;
            self.early_resp
                .take()
                .expect("early_resp populated before Ready")
        };

        let mut acc = BytesMut::new();
        while !body.is_end_stream() {
            let frame = std::future::poll_fn(|cx| {
                if let Poll::Ready(res) = Pin::new(&mut body).poll_frame(cx) {
                    return Poll::Ready(Ok(res));
                }
                let conn_err = self.poll_conn(cx).err();
                if let Poll::Ready(res) = Pin::new(&mut body).poll_frame(cx) {
                    return Poll::Ready(Ok(res));
                }
                if let Some(err) = conn_err {
                    return Poll::Ready(Err(err));
                }
                if self.conn_done {
                    return Poll::Ready(Ok(None));
                }
                Poll::Pending
            })
            .await?;
            match frame {
                None => break,
                Some(Err(e)) => {
                    return Err(hyper_failure(
                        HttpProtocolError::Body,
                        "http.upload_body",
                        e,
                    ));
                }
                Some(Ok(f)) => {
                    if let Ok(data) = f.into_data() {
                        if acc.len().saturating_add(data.len()) > 64 * 1024 {
                            return Err(ClientUtilsError::HttpProtocol(
                                "HTTP upload response body exceeded 64 KiB".into(),
                            ));
                        }
                        acc.extend_from_slice(&data);
                    }
                }
            }
        }
        Ok((head, acc.freeze()))
    }
}

impl<T: WireTap> HyperHttpConnection<T> {
    fn poll_conn_progress(&mut self, cx: &mut Context<'_>) -> Result<(), ClientUtilsError> {
        if !self.conn_done {
            match self.conn.as_mut().poll(cx) {
                Poll::Ready(Ok(())) => {
                    self.conn_done = true;
                }
                Poll::Ready(Err(e)) => {
                    self.conn_done = true;
                    return Err(hyper_failure(
                        HttpProtocolError::Connection,
                        "http.connection",
                        e,
                    ));
                }
                Poll::Pending => {}
            }
        }
        Ok(())
    }
}

impl<T: WireTap> HttpClientConnection for HyperHttpConnection<T> {
    async fn send_request(&mut self, req: HttpRequest) -> ClientUtilsResult<HttpResponseHead> {
        if self.active_body.is_some() {
            return Err(ClientUtilsError::HttpProtocol(
                "cannot send new HTTP request before previous response body is drained".into(),
            ));
        }

        if T::ENABLED {
            self.sniffer_reset.store(true, Ordering::Release);
        }

        // Wait for `SendRequest::poll_ready` while driving `self.conn` inline.
        std::future::poll_fn(|cx| {
            if let Poll::Ready(res) = self.sender.poll_ready(cx) {
                return Poll::Ready(
                    res.map_err(|e| hyper_failure(HttpProtocolError::Connection, "http.ready", e)),
                );
            }
            if let Err(err) = self.poll_conn_progress(cx) {
                return Poll::Ready(Err(err));
            }
            if let Poll::Ready(res) = self.sender.poll_ready(cx) {
                return Poll::Ready(
                    res.map_err(|e| hyper_failure(HttpProtocolError::Connection, "http.closed", e)),
                );
            }
            Poll::Pending
        })
        .await?;

        let method = match req.method {
            HttpMethod::Get => Method::GET,
            HttpMethod::Post => Method::POST,
            HttpMethod::Patch => Method::PATCH,
            HttpMethod::Delete => Method::DELETE,
            HttpMethod::Head => Method::HEAD,
            HttpMethod::Options => Method::OPTIONS,
            HttpMethod::Put => Method::PUT,
        };

        let (uri, is_h2) = match &self.h2_authority {
            Some(authority) => (format_h2_uri(authority, &req.target), true),
            None => (req.target.clone(), false),
        };
        let mut builder = Request::builder().method(method).uri(&uri);
        for (index, (k, v)) in req.headers.iter().enumerate() {
            if is_h2 && is_forbidden_h2_header(k) {
                continue;
            }
            let (name, value) = checked_header(index, k, v)?;
            builder = builder.header(name, value);
        }
        let hyper_req = builder
            .body(Full::new(req.body))
            .ctx(HttpProtocolError::Request, |_| {
                frame!("http.build_request", upload = false)
            })?;

        let mut resp_fut = self.sender.send_request(hyper_req);
        let resp = std::future::poll_fn(|cx| {
            if let Poll::Ready(res) = resp_fut.as_mut().poll(cx) {
                return Poll::Ready(res.map_err(|e| {
                    hyper_failure(HttpProtocolError::Response, "http.await_response", e)
                }));
            }
            if let Err(err) = self.poll_conn_progress(cx) {
                return Poll::Ready(Err(err));
            }
            if let Poll::Ready(res) = resp_fut.as_mut().poll(cx) {
                return Poll::Ready(res.map_err(|e| {
                    hyper_failure(HttpProtocolError::Response, "http.await_response", e)
                }));
            }
            Poll::Pending
        })
        .await?;

        let (parts, body) = resp.into_parts();
        let version = format!("{:?}", parts.version);
        let status = parts.status.as_u16();
        let reason = parts.status.canonical_reason().unwrap_or("").to_owned();
        let mut headers = Vec::with_capacity(parts.headers.len());
        for (name, val) in &parts.headers {
            let name = name.as_str();
            headers.push((
                name.to_owned(),
                response_header_value(name, val.as_bytes())?,
            ));
        }

        if !body.is_end_stream() {
            self.active_body = Some(body);
        }

        Ok(HttpResponseHead {
            version,
            status,
            reason,
            headers,
        })
    }

    async fn next_body_chunk(&mut self) -> ClientUtilsResult<Option<Bytes>> {
        loop {
            if self.active_body.is_none() {
                return Ok(None);
            }

            let next_frame = std::future::poll_fn(|cx| {
                let frame_poll = {
                    let body = self.active_body.as_mut().expect("checked is_some");
                    Pin::new(body).poll_frame(cx)
                };
                if let Poll::Ready(res) = frame_poll {
                    return Poll::Ready(Ok(res));
                }
                if let Err(err) = self.poll_conn_progress(cx) {
                    return Poll::Ready(Err(err));
                }
                let frame_poll_after = {
                    let body = self.active_body.as_mut().expect("checked is_some");
                    Pin::new(body).poll_frame(cx)
                };
                if let Poll::Ready(res) = frame_poll_after {
                    return Poll::Ready(Ok(res));
                }
                Poll::Pending
            })
            .await?;

            match next_frame {
                None => {
                    self.active_body = None;
                    return Ok(None);
                }
                Some(Err(e)) => {
                    self.active_body = None;
                    return Err(hyper_failure(HttpProtocolError::Body, "http.read_body", e));
                }
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                    {
                        return Ok(Some(data));
                    }
                    // Trailers or empty frame: continue polling until data or None.
                }
            }
        }
    }
}
