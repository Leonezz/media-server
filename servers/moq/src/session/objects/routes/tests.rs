mod new_groups;
mod offers;
mod retention;

use super::*;
use moq_formats::{
    primitives::{ObjectId, PublisherPriority},
    transport::{data_streams::ObjectStatus, messages::PublishNamespaceRequest},
};
use moq_proto::moqt_engine::ForwardedObject;
use moq_quinn_proto::{Dir, Side, StreamId};
use tokio_util::bytes::Bytes;

fn router() -> Router {
    Router::new(
        AdmissionService::local_development(),
        NonZeroUsize::new(8).unwrap(),
    )
}

fn peer(router: &mut Router) -> Session {
    router.register("127.0.0.1:443".parse().unwrap())
}

fn key(session: &Session, id: u64) -> Key {
    Key {
        peer: session.id,
        id: RequestId(id),
    }
}

fn name() -> FullTrackName {
    FullTrackName::new(
        TrackNamespace(vec![
            Bytes::from_static(b"\xff"),
            Bytes::from_static(b"a/b"),
        ]),
        b"\x00\xfe",
    )
}

fn next(session: &mut Session) -> Action {
    session
        .actions
        .try_recv()
        .expect("expected relay action")
        .value
}

fn quiet(session: &mut Session) {
    assert!(matches!(
        session.actions.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

async fn grant(router: &Router, session: &Session) -> Grant {
    let mut event = Event::PublishNamespaceRequested {
        stream_id: StreamId::new(Side::Client, Dir::Bi, 0),
        request: PublishNamespaceRequest {
            request_id: RequestId(0),
            namespace: name().namespace,
            parameters: vec![],
        },
    };
    Admission::prepare(&mut event, session.peer_addr, &session.session_id, None)
        .unwrap()
        .authorize(&router.auth)
        .await
        .unwrap()
}

async fn begin_publish(router: &mut Router, session: &mut Session, params: Vec<Param>) -> Key {
    let key = key(session, 0);
    let request = PublishRequest {
        request_id: key.id,
        track: name(),
        track_alias: TrackAlias(8),
        parameters: params,
        track_properties: vec![],
    };
    router.publish(key, request, grant(router, session).await);
    assert!(matches!(next(session), Action::Publish(id,..) if id==key.id));
    key
}

async fn publish(router: &mut Router, session: &mut Session, params: Vec<Param>) -> Key {
    let key = begin_publish(router, session, params).await;
    router.confirmed(key);
    key
}

async fn subscribe(router: &mut Router, session: &Session, id: u64, parameters: Vec<Param>) -> Key {
    let key = key(session, id);
    let request = SubscribeRequest {
        request_id: key.id,
        track: name(),
        parameters,
    };
    router.subscribe(key, request, grant(router, session).await);
    key
}

fn location(index: u64) -> Location {
    Location {
        group: GroupId(7),
        object: ObjectId(index),
    }
}

fn object(index: u64, data: u8) -> ObjectEvent {
    object_on(1, index, data)
}

fn object_on(stream: u64, index: u64, data: u8) -> ObjectEvent {
    let now = Instant::now();
    ObjectEvent::Live {
        stream_id: Some(StreamId::new(Side::Client, Dir::Uni, stream)),
        header_received_at: now,
        object: ForwardedObject {
            location: location(index),
            delivery: ObjectDelivery::Subgroup {
                id: SubgroupId(17),
                first_object: index == 0,
                end_of_group_on_fin: false,
            },
            publisher_priority: PublisherPriority(99),
            status: ObjectStatus::Normal,
            raw_properties: Bytes::new(),
            payload: Bytes::from(vec![data]),
        },
        received_at: now,
    }
}

fn end(index: u64, reset: Option<Reset>) -> ObjectEvent {
    end_on(1, index, reset)
}

fn end_on(stream: u64, index: u64, reset: Option<Reset>) -> ObjectEvent {
    ObjectEvent::SubgroupEnded {
        stream_id: StreamId::new(Side::Client, Dir::Uni, stream),
        received_at: Instant::now(),
        group: GroupId(7),
        subgroup: SubgroupId(17),
        last: ObjectId(index),
        end_of_group_on_fin: false,
        reset,
    }
}

fn expect_object(reader: &mut Session, index: u64) {
    assert!(
        matches!(next(reader), Action::Live(_, Live::Object(object, ..)) if object.location == location(index))
    );
}

fn expect_boundary(reader: &mut Session, reset: Option<Reset>) {
    assert!(matches!(
        next(reader),
        Action::Live(_, Live::Boundary((GroupId(7), SubgroupId(17)), _, actual)) if actual == reset
    ));
}

async fn change(
    router: &mut Router,
    session: &mut Session,
    reader: Key,
    id: u64,
    parameters: Vec<Param>,
) {
    let request_id = RequestId(id);
    router.update(
        reader,
        RequestUpdateMessage {
            request_id,
            parameters,
        },
        grant(router, session).await,
    );
    assert!(
        matches!(next(session), Action::Update(parent, update, _) if parent == reader.id && update == request_id)
    );
}

#[tokio::test]
async fn namespace_sources_aggregate_until_last_reader_and_keep_independent_grants() {
    let mut router = router();
    let (mut first, mut second, mut a, mut b) = (
        peer(&mut router),
        peer(&mut router),
        peer(&mut router),
        peer(&mut router),
    );
    let mut owners = Vec::new();
    for publisher in [&mut first, &mut second] {
        let owner = key(publisher, 0);
        owners.push(owner);
        router.namespace(
            owner,
            TrackNamespace(vec![Bytes::from_static(b"\xff")]),
            grant(&router, publisher).await,
        );
        assert!(matches!(next(publisher), Action::Namespace(_)));
    }
    let reader_a = subscribe(
        &mut router,
        &a,
        0,
        vec![Param::SubscriberPriority(SubscriberPriority(13))],
    )
    .await;
    let reader_b = subscribe(&mut router, &b, 0, vec![]).await;
    quiet(&mut a);
    quiet(&mut b);
    for publisher in [&mut first, &mut second] {
        let Action::Start(ticket, Start::Subscribe(track, priority, None)) = next(publisher) else {
            panic!()
        };
        assert_eq!(track, name());
        assert_eq!(priority, SubscriberPriority(13));
        router.started(publisher.id, ticket, Some(RequestId(1)));
        quiet(publisher);
    }
    assert!(router.snapshot(a.id, &name()).is_none());
    router.connected(key(&second, 1), name(), Some(location(4)), vec![]);
    for viewer in [&mut a, &mut b] {
        assert!(matches!(next(viewer),Action::Subscribe(_,_,Some(pos),_) if pos==location(4)));
    }
    router.connected(key(&first, 1), name(), Some(location(3)), vec![]);
    assert_eq!(router.snapshot(a.id, &name()).unwrap().0, Some(location(4)));
    router.retire(owners[0], Done::GoingAway);
    router.retire(owners[1], Done::GoingAway);
    router.retire(reader_a, Done::GoingAway);
    assert_eq!(router.sources.len(), 2);
    quiet(&mut first);
    quiet(&mut second);
    router.receive(key(&first, 1), object(5, 12));
    assert!(matches!(next(&mut b), Action::Live(_, Live::Object(..))));
    quiet(&mut a);
    router.retire(reader_b, Done::GoingAway);
    for publisher in [&mut first, &mut second] {
        assert!(matches!(
            next(publisher),
            Action::Cancel(RequestId(1), Reset::Cancelled)
        ));
    }
    assert!(router.tracks.is_empty() && router.sources.is_empty());
}

#[tokio::test(start_paused = true)]
async fn initial_and_updated_fills_resolve_priority_and_order_independently_of_live_delivery() {
    use GroupOrder::{Ascending, Descending};

    for nested_order in [None, Some(Ascending)] {
        let mut router = router();
        let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
        router.namespace(
            key(&publisher, 0),
            name().namespace,
            grant(&router, &publisher).await,
        );
        assert!(matches!(next(&mut publisher), Action::Namespace(_)));
        let timeout = Duration::from_millis(250);
        let mut fill = vec![
            Param::SubscriberPriority(SubscriberPriority(0)),
            Param::FillTimeout(timeout),
        ];
        fill.extend(nested_order.map(Param::GroupOrder));
        let reader = subscribe(
            &mut router,
            &viewer,
            0,
            vec![
                Param::IncludeProperties(false),
                Param::SubscriberPriority(SubscriberPriority(13)),
                Param::FillParameters(fill),
            ],
        )
        .await;
        let Action::Start(ticket, Start::Subscribe(_, SubscriberPriority(13), _)) =
            next(&mut publisher)
        else {
            panic!("the upstream subscription must use the live priority")
        };
        let source = key(&publisher, 1);
        router.started(publisher.id, ticket, Some(source.id));
        let properties = vec![
            RawKeyValuePair::even(
                TrackPropertySummary::DEFAULT_PUBLISHER_GROUP_ORDER,
                u8::from(Descending).into(),
            )
            .unwrap(),
        ];
        router.connected(source, name(), Some(location(0)), properties);
        assert!(matches!(next(&mut viewer), Action::Subscribe(_, _, _, props) if props.is_empty()));
        assert!(matches!(next(&mut publisher),
            Action::Start(_, Start::Fetch(_, _, SubscriberPriority(0), order, deadline))
            if order == nested_order.unwrap_or(Descending) && deadline == Deadline::now() + timeout
        ));

        // This new fill inherits the updated priority and the track order,
        // without carrying over the first fill's overrides or its deadline.
        change(
            &mut router,
            &mut viewer,
            reader,
            2,
            vec![
                Param::SubscriberPriority(SubscriberPriority(8)),
                Param::FillParameters(vec![]),
            ],
        )
        .await;
        assert!(matches!(next(&mut publisher),
            Action::Start(_, Start::Fetch(_, _, SubscriberPriority(8), Descending, deadline))
            if deadline == Deadline::now() + TIMEOUT
        ));
        router.receive(source, object(0, 1));
        assert!(matches!(
            next(&mut viewer),
            Action::Live(_, Live::Object(_, SubscriberPriority(8), Descending, ..))
        ));
    }
}

async fn namespace_subscription() -> (Router, Session, Session, Key, Key) {
    let mut router = router();
    let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
    let owner = key(&publisher, 0);
    router.namespace(owner, name().namespace, grant(&router, &publisher).await);
    assert!(matches!(next(&mut publisher), Action::Namespace(id) if id == owner.id));
    let reader = subscribe(&mut router, &viewer, 0, vec![]).await;
    let Action::Start(ticket, Start::Subscribe(track, _, None)) = next(&mut publisher) else {
        panic!("missing upstream SUBSCRIBE")
    };
    assert_eq!(track, name());
    let source = key(&publisher, 1);
    router.started(publisher.id, ticket, Some(source.id));
    router.connected(source, track, None, vec![]);
    assert!(matches!(next(&mut viewer), Action::Subscribe(id, ..) if id == reader.id));

    (router, publisher, viewer, source, reader)
}

#[tokio::test(start_paused = true)]
async fn namespace_publisher_drop_drains_objects_before_one_boundary_and_the_actual_reason() {
    for (draining, expected) in [(false, Done::InternalError), (true, Done::GoingAway)] {
        let (mut router, publisher, mut viewer, source, reader) = namespace_subscription().await;
        if draining {
            publisher.submit(
                Command::Event(Box::new(Event::GoawayReceived {
                    new_session_uri: String::new(),
                    timeout: None,
                })),
                1,
            );
            router.advance().await;
            quiet(&mut viewer);
        }
        // Both objects are still in the router FIFO when the owner drops. Its
        // prepaid Leave must follow them even without a subgroup FIN or PUBLISH_DONE.
        for index in [0, 1] {
            publisher.submit(
                Command::Event(Box::new(Event::Object {
                    request_id: source.id,
                    event: object(index, 9),
                })),
                1,
            );
        }
        drop(publisher);
        for index in [0, 1] {
            router.advance().await;
            expect_object(&mut viewer, index);
            quiet(&mut viewer);
        }
        assert!(router.readers.contains_key(&reader));
        router.advance().await;
        expect_boundary(&mut viewer, Some(Reset::SessionClosed));
        assert!(
            matches!(next(&mut viewer), Action::Done(id, code) if id == reader.id && code == expected)
        );
        quiet(&mut viewer);
        assert!(!viewer.stop.is_cancelled());
        assert!(!router.peers.contains_key(&source.peer));
        assert!(router.namespaces.is_empty() && router.sources.is_empty());
        assert!(router.readers.is_empty() && router.tracks.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn upstream_cancellation_and_rejection_do_not_announce_a_migration() {
    let id = RequestId(1);
    let rejected = |error_code| Event::RequestRejected {
        request_id: id,
        error_code,
        retry_after: None,
        reason_bytes: 0,
    };
    for (event, expected) in [
        (
            Event::RequestCancelled { request_id: id },
            Done::InternalError,
        ),
        (rejected(Code::InternalError), Done::InternalError),
        (rejected(Code::ExpiredAuthToken), Done::ExpiredAuthToken),
        (rejected(Code::GoingAway), Done::GoingAway),
        (rejected(Code::Unauthorized), Done::Unauthorized),
        (rejected(Code::ExcessiveLoad), Done::ExcessiveLoad),
    ] {
        let (mut router, publisher, mut viewer, source, reader) = namespace_subscription().await;
        assert_eq!(source.id, id);
        router.event(source.peer, Box::new(event));
        assert!(
            matches!(next(&mut viewer), Action::Done(done, code) if done == reader.id && code == expected)
        );
        drop(publisher);
        router.advance().await;
        quiet(&mut viewer);
    }
}

#[tokio::test(start_paused = true)]
async fn goaway_is_local_to_its_peer_or_request_and_the_last_source_decides() {
    for request_only in [false, true] {
        let (mut router, mut first, mut viewer, upstream, reader) = namespace_subscription().await;
        let mut second = peer(&mut router);
        let direct = publish(&mut router, &mut second, vec![]).await;
        let event = if request_only {
            Event::RequestGoaway {
                request_id: upstream.id,
                new_session_uri: String::new(),
                timeout: None,
            }
        } else {
            Event::GoawayReceived {
                new_session_uri: String::new(),
                timeout: None,
            }
        };
        router.event(first.id, Box::new(event));
        if request_only {
            assert!(
                matches!(next(&mut first), Action::Cancel(id, Reset::GoingAway) if id == upstream.id)
            );
            assert_eq!(router.peers[&first.id].on_disconnect, Done::InternalError);
        }
        drop(first);
        router.advance().await;
        quiet(&mut viewer);
        router.receive(direct, object(0, 1));
        expect_object(&mut viewer, 0);
        router.event(
            second.id,
            Box::new(Event::RequestCancelled {
                request_id: direct.id,
            }),
        );
        expect_boundary(&mut viewer, Some(Reset::SessionClosed));
        assert!(
            matches!(next(&mut viewer), Action::Done(id, Done::InternalError) if id == reader.id)
        );
        drop(second);
        router.advance().await;
        quiet(&mut viewer);
    }
}

#[tokio::test(start_paused = true)]
async fn a_session_goaway_does_not_override_an_explicit_publish_done() {
    let (mut router, publisher, mut viewer, source, reader) = namespace_subscription().await;
    router.event(
        source.peer,
        Box::new(Event::GoawayReceived {
            new_session_uri: String::new(),
            timeout: None,
        }),
    );
    quiet(&mut viewer);
    router.event(
        source.peer,
        Box::new(Event::PublishDone {
            request_id: source.id,
            status_code: Done::TrackEnded,
            stream_count: 0,
        }),
    );
    assert!(matches!(next(&mut viewer), Action::Done(id, Done::TrackEnded) if id == reader.id));
    drop(publisher);
    router.advance().await;
    quiet(&mut viewer);
}

#[tokio::test]
async fn rendezvous_waits_for_confirmation_and_late_start_cannot_reopen_a_cancelled_request() {
    let mut router = router();
    let (mut upstream, mut viewer) = (peer(&mut router), peer(&mut router));
    let pending = subscribe(
        &mut router,
        &viewer,
        0,
        vec![Param::RendezvousTimeout(TIMEOUT)],
    )
    .await;
    quiet(&mut viewer);
    router.namespace(
        key(&upstream, 0),
        name().namespace,
        grant(&router, &upstream).await,
    );
    assert!(matches!(next(&mut upstream), Action::Namespace(_)));
    let Action::Start(ticket, _) = next(&mut upstream) else {
        panic!()
    };
    router.retire(pending, Done::GoingAway);
    router.started(upstream.id, ticket, Some(RequestId(1)));
    assert!(matches!(
        next(&mut upstream),
        Action::Cancel(RequestId(1), Reset::Cancelled)
    ));
    assert!(router.readers.is_empty() && router.sources.is_empty());
    quiet(&mut viewer);

    router.retire(key(&upstream, 0), Done::GoingAway);
    subscribe(
        &mut router,
        &viewer,
        2,
        vec![Param::RendezvousTimeout(TIMEOUT)],
    )
    .await;
    let source = key(&upstream, 2);
    let request = PublishRequest {
        request_id: source.id,
        track: name(),
        track_alias: TrackAlias(0),
        parameters: vec![],
        track_properties: vec![],
    };
    router.publish(source, request, grant(&router, &upstream).await);
    assert!(matches!(next(&mut upstream), Action::Publish(..)));
    quiet(&mut viewer);
    router.confirmed(source);
    assert!(matches!(
        next(&mut viewer),
        Action::Subscribe(RequestId(2), ..)
    ));
}

#[tokio::test]
async fn a_confirming_publisher_reserves_capacity_but_does_not_pin_a_retired_generation() {
    let mut router = router();
    let (mut a, mut b, mut viewer) = (peer(&mut router), peer(&mut router), peer(&mut router));
    let first = publish(&mut router, &mut a, vec![]).await;
    let generation = router.tracks[&name()].generation;
    router.receive(first, object(0, 1));
    let second = begin_publish(&mut router, &mut b, vec![]).await;
    router.retire(first, Done::TrackEnded);
    assert_ne!(router.tracks[&name()].generation, generation);
    assert!(router.snapshot(viewer.id, &name()).is_none());
    subscribe(&mut router, &viewer, 0, vec![]).await;
    quiet(&mut viewer);
    router.confirmed(second);
    assert!(matches!(
        next(&mut viewer),
        Action::Subscribe(_, _, None, _)
    ));
    router.receive(first, object(0, 99));
    router.receive(second, object(0, 2));
    assert!(
        matches!(next(&mut viewer), Action::Live(_, Live::Object(obj, ..)) if obj.payload.as_ref() == [2])
    );
    quiet(&mut b);
    quiet(&mut viewer);
}

#[tokio::test]
async fn a_publishers_own_reader_never_keeps_its_derived_upstream_alive() {
    for established in [false, true] {
        let mut router = router();
        let (mut a, mut b, mut viewer) = (peer(&mut router), peer(&mut router), peer(&mut router));
        let owner = key(&a, 0);
        router.namespace(owner, name().namespace, grant(&router, &a).await);
        assert!(matches!(next(&mut a), Action::Namespace(..)));
        let direct = publish(&mut router, &mut b, vec![]).await;
        let own_reader = subscribe(&mut router, &a, 2, vec![]).await;
        assert!(matches!(next(&mut a), Action::Subscribe(..)));
        let external = subscribe(&mut router, &viewer, 0, vec![]).await;
        assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
        let Action::Start(ticket, Start::Subscribe(..)) = next(&mut a) else {
            panic!()
        };
        let derived = key(&a, 1);
        if established {
            router.started(a.id, ticket, Some(derived.id));
            router.connected(derived, name(), None, vec![]);
        }
        router.retire(external, Done::GoingAway);
        assert!(router.opening.is_empty());
        if !established {
            router.started(a.id, ticket, Some(derived.id));
        }
        assert!(matches!(next(&mut a), Action::Cancel(id, Reset::Cancelled) if id == derived.id));
        assert_eq!(router.sources.len(), 1);
        assert!(router.sources.contains_key(&direct));
        assert!(router.readers.contains_key(&own_reader));
        router.receive(direct, object(0, 42));
        assert!(matches!(next(&mut a), Action::Live(_, Live::Object(..))));
        quiet(&mut a);
        quiet(&mut b);
    }
}

#[tokio::test]
async fn explicit_malformed_signal_withdraws_mixed_generation_but_spares_other_publishers() {
    for signal in [
        Event::PublishDone {
            request_id: RequestId(0),
            status_code: Done::MalformedTrack,
            stream_count: 1,
        },
        Event::Object {
            request_id: RequestId(0),
            event: ObjectEvent::MalformedTrack,
        },
        Event::RequestRejected {
            request_id: RequestId(0),
            error_code: Code::MalformedTrack,
            retry_after: None,
            reason_bytes: 0,
        },
    ] {
        let mut router = router();
        let (mut bad, mut good, mut viewer) =
            (peer(&mut router), peer(&mut router), peer(&mut router));
        let first = publish(&mut router, &mut bad, vec![]).await;
        let second = publish(&mut router, &mut good, vec![]).await;
        let generation = router.tracks[&name()].generation;
        let reader = subscribe(&mut router, &viewer, 0, vec![]).await;
        assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
        router.receive(first, object(0, 10));
        expect_object(&mut viewer, 0);
        router.event(bad.id, Box::new(signal));
        assert!(
            matches!(next(&mut viewer), Action::Done(id, Done::MalformedTrack) if id == reader.id)
        );
        assert!(!router.sources.contains_key(&first));
        assert!(router.sources.contains_key(&second));
        assert_ne!(router.tracks[&name()].generation, generation);
        assert_eq!(router.snapshot(viewer.id, &name()).unwrap().0, None);
        quiet(&mut bad);
        quiet(&mut good);
        quiet(&mut viewer);
        subscribe(&mut router, &viewer, 2, vec![]).await;
        assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
        // A stale signal cannot poison the replacement generation.
        router.event(
            bad.id,
            Box::new(Event::PublishDone {
                request_id: first.id,
                status_code: Done::MalformedTrack,
                stream_count: 1,
            }),
        );
        router.receive(first, object(0, 11));
        router.receive(second, object(0, 12));
        expect_object(&mut viewer, 0);
        quiet(&mut viewer);
        quiet(&mut good);
    }
}

#[tokio::test]
async fn conflicted_object_terminates_every_route_and_republish_has_a_new_cache() {
    let mut router = router();
    let (mut a, mut b, mut viewer) = (peer(&mut router), peer(&mut router), peer(&mut router));
    let first = publish(&mut router, &mut a, vec![]).await;
    let second = publish(&mut router, &mut b, vec![]).await;
    let generation = router.tracks[&name()].generation;
    subscribe(&mut router, &viewer, 0, vec![]).await;
    assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
    router.receive(first, object(0, 1));
    router.receive(second, object(0, 1));
    assert!(matches!(
        next(&mut viewer),
        Action::Live(_, Live::Object(..))
    ));
    quiet(&mut viewer);
    router.receive(second, object(0, 2));
    for publisher in [&mut a, &mut b] {
        assert!(matches!(
            next(publisher),
            Action::Cancel(_, Reset::MalformedTrack)
        ));
    }
    assert!(matches!(
        next(&mut viewer),
        Action::Done(_, Done::MalformedTrack)
    ));
    assert!(router.readers.is_empty() && router.sources.is_empty() && router.tracks.is_empty());
    let mut replacement = peer(&mut router);
    publish(&mut router, &mut replacement, vec![]).await;
    router.receive(first, object(10, 88));
    assert_ne!(generation, router.tracks[&name()].generation);
    assert_eq!(router.snapshot(viewer.id, &name()).unwrap().0, None);
}

#[tokio::test]
async fn explicit_self_subscription_waits_for_confirmation_and_cancels_independently() {
    let mut router = router();
    let mut publisher = peer(&mut router);
    let source = begin_publish(&mut router, &mut publisher, vec![Param::Paused(true)]).await;
    let reader = subscribe(&mut router, &publisher, 2, vec![]).await;
    quiet(&mut publisher);
    router.confirmed(source);
    assert!(
        matches!(next(&mut publisher), Action::UpstreamUpdate(id, UpstreamUpdate::Resume(None)) if id == source.id)
    );
    quiet(&mut publisher);
    router.source_state(source, None, &[Param::Paused(false)]);
    assert!(matches!(next(&mut publisher), Action::Subscribe(id, _, None, _) if id == reader.id));
    router.receive(source, object(0, 5));
    assert!(
        matches!(next(&mut publisher), Action::Live(id, Live::Object(obj, ..))
        if id == reader.id && obj.location == location(0))
    );
    router.receive(source, end(0, Some(Reset::Cancelled)));
    expect_boundary(&mut publisher, Some(Reset::Cancelled));
    change(
        &mut router,
        &mut publisher,
        reader,
        4,
        vec![Param::Paused(true)],
    )
    .await;
    router.retire(reader, Done::GoingAway);
    assert!(router.sources.contains_key(&source));
    assert!(router.readers.is_empty());
    router.receive(source, object_on(2, 1, 6));
    router.receive(source, end_on(2, 1, None));
    quiet(&mut publisher);

    let next_reader = subscribe(&mut router, &publisher, 6, vec![]).await;
    assert!(
        matches!(next(&mut publisher), Action::Subscribe(id, _, Some(at), _)
        if id == next_reader.id && at == location(1))
    );
    router.retire(source, Done::TrackEnded);
    assert!(
        matches!(next(&mut publisher), Action::Done(id, Done::TrackEnded) if id == next_reader.id)
    );
    assert!(router.readers.is_empty() && router.sources.is_empty() && router.tracks.is_empty());
    quiet(&mut publisher);
}

#[tokio::test]
async fn a_namespace_alone_cannot_open_a_self_subscription_or_relay_loop() {
    let mut router = router();
    let mut publisher = peer(&mut router);
    let owner = key(&publisher, 0);
    router.namespace(owner, name().namespace, grant(&router, &publisher).await);
    assert!(matches!(next(&mut publisher), Action::Namespace(..)));
    let reader = subscribe(&mut router, &publisher, 2, vec![]).await;
    assert!(
        matches!(next(&mut publisher), Action::Reject(id, None, Code::DoesNotExist, _)
        if id == reader.id)
    );
    assert!(router.opening.is_empty() && router.sources.is_empty() && router.readers.is_empty());
    quiet(&mut publisher);
}

#[tokio::test]
async fn duplicate_sources_deliver_once_to_explicit_readers_including_the_origin() {
    let mut router = router();
    let (mut a, mut b, mut viewer) = (peer(&mut router), peer(&mut router), peer(&mut router));
    let first = publish(&mut router, &mut a, vec![]).await;
    let second = publish(&mut router, &mut b, vec![]).await;
    subscribe(&mut router, &viewer, 0, vec![]).await;
    subscribe(&mut router, &a, 2, vec![]).await;
    assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
    assert!(matches!(next(&mut a), Action::Subscribe(..)));
    router.receive(first, object(0, 5));
    router.receive(second, object(0, 5));
    router.receive(second, end(0, Some(Reset::Cancelled)));
    router.retire(second, Done::GoingAway);
    for session in [&mut viewer, &mut a] {
        expect_object(session, 0);
        quiet(session);
    }
    quiet(&mut b);
    router.receive(first, object(1, 6));
    router.receive(first, end(1, None));
    router.retire(first, Done::TrackEnded);
    for session in [&mut viewer, &mut a] {
        expect_object(session, 1);
        expect_boundary(session, None);
        assert!(matches!(next(session), Action::Done(_, Done::TrackEnded)));
        quiet(session);
    }
    quiet(&mut b);
}

#[tokio::test]
async fn crossing_publishers_restart_only_the_reader_with_an_unproven_gap() {
    let mut router = router();
    let (mut a, mut b) = (peer(&mut router), peer(&mut router));
    let (mut all, mut suffix) = (peer(&mut router), peer(&mut router));
    let first = publish(&mut router, &mut a, vec![]).await;
    let second = publish(&mut router, &mut b, vec![]).await;
    subscribe(&mut router, &all, 0, vec![]).await;
    subscribe(
        &mut router,
        &suffix,
        0,
        vec![Param::LocationFilter(LocationFilter::AbsoluteStart {
            start: location(2),
        })],
    )
    .await;
    assert!(matches!(next(&mut all), Action::Subscribe(..)));
    assert!(matches!(next(&mut suffix), Action::Subscribe(..)));

    router.receive(first, object(0, 0));
    router.receive(second, object(2, 2));
    router.receive(first, object(1, 1));
    expect_object(&mut all, 0);
    expect_boundary(&mut all, Some(Reset::Cancelled));
    expect_object(&mut all, 2);
    expect_boundary(&mut all, Some(Reset::Cancelled));
    expect_object(&mut all, 1);
    expect_object(&mut suffix, 2);
    quiet(&mut suffix);

    // B's FIN still belongs to the suffix reader; A owns the new segment
    // for the other reader. Its delayed duplicate cannot repair the reset.
    router.receive(second, end(2, None));
    expect_boundary(&mut suffix, None);
    quiet(&mut all);
    router.receive(first, object(2, 2));
    router.receive(first, end(2, None));
    expect_boundary(&mut all, Some(Reset::Cancelled));
    expect_boundary(&mut all, None); // release STOP_SENDING after the reset
    quiet(&mut all);
    quiet(&mut suffix);
    assert_eq!(router.readers.len(), 2);
}

#[tokio::test]
async fn contiguous_handoff_survives_old_source_departure_and_late_stream_reset() {
    let mut router = router();
    let (mut a, mut b, mut reader) = (peer(&mut router), peer(&mut router), peer(&mut router));
    let first = publish(&mut router, &mut a, vec![]).await;
    let second = publish(&mut router, &mut b, vec![]).await;
    subscribe(&mut router, &reader, 0, vec![]).await;
    assert!(matches!(next(&mut reader), Action::Subscribe(..)));
    router.receive(first, object(0, 0));
    router.receive(first, object(4, 4)); // same stream proves a sparse sequence
    router.receive(second, object(5, 5));
    router.retire(first, Done::GoingAway);
    router.receive(second, object_on(2, 6, 6));
    router.receive(second, end_on(1, 5, Some(Reset::Cancelled)));
    router.receive(second, object_on(2, 10, 10));
    router.receive(second, end_on(2, 10, None));
    for id in [0, 4, 5, 6, 10] {
        expect_object(&mut reader, id);
    }
    expect_boundary(&mut reader, None);
    quiet(&mut reader);
    assert!(router.tracks[&name()].streams.owned_by(second).is_empty());
}

#[tokio::test]
async fn overlapping_streams_on_one_request_cannot_prove_each_others_predecessors() {
    let mut router = router();
    let (mut upstream, mut reader) = (peer(&mut router), peer(&mut router));
    let source = publish(&mut router, &mut upstream, vec![]).await;
    subscribe(&mut router, &reader, 0, vec![]).await;
    assert!(matches!(next(&mut reader), Action::Subscribe(..)));
    router.receive(source, object(0, 0));
    router.receive(source, object_on(2, 3, 3));
    router.receive(source, end_on(1, 0, Some(Reset::Cancelled)));
    expect_object(&mut reader, 0);
    expect_boundary(&mut reader, Some(Reset::Cancelled));
    expect_object(&mut reader, 3);
    quiet(&mut reader);
    router.retire(source, Done::GoingAway);
    expect_boundary(&mut reader, Some(Reset::SessionClosed));
    assert!(matches!(
        next(&mut reader),
        Action::Done(_, Done::GoingAway)
    ));
    quiet(&mut reader);
}

#[tokio::test]
async fn pausing_one_reader_resets_once_and_does_not_forge_a_complete_suffix() {
    let mut router = router();
    let (mut publisher, mut paused, mut continuous, mut idle) = (
        peer(&mut router),
        peer(&mut router),
        peer(&mut router),
        peer(&mut router),
    );
    let source = publish(&mut router, &mut publisher, vec![]).await;
    let reader = subscribe(&mut router, &paused, 0, vec![]).await;
    subscribe(&mut router, &continuous, 0, vec![]).await;
    subscribe(&mut router, &idle, 0, vec![Param::Paused(true)]).await;
    for viewer in [&mut paused, &mut continuous, &mut idle] {
        assert!(matches!(next(viewer), Action::Subscribe(..)));
    }
    router.receive(source, object(0, 0));
    expect_object(&mut paused, 0);
    change(
        &mut router,
        &mut paused,
        reader,
        2,
        vec![Param::Paused(true)],
    )
    .await;
    router.receive(source, object(1, 1));
    router.receive(source, object(2, 2));
    expect_boundary(&mut paused, Some(Reset::Cancelled));
    quiet(&mut paused);
    change(
        &mut router,
        &mut paused,
        reader,
        4,
        vec![Param::Paused(false)],
    )
    .await;
    router.receive(source, object(3, 3));
    router.receive(source, end(3, None));
    expect_object(&mut paused, 3);
    expect_boundary(&mut paused, Some(Reset::Cancelled));
    expect_boundary(&mut paused, None); // no open stream remains to FIN
    for index in 0..4 {
        expect_object(&mut continuous, index);
    }
    expect_boundary(&mut continuous, None);
    quiet(&mut continuous);
    quiet(&mut paused);
    quiet(&mut idle);
}

#[tokio::test]
async fn an_upstream_fin_beyond_the_last_selected_object_resets_the_open_prefix() {
    let mut router = router();
    let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
    let source = publish(&mut router, &mut publisher, vec![]).await;
    subscribe(&mut router, &viewer, 0, vec![]).await;
    assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
    router.receive(source, object(0, 0));
    router.receive(source, end(1, None));
    expect_object(&mut viewer, 0);
    expect_boundary(&mut viewer, Some(Reset::Cancelled));
    expect_boundary(&mut viewer, None); // release only, after the reset
    quiet(&mut viewer);
}

#[tokio::test]
async fn new_start_after_a_filtered_gap_allows_a_clean_reopened_stream() {
    let mut router = router();
    let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
    let source = publish(&mut router, &mut publisher, vec![]).await;
    let reader = subscribe(&mut router, &viewer, 0, vec![]).await;
    assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
    router.receive(source, object(0, 0));
    expect_object(&mut viewer, 0);
    change(
        &mut router,
        &mut viewer,
        reader,
        2,
        vec![Param::LocationFilter(LocationFilter::AbsoluteStart {
            start: location(3),
        })],
    )
    .await;
    router.receive(source, object(1, 1));
    router.receive(source, object(2, 2));
    router.receive(source, object(3, 3));
    router.receive(source, end(3, None));
    expect_boundary(&mut viewer, Some(Reset::Cancelled));
    expect_object(&mut viewer, 3);
    expect_boundary(&mut viewer, None);
    quiet(&mut viewer);
}

#[test]
fn duplicate_input_streams_are_bounded_and_release_capacity_on_close() {
    let source = Key {
        peer: Uuid::nil(),
        id: RequestId(0),
    };
    let input = |n| (source, StreamId::new(Side::Client, Dir::Uni, n));
    let group = (GroupId(7), SubgroupId(17));
    let mut streams = Inputs::default();
    for id in 0..cache::MAX_ITEMS as u64 {
        assert!(
            streams
                .observe(input(id), group, ObjectId(0), false)
                .is_some()
        );
    }
    let extra = input(cache::MAX_ITEMS as u64);
    assert!(streams.observe(extra, group, ObjectId(0), false).is_none());
    assert!(
        streams
            .observe(input(0), group, ObjectId(1), false)
            .is_some()
    );
    assert_eq!(streams.remove(input(0)), Some((group, ObjectId(1), false)));
    assert!(streams.observe(extra, group, ObjectId(0), false).is_some());
}

#[tokio::test]
async fn updates_freeze_relative_location_and_paused_sources_are_resumed_before_acceptance() {
    let mut router = router();
    let (mut upstream, mut viewer) = (peer(&mut router), peer(&mut router));
    let source = publish(&mut router, &mut upstream, vec![Param::Paused(true)]).await;
    let reader = subscribe(
        &mut router,
        &viewer,
        0,
        vec![Param::LocationFilter(LocationFilter::NextObject)],
    )
    .await;
    assert!(matches!(
        next(&mut upstream),
        Action::UpstreamUpdate(_, UpstreamUpdate::Resume(None))
    ));
    quiet(&mut viewer);
    router.source_state(source, Some(location(3)), &[Param::Paused(false)]);
    assert!(matches!(next(&mut viewer),Action::Subscribe(_,_,Some(loc),_) if loc==location(3)));
    router.receive(source, object(3, 3));
    quiet(&mut viewer);
    router.receive(source, object(5, 5));
    assert!(matches!(
        next(&mut viewer),
        Action::Live(_, Live::Object(..))
    ));
    let update = RequestUpdateMessage {
        request_id: RequestId(2),
        parameters: vec![Param::SubscriberPriority(SubscriberPriority(8))],
    };
    router.update(reader, update, grant(&router, &viewer).await);
    assert!(matches!(next(&mut viewer),Action::Update(_,_,Some(loc)) if loc==location(5)));
    let ReaderPhase::Active(range) = router.readers[&reader].phase else {
        panic!()
    };
    assert!(range.permits(location(4), location(4)));
    router.receive(source, object(6, 6));
    assert!(matches!(
        next(&mut viewer),
        Action::Live(_, Live::Object(_, SubscriberPriority(8), ..))
    ));
}

#[tokio::test(start_paused = true)]
async fn expiry_and_prepaid_cleanup_survive_a_full_router_mailbox() {
    let mut router = router();
    let (mut publisher, mut reader) = (peer(&mut router), peer(&mut router));
    let source = publish(&mut router, &mut publisher, vec![]).await;
    let id = subscribe(&mut router, &reader, 0, vec![]).await;
    assert!(matches!(next(&mut reader), Action::Subscribe(..)));
    let at = Deadline::now() + Duration::from_millis(20);
    router.readers.get_mut(&id).unwrap().grant.expires_at = Some(at);
    router.expire(at);
    assert!(matches!(
        next(&mut reader),
        Action::Done(_, Done::ExpiredAuthToken)
    ));
    assert!(router.readers.is_empty());
    for _ in 0..COMMANDS {
        reader.submit(Command::Retired(RequestId(0), Done::InternalError), 1);
    }
    assert_eq!(router.slots.available_permits(), 0);
    drop(publisher);
    for _ in 0..=COMMANDS {
        router.advance().await;
    }
    assert_eq!(router.peers.len(), 1);
    assert!(!router.sources.contains_key(&source));
    assert_eq!(router.budget.available_permits(), COMMAND_BYTES);
}

#[tokio::test]
async fn slow_consumer_cannot_stall_another_outbox() {
    let mut router = router();
    let (mut upstream, slow, mut fast) = (peer(&mut router), peer(&mut router), peer(&mut router));
    let source = publish(&mut router, &mut upstream, vec![]).await;
    subscribe(&mut router, &slow, 0, vec![]).await;
    subscribe(&mut router, &fast, 0, vec![]).await;
    assert!(matches!(next(&mut fast), Action::Subscribe(..)));
    for index in 0..OUTBOX as u64 + 2 {
        router.receive(source, object(index, 9));
        assert!(matches!(next(&mut fast), Action::Live(_, Live::Object(..))));
    }
    assert!(slow.stop.is_cancelled());
    assert!(!fast.stop.is_cancelled());
    let id = slow.id;
    drop(slow);
    router.advance().await;
    assert!(!router.peers.contains_key(&id));
    assert_eq!(router.readers.len(), 1);
}

#[tokio::test]
async fn first_object_timeouts_apply_even_when_the_reader_filters_out_that_object() {
    let mut router = router();
    let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
    let owner = publish(&mut router, &mut publisher, vec![]).await;
    let ms = Duration::from_millis;
    let reader = subscribe(
        &mut router,
        &viewer,
        0,
        vec![
            Param::LocationFilter(LocationFilter::AbsoluteStart { start: location(1) }),
            Param::ObjectDeliveryTimeout(ms(20)),
            Param::SubgroupDeliveryTimeout(ms(25)),
        ],
    )
    .await;
    assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
    let mut first = object(0, 8);
    let ObjectEvent::Live {
        object: original, ..
    } = &mut first
    else {
        unreachable!()
    };
    // Two delta-encoded properties. Object and subgroup timeout values
    // override track defaults even though the first byte never goes downstream.
    original.raw_properties = Bytes::from_static(&[2, 15, 4, 30]);
    router.receive(owner, first);
    quiet(&mut viewer);

    let header = Instant::now() - ms(5);
    let mut second = object(1, 9);
    let ObjectEvent::Live {
        object: later,
        header_received_at,
        received_at,
        ..
    } = &mut second
    else {
        unreachable!()
    };
    *header_received_at = header;
    *received_at = header - ms(10);
    // Ignore an otherwise valid setting on a non-first object.
    later.raw_properties = Bytes::from_static(&[2, 1, 4, 2]);
    router.receive(owner, second);
    assert!(
        matches!(next(&mut viewer), Action::Live(_, Live::Object(_, _, _, _, ForwardingDeadlines { finish_by: Some(at), .. })) if at == header + ms(15))
    );
    change(
        &mut router,
        &mut viewer,
        reader,
        2,
        vec![
            Param::ObjectDeliveryTimeout(ms(3)),
            Param::SubgroupDeliveryTimeout(Duration::ZERO),
        ],
    )
    .await;
    let third = object(2, 10);
    let ObjectEvent::Live {
        header_received_at, ..
    } = third
    else {
        unreachable!()
    };
    router.receive(owner, third);
    assert!(
        matches!(next(&mut viewer), Action::Live(_, Live::Object(_, _, _, _, ForwardingDeadlines { finish_by: Some(at), .. })) if at == header_received_at + ms(3))
    );
    let fin = end(2, None);
    let ObjectEvent::SubgroupEnded { received_at, .. } = fin else {
        unreachable!()
    };
    router.receive(owner, fin);
    assert!(
        matches!(next(&mut viewer), Action::Live(_, Live::Boundary(_, Some(at), None)) if at == received_at + ms(30))
    );
    assert!(router.tracks[&name()].delivery.is_empty());
}

#[tokio::test]
async fn withdrawing_a_namespace_while_allocating_replaces_or_rejects_the_upstream() {
    for replacement in [true, false] {
        let mut router = router();
        let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
        let original = key(&publisher, 0);
        router.namespace(original, name().namespace, grant(&router, &publisher).await);
        assert!(matches!(next(&mut publisher), Action::Namespace(_)));
        let reader = subscribe(&mut router, &viewer, 0, vec![]).await;
        let Action::Start(first, Start::Subscribe(..)) = next(&mut publisher) else {
            panic!()
        };
        let other = key(&publisher, 2);
        if replacement {
            router.namespace(
                other,
                TrackNamespace(vec![Bytes::from_static(b"\xff")]),
                grant(&router, &publisher).await,
            );
            assert!(matches!(next(&mut publisher), Action::Namespace(_)));
        }
        router.retire(original, Done::GoingAway);
        if replacement {
            let Action::Start(ticket, Start::Subscribe(..)) = next(&mut publisher) else {
                panic!()
            };
            router.started(publisher.id, ticket, Some(RequestId(3)));
            router.connected(key(&publisher, 3), name(), None, vec![]);
            assert!(matches!(next(&mut viewer), Action::Subscribe(id, ..) if id == reader.id));
        } else {
            assert!(
                matches!(next(&mut viewer), Action::Reject(id, None, Code::Unavailable, _) if id == reader.id)
            );
        }
        router.started(publisher.id, first, Some(RequestId(1)));
        assert!(matches!(
            next(&mut publisher),
            Action::Cancel(RequestId(1), Reset::Cancelled)
        ));
        quiet(&mut viewer);
    }
}

#[tokio::test]
async fn an_excluded_source_cannot_leak_its_largest_location_through_the_cache() {
    let mut router = router();
    let (mut a, mut b) = (peer(&mut router), peer(&mut router));
    let source = publish(&mut router, &mut a, vec![]).await;
    publish(&mut router, &mut b, vec![]).await;
    router.receive(source, object(9, 11));
    assert_eq!(router.snapshot(a.id, &name()).unwrap().0, None);
    assert_eq!(router.snapshot(b.id, &name()).unwrap().0, Some(location(9)));
}

#[tokio::test(start_paused = true)]
async fn publish_expires_is_advisory_and_never_replaces_the_authorization_deadline() {
    for hint in [
        Duration::ZERO,
        Duration::from_millis(5),
        Duration::from_secs(60),
    ] {
        let mut router = router();
        let mut publisher = peer(&mut router);
        let source = key(&publisher, 0);
        let mut auth = grant(&router, &publisher).await;
        let expiry = Deadline::now() + Duration::from_secs(10);
        auth.expires_at = Some(expiry);
        router.publish(
            source,
            PublishRequest {
                request_id: source.id,
                track: name(),
                track_alias: TrackAlias(8),
                parameters: vec![Param::Expires(hint)],
                track_properties: vec![],
            },
            auth,
        );
        let acceptance = publisher.actions.try_recv().unwrap();
        assert_eq!(acceptance.expiry, Some(expiry));
        router.confirmed(source);
        router.expire(Deadline::now() + Duration::from_secs(1));
        assert!(router.sources[&source].established());
        quiet(&mut publisher);
        router.expire(expiry);
        assert!(!router.sources.contains_key(&source));
        assert!(matches!(
            next(&mut publisher),
            Action::Cancel(_, Reset::ExpiredAuthToken)
        ));
    }
}
