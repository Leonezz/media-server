use super::*;
use moq_formats::transport::kvp::RawKeyValuePair;

#[test]
fn failed_request_encoding_preserves_request_numbers_and_the_active_stream() {
    use yams_diagnostics::{DiagnosticReport, find_source};

    let (mut client, mut server) = pair();
    let id = client.local.next;
    let oversized = || {
        vec![MessageParameter::AuthorizationToken(AuthToken::UseValue {
            token_type: 0,
            token_value: Bytes::from("PRIVATE_CREDENTIAL".repeat(4096)),
        })]
    };
    let error = client
        .send_fetch(
            track(),
            LocationFilter::None,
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
    let sid = open(&mut client, &mut server, id);
    client.handle_bi_stream_data(sid, &[4, 2, 1, 0], false);
    assert!(matches!(
        client.poll().events.as_slice(),
        [MoqtSessionEvent::ServerSubscribeAccepted { .. }]
    ));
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
    let next = id.next_id().unwrap();
    assert_eq!(client.local.next, next);
    assert_eq!(
        client
            .send_request_update(id, vec![MessageParameter::Paused(true)])
            .unwrap(),
        Some(next)
    );
    assert_eq!(client.local.next, next.next_id().unwrap());
}

#[test]
fn requester_fin_is_a_half_close_and_does_not_cancel_a_namespace_or_fetch() {
    let (mut client, mut server) = pair();
    let id = client
        .send_publish_namespace(track().namespace, vec![])
        .unwrap();
    let sid = deliver_request(&mut client, &mut server, id, true);
    assert!(matches!(server.poll().events.as_slice(), [
        MoqtSessionEvent::PublishNamespaceRequested { request, .. }
    ] if request.request_id == id));
    assert!(server.peer_request_active(id));
    server.accept_publish_namespace(id);
    let poll = server.poll();
    assert!(matches!(poll.actions.as_slice(), [
        MoqtTransportAction::WriteStream { stream_id, bytes, .. }
    ] if *stream_id == sid && bytes.as_ref() == [7, 1, 0]));

    let fetch = client
        .send_fetch(
            track(),
            LocationFilter::None,
            Default::default(),
            GroupOrder::Ascending,
            vec![],
        )
        .unwrap();
    let sid = deliver_request(&mut client, &mut server, fetch, false);
    server.handle_bi_stream_data(sid, &[], true);
    assert!(matches!(server.poll().events.as_slice(), [
        MoqtSessionEvent::FetchRequested { request, .. }
    ] if request.request_id == fetch));
    assert!(server.peer_request_active(fetch));
}

#[test]
fn reset_before_event_delivery_preserves_other_subscriptions() {
    let (mut client, mut server) = pair();
    let id = client
        .send_subscribe(
            track(),
            Default::default(),
            Some(GroupOrder::Ascending),
            LocationFilter::NextObject,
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
    server.handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
    assert!(matches!(server.drain_events().as_slice(), [
        MoqtSessionEvent::SubscribeRequested { request, .. },
        MoqtSessionEvent::RequestCancelled { request_id }
    ] if request.request_id == live && *request_id == id));
}

#[test]
fn response_fin_without_acceptance_fails_every_local_request_kind() {
    for kind in [
        "SUBSCRIBE",
        "FETCH",
        "PUBLISH",
        "TRACK_STATUS",
        "PUBLISH_NAMESPACE",
    ] {
        let (mut client, mut server) = pair();
        let id = match kind {
            "SUBSCRIBE" => client.send_server_subscribe(track(), Default::default()),
            "FETCH" => client.send_fetch(
                track(),
                LocationFilter::None,
                Default::default(),
                GroupOrder::Ascending,
                vec![],
            ),
            "PUBLISH" => client.send_publish(track(), vec![], vec![]).map(|p| p.0),
            "TRACK_STATUS" => client.send_track_status(track(), vec![]),
            _ => client.send_publish_namespace(track().namespace, vec![]),
        }
        .unwrap();
        let stream = open(&mut client, &mut server, id);
        client.handle_bi_stream_data(stream, &[], true);
        let poll = client.poll();
        assert!(!client.is_closed(), "{kind}: {poll:?}");
        assert!(
            matches!(poll.events.as_slice(), [
            MoqtSessionEvent::RequestRejected { request_id, .. }
        ] if *request_id == id),
            "{kind}: {poll:?}"
        );
        assert!(client.send_request_update(id, vec![]).unwrap().is_none());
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
        server.reject_request(id, RequestErrorCode::DoesNotExist, "missing");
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
        assert!(client.send_request_update(id, vec![]).unwrap().is_none());
        if split_fin {
            client.handle_bi_stream_data(sid, &[], true);
        }
        client.cancel_request(id);
        let poll = client.poll();
        assert!(poll.actions.is_empty() && poll.events.is_empty());
    }
}

#[test]
fn cancel_before_stream_credit_drops_pending_opens_and_traces() {
    let (mut client, _) = pair();
    let id = client
        .send_publish_namespace(track().namespace, vec![])
        .unwrap();
    client.cancel_request(id);
    assert!(client.poll().actions.is_empty());
    let (id, _) = client.send_publish(track(), vec![], vec![]).unwrap();
    let _queued_by_driver = client.poll();
    client.cancel_request(id);
    client.register_opened_bi_stream(id, StreamId::new(Side::Client, Dir::Bi, 1));
    assert!(client.send_request_update(id, vec![]).unwrap().is_none());
    assert!(client.drain_wire_traces().is_empty());
}

#[test]
fn pending_publishes_and_accepted_subscriptions_share_the_alias_allocator() {
    let (mut client, mut server) = pair();
    server.cfg.max_pending_video_groups = std::num::NonZeroUsize::MIN;
    let (publish, first) = server.send_publish(track(), vec![], vec![]).unwrap();
    let (another, second) = server.send_publish(track(), vec![], vec![]).unwrap();
    assert_ne!(first, second);
    let mut allocated = std::collections::HashSet::from([first, second]);
    for _ in 0..2 {
        let id = client
            .send_server_subscribe(track(), Default::default())
            .unwrap();
        deliver_request(&mut client, &mut server, id, false);
        let alias = server.accept_subscribe(id, &track(), None, vec![]).unwrap();
        assert!(allocated.insert(alias));
    }
    assert!(server.awaiting_request_stream(publish));
    assert!(server.awaiting_request_stream(another));
}

#[test]
fn established_publish_reports_one_cancellation_for_reset_and_stop_in_either_order() {
    for reset_first in [false, true] {
        let (mut publisher, mut subscriber) = pair();
        let (id, alias) = publisher.send_publish(track(), vec![], vec![]).unwrap();
        let sid = open(&mut publisher, &mut subscriber, id);
        subscriber.accept_publish(id, track(), alias);
        publisher.handle_bi_stream_data(sid, &[7, 1, 0], false);
        assert!(matches!(
            publisher.poll().events.as_slice(),
            [MoqtSessionEvent::PublishAccepted { .. }]
        ));
        for reset in [reset_first, !reset_first] {
            if reset {
                publisher.handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
            } else {
                publisher.notify_stream_stopped(sid);
            }
        }
        assert_eq!(
            publisher.drain_events(),
            [MoqtSessionEvent::RequestCancelled { request_id: id }]
        );
        assert!(!publisher.subscriptions.contains_key(&id));
        assert!(!publisher.is_closed());
    }
}

#[test]
fn cancelling_publish_closes_once_and_ignores_late_acceptance() {
    let (mut client, mut server) = pair();
    let (id, alias) = client.send_publish(track(), vec![], vec![]).unwrap();
    let sid = open(&mut client, &mut server, id);
    server.accept_publish(id, track(), alias);
    let MoqtTransportAction::WriteStream { bytes: reply, .. } =
        server.poll().actions.pop().unwrap()
    else {
        panic!("missing REQUEST_OK")
    };

    client.cancel_request(id);
    client.cancel_request(id);
    let poll = client.poll();
    assert_eq!(poll.actions.len(), 2);
    assert!(poll.actions.contains(&MoqtTransportAction::ResetStream {
        stream_id: sid,
        code: StreamResetErrorCode::Cancelled,
    }));
    assert!(poll.actions.contains(&MoqtTransportAction::StopSending {
        stream_id: sid,
        code: StreamResetErrorCode::Cancelled,
    }));
    server.handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
    assert!(matches!(server.poll().events.as_slice(), [
        MoqtSessionEvent::RequestCancelled { request_id }
    ] if *request_id == id));
    // A delayed callback cannot turn this retired request into a duplicate alias error.
    server.accept_publish(id, track(), alias);
    assert!(server.poll().actions.is_empty());
    client.handle_bi_stream_data(sid, &reply, true);
    let late = client.poll();
    assert!(late.actions.is_empty() && late.events.is_empty());
    assert_eq!(client.egress_owner(alias), None);
    let (_, fresh) = client.send_publish(track(), vec![], vec![]).unwrap();
    assert_ne!(alias, fresh);
    assert!(client.send_request_update(id, vec![]).unwrap().is_none());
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
    let uni = data_stream(Side::Client, 0);
    server.handle_uni_stream_data(uni, &[0x10], false);
    assert!(server.inbound_uni.contains_key(&uni));
    server.handle_stream_reset(uni, StreamResetErrorCode::Cancelled);
    assert!(!server.inbound_uni.contains_key(&uni));
    assert!(server.poll().events.is_empty());
}

#[test]
fn malformed_request_keeps_a_typed_wire_cause_only_on_the_local_side() {
    let (_, mut server) = pair();
    let request = StreamId::new(Side::Client, Dir::Bi, 1);
    server.handle_bi_stream_data(request, &[0x16, 0], false);
    let poll = server.poll();
    let error = poll.failure.unwrap();
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "wire.unexpected_eof");
    assert!(report.to_string().contains("field=fetch.request_id"));
    assert!(yams_diagnostics::find_source::<wire_codec::WireCodecError>(&error).is_some());
    assert!(
        matches!(poll.actions.as_slice(), [MoqtTransportAction::CloseSession {
        code: SessionErrorCode::MalformedMessage, reason
    }] if reason == "malformed MOQT message")
    );
    assert!(server.poll().failure.is_none());
}

#[test]
fn independent_request_streams_correlate_ok_and_error_without_response_ids() {
    let (mut client, mut server) = pair();
    let first = client
        .send_publish_namespace(track().namespace, vec![])
        .unwrap();
    let stream_a = open(&mut client, &mut server, first);
    let (second, _) = client.send_publish(track(), vec![], vec![]).unwrap();
    let stream_b = open(&mut client, &mut server, second);
    assert_eq!((first, second), (RequestId(0), RequestId(2)));
    client.handle_bi_stream_data(stream_b, &[7, 1, 0], false);
    client.handle_bi_stream_data(stream_a, &[5, 3, 0x03, 0, 0], true);
    assert!(matches!(client.poll().events.as_slice(), [
        MoqtSessionEvent::PublishAccepted { request_id: b, .. },
        MoqtSessionEvent::RequestRejected { request_id: a, error_code: RequestErrorCode::NotSupported, .. },
    ] if *a == first && *b == second));
}

#[test]
fn request_ids_are_unique_across_streams_and_updates_even_after_cancellation() {
    let first = StreamId::new(Side::Client, Dir::Bi, 0);
    let second = StreamId::new(Side::Client, Dir::Bi, 1);
    for (id, response) in [
        // A client may only send even Request IDs.
        (1, &[6, 3, 1, 0, 0][..]),
        (0, &[6, 3, 0, 0, 0][..]),
    ] {
        let (_, mut server) = pair();
        server.handle_bi_stream_data(first, &[6, 3, 0, 0, 0], false);
        server.poll();
        server.handle_stream_reset(first, StreamResetErrorCode::Cancelled);
        server.poll();
        server.handle_bi_stream_data(second, response, false);
        let poll = server.poll();
        assert!(
            matches!(
                poll.actions.as_slice(),
                [MoqtTransportAction::CloseSession {
                    code: SessionErrorCode::InvalidRequestId,
                    ..
                }]
            ),
            "id {id}: {poll:?}"
        );
    }
    let (_, mut server) = pair();
    server.handle_bi_stream_data(first, &[3, 5, 2, 0, 1, b't', 0], false);
    server.handle_bi_stream_data(second, &[6, 3, 0, 0, 0], false);
    assert_eq!(
        server.poll().events.len(),
        2,
        "cross-stream delivery may reorder IDs"
    );
    server.handle_bi_stream_data(first, &[2, 2, 0, 0], false);
    assert!(matches!(
        server.poll().actions.as_slice(),
        [MoqtTransportAction::CloseSession {
            code: SessionErrorCode::InvalidRequestId,
            ..
        }]
    ));
}

#[test]
fn in_flight_updates_have_fresh_ids_and_fifo_responses_on_the_original_stream() {
    let (mut client, mut server) = pair();
    let id = client
        .send_server_subscribe(track(), Default::default())
        .unwrap();
    let sid = open(&mut client, &mut server, id);
    let props = vec![RawKeyValuePair::even(TrackPropertySummary::DYNAMIC_GROUPS, 1).unwrap()];
    server
        .accept_subscribe(id, &track(), Some(Location::ZERO), props.clone())
        .unwrap();
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = server.poll().actions.pop().unwrap()
    else {
        panic!()
    };
    client.handle_bi_stream_data(sid, &bytes, fin);
    assert!(matches!(client.poll().events.as_slice(), [
        MoqtSessionEvent::ServerSubscribeAccepted {request_id,largest_object:Some(Location::ZERO),track_properties,..}
    ] if *request_id == id && track_properties == &props));

    // The omitted MAX_REQUEST_UPDATES defaults to no protocol limit.
    for (update, parameter) in [
        (RequestId(2), MessageParameter::NewGroupRequest(1)),
        (RequestId(4), MessageParameter::Paused(true)),
    ] {
        assert_eq!(
            client.send_request_update(id, vec![parameter]).unwrap(),
            Some(update)
        );
        let MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin,
        } = client.poll().actions.pop().unwrap()
        else {
            panic!()
        };
        assert_eq!(stream_id, sid);
        assert!(!fin);
        assert_eq!(bytes[0], 2);
        assert_eq!(bytes[2] as u64, update.0);
        server.handle_bi_stream_data(sid, &bytes, false);
    }
    let events = server.drain_events();
    assert!(
        matches!(events.as_slice(), [
        MoqtSessionEvent::SubscriptionUpdated {request_id,update: first},
    ] if *request_id == id && first.request_id == RequestId(2)),
        "{events:?}"
    );
    let largest = Location {
        group: GroupId(7),
        object: ObjectId(9),
    };
    // While the first authorization is outstanding, only the first update
    // can be applied. Accepting it exposes the next one, on this stream.
    assert!(server.drain_events().is_empty());
    server.accept_update(id, RequestId(2), Some(largest));
    let events = server.drain_events();
    assert!(
        matches!(events.as_slice(), [
        MoqtSessionEvent::SubscriptionUpdated {request_id,update: second},
    ] if *request_id == id && second.request_id == RequestId(4)),
        "{events:?}"
    );
    server.accept_update(id, RequestId(4), None);
    assert!(server.drain_events().is_empty());
    let poll = server.poll();
    assert_eq!(poll.actions.len(), 2);
    for action in poll.actions {
        let MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: false,
        } = action
        else {
            panic!()
        };
        assert_eq!(stream_id, sid);
        client.handle_bi_stream_data(sid, &bytes, false);
    }
    let events = client.drain_events();
    assert!(
        matches!(events.as_slice(), [
        MoqtSessionEvent::RequestUpdated {request_id: a, update_id: RequestId(2),largest_object:Some(location)},
        MoqtSessionEvent::RequestUpdated {request_id: b, update_id: RequestId(4),largest_object:None},
    ] if *a == id && *b == id && *location == largest),
        "{events:?}"
    );
    assert!(server.peer_request_active(id));
}

#[test]
fn unexpected_message_shape_is_distinct_from_a_malformed_message() {
    let (mut client, mut server) = pair();
    let id = client
        .send_server_subscribe(track(), Default::default())
        .unwrap();
    let sid = open(&mut client, &mut server, id);
    // This is a valid REQUEST_OK. SUBSCRIBE requires SUBSCRIBE_OK.
    client.handle_bi_stream_data(sid, &[7, 1, 0], false);
    assert!(matches!(
        client.poll().actions.as_slice(),
        [MoqtTransportAction::CloseSession {
            code: SessionErrorCode::UnexpectedMessage,
            ..
        }]
    ));
}

#[test]
fn invalid_filters_and_unsupported_tracks_are_rejected_before_admission() {
    for (raw, code) in [
        (
            &b"\x03\x0e\x00\x01\x08.session\x01t\x00"[..],
            RequestErrorCode::DoesNotExist,
        ),
        (
            &b"\x03\x07\x00\x01\x01.\x01t\x00"[..],
            RequestErrorCode::DoesNotExist,
        ),
        (
            &[3, 9, 0, 0, 1, b't', 1, 0x26, 2, 0, 0][..],
            RequestErrorCode::InvalidFilter,
        ),
        // FETCH cannot select a relative start or the Next Object.
        (
            &[0x16, 8, 0, 0, 1, b't', 1, 0x21, 1, 1][..],
            RequestErrorCode::InvalidRange,
        ),
        (
            &[0x16, 7, 0, 0, 1, b't', 1, 0x21, 5][..],
            RequestErrorCode::InvalidRange,
        ),
        // Unknown mandatory track property 0x4000 cannot be silently ignored.
        (
            &[0x1d, 10, 0, 0, 1, b't', 1, 0, 0xc0, 0x40, 0, 1][..],
            RequestErrorCode::UnsupportedExtension,
        ),
        // Duplicating DYNAMIC_GROUPS is a track-local failure.
        (
            &[0x1d, 10, 0, 0, 1, b't', 1, 0, 0x30, 1, 0, 1][..],
            RequestErrorCode::MalformedTrack,
        ),
    ] {
        let (_, mut server) = pair();
        let sid = StreamId::new(Side::Client, Dir::Bi, 0);
        server.handle_bi_stream_data(sid, raw, false);
        let poll = server.poll();
        assert!(poll.events.is_empty(), "{poll:?}");
        let [
            MoqtTransportAction::WriteStream {
                stream_id,
                bytes,
                fin: true,
            },
        ] = poll.actions.as_slice()
        else {
            panic!("expected one REQUEST_ERROR: {poll:?}")
        };
        assert_eq!(*stream_id, sid);
        let RequestStreamMessage::RequestError(response) =
            RequestStreamMessage::decode_exact(bytes.clone()).unwrap()
        else {
            panic!()
        };
        assert_eq!(response.error_code, code);
        assert!(!server.is_closed());
    }
}

#[test]
fn update_credit_is_counted_per_stream_and_restored_by_its_response() {
    let mut client = start_client();
    open_control(&mut client, Side::Client);
    // MAX_REQUEST_UPDATES = 1. Neither subscriptions nor their IDs share
    // a credit window, but the endpoint allocates all their IDs together.
    client.handle_uni_stream_data(control_stream(Side::Server), &[0xaf, 0, 2, 8, 1], false);
    assert!(matches!(
        client.poll().events.as_slice(),
        [MoqtSessionEvent::SetupCompleted { .. }]
    ));
    let mut subscribe = |index, alias| {
        let id = client
            .send_subscribe(
                track(),
                Default::default(),
                None,
                LocationFilter::NextObject,
                vec![],
            )
            .unwrap();
        let stream = StreamId::new(Side::Client, Dir::Bi, index);
        assert!(matches!(client.poll().actions.as_slice(), [
            MoqtTransportAction::OpenBiRequestStream {request_id, ..}
        ] if *request_id == id));
        client.register_opened_bi_stream(id, stream);
        client.handle_bi_stream_data(stream, &[4, 2, alias, 0], false);
        assert!(matches!(client.poll().events.as_slice(), [
            MoqtSessionEvent::ServerSubscribeAccepted {request_id, ..}
        ] if *request_id == id));
        (id, stream)
    };
    let (a, sa) = subscribe(0, 1);
    let (b, sb) = subscribe(1, 2);
    let pause = |client: &mut MoqtSessionEngine, id, value| {
        client
            .send_request_update(id, vec![MessageParameter::Paused(value)])
            .unwrap()
    };
    assert_eq!(pause(&mut client, a, true), Some(RequestId(4)));
    assert_eq!(pause(&mut client, a, false), None);
    assert_eq!(pause(&mut client, b, true), Some(RequestId(6)));
    assert!(matches!(client.poll().actions.as_slice(), [
        MoqtTransportAction::WriteStream {stream_id: first, fin:false,..},
        MoqtTransportAction::WriteStream {stream_id: second, fin:false,..}
    ] if *first==sa && *second==sb ));
    client.handle_bi_stream_data(sa, &[7, 1, 0], false);
    assert!(matches!(client.poll().events.as_slice(), [
        MoqtSessionEvent::RequestUpdated {request_id,update_id:RequestId(4),..}
    ] if *request_id==a));
    assert_eq!(pause(&mut client, b, false), None);
    assert_eq!(pause(&mut client, a, false), Some(RequestId(8)));
    assert!(matches!(client.poll().actions.as_slice(), [
        MoqtTransportAction::WriteStream {stream_id, fin:false,..}
    ] if *stream_id==sa ));
}

#[test]
fn track_status_receives_the_largest_location_and_properties_without_subscribing() {
    let (mut client, mut server) = pair();
    let id = client.send_track_status(track(), vec![]).unwrap();
    let sid = deliver_request(&mut client, &mut server, id, true);
    assert!(matches!(server.poll().events.as_slice(), [
        MoqtSessionEvent::TrackStatusRequested {stream_id,request}
    ] if *stream_id==sid && request.request_id==id && request.track==track()));
    server.accept_track_status(
        id,
        Some(Location {
            group: GroupId(3),
            object: ObjectId(4),
        }),
        vec![RawKeyValuePair::even(TrackPropertySummary::DYNAMIC_GROUPS, 1).unwrap()],
    );
    let actions = server.drain_actions();
    let [
        MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: true,
        },
    ] = actions.as_slice()
    else {
        panic!("{actions:?}")
    };
    assert_eq!(*stream_id, sid);
    assert_eq!(bytes.as_ref(), [7, 6, 1, 9, 3, 4, 0x30, 1]);
    assert!(!server.peer_request_active(id));
    server.accept_track_status(id, None, vec![]);
    assert!(server.drain_actions().is_empty());
    client.handle_bi_stream_data(sid, bytes, true);
    let poll = client.poll();
    let [
        MoqtSessionEvent::TrackStatusReceived {
            request_id,
            largest_object,
            track_properties,
        },
    ] = poll.events.as_slice()
    else {
        panic!("{poll:?}")
    };
    assert_eq!(*request_id, id);
    assert_eq!(
        *largest_object,
        Some(Location {
            group: GroupId(3),
            object: ObjectId(4)
        })
    );
    assert_eq!(track_properties, &[RawKeyValuePair::even(0x30, 1).unwrap()]);
    assert!(!client.has_unsettled_pull_streams());
    assert!(!client.awaiting_request_stream(id));
    assert!(client.inbound_alias_to_track.is_empty());
    assert!(client.send_request_update(id, vec![]).unwrap().is_none());
}

#[test]
fn publish_done_ends_the_subscription_before_the_responder_fin() {
    let (mut client, mut server) = pair();
    let id = client
        .send_subscribe(
            track(),
            Default::default(),
            None,
            LocationFilter::NextObject,
            vec![],
        )
        .unwrap();
    let sid = open(&mut client, &mut server, id);
    client.handle_bi_stream_data(sid, &[4, 2, 1, 0, 0x0b, 3, 2, 0, 0], false);
    assert!(matches!(client.poll().events.as_slice(), [
        MoqtSessionEvent::ServerSubscribeAccepted {request_id: first, ..},
        MoqtSessionEvent::PublishDone {
            request_id: second, status_code: PublishDoneCode::TrackEnded, stream_count: 0
        }
    ] if *first == id && *second == id));
    assert!(client.send_request_update(id, vec![]).unwrap().is_none());
    client.handle_bi_stream_data(sid, &[], true);
    assert!(client.poll().events.is_empty());
    assert!(!client.is_closed());
    assert!(!client.has_unsettled_pull_streams());
}

#[test]
fn a_client_must_not_redirect_a_server_to_another_session() {
    let (_, mut server) = pair();
    let id = server
        .send_server_subscribe(track(), Default::default())
        .unwrap();
    let stream = StreamId::new(Side::Server, Dir::Bi, 0);
    assert!(matches!(server.poll().actions.as_slice(), [
        MoqtTransportAction::OpenBiRequestStream {request_id, ..}
    ] if *request_id == id));
    server.register_opened_bi_stream(id, stream);
    // REQUEST_ERROR(REDIRECT), URI "moqt://h/", empty namespace, track "t".
    server.handle_bi_stream_data(
        stream,
        b"\x05\x12\x34\x00\x00\x01\x0d\x09moqt://h/\x00\x01t",
        true,
    );
    assert!(matches!(
        server.poll().actions.as_slice(),
        [MoqtTransportAction::CloseSession {
            code: SessionErrorCode::RoleViolation,
            ..
        }]
    ));
}

#[test]
fn a_malformed_publish_retires_existing_sources_only_for_that_track() {
    let (_, mut server) = pair();
    for (i, name) in [(0, b't'), (1, b'u')] {
        let stream = StreamId::new(Side::Client, Dir::Bi, i);
        let id = RequestId(2 * i);
        server.handle_bi_stream_data(
            stream,
            &[0x1d, 6, id.0 as u8, 0, 1, name, i as u8 + 1, 0],
            false,
        );
        assert_eq!(server.poll().events.len(), 1);
        let track = FullTrackName::new(TrackNamespace(vec![]), vec![name]);
        server.accept_publish(id, track, TrackAlias(i + 1));
        server.poll();
    }
    let stream = StreamId::new(Side::Client, Dir::Bi, 2);
    server.handle_bi_stream_data(
        stream,
        &[0x1d, 10, 4, 0, 1, b't', 3, 0, 0x30, 1, 0, 1],
        false,
    );
    let poll = server.poll();
    assert!(poll.actions.iter().any(|a| matches!(a, MoqtTransportAction::ResetStream { stream_id,code: StreamResetErrorCode::MalformedTrack } if stream_id.index() == 0)), "{poll:?}");
    server.handle_datagram(Bytes::from_static(&[0x0c, 1, 2, b'x']));
    server.handle_datagram(Bytes::from_static(&[0x0c, 2, 2, b'y']));
    assert!(matches!(
        server.drain_events().as_slice(),
        [MoqtSessionEvent::InboundObject {
            request_id: RequestId(2),
            ..
        }]
    ));
    assert!(!server.is_closed());
}
