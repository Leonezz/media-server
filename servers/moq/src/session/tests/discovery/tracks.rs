use super::*;
use moq_formats::transport::messages::{
    RequestErrorMessage, RequestOkMessage, SubscribeTracksRequest,
};

fn tracks(id: u64, name: &str, parameters: Vec<MessageParameter>) -> Message {
    Message::SubscribeTracks(SubscribeTracksRequest {
        request_id: RequestId(id),
        namespace_prefix: TrackNamespace::from_yams_stream("live", name),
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
    publisher
}

fn offered_stream(id: RequestId) -> StreamId {
    StreamId::new(Side::Server, Dir::Bi, id.0 / 2)
}

// Exercise actual encoded PUBLISH and REQUEST_OK on server-initiated streams.
async fn offers(session: &mut Session, count: usize) -> Vec<PublishRequest> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut requests = Vec::new();
        while requests.len() < count {
            for action in notifications(session, 1).await {
                match action {
                    Action::OpenBiRequestStream {
                        request_id,
                        initial_bytes,
                    } => {
                        let Message::Publish(offer) = Message::decode_exact(initial_bytes).unwrap()
                        else {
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
        }
        assert_eq!(requests.len(), count);
        requests
    })
    .await
    .expect("missing derived PUBLISH")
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
                        track_kind: MoqStandardTrackKind::Video,
                        ..
                    },
                ..
            } => assert!(video.remove(&key.track_alias)),
            Action::OpenUniDataStream {
                context:
                    OutboundUniContext::Subgroup {
                        key,
                        track_kind: MoqStandardTrackKind::Catalog,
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
