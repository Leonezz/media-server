use super::*;
use moq_formats::transport::messages::{
    RequestErrorMessage, RequestOkMessage, SubscribeTracksRequest,
};

fn tracks(id: u64, name: &str, parameters: Vec<MessageParameter>) -> Message {
    tracks_under(
        id,
        TrackNamespace::from_yams_stream("live", name),
        parameters,
    )
}

fn app_prefix() -> TrackNamespace {
    tuple(&[TrackNamespace::YAMS_PREFIX, "live"])
}

fn tracks_under(
    id: u64,
    namespace_prefix: TrackNamespace,
    parameters: Vec<MessageParameter>,
) -> Message {
    Message::SubscribeTracks(SubscribeTracksRequest {
        request_id: RequestId(id),
        namespace_prefix,
        parameters,
    })
}

fn live() -> Vec<MessageParameter> {
    let Message::Subscribe(request) = subscribe(0, "a", "video") else {
        unreachable!()
    };
    request.parameters
}

async fn source_with_video(session: &Session, name: &str) -> Publication {
    let publisher = publish_source(session, name).await;
    seed_video(&publisher).await;
    publisher
}

async fn seed_video(publisher: &Publication) {
    publisher.send(vp8(10, b"before")).await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        publisher
            .observe_tracks()
            .wait_for(|s| s.video_key.is_some()),
    )
    .await
    .unwrap()
    .unwrap();
}

fn offered_stream(id: RequestId) -> StreamId {
    StreamId::new(Side::Server, Dir::Bi, id.0 / 2)
}

// Exercise actual encoded PUBLISH and REQUEST_OK on server-initiated streams.
async fn offers(session: &mut Session, count: usize) -> Vec<PublishRequest> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut requests = Vec::new();
        while requests.len() < count {
            let actions = notifications(session, 1).await;
            requests.extend(open_offers(session, actions));
        }
        assert_eq!(requests.len(), count);
        requests
    })
    .await
    .expect("missing derived PUBLISH")
}

fn open_offers(session: &mut Session, actions: Vec<Action>) -> Vec<PublishRequest> {
    let mut requests = Vec::new();
    for action in actions {
        match action {
            Action::OpenBiRequestStream {
                request_id,
                initial_bytes,
            } => {
                let Message::Publish(offer) = Message::decode_exact(initial_bytes).unwrap() else {
                    panic!("expected PUBLISH")
                };
                assert_eq!(request_id, offer.request_id);
                session
                    .engine
                    .register_opened_bi_stream(request_id, offered_stream(request_id));
                requests.push(offer);
            }
            Action::ResetStream { .. }
            | Action::StopSending { .. }
            | Action::SetStreamPriority { .. } => {}
            other => panic!("unexpected offer action {other:?}"),
        }
    }
    requests
}

fn child(requests: &[PublishRequest], stream: &str, name: &str) -> RequestId {
    requests
        .iter()
        .find(|r| r.track == track(stream, name))
        .unwrap()
        .request_id
}

async fn update_prefix(session: &mut Session, id: u64, namespace: TrackNamespace) -> Vec<Action> {
    let (reply, actions) = session
        .exchange(
            Instant::now(),
            request_stream(RequestId(0)),
            change(id, vec![MessageParameter::TrackNamespacePrefix(namespace)]),
            false,
        )
        .await;
    assert!(matches!(reply, Message::RequestOk(_)), "{reply:?}");
    actions
}

fn parent(request: &PublishRequest) -> RequestId {
    request
        .parameters
        .iter()
        .find_map(|p| match p {
            MessageParameter::SubscribeTracksId(id) => Some(*id),
            _ => None,
        })
        .unwrap()
}

async fn respond(session: &mut Session, id: RequestId, accept: bool) -> Vec<Action> {
    let reply = if accept {
        Message::RequestOk(RequestOkMessage::default())
    } else {
        Message::RequestError(RequestErrorMessage {
            error_code: RequestErrorCode::Uninterested,
            retry_interval_ms: None,
            reason_phrase: String::new(),
            details: Vec::new(),
        })
    };
    session.engine.handle_bi_stream_data(
        offered_stream(id),
        &reply.encode_to_bytes().unwrap(),
        !accept,
    );
    let poll = session.engine.poll();
    let mut actions = poll.actions;
    for event in poll.events {
        session
            .bindings
            .handle_event(&mut session.engine, Instant::now(), event)
            .await;
    }
    actions.extend(session.engine.poll().actions);
    assert!(
        !session.engine.is_closed(),
        "child response closed the session: {actions:?}"
    );
    actions
}

async fn subscribe_interest(session: &mut Session, request: Message) {
    let (reply, actions) = session.request(request).await;
    assert!(matches!(reply, Message::RequestOk(_)), "{reply:?}");
    assert!(actions.is_empty(), "{actions:?}");
}

#[tokio::test(start_paused = true)]
async fn prefix_history_is_separate_from_the_current_snapshot_and_checked_before_ok() {
    let mut session = Session::new().await;
    let mut first = Vec::new();
    for i in 0..32 {
        first.push(source_with_video(&session, &format!("camera-{i}")).await);
    }
    let second = publish_in(&session, "archive", "a").await;
    seed_video(&second).await;
    let parent = RequestId(0);
    subscribe_interest(&mut session, tracks_under(parent.0, app_prefix(), vec![])).await;
    // Leave all publishers alive, but free every offered child. Both
    // PUBLISH and PUBLISH_SKIPPED count as seen for the current generation.
    let mut started = Vec::new();
    let mut skipped = 0;
    for action in notifications(&mut session, 2 * first.len()).await {
        if let Action::WriteStream {
            stream_id,
            bytes,
            fin: false,
        } = action
        {
            assert_eq!(stream_id, request_stream(parent));
            assert!(matches!(
                Message::decode_exact(bytes),
                Ok(Message::PublishSkipped(_))
            ));
            skipped += 1;
        } else {
            started.push(action);
        }
    }
    let sent = open_offers(&mut session, started);
    assert!(skipped > 0 && !sent.is_empty());
    assert_eq!(sent.len() + skipped, 2 * first.len());
    for child in sent {
        respond(&mut session, child.request_id, false).await;
    }

    let archive = TrackNamespace::from_yams_stream("archive", "a");
    let actions = update_prefix(&mut session, 2, archive.clone()).await;
    assert!(
        actions.is_empty(),
        "unexpected terminal response: {actions:?}"
    );
    assert!(session.engine.peer_request_active(parent));
    for child in offers(&mut session, 2).await {
        assert_eq!(child.track.namespace, archive);
        respond(&mut session, child.request_id, false).await;
    }
    for (id, prefix) in [(4, app_prefix()), (6, archive)] {
        assert!(update_prefix(&mut session, id, prefix).await.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), notifications(&mut session, 1))
                .await
                .is_err(),
            "moving back must not repeat an offer or skip"
        );
    }

    // The first prefix is no longer observed. Closing one of its sources
    // must reclaim history even without a membership notification.
    first.pop().unwrap().close().await.unwrap();
    let third = publish_in(&session, "third", "a").await;
    seed_video(&third).await;
    assert!(
        update_prefix(&mut session, 8, tuple(&["yams", "third"]))
            .await
            .is_empty()
    );
    for child in offers(&mut session, 2).await {
        respond(&mut session, child.request_id, false).await;
    }
    // This move would retain 31 + 1 + 1 off-prefix generations. Reject
    // the update atomically instead of writing REQUEST_OK followed by FIN.
    let (reply, actions) = session
        .exchange(
            Instant::now(),
            request_stream(parent),
            change_prefix(10, &["yams", "empty"]),
            false,
        )
        .await;
    assert!(
        matches!(reply, Message::RequestError(e) if e.error_code == RequestErrorCode::ExcessiveLoad)
    );
    assert!(actions.is_empty());
    assert!(!session.engine.peer_request_active(parent) && !session.engine.is_closed());
    session.bindings.close().await;
    for source in first.into_iter().chain([second, third]) {
        source.close().await.unwrap();
    }
}

#[tokio::test]
async fn prefix_updates_preserve_only_intersecting_preparations_and_pending_offers() {
    let mut session = Session::new().await;
    let a = source_with_video(&session, "a").await;
    let b = source_with_video(&session, "b").await;
    subscribe_interest(&mut session, tracks_under(0, app_prefix(), vec![])).await;

    // Both registrations have finished, but neither completion has committed.
    // Going away and back must preserve B and replace only A's task.
    let mut ready = Vec::new();
    for _ in 0..2 {
        ready.push(
            tokio::time::timeout(Duration::from_secs(2), session.bindings.drivers().2.next())
                .await
                .unwrap(),
        );
    }
    let exact_b = TrackNamespace::from_yams_stream("live", "b");
    assert!(
        update_prefix(&mut session, 2, exact_b.clone())
            .await
            .is_empty()
    );
    assert!(
        update_prefix(&mut session, 4, app_prefix())
            .await
            .is_empty()
    );
    for change in ready {
        session.bindings.on_discovery(&mut session.engine, change);
    }
    let actions = session.engine.poll().actions;
    let kept = open_offers(&mut session, actions);
    assert_eq!(kept.len(), 2);
    let b_video = child(&kept, "b", "video");
    let b_catalog = child(&kept, "b", FullTrackName::CATALOG_TRACK_NAME);
    let added = offers(&mut session, 2).await;
    let a_video = child(&added, "a", "video");
    let a_catalog = child(&added, "a", FullTrackName::CATALOG_TRACK_NAME);
    assert!(kept.iter().chain(&added).all(|r| parent(r) == RequestId(0)));

    respond(&mut session, a_video, true).await;
    let withdrawn = update_prefix(&mut session, 6, exact_b).await;
    assert_eq!(withdrawn.len(), 2);
    assert!(withdrawn.iter().all(|a| matches!(a,
        Action::ResetStream { stream_id, .. } | Action::StopSending { stream_id, .. }
        if *stream_id == offered_stream(a_catalog))));
    assert!(respond(&mut session, a_catalog, true).await.is_empty());
    respond(&mut session, b_video, true).await;
    assert_eq!(session.bindings.derived_readers().count(), 2);

    // A's already sent names stay suppressed on re-entry. A later audio
    // announcement is a new name and must not cause B to be re-offered.
    assert!(
        update_prefix(&mut session, 8, app_prefix())
            .await
            .is_empty()
    );
    a.send(audio::audio(codec_common::audio::AudioCodecCommon::OPUS))
        .await
        .unwrap();
    let audio = offers(&mut session, 1).await.pop().unwrap();
    assert_eq!(audio.track, track("a", "audio"));
    cancel(&mut session, 0).await;
    let cancelled = session.engine.poll().actions;
    for id in [b_catalog, audio.request_id] {
        assert!(
            cancelled
                .iter()
                .any(|a| matches!(a, Action::ResetStream { stream_id, .. }
            if *stream_id == offered_stream(id)))
        );
        assert!(respond(&mut session, id, true).await.is_empty());
    }
    assert_eq!(session.bindings.derived_readers().count(), 2);
    session.bindings.close().await;
    a.close().await.unwrap();
    b.close().await.unwrap();
}

#[tokio::test]
async fn prefix_withdraws_one_generation_and_ignores_its_queued_ok_after_republish() {
    let mut session = Session::new().await;
    let first = source_with_video(&session, "a").await;
    let other = publish_in(&session, "archive", "a").await;
    seed_video(&other).await;
    subscribe_interest(&mut session, tracks_under(0, tuple(&[]), vec![])).await;
    let requests = offers(&mut session, 4).await;
    let stale = child(&requests, "a", "video");
    let catalog = child(&requests, "a", FullTrackName::CATALOG_TRACK_NAME);
    let sibling = requests
        .iter()
        .find(|r| r.track == FullTrackName::new(tuple(&["yams", "archive", "a"]), "video"))
        .unwrap()
        .request_id;
    session.engine.handle_bi_stream_data(
        offered_stream(stale),
        &Message::RequestOk(RequestOkMessage::default())
            .encode_to_bytes()
            .unwrap(),
        false,
    );
    let mut late = session.engine.poll().events;
    assert!(
        matches!(late.as_slice(), [MoqtSessionEvent::PublishAccepted { request_id, .. }] if *request_id == stale)
    );
    first.close().await.unwrap();
    let replacement = source_with_video(&session, "a").await;
    let withdrawn = notifications(&mut session, 4).await;
    assert_eq!(withdrawn.len(), 4);
    for id in [stale, catalog] {
        assert!(
            withdrawn
                .iter()
                .any(|a| matches!(a, Action::ResetStream {stream_id, ..}
            if *stream_id == offered_stream(id)))
        );
    }
    let fresh = offers(&mut session, 2).await;
    let current = child(&fresh, "a", "video");
    assert_ne!(current, stale);
    // An old reply or in-flight subgroup must not target the replacement,
    // even though its full track name is identical.
    assert!(fresh.iter().all(|r| {
        requests
            .iter()
            .all(|old| old.request_id != r.request_id && old.track_alias != r.track_alias)
    }));
    session
        .bindings
        .handle_event(&mut session.engine, Instant::now(), late.pop().unwrap())
        .await;
    assert!(session.engine.poll().actions.is_empty());
    assert_eq!(session.bindings.derived_readers().count(), 0);
    respond(&mut session, current, true).await;
    respond(&mut session, sibling, true).await;
    for publication in [&other, &replacement] {
        assert_eq!(
            session
                .bindings
                .derived_readers()
                .filter(|r| r.timeline.publication() == publication.key())
                .count(),
            1
        );
    }
    session.bindings.close().await;
    replacement.close().await.unwrap();
    other.close().await.unwrap();
}

#[tokio::test]
async fn pause_update_at_listener_limit_applies_to_future_offers() {
    let mut session = limited_listeners(AdmissionService::local_development(), 1).await;
    subscribe_interest(&mut session, tracks(0, "a", vec![])).await;
    assert!(listener_held(&session, "a"));
    let (ok, actions) = session
        .exchange(
            Instant::now(),
            request_stream(RequestId(0)),
            change(2, vec![MessageParameter::Paused(true)]),
            false,
        )
        .await;
    assert!(matches!(ok, Message::RequestOk(_)) && actions.is_empty());
    let source = source_with_video(&session, "a").await;
    let requests = offers(&mut session, 2).await;
    assert!(requests.iter().all(|request| request.paused()));
    assert!(listener_held(&session, "a"));
    cancel(&mut session, 0).await;
    assert!(!listener_held(&session, "a"));
    session.bindings.close().await;
    source.close().await.unwrap();
}

#[tokio::test]
async fn deferred_video_offer_freezes_fill_and_survives_parent_cancellation() {
    let mut session = Session::new().await;
    subscribe_interest(&mut session, tracks(0, "a", live())).await;
    let source = source_with_video(&session, "a").await;
    let requests = offers(&mut session, 2).await;
    for request in &requests {
        assert_eq!(parent(request), RequestId(0));
        assert_eq!(request.filter(), LocationFilter::NextObject);
        assert!(request.fill_parameters().is_some());
    }
    let video = requests
        .iter()
        .find(|r| r.track == track("a", "video"))
        .unwrap();
    let catalog = requests
        .iter()
        .find(|r| r.track == track("a", FullTrackName::CATALOG_TRACK_NAME))
        .unwrap();
    assert_ne!(video.track_alias, catalog.track_alias);
    assert_eq!(
        video.track_properties,
        MoqStandardTrackKind::Video.track_properties(true)
    );
    let largest = video.largest_object().unwrap();
    assert!(session.bindings.derived_readers().next().is_none());
    source.send(vp8(20, b"after")).await.unwrap();
    let accepted = respond(&mut session, video.request_id, true).await;
    assert_eq!(
        fetched(&accepted, video.request_id),
        [(largest, vp8_sample(b"before"))]
    );
    assert!(!accepted.iter().any(|a| matches!(
        a,
        Action::OpenUniDataStream {
            context: OutboundUniContext::Subgroup { .. },
            ..
        }
    )));
    cancel(&mut session, 0).await;
    let withdrawn = session.engine.poll().actions;
    assert!(withdrawn.iter().any(|a| matches!(a, Action::ResetStream {stream_id, ..} if *stream_id == offered_stream(catalog.request_id))));
    assert!(session.bindings.egress().is_none());
    assert_eq!(session.bindings.derived_readers().count(), 1);
    let (next, record) = timeline::live_object(&notifications(&mut session, 1).await);
    assert!(next > largest);
    assert_eq!(record.payload, vp8_sample(b"after"));
    let (reply, _) = session
        .exchange(
            Instant::now(),
            offered_stream(video.request_id),
            change(2, vec![MessageParameter::Paused(true)]),
            false,
        )
        .await;
    assert!(matches!(reply, Message::RequestOk(_)));
    let reader = session.bindings.derived_readers().next().unwrap();
    assert!(reader.settings(video.request_id).unwrap().1.paused);
    let (reply, _) = session
        .exchange(
            Instant::now(),
            offered_stream(video.request_id),
            change(
                4,
                vec![MessageParameter::LocationFilter(LocationFilter::None)],
            ),
            false,
        )
        .await;
    assert!(
        matches!(reply, Message::RequestError(err) if err.error_code==RequestErrorCode::Unauthorized)
    );
    assert_eq!(session.bindings.derived_readers().count(), 0);
    session.bindings.close().await;
    source.close().await.unwrap();
}

#[tokio::test]
async fn overlapping_interests_each_offer_once_and_do_not_reuse_a_prior_generation() {
    let mut session = Session::new().await;
    let first = source_with_video(&session, "a").await;
    let mut old_aliases = Vec::new();
    let mut old_largest = None;
    let mut pending = Vec::new();
    for id in [0, 2] {
        subscribe_interest(&mut session, tracks(id, "a", vec![])).await;
        for request in offers(&mut session, 2).await {
            assert_eq!(parent(&request), RequestId(id));
            assert!(!old_aliases.contains(&request.track_alias));
            old_aliases.push(request.track_alias);
            if request.track == track("a", "video") {
                old_largest = request.largest_object();
            }
            pending.push(request.request_id);
        }
    }
    for id in pending {
        respond(&mut session, id, false).await;
    }
    for (id, name) in [(4, "b"), (6, "a")] {
        let (reply, actions) = session
            .exchange(
                Instant::now(),
                request_stream(RequestId(0)),
                change(id, vec![prefix(name)]),
                false,
            )
            .await;
        assert!(matches!(reply, Message::RequestOk(_)) && actions.is_empty());
    }
    cancel(&mut session, 2).await;
    first.close().await.unwrap();
    let again = source_with_video(&session, "a").await;
    let requests = offers(&mut session, 2).await;
    for request in &requests {
        assert_eq!(parent(request), RequestId(0));
        if request.track == track("a", "video") {
            assert!(request.largest_object().unwrap() > old_largest.unwrap());
        }
    }
    assert_eq!(
        session
            .center
            .describe(&again.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        1
    );
    session.bindings.close().await;
    assert_eq!(
        session
            .center
            .describe(&again.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    again.close().await.unwrap();
}

#[tokio::test]
async fn cancelled_registration_cannot_publish_its_late_result() {
    let mut session = Session::new().await;
    let source = source_with_video(&session, "a").await;
    subscribe_interest(&mut session, tracks(0, "a", vec![])).await;
    let late = tokio::time::timeout(Duration::from_secs(2), session.bindings.drivers().2.next())
        .await
        .unwrap();
    cancel(&mut session, 0).await;
    session.bindings.on_discovery(&mut session.engine, late);
    assert!(session.engine.poll().actions.is_empty());
    assert_eq!(session.bindings.derived_readers().count(), 0);
    session.bindings.close().await;
    assert_eq!(
        session
            .center
            .describe(&source.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    source.close().await.unwrap();
}

#[tokio::test]
async fn same_session_publisher_is_excluded_even_before_binding_commit() {
    let mut session = Session::new().await;
    let mut request = CenterPublish::new(
        PublishProtocol::MoQ,
        StreamIdentifier::new("live".into(), "a".into()).unwrap(),
    );
    request.endpoint.session_id = Some(session.bindings.session_id.clone());
    let source = session.center.publish(request).await.unwrap();
    source.send(vp8(10, b"self")).await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        source.observe_tracks().wait_for(|s| s.video_key.is_some()),
    )
    .await
    .unwrap()
    .unwrap();
    subscribe_interest(&mut session, tracks(0, "a", vec![])).await;
    assert_eq!(
        session
            .center
            .describe(&source.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    source.close().await.unwrap();
    let external = source_with_video(&session, "a").await;
    let requests = offers(&mut session, 2).await;
    for request in requests {
        let accepted = respond(&mut session, request.request_id, true).await;
        assert!(
            accepted
                .iter()
                .all(|a| !matches!(a, Action::OpenUniDataStream { .. }))
        );
    }
    assert_eq!(session.bindings.derived_readers().count(), 2);
    session.bindings.close().await;
    external.close().await.unwrap();
}

#[tokio::test]
async fn prefix_adds_new_tracks_to_the_same_registration_without_reflection_or_acquisition() {
    let (demand, mut session) =
        demand::Source::session(AdmissionService::local_development()).await;
    let mut request = CenterPublish::new(
        PublishProtocol::MoQ,
        StreamIdentifier::new("live".into(), "self".into()).unwrap(),
    );
    request.endpoint.session_id = Some(session.bindings.session_id.clone());
    let own = session.center.publish(request).await.unwrap();
    let publisher = demand.publish(&session).await;
    seed_video(&own).await;
    seed_video(&publisher).await;
    subscribe_interest(&mut session, tracks_under(0, app_prefix(), vec![])).await;
    let ready = tokio::time::timeout(Duration::from_secs(2), session.bindings.drivers().2.next())
        .await
        .unwrap();
    publisher
        .send(audio::audio(codec_common::audio::AudioCodecCommon::OPUS))
        .await
        .unwrap();
    let changed = tokio::time::timeout(Duration::from_secs(2), session.bindings.drivers().2.next())
        .await
        .unwrap();
    session.bindings.on_discovery(&mut session.engine, changed);
    assert!(session.engine.poll().actions.is_empty());
    session.bindings.on_discovery(&mut session.engine, ready);
    let actions = session.engine.poll().actions;
    let requests = open_offers(&mut session, actions);
    assert_eq!(requests.len(), 3);
    assert_eq!(
        session
            .center
            .describe(&own.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    demand.check(0, 0, false);
    for name in ["audio", "video", FullTrackName::CATALOG_TRACK_NAME] {
        respond(&mut session, child(&requests, "a", name), true).await;
        demand.check(0, 1, true);
    }
    session.bindings.close().await;
    demand.check(0, 1, false);
    publisher.close().await.unwrap();
    own.close().await.unwrap();
}

#[derive(Debug, Default)]
struct PrefixVideo {
    revoke_a: AtomicBool,
    a_lifetime: Option<Duration>,
}

impl AccessPolicy for PrefixVideo {
    fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
        use server_utils::auth::MoqLocationFilter;
        let target = input.meta.moq.as_ref().unwrap();
        let mut approval = Approval::default();
        let allowed = match input.action {
            AuthAction::MoqDiscovery(prefix) => {
                assert_eq!(prefix.namespace(), target.namespace);
                target.namespace == ["yams", "live"]
                    && target.operation == MoqOperation::SubscribeTracks
            }
            AuthAction::Play(play) => {
                let name = play.stream.stream_name();
                assert_eq!(target.namespace, ["yams", "live", name]);
                match &target.operation {
                    MoqOperation::SubscribeTracks => {
                        if name == "a" {
                            approval.expires_at =
                                self.a_lifetime.map(|d| tokio::time::Instant::now() + d);
                        }
                        name != "hidden" && !(name == "a" && self.revoke_a.load(Ordering::SeqCst))
                    }
                    MoqOperation::Subscribe {
                        track,
                        filter: MoqLocationFilter::NextObject,
                    } => {
                        assert_ne!(name, "hidden");
                        name != "no-track" && track == "video"
                    }
                    MoqOperation::Fill {
                        track,
                        filter: MoqLocationFilter::RelativeStart { groups: 1 },
                    } => {
                        assert_eq!(track, "video");
                        assert_ne!(name, "no-track");
                        name != "no-fill"
                    }
                    _ => false,
                }
            }
            _ => false,
        };
        Ok(if allowed {
            Decision::Allow(approval)
        } else {
            Decision::Deny
        })
    }
}

#[tokio::test(start_paused = true)]
async fn prefix_expiry_withdraws_only_one_candidate_and_never_extends_on_update() {
    let policy = PrefixVideo {
        a_lifetime: Some(Duration::from_secs(3)),
        ..Default::default()
    };
    let mut session = Session::with_auth(
        AdmissionService::new(Arc::new(admission::RequireNativeToken), Arc::new(policy)),
        vec![],
    )
    .await;
    let a = source_with_video(&session, "a").await;
    let b = source_with_video(&session, "b").await;
    subscribe_interest(&mut session, private_prefix()).await;
    let requests = offers(&mut session, 2).await;
    let expired = child(&requests, "a", "video");
    let kept = child(&requests, "b", "video");
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(
        update_prefix(&mut session, 2, app_prefix())
            .await
            .is_empty()
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    let changes = notifications(&mut session, 2).await;
    assert_eq!(changes.len(), 2);
    assert!(changes.iter().all(|a| matches!(a,
        Action::ResetStream { stream_id, .. } | Action::StopSending { stream_id, .. }
        if *stream_id == offered_stream(expired))));
    assert!(respond(&mut session, expired, true).await.is_empty());
    let actions = respond(&mut session, kept, true).await;
    assert_eq!(fetched(&actions, kept).len(), 1);
    let sibling = source_with_video(&session, "c").await;
    let fresh = offers(&mut session, 1).await.pop().unwrap();
    assert_eq!(fresh.track, track("c", "video"));
    assert!(session.engine.peer_request_active(RequestId(0)));
    assert_eq!(
        session
            .center
            .describe(&a.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    session.bindings.close().await;
    a.close().await.unwrap();
    b.close().await.unwrap();
    sibling.close().await.unwrap();
}

fn private_prefix() -> Message {
    let mut params = live();
    params.push(token(b"\xffPRIVATE"));
    tracks_under(0, app_prefix(), params)
}

#[tokio::test]
async fn prefix_rechecks_the_exact_candidate_before_ok_without_revoking_siblings() {
    let policy = Arc::new(PrefixVideo::default());
    let mut session = Session::with_auth(
        AdmissionService::new(Arc::new(admission::RequireNativeToken), policy.clone()),
        vec![],
    )
    .await;
    let a = source_with_video(&session, "a").await;
    let b = source_with_video(&session, "b").await;
    subscribe_interest(&mut session, private_prefix()).await;
    let requests = offers(&mut session, 2).await;
    let denied = child(&requests, "a", "video");
    let allowed = child(&requests, "b", "video");
    policy.revoke_a.store(true, Ordering::SeqCst);
    let actions = respond(&mut session, denied, true).await;
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::OpenUniDataStream { fin: true, .. }))
    );
    assert_eq!(session.bindings.derived_readers().count(), 0);
    let actions = respond(&mut session, allowed, true).await;
    assert_eq!(fetched(&actions, allowed).len(), 1);
    assert!(session.engine.peer_request_active(RequestId(0)));
    assert_eq!(
        session
            .bindings
            .derived_readers()
            .next()
            .unwrap()
            .timeline
            .publication(),
        b.key()
    );
    session.bindings.close().await;
    a.close().await.unwrap();
    b.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn prefix_skips_only_authorized_tracks_and_encodes_the_relative_namespace() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    tokio::spawn(async move { center.run().await.unwrap() });
    let timelines = Timelines::new(NonZeroUsize::MIN);
    let mut session = Session::on_center(
        handle,
        timelines.clone(),
        AdmissionService::new(
            Arc::new(admission::RequireNativeToken),
            Arc::new(PrefixVideo::default()),
        ),
        vec![],
        Default::default(),
    )
    .await;
    let first = source_with_video(&session, "a").await;
    subscribe_interest(&mut session, private_prefix()).await;
    let retained = offers(&mut session, 1).await.pop().unwrap();
    assert_eq!(retained.track, track("a", "video"));
    let mut other = Vec::new();
    for name in ["hidden", "no-track", "no-fill", "b"] {
        other.push(source_with_video(&session, name).await);
    }
    let actions = notifications(&mut session, 1).await;
    let [
        Action::WriteStream {
            stream_id,
            bytes,
            fin: false,
        },
    ] = actions.as_slice()
    else {
        panic!("unexpected skip {actions:?}");
    };
    assert_eq!(*stream_id, request_stream(RequestId(0)));
    let Message::PublishSkipped(skipped) = Message::decode_exact(bytes.clone()).unwrap() else {
        panic!("expected PUBLISH_SKIPPED");
    };
    assert_eq!(
        skipped.track_suffix,
        FullTrackName::new(tuple(&["b"]), "video")
    );
    for source in &other {
        assert_eq!(
            session
                .center
                .describe(&source.key().stream_id)
                .await
                .unwrap()
                .subscriber_count,
            0
        );
    }
    respond(&mut session, retained.request_id, false).await;
    // Free capacity and change away and back. Only a new generation can
    // replace the old skip, even if the subscriber changes the prefix.
    assert!(
        update_prefix(
            &mut session,
            2,
            TrackNamespace::from_yams_stream("live", "a")
        )
        .await
        .is_empty()
    );
    assert!(
        update_prefix(&mut session, 4, app_prefix())
            .await
            .is_empty()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), notifications(&mut session, 1))
            .await
            .is_err(),
        "an already skipped track was offered again after capacity returned"
    );
    first.close().await.unwrap();
    let old = other.pop().unwrap();
    old.close().await.unwrap();
    let replacement = source_with_video(&session, "b").await;
    let fresh = offers(&mut session, 1).await.pop().unwrap();
    assert_eq!(fresh.track, track("b", "video"));
    session.bindings.close().await;
    for source in other {
        source.close().await.unwrap();
    }
    replacement.close().await.unwrap();
    timelines.shutdown().await;
}

#[derive(Debug)]
struct VideoOnly {
    allow_fill: AtomicBool,
    deadline: Option<tokio::time::Instant>,
}

impl AccessPolicy for VideoOnly {
    fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
        use server_utils::auth::MoqLocationFilter;
        assert!(matches!(input.action, AuthAction::Play(_)));
        let target = input.meta.moq.as_ref().unwrap();
        if target.namespace != ["yams", "live", "a"] {
            return Ok(Decision::Deny);
        }
        match &target.operation {
            MoqOperation::SubscribeTracks => Ok(Decision::Allow(Approval::default())),
            MoqOperation::Subscribe {
                track,
                filter: MoqLocationFilter::NextObject,
            } if track == "video" => Ok(Decision::Allow(Approval {
                expires_at: self.deadline,
                ..Default::default()
            })),
            MoqOperation::Fill {
                track,
                filter: MoqLocationFilter::RelativeStart { groups: 1 },
            } if track == "video" && self.allow_fill.load(Ordering::SeqCst) => {
                Ok(Decision::Allow(Approval::default()))
            }
            _ => Ok(Decision::Deny),
        }
    }
}

async fn restricted(deadline: Option<tokio::time::Instant>) -> (Session, Arc<VideoOnly>) {
    let policy = Arc::new(VideoOnly {
        allow_fill: AtomicBool::new(true),
        deadline,
    });
    let session = Session::with_auth(
        AdmissionService::new(Arc::new(admission::RequireNativeToken), policy.clone()),
        vec![],
    )
    .await;
    (session, policy)
}

fn private_interest(id: u64, paused: bool) -> Message {
    let mut parameters = live();
    parameters.push(token(b"\xffPRIVATE"));
    parameters.push(MessageParameter::Paused(paused));
    parameters.push(MessageParameter::IncludeProperties(false));
    tracks(id, "a", parameters)
}

#[tokio::test]
async fn parent_track_and_fill_grants_are_independent_and_never_forward_tokens() {
    let (mut session, policy) = restricted(None).await;
    let source = source_with_video(&session, "a").await;
    admission::rejected(
        &mut session,
        tracks(0, "a", live()),
        RequestErrorCode::Unauthorized,
    )
    .await;
    policy.allow_fill.store(false, Ordering::SeqCst);
    subscribe_interest(&mut session, private_interest(2, false)).await;
    assert_eq!(
        session
            .center
            .describe(&source.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    policy.allow_fill.store(true, Ordering::SeqCst);
    subscribe_interest(&mut session, private_interest(4, false)).await;
    let mut requests = offers(&mut session, 1).await;
    let video = requests.pop().unwrap();
    assert_eq!(parent(&video), RequestId(4));
    assert_eq!(video.track, track("a", "video"));
    assert!(video.track_properties.is_empty());
    assert!(!video.parameters.iter().any(|p| matches!(
        p,
        MessageParameter::AuthorizationToken(_) | MessageParameter::IncludeProperties(_)
    )));
    let actions = respond(&mut session, video.request_id, true).await;
    assert_eq!(fetched(&actions, video.request_id).len(), 1);

    // Rejecting a new unauthorized prefix cannot revoke an existing child.
    let (reply, _) = session
        .exchange(
            Instant::now(),
            request_stream(RequestId(4)),
            change(6, vec![prefix("b")]),
            false,
        )
        .await;
    assert!(
        matches!(reply, Message::RequestError(err) if err.error_code == RequestErrorCode::Unauthorized)
    );
    assert_eq!(session.bindings.derived_readers().count(), 1);
    assert!(!session.engine.peer_request_active(RequestId(4)));
    session.bindings.close().await;
    source.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn child_expiry_ends_one_offer_without_ending_the_discovery() {
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    let (mut session, _) = restricted(Some(end)).await;
    let source = source_with_video(&session, "a").await;
    subscribe_interest(&mut session, private_interest(0, true)).await;
    let request = offers(&mut session, 1).await.pop().unwrap();
    assert!(request.paused());
    respond(&mut session, request.request_id, true).await;
    assert_eq!(session.bindings.derived_readers().count(), 1);
    tokio::time::advance(Duration::from_secs(10)).await;
    let actions = notifications(&mut session, 1).await;
    assert!(actions.iter().any(|a| matches!(a, Action::WriteStream {stream_id,bytes,fin:true}
        if *stream_id == offered_stream(request.request_id)
        && matches!(Message::decode_exact(bytes.clone()), Ok(Message::PublishDone(done)) if done.status_code==PublishDoneCode::ExpiredAuthToken))));
    assert!(session.engine.peer_request_active(RequestId(0)));
    assert_eq!(session.bindings.derived_readers().count(), 0);
    session.bindings.close().await;
    source.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn registration_outlives_a_short_catalog_grant_without_skipping_video() {
    use server_utils::playback::{
        Playback, Registration, SourceLease, SourceProvider, SourceReply,
    };
    use stream_center::errors::StreamCenterResult;
    use stream_types::{PublicationKey, TrackSelection};
    use tokio::sync::Semaphore;

    struct SlowRegistration(Semaphore);
    impl SourceProvider for SlowRegistration {
        fn registration(&self, _: &StreamIdentifier) -> Option<Registration<'_>> {
            Some(Box::pin(async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok(self.0.acquire().await.unwrap())
            }))
        }

        fn retain(&self, _: &PublicationKey) -> StreamCenterResult<Option<SourceLease>> {
            Ok(None)
        }

        fn acquire<'a>(&'a self, _: &'a StreamIdentifier, _: TrackSelection) -> SourceReply<'a> {
            panic!("discovery cannot acquire a source")
        }
    }

    #[derive(Debug)]
    struct ShortCatalog;
    impl AccessPolicy for ShortCatalog {
        fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
            let expires_at = match &input.meta.moq.as_ref().unwrap().operation {
                MoqOperation::SubscribeTracks => None,
                MoqOperation::Subscribe { track, .. } => {
                    let validity = if track == FullTrackName::CATALOG_TRACK_NAME {
                        Duration::from_millis(10)
                    } else {
                        Duration::from_secs(60)
                    };
                    Some(tokio::time::Instant::now() + validity)
                }
                _ => return Ok(Decision::Deny),
            };
            Ok(Decision::Allow(Approval {
                expires_at,
                ..Default::default()
            }))
        }
    }
    let mut session = Session::with_playback(
        AdmissionService::new(
            Arc::new(admission::RequireNativeToken),
            Arc::new(ShortCatalog),
        ),
        vec![],
        Playback::new(SlowRegistration(Semaphore::new(1))),
    )
    .await;
    let source = source_with_video(&session, "a").await;
    subscribe_interest(&mut session, tracks(0, "a", vec![token(b"\xffPRIVATE")])).await;
    // The catalog's 10 ms grant expires halfway through registration.
    let video = offers(&mut session, 1).await.pop().unwrap();
    assert_eq!(video.track, track("a", "video"));
    respond(&mut session, video.request_id, true).await;
    assert_eq!(session.bindings.derived_readers().count(), 1);
    assert!(session.engine.peer_request_active(RequestId(0)));
    session.bindings.close().await;
    source.close().await.unwrap();
}

#[tokio::test]
async fn registration_capacity_skips_authorized_tracks_once_for_that_generation() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    tokio::spawn(async move { center.run().await.unwrap() });
    let timelines = Timelines::new(NonZeroUsize::new(1).unwrap());
    let mut blocker = Session::on_center(
        handle.clone(),
        timelines.clone(),
        AdmissionService::local_development(),
        vec![],
        Default::default(),
    )
    .await;
    let other = source_with_video(&blocker, "b").await;
    let (reply, _) = blocker.request(subscribe(0, "b", "video")).await;
    assert!(matches!(reply, Message::SubscribeOk(_)));

    let policy = Arc::new(VideoOnly {
        allow_fill: AtomicBool::new(true),
        deadline: None,
    });
    let mut session = Session::on_center(
        handle,
        timelines.clone(),
        AdmissionService::new(Arc::new(admission::RequireNativeToken), policy),
        vec![],
        Default::default(),
    )
    .await;
    let first = source_with_video(&session, "a").await;
    subscribe_interest(&mut session, private_interest(0, false)).await;
    let skipped = notifications(&mut session, 1).await;
    let [
        Action::WriteStream {
            stream_id,
            bytes,
            fin: false,
        },
    ] = skipped.as_slice()
    else {
        panic!("unexpected {skipped:?}")
    };
    assert_eq!(*stream_id, request_stream(RequestId(0)));
    let Message::PublishSkipped(message) = Message::decode_exact(bytes.clone()).unwrap() else {
        panic!("expected PUBLISH_SKIPPED")
    };
    assert_eq!(message.track_suffix.name, "video");
    assert!(message.track_suffix.namespace.0.is_empty());
    blocker.bindings.close().await;
    other.close().await.unwrap();
    let (reply, actions) = session
        .exchange(
            Instant::now(),
            request_stream(RequestId(0)),
            change(2, vec![prefix("a")]),
            false,
        )
        .await;
    assert!(matches!(reply, Message::RequestOk(_)) && actions.is_empty());
    assert_eq!(
        session
            .center
            .describe(&first.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    first.close().await.unwrap();
    let second = source_with_video(&session, "a").await;
    let retried = offers(&mut session, 1).await.pop().unwrap();
    assert_eq!(retried.track, track("a", "video"));
    session.bindings.close().await;
    second.close().await.unwrap();
    timelines.shutdown().await;
}

#[tokio::test]
async fn each_video_alias_has_its_own_group_window_with_a_session_wide_child_limit() {
    use crate::session::MAX_DERIVED_SUBSCRIPTIONS;
    use std::collections::HashSet;
    let mut session = Session::new().await;
    let source = source_with_video(&session, "a").await;
    let mut video = HashSet::new();
    let mut catalogs = HashSet::new();
    let mut last_pair = Vec::new();
    let limit = MAX_DERIVED_SUBSCRIPTIONS as u64;
    for id in (0..limit).step_by(2) {
        subscribe_interest(&mut session, tracks(id, "a", vec![])).await;
        last_pair.clear();
        for request in offers(&mut session, 2).await {
            if request.track == track("a", "video") {
                assert!(video.insert(request.track_alias));
            } else {
                assert_eq!(request.track, track("a", FullTrackName::CATALOG_TRACK_NAME));
                assert!(catalogs.insert(request.track_alias));
            }
            respond(&mut session, request.request_id, true).await;
            last_pair.push(request.request_id);
        }
    }
    assert!(video.len() > MoqtEngineConfig::default().max_pending_video_groups.get());
    assert_eq!(
        session.bindings.derived_readers().count(),
        MAX_DERIVED_SUBSCRIPTIONS
    );
    assert_eq!(
        session
            .center
            .describe(&source.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        1
    );
    let (reply, actions) = session.request(tracks(limit, "a", vec![])).await;
    assert!(matches!(reply, Message::RequestOk(_)));
    assert_eq!(actions.len(), 2);
    assert!(actions.iter().all(|a| matches!(a, Action::WriteStream{stream_id, bytes, fin:false}
        if *stream_id == request_stream(RequestId(limit)) && matches!(Message::decode_exact(bytes.clone()), Ok(Message::PublishSkipped(_))))));
    assert_eq!(
        session.bindings.derived_readers().count(),
        MAX_DERIVED_SUBSCRIPTIONS
    );

    // Trigger one deterministic catalog update, independent of when the
    // packager has enough samples to estimate a frame rate on its own.
    let mut frame = MediaFrame::Metadata {
        timestamp_nano: 15_000_000,
        metadata: Default::default(),
    };
    let MediaFrame::Metadata { metadata, .. } = &mut frame else {
        unreachable!()
    };
    metadata.frame_rate = Some(30.0);
    source.send(frame).await.unwrap();
    source.send(vp8(20, b"all readers")).await.unwrap();
    let actions = notifications(&mut session, video.len() + catalogs.len()).await;
    for action in actions {
        match action {
            Action::OpenUniDataStream {
                context:
                    OutboundUniContext::Subgroup {
                        key,
                        source:
                            moq_proto::moqt_engine::SubgroupSource::Media(MoqStandardTrackKind::Video),
                        ..
                    },
                ..
            } => assert!(video.remove(&key.track_alias)),
            Action::OpenUniDataStream {
                context:
                    OutboundUniContext::Subgroup {
                        key,
                        source:
                            moq_proto::moqt_engine::SubgroupSource::Media(MoqStandardTrackKind::Catalog),
                        ..
                    },
                fin: true,
                ..
            } => assert!(catalogs.remove(&key.track_alias)),
            _ => panic!("one alias evicted another: {action:?}"),
        }
    }
    assert!(video.is_empty() && catalogs.is_empty());
    assert_eq!(session.engine.groups_reset_dropped(), 0);
    for id in last_pair {
        session
            .engine
            .handle_stream_reset(offered_stream(id), StreamResetErrorCode::Cancelled);
        let poll = session.engine.poll();
        assert!(poll.events.iter().any(
            |e| matches!(e, MoqtSessionEvent::RequestCancelled {request_id} if *request_id==id)
        ));
        for event in poll.events {
            session
                .bindings
                .handle_event(&mut session.engine, Instant::now(), event)
                .await;
        }
    }
    assert_eq!(
        session.bindings.derived_readers().count(),
        MAX_DERIVED_SUBSCRIPTIONS - 2
    );
    subscribe_interest(&mut session, tracks(limit + 2, "a", vec![])).await;
    assert_eq!(offers(&mut session, 2).await.len(), 2);
    session.bindings.close().await;
    source.close().await.unwrap();
}

#[tokio::test]
async fn paused_parent_update_does_not_bypass_pending_child_fill_reauthorization() {
    let (mut session, policy) = restricted(None).await;
    let source = source_with_video(&session, "a").await;
    subscribe_interest(&mut session, private_interest(0, false)).await;
    let request = offers(&mut session, 1).await.pop().unwrap();
    policy.allow_fill.store(false, Ordering::SeqCst);
    let (reply, actions) = session
        .exchange(
            Instant::now(),
            request_stream(RequestId(0)),
            change(2, vec![MessageParameter::Paused(true)]),
            false,
        )
        .await;
    assert!(matches!(reply, Message::RequestOk(_)) && actions.is_empty());
    let actions = respond(&mut session, request.request_id, true).await;
    assert_eq!(session.bindings.derived_readers().count(), 0);
    // An already announced nonempty fill can only be aborted. The reset header
    // identifies the request without transferring any historical object bytes.
    let opens: Vec<_> = actions
        .iter()
        .filter(|a| matches!(a, Action::OpenUniDataStream { .. }))
        .collect();
    assert!(matches!(opens.as_slice(), [Action::OpenUniDataStream {
        context: OutboundUniContext::Fetch { request_id, .. },
        initial_bytes,
        fin: false,
    }] if *request_id == request.request_id
        && matches!(UniStreamHeader::decode_exact(initial_bytes.clone()), Ok(UniStreamHeader::Fetch(h)) if h.request_id == *request_id)));
    assert!(session.engine.peer_request_active(RequestId(0)));
    session.bindings.close().await;
    source.close().await.unwrap();
}

#[tokio::test]
async fn child_aliases_share_one_exact_source_retention_only_after_acceptance() {
    let (demand, mut session) =
        demand::Source::session(AdmissionService::local_development()).await;
    subscribe_interest(&mut session, tracks(0, "a", vec![])).await;
    demand.check(0, 0, false);
    let publisher = demand.publish(&session).await;
    publisher.send(vp8(0, b"retained")).await.unwrap();
    let requests = offers(&mut session, 2).await;
    demand.check(0, 0, false);
    for request in &requests {
        respond(&mut session, request.request_id, true).await;
        demand.check(0, 1, true);
    }
    cancel(&mut session, 0).await;
    demand.check(0, 1, true);
    for (index, request) in requests.iter().enumerate() {
        session.engine.handle_stream_reset(
            offered_stream(request.request_id),
            StreamResetErrorCode::Cancelled,
        );
        for event in session.engine.poll().events {
            session
                .bindings
                .handle_event(&mut session.engine, Instant::now(), event)
                .await;
        }
        demand.check(0, 1, index == 0);
    }
    session.bindings.close().await;
    publisher.close().await.unwrap();
}

#[tokio::test]
async fn discovery_offers_only_supported_tracks_and_withdraws_pending_video_on_change() {
    use codec_common::audio::AudioCodecCommon;

    for codec in [
        VideoCodecCommon::VVC,
        VideoCodecCommon::AV2,
        VideoCodecCommon::VP8,
    ] {
        let mut session = Session::new().await;
        let id = StreamIdentifier::new("live".into(), "a".into()).unwrap();
        let mut request = CenterPublish::new(PublishProtocol::RTMP, id);
        request.track_ids.announced_video_codec = Some(codec);
        request.track_ids.announced_audio_codec = Some(AudioCodecCommon::OPUS);
        request.track_ids.complete = true;
        let publisher = session.center.publish(request).await.unwrap();
        subscribe_interest(&mut session, tracks(0, "a", vec![])).await;
        let supported = codec == VideoCodecCommon::VP8;
        let pending = offers(&mut session, if supported { 3 } else { 2 }).await;
        if supported {
            let video = child(&pending, "a", "video");
            publisher.send(av2_config()).await.unwrap();
            let withdrawn = notifications(&mut session, 2).await;
            assert!(withdrawn.iter().all(|a| matches!(a,
                Action::ResetStream { stream_id, .. } | Action::StopSending { stream_id, .. }
                if *stream_id == offered_stream(video))));
            assert!(respond(&mut session, video, true).await.is_empty());
        }
        for name in ["catalog", "audio"] {
            respond(&mut session, child(&pending, "a", name), true).await;
        }
        assert_eq!(session.bindings.derived_readers().count(), 2);
        session.bindings.close().await;
        publisher.close().await.unwrap();
    }
}

#[tokio::test]
async fn an_existing_publication_announces_only_newly_available_tracks() {
    use codec_common::audio::AudioCodecCommon;
    let mut session = Session::new().await;
    let source = publish_source(&session, "a").await;
    subscribe_interest(&mut session, tracks(0, "a", vec![])).await;
    assert_eq!(
        session
            .center
            .describe(&source.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    source.send(vp8(10, b"first")).await.unwrap();
    let initial = offers(&mut session, 2).await;
    for request in initial {
        respond(&mut session, request.request_id, false).await;
    }
    source
        .send(audio::audio(AudioCodecCommon::OPUS))
        .await
        .unwrap();
    let late = offers(&mut session, 1).await.pop().unwrap();
    assert_eq!(parent(&late), RequestId(0));
    assert_eq!(late.track, track("a", "audio"));
    respond(&mut session, late.request_id, true).await;
    assert_eq!(session.bindings.derived_readers().count(), 1);
    session.bindings.close().await;
    source.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn unanswered_offers_time_out_without_releasing_the_parent_or_reusing_their_ids() {
    let mut session = Session::new().await;
    let source = source_with_video(&session, "a").await;
    subscribe_interest(&mut session, tracks(0, "a", vec![])).await;
    let pending = offers(&mut session, 2).await;
    tokio::time::advance(Duration::from_secs(6)).await;
    let actions = notifications(&mut session, 1).await;
    for request in pending {
        let sid = offered_stream(request.request_id);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a,Action::ResetStream {stream_id,..} if *stream_id==sid))
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a,Action::StopSending {stream_id,..} if *stream_id==sid))
        );
    }
    assert_eq!(session.bindings.derived_readers().count(), 0);
    assert!(session.engine.peer_request_active(RequestId(0)));
    session.bindings.close().await;
    source.close().await.unwrap();
}
