//! Independent -23 discovery vectors and paired request-stream regressions.
use super::super::DiscoveryEvent as D;
use super::*;
use MoqtSessionEvent::Discovery as Event;
use wire_codec::WireEncode;

const OK: &[u8] = &[7, 1, 0];
const SAME: &[u8] = &[8, 2, 0, 0];
const DONE: &[u8] = &[0x0e, 1, 0];
const SKIPPED: &[u8] = &[0x0f, 3, 0, 1, b't'];

fn ns(field: &'static [u8]) -> TrackNamespace {
    TrackNamespace(vec![Bytes::from_static(field)])
}

fn transfer(from: &mut MoqtSessionEngine, to: &mut MoqtSessionEngine, sid: StreamId) -> Vec<u8> {
    let mut wire = vec![];
    for action in from.drain_actions() {
        let MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin,
        } = action
        else {
            panic!("expected a discovery stream write: {action:?}");
        };
        assert_eq!(stream_id, sid);
        wire.extend_from_slice(&bytes);
        for (i, b) in bytes.iter().enumerate() {
            to.handle_bi_stream_data(sid, &[*b], fin && i + 1 == bytes.len());
        }
        if bytes.is_empty() {
            to.handle_bi_stream_data(sid, &[], fin);
        }
    }
    wire
}

fn established(
    client: &mut MoqtSessionEngine,
    server: &mut MoqtSessionEngine,
    id: RequestId,
) -> StreamId {
    let sid = open(client, server, id);
    assert!(server.accept_discovery(id));
    assert!(!server.accept_discovery(id));
    assert_eq!(transfer(server, client, sid), OK);
    assert_eq!(
        client.drain_events(),
        [Event(D::DiscoveryAccepted { request_id: id })]
    );
    sid
}

fn assert_closed(peer: &mut MoqtSessionEngine, expected: SessionErrorCode) {
    assert!(peer.is_closed());
    assert!(peer.drain_actions().iter().any(|action| matches!(action,
        MoqtTransportAction::CloseSession { code, .. } if *code==expected)));
}

#[test]
fn namespace_suffix_and_fin_are_independent_of_every_frame_boundary() {
    // Empty suffix, opaque suffix, its explicit withdrawal, then implicit
    // withdrawal of the first namespace when the responder sends FIN.
    let raw = [OK, SAME, &[8, 4, 1, 1, 0xff, 0], &[0x0e, 3, 1, 1, 0xff]].concat();
    for split in 0..=raw.len() {
        let (mut client, mut server) = pair();
        let prefix = ns(b"p");
        let child = TrackNamespace(vec![Bytes::from_static(b"p"), Bytes::from_static(b"\xff")]);
        let id = client
            .send_subscribe_namespace(prefix.clone(), vec![])
            .unwrap();
        let sid = open(&mut client, &mut server, id);
        client.handle_bi_stream_data(sid, &raw[..split], false);
        client.handle_bi_stream_data(sid, &raw[split..], true);
        assert_eq!(
            client.drain_events(),
            [
                Event(D::DiscoveryAccepted { request_id: id }),
                Event(D::NamespaceReceived {
                    request_id: id,
                    namespace: prefix.clone(),
                    parameters: vec![]
                }),
                Event(D::NamespaceReceived {
                    request_id: id,
                    namespace: child.clone(),
                    parameters: vec![]
                }),
                Event(D::NamespaceDone {
                    request_id: id,
                    namespace: child
                }),
                Event(D::NamespaceDone {
                    request_id: id,
                    namespace: prefix
                }),
                Event(D::DiscoveryFinished { request_id: id }),
            ],
            "split {split}"
        );
        assert!(matches!(client.drain_actions().as_slice(), [
            MoqtTransportAction::WriteStream { stream_id, bytes, fin:true }
        ] if *stream_id==sid && bytes.is_empty()));
        assert!(client.send_request_update(id, vec![]).unwrap().is_none());
        assert!(!client.is_closed());
    }
}

#[test]
fn requester_half_close_allows_later_namespace_notifications_and_refreshes() {
    let (_, mut server) = pair();
    let sid = StreamId::new(Side::Client, Dir::Bi, 0);
    let id = RequestId(0);
    let prefix = ns(b"p");
    server.handle_bi_stream_data(sid, &[0x50, 5, 0, 1, 1, b'p', 0], true);
    assert!(matches!(server.drain_events().as_slice(), [
        Event(D::SubscribeNamespaceRequested {stream_id, request})
    ] if *stream_id == sid && request.request_id == id && request.namespace_prefix == prefix));
    assert!(!server.send_namespace(id, &prefix, vec![]));
    assert!(server.accept_discovery(id));
    assert!(!server.send_namespace_done(id, &prefix));
    assert!(!server.send_namespace(id, &ns(b"prefix"), vec![]));
    assert!(!server.send_publish_skipped(id, &FullTrackName::new(prefix.clone(), "t")));
    assert!(server.send_namespace(id, &prefix, vec![]));
    assert!(server.send_namespace(id, &prefix, vec![]));
    assert!(server.send_namespace_done(id, &prefix));
    assert!(!server.send_namespace_done(id, &prefix));
    server.finish_discovery(id);
    assert!(!server.peer_request_active(id));
    assert!(!server.send_namespace(id, &prefix, vec![]));
    let writes = server.drain_actions();
    assert_eq!(writes.len(), 5);
    for (a, expected) in writes.iter().zip([OK, SAME, SAME, DONE, &[]]) {
        assert!(matches!(a,
            MoqtTransportAction::WriteStream { stream_id, bytes, fin }
            if *stream_id == sid && bytes.as_ref() == expected && *fin == expected.is_empty()
        ));
    }
}

#[test]
fn prefix_changes_are_serialized_and_only_acknowledgement_switches_the_suffix_base() {
    let (mut client, mut server) = pair();
    let id = client
        .send_subscribe_namespace(TrackNamespace(vec![]), vec![])
        .unwrap();
    let sid = established(&mut client, &mut server, id);
    let a = ns(b"a");
    let b = ns(b"b");
    assert!(server.send_namespace(id, &a, vec![]) && server.send_namespace(id, &b, vec![]));
    transfer(&mut server, &mut client, sid);
    assert_eq!(client.drain_events().len(), 2);
    let first = client
        .send_request_update(id, vec![MessageParameter::TrackNamespacePrefix(a.clone())])
        .unwrap()
        .unwrap();
    let second = client
        .send_request_update(id, vec![MessageParameter::TrackNamespacePrefix(b.clone())])
        .unwrap()
        .unwrap();
    assert_eq!((first, second), (RequestId(2), RequestId(4)));
    assert_eq!(
        transfer(&mut client, &mut server, sid),
        [2, 6, 2, 1, 0x34, 1, 1, b'a', 2, 6, 4, 1, 0x34, 1, 1, b'b',]
    );
    assert!(matches!(server.drain_events().as_slice(), [
        Event(D::DiscoveryUpdated {request_id, update})
    ] if *request_id==id && update.request_id == first));
    assert!(!server.accept_discovery_update(id, second));
    assert!(server.discovery_update_active(id, first));
    assert!(server.send_namespace(id, &a, vec![]));
    assert!(server.accept_discovery_update(id, first));
    assert!(matches!(server.drain_events().as_slice(), [
        Event(D::DiscoveryUpdated {request_id, update})
    ] if *request_id==id && update.request_id == second));
    assert!(!server.send_namespace_done(id, &b));
    assert!(server.send_namespace_done(id, &a));
    assert!(server.accept_discovery_update(id, second));
    assert!(!server.send_namespace(id, &a, vec![]));
    assert!(server.send_namespace(id, &b, vec![]));
    assert_eq!(
        transfer(&mut server, &mut client, sid),
        [&[8, 4, 1, 1, b'a', 0][..], OK, DONE, OK, SAME,].concat()
    );
    assert_eq!(
        client.drain_events(),
        [
            Event(D::NamespaceReceived {
                request_id: id,
                namespace: a.clone(),
                parameters: vec![]
            }),
            MoqtSessionEvent::RequestUpdated {
                request_id: id,
                update_id: first,
                largest_object: None
            },
            Event(D::NamespaceDone {
                request_id: id,
                namespace: b.clone()
            }),
            Event(D::NamespaceDone {
                request_id: id,
                namespace: a
            }),
            MoqtSessionEvent::RequestUpdated {
                request_id: id,
                update_id: second,
                largest_object: None
            },
            Event(D::NamespaceReceived {
                request_id: id,
                namespace: b,
                parameters: vec![]
            }),
        ]
    );
}

#[test]
fn out_of_order_notifications_and_mismatched_streams_are_session_errors() {
    for (tracks, raw) in [
        (false, SAME.to_vec()),
        (true, SKIPPED.to_vec()),
        (true, [OK, SAME].concat()),
        (false, [OK, SKIPPED].concat()),
        (false, [OK, DONE].concat()),
        (false, [OK, SAME, DONE, DONE].concat()),
        (true, [OK, OK].concat()),
    ] {
        let (mut client, mut server) = pair();
        let id = if tracks {
            client.send_subscribe_tracks(ns(b"x"), vec![])
        } else {
            client.send_subscribe_namespace(ns(b"x"), vec![])
        }
        .unwrap();
        let sid = open(&mut client, &mut server, id);
        client.handle_bi_stream_data(sid, &raw, false);
        assert_closed(&mut client, SessionErrorCode::UnexpectedMessage);
    }
}

#[test]
fn complete_names_must_satisfy_both_byte_and_tuple_limits() {
    for (prefix, tracks, suffix, expected) in [
        (
            TrackNamespace(vec![Bytes::from_static(b"x"); TrackNamespace::MAX_TUPLES]),
            false,
            &[8, 4, 1, 1, 1, 0][..],
            SessionErrorCode::InvalidTrackNamespace,
        ),
        (
            TrackNamespace(vec![Bytes::from(vec![
                0u8;
                TrackNamespace::MAX_NAME_BYTES
                    as usize
            ])]),
            false,
            &[8, 4, 1, 1, 1, 0],
            SessionErrorCode::FieldLengthExceeded,
        ),
        (
            TrackNamespace(vec![Bytes::from(vec![
                0u8;
                TrackNamespace::MAX_NAME_BYTES
                    as usize
            ])]),
            true,
            SKIPPED,
            SessionErrorCode::FieldLengthExceeded,
        ),
    ] {
        let (mut client, mut server) = pair();
        let id = if tracks {
            client.send_subscribe_tracks(prefix, vec![])
        } else {
            client.send_subscribe_namespace(prefix, vec![])
        }
        .unwrap();
        let sid = established(&mut client, &mut server, id);
        client.handle_bi_stream_data(sid, suffix, false);
        assert_closed(&mut client, expected);
    }
}

#[test]
fn skipped_child_cannot_reappear_when_stream_credit_returns() {
    let (mut client, mut server) = pair();
    let parent = client
        .send_subscribe_tracks(track().namespace, vec![])
        .unwrap();
    let sid = established(&mut client, &mut server, parent);
    let skipped = FullTrackName::new(track().namespace, "t");
    let (id, _) = server
        .send_publish(
            skipped.clone(),
            vec![MessageParameter::SubscribeTracksId(parent)],
            vec![],
        )
        .unwrap();
    assert!(server.skip_blocked_publish(id));
    assert!(!server.skip_blocked_publish(id));
    assert!(!server.awaiting_request_stream(id));
    assert_eq!(
        server.drain_events(),
        [MoqtSessionEvent::RequestCancelled { request_id: id }]
    );
    assert_eq!(transfer(&mut server, &mut client, sid), SKIPPED);
    assert_eq!(
        client.drain_events(),
        [Event(D::PublishSkipped {
            request_id: parent,
            track: skipped
        })]
    );
    assert!(server.peer_request_active(parent));
    let (direct, _) = server.send_publish(track(), vec![], vec![]).unwrap();
    assert!(!server.skip_blocked_publish(direct));
    assert!(server.awaiting_request_stream(direct));
}

#[test]
fn derived_publish_can_beat_discovery_ok_and_survive_parent_cancellation() {
    let (mut client, mut server) = pair();
    let parent = client
        .send_subscribe_tracks(track().namespace, vec![])
        .unwrap();
    let sid = deliver_request(&mut client, &mut server, parent, false);
    assert!(matches!(server.drain_events().as_slice(), [
        Event(D::SubscribeTracksRequested {stream_id,request})
    ] if *stream_id == sid && request.request_id == parent));
    let parameters = || vec![MessageParameter::SubscribeTracksId(parent)];
    assert!(server.send_publish(track(), parameters(), vec![]).is_err());
    assert!(server.accept_discovery(parent));
    let skipped = FullTrackName::new(track().namespace, "t");
    assert!(server.send_publish_skipped(parent, &skipped));
    assert!(!server.send_namespace(parent, &track().namespace, vec![]));
    assert!(
        server
            .send_publish(FullTrackName::new(ns(b"wrong"), "t"), parameters(), vec![])
            .is_err()
    );
    let (child, alias) = server.send_publish(track(), parameters(), vec![]).unwrap();
    assert_eq!((child, alias), (RequestId(1), TrackAlias(1)));
    let mut actions = server.drain_actions();
    let MoqtTransportAction::OpenBiRequestStream {
        request_id,
        initial_bytes,
    } = actions.pop().unwrap()
    else {
        panic!()
    };
    assert_eq!(request_id, child);
    let child_sid = StreamId::new(Side::Server, Dir::Bi, 0);
    server.register_opened_bi_stream(child, child_sid);
    client.handle_bi_stream_data(child_sid, &initial_bytes, false);
    assert!(matches!(client.drain_events().as_slice(), [
        MoqtSessionEvent::PublishRequested { request,.. }
    ] if request.request_id == child && request.parameters == parameters()));
    client.accept_publish(child, track(), alias);
    assert_eq!(transfer(&mut client, &mut server, child_sid), OK);
    assert!(matches!(server.drain_events().as_slice(),[
        MoqtSessionEvent::PublishAccepted { request_id,.. }
    ] if *request_id==child));
    assert_eq!(actions.len(), 2);
    for (action, expected) in actions.into_iter().zip([OK, SKIPPED]) {
        let MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: false,
        } = action
        else {
            panic!()
        };
        assert_eq!(stream_id, sid);
        assert_eq!(bytes.as_ref(), expected);
        client.handle_bi_stream_data(sid, &bytes, false);
    }
    assert_eq!(
        client.drain_events(),
        [
            Event(D::DiscoveryAccepted { request_id: parent }),
            Event(D::PublishSkipped {
                request_id: parent,
                track: skipped
            }),
        ]
    );
    client.cancel_request(parent);
    server.handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
    assert!(!server.peer_request_active(parent));
    assert_eq!(
        client.drain_events(),
        [Event(D::DiscoveryFinished { request_id: parent })]
    );
    assert!(client.peer_request_active(child));
    assert!(server.local.contains(child));
    assert!(!server.send_publish_skipped(parent, &track()));
    assert!(server.send_publish(track(), parameters(), vec![]).is_err());
}

#[test]
fn derived_publish_with_retired_parent_still_requires_independent_admission() {
    let (mut client, mut server) = pair();
    let parent = client.send_subscribe_tracks(ns(b"p"), vec![]).unwrap();
    let sid = established(&mut client, &mut server, parent);
    client.cancel_request(parent);
    client.poll();
    // A stream already opened by the peer can arrive after cancellation.
    // No cached grant is implied, so the application may reject it normally.
    let child = StreamId::new(Side::Server, Dir::Bi, 0);
    client.handle_bi_stream_data(
        child,
        &[0x1d, 10, 1, 1, 1, b'p', 1, b't', 1, 1, 0x36, 0],
        false,
    );
    assert!(matches!(client.drain_events().as_slice(),[
        MoqtSessionEvent::PublishRequested { request, .. }
    ] if request.request_id == RequestId(1)));
    client.reject_request(RequestId(1), RequestErrorCode::Unauthorized, "");
    assert_eq!(transfer(&mut client, &mut server, child), [5, 3, 1, 0, 0]);
    assert!(!client.peer_request_active(RequestId(1)));
    assert_ne!(sid, child);
}

#[test]
fn unmatched_publish_parent_never_grants_or_reuses_request_state() {
    for (tracks, parent, namespace) in [
        (true, 1, b'p'),  // peer parity
        (true, 2, b'p'),  // unsent
        (true, 0, b'q'),  // different prefix
        (false, 0, b'p'), // SUBSCRIBE_NAMESPACE cannot spawn PUBLISH
    ] {
        let (mut client, mut server) = pair();
        let id = if tracks {
            client.send_subscribe_tracks(ns(b"p"), vec![])
        } else {
            client.send_subscribe_namespace(ns(b"p"), vec![])
        }
        .unwrap();
        established(&mut client, &mut server, id);
        let child = StreamId::new(Side::Server, Dir::Bi, 0);
        client.handle_bi_stream_data(
            child,
            &[0x1d, 10, 1, 1, 1, namespace, 1, b't', 1, 1, 0x36, parent],
            false,
        );
        let poll = client.poll();
        assert!(poll.events.is_empty(), "{poll:?}");
        assert!(
            matches!(poll.actions.as_slice(),[
                MoqtTransportAction::WriteStream {stream_id,bytes,fin:true}
            ] if *stream_id==child && matches!(
                RequestStreamMessage::decode_exact(bytes.clone()).unwrap(),
                RequestStreamMessage::RequestError(e) if e.error_code==RequestErrorCode::Uninterested
            )),
            "{poll:?}"
        );
        assert!(!client.is_closed() && client.local.contains(id));
    }
}

#[test]
fn prefix_update_alias_scope_follows_wire_order_before_authorization() {
    let mut server = start_server(MoqtEngineConfig {
        max_auth_token_cache_size: 256,
        ..Default::default()
    });
    let mut client = start_client();
    let response = open_control(&mut server, Side::Server);
    let request = open_control(&mut client, Side::Client);
    client.handle_uni_stream_data(control_stream(Side::Server), &response, false);
    server.handle_uni_stream_data(control_stream(Side::Client), &request, false);
    client.poll();
    server.poll();
    let id = client.send_subscribe_namespace(ns(b"old"), vec![]).unwrap();
    let sid = deliver_request(&mut client, &mut server, id, false);
    let alias = MessageParameter::AuthorizationToken(AuthToken::UseAlias { alias: 1 });
    let register = MessageParameter::AuthorizationToken(AuthToken::Register {
        alias: 1,
        token_type: 9,
        token_value: Bytes::from_static(b"PRIVATE"),
    });
    // REGISTER targets the new prefix. The pipelined USE_ALIAS inherits it,
    // while a third update attempting to move that alias back must fail.
    for (next_id, parameters) in [
        (
            2,
            vec![register, MessageParameter::TrackNamespacePrefix(ns(b"new"))],
        ),
        (4, vec![alias.clone()]),
        (
            6,
            vec![alias, MessageParameter::TrackNamespacePrefix(ns(b"old"))],
        ),
    ] {
        let update = RequestStreamMessage::RequestUpdate(RequestUpdateMessage {
            request_id: RequestId(next_id),
            parameters,
        });
        server.handle_bi_stream_data(sid, &update.encode_to_bytes().unwrap(), false);
    }
    assert!(matches!(
        server.drain_events().as_slice(),
        [Event(D::SubscribeNamespaceRequested { .. })]
    ));
    assert!(server.accept_discovery(id));
    let events = server.drain_events();
    assert!(!format!("{events:?}").contains("PRIVATE"));
    assert!(
        matches!(events.as_slice(),[Event(D::DiscoveryUpdated{update,..})] if update.request_id==RequestId(2))
    );
    assert!(server.accept_discovery_update(id, RequestId(2)));
    assert!(
        matches!(server.drain_events().as_slice(),[Event(D::DiscoveryUpdated{update,..})]
        if update.request_id==RequestId(4) && matches!(update.parameters.as_slice(),[
            MessageParameter::AuthorizationToken(AuthToken::UseValue{token_type:9,token_value})
        ] if token_value.as_ref()==b"PRIVATE"))
    );
    assert!(server.accept_discovery_update(id, RequestId(4)));
    assert_eq!(
        server.drain_events(),
        [MoqtSessionEvent::RequestCancelled { request_id: id }]
    );
    let actions = server.drain_actions();
    assert_eq!(actions.len(), 4);
    assert!(
        matches!(&actions[3],MoqtTransportAction::WriteStream{stream_id,bytes,fin:true}
        if *stream_id==sid && bytes.as_ref()==[5,3,1,0,0])
    );
    assert!(!server.peer_request_active(id));
    assert!(!server.is_closed());
}

#[test]
fn failed_discovery_update_releases_the_set_and_preserves_retry_interval() {
    for split in 0..=5 {
        let (mut client, mut server) = pair();
        let id = client.send_subscribe_namespace(ns(b"a"), vec![]).unwrap();
        let sid = established(&mut client, &mut server, id);
        client.handle_bi_stream_data(sid, SAME, false);
        client.poll();
        assert!(client.send_request_update(id, vec![]).unwrap().is_some());
        client.drain_actions();
        let error = [5, 3, 1, 26, 0];
        client.handle_bi_stream_data(sid, &error[..split], false);
        client.handle_bi_stream_data(sid, &error[split..], true);
        assert_eq!(
            client.drain_events(),
            [
                Event(D::NamespaceDone {
                    request_id: id,
                    namespace: ns(b"a")
                }),
                Event(D::DiscoveryFinished { request_id: id }),
                MoqtSessionEvent::RequestRejected {
                    request_id: id,
                    error_code: RequestErrorCode::Unauthorized,
                    reason_bytes: 0,
                    retry_after: Some(Duration::from_millis(25))
                }
            ]
        );
        assert!(matches!(client.drain_actions().as_slice(),[
            MoqtTransportAction::WriteStream{stream_id,bytes,fin:true}
        ] if *stream_id==sid && bytes.is_empty()));
        assert!(!client.is_closed());
    }
}

#[test]
fn server_initiated_discovery_supports_zero_prefix_and_the_original_id_after_update() {
    let (mut client, mut server) = pair();
    let id = server
        .send_subscribe_tracks(TrackNamespace(vec![]), vec![])
        .unwrap();
    assert_eq!(id, RequestId(1));
    let sid = StreamId::new(Side::Server, Dir::Bi, 0);
    let MoqtTransportAction::OpenBiRequestStream {
        request_id,
        initial_bytes,
    } = server.drain_actions().pop().unwrap()
    else {
        panic!()
    };
    assert_eq!(request_id, id);
    assert_eq!(initial_bytes.as_ref(), [0x51, 3, 1, 0, 0]);
    server.register_opened_bi_stream(id, sid);
    client.handle_bi_stream_data(sid, &initial_bytes, false);
    assert!(matches!(client.drain_events().as_slice(),[
        Event(D::SubscribeTracksRequested {request,..})
    ] if request.request_id==id && request.namespace_prefix.0.is_empty()));
    assert!(client.accept_discovery(id));
    assert_eq!(transfer(&mut client, &mut server, sid), OK);
    server.drain_events();
    let next = server
        .send_request_update(
            id,
            vec![
                MessageParameter::Paused(true),
                MessageParameter::TrackNamespacePrefix(ns(b"p")),
            ],
        )
        .unwrap()
        .unwrap();
    assert_eq!(next, RequestId(3));
    transfer(&mut server, &mut client, sid);
    assert!(matches!(client.drain_events().as_slice(),[
        Event(D::DiscoveryUpdated { request_id,update })
    ] if *request_id==id && update.request_id==next));
    assert!(client.accept_discovery_update(id, next));
    let name = FullTrackName::new(ns(b"p"), b"t");
    assert!(!client.send_publish_skipped(id, &track()));
    assert!(client.send_publish_skipped(id, &name));
    assert_eq!(
        transfer(&mut client, &mut server, sid),
        [OK, SKIPPED].concat()
    );
    assert_eq!(
        server.drain_events(),
        [
            MoqtSessionEvent::RequestUpdated {
                request_id: id,
                update_id: next,
                largest_object: None
            },
            Event(D::PublishSkipped {
                request_id: id,
                track: name
            }),
        ]
    );
    let name = FullTrackName::new(ns(b"p"), b"another");
    assert!(
        client
            .send_publish(
                name.clone(),
                vec![MessageParameter::SubscribeTracksId(next)],
                vec![]
            )
            .is_err()
    );
    assert!(
        client
            .send_publish(name, vec![MessageParameter::SubscribeTracksId(id)], vec![])
            .is_ok()
    );
}

#[test]
fn discovery_updates_cannot_bypass_filter_negotiation_or_access_session_resources() {
    for (raw, code) in [
        (
            &[2, 7, 2, 1, 0x29, 3, 0, 2, 0][..],
            RequestErrorCode::InvalidFilter,
        ),
        (
            &b"\x02\x0d\x02\x01\x34\x01\x08.session"[..],
            RequestErrorCode::DoesNotExist,
        ),
        (
            &b"\x02\x06\x02\x01\x34\x01\x01."[..],
            RequestErrorCode::DoesNotExist,
        ),
    ] {
        let (mut client, mut server) = pair();
        let id = client.send_subscribe_tracks(ns(b"p"), vec![]).unwrap();
        let sid = established(&mut client, &mut server, id);
        server.handle_bi_stream_data(sid, raw, false);
        let poll = server.poll();
        assert_eq!(
            poll.events,
            [MoqtSessionEvent::RequestCancelled { request_id: id }]
        );
        assert!(
            matches!(poll.actions.as_slice(),[
            MoqtTransportAction::WriteStream {stream_id,bytes,fin:true}
        ] if *stream_id==sid && bytes.as_ref()==[5,3,code.to_code() as u8,0,0]),
            "{poll:?}"
        );
        assert!(!server.is_closed());
    }
    let (mut client, mut server) = pair();
    let id = client.send_subscribe_namespace(ns(b"p"), vec![]).unwrap();
    let sid = established(&mut client, &mut server, id);
    assert!(
        client
            .send_request_update(id, vec![MessageParameter::Paused(true)])
            .is_err()
    );
    assert!(client.drain_actions().is_empty());
    server.handle_bi_stream_data(sid, &[2, 4, 2, 1, 0x11, 1], false);
    assert_closed(&mut server, SessionErrorCode::InvalidParameter);
}

#[test]
fn an_update_waits_for_credit_and_early_fin_fails_only_its_request() {
    let mut client = start_client();
    open_control(&mut client, Side::Client);
    client.handle_uni_stream_data(control_stream(Side::Server), &[0xaf, 0, 2, 8, 1], false);
    client.poll();
    let (_, mut server) = pair();
    let id = client.send_subscribe_namespace(ns(b"p"), vec![]).unwrap();
    let sid = open(&mut client, &mut server, id);
    assert!(client.send_request_update(id, vec![]).unwrap().is_none());
    client.handle_bi_stream_data(sid, OK, false);
    assert_eq!(
        client.send_request_update(id, vec![]).unwrap(),
        Some(RequestId(2))
    );
    assert!(client.send_request_update(id, vec![]).unwrap().is_none());
    client.handle_bi_stream_data(sid, OK, false);
    assert_eq!(
        client.send_request_update(id, vec![]).unwrap(),
        Some(RequestId(4))
    );
    client.poll();
    client.handle_bi_stream_data(sid, &[], true);
    assert!(!client.is_closed());
    assert!(matches!(client.drain_events().as_slice(),[
        Event(D::DiscoveryFinished {request_id}),
        MoqtSessionEvent::RequestRejected{request_id:rejected,..}
    ] if *request_id==id && *rejected==id));
    assert!(client.send_request_update(id, vec![]).unwrap().is_none());
}

#[test]
fn cancellation_and_reset_drop_only_the_matching_discovery() {
    let (mut client, mut server) = pair();
    let cancelled = client.send_subscribe_namespace(ns(b"p"), vec![]).unwrap();
    client.cancel_request(cancelled);
    assert!(client.drain_actions().is_empty() && !client.discovery.is_local(cancelled));
    let mut pairs = vec![];
    for _ in 0..2 {
        let id = client.send_subscribe_namespace(ns(b"p"), vec![]).unwrap();
        let sid = established(&mut client, &mut server, id);
        assert!(server.send_namespace(id, &ns(b"p"), vec![]));
        assert_eq!(transfer(&mut server, &mut client, sid), SAME);
        client.drain_events();
        pairs.push((id, sid));
    }
    let (first, sid) = pairs[0];
    client.handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
    let events = client.drain_events();
    assert!(matches!(events.as_slice(),[
        Event(D::NamespaceDone {request_id,..}), Event(D::DiscoveryFinished{..}),
        MoqtSessionEvent::RequestRejected{..}
    ] if *request_id==first));
    let (other, sid) = pairs[1];
    assert!(server.send_namespace_done(other, &ns(b"p")));
    assert_eq!(transfer(&mut server, &mut client, sid), DONE);
    assert_eq!(
        client.drain_events(),
        [Event(D::NamespaceDone {
            request_id: other,
            namespace: ns(b"p")
        })]
    );
    assert!(!client.is_closed());
}

#[test]
fn pending_prefix_can_match_a_child_but_the_update_id_cannot_be_its_parent() {
    for (parent, accepted) in [(0, true), (2, false)] {
        let (mut client, mut server) = pair();
        let id = client.send_subscribe_tracks(ns(b"old"), vec![]).unwrap();
        established(&mut client, &mut server, id);
        let update = client
            .send_request_update(id, vec![MessageParameter::TrackNamespacePrefix(ns(b"p"))])
            .unwrap()
            .unwrap();
        assert_eq!(update, RequestId(2));
        client.drain_actions();
        let sid = StreamId::new(Side::Server, Dir::Bi, 0);
        client.handle_bi_stream_data(
            sid,
            &[0x1d, 10, 1, 1, 1, b'p', 1, b't', 1, 1, 0x36, parent],
            false,
        );
        assert_eq!(client.peer_request_active(RequestId(1)), accepted);
        assert_eq!(client.drain_events().len(), usize::from(accepted));
        assert!(!client.is_closed());
    }
}

#[test]
fn namespace_budget_is_shared_but_refresh_and_withdrawal_still_work_at_capacity() {
    let (mut client, mut server) = pair();
    let id = client
        .send_subscribe_namespace(TrackNamespace(vec![]), vec![])
        .unwrap();
    let sid = established(&mut client, &mut server, id);
    let namespace = |n: usize| TrackNamespace(vec![Bytes::copy_from_slice(&n.to_be_bytes())]);
    for i in 0..MAX_PENDING_STREAMS {
        assert!(server.send_namespace(id, &namespace(i), vec![]));
    }
    assert!(!server.send_namespace(id, &namespace(MAX_PENDING_STREAMS), vec![]));
    assert!(server.send_namespace(id, &namespace(0), vec![]));
    assert!(server.send_namespace_done(id, &namespace(0)));
    assert!(server.send_namespace(id, &namespace(MAX_PENDING_STREAMS), vec![]));
    for action in server.drain_actions() {
        let MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: false,
        } = action
        else {
            panic!()
        };
        assert_eq!(sid, stream_id);
        client.handle_bi_stream_data(sid, &bytes, false);
    }
    assert_eq!(client.drain_events().len(), MAX_PENDING_STREAMS + 3);
    // An extra entry from a remote peer exhausts this request. A different
    // stream can make progress after the old set has been released.
    client.handle_bi_stream_data(sid, SAME, false);
    let events = client.drain_events();
    assert_eq!(events.len(), MAX_PENDING_STREAMS + 2);
    assert!(
        matches!(events.last(),Some(MoqtSessionEvent::RequestRejected{request_id,error_code:RequestErrorCode::ExcessiveLoad,..}) if *request_id==id)
    );
    assert!(!client.is_closed());
    assert!(client.send_subscribe_tracks(ns(b"p"), vec![]).is_ok());
}
