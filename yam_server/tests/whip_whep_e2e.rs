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
            ..Default::default()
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

    let etag = headers
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("etag") {
                Some(v.trim().to_string())
            } else {
                None
            }
        })
        .expect("ETag header present");

    // 4. PATCH Trickle ICE returns 204 No Content; unsupported Content-Type returns 415;
    //    ICE Restart enforces 428 / 412 / 200 OK with rotated ETag.
    let trickle_frag = "m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:0\r\na=candidate:1 1 udp 2130706431 127.0.0.1 54321 typ host\r\n";
    let (status, _, _) = send_http_request(
        http_port,
        "PATCH",
        &location,
        Some("application/trickle-ice-sdpfrag"),
        trickle_frag,
    )
    .await;
    assert_eq!(status, 204);

    let (status, _, _) = send_http_request(
        http_port,
        "PATCH",
        &location,
        Some("text/plain"),
        trickle_frag,
    )
    .await;
    assert_eq!(status, 415);

    let restart_frag = "a=ice-ufrag:newRemUfrag\r\na=ice-pwd:newRemPassword123456789012\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:0\r\n";
    // Missing If-Match -> 428 Precondition Required
    let (status, _, _) = send_http_request(
        http_port,
        "PATCH",
        &location,
        Some("application/trickle-ice-sdpfrag"),
        restart_frag,
    )
    .await;
    assert_eq!(status, 428);

    // Wildcard If-Match: * -> 412 Precondition Failed
    let (status, _, _) = send_http_request_with_headers(
        http_port,
        "PATCH",
        &location,
        Some("application/trickle-ice-sdpfrag"),
        &[("If-Match", "*")],
        restart_frag,
    )
    .await;
    assert_eq!(status, 412);

    // Matching If-Match -> 200 OK + new ETag
    let (status, restart_headers, restart_body) = send_http_request_with_headers(
        http_port,
        "PATCH",
        &location,
        Some("application/trickle-ice-sdpfrag"),
        &[("If-Match", &etag)],
        restart_frag,
    )
    .await;
    assert_eq!(status, 200);
    assert!(restart_body.contains("a=ice-ufrag:"));
    assert!(
        restart_headers
            .to_ascii_lowercase()
            .contains("content-type: application/trickle-ice-sdpfrag")
    );
    assert!(!restart_headers.contains(&etag));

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
            if parts.len() >= 6 && parts[2].eq_ignore_ascii_case("udp") && port.is_none() {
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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

async fn send_http_request_with_headers(
    port: u16,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    extra_headers: &[(&str, &str)],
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
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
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

fn extract_header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        if k.eq_ignore_ascii_case(name) {
            Some(v.trim().to_string())
        } else {
            None
        }
    })
}

fn parse_answer_tcp_port(sdp: &str) -> u16 {
    for line in sdp.lines() {
        if let Some(v) = line.trim().strip_prefix("a=candidate:") {
            let parts: Vec<&str> = v.split_whitespace().collect();
            if parts.len() >= 6 && parts[2].eq_ignore_ascii_case("tcp") {
                return parts[5].parse::<u16>().expect("valid tcp port");
            }
        }
    }
    panic!("missing TCP candidate in SDP:\n{sdp}");
}

fn extract_rtp_payload(decrypted: &[u8]) -> &[u8] {
    if decrypted.len() < 12 {
        return &[];
    }
    let cc = (decrypted[0] & 0x0F) as usize;
    let has_ext = (decrypted[0] & 0x10) != 0;
    let has_padding = (decrypted[0] & 0x20) != 0;
    let mut offset = 12 + cc * 4;
    if has_ext {
        if decrypted.len() < offset + 4 {
            return &[];
        }
        let ext_words = u16::from_be_bytes([decrypted[offset + 2], decrypted[offset + 3]]) as usize;
        offset += 4 + ext_words * 4;
    }
    let end = if has_padding {
        let pad_len = *decrypted.last().unwrap_or(&0) as usize;
        decrypted.len().saturating_sub(pad_len)
    } else {
        decrypted.len()
    };
    if offset <= end && end <= decrypted.len() {
        &decrypted[offset..end]
    } else {
        &[]
    }
}

#[tokio::test]
async fn test_zero_downtime_ice_restart_during_live_media() {
    use observability::ObservabilityHub;
    use stun_formats::{
        attributes::{
            rfc8445::{IceControlling, UseCandidate},
            rfc8489::Username,
        },
        builder::MessageBuilder,
        header::TransactionId,
    };

    let (hub, _layer) = ObservabilityHub::with_defaults();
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
            ..Default::default()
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

    // 1. Establish WHIP publisher
    let whip_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let whip_offer = offer_with_fingerprint(&whip_cert.sha256_fingerprint);
    let (status, whip_head, whip_answer) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/restart_stream",
        Some("application/sdp"),
        &whip_offer,
    )
    .await;
    assert_eq!(status, 201);
    let whip_loc = extract_header(&whip_head, "location").unwrap();
    let whip_id = whip_loc.rsplit('/').next().unwrap().to_string();
    let whip_etag = extract_header(&whip_head, "etag").unwrap();
    let (whip_ufrag, whip_pwd, udp_port) = parse_answer_ice_and_port(&whip_answer);

    let (whip_sock_1, mut whip_srtp) =
        establish_ice_dtls_srtp_client(udp_port, &whip_ufrag, &whip_pwd, "e2eUfrag", whip_cert)
            .await;

    // Seed initial Opus packet
    let mut seed_rtp = vec![
        0x80, 111, 0x00, 0x01, 0x00, 0x00, 0x03, 0xc0, 0x11, 0x22, 0x33, 0x44,
    ];
    seed_rtp.extend_from_slice(b"SEED_OPUS");
    whip_sock_1
        .send(&whip_srtp.outbound.protect_rtp(&seed_rtp).unwrap())
        .await
        .unwrap();
    sleep(Duration::from_millis(40)).await;

    // 2. Establish WHEP subscriber
    let whep_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let whep_offer = offer_with_fingerprint(&whep_cert.sha256_fingerprint);
    let (status, _, whep_answer) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/restart_stream",
        Some("application/sdp"),
        &whep_offer,
    )
    .await;
    assert_eq!(status, 201);
    let (whep_ufrag, whep_pwd, _) = parse_answer_ice_and_port(&whep_answer);
    let (whep_sock, mut whep_srtp) =
        establish_ice_dtls_srtp_client(udp_port, &whep_ufrag, &whep_pwd, "e2eUfrag", whep_cert)
            .await;

    // 3. Trigger ICE Restart on WHIP session via PATCH
    let restart_frag = "a=ice-ufrag:restartedClientUfrag\r\na=ice-pwd:restartedClientPassword123456\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:1\r\n";
    let (status, restart_head, restart_body) = send_http_request_with_headers(
        http_port,
        "PATCH",
        &whip_loc,
        Some("application/trickle-ice-sdpfrag"),
        &[("If-Match", &whip_etag)],
        restart_frag,
    )
    .await;
    assert_eq!(status, 200);
    let new_etag = extract_header(&restart_head, "etag").unwrap();
    assert_ne!(new_etag, whip_etag);
    let parsed_frag =
        webrtc_formats::sdp_extension::rfc8840::TrickleIceSdpFrag::parse(&restart_body).unwrap();
    let new_srv_ufrag = parsed_frag.ice_ufrag.unwrap();
    let new_srv_pwd = parsed_frag.ice_pwd.unwrap();

    // 4. Migrate WHIP publisher onto a brand-new UDP socket WITHOUT re-running DTLS!
    let whip_sock_2 = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    whip_sock_2
        .connect(format!("127.0.0.1:{udp_port}"))
        .await
        .unwrap();
    let bind_new = MessageBuilder::new()
        .binding()
        .request()
        .transaction_id(TransactionId::new_random())
        .attr(&Username(format!("{new_srv_ufrag}:restartedClientUfrag")))
        .unwrap()
        .attr(&IceControlling(777))
        .unwrap()
        .attr(&UseCandidate)
        .unwrap()
        .with_short_term_integrity(&new_srv_pwd)
        .with_fingerprint()
        .build()
        .unwrap()
        .encode()
        .unwrap();
    whip_sock_2.send(&bind_new).await.unwrap();
    let mut stun_buf = vec![0u8; 1024];
    let n = tokio::time::timeout(Duration::from_secs(2), whip_sock_2.recv(&mut stun_buf))
        .await
        .unwrap()
        .unwrap();
    assert!(stun_formats::message::Message::verify_integrity(
        &stun_buf[..n],
        new_srv_pwd.as_bytes()
    ));

    // Stream Opus frames over whip_sock_2 using the EXISTING SRTP context!
    let marker_payload = b"POST_RESTART_ZERO_DOWNTIME_OPUS";
    let sender = tokio::spawn(async move {
        for seq in 2u16..=65u16 {
            let mut pkt = vec![
                0x80,
                111,
                (seq >> 8) as u8,
                (seq & 0xFF) as u8,
                0,
                0,
                0,
                0,
                0x11,
                0x22,
                0x33,
                0x44,
            ];
            let ts = (seq as u32) * 960;
            pkt[4..8].copy_from_slice(&ts.to_be_bytes());
            pkt.extend_from_slice(marker_payload);
            let protected = whip_srtp.outbound.protect_rtp(&pkt).unwrap();
            let _ = whip_sock_2.send(&protected).await;
            sleep(Duration::from_millis(5)).await;
        }
    });

    let mut rx_buf = vec![0u8; 4096];
    let mut got_post_restart = false;
    for _ in 0..40 {
        let n = tokio::time::timeout(Duration::from_secs(3), whep_sock.recv(&mut rx_buf))
            .await
            .unwrap()
            .unwrap();
        let pkt = &rx_buf[..n];
        if pkt.len() >= 2 && (192..=223).contains(&pkt[1]) {
            continue;
        }
        let decrypted = whep_srtp.inbound.unprotect_rtp(pkt).unwrap();
        if extract_rtp_payload(&decrypted) == marker_payload {
            got_post_restart = true;
            break;
        }
    }
    sender.abort();
    assert!(
        got_post_restart,
        "WHEP must receive SRTP sent from migrated WHIP socket"
    );

    // 5. Verify observability snapshot recorded restart_count == 1
    let (code, _, snap_body) = send_http_request(
        http_port,
        "GET",
        &format!("/rest/v1/sessions/{whip_id}"),
        None,
        "",
    )
    .await;
    assert_eq!(code, 200);
    let snap: serde_json::Value = serde_json::from_str(&snap_body).unwrap();
    assert_eq!(snap["snapshot"]["ice"]["restart_count"], 1);
    assert_eq!(snap["snapshot"]["ice"]["local_ufrag"], new_srv_ufrag);
}

#[tokio::test]
async fn test_whep_empty_post_server_offer_and_patch_sdp_answer_e2e() {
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
            ..Default::default()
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

    // 1. Publish WHIP stream
    let whip_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let whip_offer = offer_with_fingerprint(&whip_cert.sha256_fingerprint);
    let (status, _, whip_answer) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/srv_offer",
        Some("application/sdp"),
        &whip_offer,
    )
    .await;
    assert_eq!(status, 201);
    let (whip_ufrag, whip_pwd, udp_port) = parse_answer_ice_and_port(&whip_answer);
    let (whip_sock, mut whip_srtp) =
        establish_ice_dtls_srtp_client(udp_port, &whip_ufrag, &whip_pwd, "e2eUfrag", whip_cert)
            .await;

    let mut seed = vec![
        0x80, 111, 0x00, 0x01, 0x00, 0x00, 0x03, 0xc0, 0x11, 0x22, 0x33, 0x44,
    ];
    seed.extend_from_slice(b"SEED");
    whip_sock
        .send(&whip_srtp.outbound.protect_rtp(&seed).unwrap())
        .await
        .unwrap();
    sleep(Duration::from_millis(40)).await;

    // 2. Empty POST /webrtc/v1/whep/live/srv_offer (no Content-Type, empty body) -> Server Offer!
    let (status, whep_head, server_offer_sdp) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/srv_offer",
        None,
        "",
    )
    .await;
    assert_eq!(status, 201);
    assert!(server_offer_sdp.contains("a=setup:actpass"));
    assert!(server_offer_sdp.contains("a=sendonly"));
    let whep_loc = extract_header(&whep_head, "location").unwrap();
    let whep_etag = extract_header(&whep_head, "etag").unwrap();
    let (srv_whep_ufrag, srv_whep_pwd, _) = parse_answer_ice_and_port(&server_offer_sdp);

    // 3. PATCH client Answer SDP (`application/sdp`) -> 204 No Content!
    let whep_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let client_answer_sdp = format!(
        "v=0\r\n\
         o=- 99999 2 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         t=0 0\r\n\
         a=group:BUNDLE 0 1\r\n\
         m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=ice-ufrag:whepAnsUfrag\r\n\
         a=ice-pwd:whepAnsPassword1234567890\r\n\
         a=fingerprint:sha-256 {}\r\n\
         a=setup:active\r\n\
         a=mid:0\r\n\
         a=recvonly\r\n\
         a=rtcp-mux\r\n\
         a=rtpmap:96 H264/90000\r\n\
         m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=ice-ufrag:whepAnsUfrag\r\n\
         a=ice-pwd:whepAnsPassword1234567890\r\n\
         a=fingerprint:sha-256 {}\r\n\
         a=setup:active\r\n\
         a=mid:1\r\n\
         a=recvonly\r\n\
         a=rtcp-mux\r\n\
         a=rtpmap:111 opus/48000/2\r\n",
        whep_cert.sha256_fingerprint, whep_cert.sha256_fingerprint
    );
    let (status, _, _) = send_http_request_with_headers(
        http_port,
        "PATCH",
        &whep_loc,
        Some("application/sdp"),
        &[("If-Match", &whep_etag)],
        &client_answer_sdp,
    )
    .await;
    assert_eq!(status, 204);

    // 4. Complete STUN + DTLS + SRTP and receive media!
    let (whep_sock, mut whep_srtp) = establish_ice_dtls_srtp_client(
        udp_port,
        &srv_whep_ufrag,
        &srv_whep_pwd,
        "whepAnsUfrag",
        whep_cert,
    )
    .await;

    let payload = b"SERVER_OFFER_WHEP_OPUS_OK";
    let sender = tokio::spawn(async move {
        for seq in 2u16..=65u16 {
            let mut pkt = vec![
                0x80,
                111,
                (seq >> 8) as u8,
                (seq & 0xFF) as u8,
                0,
                0,
                0,
                0,
                0x11,
                0x22,
                0x33,
                0x44,
            ];
            let ts = (seq as u32) * 960;
            pkt[4..8].copy_from_slice(&ts.to_be_bytes());
            pkt.extend_from_slice(payload);
            let protected = whip_srtp.outbound.protect_rtp(&pkt).unwrap();
            let _ = whip_sock.send(&protected).await;
            sleep(Duration::from_millis(5)).await;
        }
    });

    let mut buf = vec![0u8; 4096];
    let mut got = false;
    for _ in 0..35 {
        let n = tokio::time::timeout(Duration::from_secs(3), whep_sock.recv(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let pkt = &buf[..n];
        if pkt.len() >= 2 && (192..=223).contains(&pkt[1]) {
            continue;
        }
        let pt = whep_srtp.inbound.unprotect_rtp(pkt).unwrap();
        if extract_rtp_payload(&pt) == payload {
            got = true;
            break;
        }
    }
    sender.abort();
    assert!(got);
}

#[tokio::test]
async fn test_ice_tcp_rfc4571_full_media_loopback_e2e() {
    use futures::{SinkExt, StreamExt};
    use observability::ObservabilityHub;
    use std::time::Instant;
    use stun_formats::{
        attributes::rfc8489::Username, builder::MessageBuilder, header::TransactionId,
    };
    use tokio_util::{bytes::Bytes, codec::Framed};
    use webrtc_formats::rfc4571::Rfc4571Framed;
    use webrtc_server::{dtls::DtlsSession, srtp::SrtpContextPair};

    let (hub, _layer) = ObservabilityHub::with_defaults();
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
            enable_tcp: true,
            ice_timeout_ms: 10_000,
            ..Default::default()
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

    // 1. WHIP publish negotiation -> inspect `tcptype passive` candidate
    let whip_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let whip_offer = offer_with_fingerprint(&whip_cert.sha256_fingerprint);
    let (status, whip_head, whip_answer) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/tcp_media",
        Some("application/sdp"),
        &whip_offer,
    )
    .await;
    assert_eq!(status, 201);
    assert!(whip_answer.contains("tcptype passive"));
    let whip_id = extract_header(&whip_head, "location")
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let (whip_ufrag, whip_pwd, udp_port) = parse_answer_ice_and_port(&whip_answer);
    let tcp_port = parse_answer_tcp_port(&whip_answer);

    // 2. Connect WHIP client over TCP using RFC 4571 2-byte framing!
    let tcp_stream = TcpStream::connect(("127.0.0.1", tcp_port)).await.unwrap();
    let mut tcp_framed = Framed::new(tcp_stream, Rfc4571Framed::default());

    let stun_req = MessageBuilder::new()
        .binding()
        .request()
        .transaction_id(TransactionId::new_random())
        .attr(&Username(format!("{whip_ufrag}:e2eUfrag")))
        .unwrap()
        .with_short_term_integrity(&whip_pwd)
        .with_fingerprint()
        .build()
        .unwrap()
        .encode()
        .unwrap();
    tcp_framed.send(Bytes::from(stun_req)).await.unwrap();

    let stun_resp = tokio::time::timeout(Duration::from_secs(2), tcp_framed.next())
        .await
        .expect("TCP STUN timeout")
        .unwrap()
        .unwrap();
    assert!(stun_formats::message::Message::verify_integrity(
        &stun_resp,
        whip_pwd.as_bytes()
    ));

    // DTLS 1.2 over RFC 4571 TCP
    let mut dtls = DtlsSession::new_client(whip_cert.dtls_cert).unwrap();
    for pkt in dtls
        .handle_timeout(Instant::now())
        .unwrap()
        .outgoing_packets
    {
        tcp_framed.send(Bytes::from(pkt)).await.unwrap();
    }
    let mut srtp_keys = None;
    for _ in 0..32 {
        let frame = tokio::time::timeout(Duration::from_secs(2), tcp_framed.next())
            .await
            .expect("TCP DTLS timeout")
            .unwrap()
            .unwrap();
        let res = dtls.handle_packet(&frame).unwrap();
        for pkt in res.outgoing_packets {
            tcp_framed.send(Bytes::from(pkt)).await.unwrap();
        }
        if let Some(k) = res.srtp_keys {
            srtp_keys = Some(k);
        }
        if dtls.is_connected() && srtp_keys.is_some() {
            break;
        }
    }
    let (km, profile) = srtp_keys.expect("TCP DTLS exported SRTP keys");
    let mut whip_srtp = SrtpContextPair::from_dtls_keying_material(&km, profile, false).unwrap();

    // Seed Opus packet over TCP
    let mut seed = vec![
        0x80, 111, 0x00, 0x01, 0x00, 0x00, 0x03, 0xc0, 0x11, 0x22, 0x33, 0x44,
    ];
    seed.extend_from_slice(b"TCP_SEED");
    tcp_framed
        .send(Bytes::from(whip_srtp.outbound.protect_rtp(&seed).unwrap()))
        .await
        .unwrap();
    sleep(Duration::from_millis(40)).await;

    // 3. Subscribe WHEP and verify media arrives from ICE-TCP publisher!
    let whep_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let whep_offer = offer_with_fingerprint(&whep_cert.sha256_fingerprint);
    let (status, _, whep_answer) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/tcp_media",
        Some("application/sdp"),
        &whep_offer,
    )
    .await;
    assert_eq!(status, 201);
    let (whep_ufrag, whep_pwd, _) = parse_answer_ice_and_port(&whep_answer);
    let (whep_sock, mut whep_srtp) =
        establish_ice_dtls_srtp_client(udp_port, &whep_ufrag, &whep_pwd, "e2eUfrag", whep_cert)
            .await;

    let tcp_payload = b"ICE_TCP_RFC4571_LIVE_OPUS";
    let sender = tokio::spawn(async move {
        for seq in 2u16..=65u16 {
            let mut pkt = vec![
                0x80,
                111,
                (seq >> 8) as u8,
                (seq & 0xFF) as u8,
                0,
                0,
                0,
                0,
                0x11,
                0x22,
                0x33,
                0x44,
            ];
            let ts = (seq as u32) * 960;
            pkt[4..8].copy_from_slice(&ts.to_be_bytes());
            pkt.extend_from_slice(tcp_payload);
            let protected = whip_srtp.outbound.protect_rtp(&pkt).unwrap();
            let _ = tcp_framed.send(Bytes::from(protected)).await;
            sleep(Duration::from_millis(5)).await;
        }
    });

    let mut rx_buf = vec![0u8; 4096];
    let mut got_tcp_media = false;
    for _ in 0..35 {
        let n = tokio::time::timeout(Duration::from_secs(3), whep_sock.recv(&mut rx_buf))
            .await
            .unwrap()
            .unwrap();
        let pkt = &rx_buf[..n];
        if pkt.len() >= 2 && (192..=223).contains(&pkt[1]) {
            continue;
        }
        let pt = whep_srtp.inbound.unprotect_rtp(pkt).unwrap();
        if extract_rtp_payload(&pt) == tcp_payload {
            got_tcp_media = true;
            break;
        }
    }
    sender.abort();
    assert!(got_tcp_media);

    // Verify observability snapshot shows `selected_transport == "tcp"`
    let (code, _, snap_body) = send_http_request(
        http_port,
        "GET",
        &format!("/rest/v1/sessions/{whip_id}"),
        None,
        "",
    )
    .await;
    assert_eq!(code, 200);
    let snap: serde_json::Value = serde_json::from_str(&snap_body).unwrap();
    assert_eq!(snap["snapshot"]["ice"]["selected_transport"], "tcp");
}

#[tokio::test]
async fn test_full_ice_cascading_with_in_process_turn_server_e2e() {
    use iana_formats::protocol_numbers::{ProtocolNumberStatic, UDP};
    use observability::ObservabilityHub;
    use server_utils::{
        auth::{AuthCredential, AuthDecision, AuthMiddleware},
        contracts::webrtc::{IceMode, IceServerConfig},
    };
    use std::{
        net::{Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
        time::Instant,
    };
    use turn_server::server::TurnServer;
    use webrtc_formats::sdp_extension::rfc8445::Candidate;
    use webrtc_server::{
        dtls::DtlsSession,
        ice::{IceAgent, IceAgentConfig, IceRole, IceState},
        srtp::SrtpContextPair,
        transport::TransportId,
    };

    let (hub, _layer) = ObservabilityHub::with_defaults();

    // 1. Start in-process TurnServer on loopback UDP with generic `AuthMiddleware`!
    #[derive(Debug)]
    struct TurnLongTermAuth;

    impl AuthMiddleware for TurnLongTermAuth {
        fn authenticate<'a>(
            &'a self,
            _request: &'a server_utils::auth::AuthRequest,
        ) -> server_utils::auth::AuthFuture<'a> {
            Box::pin(async { AuthDecision::unauthorized("turn long-term credentials required") })
        }

        fn authenticate_stun<'a>(
            &'a self,
            request: &'a server_utils::auth::AuthRequest,
        ) -> server_utils::auth::StunAuthFuture<'a> {
            Box::pin(async move {
                match &request.credential {
                    AuthCredential::Stun {
                        username: Some(u), ..
                    } if u == "alice" => Ok(Some(
                        server_utils::auth::StunSecret::long_term_from_password(
                            "alice",
                            "yams.local",
                            "nonce-e2e",
                            "secret",
                        ),
                    )),
                    _ => Err(AuthDecision::stun_challenge(
                        "missing credentials",
                        "yams.local",
                        "nonce-e2e",
                    )),
                }
            })
        }
    }

    let turn_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let turn_addr = turn_sock.local_addr().unwrap();
    let turn_srv = TurnServer::new(
        UDP::PROTOCOL,
        turn_addr,
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0),
    )
    .unwrap()
    .with_auth(std::sync::Arc::new(TurnLongTermAuth))
    .with_observability(hub.clone());
    tokio::spawn(async move {
        let _ = turn_srv.serve_udp_with_socket(turn_sock).await;
    });

    // 2. Start WebRtcServer in `IceMode::Full` configured to gather `relay` from `turn_srv`!
    let mut stream_center = StreamCenter::with_observability(hub.clone());
    let sc_tx = stream_center.get_event_sender();
    tokio::spawn(async move {
        let _ = stream_center.run().await;
    });
    let service_bus = ServiceBus::new();

    let turn_cfg = IceServerConfig::turn(format!("turn:{turn_addr}"), "alice", "secret");
    let webrtc_server = WebRtcServer::new(
        WebRtcServerConfig {
            enable: true,
            address: "127.0.0.1".to_string(),
            port: 0,
            candidate_ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            ice_mode: IceMode::Full,
            enable_tcp: false,
            ice_servers: vec![turn_cfg.clone()],
            ice_timeout_ms: 10_000,
            ..Default::default()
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
    .with_observability(hub)
    .with_ice_servers(vec![turn_cfg]);
    tokio::spawn(async move {
        let _ = http_server.serve_with_listener(listener).await;
    });
    sleep(Duration::from_millis(50)).await;

    // 3. Create a Full-ICE client (`IceAgent` in `IceMode::Full` + `Controlling`)
    let client_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client_port = client_udp.local_addr().unwrap().port();
    let mut client_ice = IceAgent::new(
        Instant::now(),
        IceAgentConfig {
            mode: IceMode::Full,
            initial_role: IceRole::Controlling,
            ..Default::default()
        },
    );
    client_ice.add_local_host_candidates(&[IpAddr::V4(Ipv4Addr::LOCALHOST)], client_port, None);

    let client_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let offer_sdp = offer_with_fingerprint(&client_cert.sha256_fingerprint)
        .replace("e2eUfrag", client_ice.local_ufrag())
        .replace("e2ePassword1234567890123", client_ice.local_pwd());

    let (status, whip_head, answer_sdp) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/full_turn",
        Some("application/sdp"),
        &offer_sdp,
    )
    .await;
    assert_eq!(status, 201);
    // In Full mode, server Answer MUST NOT contain `a=ice-lite`!
    assert!(!answer_sdp.contains("a=ice-lite"));
    let whip_loc = extract_header(&whip_head, "location").unwrap();
    let whip_id = whip_loc.rsplit('/').next().unwrap().to_string();
    let (srv_ufrag, srv_pwd, srv_udp_port) = parse_answer_ice_and_port(&answer_sdp);

    client_ice.set_remote_credentials(srv_ufrag, srv_pwd);

    // Trickle client's host candidate to server via PATCH so server's Full-ICE checklist checks back too!
    let client_cand_frag = format!(
        "m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:0\r\na=candidate:1 1 udp 2130706431 127.0.0.1 {client_port} typ host\r\n"
    );
    let (patch_code, _, _) = send_http_request(
        http_port,
        "PATCH",
        &whip_loc,
        Some("application/trickle-ice-sdpfrag"),
        &client_cand_frag,
    )
    .await;
    assert_eq!(patch_code, 204);

    // Drive Full-ICE connectivity & nomination between `client_ice` and `WebRtcServer`!
    let srv_cand = Candidate::udp_host_indexed(0, IpAddr::V4(Ipv4Addr::LOCALHOST), srv_udp_port);
    let init_poll = client_ice.add_remote_candidates(Instant::now(), &[srv_cand]);
    for tx in init_poll.transmits {
        client_udp.send_to(&tx.bytes, tx.dst).await.unwrap();
    }

    let mut buf = vec![0u8; 4096];
    for _ in 0..20 {
        if client_ice.state() == IceState::Completed {
            break;
        }
        match tokio::time::timeout(Duration::from_millis(60), client_udp.recv_from(&mut buf)).await
        {
            Ok(Ok((n, src))) => {
                let out =
                    client_ice.handle_packet(Instant::now(), TransportId::UdpV4, src, &buf[..n]);
                for tx in out.poll.transmits {
                    client_udp.send_to(&tx.bytes, tx.dst).await.unwrap();
                }
            }
            _ => {
                let poll = client_ice.handle_timeout(Instant::now());
                for tx in poll.transmits {
                    client_udp.send_to(&tx.bytes, tx.dst).await.unwrap();
                }
            }
        }
    }
    assert_eq!(client_ice.state(), IceState::Completed);

    // Complete DTLS handshake on the nominated Full-ICE path!
    let srv_addr: SocketAddr = format!("127.0.0.1:{srv_udp_port}").parse().unwrap();
    let mut dtls = DtlsSession::new_client(client_cert.dtls_cert).unwrap();
    for pkt in dtls
        .handle_timeout(Instant::now())
        .unwrap()
        .outgoing_packets
    {
        client_udp.send_to(&pkt, srv_addr).await.unwrap();
    }
    let mut srtp_keys = None;
    for _ in 0..32 {
        let (n, src) = tokio::time::timeout(Duration::from_secs(2), client_udp.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        if webrtc_server::demux::demux_packet(&buf[..n]) == webrtc_server::demux::DemuxKind::Stun {
            let out = client_ice.handle_packet(Instant::now(), TransportId::UdpV4, src, &buf[..n]);
            for tx in out.poll.transmits {
                client_udp.send_to(&tx.bytes, tx.dst).await.unwrap();
            }
            continue;
        }
        let res = dtls.handle_packet(&buf[..n]).unwrap();
        for pkt in res.outgoing_packets {
            client_udp.send_to(&pkt, srv_addr).await.unwrap();
        }
        if let Some(k) = res.srtp_keys {
            srtp_keys = Some(k);
        }
        if dtls.is_connected() && srtp_keys.is_some() {
            break;
        }
    }
    let (km, profile) = srtp_keys.expect("Full-ICE DTLS exported SRTP keys");
    let mut srtp = SrtpContextPair::from_dtls_keying_material(&km, profile, false).unwrap();
    let mut sample = vec![
        0x80, 111, 0x00, 0x01, 0x00, 0x00, 0x03, 0xc0, 0x11, 0x22, 0x33, 0x44,
    ];
    sample.extend_from_slice(b"FULL_ICE_OPUS");
    client_udp
        .send_to(&srtp.outbound.protect_rtp(&sample).unwrap(), srv_addr)
        .await
        .unwrap();
    sleep(Duration::from_millis(80)).await;

    // Verify both WebRTC Full-ICE observability AND TurnServer allocation observability!
    let (code, _, sess_body) = send_http_request(
        http_port,
        "GET",
        &format!("/rest/v1/sessions/{whip_id}"),
        None,
        "",
    )
    .await;
    assert_eq!(code, 200);
    let sess: serde_json::Value = serde_json::from_str(&sess_body).unwrap();
    assert_eq!(sess["snapshot"]["ice"]["mode"], "full");
    assert_eq!(sess["snapshot"]["ice"]["state"], "completed");
    assert_eq!(sess["snapshot"]["ice"]["nominated"], true);
    assert!(sess["snapshot"]["ice"]["checklist"].is_object());

    let (code, _, ov_body) =
        send_http_request(http_port, "GET", "/rest/v1/overview", None, "").await;
    assert_eq!(code, 200);
    let ov: serde_json::Value = serde_json::from_str(&ov_body).unwrap();
    assert_eq!(
        ov["active_nodes_by_kind"]["turn_allocation"], 1,
        "WebRtcServer Full-ICE gatherer must allocate a live relay on TurnServer"
    );
}

#[tokio::test]
async fn test_whip_whep_rfc4588_rtx_bidirectional_loss_recovery_e2e() {
    use codec_h264::nalu::NalUnit;
    use observability::ObservabilityHub;
    use rtp_formats::{
        codec::{
            h264::{
                packet::packetizer::RtpH264PacketPacketizer,
                paramters::packetization_mode::PacketizationMode,
            },
            rtx::{RtxUnwrapOutcome, unwrap_rtx_packet, wrap_rtx_packet},
        },
        header::{
            RtpHeaderBuilder, RtpHeaderExtension, RtpHeaderExtensionEntry,
            decode_transport_wide_cc, encode_transport_wide_cc,
        },
        packet::{
            RtpTrivialPacket,
            packetizer::{
                RtpPacketizerItem, RtpPacketizerVideoItem, RtpTrivialPacketPacketizer,
                RtpTrivialPacketizerH264Item,
            },
        },
        rtcp::{
            RtcpPacket,
            compound_packet::RtcpCompoundPacket,
            feedback::{NackEntry, RtcpFeedbackPacket, RtcpNackPacket},
        },
    };
    use std::io::Cursor;
    use tokio_util::bytes::Bytes;
    use utils::traits::{
        reader::{ReadFrom, TryReadFrom},
        writer::WriteTo,
    };

    let (hub, _layer) = ObservabilityHub::with_defaults();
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
            ..Default::default()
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

    let pub_video_ssrc: u32 = 0x1111_2222;
    let pub_rtx_ssrc: u32 = 0x3333_4444;

    let rtx_offer_for_cert = |fp: &str, dir: &str| {
        format!(
            "v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 102 103\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:e2eUfrag\r\n\
a=ice-pwd:e2ePassword1234567890123\r\n\
a=fingerprint:sha-256 {fp}\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a={dir}\r\n\
a=rtcp-mux\r\n\
a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
a=extmap:5 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\r\n\
a=rtpmap:102 H264/90000\r\n\
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=rtpmap:103 rtx/90000\r\n\
a=fmtp:103 apt=102;rtx-time=3000\r\n\
a=rtcp-fb:102 nack\r\n\
a=rtcp-fb:102 nack pli\r\n\
a=rtcp-fb:102 transport-cc\r\n\
a=ssrc-group:FID {pub_video_ssrc} {pub_rtx_ssrc}\r\n\
a=ssrc:{pub_video_ssrc} cname:rtx-pub\r\n\
a=ssrc:{pub_rtx_ssrc} cname:rtx-pub\r\n"
        )
    };

    // 1. Negotiate WHIP Publisher & WHEP Subscriber with RFC 4588 RTX + FID
    let whip_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let (code, whip_head, whip_ans) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/rtx_e2e",
        Some("application/sdp"),
        &rtx_offer_for_cert(&whip_cert.sha256_fingerprint, "sendonly"),
    )
    .await;
    assert_eq!(code, 201);
    assert!(whip_ans.contains("a=rtpmap:103 rtx/90000"));
    assert!(whip_ans.contains("a=fmtp:103 apt=102;rtx-time=3000"));
    let whip_id = extract_header(&whip_head, "location")
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    let (whip_ufrag, whip_pwd, udp_port) = parse_answer_ice_and_port(&whip_ans);

    let whep_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let (code, whep_head, whep_ans) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/rtx_e2e",
        Some("application/sdp"),
        &rtx_offer_for_cert(&whep_cert.sha256_fingerprint, "recvonly"),
    )
    .await;
    assert_eq!(code, 201);
    let whep_id = extract_header(&whep_head, "location")
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    let (whep_ufrag, whep_pwd, _) = parse_answer_ice_and_port(&whep_ans);

    // Parse server's FID `<srv_video_ssrc> <srv_rtx_ssrc>` from WHEP Answer SDP!
    let (srv_video_ssrc, srv_rtx_ssrc) = whep_ans
        .lines()
        .find_map(|l| l.strip_prefix("a=ssrc-group:FID "))
        .and_then(|rest| {
            let mut it = rest.split_whitespace();
            let p: u32 = it.next()?.parse().ok()?;
            let r: u32 = it.next()?.parse().ok()?;
            Some((p, r))
        })
        .expect("WHEP Answer must advertise a=ssrc-group:FID <video_ssrc> <rtx_ssrc>");
    assert_ne!(srv_video_ssrc, srv_rtx_ssrc);

    let (whip_sock, mut whip_srtp) =
        establish_ice_dtls_srtp_client(udp_port, &whip_ufrag, &whip_pwd, "e2eUfrag", whip_cert)
            .await;
    let (whep_sock, mut whep_srtp) =
        establish_ice_dtls_srtp_client(udp_port, &whep_ufrag, &whep_pwd, "e2eUfrag", whep_cert)
            .await;

    // 2. Send a pure-padding BWE probe packet on `pub_rtx_ssrc` (PT=103, P=1, mid="0", twcc=1)
    {
        let mut probe_hdr = RtpHeaderBuilder::new()
            .version(2)
            .payload_type(103)
            .sequence_number(100)
            .timestamp(90_000)
            .ssrc(pub_rtx_ssrc)
            .build();
        probe_hdr.padding = true;
        probe_hdr.set_extension(
            RtpHeaderExtension::from_entries(&[
                RtpHeaderExtensionEntry {
                    id: 1,
                    payload: Bytes::from_static(b"0"),
                },
                RtpHeaderExtensionEntry {
                    id: 5,
                    payload: Bytes::copy_from_slice(&encode_transport_wide_cc(1)),
                },
            ])
            .unwrap(),
        );
        let mut raw_probe = Vec::new();
        probe_hdr.write_to(&mut raw_probe).unwrap();
        // 16 bytes of RTP padding ending in `16` (`0x10`) -> 0 media payload bytes!
        let mut pad = [0u8; 16];
        pad[15] = 16;
        raw_probe.extend_from_slice(&pad);
        let protected = whip_srtp.outbound.protect_rtp(&raw_probe).unwrap();
        whip_sock.send(&protected).await.unwrap();
    }

    // 3. Packetize a multi-fragment H.264 IDR keyframe + trailing P-frame, deliberately DROP
    //    the middle FU-A fragment of the IDR frame, wait for YAMS's RTCP NACK, and repair via RTX!
    let sps = NalUnit::read_from(&mut Cursor::new(&[
        0x67u8, 0x42, 0xc0, 0x1e, 0xd9, 0x00, 0xa0, 0x47, 0xfe, 0x88,
    ]))
    .unwrap();
    let pps = NalUnit::read_from(&mut Cursor::new(&[0x68u8, 0xce, 0x38, 0x80])).unwrap();
    let mut idr_bytes = vec![0x65u8];
    idr_bytes.extend((0..2800).map(|i| ((i * 31 + 7) & 0xFF) as u8));
    let idr = NalUnit::read_from(&mut Cursor::new(&idr_bytes)).unwrap();

    let mut packetizer =
        RtpH264PacketPacketizer::new(1100, PacketizationMode::NonInterleaved, pub_video_ssrc);
    let mut base_hdr = packetizer.rtp_header().clone();
    base_hdr.payload_type = 102;
    base_hdr.sequence_number = 10;
    packetizer.set_rtp_header(base_hdr);
    packetizer.set_frame_timestamp(0);
    packetizer
        .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::H264(
            RtpTrivialPacketizerH264Item {
                nalus: vec![sps, pps, idr],
            },
        )))
        .unwrap();
    let idr_pkts = packetizer.build().unwrap();
    assert!(
        idr_pkts.len() >= 4,
        "expected STAP-A/SPS/PPS + >=3 FU-A fragments, got {}",
        idr_pkts.len()
    );

    // Drop the middle FU-A fragment (`idr_pkts[2]`)!
    let dropped_idx = 2;
    let dropped_pkt = idr_pkts[dropped_idx].clone();
    let dropped_seq = dropped_pkt.header.sequence_number;

    let mut twcc_counter: u16 = 2;
    for (idx, mut p) in idr_pkts.into_iter().enumerate() {
        if idx == dropped_idx {
            continue;
        }
        p.header.set_extension(
            RtpHeaderExtension::from_entries(&[
                RtpHeaderExtensionEntry {
                    id: 1,
                    payload: Bytes::from_static(b"0"),
                },
                RtpHeaderExtensionEntry {
                    id: 5,
                    payload: Bytes::copy_from_slice(&encode_transport_wide_cc(twcc_counter)),
                },
            ])
            .unwrap(),
        );
        twcc_counter += 1;
        let mut raw = Vec::new();
        p.write_to(&mut raw).unwrap();
        let protected = whip_srtp.outbound.protect_rtp(&raw).unwrap();
        whip_sock.send(&protected).await.unwrap();
    }

    // Receive YAMS's immediate SRTCP NACK requesting `dropped_seq`!
    let mut recv_buf = vec![0u8; 4096];
    let mut nacked_seqs = Vec::new();
    for _ in 0..16 {
        let n = tokio::time::timeout(Duration::from_secs(2), whip_sock.recv(&mut recv_buf))
            .await
            .expect("timed out waiting for WHIP RTCP NACK from server")
            .unwrap();
        let raw_rtcp = &recv_buf[..n];
        if !(raw_rtcp.len() >= 2 && (192..=223).contains(&raw_rtcp[1])) {
            continue;
        }
        let plain_rtcp = whip_srtp.inbound.unprotect_rtcp(raw_rtcp).unwrap();
        let compound = RtcpCompoundPacket::try_read_from(&mut Cursor::new(&plain_rtcp))
            .unwrap()
            .unwrap();
        for rp in compound.packets() {
            if let RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(nack)) = rp {
                assert_eq!(nack.media_ssrc, pub_video_ssrc);
                nacked_seqs.extend(nack.lost_sequence_numbers());
            }
        }
        if nacked_seqs.contains(&dropped_seq) {
            break;
        }
    }
    assert!(
        nacked_seqs.contains(&dropped_seq),
        "server must NACK dropped sequence {}, got {:?}",
        dropped_seq,
        nacked_seqs
    );

    // Retransmit `dropped_pkt` wrapped as RFC 4588 RTX (`PT=103`, `SSRC=pub_rtx_ssrc`, `rtx_seq=101`)!
    let mut rtx_repair = wrap_rtx_packet(&dropped_pkt, 103, pub_rtx_ssrc, 101);
    rtx_repair.header.set_extension(
        RtpHeaderExtension::from_entries(&[
            RtpHeaderExtensionEntry {
                id: 1,
                payload: Bytes::from_static(b"0"),
            },
            RtpHeaderExtensionEntry {
                id: 5,
                payload: Bytes::copy_from_slice(&encode_transport_wide_cc(twcc_counter)),
            },
        ])
        .unwrap(),
    );
    twcc_counter += 1;
    let mut raw_rtx = Vec::new();
    rtx_repair.write_to(&mut raw_rtx).unwrap();
    whip_sock
        .send(&whip_srtp.outbound.protect_rtp(&raw_rtx).unwrap())
        .await
        .unwrap();

    // Send subsequent P-frames (`1..=52`) so both `TimestampGrouper` and StreamCenter's
    // pure-video `MixQueue` (`pure_av_max_frame_count`) flush the RTX-recovered IDR keyframe immediately!
    for i in 1u64..=52 {
        let p_nal =
            NalUnit::read_from(&mut Cursor::new(&[0x41u8, 0x9a, 0x24, 0x6c, 0x88])).unwrap();
        packetizer.set_frame_timestamp(i * 20);
        packetizer
            .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::H264(
                RtpTrivialPacketizerH264Item { nalus: vec![p_nal] },
            )))
            .unwrap();
        for mut p in packetizer.build().unwrap() {
            p.header.set_extension(
                RtpHeaderExtension::from_entries(&[RtpHeaderExtensionEntry {
                    id: 5,
                    payload: Bytes::copy_from_slice(&encode_transport_wide_cc(twcc_counter)),
                }])
                .unwrap(),
            );
            twcc_counter += 1;
            let mut raw = Vec::new();
            p.write_to(&mut raw).unwrap();
            whip_sock
                .send(&whip_srtp.outbound.protect_rtp(&raw).unwrap())
                .await
                .unwrap();
        }
    }

    // 4. Verify WHEP subscriber receives the recovered IDR RTP packets on `srv_video_ssrc`,
    //    then send RTCP NACK from WHEP subscriber and verify server responds with RFC 4588 RTX!
    let mut whep_primary_pkts: Vec<RtpTrivialPacket> = Vec::new();
    for _ in 0..24 {
        let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(400), whep_sock.recv(&mut recv_buf)).await
        else {
            if whep_primary_pkts.len() >= 3 {
                break;
            }
            continue;
        };
        let raw = &recv_buf[..n];
        if raw.len() >= 2 && (192..=223).contains(&raw[1]) {
            continue;
        }
        let plain = whep_srtp.inbound.unprotect_rtp(raw).unwrap();
        let pkt = RtpTrivialPacket::try_read_from(&mut Cursor::new(&plain))
            .unwrap()
            .unwrap();
        assert_eq!(pkt.header.ssrc, srv_video_ssrc);
        assert_eq!(pkt.header.payload_type, 102);
        whep_primary_pkts.push(pkt);
        if whep_primary_pkts.len() >= 3 {
            break;
        }
    }
    assert!(
        whep_primary_pkts.len() >= 3,
        "WHEP subscriber must receive the RTX-recovered multi-packet H.264 IDR keyframe"
    );

    let target_orig = &whep_primary_pkts[1];
    let target_seq = target_orig.header.sequence_number;
    let orig_twcc = target_orig
        .header
        .get_extension_payload(5)
        .and_then(|b| decode_transport_wide_cc(&b))
        .expect("primary WHEP packet carries TWCC extension");

    // Send SRTCP NACK from WHEP subscriber requesting `target_seq` on `srv_video_ssrc`!
    let whep_nack = RtcpCompoundPacket::builder()
        .packet(RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(
            RtcpNackPacket::new(
                0x7777_8888,
                srv_video_ssrc,
                NackEntry::from_sequence_numbers(&[target_seq]),
            ),
        )))
        .build()
        .unwrap();
    let mut raw_whep_nack = Vec::new();
    whep_nack.write_to(&mut raw_whep_nack).unwrap();
    whep_sock
        .send(&whep_srtp.outbound.protect_rtcp(&raw_whep_nack).unwrap())
        .await
        .unwrap();

    // Receive outbound RFC 4588 RTX packet on `srv_rtx_ssrc` (`PT=103`)!
    // Note: `target_seq` is ALREADY in `whep_srtp.inbound`'s replay bitmap for `srv_video_ssrc`,
    // so `unprotect_rtp` succeeding proves it was encrypted under the independent `srv_rtx_ssrc`!
    let mut received_rtx = None;
    for _ in 0..16 {
        let n = tokio::time::timeout(Duration::from_secs(2), whep_sock.recv(&mut recv_buf))
            .await
            .expect("timed out waiting for WHEP outbound RTX packet")
            .unwrap();
        let raw = &recv_buf[..n];
        if raw.len() >= 2 && (192..=223).contains(&raw[1]) {
            continue;
        }
        let plain = whep_srtp.inbound.unprotect_rtp(raw).unwrap();
        let pkt = RtpTrivialPacket::try_read_from(&mut Cursor::new(&plain))
            .unwrap()
            .unwrap();
        if pkt.header.payload_type == 103 {
            received_rtx = Some(pkt);
            break;
        }
    }
    let rtx_pkt = received_rtx.expect("expected PT=103 RTX packet from WHEP session");
    assert_eq!(rtx_pkt.header.ssrc, srv_rtx_ssrc);
    assert_eq!(
        rtx_pkt.header.get_extension_payload(1).as_deref(),
        Some(&b"0"[..]),
        "outbound RTX packet must carry BUNDLE mid=0 extension"
    );
    let rtx_twcc = rtx_pkt
        .header
        .get_extension_payload(5)
        .and_then(|b| decode_transport_wide_cc(&b))
        .expect("outbound RTX packet must carry fresh TWCC sequence number");
    assert!(
        rtx_twcc > orig_twcc,
        "RTX packet must carry a strictly newer TWCC seq ({} > {})",
        rtx_twcc,
        orig_twcc
    );

    match unwrap_rtx_packet(&rtx_pkt, 102, srv_video_ssrc) {
        RtxUnwrapOutcome::Recovered {
            original_seq,
            packet,
        } => {
            assert_eq!(original_seq, target_seq);
            assert_eq!(packet.payload, target_orig.payload);
        }
        other => panic!("expected Recovered RTX payload, got {:?}", other),
    }

    // 5. Allow track sampler (`250ms` throttle) to refresh & verify `/rest/v1/sessions/:id` RTX telemetry!
    sleep(Duration::from_millis(300)).await;
    // Trigger one tiny RTCP/tick poll or fetch session snapshots
    let (code, _, whip_snap_body) = send_http_request(
        http_port,
        "GET",
        &format!("/rest/v1/sessions/{whip_id}"),
        None,
        "",
    )
    .await;
    assert_eq!(code, 200);
    let whip_snap: serde_json::Value = serde_json::from_str(&whip_snap_body).unwrap();
    assert_eq!(whip_snap["snapshot"]["signaling"]["video_rtx_pt"], 103);
    let whip_track = &whip_snap["snapshot"]["media"]["tracks"][0];
    assert!(whip_track["nack_tx_count"].as_u64().unwrap() >= 1);
    assert_eq!(whip_track["rtx_payload_type"], 103);
    assert_eq!(whip_track["rtx_packets_rx"], 2); // 1 BWE padding probe + 1 OSN repair
    assert_eq!(whip_track["rtx_padding_pkts"], 1);
    assert_eq!(whip_track["rtx_repaired_pkts"], 1);

    let (code, _, whep_snap_body) = send_http_request(
        http_port,
        "GET",
        &format!("/rest/v1/sessions/{whep_id}"),
        None,
        "",
    )
    .await;
    assert_eq!(code, 200);
    let whep_snap: serde_json::Value = serde_json::from_str(&whep_snap_body).unwrap();
    assert_eq!(whep_snap["snapshot"]["signaling"]["video_rtx_pt"], 103);
    assert_eq!(
        whep_snap["snapshot"]["signaling"]["video_rtx_ssrc"],
        srv_rtx_ssrc
    );
    let whep_track = &whep_snap["snapshot"]["media"]["tracks"][0];
    assert_eq!(whep_track["nack_rx_count"], 1);
    assert_eq!(whep_track["rtx_payload_type"], 103);
    assert_eq!(whep_track["rtx_ssrc"], srv_rtx_ssrc);
    assert_eq!(whep_track["rtx_packets_tx"], 1);
    assert_eq!(whep_track["retransmitted_pkts"], 1);
}

#[tokio::test]
async fn test_whip_to_whep_rfc8830_msid_passthrough_and_observability_e2e() {
    use observability::{ObservabilityConfig, ObservabilityHub};

    let (hub, _obs_layer) = ObservabilityHub::new(ObservabilityConfig::default());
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
            ..Default::default()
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

    // 1. WHIP publish with multi-stream video `a=msid` + no-stream (`"-"`) audio `a=msid`
    let whip_msid_offer = "\
v=0\r\n\
o=- 100 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
a=msid-semantic: WMS obs-main obs-backup\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 97\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:pubMsidUf\r\n\
a=ice-pwd:pubMsidPassword1234567890\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=rtpmap:97 rtx/90000\r\n\
a=fmtp:97 apt=96\r\n\
a=ssrc-group:FID 101010 202020\r\n\
a=ssrc:101010 cname:obs-pub\r\n\
a=ssrc:202020 cname:obs-pub\r\n\
a=msid:obs-main cam-hd\r\n\
a=msid:obs-backup cam-hd\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:pubMsidUf\r\n\
a=ice-pwd:pubMsidPassword1234567890\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:1\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=fmtp:111 minptime=10;useinbandfec=1\r\n\
a=msid:- mic-solo\r\n";

    let (code, whip_head, whip_ans) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/msid_demo",
        Some("application/sdp"),
        whip_msid_offer,
    )
    .await;
    assert_eq!(code, 201);
    // RFC 8830 §3.2: recvonly WHIP Answer must not emit media-level `a=msid`
    assert!(whip_ans.contains("a=msid-semantic: WMS\r\n"));
    assert!(!whip_ans.contains("a=msid:"));
    let whip_loc = extract_header(&whip_head, "location").unwrap();
    let whip_id = whip_loc.rsplit('/').next().unwrap();

    // 2. Client-Offer WHEP subscriber inherits publisher's exact `a=msid` bindings via StreamCenter
    let whep_client_offer = whip_msid_offer
        .replace("a=sendonly", "a=recvonly")
        .replace("a=msid:obs-main cam-hd\r\n", "")
        .replace("a=msid:obs-backup cam-hd\r\n", "")
        .replace("a=msid:- mic-solo\r\n", "");
    let (code, whep_head, whep_ans) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/msid_demo",
        Some("application/sdp"),
        &whep_client_offer,
    )
    .await;
    assert_eq!(code, 201);
    assert!(whep_ans.contains("a=msid-semantic: WMS obs-main obs-backup\r\n"));
    assert!(whep_ans.contains("a=msid:obs-main cam-hd\r\n"));
    assert!(whep_ans.contains("a=msid:obs-backup cam-hd\r\n"));
    assert!(whep_ans.contains("a=msid:- mic-solo\r\n"));

    // Verify primary video SSRC carries `a=ssrc:<v_ssrc> msid:obs-main cam-hd` while RTX SSRC does NOT!
    let fid_line = whep_ans
        .lines()
        .find(|l| l.starts_with("a=ssrc-group:FID "))
        .unwrap();
    let mut fid_parts = fid_line["a=ssrc-group:FID ".len()..].split_whitespace();
    let whep_v_ssrc: u32 = fid_parts.next().unwrap().parse().unwrap();
    let whep_rtx_ssrc: u32 = fid_parts.next().unwrap().parse().unwrap();
    assert!(
        whep_ans.contains(&format!("a=ssrc:{whep_v_ssrc} msid:obs-main cam-hd\r\n")),
        "primary video SSRC must carry legacy-compatible RFC 5576 msid"
    );
    assert!(
        !whep_ans.contains(&format!("a=ssrc:{whep_rtx_ssrc} msid:")),
        "RTX SSRC must never carry msid"
    );
    let whep_loc = extract_header(&whep_head, "location").unwrap();
    let whep_id = whep_loc.rsplit('/').next().unwrap();

    // 3. Empty-POST Server-Offer WHEP subscriber also inherits upstream `a=msid` bindings
    let (code, _, srv_offer_sdp) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/msid_demo",
        None,
        "",
    )
    .await;
    assert_eq!(code, 201);
    assert!(srv_offer_sdp.contains("a=msid-semantic: WMS obs-main obs-backup\r\n"));
    assert!(srv_offer_sdp.contains("a=msid:obs-main cam-hd\r\n"));
    assert!(srv_offer_sdp.contains("a=msid:obs-backup cam-hd\r\n"));
    assert!(srv_offer_sdp.contains("a=msid:- mic-solo\r\n"));

    // 4. Verify observability snapshots on both WHIP & WHEP sessions
    for sess_id in [whip_id, whep_id] {
        let (code, _, snap_body) = send_http_request(
            http_port,
            "GET",
            &format!("/rest/v1/sessions/{sess_id}"),
            None,
            "",
        )
        .await;
        assert_eq!(code, 200);
        let snap: serde_json::Value = serde_json::from_str(&snap_body).unwrap();
        assert_eq!(
            snap["snapshot"]["signaling"]["msid_semantic"],
            "WMS obs-main obs-backup"
        );
        assert_eq!(
            snap["snapshot"]["signaling"]["video_msid"],
            "obs-main cam-hd, obs-backup cam-hd"
        );
        assert_eq!(snap["snapshot"]["signaling"]["audio_msid"], "- mic-solo");
    }

    // 5. Fallback when publisher has no `a=msid` -> sanitized `<app>-<stream_name>` stream ID
    let (code, _, _) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/plain_cam",
        Some("application/sdp"),
        SAMPLE_OFFER,
    )
    .await;
    assert_eq!(code, 201);
    let (code, _, fallback_offer) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/plain_cam",
        None,
        "",
    )
    .await;
    assert_eq!(code, 201);
    assert!(fallback_offer.contains("a=msid-semantic: WMS live-plain_cam\r\n"));
    assert!(fallback_offer.contains("a=msid:live-plain_cam video-0\r\n"));
    assert!(fallback_offer.contains("a=msid:live-plain_cam audio-1\r\n"));
}
