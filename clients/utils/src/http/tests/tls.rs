use super::*;

#[allow(deprecated)]
async fn run_tls_backend_suite<B: HttpClientBackend>() {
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
        ServerConfig, ServerConnection,
        pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    };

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
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]));
    let cert = params.self_signed(&rcgen_key).unwrap();
    let cert_der = CertificateDer::from(cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8_der.as_bytes().to_vec()));

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_der.clone()).unwrap();
    let tls_cfg = crate::tls::ClientTlsConfig::with_roots(Arc::new(roots));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_cfg = Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        // 1. First connection: default HttpClient rejects the self-signed certificate during TLS handshake.
        {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut srv = ServerConnection::new(server_cfg.clone()).unwrap();
            let mut rx_buf = [0u8; 4096];
            while srv.is_handshaking() {
                while srv.wants_write() {
                    let mut out = Vec::new();
                    srv.write_tls(&mut out).unwrap();
                    if tcp.write_all(&out).await.is_err() {
                        break;
                    }
                }
                if !srv.wants_read() {
                    break;
                }
                let Ok(n) = tcp.read(&mut rx_buf).await else {
                    break;
                };
                if n == 0 {
                    break;
                }
                let mut slice = &rx_buf[..n];
                let _ = srv.read_tls(&mut slice);
                if srv.process_new_packets().is_err() {
                    while srv.wants_write() {
                        let mut out = Vec::new();
                        let _ = srv.write_tls(&mut out);
                        let _ = tcp.write_all(&out).await;
                    }
                    break;
                }
            }
        }

        // 2. Second connection: explicit RootStore succeeds and completes HTTP/1.1 exchange.
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut srv = ServerConnection::new(server_cfg).unwrap();
        let mut rx_buf = [0u8; 4096];
        let mut plain_req = Vec::new();
        loop {
            while srv.wants_write() {
                let mut out = Vec::new();
                srv.write_tls(&mut out).unwrap();
                tcp.write_all(&out).await.unwrap();
            }
            if plain_req.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
            let n = tcp.read(&mut rx_buf).await.unwrap();
            assert!(n > 0);
            let mut slice = &rx_buf[..n];
            while !slice.is_empty() {
                let c = srv.read_tls(&mut slice).unwrap();
                if c == 0 {
                    break;
                }
                srv.process_new_packets().unwrap();
            }
            let mut tmp = [0u8; 1024];
            while let Ok(k) = std::io::Read::read(&mut srv.reader(), &mut tmp) {
                if k == 0 {
                    break;
                }
                plain_req.extend_from_slice(&tmp[..k]);
            }
        }

        std::io::Write::write_all(
            &mut srv.writer(),
            b"HTTP/1.1 201 Created\r\nContent-Type: application/sdp\r\nContent-Length: 7\r\n\r\nv=0\r\nOK",
        )
        .unwrap();
        srv.send_close_notify();
        while srv.wants_write() {
            let mut out = Vec::new();
            srv.write_tls(&mut out).unwrap();
            tcp.write_all(&out).await.unwrap();
        }
    });

    let url = Url::parse(&format!("https://localhost:{port}/webrtc/v1/whip")).unwrap();
    let default_client = HttpClient::<B>::new(HttpClientConfig::default(), &url).unwrap();
    let bad_cert_err = default_client
        .execute_with_tap(
            &url,
            HttpMethod::Post,
            vec![("Content-Type".into(), "application/sdp".into())],
            Bytes::from_static(b"v=0\r\n"),
            Arc::new(Mutex::new(MemoryTap::new())),
        )
        .await
        .err()
        .expect("default HttpClientConfig must reject self-signed HTTPS certificate");
    assert!(
        matches!(
            &bad_cert_err,
            crate::errors::ClientUtilsError::Network(crate::errors::NetworkError::Dial {
                stage: crate::dial::DialStage::Tls,
                source,
            }) if matches!(source.as_ref(), crate::errors::NetworkError::TlsHandshake(_))
        ),
        "expected Dial(Tls -> TlsHandshake), got {bad_cert_err:?}"
    );

    let tap = Arc::new(Mutex::new(MemoryTap::new()));
    let client = HttpClient::<B>::new(
        HttpClientConfig {
            tls: tls_cfg,
            ..HttpClientConfig::default()
        },
        &url,
    )
    .unwrap();
    let (_u, head, mut conn) = client
        .execute_with_tap(
            &url,
            HttpMethod::Post,
            vec![("Content-Type".into(), "application/sdp".into())],
            Bytes::from_static(b"v=0\r\n"),
            tap.clone(),
        )
        .await
        .unwrap();
    assert_eq!(head.status, 201);
    let body = conn.collect_body(1024).await.unwrap();
    assert_eq!(&body[..], b"v=0\r\nOK");

    server.await.unwrap();

    let events = tap.lock().unwrap().snapshot();
    assert!(events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Handshake(TapHandshakeEvent::TlsEstablished {
            protocol_version: "TLSv1.3",
            peer_certs_der,
            ..
        }) if !peer_certs_der.is_empty()
    )));
}

#[tokio::test]
async fn test_native_https_tls13_roundtrip_and_tap() {
    run_tls_backend_suite::<native::NativeHttp1Backend>().await;
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn test_hyper_https_tls13_roundtrip_and_tap() {
    run_tls_backend_suite::<hyper_backend::HyperHttpBackend>().await;
}
