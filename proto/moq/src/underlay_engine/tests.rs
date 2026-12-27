use moq_formats::webtransport::{
    H3_SETTING_ENABLE_CONNECT_PROTOCOL, H3_SETTING_H3_DATAGRAM, H3_SETTING_MAX_FIELD_SECTION_SIZE,
    H3_SETTING_WT_ENABLED, WebTransportConnectResponse, error_code::*, qpack::HeaderField,
};
use tokio_util::bytes::BytesMut;
use wire_codec::WireDecode;

use super::{
    streams::{MAX_PRE_CONNECT_BYTES, MAX_PRE_CONNECT_DATAGRAMS, MAX_PRE_CONNECT_STREAMS},
    *,
};

fn bi(index: u64) -> StreamId {
    StreamId::new(Side::Client, Dir::Bi, index)
}
fn uni(index: u64) -> StreamId {
    StreamId::new(Side::Client, Dir::Uni, index)
}
fn peer_control_id() -> StreamId {
    StreamId::new(Side::Server, Dir::Uni, 0)
}

fn server() -> UnderlayFramingEngine {
    let mut server = UnderlayFramingEngine::from_alpn(ALPN_H3, "/moq").unwrap();
    let init = server.on_connection_established();
    assert!(matches!(
        init.actions.as_slice(),
        [UnderlayAction::OpenH3ControlUni { .. }]
    ));
    assert!(init.events.is_empty());
    server
}

fn client() -> UnderlayFramingEngine {
    let mut client =
        UnderlayFramingEngine::new_client_from_alpn(ALPN_H3, "localhost:4443", "/moq").unwrap();
    let init = client.on_connection_established();
    assert!(matches!(
        init.actions.as_slice(),
        [UnderlayAction::OpenH3ControlUni { .. }]
    ));
    assert!(init.events.is_empty());
    client
}

fn deliver_settings(server: &mut UnderlayFramingEngine) -> UnderlayPoll {
    server.handle_stream_data(uni(0), &H3Frame::encode_client_control_stream_init(), false)
}

fn open_client(client: &mut UnderlayFramingEngine, id: StreamId) -> Bytes {
    let poll = client.handle_stream_data(
        peer_control_id(),
        &H3Frame::encode_control_stream_init(),
        false,
    );
    let [UnderlayAction::OpenClientWtConnectBi { initial_bytes }] = poll.actions.as_slice() else {
        panic!("expected CONNECT after server SETTINGS");
    };
    client.register_client_wt_connect_stream(id);
    assert!(client.negotiated_version().is_none());
    assert!(client.encode_local_stream_open_prefix(Dir::Bi).is_err());
    initial_bytes.clone()
}

fn connect_bytes() -> Bytes {
    open_client(&mut client(), bi(0))
}

fn accepted() -> Bytes {
    WebTransportConnectRequest::encode_accept_response(Some("moqt-23")).unwrap()
}

fn assert_closed(poll: &UnderlayPoll, expected: u64) {
    assert!(poll.events.is_empty(), "unexpected application delivery");
    assert!(
        matches!(poll.actions.as_slice(), [UnderlayAction::CloseConnection { code, .. }] if *code == expected),
        "expected {expected:#x}, got {poll:?}"
    );
    assert!(poll.failure.is_some());
}

fn assert_ready(poll: &UnderlayPoll) {
    assert!(poll.failure.is_none());
    assert!(
        matches!(
            poll.events.first(),
            Some(UnderlayEvent::SessionReady {
                kind: MoqUnderlayKind::WebTransport,
                version: MoqtVersion::Draft23
            })
        ),
        "expected session ready"
    );
}

fn response_status(poll: &UnderlayPoll, expected_fin: bool) -> u16 {
    let [
        UnderlayAction::WriteRawQuicStream {
            stream_id,
            bytes,
            fin,
        },
    ] = poll.actions.as_slice()
    else {
        panic!("expected HTTP response");
    };
    assert_eq!(*stream_id, bi(0));
    assert_eq!(*fin, expected_fin);
    let H3Frame::Headers(fields) = H3Frame::decode_exact(bytes.clone()).unwrap() else {
        panic!("missing response headers");
    };
    WebTransportConnectResponse::from_headers(&fields)
        .unwrap()
        .status
}

fn commit_response(
    server: &mut UnderlayFramingEngine,
    id: StreamId,
    pending: &UnderlayPoll,
) -> UnderlayPoll {
    assert!(pending.failure.is_none() && pending.events.is_empty());
    assert!(matches!(
        pending.actions.as_slice(),
        [UnderlayAction::WriteRawQuicStream { stream_id, fin: false, .. }] if *stream_id == id
    ));
    assert_eq!(server.negotiated_version(), None);
    let poll = server.on_stream_write_complete(id).expect("pending 2xx");
    assert_ready(&poll);
    assert!(server.on_stream_write_complete(id).is_none());
    poll
}

fn establish_server(peer: &mut UnderlayFramingEngine) -> UnderlayPoll {
    deliver_settings(peer);
    let pending = peer.handle_stream_data(bi(0), &connect_bytes(), false);
    commit_response(peer, bi(0), &pending)
}

#[test]
fn raw_quic_requires_exact_draft_alpn_and_preserves_application_data() {
    assert_eq!(ALPN_MOQT, b"moqt-23");
    for invalid in [
        b"".as_slice(),
        b"moqt",
        b"moqt-22",
        b"moqt-023",
        b"moqt-24",
        b"PRIVATE",
        b"h3-29",
    ] {
        let error = UnderlayFramingEngine::from_alpn(invalid, "/moq").unwrap_err();
        assert!(!format!("{error:?} {error}").contains("PRIVATE"));
        assert!(UnderlayFramingEngine::new_client_from_alpn(invalid, "localhost", "/moq").is_err());
    }
    for mut raw in [
        UnderlayFramingEngine::from_alpn(ALPN_MOQT, "/moq").unwrap(),
        UnderlayFramingEngine::new_client_from_alpn(ALPN_MOQT, "localhost", "/moq").unwrap(),
    ] {
        assert_eq!(raw.negotiated_version(), Some(MoqtVersion::Draft23));
        let init = raw.on_connection_established();
        assert!(init.actions.is_empty());
        assert!(matches!(
            init.events.as_slice(),
            [UnderlayEvent::SessionReady {
                kind: MoqUnderlayKind::RawQuic,
                version: MoqtVersion::Draft23
            }]
        ));
        assert!(
            raw.encode_local_stream_open_prefix(Dir::Uni)
                .unwrap()
                .is_none()
        );
        let data = Bytes::from_static(&[0x40, 0x54, 0x00]);
        assert_eq!(raw.wrap_outgoing_datagram(data.clone()).unwrap(), data);
        assert!(
            matches!(raw.handle_stream_data(uni(0), &data, true).events.as_slice(),
            [UnderlayEvent::AppUniStreamData { data: body, fin: true, .. }] if body == &data)
        );
    }
}

#[test]
fn malformed_webtransport_data_and_unknown_alpn_are_safe() {
    let mut server = server();
    let poll = server.handle_datagram(Bytes::new());
    assert_closed(&poll, H3_ID_ERROR);
    assert!(
        matches!(poll.actions.as_slice(), [UnderlayAction::CloseConnection { reason, .. }]
        if reason == "malformed WebTransport message")
    );
    let cause = poll.failure.unwrap();
    assert!(yams_diagnostics::find_source::<MoqFormatError>(&cause).is_some());
}

#[test]
fn client_waits_for_complete_settings_and_server_defers_early_connect() {
    let mut client = client();
    let mut server = server();
    assert_eq!(server.negotiated_version(), None);
    let init = H3Frame::encode_control_stream_init();
    for byte in &init[..init.len() - 1] {
        let p = client.handle_stream_data(peer_control_id(), &[*byte], false);
        assert!(p.actions.is_empty() && p.events.is_empty());
    }
    let poll = client.handle_stream_data(peer_control_id(), &init[init.len() - 1..], false);
    let [UnderlayAction::OpenClientWtConnectBi { initial_bytes }] = poll.actions.as_slice() else {
        panic!("no CONNECT after complete SETTINGS");
    };
    let H3Frame::Headers(headers) = H3Frame::decode_exact(initial_bytes.clone()).unwrap() else {
        panic!("missing CONNECT headers");
    };
    let req = WebTransportConnectRequest::from_headers(&headers).unwrap();
    assert_eq!(req.available_protocols, ["moqt-23"]);
    client.register_client_wt_connect_stream(bi(0));
    for &byte in initial_bytes.iter() {
        let p = server.handle_stream_data(bi(0), &[byte], false);
        assert!(p.actions.is_empty() && p.events.is_empty());
    }
    assert_eq!(server.negotiated_version(), None);
    let poll = deliver_settings(&mut server);
    assert_eq!(response_status(&poll, false), 200);
    commit_response(&mut server, bi(0), &poll);
    let response = accepted();
    for byte in &response[..response.len() - 1] {
        let p = client.handle_stream_data(bi(0), &[*byte], false);
        assert!(p.actions.is_empty() && p.events.is_empty());
    }
    assert_ready(&client.handle_stream_data(bi(0), &response[response.len() - 1..], false));
    assert_eq!(client.negotiated_version(), Some(MoqtVersion::Draft23));
    assert_eq!(server.negotiated_version(), Some(MoqtVersion::Draft23));
}

#[test]
fn server_waits_for_the_last_response_byte_before_publishing_or_delivering() {
    let mut peer = server();
    deliver_settings(&mut peer);
    assert!(peer.on_stream_write_complete(bi(0)).is_none());
    let pending = peer.handle_stream_data(bi(0), &connect_bytes(), false);
    assert_eq!(response_status(&pending, false), 200);
    assert!(pending.events.is_empty());
    assert!(peer.on_stream_write_complete(uni(0)).is_none());
    assert!(peer.on_stream_write_complete(bi(1)).is_none());
    assert!(peer.encode_local_stream_open_prefix(Dir::Bi).is_err());
    assert!(peer.wrap_outgoing_datagram(Bytes::new()).is_err());
    // Several turns may pass while QUIC has no stream or connection credit.
    let data = peer.handle_stream_data(uni(1), &[0x40, 0x54, 0, b'x'], false);
    assert!(data.events.is_empty() && data.actions.is_empty());
    assert!(
        peer.handle_stream_data(uni(1), b"y", true)
            .events
            .is_empty()
    );
    assert!(
        peer.handle_datagram(Bytes::from_static(&[0, b'z']))
            .events
            .is_empty()
    );
    let committed = commit_response(&mut peer, bi(0), &pending);
    assert!(matches!(committed.events.as_slice(), [
        UnderlayEvent::SessionReady { .. },
        UnderlayEvent::AppUniStreamData { data: stream, fin: true, .. },
        UnderlayEvent::AppDatagram { data: datagram }
    ] if stream.as_ref() == b"xy" && datagram.as_ref() == b"z"));
    assert_eq!(peer.negotiated_version(), Some(MoqtVersion::Draft23));
}

#[test]
fn interrupted_response_never_commits_even_after_a_late_writable_notification() {
    for reset in [false, true] {
        let mut peer = server();
        deliver_settings(&mut peer);
        let pending = peer.handle_stream_data(bi(0), &connect_bytes(), false);
        assert_eq!(response_status(&pending, false), 200);
        assert!(pending.events.is_empty());
        if reset {
            assert_eq!(peer.release_stream(bi(0)), Some(WT_SESSION_GONE));
        } else {
            assert_closed(
                &peer.handle_stream_data(bi(0), &[], true),
                H3_REQUEST_INCOMPLETE,
            );
        }
        assert!(peer.on_stream_write_complete(bi(0)).is_none());
        assert_eq!(peer.negotiated_version(), None);
    }

    let mut peer = server();
    deliver_settings(&mut peer);
    let mut request = BytesMut::from(connect_bytes().as_ref());
    request.extend_from_slice(&[0x40, 0x41]); // illegal signal after HEADERS
    let pending = peer.handle_stream_data(bi(0), &request, false);
    assert!(pending.events.is_empty());
    let poll = peer.on_stream_write_complete(bi(0)).unwrap();
    assert_closed(&poll, H3_FRAME_UNEXPECTED);
    assert_eq!(peer.negotiated_version(), None);
}

#[test]
fn both_endpoints_require_modern_settings_and_apply_peer_field_limits() {
    for (mut endpoint, remote) in [(client(), peer_control_id()), (server(), uni(0))] {
        let mut required = vec![(H3_SETTING_H3_DATAGRAM, 1), (H3_SETTING_WT_ENABLED, 1)];
        if endpoint.role() == MoqEndpointRole::Client {
            required.push((H3_SETTING_ENABLE_CONNECT_PROTOCOL, 1));
        }
        for &(id, _) in &required {
            for advertised in [false, true] {
                let mut missing = required.clone();
                missing.retain(|(k, _)| *k != id);
                if advertised {
                    missing.push((id, 0));
                }
                missing.push((0x2c7c_f000, 1)); // An older draft cannot substitute for -17.
                let mut peer = if remote == uni(0) { server() } else { client() };
                let bytes = H3Frame::Settings(missing).encode_to_bytes().unwrap();
                let poll = peer.handle_stream_data(remote, &[&[0][..], &bytes].concat(), false);
                assert_closed(&poll, WT_REQUIREMENTS_NOT_MET);
                let error = poll.failure.as_ref().unwrap();
                assert!(matches!(
                    yams_diagnostics::find_source::<MoqFormatError>(error),
                    Some(MoqFormatError::RequiredWebTransportSetting { id: key, advertised: present })
                        if *key == id && *present == advertised
                ));
                let report = yams_diagnostics::DiagnosticReport::capture(error);
                assert_eq!(report.code(), "moq.webtransport_setting_required");
                assert!(
                    report
                        .to_string()
                        .contains(&format!("setting={id} advertised={advertised}"))
                );
                assert!(matches!(
                    poll.actions.as_slice(),
                    [UnderlayAction::CloseConnection { reason, .. }]
                        if reason == "missing required WebTransport SETTINGS"
                ));
                assert!(peer.negotiated_version().is_none());
            }
        }
        required.push((H3_SETTING_MAX_FIELD_SECTION_SIZE, 1));
        let bytes = H3Frame::Settings(required).encode_to_bytes().unwrap();
        let p = endpoint.handle_stream_data(remote, &[&[0][..], &bytes].concat(), false);
        let p = if endpoint.role() == MoqEndpointRole::Server {
            assert!(p.actions.is_empty());
            endpoint.handle_stream_data(bi(0), &connect_bytes(), false)
        } else {
            p
        };
        assert_closed(&p, H3_MESSAGE_ERROR);
        assert!(endpoint.negotiated_version().is_none());
    }
}

#[test]
fn critical_stream_lifetime_and_control_frame_order_are_enforced() {
    for (wire, code) in [
        (&[0, 1, 0][..], H3_MISSING_SETTINGS),
        (&[0, 4, 4, 1, 0, 1, 0], H3_SETTINGS_ERROR),
        (&[0, 4, 2, 0x33, 2], H3_SETTINGS_ERROR),
        (&[0, 4, 2, 2, 1], H3_SETTINGS_ERROR),
        (&[0, 0x40, 0x41], H3_FRAME_UNEXPECTED),
    ] {
        assert_closed(&server().handle_stream_data(uni(0), wire, false), code);
    }
    for trailing in [&[4, 0][..], &[1, 0], &[0, 0], &[0x40, 0x41]] {
        let mut peer = client();
        let bytes = [H3Frame::encode_control_stream_init().as_ref(), trailing].concat();
        assert_closed(
            &peer.handle_stream_data(peer_control_id(), &bytes, false),
            H3_FRAME_UNEXPECTED,
        );
        assert!(peer.negotiated_version().is_none());
    }
    for ty in [0, 2, 3] {
        let mut a = server();
        a.handle_stream_data(uni(0), &[ty], false);
        assert_closed(
            &a.handle_stream_data(uni(1), &[ty], false),
            H3_STREAM_CREATION_ERROR,
        );
        let mut b = server();
        b.handle_stream_data(uni(0), &[ty], false);
        assert_closed(
            &b.handle_stream_data(uni(0), &[], true),
            H3_CLOSED_CRITICAL_STREAM,
        );
        let mut c = server();
        c.handle_stream_data(uni(0), &[ty], false);
        assert_eq!(c.release_stream(uni(0)), Some(H3_CLOSED_CRITICAL_STREAM));
    }
}

#[test]
fn webtransport_rejects_untrusted_origins_before_ready_or_accept() {
    let allowed = "https://yams.zhuwenq.cc";
    for (origins, accepted) in [
        (vec![], true),
        (vec![allowed], true),
        (vec![allowed, allowed], false),
        (vec!["null"], false),
        (vec![""], false),
        (vec!["https://yams.zhuwenq.cc.evil.example"], false),
    ] {
        let mut server =
            server().with_browser_origins(BrowserOrigins::Only([allowed.to_owned()].into()));
        deliver_settings(&mut server);
        let H3Frame::Headers(mut headers) = H3Frame::decode_exact(connect_bytes()).unwrap() else {
            unreachable!()
        };
        headers.extend(origins.into_iter().map(|v| HeaderField::new("origin", v)));
        let bytes = H3Frame::Headers(headers).encode_to_bytes().unwrap();
        let poll = server.handle_stream_data(bi(0), &bytes, false);
        assert_eq!(
            response_status(&poll, !accepted),
            if accepted { 200 } else { 403 }
        );
        if accepted {
            commit_response(&mut server, bi(0), &poll);
        } else {
            assert!(poll.events.is_empty());
            assert!(server.on_stream_write_complete(bi(0)).is_none());
            assert!(server.negotiated_version().is_none());
        }
    }
}

#[test]
fn server_requires_a_supported_offer_and_a_matching_route_segment() {
    for (path, offered, expected) in [
        ("/moq", None, 400),
        ("/moq", Some("moqt-23"), 400),
        ("/moq", Some(r#""moqt""#), 400),
        ("/moq", Some(r#""moqt-23", invalid"#), 400),
        ("/", Some(r#""moqt-23""#), 405),
        ("/moq-other", Some(r#""moqt-23""#), 405),
        ("/moq/live", Some(r#""moqt-24", "moqt-23";flag"#), 200),
        ("/moq?x=1", Some(r#""moqt-23""#), 200),
    ] {
        let mut server = server();
        deliver_settings(&mut server);
        let H3Frame::Headers(mut fields) = H3Frame::decode_exact(connect_bytes()).unwrap() else {
            unreachable!()
        };
        fields.retain(|f| f.name != "wt-available-protocols");
        fields.iter_mut().find(|f| f.name == ":path").unwrap().value = path.to_owned();
        if let Some(value) = offered {
            fields.push(HeaderField::new("wt-available-protocols", value));
        }
        let request = H3Frame::Headers(fields).encode_to_bytes().unwrap();
        let p = server.handle_stream_data(bi(0), &request, false);
        assert_eq!(response_status(&p, expected != 200), expected);
        if expected == 200 {
            commit_response(&mut server, bi(0), &p);
        }
        assert_eq!(server.negotiated_version().is_some(), expected == 200);
    }
}

#[test]
fn successful_status_without_exactly_one_offered_protocol_is_not_ready() {
    for selections in [
        vec![],
        vec!["moqt-23"],
        vec![r#""moqt-24""#],
        vec![r#""moqt""#],
        vec![r#""moqt-23", "moqt-23""#],
        vec![r#""moqt-23""#, r#""moqt-23""#],
    ] {
        let mut client = client();
        open_client(&mut client, bi(0));
        let mut headers = vec![HeaderField::new(":status", "200")];
        headers.extend(
            selections
                .into_iter()
                .map(|s| HeaderField::new("wt-protocol", s)),
        );
        let bytes = H3Frame::Headers(headers).encode_to_bytes().unwrap();
        assert_closed(
            &client.handle_stream_data(bi(0), &bytes, false),
            WT_ALPN_ERROR,
        );
        assert!(client.negotiated_version().is_none());
        assert!(
            client
                .handle_stream_data(bi(0), &accepted(), false)
                .events
                .is_empty()
        );
    }
}

#[test]
fn client_accepts_interim_headers_and_does_not_follow_a_redirect() {
    let mut first = client();
    open_client(&mut first, bi(0));
    let interim = H3Frame::Headers(vec![HeaderField::new(":status", "103")])
        .encode_to_bytes()
        .unwrap();
    assert!(
        first
            .handle_stream_data(bi(0), &interim, false)
            .events
            .is_empty()
    );
    assert_ready(&first.handle_stream_data(bi(0), &accepted(), false));
    let mut second = client();
    open_client(&mut second, bi(0));
    let redirect = WebTransportConnectRequest::encode_response(307, None, 4096).unwrap();
    let p = second.handle_stream_data(bi(0), &redirect, true);
    assert!(matches!(
        p.failure,
        Some(MoqProtoError::ConnectRejected(307))
    ));
    assert!(matches!(
        p.actions.as_slice(),
        [UnderlayAction::CloseConnection { .. }]
    ));
    assert!(second.negotiated_version().is_none());
}

#[test]
fn early_webtransport_child_streams_preserve_fin_until_connect_completes() {
    let mut server = server();
    let mut client = client();
    let request = open_client(&mut client, bi(1)); // CONNECT id 4, quarter id 1.
    let p = server.handle_stream_data(uni(1), &[0x40, 0x54, 4, b'a'], true);
    assert!(p.events.is_empty() && p.actions.is_empty());
    let p = server.handle_stream_data(bi(2), &[0x40, 0x41, 4, b'b'], false);
    assert!(p.events.is_empty() && p.actions.is_empty());
    assert!(
        server
            .handle_stream_data(bi(2), &[], true)
            .events
            .is_empty()
    );
    assert!(
        server
            .handle_datagram(Bytes::from_static(&[1, b'd']))
            .events
            .is_empty()
    );
    assert!(
        server
            .handle_stream_data(bi(1), &request, false)
            .events
            .is_empty()
    );
    let pending = deliver_settings(&mut server);
    let poll = commit_response(&mut server, bi(1), &pending);
    assert!(poll.events.contains(&UnderlayEvent::AppUniStreamData {
        stream_id: uni(1),
        data: Bytes::from_static(b"a"),
        fin: true
    }));
    assert!(poll.events.contains(&UnderlayEvent::AppBiStreamData {
        stream_id: bi(2),
        data: Bytes::from_static(b"b"),
        fin: true
    }));
    assert!(poll.events.contains(&UnderlayEvent::AppDatagram {
        data: Bytes::from_static(b"d")
    }));
    assert_eq!(
        server
            .encode_local_stream_open_prefix(Dir::Uni)
            .unwrap()
            .unwrap()
            .as_ref(),
        [0x40, 0x54, 4]
    );
    assert_eq!(
        server
            .encode_local_stream_open_prefix(Dir::Bi)
            .unwrap()
            .unwrap()
            .as_ref(),
        [0x40, 0x41, 4]
    );
    assert_eq!(
        server
            .wrap_outgoing_datagram(Bytes::from_static(b"d"))
            .unwrap()
            .as_ref(),
        [1, b'd']
    );
    assert_ready(&client.handle_stream_data(bi(1), &accepted(), false));
    client.register_local_app_bi_stream(bi(2));
    assert!(
        matches!(client.handle_stream_data(bi(2), b"response", true).events.as_slice(),
        [UnderlayEvent::AppBiStreamData { data, fin: true, .. }] if data.as_ref() == b"response")
    );
}

#[test]
fn pre_connect_webtransport_streams_enforce_count_and_byte_caps() {
    let mut peer = server();
    for idx in 1..=MAX_PRE_CONNECT_STREAMS as u64 {
        let p = peer.handle_stream_data(uni(idx), &[0x40, 0x54, 0, b'x'], true);
        assert!(p.actions.is_empty());
    }
    let over = peer.handle_stream_data(bi(1), &[0x40, 0x41, 0, b'x'], false);
    assert_eq!(
        over.actions,
        [UnderlayAction::RejectStream {
            stream_id: bi(1),
            code: WT_BUFFERED_STREAM_REJECTED
        }]
    );
    for _ in 0..MAX_PRE_CONNECT_DATAGRAMS + 1 {
        assert!(
            peer.handle_datagram(Bytes::from_static(&[0, b'1']))
                .events
                .is_empty()
        );
    }
    let p = establish_server(&mut peer);
    assert_eq!(
        p.events.len(),
        1 + MAX_PRE_CONNECT_STREAMS + MAX_PRE_CONNECT_DATAGRAMS
    );

    let mut peer = server();
    let mut full = BytesMut::from(&[0x40, 0x54, 0][..]);
    full.resize(3 + MAX_PRE_CONNECT_BYTES, 0);
    assert!(
        peer.handle_stream_data(uni(1), &full, false)
            .actions
            .is_empty()
    );
    let p = peer.handle_stream_data(uni(1), &[1], false);
    assert_eq!(
        p.actions,
        [UnderlayAction::RejectStream {
            stream_id: uni(1),
            code: WT_BUFFERED_STREAM_REJECTED
        }]
    );
    let p = establish_server(&mut peer);
    assert_eq!(p.events.len(), 1);
    // Once bound, the first application chunk may exceed the early-data cap.
    full.extend_from_slice(&[1]);
    let p = peer.handle_stream_data(uni(2), &full, true);
    assert!(
        matches!(p.events.as_slice(), [UnderlayEvent::AppUniStreamData { data, .. }]
        if data.len() == MAX_PRE_CONNECT_BYTES + 1)
    );
}

#[test]
fn partial_stream_headers_survive_settings_and_reset_retires_early_data() {
    let mut peer = server();
    let header = [0x40, 0x54, 0x80, 0, 0, 0];
    assert!(
        peer.handle_stream_data(uni(1), &[0x40, 0x54, 0, b'y'], true)
            .events
            .is_empty()
    );
    assert_eq!(peer.release_stream(uni(1)), None);
    for byte in &header[..4] {
        let p = peer.handle_stream_data(uni(2), &[*byte], false);
        assert!(p.events.is_empty() && p.actions.is_empty());
    }
    let ready = establish_server(&mut peer);
    assert_eq!(ready.events.len(), 1);
    let data = peer.handle_stream_data(uni(2), &[0, 0, b'x'], true);
    assert!(
        matches!(data.events.as_slice(), [UnderlayEvent::AppUniStreamData { data, fin: true, .. }] if data.as_ref() == b"x")
    );
}

#[test]
fn invalid_associations_duplicate_sessions_and_misplaced_signals_never_rebind() {
    for (id, ty) in [(uni(1), 0x54), (bi(2), 0x41)] {
        assert_closed(
            &server().handle_stream_data(id, &[0x40, ty, 3], true),
            H3_ID_ERROR,
        );
    }
    let mut peer = server();
    establish_server(&mut peer);
    let p = peer.handle_stream_data(bi(1), &connect_bytes(), false);
    assert_eq!(
        p.actions,
        [UnderlayAction::RejectStream {
            stream_id: bi(1),
            code: H3_REQUEST_REJECTED
        }]
    );
    let p = peer.handle_stream_data(bi(2), &[0x40, 0x41, 4], false);
    assert_eq!(
        p.actions,
        [UnderlayAction::RejectStream {
            stream_id: bi(2),
            code: WT_SESSION_GONE
        }]
    );
    assert_eq!(peer.negotiated_version(), Some(MoqtVersion::Draft23));
    assert_closed(
        &peer.handle_stream_data(bi(0), &[0x40, 0x41], false),
        H3_FRAME_UNEXPECTED,
    );
    assert!(peer.wrap_outgoing_datagram(Bytes::new()).is_err());
}
