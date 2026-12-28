use moq_formats::transport::data_streams::{FetchHeader, FetchRangeKind};

use super::*;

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
    let mut objects = [
        cached_fetch_object(0, 0),
        cached_fetch_object(0, 1),
        cached_fetch_object(1, 0),
        cached_fetch_object(1, 1),
    ];
    objects[0].publisher_priority = PublisherPriority(80);
    objects[2].publisher_priority = PublisherPriority(7);
    let end = Location {
        group: GroupId(1),
        object: ObjectId(1),
    };
    for (requested, resolved, expected) in [
        (
            GroupOrder::Ascending,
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
        let filter = LocationFilter::AbsoluteRange {
            start: Location::ZERO,
            end,
        };
        let id = client
            .send_fetch(track(), filter, SubscriberPriority(9), requested, vec![])
            .unwrap();
        let sid = open(&mut client, &mut server, id);
        assert!(server.fulfill_fetch(
            id,
            requested,
            Some(end),
            vec![],
            &FetchWindow::from_objects(objects.to_vec())
        ));
        let actions = server.poll().actions;
        let [
            MoqtTransportAction::WriteStream {
                stream_id,
                bytes,
                fin: false,
            },
            MoqtTransportAction::OpenUniDataStream {
                context:
                    OutboundUniContext::Fetch {
                        priority,
                        fill: None,
                        ..
                    },
                initial_bytes,
                fin: true,
            },
        ] = actions.as_slice()
        else {
            panic!("unexpected FETCH actions: {actions:?}")
        };
        assert_eq!(*stream_id, sid);
        assert_eq!(priority.subscriber, SubscriberPriority(9));
        assert_eq!(priority.order, requested);
        assert_eq!(
            priority.publisher,
            if requested == GroupOrder::Ascending {
                PublisherPriority(80)
            } else {
                PublisherPriority(7)
            }
        );
        client.handle_bi_stream_data(sid, bytes, false);
        assert!(matches!(client.poll().events.as_slice(),
            [MoqtSessionEvent::FetchAccepted { request_id, group_order, .. }]
                if *request_id == id && *group_order == resolved));
        client.handle_uni_stream_data(data_stream(Side::Server, 0), initial_bytes, true);
        let mut events = client.poll().events;
        assert!(
            matches!(events.pop(), Some(MoqtSessionEvent::FetchStreamFinished { request_id }) if request_id == id)
        );
        let delivered = events.into_iter().map(|event| match event {
            MoqtSessionEvent::InboundFetchObject {
                record:
                    FetchObjectRecord::Object {
                        group_id,
                        object_id,
                        ..
                    },
                ..
            } => (group_id.0, object_id.0),
            other => panic!("unexpected FETCH event: {other:?}"),
        });
        assert!(delivered.eq(expected));
    }
}

#[test]
fn fetch_encoding_failure_rejects_without_publishing_a_partial_stream() {
    for invalid_property in [true, false] {
        let (mut client, mut server) = pair();
        let filter = LocationFilter::None;
        let id = client
            .send_fetch(
                track(),
                filter,
                Default::default(),
                GroupOrder::Ascending,
                vec![],
            )
            .unwrap();
        let sid = open(&mut client, &mut server, id);
        let mut objects = vec![cached_fetch_object(0, 0)];
        if invalid_property {
            objects[0]
                .properties
                .push(moq_formats::loc::LocProperty::VideoFrameMarking(
                    moq_formats::loc::VideoFrameMarking {
                        temporal_layer_id: 8,
                        ..Default::default()
                    },
                ));
        } else {
            // The same absolute position cannot be serialized twice (§11.4.2).
            objects.push(cached_fetch_object(0, 0));
        }
        assert!(!server.fulfill_fetch(
            id,
            GroupOrder::Ascending,
            Some(Location::ZERO),
            vec![],
            &FetchWindow::from_objects(objects)
        ));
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
        let filter = LocationFilter::None;
        let id = client
            .send_fetch(
                track(),
                filter,
                Default::default(),
                GroupOrder::Ascending,
                vec![],
            )
            .unwrap();
        let sid = open(&mut client, &mut server, id);
        let object = cached_fetch_object(0, 0);
        server.fulfill_fetch(
            id,
            GroupOrder::Ascending,
            Some(Location::ZERO),
            vec![],
            &FetchWindow::from_objects(vec![object]),
        );
        let mut actions = server.poll().actions;
        assert_eq!(actions.len(), 2);
        if data_first {
            actions.reverse();
        }
        for action in actions {
            match action {
                MoqtTransportAction::WriteStream { bytes, fin, .. } => {
                    assert!(!fin);
                    // Other implementations can finish the response before data.
                    client.handle_bi_stream_data(sid, &bytes, true);
                    assert!(
                        matches!(client.poll().events.as_slice(), [MoqtSessionEvent::FetchAccepted { request_id, .. }] if *request_id == id)
                    );
                    assert!(client.send_request_update(id, vec![]).unwrap().is_none());
                }
                MoqtTransportAction::OpenUniDataStream {
                    initial_bytes, fin, ..
                } => {
                    let uni = data_stream(Side::Server, 0);
                    client.handle_uni_stream_data(uni, &initial_bytes, fin);
                    assert!(matches!(client.poll().events.as_slice(), [
                        MoqtSessionEvent::InboundFetchObject {track: name, record: FetchObjectRecord::Object { payload, .. }, ..},
                        MoqtSessionEvent::FetchStreamFinished {request_id},
                    ] if name == &track() && payload == b"sample".as_slice() && *request_id == id));
                }
                _ => panic!("unexpected FETCH action"),
            }
        }
    }
}

#[test]
fn initial_and_updated_fill_streams_use_distinct_request_ids() {
    let (mut client, mut server) = pair();
    let fill = |priority: Option<SubscriberPriority>| {
        let mut params = vec![MessageParameter::LocationFilter(
            LocationFilter::RelativeStart { groups: 1 },
        )];
        params.extend(priority.map(MessageParameter::SubscriberPriority));
        MessageParameter::FillParameters(params)
    };
    let subscription = client
        .send_subscribe(
            track(),
            SubscriberPriority(64),
            None,
            LocationFilter::NextObject,
            vec![fill(None)],
        )
        .unwrap();
    let sid = open(&mut client, &mut server, subscription);
    let alias = server
        .accept_subscribe(subscription, &track(), Some(Location::ZERO), vec![])
        .unwrap();
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = server.poll().actions.pop().unwrap()
    else {
        panic!()
    };
    client.handle_bi_stream_data(sid, &bytes, fin);
    client.poll();
    let update = client
        .send_request_update(
            subscription,
            vec![
                MessageParameter::SubscriberPriority(SubscriberPriority(43)),
                fill(Some(SubscriberPriority(5))),
            ],
        )
        .unwrap()
        .unwrap();
    assert_ne!(update, subscription);
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = client.poll().actions.pop().unwrap()
    else {
        panic!()
    };
    server.handle_bi_stream_data(sid, &bytes, fin);
    let events = server.drain_events();
    assert!(matches!(events.as_slice(), [
        MoqtSessionEvent::SubscriptionUpdated { request_id, update: req }
    ] if *request_id == subscription && req.request_id == update));
    server.accept_update(subscription, update, Some(Location::ZERO));
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = server.poll().actions.pop().unwrap()
    else {
        panic!()
    };
    client.handle_bi_stream_data(sid, &bytes, fin);
    client.poll();

    // Both fills are still outstanding. Completing the update's fill first
    // must not replace or complete the initial fill.
    for (index, id) in [update, subscription].into_iter().enumerate() {
        server.fulfill_fill(
            id,
            GroupOrder::Ascending,
            &FetchWindow::from_objects(vec![cached_fetch_object(0, 0)]),
        );
        let actions = server.drain_actions();
        let [
            MoqtTransportAction::OpenUniDataStream {
                context:
                    OutboundUniContext::Fetch {
                        request_id,
                        priority,
                        fill: Some(position),
                    },
                initial_bytes,
                fin: true,
            },
        ] = actions.as_slice()
        else {
            panic!("unexpected fill actions {actions:?}")
        };
        assert_eq!(*request_id, id);
        assert_eq!(position.track_alias, alias);
        assert_eq!(position.group_id, GroupId(0));
        assert_eq!(
            priority.subscriber,
            if id == update {
                SubscriberPriority(5)
            } else {
                SubscriberPriority(64)
            }
        );
        assert_eq!(&initial_bytes[..2], &[0x05, id.0 as u8]);
        client.handle_uni_stream_data(data_stream(Side::Server, index as u64), initial_bytes, true);
        let events = client.drain_events();
        assert!(
            matches!(events.as_slice(), [
            MoqtSessionEvent::InboundFetchObject {request_id: object,track: name, record: FetchObjectRecord::Object {..}, ..},
            MoqtSessionEvent::FetchStreamFinished {request_id: finished},
        ] if *object == id && *finished == id && name == &track()),
            "{events:?}"
        );
    }
    assert!(server.peer_request_active(subscription));
}

fn descending_properties() -> Vec<RawKeyValuePair> {
    vec![
        RawKeyValuePair::even(
            TrackPropertySummary::DEFAULT_PUBLISHER_GROUP_ORDER,
            u8::from(GroupOrder::Descending).into(),
        )
        .unwrap(),
    ]
}

// §11.4.1.1: the first group is absolute. The second group is 9 ± (3 + 1);
// both directions yield valid coordinates, so a successful parse isn't enough.
fn two_group_fill(id: RequestId) -> [u8; 11] {
    assert!(id.0 < 128);
    [0x05, id.0 as u8, 0x1c, 9, 0, 32, 0, 0x0c, 3, 0, 0]
}

fn pending_ordered_fill(
    live: Option<GroupOrder>,
    nested: Option<GroupOrder>,
) -> (MoqtSessionEngine, RequestId, StreamId, Bytes) {
    let (mut client, mut server) = pair();
    let id = client
        .send_subscribe(
            track(),
            Default::default(),
            live,
            LocationFilter::None,
            vec![MessageParameter::FillParameters(
                nested
                    .into_iter()
                    .map(MessageParameter::GroupOrder)
                    .collect(),
            )],
        )
        .unwrap();
    let sid = open(&mut client, &mut server, id);
    server
        .accept_subscribe(
            id,
            &track(),
            Some(Location {
                group: GroupId(13),
                object: ObjectId(0),
            }),
            descending_properties(),
        )
        .unwrap();
    let Some(MoqtTransportAction::WriteStream { bytes, .. }) = server.drain_actions().pop() else {
        panic!("missing SUBSCRIBE_OK")
    };
    (client, id, sid, bytes)
}

fn assert_fill_groups(client: &mut MoqtSessionEngine, id: RequestId, last: u64) {
    let events = client.drain_events();
    assert!(
        matches!(events.as_slice(), [
        MoqtSessionEvent::InboundFetchObject { record: FetchObjectRecord::Object { group_id: GroupId(9), .. }, .. },
        MoqtSessionEvent::InboundFetchObject { record: FetchObjectRecord::Object { group_id, .. }, .. },
        MoqtSessionEvent::FetchStreamFinished { request_id },
    ] if *group_id == GroupId(last) && *request_id == id),
        "{events:?}"
    );
}

#[test]
fn initial_fill_and_updates_inherit_only_the_effective_live_order() {
    use GroupOrder::{Ascending, Descending};
    for (live, nested, first, later) in [
        (None, None, 5, 5),
        (Some(Ascending), None, 13, 13),
        (None, Some(Ascending), 13, 5),
        (Some(Ascending), Some(Descending), 5, 13),
    ] {
        let (mut client, id, sid, ok) = pending_ordered_fill(live, nested);
        let explicit = live.is_some() || nested.is_some();
        if explicit {
            client.handle_uni_stream_data(data_stream(Side::Server, 0), &two_group_fill(id), true);
            assert_fill_groups(&mut client, id, first);
        }
        client.handle_bi_stream_data(sid, &ok, false);
        assert!(matches!(
            client.drain_events().as_slice(),
            [MoqtSessionEvent::ServerSubscribeAccepted { .. }]
        ));
        if !explicit {
            client.handle_uni_stream_data(data_stream(Side::Server, 0), &two_group_fill(id), true);
            assert_fill_groups(&mut client, id, first);
        }
        let update = client
            .send_request_update(id, vec![MessageParameter::FillParameters(vec![])])
            .unwrap()
            .unwrap();
        client.handle_uni_stream_data(data_stream(Side::Server, 1), &two_group_fill(update), true);
        assert_fill_groups(&mut client, update, later);
    }
}

#[test]
fn early_fill_preserves_read_times_and_the_first_terminal_signal_until_subscribe_ok() {
    for reset in [false, true] {
        let (mut client, id, sid, ok) = pending_ordered_fill(None, None);
        client.cfg.object_mode = ObjectMode::Opaque;
        let wire = two_group_fill(id);
        let stream = data_stream(Side::Server, 0);
        let first = client.now;
        let second = first + Duration::from_millis(5);
        client.handle_uni_stream_data(stream, &wire[..4], false);
        client.set_now(second);
        client.handle_uni_stream_data(stream, &wire[4..], !reset);
        if reset {
            // A RESET commits complete records only, even before the reply.
            client.handle_uni_stream_data(stream, &[0x0c], false);
        }
        client.handle_stream_reset(stream, StreamResetErrorCode::InternalError);
        assert!(client.drain_events().is_empty());
        client.set_now(second + Duration::from_secs(1));
        client.handle_bi_stream_data(sid, &ok, false);
        let mut events = client.drain_events();
        let end = if reset {
            MoqtSessionEvent::FillAborted {
                request_id: id,
                subscription: id,
            }
        } else {
            MoqtSessionEvent::FetchStreamFinished { request_id: id }
        };
        assert_eq!(events.pop(), Some(end));
        assert!(
            matches!(events.as_slice(), [
            MoqtSessionEvent::ServerSubscribeAccepted { .. },
            MoqtSessionEvent::Object { event: ObjectEvent::Fetched { record: FetchObjectRecord::Object { group_id: GroupId(9), .. }, received_at: a, .. }, .. },
            MoqtSessionEvent::Object { event: ObjectEvent::Fetched { record: FetchObjectRecord::Object { group_id: GroupId(5), .. }, received_at: b, .. }, .. },
        ] if (*a, *b) == (first, second)),
            "{events:?}"
        );
        assert!(client.inbound_uni.is_empty() && client.inbound_fetches.is_empty());
    }
}

#[test]
fn a_header_only_fill_reports_fin_or_reset_before_subscribe_ok() {
    for reset in [false, true] {
        let (mut client, id, sid, ok) = pending_ordered_fill(None, None);
        let stream = data_stream(Side::Server, 0);
        client.handle_uni_stream_data(stream, &two_group_fill(id)[..2], false);
        assert!(client.drain_events().is_empty());
        let expected = if reset {
            client.handle_stream_reset(stream, StreamResetErrorCode::InternalError);
            MoqtSessionEvent::FillAborted {
                request_id: id,
                subscription: id,
            }
        } else {
            client.handle_uni_stream_data(stream, &[], true);
            MoqtSessionEvent::FetchStreamFinished { request_id: id }
        };
        assert_eq!(client.drain_events(), [expected]);
        assert!(client.inbound_uni.is_empty() && client.inbound_fetches.is_empty());
        client.handle_bi_stream_data(sid, &ok, false);
        assert!(matches!(
            client.drain_events().as_slice(),
            [MoqtSessionEvent::ServerSubscribeAccepted { .. }]
        ));
    }
}

#[test]
fn publish_supplies_the_fill_order_without_waiting_for_another_response() {
    let (mut tx, mut rx) = pair();
    let (id, _) = tx
        .send_publish(
            track(),
            vec![
                MessageParameter::LargestObject(Location {
                    group: GroupId(9),
                    object: ObjectId(0),
                }),
                MessageParameter::FillParameters(vec![]),
            ],
            descending_properties(),
        )
        .unwrap();
    open(&mut tx, &mut rx, id);
    rx.handle_uni_stream_data(data_stream(Side::Client, 0), &two_group_fill(id), true);
    assert_fill_groups(&mut rx, id, 5);
}

#[test]
fn cancelling_an_early_fill_releases_its_buffer_and_never_replays_it() {
    for ended in [false, true] {
        let (mut client, id, sid, ok) = pending_ordered_fill(None, None);
        let stream = data_stream(Side::Server, 0);
        client.handle_uni_stream_data(stream, &two_group_fill(id), ended);
        assert!(client.cancel_fill(id));
        assert!(client.inbound_fetches.is_empty() && client.inbound_uni.is_empty());
        let actions = client.drain_actions();
        if ended {
            assert!(actions.is_empty());
        } else {
            assert!(matches!(actions.as_slice(), [
                MoqtTransportAction::StopSending { stream_id, code: StreamResetErrorCode::Cancelled }
            ] if *stream_id == stream));
            client.handle_uni_stream_data(stream, &[], true);
        }
        client.handle_bi_stream_data(sid, &ok, false);
        assert!(matches!(
            client.drain_events().as_slice(),
            [MoqtSessionEvent::ServerSubscribeAccepted { .. }]
        ));
        assert!(client.ignored_inbound_uni.is_empty());
    }
}

#[test]
fn deferred_fills_share_the_unresolved_stream_budget_with_subgroups() {
    let (mut client, id, _, _) = pending_ordered_fill(None, None);
    client.handle_uni_stream_data(data_stream(Side::Server, 0), &two_group_fill(id), true);
    let subgroup = encode_subgroup_wire(TrackAlias(99), 8);
    for index in 1..=MAX_UNRESOLVED_ALIAS_STREAMS {
        assert!(!client.is_closed());
        client.handle_uni_stream_data(data_stream(Side::Server, index as u64), &subgroup, true);
    }
    assert!(client.is_closed());
    assert!(client.inbound_uni.is_empty() && client.inbound_fetches.is_empty());

    let (mut client, id, _, _) = pending_ordered_fill(None, None);
    let stream = data_stream(Side::Server, 0);
    let mut bytes = two_group_fill(id).to_vec();
    bytes.resize(2 + MAX_UNRESOLVED_ALIAS_STREAM_BYTES, 0);
    client.handle_uni_stream_data(stream, &bytes, false);
    assert!(!client.is_closed());
    client.handle_uni_stream_data(stream, &[0], false);
    assert!(matches!(
        client.drain_actions().as_slice(),
        [MoqtTransportAction::CloseSession {
            code: SessionErrorCode::ProtocolViolation,
            ..
        }]
    ));
}

#[test]
fn a_fetch_can_use_the_full_vi64_coordinate_range() {
    let (mut client, mut server) = pair();
    let end = Location {
        group: GroupId(u64::MAX),
        object: ObjectId(1 << 62),
    };
    let id = client
        .send_fetch(
            track(),
            LocationFilter::AbsoluteRange { start: end, end },
            Default::default(),
            GroupOrder::Ascending,
            vec![],
        )
        .unwrap();
    let sid = open(&mut client, &mut server, id);
    assert!(server.fulfill_fetch(
        id,
        GroupOrder::Ascending,
        Some(end),
        vec![],
        &FetchWindow::from_objects(vec![cached_fetch_object(end.group.0, end.object.0)])
    ));
    for action in server.drain_actions() {
        match action {
            MoqtTransportAction::WriteStream { bytes, fin, .. } => {
                client.handle_bi_stream_data(sid, &bytes, fin)
            }
            MoqtTransportAction::OpenUniDataStream {
                initial_bytes, fin, ..
            } => client.handle_uni_stream_data(data_stream(Side::Server, 0), &initial_bytes, fin),
            _ => panic!("unexpected FETCH action"),
        }
    }
    let events = client.drain_events();
    assert!(
        matches!(events.as_slice(), [
        MoqtSessionEvent::FetchAccepted {largest_object: Some(largest), ..},
        MoqtSessionEvent::InboundFetchObject {record:FetchObjectRecord::Object {group_id,object_id,..},..},
        MoqtSessionEvent::FetchStreamFinished {..},
    ] if *largest == end && *group_id == end.group && *object_id == end.object),
        "{events:?}"
    );
}

#[test]
fn malformed_publish_done_ends_sibling_fetch_without_resetting_its_own_request() {
    for direct_publish in [false, true] {
        let (mut publisher, mut subscriber) = pair();
        let (id, sid) = if direct_publish {
            let (id, alias) = publisher.send_publish(track(), vec![], vec![]).unwrap();
            let sid = open(&mut publisher, &mut subscriber, id);
            subscriber.accept_publish(id, track(), alias);
            subscriber.drain_actions();
            (id, sid)
        } else {
            std::mem::swap(&mut subscriber, &mut publisher);
            let id = subscriber
                .send_server_subscribe(track(), Default::default())
                .unwrap();
            let sid = open(&mut subscriber, &mut publisher, id);
            publisher
                .accept_subscribe(id, &track(), None, vec![])
                .unwrap();
            let MoqtTransportAction::WriteStream { bytes, .. } =
                publisher.drain_actions().pop().unwrap()
            else {
                panic!("missing SUBSCRIBE_OK")
            };
            subscriber.handle_bi_stream_data(sid, &bytes, false);
            subscriber.drain_events();
            (id, sid)
        };
        let fetch = subscriber
            .send_fetch(
                track(),
                LocationFilter::None,
                Default::default(),
                GroupOrder::Ascending,
                vec![],
            )
            .unwrap();
        let fetch_sid = StreamId::new(
            if direct_publish {
                Side::Server
            } else {
                Side::Client
            },
            Dir::Bi,
            fetch.0 / 2,
        );
        subscriber.drain_actions();
        subscriber.register_opened_bi_stream(fetch, fetch_sid);
        // A malformed track must terminate immediately, regardless of the
        // advertised count. The original request still completes by FIN.
        subscriber.handle_bi_stream_data(sid, &[0x0b, 3, 0x12, 1, 0], true);
        let poll = subscriber.poll();
        assert_eq!(poll.events.len(), 2, "{poll:?}");
        assert!(poll.events.contains(&MoqtSessionEvent::PublishDone {
            request_id: id,
            status_code: PublishDoneCode::MalformedTrack,
            stream_count: 1,
        }));
        assert!(poll.events.iter().any(|event| matches!(event,
            MoqtSessionEvent::RequestRejected {
                request_id, error_code: RequestErrorCode::MalformedTrack, ..
            } if *request_id == fetch
        )));
        assert!(poll.actions.contains(&MoqtTransportAction::StopSending {
            stream_id: fetch_sid,
            code: StreamResetErrorCode::MalformedTrack,
        }));
        let terminal: Vec<_> = poll
            .actions
            .into_iter()
            .filter(|action| {
                matches!(action,
                    MoqtTransportAction::WriteStream { stream_id, .. } |
                    MoqtTransportAction::ResetStream { stream_id, .. } |
                    MoqtTransportAction::StopSending { stream_id, .. } if *stream_id == sid
                )
            })
            .collect();
        assert_eq!(
            terminal,
            [MoqtTransportAction::WriteStream {
                stream_id: sid,
                bytes: Bytes::new(),
                fin: true,
            }]
        );
        assert!(!subscriber.is_closed());
        assert!(!subscriber.has_draining_subscriptions());
    }
}

fn open_object_fetch(
    client: &mut MoqtSessionEngine,
    server: &mut MoqtSessionEngine,
    order: GroupOrder,
) -> (RequestId, StreamId) {
    let id = client
        .send_fetch(
            track(),
            LocationFilter::None,
            Default::default(),
            order,
            vec![],
        )
        .unwrap();
    (id, open(client, server, id))
}

fn relay_record(group: u64, object: u64, subgroup: Option<u64>) -> (FetchObjectRecord, Bytes) {
    // Both the unknown key and its integer value use a legal non-minimal width.
    let pair = RawKeyValuePair::even(0x60, 6).unwrap();
    (
        FetchObjectRecord::Object {
            group_id: GroupId(group),
            object_id: ObjectId(object),
            subgroup_id: subgroup.map(SubgroupId),
            publisher_priority: PublisherPriority(33),
            properties: vec![LocProperty::Unknown(pair)],
            payload: Bytes::from_static(b"sample"),
        },
        Bytes::from_static(&[0x80, 0x60, 0x80, 6]),
    )
}

#[test]
fn object_fetch_preserves_descending_gaps_end_markers_and_property_octets() {
    let (mut client, mut server) = pair();
    client.cfg.object_mode = ObjectMode::Opaque;
    let order = GroupOrder::Descending;
    let (id, sid) = open_object_fetch(&mut client, &mut server, order);
    let largest = Some(Location {
        group: GroupId(3),
        object: ObjectId(0),
    });
    let gap = |kind, end| {
        (
            FetchObjectRecord::EndOfRange {
                kind,
                end: Location {
                    group: GroupId(2),
                    object: ObjectId(end),
                },
            },
            Bytes::new(),
        )
    };
    // A relay must not interpret an application key as a LOC timescale.
    let mut first = relay_record(3, 0, None);
    let FetchObjectRecord::Object { properties, .. } = &mut first.0 else {
        unreachable!()
    };
    properties[0] =
        LocProperty::Unknown(RawKeyValuePair::even(LocProperty::ID_TIMESCALE, 0).unwrap());
    first.1 = Bytes::from_static(&[0x80, 8, 0x80, 0]);
    let records = [
        first,
        (FetchObjectRecord::EndOfTrack, Bytes::new()),
        gap(FetchRangeKind::Unknown, 0),
        gap(FetchRangeKind::TimedOut, 2),
        gap(FetchRangeKind::Gone, 3),
        gap(FetchRangeKind::NonExistent, 4),
        relay_record(2, 5, Some(8)),
        relay_record(2, 6, Some(3)),
        (FetchObjectRecord::EndOfGroup, Bytes::new()),
    ];
    let properties = vec![RawKeyValuePair::odd(0x61, Bytes::from_static(b"track")).unwrap()];
    assert!(server.accept_object_fetch(
        id,
        order,
        largest,
        properties.clone(),
        &records,
        Default::default()
    ));
    assert!(!server.accept_object_fetch(id, order, largest, vec![], &records, Default::default()));
    let actions = server.drain_actions();
    let [
        MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: false,
        },
        MoqtTransportAction::OpenUniDataStream {
            context: OutboundUniContext::Fetch { request_id, .. },
            initial_bytes,
            fin: true,
        },
    ] = actions.as_slice()
    else {
        panic!("unexpected FETCH actions {actions:?}")
    };
    assert_eq!((*stream_id, *request_id), (sid, id));
    client.handle_bi_stream_data(sid, bytes, false);
    assert_eq!(
        client.drain_events(),
        [MoqtSessionEvent::FetchAccepted {
            request_id: id,
            group_order: order,
            largest_object: largest,
            track_properties: properties,
        }]
    );
    let stream = data_stream(Side::Server, 0);
    for byte in initial_bytes {
        client.handle_uni_stream_data(stream, std::slice::from_ref(byte), false);
    }
    client.handle_uni_stream_data(stream, &[], true);
    let mut expected: Vec<_> = records
        .into_iter()
        .map(|(record, raw_properties)| MoqtSessionEvent::Object {
            request_id: id,
            event: ObjectEvent::Fetched {
                record,
                raw_properties,
                received_at: client.now,
            },
        })
        .collect();
    expected.push(MoqtSessionEvent::FetchStreamFinished { request_id: id });
    assert_eq!(client.drain_events(), expected);
    assert!(!client.has_unsettled_pull_streams());
    assert!(server.peer_request_active(id));
    server.notify_fetch_finished(id);
    assert!(server.outbound_fetches.is_empty());
    assert!(!server.peer_request_active(id));
    assert!(server.has_queued_delivery_actions());
    assert!(
        matches!(server.drain_actions().as_slice(), [MoqtTransportAction::WriteStream {stream_id, bytes, fin: true}] if *stream_id == sid && bytes.is_empty())
    );
    client.handle_bi_stream_data(sid, &[], true);
    assert!(!client.local.contains(id));
}

#[test]
fn object_fetch_rejects_invalid_batches_and_track_properties_on_only_the_request() {
    let (mut client, mut server) = pair();
    let order = GroupOrder::Ascending;
    let record = relay_record(0, 0, Some(0));
    let mut mismatch = relay_record(0, 1, None);
    mismatch.1 = Bytes::from_static(&[0x60, 7]);
    for (properties, tail, code) in [
        (vec![], record.clone(), RequestErrorCode::InternalError),
        (vec![], mismatch, RequestErrorCode::InternalError),
        (
            vec![RawKeyValuePair::even(TrackPropertySummary::DYNAMIC_GROUPS, 1).unwrap(); 2],
            relay_record(0, 1, None),
            RequestErrorCode::MalformedTrack,
        ),
        (
            vec![RawKeyValuePair::even(0x4000, 1).unwrap()],
            relay_record(0, 1, None),
            RequestErrorCode::UnsupportedExtension,
        ),
        (
            vec![RawKeyValuePair::odd(0x61, vec![0; u16::MAX as usize]).unwrap()],
            relay_record(0, 1, None),
            RequestErrorCode::ExcessiveLoad,
        ),
    ] {
        let (id, sid) = open_object_fetch(&mut client, &mut server, order);
        assert!(!server.accept_object_fetch(
            id,
            order,
            None,
            properties,
            &[record.clone(), tail],
            Default::default()
        ));
        let actions = server.drain_actions();
        let [
            MoqtTransportAction::WriteStream {
                stream_id,
                bytes,
                fin: true,
            },
        ] = actions.as_slice()
        else {
            panic!("expected one REQUEST_ERROR, got {actions:?}")
        };
        assert_eq!(*stream_id, sid);
        client.handle_bi_stream_data(sid, bytes, true);
        assert!(matches!(client.drain_events().as_slice(),
            [MoqtSessionEvent::RequestRejected { request_id, error_code, .. }]
                if *request_id == id && *error_code == code));
        assert!(!server.peer_request_active(id));
        assert!(server.outbound_fetches.is_empty());
        assert!(!server.is_closed() && !client.is_closed());
    }
}

#[test]
fn empty_object_fetch_fin_and_cancellation_follow_the_original_request() {
    let (mut client, mut server) = pair();
    let order = GroupOrder::Ascending;
    let (cancelled, sid) = open_object_fetch(&mut client, &mut server, order);
    server.notify_stream_stopped(sid);
    assert!(!server.accept_object_fetch(cancelled, order, None, vec![], &[], Default::default()));
    assert!(server.outbound_fetches.is_empty());
    server.poll();

    let filter = LocationFilter::AbsoluteRange {
        start: Location::ZERO,
        end: Location::ZERO,
    };
    let id = client
        .send_fetch(track(), filter, Default::default(), order, vec![])
        .unwrap();
    let sid = open(&mut client, &mut server, id);
    assert!(server.accept_object_fetch(id, order, None, vec![], &[], Default::default()));
    let actions = server.drain_actions();
    let [
        MoqtTransportAction::WriteStream { fin: false, .. },
        MoqtTransportAction::OpenUniDataStream {
            initial_bytes,
            fin: true,
            ..
        },
    ] = actions.as_slice()
    else {
        panic!("unexpected empty FETCH actions {actions:?}")
    };
    assert_eq!(
        UniStreamHeader::decode_exact(initial_bytes.clone()).unwrap(),
        UniStreamHeader::Fetch(FetchHeader { request_id: id })
    );
    server.notify_stream_stopped(sid);
    let cancelled = server.drain_actions();
    assert!(cancelled.contains(&MoqtTransportAction::CancelFetch { request_id: id }));
    assert!(cancelled.contains(&MoqtTransportAction::ResetStream {
        stream_id: sid,
        code: StreamResetErrorCode::Cancelled,
    }));
    assert!(server.outbound_fetches.is_empty());
    server.notify_fetch_finished(id);
    assert!(server.poll().actions.is_empty());
}

#[test]
fn queued_streams_share_the_fetch_byte_limit_before_the_driver_polls() {
    let (mut client, mut server) = pair();
    let order = GroupOrder::Ascending;
    let (id, sid) = open_object_fetch(&mut client, &mut server, order);
    let bytes = Bytes::from(vec![0; MAX_QUEUED_STREAM_BYTES / MAX_PENDING_STREAMS]);
    let busy = MoqtTransportAction::WriteStream {
        stream_id: data_stream(Side::Server, 0),
        bytes,
        fin: false,
    };
    server
        .pending_actions
        .extend(std::iter::repeat_n(busy, MAX_PENDING_STREAMS));
    assert!(!server.accept_object_fetch(
        id,
        order,
        Some(Location::ZERO),
        vec![],
        &[relay_record(0, 0, None)],
        Default::default()
    ));
    let actions = server.drain_actions();
    assert_eq!(actions.len(), MAX_PENDING_STREAMS + 1);
    let MoqtTransportAction::WriteStream {
        stream_id,
        bytes,
        fin: true,
    } = actions.last().unwrap()
    else {
        panic!("missing overload response")
    };
    assert_eq!(*stream_id, sid);
    client.handle_bi_stream_data(sid, bytes, true);
    assert!(matches!(client.drain_events().as_slice(),
        [MoqtSessionEvent::RequestRejected {
            request_id, error_code: RequestErrorCode::ExcessiveLoad, retry_after: Some(_), ..
        }] if *request_id == id));
    assert!(server.outbound_fetches.is_empty());
    assert!(!server.is_closed());
}

#[test]
fn object_fill_failure_resets_after_the_header_and_leaves_the_subscription_active() {
    for valid in [false, true] {
        let (mut client, mut server) = pair();
        let order = GroupOrder::Ascending;
        let id = client
            .send_server_subscribe(track(), Default::default())
            .unwrap();
        let sid = open(&mut client, &mut server, id);
        let mut records = vec![relay_record(0, 0, Some(7))];
        assert!(!server.fulfill_object_fill(id, order, &records, Default::default()));
        server
            .accept_subscribe(id, &track(), Some(Location::ZERO), vec![])
            .unwrap();
        let MoqtTransportAction::WriteStream { bytes, fin, .. } =
            server.drain_actions().pop().unwrap()
        else {
            panic!("missing SUBSCRIBE_OK")
        };
        client.handle_bi_stream_data(sid, &bytes, fin);
        client.drain_events();
        if !valid {
            records.push((
                FetchObjectRecord::EndOfGroup,
                Bytes::from_static(&[0x60, 6]),
            ));
        }
        assert_eq!(
            server.fulfill_object_fill(id, order, &records, Default::default()),
            valid
        );
        assert!(!server.fulfill_object_fill(id, order, &records, Default::default()));
        let actions = server.drain_actions();
        let [
            MoqtTransportAction::OpenUniDataStream {
                context: OutboundUniContext::Fetch { request_id, .. },
                initial_bytes,
                fin,
            },
        ] = actions.as_slice()
        else {
            panic!("unexpected fill actions {actions:?}")
        };
        assert_eq!((*request_id, *fin), (id, valid));
        let stream = data_stream(Side::Server, 0);
        client.handle_uni_stream_data(stream, initial_bytes, *fin);
        if valid {
            let (record, raw_properties) = records.pop().unwrap();
            assert_eq!(
                client.drain_events(),
                [
                    MoqtSessionEvent::InboundFetchObject {
                        request_id: id,
                        track: track(),
                        record,
                        raw_properties,
                    },
                    MoqtSessionEvent::FetchStreamFinished { request_id: id },
                ]
            );
        } else {
            assert_eq!(
                UniStreamHeader::decode_exact(initial_bytes.clone()).unwrap(),
                UniStreamHeader::Fetch(FetchHeader { request_id: id })
            );
            client.handle_stream_reset(stream, StreamResetErrorCode::InternalError);
            assert_eq!(
                client.drain_events(),
                [MoqtSessionEvent::FillAborted {
                    request_id: id,
                    subscription: id
                }]
            );
        }
        server.notify_fetch_finished(id);
        assert!(server.outbound_fetches.is_empty());
        assert!(server.peer_request_active(id));
        assert!(
            client
                .send_request_update(id, vec![MessageParameter::Paused(true)])
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn publish_done_waits_for_the_promised_fill_even_if_the_upstream_is_still_pending() {
    let (mut client, mut server) = pair();
    let id = client
        .send_server_subscribe(track(), Default::default())
        .unwrap();
    let sid = open(&mut client, &mut server, id);
    server
        .accept_subscribe(id, &track(), Some(Location::ZERO), vec![])
        .unwrap();
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = server.drain_actions().pop().unwrap()
    else {
        panic!("missing SUBSCRIBE_OK")
    };
    client.handle_bi_stream_data(sid, &bytes, fin);
    client.drain_events();
    server.finish_subscription(id, PublishDoneCode::TrackEnded);
    assert!(!server.fulfill_object_fill(
        id,
        GroupOrder::Ascending,
        &[relay_record(0, 0, None)],
        Default::default()
    ));
    let actions = server.drain_actions();
    let [
        MoqtTransportAction::OpenUniDataStream {
            context,
            initial_bytes,
            fin: false,
        },
    ] = actions.as_slice()
    else {
        panic!("PUBLISH_DONE overtook the fill: {actions:?}")
    };
    let stream = data_stream(Side::Server, 0);
    server.note_outbound_stream(context, stream);
    server.register_opened_uni_stream(context, stream);
    assert!(server.drain_actions().is_empty());
    client.handle_uni_stream_data(stream, initial_bytes, false);
    server.end_outbound_stream(stream);
    server.notify_fetch_finished(id);
    let actions = server.drain_actions();
    let [
        MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: true,
        },
    ] = actions.as_slice()
    else {
        panic!("missing PUBLISH_DONE: {actions:?}")
    };
    assert_eq!(*stream_id, sid);
    // Independent delivery lets PUBLISH_DONE beat the reset to the client.
    client.handle_bi_stream_data(sid, bytes, true);
    assert!(client.drain_events().is_empty());
    client.handle_stream_reset(stream, StreamResetErrorCode::InternalError);
    assert_eq!(
        client.drain_events(),
        [
            MoqtSessionEvent::FillAborted {
                request_id: id,
                subscription: id
            },
            MoqtSessionEvent::PublishDone {
                request_id: id,
                status_code: PublishDoneCode::TrackEnded,
                stream_count: 1
            },
        ]
    );
    assert!(server.outbound_fetches.is_empty());
    assert!(!server.peer_request_active(id));
    assert!(!client.has_unsettled_pull_streams());
}

#[test]
fn a_half_closed_fetch_can_still_stop_the_in_flight_response() {
    let (mut client, mut server) = pair();
    let order = GroupOrder::Ascending;
    let id = client
        .send_fetch(
            track(),
            LocationFilter::None,
            Default::default(),
            order,
            vec![],
        )
        .unwrap();
    let sid = deliver_request(&mut client, &mut server, id, true);
    assert_eq!(server.poll().events.len(), 1);
    assert!(server.accept_object_fetch(id, order, None, vec![], &[], Default::default()));
    let actions = server.drain_actions();
    assert!(matches!(
        actions.as_slice(),
        [
            MoqtTransportAction::WriteStream { .. },
            MoqtTransportAction::OpenUniDataStream { .. }
        ]
    ));
    server.notify_stream_stopped(sid);
    let actions = server.drain_actions();
    assert!(actions.contains(&MoqtTransportAction::CancelFetch { request_id: id }));
    assert!(server.outbound_fetches.is_empty());
    assert!(!server.peer_request_active(id));
    server.notify_fetch_finished(id);
    assert!(server.drain_actions().is_empty());
}

#[test]
fn a_stopped_fetch_data_stream_resets_its_request_once() {
    let (mut client, mut server) = pair();
    let order = GroupOrder::Ascending;
    let (id, sid) = open_object_fetch(&mut client, &mut server, order);
    assert!(server.accept_object_fetch(id, order, None, vec![], &[], Default::default()));
    server.drain_actions();
    server.notify_fetch_stopped(id);
    server.notify_stream_stopped(sid);
    let poll = server.poll();
    assert!(
        matches!(poll.events.as_slice(), [MoqtSessionEvent::RequestCancelled { request_id }] if *request_id == id)
    );
    assert!(poll.actions.contains(&MoqtTransportAction::ResetStream {
        stream_id: sid,
        code: StreamResetErrorCode::Cancelled
    }));
    assert!(!server.peer_request_active(id));
    assert!(server.outbound_fetches.is_empty());
}

#[test]
fn unsupported_fetch_update_aborts_the_data_without_resetting_the_session() {
    use wire_codec::WireEncode;
    let (mut client, mut server) = pair();
    let order = GroupOrder::Ascending;
    let (id, sid) = open_object_fetch(&mut client, &mut server, order);
    assert!(server.accept_object_fetch(id, order, None, vec![], &[], Default::default()));
    server.drain_actions();
    let update = RequestStreamMessage::RequestUpdate(RequestUpdateMessage {
        request_id: RequestId(2),
        parameters: vec![],
    })
    .encode_to_bytes()
    .unwrap();
    server.handle_bi_stream_data(sid, &update, true);
    let poll = server.poll();
    assert!(!server.is_closed(), "{poll:?}");
    assert!(
        poll.actions
            .contains(&MoqtTransportAction::CancelFetch { request_id: id })
    );
    assert!(poll.actions.iter().any(|action| matches!(action, MoqtTransportAction::WriteStream {
        stream_id, bytes, fin: true,
    } if *stream_id == sid && matches!(RequestStreamMessage::decode_exact(bytes.clone()).unwrap(),
        RequestStreamMessage::RequestError(error) if error.error_code == RequestErrorCode::NotSupported))));
    assert!(!server.peer_request_active(id));
}

#[test]
fn malformed_history_withdraws_queued_bytes_and_never_reopens_an_accepted_stream() {
    use wire_codec::WireEncode;

    for fill in [false, true] {
        for handed_off in [false, true] {
            let (mut client, mut server) = pair();
            let order = GroupOrder::Ascending;
            let records = [relay_record(0, 0, None)];
            let (id, sid) = if fill {
                let id = client
                    .send_server_subscribe(track(), Default::default())
                    .unwrap();
                let sid = open(&mut client, &mut server, id);
                server
                    .accept_subscribe(id, &track(), Some(Location::ZERO), vec![])
                    .unwrap();
                assert!(server.fulfill_object_fill(id, order, &records, Default::default()));
                (id, sid)
            } else {
                let (id, sid) = open_object_fetch(&mut client, &mut server, order);
                assert!(server.accept_object_fetch(
                    id,
                    order,
                    Some(Location::ZERO),
                    vec![],
                    &records,
                    Default::default()
                ));
                (id, sid)
            };
            if handed_off {
                server.drain_actions();
            }
            assert!(server.has_outbound_fetch(id));
            server.fail_malformed_fetch(id);
            server.fail_malformed_fetch(id);
            let actions = server.drain_actions();
            if handed_off {
                assert_eq!(actions, [MoqtTransportAction::FailFetch { request_id: id }]);
            } else {
                let header = FetchHeader { request_id: id }.encode_to_bytes().unwrap();
                assert!(
                    matches!(
                        actions.as_slice(),
                        [.., MoqtTransportAction::WriteStream { fin: false, .. },
                         MoqtTransportAction::OpenUniDataStream { initial_bytes, fin: false, .. }]
                         if *initial_bytes == header
                    ),
                    "{actions:?}"
                );
            }
            assert_eq!(
                server.fetch_reset_code(id),
                Some(StreamResetErrorCode::MalformedTrack)
            );
            server.notify_fetch_finished(id);
            server.fail_malformed_fetch(id);
            assert!(!server.has_outbound_fetch(id));
            let terminal = server.drain_actions();
            if fill {
                assert!(terminal.is_empty());
                assert!(server.peer_request_active(id));
            } else {
                assert!(matches!(terminal.as_slice(),
                     [MoqtTransportAction::WriteStream { stream_id, bytes, fin: true }]
                     if *stream_id == sid && bytes.is_empty()));
            }
        }
    }
}

#[test]
fn cached_history_starts_each_record_separately_and_only_fin_proves_a_trailing_gap() {
    use wire_codec::WireEncode;
    for fin_accepted in [false, true] {
        let (mut client, mut server) = pair();
        let order = GroupOrder::Ascending;
        let (id, _) = open_object_fetch(&mut client, &mut server, order);
        let first = server.now + Duration::from_millis(3);
        let second = first + Duration::from_millis(8);
        let fin = second + Duration::from_millis(6);
        let deadlines = FetchDeadlines {
            start_by: vec![Some(first), Some(second)],
            fin_by: Some(fin),
        };
        let records = [relay_record(0, 0, None), relay_record(0, 1, None)];
        assert!(server.accept_object_fetch(id, order, None, vec![], &records, deadlines));
        let actions = server.drain_actions();
        let Some(MoqtTransportAction::OpenUniDataStream { initial_bytes, .. }) = actions.last()
        else {
            panic!("{actions:?}")
        };
        let n = FetchHeader { request_id: id }
            .encode_to_bytes()
            .unwrap()
            .len();
        server.set_fetch_prefix(id, 3);
        server.accepted_fetch_bytes(id, n + 3);
        assert_eq!(server.next_timeout(), Some(first));
        server.accepted_fetch_bytes(id, 1);
        assert_eq!(server.next_timeout(), Some(second));
        server.handle_timeout(first);
        assert!(server.writable_fetch(id, first));
        server.accepted_fetch_bytes(id, initial_bytes.len() - n - 1);
        assert_eq!(server.next_timeout(), Some(fin));
        if fin_accepted {
            server.accepted_fetch_fin(id);
        }
        server.handle_timeout(fin);
        assert_eq!(server.next_timeout(), None);
        if fin_accepted {
            assert!(server.drain_actions().is_empty());
        } else {
            assert_eq!(
                server.drain_actions(),
                [MoqtTransportAction::FailFetch { request_id: id }]
            );
            assert_eq!(
                server.fetch_reset_code(id),
                Some(StreamResetErrorCode::InternalError)
            );
        }
        server.notify_fetch_finished(id);
        assert!(!server.has_outbound_fetch(id));
    }
}

#[test]
fn a_cached_empty_response_must_not_report_expired_absence_as_success() {
    use wire_codec::WireEncode;
    let (mut client, mut server) = pair();
    let order = GroupOrder::Ascending;
    let (id, _) = open_object_fetch(&mut client, &mut server, order);
    let now = server.now;
    let deadlines = FetchDeadlines {
        start_by: vec![],
        fin_by: Some(now),
    };
    assert!(server.accept_object_fetch(id, order, None, vec![], &[], deadlines));
    let wire = FetchHeader { request_id: id }.encode_to_bytes().unwrap();
    assert!(
        matches!(server.drain_actions().last(), Some(MoqtTransportAction::OpenUniDataStream {
        initial_bytes, fin: false, ..
    }) if initial_bytes == &wire)
    );
    assert_eq!(
        server.fetch_reset_code(id),
        Some(StreamResetErrorCode::InternalError)
    );
    assert_eq!(server.next_timeout(), None);
}
