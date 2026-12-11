//! Pure-Rust async client TLS stream wrapper built directly on Sans-I/O `rustls::ClientConnection`.
//!
//! Avoids extra wrapper dependencies while exposing TLS handshake milestones (protocol version,
//! cipher suite, negotiated ALPN, and peer certificate chain DER) directly to [`WireTap`].

use std::{
    io::{self, Read as _, Write as _},
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{Context, Poll},
    time::Instant,
};

use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, Error as RustlsError, ProtocolVersion,
    RootCertStore, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::ring as ring_provider,
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::bytes::{Buf as _, Bytes, BytesMut};

use crate::{
    errors::{ClientUtilsError, ClientUtilsResult},
    tap::{TapEvent, TapHandshakeEvent, WireTap},
};

/// Client TLS certificate verification and ALPN configuration.
#[derive(Debug, Clone)]
pub struct ClientTlsConfig {
    pub verification: TlsCertVerification,
    pub alpn_protocols: Vec<Vec<u8>>,
    /// Honor `SSLKEYLOGFILE` environment variable via `rustls::KeyLogFile` when true.
    pub enable_env_keylog: bool,
}

#[derive(Debug, Clone)]
pub enum TlsCertVerification {
    /// Verify server certificate against the provided `RootCertStore`.
    RootStore(Arc<RootCertStore>),
    /// Accept any server certificate (useful for local E2E testing and diagnostic stream probing).
    InsecureSkipVerify,
}

/// Shared default Mozilla WebPKI root CA store for standard TLS verification.
pub fn default_root_cert_store() -> Arc<RootCertStore> {
    static STORE: OnceLock<Arc<RootCertStore>> = OnceLock::new();
    STORE
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            Arc::new(roots)
        })
        .clone()
}

impl Default for ClientTlsConfig {
    fn default() -> Self {
        Self::with_roots(default_root_cert_store())
    }
}

impl ClientTlsConfig {
    pub fn with_roots(roots: Arc<RootCertStore>) -> Self {
        Self {
            verification: TlsCertVerification::RootStore(roots),
            alpn_protocols: Vec::new(),
            enable_env_keylog: false,
        }
    }

    pub fn insecure() -> Self {
        Self {
            verification: TlsCertVerification::InsecureSkipVerify,
            alpn_protocols: Vec::new(),
            enable_env_keylog: false,
        }
    }

    pub fn with_alpn(mut self, alpn_protocols: Vec<Vec<u8>>) -> Self {
        self.alpn_protocols = alpn_protocols;
        self
    }

    #[allow(deprecated)]
    pub fn build_rustls_config(&self) -> Arc<ClientConfig> {
        let provider = Arc::new(ring_provider::default_provider());
        let builder = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("ring provider supports TLS 1.2 and 1.3");

        let mut cfg = match &self.verification {
            TlsCertVerification::RootStore(roots) => builder
                .with_root_certificates(roots.clone())
                .with_no_client_auth(),
            TlsCertVerification::InsecureSkipVerify => builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoCertificateVerification))
                .with_no_client_auth(),
        };

        cfg.alpn_protocols = self.alpn_protocols.clone();
        if self.enable_env_keylog {
            cfg.key_log = Arc::new(rustls::KeyLogFile::new());
        }
        Arc::new(cfg)
    }
}

#[derive(Debug)]
struct NoCertificateVerification;

impl ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    #[allow(deprecated)]
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ring_provider::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Async TLS client stream driving Sans-I/O `rustls::ClientConnection` over an underlying transport `S`.
pub struct RustlsClientStream<S> {
    io: S,
    conn: ClientConnection,
    tls_tx_buf: Vec<u8>,
    tls_tx_pos: usize,
    tls_rx_staging: BytesMut,
    eof: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> RustlsClientStream<S> {
    /// Perform the TLS handshake to completion over `io`, recording [`TapHandshakeEvent::TlsEstablished`]
    /// into `tap` once connected.
    pub async fn connect_with_tap<T: WireTap>(
        io: S,
        host: &str,
        rustls_cfg: Arc<ClientConfig>,
        tap: &mut T,
    ) -> ClientUtilsResult<Self> {
        let server_name = ServerName::try_from(host.to_owned())
            .map_err(|e| ClientUtilsError::Tls(format!("invalid TLS server name '{host}': {e}")))?;
        let conn = ClientConnection::new(rustls_cfg, server_name)
            .map_err(|e| ClientUtilsError::Tls(format!("TLS client init failed: {e}")))?;

        let mut stream = Self {
            io,
            conn,
            tls_tx_buf: Vec::with_capacity(4096),
            tls_tx_pos: 0,
            tls_rx_staging: BytesMut::with_capacity(8192),
            eof: false,
        };

        stream.complete_handshake().await?;

        if T::ENABLED {
            let version_str = match stream.conn.protocol_version() {
                Some(ProtocolVersion::TLSv1_3) => "TLSv1.3",
                Some(ProtocolVersion::TLSv1_2) => "TLSv1.2",
                _ => "TLS",
            };
            let cipher_str = stream
                .conn
                .negotiated_cipher_suite()
                .map_or("unknown", |cs| cs.suite().as_str().unwrap_or("unknown"));
            let alpn = stream.conn.alpn_protocol().map(<[u8]>::to_vec);
            let peer_certs_der = stream
                .conn
                .peer_certificates()
                .map(|certs| {
                    certs
                        .iter()
                        .map(|c| Bytes::copy_from_slice(c.as_ref()))
                        .collect()
                })
                .unwrap_or_default();

            tap.on_event(
                Instant::now(),
                TapEvent::Handshake(TapHandshakeEvent::TlsEstablished {
                    protocol_version: version_str,
                    cipher_suite: cipher_str,
                    alpn,
                    peer_certs_der,
                }),
            );
        }

        Ok(stream)
    }

    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        self.conn.alpn_protocol()
    }

    async fn complete_handshake(&mut self) -> ClientUtilsResult<()> {
        std::future::poll_fn(|cx| self.poll_handshake(cx))
            .await
            .map_err(|e| ClientUtilsError::Tls(format!("TLS handshake failed: {e}")))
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

    fn feed_staged_tls_rx(&mut self) -> io::Result<usize> {
        let mut total = 0;
        while !self.tls_rx_staging.is_empty() {
            let mut slice: &[u8] = &self.tls_rx_staging;
            let n = self.conn.read_tls(&mut slice)?;
            if n == 0 {
                break;
            }
            self.tls_rx_staging.advance(n);
            total += n;
            self.conn
                .process_new_packets()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        }
        Ok(total)
    }

    fn poll_read_tls_rx(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        if !self.tls_rx_staging.is_empty() {
            let fed = self.feed_staged_tls_rx()?;
            if fed > 0 {
                return Poll::Ready(Ok(fed));
            }
        }
        let mut raw = [0u8; 8192];
        let mut rb = ReadBuf::new(&mut raw);
        std::task::ready!(Pin::new(&mut self.io).poll_read(cx, &mut rb))?;
        let filled = rb.filled();
        if filled.is_empty() {
            self.eof = true;
            return Poll::Ready(Ok(0));
        }
        self.tls_rx_staging.extend_from_slice(filled);
        let consumed = self.feed_staged_tls_rx()?;
        Poll::Ready(Ok(consumed))
    }

    fn poll_handshake(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            let _ = self.poll_flush_tls_tx(cx)?;
            if !self.conn.is_handshaking() && self.tls_tx_pos >= self.tls_tx_buf.len() {
                return Poll::Ready(Ok(()));
            }
            if self.conn.wants_write() || self.tls_tx_pos < self.tls_tx_buf.len() {
                std::task::ready!(self.poll_flush_tls_tx(cx))?;
                continue;
            }
            if self.conn.wants_read() {
                let n = std::task::ready!(self.poll_read_tls_rx(cx))?;
                if n == 0 {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "EOF during TLS handshake",
                    )));
                }
                continue;
            }
            return Poll::Ready(Ok(()));
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for RustlsClientStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            // Flush any pending TLS control/key-update records first.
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
                    let n = std::task::ready!(self.poll_read_tls_rx(cx))?;
                    if n == 0 {
                        return Poll::Ready(Ok(()));
                    }
                }
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }
}

impl<S: AsyncWrite + AsyncRead + Unpin> AsyncWrite for RustlsClientStream<S> {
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
