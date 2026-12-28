//! Migrate a live publisher to a new ICE socket while reusing the SRTP context.
use super::{
    http::{extract_header, send_http_request, send_http_request_with_headers, wait_for_session},
    peer::{
        WHEP_OFFER, WHIP_OFFER, establish_ice_dtls_srtp_client, is_srtp_packet,
        offer_with_fingerprint, parse_answer_ice_and_port,
    },
    services,
};
use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};
use tokio::time::{Duration, timeout};
use tokio_util::bytes::Bytes;
use wire_codec::{WireDecode, WireEncode};

fn opus_marker(seq: u8) -> Vec<u8> {
    let header = RtpHeaderBuilder::new(111u8.try_into().unwrap())
        .sequence_number(u16::from(seq))
        .timestamp(u32::from(seq) * 960)
        .ssrc(0x1122_3344)
        .build();
    // 20 ms at 48 kHz, one independently identifiable packet.
    RtpTrivialPacket::new(header, Bytes::copy_from_slice(&[0xfc, seq]))
        .encode_to_vec()
        .unwrap()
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
    let seed_rtp = opus_marker(1);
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
    let restart_frag = "m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:0\r\na=ice-ufrag:restartedClientUfrag\r\na=ice-pwd:restartedClientPassword123456\r\n";
    let (status, restart_head, restart_body) = send_http_request_with_headers(
        http_port,
        "PATCH",
        &whip_loc,
        Some("application/trickle-ice-sdpfrag"),
        &[("If-Match", "*")],
        restart_frag,
    )
    .await;
    assert_eq!(status, 200);
    let new_etag = extract_header(&restart_head, "etag").unwrap();
    assert_ne!(new_etag, whip_etag);
    let parsed_frag =
        webrtc_formats::sdp_extension::rfc8840::TrickleIceSdpFrag::parse(&restart_body).unwrap();
    let credentials = parsed_frag.credentials.into_effective();
    let new_srv_ufrag = credentials.ice_ufrag.unwrap();
    let new_srv_pwd = credentials.ice_pwd.unwrap();
    assert!(new_srv_ufrag != whip_ufrag);
    assert!(new_srv_pwd != whip_pwd);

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
    // Hold three in-flight markers from the old route until the server
    // accepts the new port. The publisher has not read its reply yet.
    let mut protect = |seq| whip_srtp.outbound.protect_rtp(&opus_marker(seq)).unwrap();
    let delayed = [2, 3, 4].map(&mut protect);
    whip_sock_2.send(&bind_new).await.unwrap();
    let new_peer = whip_sock_2.local_addr().unwrap().to_string();
    wait_for_session(http_port, &whip_id, |r| {
        let ice = &r["snapshot"]["ice"];
        ice["restart_count"] == 1 && ice["nominated"] == true && ice["peer_addr"] == new_peer
    })
    .await;
    whip_sock_1.send(&delayed[0]).await.unwrap();
    let mut stun_buf = vec![0u8; 1024];
    let n = tokio::time::timeout(Duration::from_secs(2), whip_sock_2.recv(&mut stun_buf))
        .await
        .unwrap()
        .unwrap();
    assert!(stun_formats::message::Message::verify_integrity(
        &stun_buf[..n],
        new_srv_pwd.as_bytes()
    ));

    // Cross the two paths deliberately. The old-path suffix must fill
    // the hole without resetting the selected pair or the reorder window.
    whip_sock_2.send(&protect(5)).await.unwrap();
    for packet in &delayed[1..] {
        whip_sock_1.send(packet).await.unwrap();
    }
    const LAST: u8 = 65;
    for seq in 6..=LAST {
        whip_sock_2.send(&protect(seq)).await.unwrap();
        tokio::task::yield_now().await;
    }

    timeout(Duration::from_secs(5), async {
        let mut rx_buf = vec![0u8; 4096];
        let mut expected = 2;
        let mut previous: Option<u16> = None;
        loop {
            let n = whep_sock.recv(&mut rx_buf).await.unwrap();
            let pkt = &rx_buf[..n];
            if !is_srtp_packet(pkt) {
                continue;
            }
            let plain = whep_srtp.inbound.unprotect_rtp(pkt).unwrap();
            let packet = RtpTrivialPacket::decode_exact(&plain[..]).unwrap();
            if let Some(seq) = previous {
                assert_eq!(packet.header.sequence_number, seq.wrapping_add(1));
            } else if packet.payload.as_ref() == [0xfc, 1] {
                // The subscriber joined after the seed.
                previous = Some(packet.header.sequence_number);
                continue;
            }
            previous = Some(packet.header.sequence_number);
            assert_eq!(packet.payload.as_ref(), [0xfc, expected]);
            if expected == LAST {
                break;
            }
            expected += 1;
        }
    })
    .await
    .expect("WHEP must receive all in-flight and new-path Opus markers");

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
    assert_eq!(snap["snapshot"]["srtp"]["rtp_ok"], LAST);
    assert_eq!(snap["snapshot"]["ice"]["peer_addr"], new_peer);
    assert_eq!(snap["snapshot"]["ice"]["restart_count"], 1);
    assert!(snap["snapshot"]["ice"].get("local_ufrag").is_none());
    assert!(!snap_body.contains(&new_srv_ufrag));
    assert!(!snap_body.contains(&new_srv_pwd));
    services.tasks.shutdown().await;
}
