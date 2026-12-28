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

#[test]
fn early_padding_is_bounded_and_does_not_survive_a_jump_or_source_change() {
    let now = Instant::now();
    let mut padding = EarlyPadding::new(Duration::from_millis(200));
    let probe = |seq| {
        let header = rtp_formats::header::RtpHeaderBuilder::new(Default::default())
            .ssrc(42)
            .sequence_number(seq)
            .build();
        RtpTrivialPacket::new(header, Bytes::new()).with_padding(8)
    };
    for seq in 0..=EarlyPadding::MAX_PROBES as u16 {
        padding.defer(now, Some(42), probe(seq));
    }
    assert_eq!(padding.pending.len(), EarlyPadding::MAX_PROBES);
    let upper = EarlyPadding::MAX_PROBES as u16 + 1;
    let ready = padding.take_missing(now, 42, upper, |_| true);
    assert_eq!(ready.len(), EarlyPadding::MAX_PROBES);
    assert_eq!(ready[0].1.header.sequence_number, 1);
    for (source, sequence) in [(43, 10), (42, 20_000)] {
        padding.defer(now, Some(42), probe(11));
        assert!(
            padding
                .take_missing(now, source, sequence, |_| false)
                .is_empty()
        );
        assert!(padding.take_missing(now, 42, 12, |_| true).is_empty());
    }
    for seq in [0, u16::MAX, 0] {
        padding.defer(now, Some(42), probe(seq));
    }
    let ready = padding.take_missing(now, 42, 1, |_| true);
    assert_eq!(
        ready
            .iter()
            .map(|(_, p)| p.header.sequence_number)
            .collect::<Vec<_>>(),
        [u16::MAX, 0]
    );
}

#[test]
fn inbound_extensions_distinguish_invalid_identifiers_from_absence() {
    let ids = NegotiatedExtMap {
        mid: Some(1),
        rtp_stream_id: Some(2),
        repaired_rtp_stream_id: Some(16),
        transport_wide_cc: Some(5),
        ..Default::default()
    };
    let field = |id, bytes| RtpHeaderExtensionEntry {
        id,
        payload: Bytes::from_static(bytes),
    };
    assert!(ids.inbound_extensions(None).unwrap().mid.is_none());
    for id in [1, 2, 16] {
        for payload in [&b""[..], &[0xff], b"f\0", b"f g"] {
            let ext = RtpHeaderExtension::from_two_byte_entries(&[field(id, payload)]).unwrap();
            assert!(ids.inbound_extensions(Some(&ext)).is_none());
        }
        let dup = RtpHeaderExtension::from_entries(&[field(id, b"f"), field(id, b"h")]).unwrap();
        assert!(ids.inbound_extensions(Some(&dup)).is_none());
    }
    let ext =
        RtpHeaderExtension::from_entries(&[field(1, b"0"), field(16, b"f"), field(5, b"\x00\x07")])
            .unwrap();
    let parsed = ids.inbound_extensions(Some(&ext)).unwrap();
    assert_eq!(parsed.mid.as_deref(), Some(&b"0"[..]));
    assert_eq!(parsed.repaired_rid.as_deref(), Some(&b"f"[..]));
    assert_eq!(parsed.twcc, Some(7));
}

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

fn start_turn(now: Instant) -> (TransportEngine, SocketAddr, StunMessage) {
    use crate::{ice::ResolvedIceServer, types::IceServerConfig};
    let server = "127.0.0.1:3478".parse().unwrap();
    let mut ice = IceAgent::new_relay_only(
        now,
        IceAgentConfig {
            establish_timeout: Duration::from_secs(90),
            ice_servers: vec![ResolvedIceServer {
                addr: server,
                config: IceServerConfig::turn(
                    "turn:127.0.0.1:3478",
                    "PRIVATE_NAME",
                    "PRIVATE_PASSWORD",
                ),
            }],
            ..IceAgentConfig::default()
        },
    );
    ice.add_udp_gather_base(TransportId::UdpV4, "127.0.0.1:5000".parse().unwrap());
    let mut engine = TransportEngine::new(
        ice,
        DtlsSession::new_server(WebRtcCertificate::generate().unwrap().dtls_cert, now).unwrap(),
        None,
    );
    engine
        .drive(now, TransportInput::Start(&[]), |_| {})
        .unwrap();
    let request = StunMessage::decode(&engine.pop_transmit().unwrap().bytes).unwrap();
    assert_eq!(request.message_method(), turn_formats::methods::ALLOCATE);
    (engine, server, request)
}

fn receive_turn(
    engine: &mut TransportEngine,
    now: Instant,
    server: SocketAddr,
    response: StunMessage,
) {
    engine
        .drive(
            now,
            TransportInput::Packet {
                transport_id: TransportId::UdpV4,
                src_addr: server,
                data: &response.encode().unwrap(),
            },
            |_| {},
        )
        .unwrap();
}

#[test]
fn ice_samples_local_rejection_failures_without_closing_the_transport() {
    use stun_formats::errors::StunMessageError;
    use stun_proto::validation::encode_stun_error;
    use yams_diagnostics::{DiagnosticReport, find_source};

    let now = Instant::now();
    let mut engine = active(now);
    let request = StunMessage::decode(&nomination_request(&engine)).unwrap();
    let realm = "PRIVATE_REALM".repeat(6000);
    let error =
        encode_stun_error(&request, 401, None, Some((&realm, "PRIVATE_NONCE")), None).unwrap_err();
    let poll = IcePoll {
        failures: (0..5).map(|_| error.clone().into()).collect(),
        ..IcePoll::default()
    };
    engine.apply_ice(now, poll, &mut |_| {}).unwrap();
    let (count, failure) = engine.pop_ice_failure().unwrap();
    assert_eq!(count, 4);
    assert!(matches!(failure, IceFailure::StunRejection(_)));
    assert!(matches!(
        find_source::<StunMessageError>(&failure),
        Some(StunMessageError::MessageTooLong)
    ));
    let report = DiagnosticReport::capture(&failure);
    assert_eq!(report.code(), "stun.message_too_long");
    assert!(!format!("{failure:?} {report}").contains("PRIVATE"));
    assert!(engine.pop_ice_failure().is_none());

    // The first failure of the next window is sampled even between powers of two.
    engine
        .apply_ice(
            now + Duration::from_secs(60),
            IcePoll {
                failures: vec![error.into()],
                ..IcePoll::default()
            },
            &mut |_| {},
        )
        .unwrap();
    assert_eq!(engine.pop_ice_failure().unwrap().0, 6);
    assert!(engine.pop_ice_failure().is_none());
    assert!(!engine.is_closed());
}

#[test]
fn turn_rejection_keeps_the_transaction_and_never_falls_back_to_direct() {
    use stun_formats::attributes::rfc8489::ErrorCode;
    use turn_proto::errors::{TurnFailure, TurnOperation};
    use yams_diagnostics::{DiagnosticReport, find_source};
    let now = Instant::now();
    let (mut engine, server, request) = start_turn(now);
    let denied = StunMessage::error_response(&request)
        .attr(&ErrorCode::with_reason(403, "PRIVATE_RESPONSE"))
        .unwrap()
        .finish(Signing::fingerprint())
        .unwrap();
    receive_turn(&mut engine, now, server, denied);
    let (count, error) = engine.pop_ice_failure().unwrap();
    assert_eq!(count, 1);
    assert!(matches!(
        find_source::<TurnFailure>(&error),
        Some(TurnFailure::Rejected {
            operation: TurnOperation::Allocate,
            status: 403
        })
    ));
    let report = DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "turn.rejected");
    assert!(report.to_string().contains("status=403"));
    assert!(!format!("{report} {error:?}").contains("PRIVATE"));
    assert!(engine.pop_ice_failure().is_none());
    assert!(!engine.is_closed());
    assert!(engine.ice().local_candidates().next().is_none());
    assert!(engine.pop_transmit().is_none());
}

#[test]
fn turn_transaction_timeout_precedes_the_independent_ice_deadline() {
    use turn_proto::errors::{TurnFailure, TurnOperation};
    let (mut engine, _, _) = start_turn(Instant::now());
    for _ in 0..16 {
        let deadline = engine.next_timeout().unwrap();
        engine
            .drive(deadline, TransportInput::Timeout, |_| {})
            .unwrap();
        if let Some((1, error)) = engine.pop_ice_failure() {
            assert!(matches!(
                yams_diagnostics::find_source::<TurnFailure>(&error),
                Some(TurnFailure::Timeout {
                    operation: TurnOperation::Allocate
                })
            ));
            assert!(!engine.is_closed());
            let next = engine.next_timeout().unwrap();
            assert!(next > deadline);
            engine.drive(next, TransportInput::Timeout, |_| {}).unwrap();
            assert_eq!(engine.close_reason(), Some(CloseReason::IceTimeout));
            return;
        }
    }
    panic!("TURN timeout was lost");
}

#[test]
fn turn_channel_setup_is_control_and_oversized_media_is_never_queued() {
    use turn_formats::{attributes::rfc8656::XorRelayedAddress, methods};
    let now = Instant::now();
    let (mut engine, server, request) = start_turn(now);
    let allocated = StunMessage::success_response(&request)
        .attr(&XorRelayedAddress::new("192.0.2.1:50000".parse().unwrap()))
        .unwrap()
        .finish(Signing::fingerprint())
        .unwrap();
    receive_turn(&mut engine, now, server, allocated);
    let peer = "203.0.113.5:5001".parse().unwrap();
    let route = Some((TransportId::TurnRelay(0), peer));
    assert!(engine.queue(now, Bytes::from_static(b"media"), true, route));
    let bind = engine.pop_transmit().unwrap();
    assert_eq!(
        StunMessage::decode(&bind.bytes).unwrap().message_method(),
        methods::CHANNEL_BIND
    );
    assert!(!bind.is_media && bind.history.is_none());
    let payload = engine.pop_transmit().unwrap();
    assert_eq!(
        StunMessage::decode(&payload.bytes)
            .unwrap()
            .message_method(),
        methods::SEND
    );
    assert!(payload.is_media);
    assert_eq!(payload.dst, server);
    let oversized = Bytes::from(vec![0; 65536]);
    for _ in 0..10 {
        assert!(!engine.queue(now, oversized.clone(), true, route));
    }
    assert!(engine.pop_transmit().is_none());
    let (count, error) = engine.pop_ice_failure().unwrap();
    assert_eq!(count, 8);
    assert!(
        yams_diagnostics::find_source::<turn_formats::errors::TurnMessageError>(&error).is_some()
    );
    assert!(
        yams_diagnostics::DiagnosticReport::capture(&error)
            .to_string()
            .contains("bytes=65536")
    );
    assert!(engine.pop_ice_failure().is_none());
    assert!(!engine.queue(
        now,
        Bytes::new(),
        true,
        Some((TransportId::TurnRelay(99), peer))
    ));
    assert!(engine.pop_ice_failure().is_none());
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
    assert!(engine.send_close_notify(now).unwrap());
    assert!(!engine.send_close_notify(now).unwrap());
    let alert = engine.pop_transmit().unwrap();
    assert!(!alert.is_media);
    assert_eq!(alert.dst, new_peer);
    assert!(remote.handle_packet(now, &alert.bytes).unwrap().closed);
    assert!(engine.pop_transmit().is_none());
    assert!(engine.is_closed());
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
