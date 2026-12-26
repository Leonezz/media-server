use std::sync::atomic::{AtomicBool, Ordering};

use moq_formats::transport::messages::SubscribeNamespaceRequest;
use server_utils::auth::MoqOperation;
use stream_center::events::Publication;

use super::*;

mod tracks;

fn discovery(id: u64, name: &str, parameters: Vec<MessageParameter>) -> Message {
    Message::SubscribeNamespace(SubscribeNamespaceRequest {
        request_id: RequestId(id),
        namespace_prefix: TrackNamespace::from_yams_stream("live", name),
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

fn token(value: &'static [u8]) -> MessageParameter {
    MessageParameter::AuthorizationToken(AuthToken::UseValue {
        token_type: 7,
        token_value: Bytes::from_static(value),
    })
}

async fn publish_source(session: &Session, name: &str) -> Publication {
    session
        .center
        .publish(CenterPublish::new(
            PublishProtocol::RTMP,
            StreamIdentifier::new("live".into(), name.into()).unwrap(),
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

fn announced(actions: &[Action], id: RequestId) -> Vec<bool> {
    actions
        .iter()
        .map(|a| {
            let Action::WriteStream {
                stream_id,
                bytes,
                fin: false,
            } = a
            else {
                panic!("unexpected discovery action {a:?}");
            };
            assert_eq!(*stream_id, request_stream(id));
            match Message::decode_exact(bytes.clone()).unwrap() {
                Message::Namespace(m)
                    if m.parameters.is_empty() && m.namespace_suffix.0.is_empty() =>
                {
                    true
                }
                Message::NamespaceDone(m) if m.namespace_suffix.0.is_empty() => false,
                message => panic!("unexpected discovery response {message:?}"),
            }
        })
        .collect()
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
        assert!(matches!(input.action, AuthAction::Play(_)));
        if !self.available.load(Ordering::SeqCst)
            || target.operation != MoqOperation::SubscribeNamespace
            || target.namespace[2] == "private"
        {
            return Ok(Decision::Deny);
        }
        Ok(Decision::Allow(Approval {
            expires_at: (target.namespace[2] == "a")
                .then_some(self.deadline)
                .flatten(),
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
