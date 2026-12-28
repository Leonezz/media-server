use super::*;
use wire_codec::WireEncode;

// Separate unidirectional SETUP messages without a preamble, generated
// independently of the format writer. Native clients must send both fields.
const CLIENT_SETUP: &[u8] = &[0xaf, 0, 6, 1, 1, b'/', 4, 1, b'h'];
const SERVER_SETUP: &[u8] = &[0xaf, 0, 0];

fn assert_close(endpoint: &mut MoqtSessionEngine, expected: SessionErrorCode) {
    let poll = endpoint.poll();
    assert!(
        matches!(poll.actions.as_slice(), [
        MoqtTransportAction::CloseSession { code, .. }
    ] if *code == expected),
        "{poll:?}"
    );
    assert!(endpoint.is_closed());
    assert!(endpoint.next_timeout().is_none());
}

#[test]
fn setup_requires_both_directions_and_replays_a_buffered_request_once() {
    let mut server = start_server(Default::default());
    let request = StreamId::new(Side::Client, Dir::Bi, 0);
    let peer = control_stream(Side::Client);
    // A request can arrive before the type of the remote control stream is known.
    server.handle_uni_stream_data(peer, &CLIENT_SETUP[..1], false);
    server.handle_bi_stream_data(request, &[6, 3, 0, 0, 0], true);
    for octet in &CLIENT_SETUP[1..] {
        server.handle_uni_stream_data(peer, &[*octet], false);
    }
    assert!(!server.is_setup_completed());
    assert!(server.drain_events().is_empty());
    assert!(server.next_timeout().is_some());
    let local_setup = open_control(&mut server, Side::Server);
    let ControlStreamMessage::Setup(setup) =
        ControlStreamMessage::decode_exact(local_setup).unwrap()
    else {
        panic!()
    };
    assert!(setup.path().is_none() && setup.authority().is_none());
    assert_eq!(setup.max_request_updates(), 0);
    assert!(server.is_setup_completed());
    assert!(matches!(server.poll().events.as_slice(), [
        MoqtSessionEvent::SetupCompleted { version: MoqtVersion::Draft23 },
        MoqtSessionEvent::PublishNamespaceRequested { stream_id, request: PublishNamespaceRequest { request_id: RequestId(0), ..} },
    ] if *stream_id == request));
    assert!(server.poll().events.is_empty());
    assert!(server.peer_request_active(RequestId(0)));
}

#[test]
fn pre_setup_publish_preserves_object_and_fin_read_times_without_rewinding_the_clock() {
    let mut server = start_server(MoqtEngineConfig {
        object_mode: ObjectMode::Opaque,
        ..Default::default()
    });
    open_control(&mut server, Side::Server);
    let request = RequestId(0);
    let alias = TrackAlias(7);
    let wire = RequestStreamMessage::Publish(PublishRequest {
        request_id: request,
        track: track(),
        track_alias: alias,
        parameters: vec![MessageParameter::LocationFilter(LocationFilter::None)],
        track_properties: vec![],
    })
    .encode_to_bytes()
    .unwrap();
    server.handle_bi_stream_data(StreamId::new(Side::Client, Dir::Bi, 0), &wire, false);

    let stream = data_stream(Side::Client, 0);
    let first = server.now;
    let header = first + Duration::from_millis(10);
    let fin = first + Duration::from_millis(30);
    let setup = first + Duration::from_millis(40);
    // A complete subgroup header plus a delta, then the payload length,
    // a one-byte object and finally a FIN with no data of its own.
    server.handle_uni_stream_data(stream, &[0x30, 7, 1, 0], false);
    server.set_now(header);
    server.handle_uni_stream_data(stream, &[1], false);
    server.set_now(first + Duration::from_millis(20));
    server.handle_uni_stream_data(stream, b"a", false);
    server.set_now(fin);
    server.handle_uni_stream_data(stream, &[], true);
    assert!(server.drain_events().is_empty());

    server.set_now(setup);
    server.handle_uni_stream_data(control_stream(Side::Client), CLIENT_SETUP, false);
    assert_eq!(server.now, setup);
    assert!(matches!(
        server.drain_events().as_slice(),
        [
            MoqtSessionEvent::SetupCompleted { .. },
            MoqtSessionEvent::PublishRequested { .. }
        ]
    ));
    server.accept_publish(request, track(), alias);
    let events = server.drain_events();
    assert!(
        matches!(events.as_slice(), [
        MoqtSessionEvent::Object { event: ObjectEvent::Live {
            stream_id: Some(id), received_at, header_received_at, ..
        }, .. },
        MoqtSessionEvent::Object { event: ObjectEvent::SubgroupEnded {
            stream_id: ended, received_at: fin_at, reset: None, ..
        }, .. }
    ] if *id == stream && *ended == stream && *received_at == first
        && *header_received_at == header && *fin_at == fin),
        "{events:?}"
    );
    assert_eq!(server.now, setup);
}

#[test]
fn pre_setup_object_read_budget_coalesces_one_turn_and_releases_on_reset() {
    use crate::moqt_engine::control::MAX_PRE_SETUP_READS_PER_STREAM;
    let mut server = start_server(MoqtEngineConfig {
        object_mode: ObjectMode::Opaque,
        ..Default::default()
    });
    open_control(&mut server, Side::Server);
    for index in 0..2 {
        let stream = data_stream(Side::Client, index);
        server.handle_uni_stream_data(stream, &[0x30, 7, 1], false);
        // Multiple callback fragments in one drive count as one arrival.
        for _ in 0..=MAX_PRE_SETUP_READS_PER_STREAM {
            server.handle_uni_stream_data(stream, &[0], false);
        }
        for _ in 1..MAX_PRE_SETUP_READS_PER_STREAM {
            server.set_now(server.now + Duration::from_micros(1));
            server.handle_uni_stream_data(stream, &[0], false);
        }
        assert!(!server.is_closed());
        if index == 0 {
            server.handle_stream_reset(stream, StreamResetErrorCode::Cancelled);
            assert!(server.drain_events().is_empty());
        } else {
            server.set_now(server.now + Duration::from_micros(1));
            server.handle_uni_stream_data(stream, &[0], false);
            assert_close(&mut server, SessionErrorCode::InternalError);
        }
    }
}

#[test]
fn pre_setup_object_metadata_shares_the_stream_byte_budget() {
    let mut server = start_server(MoqtEngineConfig {
        object_mode: ObjectMode::Opaque,
        ..Default::default()
    });
    open_control(&mut server, Side::Server);
    let mut data = vec![0; MAX_UNRESOLVED_ALIAS_STREAM_BYTES];
    data[..3].copy_from_slice(&[0x30, 7, 1]);
    // The second read fits exactly as wire bytes, but not with a timestamp.
    let stream = data_stream(Side::Client, 0);
    server.handle_uni_stream_data(stream, &data[..3], false);
    assert!(!server.is_closed());
    server.handle_uni_stream_data(stream, &data[3..], false);
    assert_close(&mut server, SessionErrorCode::InternalError);
}

#[test]
fn imquic_native_setup_without_authority_is_rejected_after_framing() {
    // Captured from imquic-moq-sub at 134ccba, native QUIC. Its last
    // delta selects unknown option 0x0a. Published -23 §9.1.8 uses 0x09.
    let raw = b"\xaf\x00\x20\x01\x04/moq\x06\x12imquic 0.0.3/alpha\x01\x01\x02\xc0\xff\xff";
    let ControlStreamMessage::Setup(setup) = ControlStreamMessage::decode_exact(&raw[..]).unwrap()
    else {
        panic!("expected SETUP")
    };
    assert_eq!(setup.path(), Some("/moq"));
    assert_eq!(setup.implementation(), Some("imquic 0.0.3/alpha"));
    assert_eq!(setup.authority(), None);
    assert_eq!(setup.max_request_updates(), 1);
    assert!(matches!(setup.options.last(),Some(SetupOption::Unknown(pair)) if pair.key == 10));
    assert_eq!(
        ControlStreamMessage::Setup(setup)
            .encode_to_bytes()
            .unwrap()
            .as_ref(),
        raw
    );
    for split in 0..raw.len() {
        let mut server = start_server(Default::default());
        open_control(&mut server, Side::Server);
        let sid = control_stream(Side::Client);
        server.handle_uni_stream_data(sid, &raw[..split], false);
        assert!(!server.is_closed() && !server.is_setup_completed());
        server.handle_uni_stream_data(sid, &raw[split..], false);
        assert_close(&mut server, SessionErrorCode::InvalidAuthority);
    }
}

#[test]
fn native_and_webtransport_setup_options_are_checked_at_the_role_boundary() {
    for (kind, raw, expected) in [
        (
            MoqUnderlayKind::RawQuic,
            SERVER_SETUP,
            SessionErrorCode::InvalidPath,
        ),
        (
            MoqUnderlayKind::RawQuic,
            &[0xaf, 0, 3, 1, 1, b'/'],
            SessionErrorCode::InvalidAuthority,
        ),
        (
            MoqUnderlayKind::WebTransport,
            CLIENT_SETUP,
            SessionErrorCode::InvalidPath,
        ),
        (
            MoqUnderlayKind::WebTransport,
            &[0xaf, 0, 3, 5, 1, b'h'],
            SessionErrorCode::InvalidAuthority,
        ),
    ] {
        let mut server = MoqtSessionEngine::try_new(
            Instant::now(),
            kind,
            MoqtVersion::Draft23,
            Default::default(),
        )
        .unwrap();
        open_control(&mut server, Side::Server);
        server.handle_uni_stream_data(control_stream(Side::Client), raw, false);
        assert_close(&mut server, expected);
    }
    let mut client = start_client();
    open_control(&mut client, Side::Client);
    client.handle_uni_stream_data(control_stream(Side::Server), CLIENT_SETUP, false);
    assert_close(&mut client, SessionErrorCode::InvalidPath);

    let mut wt = MoqtSessionEngine::try_new_client(
        Instant::now(),
        MoqUnderlayKind::WebTransport,
        MoqtVersion::Draft23,
        None,
        None,
        None,
        false,
        Default::default(),
    )
    .unwrap();
    let local_setup = open_control(&mut wt, Side::Client);
    let ControlStreamMessage::Setup(setup) =
        ControlStreamMessage::decode_exact(local_setup).unwrap()
    else {
        panic!()
    };
    assert!(setup.path().is_none() && setup.authority().is_none());
    wt.handle_uni_stream_data(control_stream(Side::Server), SERVER_SETUP, false);
    assert!(wt.is_setup_completed());
}

#[test]
fn control_stream_termination_and_duplicate_setup_use_precise_codes() {
    let peer = control_stream(Side::Server);
    for case in ["fin", "reset", "stop", "repeat", "another"] {
        let (mut client, _) = pair();
        let expected = match case {
            "fin" => {
                client.handle_uni_stream_data(peer, &[], true);
                SessionErrorCode::ClosedControlStream
            }
            "reset" => {
                client.handle_stream_reset(peer, StreamResetErrorCode::SessionClosed);
                SessionErrorCode::ClosedControlStream
            }
            "stop" => {
                client.notify_stream_stopped(control_stream(Side::Client));
                SessionErrorCode::ClosedControlStream
            }
            _ => {
                let id = if case == "repeat" {
                    peer
                } else {
                    data_stream(Side::Server, 0)
                };
                client.handle_uni_stream_data(id, SERVER_SETUP, false);
                SessionErrorCode::UnexpectedMessage
            }
        };
        assert_close(&mut client, expected);
    }
}

#[test]
fn goaway_blocks_new_requests_and_rejects_duplicates_and_client_redirects() {
    let (mut client, mut server) = pair();
    let peer = control_stream(Side::Server);
    client.handle_uni_stream_data(peer, &[0x10, 2, 0, 5], false);
    assert!(matches!(client.drain_events().as_slice(), [
        MoqtSessionEvent::GoawayReceived { new_session_uri, timeout: Some(timeout) }
    ] if new_session_uri.is_empty() && *timeout == Duration::from_millis(5)));
    assert!(
        client
            .send_publish_namespace(track().namespace, vec![])
            .is_err()
    );
    client.handle_uni_stream_data(peer, &[0x10, 2, 0, 0], false);
    assert_close(&mut client, SessionErrorCode::UnexpectedMessage);
    server.handle_uni_stream_data(control_stream(Side::Client), &[0x10, 3, 1, b'a', 0], false);
    assert_close(&mut server, SessionErrorCode::RoleViolation);
}

fn server_with_tokens(limit: u64, tokens: Vec<AuthToken>) -> MoqtSessionEngine {
    let mut server = start_server(MoqtEngineConfig {
        max_auth_token_cache_size: limit,
        ..Default::default()
    });
    let response = open_control(&mut server, Side::Server);
    let ControlStreamMessage::Setup(advertised) =
        ControlStreamMessage::decode_exact(response).unwrap()
    else {
        panic!()
    };
    assert_eq!(advertised.max_auth_token_cache_size(), limit);
    let mut options = vec![
        SetupOption::Path("/moq?token=PRIVATE".into()),
        SetupOption::Authority("camera.test".into()),
        SetupOption::MoqtImplementation("PRIVATE".into()),
    ];
    options.extend(tokens.into_iter().map(SetupOption::AuthorizationToken));
    let setup = ControlStreamMessage::Setup(SetupMessage { options });
    server.handle_uni_stream_data(
        control_stream(Side::Client),
        &setup.encode_to_bytes().unwrap(),
        false,
    );
    server
}

fn register(alias: u64, value: &'static [u8]) -> AuthToken {
    AuthToken::Register {
        alias,
        token_type: 9,
        token_value: Bytes::from_static(value),
    }
}

fn status_with_tokens(server: &mut MoqtSessionEngine, id: u64, tokens: Vec<AuthToken>) -> StreamId {
    let stream = StreamId::new(Side::Client, Dir::Bi, id / 2);
    let message = RequestStreamMessage::TrackStatus(TrackStatusRequest {
        request_id: RequestId(id),
        track: track(),
        parameters: tokens
            .into_iter()
            .map(MessageParameter::AuthorizationToken)
            .collect(),
    });
    server.handle_bi_stream_data(stream, &message.encode_to_bytes().unwrap(), false);
    stream
}

fn assert_status_token(server: &mut MoqtSessionEngine, id: u64, value: &[u8]) {
    let poll = server.poll();
    assert!(
        matches!(poll.events.as_slice(), [
        MoqtSessionEvent::TrackStatusRequested { request, .. }
    ] if request.request_id==RequestId(id) && matches!(request.parameters.as_slice(), [
        MessageParameter::AuthorizationToken(AuthToken::UseValue {token_type:9,token_value})
    ] if token_value.as_ref()==value)),
        "{poll:?}"
    );
    assert!(poll.actions.is_empty());
}

fn assert_request_error(server: &mut MoqtSessionEngine, code: RequestErrorCode) {
    let poll = server.poll();
    let [
        MoqtTransportAction::WriteStream {
            bytes, fin: true, ..
        },
    ] = poll.actions.as_slice()
    else {
        panic!("{poll:?}")
    };
    assert!(
        matches!(RequestStreamMessage::decode_exact(bytes.clone()).unwrap(),
        RequestStreamMessage::RequestError(err) if err.error_code==code),
        "{poll:?}"
    );
    assert!(poll.events.is_empty() && !server.is_closed());
}

#[test]
fn token_cache_budget_is_advertised_and_includes_each_entry_overhead() {
    let mut server = server_with_tokens(17, vec![register(1, b"PRIVATE")]);
    assert!(server.is_setup_completed());
    let poll = server.poll();
    assert!(!format!("{:?}", poll.events).contains("PRIVATE"));
    // The over-budget SETUP registration fell back to USE_VALUE. A new
    // one-byte token fits its vacated alias with the fixed 16-byte charge.
    status_with_tokens(&mut server, 0, vec![register(1, b"x")]);
    status_with_tokens(&mut server, 2, vec![AuthToken::Delete { alias: 1 }]);
    status_with_tokens(&mut server, 4, vec![register(2, b"y")]);
    let poll = server.poll();
    assert_eq!(poll.events.len(), 3, "{poll:?}");
    assert!(poll.actions.is_empty());
    status_with_tokens(&mut server, 6, vec![register(3, b"z")]);
    assert_close(&mut server, SessionErrorCode::AuthTokenCacheOverflow);

    let mut server = server_with_tokens(17, vec![register(1, b"PRIVATE")]);
    server.poll();
    status_with_tokens(&mut server, 0, vec![AuthToken::UseAlias { alias: 1 }]);
    assert_close(&mut server, SessionErrorCode::UnknownAuthTokenAlias);
}

#[test]
fn aliases_survive_early_rejection_and_cancellation_without_replaying_mutations() {
    let mut server = server_with_tokens(64, vec![]);
    server.poll();
    let msg = RequestStreamMessage::Fetch(FetchRequest {
        request_id: RequestId(0),
        track: track(),
        parameters: vec![
            MessageParameter::AuthorizationToken(register(1, b"PRIVATE")),
            MessageParameter::LocationFilter(LocationFilter::NextObject),
        ],
    });
    server.handle_bi_stream_data(
        StreamId::new(Side::Client, Dir::Bi, 0),
        &msg.encode_to_bytes().unwrap(),
        false,
    );
    assert_request_error(&mut server, RequestErrorCode::InvalidRange);
    status_with_tokens(&mut server, 2, vec![AuthToken::UseAlias { alias: 1 }]);
    assert_status_token(&mut server, 2, b"PRIVATE");

    let sid = status_with_tokens(&mut server, 4, vec![register(2, b"second")]);
    server.handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
    assert!(matches!(
        server.poll().events.as_slice(),
        [MoqtSessionEvent::RequestCancelled {
            request_id: RequestId(4)
        }]
    ));
    status_with_tokens(&mut server, 6, vec![AuthToken::UseAlias { alias: 2 }]);
    assert_status_token(&mut server, 6, b"second");
    assert!(!format!("{server:?}").contains("PRIVATE"));
    status_with_tokens(&mut server, 8, vec![register(1, b"new")]);
    assert_close(&mut server, SessionErrorCode::DuplicateAuthTokenAlias);
}

#[test]
fn malformed_or_duplicate_credentials_do_not_undo_registration() {
    let mut server = server_with_tokens(64, vec![]);
    server.poll();
    // An application-invalid value is still a decodable REGISTER and
    // occupies cache space. A later use receives the same request error.
    status_with_tokens(&mut server, 0, vec![register(1, b"")]);
    assert_request_error(&mut server, RequestErrorCode::MalformedAuthToken);
    status_with_tokens(&mut server, 2, vec![AuthToken::UseAlias { alias: 1 }]);
    assert_request_error(&mut server, RequestErrorCode::MalformedAuthToken);
    status_with_tokens(&mut server, 4, vec![AuthToken::Delete { alias: 1 }]);
    assert_eq!(server.poll().events.len(), 1);
    status_with_tokens(
        &mut server,
        6,
        vec![
            register(2, b"x"),
            AuthToken::UseAlias { alias: 2 },
            register(3, b"y"),
        ],
    );
    assert_request_error(&mut server, RequestErrorCode::MalformedAuthToken);
    for (id, alias, value) in [(8, 2, b"x"), (10, 3, b"y")] {
        status_with_tokens(&mut server, id, vec![AuthToken::UseAlias { alias }]);
        assert_status_token(&mut server, id, value);
    }
}

#[test]
fn alias_reuse_cannot_replace_an_already_delivered_credential() {
    let mut server = server_with_tokens(64, vec![register(1, b"old")]);
    server.poll();
    status_with_tokens(&mut server, 0, vec![AuthToken::UseAlias { alias: 1 }]);
    let old = server.drain_events();
    status_with_tokens(&mut server, 2, vec![AuthToken::Delete { alias: 1 }]);
    status_with_tokens(&mut server, 4, vec![register(1, b"new")]);
    assert_eq!(server.poll().events.len(), 2);
    status_with_tokens(&mut server, 6, vec![AuthToken::UseAlias { alias: 1 }]);
    assert_status_token(&mut server, 6, b"new");
    assert!(matches!(old.as_slice(),[
        MoqtSessionEvent::TrackStatusRequested {request,..}
    ] if matches!(request.parameters.as_slice(),[
        MessageParameter::AuthorizationToken(AuthToken::UseValue {token_type:9,token_value})
    ] if token_value.as_ref()==b"old")));
}

#[test]
fn same_stream_alias_updates_are_resolved_on_receipt_and_replied_to_in_order() {
    let mut server = server_with_tokens(64, vec![]);
    server.poll();
    let stream = StreamId::new(Side::Client, Dir::Bi, 0);
    let subscribe = RequestStreamMessage::Subscribe(SubscribeRequest {
        request_id: RequestId(0),
        track: track(),
        parameters: vec![MessageParameter::AuthorizationToken(register(1, b"first"))],
    });
    let update = |id, tokens: Vec<AuthToken>| {
        RequestStreamMessage::RequestUpdate(RequestUpdateMessage {
            request_id: RequestId(id),
            parameters: tokens
                .into_iter()
                .map(MessageParameter::AuthorizationToken)
                .collect(),
        })
    };
    // §8.9 permits a same-stream reference before the first response.
    // The second update registers two equal credentials and must fail
    // without overtaking the first update's authorization decision.
    for message in [
        subscribe,
        update(2, vec![AuthToken::UseAlias { alias: 1 }]),
        update(
            4,
            vec![register(2, b"second"), AuthToken::UseAlias { alias: 2 }],
        ),
    ] {
        server.handle_bi_stream_data(stream, &message.encode_to_bytes().unwrap(), false);
    }
    let pending = server.poll();
    assert!(
        matches!(
            pending.events.as_slice(),
            [MoqtSessionEvent::SubscribeRequested { .. }]
        ),
        "{pending:?}"
    );
    assert!(pending.actions.is_empty());
    server
        .accept_subscribe(RequestId(0), &track(), None, vec![])
        .unwrap();
    let ready = server.poll();
    assert!(
        matches!(ready.events.as_slice(),[
        MoqtSessionEvent::SubscriptionUpdated {update,..}
    ] if update.request_id == RequestId(2) && matches!(update.parameters.as_slice(), [
        MessageParameter::AuthorizationToken(AuthToken::UseValue {token_type:9,token_value})
    ] if token_value.as_ref()==b"first")),
        "{ready:?}"
    );
    server.accept_update(RequestId(0), RequestId(2), None);
    let rejected = server.poll();
    assert!(
        matches!(
            rejected.events.as_slice(),
            [MoqtSessionEvent::RequestCancelled {
                request_id: RequestId(0)
            }]
        ),
        "{rejected:?}"
    );
    let replies: Vec<_> = rejected
        .actions
        .into_iter()
        .map(|action| {
            let MoqtTransportAction::WriteStream {
                stream_id, bytes, ..
            } = action
            else {
                panic!("{action:?}")
            };
            assert_eq!(stream_id, stream);
            RequestStreamMessage::decode_exact(bytes).unwrap()
        })
        .collect();
    assert!(
        matches!(replies.as_slice(),[
        RequestStreamMessage::RequestOk(_),
        RequestStreamMessage::RequestError(error),
        RequestStreamMessage::PublishDone(done),
    ] if error.error_code==RequestErrorCode::MalformedAuthToken && done.status_code==PublishDoneCode::UpdateFailed),
        "{replies:?}"
    );
    status_with_tokens(&mut server, 6, vec![AuthToken::UseAlias { alias: 2 }]);
    assert_status_token(&mut server, 6, b"second");
}

#[test]
fn setup_rejects_alias_references_and_duplicate_registrations() {
    for (tokens, expected) in [
        (vec![register(1, b"")], SessionErrorCode::MalformedAuthToken),
        (
            vec![register(1, b"x"), register(2, b"x")],
            SessionErrorCode::MalformedAuthToken,
        ),
        (
            vec![register(1, b"a"), register(1, b"b")],
            SessionErrorCode::DuplicateAuthTokenAlias,
        ),
        (
            vec![AuthToken::Delete { alias: 1 }],
            SessionErrorCode::RoleViolation,
        ),
        (
            vec![AuthToken::UseAlias { alias: 1 }],
            SessionErrorCode::RoleViolation,
        ),
    ] {
        let mut server = server_with_tokens(100, tokens);
        assert!(!server.is_setup_completed());
        assert_close(&mut server, expected);
    }
}

#[test]
fn setup_deadline_applies_only_to_the_exchange_and_rejects_overflow() {
    let config = MoqtEngineConfig {
        setup_timeout: Duration::MAX,
        ..Default::default()
    };
    assert!(matches!(
        MoqtSessionEngine::try_new(
            Instant::now(),
            MoqUnderlayKind::RawQuic,
            MoqtVersion::Draft23,
            config
        ),
        Err(crate::errors::MoqProtoError::TimeoutOverflow("setup"))
    ));
    assert_eq!(DEFAULT_PENDING_VIDEO_GROUPS.get(), 2);
    let mut server = start_server(Default::default());
    open_control(&mut server, Side::Server);
    let deadline = server.next_timeout().unwrap();
    server.handle_timeout(deadline);
    assert_close(&mut server, SessionErrorCode::ControlMessageTimeout);
}

#[test]
fn peer_setup_and_followup_wait_for_local_control_credit_at_every_split() {
    let wire = [0xaf, 0, 0, 0x10, 3, 0, 0x80, 0x80];
    for split in 0..=wire.len() {
        let mut client = start_client();
        let server = control_stream(Side::Server);
        for chunk in [&wire[..split], &wire[split..]] {
            if !chunk.is_empty() {
                client.handle_uni_stream_data(server, chunk, false);
            }
            assert!(!client.is_setup_completed());
            assert!(client.next_timeout().is_some());
            assert!(client.drain_events().is_empty());
        }
        open_control(&mut client, Side::Client);
        let poll = client.poll();
        assert!(
            matches!(poll.events.as_slice(), [
            MoqtSessionEvent::SetupCompleted {version: MoqtVersion::Draft23},
            MoqtSessionEvent::GoawayReceived {new_session_uri,timeout:Some(t)}
        ] if new_session_uri.is_empty() && *t==Duration::from_millis(128)),
            "split {split}: {poll:?}"
        );
        assert!(poll.next_timeout.is_none() && poll.actions.is_empty());
        let traces = client.drain_wire_traces();
        assert!(
            matches!(traces.as_slice(), [
            MoqtControlTrace { is_tx:false, msg_kind:"SETUP",raw_bytes:first,.. },
            MoqtControlTrace { is_tx:true, msg_kind:"SETUP",.. },
            MoqtControlTrace { is_tx:false, msg_kind:"GOAWAY",raw_bytes:second,.. }
        ] if first.as_ref() == SERVER_SETUP && second.as_ref() == &wire[3..]),
            "split {split}"
        );
        assert!(client.poll().events.is_empty());
    }
}

#[test]
fn duplicate_goaway_is_scoped_to_one_control_or_request_stream_across_reads() {
    let wire = [0x10, 2, 0, 1, 0x10, 3, 0, 0x80, 0x80];
    for split in 0..wire.len() {
        for on_request in [false, true] {
            let (mut client, mut server) = pair();
            let stream = if on_request {
                let id = client
                    .send_publish_namespace(track().namespace, vec![])
                    .unwrap();
                open(&mut client, &mut server, id)
            } else {
                control_stream(Side::Server)
            };
            let feed = |client: &mut MoqtSessionEngine, bytes: &[u8]| {
                if on_request {
                    client.handle_bi_stream_data(stream, bytes, false);
                } else {
                    client.handle_uni_stream_data(stream, bytes, false);
                }
            };
            if split != 0 {
                feed(&mut client, &wire[..split]);
            }
            assert!(
                !client.is_closed(),
                "closed before the second GOAWAY was complete"
            );
            let mut events = client.drain_events();
            feed(&mut client, &wire[split..]);
            events.extend(client.drain_events());
            assert!(
                matches!(
                    (on_request, events.as_slice()),
                    (false, [MoqtSessionEvent::GoawayReceived { .. }])
                        | (true, [MoqtSessionEvent::RequestGoaway { .. }])
                ),
                "split {split}: {events:?}"
            );
            assert_close(&mut client, SessionErrorCode::UnexpectedMessage);
        }
    }
}

#[test]
fn request_goaway_is_independent_of_session_migration_and_rejects_the_wrong_sender() {
    let (mut client, mut server) = pair();
    let id = client
        .send_publish_namespace(track().namespace, vec![])
        .unwrap();
    let stream = open(&mut client, &mut server, id);
    let goaway = [0x10, 2, 0, 0];
    client.handle_bi_stream_data(stream, &goaway, false);
    assert!(matches!(client.drain_events().as_slice(), [
        MoqtSessionEvent::RequestGoaway{ request_id, timeout:None, .. }
    ] if *request_id == id));
    assert!(client.send_track_status(track(), vec![]).is_ok());
    client.handle_uni_stream_data(control_stream(Side::Server), &goaway, false);
    assert!(matches!(
        client.drain_events().as_slice(),
        [MoqtSessionEvent::GoawayReceived { .. }]
    ));
    assert!(!client.is_closed());
    server.handle_bi_stream_data(stream, &goaway, false);
    assert_close(&mut server, SessionErrorCode::ProtocolViolation);
}

#[test]
fn late_register_on_a_rejected_fetch_is_applied_once_without_a_second_reply() {
    let sid = StreamId::new(Side::Client, Dir::Bi, 0);
    let fetch = RequestStreamMessage::Fetch(FetchRequest {
        request_id: RequestId(0),
        track: track(),
        parameters: vec![MessageParameter::LocationFilter(LocationFilter::NextObject)],
    })
    .encode_to_bytes()
    .unwrap();
    // REQUEST_UPDATE(2), one AUTHORIZATION_TOKEN, REGISTER(7, type 9, "z").
    let update = [2, 8, 2, 1, 3, 4, 1, 7, 9, b'z'];
    for split in 0..=update.len() {
        let mut server = server_with_tokens(17, vec![]);
        server.poll();
        let first = [fetch.as_ref(), &update[..split]].concat();
        server.handle_bi_stream_data(sid, &first, false);
        assert_request_error(&mut server, RequestErrorCode::InvalidRange);
        server.handle_bi_stream_data(sid, &update[split..], true);
        let poll = server.poll();
        assert!(
            poll.actions.is_empty() && poll.events.is_empty(),
            "split {split}: {poll:?}"
        );
        assert!(!server.peer_request_active(RequestId(0)));
        status_with_tokens(&mut server, 4, vec![AuthToken::UseAlias { alias: 7 }]);
        assert_status_token(&mut server, 4, b"z");
    }
}

#[test]
fn track_status_never_permits_updates_even_after_a_terminal_response() {
    for answered in [false, true] {
        let mut server = server_with_tokens(0, vec![]);
        server.poll();
        let sid = status_with_tokens(&mut server, 0, vec![]);
        assert_eq!(server.drain_events().len(), 1);
        if answered {
            server.accept_track_status(RequestId(0), None, vec![]);
            assert!(matches!(
                server.drain_actions().as_slice(),
                [MoqtTransportAction::WriteStream { fin: true, .. }]
            ));
        }
        server.handle_bi_stream_data(sid, &[2, 2, 2, 0], true);
        assert_close(&mut server, SessionErrorCode::UnexpectedMessage);
    }
}

#[test]
fn diagnostics_never_include_raw_frames_redirects_or_media() {
    let bytes = Bytes::from_static(b"PRIVATE_CREDENTIAL");
    let mut client = start_client();
    let stream_id = control_stream(Side::Client);
    client.record_tx_trace(stream_id, "SETUP", &bytes);
    client
        .pending_actions
        .push(MoqtTransportAction::WriteStream {
            stream_id,
            bytes: bytes.clone(),
            fin: true,
        });
    client
        .pending_events
        .push(MoqtSessionEvent::GoawayReceived {
            new_session_uri: "https://PRIVATE_HOST.test/?token=PRIVATE_TOKEN".into(),
            timeout: None,
        });
    client
        .pending_events
        .push(MoqtSessionEvent::InboundFetchObject {
            request_id: RequestId(2),
            track: track(),
            record: FetchObjectRecord::Object {
                group_id: GroupId(7),
                subgroup_id: None,
                object_id: ObjectId(0),
                publisher_priority: Default::default(),
                properties: vec![],
                payload: Bytes::from_static(b"PRIVATE_MEDIA"),
            },
            raw_properties: Bytes::from_static(b"PRIVATE_METADATA"),
        });
    assert_eq!(client.wire_traces.last().unwrap().raw_bytes, bytes);
    let diagnostic = format!(
        "{client:?} {:?} {:?}",
        client.wire_traces, client.pending_actions
    );
    assert!(!diagnostic.contains("PRIVATE"), "{diagnostic}");
    let poll = client.poll();
    let diagnostic = format!("{poll:?}");
    assert!(!diagnostic.contains("PRIVATE"), "{diagnostic}");
    assert!(diagnostic.contains("InboundFetchObject"));
    assert!(diagnostic.contains("GroupId(7)"));
}

#[test]
fn delete_releases_a_session_alias_without_using_the_registered_credential() {
    let mut server = server_with_tokens(19, vec![]);
    server.poll();
    status_with_tokens(&mut server, 0, vec![register(9, b"one")]);
    server.poll();
    let message = RequestStreamMessage::TrackStatus(TrackStatusRequest {
        request_id: RequestId(2),
        track: FullTrackName::new(TrackNamespace::from_yams_stream("live", "other"), "video"),
        parameters: vec![MessageParameter::AuthorizationToken(AuthToken::Delete {
            alias: 9,
        })],
    });
    let stream = StreamId::new(Side::Client, Dir::Bi, 1);
    server.handle_bi_stream_data(stream, &message.encode_to_bytes().unwrap(), false);
    let poll = server.poll();
    assert!(
        matches!(poll.events.as_slice(), [MoqtSessionEvent::TrackStatusRequested { request, .. }]
        if matches!(request.parameters.as_slice(), [MessageParameter::AuthorizationToken(AuthToken::Delete {alias: 9})])),
        "{poll:?}"
    );
    status_with_tokens(&mut server, 4, vec![register(9, b"two")]);
    assert!(!server.is_closed());
    server.poll();
    status_with_tokens(&mut server, 6, vec![AuthToken::UseAlias { alias: 9 }]);
    assert_status_token(&mut server, 6, b"two");
}
