//! Pure-Rust ECDSA P-256 short-lived certificate generator (`<= 14 days` per W3C WebTransport
//! `serverCertificateHashes` spec) and lock-free hot-reloading `ResolvesServerCert` manager.

use std::{
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
    sync::Arc,
    time::Duration,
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
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};

use crate::{
    config::MoqServerConfig,
    errors::{MoqServerError, MoqServerResult},
};

/// W3C WebTransport `serverCertificateHashes` mandates leaf validity `<= 14 days`.
const EPHEMERAL_CERT_VALIDITY_DAYS: i64 = 13;
/// Rotate ephemeral self-signed certificate every 7 days cleanly before expiry.
pub const EPHEMERAL_CERT_ROTATION_INTERVAL: Duration = Duration::from_secs(7 * 24 * 3600);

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
            .map_err(|e| MoqServerError::Tls(format!("pkcs8 encode failed: {e}")))?;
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
    cert_der: Vec<u8>,
    /// Lowercase hex-encoded raw SHA-256 digest of `cert_der` (64 hex chars) for WebTransport `serverCertificateHashes`.
    sha256_hex: String,
}

/// Lock-free read handle shared with `HttpServer` (`/rest/v1/server-info`) so browsers always
/// fetch the active WebTransport `serverCertificateHashes` digest.
#[derive(Debug, Clone)]
pub struct MoqCertHashesHandle {
    inner: Option<Arc<ArcSwap<ActiveCertBundle>>>,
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
            Some(swap) => vec![swap.load().sha256_hex.clone()],
            None => Vec::new(),
        }
    }

    pub fn current_cert_der(&self) -> Option<Vec<u8>> {
        self.inner.as_ref().map(|s| s.load().cert_der.clone())
    }
}

#[derive(Debug)]
pub struct DynamicMoqCertResolver {
    active: Arc<ArcSwap<ActiveCertBundle>>,
    is_ephemeral: bool,
    provider: Arc<CryptoProvider>,
}

impl DynamicMoqCertResolver {
    pub fn generate_ephemeral(provider: Arc<CryptoProvider>) -> MoqServerResult<Arc<Self>> {
        let bundle = build_ephemeral_bundle(&provider)?;
        Ok(Arc::new(Self {
            active: Arc::new(ArcSwap::from_pointee(bundle)),
            is_ephemeral: true,
            provider,
        }))
    }

    pub fn from_pem_files(
        cert_path: &Path,
        key_path: &Path,
        provider: Arc<CryptoProvider>,
    ) -> MoqServerResult<Arc<Self>> {
        let cert_pem = fs::read_to_string(cert_path).map_err(|e| {
            MoqServerError::Tls(format!("failed to read cert_path {:?}: {e}", cert_path))
        })?;
        let key_pem = fs::read_to_string(key_path).map_err(|e| {
            MoqServerError::Tls(format!("failed to read key_path {:?}: {e}", key_path))
        })?;

        let certs = parse_pem_blocks(&cert_pem, "CERTIFICATE")
            .into_iter()
            .map(CertificateDer::from)
            .collect::<Vec<_>>();
        if certs.is_empty() {
            return Err(MoqServerError::Tls(
                "no PEM CERTIFICATE block found".to_owned(),
            ));
        }

        let key_der = parse_pem_blocks(&key_pem, "PRIVATE KEY")
            .into_iter()
            .next()
            .ok_or_else(|| {
                MoqServerError::Tls("no PKCS#8 PRIVATE KEY block found in key_path".to_owned())
            })?;

        let leaf_der = certs[0].as_ref().to_vec();
        let sha256_hex = sha256_lower_hex(&leaf_der);
        let signing_key = provider
            .key_provider
            .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)))
            .map_err(|e| MoqServerError::Tls(format!("load private key failed: {e}")))?;

        let certified_key = Arc::new(CertifiedKey::new(certs, signing_key));
        Ok(Arc::new(Self {
            active: Arc::new(ArcSwap::from_pointee(ActiveCertBundle {
                certified_key,
                cert_der: leaf_der,
                sha256_hex,
            })),
            is_ephemeral: false,
            provider,
        }))
    }

    pub fn hashes_handle(&self) -> MoqCertHashesHandle {
        if self.is_ephemeral {
            MoqCertHashesHandle {
                inner: Some(self.active.clone()),
            }
        } else {
            MoqCertHashesHandle::empty()
        }
    }

    pub fn is_ephemeral(&self) -> bool {
        self.is_ephemeral
    }

    pub fn rotate_ephemeral(&self) -> MoqServerResult<String> {
        if !self.is_ephemeral {
            return Ok(self.active.load().sha256_hex.clone());
        }
        let next = build_ephemeral_bundle(&self.provider)?;
        let hex = next.sha256_hex.clone();
        self.active.store(Arc::new(next));
        Ok(hex)
    }
}

impl ResolvesServerCert for DynamicMoqCertResolver {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.active.load().certified_key.clone())
    }
}

fn build_ephemeral_bundle(provider: &CryptoProvider) -> MoqServerResult<ActiveCertBundle> {
    let key = PureRustP256Key::generate();
    let mut params = CertificateParams::new(vec!["localhost".to_owned()])
        .map_err(|e| MoqServerError::Tls(format!("rcgen params failed: {e}")))?;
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

    let cert = params
        .self_signed(&key)
        .map_err(|e| MoqServerError::Tls(format!("self_signed cert failed: {e}")))?;
    let cert_der = cert.der().to_vec();
    let key_der = key.private_key_pkcs8_der()?;
    let sha256_hex = sha256_lower_hex(&cert_der);

    let signing_key = provider
        .key_provider
        .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)))
        .map_err(|e| MoqServerError::Tls(format!("rustls load_private_key failed: {e}")))?;

    let certified_key = Arc::new(CertifiedKey::new(
        vec![CertificateDer::from(cert_der.clone())],
        signing_key,
    ));

    Ok(ActiveCertBundle {
        certified_key,
        cert_der,
        sha256_hex,
    })
}

#[allow(deprecated)]
pub fn build_quic_server_config(
    cfg: &MoqServerConfig,
) -> MoqServerResult<(quinn_proto::ServerConfig, Arc<DynamicMoqCertResolver>)> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let resolver = if let (Some(cert_p), Some(key_p)) = (&cfg.cert_path, &cfg.key_path) {
        DynamicMoqCertResolver::from_pem_files(cert_p, key_p, provider.clone())?
    } else {
        DynamicMoqCertResolver::generate_ephemeral(provider.clone())?
    };

    let mut tls_cfg = RustlsServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| MoqServerError::Tls(format!("TLS 1.3 protocol config failed: {e}")))?
        .with_no_client_auth()
        .with_cert_resolver(resolver.clone());

    tls_cfg.max_early_data_size = u32::MAX;
    tls_cfg.alpn_protocols = vec![
        ALPN_H3.to_vec(),
        ALPN_MOQT.to_vec(),
        ALPN_MOQT_DRAFT23.to_vec(),
    ];

    let quic_crypto = quinn_proto::crypto::rustls::QuicServerConfig::try_from(Arc::new(tls_cfg))
        .map_err(|e| MoqServerError::QuicConfig(format!("QuicServerConfig failed: {e}")))?;

    let mut server_cfg = quinn_proto::ServerConfig::with_crypto(Arc::new(quic_crypto));
    let mut transport = TransportConfig::default();
    transport.max_concurrent_bidi_streams(VarInt::from_u32(256));
    transport.max_concurrent_uni_streams(VarInt::from_u32(1024));
    transport.send_window(16 * 1024 * 1024);
    transport.receive_window(VarInt::from_u32(8 * 1024 * 1024));
    transport.stream_receive_window(VarInt::from_u32(4 * 1024 * 1024));
    transport.datagram_receive_buffer_size(Some(1_048_576));
    transport.datagram_send_buffer_size(1_048_576);
    if let Ok(idle) = Duration::from_millis(cfg.idle_timeout_ms).try_into() {
        transport.max_idle_timeout(Some(idle));
    }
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

fn parse_pem_blocks(pem: &str, label_suffix: &str) -> Vec<Vec<u8>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let mut out = Vec::new();
    let mut in_block = false;
    let mut b64 = String::new();
    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("-----BEGIN ") && trimmed.ends_with(&format!("{label_suffix}-----"))
        {
            in_block = true;
            b64.clear();
        } else if trimmed.starts_with("-----END ")
            && trimmed.ends_with(&format!("{label_suffix}-----"))
        {
            in_block = false;
            if let Ok(der) = STANDARD.decode(&b64) {
                out.push(der);
            }
        } else if in_block {
            b64.push_str(trimmed);
        }
    }
    out
}
