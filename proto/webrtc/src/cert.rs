//! Pure-Rust self-signed ECDSA P-256 certificate generator and SHA-256 fingerprint calculator.

use dimpl::DtlsCertificate;
use p256::{
    ecdsa::{Signature, SigningKey as P256SigningKey, signature::Signer},
    pkcs8::EncodePrivateKey,
};
use rand::RngCore;
use rcgen::{
    CertificateParams, DistinguishedName, DnType, IsCa, PKCS_ECDSA_P256_SHA256, PublicKeyData,
    SignatureAlgorithm, SigningKey,
};

use crate::errors::{WebRtcProtoError, WebRtcProtoResult};

/// Pure-Rust ECDSA P-256 signing key adapter for `rcgen` (zero C / ring / aws-lc-rs deps).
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

    fn private_key_pkcs8_der(&self) -> WebRtcProtoResult<Vec<u8>> {
        let doc = self
            .signing_key
            .to_pkcs8_der()
            .map_err(|e| WebRtcProtoError::Cert(format!("pkcs8 encode failed: {e}")))?;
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

/// WebRTC DTLS certificate bundle + pre-formatted SHA-256 SDP fingerprint.
#[derive(Debug, Clone)]
pub struct WebRtcCertificate {
    pub dtls_cert: DtlsCertificate,
    pub sha256_fingerprint: String,
}

/// Backward-compatible alias used by `webrtc-server`.
pub type ServerCertificate = WebRtcCertificate;

impl WebRtcCertificate {
    pub fn generate() -> WebRtcProtoResult<Self> {
        let key = PureRustP256Key::generate();

        let mut params = CertificateParams::new(Vec::<String>::new())
            .map_err(|e| WebRtcProtoError::Cert(format!("cert params failed: {e}")))?;
        let mut dn = DistinguishedName::new();
        dn.push(DnType::OrganizationName, "YAMS WebRTC");
        dn.push(DnType::CommonName, "yams-webrtc");
        params.distinguished_name = dn;
        params.is_ca = IsCa::NoCa;

        let now = time::OffsetDateTime::now_utc();
        params.not_before = now - time::Duration::days(1);
        params.not_after = now + time::Duration::days(365);

        let mut serial = [0u8; 16];
        rand::rng().fill_bytes(&mut serial);
        serial[0] &= 0x7F; // ensure positive ASN.1 INTEGER
        params.serial_number = Some(serial.to_vec().into());

        let cert = params
            .self_signed(&key)
            .map_err(|e| WebRtcProtoError::Cert(format!("self_signed failed: {e}")))?;

        let cert_der = cert.der().to_vec();
        let key_der = key.private_key_pkcs8_der()?;
        let sha256_fingerprint = format_sha256_fingerprint(&cert_der);

        Ok(Self {
            dtls_cert: DtlsCertificate {
                certificate: cert_der,
                private_key: key_der,
            },
            sha256_fingerprint,
        })
    }
}

/// Format raw DER certificate as RFC 8122 uppercase colon-separated SHA-256 hex fingerprint.
pub fn format_sha256_fingerprint(cert_der: &[u8]) -> String {
    let digest = utils::crypto::hash::sha256_hash(cert_der);
    digest
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_self_signed_cert_and_fingerprint() {
        let cert = WebRtcCertificate::generate().unwrap();
        assert!(!cert.dtls_cert.certificate.is_empty());
        assert!(!cert.dtls_cert.private_key.is_empty());
        assert_eq!(cert.sha256_fingerprint.len(), 95);
        assert_eq!(cert.sha256_fingerprint.split(':').count(), 32);
    }
}
