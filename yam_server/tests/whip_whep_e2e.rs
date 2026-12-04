use std::net::{IpAddr, Ipv4Addr};

use http_server::{config::HttpServerConfig, server::HttpServer};
use server_utils::service_bus::ServiceBus;
use stream_center::stream_center::StreamCenter;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Duration, sleep},
};
use webrtc_server::{config::WebRtcServerConfig, server::WebRtcServer};

const SAMPLE_OFFER: &str = "\
v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 102\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:e2eUfrag\r\n\
a=ice-pwd:e2ePassword1234567890123\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:102 H264/90000\r\n\
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:e2eUfrag\r\n\
a=ice-pwd:e2ePassword1234567890123\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:1\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:111 opus/48000/2\r\n";

async fn send_http_request(
    port: u16,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: &str,
) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(ct) = content_type {
        req.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);

    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp_bytes = Vec::new();
    stream.read_to_end(&mut resp_bytes).await.unwrap();
    let resp_str = String::from_utf8(resp_bytes).unwrap();
    let (head, resp_body) = resp_str.split_once("\r\n\r\n").unwrap();
    let status_line = head.lines().next().unwrap();
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status_code, head.to_string(), resp_body.to_string())
}

#[test]
fn test_example_config_parses_webrtc_section() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let path = format!("{}/../config/config.example.ini", manifest_dir);
    let cfg = yam_server::config::AppConfig::new(Some(path)).unwrap();
    cfg.validate().unwrap();
}

#[tokio::test]
async fn test_whip_whep_http_signaling_end_to_end() {
    let mut stream_center = StreamCenter::new();
    let sc_tx = stream_center.get_event_sender();
    tokio::spawn(async move {
        let _ = stream_center.run().await;
    });

    let service_bus = ServiceBus::new();

    let webrtc_server = WebRtcServer::new(
        WebRtcServerConfig {
            enable: true,
            address: "127.0.0.1".to_string(),
            port: 0,
            candidate_ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            ice_timeout_ms: 10_000,
        },
        sc_tx.clone(),
        service_bus.clone(),
    )
    .unwrap();
    tokio::spawn(async move {
        let _ = webrtc_server.run().await;
    });

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let http_port = listener.local_addr().unwrap().port();
    let http_server = HttpServer::new(
        HttpServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: http_port,
            workers: 2,
        },
        sc_tx,
        service_bus,
    );
    tokio::spawn(async move {
        let _ = http_server.serve_with_listener(listener).await;
    });

    // Wait briefly for WebRtcServer to register ServiceBus handlers
    sleep(Duration::from_millis(50)).await;

    // 1. CORS preflight
    let (status, headers, _) =
        send_http_request(http_port, "OPTIONS", "/webrtc/v1/whip/live/e2e", None, "").await;
    assert_eq!(status, 204);
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("access-control-allow-origin: *")
    );

    // 2. WHIP publish
    let (status, headers, answer_sdp) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/e2e",
        Some("application/sdp"),
        SAMPLE_OFFER,
    )
    .await;
    assert_eq!(status, 201);
    assert!(answer_sdp.contains("a=ice-lite"));
    assert!(answer_sdp.contains("a=recvonly"));
    assert!(answer_sdp.contains("a=setup:passive"));

    let location = headers
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("location") {
                Some(v.trim().to_string())
            } else {
                None
            }
        })
        .expect("Location header present");
    assert!(location.starts_with("/webrtc/v1/resource/"));

    // 3. WHEP play on the published stream
    let (status, _headers, whep_answer) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/e2e",
        Some("application/sdp"),
        SAMPLE_OFFER,
    )
    .await;
    assert_eq!(status, 201);
    assert!(whep_answer.contains("a=sendonly"));
    assert!(whep_answer.contains("a=ssrc:"));

    // 4. PATCH returns 405 Method Not Allowed (non-trickle RFC 9725)
    let (status, headers, _) = send_http_request(
        http_port,
        "PATCH",
        &location,
        Some("application/trickle-ice-sdpfrag"),
        "",
    )
    .await;
    assert_eq!(status, 405);
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("allow: delete, options")
    );

    // 5. DELETE removes session, second DELETE returns 404
    let (status, _, _) = send_http_request(http_port, "DELETE", &location, None, "").await;
    assert_eq!(status, 200);

    let (status, _, _) = send_http_request(http_port, "DELETE", &location, None, "").await;
    assert_eq!(status, 404);
}
