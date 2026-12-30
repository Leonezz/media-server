//! Read the peer's ordered QUIC stream directly so the assertions do not
//! depend on the application decoder or its buffering policy.

use super::*;
use crate::{
    connection_driver::PendingBiOpen,
    moqt_engine::{ForwardedObject, ObjectDelivery, OutboundSubgroupKey},
};
use moq_formats::{
    primitives::{PublisherPriority, SubgroupId, SubscriberPriority, TrackAlias},
    transport::{
        data_streams::{ObjectDatagram, ObjectStatus, SubgroupHeader, SubgroupIdMode},
        kvp::RawKeyValuePair,
        params::TrackPropertySummary,
    },
    webtransport::decode_wt_datagram,
};

fn expect_reset(
    mut now: Instant,
    mut sender: Peer,
    mut receiver: Peer,
    id: StreamId,
    prefix: &[u8],
    wire_error: u64,
    final_size: usize,
) {
    let mut capture = Capture::default();
    let mut drop_reset = true;
    let mut checked_duplicate = false;
    for _ in 0..2000 {
        now += Duration::from_millis(1);
        sender.events(now);
        let drv = sender.driver();
        if drv.reliable.awaiting_ack.contains(&id) && !checked_duplicate {
            assert!(drv.has_pending_delivery());
            assert!(!drv.send_buffers.contains_key(&id));
            assert!(!drv.reliable.prefixes.contains_key(&id));
            // A duplicate cancellation or STOP must not accidentally reduce
            // the original reliable offset, even with a different error code.
            drv.reset_outbound(now, id, StreamResetErrorCode::SessionClosed);
            drv.stop_outbound(now, id, Some(VarInt::from_u32(251)));
            checked_duplicate = true;
        }
        if capture.reset.is_none() {
            assert!(drv.has_pending_delivery());
        }
        for packet in sender.packets(now, &mut drop_reset) {
            receiver.receive(now, sender.addr, packet);
        }
        for opened in receiver.poll_raw(now).expect("QUIC receive failed") {
            assert_eq!(opened, id);
        }
        capture.read(&mut receiver, id);
        assert!(!capture.fin, "unexpected FIN instead of reliable reset");
        receiver.send(now, &mut sender);
        if capture.reset.is_some() && !sender.driver().has_pending_delivery() {
            break;
        }
    }
    assert!(checked_duplicate && !drop_reset);
    assert_eq!(capture.bytes, prefix);
    assert_eq!(capture.reset, Some((wire_error, final_size as u64)));
    assert_eq!(receiver.driver().conn.stats().frame_rx.reset_stream, 0);
    assert!(receiver.driver().conn.stats().frame_rx.reset_stream_at >= 1);
    assert!(sender.driver().conn.stats().frame_tx.reset_stream_at >= 2);
    assert!(!sender.driver().has_pending_delivery());
    assert!(!sender.driver().reset_in_progress(id));
    assert_eq!(sender.driver().delivery.unacknowledged_fins(), 0);
}

fn wt_or_raw(alpn: &[u8], header: &[u8], code: StreamResetErrorCode) -> (Vec<u8>, u64) {
    if alpn == ALPN_H3 {
        (
            [&[0x40, 0x54, 0][..], header].concat(),
            wt_stream_error_to_h3(code.to_code() as u32),
        )
    } else {
        (header.to_vec(), code.to_code())
    }
}

#[test]
fn failed_fill_is_attributable_even_when_a_multibyte_request_id_is_split() {
    let request_id = RequestId(1 << 29);
    let header = FetchHeader { request_id }.encode_to_bytes().unwrap();
    for alpn in [ALPN_H3, ALPN_MOQT] {
        let (prefix, code) = wt_or_raw(alpn, &header, StreamResetErrorCode::InternalError);
        for credit in [1, prefix.len() - 1, 1024] {
            let (now, client, mut server) = pair(alpn, credit as u32);
            let drv = server.driver();
            drv.pending_uni_opens.push_back(PendingUniOpen {
                context: OutboundUniContext::Fetch {
                    request_id,
                    priority: Default::default(),
                    fill: None,
                },
                initial_bytes: header.clone(),
                fin: false,
            });
            drv.try_open_queued_uni_streams(now);
            let id = if credit < prefix.len() {
                assert!(drv.reliable.awaiting_ack.is_empty());
                let id = drv.delivery.fetch_streams(request_id)[0];
                assert_eq!(drv.reliable.prefixes[&id].accepted, credit);
                assert!(drv.send_buffers[&id].reset.is_none());
                id
            } else {
                assert!(drv.delivery.fetch_streams(request_id).is_empty());
                *drv.reliable.awaiting_ack.iter().next().unwrap()
            };
            expect_reset(now, server, client, id, &prefix, code, prefix.len());
        }
    }
}

#[test]
fn cancelled_fetch_retains_only_the_header_before_and_after_fin_submission() {
    let request_id = RequestId(128);
    let header = FetchHeader { request_id }.encode_to_bytes().unwrap();
    let body = vec![0xda; 2048];
    for alpn in [ALPN_H3, ALPN_MOQT] {
        let (prefix, code) = wt_or_raw(alpn, &header, StreamResetErrorCode::Cancelled);
        let full = prefix.len() + body.len();
        for credit in [1, prefix.len() - 1, prefix.len(), prefix.len() + 10, full] {
            let (now, client, mut server) = pair(alpn, credit as u32);
            let drv = server.driver();
            // This transport fixture supplies its own FETCH without an
            // engine request. Real replies use the registered request below.
            drv.moqt = None;
            drv.pending_uni_opens.push_back(PendingUniOpen {
                context: OutboundUniContext::Fetch {
                    request_id,
                    priority: Default::default(),
                    fill: None,
                },
                initial_bytes: Bytes::from([header.as_ref(), &body].concat()),
                fin: true,
            });
            drv.try_open_queued_uni_streams(now);
            let id = drv.delivery.fetch_streams(request_id)[0];
            assert_eq!(
                drv.delivery.unacknowledged_fins(),
                usize::from(credit == full)
            );
            drv.cancel_fetch(now, request_id);
            assert!(drv.delivery.fetch_streams(request_id).is_empty());
            assert_eq!(drv.delivery.unacknowledged_fins(), 0);
            if credit < prefix.len() {
                let buf = &drv.send_buffers[&id];
                assert!(buf.reset.is_some() && !buf.fin_pending);
                assert_eq!(
                    buf.partial
                        .iter()
                        .chain(&buf.chunks)
                        .map(Bytes::len)
                        .sum::<usize>(),
                    prefix.len() - credit
                );
            }
            expect_reset(
                now,
                server,
                client,
                id,
                &prefix,
                code,
                credit.max(prefix.len()),
            );
        }
    }
}

#[test]
fn variable_subgroup_header_is_preserved_without_its_first_object() {
    let key = OutboundSubgroupKey {
        track_alias: TrackAlias(5000),
        group_id: GroupId(1 << 30),
        subgroup_id: SubgroupId(32768),
    };
    let hdr = SubgroupHeader {
        track_alias: key.track_alias,
        group_id: key.group_id,
        subgroup_id_mode: SubgroupIdMode::Explicit(key.subgroup_id),
        publisher_priority: Some(PublisherPriority(19)),
        has_properties: true,
        end_of_group_on_fin: true,
        first_object: false,
    }
    .encode_to_bytes()
    .unwrap();
    for alpn in [ALPN_H3, ALPN_MOQT] {
        let (prefix, code) = wt_or_raw(alpn, &hdr, StreamResetErrorCode::Cancelled);
        let (now, mut client, server) = pair(alpn, 2);
        let drv = client.driver();
        drv.moqt = None;
        drv.pending_uni_opens.push_back(PendingUniOpen {
            context: OutboundUniContext::Subgroup {
                key,
                source: crate::moqt_engine::SubgroupSource::Media(MoqStandardTrackKind::Video),
                priority: Default::default(),
            },
            initial_bytes: Bytes::from([hdr.as_ref(), &[0xaa; 4096]].concat()),
            fin: false,
        });
        drv.try_open_queued_uni_streams(now);
        let id = *drv
            .send_buffers
            .keys()
            .find(|id| id.dir() == Dir::Uni)
            .unwrap();
        drv.reset_outbound(now, id, StreamResetErrorCode::Cancelled);
        assert_eq!(drv.stream_progress().released_bytes, 0);
        assert!(!drv.delivery.subgroups.pending());
        expect_reset(now, client, server, id, &prefix, code, prefix.len());
    }
}

#[test]
fn initiating_bidi_reset_reliably_delivers_the_wt_header_only() {
    let (now, mut client, server) = pair(ALPN_H3, 1);
    let drv = client.driver();
    drv.moqt = None;
    drv.pending_bi_opens.push_back(PendingBiOpen {
        request_id: RequestId(0),
        initial_bytes: Bytes::from_static(b"request cancelled"),
    });
    drv.try_open_queued_bi_streams(now);
    let id = *drv
        .send_buffers
        .keys()
        .find(|id| id.dir() == Dir::Bi)
        .unwrap();
    drv.reset_outbound(now, id, StreamResetErrorCode::Cancelled);
    let code = wt_stream_error_to_h3(StreamResetErrorCode::Cancelled.to_code() as u32);
    expect_reset(now, client, server, id, &[0x40, 0x41, 0], code, 3);
}

#[test]
fn responding_on_a_peer_initiated_bidi_does_not_repeat_the_wt_header() {
    let (now, mut client, mut server) = pair(ALPN_H3, 1024);
    let drv = client.driver();
    drv.moqt = None;
    drv.pending_bi_opens.push_back(PendingBiOpen {
        request_id: RequestId(0),
        initial_bytes: Bytes::from_static(b"request"),
    });
    drv.try_open_queued_bi_streams(now);
    let id = *drv
        .reliable
        .prefixes
        .keys()
        .find(|id| id.dir() == Dir::Bi)
        .unwrap();
    client.send(now, &mut server);
    let drv = server.driver();
    drv.moqt = None;
    assert_eq!(drv.conn.streams().accept(Dir::Bi), Some(id));
    assert!(!drv.reliable.prefixes.contains_key(&id));
    drv.reset_outbound(now, id, StreamResetErrorCode::Cancelled);
    let code = wt_stream_error_to_h3(StreamResetErrorCode::Cancelled.to_code() as u32);
    expect_reset(now, server, client, id, &[], code, 0);
}

fn subscribe(
    now: &mut Instant,
    client: &mut Peer,
    server: &mut Peer,
    name: &str,
    properties: Vec<RawKeyValuePair>,
) -> TrackAlias {
    let track = FullTrackName::new(TrackNamespace::from_yams_stream("live", "camera"), name);
    let id = client
        .driver()
        .moqt_mut()
        .unwrap()
        .send_subscribe(
            track,
            Default::default(),
            None,
            LocationFilter::None,
            vec![],
        )
        .unwrap();
    accept_subscription(now, client, server, id, None, properties)
}

fn accept_subscription(
    now: &mut Instant,
    client: &mut Peer,
    server: &mut Peer,
    id: RequestId,
    largest: Option<Location>,
    properties: Vec<RawKeyValuePair>,
) -> TrackAlias {
    for _ in 0..2000 {
        *now += Duration::from_millis(1);
        for event in client.events(*now) {
            if let MoqtSessionEvent::ServerSubscribeAccepted {
                request_id,
                track_alias,
                ..
            } = event
            {
                assert_eq!(request_id, id);
                return track_alias;
            }
        }
        client.send(*now, server);
        for event in server.events(*now) {
            if let MoqtSessionEvent::SubscribeRequested { request, .. } = event {
                assert_eq!(request.request_id, id);
                server
                    .driver()
                    .moqt_mut()
                    .unwrap()
                    .accept_subscribe(id, &request.track, largest, properties.clone())
                    .unwrap();
            }
        }
        server.send(*now, client);
    }
    panic!("subscription timed out");
}

// Reserve QUIC stream IDs without sending application data. The control
// streams already opened during setup differ between Raw and WebTransport.
fn leave_uni_credit(client: &mut Peer, server: &mut Peer, available: u64) {
    let limit = client.driver().conn.max_concurrent_streams(Dir::Uni);
    let used = client.driver().conn.streams().remote_open_streams(Dir::Uni);
    for _ in used..limit - available {
        server.driver().conn.streams().open(Dir::Uni).unwrap();
    }
}

#[test]
fn one_uni_credit_goes_to_the_first_highest_priority_fetch_on_both_underlays() {
    use crate::moqt_engine::StreamPriority;

    for alpn in [ALPN_H3, ALPN_MOQT] {
        let (mut now, mut client, mut server) = pair(alpn, 4096);
        leave_uni_credit(&mut client, &mut server, 1);
        let drv = server.driver();
        // Use transport-only FETCH responses, as in the reset fixtures.
        // Their different request ID lengths also check the reliable prefix.
        drv.moqt = None;
        let first = RequestId(1 << 29);
        for (request_id, subscriber) in [(RequestId(0), 255), (first, 0), (RequestId(4), 0)] {
            drv.pending_uni_opens.push_back(PendingUniOpen {
                context: OutboundUniContext::Fetch {
                    request_id,
                    priority: StreamPriority {
                        subscriber: SubscriberPriority(subscriber),
                        ..Default::default()
                    },
                    fill: None,
                },
                initial_bytes: FetchHeader { request_id }.encode_to_bytes().unwrap(),
                fin: true,
            });
        }
        drv.try_open_queued_uni_streams(now);
        assert_eq!(drv.conn.streams().open(Dir::Uni), None);
        assert_eq!(drv.pending_uni_opens.len(), 2);
        let streams = drv.delivery.fetch_streams(first);
        assert_eq!(streams.len(), 1, "{alpn:?}");
        let id = streams[0];
        let header = FetchHeader { request_id: first }.encode_to_bytes().unwrap();
        let (expected, _) = wt_or_raw(alpn, &header, StreamResetErrorCode::Cancelled);
        assert_eq!(drv.reliable.prefixes[&id].total, expected.len());
        let mut capture = Capture::default();
        for _ in 0..100 {
            now += Duration::from_millis(1);
            server.send(now, &mut client);
            client.poll_raw(now).unwrap();
            capture.read(&mut client, id);
            if capture.fin {
                break;
            }
        }
        assert!(capture.fin);
        assert_eq!(capture.bytes, expected);
    }
}

#[test]
fn accepted_priority_update_only_changes_blocked_live_opens_for_its_alias() {
    use moq_adapter::egress::FetchWindow;

    for alpn in [ALPN_H3, ALPN_MOQT] {
        let (mut now, mut client, mut server) = pair(alpn, 4096);
        let other = subscribe(&mut now, &mut client, &mut server, "other", vec![]);
        let original = SubscriberPriority(64);
        let changed = SubscriberPriority(7);
        let id = client
            .driver()
            .moqt_mut()
            .unwrap()
            .send_subscribe(
                FullTrackName::new(TrackNamespace::from_yams_stream("live", "camera"), "video"),
                original,
                None,
                LocationFilter::NextObject,
                vec![MessageParameter::FillParameters(vec![
                    MessageParameter::LocationFilter(LocationFilter::None),
                ])],
            )
            .unwrap();
        let alias = accept_subscription(
            &mut now,
            &mut client,
            &mut server,
            id,
            Some(Location::ZERO),
            vec![],
        );
        assert_ne!(alias, other);
        leave_uni_credit(&mut client, &mut server, 0);
        let sample = |group| PackagedMoqObject {
            track: MoqStandardTrackKind::Video,
            group_id: GroupId(group),
            object_id: ObjectId(0),
            publisher_priority: PublisherPriority(96),
            properties: vec![],
            payload: Bytes::from_static(b"sample"),
            is_keyframe: true,
        };
        let engine = server.driver().moqt_mut().unwrap();
        assert!(engine.fulfill_fill(
            id,
            GroupOrder::Ascending,
            &FetchWindow::from_objects(vec![sample(0)])
        ));
        for target in [other, alias] {
            assert!(
                engine
                    .send_subgroup_object(target, &sample(1), GroupOrder::Ascending)
                    .unwrap()
            );
        }
        server.events(now);
        let check = |server: &mut Peer, expected| {
            let queue = &server.driver().pending_uni_opens;
            assert_eq!(queue.len(), 3);
            assert!(matches!(queue[0].context,
                OutboundUniContext::Fetch { request_id, priority, fill: Some(position) }
                if request_id == id && position.track_alias == alias && priority.subscriber == original
            ));
            for (index, target, subscriber) in [
                (1, other, SubscriberPriority::default()),
                (2, alias, expected),
            ] {
                assert!(matches!(queue[index].context,
                    OutboundUniContext::Subgroup { key, priority, .. }
                    if key.track_alias == target && priority.subscriber == subscriber
                        && priority.publisher == PublisherPriority(96)
                ));
            }
        };
        check(&mut server, original);
        let update_id = client
            .driver()
            .moqt_mut()
            .unwrap()
            .send_request_update(id, vec![MessageParameter::SubscriberPriority(changed)])
            .unwrap()
            .unwrap();
        let mut acknowledged = false;
        for _ in 0..2000 {
            now += Duration::from_millis(1);
            if client.events(now).into_iter().any(|event| {
                matches!(event,
                    MoqtSessionEvent::RequestUpdated { request_id, update_id: reply, .. }
                    if request_id == id && reply == update_id
                )
            }) {
                acknowledged = true;
                break;
            }
            client.send(now, &mut server);
            for event in server.events(now) {
                if let MoqtSessionEvent::SubscriptionUpdated { request_id, update } = event {
                    assert_eq!((request_id, update.request_id), (id, update_id));
                    check(&mut server, original);
                    server.driver().moqt_mut().unwrap().accept_update(
                        id,
                        update_id,
                        Some(Location::ZERO),
                    );
                }
            }
            server.send(now, &mut client);
        }
        assert!(acknowledged, "{alpn:?}");
        check(&mut server, changed);
    }
}

#[test]
fn large_group_order_decides_the_first_packet_on_both_underlays() {
    for alpn in [ALPN_H3, ALPN_MOQT] {
        for order in [GroupOrder::Ascending, GroupOrder::Descending] {
            let (mut now, mut client, mut server) = pair(alpn, 4096);
            let alias = subscribe(&mut now, &mut client, &mut server, "video", vec![]);
            for group in [1_800_000_000_000_000, u64::MAX] {
                let engine = server.driver().moqt_mut().unwrap();
                let object = PackagedMoqObject {
                    track: MoqStandardTrackKind::Video,
                    group_id: GroupId(group),
                    object_id: ObjectId(0),
                    publisher_priority: PublisherPriority(96),
                    properties: vec![],
                    // Larger than the stream window so both streams have
                    // data queued at the first poll_transmit.
                    payload: Bytes::from_static(&[0x55; 8192]),
                    is_keyframe: true,
                };
                assert!(engine.send_subgroup_object(alias, &object, order).unwrap());
                // Admit one stream at a time before polling for packets. This
                // checks Quinn's scheduling independently of our open queue.
                server.events(now);
            }
            let drv = server.driver();
            let mut streams: Vec<_> = drv
                .send_buffers
                .keys()
                .copied()
                .filter(|id| drv.delivery.subgroups.contains(*id))
                .collect();
            streams.sort_unstable_by_key(|id| id.index());
            assert_eq!(streams.len(), 2);
            let preferred = usize::from(order == GroupOrder::Descending);
            let mut captures = [Capture::default(), Capture::default()];
            'transmit: for _ in 0..100 {
                now += Duration::from_millis(1);
                for packet in server.packets(now, &mut false) {
                    client.receive(now, server.addr, packet);
                    client.poll_raw(now).unwrap();
                    for (capture, &id) in captures.iter_mut().zip(&streams) {
                        capture.read(&mut client, id);
                    }
                    if captures.iter().any(|capture| !capture.bytes.is_empty()) {
                        break 'transmit;
                    }
                }
            }
            assert!(!captures[preferred].bytes.is_empty(), "{alpn:?} {order:?}");
            assert!(
                captures[1 - preferred].bytes.is_empty(),
                "{alpn:?} {order:?}"
            );
        }
    }
}

const LIVE_GROUP: u64 = 1_700_000_000_000_000;

fn newest_subgroup(server: &mut Peer, now: Instant) -> StreamId {
    server.events(now);
    let drv = server.driver();
    *drv.reliable
        .prefixes
        .keys()
        .filter(|&&id| drv.delivery.subgroups.contains(id))
        .max_by_key(|id| id.index())
        .expect("outbound subgroup")
}

fn queue_media_group(
    server: &mut Peer,
    now: Instant,
    alias: TrackAlias,
    track: MoqStandardTrackKind,
    order: GroupOrder,
    group: u64,
) -> StreamId {
    enqueue_media_group(server, alias, track, order, group);
    newest_subgroup(server, now)
}

fn enqueue_media_group(
    server: &mut Peer,
    alias: TrackAlias,
    track: MoqStandardTrackKind,
    order: GroupOrder,
    group: u64,
) {
    let engine = server.driver().moqt_mut().unwrap();
    let obj = PackagedMoqObject {
        track,
        group_id: GroupId(group),
        object_id: ObjectId(0),
        publisher_priority: Default::default(),
        properties: vec![],
        payload: Bytes::from_static(&[0xab; 4096]),
        is_keyframe: true,
    };
    assert!(engine.send_subgroup_object(alias, &obj, order).unwrap());
    engine.finish_subgroup(alias, obj.group_id);
}

fn quic_priority(server: &mut Peer, id: StreamId) -> i32 {
    server.driver().conn.send_stream(id).priority().unwrap()
}

#[test]
fn live_group_priority_survives_local_fin_large_jumps_and_an_unrelated_alias() {
    use MoqStandardTrackKind::{Audio, Video};
    for alpn in [ALPN_MOQT, ALPN_H3] {
        for (kind, order) in [
            (Audio, GroupOrder::Ascending),
            (Video, GroupOrder::Ascending),
            (Video, GroupOrder::Descending),
        ] {
            let (mut now, mut client, mut server) = pair(alpn, 65_536);
            let a = subscribe(&mut now, &mut client, &mut server, "a", vec![]);
            let b = subscribe(&mut now, &mut client, &mut server, "b", vec![]);
            let first = queue_media_group(&mut server, now, a, kind, order, LIVE_GROUP);
            // Both complete writes are in Quinn. No packet was sent and neither
            // FIN was acknowledged, even though the engine retired both groups.
            assert!(!server.driver().send_buffers.contains_key(&first));
            let other = queue_media_group(&mut server, now, b, kind, order, 0);
            let mut previous = first;
            for group in [LIVE_GROUP + 1, u64::MAX - 1, u64::MAX] {
                let next = queue_media_group(&mut server, now, a, kind, order, group);
                let old = quic_priority(&mut server, previous);
                let new = quic_priority(&mut server, next);
                match order {
                    GroupOrder::Ascending => assert!(old > new, "{kind:?} {group} {old} {new}"),
                    GroupOrder::Descending => assert!(old < new, "{kind:?} {group} {old} {new}"),
                }
                previous = next;
            }
            assert_eq!(
                quic_priority(&mut server, first),
                quic_priority(&mut server, other)
            );
        }
    }
}

#[test]
fn live_group_priority_orders_the_first_quic_payload_before_either_fin_is_acked() {
    use MoqStandardTrackKind::{Audio, Video};
    for alpn in [ALPN_MOQT, ALPN_H3] {
        for (kind, order, low, high) in [
            (Video, GroupOrder::Descending, LIVE_GROUP, LIVE_GROUP + 1),
            (Video, GroupOrder::Ascending, u64::MAX, LIVE_GROUP),
            (Audio, GroupOrder::Ascending, LIVE_GROUP + 1, LIVE_GROUP),
        ] {
            let (mut now, mut client, mut server) = pair(alpn, 65_536);
            let alias = subscribe(&mut now, &mut client, &mut server, "media", vec![]);
            let first = queue_media_group(&mut server, now, alias, kind, order, low);
            let second = queue_media_group(&mut server, now, alias, kind, order, high);
            let mut earlier = Capture::default();
            let mut preferred = Capture::default();
            for packet in server.packets(now, &mut false) {
                client.receive(now, server.addr, packet);
                client.poll_raw(now).unwrap();
                earlier.read(&mut client, first);
                preferred.read(&mut client, second);
                if !earlier.bytes.is_empty() || !preferred.bytes.is_empty() {
                    break;
                }
            }
            assert!(
                earlier.bytes.is_empty() && !preferred.bytes.is_empty(),
                "{alpn:?} {kind:?} {order:?}: first={} preferred={}",
                earlier.bytes.len(),
                preferred.bytes.len()
            );
            let wire = if alpn == ALPN_H3 {
                preferred.bytes.strip_prefix(&[0x40, 0x54, 0]).unwrap()
            } else {
                &preferred.bytes[..]
            };
            let mut bytes = BytesMut::from(wire);
            let Some(moq_formats::transport::data_streams::UniStreamHeader::Subgroup(header)) =
                moq_formats::transport::data_streams::UniStreamHeader::try_decode(&mut bytes)
                    .unwrap()
            else {
                panic!("missing subgroup header")
            };
            assert_eq!(
                (header.track_alias, header.group_id),
                (alias, GroupId(high))
            );
        }
    }
}

#[test]
fn live_group_priority_sorts_waiting_opens_after_cancellation_without_consuming_credit() {
    use MoqStandardTrackKind::{Audio, Catalog, Video};
    let (mut now, mut client, mut server) = pair(ALPN_MOQT, 65_536);
    let mut request = |name: &str, priority, order| {
        let id = client
            .driver()
            .moqt_mut()
            .unwrap()
            .send_subscribe(
                FullTrackName::new(TrackNamespace::from_yams_stream("live", "camera"), name),
                SubscriberPriority(priority),
                Some(order),
                LocationFilter::None,
                vec![],
            )
            .unwrap();
        accept_subscription(&mut now, &mut client, &mut server, id, None, vec![])
    };
    let video = request("video", 2, GroupOrder::Descending);
    let audio = request("audio", 1, GroupOrder::Ascending);
    let catalog = request("catalog", 0, GroupOrder::Ascending);
    while server.driver().conn.streams().open(Dir::Uni).is_some() {}
    enqueue_media_group(
        &mut server,
        video,
        Video,
        GroupOrder::Descending,
        LIVE_GROUP,
    );
    enqueue_media_group(&mut server, audio, Audio, GroupOrder::Ascending, u64::MAX);
    server.events(now);
    enqueue_media_group(&mut server, audio, Audio, GroupOrder::Ascending, LIVE_GROUP);
    enqueue_media_group(
        &mut server,
        catalog,
        Catalog,
        GroupOrder::Ascending,
        LIVE_GROUP,
    );
    enqueue_media_group(&mut server, video, Video, GroupOrder::Descending, u64::MAX);
    server.events(now);
    let queued = |server: &mut Peer| {
        // Inspect the admission order without consuming the actual queue or
        // reserving credit. The driver chooses an index only when opening.
        let mut queue = server
            .driver()
            .pending_uni_opens
            .iter()
            .map(|p| PendingUniOpen {
                context: p.context.clone(),
                initial_bytes: p.initial_bytes.clone(),
                fin: p.fin,
            })
            .collect::<std::collections::VecDeque<_>>();
        let mut order = Vec::new();
        while !queue.is_empty() {
            let next = crate::connection_driver::priority::next_uni_open(&queue);
            let OutboundUniContext::Subgroup { key, .. } = queue.remove(next).unwrap().context
            else {
                panic!("unexpected queued open")
            };
            order.push((key.track_alias, key.group_id.0));
        }
        order
    };
    let waiting = [
        (catalog, LIVE_GROUP),
        (audio, LIVE_GROUP),
        (audio, u64::MAX),
        (video, u64::MAX),
        (video, LIVE_GROUP),
    ];
    assert_eq!(queued(&mut server), waiting);
    let key = OutboundSubgroupKey {
        track_alias: audio,
        group_id: GroupId(LIVE_GROUP),
        subgroup_id: SubgroupId(0),
    };
    assert!(
        server
            .driver()
            .moqt_mut()
            .unwrap()
            .reset_subgroup_stream(key, StreamResetErrorCode::Cancelled)
    );
    server.events(now);
    assert_eq!(
        queued(&mut server),
        [waiting[0], waiting[2], waiting[3], waiting[4]]
    );
    assert!(!server.driver().delivery.subgroups.pending());
}

#[test]
fn live_group_priority_tracks_blocked_writes_rebalances_and_releases_on_ack() {
    use MoqStandardTrackKind::Audio;
    let (mut now, mut client, mut server) = pair(ALPN_MOQT, 512);
    let alias = subscribe(&mut now, &mut client, &mut server, "audio", vec![]);
    let mut groups = Vec::new();
    // Repeatedly split an interior gap while the old streams retain blocked
    // suffixes. Their prepared priorities must remain strictly ordered.
    for delta in [0, 1024, 512, 256, 128, 64, 32, 16, 8, 4, 2, 1] {
        let id = queue_media_group(
            &mut server,
            now,
            alias,
            Audio,
            GroupOrder::Ascending,
            LIVE_GROUP + delta,
        );
        assert!(server.driver().send_buffers.contains_key(&id));
        groups.push((delta, id, Capture::default()));
    }
    groups.sort_by_key(|(delta, _, _)| *delta);
    for pair in groups.windows(2) {
        assert!(quic_priority(&mut server, pair[0].1) > quic_priority(&mut server, pair[1].1));
    }
    for _ in 0..2000 {
        now += Duration::from_millis(1);
        server.events(now);
        if !server.driver().delivery.subgroups.pending() {
            break;
        }
        server.send(now, &mut client);
        client.poll_raw(now).unwrap();
        for (_, id, capture) in &mut groups {
            capture.read(&mut client, *id);
        }
        client.send(now, &mut server);
    }
    assert!(groups.iter().all(|(_, _, capture)| capture.fin));
    assert!(!server.driver().delivery.subgroups.pending());
    let fresh = queue_media_group(
        &mut server,
        now,
        alias,
        Audio,
        GroupOrder::Ascending,
        u64::MAX,
    );
    let first_priority = quic_priority(&mut server, fresh);
    server
        .driver()
        .reset_outbound(now, fresh, StreamResetErrorCode::Cancelled);
    assert!(!server.driver().delivery.subgroups.pending());
    let after_reset = queue_media_group(
        &mut server,
        now,
        alias,
        Audio,
        GroupOrder::Ascending,
        u64::MAX - 1,
    );
    assert_eq!(quic_priority(&mut server, after_reset), first_priority);
}

#[test]
fn live_group_priority_keeps_forwarded_publisher_and_subscriber_bands_distinct() {
    for order in [GroupOrder::Ascending, GroupOrder::Descending] {
        let (mut now, mut client, mut server) = pair(ALPN_MOQT, 65_536);
        let alias = subscribe(&mut now, &mut client, &mut server, "opaque", vec![]);
        let mut send = |group, subgroup, subscriber, publisher| {
            let id = SubgroupId(subgroup);
            let object = ForwardedObject {
                location: Location {
                    group: GroupId(group),
                    object: ObjectId(0),
                },
                delivery: ObjectDelivery::Subgroup {
                    id,
                    first_object: true,
                    end_of_group_on_fin: false,
                },
                publisher_priority: PublisherPriority(publisher),
                status: ObjectStatus::Normal,
                raw_properties: Bytes::new(),
                payload: Bytes::from_static(b"opaque"),
            };
            let engine = server.driver().moqt_mut().unwrap();
            assert!(
                engine
                    .forward_object(
                        alias,
                        &object,
                        SubscriberPriority(subscriber),
                        order,
                        Default::default()
                    )
                    .unwrap()
            );
            engine.finish_subgroup_stream(
                OutboundSubgroupKey {
                    track_alias: alias,
                    group_id: GroupId(group),
                    subgroup_id: id,
                },
                None,
            );
            newest_subgroup(&mut server, now)
        };
        // A late sibling can rebalance previously opened streams.
        let [a, b, sibling, c, publisher, subscriber, last] = [
            send(LIVE_GROUP, 0, 0, 0),
            send(LIVE_GROUP + 1, 0, 0, 0),
            send(LIVE_GROUP, 1, 0, 0),
            send(u64::MAX, 0, 0, 0),
            send(0, 1, 0, 255),
            send(0, 2, 1, 0),
            send(0, 3, 255, 255),
        ]
        .map(|id| quic_priority(&mut server, id));
        assert!(a > sibling);
        match order {
            GroupOrder::Ascending => assert!(sibling > b && b > c, "{sibling} {b} {c}"),
            GroupOrder::Descending => assert!(a < b && b < c, "{a} {b} {c}"),
        }
        assert!(sibling.min(b).min(c) > publisher && publisher > subscriber);
        assert!(subscriber > last);
    }
}

#[test]
fn forwarding_a_full_datagram_accounts_for_the_target_default_and_path() {
    for alpn in [ALPN_MOQT, ALPN_H3] {
        let (mut now, mut client, mut server) = pair(alpn, 2048);
        let priority = PublisherPriority(17);
        let properties = vec![
            RawKeyValuePair::even(
                TrackPropertySummary::DEFAULT_PUBLISHER_PRIORITY,
                priority.0.into(),
            )
            .unwrap(),
        ];
        let a = subscribe(&mut now, &mut client, &mut server, "a", properties);
        let b = subscribe(&mut now, &mut client, &mut server, "b", vec![]);

        // Size a valid upstream datagram for this path, including any WT context.
        let mut upstream = ObjectDatagram {
            track_alias: a,
            group_id: GroupId(1),
            object_id: Some(ObjectId(0)),
            publisher_priority: None,
            end_of_group: true,
            properties: vec![],
            status: ObjectStatus::Normal,
            payload: Bytes::from_static(b"x"),
        };
        let drv = server.driver();
        let limit = drv.conn.datagrams().max_size().unwrap();
        let example = drv
            .underlay
            .as_ref()
            .unwrap()
            .wrap_outgoing_datagram(upstream.encode_to_bytes().unwrap())
            .unwrap();
        upstream.payload = Bytes::from(vec![1; limit - example.len() + 1]);
        let mut object = ForwardedObject {
            location: Location {
                group: upstream.group_id,
                object: ObjectId(0),
            },
            delivery: ObjectDelivery::Datagram { end_of_group: true },
            publisher_priority: priority,
            status: ObjectStatus::Normal,
            raw_properties: Bytes::new(),
            payload: upstream.payload.clone(),
        };
        let engine = drv.moqt_mut().unwrap();
        let mut forward = |alias, obj: &ForwardedObject| {
            assert!(
                engine
                    .forward_object(
                        alias,
                        obj,
                        Default::default(),
                        GroupOrder::Ascending,
                        Default::default()
                    )
                    .unwrap()
            );
        };
        // B needs the explicit priority byte and cannot fit. A fits exactly.
        forward(b, &object);
        forward(a, &object);
        object.location.group = GroupId(2);
        object.payload = Bytes::from_static(b"later");
        forward(b, &object);

        let mut received = Vec::new();
        for _ in 0..64 {
            now += Duration::from_millis(1);
            server.events(now);
            server.send(now, &mut client);
            client.poll_raw(now).unwrap();
            while let Some(bytes) = client.driver().conn.datagrams().recv() {
                let size = bytes.len();
                let body = if alpn == ALPN_H3 {
                    decode_wt_datagram(bytes).unwrap().1
                } else {
                    bytes
                };
                let (dgram, _) = ObjectDatagram::decode_opaque(body).unwrap();
                received.push((size, dgram));
            }
            client.send(now, &mut server);
        }
        assert_eq!(received.len(), 2);
        assert!(received.contains(&(limit, upstream)));
        assert!(received.iter().any(|(_, d)| d.track_alias == b
            && d.publisher_priority == Some(priority)
            && d.group_id == object.location.group
            && d.payload == object.payload));
    }
}

#[test]
fn delivery_timeout_resets_blocked_data_and_unacknowledged_fin_on_both_underlays() {
    for alpn in [ALPN_H3, ALPN_MOQT] {
        for credit in [2, 64 * 1024] {
            let (mut now, mut client, mut server) = pair(alpn, credit);
            let key = OutboundSubgroupKey {
                track_alias: subscribe(&mut now, &mut client, &mut server, "video", vec![]),
                group_id: GroupId(2),
                subgroup_id: SubgroupId(11),
            };
            let header = SubgroupHeader {
                track_alias: key.track_alias,
                group_id: key.group_id,
                subgroup_id_mode: SubgroupIdMode::Explicit(key.subgroup_id),
                publisher_priority: Some(PublisherPriority(9)),
                has_properties: true,
                end_of_group_on_fin: false,
                first_object: true,
            }
            .encode_to_bytes()
            .unwrap();
            let (prefix, code) = wt_or_raw(alpn, &header, StreamResetErrorCode::DeliveryTimeout);
            let object = ForwardedObject {
                location: Location {
                    group: key.group_id,
                    object: ObjectId(0),
                },
                delivery: ObjectDelivery::Subgroup {
                    id: key.subgroup_id,
                    first_object: true,
                    end_of_group_on_fin: false,
                },
                publisher_priority: PublisherPriority(9),
                status: ObjectStatus::Normal,
                raw_properties: Bytes::new(),
                payload: Bytes::from_static(&[0xab; 2048]),
            };
            let cutoff = now + Duration::from_millis(10);
            let engine = server.driver().moqt_mut().unwrap();
            assert!(
                engine
                    .forward_object(
                        key.track_alias,
                        &object,
                        Default::default(),
                        GroupOrder::Ascending,
                        crate::moqt_engine::ForwardingDeadlines {
                            start_by: None,
                            finish_by: (credit == 2).then_some(cutoff),
                        }
                    )
                    .unwrap()
            );
            if credit > 2 {
                engine.finish_subgroup_stream(key, Some(cutoff));
            }
            server.events(now);
            let drv = server.driver();
            let id = *drv
                .reliable
                .prefixes
                .keys()
                .find(|&&id| drv.delivery.subgroups.contains(id))
                .unwrap();
            let accepted = drv.stream_progress().stream_bytes_written as usize;
            if credit == 2 {
                assert_eq!(accepted, 2);
                assert_eq!(drv.moqt().unwrap().next_timeout(), Some(cutoff));
            } else {
                assert!(accepted > object.payload.len());
                assert!(!drv.send_buffers.contains_key(&id));
                assert_eq!(drv.delivery.subgroups.next_timeout(), Some(cutoff));
            }
            // No packet has left the driver: the peer cannot have ACKed
            // the accepted FIN. Timeout must preserve just the header.
            drv.handle_timeout(cutoff);
            assert_eq!(drv.delivery.subgroups.next_timeout(), None);
            expect_reset(
                cutoff,
                server,
                client,
                id,
                &prefix,
                code,
                accepted.max(prefix.len()),
            );
        }
    }
}

#[test]
fn malformed_history_preserves_only_the_fetch_header_through_loss_and_fin_races() {
    check_failed_history(StreamResetErrorCode::MalformedTrack);
}

#[test]
fn stale_history_cannot_start_after_a_credit_stall_or_send_a_clean_fin() {
    check_failed_history(StreamResetErrorCode::InternalError);
}

fn check_failed_history(failure: StreamResetErrorCode) {
    use crate::moqt_engine::{FetchDeadlines, MoqtTransportAction as Action};
    use moq_formats::transport::data_streams::FetchObjectRecord;

    for alpn in [ALPN_H3, ALPN_MOQT] {
        for fill in [false, true] {
            // Driver waiting for a stream, blocked halfway through a prefix,
            // or all data and FIN already submitted to Quinn but not ACKed.
            for (queued, credit) in [(true, 1), (false, 1), (false, 4096)] {
                let expiring = failure == StreamResetErrorCode::InternalError;
                if expiring && credit > 1 {
                    // Fully accepted bytes have already met the cache limit.
                    continue;
                }
                let (mut now, mut client, mut server) = pair(alpn, credit);
                let track =
                    FullTrackName::new(TrackNamespace::from_yams_stream("live", "camera"), "video");
                let moqt = client.driver().moqt_mut().unwrap();
                let order = GroupOrder::Ascending;
                let id = if fill {
                    moqt.send_subscribe(
                        track.clone(),
                        Default::default(),
                        None,
                        LocationFilter::NextObject,
                        vec![MessageParameter::FillParameters(vec![
                            MessageParameter::LocationFilter(LocationFilter::RelativeStart {
                                groups: 1,
                            }),
                        ])],
                    )
                    .unwrap()
                } else {
                    moqt.send_fetch(
                        track.clone(),
                        LocationFilter::None,
                        Default::default(),
                        order,
                        vec![],
                    )
                    .unwrap()
                };
                let request_stream = (0..2000)
                    .find_map(|_| {
                        now += Duration::from_millis(1);
                        client.events(now);
                        client.send(now, &mut server);
                        let events = server.events(now);
                        server.send(now, &mut client);
                        events.into_iter().find_map(|event| match event {
                            MoqtSessionEvent::FetchRequested { stream_id, .. } if !fill => {
                                Some(stream_id)
                            }
                            MoqtSessionEvent::SubscribeRequested { stream_id, .. } if fill => {
                                Some(stream_id)
                            }
                            _ => None,
                        })
                    })
                    .expect("downstream request");
                let records = [(
                    FetchObjectRecord::Object {
                        group_id: GroupId(0),
                        object_id: ObjectId(0),
                        subgroup_id: None,
                        publisher_priority: PublisherPriority(1),
                        properties: vec![],
                        payload: Bytes::from_static(b"withdrawn"),
                    },
                    Bytes::new(),
                )];
                let drv = server.driver();
                let moqt = drv.moqt_mut().unwrap();
                let at = now + Duration::from_millis(2);
                let deadlines = FetchDeadlines {
                    start_by: vec![expiring.then_some(at)],
                    fin_by: None,
                };
                if fill {
                    moqt.accept_subscribe(id, &track, Some(Location::ZERO), vec![])
                        .unwrap();
                    assert!(moqt.fulfill_object_fill(id, order, &records, deadlines));
                } else {
                    assert!(moqt.accept_object_fetch(
                        id,
                        order,
                        Some(Location::ZERO),
                        vec![],
                        &records,
                        deadlines
                    ));
                }
                // Pause at the engine/driver handoff to cover missing stream
                // credit without opening artificial streams on the connection.
                for action in moqt.drain_actions() {
                    match action {
                        Action::SetStreamPriority {
                            stream_id,
                            priority,
                        } => {
                            drv.conn
                                .send_stream(stream_id)
                                .set_priority(priority)
                                .unwrap();
                        }
                        Action::WriteStream {
                            stream_id,
                            bytes,
                            fin,
                        } => drv.enqueue_stream_write(now, stream_id, bytes, fin),
                        Action::OpenUniDataStream {
                            context,
                            initial_bytes,
                            fin,
                        } => drv.pending_uni_opens.push_back(PendingUniOpen {
                            context,
                            initial_bytes,
                            fin,
                        }),
                        _ => panic!("unexpected action: {action:?}"),
                    }
                }
                if !queued {
                    drv.try_open_queued_uni_streams(now);
                    assert_eq!(drv.delivery.unacknowledged_fins(), usize::from(credit > 1));
                }
                if expiring {
                    now = at;
                    drv.moqt_mut().unwrap().handle_timeout(now);
                } else {
                    drv.moqt_mut().unwrap().fail_malformed_fetch(id);
                }
                drv.pump_moqt_actions(now);
                let stream = drv
                    .delivery
                    .fetch_streams(id)
                    .first()
                    .copied()
                    .or_else(|| drv.reliable.awaiting_ack.iter().next().copied())
                    .unwrap();
                let mut response = Capture::default();
                let mut data = Capture::default();
                let mut drop_reset = true;
                for _ in 0..3000 {
                    now += Duration::from_millis(1);
                    server.events(now);
                    for packet in server.packets(now, &mut drop_reset) {
                        client.receive(now, server.addr, packet);
                    }
                    client.poll_raw(now).unwrap();
                    response.read(&mut client, request_stream);
                    data.read(&mut client, stream);
                    client.send(now, &mut server);
                    if data.reset.is_some() && !server.driver().has_pending_delivery() {
                        break;
                    }
                }
                let header = FetchHeader { request_id: id }.encode_to_bytes().unwrap();
                let (prefix, code) = wt_or_raw(alpn, &header, failure);
                assert!(!drop_reset && !data.fin);
                assert_eq!(data.bytes, prefix);
                assert_eq!(data.reset.map(|(code, _)| code), Some(code));
                assert_eq!(response.fin, !fill);
                assert!(response.reset.is_none());
                assert!(!server.driver().has_pending_delivery());
                let engine = server.driver().moqt().unwrap();
                assert_eq!(engine.peer_request_active(id), fill);
                assert!(!engine.has_outbound_fetch(id));
            }
        }
    }
}
