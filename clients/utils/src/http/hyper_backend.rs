//! `hyper`-backed HTTP client backend (`#[cfg(feature = "hyper-client")]`).
//!
//! Drives `hyper::client::conn::http1::Connection` inline via cooperative `poll_fn` polling
//! (zero detached `tokio::spawn` background tasks) while preserving verbatim wire header capture
//! through [`TapHttpHeadIo`].

use std::{
    collections::VecDeque,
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
use hyper::{body::Incoming, client::conn::http1};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::bytes::{Bytes, BytesMut};

use crate::{
    errors::{ClientUtilsError, ClientUtilsResult},
    http::{
        HttpClientBackend, HttpClientConnection, HttpEndpoint, HttpMethod, HttpRequest,
        HttpResponseHead, HttpStreamingUpload, message::response_header_value,
    },
    tap::{TapHttpHeadIo, WireTap},
    tls::ClientTlsConfig,
};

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

#[derive(Debug, Default, Clone, Copy)]
pub struct HyperHttpBackend;

pub struct HyperHttpConnection<T: WireTap> {
    sender: http1::SendRequest<Full<Bytes>>,
    conn: Pin<Box<dyn Future<Output = hyper::Result<()>> + Send>>,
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
        let stream = crate::dial::Dialer::new(connect_timeout, endpoint.is_tls.then_some(tls_cfg))
            .connect(&endpoint.host, endpoint.port, &mut tap.clone())
            .await?
            .stream;
        let sniffer_reset = Arc::new(AtomicBool::new(false));
        let tap_io = ResettableTapIo {
            inner: TapHttpHeadIo::new(stream, tap),
            reset_flag: sniffer_reset.clone(),
        };

        let (sender, conn) = http1::Builder::new()
            .preserve_header_case(true)
            .title_case_headers(true)
            .handshake(TokioIo::new(tap_io))
            .await
            .map_err(|e| ClientUtilsError::HttpProtocol(format!("hyper handshake failed: {e}")))?;

        Ok(HyperHttpConnection {
            sender,
            conn: Box::pin(conn),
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
        let stream = crate::dial::Dialer::new(connect_timeout, endpoint.is_tls.then_some(tls_cfg))
            .connect(&endpoint.host, endpoint.port, &mut tap.clone())
            .await?
            .stream;
        let tap_io = TapHttpHeadIo::new(stream, tap);
        let (mut sender, conn) = http1::Builder::new()
            .preserve_header_case(true)
            .title_case_headers(true)
            .handshake::<_, ChannelBody>(TokioIo::new(tap_io))
            .await
            .map_err(|e| {
                ClientUtilsError::HttpProtocol(format!("hyper upload handshake failed: {e}"))
            })?;
        let mut conn: Pin<Box<dyn Future<Output = hyper::Result<()>> + Send>> = Box::pin(conn);
        let mut conn_done = false;

        std::future::poll_fn(|cx| {
            if let Poll::Ready(res) = sender.poll_ready(cx) {
                return Poll::Ready(res.map_err(|e| {
                    ClientUtilsError::HttpProtocol(format!("hyper upload not ready: {e}"))
                }));
            }
            if !conn_done {
                match conn.as_mut().poll(cx) {
                    Poll::Ready(Ok(())) => conn_done = true,
                    Poll::Ready(Err(e)) => {
                        conn_done = true;
                        return Poll::Ready(Err(ClientUtilsError::HttpProtocol(format!(
                            "hyper upload connection error: {e}"
                        ))));
                    }
                    Poll::Pending => {}
                }
            }
            if let Poll::Ready(res) = sender.poll_ready(cx) {
                return Poll::Ready(res.map_err(|e| {
                    ClientUtilsError::HttpProtocol(format!("hyper upload closed: {e}"))
                }));
            }
            Poll::Pending
        })
        .await?;

        let method = to_hyper_method(req_head.method);
        let mut builder = Request::builder().method(method).uri(&req_head.target);
        for (k, v) in &req_head.headers {
            if k.eq_ignore_ascii_case("content-length") {
                continue;
            }
            let name = HeaderName::from_bytes(k.as_bytes()).map_err(|e| {
                ClientUtilsError::HttpProtocol(format!("invalid header name '{k}': {e}"))
            })?;
            let val = HeaderValue::from_str(v).map_err(|e| {
                ClientUtilsError::HttpProtocol(format!("invalid header value for '{k}': {e}"))
            })?;
            builder = builder.header(name, val);
        }

        let state = Arc::new(Mutex::new(ChannelBodyState {
            queue: VecDeque::new(),
            closed: false,
            rx_waker: None,
        }));
        let hyper_req = builder
            .body(ChannelBody {
                state: state.clone(),
            })
            .map_err(|e| ClientUtilsError::HttpProtocol(format!("build upload request: {e}")))?;

        let resp_fut = Box::pin(sender.send_request(hyper_req));
        Ok(HyperHttpUpload {
            _sender: sender,
            state,
            conn,
            conn_done,
            resp_fut: Some(resp_fut),
            early_resp: None,
            _tap_marker: std::marker::PhantomData,
        })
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
    queue: VecDeque<Bytes>,
    closed: bool,
    rx_waker: Option<Waker>,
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
        if let Some(chunk) = st.queue.pop_front() {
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
    _sender: http1::SendRequest<ChannelBody>,
    state: Arc<Mutex<ChannelBodyState>>,
    conn: Pin<Box<dyn Future<Output = hyper::Result<()>> + Send>>,
    conn_done: bool,
    resp_fut: Option<RespFuture>,
    early_resp: Option<(HttpResponseHead, Incoming)>,
    _tap_marker: std::marker::PhantomData<T>,
}

impl<T: WireTap> HyperHttpUpload<T> {
    fn poll_conn(&mut self, cx: &mut Context<'_>) -> ClientUtilsResult<()> {
        if !self.conn_done {
            match self.conn.as_mut().poll(cx) {
                Poll::Ready(Ok(())) => self.conn_done = true,
                Poll::Ready(Err(e)) => {
                    self.conn_done = true;
                    return Err(ClientUtilsError::HttpProtocol(format!(
                        "hyper upload connection error: {e}"
                    )));
                }
                Poll::Pending => {}
            }
        }
        Ok(())
    }
}

impl<T: WireTap> HttpStreamingUpload for HyperHttpUpload<T> {
    async fn write_chunk(&mut self, chunk: Bytes) -> ClientUtilsResult<Option<HttpResponseHead>> {
        if let Some((head, _)) = &self.early_resp {
            return Ok(Some(head.clone()));
        }
        if chunk.is_empty() {
            return Ok(None);
        }

        {
            let mut st = self.state.lock().expect("channel body lock");
            st.queue.push_back(chunk);
            if let Some(waker) = st.rx_waker.take() {
                waker.wake();
            }
        }

        std::future::poll_fn(|cx| {
            self.poll_conn(cx)?;

            if let Some(resp_fut) = &mut self.resp_fut
                && let Poll::Ready(res) = resp_fut.as_mut().poll(cx)
            {
                self.resp_fut = None;
                let resp = res.map_err(|e| {
                    ClientUtilsError::HttpProtocol(format!("hyper upload response error: {e}"))
                })?;
                let (parts, body) = resp.into_parts();
                let head = parse_hyper_response_head(&parts)?;
                let head_clone = head.clone();
                self.early_resp = Some((head, body));
                return Poll::Ready(Ok(Some(head_clone)));
            }

            let empty = {
                let st = self.state.lock().expect("channel body lock");
                st.queue.is_empty()
            };
            if empty {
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
            let mut resp_fut = self.resp_fut.take().ok_or_else(|| {
                ClientUtilsError::HttpProtocol("missing hyper upload response future".into())
            })?;
            let resp = std::future::poll_fn(|cx| {
                if let Poll::Ready(res) = resp_fut.as_mut().poll(cx) {
                    return Poll::Ready(res.map_err(|e| {
                        ClientUtilsError::HttpProtocol(format!("hyper upload response error: {e}"))
                    }));
                }
                if let Err(err) = self.poll_conn(cx) {
                    return Poll::Ready(Err(err));
                }
                if let Poll::Ready(res) = resp_fut.as_mut().poll(cx) {
                    return Poll::Ready(res.map_err(|e| {
                        ClientUtilsError::HttpProtocol(format!("hyper upload response error: {e}"))
                    }));
                }
                Poll::Pending
            })
            .await?;
            let (parts, body) = resp.into_parts();
            (parse_hyper_response_head(&parts)?, body)
        };

        let mut acc = BytesMut::new();
        while !body.is_end_stream() {
            let frame = std::future::poll_fn(|cx| {
                if let Poll::Ready(res) = Pin::new(&mut body).poll_frame(cx) {
                    return Poll::Ready(Ok(res));
                }
                if let Err(err) = self.poll_conn(cx) {
                    return Poll::Ready(Err(err));
                }
                if let Poll::Ready(res) = Pin::new(&mut body).poll_frame(cx) {
                    return Poll::Ready(Ok(res));
                }
                Poll::Pending
            })
            .await?;
            match frame {
                None => break,
                Some(Err(e)) => {
                    return Err(ClientUtilsError::HttpProtocol(format!(
                        "hyper upload response body error: {e}"
                    )));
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
                    return Err(ClientUtilsError::HttpProtocol(format!(
                        "hyper connection error: {e}"
                    )));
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
                return Poll::Ready(res.map_err(|e| {
                    ClientUtilsError::HttpProtocol(format!("hyper connection not ready: {e}"))
                }));
            }
            if let Err(err) = self.poll_conn_progress(cx) {
                return Poll::Ready(Err(err));
            }
            if let Poll::Ready(res) = self.sender.poll_ready(cx) {
                return Poll::Ready(res.map_err(|e| {
                    ClientUtilsError::HttpProtocol(format!("hyper connection closed: {e}"))
                }));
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

        let mut builder = Request::builder().method(method).uri(&req.target);
        for (k, v) in &req.headers {
            let name = HeaderName::from_bytes(k.as_bytes()).map_err(|e| {
                ClientUtilsError::HttpProtocol(format!("invalid header name '{k}': {e}"))
            })?;
            let val = HeaderValue::from_str(v).map_err(|e| {
                ClientUtilsError::HttpProtocol(format!("invalid header value for '{k}': {e}"))
            })?;
            builder = builder.header(name, val);
        }
        let hyper_req = builder
            .body(Full::new(req.body))
            .map_err(|e| ClientUtilsError::HttpProtocol(format!("build request failed: {e}")))?;

        let mut resp_fut = Box::pin(self.sender.send_request(hyper_req));
        let resp = std::future::poll_fn(|cx| {
            if let Poll::Ready(res) = resp_fut.as_mut().poll(cx) {
                return Poll::Ready(res.map_err(|e| {
                    ClientUtilsError::HttpProtocol(format!("hyper send_request failed: {e}"))
                }));
            }
            if let Err(err) = self.poll_conn_progress(cx) {
                return Poll::Ready(Err(err));
            }
            if let Poll::Ready(res) = resp_fut.as_mut().poll(cx) {
                return Poll::Ready(res.map_err(|e| {
                    ClientUtilsError::HttpProtocol(format!("hyper send_request failed: {e}"))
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
                    return Err(ClientUtilsError::HttpProtocol(format!(
                        "hyper body stream error: {e}"
                    )));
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
