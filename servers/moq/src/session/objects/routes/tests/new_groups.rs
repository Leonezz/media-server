use super::*;

fn dynamic_groups() -> Properties {
    vec![RawKeyValuePair::even(TrackPropertySummary::DYNAMIC_GROUPS, 1).unwrap()]
}

async fn dynamic_publisher(router: &mut Router, publisher: &mut Session) -> Key {
    let source = key(publisher, 0);
    router.publish(
        source,
        PublishRequest {
            request_id: source.id,
            track: name(),
            track_alias: TrackAlias(8),
            parameters: vec![Param::LargestObject(location(0))],
            track_properties: dynamic_groups(),
        },
        grant(router, publisher).await,
    );
    assert!(matches!(next(publisher), Action::Publish(..)));
    router.confirmed(source);
    source
}

async fn request_group(
    router: &mut Router,
    viewer: &mut Session,
    reader: Key,
    id: u64,
    group: u64,
) {
    change(
        router,
        viewer,
        reader,
        id,
        vec![Param::NewGroupRequest(group)],
    )
    .await;
}

fn response(router: &mut Router, source: Key, id: u64, at: Option<Location>) {
    router.event(
        source.peer,
        Box::new(Event::RequestUpdated {
            request_id: source.id,
            update_id: RequestId(id),
            largest_object: at,
        }),
    );
}

fn expect_upstream(publisher: &mut Session, source: Key, expected: UpstreamUpdate) {
    let Action::UpstreamUpdate(id, change) = next(publisher) else {
        panic!("expected upstream REQUEST_UPDATE")
    };
    assert_eq!(id, source.id);
    assert_eq!(change, expected);
}

#[tokio::test]
async fn new_group_requests_are_forwarded_for_established_dynamic_tracks() {
    let mut router = router();
    let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
    let source = dynamic_publisher(&mut router, &mut publisher).await;
    let reader = subscribe(&mut router, &viewer, 0, vec![Param::NewGroupRequest(8)]).await;
    assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
    expect_upstream(&mut publisher, source, UpstreamUpdate::NewGroup(8));

    // A higher request while queued and two more while in flight collapse
    // into one upgrade. A stale response cannot release that upgrade.
    request_group(&mut router, &mut viewer, reader, 2, 9).await;
    router.update_started(source, RequestId(1));
    for (id, n) in [(4, 11), (6, 10), (8, 8), (10, 0)] {
        request_group(&mut router, &mut viewer, reader, id, n).await;
    }
    response(&mut router, source, 3, None);
    quiet(&mut publisher);
    response(&mut router, source, 1, Some(location(1)));
    expect_upstream(&mut publisher, source, UpstreamUpdate::NewGroup(11));
    router.update_started(source, RequestId(3));
    response(&mut router, source, 3, Some(location(2)));
    for (id, n) in [(12, 0), (14, 7), (16, 11)] {
        request_group(&mut router, &mut viewer, reader, id, n).await;
    }
    quiet(&mut publisher);
    // The ACK alone did not clear the outstanding request. A larger
    // request can supersede it without waiting for the next group.
    request_group(&mut router, &mut viewer, reader, 18, 12).await;
    expect_upstream(&mut publisher, source, UpstreamUpdate::NewGroup(12));
    quiet(&mut publisher);
}

#[tokio::test]
async fn new_group_before_a_late_update_ack_does_not_rearm_the_old_request() {
    let mut router = router();
    let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
    let source = dynamic_publisher(&mut router, &mut publisher).await;
    let reader = subscribe(&mut router, &viewer, 0, vec![Param::NewGroupRequest(10)]).await;
    assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
    expect_upstream(&mut publisher, source, UpstreamUpdate::NewGroup(10));
    router.update_started(source, RequestId(1));
    let mut event = object(0, 42);
    let ObjectEvent::Live { object, .. } = &mut event else {
        unreachable!()
    };
    object.location.group = GroupId(8);
    router.receive(source, event);
    assert!(matches!(next(&mut viewer), Action::Live(..)));
    // A request at or below the group now on the wire is stale.
    request_group(&mut router, &mut viewer, reader, 2, 8).await;
    // A fresh zero can wait for the older update's reply.
    request_group(&mut router, &mut viewer, reader, 4, 0).await;
    quiet(&mut publisher);
    response(&mut router, source, 1, Some(location(3)));
    expect_upstream(&mut publisher, source, UpstreamUpdate::NewGroup(0));
    router.update_started(source, RequestId(3));
    response(&mut router, source, 3, None);
    request_group(&mut router, &mut viewer, reader, 6, 0).await;
    quiet(&mut publisher);
}

#[tokio::test]
async fn a_first_byte_retires_a_stale_upgrade_before_a_fresh_zero_is_coalesced() {
    let mut router = router();
    let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
    let source = dynamic_publisher(&mut router, &mut publisher).await;
    let reader = subscribe(&mut router, &viewer, 0, vec![Param::NewGroupRequest(8)]).await;
    assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
    expect_upstream(&mut publisher, source, UpstreamUpdate::NewGroup(8));
    router.update_started(source, RequestId(1));
    request_group(&mut router, &mut viewer, reader, 2, 9).await;
    let location = Location {
        group: GroupId(9),
        object: ObjectId(0),
    };
    router.receive(source, ObjectEvent::Started { location });
    request_group(&mut router, &mut viewer, reader, 4, 0).await;
    quiet(&mut publisher);
    response(&mut router, source, 1, Some(location));
    expect_upstream(&mut publisher, source, UpstreamUpdate::NewGroup(0));
}

#[tokio::test]
async fn resuming_a_dynamic_source_combines_the_request_without_replaying_it_from_fill() {
    let mut router = router();
    let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
    let source = dynamic_publisher(&mut router, &mut publisher).await;
    router.receive(source, object(0, 42));
    router.source_state(source, Some(location(0)), &[Param::Paused(true)]);
    let reader = subscribe(
        &mut router,
        &viewer,
        0,
        vec![
            Param::NewGroupRequest(8),
            Param::LocationFilter(LocationFilter::NextObject),
            Param::FillParameters(vec![Param::LocationFilter(LocationFilter::AbsoluteStart {
                start: location(0),
            })]),
        ],
    )
    .await;
    expect_upstream(&mut publisher, source, UpstreamUpdate::Resume(Some(8)));
    quiet(&mut viewer);
    router.update_started(source, RequestId(1));
    response(&mut router, source, 1, Some(location(0)));
    assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
    assert!(matches!(next(&mut viewer), Action::History(_)));
    router.receive(source, object(1, 43));
    expect_object(&mut viewer, 1);
    request_group(&mut router, &mut viewer, reader, 2, 8).await;
    quiet(&mut publisher);
    request_group(&mut router, &mut viewer, reader, 4, 9).await;
    expect_upstream(&mut publisher, source, UpstreamUpdate::NewGroup(9));
    quiet(&mut publisher);
    quiet(&mut viewer);
}

#[tokio::test]
async fn a_group_only_ack_cannot_resume_a_paused_publisher() {
    let mut router = router();
    let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
    let source = dynamic_publisher(&mut router, &mut publisher).await;
    subscribe(&mut router, &viewer, 0, vec![Param::NewGroupRequest(0)]).await;
    assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
    expect_upstream(&mut publisher, source, UpstreamUpdate::NewGroup(0));
    router.update_started(source, RequestId(1));
    router.source_state(source, None, &[Param::Paused(true)]);
    quiet(&mut publisher);
    response(&mut router, source, 1, None);
    assert!(router.snapshot(viewer.id, &name()).is_none());
    expect_upstream(&mut publisher, source, UpstreamUpdate::Resume(None));
    router.update_started(source, RequestId(3));
    response(&mut router, source, 3, None);
    assert!(router.snapshot(viewer.id, &name()).is_some());
    quiet(&mut publisher);
}

#[tokio::test]
async fn initial_new_group_survives_upstream_ticketing_and_later_requests_respect_properties() {
    for dynamic in [true, false] {
        let mut router = router();
        let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
        let owner = key(&publisher, 0);
        router.namespace(owner, name().namespace, grant(&router, &publisher).await);
        assert!(matches!(next(&mut publisher), Action::Namespace(_)));
        subscribe(&mut router, &viewer, 0, vec![Param::NewGroupRequest(0)]).await;
        let Action::Start(ticket, Start::Subscribe(track, _, Some(0))) = next(&mut publisher)
        else {
            panic!("the first upstream SUBSCRIBE must carry even NEW_GROUP_REQUEST=0")
        };
        assert_eq!(track, name());
        subscribe(&mut router, &viewer, 2, vec![Param::NewGroupRequest(8)]).await;
        let source = key(&publisher, 1);
        router.started(publisher.id, ticket, Some(source.id));
        subscribe(&mut router, &viewer, 4, vec![Param::NewGroupRequest(9)]).await;
        quiet(&mut publisher);
        let properties = if dynamic { dynamic_groups() } else { vec![] };
        router.connected(source, name(), Some(location(2)), properties);
        for _ in 0..3 {
            assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
        }
        if dynamic {
            expect_upstream(&mut publisher, source, UpstreamUpdate::NewGroup(9));
        }
        quiet(&mut publisher);
        quiet(&mut viewer);
    }
}

#[tokio::test]
async fn a_group_observed_while_an_update_is_queued_cannot_clear_the_later_send() {
    let mut router = router();
    let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
    let source = dynamic_publisher(&mut router, &mut publisher).await;
    let reader = subscribe(&mut router, &viewer, 0, vec![Param::NewGroupRequest(0)]).await;
    assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
    expect_upstream(&mut publisher, source, UpstreamUpdate::NewGroup(0));
    let at = Location {
        group: GroupId(8),
        object: ObjectId(0),
    };
    router.source_state(source, Some(at), &[]);
    router.update_started(source, RequestId(1));
    response(&mut router, source, 1, Some(at));
    request_group(&mut router, &mut viewer, reader, 2, 0).await;
    quiet(&mut publisher);
}

#[tokio::test]
async fn a_stale_new_group_does_not_reach_a_second_publisher_behind_the_largest_group() {
    let mut router = router();
    let (mut first, mut second, mut viewer) =
        (peer(&mut router), peer(&mut router), peer(&mut router));
    let source = dynamic_publisher(&mut router, &mut first).await;
    let other = dynamic_publisher(&mut router, &mut second).await;
    let at = Location {
        group: GroupId(8),
        object: ObjectId(0),
    };
    router.source_state(source, Some(at), &[]);
    let reader = subscribe(&mut router, &viewer, 0, vec![Param::NewGroupRequest(8)]).await;
    assert!(
        matches!(next(&mut viewer), Action::Subscribe(_, _, Some(largest), _) if largest == at)
    );
    request_group(&mut router, &mut viewer, reader, 2, 8).await;
    quiet(&mut first);
    quiet(&mut second);
    request_group(&mut router, &mut viewer, reader, 4, 9).await;
    expect_upstream(&mut first, source, UpstreamUpdate::NewGroup(9));
    expect_upstream(&mut second, other, UpstreamUpdate::NewGroup(9));
}

#[tokio::test]
async fn initial_and_updated_new_group_requests_use_the_same_upstream_wire_stream() {
    use moq_formats::{
        primitives::MoqtVersion,
        transport::{
            messages::{
                ControlStreamMessage, RequestStreamMessage as Message, SetupMessage,
                SubscribeOkMessage,
            },
            params::SetupOption,
        },
    };
    use moq_proto::{
        moqt_engine::{MoqtEngineConfig, MoqtTransportAction as WireAction, ObjectMode},
        underlay_engine::MoqUnderlayKind,
    };
    use wire_codec::{WireDecode, WireEncode};

    let mut engine = Engine::try_new(
        Instant::now(),
        MoqUnderlayKind::RawQuic,
        MoqtVersion::Draft23,
        MoqtEngineConfig {
            object_mode: ObjectMode::Opaque,
            ..Default::default()
        },
    )
    .unwrap();
    crate::tests::open_control(&mut engine);
    let setup = ControlStreamMessage::Setup(SetupMessage {
        options: vec![
            SetupOption::Path("/moq".into()),
            SetupOption::Authority("camera.test".into()),
            SetupOption::MaxRequestUpdates(1),
        ],
    });
    engine.handle_uni_stream_data(
        StreamId::new(Side::Client, Dir::Uni, 0),
        &setup.encode_to_bytes().unwrap(),
        false,
    );
    engine.poll();
    assert!(engine.is_setup_completed());

    let mut router = router();
    let (mut publisher, mut viewer) = (peer(&mut router), peer(&mut router));
    router.namespace(
        key(&publisher, 0),
        name().namespace,
        grant(&router, &publisher).await,
    );
    assert!(matches!(next(&mut publisher), Action::Namespace(_)));
    let reader = subscribe(&mut router, &viewer, 0, vec![Param::NewGroupRequest(0)]).await;
    assert!(publisher.progress(Some(&mut engine)).await.is_continue());
    router.advance().await;
    let WireAction::OpenBiRequestStream {
        request_id,
        initial_bytes,
    } = engine.poll().actions.pop().unwrap()
    else {
        panic!("missing upstream request")
    };
    let Message::Subscribe(initial) = Message::decode_exact(initial_bytes).unwrap() else {
        panic!("missing SUBSCRIBE")
    };
    assert_eq!(new_group(&initial.parameters), Some(0));
    let stream = StreamId::new(Side::Server, Dir::Bi, 0);
    engine.register_opened_bi_stream(request_id, stream);
    let ok = Message::SubscribeOk(SubscribeOkMessage {
        track_alias: TrackAlias(12),
        parameters: vec![Param::LargestObject(location(0))],
        track_properties: dynamic_groups(),
    });
    engine.handle_bi_stream_data(stream, &ok.encode_to_bytes().unwrap(), false);
    let accepted = engine.poll().events.pop().unwrap();
    assert!(matches!(accepted, Event::ServerSubscribeAccepted { .. }));
    publisher.dispatch(&mut engine, Instant::now(), accepted);
    router.advance().await;
    assert!(matches!(next(&mut viewer), Action::Subscribe(..)));
    request_group(&mut router, &mut viewer, reader, 2, 8).await;
    assert!(publisher.progress(Some(&mut engine)).await.is_continue());
    router.advance().await;
    let WireAction::WriteStream {
        stream_id,
        bytes,
        fin: false,
    } = engine.poll().actions.pop().unwrap()
    else {
        panic!("missing upstream update")
    };
    assert_eq!(stream_id, stream);
    let Message::RequestUpdate(update) = Message::decode_exact(bytes).unwrap() else {
        panic!("missing REQUEST_UPDATE")
    };
    assert_eq!(update.parameters, vec![Param::NewGroupRequest(8)]);
    let ok = Message::RequestOk(Default::default());
    engine.handle_bi_stream_data(stream, &ok.encode_to_bytes().unwrap(), false);
    let ack = engine.poll().events.pop().unwrap();
    assert!(
        matches!(ack, Event::RequestUpdated { update_id, .. } if update_id == update.request_id)
    );
    publisher.dispatch(&mut engine, Instant::now(), ack);
    router.advance().await;
    request_group(&mut router, &mut viewer, reader, 4, 9).await;
    let source = Key {
        peer: publisher.id,
        id: request_id,
    };
    expect_upstream(&mut publisher, source, UpstreamUpdate::NewGroup(9));
}
