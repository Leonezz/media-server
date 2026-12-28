use super::*;
use moq_formats::transport::{
    data_streams::{SubgroupHeader, SubgroupIdMode},
    kvp::RawKeyValuePair,
    messages::SubscribeOkMessage,
};
use wire_codec::WireEncode;

fn opaque_track() -> FullTrackName {
    FullTrackName::new(
        TrackNamespace::new(vec![Bytes::from_static(b"\x00\xff")]).unwrap(),
        b"\x80\x00t",
    )
}

fn opaque_pair() -> (MoqtSessionEngine, MoqtSessionEngine, RequestId, TrackAlias) {
    let (mut receiver, mut sender) = pair();
    receiver.cfg.object_mode = ObjectMode::Opaque;
    sender.cfg.object_mode = ObjectMode::Opaque;
    let name = opaque_track();
    let id = receiver
        .send_subscribe(
            name.clone(),
            Default::default(),
            None,
            LocationFilter::None,
            vec![],
        )
        .unwrap();
    let sid = open(&mut receiver, &mut sender, id);
    let alias = sender
        .accept_subscribe(
            id,
            &name,
            None,
            vec![
                RawKeyValuePair::even(TrackPropertySummary::DEFAULT_PUBLISHER_PRIORITY, 17)
                    .unwrap(),
            ],
        )
        .unwrap();
    for action in sender.drain_actions() {
        if let MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin,
        } = action
        {
            assert_eq!(stream_id, sid);
            receiver.handle_bi_stream_data(sid, &bytes, fin);
        }
    }
    assert!(
        matches!(receiver.poll().events.as_slice(), [MoqtSessionEvent::ServerSubscribeAccepted { track, .. }] if *track == name)
    );
    (receiver, sender, id, alias)
}

fn opaque(delivery: ObjectDelivery, index: u64) -> ForwardedObject {
    ForwardedObject {
        location: Location {
            group: GroupId(9),
            object: ObjectId(index),
        },
        delivery,
        publisher_priority: PublisherPriority(7),
        status: ObjectStatus::Normal,
        // Non-minimal vi64, a value invalid for LOC, and two copies of a
        // private property. No decode/re-encode in an application format.
        raw_properties: Bytes::from_static(b"\x80\x08\x80\x00\x71\x06secret\x00\x01x"),
        payload: Bytes::from_static(b"\x00PRIVATE_PAYLOAD\xff"),
    }
}

fn source(id: u64, first: bool) -> ObjectDelivery {
    ObjectDelivery::Subgroup {
        id: SubgroupId(id),
        first_object: first,
        end_of_group_on_fin: false,
    }
}

fn send(sender: &mut MoqtSessionEngine, alias: TrackAlias, obj: &ForwardedObject) -> bool {
    sender
        .forward_object(
            alias,
            obj,
            Default::default(),
            GroupOrder::Ascending,
            Default::default(),
        )
        .unwrap()
}

#[test]
fn independent_nonzero_subgroups_keep_order_deltas_and_real_boundaries() {
    let (mut rx, mut tx, request, alias) = opaque_pair();
    let first = opaque(source(45, true), 2);
    let tail = opaque(source(45, false), 11);
    let other = opaque(source(80, false), 3);
    assert!(send(&mut tx, alias, &first));
    assert!(send(&mut tx, alias, &other));
    assert!(send(&mut tx, alias, &tail));
    let pending = tx.drain_actions();
    assert_eq!(pending.len(), 2);
    let code = StreamResetErrorCode::TooFarBehind;
    for (n, action) in pending.into_iter().enumerate() {
        let MoqtTransportAction::OpenUniDataStream {
            context,
            initial_bytes,
            fin: false,
        } = action
        else {
            panic!("{action:?}")
        };
        let OutboundUniContext::Subgroup {
            key,
            source: SubgroupSource::Forwarded { .. },
            ..
        } = &context
        else {
            panic!()
        };
        let sid = data_stream(Side::Server, n as u64);
        tx.register_opened_uni_stream(&context, sid);
        if n == 0 {
            tx.finish_subgroup_stream(*key, None);
        } else {
            assert!(tx.reset_subgroup_stream(*key, code));
        }
        let start = rx.now;
        for chunk in initial_bytes.chunks(1) {
            rx.handle_uni_stream_data(sid, chunk, false);
            rx.set_now(rx.now + Duration::from_millis(1));
        }
        let e = rx.drain_events();
        assert!(
            matches!(e.as_slice(), [MoqtSessionEvent::Object {
                request_id: started,
                event: ObjectEvent::Started { location },
            }, MoqtSessionEvent::Object {
                request_id,
                event: ObjectEvent::Live { object, stream_id: Some(upstream), received_at, header_received_at }
            }] if *started == request && *location == object.location && *request_id == request && *upstream == sid && object == if n == 0 {&first} else {&other}
                && *received_at >= start && received_at < header_received_at
                && *header_received_at == rx.now - Duration::from_millis(object.payload.len() as u64 + 1)),
            "{e:?}"
        );
        let text = format!("{e:?}");
        assert!(!text.contains("secret") && !text.contains("PRIVATE_PAYLOAD"));
        for send in tx.drain_actions() {
            match send {
                MoqtTransportAction::WriteStream {
                    stream_id,
                    bytes,
                    fin,
                } => {
                    assert_eq!(stream_id, sid);
                    rx.handle_uni_stream_data(sid, &bytes, fin);
                }
                MoqtTransportAction::ResetStream { stream_id, code } => {
                    rx.handle_stream_reset(stream_id, code)
                }
                _ => panic!("{send:?}"),
            }
        }
        let mut events = rx.drain_events();
        let Some(MoqtSessionEvent::Object {
            request_id,
            event:
                ObjectEvent::SubgroupEnded {
                    stream_id,
                    received_at,
                    group,
                    subgroup,
                    last,
                    end_of_group_on_fin: false,
                    reset,
                },
        }) = events.pop()
        else {
            panic!("{events:?}")
        };
        assert_eq!((stream_id, received_at), (sid, rx.now));
        assert_eq!(
            (request_id, group, subgroup),
            (request, key.group_id, key.subgroup_id)
        );
        if n == 0 {
            assert_eq!((last, reset), (ObjectId(11), None));
            assert!(
                matches!(events.as_slice(), [MoqtSessionEvent::Object{event:ObjectEvent::Live{object,..},..}] if *object == tail)
            );
        } else {
            assert_eq!((last, reset), (ObjectId(3), Some(code)));
            assert!(events.is_empty());
        }
    }
    assert!(!rx.is_closed());
}

#[test]
fn opaque_datagram_preserves_final_flag_without_allocating_subgroups() {
    let (mut rx, mut tx, request, alias) = opaque_pair();
    let object = opaque(ObjectDelivery::Datagram { end_of_group: true }, 15);
    assert!(!send(&mut tx, TrackAlias(9), &object));
    assert!(send(&mut tx, alias, &object));
    let actions = tx.drain_actions();
    let [MoqtTransportAction::SendDatagram { bytes, .. }] = actions.as_slice() else {
        panic!()
    };
    rx.handle_datagram(bytes.clone());
    assert!(
        matches!(rx.drain_events().as_slice(), [MoqtSessionEvent::Object {
            request_id,
            event: ObjectEvent::Live {object: out, stream_id: None, received_at, header_received_at},
        }] if *out == object && *request_id == request && *received_at == rx.now && *header_received_at == rx.now)
    );
    assert!(tx.outbound_subgroups.is_empty());
}

#[test]
fn first_byte_header_and_fin_times_survive_late_alias_resolution() {
    // SUBSCRIBE_OK may be delivered at any fragment boundary, including
    // after all payloads and the FIN. It must never refresh a deadline.
    let fragments: &[&[u8]] = &[
        &[1, 0], // delta, no properties
        &[2],    // first payload length
        b"a",
        &[b'b', 0, 0, 1, b'c', 0, 0, 1, b'd', 0], // two records and the next delta
        &[0, 2, b'e'],                            // properties, payload length, partial payload
        b"f",
        &[], // FIN
    ];
    for bind_at in 0..=fragments.len() {
        let (mut rx, mut tx) = pair();
        rx.cfg.object_mode = ObjectMode::Opaque;
        let request = rx
            .send_subscribe(
                track(),
                Default::default(),
                None,
                LocationFilter::None,
                vec![],
            )
            .unwrap();
        let reply_stream = open(&mut rx, &mut tx, request);
        let alias = TrackAlias(33);
        let reply = RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
            track_alias: alias,
            parameters: vec![],
            track_properties: vec![],
        })
        .encode_to_bytes()
        .unwrap();
        let sid = data_stream(Side::Server, 0);
        let header = SubgroupHeader {
            track_alias: alias,
            group_id: GroupId(2),
            subgroup_id_mode: SubgroupIdMode::FirstObjectId,
            publisher_priority: None,
            has_properties: true,
            end_of_group_on_fin: true,
            first_object: true,
        }
        .encode_to_bytes()
        .unwrap();
        rx.handle_uni_stream_data(sid, &header, false);
        let start = rx.now;
        let at = |n: usize| start + Duration::from_millis(n as u64 * 10 + 10);
        for n in 0..=fragments.len() {
            if n == bind_at {
                assert!(rx.drain_events().is_empty());
                rx.set_now(at(n) - Duration::from_millis(1));
                rx.handle_bi_stream_data(reply_stream, &reply, false);
            }
            if let Some(fragment) = fragments.get(n) {
                rx.set_now(at(n));
                rx.handle_uni_stream_data(sid, fragment, n + 1 == fragments.len());
            }
        }
        let mut events = rx.drain_events();
        let mut partial = Vec::new();
        events.retain(|event| {
            if let MoqtSessionEvent::Object {
                event: ObjectEvent::Started { location },
                ..
            } = event
            {
                partial.push(location.object.0);
                return false;
            }
            true
        });
        let expected = match bind_at {
            0..=3 => &[1, 4][..],
            4..=5 => &[4][..],
            _ => &[],
        };
        assert_eq!(partial, expected, "bind at {bind_at}");
        assert_eq!(events.len(), 6, "bind at {bind_at}: {events:?}");
        assert!(matches!(
            events[0],
            MoqtSessionEvent::ServerSubscribeAccepted { .. }
        ));
        for (n, (first, header)) in [(0, 1), (3, 3), (3, 3), (3, 4)].into_iter().enumerate() {
            let MoqtSessionEvent::Object {
                request_id,
                event:
                    ObjectEvent::Live {
                        object,
                        stream_id,
                        received_at,
                        header_received_at,
                    },
            } = &events[n + 1]
            else {
                panic!("{events:?}");
            };
            assert_eq!((*request_id, *stream_id), (request, Some(sid)));
            assert_eq!(object.location.object, ObjectId(n as u64 + 1));
            assert_eq!(
                (*received_at, *header_received_at),
                (at(first), at(header)),
                "record {n}, bind at {bind_at}"
            );
        }
        assert!(matches!(&events[5], MoqtSessionEvent::Object {
            event: ObjectEvent::SubgroupEnded { stream_id, received_at, reset: None, .. }, ..
        } if *stream_id == sid && *received_at == at(6)));
    }
}

#[test]
fn implicit_publisher_priority_and_malformed_properties_are_track_local() {
    let (mut rx, _tx, request, alias) = opaque_pair();
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: GroupId(2),
        subgroup_id_mode: SubgroupIdMode::FirstObjectId,
        publisher_priority: None,
        has_properties: true,
        end_of_group_on_fin: true,
        first_object: true,
    }
    .encode_to_bytes()
    .unwrap();
    let sid = data_stream(Side::Server, 0);
    rx.handle_uni_stream_data(sid, &header, false);
    rx.handle_uni_stream_data(sid, &[6, 0, 1, b'p'], false);
    assert!(
        matches!(rx.drain_events().as_slice(), [MoqtSessionEvent::Object { event:ObjectEvent::Live{object,..},..}]
        if object.publisher_priority==PublisherPriority(17) && matches!(object.delivery,ObjectDelivery::Subgroup{id:SubgroupId(6),end_of_group_on_fin:true,..}))
    );
    // This prior-object gap is larger than the absolute object ID.
    rx.handle_uni_stream_data(sid, &[0, 2, 0x3e, 18, 1, b'q'], true);
    assert!(
        matches!(rx.drain_events().as_slice(),[MoqtSessionEvent::Object{request_id,event:ObjectEvent::MalformedTrack}] if *request_id==request)
    );
    assert!(!rx.is_closed());
    assert!(!rx.subscriptions.contains_key(&request));
    assert!(rx.drain_actions().iter().any(|a| matches!(
        a,
        MoqtTransportAction::ResetStream {
            code: StreamResetErrorCode::MalformedTrack,
            ..
        }
    )));
}

#[test]
fn unsupported_mandatory_properties_prevent_binding_upstream_alias() {
    let (mut rx, mut tx) = pair();
    let id = rx
        .send_subscribe(
            track(),
            Default::default(),
            None,
            LocationFilter::None,
            vec![],
        )
        .unwrap();
    let sid = open(&mut rx, &mut tx, id);
    let msg = RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
        track_alias: TrackAlias(1),
        parameters: vec![],
        track_properties: vec![RawKeyValuePair::even(0x4000, 9).unwrap()],
    })
    .encode_to_bytes()
    .unwrap();
    rx.handle_bi_stream_data(sid, &msg, false);
    assert!(
        matches!(rx.drain_events().as_slice(), [MoqtSessionEvent::RequestRejected {request_id,error_code:RequestErrorCode::UnsupportedExtension,..}] if *request_id==id)
    );
    assert!(!rx.is_closed() && rx.inbound_alias_to_track.is_empty());
}

#[test]
fn rejected_forwarding_write_preserves_cursor_and_inflight_alias() {
    let (_rx, mut tx, request, alias) = opaque_pair();
    let a = opaque(source(70, true), 1);
    assert!(send(&mut tx, alias, &a));
    let mut bad = opaque(source(70, false), 2);
    bad.raw_properties = Bytes::from_static(&[1, 127]);
    assert!(
        tx.forward_object(
            alias,
            &bad,
            Default::default(),
            GroupOrder::Ascending,
            Default::default()
        )
        .is_err()
    );
    assert!(send(&mut tx, alias, &opaque(source(70, false), 2)));
    tx.finish_subscription(request, PublishDoneCode::TrackEnded);
    assert!(!send(&mut tx, alias, &a));
    let pending = tx.drain_actions();
    let [MoqtTransportAction::OpenUniDataStream { context, .. }] = pending.as_slice() else {
        panic!("{pending:?}")
    };
    let sid = data_stream(Side::Server, 0);
    tx.register_opened_uni_stream(context, sid);
    assert!(
        matches!(tx.drain_actions().as_slice(), [MoqtTransportAction::WriteStream{stream_id,fin:true,..}] if *stream_id==sid)
    );
}

#[test]
fn forwarding_deadlines_do_not_survive_transport_acceptance_or_refresh_on_credit() {
    let (_, mut tx, _, alias) = opaque_pair();
    let first = tx.now + Duration::from_millis(10);
    let last = first + Duration::from_millis(5);
    for (index, expires) in [(0, first), (1, last)] {
        let object = opaque(source(4, index == 0), index);
        assert!(
            tx.forward_object(
                alias,
                &object,
                Default::default(),
                GroupOrder::Ascending,
                ForwardingDeadlines {
                    start_by: None,
                    finish_by: Some(expires)
                }
            )
            .unwrap()
        );
    }
    let actions = tx.drain_actions();
    let [
        MoqtTransportAction::OpenUniDataStream {
            context,
            initial_bytes,
            ..
        },
    ] = actions.as_slice()
    else {
        panic!("{actions:?}");
    };
    let OutboundUniContext::Subgroup { key, .. } = context else {
        panic!()
    };
    let sid = data_stream(Side::Server, 0);
    tx.register_opened_uni_stream(context, sid);
    tx.set_subgroup_prefix(sid, 3);
    // Accepting the entire WT prefix and all but one byte of the first
    // MOQT record must not retire its deadline.
    tx.accepted_subgroup_bytes(sid, initial_bytes.len() + 2);
    assert_eq!(tx.next_timeout(), Some(first));
    tx.accepted_subgroup_bytes(sid, 1);
    assert_eq!(tx.next_timeout(), Some(last));
    tx.handle_timeout(first);
    assert!(tx.writable_subgroup(sid, first));
    assert!(!tx.writable_subgroup(sid, last));
    tx.set_now(last);
    assert!(matches!(tx.drain_actions().as_slice(), [
        MoqtTransportAction::ResetStream { stream_id, code: StreamResetErrorCode::DeliveryTimeout }
    ] if *stream_id == sid));
    assert!(!send(&mut tx, alias, &opaque(source(4, false), 2)));
    assert!(send(&mut tx, alias, &opaque(source(5, true), 3)));
    tx.finish_subgroup_stream(*key, None);
    assert!(!tx.stopped_subgroups.contains(key));
}

#[test]
fn expired_datagrams_and_unallocated_subgroups_never_reach_transport() {
    for drained in [true, false] {
        let (_, mut tx, _, alias) = opaque_pair();
        let deadline = tx.now + Duration::from_millis(1);
        let first = opaque(source(1, true), 0);
        assert!(
            tx.forward_object(
                alias,
                &first,
                Default::default(),
                GroupOrder::Ascending,
                ForwardingDeadlines {
                    start_by: None,
                    finish_by: Some(deadline)
                }
            )
            .unwrap()
        );
        if drained {
            assert!(matches!(
                tx.drain_actions().as_slice(),
                [MoqtTransportAction::OpenUniDataStream { .. }]
            ));
        }
        let dgram = opaque(
            ObjectDelivery::Datagram {
                end_of_group: false,
            },
            5,
        );
        assert!(
            tx.forward_object(
                alias,
                &dgram,
                Default::default(),
                GroupOrder::Ascending,
                ForwardingDeadlines {
                    start_by: None,
                    finish_by: Some(deadline)
                }
            )
            .unwrap()
        );
        tx.handle_timeout(deadline);
        if drained {
            assert!(matches!(
                tx.drain_actions().as_slice(),
                [MoqtTransportAction::CancelPendingSubgroup { .. }]
            ));
        } else {
            assert!(tx.drain_actions().is_empty());
        }
        assert!(
            !tx.forward_object(
                alias,
                &dgram,
                Default::default(),
                GroupOrder::Ascending,
                ForwardingDeadlines {
                    start_by: None,
                    finish_by: Some(deadline)
                }
            )
            .unwrap()
        );
        assert!(tx.outbound_subgroups.is_empty());
        assert!(tx.drain_actions().is_empty());
    }
}

fn assert_done(tx: &mut MoqtSessionEngine, id: RequestId, stream: StreamId, count: u64) {
    let actions = tx.drain_actions();
    let [
        MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: true,
        },
    ] = actions.as_slice()
    else {
        panic!("{actions:?}");
    };
    assert_eq!(*stream_id, stream);
    let RequestStreamMessage::PublishDone(done) =
        RequestStreamMessage::decode_exact(bytes.clone()).unwrap()
    else {
        panic!("missing PUBLISH_DONE");
    };
    assert_eq!(done.status_code, PublishDoneCode::TrackEnded);
    assert_eq!(done.stream_count, count);
    assert!(!tx.peer_request_active(id));
    assert!(tx.drain_actions().is_empty());
}

#[test]
fn expiry_before_open_handoff_completes_a_finishing_subscription() {
    for fin_timeout in [false, true] {
        let (_, mut tx, id, alias) = opaque_pair();
        let stream = tx.request_stream(id).unwrap();
        let deadline = tx.now + Duration::from_millis(10);
        let first = opaque(source(1, true), 0);
        let key = OutboundSubgroupKey {
            track_alias: alias,
            group_id: first.location.group,
            subgroup_id: SubgroupId(1),
        };
        assert!(
            tx.forward_object(
                alias,
                &first,
                Default::default(),
                GroupOrder::Ascending,
                ForwardingDeadlines {
                    start_by: None,
                    finish_by: (!fin_timeout).then_some(deadline)
                },
            )
            .unwrap()
        );
        tx.finish_subgroup_stream(key, fin_timeout.then_some(deadline));
        tx.finish_subscription(id, PublishDoneCode::TrackEnded);
        assert!(tx.peer_request_active(id));
        assert_eq!(tx.next_timeout(), Some(deadline));
        // The first action pump runs too late to hand this open to QUIC.
        tx.set_now(deadline);
        assert_done(&mut tx, id, stream, 0);
        assert_eq!(tx.next_timeout(), None);
        assert!(tx.outbound_subgroups.is_empty());
        assert!(tx.stopped_subgroups.is_empty());
    }
}

#[test]
fn replacing_a_credit_blocked_subgroup_counts_only_the_stream_that_opens() {
    let (_, mut tx, id, alias) = opaque_pair();
    let stream = tx.request_stream(id).unwrap();
    assert!(send(&mut tx, alias, &opaque(source(1, true), 0)));
    let first = tx.drain_actions();
    let [MoqtTransportAction::OpenUniDataStream { context: old, .. }] = first.as_slice() else {
        panic!("{first:?}");
    };
    let OutboundUniContext::Subgroup { key, .. } = old else {
        panic!()
    };
    let deadline = tx.now + Duration::from_millis(10);
    tx.finish_subgroup_stream(*key, Some(deadline));
    tx.handle_timeout(deadline);
    // The replacement is handed off in the same batch as the cancellation.
    assert!(send(&mut tx, alias, &opaque(source(1, false), 1)));
    tx.finish_subscription(id, PublishDoneCode::TrackEnded);
    let actions = tx.drain_actions();
    let [
        MoqtTransportAction::CancelPendingSubgroup { key: cancelled },
        MoqtTransportAction::OpenUniDataStream { context: new, .. },
    ] = actions.as_slice()
    else {
        panic!("{actions:?}");
    };
    assert_eq!(cancelled, key);
    assert_eq!(old, new);
    finish_replacement(&mut tx, id, stream, old, new);
}

#[test]
fn late_flushed_stream_cannot_count_towards_a_replacement_subscription() {
    let (mut rx, mut tx, old, alias) = opaque_pair();
    // Hand the subgroup and its FIN to QUIC without delivering either to the peer.
    let flush = |tx: &mut MoqtSessionEngine, alias, index| {
        assert!(send(tx, alias, &opaque(source(1, true), index)));
        let [
            MoqtTransportAction::OpenUniDataStream {
                context,
                initial_bytes,
                ..
            },
        ]: [_; 1] = tx.drain_actions().try_into().unwrap()
        else {
            panic!()
        };
        let OutboundUniContext::Subgroup { key, .. } = &context else {
            panic!()
        };
        let sid = data_stream(Side::Server, index);
        tx.note_outbound_stream(&context, sid);
        tx.register_opened_uni_stream(&context, sid);
        tx.finish_subgroup_stream(*key, None);
        assert!(matches!(tx.drain_actions().as_slice(), [
            MoqtTransportAction::WriteStream {stream_id, fin: true, ..}
        ] if *stream_id == sid));
        tx.accepted_subgroup_bytes(sid, initial_bytes.len());
        tx.notify_uni_stream_flushed(sid);
        tx.end_outbound_stream(sid);
        (sid, initial_bytes)
    };
    let (stale, first) = flush(&mut tx, alias, 0);
    rx.cancel_request(old);
    tx.handle_stream_reset(
        tx.request_stream(old).unwrap(),
        StreamResetErrorCode::Cancelled,
    );
    let name = opaque_track();
    let id = rx
        .send_subscribe(
            name.clone(),
            Default::default(),
            None,
            LocationFilter::None,
            vec![],
        )
        .unwrap();
    let stream = deliver_request(&mut rx, &mut tx, id, false);
    let current = tx.accept_subscribe(id, &name, None, vec![]).unwrap();
    let transfer = |tx: &mut MoqtSessionEngine, rx: &mut MoqtSessionEngine| {
        for action in tx.drain_actions() {
            if let MoqtTransportAction::WriteStream {
                stream_id,
                bytes,
                fin,
            } = action
            {
                assert_eq!(stream_id, stream);
                rx.handle_bi_stream_data(stream, &bytes, fin);
            }
        }
    };
    transfer(&mut tx, &mut rx);
    assert!(matches!(rx.drain_events().as_slice(), [
        MoqtSessionEvent::ServerSubscribeAccepted {request_id, ..}
    ] if *request_id == id));
    let (fresh, second) = flush(&mut tx, current, 1);
    tx.finish_subscription(id, PublishDoneCode::TrackEnded);
    rx.handle_uni_stream_data(stale, &first, true);
    transfer(&mut tx, &mut rx);
    let early = rx.drain_events();
    assert!(early.is_empty(), "{early:?}");
    rx.handle_uni_stream_data(fresh, &second, true);
    assert!(matches!(rx.drain_events().as_slice(), [
        MoqtSessionEvent::Object { request_id, event: ObjectEvent::Live {object, ..} },
        MoqtSessionEvent::Object { event: ObjectEvent::SubgroupEnded {stream_id, ..}, .. },
        MoqtSessionEvent::PublishDone {request_id: done, stream_count: 1, ..}
    ] if *request_id == id && *done == id && *stream_id == fresh && object.location.object == ObjectId(1)));
}

#[test]
fn cancelling_an_old_open_cannot_release_a_new_same_track_subscription() {
    let (mut rx, mut tx, id, alias) = opaque_pair();
    let object = opaque(source(1, true), 0);
    assert!(send(&mut tx, alias, &object));
    let first = tx.drain_actions();
    let [MoqtTransportAction::OpenUniDataStream { context: old, .. }] = first.as_slice() else {
        panic!("{first:?}");
    };
    rx.cancel_request(id);
    tx.handle_stream_reset(
        tx.request_stream(id).unwrap(),
        StreamResetErrorCode::Cancelled,
    );
    let name = opaque_track();
    let replacement = rx
        .send_subscribe(
            name.clone(),
            Default::default(),
            None,
            LocationFilter::None,
            vec![],
        )
        .unwrap();
    let stream = deliver_request(&mut rx, &mut tx, replacement, false);
    let fresh = tx
        .accept_subscribe(replacement, &name, None, vec![])
        .unwrap();
    assert_ne!(fresh, alias);
    assert!(!send(&mut tx, alias, &object));
    assert!(send(&mut tx, fresh, &object));
    tx.finish_subscription(replacement, PublishDoneCode::TrackEnded);
    let actions = tx.drain_actions();
    let [
        MoqtTransportAction::CancelPendingSubgroup { .. },
        ..,
        MoqtTransportAction::OpenUniDataStream { context: new, .. },
    ] = actions.as_slice()
    else {
        panic!("{actions:?}");
    };
    finish_replacement(&mut tx, replacement, stream, old, new);
}

fn finish_replacement(
    tx: &mut MoqtSessionEngine,
    id: RequestId,
    stream: StreamId,
    old: &OutboundUniContext,
    new: &OutboundUniContext,
) {
    tx.abandon_pending_stream(old);
    assert!(tx.drain_actions().is_empty());
    let sid = data_stream(Side::Server, 0);
    tx.note_outbound_stream(new, sid);
    tx.register_opened_uni_stream(new, sid);
    assert!(matches!(tx.drain_actions().as_slice(), [
        MoqtTransportAction::WriteStream { stream_id, fin: true, .. }
    ] if *stream_id == sid));
    tx.notify_uni_stream_flushed(sid);
    tx.end_outbound_stream(sid);
    assert_done(tx, id, stream, 1);
}

#[test]
fn publisher_and_subscriber_timeout_values_combine_after_first_object_overrides() {
    use moq_formats::transport::kvp::ObjectPropertySummary;
    let ms = Duration::from_millis;
    let defaults = DeliveryTimeouts::from_track(&TrackPropertySummary {
        object_delivery_timeout: Some(ms(20)),
        subgroup_delivery_timeout: Some(ms(10)),
        ..Default::default()
    });
    // Property 2 is explicitly zero. Immutable properties contain
    // an independently delta-coded subgroup override, type 6.
    let overrides =
        ObjectPropertySummary::parse(&Bytes::from_static(&[2, 0, 9, 2, 6, 7]), Location::ZERO)
            .unwrap();
    let subscriber = DeliveryTimeouts::default().updated(&[
        MessageParameter::SubgroupDeliveryTimeout(ms(8)),
        MessageParameter::ObjectDeliveryTimeout(ms(25)),
    ]);
    let limit = defaults
        .with_first_object(&overrides)
        .limited_by(subscriber);
    assert_eq!(limit.object, ms(25));
    assert_eq!(limit.subgroup, ms(7));
    assert_eq!(defaults.limited_by(subscriber).object, ms(20));
    let now = Instant::now();
    assert_eq!(limit.object_deadline(now, false), Some(now + ms(25)));
    assert_eq!(limit.object_deadline(now, true), Some(now + ms(7)));
    assert_eq!(DeliveryTimeouts::default().subgroup_deadline(now), None);
}

#[test]
fn open_opaque_subgroup_fin_and_publish_done_settle_once_in_either_order() {
    // Independent wire vectors: TrackEnded and an unknown status (the
    // deprecated SubscriptionEnded used by the pinned imquic clock).
    // MOQT-23 §13 treats the latter as InternalError, not a session close.
    for (wire_status, expected) in [
        (2, PublishDoneCode::TrackEnded),
        (3, PublishDoneCode::InternalError),
    ] {
        let done = [0x0b, 3, wire_status, 1, 0];
        for done_first in [true, false] {
            let (mut rx, _, id, alias) = opaque_pair();
            let request = rx.request_stream(id).unwrap();
            let sid = data_stream(Side::Server, 0);
            let mut bytes = encode_group_wire(alias, GroupId(7), 1).to_vec();
            bytes.extend_from_slice(&[0, 1, b'b']); // next object, no properties, one byte
            rx.handle_uni_stream_data(sid, &bytes, false);
            let mut objects = rx.drain_events().into_iter();
            for index in [0, 1] {
                assert!(matches!(objects.next(), Some(MoqtSessionEvent::Object {
                request_id, event: ObjectEvent::Live { stream_id: Some(stream), object, .. }
            }) if request_id == id && stream == sid && object.location.object == ObjectId(index)));
            }
            assert!(objects.next().is_none());
            assert!(rx.has_unsettled_pull_streams());

            if done_first {
                rx.handle_bi_stream_data(request, &done, true);
                assert!(rx.drain_events().is_empty());
                // The five-second wait covers missing streams only. This one
                // already delivered both objects and still owns its boundary.
                assert!(rx.next_timeout().is_none());
                rx.handle_timeout(rx.now + Duration::from_secs(6));
                assert!(rx.drain_events().is_empty());
                assert!(rx.has_unsettled_pull_streams());
            }

            rx.handle_uni_stream_data(sid, &[], true);
            let mut events = rx.drain_events();
            if !done_first {
                assert_eq!(events.len(), 1, "{events:?}");
                rx.handle_bi_stream_data(request, &done, false);
                events.extend(rx.drain_events());
            }
            assert!(
                matches!(events.as_slice(), [
            MoqtSessionEvent::Object {
                request_id, event: ObjectEvent::SubgroupEnded {
                    stream_id, group: GroupId(7), subgroup: SubgroupId(0),
                    last: ObjectId(1), end_of_group_on_fin: true, reset: None, ..
                }
            },
            MoqtSessionEvent::PublishDone {
                request_id: settled, status_code, stream_count: 1
            }
        ] if *request_id == id && *stream_id == sid && *settled == id && *status_code == expected),
                "{events:?}"
            );

            // A separately delivered request FIN and a later timer turn must
            // not repeat either terminal event or the local half-close.
            if !done_first {
                rx.handle_bi_stream_data(request, &[], true);
            }
            rx.handle_timeout(rx.now + Duration::from_secs(6));
            let poll = rx.poll();
            assert!(
                poll.events.is_empty() && poll.next_timeout.is_none(),
                "{poll:?}"
            );
            assert!(
                matches!(poll.actions.as_slice(), [
            MoqtTransportAction::WriteStream { stream_id, bytes, fin: true }
        ] if *stream_id == request && bytes.is_empty()),
                "{poll:?}"
            );
            assert!(!rx.is_closed() && !rx.has_unsettled_pull_streams());
        }
    }
}

#[test]
fn early_reset_replays_complete_objects_then_settles_the_counted_subgroup() {
    for mode in [ObjectMode::Opaque, ObjectMode::Media] {
        let (mut rx, mut tx) = pair();
        rx.cfg.object_mode = mode;
        let id = rx
            .send_subscribe(
                track(),
                Default::default(),
                None,
                LocationFilter::None,
                vec![],
            )
            .unwrap();
        let request = open(&mut rx, &mut tx, id);
        let alias = tx.accept_subscribe(id, &track(), None, vec![]).unwrap();
        let MoqtTransportAction::WriteStream { bytes: ok, .. } = tx.drain_actions().pop().unwrap()
        else {
            panic!("missing SUBSCRIBE_OK")
        };
        let sid = data_stream(Side::Server, 0);
        let header = SubgroupHeader {
            track_alias: alias,
            group_id: GroupId(2),
            subgroup_id_mode: SubgroupIdMode::FirstObjectId,
            publisher_priority: None,
            has_properties: true,
            end_of_group_on_fin: true,
            first_object: true,
        }
        .encode_to_bytes()
        .unwrap();
        let start = rx.now;
        let at = |n| start + Duration::from_millis(n);
        rx.handle_uni_stream_data(sid, &header, false);
        rx.handle_uni_stream_data(sid, &[6, 0], false);
        rx.set_now(at(1));
        rx.handle_uni_stream_data(sid, &[2, b'a'], false);
        rx.set_now(at(2));
        // Complete two objects. The third payload is interrupted after one byte.
        rx.handle_uni_stream_data(sid, &[b'b', 0, 0, 1, b'c', 0, 0, 2, b'd'], false);
        rx.set_now(at(3));
        let code = StreamResetErrorCode::TooFarBehind;
        rx.handle_stream_reset(sid, code);
        rx.set_now(at(4));
        rx.handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
        assert!(rx.drain_events().is_empty());
        assert_eq!(rx.inbound_uni.len(), 1);

        // One request-stream read binds the alias and declares one stream.
        rx.set_now(at(5));
        let mut response = ok.to_vec();
        response.extend_from_slice(&[0x0b, 3, 2, 1, 0]); // PUBLISH_DONE, TrackEnded, count 1
        rx.handle_bi_stream_data(request, &response, true);
        let poll = rx.poll();
        assert!(
            matches!(poll.actions.as_slice(), [
            MoqtTransportAction::WriteStream { stream_id, bytes, fin: true }
        ] if *stream_id == request && bytes.is_empty()),
            "{poll:?}"
        );
        assert!(poll.next_timeout.is_none());
        let mut events = poll.events.into_iter();
        assert!(
            matches!(events.next(), Some(MoqtSessionEvent::ServerSubscribeAccepted {
            request_id, ..
        }) if request_id == id)
        );
        for (index, payload, first, header) in
            [(6, &b"ab"[..], at(0), at(1)), (7, &b"c"[..], at(2), at(2))]
        {
            let event = events.next().unwrap();
            match mode {
                ObjectMode::Opaque => assert!(matches!(event, MoqtSessionEvent::Object {
                    request_id, event: ObjectEvent::Live {
                        object, stream_id: Some(stream), received_at, header_received_at
                    }
                } if request_id == id && stream == sid && object.location.object == ObjectId(index)
                    && object.payload == payload && (received_at, header_received_at) == (first, header))),
                ObjectMode::Media => assert!(matches!(event, MoqtSessionEvent::InboundObject {
                    request_id, object_id, payload: bytes, ..
                } if request_id == id && object_id == ObjectId(index) && bytes == payload)),
            }
        }
        if mode == ObjectMode::Opaque {
            assert!(matches!(events.next(), Some(MoqtSessionEvent::Object {
                request_id, event: ObjectEvent::Started { location: Location {
                    group: GroupId(2), object: ObjectId(8),
                }}
            }) if request_id == id));
        }
        match mode {
            ObjectMode::Opaque => assert!(matches!(events.next(), Some(MoqtSessionEvent::Object {
                request_id, event: ObjectEvent::SubgroupEnded {
                    stream_id, received_at, group: GroupId(2), subgroup: SubgroupId(6),
                    last: ObjectId(7), end_of_group_on_fin: true, reset: Some(reset)
                }
            }) if request_id == id && stream_id == sid && received_at == at(3) && reset == code)),
            ObjectMode::Media => assert!(
                matches!(events.next(), Some(MoqtSessionEvent::InboundDataReset {
                subgroup: Some((name, bound, GroupId(2), owner)), code: reset
            }) if name == track() && bound == alias && owner == id && reset == code)
            ),
        }
        assert!(matches!(events.next(), Some(MoqtSessionEvent::PublishDone {
            request_id, stream_count: 1, ..
        }) if request_id == id));
        assert!(events.next().is_none());
        assert!(!rx.is_closed() && !rx.has_unsettled_pull_streams());
    }
}

#[test]
fn early_reset_stays_bounded_and_cancellation_needs_no_stop_sending() {
    for overflow in [false, true] {
        let (mut rx, mut tx) = pair();
        rx.cfg.object_mode = ObjectMode::Opaque;
        let id = rx
            .send_server_subscribe(track(), Default::default())
            .unwrap();
        let request = open(&mut rx, &mut tx, id);
        let bytes = encode_subgroup_wire(TrackAlias(7), 4);
        for index in 0..MAX_UNRESOLVED_ALIAS_STREAMS as u64 {
            let sid = data_stream(Side::Server, index);
            rx.handle_uni_stream_data(sid, &bytes, false);
            rx.handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
        }
        assert_eq!(rx.inbound_uni.len(), MAX_UNRESOLVED_ALIAS_STREAMS);
        assert!(rx.drain_events().is_empty());
        if overflow {
            let extra = data_stream(Side::Server, MAX_UNRESOLVED_ALIAS_STREAMS as u64);
            rx.handle_uni_stream_data(extra, &bytes, false);
            assert!(matches!(
                rx.drain_actions().as_slice(),
                [MoqtTransportAction::CloseSession {
                    code: SessionErrorCode::ProtocolViolation,
                    ..
                }]
            ));
            assert!(rx.inbound_uni.is_empty());
            continue;
        }
        rx.cancel_request(id);
        assert!(rx.inbound_uni.is_empty() && rx.ignored_inbound_uni.is_empty());
        assert!(!rx.has_unsettled_pull_streams());
        assert!(rx.drain_actions().iter().all(|action| matches!(action,
            MoqtTransportAction::ResetStream { stream_id, .. } |
            MoqtTransportAction::StopSending { stream_id, .. } if *stream_id == request
        )));
    }
}

#[test]
fn early_reset_on_pending_publish_counts_even_without_a_complete_object() {
    for complete in [false, true] {
        let (mut tx, mut rx) = pair();
        rx.cfg.object_mode = ObjectMode::Opaque;
        let (id, alias) = tx.send_publish(track(), vec![], vec![]).unwrap();
        let request = open(&mut tx, &mut rx, id);
        let sid = data_stream(Side::Client, 0);
        let bytes = encode_subgroup_wire(alias, 4);
        let len = if complete {
            bytes.len()
        } else {
            bytes.len() - 1
        };
        rx.handle_uni_stream_data(sid, &bytes[..len], false);
        rx.handle_stream_reset(sid, StreamResetErrorCode::DeliveryTimeout);
        assert!(rx.drain_events().is_empty());
        rx.accept_publish(id, track(), alias);
        let events = rx.drain_events();
        if complete {
            assert!(matches!(events.as_slice(), [
                MoqtSessionEvent::Object {request_id: live, event: ObjectEvent::Live { .. }},
                MoqtSessionEvent::Object {request_id: end, event: ObjectEvent::SubgroupEnded {
                    stream_id, reset: Some(StreamResetErrorCode::DeliveryTimeout), ..
                }}
            ] if *live == id && *end == id && *stream_id == sid));
        } else {
            // RESET prevents delivery, but cannot make a known location disappear.
            assert!(
                matches!(events.as_slice(), [
                MoqtSessionEvent::Object {request_id, event: ObjectEvent::Started {
                    location: Location { group: GroupId(0), object: ObjectId(0) }
                }}
            ] if *request_id == id),
                "{events:?}"
            );
        }
        rx.handle_bi_stream_data(request, &[0x0b, 3, 2, 1, 0], true);
        assert!(matches!(rx.drain_events().as_slice(), [
            MoqtSessionEvent::PublishDone {request_id, stream_count: 1, ..}
        ] if *request_id == id));
        assert!(!rx.is_closed() && !rx.has_unsettled_pull_streams());
    }
}

#[test]
fn a_partial_live_payload_reports_its_location_once_without_emitting_an_object() {
    let (mut rx, mut tx) = pair();
    rx.cfg.object_mode = ObjectMode::Opaque;
    let id = rx
        .send_subscribe(
            track(),
            Default::default(),
            None,
            LocationFilter::None,
            vec![],
        )
        .unwrap();
    let sid = open(&mut rx, &mut tx, id);
    let reply = RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
        track_alias: TrackAlias(7),
        parameters: vec![],
        track_properties: vec![],
    })
    .encode_to_bytes()
    .unwrap();
    rx.handle_bi_stream_data(sid, &reply, false);
    rx.drain_events();
    let data = data_stream(Side::Server, 0);
    rx.handle_uni_stream_data(data, &[0x30, 7, 1, 1, 3, b'x'], false);
    let start = rx.drain_events();
    rx.handle_uni_stream_data(data, b"y", false);
    assert!(rx.drain_events().is_empty());
    rx.handle_uni_stream_data(data, b"z", false);
    assert!(
        matches!(rx.drain_events().as_slice(), [MoqtSessionEvent::Object {
        event: ObjectEvent::Live { object, .. }, ..
    }] if object.payload.as_ref() == b"xyz")
    );
    assert!(matches!(start.as_slice(), [MoqtSessionEvent::Object {
        request_id, event: ObjectEvent::Started { location: Location { group: GroupId(1), object: ObjectId(1) } }
    }] if *request_id == id));
}

#[test]
fn only_the_first_record_byte_retires_the_cache_start_deadline() {
    use moq_formats::transport::data_streams::UniStreamHeader;
    use wire_codec::WireFrame;
    let (_, mut tx, _, alias) = opaque_pair();
    let first = tx.now + Duration::from_millis(10);
    let last = first + Duration::from_millis(5);
    let object = opaque(source(4, true), 0);
    assert!(
        tx.forward_object(
            alias,
            &object,
            Default::default(),
            GroupOrder::Ascending,
            ForwardingDeadlines {
                start_by: Some(first),
                finish_by: Some(last)
            }
        )
        .unwrap()
    );
    let actions = tx.drain_actions();
    let [
        MoqtTransportAction::OpenUniDataStream {
            context,
            initial_bytes,
            ..
        },
    ] = actions.as_slice()
    else {
        panic!("{actions:?}")
    };
    let n = UniStreamHeader::peek_frame_len(initial_bytes)
        .unwrap()
        .unwrap();
    let sid = data_stream(Side::Server, 0);
    tx.register_opened_uni_stream(context, sid);
    tx.set_subgroup_prefix(sid, 3);
    tx.accepted_subgroup_bytes(sid, 3 + n);
    assert_eq!(tx.next_timeout(), Some(first));
    tx.accepted_subgroup_bytes(sid, 1);
    assert_eq!(tx.next_timeout(), Some(last));
    tx.handle_timeout(first);
    assert!(tx.writable_subgroup(sid, first));
    assert!(!tx.writable_subgroup(sid, last));
}
