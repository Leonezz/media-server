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
    HttpClient, HttpClientBackend, HttpClientConfig, HttpClientConnection, HttpMethod,
    HttpStreamingUpload, native,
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

async fn read_chunked_request_from_socket(sock: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
    let mut raw = Vec::new();
    let header_end = loop {
        let mut b = [0u8; 1024];
        let n = sock.read(&mut b).await.unwrap();
        assert!(n > 0, "unexpected EOF before headers");
        raw.extend_from_slice(&b[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let mut rest = raw[header_end..].to_vec();
    let mut body = Vec::new();
    let mut pos = 0usize;
    loop {
        while rest[pos..].windows(2).position(|w| w == b"\r\n").is_none() {
            let mut b = [0u8; 1024];
            let n = sock.read(&mut b).await.unwrap();
            assert!(n > 0, "unexpected EOF reading chunk size");
            rest.extend_from_slice(&b[..n]);
        }
        let crlf = pos + rest[pos..].windows(2).position(|w| w == b"\r\n").unwrap();
        let size_str = std::str::from_utf8(&rest[pos..crlf]).unwrap().trim();
        let size = usize::from_str_radix(size_str, 16).unwrap();
        pos = crlf + 2;
        if size == 0 {
            while rest.len() < pos + 2 {
                let mut b = [0u8; 1024];
                let n = sock.read(&mut b).await.unwrap();
                assert!(n > 0);
                rest.extend_from_slice(&b[..n]);
            }
            break;
        }
        while rest.len() < pos + size + 2 {
            let mut b = [0u8; 1024];
            let n = sock.read(&mut b).await.unwrap();
            assert!(n > 0);
            rest.extend_from_slice(&b[..n]);
        }
        body.extend_from_slice(&rest[pos..pos + size]);
        pos += size + 2;
    }
    (head, body)
}

async fn run_streaming_upload_suite<B: HttpClientBackend>() {
    // 1. Multi-chunk POST -> 200 OK
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let (head, body) = read_chunked_request_from_socket(&mut sock).await;
        assert!(head.starts_with("POST /cmaf/v1/live/cam HTTP/1.1\r\n"));
        assert!(
            head.to_ascii_lowercase()
                .contains("transfer-encoding: chunked")
        );
        assert!(head.contains("Authorization: Bearer tok"));
        assert_eq!(&body, b"chunk-one-chunk-two");
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
    });

    let url = Url::parse(&format!("http://{addr}/cmaf/v1/live/cam")).unwrap();
    let cfg = HttpClientConfig {
        auth: Some(ClientAuth::Bearer {
            token: "tok".into(),
        }),
        ..Default::default()
    };
    let client = HttpClient::<B>::new(cfg, &url).unwrap();
    let tap = Arc::new(Mutex::new(MemoryTap::new()));
    let (_, mut upload) = client
        .start_streaming_upload_with_tap(&url, HttpMethod::Post, Vec::new(), tap)
        .await
        .unwrap();
    assert!(
        upload
            .write_chunk(Bytes::from_static(b"chunk-one-"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        upload
            .write_chunk(Bytes::from_static(b"chunk-two"))
            .await
            .unwrap()
            .is_none()
    );
    let (head, resp_body) = upload.finish().await.unwrap();
    assert_eq!(head.status, 200);
    assert_eq!(&resp_body[..], b"ok");
    server.await.unwrap();

    // 2. CredentialScope rejects cross-origin upload target without dialing.
    let cross_origin = Url::parse("http://127.0.0.1:9999/cmaf/v1/live/other").unwrap();
    let tap2 = Arc::new(Mutex::new(MemoryTap::new()));
    assert!(
        client
            .start_streaming_upload_with_tap(&cross_origin, HttpMethod::Post, Vec::new(), tap2)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn test_native_streaming_chunked_upload() {
    run_streaming_upload_suite::<native::NativeHttp1Backend>().await;
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn test_hyper_streaming_chunked_upload() {
    run_streaming_upload_suite::<hyper_backend::HyperHttpBackend>().await;
}
