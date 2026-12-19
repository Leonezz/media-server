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

#[tokio::test(start_paused = true)]
async fn upload_idle_deadline_follows_partial_writes_and_stops_at_last_write() {
    use tokio::time::{Duration, Instant, sleep};

    let progress = super::UploadProgress::default();
    let idle = Duration::from_secs(1);
    let start = Instant::now();
    let mut accepted = 0;
    let result = progress
        .timeout(idle, async {
            for _ in 0..4 {
                sleep(Duration::from_millis(750)).await;
                progress.note_write();
                accepted += 1;
            }
            std::future::pending::<()>().await;
        })
        .await;
    assert!(result.is_err());
    assert_eq!(accepted, 4);
    assert_eq!(start.elapsed(), Duration::from_secs(4));
    // A new operation has its own budget even if the previous write is old.
    progress
        .timeout(idle, sleep(Duration::from_millis(750)))
        .await
        .unwrap();
}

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
        Err(ClientUtilsError::HttpProtocol(
            crate::errors::HttpProtocolError::AmbiguousLocation
        ))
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

async fn read_request_head_from_socket(sock: &mut tokio::net::TcpStream) -> String {
    let mut raw = Vec::new();
    loop {
        let mut b = [0u8; 512];
        let n = sock.read(&mut b).await.unwrap();
        assert!(n > 0, "unexpected EOF before request headers");
        raw.extend_from_slice(&b[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            return String::from_utf8_lossy(&raw[..pos + 4]).into_owned();
        }
    }
}

async fn run_streaming_upload_expect_redirect_auth_and_early_reject_suite<B: HttpClientBackend>() {
    // 1. 307 Redirect -> 401 Basic Challenge -> 100 Continue -> chunked body -> 200 OK
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        // Attempt 1: 307 Temporary Redirect before body
        let (mut s1, _) = listener.accept().await.unwrap();
        let h1 = read_request_head_from_socket(&mut s1).await;
        assert!(h1.starts_with("POST /cmaf/start HTTP/1.1\r\n"));
        assert!(h1.to_ascii_lowercase().contains("expect: 100-continue"));
        s1.write_all(
            b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /cmaf/v1/live/cam\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        drop(s1);

        // Attempt 2: 401 Basic Challenge before body
        let (mut s2, _) = listener.accept().await.unwrap();
        let h2 = read_request_head_from_socket(&mut s2).await;
        assert!(h2.starts_with("POST /cmaf/v1/live/cam HTTP/1.1\r\n"));
        assert!(!h2.to_ascii_lowercase().contains("authorization:"));
        s2.write_all(
            b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"cmaf\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        drop(s2);

        // Attempt 3: Authenticated -> 100 Continue -> receive chunks -> 201 Created
        let (mut s3, _) = listener.accept().await.unwrap();
        let h3 = read_request_head_from_socket(&mut s3).await;
        assert!(h3.starts_with("POST /cmaf/v1/live/cam HTTP/1.1\r\n"));
        assert!(h3.contains("Authorization: Basic "));
        s3.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .await
            .unwrap();
        // Now read the chunked body after 100 Continue
        let mut rest = Vec::new();
        let mut body = Vec::new();
        let mut pos = 0usize;
        loop {
            while rest[pos..].windows(2).position(|w| w == b"\r\n").is_none() {
                let mut b = [0u8; 512];
                let n = s3.read(&mut b).await.unwrap();
                assert!(n > 0);
                rest.extend_from_slice(&b[..n]);
            }
            let crlf = pos + rest[pos..].windows(2).position(|w| w == b"\r\n").unwrap();
            let size =
                usize::from_str_radix(std::str::from_utf8(&rest[pos..crlf]).unwrap().trim(), 16)
                    .unwrap();
            pos = crlf + 2;
            if size == 0 {
                while rest.len() < pos + 2 {
                    let mut b = [0u8; 512];
                    let n = s3.read(&mut b).await.unwrap();
                    assert!(n > 0);
                    rest.extend_from_slice(&b[..n]);
                }
                break;
            }
            while rest.len() < pos + size + 2 {
                let mut b = [0u8; 512];
                let n = s3.read(&mut b).await.unwrap();
                assert!(n > 0);
                rest.extend_from_slice(&b[..n]);
            }
            body.extend_from_slice(&rest[pos..pos + size]);
            pos += size + 2;
        }
        assert_eq!(&body, b"moov+moof+mdat");
        s3.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 4\r\n\r\nlive")
            .await
            .unwrap();
    });

    let start_url = Url::parse(&format!("http://{addr}/cmaf/start")).unwrap();
    let cfg = HttpClientConfig {
        auth: Some(ClientAuth::UsernamePassword {
            username: "pub".into(),
            password: "secret".into(),
        }),
        ..Default::default()
    };
    let client = HttpClient::<B>::new(cfg, &start_url).unwrap();
    let tap = Arc::new(Mutex::new(MemoryTap::new()));
    let (final_url, mut upload) = client
        .start_streaming_upload_with_tap(&start_url, HttpMethod::Post, Vec::new(), tap)
        .await
        .unwrap();
    assert_eq!(final_url.path(), "/cmaf/v1/live/cam");
    assert!(upload.early_response().is_none());
    assert!(
        upload
            .write_chunk(Bytes::from_static(b"moov+"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        upload
            .write_chunk(Bytes::from_static(b"moof+mdat"))
            .await
            .unwrap()
            .is_none()
    );
    let (head, body) = upload.finish().await.unwrap();
    assert_eq!(head.status, 201);
    assert_eq!(&body[..], b"live");
    server.await.unwrap();

    // 2. Immediate 403 Forbidden before 100 Continue -> exposed immediately via early_response()
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let server2 = tokio::spawn(async move {
        let (mut sock, _) = listener2.accept().await.unwrap();
        let _ = read_request_head_from_socket(&mut sock).await;
        sock.write_all(
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndenied",
        )
        .await
        .unwrap();
    });
    let url2 = Url::parse(&format!("http://{addr2}/cmaf/v1/live/forbidden")).unwrap();
    let client2 = HttpClient::<B>::new(HttpClientConfig::default(), &url2).unwrap();
    let (_, mut upload2) = client2
        .start_streaming_upload_with_tap(
            &url2,
            HttpMethod::Post,
            Vec::new(),
            Arc::new(Mutex::new(MemoryTap::new())),
        )
        .await
        .unwrap();
    assert_eq!(upload2.early_response().map(|h| h.status), Some(403));
    assert_eq!(
        upload2
            .write_chunk(Bytes::from_static(b"ignored"))
            .await
            .unwrap()
            .map(|h| h.status),
        Some(403)
    );
    let (head2, body2) = upload2.finish().await.unwrap();
    assert_eq!(head2.status, 403);
    assert_eq!(&body2[..], b"denied");
    server2.await.unwrap();

    // 3. Mid-stream 409 Conflict after 100 Continue + first chunk (server rejects WITHOUT draining
    //    subsequent chunks and WITHOUT immediately closing, then closes): write_chunk & finish must
    //    harvest 409 on both backends without waiting for BrokenPipe or losing 409 behind conn_err!
    for close_immediately in [false, true] {
        let listener3 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr3 = listener3.local_addr().unwrap();
        let server3 = tokio::spawn(async move {
            let (mut sock, _) = listener3.accept().await.unwrap();
            let _ = read_request_head_from_socket(&mut sock).await;
            sock.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                .await
                .unwrap();
            // Read the first chunk (`ftyp+moov`), then reject with 409 Conflict.
            let mut buf = [0u8; 256];
            let n = sock.read(&mut buf).await.unwrap();
            assert!(n > 0);
            sock.write_all(
                b"HTTP/1.1 409 Conflict\r\nContent-Length: 8\r\nConnection: close\r\n\r\nconflict",
            )
            .await
            .unwrap();
            sock.flush().await.unwrap();
            if !close_immediately {
                // Keep socket open briefly to verify client detects 409 via readable response
                // polling without needing BrokenPipe!
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            }
        });

        let url3 = Url::parse(&format!("http://{addr3}/cmaf/v1/live/taken")).unwrap();
        let client3 = HttpClient::<B>::new(HttpClientConfig::default(), &url3).unwrap();
        let (_, mut upload3) = client3
            .start_streaming_upload_with_tap(
                &url3,
                HttpMethod::Post,
                Vec::new(),
                Arc::new(Mutex::new(MemoryTap::new())),
            )
            .await
            .unwrap();

        let mut saw_status = None;
        for _ in 0..8 {
            if let Some(early) = upload3
                .write_chunk(Bytes::from_static(b"fragment-bytes"))
                .await
                .unwrap()
            {
                saw_status = Some(early.status);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let (final_head, final_body) = upload3.finish().await.unwrap();
        assert_eq!(saw_status.unwrap_or(final_head.status), 409);
        assert_eq!(final_head.status, 409);
        assert_eq!(&final_body[..], b"conflict");
        server3.await.unwrap();
    }

    // 4. Truncated response body on finish() must propagate error on BOTH backends.
    let listener4 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr4 = listener4.local_addr().unwrap();
    let server4 = tokio::spawn(async move {
        let (mut sock, _) = listener4.accept().await.unwrap();
        let _ = read_request_head_from_socket(&mut sock).await;
        sock.write_all(b"HTTP/1.1 409 Conflict\r\nContent-Length: 50\r\n\r\nshort")
            .await
            .unwrap();
    });
    let url4 = Url::parse(&format!("http://{addr4}/cmaf/v1/live/trunc")).unwrap();
    let client4 = HttpClient::<B>::new(HttpClientConfig::default(), &url4).unwrap();
    let (_, upload4) = client4
        .start_streaming_upload_with_tap(
            &url4,
            HttpMethod::Post,
            Vec::new(),
            Arc::new(Mutex::new(MemoryTap::new())),
        )
        .await
        .unwrap();
    assert!(upload4.finish().await.is_err());
    server4.await.unwrap();
}

#[tokio::test]
async fn test_native_streaming_upload_expect_redirect_auth_and_early_reject() {
    run_streaming_upload_expect_redirect_auth_and_early_reject_suite::<native::NativeHttp1Backend>(
    )
    .await;
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn test_hyper_streaming_upload_expect_redirect_auth_and_early_reject() {
    run_streaming_upload_expect_redirect_auth_and_early_reject_suite::<
        hyper_backend::HyperHttpBackend,
    >()
    .await;
}
