//! Dual-backend HTTP/HTTPS client abstraction (`NativeHttp1Backend` + optional `HyperHttpBackend`).
//!
//! - [`native::Http1ClientCodec`] & [`native::NativeHttp1Backend`]: Always compiled, zero-`hyper`
//!   pure Sans-I/O HTTP/1.1 framing engine (also reusable synchronously for offline `.pcap` stream
//!   analysis).
//! - [`hyper_backend::HyperHttpBackend`] (`#[cfg(feature = "hyper-client")]`): Backed by `hyper`
//!   with zero background task spawning and verbatim wire header sniffing via [`TapHttpHeadIo`].

use std::{
    fmt,
    marker::PhantomData,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    time::timeout,
};
use tokio_util::bytes::{Bytes, BytesMut};
use url::Url;

use crate::{
    auth::{ClientAuth, WwwAuthenticateChallenge},
    errors::{ClientUtilsError, ClientUtilsResult},
    tap::{TapEvent, TapHandshakeEvent, WireTap},
    tls::{ClientTlsConfig, RustlsClientStream},
};

#[cfg(feature = "hyper-client")]
pub mod hyper_backend;
pub mod native;

#[cfg(feature = "hyper-client")]
pub type DefaultHttpBackend = hyper_backend::HyperHttpBackend;

#[cfg(not(feature = "hyper-client"))]
pub type DefaultHttpBackend = native::NativeHttp1Backend;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpMethod {
    Get,
    Post,
    Patch,
    Delete,
    Head,
    Options,
    Put,
}

impl HttpMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Head => "HEAD",
            Self::Options => "OPTIONS",
            Self::Put => "PUT",
        }
    }
}

impl fmt::Display for HttpMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parsed HTTP/HTTPS connection target and origin-form request path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpEndpoint {
    pub is_tls: bool,
    pub host: String,
    pub port: u16,
    pub host_header: String,
    pub path_and_query: String,
}

impl HttpEndpoint {
    pub fn from_url(url: &Url) -> ClientUtilsResult<Self> {
        let is_tls = match url.scheme() {
            "http" => false,
            "https" => true,
            other => {
                return Err(ClientUtilsError::InvalidUrl(format!(
                    "unsupported HTTP scheme '{other}'"
                )));
            }
        };
        let (host, host_for_header) = match url.host() {
            Some(url::Host::Domain(d)) if !d.is_empty() => (d.to_owned(), d.to_owned()),
            Some(url::Host::Ipv4(ip4)) => {
                let s = ip4.to_string();
                (s.clone(), s)
            }
            Some(url::Host::Ipv6(ip6)) => (ip6.to_string(), format!("[{ip6}]")),
            _ => return Err(ClientUtilsError::InvalidUrl("URL missing host".into())),
        };
        let default_port = if is_tls { 443 } else { 80 };
        let port = url.port().unwrap_or(default_port);
        let host_header = if port == default_port {
            host_for_header
        } else {
            format!("{host_for_header}:{port}")
        };
        let mut path_and_query = if url.path().is_empty() {
            "/".to_owned()
        } else {
            url.path().to_owned()
        };
        if let Some(q) = url.query() {
            path_and_query.push('?');
            path_and_query.push_str(q);
        }
        Ok(Self {
            is_tls,
            host,
            port,
            host_header,
            path_and_query,
        })
    }

    pub fn same_origin(&self, other: &Self) -> bool {
        self.is_tls == other.is_tls
            && self.port == other.port
            && self.host.eq_ignore_ascii_case(&other.host)
    }
}

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
}

impl HttpRequest {
    pub fn new(method: HttpMethod, target: impl Into<String>) -> Self {
        Self {
            method,
            target: target.into(),
            headers: Vec::new(),
            body: Bytes::new(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn set_header(&mut self, name: &str, value: impl Into<String>) {
        self.headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
        self.headers.push((name.to_owned(), value.into()));
    }

    pub fn has_header(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(name))
    }

    pub fn with_body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponseHead {
    pub version: String,
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
}

impl HttpResponseHead {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn is_redirect(&self) -> bool {
        matches!(self.status, 301 | 302 | 303 | 307 | 308)
    }
}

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

/// Underlying TCP or TLS stream shared by [`native::NativeHttp1Backend`] and
/// [`hyper_backend::HyperHttpBackend`].
pub(crate) enum MaybeTlsStream {
    Plain(TcpStream),
    Tls(Box<RustlsClientStream<TcpStream>>),
}

impl MaybeTlsStream {
    pub(crate) async fn dial<T: WireTap>(
        endpoint: &HttpEndpoint,
        tls_cfg: &ClientTlsConfig,
        connect_timeout: Duration,
        tap: &Arc<Mutex<T>>,
    ) -> ClientUtilsResult<(Self, SocketAddr, SocketAddr)> {
        let t0 = Instant::now();
        let tcp = timeout(
            connect_timeout,
            TcpStream::connect((endpoint.host.as_str(), endpoint.port)),
        )
        .await
        .map_err(|_| ClientUtilsError::Timeout)??;
        let _ = tcp.set_nodelay(true);
        let local_addr = tcp.local_addr()?;
        let peer_addr = tcp.peer_addr()?;
        let connect_dur = t0.elapsed();

        if T::ENABLED
            && let Ok(mut guard) = tap.lock()
        {
            guard.on_event(
                Instant::now(),
                TapEvent::Handshake(TapHandshakeEvent::TcpConnected {
                    local_addr,
                    peer_addr,
                    duration: connect_dur,
                }),
            );
        }

        if endpoint.is_tls {
            let rustls_cfg = tls_cfg.build_rustls_config();
            let mut shared_tap = tap.clone();
            let tls_stream = timeout(
                connect_timeout,
                RustlsClientStream::connect_with_tap(
                    tcp,
                    &endpoint.host,
                    rustls_cfg,
                    &mut shared_tap,
                ),
            )
            .await
            .map_err(|_| ClientUtilsError::Timeout)??;
            Ok((Self::Tls(Box::new(tls_stream)), local_addr, peer_addr))
        } else {
            Ok((Self::Plain(tcp), local_addr, peer_addr))
        }
    }
}

impl AsyncRead for MaybeTlsStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MaybeTlsStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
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
    _backend: PhantomData<B>,
}

impl<B: HttpClientBackend> Default for HttpClient<B> {
    fn default() -> Self {
        Self::new(HttpClientConfig::default())
    }
}

impl<B: HttpClientBackend> HttpClient<B> {
    pub fn new(config: HttpClientConfig) -> Self {
        Self {
            config,
            _backend: PhantomData,
        }
    }

    pub fn config(&self) -> &HttpClientConfig {
        &self.config
    }

    /// Execute an HTTP request and return the final effective [`Url`], [`HttpResponseHead`],
    /// and live [`HttpClientConnection`] positioned at the start of the response body.
    pub async fn execute_with_tap<T: WireTap>(
        &self,
        initial_url: &Url,
        mut method: HttpMethod,
        extra_headers: Vec<(String, String)>,
        mut body: Bytes,
        tap: Arc<Mutex<T>>,
    ) -> ClientUtilsResult<(Url, HttpResponseHead, B::Connection<T>)> {
        let initial_origin = HttpEndpoint::from_url(initial_url)?;
        let mut current_url = initial_url.clone();
        let mut redirects = 0usize;
        let mut auth_retried = false;
        let mut reactive_auth_header: Option<String> = None;
        let mut reactive_basic_header: Option<String> = None;
        let mut cached_conn: Option<(HttpEndpoint, B::Connection<T>)> = None;

        loop {
            let endpoint = HttpEndpoint::from_url(&current_url)?;
            let same_as_initial_origin = endpoint.same_origin(&initial_origin);
            let mut conn = match cached_conn.take() {
                Some((prev_ep, existing)) if prev_ep.same_origin(&endpoint) => existing,
                _ => {
                    B::connect(
                        &endpoint,
                        &self.config.tls,
                        self.config.connect_timeout,
                        tap.clone(),
                    )
                    .await?
                }
            };

            let mut req = HttpRequest::new(method, endpoint.path_and_query.clone())
                .with_header("Host", endpoint.host_header.clone())
                .with_header("User-Agent", self.config.user_agent.clone());
            for (k, v) in &extra_headers {
                if !same_as_initial_origin && is_sensitive_auth_header(k) {
                    continue;
                }
                req.set_header(k, v.clone());
            }
            if same_as_initial_origin {
                if let Some(ref auth_val) = reactive_auth_header {
                    req.set_header("Authorization", auth_val.clone());
                } else if let Some(ref auth) = self.config.auth
                    && let Some(pre) = auth.preemptive_header()
                    && !req.has_header("Authorization")
                {
                    req.set_header("Authorization", pre);
                }
            }
            req = req.with_body(body.clone());

            let head = conn.send_request(req).await?;

            // Reactive 401 WWW-Authenticate Basic / Digest retry (same origin as initial request only)
            if head.status == 401
                && same_as_initial_origin
                && !auth_retried
                && let Some(ref auth) = self.config.auth
                && let Some((user, pass)) = auth.credentials()
                && let Some(www_auth) = head.header("WWW-Authenticate")
                && let Ok(challenge) = WwwAuthenticateChallenge::parse(www_auth)
            {
                let _ = conn.collect_body(64 * 1024).await;
                auth_retried = true;
                let resp_val = challenge.respond(
                    method.as_str(),
                    &endpoint.path_and_query,
                    user,
                    pass,
                    1,
                    None,
                );
                if matches!(challenge, WwwAuthenticateChallenge::Basic { .. }) {
                    reactive_basic_header = Some(resp_val.clone());
                }
                reactive_auth_header = Some(resp_val);
                let conn_close = head
                    .header("Connection")
                    .is_some_and(|v| v.eq_ignore_ascii_case("close"));
                if !conn_close {
                    cached_conn = Some((endpoint, conn));
                }
                continue;
            }

            if head.is_redirect()
                && let Some(loc) = head.header("Location")
            {
                if redirects >= self.config.max_redirects {
                    return Err(ClientUtilsError::RedirectLimitExceeded(
                        self.config.max_redirects,
                    ));
                }
                let next_url = current_url.join(loc)?;
                let next_ep = HttpEndpoint::from_url(&next_url)?;
                let _ = conn.collect_body(64 * 1024).await;
                // RFC 9110 §15.4: 301/302/303 convert POST to GET with empty body; 307/308 preserve method & body.
                if head.status == 303
                    || ((head.status == 301 || head.status == 302) && method == HttpMethod::Post)
                {
                    method = HttpMethod::Get;
                    body = Bytes::new();
                }
                let conn_close = head
                    .header("Connection")
                    .is_some_and(|v| v.eq_ignore_ascii_case("close"));
                if !conn_close {
                    cached_conn = Some((endpoint, conn));
                }
                current_url = next_url;
                redirects += 1;
                auth_retried = false;
                if next_ep.same_origin(&initial_origin) {
                    reactive_auth_header = reactive_basic_header.clone();
                } else {
                    reactive_auth_header = None;
                    reactive_basic_header = None;
                }
                continue;
            }

            return Ok((current_url, head, conn));
        }
    }
}

fn is_sensitive_auth_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("proxy-authorization")
        || name.eq_ignore_ascii_case("cookie")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tap::{MemoryTap, TapDir, TapSignalingEvent};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    async fn run_backend_suite<B: HttpClientBackend>() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Connection 1: 307 Redirect -> 401 Digest Challenge -> 200 Chunked Stream
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];

            // Request 1: /redirect -> 307
            let n = sock.read(&mut buf).await.unwrap();
            let req1 = String::from_utf8_lossy(&buf[..n]);
            assert!(req1.starts_with("GET /redirect HTTP/1.1\r\n"));
            sock.write_all(
                b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /live/test.flv\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();

            // Request 2 (same Keep-Alive socket or new socket): /live/test.flv without auth -> 401
            let n2 = sock.read(&mut buf).await.unwrap_or(0);
            let mut active_sock = if n2 == 0 {
                let (s2, _) = listener.accept().await.unwrap();
                s2
            } else {
                sock
            };
            let req2_len = if n2 == 0 {
                active_sock.read(&mut buf).await.unwrap()
            } else {
                n2
            };
            let req2 = String::from_utf8_lossy(&buf[..req2_len]);
            assert!(req2.starts_with("GET /live/test.flv HTTP/1.1\r\n"));
            active_sock
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"yams\", nonce=\"n123\", algorithm=SHA-256, qop=\"auth\"\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .unwrap();

            // Request 3: /live/test.flv with Digest Authorization -> 200 chunked FLV bytes
            let n3 = active_sock.read(&mut buf).await.unwrap_or(0);
            let mut sock3 = if n3 == 0 {
                let (s3, _) = listener.accept().await.unwrap();
                s3
            } else {
                active_sock
            };
            let req3_len = if n3 == 0 {
                sock3.read(&mut buf).await.unwrap()
            } else {
                n3
            };
            let req3 = String::from_utf8_lossy(&buf[..req3_len]);
            assert!(req3.contains("Authorization: Digest"));
            sock3
                .write_all(
                    b"HTTP/1.1 200 OK\r\nX-Custom-MixedCase: Value1\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nFLV\x01\r\n5\r\nHELLO\r\n0\r\n\r\n",
                )
                .await
                .unwrap();
        });

        let cfg = HttpClientConfig {
            auth: Some(ClientAuth::UsernamePassword {
                username: "viewer".into(),
                password: "pass123".into(),
            }),
            ..Default::default()
        };
        let client = HttpClient::<B>::new(cfg);
        let tap = Arc::new(Mutex::new(MemoryTap::new()));
        let url = Url::parse(&format!("http://{addr}/redirect")).unwrap();

        let (final_url, head, mut conn) = client
            .execute_with_tap(&url, HttpMethod::Get, Vec::new(), Bytes::new(), tap.clone())
            .await
            .unwrap();
        assert_eq!(final_url.path(), "/live/test.flv");
        assert_eq!(head.status, 200);
        assert_eq!(head.header("x-custom-mixedcase"), Some("Value1"));

        let body = conn.collect_body(1024).await.unwrap();
        assert_eq!(&body[..], b"FLV\x01HELLO");

        server.await.unwrap();

        let recorded = tap.lock().unwrap().snapshot();
        assert!(recorded.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Handshake(TapHandshakeEvent::TcpConnected { .. })
        )));
        assert!(recorded.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction: TapDir::Rx,
                status_code: Some(200),
                raw_head,
            }) if std::str::from_utf8(raw_head).unwrap().contains("X-Custom-MixedCase: Value1")
        )));
    }

    #[tokio::test]
    async fn test_native_http1_backend_redirect_digest_chunked_and_tap() {
        run_backend_suite::<native::NativeHttp1Backend>().await;
    }

    #[cfg(feature = "hyper-client")]
    #[tokio::test]
    async fn test_hyper_http_backend_redirect_digest_chunked_and_tap() {
        run_backend_suite::<hyper_backend::HyperHttpBackend>().await;
    }

    #[allow(deprecated)]
    fn build_ephemeral_localhost_tls_config() -> Arc<rustls::ServerConfig> {
        use p256::{
            ecdsa::{Signature, SigningKey as P256SigningKey, signature::Signer as _},
            pkcs8::EncodePrivateKey as _,
        };
        use rand::RngCore as _;
        use rcgen::{
            CertificateParams, PKCS_ECDSA_P256_SHA256, PublicKeyData, SignatureAlgorithm,
            SigningKey as RcgenSigningKey,
        };
        use rustls::{
            ServerConfig,
            pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
        };

        struct EphemeralP256 {
            sk: P256SigningKey,
            pub_sec1: Vec<u8>,
        }
        impl PublicKeyData for EphemeralP256 {
            fn der_bytes(&self) -> &[u8] {
                &self.pub_sec1
            }
            fn algorithm(&self) -> &'static SignatureAlgorithm {
                &PKCS_ECDSA_P256_SHA256
            }
        }
        impl RcgenSigningKey for EphemeralP256 {
            fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
                let sig: Signature = self.sk.sign(msg);
                Ok(sig.to_der().as_bytes().to_vec())
            }
        }

        let mut raw_sk = [0u8; 32];
        let sk = loop {
            rand::rng().fill_bytes(&mut raw_sk);
            if let Ok(k) = P256SigningKey::from_bytes(&raw_sk.into()) {
                break k;
            }
        };
        let pub_sec1 = sk.verifying_key().to_sec1_point(false).as_bytes().to_vec();
        let pkcs8_der = sk.to_pkcs8_der().unwrap();
        let rcgen_key = EphemeralP256 { sk, pub_sec1 };
        let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        params.serial_number = Some(rcgen::SerialNumber::from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]));
        let cert = params.self_signed(&rcgen_key).unwrap();
        let cert_der = CertificateDer::from(cert.der().to_vec());
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8_der.as_bytes().to_vec()));

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        Arc::new(
            ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert_der], key_der)
                .unwrap(),
        )
    }

    async fn run_tls_backend_suite<B: HttpClientBackend>() {
        use rustls::ServerConnection;

        let server_cfg = build_ephemeral_localhost_tls_config();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut srv = ServerConnection::new(server_cfg).unwrap();
            let mut rx_buf = [0u8; 4096];
            let mut plain_req = Vec::new();
            loop {
                while srv.wants_write() {
                    let mut out = Vec::new();
                    srv.write_tls(&mut out).unwrap();
                    tcp.write_all(&out).await.unwrap();
                }
                if plain_req.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
                let n = tcp.read(&mut rx_buf).await.unwrap();
                assert!(n > 0);
                let mut slice = &rx_buf[..n];
                while !slice.is_empty() {
                    let c = srv.read_tls(&mut slice).unwrap();
                    if c == 0 {
                        break;
                    }
                    srv.process_new_packets().unwrap();
                }
                let mut tmp = [0u8; 1024];
                while let Ok(k) = std::io::Read::read(&mut srv.reader(), &mut tmp) {
                    if k == 0 {
                        break;
                    }
                    plain_req.extend_from_slice(&tmp[..k]);
                }
            }

            std::io::Write::write_all(
                &mut srv.writer(),
                b"HTTP/1.1 201 Created\r\nContent-Type: application/sdp\r\nContent-Length: 7\r\n\r\nv=0\r\nOK",
            )
            .unwrap();
            srv.send_close_notify();
            while srv.wants_write() {
                let mut out = Vec::new();
                srv.write_tls(&mut out).unwrap();
                tcp.write_all(&out).await.unwrap();
            }
        });

        let client = HttpClient::<B>::new(HttpClientConfig {
            tls: ClientTlsConfig::insecure(),
            ..Default::default()
        });
        let tap = Arc::new(Mutex::new(MemoryTap::new()));
        let url = Url::parse(&format!("https://localhost:{port}/webrtc/v1/whip")).unwrap();
        let (_u, head, mut conn) = client
            .execute_with_tap(
                &url,
                HttpMethod::Post,
                vec![("Content-Type".into(), "application/sdp".into())],
                Bytes::from_static(b"v=0\r\n"),
                tap.clone(),
            )
            .await
            .unwrap();
        assert_eq!(head.status, 201);
        let body = conn.collect_body(1024).await.unwrap();
        assert_eq!(&body[..], b"v=0\r\nOK");

        server.await.unwrap();

        let events = tap.lock().unwrap().snapshot();
        assert!(events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Handshake(TapHandshakeEvent::TlsEstablished {
                protocol_version: "TLSv1.3",
                peer_certs_der,
                ..
            }) if !peer_certs_der.is_empty()
        )));
    }

    #[tokio::test]
    async fn test_native_https_default_rejects_self_signed_cert() {
        run_https_self_signed_rejection_suite::<native::NativeHttp1Backend>().await;
    }

    #[cfg(feature = "hyper-client")]
    #[tokio::test]
    async fn test_hyper_https_default_rejects_self_signed_cert() {
        run_https_self_signed_rejection_suite::<hyper_backend::HyperHttpBackend>().await;
    }

    async fn run_https_self_signed_rejection_suite<B: HttpClientBackend>() {
        use tokio::io::AsyncReadExt;

        let server_cfg = build_ephemeral_localhost_tls_config();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut srv = rustls::ServerConnection::new(server_cfg).unwrap();
            let mut rx_buf = [0u8; 4096];
            loop {
                while srv.wants_write() {
                    let mut out = Vec::new();
                    if srv.write_tls(&mut out).is_err() || tcp.write_all(&out).await.is_err() {
                        return;
                    }
                }
                let Ok(n) = tcp.read(&mut rx_buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let mut slice = &rx_buf[..n];
                while !slice.is_empty() {
                    match srv.read_tls(&mut slice) {
                        Ok(0) | Err(_) => return,
                        Ok(_) => {}
                    }
                    if srv.process_new_packets().is_err() {
                        return;
                    }
                }
            }
        });

        let client = HttpClient::<B>::default();
        let url = Url::parse(&format!("https://localhost:{port}/webrtc/v1/whip")).unwrap();
        let Err(err) = client
            .execute_with_tap(
                &url,
                HttpMethod::Get,
                Vec::new(),
                Bytes::new(),
                Arc::new(Mutex::new(MemoryTap::new())),
            )
            .await
        else {
            panic!("expected TLS verification failure for self-signed cert with default config");
        };
        assert!(
            matches!(err, ClientUtilsError::Tls(_)),
            "expected TLS verification error for self-signed cert with default config, got: {err:?}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn test_native_https_tls13_roundtrip_and_tap() {
        run_tls_backend_suite::<native::NativeHttp1Backend>().await;
    }

    #[cfg(feature = "hyper-client")]
    #[tokio::test]
    async fn test_hyper_https_tls13_roundtrip_and_tap() {
        run_tls_backend_suite::<hyper_backend::HyperHttpBackend>().await;
    }

    #[test]
    fn test_ipv6_endpoint_strips_brackets_for_dial_and_tls_keeps_host_header() {
        let ep_http = HttpEndpoint::from_url(&Url::parse("http://[::1]:8080/live").unwrap())
            .expect("valid IPv6 HTTP URL");
        assert_eq!(ep_http.host, "::1");
        assert_eq!(ep_http.port, 8080);
        assert_eq!(ep_http.host_header, "[::1]:8080");
        assert_eq!(ep_http.path_and_query, "/live");

        let ep_https = HttpEndpoint::from_url(&Url::parse("https://[::1]/live?a=1").unwrap())
            .expect("valid IPv6 HTTPS URL");
        assert_eq!(ep_https.host, "::1");
        assert_eq!(ep_https.port, 443);
        assert_eq!(ep_https.host_header, "[::1]");
        assert_eq!(ep_https.path_and_query, "/live?a=1");
        assert!(rustls::pki_types::ServerName::try_from(ep_https.host).is_ok());
    }

    #[derive(Debug)]
    struct MockScriptedBackend;

    #[derive(Debug, Clone)]
    struct ScriptedExchange {
        expected_host: String,
        expected_tls: bool,
        expected_target: String,
        status: u16,
        headers: Vec<(String, String)>,
        body: Bytes,
    }

    struct MockScriptedConnection {
        endpoint: HttpEndpoint,
        pending_body: Bytes,
    }

    type ScriptQueue = Mutex<std::collections::VecDeque<ScriptedExchange>>;
    type CapturedRequests = Mutex<Vec<(HttpEndpoint, HttpRequest)>>;

    static MOCK_SCRIPT: std::sync::OnceLock<ScriptQueue> = std::sync::OnceLock::new();
    static MOCK_CAPTURED: std::sync::OnceLock<CapturedRequests> = std::sync::OnceLock::new();
    static MOCK_TEST_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

    fn mock_queues() -> (&'static ScriptQueue, &'static CapturedRequests) {
        let s = MOCK_SCRIPT.get_or_init(|| Mutex::new(std::collections::VecDeque::new()));
        let c = MOCK_CAPTURED.get_or_init(|| Mutex::new(Vec::new()));
        (s, c)
    }

    impl HttpClientBackend for MockScriptedBackend {
        type Connection<T: WireTap> = MockScriptedConnection;

        async fn connect<T: WireTap>(
            endpoint: &HttpEndpoint,
            _tls_cfg: &ClientTlsConfig,
            _connect_timeout: Duration,
            _tap: Arc<Mutex<T>>,
        ) -> ClientUtilsResult<Self::Connection<T>> {
            Ok(MockScriptedConnection {
                endpoint: endpoint.clone(),
                pending_body: Bytes::new(),
            })
        }
    }

    impl HttpClientConnection for MockScriptedConnection {
        async fn send_request(&mut self, req: HttpRequest) -> ClientUtilsResult<HttpResponseHead> {
            let (global_s, global_c) = mock_queues();
            let step = global_s
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected request without scripted response");
            assert_eq!(self.endpoint.host, step.expected_host);
            assert_eq!(self.endpoint.is_tls, step.expected_tls);
            assert_eq!(req.target, step.expected_target);
            global_c.lock().unwrap().push((self.endpoint.clone(), req));
            self.pending_body = step.body;
            Ok(HttpResponseHead {
                version: "HTTP/1.1".to_owned(),
                status: step.status,
                reason: String::new(),
                headers: step.headers,
            })
        }

        async fn next_body_chunk(&mut self) -> ClientUtilsResult<Option<Bytes>> {
            if self.pending_body.is_empty() {
                Ok(None)
            } else {
                Ok(Some(std::mem::take(&mut self.pending_body)))
            }
        }
    }

    #[tokio::test]
    async fn test_cross_origin_and_https_downgrade_redirect_strips_auth_headers() {
        let _guard = MOCK_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let (s, c) = mock_queues();
        let tap = Arc::new(Mutex::new(crate::tap::NoopTap));

        // 1. Cross-origin redirect: https://origin.example/a -> 307 http://other.example/b -> 401 -> must NOT attach token or retry
        {
            s.lock().unwrap().clear();
            c.lock().unwrap().clear();
            let mut q = s.lock().unwrap();
            q.push_back(ScriptedExchange {
                expected_host: "origin.example".into(),
                expected_tls: true,
                expected_target: "/a".into(),
                status: 307,
                headers: vec![
                    ("Location".into(), "http://other.example/b".into()),
                    ("Connection".into(), "close".into()),
                ],
                body: Bytes::new(),
            });
            q.push_back(ScriptedExchange {
                expected_host: "other.example".into(),
                expected_tls: false,
                expected_target: "/b".into(),
                status: 401,
                headers: vec![("WWW-Authenticate".into(), "Basic realm=\"x\"".into())],
                body: Bytes::new(),
            });
        }

        let client = HttpClient::<MockScriptedBackend>::new(HttpClientConfig {
            auth: Some(ClientAuth::Bearer {
                token: "super-secret".into(),
            }),
            ..Default::default()
        });
        let (_u, head, _conn) = client
            .execute_with_tap(
                &Url::parse("https://origin.example/a").unwrap(),
                HttpMethod::Get,
                vec![
                    ("Cookie".into(), "sid=secret".into()),
                    ("X-Trace".into(), "keep-me".into()),
                ],
                Bytes::new(),
                tap.clone(),
            )
            .await
            .unwrap();
        assert_eq!(head.status, 401);

        let cap = c.lock().unwrap().clone();
        assert_eq!(cap.len(), 2);
        assert!(
            cap[0]
                .1
                .headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("Authorization") && v == "Bearer super-secret")
        );
        assert!(
            cap[0]
                .1
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("Cookie"))
        );
        assert!(
            !cap[1]
                .1
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("Authorization")),
            "cross-origin target must not receive Authorization: {:?}",
            cap[1].1.headers
        );
        assert!(
            !cap[1]
                .1
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("Cookie")),
            "cross-origin target must not receive Cookie"
        );
        assert!(
            cap[1]
                .1
                .headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("X-Trace") && v == "keep-me")
        );

        // 2. HTTPS -> HTTP downgrade to same host must also strip auth headers & refuse reactive retry
        {
            s.lock().unwrap().clear();
            c.lock().unwrap().clear();
            let mut q = s.lock().unwrap();
            q.push_back(ScriptedExchange {
                expected_host: "origin.example".into(),
                expected_tls: true,
                expected_target: "/a".into(),
                status: 307,
                headers: vec![
                    ("Location".into(), "http://origin.example/b".into()),
                    ("Connection".into(), "close".into()),
                ],
                body: Bytes::new(),
            });
            q.push_back(ScriptedExchange {
                expected_host: "origin.example".into(),
                expected_tls: false,
                expected_target: "/b".into(),
                status: 200,
                headers: Vec::new(),
                body: Bytes::from_static(b"ok"),
            });
        }
        let (_u, head2, _conn2) = client
            .execute_with_tap(
                &Url::parse("https://origin.example/a").unwrap(),
                HttpMethod::Get,
                vec![("Authorization".into(), "Bearer extra-tok".into())],
                Bytes::new(),
                tap,
            )
            .await
            .unwrap();
        assert_eq!(head2.status, 200);
        let cap2 = c.lock().unwrap().clone();
        assert_eq!(cap2.len(), 2);
        assert!(
            !cap2[1]
                .1
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("Authorization")),
            "downgraded http://origin.example must not receive Authorization"
        );
    }

    #[tokio::test]
    async fn test_same_origin_redirect_after_401_reauthenticates() {
        let _guard = MOCK_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let (s, c) = mock_queues();
        let tap = Arc::new(Mutex::new(crate::tap::NoopTap));
        let client = HttpClient::<MockScriptedBackend>::new(HttpClientConfig {
            auth: Some(ClientAuth::UsernamePassword {
                username: "alice".into(),
                password: "secret".into(),
            }),
            ..Default::default()
        });

        // Case A: /start -> 401 Basic -> retry -> 307 /actual -> 200 (keeps Basic auth header) OR 401 -> 200
        {
            s.lock().unwrap().clear();
            c.lock().unwrap().clear();
            let mut q = s.lock().unwrap();
            q.push_back(ScriptedExchange {
                expected_host: "origin.example".into(),
                expected_tls: false,
                expected_target: "/start".into(),
                status: 401,
                headers: vec![("WWW-Authenticate".into(), "Basic realm=\"r\"".into())],
                body: Bytes::new(),
            });
            q.push_back(ScriptedExchange {
                expected_host: "origin.example".into(),
                expected_tls: false,
                expected_target: "/start".into(),
                status: 307,
                headers: vec![("Location".into(), "/actual".into())],
                body: Bytes::new(),
            });
            q.push_back(ScriptedExchange {
                expected_host: "origin.example".into(),
                expected_tls: false,
                expected_target: "/actual".into(),
                status: 200,
                headers: Vec::new(),
                body: Bytes::from_static(b"done"),
            });
        }
        let (_u, head_basic, _conn) = client
            .execute_with_tap(
                &Url::parse("http://origin.example/start").unwrap(),
                HttpMethod::Get,
                Vec::new(),
                Bytes::new(),
                tap.clone(),
            )
            .await
            .unwrap();
        assert_eq!(head_basic.status, 200);
        let cap_basic = c.lock().unwrap().clone();
        assert!(
            cap_basic[2]
                .1
                .headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("Authorization") && v.starts_with("Basic "))
        );

        // Case B: /start -> 401 Digest -> retry -> 307 /actual -> 401 Digest -> must re-authenticate with uri="/actual" -> 200
        {
            s.lock().unwrap().clear();
            c.lock().unwrap().clear();
            let mut q = s.lock().unwrap();
            q.push_back(ScriptedExchange {
                expected_host: "origin.example".into(),
                expected_tls: false,
                expected_target: "/start".into(),
                status: 401,
                headers: vec![(
                    "WWW-Authenticate".into(),
                    "Digest realm=\"r\", nonce=\"n1\", algorithm=SHA-256, qop=\"auth\"".into(),
                )],
                body: Bytes::new(),
            });
            q.push_back(ScriptedExchange {
                expected_host: "origin.example".into(),
                expected_tls: false,
                expected_target: "/start".into(),
                status: 307,
                headers: vec![("Location".into(), "/actual".into())],
                body: Bytes::new(),
            });
            q.push_back(ScriptedExchange {
                expected_host: "origin.example".into(),
                expected_tls: false,
                expected_target: "/actual".into(),
                status: 401,
                headers: vec![(
                    "WWW-Authenticate".into(),
                    "Digest realm=\"r\", nonce=\"n2\", algorithm=SHA-256, qop=\"auth\"".into(),
                )],
                body: Bytes::new(),
            });
            q.push_back(ScriptedExchange {
                expected_host: "origin.example".into(),
                expected_tls: false,
                expected_target: "/actual".into(),
                status: 200,
                headers: Vec::new(),
                body: Bytes::from_static(b"done-digest"),
            });
        }
        let (_u, head_digest, _conn2) = client
            .execute_with_tap(
                &Url::parse("http://origin.example/start").unwrap(),
                HttpMethod::Get,
                Vec::new(),
                Bytes::new(),
                tap,
            )
            .await
            .unwrap();
        assert_eq!(head_digest.status, 200);
        let cap_digest = c.lock().unwrap().clone();
        assert_eq!(cap_digest.len(), 4);
        assert!(
            cap_digest[3].1.headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("Authorization") && v.contains("uri=\"/actual\"")
            }),
            "Digest retry on /actual must compute response for uri=\"/actual\": {:?}",
            cap_digest[3].1.headers
        );
    }
}
