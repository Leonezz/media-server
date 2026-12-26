//! Shared client QUIC / TLS 1.3 configuration builders supporting root CA stores,
//! W3C WebTransport `serverCertificateHashes` SHA-256 leaf fingerprint pinning, and
//! development skip-verification mode.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use moq_quinn_proto::{ClientConfig as QuinnClientConfig, TransportConfig, VarInt};
use rustls::{
    ClientConfig as RustlsClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore,
    SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::CryptoProvider,
    pki_types::{CertificateDer, ServerName, UnixTime},
};

use yams_diagnostics::{ResultExt, frame, reason};

use moq_formats::primitives::{ALPN_H3, ALPN_MOQT};

use crate::errors::{MoqProtoError, MoqProtoResult};

/// Server certificate verification policy for outbound QUIC / WebTransport connections.
#[derive(Debug, Clone)]
pub enum MoqCertVerification {
    /// Standard X.509 chain verification against the supplied [`RootCertStore`].
    RootStore(Arc<RootCertStore>),
    /// Pin the server leaf certificate's SHA-256 digest against one or more lowercase/uppercase
    /// 64-character hex digests (matching W3C WebTransport `serverCertificateHashes` and
    /// YAMS `/rest/v1/server-info` `moq.cert_sha256_hashes`).
    PinnedSha256Hex(Vec<String>),
    /// Development-only mode that accepts self-signed certificates while still verifying TLS 1.3 handshake signatures.
    SkipVerification,
}

#[derive(Debug)]
pub struct CertSha256PinVerifier {
    normalized_hashes: Vec<String>,
    provider: Arc<CryptoProvider>,
}

impl CertSha256PinVerifier {
    pub fn new(expected_hashes: Vec<String>, provider: Arc<CryptoProvider>) -> Self {
        let normalized_hashes = expected_hashes
            .into_iter()
            .map(|h| normalize_hex_digest(&h))
            .filter(|h| !h.is_empty())
            .collect();
        Self {
            normalized_hashes,
            provider,
        }
    }
}

impl ServerCertVerifier for CertSha256PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let digest = utils::crypto::hash::sha256_hash(end_entity.as_ref());
        let actual: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        if self.normalized_hashes.iter().any(|h| h == &actual) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General(format!(
                "server certificate SHA-256 '{actual}' did not match any pinned digest"
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct InsecureSkipVerifier {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for InsecureSkipVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn normalize_hex_digest(input: &str) -> String {
    input
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Build a `moq_quinn_proto::ClientConfig` tuned for low-latency live MOQT Subgroup & Datagram transport.
#[allow(deprecated)]
pub fn build_quic_client_config(
    alpns: &[Vec<u8>],
    verification: MoqCertVerification,
    idle_timeout: Duration,
    keep_alive: Option<Duration>,
) -> MoqProtoResult<QuinnClientConfig> {
    // The caller has already chosen the underlay. Never offer a fallback that
    // can silently change how the endpoint URI or version is negotiated.
    if !matches!(alpns, [alpn] if alpn == ALPN_MOQT || alpn == ALPN_H3) {
        return Err(MoqProtoError::Protocol("expected one supported MoQ ALPN"));
    }
    let idle = idle_timeout
        .try_into()
        .map_err(|_| MoqProtoError::TimeoutOverflow("idle"))?;
    if let Some(interval) = keep_alive {
        Instant::now()
            .checked_add(interval)
            .ok_or(MoqProtoError::TimeoutOverflow("keep-alive"))?;
    }

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = RustlsClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .ctx(MoqProtoError::Tls, |_| {
            frame!("moq.tls.configure").with_reason(reason!("moq.tls_config"))
        })?;

    let mut tls_cfg = match verification {
        MoqCertVerification::RootStore(roots) => {
            builder.with_root_certificates(roots).with_no_client_auth()
        }
        MoqCertVerification::PinnedSha256Hex(hashes) => {
            if hashes.is_empty() {
                return Err(MoqProtoError::EmptyPins);
            }
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(CertSha256PinVerifier::new(
                    hashes, provider,
                )))
                .with_no_client_auth()
        }
        MoqCertVerification::SkipVerification => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(InsecureSkipVerifier { provider }))
            .with_no_client_auth(),
    };

    tls_cfg.alpn_protocols = alpns.to_vec();

    let quic_crypto =
        moq_quinn_proto::crypto::rustls::QuicClientConfig::try_from(Arc::new(tls_cfg))
            .ctx(MoqProtoError::QuicConfig, |_| {
                frame!("moq.quic.configure").with_reason(reason!("moq.quic_config"))
            })?;

    let mut client_cfg = QuinnClientConfig::new(Arc::new(quic_crypto));
    let mut transport = TransportConfig::default();
    transport.max_concurrent_bidi_streams(VarInt::from_u32(256));
    transport.max_concurrent_uni_streams(VarInt::from_u32(1024));
    transport.send_window(16 * 1024 * 1024);
    transport.receive_window(VarInt::from_u32(8 * 1024 * 1024));
    transport.stream_receive_window(VarInt::from_u32(4 * 1024 * 1024));
    transport.datagram_receive_buffer_size(Some(1_048_576));
    transport.datagram_send_buffer_size(1_048_576);
    transport.max_idle_timeout(Some(idle));
    transport.keep_alive_interval(keep_alive);
    client_cfg.transport_config(Arc::new(transport));

    Ok(client_cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quic_config_requires_exactly_the_selected_underlay_alpn() {
        let config = |alpns: &[Vec<u8>]| {
            build_quic_client_config(
                alpns,
                MoqCertVerification::RootStore(Arc::new(RootCertStore::empty())),
                Duration::from_secs(5),
                None,
            )
        };
        for alpn in [b"moqt-23".as_slice(), b"h3"] {
            assert!(config(&[alpn.to_vec()]).is_ok());
        }
        for alpns in [
            vec![],
            vec![vec![]],
            vec![b"moqt".to_vec()],
            vec![b"moqt-22".to_vec()],
            vec![b"moqt-23".to_vec(), b"h3".to_vec()],
            vec![b"moqt-23".to_vec(), b"moqt".to_vec()],
        ] {
            assert!(matches!(config(&alpns), Err(MoqProtoError::Protocol(_))));
        }
    }
}
