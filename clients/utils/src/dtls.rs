//! Pure Sans-I/O DTLS 1.2 client endpoint built on `dimpl` with `rustls` WebPKI server
//! certificate verification and zero-cost [`WireTap`] handshake reporting.

use std::{sync::Arc, time::Instant};

use dimpl::{Config, Dtls, DtlsCertificate, Output, crypto::rust_crypto};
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
    client::{WebPkiServerVerifier, danger::ServerCertVerifier},
    crypto::ring as ring_provider,
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use tokio_util::bytes::Bytes;
use yams_diagnostics::{ResultExt, frame, reason};

use crate::{
    errors::{ClientUtilsError, ClientUtilsResult},
    tap::{TapEvent, TapHandshakeEvent, WireTap},
    tls::{ClientTlsConfig, TlsCertVerification, try_system_root_store},
};

/// Output produced by one synchronous step of [`ClientDtlsEndpoint`].
#[derive(Debug, Default)]
pub struct ClientDtlsOutput {
    pub packets_to_send: Vec<Vec<u8>>,
    pub app_packets: Vec<Vec<u8>>,
    pub connected: bool,
    pub closed: bool,
    pub next_timeout: Option<Instant>,
}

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

fn generate_ephemeral_client_cert() -> ClientUtilsResult<DtlsCertificate> {
    let mut raw_sk = [0u8; 32];
    let sk = loop {
        rand::rng().fill_bytes(&mut raw_sk);
        if let Ok(k) = P256SigningKey::from_bytes(&raw_sk.into()) {
            break k;
        }
    };
    let pub_sec1 = sk.verifying_key().to_sec1_point(false).as_bytes().to_vec();
    let pkcs8_der = sk.to_pkcs8_der().ctx(ClientUtilsError::TlsInit, |_| {
        frame!("dtls.client.key_encode").with_reason(reason!("dtls.key_encode"))
    })?;
    let key = EphemeralP256 { sk, pub_sec1 };
    let mut params = CertificateParams::new(Vec::<String>::new())
        .ctx(ClientUtilsError::TlsInit, |_| {
            frame!("dtls.client.cert_params").with_reason(reason!("dtls.cert_params"))
        })?;
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&[
        1, 3, 5, 7, 9, 11, 13, 15,
    ]));
    let cert = params
        .self_signed(&key)
        .ctx(ClientUtilsError::TlsInit, |_| {
            frame!("dtls.client.cert_sign").with_reason(reason!("dtls.cert_sign"))
        })?;
    Ok(DtlsCertificate {
        certificate: cert.der().to_vec(),
        private_key: pkcs8_der.as_bytes().to_vec(),
    })
}

/// DTLS 1.2 client state machine that verifies the server X.509 certificate before releasing
/// `connected = true` or any decrypted application data.
pub struct ClientDtlsEndpoint {
    dtls: Dtls,
    server_name: ServerName<'static>,
    verifier: Option<Arc<dyn ServerCertVerifier>>,
    peer_cert_der: Option<Bytes>,
    peer_cert_verified: bool,
    connected: bool,
    closed: bool,
    tap_emitted: bool,
    next_timeout: Option<Instant>,
    poll_buf: Vec<u8>,
}

impl ClientDtlsEndpoint {
    #[allow(deprecated)]
    pub fn new(host: &str, tls_cfg: &ClientTlsConfig, now: Instant) -> ClientUtilsResult<Self> {
        let server_name = ServerName::try_from(host.to_owned()).at(ClientUtilsError::ServerName)?;
        let verifier: Option<Arc<dyn ServerCertVerifier>> = match &tls_cfg.verification {
            TlsCertVerification::InsecureSkipVerify => None,
            TlsCertVerification::SystemRoots => {
                let roots = try_system_root_store()?;
                let provider = Arc::new(ring_provider::default_provider());
                Some(
                    WebPkiServerVerifier::builder_with_provider(roots, provider)
                        .build()
                        .ctx(ClientUtilsError::TlsInit, |_| {
                            frame!("dtls.client.verifier").with_reason(reason!("dtls.verifier"))
                        })?,
                )
            }
            TlsCertVerification::RootStore(roots) => {
                let provider = Arc::new(ring_provider::default_provider());
                Some(
                    WebPkiServerVerifier::builder_with_provider(roots.clone(), provider)
                        .build()
                        .ctx(ClientUtilsError::TlsInit, |_| {
                            frame!("dtls.client.verifier").with_reason(reason!("dtls.verifier"))
                        })?,
                )
            }
        };
        let cert = generate_ephemeral_client_cert()?;
        let config = Arc::new(
            Config::builder()
                .with_crypto_provider(rust_crypto::default_provider())
                .build()
                .ctx(ClientUtilsError::TlsInit, |_| {
                    frame!("dtls.client.configure").with_reason(reason!("dtls.config"))
                })?,
        );
        let mut dtls = Dtls::new_12(config, cert, now);
        dtls.set_active(true);
        Ok(Self {
            dtls,
            server_name,
            verifier,
            peer_cert_der: None,
            peer_cert_verified: false,
            connected: false,
            closed: false,
            tap_emitted: false,
            next_timeout: Some(now),
            poll_buf: vec![0u8; 4096],
        })
    }

    pub fn is_connected(&self) -> bool {
        self.connected && self.peer_cert_verified
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn next_timeout(&self) -> Option<Instant> {
        if self.closed || self.is_connected() {
            None
        } else {
            self.next_timeout
        }
    }

    pub fn handle_packet<T: WireTap>(
        &mut self,
        now: Instant,
        packet: &[u8],
        tap: &mut T,
    ) -> ClientUtilsResult<ClientDtlsOutput> {
        self.dtls
            .handle_timeout(now)
            .ctx(ClientUtilsError::TlsHandshake, |_| {
                frame!("dtls.client.advance").with_reason(reason!("dtls.timer"))
            })?;
        self.dtls
            .handle_packet(packet)
            .ctx(ClientUtilsError::TlsHandshake, |_| {
                frame!("dtls.client.receive", bytes = packet.len())
                    .with_reason(reason!("dtls.packet"))
            })?;
        self.drain_output(now, tap)
    }

    pub fn handle_timeout<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> ClientUtilsResult<ClientDtlsOutput> {
        self.dtls
            .handle_timeout(now)
            .ctx(ClientUtilsError::TlsHandshake, |_| {
                frame!("dtls.client.advance").with_reason(reason!("dtls.timer"))
            })?;
        self.drain_output(now, tap)
    }

    pub fn send_app_data<T: WireTap>(
        &mut self,
        now: Instant,
        data: &[u8],
        tap: &mut T,
    ) -> ClientUtilsResult<Vec<Vec<u8>>> {
        if !self.is_connected() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "DTLS session not connected",
            )
            .into());
        }
        self.dtls
            .send_application_data(data)
            .ctx(ClientUtilsError::TlsHandshake, |_| {
                frame!("dtls.client.write", bytes = data.len()).with_reason(reason!("dtls.write"))
            })?;
        Ok(self.drain_output(now, tap)?.packets_to_send)
    }

    pub fn close_notify<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> ClientUtilsResult<Vec<Vec<u8>>> {
        self.dtls.close().ctx(ClientUtilsError::TlsHandshake, |_| {
            frame!("dtls.client.close").with_reason(reason!("dtls.write"))
        })?;
        self.closed = true;
        Ok(self.drain_output(now, tap)?.packets_to_send)
    }

    /// Verify the server certificate presented by `dimpl` during the DTLS handshake.
    ///
    /// Note: `dimpl` 0.9.0 surfaces only the peer's single leaf DER certificate via
    /// `Output::PeerCert(&[u8])` and does not expose intermediate CA certificates from
    /// the handshake message. Chain validation here therefore passes an empty
    /// intermediates slice to `ServerCertVerifier::verify_server_cert`, meaning DTLS
    /// peers must use certificates issued directly by a configured trust anchor until
    /// `dimpl` exposes the full peer certificate chain.
    fn verify_peer_cert(&mut self, der: &[u8]) -> ClientUtilsResult<()> {
        if let Some(verifier) = &self.verifier {
            verifier
                .verify_server_cert(
                    &CertificateDer::from(der),
                    &[],
                    &self.server_name,
                    &[],
                    UnixTime::now(),
                )
                .ctx(ClientUtilsError::TlsHandshake, |_| {
                    frame!("dtls.client.verify_cert").with_reason(reason!("dtls.verify_cert"))
                })?;
        }
        self.peer_cert_der = Some(Bytes::copy_from_slice(der));
        self.peer_cert_verified = true;
        Ok(())
    }

    fn drain_output<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> ClientUtilsResult<ClientDtlsOutput> {
        let mut out = ClientDtlsOutput::default();
        loop {
            match self.dtls.poll_output(&mut self.poll_buf) {
                Output::Packet(bytes) => out.packets_to_send.push(bytes.to_vec()),
                Output::BufferTooSmall { needed } => self.poll_buf.resize(needed, 0),
                Output::Timeout(deadline) => {
                    self.next_timeout = Some(deadline);
                    out.next_timeout = Some(deadline);
                    break;
                }
                Output::PeerCert(der) => {
                    let der_copy = der.to_vec();
                    if let Err(err) = self.verify_peer_cert(&der_copy) {
                        self.closed = true;
                        let _ = self.dtls.close();
                        return Err(err);
                    }
                }
                Output::Connected => {
                    if !self.peer_cert_verified {
                        self.closed = true;
                        let _ = self.dtls.close();
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "DTLS connected without peer certificate",
                        ))
                        .ctx(ClientUtilsError::TlsHandshake, |_| {
                            frame!("dtls.client.verify_cert")
                                .with_reason(reason!("dtls.verify_cert"))
                        });
                    }
                    self.connected = true;
                    out.connected = true;
                    if T::ENABLED && !self.tap_emitted {
                        self.tap_emitted = true;
                        let peer_certs_der = self.peer_cert_der.iter().cloned().collect::<Vec<_>>();
                        tap.on_event(
                            now,
                            TapEvent::Handshake(TapHandshakeEvent::TlsEstablished {
                                protocol_version: "DTLSv1.2",
                                cipher_suite: "DTLS12",
                                alpn: None,
                                peer_certs_der,
                            }),
                        );
                    }
                }
                Output::ApplicationData(bytes) => {
                    if !self.peer_cert_verified {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "DTLS application data received before peer verification",
                        ))
                        .ctx(ClientUtilsError::TlsHandshake, |_| {
                            frame!("dtls.client.verify_cert")
                                .with_reason(reason!("dtls.verify_cert"))
                        });
                    }
                    out.app_packets.push(bytes.to_vec());
                }
                Output::CloseNotify => {
                    self.closed = true;
                    self.next_timeout = None;
                    out.closed = true;
                    break;
                }
                _ => {}
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tap::MemoryTap;
    use rustls::RootCertStore;

    fn make_server_cert(san: &str) -> (DtlsCertificate, CertificateDer<'static>) {
        let mut raw_sk = [0u8; 32];
        let sk = loop {
            rand::rng().fill_bytes(&mut raw_sk);
            if let Ok(k) = P256SigningKey::from_bytes(&raw_sk.into()) {
                break k;
            }
        };
        let pub_sec1 = sk.verifying_key().to_sec1_point(false).as_bytes().to_vec();
        let pkcs8_der = sk.to_pkcs8_der().unwrap();
        let key = EphemeralP256 { sk, pub_sec1 };
        let mut params = CertificateParams::new(vec![san.to_owned()]).unwrap();
        params.serial_number = Some(rcgen::SerialNumber::from_slice(&[
            2, 4, 6, 8, 10, 12, 14, 16,
        ]));
        let cert = params.self_signed(&key).unwrap();
        let der = cert.der().to_vec();
        (
            DtlsCertificate {
                certificate: der.clone(),
                private_key: pkcs8_der.as_bytes().to_vec(),
            },
            CertificateDer::from(der),
        )
    }

    #[test]
    fn dtls_client_verifies_cert_emits_tap_and_exchanges_app_data() {
        let (server_cert, server_der) = make_server_cert("localhost");
        let mut roots = RootCertStore::empty();
        roots.add(server_der).unwrap();

        // Untrusted cert must fail closed before Connected / ApplicationData.
        let t0 = Instant::now();
        let server_cfg = Arc::new(
            Config::builder()
                .with_crypto_provider(rust_crypto::default_provider())
                .build()
                .unwrap(),
        );
        let mut server = Dtls::new_12(server_cfg.clone(), server_cert.clone(), t0);
        server.set_active(false);
        let mut bad_client = ClientDtlsEndpoint::new(
            "wrong.example",
            &ClientTlsConfig::with_roots(Arc::new(roots.clone())),
            t0,
        )
        .unwrap();
        let mut tap = MemoryTap::new();
        let mut to_server = bad_client
            .handle_timeout(t0, &mut tap)
            .unwrap()
            .packets_to_send;
        let mut rejected = false;
        let mut now = t0;
        let mut buf = vec![0u8; 4096];
        for _ in 0..16 {
            now += std::time::Duration::from_millis(5);
            let mut to_client = Vec::new();
            for p in to_server.drain(..) {
                let _ = server.handle_timeout(now);
                let _ = server.handle_packet(&p);
                loop {
                    match server.poll_output(&mut buf) {
                        Output::Packet(b) => to_client.push(b.to_vec()),
                        Output::Timeout(_) => break,
                        _ => {}
                    }
                }
            }
            for p in to_client {
                match bad_client.handle_packet(now, &p, &mut tap) {
                    Ok(out) => to_server.extend(out.packets_to_send),
                    Err(ClientUtilsError::TlsHandshake(_)) => {
                        rejected = true;
                        break;
                    }
                    Err(other) => panic!("unexpected error: {other}"),
                }
            }
            if rejected {
                break;
            }
        }
        assert!(rejected, "mismatched SAN must be rejected");
        assert!(!bad_client.is_connected());
        assert!(tap.is_empty());

        // Matching root store succeeds, emits TlsEstablished, and transfers app data.
        let mut server = Dtls::new_12(server_cfg, server_cert, t0);
        server.set_active(false);
        let mut good_client = ClientDtlsEndpoint::new(
            "localhost",
            &ClientTlsConfig::with_roots(Arc::new(roots)),
            t0,
        )
        .unwrap();
        let mut to_server = good_client
            .handle_timeout(t0, &mut tap)
            .unwrap()
            .packets_to_send;
        let mut now = t0;
        let mut server_connected = false;
        for _ in 0..16 {
            now += std::time::Duration::from_millis(5);
            let mut to_client = Vec::new();
            for p in to_server.drain(..) {
                let _ = server.handle_timeout(now);
                let _ = server.handle_packet(&p);
                loop {
                    match server.poll_output(&mut buf) {
                        Output::Packet(b) => to_client.push(b.to_vec()),
                        Output::Connected => server_connected = true,
                        Output::Timeout(_) => break,
                        _ => {}
                    }
                }
            }
            for p in to_client {
                let out = good_client.handle_packet(now, &p, &mut tap).unwrap();
                to_server.extend(out.packets_to_send);
            }
            if good_client.is_connected() && server_connected {
                break;
            }
        }
        assert!(good_client.is_connected() && server_connected);
        assert!(tap.snapshot().iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Handshake(TapHandshakeEvent::TlsEstablished {
                protocol_version: "DTLSv1.2",
                ..
            })
        )));

        let tx = good_client
            .send_app_data(now, b"hello-dtls", &mut tap)
            .unwrap();
        let mut rx_server = Vec::new();
        for p in tx {
            server.handle_packet(&p).unwrap();
            loop {
                match server.poll_output(&mut buf) {
                    Output::ApplicationData(b) => rx_server.push(b.to_vec()),
                    Output::Timeout(_) => break,
                    _ => {}
                }
            }
        }
        assert_eq!(rx_server, vec![b"hello-dtls".to_vec()]);
    }
}
