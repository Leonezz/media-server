//! Dual-backend HTTP/HTTPS client abstraction (`NativeHttp1Backend` + optional `HyperHttpBackend`).
//!
//! - [`native::Http1ClientCodec`] & [`native::NativeHttp1Backend`]: Always compiled, zero-`hyper`
//!   pure Sans-I/O HTTP/1.1 framing engine (also reusable synchronously for offline `.pcap` stream
//!   analysis).
//! - `hyper_backend::HyperHttpBackend` (`#[cfg(feature = "hyper-client")]`): Backed by `hyper`
//!   with zero background task spawning and verbatim wire header sniffing via [`crate::tap::TapHttpHeadIo`].

use std::{
    marker::PhantomData,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio_util::bytes::{Bytes, BytesMut};
use url::Url;

use crate::{
    auth::ClientAuth,
    errors::{ClientUtilsError, ClientUtilsResult, HttpProtocolError},
    tap::WireTap,
    tls::ClientTlsConfig,
};

#[cfg(feature = "hyper-client")]
pub mod hyper_backend;
mod message;
pub mod native;
mod policy;

#[cfg(test)]
mod tests;

pub use message::{
    HttpEndpoint, HttpMediaRoute, HttpMethod, HttpRequest, HttpResponseHead, redact_url,
    redact_url_for_debug,
};
pub use policy::CredentialScope;
use policy::{Next, RequestPolicy};

/// Serve a finite sequence of GETs from a loopback fixture. The caller drives
/// this future alongside the client so a failed assertion cannot leak a task.
#[cfg(feature = "test-support")]
pub async fn serve_get_responses(listener: tokio::net::TcpListener, responses: &[(&str, &[u8])]) {
    serve_get_responses_with(listener, responses, |_| {}).await;
}

/// Trigger controls at an observed request boundary, before its response.
#[cfg(feature = "test-support")]
pub async fn serve_get_responses_with(
    listener: tokio::net::TcpListener,
    responses: &[(&str, &[u8])],
    mut on_request: impl FnMut(&str),
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (target, body) in responses {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 4096];
        let mut len = 0;
        while !request[..len].ends_with(b"\r\n\r\n") {
            let n = socket.read(&mut request[len..]).await.unwrap();
            assert!(n > 0, "missing or oversized request for {target}");
            len += n;
        }
        assert!(
            request[..len].starts_with(format!("GET {target} HTTP/1.1\r\n").as_bytes()),
            "expected a GET for {target}"
        );
        on_request(target);
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        socket.write_all(&response).await.unwrap();
    }
}

#[cfg(feature = "hyper-client")]
pub type DefaultHttpBackend = hyper_backend::HyperHttpBackend;

#[cfg(not(feature = "hyper-client"))]
pub type DefaultHttpBackend = native::NativeHttp1Backend;

/// Unified async HTTP client connection supporting both short request/response exchanges
/// (`WHIP` / `WHEP`) and unbounded live streaming bodies (`HTTP-FLV`).
pub trait HttpClientConnection: Send + 'static {
    fn send_request(
        &mut self,
        req: HttpRequest,
    ) -> impl Future<Output = ClientUtilsResult<HttpResponseHead>> + Send;

    fn next_body_chunk(&mut self) -> impl Future<Output = ClientUtilsResult<Option<Bytes>>> + Send;

    fn collect_body(
        &mut self,
        max_bytes: usize,
    ) -> impl Future<Output = ClientUtilsResult<Bytes>> + Send {
        async move {
            let mut acc = BytesMut::new();
            while let Some(chunk) = self.next_body_chunk().await? {
                if acc.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(ClientUtilsError::HttpProtocol(
                        HttpProtocolError::BodyLimit { limit: max_bytes },
                    ));
                }
                acc.extend_from_slice(&chunk);
            }
            Ok(acc.freeze())
        }
    }
}

/// RFC 9110 §10.1.1 wait window for `100 Continue` (or immediate rejection/redirect/challenge)
/// before proceeding to transmit the chunked request body anyway.
const EXPECT_CONTINUE_WAIT: Duration = Duration::from_millis(200);

/// The upload driver and the transport share this clock. Hyper may take a
/// whole body frame long before the socket accepts its last byte.
#[derive(Clone, Default)]
pub struct UploadProgress(Arc<Mutex<Option<tokio::time::Instant>>>);

impl UploadProgress {
    /// Record a positive transport write. Queueing and polling do not count.
    pub fn note_write(&self) {
        *self.0.lock().expect("upload clock") = Some(tokio::time::Instant::now());
    }

    /// Keep polling the same operation across deadlines without resubmitting
    /// a partially written chunk. No timer or task per transport write.
    pub async fn timeout<F: Future>(
        &self,
        idle: Duration,
        operation: F,
    ) -> Result<F::Output, tokio::time::error::Elapsed> {
        tokio::pin!(operation);
        let mut remaining = idle;
        loop {
            match tokio::time::timeout(remaining, &mut operation).await {
                Ok(value) => return Ok(value),
                Err(expired) => {
                    let last = *self.0.lock().expect("upload clock");
                    remaining = last.map_or(Duration::ZERO, |at| idle.saturating_sub(at.elapsed()));
                    if remaining.is_zero() {
                        return Err(expired);
                    }
                }
            }
        }
    }
}

/// Streaming chunked HTTP/1.1 upload handle (`POST` / `PUT`) for live ingest protocols.
pub trait HttpStreamingUpload: Send + 'static {
    fn write_progress(&self) -> UploadProgress;

    /// Returns an early final server response head if one was already received during startup
    /// (`Expect: 100-continue`) or while streaming body chunks.
    fn early_response(&self) -> Option<&HttpResponseHead> {
        None
    }

    /// Wait up to `wait_timeout` after flushing request headers for either `100 Continue`
    /// (`Ok(None)`), timeout expiry (`Ok(None)` so non-`100-continue` servers proceed seamlessly),
    /// or an immediate final response head (`Ok(Some(head))`).
    fn poll_continue_or_response(
        &mut self,
        wait_timeout: Duration,
    ) -> impl Future<Output = ClientUtilsResult<Option<HttpResponseHead>>> + Send {
        let _ = wait_timeout;
        async { Ok(None) }
    }

    /// Non-blocking poll for an unsolicited final server response arriving before [`Self::finish`].
    fn poll_early_response(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<ClientUtilsResult<HttpResponseHead>> {
        let _ = cx;
        std::task::Poll::Pending
    }

    /// Async wait for an unsolicited final server response arriving before [`Self::finish`].
    fn wait_early_response(
        &mut self,
    ) -> impl Future<Output = ClientUtilsResult<HttpResponseHead>> + Send {
        std::future::poll_fn(|cx| self.poll_early_response(cx))
    }

    /// Stream one non-empty payload chunk. Returns `Ok(Some(head))` if the server already
    /// responded early (e.g. `401`/`403`/`409`) so the caller can abort immediately.
    fn write_chunk(
        &mut self,
        chunk: Bytes,
    ) -> impl Future<Output = ClientUtilsResult<Option<HttpResponseHead>>> + Send;

    /// Close the chunked upload body and await the final server response head and body (capped at 64 KiB).
    fn finish(self) -> impl Future<Output = ClientUtilsResult<(HttpResponseHead, Bytes)>> + Send;
}

/// Compile-time selectable HTTP client backend (`NativeHttp1Backend` or `HyperHttpBackend`).
pub trait HttpClientBackend: Send + Sync + 'static {
    type Connection<T: WireTap>: HttpClientConnection;
    type Upload<T: WireTap>: HttpStreamingUpload;

    fn connect<T: WireTap>(
        endpoint: &HttpEndpoint,
        tls_cfg: &ClientTlsConfig,
        connect_timeout: Duration,
        tap: Arc<Mutex<T>>,
    ) -> impl Future<Output = ClientUtilsResult<Self::Connection<T>>> + Send;

    fn start_streaming_upload<T: WireTap>(
        endpoint: &HttpEndpoint,
        req_head: HttpRequest,
        tls_cfg: &ClientTlsConfig,
        connect_timeout: Duration,
        tap: Arc<Mutex<T>>,
    ) -> impl Future<Output = ClientUtilsResult<Self::Upload<T>>> + Send;
}

#[derive(Debug, Clone)]
pub struct HttpClientConfig {
    pub connect_timeout: Duration,
    pub max_redirects: usize,
    pub user_agent: String,
    pub auth: Option<ClientAuth>,
    pub tls: ClientTlsConfig,
}

impl Default for HttpClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            max_redirects: 5,
            user_agent: format!("yams-client/{}", env!("CARGO_PKG_VERSION")),
            auth: None,
            tls: ClientTlsConfig::default(),
        }
    }
}

/// High-level HTTP/HTTPS client handling connection setup, redirects (`301/302/303/307/308`),
/// and `Basic`/`Bearer`/`Digest` authentication over any [`HttpClientBackend`].
#[derive(Debug, Clone)]
pub struct HttpClient<B: HttpClientBackend = DefaultHttpBackend> {
    config: HttpClientConfig,
    scope: CredentialScope,
    _backend: PhantomData<B>,
}

impl<B: HttpClientBackend> HttpClient<B> {
    /// Bind all exchanges, including follow-up resource requests, to the caller's original URL.
    pub fn new(config: HttpClientConfig, initial_url: &Url) -> ClientUtilsResult<Self> {
        Ok(Self {
            config,
            scope: CredentialScope::new(initial_url)?,
            _backend: PhantomData,
        })
    }

    pub fn scope(&self) -> &CredentialScope {
        &self.scope
    }

    pub fn config(&self) -> &HttpClientConfig {
        &self.config
    }

    /// Execute an HTTP request and return the final effective [`Url`], [`HttpResponseHead`],
    /// and live [`HttpClientConnection`] positioned at the start of the response body.
    pub async fn execute_with_tap<T: WireTap>(
        &self,
        initial_url: &Url,
        method: HttpMethod,
        extra_headers: Vec<(String, String)>,
        body: Bytes,
        tap: Arc<Mutex<T>>,
    ) -> ClientUtilsResult<(Url, HttpResponseHead, B::Connection<T>)> {
        let mut policy = RequestPolicy::new(
            &self.config,
            &self.scope,
            initial_url,
            method,
            extra_headers,
            body,
        )?;
        let mut cached_conn = None;

        loop {
            let mut conn = match cached_conn.take() {
                Some(conn) => conn,
                None => {
                    B::connect(
                        &policy.endpoint,
                        &self.config.tls,
                        self.config.connect_timeout,
                        tap.clone(),
                    )
                    .await?
                }
            };
            let head = conn.send_request(policy.request()?).await?;
            let Next::Retry { reuse } = policy.on_response(&head)? else {
                return Ok((policy.url, head, conn));
            };

            // Neither backend can send another request before the previous body is drained.
            if reuse && conn.collect_body(64 * 1024).await.is_ok() {
                cached_conn = Some(conn);
            }
        }
    }

    /// Open a streaming chunked HTTP/1.1 upload (`POST`/`PUT`) validated against [`CredentialScope`],
    /// negotiating `Expect: 100-continue`, same-scope `307`/`308` redirects, and `401` Basic/Digest
    /// challenges before body transmission begins.
    pub async fn start_streaming_upload_with_tap<T: WireTap>(
        &self,
        url: &Url,
        method: HttpMethod,
        extra_headers: Vec<(String, String)>,
        tap: Arc<Mutex<T>>,
    ) -> ClientUtilsResult<(Url, B::Upload<T>)> {
        let mut policy = RequestPolicy::new(
            &self.config,
            &self.scope,
            url,
            method,
            extra_headers,
            Bytes::new(),
        )?;

        loop {
            let mut req_head = policy.request()?;
            let mut await_continue = true;
            if let Some((_, val)) = req_head
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("Expect"))
            {
                if val.trim().is_empty() {
                    req_head
                        .headers
                        .retain(|(k, _)| !k.eq_ignore_ascii_case("Expect"));
                    await_continue = false;
                } else {
                    await_continue = val.eq_ignore_ascii_case("100-continue");
                }
            } else {
                req_head.set_header("Expect", "100-continue");
            }

            let mut upload = B::start_streaming_upload(
                &policy.endpoint,
                req_head,
                &self.config.tls,
                self.config.connect_timeout,
                tap.clone(),
            )
            .await?;

            let early_head = if let Some(head) = upload.early_response().cloned() {
                Some(head)
            } else if await_continue {
                upload
                    .poll_continue_or_response(EXPECT_CONTINUE_WAIT)
                    .await?
            } else {
                None
            };

            let Some(head) = early_head else {
                return Ok((policy.url, upload));
            };

            // A streaming POST/PUT upload cannot be rewritten into a bodyless GET (303, or 301/302 on POST),
            // though we still validate any Location header against ambiguous/cross-origin targets.
            if head.status == 303
                || (matches!(head.status, 301 | 302) && method == HttpMethod::Post)
            {
                if let Some(location) = head.location()? {
                    let _ = self.scope.resolve(&policy.url, location)?;
                }
                return Ok((policy.url, upload));
            }

            let Next::Retry { .. } = policy.on_response(&head)? else {
                return Ok((policy.url, upload));
            };
        }
    }
}
