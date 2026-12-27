use super::*;

#[derive(Debug)]
pub(super) struct RequireNativeToken;

impl Authenticator for RequireNativeToken {
    fn authenticate<'a>(&'a self, request: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async move {
            assert_eq!(request.meta.protocol, AuthProtocol::Moq);
            assert!(request.meta.session_id.is_some());
            assert_eq!(request.meta.peer_addr.unwrap().port(), 55000);
            let subject = match request.credential {
                AuthCredential::Moq {
                    token_type: 7,
                    value,
                } if value == b"\xffPRIVATE" => "owner",
                AuthCredential::Moq {
                    token_type: 7,
                    value,
                } if value == b"other" => "other",
                AuthCredential::None => return Err(AuthError::unauthorized("PRIVATE")),
                _ => panic!("unexpected credential"),
            };
            Ok(Identity::authenticated("test", subject))
        })
    }
}

fn authenticated(mut message: Message, token: AuthToken) -> Message {
    let params = match &mut message {
        Message::Subscribe(request) => &mut request.parameters,
        Message::PublishNamespace(request) => &mut request.parameters,
        Message::Fetch(request) => &mut request.parameters,
        Message::Publish(request) => &mut request.parameters,
        Message::TrackStatus(request) => &mut request.parameters,
        _ => panic!("unsupported test message"),
    };
    params.push(MessageParameter::AuthorizationToken(token));
    message
}

fn register(alias: u64) -> AuthToken {
    AuthToken::Register {
        alias,
        token_type: 7,
        token_value: Bytes::from_static(b"\xffPRIVATE"),
    }
}

pub(super) async fn rejected(session: &mut Session, message: Message, code: RequestErrorCode) {
    let (reply, actions) = session.request(message).await;
    let Message::RequestError(err) = reply else {
        panic!("unexpected response {reply:?}")
    };
    assert_eq!(err.error_code, code);
    assert!(!err.reason_phrase.contains("PRIVATE"));
    assert!(actions.is_empty(), "unauthorized request dispatched data");
}

async fn unknown_alias(session: &mut Session, request: Message) {
    let sid = request_stream(request.request_id().unwrap());
    session
        .engine
        .handle_bi_stream_data(sid, &request.encode_to_bytes().unwrap(), false);
    let mut poll = session.engine.poll();
    for event in poll.events {
        session
            .bindings
            .handle_event(&mut session.engine, Instant::now(), event)
            .await;
    }
    poll.actions.extend(session.engine.poll().actions);
    assert!(
        poll.actions.iter().any(|action| matches!(
            action,
            Action::CloseSession {
                code: SessionErrorCode::UnknownAuthTokenAlias,
                ..
            }
        )),
        "{:?}",
        poll.actions
    );
}

#[tokio::test]
async fn center_rejections_hide_stream_keys_and_sample_publication_conflicts() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let mut session = Session::new().await;
    for id in [0, 2, 4] {
        rejected(
            &mut session,
            subscribe(id, "PRIVATE", "video"),
            RequestErrorCode::DoesNotExist,
        )
        .await;
    }
    let publication = session
        .center
        .publish(CenterPublish::new(
            PublishProtocol::RTMP,
            StreamIdentifier::new("live".into(), "PRIVATE".into()).unwrap(),
        ))
        .await
        .unwrap();
    // Both publication modes must carry an explicit retry signal without
    // disclosing the stream name or replacing its current owner.
    for request in [announce(6, "PRIVATE"), publish(8, "PRIVATE")] {
        let (reply, actions) = session.request(request).await;
        let Message::RequestError(error) = reply else {
            panic!("unexpected response {reply:?}");
        };
        assert_eq!(error.error_code, RequestErrorCode::Unavailable);
        assert!(error.retry_interval_ms.is_some());
        assert!(!error.reason_phrase.contains("PRIVATE"));
        assert!(actions.is_empty());
    }
    publication.close().await.unwrap();

    // A rejection must not pin the request alias or publication.
    assert!(matches!(
        session.request(announce(10, "other")).await.0,
        Message::RequestOk(_)
    ));
    session.bindings.close().await;
    let output = logs.contents();
    assert!(!output.contains("PRIVATE"));
    assert_eq!(
        output
            .lines()
            .filter(|s| s.contains("stream.not_found") && s.contains("moq.subscribe"))
            .count(),
        2,
        "{output}"
    );
    assert_eq!(
        output
            .lines()
            .filter(|s| s.contains("stream.duplicate") && s.contains("moq.publish"))
            .count(),
        1,
        "{output}"
    );
}

#[tokio::test]
async fn internal_publication_failure_does_not_offer_a_retry_interval() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    center.shutdown().await.unwrap();
    let mut session = Session::on_center(
        handle,
        Timelines::new(NonZeroUsize::new(1).unwrap()),
        AdmissionService::local_development(),
        vec![],
        Default::default(),
    )
    .await;
    let (reply, actions) = session.request(announce(0, "camera")).await;
    let Message::RequestError(error) = reply else {
        panic!("unexpected response {reply:?}");
    };
    assert_eq!(error.error_code, RequestErrorCode::InternalError);
    assert_eq!(error.retry_interval_ms, None);
    assert!(actions.is_empty());
    session.bindings.close().await;
}

#[tokio::test]
async fn setup_does_not_grant_media_or_supply_a_fallback_target() {
    let mut session = Session::with_auth(
        AdmissionService::new(Arc::new(RequireNativeToken), Arc::new(RequireNativeToken)),
        vec![
            SetupOption::Path("/moq/live/other?token=PRIVATE".into()),
            SetupOption::AuthorizationToken(register(1)),
        ],
    )
    .await;
    let mut invalid = announce(0, "a");
    let Message::PublishNamespace(request) = &mut invalid else {
        unreachable!()
    };
    request.namespace = TrackNamespace::new(vec!["bad".into()]).unwrap();
    rejected(&mut session, invalid, RequestErrorCode::NotSupported).await;
    rejected(
        &mut session,
        announce(2, "a"),
        RequestErrorCode::Unauthorized,
    )
    .await;
    let alias = AuthToken::UseAlias { alias: 1 };
    assert!(matches!(
        session
            .request(authenticated(announce(4, "a"), alias.clone()))
            .await
            .0,
        Message::RequestOk(_)
    ));
    rejected(
        &mut session,
        authenticated(subscribe(6, "a", "video"), alias.clone()),
        RequestErrorCode::Unauthorized,
    )
    .await;
    rejected(
        &mut session,
        authenticated(fetch(8, "a"), AuthToken::Delete { alias: 1 }),
        RequestErrorCode::Unauthorized,
    )
    .await;
    // The out-of-scope DELETE did not consume the publisher's alias.
    assert!(matches!(
        session
            .request(authenticated(publish(10, "a"), alias.clone()))
            .await
            .0,
        Message::RequestOk(_)
    ));
    let mut other = Session::new().await;
    unknown_alias(&mut other, authenticated(announce(0, "a"), alias)).await;
    session.bindings.close().await;
}

#[tokio::test]
async fn foreign_discovery_prefixes_are_rejected_without_pinning_the_session() {
    use moq_formats::transport::messages::{SubscribeNamespaceRequest, SubscribeTracksRequest};

    let mut session = Session::new().await;
    let prefix = TrackNamespace(vec![
        Bytes::from_static(b"other"),
        Bytes::from_static(b"live"),
    ]);
    for request in [
        Message::SubscribeNamespace(SubscribeNamespaceRequest {
            request_id: RequestId(0),
            namespace_prefix: prefix.clone(),
            parameters: vec![],
        }),
        Message::SubscribeTracks(SubscribeTracksRequest {
            request_id: RequestId(2),
            namespace_prefix: prefix,
            parameters: vec![],
        }),
    ] {
        rejected(&mut session, request, RequestErrorCode::NotSupported).await;
        assert!(session.bindings.ingest().is_none() && session.bindings.egress().is_none());
        assert!(!session.engine.is_closed());
    }
    assert!(matches!(
        session.request(announce(4, "different")).await.0,
        Message::RequestOk(_)
    ));
    session.bindings.close().await;
}

#[tokio::test]
async fn shared_playback_fetch_and_track_status_each_require_authorization() {
    let mut session = Session::with_auth(
        AdmissionService::new(Arc::new(RequireNativeToken), Arc::new(RequireNativeToken)),
        vec![],
    )
    .await;
    assert!(matches!(
        session
            .request(authenticated(announce(0, "a"), register(1)))
            .await
            .0,
        Message::RequestOk(_)
    ));
    assert!(matches!(
        session
            .request(authenticated(subscribe(2, "a", "video"), register(2)))
            .await
            .0,
        Message::SubscribeOk(_)
    ));
    let alias = AuthToken::UseAlias { alias: 2 };
    let id = session.bindings.egress().unwrap().timeline.id();
    rejected(
        &mut session,
        subscribe(4, "a", "audio"),
        RequestErrorCode::Unauthorized,
    )
    .await;
    let other = AuthToken::UseValue {
        token_type: 7,
        token_value: Bytes::from_static(b"other"),
    };
    rejected(
        &mut session,
        authenticated(fetch(6, "a"), other),
        RequestErrorCode::Unauthorized,
    )
    .await;
    rejected(
        &mut session,
        status(8, "a", "video"),
        RequestErrorCode::Unauthorized,
    )
    .await;
    session.inject(vp8(10, b"shared"));
    session.engine.poll();
    let (reply, actions) = session
        .request(authenticated(fetch(10, "a"), alias.clone()))
        .await;
    assert!(matches!(reply, Message::RequestOk(_)));
    assert_eq!(fetched(&actions, RequestId(10))[0].1, vp8_sample(b"shared"));
    assert_eq!(session.bindings.egress().unwrap().timeline.id(), id);
    let (reply, actions) = session
        .request(authenticated(status(12, "a", "video"), alias.clone()))
        .await;
    assert!(matches!(reply, Message::RequestOk(ref ok) if ok.largest_object().is_some()));
    assert!(actions.is_empty());
    rejected(
        &mut session,
        authenticated(fetch(14, "a"), AuthToken::Delete { alias: 2 }),
        RequestErrorCode::Unauthorized,
    )
    .await;
    unknown_alias(&mut session, authenticated(fetch(16, "a"), alias)).await;
    session.bindings.close().await;
}

#[tokio::test]
async fn rejected_target_registration_cannot_cross_streams_or_be_deleted_elsewhere() {
    let mut session = Session::with_auth(
        AdmissionService::new(
            Arc::new(RequireNativeToken),
            std::sync::Arc::new(server_utils::auth::RequireIdentity),
        ),
        vec![],
    )
    .await;
    rejected(
        &mut session,
        authenticated(fetch(0, "missing"), register(9)),
        RequestErrorCode::DoesNotExist,
    )
    .await;
    let alias = AuthToken::UseAlias { alias: 9 };
    rejected(
        &mut session,
        authenticated(fetch(2, "a"), alias.clone()),
        RequestErrorCode::Unauthorized,
    )
    .await;
    rejected(
        &mut session,
        authenticated(fetch(4, "a"), AuthToken::Delete { alias: 9 }),
        RequestErrorCode::Unauthorized,
    )
    .await;
    rejected(
        &mut session,
        authenticated(fetch(6, "missing"), alias),
        RequestErrorCode::DoesNotExist,
    )
    .await;
    let repeated = authenticated(authenticated(announce(8, "a"), register(2)), register(3));
    rejected(&mut session, repeated, RequestErrorCode::MalformedAuthToken).await;
}

impl AccessPolicy for RequireNativeToken {
    fn evaluate(
        &self,
        request: PolicyInput<'_>,
    ) -> Result<Decision, server_utils::auth::AuthError> {
        match request.action {
            AuthAction::Play(play) => {
                assert_eq!(play.stream.stream_name(), "a");
                assert_eq!(play.options.replay(), stream_types::ReplayPolicy::from(1));
            }
            AuthAction::Publish(publish) => assert_eq!(publish.stream.stream_name(), "a"),
            _ => panic!("unexpected action"),
        }
        Ok(Decision::Allow(Approval {
            attributes: Default::default(),
            ..Default::default()
        }))
    }
}

#[tokio::test]
async fn cancelled_authorization_cannot_publish_even_if_the_decision_is_ready() {
    for finish_first in [true, false] {
        let mut session = Session::new().await;
        let mut pending = super::super::binding::Admissions::default();
        let sid = request_stream(RequestId(0));
        session.engine.handle_bi_stream_data(
            sid,
            &announce(0, "cancel").encode_to_bytes().unwrap(),
            false,
        );
        for event in session.engine.poll().events {
            pending.dispatch(
                &mut session.bindings,
                &mut session.engine,
                Instant::now(),
                event,
            );
        }
        assert_eq!(pending.tasks.len(), 1);
        let decision = if finish_first {
            pending.tasks.join_next().await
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
        let result = if let Some(decision) = decision {
            decision
        } else {
            pending.tasks.join_next().await.unwrap()
        };
        pending.complete(
            &mut session.bindings,
            &mut session.engine,
            Instant::now(),
            result,
        );
        assert!(!session.engine.peer_request_active(RequestId(0)));
        assert!(session.bindings.ingest().is_none());
        assert!(
            session
                .center
                .describe(&StreamIdentifier::new("live".to_owned(), "cancel".to_owned()).unwrap())
                .await
                .is_err()
        );
        session.bindings.close().await;
    }
}

#[tokio::test]
async fn reset_while_center_result_is_waiting_releases_the_unclaimed_publication() {
    let mut session = Session::new().await;
    let mut pending = super::super::binding::Admissions::default();
    let sid = request_stream(RequestId(0));
    session.engine.handle_bi_stream_data(
        sid,
        &announce(0, "cancel").encode_to_bytes().unwrap(),
        false,
    );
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
    assert_eq!(pending.tasks.len(), 1);
    let ready = pending.next().await;
    let stream = StreamIdentifier::new("live".into(), "cancel".into()).unwrap();
    assert!(session.center.describe(&stream).await.is_ok());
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
    pending.complete(
        &mut session.bindings,
        &mut session.engine,
        Instant::now(),
        ready,
    );
    assert!(session.bindings.ingest().is_none());
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while session.center.describe(&stream).await.is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    session.bindings.close().await;
}

#[tokio::test]
async fn pipelined_delete_frees_shared_cache_before_a_faster_registration() {
    // Fill the 1024-byte budget including the 16-byte entry overhead.
    let full = AuthToken::Register {
        alias: 1,
        token_type: 7,
        token_value: Bytes::from(vec![1; 1008]),
    };
    let mut session = Session::with_auth(
        AdmissionService::new(Arc::new(RequireNativeToken), Arc::new(RequireNativeToken)),
        vec![SetupOption::AuthorizationToken(full)],
    )
    .await;
    let mut pending = super::super::binding::Admissions::default();
    for message in [
        authenticated(announce(0, "a"), AuthToken::Delete { alias: 1 }),
        authenticated(announce(2, "a"), register(2)),
    ] {
        let sid = request_stream(message.request_id().unwrap());
        session
            .engine
            .handle_bi_stream_data(sid, &message.encode_to_bytes().unwrap(), false);
        for event in session.engine.poll().events {
            pending.dispatch(
                &mut session.bindings,
                &mut session.engine,
                Instant::now(),
                event,
            );
        }
    }
    // Both wire operations have already committed in receipt order. The
    // later authorization can now finish first without overflowing the cache.
    assert_eq!(pending.tasks.len(), 2);
    let mut decisions = [pending.next().await.unwrap(), pending.next().await.unwrap()];
    decisions.sort_by_key(|(id, ..)| id.0);
    let [delete, register] = decisions;
    pending.complete(
        &mut session.bindings,
        &mut session.engine,
        Instant::now(),
        Ok(register),
    );
    // The later registration may already be preparing its center binding.
    // The earlier DELETE cannot undo it when its own decision arrives.
    assert!(session.engine.poll().actions.is_empty());
    pending.complete(
        &mut session.bindings,
        &mut session.engine,
        Instant::now(),
        Ok(delete),
    );
    while !pending.is_idle() {
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), pending.next())
            .await
            .unwrap();
        pending.complete(
            &mut session.bindings,
            &mut session.engine,
            Instant::now(),
            result,
        );
    }
    assert!(
        !session
            .engine
            .poll()
            .actions
            .iter()
            .any(|a| matches!(a, Action::CloseSession { .. }))
    );
    assert!(matches!(
        session
            .request(authenticated(
                publish(6, "a"),
                AuthToken::UseAlias { alias: 2 }
            ))
            .await
            .0,
        Message::RequestOk(_)
    ));
    unknown_alias(
        &mut session,
        authenticated(announce(8, "a"), AuthToken::UseAlias { alias: 1 }),
    )
    .await;
    session.bindings.close().await;
}

#[tokio::test]
async fn pipelined_alias_users_authorize_independently_from_received_snapshots() {
    let mut session = Session::with_auth(
        AdmissionService::new(Arc::new(RequireNativeToken), Arc::new(RequireNativeToken)),
        vec![],
    )
    .await;
    session
        .request(authenticated(announce(0, "a"), register(1)))
        .await;
    let mut pending = super::super::binding::Admissions::default();
    for message in [
        authenticated(subscribe(2, "a", "video"), register(2)),
        authenticated(subscribe(4, "a", "audio"), AuthToken::UseAlias { alias: 2 }),
        authenticated(status(6, "a", "video"), AuthToken::UseAlias { alias: 2 }),
    ] {
        let sid = request_stream(message.request_id().unwrap());
        session
            .engine
            .handle_bi_stream_data(sid, &message.encode_to_bytes().unwrap(), false);
        for event in session.engine.poll().events {
            pending.dispatch(
                &mut session.bindings,
                &mut session.engine,
                Instant::now(),
                event,
            );
        }
    }
    assert_eq!(pending.tasks.len(), 3);
    while !pending.is_idle() {
        let result = pending.next().await;
        pending.complete(
            &mut session.bindings,
            &mut session.engine,
            Instant::now(),
            result,
        );
    }
    let mut replies = Vec::new();
    for action in session.engine.poll().actions {
        if let Action::WriteStream {
            bytes, stream_id, ..
        } = action
        {
            let msg = Message::decode_exact(bytes).unwrap();
            assert!(
                matches!(msg, Message::SubscribeOk(_) | Message::RequestOk(_)),
                "{msg:?}"
            );
            replies.push(stream_id.index() * 2);
        }
    }
    replies.sort();
    assert_eq!(replies, [2, 4, 6]);
    session.bindings.close().await;
}

#[tokio::test]
async fn reset_during_bind_drops_the_grant_but_keeps_the_wire_registration() {
    let mut session = Session::with_auth(
        AdmissionService::new(Arc::new(RequireNativeToken), Arc::new(RequireNativeToken)),
        vec![],
    )
    .await;
    let mut pending = super::super::binding::Admissions::default();
    let sid = request_stream(RequestId(0));
    let message = authenticated(announce(0, "a"), register(3));
    session
        .engine
        .handle_bi_stream_data(sid, &message.encode_to_bytes().unwrap(), false);
    for event in session.engine.poll().events {
        pending.dispatch(
            &mut session.bindings,
            &mut session.engine,
            Instant::now(),
            event,
        );
    }
    let result = pending.next().await;
    pending.complete(
        &mut session.bindings,
        &mut session.engine,
        Instant::now(),
        result,
    );
    let ready = pending.next().await;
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
    pending.complete(
        &mut session.bindings,
        &mut session.engine,
        Instant::now(),
        ready,
    );
    assert!(session.bindings.ingest().is_none());
    // The cancelled binding may release its publication asynchronously.
    let stream = StreamIdentifier::new("live".into(), "a".into()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while session.center.describe(&stream).await.is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let (reply, _) = session
        .request(authenticated(
            announce(2, "a"),
            AuthToken::UseAlias { alias: 3 },
        ))
        .await;
    assert!(matches!(reply, Message::RequestOk(_)), "{reply:?}");
    assert!(session.bindings.ingest().is_some());
    session.bindings.close().await;
}

#[derive(Debug)]
struct PlayPolicy {
    decisions: std::sync::Mutex<Vec<server_utils::auth::MoqOperation>>,
    fill_deadline: Option<tokio::time::Instant>,
}

impl AccessPolicy for PlayPolicy {
    fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
        use server_utils::auth::MoqOperation;
        let target = input.meta.moq.as_ref().unwrap();
        assert_eq!(target.namespace, [TrackNamespace::YAMS_PREFIX, "live", "a"]);
        self.decisions
            .lock()
            .unwrap()
            .push(target.operation.clone());
        Ok(match &target.operation {
            MoqOperation::Fill { .. } => match self.fill_deadline {
                Some(deadline) => Decision::Allow(Approval {
                    expires_at: Some(deadline),
                    ..Default::default()
                }),
                None => Decision::Deny,
            },
            MoqOperation::Subscribe { .. } => Decision::Allow(Approval::default()),
            _ => Decision::Deny,
        })
    }
}

fn update(id: u64, parameters: Vec<MessageParameter>) -> Message {
    Message::RequestUpdate(RequestUpdateMessage {
        request_id: RequestId(id),
        parameters,
    })
}

fn live_only(id: u64) -> Message {
    let Message::Subscribe(mut req) = subscribe(id, "a", "video") else {
        unreachable!()
    };
    req.parameters
        .retain(|p| !matches!(p, MessageParameter::FillParameters(_)));
    Message::Subscribe(req)
}

fn latest_group() -> MessageParameter {
    MessageParameter::FillParameters(vec![MessageParameter::LocationFilter(
        LocationFilter::RelativeStart { groups: 1 },
    )])
}

fn assert_update_failed(actions: &[Action], parent: RequestId) {
    assert!(
        actions.iter().any(|action| matches!(action,
        Action::WriteStream { stream_id, bytes, fin: true } if *stream_id == request_stream(parent)
            && matches!(Message::decode_exact(bytes.clone()).unwrap(), Message::PublishDone(done)
                if done.status_code == PublishDoneCode::UpdateFailed))),
        "{actions:?}"
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::OpenUniDataStream { .. }))
    );
}

#[tokio::test]
async fn live_permission_does_not_authorize_initial_or_updated_fill_fetch_or_status() {
    use server_utils::auth::{MoqLocationFilter, MoqOperation};
    let policy = Arc::new(PlayPolicy {
        decisions: Default::default(),
        fill_deadline: None,
    });
    let mut session = Session::with_auth(
        AdmissionService::new(Arc::new(RequireNativeToken), policy.clone()),
        vec![],
    )
    .await;
    let publisher = session
        .center
        .publish(CenterPublish::new(
            PublishProtocol::RTMP,
            StreamIdentifier::new("live".into(), "a".into()).unwrap(),
        ))
        .await
        .unwrap();
    rejected(
        &mut session,
        authenticated(subscribe(0, "a", "video"), register(1)),
        RequestErrorCode::Unauthorized,
    )
    .await;
    assert_eq!(
        session
            .center
            .describe(&publisher.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    // A denied fill does not undo the wire registration. The same alias
    // can authorize a narrower retry, but grants no other operation.
    let alias = AuthToken::UseAlias { alias: 1 };
    let (reply, actions) = session
        .request(authenticated(live_only(2), alias.clone()))
        .await;
    assert!(matches!(reply, Message::SubscribeOk(_)));
    assert!(actions.is_empty());
    for request in [fetch(4, "a"), status(6, "a", "video")] {
        rejected(
            &mut session,
            authenticated(request, alias.clone()),
            RequestErrorCode::Unauthorized,
        )
        .await;
    }
    let parent = RequestId(2);
    let (reply, actions) = session
        .exchange(
            Instant::now(),
            request_stream(parent),
            update(8, vec![latest_group()]),
            false,
        )
        .await;
    assert!(
        matches!(reply, Message::RequestError(error) if error.error_code == RequestErrorCode::Unauthorized)
    );
    assert_update_failed(&actions, parent);
    assert!(!session.bindings.egress().unwrap().is_subscribed(parent));
    let subscribe = MoqOperation::Subscribe {
        track: "video".into(),
        filter: MoqLocationFilter::NextObject,
    };
    let fill = MoqOperation::Fill {
        track: "video".into(),
        filter: MoqLocationFilter::RelativeStart { groups: 1 },
    };
    assert_eq!(
        *policy.decisions.lock().unwrap(),
        [
            subscribe.clone(),
            fill.clone(),
            subscribe.clone(),
            MoqOperation::Fetch {
                track: "video".into(),
                filter: MoqLocationFilter::None
            },
            MoqOperation::TrackStatus {
                track: "video".into()
            },
            subscribe,
            fill,
        ]
    );
    session.bindings.close().await;
    publisher.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_fill_grant_shortens_the_live_deadline_and_updates_cannot_extend_it() {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let policy = Arc::new(PlayPolicy {
        decisions: Default::default(),
        fill_deadline: Some(deadline),
    });
    let mut session = Session::with_auth(
        AdmissionService::new(Arc::new(RequireNativeToken), policy),
        vec![],
    )
    .await;
    let publisher = session
        .center
        .publish(CenterPublish::new(
            PublishProtocol::RTMP,
            StreamIdentifier::new("live".into(), "a".into()).unwrap(),
        ))
        .await
        .unwrap();
    let (reply, _) = session
        .request(authenticated(subscribe(0, "a", "video"), register(1)))
        .await;
    assert!(matches!(reply, Message::SubscribeOk(_)));
    assert_eq!(session.bindings.expires_at(), Some(deadline));
    let (reply, _) = session
        .exchange(
            Instant::now(),
            request_stream(RequestId(0)),
            update(2, vec![MessageParameter::Paused(true)]),
            false,
        )
        .await;
    assert!(matches!(reply, Message::RequestOk(_)));
    assert_eq!(session.bindings.expires_at(), Some(deadline));
    tokio::time::advance(Duration::from_secs(10)).await;
    session.inject(vp8(1, b"expired"));
    let actions = session.engine.poll().actions;
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::WriteStream { fin: true, bytes, .. }
        if matches!(Message::decode_exact(bytes.clone()).unwrap(), Message::PublishDone(done)
            if done.status_code == PublishDoneCode::ExpiredAuthToken)))
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::OpenUniDataStream { .. }))
    );
    session.bindings.close().await;
    publisher.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn eof_waits_for_authorized_updates_per_alias_and_never_outlives_the_grant() {
    for expire in [false, true] {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let policy = Arc::new(PlayPolicy {
            decisions: Default::default(),
            fill_deadline: Some(deadline),
        });
        let mut session = Session::with_auth(
            AdmissionService::new(Arc::new(RequireNativeToken), policy),
            vec![],
        )
        .await;
        let publisher = session
            .center
            .publish(CenterPublish::new(
                PublishProtocol::RTMP,
                StreamIdentifier::new("live".into(), "a".into()).unwrap(),
            ))
            .await
            .unwrap();
        for (id, name, token) in [
            (0, "video", register(1)),
            (2, "catalog", AuthToken::UseAlias { alias: 1 }),
        ] {
            let (reply, _) = session
                .request(authenticated(subscribe(id, "a", name), token))
                .await;
            assert!(matches!(reply, Message::SubscribeOk(_)));
        }
        let parent = RequestId(0);
        let sid = request_stream(parent);
        let mut pending = super::super::binding::Admissions::default();
        for message in [
            update(4, vec![MessageParameter::Paused(true)]),
            update(6, vec![MessageParameter::Paused(false)]),
        ] {
            session
                .engine
                .handle_bi_stream_data(sid, &message.encode_to_bytes().unwrap(), false);
        }
        for event in session.engine.poll().events {
            pending.dispatch(
                &mut session.bindings,
                &mut session.engine,
                Instant::now(),
                event,
            );
        }
        assert!(session.engine.has_pending_update(parent));
        assert_eq!(pending.tasks.len(), 1);
        let grant = pending.next().await;
        // The decision is ready but has not yet committed when EOF wins.
        publisher.close().await.unwrap();
        session.drain_source().await;
        let poll = session.engine.poll();
        assert!(
            matches!(poll.actions.as_slice(), [
            Action::WriteStream { stream_id, bytes, fin: true }
        ] if *stream_id == request_stream(RequestId(2))
            && matches!(Message::decode_exact(bytes.clone()).unwrap(), Message::PublishDone(done)
                if done.status_code == PublishDoneCode::TrackEnded)),
            "{poll:?}"
        );
        assert!(session.bindings.egress().unwrap().is_subscribed(parent));
        if expire {
            tokio::time::advance(Duration::from_secs(10)).await;
            assert_eq!(session.bindings.expires_at(), Some(deadline));
            session
                .bindings
                .finish_egress(&mut session.engine, PublishDoneCode::ExpiredAuthToken);
        }
        pending.complete(
            &mut session.bindings,
            &mut session.engine,
            Instant::now(),
            grant,
        );
        let mut poll = session.engine.poll();
        if !expire {
            assert!(matches!(poll.actions.as_slice(), [
                Action::WriteStream { stream_id, bytes, fin: false }
            ] if *stream_id == sid && matches!(Message::decode_exact(bytes.clone()).unwrap(), Message::RequestOk(_))));
            assert!(session.engine.update_active(parent, RequestId(6)));
            assert_eq!(poll.events.len(), 1);
            session
                .bindings
                .handle_event(
                    &mut session.engine,
                    Instant::now(),
                    poll.events.pop().unwrap(),
                )
                .await;
            poll = session.engine.poll();
            let Action::WriteStream {
                stream_id,
                bytes,
                fin: false,
            } = poll.actions.remove(0)
            else {
                panic!("the last update must complete before PUBLISH_DONE");
            };
            assert_eq!(stream_id, sid);
            assert!(matches!(
                Message::decode_exact(bytes).unwrap(),
                Message::RequestOk(_)
            ));
        }
        let expected = if expire {
            PublishDoneCode::ExpiredAuthToken
        } else {
            PublishDoneCode::TrackEnded
        };
        assert!(
            matches!(poll.actions.as_slice(), [
            Action::WriteStream { stream_id, bytes, fin: true }
        ] if *stream_id == sid && matches!(Message::decode_exact(bytes.clone()).unwrap(), Message::PublishDone(done)
            if done.status_code == expected)),
            "{poll:?}"
        );
        assert!(!session.bindings.egress().unwrap().is_subscribed(parent));
        assert!(pending.is_idle());
        session.bindings.close().await;
    }
}

#[tokio::test]
async fn a_pipelined_update_can_fill_the_last_group_of_an_already_ended_source() {
    let mut session = Session::new().await;
    let publisher = session
        .center
        .publish(CenterPublish::new(
            PublishProtocol::RTMP,
            StreamIdentifier::new("live".into(), "a".into()).unwrap(),
        ))
        .await
        .unwrap();
    let Message::Subscribe(mut initial) = live_only(0) else {
        unreachable!()
    };
    initial.parameters.push(MessageParameter::Paused(true));
    session.request(Message::Subscribe(initial)).await;
    session.inject(vp8(1, b"tail"));
    publisher.close().await.unwrap();
    session.drain_source().await;
    session.engine.poll();

    // The video request and its update may both arrive before authorization
    // completes, even after EOF has been committed on the earlier alias.
    let parent = RequestId(2);
    let sid = request_stream(parent);
    for message in [live_only(2), update(4, vec![latest_group()])] {
        session
            .engine
            .handle_bi_stream_data(sid, &message.encode_to_bytes().unwrap(), false);
    }
    let mut poll = session.engine.poll();
    assert_eq!(poll.events.len(), 1);
    session
        .bindings
        .handle_event(
            &mut session.engine,
            Instant::now(),
            poll.events.pop().unwrap(),
        )
        .await;
    let mut accepted = session.engine.poll();
    assert!(accepted.actions.iter().any(|a| matches!(a, Action::WriteStream {
        stream_id, bytes, fin: false
    } if *stream_id == sid && matches!(Message::decode_exact(bytes.clone()).unwrap(), Message::SubscribeOk(_)))));
    assert!(
        !accepted
            .actions
            .iter()
            .any(|a| matches!(a, Action::WriteStream { fin: true, .. }))
    );
    assert!(session.engine.update_active(parent, RequestId(4)));
    assert_eq!(accepted.events.len(), 1);
    session
        .bindings
        .handle_event(
            &mut session.engine,
            Instant::now(),
            accepted.events.pop().unwrap(),
        )
        .await;
    let actions = session.engine.poll().actions;
    let [
        Action::WriteStream {
            stream_id,
            bytes,
            fin: false,
        },
        Action::OpenUniDataStream { .. },
    ] = actions.as_slice()
    else {
        panic!("the update response and counted fill must precede PUBLISH_DONE: {actions:?}");
    };
    assert_eq!(*stream_id, sid);
    let Message::RequestOk(ok) = Message::decode_exact(bytes.clone()).unwrap() else {
        panic!("missing update response")
    };
    assert_eq!(
        fetched(&actions, RequestId(4)),
        [(ok.largest_object().unwrap(), vp8_sample(b"tail"))]
    );
    assert_eq!(
        fetch_records(&actions, RequestId(4)).last(),
        Some(&FetchObjectRecord::EndOfTrack)
    );
    assert!(!session.bindings.egress().unwrap().is_subscribed(parent));
    session.bindings.close().await;
}

#[tokio::test]
async fn pause_is_sticky_fill_is_not_and_an_update_fill_uses_its_own_id() {
    let mut session = Session::new().await;
    let publisher = session
        .center
        .publish(CenterPublish::new(
            PublishProtocol::RTMP,
            StreamIdentifier::new("live".into(), "a".into()).unwrap(),
        ))
        .await
        .unwrap();
    let Message::Subscribe(mut initial) = subscribe(0, "a", "video") else {
        unreachable!()
    };
    initial.parameters.push(MessageParameter::Paused(true));
    let (reply, actions) = session.request(Message::Subscribe(initial)).await;
    assert!(matches!(reply, Message::SubscribeOk(_)) && actions.is_empty());
    let sid = request_stream(RequestId(0));
    session.inject(vp8(1, b"while paused"));
    assert!(session.engine.poll().actions.is_empty());
    let (reply, actions) = session
        .exchange(Instant::now(), sid, update(2, vec![latest_group()]), false)
        .await;
    assert!(matches!(reply, Message::RequestOk(_)) && actions.is_empty());
    let (reply, actions) = session
        .exchange(
            Instant::now(),
            sid,
            update(4, vec![MessageParameter::Paused(false)]),
            false,
        )
        .await;
    assert!(matches!(reply, Message::RequestOk(_)) && actions.is_empty());
    let (reply, actions) = session
        .exchange(Instant::now(), sid, update(6, vec![latest_group()]), false)
        .await;
    let Message::RequestOk(reply) = reply else {
        panic!("missing update acknowledgment")
    };
    assert_eq!(
        fetched(&actions, RequestId(6)),
        [(reply.largest_object().unwrap(), vp8_sample(b"while paused"))]
    );
    assert_eq!(actions.len(), 1);
    session.inject(vp8(2, b"live"));
    let actions = session.engine.poll().actions;
    assert!(matches!(actions.as_slice(), [
        Action::OpenUniDataStream { context: OutboundUniContext::Subgroup { key, .. }, .. }
    ] if key.group_id > reply.largest_object().unwrap().group));
    session.bindings.close().await;
    publisher.close().await.unwrap();
}

#[tokio::test]
async fn updating_a_bounded_subscription_cannot_expand_its_authorized_range() {
    let mut session = Session::new().await;
    let publisher = session
        .center
        .publish(CenterPublish::new(
            PublishProtocol::RTMP,
            StreamIdentifier::new("live".into(), "a".into()).unwrap(),
        ))
        .await
        .unwrap();
    let Message::Subscribe(mut initial) = live_only(0) else {
        unreachable!()
    };
    initial.parameters = vec![MessageParameter::LocationFilter(
        LocationFilter::AbsoluteGroupRange {
            start: Location::ZERO,
            end_group: GroupId(3),
        },
    )];
    let (reply, _) = session.request(Message::Subscribe(initial)).await;
    assert!(matches!(reply, Message::SubscribeOk(_)));
    let sid = request_stream(RequestId(0));
    let (reply, _) = session
        .exchange(
            Instant::now(),
            sid,
            update(
                2,
                vec![MessageParameter::LocationFilter(
                    LocationFilter::AbsoluteRange {
                        start: Location::ZERO,
                        end: Location::ZERO,
                    },
                )],
            ),
            false,
        )
        .await;
    assert!(matches!(reply, Message::RequestOk(_)));
    let (reply, actions) = session
        .exchange(
            Instant::now(),
            sid,
            update(
                4,
                vec![MessageParameter::LocationFilter(LocationFilter::None)],
            ),
            false,
        )
        .await;
    assert!(
        matches!(reply, Message::RequestError(error) if error.error_code == RequestErrorCode::Unauthorized)
    );
    assert_update_failed(&actions, RequestId(0));
    assert!(
        !session
            .bindings
            .egress()
            .unwrap()
            .is_subscribed(RequestId(0))
    );
    session.bindings.close().await;
    publisher.close().await.unwrap();
}
