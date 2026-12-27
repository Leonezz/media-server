//! The terminal message and the subgroup streams can arrive in any order.
use super::*;

fn subscribed() -> (
    MoqtSessionEngine,
    MoqtSessionEngine,
    RequestId,
    StreamId,
    TrackAlias,
) {
    subscribed_with(vec![])
}

fn subscribed_with(
    parameters: Vec<MessageParameter>,
) -> (
    MoqtSessionEngine,
    MoqtSessionEngine,
    RequestId,
    StreamId,
    TrackAlias,
) {
    let (mut client, mut server) = pair();
    let id = client
        .send_subscribe(
            track(),
            Default::default(),
            None,
            LocationFilter::NextObject,
            parameters,
        )
        .unwrap();
    let stream = open(&mut client, &mut server, id);
    let alias = server.accept_subscribe(id, &track(), None, vec![]).unwrap();
    let MoqtTransportAction::WriteStream {
        stream_id,
        bytes,
        fin: false,
    } = server.drain_actions().pop().unwrap()
    else {
        panic!("missing SUBSCRIBE_OK")
    };
    assert_eq!(stream_id, stream);
    client.handle_bi_stream_data(stream, &bytes, false);
    assert!(matches!(client.poll().events.as_slice(),[
        MoqtSessionEvent::ServerSubscribeAccepted { request_id, track_alias, ..}
    ] if *request_id==id && *track_alias==alias));
    (client, server, id, stream, alias)
}

#[test]
fn missing_stream_wait_is_independent_of_delivery_limits() {
    for params in [
        vec![],
        vec![MessageParameter::ObjectDeliveryTimeout(Duration::ZERO)],
        vec![MessageParameter::SubgroupDeliveryTimeout(Duration::ZERO)],
        vec![MessageParameter::ObjectDeliveryTimeout(
            Duration::from_millis(1),
        )],
        vec![MessageParameter::SubgroupDeliveryTimeout(
            Duration::from_secs(3600),
        )],
    ] {
        let (mut client, _, id, stream, alias) = subscribed_with(params);
        let now = client.now;
        client.handle_bi_stream_data(stream, &[0x0b, 3, 2, 1, 0], true);
        let poll = client.poll();
        assert!(poll.events.is_empty(), "{poll:?}");
        assert_eq!(poll.next_timeout, Some(now + Duration::from_secs(5)));
        client.handle_timeout(now + Duration::from_millis(20));
        client.handle_uni_stream_data(
            data_stream(Side::Server, 0),
            &encode_subgroup_wire(alias, 8),
            true,
        );
        assert!(matches!(client.poll().events.as_slice(), [
            MoqtSessionEvent::InboundObject { request_id: data, .. },
            MoqtSessionEvent::PublishDone { request_id: done, stream_count: 1, .. }
        ] if *data == id && *done == id));
        assert!(client.next_timeout().is_none());
    }
}

#[test]
fn response_fin_does_not_discard_a_late_counted_subgroup() {
    let (mut client, _, id, stream, alias) = subscribed();
    client.handle_bi_stream_data(stream, &[0x0b, 3, 2, 1, 0], true);
    assert!(client.poll().events.is_empty());
    assert!(client.next_timeout().is_some());
    let data = data_stream(Side::Server, 0);
    client.handle_uni_stream_data(data, &encode_subgroup_wire(alias, 8), false);
    assert!(matches!(client.poll().events.as_slice(), [
        MoqtSessionEvent::InboundObject { request_id, track_alias, payload, ..}
    ] if *request_id == id && *track_alias == alias && payload.len() == 8));
    client.handle_uni_stream_data(data, &[], true);
    assert!(matches!(client.poll().events.as_slice(), [
        MoqtSessionEvent::PublishDone { request_id, status_code: PublishDoneCode::TrackEnded, stream_count:1 }
    ] if *request_id == id));
    assert!(client.next_timeout().is_none());
    assert!(!client.has_unsettled_pull_streams());
    client.handle_uni_stream_data(
        data_stream(Side::Server, 1),
        &encode_subgroup_wire(alias, 10),
        true,
    );
    assert!(client.poll().events.is_empty());
}

#[test]
fn done_overtaking_an_update_discards_only_unacknowledged_fills() {
    for split_fin in [false, true] {
        let (mut client, _, id, stream, alias) = subscribed();
        let update = client
            .send_request_update(
                id,
                vec![MessageParameter::FillParameters(vec![
                    MessageParameter::LocationFilter(LocationFilter::RelativeStart { groups: 1 }),
                ])],
            )
            .unwrap()
            .unwrap();
        client.drain_actions();
        assert!(client.inbound_fetches.contains_key(&update));
        client.handle_bi_stream_data(stream, &[0x0b, 3, 2, 1, 0], !split_fin);
        if split_fin {
            client.handle_bi_stream_data(stream, &[], true);
        }
        let waiting = client.poll();
        assert!(waiting.events.is_empty(), "{waiting:?}");
        assert!(waiting.next_timeout.is_some());
        assert!(!client.has_outgoing_updates(id));
        assert!(!client.inbound_fetches.contains_key(&update));
        assert!(client.send_request_update(id, vec![]).unwrap().is_none());
        client.handle_uni_stream_data(
            data_stream(Side::Server, 0),
            &encode_subgroup_wire(alias, 8),
            true,
        );
        assert!(matches!(client.poll().events.as_slice(), [
            MoqtSessionEvent::InboundObject { request_id: object, .. },
            MoqtSessionEvent::PublishDone { request_id: done, status_code: PublishDoneCode::TrackEnded, stream_count: 1 }
        ] if *object == id && *done == id));
        assert!(client.next_timeout().is_none());
    }
}

#[test]
fn fin_without_required_done_still_fails_the_updated_subscription() {
    let (mut client, _, id, stream, _) = subscribed();
    assert!(
        client
            .send_request_update(id, vec![MessageParameter::Paused(true)])
            .unwrap()
            .is_some()
    );
    client.drain_actions();
    client.handle_bi_stream_data(stream, &[], true);
    assert!(matches!(client.poll().events.as_slice(), [
        MoqtSessionEvent::RequestRejected {request_id, error_code: RequestErrorCode::InternalError, ..}
    ] if *request_id == id));
    assert!(!client.is_closed());
    assert!(!client.has_outgoing_updates(id));
}

#[test]
fn an_unknown_stream_count_has_a_bounded_post_done_lifetime() {
    let (mut client, _, id, stream, alias) = subscribed();
    // The count is the vi64 value 2^64-1, distinct from QUIC's maximum.
    client.handle_bi_stream_data(
        stream,
        &[
            0x0b, 11, 2, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0,
        ],
        true,
    );
    let poll = client.poll();
    assert!(poll.events.is_empty(), "{poll:?}");
    let deadline = poll.next_timeout.unwrap();
    client.handle_timeout(deadline - Duration::from_nanos(1));
    assert!(client.poll().events.is_empty());
    client.handle_timeout(deadline);
    assert!(matches!(client.poll().events.as_slice(), [
        MoqtSessionEvent::PublishDone { request_id, status_code: PublishDoneCode::TrackEnded, stream_count:u64::MAX }
    ] if *request_id == id));
    assert!(client.next_timeout().is_none());
    client.handle_timeout(deadline);
    client.handle_uni_stream_data(
        data_stream(Side::Server, 0),
        &encode_subgroup_wire(alias, 3),
        true,
    );
    assert!(client.poll().events.is_empty());
    assert!(!client.is_closed());
}

#[test]
fn terminal_stream_count_is_committed_when_quic_opens_each_stream() {
    for grant_credit in [false, true] {
        let (_, mut server, id, stream, alias) = subscribed();
        let obj = PackagedMoqObject {
            track: MoqStandardTrackKind::Video,
            group_id: GroupId(1),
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
            server.drain_actions().pop().unwrap()
        else {
            panic!("missing subgroup")
        };
        // The driver owns the pending open but QUIC has not accepted it yet.
        server.finish_subscription(id, PublishDoneCode::TrackEnded);
        // The alias is still needed for stream accounting, but it must not
        // accept any more media while the driver resolves the existing open.
        assert!(!server.send_datagram_object(alias, &obj).unwrap());
        let next = PackagedMoqObject {
            group_id: GroupId(2),
            ..obj
        };
        assert!(
            !server
                .send_subgroup_object(alias, &next, GroupOrder::Ascending)
                .unwrap()
        );
        assert!(server.drain_actions().is_empty());
        if grant_credit {
            let data = data_stream(Side::Server, 0);
            server.note_outbound_stream(&context, data);
            server.register_opened_uni_stream(&context, data);
            assert!(matches!(server.drain_actions().as_slice(), [
                MoqtTransportAction::WriteStream {stream_id, fin:true, ..}
            ] if *stream_id == data));
            server.notify_uni_stream_flushed(data);
            server.end_outbound_stream(data);
        } else {
            server.cancel_outbound_subgroups(alias);
            assert!(matches!(
                server.drain_actions().as_slice(),
                [MoqtTransportAction::CancelPendingSubgroup { .. }]
            ));
            server.abandon_pending_stream(&context);
        }
        let poll = server.poll();
        assert!(
            matches!(poll.actions.as_slice(), [
            MoqtTransportAction::WriteStream {stream_id, bytes, fin:true}
        ] if *stream_id == stream && bytes.as_ref() == [0x0b,3,2,u8::from(grant_credit),0]),
            "{poll:?}"
        );
        assert!(!server.peer_request_active(id));
        assert!(server.outbound_subgroups.is_empty());
        server.finish_subscription(id, PublishDoneCode::TrackEnded);
        assert!(server.drain_actions().is_empty());
    }
}

#[test]
fn rejected_update_sends_one_error_then_update_failed_and_retires_later_updates() {
    let (mut client, mut server, id, stream, _) = subscribed();
    let [first, second] = [true, false].map(|pause| {
        let update = client
            .send_request_update(id, vec![MessageParameter::Paused(pause)])
            .unwrap()
            .unwrap();
        let MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: false,
        } = client.drain_actions().pop().unwrap()
        else {
            panic!("missing REQUEST_UPDATE")
        };
        assert_eq!(stream_id, stream);
        server.handle_bi_stream_data(stream, &bytes, false);
        update
    });
    assert!(matches!(server.drain_events().as_slice(),[
        MoqtSessionEvent::SubscriptionUpdated{ request_id,update }
    ] if *request_id==id && update.request_id == first));
    // An obsolete or out-of-order application completion has no effect.
    server.accept_update(id, second, None);
    assert!(server.update_active(id, first) && !server.update_active(id, second));
    assert!(server.drain_actions().is_empty());
    server.reject_update(id, first, RequestErrorCode::Unauthorized);
    let poll = server.poll();
    assert!(
        matches!(poll.events.as_slice(),[MoqtSessionEvent::RequestCancelled{request_id}] if *request_id==id),
        "{poll:?}"
    );
    assert!(!server.peer_request_active(id));
    let [
        MoqtTransportAction::WriteStream {
            stream_id: a,
            bytes: err,
            fin: false,
        },
        MoqtTransportAction::WriteStream {
            stream_id: b,
            bytes: done,
            fin: true,
        },
    ] = poll.actions.as_slice()
    else {
        panic!("{poll:?}")
    };
    assert_eq!((*a, *b), (stream, stream));
    assert_eq!(err.as_ref(), [5, 3, 1, 0, 0]);
    assert_eq!(done.as_ref(), [0x0b, 3, 8, 0, 0]);
    let combined = [err.as_ref(), done.as_ref()].concat();
    client.handle_bi_stream_data(stream, &combined, true);
    let events = client.drain_events();
    assert!(
        matches!(events.as_slice(),[
        MoqtSessionEvent::RequestRejected {request_id:failed, error_code:RequestErrorCode::Unauthorized,..},
        MoqtSessionEvent::PublishDone {request_id:ended, status_code:PublishDoneCode::UpdateFailed, stream_count:0},
    ] if *failed == first && *ended == id),
        "{events:?}"
    );
    assert!(!client.is_closed() && !client.has_unsettled_pull_streams());
    assert!(client.send_request_update(id, vec![]).unwrap().is_none());
    server.accept_update(id, first, None);
    server.reject_update(id, second, RequestErrorCode::Unauthorized);
    assert!(server.drain_actions().is_empty());
}

#[test]
fn a_failed_update_blocks_new_updates_while_the_terminal_message_is_in_flight() {
    let (mut client, _, id, stream, _) = subscribed();
    let [first, second] = [1, 2].map(|groups| {
        let update = client
            .send_request_update(
                id,
                vec![MessageParameter::FillParameters(vec![
                    MessageParameter::LocationFilter(LocationFilter::RelativeStart { groups }),
                ])],
            )
            .unwrap()
            .unwrap();
        client.drain_actions();
        assert!(client.inbound_fetches.contains_key(&update));
        update
    });
    client.handle_bi_stream_data(stream, &[5, 3, 1, 0, 0], false);
    let rejected = client.poll();
    assert!(
        matches!(rejected.events.as_slice(),[
        MoqtSessionEvent::RequestRejected{request_id,error_code:RequestErrorCode::Unauthorized,..}
    ] if *request_id==first),
        "{rejected:?}"
    );
    assert!(client.send_request_update(id, vec![]).unwrap().is_none());
    assert!(!client.inbound_fetches.contains_key(&first));
    assert!(!client.inbound_fetches.contains_key(&second));
    // Delayed UPDATE_FAILED is still owed. Do not cancel the stream or
    // discard its receive half in response to the first frame.
    assert!(!rejected.actions.iter().any(|a| matches!(
        a,
        MoqtTransportAction::ResetStream { .. } | MoqtTransportAction::StopSending { .. }
    )));
    client.handle_bi_stream_data(stream, &[0x0b, 3, 8, 0, 0], true);
    let done = client.poll();
    assert!(
        matches!(done.events.as_slice(),[
        MoqtSessionEvent::PublishDone { request_id,status_code:PublishDoneCode::UpdateFailed,stream_count:0 }
    ] if *request_id==id),
        "{done:?}"
    );
    assert!(!client.is_closed() && !client.has_unsettled_pull_streams());
}

fn published() -> (MoqtSessionEngine, MoqtSessionEngine, RequestId, StreamId) {
    let (mut publisher, mut subscriber) = pair();
    let (id, alias) = publisher.send_publish(track(), vec![], vec![]).unwrap();
    let sid = open(&mut publisher, &mut subscriber, id);
    subscriber.accept_publish(id, track(), alias);
    let MoqtTransportAction::WriteStream {
        stream_id,
        bytes,
        fin: false,
    } = subscriber.drain_actions().pop().unwrap()
    else {
        panic!("missing REQUEST_OK for PUBLISH")
    };
    assert_eq!(sid, stream_id);
    publisher.handle_bi_stream_data(sid, &bytes, false);
    assert!(
        matches!(publisher.drain_events().as_slice(),[MoqtSessionEvent::PublishAccepted{request_id,..}] if *request_id == id)
    );

    (publisher, subscriber, id, sid)
}

#[test]
fn subscriber_updates_on_a_publish_stream_end_with_a_split_error_and_done() {
    let (mut publisher, mut subscriber, id, sid) = published();
    let update = subscriber
        .send_request_update(id, vec![MessageParameter::Paused(true)])
        .unwrap()
        .unwrap();
    assert_eq!(update, RequestId::SERVER_INITIAL);
    let MoqtTransportAction::WriteStream {
        stream_id,
        bytes,
        fin: false,
    } = subscriber.drain_actions().pop().unwrap()
    else {
        panic!("missing UPDATE")
    };
    assert_eq!(sid, stream_id);
    publisher.handle_bi_stream_data(sid, &bytes, false);
    let submitted = publisher.drain_events();
    assert!(
        matches!(submitted.as_slice(),[MoqtSessionEvent::SubscriptionUpdated{ request_id,update:msg }] if *request_id==id && msg.request_id==update),
        "{submitted:?}"
    );
    publisher.reject_update(id, update, RequestErrorCode::Unauthorized);
    let sending = publisher.poll();
    assert!(
        matches!(sending.events.as_slice(),[MoqtSessionEvent::RequestCancelled{request_id}] if *request_id==id),
        "{sending:?}"
    );
    let [
        MoqtTransportAction::WriteStream {
            stream_id: a,
            bytes: error,
            fin: false,
        },
        MoqtTransportAction::WriteStream {
            stream_id: b,
            bytes: done,
            fin: true,
        },
    ] = sending.actions.as_slice()
    else {
        panic!("{sending:?}")
    };
    assert_eq!((*a, *b), (sid, sid));
    assert_eq!(error.as_ref(), [5, 3, 1, 0, 0]);
    assert_eq!(done.as_ref(), [0x0b, 3, 8, 0, 0]);

    subscriber.handle_bi_stream_data(sid, &error[..2], false);
    assert!(subscriber.drain_events().is_empty());
    subscriber.handle_bi_stream_data(sid, &error[2..], false);
    assert!(matches!(subscriber.drain_events().as_slice(),[
        MoqtSessionEvent::RequestRejected{request_id,error_code:RequestErrorCode::Unauthorized,..}
    ] if *request_id==update));
    assert!(
        subscriber
            .send_request_update(id, vec![])
            .unwrap()
            .is_none()
    );
    subscriber.handle_bi_stream_data(sid, &done[..3], false);
    assert!(subscriber.drain_events().is_empty());
    subscriber.handle_bi_stream_data(sid, &done[3..], true);
    let received = subscriber.poll();
    assert!(
        matches!(received.events.as_slice(),[
        MoqtSessionEvent::PublishDone{request_id,status_code:PublishDoneCode::UpdateFailed,stream_count:0}
    ] if *request_id==id),
        "{received:?}"
    );
    assert!(
        matches!(received.actions.as_slice(),[
        MoqtTransportAction::WriteStream{stream_id,bytes,fin:true}
    ] if *stream_id==sid && bytes.is_empty()),
        "{received:?}"
    );
    assert!(!subscriber.peer_request_active(id));
    assert!(!subscriber.is_closed() && !publisher.is_closed());
}

#[test]
fn publisher_auth_update_rejection_requires_publish_done_before_stream_closure() {
    let (mut publisher, mut subscriber, id, sid) = published();
    let credential = MessageParameter::AuthorizationToken(AuthToken::UseValue {
        token_type: 9,
        token_value: Bytes::from_static(b"refresh"),
    });
    let update = publisher
        .send_request_update(id, vec![credential])
        .unwrap()
        .unwrap();
    let sent = publisher.poll();
    let [
        MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: false,
        },
    ] = sent.actions.as_slice()
    else {
        panic!("{sent:?}")
    };
    assert_eq!(*stream_id, sid);
    subscriber.handle_bi_stream_data(sid, bytes, false);
    let denied = subscriber.poll();
    // The subscriber cannot refresh this grant, but must still leave its
    // receive half open for the mandatory final status from the publisher.
    let [
        MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: false,
        },
    ] = denied.actions.as_slice()
    else {
        panic!("{denied:?}")
    };
    assert_eq!(*stream_id, sid);
    assert!(matches!(
        RequestStreamMessage::decode_exact(bytes.clone()).unwrap(),
        RequestStreamMessage::RequestError(_)
    ));
    publisher.handle_bi_stream_data(sid, &bytes[..2], false);
    let partial = publisher.poll();
    assert!(partial.actions.is_empty() && partial.events.is_empty());
    publisher.handle_bi_stream_data(sid, &bytes[2..], false);
    let stopped = publisher.poll();
    assert!(
        stopped.events.iter().any(
            |e| matches!(e,MoqtSessionEvent::RequestRejected{request_id,..} if *request_id==update)
        ),
        "{stopped:?}"
    );
    assert!(
        stopped
            .events
            .iter()
            .any(|e| matches!(e,MoqtSessionEvent::RequestCancelled{request_id} if *request_id==id)),
        "{stopped:?}"
    );
    let [
        MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: true,
        },
    ] = stopped.actions.as_slice()
    else {
        panic!("{stopped:?}")
    };
    assert_eq!(*stream_id, sid);
    assert_eq!(bytes.as_ref(), [0x0b, 3, 8, 0, 0]);
    subscriber.handle_bi_stream_data(sid, bytes, true);
    let complete = subscriber.poll();
    assert!(
        matches!(complete.events.as_slice(),[MoqtSessionEvent::PublishDone{request_id,status_code:PublishDoneCode::UpdateFailed,stream_count:0}] if *request_id==id),
        "{complete:?}"
    );
    assert!(
        matches!(complete.actions.as_slice(),[MoqtTransportAction::WriteStream{stream_id,bytes,fin:true}] if *stream_id==sid && bytes.is_empty()),
        "{complete:?}"
    );
    assert!(!subscriber.peer_request_active(id));
    assert!(publisher.send_request_update(id, vec![]).unwrap().is_none());
    assert!(!subscriber.is_closed() && !publisher.is_closed());
}

#[test]
fn crossed_publish_updates_keep_independent_response_queues() {
    for fragmented in [false, true] {
        let (mut publisher, mut subscriber, id, sid) = published();
        let refresh = publisher
            .send_request_update(
                id,
                vec![MessageParameter::AuthorizationToken(AuthToken::UseValue {
                    token_type: 9,
                    token_value: Bytes::from_static(b"refresh"),
                })],
            )
            .unwrap()
            .unwrap();
        let pause = subscriber
            .send_request_update(id, vec![MessageParameter::Paused(true)])
            .unwrap()
            .unwrap();
        let write = |peer: &mut MoqtSessionEngine| {
            let outgoing = peer.drain_actions();
            let [
                MoqtTransportAction::WriteStream {
                    stream_id,
                    bytes,
                    fin: false,
                },
            ] = outgoing.as_slice()
            else {
                panic!("{outgoing:?}")
            };
            assert_eq!(*stream_id, sid);
            bytes.clone()
        };
        // The publisher's update was sent before the OK for the subscriber's
        // update. Receiving both in one read must give the same result.
        let auth = write(&mut publisher);
        publisher.handle_bi_stream_data(sid, &write(&mut subscriber), false);
        assert!(publisher.update_active(id, pause));
        publisher.accept_update(id, pause, None);
        let ok = write(&mut publisher);
        let bytes = [auth.as_ref(), ok.as_ref()].concat();
        for chunk in bytes.chunks(if fragmented { 1 } else { bytes.len() }) {
            subscriber.handle_bi_stream_data(sid, chunk, false);
        }
        let accepted = subscriber.drain_events();
        assert!(
            matches!(accepted.as_slice(),
                [MoqtSessionEvent::RequestUpdated { request_id, update_id, .. }]
                    if *request_id == id && *update_id == pause
            ),
            "{accepted:?}"
        );
        assert!(!subscriber.is_closed() && !subscriber.has_outgoing_updates(id));
        assert!(
            subscriber
                .send_request_update(id, vec![])
                .unwrap()
                .is_none()
        );

        publisher.handle_bi_stream_data(sid, &write(&mut subscriber), false);
        let failed = publisher.poll();
        assert!(
            failed.events.iter().any(|e| matches!(e,
                MoqtSessionEvent::RequestRejected {request_id, ..} if *request_id == refresh
            )),
            "{failed:?}"
        );
        let [
            MoqtTransportAction::WriteStream {
                stream_id,
                bytes,
                fin: true,
            },
        ] = failed.actions.as_slice()
        else {
            panic!("{failed:?}")
        };
        assert_eq!(*stream_id, sid);
        subscriber.handle_bi_stream_data(sid, bytes, true);
        let done = subscriber.poll();
        assert!(
            matches!(done.events.as_slice(),
                [MoqtSessionEvent::PublishDone {request_id, status_code: PublishDoneCode::UpdateFailed, ..}]
                    if *request_id == id
            ),
            "{done:?}"
        );
        assert!(!subscriber.is_closed() && !publisher.is_closed());
    }
}
