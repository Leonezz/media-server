//! Pure-Rust async client TLS stream wrapper built directly on Sans-I/O `rustls::ClientConnection`.
//!
//! Avoids extra wrapper dependencies while exposing TLS handshake milestones (protocol version,
//! cipher suite, negotiated ALPN, and peer certificate chain DER) directly to [`WireTap`].

use std::{
    io::{self, Read as _, Write as _},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Instant,
};

use bytes::{Buf as _, Bytes, BytesMut};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, Error as RustlsError, ProtocolVersion,
    RootCertStore, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::ring as ring_provider,
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use yams_diagnostics::{ResultExt, frame, reason};

use crate::{
    errors::{NetworkError, NetworkResult},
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

fn collect_root_store(
    certs: Vec<CertificateDer<'static>>,
    load_errors: usize,
) -> Result<Arc<RootCertStore>, (usize, usize)> {
    let mut roots = RootCertStore::empty();
    let mut rejected = 0usize;
    for cert in certs {
        if roots.add(cert).is_err() {
            rejected += 1;
        }
    }
    if roots.is_empty() {
        Err((load_errors, rejected))
    } else {
        Ok(Arc::new(roots))
    }
}

static DEFAULT_ROOT_STORE: std::sync::OnceLock<Arc<RootCertStore>> = std::sync::OnceLock::new();

/// Load and cache the operating system's native TLS root certificates.
///
/// Fails closed with [`NetworkError::EmptySystemRootStore`] (without poisoning the
/// cache on transient failures) when zero valid trust anchors can be loaded.
pub fn try_system_root_store() -> NetworkResult<Arc<RootCertStore>> {
    if let Some(roots) = DEFAULT_ROOT_STORE.get() {
        return Ok(roots.clone());
    }
    let loaded = rustls_native_certs::load_native_certs();
    let roots = collect_root_store(loaded.certs, loaded.errors.len()).map_err(
        |(load_errors, rejected)| NetworkError::EmptySystemRootStore {
            load_errors,
            rejected,
        },
    )?;
    Ok(DEFAULT_ROOT_STORE.get_or_init(|| roots).clone())
}

/// Return the cached operating system root store when available, or an empty store when
/// the host has no native roots (e.g. minimal containers supplying explicit `--ca-cert` PEMs).
pub fn system_root_store_or_empty() -> Arc<RootCertStore> {
    try_system_root_store().unwrap_or_else(|_| Arc::new(RootCertStore::empty()))
}

#[derive(Debug, Clone, Default)]
pub enum TlsCertVerification {
    /// Verify server certificate against the operating system's native root store.
    #[default]
    SystemRoots,
    /// Verify server certificate against the provided `RootCertStore`.
    RootStore(Arc<RootCertStore>),
    /// Accept any server certificate (explicit opt-in for local E2E testing and diagnostic probing).
    InsecureSkipVerify,
}

impl Default for ClientTlsConfig {
    fn default() -> Self {
        Self {
            verification: TlsCertVerification::SystemRoots,
            alpn_protocols: Vec::new(),
            enable_env_keylog: false,
        }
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
    pub fn build_rustls_config(&self) -> NetworkResult<Arc<ClientConfig>> {
        let provider = Arc::new(ring_provider::default_provider());
        let builder = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("ring provider supports TLS 1.2 and 1.3");

        let mut cfg = match &self.verification {
            TlsCertVerification::SystemRoots => builder
                .with_root_certificates(try_system_root_store()?)
                .with_no_client_auth(),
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
        Ok(Arc::new(cfg))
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
    ) -> NetworkResult<Self> {
        let server_name = ServerName::try_from(host.to_owned()).at(NetworkError::ServerName)?;
        let conn = ClientConnection::new(rustls_cfg, server_name).at(NetworkError::TlsInit)?;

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

    async fn complete_handshake(&mut self) -> NetworkResult<()> {
        std::future::poll_fn(|cx| self.poll_handshake(cx))
            .await
            .ctx(NetworkError::TlsHandshake, |err| {
                frame!("tls.handshake").with_reason(match err.kind() {
                    io::ErrorKind::UnexpectedEof => reason!("tls.eof"),
                    io::ErrorKind::InvalidData => reason!("tls.invalid_data"),
                    _ => reason!("tls.io"),
                })
            })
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

#[cfg(any(test, feature = "tls-test-support"))]
pub mod test_support {
    use super::*;
    use rustls::{ServerConfig, ServerConnection};
    use rustls_pki_types::PrivateKeyDer;
    use std::{error::Error as _, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    fn self_signed(name: &str) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
        use p256::{
            ecdsa::{Signature, SigningKey as P256SigningKey, signature::Signer as _},
            pkcs8::EncodePrivateKey as _,
        };
        use rand::RngCore as _;
        use rcgen::{
            CertificateParams, PKCS_ECDSA_P256_SHA256, PublicKeyData, SignatureAlgorithm,
            SigningKey as RcgenSigningKey,
        };
        use rustls_pki_types::PrivatePkcs8KeyDer;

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
        let mut params = CertificateParams::new(vec![name.to_owned()]).unwrap();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        params.serial_number = Some(rcgen::SerialNumber::from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]));
        let cert = params.self_signed(&rcgen_key).unwrap();
        let cert_der = CertificateDer::from(cert.der().to_vec());
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8_der.as_bytes().to_vec()));
        (cert_der, key_der)
    }

    pub fn unrelated_root() -> ClientTlsConfig {
        let (cert, _) = self_signed("unrelated.invalid");
        ClientTlsConfig::with_roots(collect_root_store(vec![cert], 0).unwrap())
    }

    #[allow(deprecated)]
    pub fn localhost_server() -> (Arc<ServerConfig>, ClientTlsConfig) {
        let (cert, key) = self_signed("localhost");
        let roots = collect_root_store(vec![cert.clone()], 0).unwrap();
        let server =
            ServerConfig::builder_with_provider(Arc::new(ring_provider::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert], key)
                .unwrap();
        (Arc::new(server), ClientTlsConfig::with_roots(roots))
    }

    pub fn has_system_roots() -> bool {
        match try_system_root_store() {
            Ok(roots) => {
                assert!(!roots.is_empty());
                true
            }
            Err(NetworkError::EmptySystemRootStore { .. }) => false,
            Err(err) => panic!("unexpected native root error: {err:?}"),
        }
    }

    pub fn assert_unknown_issuer(error: &NetworkError) {
        let NetworkError::TlsHandshake(context) = error else {
            panic!("expected a TLS handshake failure, got {error:?}");
        };
        let cause = context
            .source()
            .and_then(|err| err.downcast_ref::<io::Error>())
            .and_then(io::Error::get_ref)
            .and_then(|err| err.downcast_ref::<RustlsError>());
        assert!(
            matches!(
                cause,
                Some(RustlsError::InvalidCertificate(
                    rustls::CertificateError::UnknownIssuer
                ))
            ),
            "expected an untrusted issuer, got {cause:?}"
        );
    }

    pub async fn with_tls_server<F: Future>(
        listener: &TcpListener,
        server_cfg: Arc<ServerConfig>,
        client: F,
    ) -> F::Output {
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut conn = ServerConnection::new(server_cfg).unwrap();
            let mut buf = [0u8; 4096];
            while conn.is_handshaking() {
                if conn.wants_read() {
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let mut slice = &buf[..n];
                    let _ = conn.read_tls(&mut slice);
                    if conn.process_new_packets().is_err() {
                        while conn.wants_write() {
                            let mut out = Vec::new();
                            let _ = conn.write_tls(&mut out);
                            let _ = socket.write_all(&out).await;
                        }
                        return;
                    }
                }
                while conn.wants_write() {
                    let mut out = Vec::new();
                    let _ = conn.write_tls(&mut out);
                    if socket.write_all(&out).await.is_err() {
                        return;
                    }
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(client, server)
        })
        .await
        .expect("TLS test peers did not finish")
        .0
    }
}

#[cfg(test)]
mod tests {
    use super::{test_support::*, *};
    use crate::tap::NoopTap;
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn default_tls_rejects_self_signed_while_roots_and_insecure_accept() {
        let (server, trusted) = localhost_server();
        let default = ClientTlsConfig::default();
        assert!(matches!(
            default.verification,
            TlsCertVerification::SystemRoots
        ));
        let mut cases = vec![
            (unrelated_root(), false),
            (trusted, true),
            (ClientTlsConfig::insecure(), true),
        ];
        if has_system_roots() {
            cases.push((default, false));
        } else {
            assert!(matches!(
                default.build_rustls_config(),
                Err(NetworkError::EmptySystemRootStore { .. })
            ));
        }

        for (tls, should_succeed) in cases {
            let cfg = tls.build_rustls_config().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let result = with_tls_server(&listener, server.clone(), async {
                let tcp = TcpStream::connect(addr).await.unwrap();
                RustlsClientStream::connect_with_tap(tcp, "localhost", cfg, &mut NoopTap).await
            })
            .await;
            if should_succeed {
                result.unwrap();
            } else {
                assert_unknown_issuer(&result.err().expect("self-signed certificate was trusted"));
            }
        }
    }

    #[test]
    fn empty_or_unparseable_native_certs_fail_closed_with_diagnostic_counts() {
        assert_eq!(collect_root_store(Vec::new(), 0).unwrap_err(), (0, 0));
        assert_eq!(collect_root_store(Vec::new(), 3).unwrap_err(), (3, 0));

        let bad_der = vec![CertificateDer::from(vec![0xde, 0xad, 0xbe, 0xef])];
        assert_eq!(collect_root_store(bad_der, 2).unwrap_err(), (2, 1));

        let err = NetworkError::EmptySystemRootStore {
            load_errors: 2,
            rejected: 1,
        };
        assert_eq!(err.reason().code(), "client.system_roots_empty");
    }
}
