//! Pure-Rust ECDSA P-256 short-lived certificate generator (`<= 14 days` per W3C WebTransport
//! `serverCertificateHashes` spec) and lock-free hot-reloading `ResolvesServerCert` manager.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use arc_swap::ArcSwap;
use moq_formats::primitives::{ALPN_H3, ALPN_MOQT, ALPN_MOQT_DRAFT23};
use p256::{
    ecdsa::{Signature, SigningKey as P256SigningKey, signature::Signer},
    pkcs8::EncodePrivateKey,
};
use quinn_proto::{TransportConfig, VarInt};
use rand::RngCore;
use rcgen::{
    CertificateParams, DistinguishedName, DnType, IsCa, PKCS_ECDSA_P256_SHA256, PublicKeyData,
    SanType, SignatureAlgorithm, SigningKey,
};
use rustls::{
    ServerConfig as RustlsServerConfig,
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, pem::PemObject},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use x509_cert::{Certificate, der::Decode};
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure, reason};

use crate::{
    config::{CertificateSource, MoqServerConfig},
    errors::{CertificateIssue, MoqServerError, MoqServerResult},
};

/// W3C WebTransport `serverCertificateHashes` mandates leaf validity `<= 14 days`.
const EPHEMERAL_CERT_VALIDITY_DAYS: i64 = 13;
const ROTATE_BEFORE_EXPIRY: Duration = Duration::from_secs(6 * 24 * 3600);
const HASH_PROPAGATION: Duration = Duration::from_secs(300);
const MAX_RECHECK: Duration = Duration::from_secs(3600);
const MAX_PEM_BYTES: u64 = 1024 * 1024;

async fn read_pem(path: &Path, role: &'static str) -> MoqServerResult<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let file = tokio::fs::File::open(path)
        .await
        .ctx(MoqServerError::Tls, |e| {
            frame!("moq.pem.open", role).with_reason(e.diagnostic())
        })?;
    let mut bytes = Vec::new();
    file.take(MAX_PEM_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .ctx(MoqServerError::Tls, |e| {
            frame!("moq.pem.read", role).with_reason(e.diagnostic())
        })?;
    if bytes.len() as u64 > MAX_PEM_BYTES {
        return Err(CertificateIssue::Oversized {
            role,
            limit: MAX_PEM_BYTES,
        }
        .into());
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
                let verifying_key = signing_key.verifying_key();
                let public_key_sec1 = verifying_key.to_sec1_point(false).as_bytes().to_vec();
                return Self {
                    signing_key,
                    public_key_sec1,
                };
            }
        }
    }

    fn private_key_pkcs8_der(&self) -> MoqServerResult<Vec<u8>> {
        let doc = self
            .signing_key
            .to_pkcs8_der()
            .ctx(MoqServerError::Tls, |_| {
                frame!("moq.tls").with_reason(reason!("moq.key_encode"))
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

#[derive(Debug)]
struct ActiveCertBundle {
    certified_key: Arc<CertifiedKey>,
    valid_from: SystemTime,
    expires: SystemTime,
    /// Lowercase hex-encoded raw SHA-256 digest of `cert_der` (64 hex chars) for WebTransport `serverCertificateHashes`.
    sha256_hex: String,
}

/// Lock-free read handle shared with `HttpServer` (`/rest/v1/server-info`) so browsers always
/// fetch the active WebTransport `serverCertificateHashes` digest.
#[derive(Debug, Clone)]
pub struct MoqCertHashesHandle {
    inner: Option<Arc<ArcSwap<Vec<String>>>>,
}

impl Default for MoqCertHashesHandle {
    fn default() -> Self {
        Self::empty()
    }
}

impl MoqCertHashesHandle {
    pub const fn empty() -> Self {
        Self { inner: None }
    }

    pub fn current_sha256_hashes(&self) -> Vec<String> {
        match &self.inner {
            Some(swap) => swap.load().as_ref().clone(),
            None => Vec::new(),
        }
    }
}

impl ActiveCertBundle {
    fn checked(key: Arc<CertifiedKey>, der: &[u8], sha256_hex: String) -> MoqServerResult<Self> {
        key.keys_match().ctx(MoqServerError::Tls, |_| {
            frame!("moq.tls").with_reason(reason!("moq.key_mismatch"))
        })?;
        let cert = Certificate::from_der(der).ctx(MoqServerError::Tls, |_| {
            frame!("moq.tls").with_reason(reason!("moq.invalid_x509"))
        })?;
        let validity = cert.tbs_certificate().validity();
        let bundle = Self {
            certified_key: key,
            sha256_hex,
            valid_from: UNIX_EPOCH + validity.not_before.to_unix_duration(),
            expires: UNIX_EPOCH + validity.not_after.to_unix_duration(),
        };
        bundle.remaining(SystemTime::now())?;
        Ok(bundle)
    }
    fn remaining(&self, now: SystemTime) -> MoqServerResult<Duration> {
        if now < self.valid_from {
            return Err(CertificateIssue::NotYetValid.into());
        }
        match self.expires.duration_since(now) {
            Ok(remaining) if !remaining.is_zero() => Ok(remaining),
            _ => Err(CertificateIssue::Expired.into()),
        }
    }
}

#[derive(Default)]
pub(crate) struct Rotation {
    pending: Option<ActiveCertBundle>,
    failures: u32,
}

impl Rotation {
    /// Single writer. A failed preparation cannot change the resolver or published pins.
    pub(crate) fn maintain(
        &mut self,
        resolver: &DynamicMoqCertResolver,
        now: SystemTime,
    ) -> MoqServerResult<Duration> {
        if let Some(candidate) = self.pending.take() {
            candidate.remaining(now)?;
            let current = candidate.sha256_hex.clone();
            resolver.active.store(Arc::new(candidate));
            resolver.hashes.store(Arc::new(vec![current]));
        }
        let active = resolver.active.load();
        let remaining = active.remaining(now)?;
        if !resolver.is_ephemeral {
            return Ok(remaining.min(MAX_RECHECK));
        }
        if remaining > ROTATE_BEFORE_EXPIRY {
            return Ok((remaining - ROTATE_BEFORE_EXPIRY).min(MAX_RECHECK));
        }
        match build_ephemeral_bundle(&resolver.provider) {
            Ok(next) => {
                self.failures = 0;
                resolver.hashes.store(Arc::new(vec![
                    active.sha256_hex.clone(),
                    next.sha256_hex.clone(),
                ]));
                self.pending = Some(next);
                // Leave headroom for wakeup and scheduling delays even when
                // recovery begins less than one propagation window from expiry.
                Ok(HASH_PROPAGATION.min(remaining / 2))
            }
            Err(error) => {
                self.failures = self.failures.saturating_add(1);
                let retry = Duration::from_secs(30 << self.failures.min(6)).min(remaining / 2);
                log_failure!(
                    WARN,
                    "moq.tls.rotate",
                    &error,
                    reason!("moq.tls.rotation"),
                    "MoQ certificate preparation failed",
                    retry_ms = retry.as_millis() as u64,
                    attempt = self.failures
                );
                Ok(retry)
            }
        }
    }
}

#[derive(Debug)]
pub struct DynamicMoqCertResolver {
    active: ArcSwap<ActiveCertBundle>,
    hashes: Arc<ArcSwap<Vec<String>>>,
    is_ephemeral: bool,
    provider: Arc<CryptoProvider>,
}

impl DynamicMoqCertResolver {
    pub fn generate_ephemeral(provider: Arc<CryptoProvider>) -> MoqServerResult<Arc<Self>> {
        let bundle = build_ephemeral_bundle(&provider)?;
        Ok(Arc::new(Self {
            hashes: Arc::new(ArcSwap::from_pointee(vec![bundle.sha256_hex.clone()])),
            active: ArcSwap::from_pointee(bundle),
            is_ephemeral: true,
            provider,
        }))
    }

    async fn from_pem_files(
        cert_path: &Path,
        key_path: &Path,
        provider: Arc<CryptoProvider>,
    ) -> MoqServerResult<Arc<Self>> {
        let (cert_pem, key_pem) = tokio::try_join!(
            read_pem(cert_path, "certificate"),
            read_pem(key_path, "private_key")
        )?;

        let certs = CertificateDer::pem_slice_iter(&cert_pem)
            .collect::<Result<Vec<_>, _>>()
            .ctx(MoqServerError::Tls, |_| {
                frame!("moq.tls").with_reason(reason!("moq.invalid_chain"))
            })?;
        let leaf_der = certs
            .first()
            .ok_or(CertificateIssue::EmptyChain)?
            .as_ref()
            .to_vec();
        let key_der = PrivatePkcs8KeyDer::from_pem_slice(&key_pem)
            .ctx(MoqServerError::Tls, |_| {
                frame!("moq.tls").with_reason(reason!("moq.invalid_key_pem"))
            })?;
        let signing_key = provider
            .key_provider
            .load_private_key(PrivateKeyDer::Pkcs8(key_der))
            .ctx(MoqServerError::Tls, |_| {
                frame!("moq.tls").with_reason(reason!("moq.invalid_key"))
            })?;
        let sha256_hex = sha256_lower_hex(&leaf_der);
        let certified_key = Arc::new(CertifiedKey::new(certs, signing_key));
        let bundle = ActiveCertBundle::checked(certified_key, &leaf_der, sha256_hex)?;
        Ok(Arc::new(Self {
            active: ArcSwap::from_pointee(bundle),
            hashes: Arc::new(ArcSwap::from_pointee(Vec::new())),
            is_ephemeral: false,
            provider,
        }))
    }

    pub fn hashes_handle(&self) -> MoqCertHashesHandle {
        if self.is_ephemeral {
            MoqCertHashesHandle {
                inner: Some(self.hashes.clone()),
            }
        } else {
            MoqCertHashesHandle::empty()
        }
    }

    pub fn is_ephemeral(&self) -> bool {
        self.is_ephemeral
    }
}

impl ResolvesServerCert for DynamicMoqCertResolver {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let active = self.active.load();
        active.remaining(SystemTime::now()).ok()?;
        Some(active.certified_key.clone())
    }
}

fn build_ephemeral_bundle(provider: &CryptoProvider) -> MoqServerResult<ActiveCertBundle> {
    let key = PureRustP256Key::generate();
    let mut params = CertificateParams::new(vec!["localhost".to_owned()])
        .ctx(MoqServerError::Tls, |_| {
            frame!("moq.tls").with_reason(reason!("moq.certificate_params"))
        })?;
    params
        .subject_alt_names
        .push(SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    params
        .subject_alt_names
        .push(SanType::IpAddress(IpAddr::V6(Ipv6Addr::LOCALHOST)));

    let mut dn = DistinguishedName::new();
    dn.push(DnType::OrganizationName, "YAMS Media over QUIC");
    dn.push(DnType::CommonName, "localhost");
    params.distinguished_name = dn;
    params.is_ca = IsCa::NoCa;

    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::minutes(10);
    params.not_after = now + time::Duration::days(EPHEMERAL_CERT_VALIDITY_DAYS);

    let mut serial = [0u8; 16];
    rand::rng().fill_bytes(&mut serial);
    serial[0] &= 0x7F;
    params.serial_number = Some(serial.to_vec().into());

    let cert = params.self_signed(&key).ctx(MoqServerError::Tls, |_| {
        frame!("moq.tls").with_reason(reason!("moq.certificate_generation"))
    })?;
    let cert_der = cert.der().to_vec();
    let key_der = key.private_key_pkcs8_der()?;
    let sha256_hex = sha256_lower_hex(&cert_der);

    let signing_key = provider
        .key_provider
        .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)))
        .ctx(MoqServerError::Tls, |_| {
            frame!("moq.tls").with_reason(reason!("moq.key_load"))
        })?;

    let certified_key = Arc::new(CertifiedKey::new(
        vec![CertificateDer::from(cert_der.clone())],
        signing_key,
    ));

    ActiveCertBundle::checked(certified_key, &cert_der, sha256_hex)
}

#[allow(deprecated)]
pub async fn build_quic_server_config(
    cfg: &MoqServerConfig,
) -> MoqServerResult<(quinn_proto::ServerConfig, Arc<DynamicMoqCertResolver>)> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let resolver = match &cfg.certificate {
        CertificateSource::Pem(paths) => {
            DynamicMoqCertResolver::from_pem_files(&paths.cert, &paths.key, provider.clone())
                .await?
        }
        CertificateSource::Ephemeral => {
            DynamicMoqCertResolver::generate_ephemeral(provider.clone())?
        }
    };

    let mut tls_cfg = RustlsServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .ctx(MoqServerError::Tls, |_| {
            frame!("moq.tls").with_reason(reason!("moq.tls_config"))
        })?
        .with_no_client_auth()
        .with_cert_resolver(resolver.clone());

    tls_cfg.max_early_data_size = u32::MAX;
    tls_cfg.alpn_protocols = vec![
        ALPN_H3.to_vec(),
        ALPN_MOQT.to_vec(),
        ALPN_MOQT_DRAFT23.to_vec(),
    ];

    let quic_crypto = quinn_proto::crypto::rustls::QuicServerConfig::try_from(Arc::new(tls_cfg))
        .ctx(MoqServerError::QuicConfig, |_| {
            frame!("moq.quic.configure").with_reason(reason!("moq.quic_config"))
        })?;

    let mut server_cfg = quinn_proto::ServerConfig::with_crypto(Arc::new(quic_crypto));
    let mut transport = TransportConfig::default();
    transport.max_concurrent_bidi_streams(VarInt::from_u32(256));
    transport.max_concurrent_uni_streams(VarInt::from_u32(1024));
    transport.send_window(16 * 1024 * 1024);
    transport.receive_window(VarInt::from_u32(8 * 1024 * 1024));
    transport.stream_receive_window(VarInt::from_u32(4 * 1024 * 1024));
    transport.datagram_receive_buffer_size(Some(1_048_576));
    transport.datagram_send_buffer_size(1_048_576);
    transport.max_idle_timeout(Some(cfg.idle_timeout));
    transport.keep_alive_interval(Some(Duration::from_secs(10)));
    server_cfg.transport = Arc::new(transport);

    Ok((server_cfg, resolver))
}

fn sha256_lower_hex(bytes: &[u8]) -> String {
    let digest = utils::crypto::hash::sha256_hash(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

#[test]
#[allow(deprecated)]
fn rotation_publishes_before_switch_and_expires_closed() {
    let resolver = DynamicMoqCertResolver::generate_ephemeral(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .unwrap();
    let pins = resolver.hashes_handle();
    let original = resolver.active.load_full();
    let now = SystemTime::now();
    let expires = now + HASH_PROPAGATION + Duration::from_secs(1);
    resolver.active.store(Arc::new(ActiveCertBundle {
        certified_key: original.certified_key.clone(),
        valid_from: original.valid_from,
        expires,
        sha256_hex: original.sha256_hex.clone(),
    }));
    let mut rotation = Rotation::default();
    let delay = rotation.maintain(&resolver, now).unwrap();
    assert_eq!(delay, (HASH_PROPAGATION + Duration::from_secs(1)) / 2);
    assert!(now + delay < expires);
    let both = pins.current_sha256_hashes();
    assert_eq!(both.len(), 2);
    assert_ne!(both[0], both[1]);
    let serving = resolver.active.load_full();
    assert_eq!(serving.sha256_hex, both[0]);
    for (now, code) in [
        (expires, "moq.certificate_expired"),
        (
            serving.valid_from - Duration::from_secs(1),
            "moq.certificate_not_yet_valid",
        ),
    ] {
        let error = serving.remaining(now).unwrap_err();
        assert_eq!(
            yams_diagnostics::DiagnosticReport::capture(&error).code(),
            code
        );
        assert!(yams_diagnostics::find_source::<CertificateIssue>(&error).is_some());
    }
    rotation.maintain(&resolver, now + delay).unwrap();
    assert_eq!(resolver.active.load().sha256_hex, both[1]);
    assert_eq!(pins.current_sha256_hashes(), [both[1].clone()]);
}
