//! Independent publishers may share a track alias across several requests.
//! YAMS assigns distinct outbound aliases, so script the other peer's OKs.
use super::*;
use moq_formats::transport::messages::{
    MSG_FETCH, MSG_SUBSCRIBE, MSG_TRACK_STATUS, RequestOkMessage, SubscribeOkMessage,
};
use wire_codec::WireEncode;

const ALIAS: TrackAlias = TrackAlias(7);
const DONE_ONE: &[u8] = &[0x0b, 3, 2, 1, 0];

fn subscribe(
    client: &mut MoqtSessionEngine,
    filter: LocationFilter,
    largest: Option<Location>,
) -> (RequestId, StreamId) {
    subscribe_on(client, filter, largest, ALIAS)
}

fn subscribe_on(
    client: &mut MoqtSessionEngine,
    filter: LocationFilter,
    largest: Option<Location>,
    track_alias: TrackAlias,
) -> (RequestId, StreamId) {
    subscribe_with_parameters(client, filter, largest, track_alias, vec![])
}

fn subscribe_with_parameters(
    client: &mut MoqtSessionEngine,
    filter: LocationFilter,
    largest: Option<Location>,
    track_alias: TrackAlias,
    parameters: Vec<MessageParameter>,
) -> (RequestId, StreamId) {
    let id = client
        .send_subscribe(track(), Default::default(), None, filter, parameters)
        .unwrap();
    let sid = StreamId::new(Side::Client, Dir::Bi, id.0 / 2);
    client.drain_actions();
    client.register_opened_bi_stream(id, sid);
    let ok = RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
        track_alias,
        parameters: largest
            .into_iter()
            .map(MessageParameter::LargestObject)
            .collect(),
        track_properties: vec![],
    })
    .encode_to_bytes()
    .unwrap();
    client.handle_bi_stream_data(sid, &ok, false);
    assert!(matches!(client.poll().events.as_slice(),
        [MoqtSessionEvent::ServerSubscribeAccepted {request_id, ..}] if *request_id == id));
    (id, sid)
}

fn location(group: u64, object: u64) -> Location {
    Location {
        group: GroupId(group),
        object: ObjectId(object),
    }
}

#[test]
fn retired_alias_history_is_bounded_and_never_evicts_reactivated_tracks() {
    let (mut client, _) = pair();
    let restored = TrackAlias(1);
    let (first, _) = subscribe_on(&mut client, LocationFilter::None, None, restored);
    client.cancel_request(first);
    let (active, _) = subscribe_on(&mut client, LocationFilter::None, None, restored);
    for n in 2..=2 * MAX_PENDING_STREAMS as u64 {
        let (id, _) = subscribe_on(&mut client, LocationFilter::None, None, TrackAlias(n));
        client.cancel_request(id);
    }
    assert_eq!(client.inbound_alias_to_track[&restored].requests, [active]);
    assert!(!client.inbound_alias_to_track.contains_key(&TrackAlias(2)));
    assert_eq!(client.inbound_alias_to_track.len(), MAX_PENDING_STREAMS + 1);
}

fn delivered(client: &mut MoqtSessionEngine) -> Vec<RequestId> {
    assert!(!client.is_closed());
    client
        .drain_events()
        .into_iter()
        .map(|event| match event {
            MoqtSessionEvent::InboundObject { request_id, .. } => request_id,
            unexpected => panic!("{unexpected:?}"),
        })
        .collect()
}

#[test]
fn a_new_binding_neither_replays_nor_steals_an_open_subgroup() {
    for reset in [false, true] {
        let (mut client, _) = pair();
        let (a, sid) = subscribe(&mut client, LocationFilter::None, None);
        let data = data_stream(Side::Server, 0);
        client.handle_uni_stream_data(data, &[0x30, 7, 1], false);
        let (b, _) = subscribe(&mut client, LocationFilter::None, None);
        client.handle_bi_stream_data(sid, DONE_ONE, true);
        assert!(client.poll().events.is_empty());
        client.handle_uni_stream_data(data, &[0, 1, b'a'], false);
        assert_eq!(delivered(&mut client), [a]);
        if reset {
            client.handle_stream_reset(data, StreamResetErrorCode::Cancelled);
            let mut events = client.drain_events().into_iter();
            assert!(
                matches!(events.next(), Some(MoqtSessionEvent::InboundDataReset {
                subgroup: Some((_, ALIAS, GroupId(1), owner)), ..
            }) if owner == a)
            );
            assert!(
                matches!(events.next(), Some(MoqtSessionEvent::PublishDone { request_id, .. }) if request_id == a)
            );
            assert!(events.next().is_none());
        } else {
            client.handle_uni_stream_data(data, &[], true);
            assert!(matches!(client.poll().events.as_slice(),
                [MoqtSessionEvent::PublishDone { request_id, .. }] if *request_id == a));
        }
        assert!(client.next_timeout().is_none());
        client.handle_datagram(Bytes::from_static(&[0x0c, 7, 2, b'b']));
        assert_eq!(delivered(&mut client), [b]);
    }
}

#[test]
fn cancel_releases_only_the_streams_last_served_by_that_request() {
    let (mut client, _) = pair();
    let (first, _) = subscribe(&mut client, LocationFilter::None, None);
    let data = data_stream(Side::Server, 0);
    client.handle_uni_stream_data(data, &[0x30, 7, 1], false);
    let (next, _) = subscribe(&mut client, LocationFilter::None, None);
    client.cancel_request(first);
    assert!(!client.inbound_uni.contains_key(&data));
    assert!(client.drain_actions().iter().any(|a| matches!(a,
        MoqtTransportAction::StopSending {stream_id, ..} if *stream_id == data)));
    client.handle_uni_stream_data(data, &[0, 1, b'a'], true);
    assert!(client.drain_events().is_empty());
    client.handle_uni_stream_data(
        data_stream(Side::Server, 1),
        &[0x30, 7, 1, 0, 1, b'b'],
        true,
    );
    assert_eq!(delivered(&mut client), [next]);
}

#[test]
fn shared_alias_applies_group_and_object_bounds_to_both_delivery_modes() {
    let (mut client, _) = pair();
    let (early, early_sid) = subscribe(
        &mut client,
        LocationFilter::AbsoluteRange {
            start: location(1, 1),
            end: location(1, 2),
        },
        None,
    );
    let (late, late_sid) = subscribe(
        &mut client,
        LocationFilter::NextObject,
        Some(location(1, 2)),
    );
    for (index, expected) in [
        (0, vec![]),
        (1, vec![early]),
        (2, vec![early]),
        (3, vec![late]),
    ] {
        client.handle_datagram(Bytes::from(vec![0x08, 7, 1, index, b'x']));
        assert_eq!(delivered(&mut client), expected);
    }
    for (n, index, expected) in [(0, 1, early), (1, 3, late)] {
        client.handle_uni_stream_data(
            data_stream(Side::Server, n),
            &[0x30, 7, 1, index, 1, b's'],
            true,
        );
        assert_eq!(delivered(&mut client), [expected]);
    }
    for (id, sid) in [(early, early_sid), (late, late_sid)] {
        client.handle_bi_stream_data(sid, DONE_ONE, true);
        assert!(matches!(client.poll().events.as_slice(),
            [MoqtSessionEvent::PublishDone { request_id, .. }] if *request_id == id));
    }
    assert!(client.next_timeout().is_none());
}

#[test]
fn disjoint_subscriptions_in_one_group_drain_and_reset_independently() {
    for early_done_first in [true, false] {
        let (mut client, _) = pair();
        let (early, early_sid) = subscribe(
            &mut client,
            LocationFilter::AbsoluteRange {
                start: location(1, 0),
                end: location(1, 2),
            },
            None,
        );
        let (late, late_sid) = subscribe(
            &mut client,
            LocationFilter::AbsoluteStart {
                start: location(1, 3),
            },
            None,
        );
        let first = data_stream(Side::Server, 0);
        let second = data_stream(Side::Server, 1);
        for stream in [first, second] {
            client.handle_uni_stream_data(stream, &[0x30, 7, 1], false);
        }
        if early_done_first {
            client.handle_bi_stream_data(early_sid, DONE_ONE, true);
            assert!(client.drain_events().is_empty());
        }
        client.handle_uni_stream_data(second, &[3, 1, b'b'], false);
        client.handle_uni_stream_data(first, &[1, 1, b'a'], false);
        assert_eq!(delivered(&mut client), [late, early]);
        if !early_done_first {
            client.handle_bi_stream_data(early_sid, DONE_ONE, true);
        }
        client.handle_bi_stream_data(late_sid, DONE_ONE, true);
        assert!(client.drain_events().is_empty());
        if early_done_first {
            client.handle_uni_stream_data(first, &[], true);
            assert!(matches!(client.drain_events().as_slice(),
                [MoqtSessionEvent::PublishDone { request_id, .. }] if *request_id == early));
        }
        client.handle_stream_reset(second, StreamResetErrorCode::Cancelled);
        assert!(matches!(client.drain_events().as_slice(), [
            MoqtSessionEvent::InboundDataReset { subgroup: Some((_, ALIAS, GroupId(1), reset)), .. },
            MoqtSessionEvent::PublishDone { request_id, .. }
        ] if *reset == late && *request_id == late));
        if !early_done_first {
            client.handle_uni_stream_data(first, &[], true);
            assert!(matches!(client.drain_events().as_slice(),
                [MoqtSessionEvent::PublishDone { request_id, .. }] if *request_id == early));
        }
        assert!(client.next_timeout().is_none());
    }
}

#[test]
fn shared_alias_only_a_location_update_advances_the_relative_boundary() {
    let (mut client, _) = pair();
    let (a, sid) = subscribe(
        &mut client,
        LocationFilter::NextObject,
        Some(location(1, 0)),
    );
    let (b, _) = subscribe(&mut client, LocationFilter::None, None);
    for (parameters, expected) in [
        (vec![MessageParameter::Paused(false)], vec![a, b]),
        (
            vec![MessageParameter::LocationFilter(LocationFilter::NextObject)],
            vec![b],
        ),
    ] {
        let update = client.send_request_update(a, parameters).unwrap().unwrap();
        client.drain_actions();
        client.handle_datagram(Bytes::from_static(&[0x0c, 7, 2, b'x']));
        assert_eq!(delivered(&mut client), [a, b]);
        let ok = RequestStreamMessage::RequestOk(RequestOkMessage {
            parameters: vec![MessageParameter::LargestObject(location(3, 0))],
            ..Default::default()
        })
        .encode_to_bytes()
        .unwrap();
        client.handle_bi_stream_data(sid, &ok, false);
        assert!(matches!(client.drain_events().as_slice(),
            [MoqtSessionEvent::RequestUpdated { update_id, .. }] if *update_id == update));
        client.handle_datagram(Bytes::from_static(&[0x0c, 7, 2, b'x']));
        assert_eq!(delivered(&mut client), expected);
    }
}

#[test]
fn a_publish_may_share_a_subscribe_alias_only_for_the_same_track() {
    for same_track in [true, false] {
        let (mut client, _) = pair();
        let (local, _) = subscribe(&mut client, LocationFilter::None, None);
        let remote = RequestId(1);
        let sid = StreamId::new(Side::Server, Dir::Bi, 0);
        let offer = RequestStreamMessage::Publish(PublishRequest {
            request_id: remote,
            track: if same_track {
                track()
            } else {
                FullTrackName::new(track().namespace, "audio")
            },
            track_alias: ALIAS,
            parameters: vec![],
            track_properties: vec![],
        })
        .encode_to_bytes()
        .unwrap();
        client.handle_bi_stream_data(sid, &offer, false);
        if !same_track {
            assert!(client.is_closed());
            assert!(matches!(
                client.drain_actions().as_slice(),
                [MoqtTransportAction::CloseSession {
                    code: SessionErrorCode::DuplicateTrackAlias,
                    ..
                }]
            ));
            continue;
        }
        assert!(matches!(client.drain_events().as_slice(), [
            MoqtSessionEvent::PublishRequested { request, .. }
        ] if request.request_id == remote));
        let send = |client: &mut MoqtSessionEngine, group| {
            client.handle_datagram(Bytes::from(vec![0x0c, 7, group, b'x']));
            delivered(client)
        };
        assert_eq!(send(&mut client, 1), [local]);
        client.accept_publish(remote, track(), ALIAS);
        assert_eq!(send(&mut client, 2), [local, remote]);
        client.handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
        assert_eq!(
            client.drain_events(),
            [MoqtSessionEvent::RequestCancelled { request_id: remote }]
        );
        assert_eq!(send(&mut client, 3), [local]);
    }
}

#[test]
fn an_unattributed_open_stream_has_a_bounded_drain_and_keeps_the_other_reader() {
    let (mut client, _) = pair();
    let (a, first) = subscribe(&mut client, LocationFilter::None, None);
    let (b, _) = subscribe(&mut client, LocationFilter::None, None);
    let data = data_stream(Side::Server, 0);
    client.handle_uni_stream_data(data, &[0x30, 7, 1, 0, 1, b'a'], false);
    assert_eq!(delivered(&mut client), [a, b]);
    client.handle_bi_stream_data(first, DONE_ONE, true);
    let waiting = client.poll();
    assert!(waiting.events.is_empty());
    client.handle_timeout(waiting.next_timeout.unwrap());
    assert!(matches!(client.drain_events().as_slice(),
        [MoqtSessionEvent::PublishDone { request_id, .. }] if *request_id == a));
    assert!(client.next_timeout().is_none());
    assert!(client.inbound_uni.contains_key(&data));
    client.handle_uni_stream_data(data, &[0, 1, b'b'], true);
    assert_eq!(delivered(&mut client), [b]);
    assert!(!client.inbound_uni.contains_key(&data));
}

#[test]
fn a_shared_empty_stream_does_not_retire_two_subscriptions_early() {
    let (mut client, _) = pair();
    let (a, first) = subscribe(&mut client, LocationFilter::None, None);
    let (b, second) = subscribe(&mut client, LocationFilter::None, None);
    client.handle_uni_stream_data(data_stream(Side::Server, 0), &[0x30, 7, 1], true);
    for sid in [first, second] {
        client.handle_bi_stream_data(sid, DONE_ONE, true);
    }
    let drain = client.poll();
    assert!(drain.events.is_empty());
    client.handle_uni_stream_data(
        data_stream(Side::Server, 1),
        &[0x30, 7, 2, 0, 1, b'b'],
        true,
    );
    assert_eq!(delivered(&mut client), [a, b]);
    client.handle_timeout(drain.next_timeout.unwrap());
    let events = client.drain_events();
    assert_eq!(events.len(), 2);
    for id in [a, b] {
        assert!(events.iter().any(
            |e| matches!(e, MoqtSessionEvent::PublishDone { request_id, .. } if *request_id == id)
        ));
    }
    assert!(client.next_timeout().is_none());
}

#[test]
fn paused_requests_sharing_an_alias_do_not_receive_live_streams_or_datagrams() {
    let (mut client, _) = pair();
    let (_, paused_sid) = subscribe_with_parameters(
        &mut client,
        LocationFilter::None,
        None,
        ALIAS,
        vec![MessageParameter::Paused(true)],
    );
    let (active, active_sid) = subscribe(&mut client, LocationFilter::None, None);
    let stream = data_stream(Side::Server, 0);
    client.handle_uni_stream_data(stream, &[0x30, 7, 1, 1, 1, b's'], false);
    assert_eq!(delivered(&mut client), [active]);
    client.handle_datagram(Bytes::from_static(&[0x0c, 7, 2, b'x']));
    assert_eq!(delivered(&mut client), [active]);
    client.handle_bi_stream_data(paused_sid, &[0x0b, 3, 2, 0, 0], true);
    assert!(matches!(
        client.drain_events().as_slice(),
        [MoqtSessionEvent::PublishDone { .. }]
    ));
    client.handle_bi_stream_data(active_sid, DONE_ONE, true);
    assert!(client.poll().events.is_empty());
    client.handle_uni_stream_data(stream, &[], true);
    assert!(
        matches!(client.drain_events().as_slice(), [MoqtSessionEvent::PublishDone {request_id, ..}] if *request_id == active)
    );
}

#[test]
fn a_malformed_response_terminates_all_inbound_aliases_and_fetches_for_the_name() {
    for kind in [MSG_SUBSCRIBE, MSG_FETCH, MSG_TRACK_STATUS] {
        let (mut client, mut server) = pair();
        let (first, _) = subscribe(&mut client, LocationFilter::None, None);
        let (second, _) = subscribe_on(&mut client, LocationFilter::None, None, TrackAlias(8));
        let fetch = client
            .send_fetch(
                track(),
                LocationFilter::None,
                Default::default(),
                GroupOrder::Ascending,
                vec![],
            )
            .unwrap();
        let fetch_sid = open(&mut client, &mut server, fetch);
        let id = match kind {
            MSG_SUBSCRIBE => client
                .send_server_subscribe(track(), Default::default())
                .unwrap(),
            MSG_FETCH => client
                .send_fetch(
                    track(),
                    LocationFilter::None,
                    Default::default(),
                    GroupOrder::Ascending,
                    vec![],
                )
                .unwrap(),
            _ => client.send_track_status(track(), vec![]).unwrap(),
        };
        let sid = open(&mut client, &mut server, id);
        // A standalone FETCH can deliver all data before its REQUEST_OK.
        if kind == MSG_FETCH {
            let header = moq_formats::transport::data_streams::FetchHeader { request_id: id }
                .encode_to_bytes()
                .unwrap();
            client.handle_uni_stream_data(data_stream(Side::Server, 0), &header, true);
            assert!(matches!(
                client.drain_events().as_slice(),
                [MoqtSessionEvent::FetchStreamFinished { .. }]
            ));
        }
        let malformed: &[u8] = if kind == MSG_SUBSCRIBE {
            &[4, 6, 9, 0, 0x30, 1, 0, 1]
        } else {
            &[7, 5, 0, 0x30, 1, 0, 1]
        };
        client.handle_bi_stream_data(sid, malformed, true);
        let poll = client.poll();
        assert!(!client.is_closed(), "{poll:?}");
        for affected in [first, second, fetch, id] {
            assert!(poll.events.iter().any(|event| matches!(event,
                MoqtSessionEvent::RequestRejected { request_id, error_code: RequestErrorCode::MalformedTrack, .. } if *request_id == affected
            )), "{poll:?}");
        }
        assert!(poll.actions.contains(&MoqtTransportAction::StopSending {
            stream_id: fetch_sid,
            code: StreamResetErrorCode::MalformedTrack
        }));
        assert!(client.inbound_fetches.is_empty() && client.subscriptions.is_empty());
    }
}
