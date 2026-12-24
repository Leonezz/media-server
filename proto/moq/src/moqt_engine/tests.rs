use quinn_proto::{Dir, Side};

use moq_adapter::egress::PackagedMoqObject;
use moq_formats::transport::{messages::FetchMode, params::MessageParameter};

use super::*;

fn track() -> FullTrackName {
    FullTrackName::new(TrackNamespace::from_yams_stream("live", "camera"), "video")
}

fn pair() -> (MoqtSessionEngine, MoqtSessionEngine) {
    let now = Instant::now();
    let mut client = MoqtSessionEngine::try_new_client(
        now,
        MoqUnderlayKind::RawQuic,
        MoqtVersion::V1,
        None,
        Some("/live/camera".into()),
        None,
        true,
        Default::default(),
    )
    .unwrap();
    let mut server = MoqtSessionEngine::try_new(now, MoqtVersion::V1, Default::default()).unwrap();
    let ctrl = StreamId::new(Side::Client, Dir::Bi, 0);
    let MoqtTransportAction::OpenControlBiStream { initial_bytes } =
        client.poll().actions.pop().unwrap()
    else {
        panic!("missing SETUP")
    };
    client.register_opened_control_stream(ctrl);
    server.handle_bi_stream_data(ctrl, &initial_bytes, false);
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = server.poll().actions.pop().unwrap()
    else {
        panic!("missing SETUP response")
    };
    client.handle_bi_stream_data(ctrl, &bytes, fin);
    assert!(client.is_setup_completed() && server.is_setup_completed());
    client.poll();
    client.drain_wire_traces();
    (client, server)
}

fn deliver_request(
    client: &mut MoqtSessionEngine,
    server: &mut MoqtSessionEngine,
    id: RequestId,
    fin: bool,
) -> StreamId {
    let sid = StreamId::new(Side::Client, Dir::Bi, 1 + id.0 / 2);
    let MoqtTransportAction::OpenBiRequestStream {
        request_id,
        initial_bytes,
    } = client.poll().actions.pop().unwrap()
    else {
        panic!("missing request")
    };
    assert_eq!(request_id, id);
    client.register_opened_bi_stream(id, sid);
    server.handle_bi_stream_data(sid, &initial_bytes, fin);
    sid
}

fn open(client: &mut MoqtSessionEngine, server: &mut MoqtSessionEngine, id: RequestId) -> StreamId {
    let sid = deliver_request(client, server, id, false);
    let req = server.poll();
    assert_eq!(req.events.len(), 1, "{req:?}");
    sid
}

#[test]
fn failed_request_encoding_preserves_credit_state_and_the_active_stream() {
    use yams_diagnostics::{DiagnosticReport, find_source};

    let (mut client, mut server) = pair();
    let id = client.local.next;
    client.local.limit = id.next_id().unwrap();
    let oversized = || {
        vec![MessageParameter::AuthorizationToken(AuthToken::UseValue {
            token_type: 0,
            token_value: Bytes::from("PRIVATE_CREDENTIAL".repeat(4096)),
        })]
    };
    let error = client
        .send_fetch(
            FetchMode::Standalone {
                track: track(),
                start: Location::ZERO,
                end: Location::ZERO,
            },
            Default::default(),
            GroupOrder::Ascending,
            oversized(),
        )
        .unwrap_err();
    assert!(matches!(error, MoqProtoError::EncodeRequest(_)));
    assert!(matches!(
        find_source::<MoqFormatError>(&error),
        Some(MoqFormatError::MessageTooLarge(_))
    ));
    let report = DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "moq.message_too_large");
    assert_eq!(report.frames()[0].operation(), "moq.encode_request");
    assert!(
        report.frames()[0]
            .location()
            .file()
            .ends_with("local_requests.rs")
    );
    assert!(report.to_string().contains("request_id=0"));
    assert!(!format!("{error:?} {error} {report}").contains("PRIVATE_CREDENTIAL"));
    assert_eq!(client.local.next, id);
    assert_eq!(client.requests_tx(), 0);
    assert!(!client.awaiting_request_stream(id));
    assert!(!client.has_unsettled_pull_streams());
    assert!(client.poll().actions.is_empty());
    assert!(client.drain_wire_traces().is_empty());

    assert_eq!(
        client
            .send_server_subscribe(track(), Default::default())
            .unwrap(),
        id
    );
    open(&mut client, &mut server, id);
    client.drain_wire_traces();
    let error = client.send_request_update(id, oversized()).unwrap_err();
    assert!(matches!(
        find_source::<MoqFormatError>(&error),
        Some(MoqFormatError::MessageTooLarge(_))
    ));
    assert!(
        DiagnosticReport::capture(&error)
            .to_string()
            .contains("method=REQUEST_UPDATE")
    );
    assert!(client.poll().actions.is_empty());
    assert!(client.drain_wire_traces().is_empty());
    assert!(
        client
            .send_request_update(id, vec![MessageParameter::NewGroupRequest(1)])
            .unwrap()
    );
    assert!(matches!(
        client.send_publish_namespace(track().namespace, oversized()),
        Err(MoqProtoError::RequestUnavailable)
    ));
    assert_eq!(client.requests_tx(), 1);
}

#[test]
fn peer_fin_before_poll_suppresses_requests_and_late_publish_side_effects() {
    let (mut client, mut server) = pair();
    let mut cancel = |client: &mut MoqtSessionEngine, id| {
        let sid = deliver_request(client, &mut server, id, true);
        let poll = server.poll();
        assert!(matches!(poll.events.as_slice(), [
            MoqtSessionEvent::RequestCancelled { request_id }
        ] if *request_id == id));
        assert!(matches!(poll.actions.as_slice(), [
            MoqtTransportAction::WriteStream { stream_id, bytes, fin: true }
        ] if *stream_id == sid && bytes.is_empty()));
    };
    let namespace = client
        .send_publish_namespace(track().namespace, vec![])
        .unwrap();
    cancel(&mut client, namespace);
    let mode = FetchMode::Standalone {
        track: track(),
        start: Location::ZERO,
        end: Location::ZERO,
    };
    let fetch = client
        .send_fetch(mode, Default::default(), GroupOrder::Ascending, vec![])
        .unwrap();
    cancel(&mut client, fetch);
    let alias = TrackAlias(9);
    let publish = client
        .send_publish(track(), alias, GroupOrder::Ascending, None, true, vec![])
        .unwrap();
    cancel(&mut client, publish);
    server.accept_publish(publish, track(), alias);
    assert!(!server.inbound_alias_to_track.contains_key(&alias));
    assert!(server.poll().actions.is_empty());
}

#[test]
fn split_fin_before_event_delivery_preserves_other_subscriptions() {
    let (mut client, mut server) = pair();
    let id = client
        .send_subscribe(
            track(),
            Default::default(),
            GroupOrder::Ascending,
            SubscriptionFilter::LatestObject,
            vec![MessageParameter::NewGroupRequest(1)],
        )
        .unwrap();
    let sid = deliver_request(&mut client, &mut server, id, false);
    // The driver pumps transport actions between QUIC chunks in the same drive.
    assert!(server.drain_actions().is_empty());
    let live = client
        .send_server_subscribe(track(), Default::default())
        .unwrap();
    deliver_request(&mut client, &mut server, live, false);
    server.handle_bi_stream_data(sid, &[], true);
    assert!(matches!(server.drain_events().as_slice(), [
        MoqtSessionEvent::SubscribeRequested { request, .. },
        MoqtSessionEvent::RequestCancelled { request_id }
    ] if request.request_id == live && *request_id == id));
}

#[test]
fn response_fin_without_acceptance_fails_every_local_request_kind() {
    for kind in ["SUBSCRIBE", "FETCH", "PUBLISH", "PUBLISH_NAMESPACE"] {
        let (mut client, mut server) = pair();
        let id = match kind {
            "SUBSCRIBE" => client.send_server_subscribe(track(), Default::default()),
            "FETCH" => client.send_fetch(
                FetchMode::Standalone {
                    track: track(),
                    start: Location::ZERO,
                    end: Location::ZERO,
                },
                Default::default(),
                GroupOrder::Ascending,
                vec![],
            ),
            "PUBLISH" => client.send_publish(
                track(),
                TrackAlias(1),
                GroupOrder::Ascending,
                None,
                true,
                vec![],
            ),
            _ => client.send_publish_namespace(track().namespace, vec![]),
        }
        .unwrap();
        let stream = open(&mut client, &mut server, id);
        client.handle_bi_stream_data(stream, &[], true);
        let poll = client.poll();
        assert!(
            matches!(
                poll.actions.as_slice(),
                [MoqtTransportAction::CloseSession {
                    code: SessionErrorCode::ProtocolViolation,
                    ..
                }]
            ),
            "{kind}: {poll:?}"
        );
        assert!(poll.events.is_empty());
    }
}

#[test]
fn rejected_request_cannot_be_updated_or_revived_by_a_late_fin() {
    for split_fin in [false, true] {
        let (mut client, mut server) = pair();
        let id = client
            .send_server_subscribe(track(), Default::default())
            .unwrap();
        let sid = open(&mut client, &mut server, id);
        server.reject_request(id, RequestErrorCode::TrackDoesNotExist, "missing");
        let MoqtTransportAction::WriteStream { bytes, fin, .. } =
            server.poll().actions.pop().unwrap()
        else {
            panic!("missing rejection")
        };
        assert!(fin);
        client.handle_bi_stream_data(sid, &bytes[..1], false);
        assert!(client.poll().events.is_empty());
        client.handle_bi_stream_data(sid, &bytes[1..], !split_fin);
        let poll = client.poll();
        assert!(
            matches!(poll.events.as_slice(), [MoqtSessionEvent::RequestRejected{request_id, ..}] if *request_id == id)
        );
        assert!(!client.send_request_update(id, vec![]).unwrap());
        if split_fin {
            client.handle_bi_stream_data(sid, &[], true);
        }
        client.cancel_request(id);
        let poll = client.poll();
        assert!(poll.actions.is_empty() && poll.events.is_empty());
    }
}

#[test]
fn accepted_subscription_supports_updates_until_fin() {
    let (mut client, mut server) = pair();
    let id = client
        .send_server_subscribe(track(), Default::default())
        .unwrap();
    let sid = open(&mut client, &mut server, id);
    server
        .accept_subscribe(id, &track(), MoqStandardTrackKind::Video)
        .unwrap();
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = server.poll().actions.pop().unwrap()
    else {
        panic!("missing response")
    };
    client.handle_bi_stream_data(sid, &bytes, fin);
    assert!(matches!(
        client.poll().events.as_slice(),
        [MoqtSessionEvent::ServerSubscribeAccepted { .. }]
    ));
    assert!(
        client
            .send_request_update(id, vec![MessageParameter::NewGroupRequest(1)])
            .unwrap()
    );
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = client.poll().actions.pop().unwrap()
    else {
        panic!("missing update")
    };
    server.handle_bi_stream_data(sid, &bytes, fin);
    assert!(
        matches!(server.poll().events.as_slice(), [MoqtSessionEvent::SubscriberRequestedNewGroup{request_id}] if *request_id == id)
    );
    client.handle_bi_stream_data(sid, &[], true);
    assert!(!client.send_request_update(id, vec![]).unwrap());
}

#[test]
fn cancel_before_stream_credit_drops_pending_opens_and_traces() {
    let (mut client, _) = pair();
    let id = client
        .send_publish_namespace(track().namespace, vec![])
        .unwrap();
    client.cancel_request(id);
    assert!(client.poll().actions.is_empty());
    let id = client
        .send_publish(
            track(),
            TrackAlias(9),
            GroupOrder::Ascending,
            None,
            true,
            vec![],
        )
        .unwrap();
    let _queued_by_driver = client.poll();
    client.cancel_request(id);
    client.register_opened_bi_stream(id, StreamId::new(Side::Client, Dir::Bi, 1));
    assert!(!client.send_request_update(id, vec![]).unwrap());
    assert!(client.drain_wire_traces().is_empty());
}

fn cached_fetch_object(group: u64, object: u64) -> PackagedMoqObject {
    PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(group),
        object_id: ObjectId(object),
        publisher_priority: Default::default(),
        properties: vec![],
        payload: Bytes::from_static(b"sample"),
        is_keyframe: object == 0,
    }
}

#[test]
fn fetch_orders_groups_without_reversing_objects_within_a_group() {
    let objects = [
        cached_fetch_object(0, 0),
        cached_fetch_object(0, 1),
        cached_fetch_object(1, 0),
        cached_fetch_object(1, 1),
    ];
    let end = Location {
        group: GroupId(1),
        object: ObjectId(1),
    };
    for (requested, resolved, expected) in [
        (
            GroupOrder::Default,
            GroupOrder::Ascending,
            [(0, 0), (0, 1), (1, 0), (1, 1)],
        ),
        (
            GroupOrder::Descending,
            GroupOrder::Descending,
            [(1, 0), (1, 1), (0, 0), (0, 1)],
        ),
    ] {
        let (mut client, mut server) = pair();
        let mode = FetchMode::Standalone {
            track: track(),
            start: Location::ZERO,
            end,
        };
        let id = client
            .send_fetch(mode, Default::default(), requested, vec![])
            .unwrap();
        let sid = open(&mut client, &mut server, id);
        assert!(server.fulfill_fetch(id, requested, end, &objects));
        let actions = server.poll().actions;
        let [
            MoqtTransportAction::WriteStream {
                stream_id,
                bytes,
                fin: true,
            },
            MoqtTransportAction::OpenUniDataStream {
                initial_bytes,
                fin: true,
                ..
            },
        ] = actions.as_slice()
        else {
            panic!("unexpected FETCH actions: {actions:?}")
        };
        assert_eq!(*stream_id, sid);
        client.handle_bi_stream_data(sid, bytes, true);
        assert!(matches!(client.poll().events.as_slice(),
            [MoqtSessionEvent::FetchAccepted { request_id, group_order, .. }]
                if *request_id == id && *group_order == resolved));
        client.handle_uni_stream_data(
            StreamId::new(Side::Server, Dir::Uni, 0),
            initial_bytes,
            true,
        );
        let mut events = client.poll().events;
        assert!(
            matches!(events.pop(), Some(MoqtSessionEvent::FetchStreamFinished { request_id }) if request_id == id)
        );
        let delivered = events.into_iter().map(|event| match event {
            MoqtSessionEvent::InboundFetchObject {
                group_id,
                object_id,
                ..
            } => (group_id.0, object_id.0),
            other => panic!("unexpected FETCH event: {other:?}"),
        });
        assert!(delivered.eq(expected));
    }
}

#[test]
fn fetch_encoding_failure_rejects_without_publishing_a_partial_stream() {
    for bad_end in [true, false] {
        let (mut client, mut server) = pair();
        let mode = FetchMode::Standalone {
            track: track(),
            start: Location::ZERO,
            end: Location::ZERO,
        };
        let id = client
            .send_fetch(mode, Default::default(), GroupOrder::Ascending, vec![])
            .unwrap();
        let sid = open(&mut client, &mut server, id);
        let mut objects = vec![cached_fetch_object(0, 0)];
        let mut end = Location::ZERO;
        // Both the legacy FETCH record and the response location have 62-bit IDs.
        if bad_end {
            end.object = ObjectId(1 << 62);
        } else {
            objects.push(cached_fetch_object(0, 1 << 62));
        }
        assert!(!server.fulfill_fetch(id, GroupOrder::Ascending, end, &objects));
        let actions = server.poll().actions;
        let [
            MoqtTransportAction::WriteStream {
                stream_id,
                bytes,
                fin: true,
            },
        ] = actions.as_slice()
        else {
            panic!("FETCH must only send REQUEST_ERROR: {actions:?}")
        };
        assert_eq!(*stream_id, sid);
        client.handle_bi_stream_data(sid, bytes, true);
        assert!(matches!(client.poll().events.as_slice(),
            [MoqtSessionEvent::RequestRejected { request_id, .. }] if *request_id == id));
        assert!(!server.peer_request_active(id));
    }
}

#[test]
fn fetch_data_and_request_fin_can_arrive_in_either_order() {
    for data_first in [false, true] {
        let (mut client, mut server) = pair();
        let mode = FetchMode::Standalone {
            track: track(),
            start: Location::ZERO,
            end: Location::ZERO,
        };
        let id = client
            .send_fetch(mode, Default::default(), GroupOrder::Ascending, vec![])
            .unwrap();
        let sid = open(&mut client, &mut server, id);
        let object = cached_fetch_object(0, 0);
        server.fulfill_fetch(id, GroupOrder::Ascending, Location::ZERO, &[object]);
        let mut actions = server.poll().actions;
        assert_eq!(actions.len(), 2);
        if data_first {
            actions.reverse();
        }
        for action in actions {
            match action {
                MoqtTransportAction::WriteStream { bytes, fin, .. } => {
                    assert!(fin);
                    client.handle_bi_stream_data(sid, &bytes, true);
                    assert!(
                        matches!(client.poll().events.as_slice(), [MoqtSessionEvent::FetchAccepted { request_id, .. }] if *request_id == id)
                    );
                    assert!(!client.send_request_update(id, vec![]).unwrap());
                }
                MoqtTransportAction::OpenUniDataStream {
                    initial_bytes, fin, ..
                } => {
                    let uni = StreamId::new(Side::Server, Dir::Uni, 0);
                    client.handle_uni_stream_data(uni, &initial_bytes, fin);
                    assert!(matches!(client.poll().events.as_slice(), [
                        MoqtSessionEvent::InboundFetchObject {track: Some(name), payload, ..},
                        MoqtSessionEvent::FetchStreamFinished {request_id},
                    ] if name == &track() && payload == b"sample".as_slice() && *request_id == id));
                }
                _ => panic!("unexpected FETCH action"),
            }
        }
    }
}

#[test]
fn cancelling_publish_closes_once_and_ignores_late_acceptance() {
    let (mut client, mut server) = pair();
    let id = client
        .send_publish(
            track(),
            TrackAlias(9),
            GroupOrder::Ascending,
            None,
            true,
            vec![],
        )
        .unwrap();
    let sid = open(&mut client, &mut server, id);
    server.accept_publish(id, track(), TrackAlias(9));
    let MoqtTransportAction::WriteStream { bytes: reply, .. } =
        server.poll().actions.pop().unwrap()
    else {
        panic!("missing PUBLISH_OK")
    };

    client.cancel_request(id);
    client.cancel_request(id);
    let poll = client.poll();
    assert!(matches!(poll.actions.as_slice(), [
        MoqtTransportAction::WriteStream { stream_id, bytes, fin: true }
    ] if *stream_id == sid && bytes.is_empty()));
    server.handle_bi_stream_data(sid, &[], true);
    assert!(matches!(server.poll().events.as_slice(), [
        MoqtSessionEvent::RequestCancelled { request_id }
    ] if *request_id == id));
    // A delayed callback cannot turn this retired request into a duplicate alias error.
    server.accept_publish(id, track(), TrackAlias(9));
    assert!(server.poll().actions.is_empty());
    client.handle_bi_stream_data(sid, &reply, true);
    let late = client.poll();
    assert!(late.actions.is_empty() && late.events.is_empty());
    assert!(!client.egress_track_aliases.contains_key(&track()));
    assert!(!client.send_request_update(id, vec![]).unwrap());
}

#[test]
fn token_cache_budget_is_advertised_and_includes_each_entry_overhead() {
    let mut server = MoqtSessionEngine::try_new(
        Instant::now(),
        MoqtVersion::V1,
        MoqtEngineConfig {
            max_auth_token_cache_size: 17,
            ..Default::default()
        },
    )
    .unwrap();
    let register = |alias, value| AuthToken::Register {
        alias,
        token_type: 9,
        token_value: Bytes::from_static(value),
    };
    let setup = ControlStreamMessage::Setup(SetupMessage {
        options: vec![
            SetupOption::Path("/moq?token=PRIVATE".into()),
            SetupOption::MoqtImplementation("PRIVATE".into()),
            SetupOption::AuthorizationToken(register(1, b"PRIVATE")),
        ],
    });
    let sid = StreamId::new(Side::Client, Dir::Bi, 0);
    server.handle_bi_stream_data(sid, &setup.encode_to_bytes().unwrap(), false);
    let mut poll = server.poll();
    assert!(!format!("{:?}", poll.events).contains("PRIVATE"));
    let MoqtTransportAction::WriteStream { bytes, .. } = poll.actions.pop().unwrap() else {
        panic!("missing SETUP")
    };
    let Some(ControlStreamMessage::Setup(reply)) =
        ControlStreamMessage::try_decode(&mut BytesMut::from(bytes.as_ref())).unwrap()
    else {
        panic!("invalid SETUP")
    };
    assert!(
        reply
            .options
            .contains(&SetupOption::MaxAuthTokenCacheSize(17))
    );
    let resolve = |engine: &mut MoqtSessionEngine, token| {
        engine.resolve_authorization(
            TokenScope::Play(track().namespace),
            &[MessageParameter::AuthorizationToken(token)],
        )
    };
    // A malformed request must not consume the alias or the only 17 bytes
    // available for the valid registration below.
    assert_eq!(
        resolve(&mut server, register(1, b"")),
        Err(RequestErrorCode::MalformedAuthToken)
    );
    // Over-budget registrations in SETUP never become active aliases.
    assert_eq!(
        resolve(&mut server, AuthToken::UseAlias { alias: 1 }),
        Err(RequestErrorCode::UnknownAuthTokenAlias)
    );
    assert_eq!(
        resolve(&mut server, register(1, b"x")).unwrap(),
        Some((9, Bytes::from_static(b"x")))
    );
    assert_eq!(
        resolve(&mut server, AuthToken::Delete { alias: 1 }).unwrap(),
        None
    );
    assert!(resolve(&mut server, register(2, b"y")).is_ok());
    assert_eq!(
        resolve(&mut server, register(3, b"z")),
        Err(RequestErrorCode::GoingAway)
    );
    assert!(matches!(
        server.poll().actions.as_slice(),
        [MoqtTransportAction::CloseSession {
            code: SessionErrorCode::AuthTokenCacheOverflow,
            ..
        }]
    ));
}

#[test]
fn setup_rejects_alias_references_and_duplicate_registrations() {
    let token = AuthToken::Register {
        alias: 1,
        token_type: 2,
        token_value: Bytes::from_static(b"value"),
    };
    for (tokens, expected) in [
        (
            vec![AuthToken::Register {
                alias: 1,
                token_type: 2,
                token_value: Bytes::new(),
            }],
            SessionErrorCode::MalformedAuthToken,
        ),
        (
            vec![token.clone(), token],
            SessionErrorCode::DuplicateAuthTokenAlias,
        ),
        (
            vec![AuthToken::Delete { alias: 1 }],
            SessionErrorCode::ProtocolViolation,
        ),
        (
            vec![AuthToken::UseAlias { alias: 1 }],
            SessionErrorCode::ProtocolViolation,
        ),
    ] {
        let mut server = MoqtSessionEngine::try_new(
            Instant::now(),
            MoqtVersion::V1,
            MoqtEngineConfig {
                max_auth_token_cache_size: 100,
                ..Default::default()
            },
        )
        .unwrap();
        let setup = ControlStreamMessage::Setup(SetupMessage {
            options: tokens
                .into_iter()
                .map(SetupOption::AuthorizationToken)
                .collect(),
        });
        let sid = StreamId::new(Side::Client, Dir::Bi, 0);
        server.handle_bi_stream_data(sid, &setup.encode_to_bytes().unwrap(), false);
        assert!(!server.is_setup_completed());
        assert!(
            matches!(server.poll().actions.as_slice(), [MoqtTransportAction::CloseSession {code, ..}] if *code == expected)
        );
    }
}

#[test]
fn setup_timeout_overflow_fails_before_initializing_the_engine() {
    let config = MoqtEngineConfig {
        setup_timeout: Duration::MAX,
        ..Default::default()
    };
    assert!(matches!(
        MoqtSessionEngine::try_new(Instant::now(), MoqtVersion::V1, config),
        Err(crate::errors::MoqProtoError::TimeoutOverflow("setup"))
    ));
    assert_eq!(DEFAULT_PENDING_VIDEO_GROUPS.get(), 2);
}

#[test]
fn reset_cancels_the_request_and_releases_inbound_data_without_a_fin() {
    let (mut client, mut server) = pair();
    let id = client
        .send_publish_namespace(track().namespace, vec![])
        .unwrap();
    let sid = open(&mut client, &mut server, id);
    server.handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
    server.handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
    assert!(!server.peer_request_active(id));
    assert!(
        matches!(server.poll().events.as_slice(), [MoqtSessionEvent::RequestCancelled { request_id }] if *request_id == id)
    );
    let uni = StreamId::new(Side::Client, Dir::Uni, 0);
    server.handle_uni_stream_data(uni, &[0x80], false);
    assert!(server.inbound_uni.contains_key(&uni));
    server.handle_stream_reset(uni, StreamResetErrorCode::Cancelled);
    assert!(!server.inbound_uni.contains_key(&uni));
    assert!(server.poll().events.is_empty());
}

#[test]
fn invalid_subgroup_and_datagram_encodings_do_not_commit_bytes_or_evict_groups() {
    let (_, mut server) = pair();
    server.cfg.max_pending_video_groups = std::num::NonZeroUsize::MIN;
    let alias = TrackAlias(7);
    let order = GroupOrder::Ascending;
    let mut obj = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(1),
        object_id: ObjectId(0),
        publisher_priority: Default::default(),
        properties: vec![],
        payload: Bytes::from_static(b"PRIVATE_SAMPLE"),
        is_keyframe: true,
    };
    assert!(server.send_subgroup_object(alias, &obj, order).unwrap());
    server.poll();
    let key = *server.active_video_group_order.front().unwrap();

    obj.group_id = GroupId(2);
    // Every u64 is a legal vi64. Fail after the header by supplying an invalid LOC property.
    obj.properties
        .push(moq_formats::loc::LocProperty::VideoFrameMarking(
            moq_formats::loc::VideoFrameMarking {
                temporal_layer_id: 8,
                ..Default::default()
            },
        ));
    let error = server.send_subgroup_object(alias, &obj, order).unwrap_err();
    assert!(matches!(
        error,
        crate::errors::MoqProtoError::EncodeObject(_)
    ));
    assert!(matches!(
        yams_diagnostics::find_source::<moq_formats::errors::MoqFormatError>(&error),
        Some(moq_formats::errors::MoqFormatError::InvalidLocProperty { .. })
    ));
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "moq.invalid_property");
    assert_eq!(report.frames()[0].operation(), "moq.encode_first_object");
    assert!(!format!("{report} {error:?}").contains("PRIVATE_"));
    assert!(
        server.poll().actions.is_empty(),
        "partial header or eviction"
    );
    assert_eq!(server.active_video_group_order.as_slices().0, &[key]);
    assert!(server.outbound_subgroups.contains_key(&key));
    assert!(matches!(
        server.send_datagram_object(alias, &obj),
        Err(crate::errors::MoqProtoError::EncodeDatagram(_))
    ));
    assert!(server.poll().actions.is_empty());
    assert_eq!(server.outbound_subgroups.len(), 1);

    obj.group_id = GroupId(1);
    obj.object_id = ObjectId(1);
    let error = server.send_subgroup_object(alias, &obj, order).unwrap_err();
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.frames()[0].operation(), "moq.encode_object");
    let sub = &server.outbound_subgroups[&key];
    assert!(sub.pending_buf.is_empty());
    assert_eq!(sub.previous_object, ObjectId(0));
    obj.properties.clear();
    assert!(server.send_subgroup_object(alias, &obj, order).unwrap());
    assert_eq!(server.outbound_subgroups[&key].previous_object, ObjectId(1));
    assert!(server.send_subgroup_object(alias, &obj, order).is_err());
    obj.object_id = ObjectId(u64::MAX);
    assert!(server.send_subgroup_object(alias, &obj, order).unwrap());
    assert!(server.send_subgroup_object(alias, &obj, order).is_err());
    assert_eq!(
        server.outbound_subgroups[&key].previous_object,
        obj.object_id
    );
}

#[test]
fn stop_drops_queued_and_future_objects_until_the_next_group() {
    let (_, mut server) = pair();
    let mut obj = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(1),
        object_id: ObjectId(0),
        publisher_priority: Default::default(),
        properties: vec![],
        payload: Bytes::from_static(b"sample"),
        is_keyframe: true,
    };
    server
        .send_subgroup_object(TrackAlias(7), &obj, GroupOrder::Ascending)
        .unwrap();
    let MoqtTransportAction::OpenUniDataStream { context, .. } =
        server.poll().actions.pop().unwrap()
    else {
        panic!()
    };
    let sid = StreamId::new(Side::Server, Dir::Uni, 0);
    server.register_opened_uni_stream(&context, sid);
    obj.object_id = ObjectId(1);
    obj.is_keyframe = false;
    assert!(
        server
            .send_subgroup_object(TrackAlias(7), &obj, GroupOrder::Ascending)
            .unwrap()
    );
    server.notify_stream_stopped(sid);
    server.notify_stream_stopped(sid);
    assert!(server.uni_stream_to_subgroup.is_empty());
    assert!(server.outbound_subgroups.is_empty());
    assert!(server.active_video_group_order.is_empty());
    obj.object_id = ObjectId(2);
    assert!(
        !server
            .send_subgroup_object(TrackAlias(7), &obj, GroupOrder::Ascending)
            .unwrap()
    );
    assert!(server.poll().actions.is_empty());
    server.finish_subgroup(TrackAlias(7), obj.group_id);
    assert!(server.stopped_subgroups.is_empty());
    obj.group_id = GroupId(2);
    obj.object_id = ObjectId(0);
    obj.is_keyframe = true;
    assert!(
        server
            .send_subgroup_object(TrackAlias(7), &obj, GroupOrder::Ascending)
            .unwrap()
    );
    assert!(matches!(
        server.poll().actions.as_slice(),
        [MoqtTransportAction::OpenUniDataStream { .. }]
    ));
}

#[test]
fn cancelled_subscription_keeps_stop_until_its_exact_track_and_group_end() {
    let (mut client, mut server) = pair();
    let mut subscribe = |server: &mut MoqtSessionEngine, name: &FullTrackName| {
        let id = client
            .send_server_subscribe(name.clone(), Default::default())
            .unwrap();
        let sid = open(&mut client, server, id);
        let alias = server
            .accept_subscribe(
                id,
                name,
                MoqStandardTrackKind::from_track_name(name.name_str().unwrap()).unwrap(),
            )
            .unwrap();
        server.poll();
        (sid, alias)
    };
    let video = track();
    let audio = FullTrackName::new(video.namespace.clone(), "audio");
    let other = FullTrackName::new(TrackNamespace::from_yams_stream("live", "other"), "video");
    subscribe(&mut server, &audio);
    subscribe(&mut server, &other);
    let (request, alias) = subscribe(&mut server, &video);
    let mut obj = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(4),
        object_id: ObjectId(0),
        publisher_priority: Default::default(),
        properties: vec![],
        payload: Bytes::from_static(b"sample"),
        is_keyframe: true,
    };
    assert!(
        server
            .send_subgroup_object(alias, &obj, GroupOrder::Ascending)
            .unwrap()
    );
    let MoqtTransportAction::OpenUniDataStream { context, .. } =
        server.poll().actions.pop().unwrap()
    else {
        panic!()
    };
    let sid = StreamId::new(Side::Server, Dir::Uni, 0);
    server.register_opened_uni_stream(&context, sid);
    server.notify_stream_stopped(sid);
    server.handle_bi_stream_data(request, &[], true);
    server.poll();

    let (retry, fresh) = subscribe(&mut server, &video);
    assert_ne!(fresh, alias);
    // A new subscription can replay the stopped group on a separate stream.
    assert!(
        server
            .send_subgroup_object(fresh, &obj, GroupOrder::Ascending)
            .unwrap()
    );
    obj.group_id = GroupId(5);
    assert!(
        server
            .send_subgroup_object(fresh, &obj, GroupOrder::Ascending)
            .unwrap()
    );
    server.finish_track_group(&video, obj.group_id);
    obj.group_id = GroupId(4);
    server.finish_track_group(&audio, obj.group_id);
    server.finish_track_group(&other, obj.group_id);
    assert!(
        !server
            .send_subgroup_object(alias, &obj, GroupOrder::Ascending)
            .unwrap()
    );
    server.handle_bi_stream_data(retry, &[], true);
    assert_eq!(server.stopped_subgroups.len(), 1);
    server.finish_track_group(&video, obj.group_id);
    assert!(server.stopped_subgroups.is_empty());
    assert!(matches!(
        server.poll().events.as_slice(),
        [MoqtSessionEvent::RequestCancelled { .. }]
    ));
    let (_, recycled) = subscribe(&mut server, &video);
    assert_eq!(recycled, alias);
}

#[test]
fn malformed_request_keeps_a_typed_wire_cause_only_on_the_local_side() {
    let (_, mut server) = pair();
    let request = StreamId::new(Side::Client, Dir::Bi, 1);
    server.handle_bi_stream_data(request, &[0x16, 0, 0], false);
    let poll = server.poll();
    let error = poll.failure.unwrap();
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "wire.unexpected_eof");
    assert!(report.to_string().contains("field=fetch.request_id"));
    assert!(yams_diagnostics::find_source::<wire_codec::WireCodecError>(&error).is_some());
    assert!(
        matches!(poll.actions.as_slice(), [MoqtTransportAction::CloseSession {
        code: SessionErrorCode::InternalError, reason
    }] if reason == "malformed MOQT message")
    );
    assert!(server.poll().failure.is_none());
}

#[test]
fn stop_on_control_stream_is_a_protocol_violation() {
    let (_, mut server) = pair();
    server.notify_stream_stopped(server.control_stream.unwrap());
    assert!(matches!(
        server.poll().actions.as_slice(),
        [MoqtTransportAction::CloseSession {
            code: SessionErrorCode::ProtocolViolation,
            ..
        }]
    ));
}

#[test]
fn truncated_inbound_subgroup_or_fetch_fin_is_a_protocol_violation() {
    // 1. Empty uni stream closed with FIN (unfinished header)
    {
        let (mut client, _) = pair();
        let uni = StreamId::new(Side::Server, Dir::Uni, 0);
        client.handle_uni_stream_data(uni, &[], true);
        let poll = client.poll();
        assert!(poll.events.is_empty());
        assert!(matches!(
            poll.actions.as_slice(),
            [MoqtTransportAction::CloseSession {
                code: SessionErrorCode::ProtocolViolation,
                ..
            }]
        ));
    }

    // 2. Active FETCH uni stream truncated mid-object at FIN must NOT emit FetchStreamFinished
    {
        let (mut client, mut server) = pair();
        let mode = FetchMode::Standalone {
            track: track(),
            start: Location::ZERO,
            end: Location::ZERO,
        };
        let id = client
            .send_fetch(mode, Default::default(), GroupOrder::Ascending, vec![])
            .unwrap();
        let _sid = open(&mut client, &mut server, id);
        let object = PackagedMoqObject {
            track: MoqStandardTrackKind::Video,
            group_id: GroupId(0),
            object_id: ObjectId(0),
            publisher_priority: Default::default(),
            properties: vec![],
            payload: Bytes::from_static(b"complete-payload"),
            is_keyframe: true,
        };
        let second = PackagedMoqObject {
            object_id: ObjectId(1),
            ..object.clone()
        };
        server.fulfill_fetch(id, GroupOrder::Ascending, Location::ZERO, &[object, second]);
        let uni_bytes = server
            .poll()
            .actions
            .into_iter()
            .find_map(|a| match a {
                MoqtTransportAction::OpenUniDataStream { initial_bytes, .. } => Some(initial_bytes),
                _ => None,
            })
            .unwrap();
        // Truncate the last 3 bytes of the object payload and signal FIN
        let uni = StreamId::new(Side::Server, Dir::Uni, 0);
        client.handle_uni_stream_data(uni, &uni_bytes[..uni_bytes.len() - 3], true);
        let poll = client.poll();
        assert_eq!(
            poll.events
                .iter()
                .filter(|e| matches!(e, MoqtSessionEvent::InboundFetchObject { .. }))
                .count(),
            1,
            "{poll:?}"
        );
        let error = poll.failure.as_ref().expect("truncated tail");
        assert!(yams_diagnostics::find_source::<MoqFormatError>(error).is_some());
        assert!(client.poll().failure.is_none());
        assert!(
            !poll
                .events
                .iter()
                .any(|e| matches!(e, MoqtSessionEvent::FetchStreamFinished { .. })),
            "truncated FETCH stream must never emit FetchStreamFinished: {poll:?}"
        );
        assert!(matches!(
            poll.actions.as_slice(),
            [MoqtTransportAction::CloseSession {
                code: SessionErrorCode::ProtocolViolation,
                ..
            }]
        ));
    }

    // 3. Out-of-order SUBGROUP uni stream arriving with truncated tail + FIN before SUBSCRIBE_OK
    {
        let (mut client, mut server) = pair();
        let id = client
            .send_server_subscribe(track(), Default::default())
            .unwrap();
        let sid = open(&mut client, &mut server, id);
        let alias = server
            .accept_subscribe(id, &track(), MoqStandardTrackKind::Video)
            .unwrap();
        let sub_ok_bytes = server
            .poll()
            .actions
            .into_iter()
            .find_map(|a| match a {
                MoqtTransportAction::WriteStream { bytes, .. } => Some(bytes),
                _ => None,
            })
            .unwrap();
        let object = PackagedMoqObject {
            track: MoqStandardTrackKind::Video,
            group_id: GroupId(0),
            object_id: ObjectId(0),
            publisher_priority: Default::default(),
            properties: vec![],
            payload: Bytes::from_static(b"subgroup-payload"),
            is_keyframe: true,
        };
        assert!(
            server
                .send_subgroup_object(alias, &object, GroupOrder::Ascending)
                .unwrap()
        );
        let uni_bytes = server
            .poll()
            .actions
            .into_iter()
            .find_map(|a| match a {
                MoqtTransportAction::OpenUniDataStream { initial_bytes, .. } => Some(initial_bytes),
                _ => None,
            })
            .unwrap();

        let uni = StreamId::new(Side::Server, Dir::Uni, 0);
        // Deliver truncated uni stream + FIN before SUBSCRIBE_OK
        client.handle_uni_stream_data(uni, &uni_bytes[..uni_bytes.len() - 4], true);
        assert!(client.poll().actions.is_empty());
        // Now deliver SUBSCRIBE_OK -> replay detects trailing truncated bytes at FIN
        client.handle_bi_stream_data(sid, &sub_ok_bytes, false);
        let poll = client.poll();
        assert!(matches!(
            poll.actions.as_slice(),
            [MoqtTransportAction::CloseSession {
                code: SessionErrorCode::ProtocolViolation,
                ..
            }]
        ));
    }
}

fn encode_subgroup_wire(alias: TrackAlias, payload_len: usize) -> Bytes {
    use moq_formats::transport::data_streams::{
        SubgroupHeader, SubgroupIdMode, SubgroupObjectRecord,
    };
    use wire_codec::{ByteWriter, WireEncode, WireEncodeWith};

    let mut buf = BytesMut::with_capacity(32 + payload_len);
    let mut writer = ByteWriter::new(&mut buf);
    SubgroupHeader {
        track_alias: alias,
        group_id: GroupId(0),
        subgroup_id_mode: SubgroupIdMode::Zero,
        publisher_priority: Some(PublisherPriority(64)),
        has_properties: false,
        end_of_group_on_fin: true,
        first_object: false,
    }
    .encode(&mut writer)
    .unwrap();
    SubgroupObjectRecord {
        object_id_delta: 0,
        properties: Vec::new(),
        status: ObjectStatus::Normal,
        payload: Bytes::from(vec![0xAB; payload_len]),
    }
    .encode_with(&mut writer, false)
    .unwrap();
    buf.freeze()
}

#[test]
fn split_header_cannot_migrate_to_a_new_subscription_reusing_the_alias() {
    let (mut client, mut server) = pair();
    let subscribe = |client: &mut MoqtSessionEngine, server: &mut MoqtSessionEngine| {
        let id = client
            .send_server_subscribe(track(), Default::default())
            .unwrap();
        let sid = open(client, server, id);
        let alias = server
            .accept_subscribe(id, &track(), MoqStandardTrackKind::Video)
            .unwrap();
        let MoqtTransportAction::WriteStream { bytes, .. } = server.poll().actions.pop().unwrap()
        else {
            panic!("missing SUBSCRIBE_OK")
        };
        (id, sid, alias, bytes)
    };
    let (first, sid, alias, ok) = subscribe(&mut client, &mut server);
    // The accepted request's response FIN need not coincide with the data FIN.
    client.handle_bi_stream_data(sid, &ok, true);
    client.poll();
    let old = StreamId::new(Side::Server, Dir::Uni, 0);
    let wire = encode_subgroup_wire(alias, 4);
    client.handle_uni_stream_data(old, &wire[..1], false);
    client.cancel_request(first);
    // The alias becomes reusable only after the publisher observes the cancellation.
    server.handle_bi_stream_data(sid, &[], true);
    assert!(matches!(server.poll().events.as_slice(), [
        MoqtSessionEvent::RequestCancelled { request_id }
    ] if *request_id == first));
    let (second, sid, same_alias, ok) = subscribe(&mut client, &mut server);
    assert_eq!(same_alias, alias);
    // A new stream racing ahead of the new SUBSCRIBE_OK remains deliverable.
    let new = StreamId::new(Side::Server, Dir::Uni, 1);
    client.handle_uni_stream_data(new, &wire, true);
    assert!(client.poll().events.is_empty());
    client.handle_bi_stream_data(sid, &ok, false);
    client.handle_uni_stream_data(old, &wire[1..], true);
    assert!(matches!(client.poll().events.as_slice(), [
        MoqtSessionEvent::ServerSubscribeAccepted { request_id: id, .. },
        MoqtSessionEvent::InboundObject { request_id: owner, .. },
    ] if *id == second && *owner == second));
    assert!(!client.has_unsettled_pull_streams());
}

#[test]
fn unresolved_alias_subgroups_enforce_stream_count_and_total_byte_caps() {
    // 1. Stream count cap (> MAX_UNRESOLVED_ALIAS_STREAMS)
    {
        let (_, mut server) = pair();
        let small = encode_subgroup_wire(TrackAlias(99), 64);
        for idx in 0..MAX_UNRESOLVED_ALIAS_STREAMS as u64 {
            let uni = StreamId::new(Side::Client, Dir::Uni, idx);
            server.handle_uni_stream_data(uni, &small, true);
            assert!(server.poll().actions.is_empty());
        }
        assert_eq!(server.inbound_uni.len(), MAX_UNRESOLVED_ALIAS_STREAMS);

        let over = StreamId::new(Side::Client, Dir::Uni, MAX_UNRESOLVED_ALIAS_STREAMS as u64);
        server.handle_uni_stream_data(over, &small, true);
        let poll = server.poll();
        assert!(matches!(
            poll.actions.as_slice(),
            [MoqtTransportAction::CloseSession {
                code: SessionErrorCode::ProtocolViolation,
                ..
            }]
        ));
        assert!(server.inbound_uni.is_empty());
    }

    // 2. Total byte cap (> MAX_UNRESOLVED_ALIAS_TOTAL_BYTES across <= MAX_UNRESOLVED_ALIAS_STREAMS, each <= 256 KiB)
    {
        let (_, mut server) = pair();
        let chunk = encode_subgroup_wire(TrackAlias(77), 200 * 1024);
        assert!(chunk.len() <= MAX_UNRESOLVED_ALIAS_STREAM_BYTES);
        // 5 * ~200 KiB <= 1 MiB fits; 6th exceeds 1 MiB.
        for idx in 0..5u64 {
            let uni = StreamId::new(Side::Client, Dir::Uni, idx);
            server.handle_uni_stream_data(uni, &chunk, true);
            assert!(server.poll().actions.is_empty());
        }
        let sixth = StreamId::new(Side::Client, Dir::Uni, 5);
        server.handle_uni_stream_data(sixth, &chunk, true);
        let poll = server.poll();
        assert!(matches!(
            poll.actions.as_slice(),
            [MoqtTransportAction::CloseSession {
                code: SessionErrorCode::ProtocolViolation,
                ..
            }]
        ));
        assert!(server.inbound_uni.is_empty());
    }
}

#[test]
fn client_cancelled_or_absent_subscribe_evicts_unresolved_alias_subgroups_for_clean_eof() {
    let (mut client, mut server) = pair();

    // 1. Unknown alias arriving when no local SUBSCRIBE is awaiting SUBSCRIBE_OK is dropped immediately.
    let stray_fin = StreamId::new(Side::Server, Dir::Uni, 0);
    let wire = encode_subgroup_wire(TrackAlias(42), 128);
    client.handle_uni_stream_data(stray_fin, &wire, true);
    assert!(client.inbound_uni.is_empty());
    assert!(!client.has_unsettled_pull_streams());
    assert!(client.poll().actions.is_empty());

    // Multi-chunk unknown-alias stream without FIN emits StopSending and ignores trailing chunks/reset.
    let stray_open = StreamId::new(Side::Server, Dir::Uni, 1);
    client.handle_uni_stream_data(stray_open, &wire[..12], false);
    assert!(client.inbound_uni.is_empty());
    assert!(!client.has_unsettled_pull_streams());
    assert!(matches!(
        client.poll().actions.as_slice(),
        [MoqtTransportAction::StopSending {
            stream_id,
            code: StreamResetErrorCode::Cancelled,
        }] if *stream_id == stray_open
    ));
    client.handle_uni_stream_data(stray_open, &wire[12..], false);
    client.handle_stream_reset(stray_open, StreamResetErrorCode::Cancelled);
    let after_reset = client.poll();
    assert!(after_reset.actions.is_empty() && after_reset.events.is_empty());

    // 2. Out-of-order FIN subgroup buffered while SUBSCRIBE is pending is swept when SUBSCRIBE is cancelled,
    // including when a sibling SUBSCRIBE finishes later.
    let video_req = client
        .send_server_subscribe(track(), Default::default())
        .unwrap();
    let _video_sid = open(&mut client, &mut server, video_req);
    let audio_track = FullTrackName::new(track().namespace, "audio");
    let audio_req = client
        .send_server_subscribe(audio_track.clone(), Default::default())
        .unwrap();
    let audio_sid = open(&mut client, &mut server, audio_req);

    // Out-of-order closed subgroup for `video_req` (alias 50) arrives before SUBSCRIBE_OK:
    let early_video_uni = StreamId::new(Side::Server, Dir::Uni, 2);
    client.handle_uni_stream_data(
        early_video_uni,
        &encode_subgroup_wire(TrackAlias(50), 64),
        true,
    );
    assert_eq!(client.inbound_uni.len(), 1);
    assert!(client.has_unsettled_pull_streams());

    // Cancel `video_req` while `audio_req` is still pending, then deliver `SUBSCRIBE_OK` for `audio_req`:
    client.cancel_request(video_req);
    let _ = client.poll();
    let audio_alias = server
        .accept_subscribe(audio_req, &audio_track, MoqStandardTrackKind::Audio)
        .unwrap();
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = server.poll().actions.pop().unwrap()
    else {
        panic!("missing audio SUBSCRIBE_OK")
    };
    assert_ne!(audio_alias, TrackAlias(50));
    client.handle_bi_stream_data(audio_sid, &bytes, fin);
    let _ = client.poll();

    // Now no pending SUBSCRIBE remains -> orphaned alias-50 subgroup stream is evicted!
    assert!(client.inbound_uni.is_empty());
    assert!(!client.has_unsettled_pull_streams());
}

#[test]
fn retired_alias_discards_late_large_subgroup_and_reset_during_layer_switch() {
    let (mut client, mut server) = pair();
    let low_track = FullTrackName::new(track().namespace, "video_low");
    let high_track = FullTrackName::new(track().namespace, "video_high");

    let low_req = client
        .send_server_subscribe(low_track.clone(), Default::default())
        .unwrap();
    let low_sid = open(&mut client, &mut server, low_req);
    let low_alias = server
        .accept_subscribe(low_req, &low_track, MoqStandardTrackKind::Video)
        .unwrap();
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = server.poll().actions.pop().unwrap()
    else {
        panic!("missing low SUBSCRIBE_OK")
    };
    client.handle_bi_stream_data(low_sid, &bytes, fin);
    let _ = client.poll();

    // Switch layers: retire video_low and send pending SUBSCRIBE for video_high.
    client.cancel_request(low_req);
    let _ = client.poll();
    let high_req = client
        .send_server_subscribe(high_track, Default::default())
        .unwrap();
    let _high_sid = open(&mut client, &mut server, high_req);

    // Late >256 KiB subgroup on retired video_low alias must be discarded immediately.
    let late_uni = StreamId::new(Side::Server, Dir::Uni, 0);
    let huge = encode_subgroup_wire(low_alias, MAX_UNRESOLVED_ALIAS_STREAM_BYTES + 4096);
    client.handle_uni_stream_data(late_uni, &huge, false);
    assert!(client.inbound_uni.is_empty());
    let poll = client.poll();
    assert!(
        poll.actions.iter().any(|a| matches!(
            a,
            MoqtTransportAction::StopSending { stream_id, .. } if *stream_id == late_uni
        )),
        "{:?}",
        poll.actions
    );
    assert!(
        !poll
            .actions
            .iter()
            .any(|a| matches!(a, MoqtTransportAction::CloseSession { .. }))
    );

    // Reset of a late subgroup stream on the retired alias must not emit InboundDataReset.
    let reset_uni = StreamId::new(Side::Server, Dir::Uni, 1);
    let hdr = encode_subgroup_wire(low_alias, 32);
    client.handle_uni_stream_data(reset_uni, &hdr[..10], false);
    client.handle_stream_reset(reset_uni, StreamResetErrorCode::Cancelled);
    let reset_poll = client.poll();
    assert!(
        !reset_poll
            .events
            .iter()
            .any(|ev| matches!(ev, MoqtSessionEvent::InboundDataReset { .. })),
        "{:?}",
        reset_poll.events
    );
}

#[test]
fn racing_subscribe_ok_after_cancel_retires_alias_and_evicts_subgroups() {
    let (mut client, mut server) = pair();
    let low_track = FullTrackName::new(track().namespace, "video_low");
    let low_req = client
        .send_server_subscribe(low_track.clone(), Default::default())
        .unwrap();
    let low_sid = open(&mut client, &mut server, low_req);

    // Buffer an early subgroup before cancel/SUBSCRIBE_OK.
    let early_uni = StreamId::new(Side::Server, Dir::Uni, 0);
    let alias = server
        .accept_subscribe(low_req, &low_track, MoqStandardTrackKind::Video)
        .unwrap();
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = server.poll().actions.pop().unwrap()
    else {
        panic!("missing SUBSCRIBE_OK")
    };
    let wire = encode_subgroup_wire(alias, 64);
    client.handle_uni_stream_data(early_uni, &wire, false);
    assert_eq!(client.inbound_uni.len(), 1);

    // Cancel before SUBSCRIBE_OK arrives.
    client.cancel_request(low_req);
    assert!(client.inbound_uni.is_empty());
    let _ = client.poll();

    // Racing SUBSCRIBE_OK arrives after cancel: retires alias, emits no ServerSubscribeAccepted.
    client.handle_bi_stream_data(low_sid, &bytes, fin);
    let poll = client.poll();
    assert!(
        !poll
            .events
            .iter()
            .any(|ev| matches!(ev, MoqtSessionEvent::ServerSubscribeAccepted { .. }))
    );
    assert!(
        client
            .inbound_alias_to_track
            .get(&alias)
            .is_some_and(|binding| binding.track == low_track && binding.active().is_none())
    );

    // Late stream for retired alias is discarded even if another track is pending.
    let other_track = FullTrackName::new(track().namespace, "video_high");
    let other_req = client
        .send_server_subscribe(other_track, Default::default())
        .unwrap();
    let _other_sid = open(&mut client, &mut server, other_req);
    let late_uni = StreamId::new(Side::Server, Dir::Uni, 1);
    client.handle_uni_stream_data(late_uni, &wire, true);
    assert!(client.inbound_uni.is_empty());
    let _ = client.poll();

    // Reset on a fresh cancelled subscribe tombstone emits no RequestRejected.
    let third_track = FullTrackName::new(track().namespace, "audio");
    let third_req = client
        .send_server_subscribe(third_track, Default::default())
        .unwrap();
    let third_sid = open(&mut client, &mut server, third_req);
    client.cancel_request(third_req);
    let _ = client.poll();
    client.reset_local_stream(third_sid);
    let reset_poll = client.poll();
    assert!(
        !reset_poll
            .events
            .iter()
            .any(|ev| matches!(ev, MoqtSessionEvent::RequestRejected { .. }))
    );
}

#[test]
fn server_discards_late_subgroups_on_retired_alias_without_leaking_inbound_uni() {
    let (mut client, mut server) = pair();
    let media_track = track();
    let req = server
        .send_server_subscribe(media_track.clone(), Default::default())
        .unwrap();
    let sid = StreamId::new(Side::Server, Dir::Bi, req.0 / 2);
    let MoqtTransportAction::OpenBiRequestStream {
        request_id,
        initial_bytes,
    } = server.poll().actions.pop().unwrap()
    else {
        panic!("missing server subscribe")
    };
    assert_eq!(request_id, req);
    server.register_opened_bi_stream(req, sid);
    client.handle_bi_stream_data(sid, &initial_bytes, false);
    assert_eq!(client.poll().events.len(), 1);
    let alias = client
        .accept_subscribe(req, &media_track, MoqStandardTrackKind::Video)
        .unwrap();
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = client.poll().actions.pop().unwrap()
    else {
        panic!("missing client SUBSCRIBE_OK")
    };
    server.handle_bi_stream_data(sid, &bytes, fin);
    let _ = server.poll();

    server.cancel_request(req);
    let _ = server.poll();

    let late_uni = StreamId::new(Side::Client, Dir::Uni, 0);
    let wire = encode_subgroup_wire(alias, 64);
    server.handle_uni_stream_data(late_uni, &wire, true);
    assert!(server.inbound_uni.is_empty());
    assert!(server.poll().actions.is_empty());
}
