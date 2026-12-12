use std::sync::{Arc, Mutex};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_util::bytes::Bytes;
use url::Url;

use crate::{
    auth::ClientAuth,
    errors::ClientUtilsError,
    tap::{MemoryTap, TapDir, TapEvent, TapHandshakeEvent, TapSignalingEvent},
};

#[cfg(feature = "hyper-client")]
use super::hyper_backend;
use super::{
    HttpClient, HttpClientBackend, HttpClientConfig, HttpClientConnection, HttpMethod, native,
};

mod redirects;
mod tls;

async fn reject_ambiguous_redirect<B: HttpClientBackend>() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}/start", listener.local_addr().unwrap())).unwrap();
    let client = HttpClient::<B>::new(Default::default(), &url).unwrap();
    let serve = async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        drop(listener);
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
        socket.write_all(
            b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /first\r\nlocation: /second\xff\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ).await.unwrap();
    };
    let send = client.execute_with_tap(
        &url,
        HttpMethod::Get,
        Vec::new(),
        Bytes::new(),
        Arc::new(Mutex::new(MemoryTap::new())),
    );
    let (result, ()) = tokio::join!(send, serve);
    assert!(matches!(
        result,
        Err(ClientUtilsError::HttpProtocol(reason)) if reason == "ambiguous Location"
    ));
}

#[tokio::test]
async fn non_ascii_location_cannot_hide_a_duplicate_redirect_target() {
    reject_ambiguous_redirect::<native::NativeHttp1Backend>().await;
    #[cfg(feature = "hyper-client")]
    reject_ambiguous_redirect::<hyper_backend::HyperHttpBackend>().await;
}

async fn run_backend_suite<B: HttpClientBackend>() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // Connection 1: 307 Redirect -> 401 Digest Challenge -> 200 Chunked Stream
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];

        // Request 1: /redirect -> 307
        let n = sock.read(&mut buf).await.unwrap();
        let req1 = String::from_utf8_lossy(&buf[..n]);
        assert!(req1.starts_with("GET /redirect HTTP/1.1\r\n"));
        sock.write_all(
            b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /live/test.flv\r\nContent-Length: 0\r\n\r\n",
        )
        .await
        .unwrap();

        // Request 2 (same Keep-Alive socket or new socket): /live/test.flv without auth -> 401
        let n2 = sock.read(&mut buf).await.unwrap_or(0);
        let mut active_sock = if n2 == 0 {
            let (s2, _) = listener.accept().await.unwrap();
            s2
        } else {
            sock
        };
        let req2_len = if n2 == 0 {
            active_sock.read(&mut buf).await.unwrap()
        } else {
            n2
        };
        let req2 = String::from_utf8_lossy(&buf[..req2_len]);
        assert!(req2.starts_with("GET /live/test.flv HTTP/1.1\r\n"));
        active_sock
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"yams\", nonce=\"n123\", algorithm=SHA-256, qop=\"auth\"\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();

        // Request 3: /live/test.flv with Digest Authorization -> 200 chunked FLV bytes
        let n3 = active_sock.read(&mut buf).await.unwrap_or(0);
        let mut sock3 = if n3 == 0 {
            let (s3, _) = listener.accept().await.unwrap();
            s3
        } else {
            active_sock
        };
        let req3_len = if n3 == 0 {
            sock3.read(&mut buf).await.unwrap()
        } else {
            n3
        };
        let req3 = String::from_utf8_lossy(&buf[..req3_len]);
        assert!(req3.contains("Authorization: Digest"));
        sock3
            .write_all(
                b"HTTP/1.1 200 OK\r\nX-Custom-MixedCase: Value1\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nFLV\x01\r\n5\r\nHELLO\r\n0\r\n\r\n",
            )
            .await
            .unwrap();
    });

    let cfg = HttpClientConfig {
        auth: Some(ClientAuth::UsernamePassword {
            username: "viewer".into(),
            password: "pass123".into(),
        }),
        ..Default::default()
    };
    let tap = Arc::new(Mutex::new(MemoryTap::new()));
    let url = Url::parse(&format!("http://{addr}/redirect")).unwrap();

    let client = HttpClient::<B>::new(cfg, &url).unwrap();
    let (final_url, head, mut conn) = client
        .execute_with_tap(&url, HttpMethod::Get, Vec::new(), Bytes::new(), tap.clone())
        .await
        .unwrap();
    assert_eq!(final_url.path(), "/live/test.flv");
    assert_eq!(head.status, 200);
    assert_eq!(head.header("x-custom-mixedcase"), Some("Value1"));

    let body = conn.collect_body(1024).await.unwrap();
    assert_eq!(&body[..], b"FLV\x01HELLO");

    server.await.unwrap();

    let recorded = tap.lock().unwrap().snapshot();
    assert!(recorded.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Handshake(TapHandshakeEvent::TcpConnected { .. })
    )));
    assert!(recorded.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
            direction: TapDir::Rx,
            status_code: Some(200),
            raw_head,
        }) if std::str::from_utf8(raw_head).unwrap().contains("X-Custom-MixedCase: Value1")
    )));
}

#[tokio::test]
async fn test_native_http1_backend_redirect_digest_chunked_and_tap() {
    run_backend_suite::<native::NativeHttp1Backend>().await;
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn test_hyper_http_backend_redirect_digest_chunked_and_tap() {
    run_backend_suite::<hyper_backend::HyperHttpBackend>().await;
}
