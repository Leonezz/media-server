use std::time::Duration;

use stun_formats::{
    attributes::{
        rfc8445::{IceControlling, Priority, UseCandidate},
        rfc8489::Username,
    },
    builder::Signing,
    header::TransactionId,
    message::Message as StunMessage,
    methods::StunMethod,
};

use super::*;
use crate::{cert::WebRtcCertificate, ice::IceAgentConfig};

fn nomination_request(transport: &TransportEngine) -> Vec<u8> {
    StunMessage::request(StunMethod::BINDING, TransactionId::new_random())
        .attr(&Username(format!(
            "{}:remote",
            transport.ice().local_ufrag()
        )))
        .unwrap()
        .attr(&Priority(0x6e00_1eff))
        .unwrap()
        .attr(&IceControlling(12345))
        .unwrap()
        .attr(&UseCandidate)
        .unwrap()
        .finish(Signing::fingerprint().with_short_term_integrity(transport.ice().local_pwd()))
        .unwrap()
        .encode()
        .unwrap()
}

fn nominate(transport: &mut TransportEngine, now: Instant, addr: SocketAddr) {
    let request = nomination_request(transport);
    transport
        .drive(
            now,
            TransportInput::Packet {
                transport_id: TransportId::UdpV4,
                src_addr: addr,
                data: &request,
            },
            |_| {},
        )
        .unwrap();
    let response = transport.pop_transmit().unwrap();
    assert_eq!(demux_packet(&response.bytes), DemuxKind::Stun);
    assert_eq!(transport.ice().peer_addr(), Some(addr));
}

fn active(now: Instant) -> TransportEngine {
    let cert = WebRtcCertificate::generate().unwrap();
    let mut ice = IceAgent::new(now, IceAgentConfig::default());
    ice.set_remote_credentials("remote".into(), "password".into());
    TransportEngine::new(
        ice,
        DtlsSession::new_client(cert.dtls_cert, now).unwrap(),
        None,
    )
}

#[test]
fn relay_only_never_accepts_a_direct_path_even_across_an_empty_rebind() {
    let now = Instant::now();
    let mut ice = IceAgent::new_relay_only(now, IceAgentConfig::default());
    let addr: SocketAddr = "127.0.0.1:5020".parse().unwrap();
    ice.add_local_host_candidates(
        &[addr.ip()],
        addr.port(),
        Some(crate::transport::TcpPorts {
            v4: Some(addr.port()),
            v6: Some(addr.port()),
        }),
    );
    assert!(ice.local_candidates().next().is_none());
    ice.set_remote_credentials("remote".into(), "password".into());
    let mut engine = TransportEngine::new(
        ice,
        DtlsSession::new_server(WebRtcCertificate::generate().unwrap().dtls_cert, now).unwrap(),
        None,
    );
    let request = nomination_request(&engine);
    let src_addr = "127.0.0.1:9000".parse().unwrap();
    let direct = engine
        .ice
        .handle_packet(now, TransportId::UdpV4, src_addr, &request);
    assert!(direct.poll.transmits.is_empty());
    assert!(engine.ice().selected_pair().is_none());
    let hello = active(now)
        .dtls
        .handle_timeout(now)
        .unwrap()
        .outgoing_packets
        .remove(0);
    engine
        .drive(
            now,
            TransportInput::Packet {
                transport_id: TransportId::UdpV4,
                src_addr,
                data: &hello,
            },
            |_| {},
        )
        .unwrap();
    assert!(engine.ice().selected_pair().is_none());
    assert!(engine.pop_transmit().is_none());

    // Losing all matching interfaces for one generation must not change policy.
    engine.begin_restart(now, Some((&[], 5021)));
    engine.begin_restart(now, Some((&[addr.ip()], 5022)));
    assert!(engine.ice().local_candidates().next().is_none());
}

#[test]
fn dtls_retransmits_only_on_a_selected_path_and_stops_at_consent_expiry() {
    let now = Instant::now();
    let mut engine = active(now);
    assert_eq!(engine.next_timeout(), engine.ice().next_timeout());
    engine.drive(now, TransportInput::Timeout, |_| {}).unwrap();
    assert!(engine.pop_transmit().is_none());
    let addr = "127.0.0.1:4500".parse().unwrap();
    nominate(&mut engine, now, addr);
    let hello = engine.pop_transmit().unwrap();
    assert_eq!(demux_packet(&hello.bytes), DemuxKind::Dtls);
    let retry = engine.next_timeout().unwrap();
    assert!(retry > now);
    engine
        .drive(retry, TransportInput::Timeout, |_| {})
        .unwrap();
    assert_eq!(engine.pop_transmit().unwrap().dst, addr);
    let mut closed = Vec::new();
    for _ in 0..2 {
        engine
            .drive(
                now + Duration::from_secs(31),
                TransportInput::Timeout,
                |event| {
                    if let TransportEvent::Closed(reason) = event {
                        closed.push(reason);
                    }
                },
            )
            .unwrap();
    }
    assert_eq!(closed, [CloseReason::ConsentExpired]);
    assert!(engine.next_timeout().is_none());
    assert!(engine.pop_transmit().is_none());
}

#[test]
fn early_dtls_replies_use_the_incoming_tcp_connection() {
    let now = Instant::now();
    let cert = WebRtcCertificate::generate().unwrap();
    let mut server = TransportEngine::new(
        IceAgent::new(now, IceAgentConfig::default()),
        DtlsSession::new_server(cert.dtls_cert, now).unwrap(),
        None,
    );
    let mut client = active(now);
    let hello = client
        .dtls
        .handle_timeout(now)
        .unwrap()
        .outgoing_packets
        .remove(0);
    let src_addr = "127.0.0.1:2345".parse().unwrap();
    server
        .drive(
            now,
            TransportInput::Packet {
                transport_id: TransportId::Tcp(42),
                src_addr,
                data: &hello,
            },
            |_| {},
        )
        .unwrap();
    let reply = server.pop_transmit().unwrap();
    assert_eq!(reply.transport_id, TransportId::Tcp(42));
    assert_eq!(reply.dst, src_addr);
    assert!(!reply.is_media);
    assert!(server.ice().selected_pair().is_none());
    assert!(server.send_rtp(now, &[0; 12], 1200).unwrap().is_none());
}

#[test]
fn a_late_answer_starts_dtls_on_the_selected_path_and_ice_restart_keeps_it() {
    let now = Instant::now();
    let server_cert = WebRtcCertificate::generate().unwrap();
    let client_cert = WebRtcCertificate::generate().unwrap();
    let mut ice = IceAgent::new(now, IceAgentConfig::default());
    ice.set_remote_credentials("remote".into(), "password".into());
    let mut engine = TransportEngine::new(
        ice,
        DtlsSession::new_server(client_cert.dtls_cert.clone(), now).unwrap(),
        None,
    );
    engine.await_answer();
    let peer = "127.0.0.1:3256".parse().unwrap();
    let early = active(now)
        .dtls
        .handle_timeout(now)
        .unwrap()
        .outgoing_packets
        .remove(0);
    engine
        .drive(
            now,
            TransportInput::Packet {
                transport_id: TransportId::UdpV4,
                src_addr: peer,
                data: &early,
            },
            |event| assert!(!matches!(event, TransportEvent::DtlsReceived)),
        )
        .unwrap();
    assert!(engine.pop_transmit().is_none());
    nominate(&mut engine, now, peer);
    assert!(engine.pop_transmit().is_none());
    engine
        .set_answer(
            Some(server_cert.sha256_fingerprint.to_lowercase()),
            Some(DtlsSession::new_client(client_cert.dtls_cert, now).unwrap()),
        )
        .unwrap();
    engine
        .drive(
            now,
            TransportInput::RemoteIce {
                ufrag: "remote".into(),
                pwd: "password".into(),
                candidates: &[],
            },
            |_| {},
        )
        .unwrap();
    let mut remote = DtlsSession::new_server(server_cert.dtls_cert, now).unwrap();
    let mut ready = 0;
    while let Some(tx) = engine.pop_transmit() {
        assert_eq!(tx.dst, peer);
        let poll = remote.handle_packet(now, &tx.bytes).unwrap();
        for data in poll.outgoing_packets {
            engine
                .drive(
                    now,
                    TransportInput::Packet {
                        transport_id: TransportId::UdpV4,
                        src_addr: peer,
                        data: &data,
                    },
                    |event| {
                        if let TransportEvent::Established {
                            peer_fingerprint, ..
                        } = event
                        {
                            assert_eq!(peer_fingerprint, server_cert.sha256_fingerprint);
                            ready += 1;
                        }
                    },
                )
                .unwrap();
        }
    }
    assert_eq!(ready, 1);
    assert!(engine.is_srtp_ready());
    assert!(engine.set_answer(None, None).is_err());
    engine.begin_restart(now, None);
    assert!(engine.is_srtp_ready());
    let rtp = [0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 42];
    assert!(engine.send_rtp(now, &rtp, rtp.len()).is_err());
    assert!(engine.pop_transmit().is_none());
    let max_len = rtp.len() + engine.srtp.as_ref().unwrap().outbound.rtp_tag_len();
    assert_eq!(engine.send_rtp(now, &rtp, max_len).unwrap(), Some(max_len));
    assert_eq!(engine.pop_transmit().unwrap().dst, peer);
    engine
        .drive(
            now,
            TransportInput::RemoteIce {
                ufrag: "remote".into(),
                pwd: "new-password".into(),
                candidates: &[],
            },
            |_| {},
        )
        .unwrap();
    let new_peer = "127.0.0.1:5678".parse().unwrap();
    nominate(&mut engine, now, new_peer);
    assert!(engine.pop_transmit().is_none());
    let mut next = rtp;
    next[3] += 1;
    engine.send_rtp(now, &next, 1200).unwrap().unwrap();
    assert_eq!(engine.pop_transmit().unwrap().dst, new_peer);
}

#[test]
fn missing_fingerprint_is_terminal_and_discards_the_flight() {
    let now = Instant::now();
    let mut engine = active(now);
    let mut closed = Vec::new();
    let poll = DtlsPollResult {
        peer_fingerprint: Some("AB:CD".into()),
        outgoing_packets: vec![vec![22, 1]],
        ..Default::default()
    };
    let result = engine.apply_dtls(
        now,
        poll,
        Some((TransportId::Tcp(7), "127.0.0.1:3000".parse().unwrap())),
        &mut |event| {
            if let TransportEvent::Closed(reason) = event {
                closed.push(reason);
            }
        },
    );
    assert!(result.is_err());
    assert_eq!(closed, [CloseReason::FingerprintMissing]);
    assert!(engine.is_closed());
    assert!(!engine.is_srtp_ready());
    assert!(engine.pop_transmit().is_none());
    assert!(engine.next_timeout().is_none());
}

#[test]
fn negotiated_primary_and_repair_fit_protected_mtu_with_word_padding() {
    let map = crate::negotiate::NegotiatedExtMap {
        mid: Some(1),
        abs_send_time: Some(2),
        transport_wide_cc: Some(3),
        rtp_stream_id: Some(4),
        repaired_rtp_stream_id: Some(24),
    };
    assert!(map.packetizer_mtu(32, "video", Some("hi"), true).is_err());
    for mtu in 1197..=1201 {
        let limit = map.packetizer_mtu(mtu, "video", Some("hi"), true).unwrap();
        for repair in [false, true] {
            let ext = map
                .outbound_extension(
                    Some("video"),
                    Some("hi"),
                    repair,
                    std::time::SystemTime::UNIX_EPOCH,
                    123,
                )
                .unwrap()
                .unwrap();
            let payload = limit - 12 + if repair { 2 } else { 0 };
            let protected =
                12 + ext.encoded_len() + payload.next_multiple_of(4) + crate::srtp::MAX_RTP_TAG_LEN;
            assert!(protected <= mtu);
        }
    }
}
