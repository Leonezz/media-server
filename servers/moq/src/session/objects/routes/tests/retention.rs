//! Largest Object and cache freshness have different commit points.
use super::*;

async fn limited(router: &mut Router, publisher: &mut Session, millis: u64) -> Key {
    let source = key(publisher, 0);
    let request = PublishRequest {
        request_id: source.id,
        track: name(),
        track_alias: TrackAlias(8),
        parameters: vec![],
        track_properties: vec![
            moq_formats::transport::kvp::RawKeyValuePair::even(
                TrackPropertySummary::MAX_CACHE_DURATION,
                millis,
            )
            .unwrap(),
        ],
    };
    router.publish(source, request, grant(router, publisher).await);
    assert!(matches!(next(publisher), Action::Publish(..)));
    router.confirmed(source);
    source
}

#[tokio::test]
async fn a_stale_live_record_cannot_start_forwarding_even_with_a_fresh_header() {
    for datagram in [false, true] {
        let mut router = router();
        let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
        let source = limited(&mut router, &mut publisher, 500).await;
        subscribe(&mut router, &viewer, 0, vec![]).await;
        assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
        let mut old = object(0, 42);
        let ObjectEvent::Live {
            received_at,
            object: original,
            stream_id,
            ..
        } = &mut old
        else {
            unreachable!()
        };
        *received_at -= Duration::from_secs(1);
        if datagram {
            *stream_id = None;
            original.delivery = ObjectDelivery::Datagram {
                end_of_group: false,
            };
        }
        router.receive(source, old);
        quiet(&mut viewer);
        assert_eq!(
            router.snapshot(viewer.id, &name()).unwrap().0,
            Some(location(0))
        );
        router.receive(source, object(1, 43));
        expect_object(&mut viewer, 1);
    }
}

#[tokio::test]
async fn a_partial_object_advances_next_object_without_satisfying_a_fetch() {
    let mut router = router();
    let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
    let owner = publish(&mut router, &mut publisher, vec![]).await;
    for index in [4, 2] {
        router.receive(
            owner,
            ObjectEvent::Started {
                location: location(index),
            },
        );
    }
    assert_eq!(
        router.snapshot(viewer.id, &name()).unwrap().0,
        Some(location(4))
    );
    assert!(
        router
            .tracks
            .get_mut(&name())
            .unwrap()
            .cache
            .fetch(
                location(4),
                location(4),
                GroupOrder::Ascending,
                Instant::now()
            )
            .is_none()
    );
    subscribe(
        &mut router,
        &viewer,
        0,
        vec![Param::LocationFilter(LocationFilter::NextObject)],
    )
    .await;
    assert!(matches!(next(&mut viewer), Action::Subscribe(_, _, Some(at), _) if at == location(4)));
    router.receive(owner, object(4, 42));
    quiet(&mut viewer);
    router.receive(owner, object(5, 43));
    expect_object(&mut viewer, 5);
}

#[tokio::test]
async fn expiring_a_later_live_object_cannot_turn_a_gap_into_a_clean_fin() {
    let mut router = router();
    let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
    let source = limited(&mut router, &mut publisher, 10_000).await;
    subscribe(&mut router, &viewer, 0, vec![]).await;
    assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
    router.receive(source, object(0, 42));
    expect_object(&mut viewer, 0);
    let mut expired = object(1, 43);
    let ObjectEvent::Live { received_at, .. } = &mut expired else {
        unreachable!()
    };
    *received_at -= Duration::from_secs(11);
    router.receive(source, expired);
    expect_boundary(&mut viewer, Some(Reset::DeliveryTimeout));
    router.receive(source, end(1, None));
    // The interrupted stream is already reset. The source boundary
    // releases its STOP_SENDING tombstone and cannot issue another FIN.
    expect_boundary(&mut viewer, None);
    quiet(&mut viewer);
}
