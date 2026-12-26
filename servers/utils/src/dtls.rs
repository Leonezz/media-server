//! Pure Sans-I/O DTLS 1.2 server session wrapper built on `dimpl` for STUNS and TURNS over UDP.

use std::{sync::Arc, time::Instant};

use dimpl::{Config, Dtls, DtlsCertificate, Output, crypto::rust_crypto};
use yams_diagnostics::{ResultExt, frame, reason};

use crate::tls::{ServerTlsError, ServerTlsResult};

/// Output emitted by a single synchronous DTLS state-machine step.
#[derive(Debug, Default)]
pub struct DtlsStepOutput {
    pub packets_to_send: Vec<Vec<u8>>,
    pub app_packets: Vec<Vec<u8>>,
    pub connected: bool,
    pub closed: bool,
    pub next_timeout: Option<Instant>,
}

/// Validate that a DTLS 1.2 certificate and private key are accepted by `dimpl` without panicking.
///
/// `dimpl`'s `rust_crypto` backend currently supports ECDSA P-256 and P-384 keys only (not RSA).
pub fn validate_dtls_certificate(cert: &DtlsCertificate) -> ServerTlsResult<()> {
    if cert.certificate.is_empty() {
        return Err(ServerTlsError::EmptyChain);
    }
    rust_crypto::default_provider()
        .key_provider
        .load_private_key(&cert.private_key)
        .map_err(|_| ServerTlsError::UnsupportedDtlsKey)?;
    Ok(())
}

/// Per-peer DTLS 1.2 server endpoint carrying application datagrams (no async runtime or sockets).
pub struct ServerDtlsSession {
    dtls: Dtls,
    connected: bool,
    closed: bool,
    next_timeout: Option<Instant>,
    poll_buf: Vec<u8>,
}

impl ServerDtlsSession {
    pub fn new(cert: DtlsCertificate, now: Instant) -> ServerTlsResult<Self> {
        validate_dtls_certificate(&cert)?;
        let config = Arc::new(
            Config::builder()
                .with_crypto_provider(rust_crypto::default_provider())
                .build()
                .ctx(ServerTlsError::DtlsConfig, |_| {
                    frame!("dtls.server.configure").with_reason(reason!("dtls.config"))
                })?,
        );
        let mut dtls = Dtls::new_12(config, cert, now);
        dtls.set_active(false);
        Ok(Self {
            dtls,
            connected: false,
            closed: false,
            next_timeout: None,
            poll_buf: vec![0u8; 4096],
        })
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn next_timeout(&self) -> Option<Instant> {
        if self.closed || self.connected {
            None
        } else {
            self.next_timeout
        }
    }

    pub fn handle_packet(
        &mut self,
        now: Instant,
        packet: &[u8],
    ) -> ServerTlsResult<DtlsStepOutput> {
        self.dtls
            .handle_timeout(now)
            .ctx(ServerTlsError::DtlsTimer, |_| {
                frame!("dtls.server.advance").with_reason(reason!("dtls.timer"))
            })?;
        self.dtls
            .handle_packet(packet)
            .ctx(ServerTlsError::DtlsPacket, |_| {
                frame!("dtls.server.receive", bytes = packet.len())
                    .with_reason(reason!("dtls.packet"))
            })?;
        Ok(self.drain_output())
    }

    pub fn handle_timeout(&mut self, now: Instant) -> ServerTlsResult<DtlsStepOutput> {
        self.dtls
            .handle_timeout(now)
            .ctx(ServerTlsError::DtlsTimer, |_| {
                frame!("dtls.server.advance").with_reason(reason!("dtls.timer"))
            })?;
        Ok(self.drain_output())
    }

    pub fn send_app_data(&mut self, data: &[u8]) -> ServerTlsResult<Vec<Vec<u8>>> {
        self.dtls
            .send_application_data(data)
            .ctx(ServerTlsError::DtlsWrite, |_| {
                frame!("dtls.server.write", bytes = data.len()).with_reason(reason!("dtls.write"))
            })?;
        Ok(self.drain_output().packets_to_send)
    }

    pub fn close_notify(&mut self) -> ServerTlsResult<Vec<Vec<u8>>> {
        self.dtls.close().ctx(ServerTlsError::DtlsWrite, |_| {
            frame!("dtls.server.close").with_reason(reason!("dtls.write"))
        })?;
        self.closed = true;
        Ok(self.drain_output().packets_to_send)
    }

    fn drain_output(&mut self) -> DtlsStepOutput {
        let mut out = DtlsStepOutput::default();
        loop {
            match self.dtls.poll_output(&mut self.poll_buf) {
                Output::Packet(bytes) => out.packets_to_send.push(bytes.to_vec()),
                Output::BufferTooSmall { needed } => self.poll_buf.resize(needed, 0),
                Output::Timeout(deadline) => {
                    self.next_timeout = Some(deadline);
                    out.next_timeout = Some(deadline);
                    break;
                }
                Output::Connected => {
                    self.connected = true;
                    out.connected = true;
                }
                Output::ApplicationData(bytes) => out.app_packets.push(bytes.to_vec()),
                Output::CloseNotify => {
                    self.closed = true;
                    self.next_timeout = None;
                    out.closed = true;
                    break;
                }
                _ => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::{CertificateSource, ServerTlsConfig};
    use yams_diagnostics::Diagnostic;

    fn generate_rsa_pem_pair() -> (Vec<u8>, Vec<u8>) {
        let dir = std::env::temp_dir().join(format!("yams-dtls-rsa-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        let status = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                key_path.to_str().unwrap(),
                "-out",
                cert_path.to_str().unwrap(),
                "-subj",
                "/CN=localhost",
                "-days",
                "1",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("openssl required for RSA-2048 DTLS validation test");
        assert!(status.success(), "openssl RSA generation failed");
        let cert = std::fs::read(&cert_path).unwrap();
        let key = std::fs::read(&key_path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        (cert, key)
    }

    #[tokio::test]
    async fn rsa_key_succeeds_for_tcp_tls_but_fails_fast_for_dtls_without_leaking_key() {
        let (cert_pem, key_pem) = generate_rsa_pem_pair();

        // TCP TLS accepts RSA-2048.
        let dir = std::env::temp_dir().join(format!("yams-tls-rsa-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        std::fs::write(&cert_path, &cert_pem).unwrap();
        std::fs::write(&key_path, &key_pem).unwrap();
        let tcp_res = ServerTlsConfig::new(
            CertificateSource::try_from((Some(cert_path), Some(key_path))).unwrap(),
        )
        .prepare()
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        let rsa_acceptor = tcp_res.expect("TCP TLS must keep accepting RSA-2048 keys");

        // DTLS rejects RSA-2048 cleanly without panicking or leaking key bytes.
        let rsa_dtls = rsa_acceptor.resolver().current_dtls_certificate().unwrap();
        let err = validate_dtls_certificate(&rsa_dtls).unwrap_err();
        assert!(matches!(err, ServerTlsError::UnsupportedDtlsKey));
        assert_eq!(err.diagnostic().unwrap().code(), "dtls.unsupported_key");
        let err_session = ServerDtlsSession::new(rsa_dtls, Instant::now())
            .err()
            .unwrap();
        assert!(matches!(err_session, ServerTlsError::UnsupportedDtlsKey));
        assert!(!format!("{err_session:?}").contains("PRIVATE KEY"));
        assert!(!format!("{err_session}").contains("PRIVATE KEY"));

        // Empty cert chain is rejected before calling dimpl.
        let empty = DtlsCertificate {
            certificate: Vec::new(),
            private_key: Vec::new(),
        };
        assert!(matches!(
            validate_dtls_certificate(&empty),
            Err(ServerTlsError::EmptyChain)
        ));

        // Ephemeral ECDSA P-256 certificate succeeds on DTLS.
        let ec = ServerTlsConfig::new(CertificateSource::Ephemeral)
            .prepare()
            .await
            .unwrap()
            .resolver()
            .current_dtls_certificate()
            .unwrap();
        assert!(validate_dtls_certificate(&ec).is_ok());
        assert!(ServerDtlsSession::new(ec, Instant::now()).is_ok());
    }
}
