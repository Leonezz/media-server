use std::{net::SocketAddr, sync::Arc};

use client_utils::tap::{MemoryTap, TapEvent, TapHandshakeEvent};
use codec_common::video::VideoCodecCommon;
use rtsp_client::client::RtspClient;
use rustls::{ServerConfig, ServerConnection};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use super::TestRtspEnv;

#[allow(deprecated)]
fn server_config() -> (Arc<ServerConfig>, client_utils::tls::ClientTlsConfig) {
    use p256::{
        ecdsa::{Signature, SigningKey as P256SigningKey, signature::Signer as _},
        pkcs8::EncodePrivateKey as _,
    };
    use rand::RngCore as _;
    use rcgen::{
        CertificateParams, PKCS_ECDSA_P256_SHA256, PublicKeyData, SignatureAlgorithm,
        SigningKey as RcgenSigningKey,
    };
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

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
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&[7, 4, 0, 4, 1, 2, 3, 4]));
    let cert = params.self_signed(&rcgen_key).unwrap();
    let cert_der = CertificateDer::from(cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8_der.as_bytes().to_vec()));

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_der.clone()).unwrap();
    let client_tls = client_utils::tls::ClientTlsConfig::with_roots(Arc::new(roots));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    (
        Arc::new(
            ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert_der], key_der)
                .unwrap(),
        ),
        client_tls,
    )
}

async fn start_tls_proxy(backend_addr: SocketAddr) -> (u16, client_utils::tls::ClientTlsConfig) {
    let (config, client_tls) = server_config();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let config = config.clone();
            tokio::spawn(async move {
                let _ = forward_tls(tcp, backend_addr, config).await;
            });
        }
    });
    (port, client_tls)
}

async fn flush_tls(tls: &mut ServerConnection, tcp: &mut TcpStream) -> std::io::Result<()> {
    while tls.wants_write() {
        let mut out = Vec::new();
        tls.write_tls(&mut out)?;
        tcp.write_all(&out).await?;
    }
    Ok(())
}

async fn forward_tls(
    mut tcp: TcpStream,
    backend_addr: SocketAddr,
    config: Arc<ServerConfig>,
) -> std::io::Result<()> {
    let mut backend = TcpStream::connect(backend_addr).await?;
    backend.set_nodelay(true)?;
    let mut tls = ServerConnection::new(config).unwrap();
    let mut encrypted = [0u8; 8192];
    let mut plain = [0u8; 8192];
    loop {
        flush_tls(&mut tls, &mut tcp).await?;
        tokio::select! {
            result = tcp.read(&mut encrypted) => {
                let n = result?;
                if n == 0 { return Ok(()); }
                let mut input = &encrypted[..n];
                while !input.is_empty() && tls.read_tls(&mut input)? != 0 {
                    tls.process_new_packets().map_err(std::io::Error::other)?;
                    loop {
                        match std::io::Read::read(&mut tls.reader(), &mut plain) {
                            Ok(0) => return Ok(()),
                            Ok(n) => backend.write_all(&plain[..n]).await?,
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
            result = backend.read(&mut plain), if !tls.is_handshaking() => {
                let n = result?;
                if n == 0 {
                    tls.send_close_notify();
                    return flush_tls(&mut tls, &mut tcp).await;
                }
                std::io::Write::write_all(&mut tls.writer(), &plain[..n])?;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_rtsps_tls13_push_and_pull_e2e() {
    let env = TestRtspEnv::start().await;
    let (tls_port, client_tls) = start_tls_proxy(env.addr).await;
    let rtsps_url = format!("rtsps://localhost:{tls_port}/live/secure_av1");
    let pub_tap = MemoryTap::new();
    let client_cfg = rtsp_client::client::RtspClientConfig {
        tls: client_tls,
        // This test terminates TLS at a proxy in front of a cleartext RTSP backend.
        engine: rtsp_client::engine::RtspClientEngineConfig {
            srtp: rtsp_client::engine::RtspSrtpPolicy::Disabled,
            ..Default::default()
        },
        ..rtsp_client::client::RtspClientConfig::default()
    };
    env.controlled_playback(
        &rtsps_url,
        "secure_av1",
        VideoCodecCommon::AV1,
        RtspClient::new(client_cfg.clone()).with_tap(pub_tap.clone()),
        RtspClient::new(client_cfg),
        async |_| {},
    )
    .await;

    assert!(pub_tap.snapshot().iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Handshake(TapHandshakeEvent::TlsEstablished {
            protocol_version: "TLSv1.3",
            ..
        })
    )));
}
