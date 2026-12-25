//! Manual ICE and DTLS setup for tests that must control individual SRTP packets.
use tokio::time::Duration;

pub(super) const WHIP_OFFER: &str = "\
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

pub(super) static WHEP_OFFER: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| WHIP_OFFER.replace("a=sendonly", "a=recvonly"));

pub(super) fn parse_answer_ice_and_port(answer_sdp: &str) -> (String, String, u16) {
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

pub(super) fn offer_with_fingerprint(offer: &str, fingerprint: &str) -> String {
    offer.replace(
        "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99",
        fingerprint,
    )
}

pub(super) async fn establish_ice_dtls_srtp_client(
    server_udp_port: u16,
    server_ufrag: &str,
    server_pwd: &str,
    client_ufrag: &str,
    client_cert: webrtc_server::cert::ServerCertificate,
) -> (tokio::net::UdpSocket, webrtc_server::srtp::SrtpContextPair) {
    use std::time::Instant;
    use stun_formats::{
        attributes::rfc8489::Username, builder::Signing, header::TransactionId,
        message::Message as StunMessage, methods::StunMethod,
    };
    use webrtc_server::dtls::DtlsSession;

    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = format!("127.0.0.1:{}", server_udp_port);
    sock.connect(&server_addr).await.unwrap();

    // 1. STUN Binding Request
    let stun_req = StunMessage::request(StunMethod::BINDING, TransactionId::new_random())
        .attr(&Username(format!("{}:{}", server_ufrag, client_ufrag)))
        .unwrap()
        .finish(Signing::fingerprint().with_short_term_integrity(server_pwd))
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

    // 2. DTLS client handshake (auto-negotiates DTLS 1.3)
    let mut dtls = DtlsSession::new_client(client_cert.dtls_cert, Instant::now()).unwrap();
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
        let res = dtls.handle_packet(Instant::now(), &buf[..n]).unwrap();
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
    let srtp = webrtc_server::srtp::from_dimpl_dtls_keying_material(&km, profile, false).unwrap();
    (sock, srtp)
}

pub(super) fn is_srtp_packet(raw: &[u8]) -> bool {
    raw.len() >= 2
        && matches!(
            webrtc_server::demux::demux_packet(raw),
            webrtc_server::demux::DemuxKind::RtpOrRtcp
        )
        && !(192..=223).contains(&raw[1])
}

pub(super) fn is_srtcp_packet(raw: &[u8]) -> bool {
    raw.len() >= 2
        && matches!(
            webrtc_server::demux::demux_packet(raw),
            webrtc_server::demux::DemuxKind::RtpOrRtcp
        )
        && (192..=223).contains(&raw[1])
}
