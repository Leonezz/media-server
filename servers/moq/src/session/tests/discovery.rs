use std::sync::atomic::{AtomicBool, Ordering};

use moq_formats::transport::messages::SubscribeNamespaceRequest;
use server_utils::auth::MoqOperation;
use stream_center::events::Publication;

use super::*;

mod tracks;

fn discovery(id: u64, name: &str, parameters: Vec<MessageParameter>) -> Message {
    discover_prefix(id, &[TrackNamespace::YAMS_PREFIX, "live", name], parameters)
}

fn tuple(parts: &[&str]) -> TrackNamespace {
    TrackNamespace::new(
        parts
            .iter()
            .map(|s| Bytes::copy_from_slice(s.as_bytes()))
            .collect(),
    )
    .unwrap()
}

fn discover_prefix(id: u64, parts: &[&str], parameters: Vec<MessageParameter>) -> Message {
    Message::SubscribeNamespace(SubscribeNamespaceRequest {
        request_id: RequestId(id),
        namespace_prefix: tuple(parts),
        parameters,
    })
}

fn change(id: u64, parameters: Vec<MessageParameter>) -> Message {
    Message::RequestUpdate(RequestUpdateMessage {
        request_id: RequestId(id),
        parameters,
    })
}

fn prefix(name: &str) -> MessageParameter {
    MessageParameter::TrackNamespacePrefix(TrackNamespace::from_yams_stream("live", name))
}

fn change_prefix(id: u64, parts: &[&str]) -> Message {
    change(
        id,
        vec![MessageParameter::TrackNamespacePrefix(tuple(parts))],
    )
}

fn token(value: &'static [u8]) -> MessageParameter {
    MessageParameter::AuthorizationToken(AuthToken::UseValue {
        token_type: 7,
        token_value: Bytes::from_static(value),
    })
}

async fn publish_source(session: &Session, name: &str) -> Publication {
    publish_in(session, "live", name).await
}

async fn publish_in(session: &Session, app: &str, name: &str) -> Publication {
    session
        .center
        .publish(CenterPublish::new(
            PublishProtocol::RTMP,
            StreamIdentifier::new(app.into(), name.into()).unwrap(),
        ))
        .await
        .unwrap()
}

async fn notifications(session: &mut Session, count: usize) -> Vec<Action> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut actions = Vec::new();
        while actions.len() < count {
            let change = session.bindings.drivers().2.next().await;
            session.bindings.on_discovery(&mut session.engine, change);
            actions.extend(session.engine.poll().actions);
        }
        actions
    })
    .await
    .expect("missing discovery notification")
}

fn notice(action: &Action) -> ((StreamId, TrackNamespace), bool) {
    let Action::WriteStream {
        stream_id,
        bytes,
        fin: false,
    } = action
    else {
        panic!("unexpected discovery action {action:?}");
    };
    match Message::decode_exact(bytes.clone()).unwrap() {
        Message::Namespace(m) if m.parameters.is_empty() => {
            ((*stream_id, m.namespace_suffix), true)
        }
        Message::NamespaceDone(m) => ((*stream_id, m.namespace_suffix), false),
        message => panic!("unexpected discovery response {message:?}"),
    }
}

fn announced(actions: &[Action], id: RequestId) -> Vec<bool> {
    actions
        .iter()
        .map(notice)
        .map(|((stream, suffix), present)| {
            assert_eq!(stream, request_stream(id));
            assert!(suffix.0.is_empty());
            present
        })
        .collect()
}

fn assert_notices(actions: &[Action], expected: &[(u64, bool, &[&str])]) {
    let mut actual: Vec<_> = actions.iter().map(notice).collect();
    let mut expected: Vec<_> = expected
        .iter()
        .map(|&(id, present, parts)| ((request_stream(RequestId(id)), tuple(parts)), present))
        .collect();
    // Registry order and scheduling across parents are unspecified. Keep
    // wire order for each (request, suffix), especially on republication.
    for notices in [&mut actual, &mut expected] {
        notices.sort_by(|a, b| a.0.cmp(&b.0));
    }
    assert_eq!(actual, expected);
}

async fn cancel(session: &mut Session, id: u64) {
    session.engine.handle_stream_reset(
        request_stream(RequestId(id)),
        StreamResetErrorCode::Cancelled,
    );
    for event in session.engine.poll().events {
        session
            .bindings
            .handle_event(&mut session.engine, Instant::now(), event)
            .await;
    }
}

async fn limited_listeners(auth: AdmissionService, total: usize) -> Session {
    let mut center = StreamCenter::with_limits(
        observability::ObservabilityHub::noop(),
        stream_center::stream_center::CenterLimits {
            subscriptions: total,
            subscriptions_per_source: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let handle = center.handle();
    tokio::spawn(async move { center.run().await.unwrap() });
    Session::on_center(
        handle,
        Timelines::new(NonZeroUsize::new(4).unwrap()),
        auth,
        vec![],
        Default::default(),
    )
    .await
}

fn listener_held(session: &Session, name: &str) -> bool {
    let stream = StreamIdentifier::new("live".into(), name.into()).unwrap();
    match session.center.publication_listener(&stream) {
        Err(stream_center::errors::StreamCenterError::Busy) => true,
        Ok(_) => false,
        Err(error) => panic!("unexpected registration failure: {error:?}"),
    }
}

#[tokio::test]
async fn overlapping_prefixes_match_whole_tuples_and_follow_each_generation() {
    let mut session = Session::new().await;
    let camera = publish_source(&session, "cam").await;
    let sibling = publish_source(&session, "camera").await;
    let other = publish_in(&session, "lives", "cam").await;
    let names = [
        ["yams", "live", "cam"],
        ["yams", "live", "camera"],
        ["yams", "lives", "cam"],
    ];
    for length in 0..=3 {
        let id = 2 * length as u64;
        let prefix = &names[0][..length];
        // Session::request decodes the first write on this request stream.
        let (ok, actions) = session.request(discover_prefix(id, prefix, vec![])).await;
        assert!(matches!(ok, Message::RequestOk(_)), "{ok:?}");
        let expected: Vec<_> = names
            .iter()
            .filter_map(|name| name.strip_prefix(prefix).map(|suffix| (id, true, suffix)))
            .collect();
        assert_notices(&actions, &expected);
    }
    camera.close().await.unwrap();
    let replacement = publish_source(&session, "cam").await;
    assert_notices(
        &notifications(&mut session, 8).await,
        &[
            (0, false, &["yams", "live", "cam"]),
            (0, true, &["yams", "live", "cam"]),
            (2, false, &["live", "cam"]),
            (2, true, &["live", "cam"]),
            (4, false, &["cam"]),
            (4, true, &["cam"]),
            (6, false, &[]),
            (6, true, &[]),
        ],
    );
    cancel(&mut session, 2).await;
    other.close().await.unwrap();
    assert_notices(
        &notifications(&mut session, 1).await,
        &[(0, false, &["yams", "lives", "cam"])],
    );
    session.bindings.close().await;
    sibling.close().await.unwrap();
    replacement.close().await.unwrap();
}

#[tokio::test]
async fn prefix_updates_keep_the_intersection_and_rebase_future_suffixes() {
    let mut session = limited_listeners(AdmissionService::local_development(), 1).await;
    let first = publish_source(&session, "a").await;
    let second = publish_source(&session, "b").await;
    let other = publish_in(&session, "other", "a").await;
    let (ok, actions) = session.request(discovery(0, "a", vec![])).await;
    assert!(matches!(ok, Message::RequestOk(_)));
    assert_notices(&actions, &[(0, true, &[])]);
    let sid = request_stream(RequestId(0));
    let widen = change_prefix(2, &[]);
    let (ok, actions) = session.exchange(Instant::now(), sid, widen, false).await;
    assert!(matches!(ok, Message::RequestOk(_)));
    assert_notices(
        &actions,
        &[
            (0, true, &["yams", "live", "b"]),
            (0, true, &["yams", "other", "a"]),
        ],
    );
    let narrow = change_prefix(4, &["yams", "live"]);
    let (ok, actions) = session.exchange(Instant::now(), sid, narrow, false).await;
    // OK withdraws other/a implicitly. Neither surviving name is repeated.
    assert!(matches!(ok, Message::RequestOk(_)) && actions.is_empty());
    first.close().await.unwrap();
    assert_notices(&notifications(&mut session, 1).await, &[(0, false, &["a"])]);
    let third = publish_source(&session, "c").await;
    assert_notices(&notifications(&mut session, 1).await, &[(0, true, &["c"])]);
    session.bindings.close().await;
    for source in [second, other, third] {
        source.close().await.unwrap();
    }
}

#[tokio::test]
async fn oversized_initial_and_updated_prefixes_fail_without_partial_results_or_listener_leaks() {
    let mut session = limited_listeners(AdmissionService::local_development(), 1).await;
    let mut sources = Vec::new();
    for i in 0..32 {
        sources.push(publish_source(&session, &format!("camera-{i}")).await);
    }
    let extra = publish_in(&session, "other", "camera").await;
    admission::rejected(
        &mut session,
        discover_prefix(0, &[], vec![]),
        RequestErrorCode::NamespaceTooLarge,
    )
    .await;
    assert!(!session.engine.peer_request_active(RequestId(0)));
    assert!(!listener_held(&session, "probe"));

    // The app still fits exactly, despite 33 active sources in the center.
    let (ok, actions) = session
        .request(discover_prefix(2, &["yams", "live"], vec![]))
        .await;
    assert!(matches!(ok, Message::RequestOk(_)));
    let suffixes: Vec<_> = sources
        .iter()
        .map(|p| [p.key().stream_id.stream_name()])
        .collect();
    let expected: Vec<_> = suffixes.iter().map(|s| (2, true, s.as_slice())).collect();
    assert_notices(&actions, &expected);
    let id = RequestId(2);
    let update = change_prefix(4, &["yams"]);
    let (reply, actions) = session
        .exchange(Instant::now(), request_stream(id), update, false)
        .await;
    assert!(
        matches!(reply, Message::RequestError(e) if e.error_code == RequestErrorCode::ExcessiveLoad)
    );
    assert!(actions.is_empty());
    assert!(!session.engine.peer_request_active(id) && !session.engine.is_closed());
    assert!(!listener_held(&session, "probe"));
    session.bindings.close().await;
    extra.close().await.unwrap();
    for source in sources {
        source.close().await.unwrap();
    }
}

#[tokio::test]
async fn same_name_renewal_and_republication_keep_one_listener() {
    let mut session = limited_listeners(AdmissionService::local_development(), 1).await;
    let id = RequestId(0);
    let (ok, _) = session.request(discovery(id.0, "a", vec![])).await;
    assert!(matches!(ok, Message::RequestOk(_)));
    // The waiter need not have been polled yet. Registration is already held.
    assert!(listener_held(&session, "a"));
    let (ok, actions) = session
        .exchange(
            Instant::now(),
            request_stream(id),
            change(2, vec![prefix("a")]),
            false,
        )
        .await;
    assert!(matches!(ok, Message::RequestOk(_)) && actions.is_empty());
    let first = publish_source(&session, "a").await;
    assert_eq!(announced(&notifications(&mut session, 1).await, id), [true]);
    first.close().await.unwrap();
    let second = publish_source(&session, "a").await;
    assert_eq!(
        announced(&notifications(&mut session, 2).await, id),
        [false, true]
    );
    assert!(listener_held(&session, "a"));
    cancel(&mut session, id.0).await;
    assert!(!listener_held(&session, "a"));
    session.bindings.close().await;
    second.close().await.unwrap();
}

#[tokio::test]
async fn cancelled_observation_releases_listener_before_collecting_worker() {
    for completed in [false, true] {
        let mut session = limited_listeners(AdmissionService::local_development(), 1).await;
        let mut pending = super::super::binding::Admissions::default();
        let sid = request_stream(RequestId(0));
        let request = discovery(0, "a", vec![]);
        session
            .engine
            .handle_bi_stream_data(sid, &request.encode_to_bytes().unwrap(), false);
        for event in session.engine.poll().events {
            pending.dispatch(
                &mut session.bindings,
                &mut session.engine,
                Instant::now(),
                event,
            );
        }
        let decision = pending.next().await;
        pending.complete(
            &mut session.bindings,
            &mut session.engine,
            Instant::now(),
            decision,
        );
        assert!(listener_held(&session, "a"));
        let ready = if completed {
            Some(pending.next().await)
        } else {
            None
        };
        session
            .engine
            .handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
        for event in session.engine.poll().events {
            pending.dispatch(
                &mut session.bindings,
                &mut session.engine,
                Instant::now(),
                event,
            );
        }
        assert!(!listener_held(&session, "a"));
        let late = match ready {
            Some(reply) => reply,
            None => pending.next().await,
        };
        pending.complete(
            &mut session.bindings,
            &mut session.engine,
            Instant::now(),
            late,
        );
        assert!(pending.is_idle());
        assert!(!listener_held(&session, "a"));
        assert!(!session.engine.peer_request_active(RequestId(0)));
        session.bindings.close().await;
    }
}

#[tokio::test]
async fn prefix_change_reuses_global_slot_and_ignores_queued_old_wakeup() {
    let mut session = limited_listeners(AdmissionService::local_development(), 1).await;
    let id = RequestId(0);
    let (ok, _) = session.request(discovery(id.0, "a", vec![])).await;
    assert!(matches!(ok, Message::RequestOk(_)));
    let first = publish_source(&session, "a").await;
    let late = tokio::time::timeout(Duration::from_secs(2), session.bindings.drivers().2.next())
        .await
        .unwrap();
    let second = publish_source(&session, "b").await;
    let (ok, actions) = session
        .exchange(
            Instant::now(),
            request_stream(id),
            change(2, vec![prefix("b")]),
            false,
        )
        .await;
    assert!(matches!(ok, Message::RequestOk(_)));
    assert_eq!(announced(&actions, id), [true]);
    session.bindings.on_discovery(&mut session.engine, late);
    assert!(session.engine.poll().actions.is_empty());
    second.close().await.unwrap();
    assert_eq!(
        announced(&notifications(&mut session, 1).await, id),
        [false]
    );
    cancel(&mut session, id.0).await;
    assert!(!listener_held(&session, "b"));
    session.bindings.close().await;
    first.close().await.unwrap();
}

#[tokio::test]
async fn failed_prefix_registration_releases_only_the_old_listener() {
    let mut session = limited_listeners(AdmissionService::local_development(), 2).await;
    for (id, name) in [(0, "a"), (2, "b")] {
        let (ok, _) = session.request(discovery(id, name, vec![])).await;
        assert!(matches!(ok, Message::RequestOk(_)));
    }
    let (error, _) = session
        .exchange(
            Instant::now(),
            request_stream(RequestId(0)),
            change(4, vec![prefix("b")]),
            false,
        )
        .await;
    assert!(
        matches!(error, Message::RequestError(e) if e.error_code == RequestErrorCode::ExcessiveLoad)
    );
    assert!(!listener_held(&session, "a"));
    assert!(listener_held(&session, "b"));
    assert!(!session.engine.peer_request_active(RequestId(0)));
    assert!(session.engine.peer_request_active(RequestId(2)));
    session.bindings.close().await;
}

#[tokio::test(start_paused = true)]
async fn expiry_releases_listener_before_the_waiter_is_joined() {
    let policy = Arc::new(NamespacePolicy {
        available: AtomicBool::new(true),
        deadline: Some(tokio::time::Instant::now() + Duration::from_secs(10)),
    });
    let mut session = limited_listeners(
        AdmissionService::new(Arc::new(admission::RequireNativeToken), policy),
        1,
    )
    .await;
    let (ok, _) = session
        .request(discovery(0, "a", vec![token(b"\xffPRIVATE")]))
        .await;
    assert!(matches!(ok, Message::RequestOk(_)));
    assert!(listener_held(&session, "a"));
    tokio::time::advance(Duration::from_secs(10)).await;
    let actions = notifications(&mut session, 1).await;
    assert!(matches!(
        actions.as_slice(),
        [Action::WriteStream { fin: true, .. }]
    ));
    assert!(!listener_held(&session, "a"));
    session.bindings.close().await;
}

#[tokio::test]
async fn exact_interest_follows_republication_without_creating_a_reader() {
    let mut session = Session::new().await;
    let (ok, actions) = session.request(discovery(0, "a", vec![])).await;
    assert!(matches!(ok, Message::RequestOk(_)) && actions.is_empty());
    let first = publish_source(&session, "a").await;
    assert_eq!(
        announced(&notifications(&mut session, 1).await, RequestId(0)),
        [true]
    );
    let key = first.key().clone();
    assert_eq!(
        session
            .center
            .describe(&key.stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    first.close().await.unwrap();
    let next = publish_source(&session, "a").await;
    assert_ne!(next.key(), &key);
    assert_eq!(
        announced(&notifications(&mut session, 2).await, RequestId(0)),
        [false, true]
    );
    assert_eq!(
        session
            .center
            .describe(&key.stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    assert!(session.bindings.egress().is_none());
    assert!(session.bindings.ingest().is_none());

    // A change that has already completed in the worker cannot run after RESET.
    next.close().await.unwrap();
    let late = tokio::time::timeout(Duration::from_secs(2), session.bindings.drivers().2.next())
        .await
        .unwrap();
    cancel(&mut session, 0).await;
    session.bindings.on_discovery(&mut session.engine, late);
    assert!(session.engine.poll().actions.is_empty());
    assert!(!session.engine.peer_request_active(RequestId(0)));
    assert!(matches!(
        session.request(announce(2, "elsewhere")).await.0,
        Message::RequestOk(_)
    ));
    session.bindings.close().await;
}

#[tokio::test]
async fn prefix_update_replaces_only_its_own_interest_and_ignores_late_wakeups() {
    let mut session = Session::new().await;
    let first = publish_source(&session, "a").await;
    let second = publish_source(&session, "b").await;
    for id in [0, 2] {
        let (ok, actions) = session.request(discovery(id, "a", vec![])).await;
        assert!(matches!(ok, Message::RequestOk(_)));
        assert_eq!(announced(&actions, RequestId(id)), [true]);
    }
    first.close().await.unwrap();
    let late = tokio::time::timeout(Duration::from_secs(2), session.bindings.drivers().2.next())
        .await
        .unwrap();
    let sid = request_stream(RequestId(0));
    // REQUEST_OK implicitly withdraws the old name, with no explicit DONE.
    let (ok, actions) = session
        .exchange(Instant::now(), sid, change(4, vec![prefix("b")]), false)
        .await;
    assert!(matches!(ok, Message::RequestOk(_)));
    assert_eq!(announced(&actions, RequestId(0)), [true]);
    session.bindings.on_discovery(&mut session.engine, late);
    let mut independent = session.engine.poll().actions;
    if independent.is_empty() {
        independent = notifications(&mut session, 1).await;
    }
    assert_eq!(announced(&independent, RequestId(2)), [false]);
    let (ok, actions) = session
        .exchange(Instant::now(), sid, change(6, vec![prefix("b")]), false)
        .await;
    assert!(matches!(ok, Message::RequestOk(_)) && actions.is_empty());
    second.close().await.unwrap();
    assert_eq!(
        announced(&notifications(&mut session, 1).await, RequestId(0)),
        [false]
    );
    session.bindings.close().await;
}

#[derive(Debug)]
struct NamespacePolicy {
    available: AtomicBool,
    deadline: Option<tokio::time::Instant>,
}

impl AccessPolicy for NamespacePolicy {
    fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
        let target = input.meta.moq.as_ref().unwrap();
        if !self.available.load(Ordering::SeqCst)
            || target.operation != MoqOperation::SubscribeNamespace
        {
            return Ok(Decision::Deny);
        }
        let expires_at = match input.action {
            AuthAction::MoqDiscovery(intent) => {
                assert_eq!(target.namespace, intent.namespace());
                if intent.app() != Some("live") {
                    return Ok(Decision::Deny);
                }
                None
            }
            AuthAction::Play(play) => {
                let stream = &play.stream;
                assert_eq!(
                    target.namespace,
                    [
                        TrackNamespace::YAMS_PREFIX,
                        stream.app(),
                        stream.stream_name()
                    ]
                );
                match stream.stream_name() {
                    "private" => return Ok(Decision::Deny),
                    // A fresh decision after this deadline would allow the name again.
                    "a" => self
                        .deadline
                        .filter(|end| *end > tokio::time::Instant::now()),
                    _ => None,
                }
            }
            _ => panic!("unexpected namespace authorization"),
        };
        Ok(Decision::Allow(Approval {
            expires_at,
            ..Default::default()
        }))
    }
}

async fn authenticated(deadline: Option<tokio::time::Instant>) -> (Session, Arc<NamespacePolicy>) {
    let policy = Arc::new(NamespacePolicy {
        available: AtomicBool::new(true),
        deadline,
    });
    let session = Session::with_auth(
        AdmissionService::new(Arc::new(admission::RequireNativeToken), policy.clone()),
        vec![],
    )
    .await;
    (session, policy)
}

#[tokio::test(start_paused = true)]
async fn app_permission_hides_denied_and_expired_candidates_across_sibling_changes() {
    let lifetime = Duration::from_secs(10);
    let (mut session, _) = authenticated(Some(tokio::time::Instant::now() + lifetime)).await;
    let secret = publish_source(&session, "private").await;
    let first = publish_source(&session, "a").await;
    let second = publish_source(&session, "b").await;
    for (id, root) in [(0, &[][..]), (2, &["yams"][..])] {
        admission::rejected(
            &mut session,
            discover_prefix(id, root, vec![token(b"\xffPRIVATE")]),
            RequestErrorCode::Unauthorized,
        )
        .await;
    }
    let request = discover_prefix(4, &["yams", "live"], vec![token(b"\xffPRIVATE")]);
    let (ok, actions) = session.request(request).await;
    assert!(matches!(ok, Message::RequestOk(_)));
    assert_notices(&actions, &[(4, true, &["a"]), (4, true, &["b"])]);

    tokio::time::advance(lifetime).await;
    assert_notices(&notifications(&mut session, 1).await, &[(4, false, &["a"])]);
    assert!(session.engine.peer_request_active(RequestId(4)));
    let third = publish_source(&session, "c").await;
    assert_notices(&notifications(&mut session, 1).await, &[(4, true, &["c"])]);
    // Only a different generation can acquire a new grant for this name.
    first.close().await.unwrap();
    let replacement = publish_source(&session, "a").await;
    assert_notices(&notifications(&mut session, 1).await, &[(4, true, &["a"])]);
    // An update without a new token still needs permission for the wider prefix.
    let id = RequestId(4);
    let (reply, actions) = session
        .exchange(
            Instant::now(),
            request_stream(id),
            change_prefix(6, &[]),
            false,
        )
        .await;
    assert!(
        matches!(reply, Message::RequestError(e) if e.error_code == RequestErrorCode::Unauthorized)
    );
    assert!(actions.is_empty() && !session.engine.peer_request_active(id));
    session.bindings.close().await;
    for source in [secret, second, third, replacement] {
        source.close().await.unwrap();
    }
}

#[tokio::test]
async fn updated_prefix_and_new_generations_require_authorization() {
    let (mut session, policy) = authenticated(None).await;
    let secret = publish_source(&session, "private").await;
    admission::rejected(
        &mut session,
        discovery(0, "private", vec![]),
        RequestErrorCode::Unauthorized,
    )
    .await;
    for (id, params) in [
        (2, vec![prefix("private")]),
        (6, vec![prefix("b"), token(b"other")]),
    ] {
        assert!(matches!(
            session
                .request(discovery(id, "a", vec![token(b"\xffPRIVATE")]))
                .await
                .0,
            Message::RequestOk(_)
        ));
        let (reply, actions) = session
            .exchange(
                Instant::now(),
                request_stream(RequestId(id)),
                change(id + 2, params),
                false,
            )
            .await;
        assert!(
            matches!(reply, Message::RequestError(err) if err.error_code == RequestErrorCode::Unauthorized)
        );
        assert!(actions.is_empty());
        assert!(!session.engine.peer_request_active(RequestId(id)));
    }
    let (ok, actions) = session
        .request(discovery(10, "a", vec![token(b"\xffPRIVATE")]))
        .await;
    assert!(matches!(ok, Message::RequestOk(_)) && actions.is_empty());
    policy.available.store(false, Ordering::SeqCst);
    let source = publish_source(&session, "a").await;
    let end = notifications(&mut session, 1).await;
    assert!(
        matches!(end.as_slice(), [Action::WriteStream { stream_id, bytes, fin: true }]
        if *stream_id == request_stream(RequestId(10)) && bytes.is_empty()),
        "{end:?}"
    );
    assert_eq!(
        session
            .center
            .describe(&source.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    session.bindings.close().await;
    source.close().await.unwrap();
    secret.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn discovery_update_keeps_the_earliest_deadline_and_finishes_only_that_request() {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let (mut session, _) = authenticated(Some(deadline)).await;
    let sid = request_stream(RequestId(0));
    for (id, name) in [(0, "a"), (2, "b")] {
        let (reply, _) = session
            .request(discovery(id, name, vec![token(b"\xffPRIVATE")]))
            .await;
        assert!(matches!(reply, Message::RequestOk(_)));
    }
    let (ok, _) = session
        .exchange(Instant::now(), sid, change(4, vec![prefix("b")]), false)
        .await;
    assert!(matches!(ok, Message::RequestOk(_)));
    tokio::time::advance(Duration::from_secs(20)).await;
    let actions = notifications(&mut session, 1).await;
    assert!(
        matches!(actions.as_slice(), [Action::WriteStream { stream_id, bytes, fin: true }]
        if *stream_id == sid && bytes.is_empty())
    );
    assert!(session.engine.peer_request_active(RequestId(2)));
    let source = publish_source(&session, "b").await;
    assert_eq!(
        announced(&notifications(&mut session, 1).await, RequestId(2)),
        [true]
    );
    session.bindings.close().await;
    source.close().await.unwrap();
}

#[tokio::test]
async fn repeated_namespace_publications_retain_a_single_catalog_until_last_withdrawal() {
    let mut session = Session::new().await;
    let (ok, actions) = session.request(announce(0, "a")).await;
    assert!(matches!(ok, Message::RequestOk(_)));
    assert!(matches!(
        actions.as_slice(),
        [Action::OpenBiRequestStream { .. }]
    ));
    let publication = session.bindings.ingest().unwrap().publication.lifetime();
    let (ok, actions) = session.request(announce(2, "a")).await;
    assert!(matches!(ok, Message::RequestOk(_)) && actions.is_empty());
    cancel(&mut session, 0).await;
    assert!(session.bindings.ingest().is_some() && publication.is_active());
    assert!(session.engine.poll().actions.is_empty());
    cancel(&mut session, 2).await;
    assert!(session.bindings.ingest().is_none());
    tokio::time::timeout(Duration::from_secs(2), publication.released())
        .await
        .unwrap()
        .unwrap();
    session.bindings.close().await;
}

#[tokio::test]
async fn discovery_capacity_is_reusable_after_a_cancellation() {
    let mut session = Session::new().await;
    let limit = super::super::MAX_NAMESPACE_REQUESTS as u64;
    for id in 0..limit {
        let (ok, actions) = session.request(discovery(id * 2, "a", vec![])).await;
        assert!(matches!(ok, Message::RequestOk(_)) && actions.is_empty());
    }
    admission::rejected(
        &mut session,
        discovery(limit * 2, "a", vec![]),
        RequestErrorCode::ExcessiveLoad,
    )
    .await;
    cancel(&mut session, 0).await;
    let (ok, actions) = session.request(discovery(limit * 2 + 2, "b", vec![])).await;
    assert!(matches!(ok, Message::RequestOk(_)) && actions.is_empty());
    session.bindings.close().await;
}

#[tokio::test]
async fn media_eof_releases_the_reader_and_leaves_independent_discovery_active() {
    let mut session = Session::new().await;
    let publisher = publish_source(&session, "a").await;
    let (_, actions) = session.request(discovery(0, "a", vec![])).await;
    assert_eq!(announced(&actions, RequestId(0)), [true]);
    assert!(matches!(
        session.request(subscribe(2, "a", "video")).await.0,
        Message::SubscribeOk(_)
    ));
    publisher.close().await.unwrap();
    session.drain_source().await;
    session.engine.poll();
    assert!(session.bindings.keep_discovering().await);
    assert!(session.bindings.egress().is_none());
    assert_eq!(
        announced(&notifications(&mut session, 1).await, RequestId(0)),
        [false]
    );
    let again = publish_source(&session, "a").await;
    assert_eq!(
        announced(&notifications(&mut session, 1).await, RequestId(0)),
        [true]
    );
    admission::rejected(
        &mut session,
        subscribe(4, "a", "video"),
        RequestErrorCode::DoesNotExist,
    )
    .await;
    session.bindings.close().await;
    again.close().await.unwrap();
}
