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

fn parse_answer_ice_and_port(answer_sdp: &str) -> (String, String, u16) {
    let mut ufrag = None;
    let mut pwd = None;
    let mut port = None;
    for line in answer_sdp.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("a=ice-ufrag:") {
            ufrag = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("a=ice-pwd:") {
            pwd = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("a=candidate:") {
            let parts: Vec<&str> = v.split_whitespace().collect();
            if parts.len() >= 6 {
                port = parts[5].parse::<u16>().ok();
            }
        }
    }
    (
        ufrag.expect("answer a=ice-ufrag"),
        pwd.expect("answer a=ice-pwd"),
        port.expect("answer a=candidate port"),
    )
}

fn offer_with_fingerprint(fingerprint: &str) -> String {
    SAMPLE_OFFER.replace(
        "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99",
        fingerprint,
    )
}

async fn establish_ice_dtls_srtp_client(
    server_udp_port: u16,
    server_ufrag: &str,
    server_pwd: &str,
    client_ufrag: &str,
    client_cert: webrtc_server::cert::ServerCertificate,
) -> (tokio::net::UdpSocket, webrtc_server::srtp::SrtpContextPair) {
    use std::time::Instant;
    use stun_formats::{
        attributes::rfc8489::Username, builder::MessageBuilder, header::TransactionId,
    };
    use webrtc_server::{dtls::DtlsSession, srtp::SrtpContextPair};

    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = format!("127.0.0.1:{}", server_udp_port);
    sock.connect(&server_addr).await.unwrap();

    // 1. STUN Binding Request
    let stun_req = MessageBuilder::new()
        .binding()
        .request()
        .transaction_id(TransactionId::new_random())
        .attr(&Username(format!("{}:{}", server_ufrag, client_ufrag)))
        .unwrap()
        .with_short_term_integrity(server_pwd)
        .with_fingerprint()
        .build()
        .unwrap()
        .encode()
        .unwrap();
    sock.send(&stun_req).await.unwrap();

    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(2), sock.recv(&mut buf))
        .await
        .expect("STUN response timeout")
        .unwrap();
    assert!(stun_formats::message::Message::verify_fingerprint(
        &buf[..n]
    ));
    assert!(stun_formats::message::Message::verify_integrity(
        &buf[..n],
        server_pwd.as_bytes()
    ));

    // 2. DTLS 1.2 client handshake
    sleep(Duration::from_millis(10)).await;
    let mut dtls = DtlsSession::new_client(client_cert.dtls_cert).unwrap();
    let first = dtls.handle_timeout(Instant::now()).unwrap();
    for pkt in first.outgoing_packets {
        sock.send(&pkt).await.unwrap();
    }

    let mut srtp_keys = None;
    for _ in 0..32 {
        let n = tokio::time::timeout(Duration::from_secs(2), sock.recv(&mut buf))
            .await
            .expect("DTLS recv timeout")
            .unwrap();
        let res = dtls.handle_packet(&buf[..n]).unwrap();
        for pkt in res.outgoing_packets {
            sock.send(&pkt).await.unwrap();
        }
        if let Some(k) = res.srtp_keys {
            srtp_keys = Some(k);
        }
        if dtls.is_connected() && srtp_keys.is_some() {
            break;
        }
    }

    let (km, profile) = srtp_keys.expect("client exported SRTP keys");
    let srtp = SrtpContextPair::from_dtls_keying_material(&km, profile, false).unwrap();
    (sock, srtp)
}

#[tokio::test]
async fn test_whip_to_whep_full_media_plane_opus_loopback() {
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
    sleep(Duration::from_millis(50)).await;

    // 1. WHIP publish handshake
    let whip_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let whip_offer = offer_with_fingerprint(&whip_cert.sha256_fingerprint);
    let (status, _, whip_answer) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/media",
        Some("application/sdp"),
        &whip_offer,
    )
    .await;
    assert_eq!(status, 201);
    let (whip_ufrag, whip_pwd, udp_port) = parse_answer_ice_and_port(&whip_answer);

    // 2. Establish WHIP UDP ICE + DTLS + SRTP
    let (whip_sock, mut whip_srtp) =
        establish_ice_dtls_srtp_client(udp_port, &whip_ufrag, &whip_pwd, "e2eUfrag", whip_cert)
            .await;

    // 3. Push an Opus RTP packet over SRTP so StreamCenter sees audio track
    let opus_payload = b"OPUS_FRAME_TEST_PAYLOAD_123456";
    let mut rtp = vec![
        0x80, 111, // V=2, PT=111 (Opus)
        0x00, 0x01, // seq=1
        0x00, 0x00, 0x03, 0xc0, // ts=960
        0x11, 0x22, 0x33, 0x44, // SSRC
    ];
    rtp.extend_from_slice(opus_payload);
    let protected = whip_srtp.outbound.protect_rtp(&rtp).unwrap();
    whip_sock.send(&protected).await.unwrap();
    sleep(Duration::from_millis(50)).await;

    // 4. WHEP subscribe handshake
    let whep_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let whep_offer = offer_with_fingerprint(&whep_cert.sha256_fingerprint);
    let (status, _, whep_answer) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/media",
        Some("application/sdp"),
        &whep_offer,
    )
    .await;
    assert_eq!(status, 201);
    let (whep_ufrag, whep_pwd, whep_udp_port) = parse_answer_ice_and_port(&whep_answer);
    assert_eq!(whep_udp_port, udp_port);

    // 5. Establish WHEP UDP ICE + DTLS + SRTP
    let (whep_sock, mut whep_srtp) =
        establish_ice_dtls_srtp_client(udp_port, &whep_ufrag, &whep_pwd, "e2eUfrag", whep_cert)
            .await;

    // 6. Stream Opus RTP packets from WHIP (passing MixQueue's 500ms drain window)
    //    and verify WHEP receives & decrypts the exact Opus payload!
    let opus_payload_2 = b"OPUS_LIVE_E2E_VERIFIED_987654";
    let sender_task = tokio::spawn(async move {
        for i in 2u16..=65u16 {
            let mut pkt = vec![
                0x80,
                111, // V=2, PT=111 (Opus)
                (i >> 8) as u8,
                (i & 0xFF) as u8,
                0,
                0,
                0,
                0, // ts filled below
                0x11,
                0x22,
                0x33,
                0x44, // SSRC
            ];
            let ts = (i as u32) * 960;
            pkt[4..8].copy_from_slice(&ts.to_be_bytes());
            pkt.extend_from_slice(opus_payload_2);
            let protected = whip_srtp.outbound.protect_rtp(&pkt).unwrap();
            let _ = whip_sock.send(&protected).await;
            sleep(Duration::from_millis(5)).await;
        }
    });

    // Receive SRTP packet on WHEP client (skip any RTCP packets if any)
    let mut buf = vec![0u8; 4096];
    let mut received_payload = None;
    for _ in 0..30 {
        let n = tokio::time::timeout(Duration::from_secs(3), whep_sock.recv(&mut buf))
            .await
            .expect("WHEP SRTP recv timeout")
            .unwrap();
        let pkt = &buf[..n];
        // RFC 5761: skip RTCP (second byte 192..=223)
        if pkt.len() >= 2 && (192..=223).contains(&pkt[1]) {
            continue;
        }
        let decrypted = whep_srtp.inbound.unprotect_rtp(pkt).unwrap();
        let has_padding = (decrypted[0] & 0x20) != 0;
        let payload_end = if has_padding {
            decrypted.len() - (*decrypted.last().unwrap() as usize)
        } else {
            decrypted.len()
        };
        if payload_end > 12 && &decrypted[12..payload_end] == opus_payload_2 {
            received_payload = Some(decrypted[12..payload_end].to_vec());
            break;
        }
    }

    sender_task.abort();
    assert_eq!(received_payload.as_deref(), Some(opus_payload_2.as_slice()));
}

#[tokio::test]
async fn test_observability_endpoints_and_topology_e2e() {
    use observability::ObservabilityHub;
    use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

    let (hub, event_layer) = ObservabilityHub::with_defaults();
    let _ = hub.install_prometheus_recorder();
    let _ = tracing_subscriber::registry().with(event_layer).try_init();

    let mut stream_center = StreamCenter::with_observability(hub.clone());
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
    .unwrap()
    .with_observability(hub.clone());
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
    )
    .with_observability(hub);
    tokio::spawn(async move {
        let _ = http_server.serve_with_listener(listener).await;
    });
    sleep(Duration::from_millis(50)).await;

    // 1. Publish WHIP + subscribe WHEP
    let (code, whip_head, _) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/obs_e2e",
        Some("application/sdp"),
        SAMPLE_OFFER,
    )
    .await;
    assert_eq!(code, 201);
    let whip_loc = whip_head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .starts_with("location:")
                .then(|| l.split_once(':').unwrap().1.trim().to_string())
        })
        .unwrap();
    let whip_id = whip_loc.rsplit('/').next().unwrap();

    let (code, whep_head, _) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/obs_e2e",
        Some("application/sdp"),
        SAMPLE_OFFER,
    )
    .await;
    assert_eq!(code, 201);
    let whep_loc = whep_head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .starts_with("location:")
                .then(|| l.split_once(':').unwrap().1.trim().to_string())
        })
        .unwrap();
    let whep_id = whep_loc.rsplit('/').next().unwrap();

    // 2. Verify /metrics (Prometheus text)
    let (code, _, prom_body) = send_http_request(http_port, "GET", "/metrics", None, "").await;
    assert_eq!(code, 200);
    assert!(prom_body.contains("yams_webrtc_signaling_requests_total"));
    assert!(prom_body.contains("yams_streams_active"));

    // 3. Verify /rest/v1/overview
    let (code, _, ov_body) =
        send_http_request(http_port, "GET", "/rest/v1/overview", None, "").await;
    assert_eq!(code, 200);
    let ov: serde_json::Value = serde_json::from_str(&ov_body).unwrap();
    assert_eq!(ov["active_nodes_by_kind"]["stream"], 1);
    assert_eq!(ov["active_nodes_by_kind"]["webrtc_session"], 2);

    // 4. Verify /rest/v1/streams/live/obs_e2e topology links publisher & subscriber session_ids
    let (code, _, stream_body) =
        send_http_request(http_port, "GET", "/rest/v1/streams/live/obs_e2e", None, "").await;
    assert_eq!(code, 200);
    let stream_rep: serde_json::Value = serde_json::from_str(&stream_body).unwrap();
    assert_eq!(
        stream_rep["snapshot"]["topology"]["publisher"]["session_id"],
        whip_id
    );
    assert_eq!(
        stream_rep["snapshot"]["topology"]["subscribers"][0]["session_id"],
        whep_id
    );

    // 5. Verify /rest/v1/sessions/{whip_id}
    let (code, _, sess_body) = send_http_request(
        http_port,
        "GET",
        &format!("/rest/v1/sessions/{whip_id}"),
        None,
        "",
    )
    .await;
    assert_eq!(code, 200);
    let sess_rep: serde_json::Value = serde_json::from_str(&sess_body).unwrap();
    assert_eq!(sess_rep["snapshot"]["role"], "whip_publish");
    assert_eq!(sess_rep["lifecycle"]["state"], "active");

    // 6. Verify /rest/v1/events
    let (code, _, ev_body) = send_http_request(http_port, "GET", "/rest/v1/events", None, "").await;
    assert_eq!(code, 200);
    let events: serde_json::Value = serde_json::from_str(&ev_body).unwrap();
    assert!(events.as_array().is_some_and(|arr| !arr.is_empty()));

    // 7. DELETE WHIP session and verify post-mortem RecentClosedRing lookup!
    let (code, _, _) = send_http_request(http_port, "DELETE", &whip_loc, None, "").await;
    assert_eq!(code, 200);
    sleep(Duration::from_millis(50)).await;

    let (code, _, closed_body) = send_http_request(
        http_port,
        "GET",
        &format!("/rest/v1/sessions/{whip_id}"),
        None,
        "",
    )
    .await;
    assert_eq!(code, 200);
    let closed_rep: serde_json::Value = serde_json::from_str(&closed_body).unwrap();
    assert_eq!(closed_rep["lifecycle"]["state"], "closed");
    assert_eq!(closed_rep["lifecycle"]["reason"], "client_delete");
}

async fn send_http_request_with_auth(
    port: u16,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    authorization: Option<&str>,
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
    if let Some(auth) = authorization {
        req.push_str(&format!("Authorization: {auth}\r\n"));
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

#[derive(Debug)]
struct StaticBearerAuth {
    expected_token: String,
    forbidden_token: String,
}

impl server_utils::auth::AuthMiddleware for StaticBearerAuth {
    fn authenticate<'a>(
        &'a self,
        request: &'a server_utils::auth::AuthRequest,
    ) -> server_utils::auth::AuthFuture<'a> {
        let decision = match &request.credential {
            server_utils::auth::AuthCredential::Bearer(tok) if tok == &self.expected_token => {
                server_utils::auth::AuthDecision::Allow
            }
            server_utils::auth::AuthCredential::Bearer(tok) if tok == &self.forbidden_token => {
                server_utils::auth::AuthDecision::forbidden("insufficient scope")
            }
            _ => server_utils::auth::AuthDecision::unauthorized("missing or invalid bearer token"),
        };
        Box::pin(async move { decision })
    }
}

#[tokio::test]
async fn test_whip_whep_phase1_conflict_link_headers_and_auth_middleware() {
    use server_utils::contracts::webrtc::IceServerConfig;
    use std::sync::Arc;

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
    let auth = Arc::new(StaticBearerAuth {
        expected_token: "secret-ok".to_string(),
        forbidden_token: "secret-readonly".to_string(),
    });
    let http_server = HttpServer::new(
        HttpServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: http_port,
            workers: 2,
        },
        sc_tx,
        service_bus,
    )
    .with_auth(auth)
    .with_ice_servers(vec![IceServerConfig::stun("stun:stun.example.net:3478")]);
    tokio::spawn(async move {
        let _ = http_server.serve_with_listener(listener).await;
    });

    sleep(Duration::from_millis(80)).await;

    // 1. OPTIONS preflight does not require auth and exposes Link + ICE server header
    let (code, head, _) = send_http_request_with_auth(
        http_port,
        "OPTIONS",
        "/webrtc/v1/whip/live/p1",
        None,
        None,
        "",
    )
    .await;
    assert_eq!(code, 204);
    let lower_head = head.to_ascii_lowercase();
    assert!(lower_head.contains("access-control-expose-headers: location, etag, link"));
    assert!(
        head.contains("link: <stun:stun.example.net:3478>; rel=\"ice-server\"")
            || head.contains("Link: <stun:stun.example.net:3478>; rel=\"ice-server\"")
    );

    // 2. Missing Bearer token -> 401 Unauthorized + WWW-Authenticate: Bearer
    let (code, head, _) = send_http_request_with_auth(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/p1",
        Some("application/sdp"),
        None,
        SAMPLE_OFFER,
    )
    .await;
    assert_eq!(code, 401);
    assert!(
        head.to_ascii_lowercase()
            .contains("www-authenticate: bearer")
    );

    // 3. Forbidden token -> 403 Forbidden
    let (code, _, _) = send_http_request_with_auth(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/p1",
        Some("application/sdp"),
        Some("Bearer secret-readonly"),
        SAMPLE_OFFER,
    )
    .await;
    assert_eq!(code, 403);

    // 4. Valid Bearer token -> 201 Created + Link header
    let (code, head, _) = send_http_request_with_auth(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/p1",
        Some("application/sdp"),
        Some("Bearer secret-ok"),
        SAMPLE_OFFER,
    )
    .await;
    assert_eq!(code, 201);
    assert!(
        head.to_ascii_lowercase()
            .contains("link: <stun:stun.example.net:3478>; rel=\"ice-server\"")
    );

    // 5. Duplicate WHIP publish to same app/stream -> 409 Conflict
    let (code, _, _) = send_http_request_with_auth(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/p1",
        Some("application/sdp"),
        Some("Bearer secret-ok"),
        SAMPLE_OFFER,
    )
    .await;
    assert_eq!(code, 409);

    // 6. WHEP play -> 201 Created + a=msid in Answer SDP
    let (code, _, whep_body) = send_http_request_with_auth(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/p1",
        Some("application/sdp"),
        Some("Bearer secret-ok"),
        SAMPLE_OFFER,
    )
    .await;
    assert_eq!(code, 201);
    assert!(whep_body.contains("a=msid:"));
}
