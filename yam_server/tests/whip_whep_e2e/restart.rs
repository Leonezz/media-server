//! Migrate a live publisher to a new ICE socket while reusing the SRTP context.
use super::{
    http::{extract_header, send_http_request, send_http_request_with_headers, wait_for_session},
    peer::{
        WHEP_OFFER, WHIP_OFFER, establish_ice_dtls_srtp_client, offer_with_fingerprint,
        parse_answer_ice_and_port,
    },
    services,
};
use tokio::time::{Duration, sleep};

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

pub(super) async fn migrate_publisher() {
    use stun_formats::{
        attributes::{
            rfc8445::{IceControlling, UseCandidate},
            rfc8489::Username,
        },
        builder::Signing,
        header::TransactionId,
        message::Message as StunMessage,
        methods::StunMethod,
    };

    let services = services::start().await;
    let http_port = services.port;

    // 1. Establish WHIP publisher
    let whip_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let whip_offer = offer_with_fingerprint(WHIP_OFFER, &whip_cert.sha256_fingerprint);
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
    wait_for_session(http_port, &whip_id, |report| {
        report["snapshot"]["srtp"]["rtp_ok"] == 1
    })
    .await;

    // 2. Establish WHEP subscriber
    let whep_cert = webrtc_server::cert::ServerCertificate::generate().unwrap();
    let whep_offer = offer_with_fingerprint(&WHEP_OFFER, &whep_cert.sha256_fingerprint);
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
    assert_ne!(new_srv_ufrag, whip_ufrag);
    assert_ne!(new_srv_pwd, whip_pwd);

    // 4. Migrate WHIP publisher onto a brand-new UDP socket WITHOUT re-running DTLS!
    let whip_sock_2 = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    whip_sock_2
        .connect(format!("127.0.0.1:{udp_port}"))
        .await
        .unwrap();
    let bind_new = StunMessage::request(StunMethod::BINDING, TransactionId::new_random())
        .attr(&Username(format!("{new_srv_ufrag}:restartedClientUfrag")))
        .unwrap()
        .attr(&IceControlling(777))
        .unwrap()
        .attr(&UseCandidate)
        .unwrap()
        .finish(Signing::fingerprint().with_short_term_integrity(&new_srv_pwd))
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
    if let Err(error) = sender.await {
        assert!(error.is_cancelled());
    }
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
    assert!(snap["snapshot"]["ice"].get("local_ufrag").is_none());
    assert!(!snap_body.contains(&new_srv_ufrag));
    assert!(!snap_body.contains(&new_srv_pwd));
    services.tasks.shutdown().await;
}
