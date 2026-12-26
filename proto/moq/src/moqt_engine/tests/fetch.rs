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
            .send_fetch(track(), filter, Default::default(), requested, vec![])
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
                    assert!(fin);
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
    let fill = || {
        MessageParameter::FillParameters(vec![MessageParameter::LocationFilter(
            LocationFilter::RelativeStart { groups: 1 },
        )])
    };
    let subscription = client
        .send_subscribe(
            track(),
            Default::default(),
            None,
            LocationFilter::NextObject,
            vec![fill()],
        )
        .unwrap();
    let sid = open(&mut client, &mut server, subscription);
    server
        .accept_subscribe(
            subscription,
            &track(),
            MoqStandardTrackKind::Video,
            Some(Location::ZERO),
            vec![],
        )
        .unwrap();
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = server.poll().actions.pop().unwrap()
    else {
        panic!()
    };
    client.handle_bi_stream_data(sid, &bytes, fin);
    client.poll();
    let update = client
        .send_request_update(subscription, vec![fill()])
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
                context: OutboundUniContext::Fetch { request_id, .. },
                initial_bytes,
                fin: true,
            },
        ] = actions.as_slice()
        else {
            panic!("unexpected fill actions {actions:?}")
        };
        assert_eq!(*request_id, id);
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
