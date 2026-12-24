//! Shared server-side TLS certificate validation, hot-reloadable `ResolvesServerCert`,
//! ALPN/timeout preflight configuration, and Sans-I/O `RustlsServerStream` wrapper.

use std::{
    fmt,
    io::{self, Read as _, Write as _},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use arc_swap::ArcSwap;
use dimpl::DtlsCertificate;
use p256::{
    ecdsa::{Signature, SigningKey as P256SigningKey, signature::Signer},
    pkcs8::EncodePrivateKey,
};
use rand::RngCore;
use rcgen::{
    CertificateParams, DistinguishedName, DnType, IsCa, PKCS_ECDSA_P256_SHA256, PublicKeyData,
    SanType, SignatureAlgorithm, SigningKey,
};
use rustls::{
    ProtocolVersion, ServerConfig as RustlsServerConfig, ServerConnection,
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    time::Instant,
};
use tokio_util::bytes::{Buf as _, BytesMut};
use tokio_util::sync::CancellationToken;
use x509_cert::{Certificate, der::Decode};
use yams_diagnostics::{Diagnostic, Reason, ResultExt, frame, reason, with_context};

/// Maximum PEM file size accepted for server certificates and private keys.
pub const MAX_PEM_BYTES: u64 = 1024 * 1024;
/// Default TLS handshake budget enforced on every accepted connection.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Default validity window for ephemeral pure-Rust ECDSA P-256 certificates.
pub const DEFAULT_EPHEMERAL_VALIDITY_DAYS: i64 = 13;

/// Validated PEM certificate chain and matching private key file paths.
#[derive(Clone, PartialEq, Eq)]
pub struct PemFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl fmt::Debug for PemFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PemFiles").finish_non_exhaustive()
    }
}

/// Source of a server TLS/DTLS certificate and private key pair.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CertificateSource {
    #[default]
    Ephemeral,
    Pem(PemFiles),
}

#[derive(Debug, Clone, Copy, Error)]
#[error("certificate and private key paths must be specified together and nonempty")]
pub struct InvalidCertificatePair;

impl Diagnostic for InvalidCertificatePair {
    fn diagnostic(&self) -> Option<Reason> {
        Some(reason!("tls.certificate_pair"))
    }
}

impl TryFrom<(Option<PathBuf>, Option<PathBuf>)> for CertificateSource {
    type Error = InvalidCertificatePair;

    fn try_from(paths: (Option<PathBuf>, Option<PathBuf>)) -> Result<Self, Self::Error> {
        match paths {
            (None, None) => Ok(Self::Ephemeral),
            (Some(cert), Some(key))
                if !cert.as_os_str().is_empty() && !key.as_os_str().is_empty() =>
            {
                Ok(Self::Pem(PemFiles { cert, key }))
            }
            _ => Err(InvalidCertificatePair),
        }
    }
}

#[with_context]
#[derive(Debug, Error)]
pub enum ServerTlsError {
    #[error(transparent)]
    CertificatePair(#[from] InvalidCertificatePair),
    #[context]
    #[error("failed to open PEM file")]
    PemOpen,
    #[context]
    #[error("failed to read PEM file")]
    PemRead,
    #[error("{role} PEM file exceeds {limit} byte limit")]
    PemOversized { role: &'static str, limit: u64 },
    #[error("PEM certificate chain is empty")]
    EmptyChain,
    #[context]
    #[error("invalid PEM certificate chain")]
    InvalidChain,
    #[context]
    #[error("invalid PEM private key")]
    InvalidKeyPem,
    #[context]
    #[error("failed to load TLS private key")]
    InvalidKey,
    #[context]
    #[error("certificate public key does not match private key")]
    KeyMismatch,
    #[context]
    #[error("invalid X.509 leaf certificate")]
    InvalidX509,
    #[error("certificate is not yet valid")]
    CertificateNotYetValid,
    #[error("certificate has expired")]
    CertificateExpired,
    #[error("invalid ALPN protocol token")]
    InvalidAlpn,
    #[error("TLS handshake timeout must be positive and within clock range")]
    InvalidHandshakeTimeout,
    #[error("cannot reload ephemeral certificate as PEM")]
    NotPemSource,
    #[context]
    #[error("TLS configuration error")]
    TlsConfig,
    #[error("TLS handshake timed out after {timeout_ms}ms")]
    HandshakeTimeout { timeout_ms: u64 },
    #[error("peer closed connection during TLS handshake")]
    HandshakeEof,
    #[context]
    #[error("TLS handshake rejected")]
    HandshakeRejected,
    #[context]
    #[error("TLS handshake I/O error")]
    HandshakeIo,
    #[error("TLS handshake cancelled")]
    Cancelled,
    #[context]
    #[error("DTLS configuration error")]
    DtlsConfig,
    #[context]
    #[error("DTLS packet processing failed")]
    DtlsPacket,
    #[context]
    #[error("DTLS timer processing failed")]
    DtlsTimer,
    #[context]
    #[error("DTLS write failed")]
    DtlsWrite,
}

pub type ServerTlsResult<T> = Result<T, ServerTlsError>;

impl Diagnostic for ServerTlsError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::CertificatePair(_) => reason!("tls.certificate_pair"),
            Self::PemOpen(src) => src.diagnostic_or("tls.pem_open"),
            Self::PemRead(src) => src.diagnostic_or("tls.pem_read"),
            Self::PemOversized { role, limit } => {
                reason!("tls.pem_oversized", role = *role, limit = *limit)
            }
            Self::EmptyChain => reason!("tls.empty_chain"),
            Self::InvalidChain(_) => reason!("tls.invalid_chain"),
            Self::InvalidKeyPem(_) => reason!("tls.invalid_key_pem"),
            Self::InvalidKey(_) => reason!("tls.invalid_key"),
            Self::KeyMismatch(_) => reason!("tls.key_mismatch"),
            Self::InvalidX509(_) => reason!("tls.invalid_x509"),
            Self::CertificateNotYetValid => reason!("tls.certificate_not_yet_valid"),
            Self::CertificateExpired => reason!("tls.certificate_expired"),
            Self::InvalidAlpn => reason!("tls.invalid_alpn"),
            Self::InvalidHandshakeTimeout => reason!("tls.invalid_handshake_timeout"),
            Self::NotPemSource => reason!("tls.not_pem_source"),
            Self::TlsConfig(_) => reason!("tls.config"),
            Self::HandshakeTimeout { timeout_ms } => {
                reason!("tls.handshake_timeout", timeout_ms = *timeout_ms)
            }
            Self::HandshakeEof => reason!("tls.handshake_eof"),
            Self::HandshakeRejected(_) => reason!("tls.handshake_rejected"),
            Self::HandshakeIo(src) => src.diagnostic_or("tls.handshake_io"),
            Self::Cancelled => reason!("tls.cancelled"),
            Self::DtlsConfig(_) => reason!("dtls.config"),
            Self::DtlsPacket(_) => reason!("dtls.packet"),
            Self::DtlsTimer(_) => reason!("dtls.timer"),
            Self::DtlsWrite(_) => reason!("dtls.write"),
        })
    }
}

/// Read a bounded PEM file without buffering unbounded disk contents.
pub async fn read_pem_file(path: &Path, role: &'static str) -> ServerTlsResult<Vec<u8>> {
    let file = tokio::fs::File::open(path)
        .await
        .ctx(ServerTlsError::PemOpen, |e| {
            frame!("tls.pem.open", role).with_reason(e.diagnostic())
        })?;
    let mut bytes = Vec::new();
    file.take(MAX_PEM_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .ctx(ServerTlsError::PemRead, |e| {
            frame!("tls.pem.read", role).with_reason(e.diagnostic())
        })?;
    if bytes.len() as u64 > MAX_PEM_BYTES {
        return Err(ServerTlsError::PemOversized {
            role,
            limit: MAX_PEM_BYTES,
        });
    }
    Ok(bytes)
}

struct PureRustP256Key {
    signing_key: P256SigningKey,
    public_key_sec1: Vec<u8>,
}

impl PureRustP256Key {
    fn generate() -> Self {
        let mut secret_bytes = [0u8; 32];
        loop {
            rand::rng().fill_bytes(&mut secret_bytes);
            if let Ok(signing_key) = P256SigningKey::from_bytes(&secret_bytes.into()) {
                let public_key_sec1 = signing_key
                    .verifying_key()
                    .to_sec1_point(false)
                    .as_bytes()
                    .to_vec();
                return Self {
                    signing_key,
                    public_key_sec1,
                };
            }
        }
    }

    fn private_key_pkcs8_der(&self) -> ServerTlsResult<Vec<u8>> {
        let doc = self
            .signing_key
            .to_pkcs8_der()
            .ctx(ServerTlsError::InvalidKey, |_| {
                frame!("tls.key_encode").with_reason(reason!("tls.invalid_key"))
            })?;
        Ok(doc.as_bytes().to_vec())
    }
}

impl PublicKeyData for PureRustP256Key {
    fn der_bytes(&self) -> &[u8] {
        &self.public_key_sec1
    }

    fn algorithm(&self) -> &'static SignatureAlgorithm {
        &PKCS_ECDSA_P256_SHA256
    }
}

impl SigningKey for PureRustP256Key {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let sig: Signature = self.signing_key.sign(msg);
        Ok(sig.to_der().as_bytes().to_vec())
    }
}

/// Fully validated certificate chain, matching private key, and validity interval.
pub struct ValidatedCertBundle {
    pub certified_key: Arc<CertifiedKey>,
    pub leaf_der: Vec<u8>,
    private_key_der: Vec<u8>,
    pub valid_from: SystemTime,
    pub expires: SystemTime,
    pub sha256_hex: String,
}

impl fmt::Debug for ValidatedCertBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedCertBundle")
            .field("sha256_hex", &self.sha256_hex)
            .field("valid_from", &self.valid_from)
            .field("expires", &self.expires)
            .finish_non_exhaustive()
    }
}

impl ValidatedCertBundle {
    pub fn remaining(&self, now: SystemTime) -> ServerTlsResult<Duration> {
        if now < self.valid_from {
            return Err(ServerTlsError::CertificateNotYetValid);
        }
        match self.expires.duration_since(now) {
            Ok(remaining) if !remaining.is_zero() => Ok(remaining),
            _ => Err(ServerTlsError::CertificateExpired),
        }
    }

    pub fn dtls_certificate(&self) -> DtlsCertificate {
        DtlsCertificate {
            certificate: self.leaf_der.clone(),
            private_key: self.private_key_der.clone(),
        }
    }

    pub fn from_pem_slices(
        cert_pem: &[u8],
        key_pem: &[u8],
        provider: &CryptoProvider,
    ) -> ServerTlsResult<Self> {
        let certs = CertificateDer::pem_slice_iter(cert_pem)
            .collect::<Result<Vec<_>, _>>()
            .ctx(ServerTlsError::InvalidChain, |_| {
                frame!("tls.parse_chain").with_reason(reason!("tls.invalid_chain"))
            })?;
        let leaf_der = certs
            .first()
            .ok_or(ServerTlsError::EmptyChain)?
            .as_ref()
            .to_vec();
        let key_der = PrivateKeyDer::from_pem_slice(key_pem)
            .ctx(ServerTlsError::InvalidKeyPem, |_| {
                frame!("tls.parse_key").with_reason(reason!("tls.invalid_key_pem"))
            })?;
        let private_key_der = key_der.secret_der().to_vec();
        let signing_key = provider
            .key_provider
            .load_private_key(key_der)
            .ctx(ServerTlsError::InvalidKey, |_| {
                frame!("tls.load_key").with_reason(reason!("tls.invalid_key"))
            })?;
        let certified_key = Arc::new(CertifiedKey::new(certs, signing_key));
        Self::checked(certified_key, leaf_der, private_key_der)
    }

    pub fn generate_ephemeral(
        provider: &CryptoProvider,
        org_name: &str,
        san_names: &[String],
        validity_days: i64,
    ) -> ServerTlsResult<Self> {
        let key = PureRustP256Key::generate();
        let names = if san_names.is_empty() {
            vec!["localhost".to_owned()]
        } else {
            san_names.to_vec()
        };
        let mut params = CertificateParams::new(names).ctx(ServerTlsError::TlsConfig, |_| {
            frame!("tls.ephemeral_params").with_reason(reason!("tls.config"))
        })?;
        if !params
            .subject_alt_names
            .iter()
            .any(|s| matches!(s, SanType::IpAddress(IpAddr::V4(ip)) if *ip == Ipv4Addr::LOCALHOST))
        {
            params
                .subject_alt_names
                .push(SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        }
        if !params
            .subject_alt_names
            .iter()
            .any(|s| matches!(s, SanType::IpAddress(IpAddr::V6(ip)) if *ip == Ipv6Addr::LOCALHOST))
        {
            params
                .subject_alt_names
                .push(SanType::IpAddress(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        }
        let mut dn = DistinguishedName::new();
        dn.push(DnType::OrganizationName, org_name);
        dn.push(DnType::CommonName, "localhost");
        params.distinguished_name = dn;
        params.is_ca = IsCa::NoCa;

        let now = time::OffsetDateTime::now_utc();
        params.not_before = now - time::Duration::minutes(10);
        params.not_after = now + time::Duration::days(validity_days);

        let mut serial = [0u8; 16];
        rand::rng().fill_bytes(&mut serial);
        serial[0] &= 0x7F;
        params.serial_number = Some(serial.to_vec().into());

        let cert = params
            .self_signed(&key)
            .ctx(ServerTlsError::TlsConfig, |_| {
                frame!("tls.ephemeral_sign").with_reason(reason!("tls.config"))
            })?;
        let leaf_der = cert.der().to_vec();
        let private_key_der = key.private_key_pkcs8_der()?;
        let signing_key = provider
            .key_provider
            .load_private_key(PrivateKeyDer::Pkcs8(private_key_der.clone().into()))
            .ctx(ServerTlsError::InvalidKey, |_| {
                frame!("tls.load_ephemeral_key").with_reason(reason!("tls.invalid_key"))
            })?;
        let certified_key = Arc::new(CertifiedKey::new(
            vec![CertificateDer::from(leaf_der.clone())],
            signing_key,
        ));
        Self::checked(certified_key, leaf_der, private_key_der)
    }

    fn checked(
        certified_key: Arc<CertifiedKey>,
        leaf_der: Vec<u8>,
        private_key_der: Vec<u8>,
    ) -> ServerTlsResult<Self> {
        certified_key
            .keys_match()
            .ctx(ServerTlsError::KeyMismatch, |_| {
                frame!("tls.verify_key_pair").with_reason(reason!("tls.key_mismatch"))
            })?;
        let cert = Certificate::from_der(&leaf_der).ctx(ServerTlsError::InvalidX509, |_| {
            frame!("tls.parse_x509").with_reason(reason!("tls.invalid_x509"))
        })?;
        let validity = cert.tbs_certificate().validity();
        let sha256_hex = sha256_lower_hex(&leaf_der);
        let bundle = Self {
            certified_key,
            leaf_der,
            private_key_der,
            valid_from: UNIX_EPOCH + validity.not_before.to_unix_duration(),
            expires: UNIX_EPOCH + validity.not_after.to_unix_duration(),
            sha256_hex,
        };
        bundle.remaining(SystemTime::now())?;
        Ok(bundle)
    }
}

/// Lock-free hot-reloadable server certificate resolver shared by TLS, DTLS, and QUIC.
#[derive(Debug)]
pub struct DynamicServerCertResolver {
    active: ArcSwap<ValidatedCertBundle>,
    pem_source: Option<PemFiles>,
    provider: Arc<CryptoProvider>,
}

impl DynamicServerCertResolver {
    pub async fn from_source(
        source: &CertificateSource,
        san_names: &[String],
        provider: Arc<CryptoProvider>,
    ) -> ServerTlsResult<Arc<Self>> {
        let (bundle, pem_source) = match source {
            CertificateSource::Pem(files) => {
                let (cert_pem, key_pem) = tokio::try_join!(
                    read_pem_file(&files.cert, "certificate"),
                    read_pem_file(&files.key, "private_key")
                )?;
                let bundle = ValidatedCertBundle::from_pem_slices(&cert_pem, &key_pem, &provider)?;
                (bundle, Some(files.clone()))
            }
            CertificateSource::Ephemeral => (
                ValidatedCertBundle::generate_ephemeral(
                    &provider,
                    "YAMS Media Server",
                    san_names,
                    DEFAULT_EPHEMERAL_VALIDITY_DAYS,
                )?,
                None,
            ),
        };
        Ok(Arc::new(Self {
            active: ArcSwap::from_pointee(bundle),
            pem_source,
            provider,
        }))
    }

    /// Reload PEM files atomically. A validation failure leaves the previous certificate active.
    pub async fn reload_pem(&self) -> ServerTlsResult<()> {
        let Some(files) = &self.pem_source else {
            return Err(ServerTlsError::NotPemSource);
        };
        let (cert_pem, key_pem) = tokio::try_join!(
            read_pem_file(&files.cert, "certificate"),
            read_pem_file(&files.key, "private_key")
        )?;
        let candidate = ValidatedCertBundle::from_pem_slices(&cert_pem, &key_pem, &self.provider)?;
        self.active.store(Arc::new(candidate));
        Ok(())
    }

    pub fn leaf_sha256_hex(&self) -> String {
        self.active.load().sha256_hex.clone()
    }

    pub fn current_dtls_certificate(&self) -> ServerTlsResult<DtlsCertificate> {
        let bundle = self.active.load();
        bundle.remaining(SystemTime::now())?;
        Ok(bundle.dtls_certificate())
    }
}

impl ResolvesServerCert for DynamicServerCertResolver {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let active = self.active.load();
        active.remaining(SystemTime::now()).ok()?;
        Some(active.certified_key.clone())
    }
}

/// Validated server TLS builder shared by RTMPS, RTSPS, HTTPS, STUNS, and TURNS.
#[derive(Debug, Clone)]
pub struct ServerTlsConfig {
    source: CertificateSource,
    alpn_protocols: Vec<Vec<u8>>,
    handshake_timeout: Duration,
    san_names: Vec<String>,
}

impl ServerTlsConfig {
    pub fn new(source: CertificateSource) -> Self {
        Self {
            source,
            alpn_protocols: Vec::new(),
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            san_names: Vec::new(),
        }
    }

    pub fn with_alpn(mut self, alpn_protocols: Vec<Vec<u8>>) -> Self {
        self.alpn_protocols = alpn_protocols;
        self
    }

    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    pub fn with_san_names(mut self, san_names: Vec<String>) -> Self {
        self.san_names = san_names;
        self
    }

    pub fn source(&self) -> &CertificateSource {
        &self.source
    }

    pub fn alpn_protocols(&self) -> &[Vec<u8>] {
        &self.alpn_protocols
    }

    pub fn handshake_timeout(&self) -> Duration {
        self.handshake_timeout
    }

    #[allow(deprecated)]
    pub async fn prepare(&self) -> ServerTlsResult<ServerTlsAcceptor> {
        validate_alpn(&self.alpn_protocols)?;
        validate_handshake_timeout(self.handshake_timeout)?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let resolver =
            DynamicServerCertResolver::from_source(&self.source, &self.san_names, provider.clone())
                .await?;
        let mut tls_cfg = RustlsServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .ctx(ServerTlsError::TlsConfig, |_| {
                frame!("tls.protocol_versions").with_reason(reason!("tls.config"))
            })?
            .with_no_client_auth()
            .with_cert_resolver(resolver.clone());
        tls_cfg.alpn_protocols = self.alpn_protocols.clone();
        Ok(ServerTlsAcceptor {
            rustls_config: Arc::new(tls_cfg),
            resolver,
            handshake_timeout: self.handshake_timeout,
        })
    }
}

fn validate_alpn(protocols: &[Vec<u8>]) -> ServerTlsResult<()> {
    for proto in protocols {
        if proto.is_empty() || proto.len() > 255 {
            return Err(ServerTlsError::InvalidAlpn);
        }
    }
    Ok(())
}

fn validate_handshake_timeout(timeout: Duration) -> ServerTlsResult<()> {
    if timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
        return Err(ServerTlsError::InvalidHandshakeTimeout);
    }
    Ok(())
}

/// Reusable async TLS acceptor enforcing a bounded handshake timeout and cancellation.
#[derive(Clone)]
pub struct ServerTlsAcceptor {
    rustls_config: Arc<RustlsServerConfig>,
    resolver: Arc<DynamicServerCertResolver>,
    handshake_timeout: Duration,
}

impl fmt::Debug for ServerTlsAcceptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerTlsAcceptor")
            .field("handshake_timeout_ms", &self.handshake_timeout.as_millis())
            .field("alpn_count", &self.rustls_config.alpn_protocols.len())
            .finish_non_exhaustive()
    }
}

impl ServerTlsAcceptor {
    pub fn rustls_config(&self) -> &Arc<RustlsServerConfig> {
        &self.rustls_config
    }

    pub fn resolver(&self) -> &Arc<DynamicServerCertResolver> {
        &self.resolver
    }

    pub fn handshake_timeout(&self) -> Duration {
        self.handshake_timeout
    }

    pub async fn accept<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        io: S,
        shutdown: &CancellationToken,
    ) -> ServerTlsResult<RustlsServerStream<S>> {
        let conn = ServerConnection::new(self.rustls_config.clone())
            .ctx(ServerTlsError::TlsConfig, |_| {
                frame!("tls.accept_init").with_reason(reason!("tls.config"))
            })?;
        let mut stream = RustlsServerStream {
            io,
            conn,
            tls_tx_buf: Vec::with_capacity(4096),
            tls_tx_pos: 0,
            tls_rx_staging: BytesMut::with_capacity(8192),
            eof: false,
        };
        let timeout_ms = u64::try_from(self.handshake_timeout.as_millis()).unwrap_or(u64::MAX);
        let sleep = tokio::time::sleep(self.handshake_timeout);
        tokio::pin!(sleep);
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => Err(ServerTlsError::Cancelled),
            _ = &mut sleep => Err(ServerTlsError::HandshakeTimeout { timeout_ms }),
            res = stream.complete_handshake() => {
                res?;
                Ok(stream)
            }
        }
    }
}

/// Async TLS server stream driving Sans-I/O `rustls::ServerConnection` over `S`.
pub struct RustlsServerStream<S> {
    io: S,
    conn: ServerConnection,
    tls_tx_buf: Vec<u8>,
    tls_tx_pos: usize,
    tls_rx_staging: BytesMut,
    eof: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> RustlsServerStream<S> {
    pub fn negotiated_alpn(&self) -> Option<&[u8]> {
        self.conn.alpn_protocol()
    }

    pub fn protocol_version(&self) -> Option<ProtocolVersion> {
        self.conn.protocol_version()
    }

    async fn complete_handshake(&mut self) -> ServerTlsResult<()> {
        let res = std::future::poll_fn(|cx| self.poll_handshake(cx)).await;
        if let Err(err) = res {
            // Best-effort flush of any fatal TLS alert queued during handshake failure.
            if self.conn.wants_write() || self.tls_tx_pos < self.tls_tx_buf.len() {
                let _ = tokio::time::timeout(
                    Duration::from_millis(200),
                    std::future::poll_fn(|cx| self.poll_flush_tls_tx(cx)),
                )
                .await;
            }
            return Err(err);
        }
        Ok(())
    }

    fn drain_conn_writes(&mut self) -> io::Result<()> {
        if self.tls_tx_pos >= self.tls_tx_buf.len() {
            self.tls_tx_buf.clear();
            self.tls_tx_pos = 0;
        }
        while self.conn.wants_write() {
            let n = self.conn.write_tls(&mut self.tls_tx_buf)?;
            if n == 0 {
                break;
            }
        }
        Ok(())
    }

    fn poll_flush_tls_tx(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.drain_conn_writes()?;
        while self.tls_tx_pos < self.tls_tx_buf.len() {
            let n = std::task::ready!(
                Pin::new(&mut self.io).poll_write(cx, &self.tls_tx_buf[self.tls_tx_pos..])
            )?;
            if n == 0 {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "TLS underlying transport write returned 0",
                )));
            }
            self.tls_tx_pos += n;
        }
        self.tls_tx_buf.clear();
        self.tls_tx_pos = 0;
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn feed_staged_tls_rx(&mut self) -> Result<usize, ServerTlsError> {
        let mut total = 0;
        while !self.tls_rx_staging.is_empty() {
            let mut slice: &[u8] = &self.tls_rx_staging;
            let n = self
                .conn
                .read_tls(&mut slice)
                .ctx(ServerTlsError::HandshakeIo, |e| {
                    frame!("tls.read_record").with_reason(e.diagnostic())
                })?;
            if n == 0 {
                break;
            }
            self.tls_rx_staging.advance(n);
            total += n;
            self.conn
                .process_new_packets()
                .ctx(ServerTlsError::HandshakeRejected, |_| {
                    frame!("tls.process_packets").with_reason(reason!("tls.handshake_rejected"))
                })?;
        }
        Ok(total)
    }

    fn poll_read_tls_rx(&mut self, cx: &mut Context<'_>) -> Poll<Result<usize, ServerTlsError>> {
        if !self.tls_rx_staging.is_empty() {
            let fed = self.feed_staged_tls_rx()?;
            if fed > 0 {
                return Poll::Ready(Ok(fed));
            }
        }
        let mut raw = [0u8; 8192];
        let mut rb = ReadBuf::new(&mut raw);
        std::task::ready!(Pin::new(&mut self.io).poll_read(cx, &mut rb))
            .ctx(ServerTlsError::HandshakeIo, |e| {
                frame!("tls.read_socket").with_reason(e.diagnostic())
            })?;
        let filled = rb.filled();
        if filled.is_empty() {
            self.eof = true;
            return Poll::Ready(Ok(0));
        }
        self.tls_rx_staging.extend_from_slice(filled);
        Poll::Ready(self.feed_staged_tls_rx())
    }

    fn poll_handshake(&mut self, cx: &mut Context<'_>) -> Poll<ServerTlsResult<()>> {
        loop {
            match self.poll_flush_tls_tx(cx) {
                Poll::Ready(res) => res.ctx(ServerTlsError::HandshakeIo, |e| {
                    frame!("tls.flush_handshake").with_reason(e.diagnostic())
                })?,
                Poll::Pending => (),
            }
            if !self.conn.is_handshaking() && self.tls_tx_pos >= self.tls_tx_buf.len() {
                return Poll::Ready(Ok(()));
            }
            if self.conn.wants_write() || self.tls_tx_pos < self.tls_tx_buf.len() {
                std::task::ready!(self.poll_flush_tls_tx(cx))
                    .ctx(ServerTlsError::HandshakeIo, |e| {
                        frame!("tls.flush_handshake").with_reason(e.diagnostic())
                    })?;
                continue;
            }
            if self.conn.wants_read() {
                let n = std::task::ready!(self.poll_read_tls_rx(cx))?;
                if n == 0 {
                    return Poll::Ready(Err(ServerTlsError::HandshakeEof));
                }
                continue;
            }
            return Poll::Ready(Ok(()));
        }
    }
}

fn tls_to_io_err(err: ServerTlsError) -> io::Error {
    match err {
        ServerTlsError::HandshakeEof => io::Error::new(io::ErrorKind::UnexpectedEof, err),
        ServerTlsError::HandshakeRejected(_) => io::Error::new(io::ErrorKind::InvalidData, err),
        other => io::Error::other(other),
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for RustlsServerStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let _ = self.poll_flush_tls_tx(cx)?;
            let unfilled = buf.initialize_unfilled();
            match self.conn.reader().read(unfilled) {
                Ok(n) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if self.eof {
                        return Poll::Ready(Ok(()));
                    }
                    let n = std::task::ready!(self.poll_read_tls_rx(cx)).map_err(tls_to_io_err)?;
                    if n == 0 {
                        return Poll::Ready(Ok(()));
                    }
                }
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }
}

impl<S: AsyncWrite + AsyncRead + Unpin> AsyncWrite for RustlsServerStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.tls_tx_pos < self.tls_tx_buf.len() {
            std::task::ready!(self.poll_flush_tls_tx(cx))?;
        }
        let n = self.conn.writer().write(buf)?;
        let _ = self.poll_flush_tls_tx(cx)?;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush_tls_tx(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.conn.send_close_notify();
        std::task::ready!(self.poll_flush_tls_tx(cx))?;
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

pub fn sha256_lower_hex(bytes: &[u8]) -> String {
    let digest = utils::crypto::hash::sha256_hash(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncWriteExt, duplex},
        net::{TcpListener, TcpStream},
    };

    fn write_test_cert(
        dir: &Path,
        not_before_offset: time::Duration,
        not_after_offset: time::Duration,
    ) -> (PathBuf, PathBuf, String) {
        let key = PureRustP256Key::generate();
        let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        params.serial_number = Some(vec![0x01, 0x02, 0x03, 0x04].into());
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now + not_before_offset;
        params.not_after = now + not_after_offset;
        let cert = params.self_signed(&key).unwrap();
        let cert_pem = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, cert.der())
        );
        let key_doc = key.signing_key.to_pkcs8_der().unwrap();
        let key_pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                key_doc.as_bytes()
            )
        );
        std::fs::create_dir_all(dir).unwrap();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        std::fs::write(&cert_path, cert_pem).unwrap();
        std::fs::write(&key_path, &key_pem).unwrap();
        let key_marker = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            key_doc.as_bytes(),
        );
        (cert_path, key_path, key_marker)
    }

    #[tokio::test]
    async fn validates_pair_alpn_timeout_mismatch_and_validity_without_leaking_keys() {
        let dir = std::env::temp_dir().join(format!("yams-tls-test-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();

        assert!(matches!(
            CertificateSource::try_from((Some(dir.join("a.pem")), None)),
            Err(InvalidCertificatePair)
        ));
        assert!(matches!(
            CertificateSource::try_from((Some(PathBuf::new()), Some(dir.join("b.pem")))),
            Err(InvalidCertificatePair)
        ));

        let err = ServerTlsConfig::new(CertificateSource::Ephemeral)
            .with_alpn(vec![Vec::new()])
            .prepare()
            .await
            .unwrap_err();
        assert_eq!(err.diagnostic().unwrap().code(), "tls.invalid_alpn");

        let err = ServerTlsConfig::new(CertificateSource::Ephemeral)
            .with_handshake_timeout(Duration::ZERO)
            .prepare()
            .await
            .unwrap_err();
        assert_eq!(
            err.diagnostic().unwrap().code(),
            "tls.invalid_handshake_timeout"
        );

        let (expired_c, expired_k, _) = write_test_cert(
            &dir.join("expired_unused"),
            -time::Duration::days(10),
            -time::Duration::days(1),
        );
        let _ = (expired_c, expired_k);
        // Put certs directly in unique subdirs.
        let exp_dir = dir.join("exp");
        std::fs::create_dir_all(&exp_dir).unwrap();
        let (ec, ek, key_marker) = write_test_cert(
            &exp_dir,
            -time::Duration::days(10),
            -time::Duration::days(1),
        );
        let err = ServerTlsConfig::new(CertificateSource::Pem(PemFiles { cert: ec, key: ek }))
            .prepare()
            .await
            .unwrap_err();
        assert_eq!(err.diagnostic().unwrap().code(), "tls.certificate_expired");
        assert!(!format!("{err} {err:?}").contains(&key_marker));

        let future_dir = dir.join("future");
        std::fs::create_dir_all(&future_dir).unwrap();
        let (fc, fk, _) = write_test_cert(
            &future_dir,
            time::Duration::days(1),
            time::Duration::days(10),
        );
        let err = ServerTlsConfig::new(CertificateSource::Pem(PemFiles { cert: fc, key: fk }))
            .prepare()
            .await
            .unwrap_err();
        assert_eq!(
            err.diagnostic().unwrap().code(),
            "tls.certificate_not_yet_valid"
        );

        let a_dir = dir.join("a");
        let b_dir = dir.join("b");
        std::fs::create_dir_all(&a_dir).unwrap();
        std::fs::create_dir_all(&b_dir).unwrap();
        let (ac, ak, _) =
            write_test_cert(&a_dir, -time::Duration::hours(1), time::Duration::days(2));
        let (_bc, bk, b_marker) =
            write_test_cert(&b_dir, -time::Duration::hours(1), time::Duration::days(2));
        let err = ServerTlsConfig::new(CertificateSource::Pem(PemFiles {
            cert: ac.clone(),
            key: bk,
        }))
        .prepare()
        .await
        .unwrap_err();
        assert_eq!(err.diagnostic().unwrap().code(), "tls.key_mismatch");
        assert!(!format!("{err} {err:?}").contains(&b_marker));

        // Hot reload: valid swap updates fingerprint; invalid reload preserves previous cert.
        let acceptor = ServerTlsConfig::new(CertificateSource::Pem(PemFiles {
            cert: ac.clone(),
            key: ak.clone(),
        }))
        .prepare()
        .await
        .unwrap();
        let first_fp = acceptor.resolver().leaf_sha256_hex();
        std::fs::write(&ac, b"corrupt pem").unwrap();
        assert_eq!(
            acceptor
                .resolver()
                .reload_pem()
                .await
                .unwrap_err()
                .diagnostic()
                .unwrap()
                .code(),
            "tls.empty_chain"
        );
        assert_eq!(acceptor.resolver().leaf_sha256_hex(), first_fp);

        let (nc, nk, _) =
            write_test_cert(&b_dir, -time::Duration::hours(1), time::Duration::days(2));
        std::fs::copy(&nc, &ac).unwrap();
        std::fs::copy(&nk, &ak).unwrap();
        acceptor.resolver().reload_pem().await.unwrap();
        assert_ne!(acceptor.resolver().leaf_sha256_hex(), first_fp);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handshake_eof_timeout_and_rejected_produce_distinct_codes() {
        let acceptor = ServerTlsConfig::new(CertificateSource::Ephemeral)
            .with_handshake_timeout(Duration::from_millis(80))
            .prepare()
            .await
            .unwrap();
        let stop = CancellationToken::new();

        // EOF during handshake
        let (server_io, client_io) = duplex(1024);
        drop(client_io);
        let err = acceptor
            .accept(server_io, &stop)
            .await
            .err()
            .expect("expected EOF during handshake");
        assert_eq!(err.diagnostic().unwrap().code(), "tls.handshake_eof");

        // Timeout during silent handshake
        let (server_io, _client_io) = duplex(1024);
        let err = acceptor
            .accept(server_io, &stop)
            .await
            .err()
            .expect("expected handshake timeout");
        assert_eq!(err.diagnostic().unwrap().code(), "tls.handshake_timeout");

        // Non-TLS garbage rejected
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut s = TcpStream::connect(addr).await.unwrap();
            let _ = s.write_all(b"GET / HTTP/1.1\r\n\r\n").await;
        });
        let (tcp, _) = listener.accept().await.unwrap();
        let err = acceptor
            .accept(tcp, &stop)
            .await
            .err()
            .expect("expected TLS rejection");
        assert_eq!(err.diagnostic().unwrap().code(), "tls.handshake_rejected");
        client.await.unwrap();
    }
}
