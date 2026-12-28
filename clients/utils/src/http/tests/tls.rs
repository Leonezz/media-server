use super::*;
use crate::{
    dial::DialStage,
    errors::NetworkError,
    tls::{TlsCertVerification, test_support::*},
};
use rustls::ServerConnection;

async fn run_tls_backend_suite<B: HttpClientBackend>() {
    let (server_cfg, tls_cfg) = localhost_server();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = Url::parse(&format!("https://localhost:{port}/webrtc/v1/whip")).unwrap();
    let default = HttpClientConfig::default();
    assert!(matches!(
        default.tls.verification,
        TlsCertVerification::SystemRoots
    ));
    let untrusted = HttpClientConfig {
        tls: unrelated_root(),
        ..HttpClientConfig::default()
    };
    for (config, missing_roots) in [(default, !has_system_roots()), (untrusted, false)] {
        let client = HttpClient::<B>::new(config, &url).unwrap();
        let tap = Arc::new(Mutex::new(MemoryTap::new()));
        let request = client.execute_with_tap(
            &url,
            HttpMethod::Post,
            vec![("Content-Type".into(), "application/sdp".into())],
            Bytes::from_static(b"v=0\r\n"),
            tap.clone(),
        );
        if missing_roots {
            // Configuration fails before DNS or TCP, so no server may wait on accept.
            assert!(matches!(
                request.await,
                Err(ClientUtilsError::Network(
                    NetworkError::EmptySystemRootStore { .. }
                ))
            ));
            assert!(tap.lock().unwrap().snapshot().is_empty());
        } else {
            let error = with_tls_server(&listener, server_cfg.clone(), request)
                .await
                .err()
                .expect("self-signed HTTPS certificate was trusted");
            let ClientUtilsError::Network(NetworkError::Dial {
                stage: DialStage::Tls,
                source,
            }) = error
            else {
                panic!("expected a TLS dial failure, got {error:?}");
            };
            assert_unknown_issuer(&source);
            assert!(matches!(
                &tap.lock().unwrap().snapshot()[..],
                [(
                    _,
                    TapEvent::Handshake(TapHandshakeEvent::TcpConnected { .. })
                )]
            ));
        }
    }

    let server = tokio::spawn(async move {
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
