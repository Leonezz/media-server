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
    task::{Context, Poll},
    time::Duration,
};

use http::{HeaderName, HeaderValue, Method, Request};
use http_body::Body as _;
use http_body_util::Full;
use hyper::{body::Incoming, client::conn::http1};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::bytes::Bytes;

use crate::{
    errors::{ClientUtilsError, ClientUtilsResult},
    http::{
        HttpClientBackend, HttpClientConnection, HttpEndpoint, HttpMethod, HttpRequest,
        HttpResponseHead, message::response_header_value,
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
