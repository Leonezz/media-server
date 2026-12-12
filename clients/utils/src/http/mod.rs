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
    errors::{ClientUtilsError, ClientUtilsResult},
    tap::WireTap,
    tls::ClientTlsConfig,
};

#[cfg(feature = "hyper-client")]
pub mod hyper_backend;
mod message;
pub mod native;
mod policy;
mod transport;

#[cfg(test)]
mod tests;

pub use message::{HttpEndpoint, HttpMethod, HttpRequest, HttpResponseHead};
pub use policy::CredentialScope;
use policy::{Next, RequestPolicy};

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
                    return Err(ClientUtilsError::HttpProtocol(format!(
                        "HTTP response body exceeded max_bytes ({max_bytes})"
                    )));
                }
                acc.extend_from_slice(&chunk);
            }
            Ok(acc.freeze())
        }
    }
}

/// Compile-time selectable HTTP client backend (`NativeHttp1Backend` or `HyperHttpBackend`).
pub trait HttpClientBackend: Send + Sync + 'static {
    type Connection<T: WireTap>: HttpClientConnection;

    fn connect<T: WireTap>(
        endpoint: &HttpEndpoint,
        tls_cfg: &ClientTlsConfig,
        connect_timeout: Duration,
        tap: Arc<Mutex<T>>,
    ) -> impl Future<Output = ClientUtilsResult<Self::Connection<T>>> + Send;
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
}
