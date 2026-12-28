use super::*;
use moq_formats::{
    loc::LocProperty,
    msf::{MsfCatalog, MsfCatalogDocument},
    primitives::SubgroupId,
    transport::{data_streams::ObjectStatus, kvp::RawKeyValuePair},
};

mod catalog_repair;
mod object_order;

fn catalog_bytes() -> Bytes {
    let (video, _) = moq_adapter::codec_bridge::build_video_msf_track(
        // The catalog describes the same 64x64 picture as vp8_sample().
        // Its configuration is usable even before the first picture arrives.
        &codec_common::video::VideoConfig::Vp8(Default::default()),
        Some(64),
        Some(64),
        None,
        None,
    )
    .unwrap();
    MsfCatalogDocument::Snapshot(MsfCatalog {
        tracks: vec![video],
        ..Default::default()
    })
    .to_json_vec()
    .unwrap()
    .into()
}

fn accepted(id: RequestId, alias: TrackAlias, last: Option<Location>) -> MoqtSessionEvent {
    MoqtSessionEvent::ServerSubscribeAccepted {
        request_id: id,
        track: track("a", "catalog"),
        track_alias: alias,
        largest_object: last,
        track_properties: vec![],
    }
}

fn catalog_fill(id: RequestId, location: Location) -> MoqtSessionEvent {
    MoqtSessionEvent::InboundFetchObject {
        request_id: id,
        track: track("a", "catalog"),
        raw_properties: Bytes::new(),
        record: FetchObjectRecord::Object {
            group_id: location.group,
            object_id: location.object,
            subgroup_id: Some(SubgroupId(0)),
            publisher_priority: Default::default(),
            properties: vec![],
            payload: catalog_bytes(),
        },
    }
}

async fn inbound(session: &mut Session, now: Instant, event: MoqtSessionEvent) {
    session
        .bindings
        .handle_event(&mut session.engine, now, event)
        .await;
}

fn received_catalog_count(session: &Session) -> u64 {
    session
        .bindings
        .ingest()
        .unwrap()
        .snapshots()
        .find(|t| t.name == "catalog")
        .map_or(0, |track| track.objects_total)
}

#[tokio::test]
async fn early_fill_and_live_wait_for_the_full_name_and_snapshot() {
    for finish_before_ok in [true, false] {
        let mut session = Session::new().await;
        let (_, actions) = session.request(announce(0, "a")).await;
        let [Action::OpenBiRequestStream { request_id, .. }] = actions.as_slice() else {
            panic!("expected catalog subscribe")
        };
        let id = *request_id;
        let alias = TrackAlias(17);
        let now = Instant::now();
        let cut = Location {
            group: GroupId(40),
            object: ObjectId(0),
        };
        inbound(&mut session, now, catalog_fill(id, cut)).await;
        if finish_before_ok {
            inbound(
                &mut session,
                now,
                MoqtSessionEvent::FetchStreamFinished { request_id: id },
            )
            .await;
        }
        // Neither another namespace's catalog nor a different alias may consume this authorization.
        push_inbound_object(
            &mut session,
            now,
            id,
            "other",
            "catalog",
            alias,
            41,
            0,
            vec![],
            catalog_bytes(),
        )
        .await;
        push_inbound_object(
            &mut session,
            now,
            id,
            "a",
            "catalog",
            TrackAlias(99),
            41,
            0,
            vec![],
            catalog_bytes(),
        )
        .await;
        push_inbound_object(
            &mut session,
            now,
            id,
            "a",
            "catalog",
            alias,
            40,
            0,
            vec![],
            catalog_bytes(),
        )
        .await;
        push_inbound_object(
            &mut session,
            now,
            id,
            "a",
            "catalog",
            alias,
            41,
            0,
            vec![],
            catalog_bytes(),
        )
        .await;
        assert_eq!(received_catalog_count(&session), 0);
        inbound(&mut session, now, accepted(id, alias, Some(cut))).await;
        if !finish_before_ok {
            assert_eq!(
                received_catalog_count(&session),
                1,
                "live must wait until the initial fill is complete"
            );
            inbound(
                &mut session,
                now,
                MoqtSessionEvent::FetchStreamFinished { request_id: id },
            )
            .await;
        }
        assert_eq!(received_catalog_count(&session), 2);
        assert!(session.bindings.next_ingest_expiry().is_none());
        let actions = session.engine.poll().actions;
        let requests: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::OpenBiRequestStream { initial_bytes, .. } => {
                    Some(Message::decode_exact(initial_bytes.clone()).unwrap())
                }
                _ => None,
            })
            .collect();
        assert!(
            matches!(requests.as_slice(), [Message::Subscribe(req)] if req.track == track("a", "video"))
        );
        inbound(
            &mut session,
            now,
            MoqtSessionEvent::PublishDone {
                request_id: id,
                status_code: PublishDoneCode::TrackEnded,
                stream_count: 2,
            },
        )
        .await;
        push_inbound_object(
            &mut session,
            now,
            id,
            "a",
            "catalog",
            alias,
            42,
            0,
            vec![],
            catalog_bytes(),
        )
        .await;
        assert_eq!(received_catalog_count(&session), 0);
        session.bindings.close().await;
    }
}

#[tokio::test]
async fn an_aborted_or_silent_fill_releases_waiting_live_data_only_once() {
    for silent in [false, true] {
        let mut session = Session::new().await;
        session.request(announce(0, "a")).await;
        let id = RequestId::SERVER_INITIAL;
        let alias = TrackAlias(4);
        let now = Instant::now();
        inbound(&mut session, now, accepted(id, alias, Some(Location::ZERO))).await;
        push_inbound_object(
            &mut session,
            now,
            id,
            "a",
            "catalog",
            alias,
            1,
            0,
            vec![],
            catalog_bytes(),
        )
        .await;
        assert_eq!(received_catalog_count(&session), 0);
        if silent {
            let deadline = session.bindings.next_ingest_expiry().unwrap();
            assert!(deadline > now);
            session
                .bindings
                .expire_pending_ingest(&mut session.engine, deadline);
        } else {
            inbound(
                &mut session,
                now,
                MoqtSessionEvent::FillAborted {
                    request_id: id,
                    subscription: id,
                },
            )
            .await;
        }
        inbound(&mut session, now, catalog_fill(id, Location::ZERO)).await;
        inbound(
            &mut session,
            now,
            MoqtSessionEvent::FetchStreamFinished { request_id: id },
        )
        .await;
        assert_eq!(received_catalog_count(&session), 1);
        assert!(!session.engine.is_closed());
        session.bindings.close().await;
    }
}

#[tokio::test]
async fn catalog_publish_is_not_a_grant_for_its_individual_media_tracks() {
    let mut session = Session::new().await;
    let request = publish_named(0, "a", "catalog", 1);
    assert!(matches!(
        session.request(request).await.0,
        Message::RequestOk(_)
    ));
    let now = Instant::now();
    push_inbound_object(
        &mut session,
        now,
        RequestId(0),
        "a",
        "catalog",
        TrackAlias(1),
        1,
        0,
        vec![],
        catalog_bytes(),
    )
    .await;
    assert_eq!(received_catalog_count(&session), 1);
    assert!(
        !session
            .engine
            .poll()
            .actions
            .iter()
            .any(|action| matches!(action, Action::OpenBiRequestStream { .. }))
    );
    let key = session.bindings.ingest().unwrap().publication.key().clone();
    let description = session.center.describe(&key.stream_id).await.unwrap();
    assert!(description.video_config.is_none());
    assert_eq!(description.snapshot.video.codec(), None);
    assert!(matches!(
        session.request(publish_named(2, "a", "video", 2)).await.0,
        Message::RequestOk(_)
    ));
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let description = session.center.describe(&key.stream_id).await.unwrap();
            if let Some(config) = description.video_config {
                assert_eq!(config.dimensions(), Some((64, 64)));
                assert_eq!(
                    description.snapshot.video.codec(),
                    Some(VideoCodecCommon::VP8)
                );
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the authorized track must receive its configuration");
    session.bindings.close().await;
}

#[tokio::test]
async fn properties_and_catalog_subgroup_are_checked_before_delivering_media() {
    let mut session = Session::new().await;
    let Message::Publish(mut request) = publish_named(0, "a", "video", 1) else {
        unreachable!()
    };
    request.track_properties = vec![RawKeyValuePair::even(LocProperty::ID_TIMESTAMP, 1).unwrap()];
    let (reply, _) = session.request(Message::Publish(request)).await;
    assert!(
        matches!(reply, Message::RequestError(error) if error.error_code == RequestErrorCode::MalformedTrack)
    );
    assert!(session.bindings.ingest().is_none());
    assert!(matches!(
        session.request(publish_named(2, "b", "catalog", 2)).await.0,
        Message::RequestOk(_)
    ));
    inbound(
        &mut session,
        Instant::now(),
        MoqtSessionEvent::InboundObject {
            request_id: RequestId(2),
            track: track("b", "catalog"),
            track_alias: TrackAlias(2),
            group_id: GroupId(1),
            object_id: ObjectId(0),
            subgroup_id: SubgroupId(1),
            status: ObjectStatus::Normal,
            properties: vec![],
            raw_properties: Bytes::new(),
            payload: catalog_bytes(),
            from_datagram: false,
        },
    )
    .await;
    assert!(session.engine.is_closed());
    assert_eq!(received_catalog_count(&session), 0);
    session.bindings.close().await;
}

#[tokio::test]
async fn a_stalled_fill_cannot_exhaust_live_capacity_or_close_other_tracks() {
    let mut session = Session::new().await;
    session.request(announce(0, "a")).await;
    let now = Instant::now();
    let id = RequestId::SERVER_INITIAL;
    let alias = TrackAlias(4);
    inbound(&mut session, now, accepted(id, alias, Some(Location::ZERO))).await;
    let body = catalog_bytes();
    let max = moq_adapter::ingest::DEFAULT_MAX_PENDING_OBJECTS as u64;
    for group in 1..=max {
        push_inbound_object(
            &mut session,
            now,
            id,
            "a",
            "catalog",
            alias,
            group,
            0,
            vec![],
            body.clone(),
        )
        .await;
    }
    assert_eq!(received_catalog_count(&session), 0);
    push_inbound_object(
        &mut session,
        now,
        id,
        "a",
        "catalog",
        alias,
        max + 1,
        0,
        vec![],
        body,
    )
    .await;
    assert_eq!(received_catalog_count(&session), max + 1);
    assert!(session.bindings.next_ingest_expiry().is_none());
    assert!(!session.engine.is_closed());
    session.bindings.close().await;
}

#[tokio::test]
async fn publish_state_guides_feedback_without_changing_the_authorized_live_range() {
    use moq_formats::transport::messages::PublishStateNotifyMessage;

    let mut session = Session::with_auth(
        AdmissionService::local_development(),
        vec![SetupOption::MaxRequestUpdates(4)],
    )
    .await;
    let now = Instant::now();
    session.request(publish_named(0, "a", "catalog", 1)).await;
    push_inbound_object(
        &mut session,
        now,
        RequestId(0),
        "a",
        "catalog",
        TrackAlias(1),
        1,
        0,
        vec![],
        catalog_bytes(),
    )
    .await;
    let Message::Publish(mut request) = publish_named(2, "a", "video", 2) else {
        unreachable!()
    };
    let id = request.request_id;
    let alias = request.track_alias;
    let at = |group| Location {
        group: GroupId(group),
        object: ObjectId(0),
    };
    request.parameters = vec![
        MessageParameter::LocationFilter(LocationFilter::NextObject),
        MessageParameter::LargestObject(at(6)),
    ];
    request.track_properties = MoqStandardTrackKind::Video.track_properties(true);
    assert!(matches!(
        session.request(Message::Publish(request)).await.0,
        Message::RequestOk(_)
    ));

    let state = |parameters| MoqtSessionEvent::PublishStateNotified {
        request_id: id,
        state: PublishStateNotifyMessage { parameters },
    };
    inbound(
        &mut session,
        now,
        state(vec![
            MessageParameter::LocationFilter(LocationFilter::None),
            MessageParameter::LargestObject(at(11)),
            MessageParameter::Paused(true),
        ]),
    )
    .await;
    for group in [6, 7] {
        push_inbound_object(
            &mut session,
            now,
            id,
            "a",
            "video",
            alias,
            group,
            0,
            vec![LocProperty::Timestamp(group)],
            vp8_sample(b"crossing notice"),
        )
        .await;
    }
    let received = session
        .bindings
        .ingest()
        .unwrap()
        .snapshots()
        .find(|t| t.name == "video")
        .unwrap();
    assert_eq!(received.objects_total, 1);
    assert!(!session.engine.is_closed());

    let feedback = |session: &mut Session| {
        session
            .bindings
            .receivers()
            .0
            .unwrap()
            .request_keyframe(&mut session.engine);
        session.engine.poll().actions
    };
    assert!(feedback(&mut session).is_empty(), "paused publication");
    inbound(
        &mut session,
        now,
        state(vec![MessageParameter::Paused(false)]),
    )
    .await;
    let check = |actions: Vec<Action>, requested| {
        let [
            Action::WriteStream {
                stream_id,
                bytes,
                fin: false,
            },
        ] = actions.as_slice()
        else {
            panic!("missing keyframe request {actions:?}");
        };
        assert_eq!(*stream_id, request_stream(id));
        let Message::RequestUpdate(update) = Message::decode_exact(bytes.clone()).unwrap() else {
            panic!("expected request update");
        };
        assert_eq!(
            update.parameters,
            [MessageParameter::NewGroupRequest(requested)]
        );
    };
    check(feedback(&mut session), 12);
    assert!(
        feedback(&mut session).is_empty(),
        "duplicate feedback for the same group"
    );
    inbound(
        &mut session,
        now,
        state(vec![MessageParameter::LargestObject(at(12))]),
    )
    .await;
    check(feedback(&mut session), 13);
    session.bindings.close().await;
}

#[tokio::test]
async fn last_direct_publish_releases_the_generation_before_the_connection_closes() {
    for cancelled in [false, true] {
        let mut session = Session::new().await;
        for request in [
            publish_named(0, "a", "catalog", 1),
            publish_named(2, "a", "video", 2),
        ] {
            assert!(matches!(
                session.request(request).await.0,
                Message::RequestOk(_)
            ));
        }
        let ingest = session.bindings.ingest().unwrap();
        let key = ingest.publication.key().clone();
        let lifetime = ingest.publication.lifetime();
        let finish = |id| {
            if cancelled {
                MoqtSessionEvent::RequestCancelled {
                    request_id: RequestId(id),
                }
            } else {
                MoqtSessionEvent::PublishDone {
                    request_id: RequestId(id),
                    status_code: PublishDoneCode::TrackEnded,
                    stream_count: 0,
                }
            }
        };
        inbound(&mut session, Instant::now(), finish(0)).await;
        assert!(lifetime.is_active());
        inbound(&mut session, Instant::now(), finish(2)).await;
        assert!(session.bindings.ingest().is_none());
        tokio::time::timeout(Duration::from_secs(2), lifetime.released())
            .await
            .expect("publication not released")
            .unwrap();
        let replacement = session
            .center
            .publish(CenterPublish::new(
                PublishProtocol::RTMP,
                key.stream_id.clone(),
            ))
            .await
            .unwrap();
        assert_ne!(&key, replacement.key());
        // A late reset from the old generation must not retire the new source.
        inbound(
            &mut session,
            Instant::now(),
            MoqtSessionEvent::RequestCancelled {
                request_id: RequestId(2),
            },
        )
        .await;
        let (response, actions) = session.request(subscribe(4, "a", "video")).await;
        assert!(
            matches!(response, Message::RequestError(e) if e.error_code == RequestErrorCode::DoesNotExist)
        );
        assert!(actions.is_empty());
        session.bindings.close().await;
        assert_eq!(
            &session.center.describe(&key.stream_id).await.unwrap().key(),
            replacement.key()
        );
        replacement.close().await.unwrap();
    }
}
