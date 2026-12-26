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

#[tokio::test]
async fn center_rejections_hide_stream_keys_and_sample_client_and_internal_failures_separately() {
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
            RequestErrorCode::TrackDoesNotExist,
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
    rejected(
        &mut session,
        announce(6, "PRIVATE"),
        RequestErrorCode::InternalError,
    )
    .await;
    publication.close().await.unwrap();

    // A rejection must not pin the request alias or publication.
    assert!(matches!(
        session.request(announce(8, "other")).await.0,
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
        Message::PublishOk(_)
    ));
    let mut other = Session::new().await;
    rejected(
        &mut other,
        authenticated(announce(0, "a"), alias),
        RequestErrorCode::UnknownAuthTokenAlias,
    )
    .await;
}

#[tokio::test]
async fn shared_playback_and_joining_fetch_reauthorize_the_active_subscription() {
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
    let id = session.bindings.egress().unwrap().subscription.id();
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
    let join = |id, mode| {
        Message::Fetch(FetchRequest {
            request_id: RequestId(id),
            subscriber_priority: Default::default(),
            group_order: GroupOrder::Ascending,
            mode,
            parameters: vec![],
        })
    };
    let relative = FetchMode::RelativeJoining {
        joining_request_id: RequestId(2),
        joining_start_offset: 0,
    };
    let absolute = FetchMode::AbsoluteJoining {
        joining_request_id: RequestId(2),
        joining_start_group: GroupId(0),
    };
    rejected(
        &mut session,
        join(8, relative.clone()),
        RequestErrorCode::Unauthorized,
    )
    .await;
    assert!(matches!(
        session
            .request(authenticated(join(10, absolute), alias.clone()))
            .await
            .0,
        Message::FetchOk(_)
    ));
    assert_eq!(session.bindings.egress().unwrap().subscription.id(), id);
    session
        .bindings
        .handle_event(
            &mut session.engine,
            Instant::now(),
            MoqtSessionEvent::RequestCancelled {
                request_id: RequestId(2),
            },
        )
        .await;
    rejected(
        &mut session,
        authenticated(join(12, relative), alias.clone()),
        RequestErrorCode::InvalidJoiningRequestId,
    )
    .await;
    rejected(
        &mut session,
        authenticated(fetch(14, "a"), AuthToken::Delete { alias: 2 }),
        RequestErrorCode::Unauthorized,
    )
    .await;
    rejected(
        &mut session,
        authenticated(fetch(16, "a"), alias),
        RequestErrorCode::UnknownAuthTokenAlias,
    )
    .await;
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
        RequestErrorCode::TrackDoesNotExist,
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
        RequestErrorCode::TrackDoesNotExist,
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
        let sid = StreamId::new(Side::Client, Dir::Bi, 1);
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
        session.engine.handle_bi_stream_data(sid, &[], true);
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
async fn fin_while_center_result_is_waiting_releases_the_unclaimed_publication() {
    let mut session = Session::new().await;
    let mut pending = super::super::binding::Admissions::default();
    let sid = StreamId::new(Side::Client, Dir::Bi, 1);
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
    session.engine.handle_bi_stream_data(sid, &[], true);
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
        let sid = StreamId::new(Side::Client, Dir::Bi, message.request_id().0 / 2 + 1);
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
    // Keep both authorizations concurrent, then force the later result to win
    // the race. It cannot publish or charge the cache before DELETE commits.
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
    assert!(pending.tasks.is_empty());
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
    rejected(
        &mut session,
        authenticated(announce(4, "a"), AuthToken::UseAlias { alias: 1 }),
        RequestErrorCode::UnknownAuthTokenAlias,
    )
    .await;
    assert!(matches!(
        session
            .request(authenticated(
                publish(6, "a"),
                AuthToken::UseAlias { alias: 2 }
            ))
            .await
            .0,
        Message::PublishOk(_)
    ));
    session.bindings.close().await;
}

#[tokio::test]
async fn pipelined_alias_and_join_wait_for_their_parent() {
    let mut session = Session::with_auth(
        AdmissionService::new(Arc::new(RequireNativeToken), Arc::new(RequireNativeToken)),
        vec![],
    )
    .await;
    session
        .request(authenticated(announce(0, "a"), register(1)))
        .await;
    let mut pending = super::super::binding::Admissions::default();
    let mut joining = fetch(6, "a");
    let Message::Fetch(req) = &mut joining else {
        unreachable!()
    };
    req.mode = FetchMode::RelativeJoining {
        joining_request_id: RequestId(2),
        joining_start_offset: 0,
    };
    for message in [
        authenticated(subscribe(2, "a", "video"), register(2)),
        authenticated(subscribe(4, "a", "audio"), AuthToken::UseAlias { alias: 2 }),
        authenticated(
            joining,
            AuthToken::UseValue {
                token_type: 7,
                token_value: Bytes::from_static(b"\xffPRIVATE"),
            },
        ),
    ] {
        let id = message.request_id();
        let sid = StreamId::new(Side::Client, Dir::Bi, id.0 / 2 + 1);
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
    assert_eq!(pending.tasks.len(), 1);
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
        if let Action::WriteStream { bytes, .. } = action {
            let msg = Message::decode_exact(bytes).unwrap();
            assert!(
                matches!(msg, Message::SubscribeOk(_) | Message::FetchOk(_)),
                "{msg:?}"
            );
            replies.push(msg.request_id().0);
        }
    }
    replies.sort();
    assert_eq!(replies, [2, 4, 6]);
    session.bindings.close().await;
}

#[tokio::test]
async fn fin_during_bind_does_not_install_registered_alias() {
    let mut session = Session::with_auth(
        AdmissionService::new(Arc::new(RequireNativeToken), Arc::new(RequireNativeToken)),
        vec![],
    )
    .await;
    let mut pending = super::super::binding::Admissions::default();
    let sid = StreamId::new(Side::Client, Dir::Bi, 1);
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
    session.engine.handle_bi_stream_data(sid, &[], true);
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
    rejected(
        &mut session,
        authenticated(announce(2, "a"), AuthToken::UseAlias { alias: 3 }),
        RequestErrorCode::UnknownAuthTokenAlias,
    )
    .await;
    session.bindings.close().await;
}
