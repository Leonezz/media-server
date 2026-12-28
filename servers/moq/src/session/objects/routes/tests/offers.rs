//! Live selection and bounded handoff across the two PUBLISH dispatch phases.
use super::*;

async fn start_offer(
    router: &mut Router,
    viewer: &mut Session,
    parameters: Vec<Param>,
) -> (Ticket, Vec<Param>) {
    use moq_formats::transport::messages::SubscribeTracksRequest;
    let watch = key(viewer, 0);
    router.discovery(
        watch,
        DiscoveryEvent::SubscribeTracksRequested {
            stream_id: StreamId::new(Side::Client, Dir::Bi, 0),
            request: SubscribeTracksRequest {
                request_id: watch.id,
                namespace_prefix: name().namespace,
                parameters,
            },
        },
        grant(router, viewer).await,
    );
    assert!(matches!(next(viewer), Action::Discovery(..)));
    let Action::Start(ticket, Start::Offer(_, params, _)) = next(viewer) else {
        panic!("expected an offer from the remote publication");
    };
    (ticket, params)
}

#[tokio::test]
async fn offer_handoff_spans_ticket_allocation_and_ack_without_advancing_the_snapshot() {
    let mut router = router();
    let (mut viewer, mut publisher) = (peer(&mut router), peer(&mut router));
    let source = publish(&mut router, &mut publisher, vec![]).await;
    router.receive(source, object(0, 0));
    let (ticket, params) = start_offer(
        &mut router,
        &mut viewer,
        vec![Param::LocationFilter(LocationFilter::NextObject)],
    )
    .await;
    assert!(params.contains(&Param::LargestObject(location(0))));
    router.receive(source, object(1, 1));
    let reader = key(&viewer, 1);
    router.started(viewer.id, ticket, Some(reader.id));
    router.receive(source, object(2, 2));
    quiet(&mut viewer);
    router.offer_accepted(reader);
    router.receive(source, object(3, 3));
    router.receive(source, end(3, None));
    for index in 1..=3 {
        expect_object(&mut viewer, index);
    }
    expect_boundary(&mut viewer, None);
    quiet(&mut viewer);
}

#[tokio::test]
async fn offer_handoff_keeps_fill_and_live_on_opposite_sides_of_the_announced_location() {
    for paused in [false, true] {
        let mut router = router();
        let (mut viewer, mut publisher) = (peer(&mut router), peer(&mut router));
        // Advertise the last object without caching it so the upstream FETCH
        // exposes exactly which range was resolved after PUBLISH_OK.
        let source = publish(
            &mut router,
            &mut publisher,
            vec![Param::LargestObject(location(0))],
        )
        .await;
        let (ticket, _) = start_offer(
            &mut router,
            &mut viewer,
            vec![
                Param::Paused(paused),
                Param::LocationFilter(LocationFilter::NextObject),
                Param::FillParameters(vec![Param::LocationFilter(LocationFilter::AbsoluteStart {
                    start: location(0),
                })]),
            ],
        )
        .await;
        let reader = key(&viewer, 1);
        router.started(viewer.id, ticket, Some(reader.id));
        router.receive(source, object(1, 1));
        router.receive(source, end(1, None));
        quiet(&mut viewer);
        quiet(&mut publisher);
        router.offer_accepted(reader);
        if !paused {
            assert!(
                matches!(next(&mut publisher), Action::Start(_, Start::Fetch(_, LocationFilter::AbsoluteRange { start, end }, ..))
                if start == location(0) && end == location(0))
            );
            expect_object(&mut viewer, 1);
            expect_boundary(&mut viewer, None);
        }
        quiet(&mut viewer);
        quiet(&mut publisher);
    }
}

#[tokio::test]
async fn offer_handoff_preserves_first_object_overrides_and_original_end_times() {
    for reset in [None, Some(Reset::SessionClosed)] {
        let mut router = router();
        let (mut viewer, mut publisher) = (peer(&mut router), peer(&mut router));
        let source = publish(&mut router, &mut publisher, vec![]).await;
        let (ticket, _) = start_offer(
            &mut router,
            &mut viewer,
            vec![Param::LocationFilter(LocationFilter::AbsoluteStart {
                start: location(1),
            })],
        )
        .await;
        let mut skipped = object(0, 0);
        let ObjectEvent::Live { object: first, .. } = &mut skipped else {
            unreachable!()
        };
        first.raw_properties = Bytes::from_static(&[2, 15, 4, 30]);
        router.receive(source, skipped);
        let mut selected = object(1, 1);
        let ObjectEvent::Live {
            header_received_at, ..
        } = &mut selected
        else {
            unreachable!()
        };
        let header = Instant::now() - Duration::from_millis(50);
        *header_received_at = header;
        router.receive(source, selected);
        let reader = key(&viewer, 1);
        router.started(viewer.id, ticket, Some(reader.id));
        let terminal = end(1, reset);
        let ObjectEvent::SubgroupEnded { received_at, .. } = terminal else {
            unreachable!()
        };
        router.receive(source, terminal);
        assert!(router.tracks[&name()].delivery.is_empty());
        quiet(&mut viewer);
        router.offer_accepted(reader);
        assert!(
            matches!(next(&mut viewer), Action::Live(id, Live::Object(obj, _, _, _, ForwardingDeadlines { finish_by: Some(deadline), .. }))
            if id == reader.id && obj.location == location(1) && deadline == header + Duration::from_millis(15))
        );
        let expected = reset
            .is_none()
            .then_some(received_at + Duration::from_millis(30));
        assert!(
            matches!(next(&mut viewer), Action::Live(id, Live::Boundary(_, deadline, code))
            if id == reader.id && deadline == expected && code == reset)
        );
        quiet(&mut viewer);
    }
}

#[tokio::test]
async fn offer_handoff_precharges_datagrams_and_releases_every_permit_on_withdrawal() {
    for started in [false, true] {
        let mut router = router();
        let (mut viewer, mut publisher) = (peer(&mut router), peer(&mut router));
        let source = publish(&mut router, &mut publisher, vec![]).await;
        let (ticket, _) = start_offer(&mut router, &mut viewer, vec![]).await;
        let reader = key(&viewer, 1);
        if started {
            router.started(viewer.id, ticket, Some(reader.id));
        }
        let mut message = object(0, 7);
        let ObjectEvent::Live {
            stream_id, object, ..
        } = &mut message
        else {
            unreachable!()
        };
        *stream_id = None;
        object.delivery = ObjectDelivery::Datagram {
            end_of_group: false,
        };
        router.receive(source, message);
        let budget = router.peers[&viewer.id].offers.bytes.clone();
        let quota = router.peers[&viewer.id].offers.slots.clone();
        assert_eq!(budget.available_permits(), OUTBOX_BYTES / 2 - 1);
        assert_eq!(quota.available_permits(), OUTBOX / 2 - 1);
        quiet(&mut viewer);
        router.remove_watch(key(&viewer, 0));
        if !started {
            router.started(viewer.id, ticket, Some(reader.id));
        }
        router.offer_accepted(reader);
        assert!(matches!(next(&mut viewer), Action::Cancel(id, _) if id == reader.id));
        assert_eq!(quota.available_permits(), OUTBOX / 2);
        assert_eq!(budget.available_permits(), OUTBOX_BYTES / 2);
        quiet(&mut viewer);
    }
}

#[tokio::test]
async fn offer_handoff_overload_aborts_only_the_offer_and_never_sends_a_partial_prefix() {
    for bytes in [false, true] {
        let mut router = router();
        let (mut viewer, mut publisher, mut fast) =
            (peer(&mut router), peer(&mut router), peer(&mut router));
        let source = publish(&mut router, &mut publisher, vec![]).await;
        subscribe(&mut router, &fast, 0, vec![]).await;
        assert!(matches!(next(&mut fast), Action::Subscribe(..)));
        let (ticket, _) = start_offer(&mut router, &mut viewer, vec![]).await;
        let reader = key(&viewer, 1);
        router.started(viewer.id, ticket, Some(reader.id));
        // Leave room for exactly one more payload in the pending half.
        let budget = router.peers[&viewer.id].offers.bytes.clone();
        let quota = router.peers[&viewer.id].offers.slots.clone();
        let held = bytes.then(|| {
            budget
                .clone()
                .try_acquire_many_owned((OUTBOX_BYTES / 2 - 1) as u32)
                .unwrap()
        });
        let slots = if bytes { 1 } else { OUTBOX / 2 };
        for n in 0..slots as u64 {
            router.receive(source, object(n, 8));
            expect_object(&mut fast, n);
        }
        quiet(&mut viewer);
        assert_eq!(quota.available_permits(), OUTBOX / 2 - slots);
        router.receive(source, object(slots as u64, 9));
        expect_object(&mut fast, slots as u64);
        router.offer_accepted(reader);
        assert!(matches!(next(&mut viewer), Action::Cancel(id, _) if id == reader.id));
        assert!(!viewer.stop.is_cancelled());
        assert_eq!(quota.available_permits(), OUTBOX / 2);
        drop(held);
        assert_eq!(budget.available_permits(), OUTBOX_BYTES / 2);
        router.receive(source, end(slots as u64, None));
        expect_boundary(&mut fast, None);
        quiet(&mut viewer);
    }
}

#[tokio::test]
async fn offer_handoff_reports_skipped_only_when_the_session_did_not_publish() {
    for issued in [false, true] {
        for overflow in [false, true] {
            let mut router = router();
            let (mut viewer, mut publisher) = (peer(&mut router), peer(&mut router));
            let source = publish(&mut router, &mut publisher, vec![]).await;
            let (ticket, _) = start_offer(&mut router, &mut viewer, vec![]).await;
            if overflow {
                for index in 0..=OUTBOX as u64 / 2 {
                    router.receive(source, object(index, 1));
                }
            } else {
                router.receive(source, object(0, 1));
                router.expire(Deadline::now() + TIMEOUT);
            }
            quiet(&mut viewer);
            let id = RequestId(1);
            router.started(viewer.id, ticket, issued.then_some(id));
            if issued {
                assert!(matches!(next(&mut viewer), Action::Cancel(got, _) if got == id));
            } else {
                assert!(
                    matches!(next(&mut viewer), Action::Skipped(RequestId(0), track) if track == name())
                );
            }
            assert!(router.opening.is_empty());
            assert!(router.readers.is_empty());
            quiet(&mut viewer);
        }
    }
}

#[tokio::test]
async fn offer_handoff_reservations_do_not_crowd_out_active_traffic_or_cancellation() {
    let mut router = router();
    let (mut viewer, mut publisher) = (peer(&mut router), peer(&mut router));
    let source = publish(&mut router, &mut publisher, vec![]).await;
    let (ticket, _) = start_offer(&mut router, &mut viewer, vec![]).await;
    let reader = key(&viewer, 1);
    router.started(viewer.id, ticket, Some(reader.id));
    for index in 0..OUTBOX as u64 / 2 {
        router.receive(source, object(index, 1));
    }
    for _ in 0..OUTBOX / 2 {
        assert!(router.send(
            viewer.id,
            Action::UpstreamUpdate(RequestId(2), UpstreamUpdate::Resume(None))
        ));
    }
    router.receive(source, object(OUTBOX as u64 / 2, 1));
    assert!(!viewer.stop.is_cancelled());
    for _ in 0..OUTBOX / 2 {
        assert!(matches!(
            next(&mut viewer),
            Action::UpstreamUpdate(_, UpstreamUpdate::Resume(None))
        ));
    }
    assert!(matches!(next(&mut viewer), Action::Cancel(id, _) if id == reader.id));
    quiet(&mut viewer);
}

#[tokio::test]
async fn offer_handoff_commits_the_whole_prefix_or_ends_only_that_request() {
    for byte_pressure in [true, false] {
        let mut router = router();
        let (mut viewer, mut publisher) = (peer(&mut router), peer(&mut router));
        let source = publish(&mut router, &mut publisher, vec![]).await;
        let (ticket, _) = start_offer(&mut router, &mut viewer, vec![]).await;
        let reader = key(&viewer, 1);
        router.started(viewer.id, ticket, Some(reader.id));
        for n in 0..2 {
            let mut event = object(n, 1);
            let ObjectEvent::Live { object, .. } = &mut event else {
                unreachable!()
            };
            object.payload = vec![1; size_of::<Action>()].into();
            router.receive(source, event);
        }
        // One object would fit. There must never be an unreported hole.
        let peer = &router.peers[&viewer.id];
        let budget = peer.budget.clone();
        let slots = peer.out.clone();
        let held_bytes = byte_pressure.then(|| {
            budget
                .clone()
                .try_acquire_many_owned((OUTBOX_BYTES - size_of::<Action>()) as u32)
                .unwrap()
        });
        let held_slots = (!byte_pressure).then(|| slots.try_reserve_many(OUTBOX - 1).unwrap());
        router.offer_accepted(reader);
        assert!(
            matches!(next(&mut viewer), Action::Done(id, Done::ExcessiveLoad) if id == reader.id)
        );
        assert!(!router.readers.contains_key(&reader));
        assert!(!viewer.stop.is_cancelled());
        drop((held_bytes, held_slots));
        assert_eq!(budget.available_permits(), OUTBOX_BYTES);
        assert_eq!(viewer.actions.capacity(), OUTBOX);
        quiet(&mut viewer);
    }
}

#[tokio::test]
async fn offer_handoff_never_carries_an_old_generation_into_a_republish() {
    for started in [false, true] {
        let mut router = router();
        let (mut viewer, mut publisher) = (peer(&mut router), peer(&mut router));
        let source = publish(&mut router, &mut publisher, vec![]).await;
        let (ticket, _) = start_offer(&mut router, &mut viewer, vec![]).await;
        let stale = key(&viewer, 1);
        if started {
            router.started(viewer.id, ticket, Some(stale.id));
        }
        router.receive(source, object(0, 1));
        router.retire(source, Done::TrackEnded);
        if started {
            assert!(matches!(next(&mut viewer), Action::Cancel(id, _) if id == stale.id));
        }
        let mut replacement = peer(&mut router);
        let source = publish(&mut router, &mut replacement, vec![]).await;
        let Action::Start(new_ticket, Start::Offer(..)) = next(&mut viewer) else {
            panic!()
        };
        if !started {
            router.started(viewer.id, ticket, Some(stale.id));
            assert!(matches!(next(&mut viewer), Action::Cancel(id, _) if id == stale.id));
        }
        let reader = key(&viewer, 3);
        router.started(viewer.id, new_ticket, Some(reader.id));
        router.receive(source, object(0, 2));
        router.offer_accepted(stale);
        quiet(&mut viewer);
        router.offer_accepted(reader);
        assert!(
            matches!(next(&mut viewer), Action::Live(id, Live::Object(obj, ..))
            if id == reader.id && obj.payload.as_ref() == [2])
        );
        quiet(&mut viewer);
    }
}

#[tokio::test]
async fn detached_discovery_offer_does_not_become_an_explicit_self_subscription() {
    let mut router = router();
    let (mut local, mut remote) = (peer(&mut router), peer(&mut router));
    let external = publish(&mut router, &mut remote, vec![]).await;
    let watch = key(&local, 0);
    let (ticket, _) = start_offer(&mut router, &mut local, vec![]).await;
    let offered = key(&local, 1);
    router.started(local.id, ticket, Some(offered.id));
    router.offer_accepted(offered);
    router.remove_watch(watch);
    assert_eq!(router.readers[&offered].watch, None);

    let own = key(&local, 2);
    router.publish(
        own,
        PublishRequest {
            request_id: own.id,
            track: name(),
            track_alias: TrackAlias(8),
            parameters: vec![],
            track_properties: vec![],
        },
        grant(&router, &local).await,
    );
    assert!(matches!(next(&mut local), Action::Publish(..)));
    router.confirmed(own);
    let explicit = subscribe(&mut router, &local, 4, vec![]).await;
    assert!(matches!(next(&mut local), Action::Subscribe(id, ..) if id == explicit.id));
    router.receive(own, object(0, 1));
    router.receive(own, end(0, None));
    assert!(matches!(next(&mut local), Action::Live(id, Live::Object(..)) if id == explicit.id));
    assert!(matches!(next(&mut local), Action::Live(id, Live::Boundary(..)) if id == explicit.id));
    quiet(&mut local);
    router.retire(external, Done::GoingAway);
    assert!(matches!(next(&mut local), Action::Done(id, Done::GoingAway) if id == offered.id));
    assert!(router.readers.contains_key(&explicit));
    quiet(&mut local);
}
