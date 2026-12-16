use std::{sync::Arc, time::Instant};

use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use moq_adapter::egress::MoqStandardTrackKind;
use moq_formats::{
    primitives::{
        FullTrackName, GroupId, Location, MoqtVersion, ObjectId, RequestId, TrackAlias,
        TrackNamespace,
    },
    transport::{
        data_streams::{FetchHeader, FetchObjectRecord, UniStreamHeader},
        error_codes::RequestErrorCode,
        messages::{
            ControlStreamMessage, FetchMode, FetchRequest, PublishNamespaceRequest, PublishRequest,
            RequestStreamMessage as Message, SetupMessage, SubscribeRequest,
        },
        params::{AuthToken, GroupOrder, MessageParameter, SetupOption},
    },
};
use moq_proto::moqt_engine::{
    MoqtEngineConfig, MoqtSessionEngine, MoqtSessionEvent, MoqtTransportAction as Action,
    OutboundUniContext,
};
use quinn_proto::{Dir, Side, StreamId};
use server_utils::auth::{
    AccessPolicy, Action as AuthAction, AdmissionService, Approval, AuthCredential, AuthError,
    AuthFuture, AuthProtocol, AuthRequest, Authenticator, Decision, Identity, PolicyInput,
};
use stream_center::{
    events::PublishRequest as CenterPublish,
    gop::MediaFrame,
    stream_center::{StreamCenter, StreamCenterHandle},
    stream_source::PublishProtocol,
};
use stream_types::StreamIdentifier;
use tokio_util::bytes::Bytes;
use wire_codec::{ByteReader, WireDecode, WireEncode};

use super::binding::SessionBindings;

struct Session {
    center: StreamCenterHandle,
    engine: MoqtSessionEngine,
    bindings: SessionBindings,
}

impl Session {
    async fn new() -> Self {
        Self::with_auth(
            server_utils::auth::AdmissionService::local_development(),
            vec![],
        )
        .await
    }

    async fn with_auth(auth: AdmissionService, options: Vec<SetupOption>) -> Self {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        tokio::spawn(async move { center.run().await.unwrap() });
        let mut bindings =
            SessionBindings::new("127.0.0.1:55000".parse().unwrap(), handle.clone(), auth);
        let mut engine = MoqtSessionEngine::try_new(
            Instant::now(),
            MoqtVersion::V1,
            MoqtEngineConfig {
                max_auth_token_cache_size: 1024,
                ..Default::default()
            },
        )
        .unwrap();
        let setup = ControlStreamMessage::Setup(SetupMessage { options });
        engine.handle_bi_stream_data(
            StreamId::new(Side::Client, Dir::Bi, 0),
            &setup.encode_to_bytes().unwrap(),
            false,
        );
        for event in engine.poll().events {
            bindings
                .handle_event(&mut engine, Instant::now(), event)
                .await;
        }
        assert!(engine.is_setup_completed());
        Self {
            engine,
            bindings,
            center: handle,
        }
    }

    async fn request(&mut self, request: Message) -> (Message, Vec<Action>) {
        let request_id = request.request_id();
        let sid = StreamId::new(Side::Client, Dir::Bi, request_id.0 / 2 + 1);
        self.engine
            .handle_bi_stream_data(sid, &request.encode_to_bytes().unwrap(), false);
        for event in self.engine.poll().events {
            self.bindings
                .handle_event(&mut self.engine, Instant::now(), event)
                .await;
        }
        let mut actions = self.engine.poll().actions;
        let pos = actions
            .iter()
            .position(|a| matches!(a, Action::WriteStream { stream_id, .. } if *stream_id == sid))
            .expect("reply on request stream");
        let Action::WriteStream { bytes, fin, .. } = actions.remove(pos) else {
            unreachable!()
        };
        let reply = Message::decode_exact(bytes).unwrap();
        assert_eq!(reply.request_id(), request_id);
        if matches!(reply, Message::RequestError(_)) {
            assert!(fin);
        }
        (reply, actions)
    }
}

fn track(stream: &str, name: &str) -> FullTrackName {
    FullTrackName::new(TrackNamespace::from_yams_stream("live", stream), name)
}

fn vp8(ms: u64, payload: &'static [u8]) -> MediaFrame {
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(ms),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from_static(payload),
        },
    }
}

fn subscribe(id: u64, stream: &str, name: &str) -> Message {
    Message::Subscribe(SubscribeRequest {
        request_id: RequestId(id),
        track: track(stream, name),
        parameters: vec![],
    })
}

fn fetch(id: u64, stream: &str) -> Message {
    Message::Fetch(FetchRequest {
        request_id: RequestId(id),
        subscriber_priority: Default::default(),
        group_order: GroupOrder::Ascending,
        mode: FetchMode::Standalone {
            track: track(stream, "video"),
            start: Location::ZERO,
            end: Location {
                group: GroupId(3),
                object: ObjectId(0),
            },
        },
        parameters: vec![],
    })
}

fn announce(id: u64, stream: &str) -> Message {
    Message::PublishNamespace(PublishNamespaceRequest {
        request_id: RequestId(id),
        namespace: TrackNamespace::from_yams_stream("live", stream),
        parameters: vec![],
    })
}

fn publish(id: u64, stream: &str) -> Message {
    Message::Publish(PublishRequest {
        request_id: RequestId(id),
        track: track(stream, "video"),
        track_alias: TrackAlias(7),
        group_order: GroupOrder::Ascending,
        largest_location: None,
        forward: true,
        parameters: vec![],
    })
}

#[tokio::test]
async fn first_success_pins_the_connection_for_both_directions() {
    let mut session = Session::new().await;
    // A failed request must not pin the session to "missing".
    assert!(matches!(
        session.request(subscribe(0, "missing", "video")).await.0,
        Message::RequestError(_)
    ));
    assert!(matches!(
        session.request(announce(2, "a")).await.0,
        Message::RequestOk(_)
    ));
    assert!(matches!(
        session.request(subscribe(4, "a", "video")).await.0,
        Message::SubscribeOk(_)
    ));
    for request in [
        publish(6, "b"),
        announce(8, "b"),
        subscribe(10, "b", "audio"),
        fetch(12, "b"),
    ] {
        let (reply, extra) = session.request(request).await;
        let Message::RequestError(err) = reply else {
            panic!("unexpected response {reply:?}")
        };
        assert_eq!(err.error_code, RequestErrorCode::NotSupported);
        assert!(
            extra.is_empty(),
            "rejected requests must not enqueue any data: {extra:?}"
        );
    }
    // The rejected PUBLISH did not consume the alias.
    assert!(matches!(
        session.request(publish(14, "a")).await.0,
        Message::PublishOk(_)
    ));
    session.bindings.close().await;
    let id = StreamIdentifier::new("live".into(), "a".into()).unwrap();
    assert!(session.center.describe(&id).await.is_err());
}

#[tokio::test]
async fn second_track_and_fetch_dispatch_queued_video_and_finish_groups() {
    for follow_up in [subscribe(2, "a", "audio"), fetch(2, "a")] {
        let mut session = Session::new().await;
        let id = StreamIdentifier::new("live".to_owned(), "a".to_owned()).unwrap();
        let publisher = session
            .center
            .publish(CenterPublish::new(PublishProtocol::RTMP, id))
            .await
            .unwrap();
        let (Message::SubscribeOk(sub), _) = session.request(subscribe(0, "a", "video")).await
        else {
            panic!("expected video subscription")
        };
        for ms in [10, 20] {
            publisher.send(vp8(ms, b"test")).await.unwrap();
        }
        // Force all accepted frames into the receiver before handling the next request.
        publisher.close().await.unwrap();
        let (reply, actions) = session.request(follow_up).await;
        assert!(matches!(
            reply,
            Message::SubscribeOk(_) | Message::FetchOk(_)
        ));
        let mut groups = Vec::new();
        for action in actions {
            if let Action::OpenUniDataStream { context, .. } = action
                && let OutboundUniContext::Subgroup {
                    key,
                    track_kind: MoqStandardTrackKind::Video,
                    ..
                } = &context
            {
                assert_eq!(key.track_alias, sub.track_alias);
                groups.push(key.group_id);
                session.engine.register_opened_uni_stream(
                    &context,
                    StreamId::new(Side::Server, Dir::Uni, key.group_id.0),
                );
            }
        }
        assert_eq!(groups, [GroupId(0), GroupId(1)]);
        let first = StreamId::new(Side::Server, Dir::Uni, 0);
        assert!(session.engine.poll().actions.iter().any(
            |a| matches!(a, Action::WriteStream { stream_id, fin: true, .. } if *stream_id == first)
        ));
        session.bindings.close().await;
    }
}

#[tokio::test]
async fn group_end_reaches_the_alias_after_its_last_subscriber_cancels() {
    let mut session = Session::new().await;
    assert!(matches!(
        session.request(announce(0, "a")).await.0,
        Message::RequestOk(_)
    ));
    assert!(matches!(
        session.request(subscribe(2, "a", "video")).await.0,
        Message::SubscribeOk(_)
    ));
    session
        .bindings
        .dispatch_batch(&mut session.engine, vp8(10, b"first"))
        .unwrap();
    let Action::OpenUniDataStream { context, .. } = session.engine.poll().actions.pop().unwrap()
    else {
        panic!("expected video subgroup");
    };
    let sid = StreamId::new(Side::Server, Dir::Uni, 0);
    session.engine.register_opened_uni_stream(&context, sid);
    session
        .engine
        .handle_bi_stream_data(StreamId::new(Side::Client, Dir::Bi, 2), &[], true);
    for event in session.engine.poll().events {
        session
            .bindings
            .handle_event(&mut session.engine, Instant::now(), event)
            .await;
    }
    assert!(
        !session
            .bindings
            .egress()
            .unwrap()
            .is_subscribed(RequestId(2))
    );
    session
        .bindings
        .dispatch_batch(&mut session.engine, vp8(20, b"next"))
        .unwrap();
    assert!(matches!(
        session.engine.poll().actions.as_slice(),
        [Action::WriteStream {stream_id, fin: true, ..}] if *stream_id == sid
    ));
    session.bindings.close().await;
}

#[tokio::test]
async fn retired_subscriber_cannot_publish_into_its_own_cached_generation() {
    let mut session = Session::new().await;
    let id = StreamIdentifier::new("live".to_owned(), "a".to_owned()).unwrap();
    let publisher = session
        .center
        .publish(CenterPublish::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    assert!(matches!(
        session.request(subscribe(0, "a", "video")).await.0,
        Message::SubscribeOk(_)
    ));
    let first = publisher.key().clone();
    publisher.send(vp8(10, b"original")).await.unwrap();
    publisher.close().await.unwrap();
    // The old subscription can still have queued objects. It cannot own a different source.
    let (reply, actions) = session.request(publish(2, "a")).await;
    assert!(matches!(reply, Message::RequestError(_)));
    assert!(actions.is_empty());
    let replacement = session
        .center
        .publish(CenterPublish::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    assert_ne!(*replacement.key(), first);
    replacement.send(vp8(10, b"replacement")).await.unwrap();
    let (reply, actions) = session.request(fetch(4, "a")).await;
    assert!(matches!(reply, Message::FetchOk(_)));
    let fetch_bytes = actions
        .into_iter()
        .find_map(|action| match action {
            Action::OpenUniDataStream {
                context:
                    OutboundUniContext::Fetch {
                        request_id: RequestId(4),
                        ..
                    },
                initial_bytes,
                fin: true,
            } => Some(initial_bytes),
            _ => None,
        })
        .expect("fetch stream for the original subscription");
    let mut reader = ByteReader::new(fetch_bytes);
    assert_eq!(
        UniStreamHeader::decode(&mut reader).unwrap(),
        UniStreamHeader::Fetch(FetchHeader {
            request_id: RequestId(4)
        })
    );
    let record = FetchObjectRecord::decode(&mut reader).unwrap();
    assert_eq!(&record.payload[..], b"original");
    assert_eq!(reader.remaining(), 0);
    assert_eq!(
        session
            .bindings
            .egress()
            .unwrap()
            .subscription
            .publication(),
        &first
    );
    assert!(
        session
            .center
            .describe(&id)
            .await
            .unwrap()
            .subscribers
            .is_empty()
    );
    session.bindings.close().await;
    assert_eq!(
        session
            .center
            .describe(&id)
            .await
            .unwrap()
            .snapshot
            .publication_id,
        replacement.id()
    );
    replacement.close().await.unwrap();
}

#[tokio::test]
async fn aliases_and_fetch_share_the_original_publication_after_one_alias_is_cancelled() {
    let mut session = Session::new().await;
    assert!(matches!(
        session.request(announce(0, "a")).await.0,
        Message::RequestOk(_)
    ));
    let key = session.bindings.ingest().unwrap().publication.key().clone();
    for request in [subscribe(2, "a", "video"), subscribe(4, "a", "audio")] {
        assert!(matches!(
            session.request(request).await.0,
            Message::SubscribeOk(_)
        ));
    }
    let first = session.bindings.egress().unwrap().subscription.id();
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
    assert!(matches!(
        session.request(fetch(6, "a")).await.0,
        Message::FetchOk(_)
    ));
    let egress = session.bindings.egress().unwrap();
    assert!(!egress.is_subscribed(RequestId(2)));
    assert!(egress.is_subscribed(RequestId(4)));
    assert_eq!(egress.subscription.publication(), &key);
    assert_eq!(egress.subscription.id(), first);
    let desc = session.center.describe(&key.stream_id).await.unwrap();
    assert_eq!(desc.subscribers.len(), 1);
    assert!(desc.subscribers.contains_key(&first));
    session.bindings.close().await;
    assert!(session.center.describe(&key.stream_id).await.is_err());
}

#[derive(Debug)]
struct RequireNativeToken;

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

async fn rejected(session: &mut Session, message: Message, code: RequestErrorCode) {
    let (reply, actions) = session.request(message).await;
    let Message::RequestError(err) = reply else {
        panic!("unexpected response {reply:?}")
    };
    assert_eq!(err.error_code, code);
    assert!(!err.reason_phrase.contains("PRIVATE"));
    assert!(actions.is_empty(), "unauthorized request dispatched data");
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
    request.namespace = TrackNamespace::new(vec!["bad".to_owned()]).unwrap();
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
        let mut pending = super::binding::Admissions::default();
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
        pending.complete(&mut session.bindings, &mut session.engine, result);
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
    let mut pending = super::binding::Admissions::default();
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
    pending.complete(&mut session.bindings, &mut session.engine, decision);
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
    pending.complete(&mut session.bindings, &mut session.engine, ready);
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
    let mut pending = super::binding::Admissions::default();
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
    pending.complete(&mut session.bindings, &mut session.engine, Ok(register));
    assert!(pending.tasks.is_empty());
    assert!(session.engine.poll().actions.is_empty());
    pending.complete(&mut session.bindings, &mut session.engine, Ok(delete));
    while !pending.is_idle() {
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), pending.next())
            .await
            .unwrap();
        pending.complete(&mut session.bindings, &mut session.engine, result);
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
    let mut pending = super::binding::Admissions::default();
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
        pending.complete(&mut session.bindings, &mut session.engine, result);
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
    let mut pending = super::binding::Admissions::default();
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
    pending.complete(&mut session.bindings, &mut session.engine, result);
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
    pending.complete(&mut session.bindings, &mut session.engine, ready);
    rejected(
        &mut session,
        authenticated(announce(2, "a"), AuthToken::UseAlias { alias: 3 }),
        RequestErrorCode::UnknownAuthTokenAlias,
    )
    .await;
    session.bindings.close().await;
}

#[tokio::test]
async fn draining_egress_serves_second_rtt_media_subscribes_and_rejects_new_bindings_with_going_away()
 {
    let mut session = Session::new().await;
    let id = StreamIdentifier::new("live".to_owned(), "a".to_owned()).unwrap();
    let publisher = session
        .center
        .publish(CenterPublish::new(PublishProtocol::RTMP, id))
        .await
        .unwrap();
    publisher
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(codec_common::video::VideoConfig::Vp8(Default::default())),
            layer_id: None,
        })
        .await
        .unwrap();
    publisher
        .send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: codec_common::audio::AudioFormat {
                sample_rate: codec_common::audio::SampleRate::Hz48000,
                sample_format: codec_common::audio::SampleFormat::S16,
                channels: codec_common::audio::ChannelLayout::Stereo,
            },
            config: Box::new(codec_common::audio::AudioConfig::Opus(Default::default())),
        })
        .await
        .unwrap();
    publisher.send(vp8(0, b"gop0")).await.unwrap();
    publisher
        .send(MediaFrame::Audio {
            frame_info: codec_common::audio::AudioFrameInfo::new(
                codec_common::audio::AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                codec_common::audio::SampleRate::Hz48000,
                codec_common::audio::SampleFormat::S16,
                codec_common::audio::ChannelLayout::Stereo,
                20_000_000,
            ),
            payload: Bytes::from_static(b"\x84\xff\xfe"),
        })
        .await
        .unwrap();

    // RTT 1: subscriber only subscribes to "catalog" before the short 1-GOP upstream closes!
    let (cat_reply, cat_actions) = session.request(subscribe(0, "a", "catalog")).await;
    assert!(matches!(cat_reply, Message::SubscribeOk(_)));
    for action in cat_actions {
        if let Action::OpenUniDataStream { context, .. } = action {
            session
                .engine
                .register_opened_uni_stream(&context, StreamId::new(Side::Server, Dir::Uni, 0));
        }
    }

    // Upstream closes immediately after the single GOP; drain buffered frames into Egress and mark ended.
    publisher.close().await.unwrap();
    while let Some(frame) = session
        .bindings
        .receivers()
        .1
        .and_then(|rx| rx.subscription.try_recv().ok().flatten())
    {
        session
            .bindings
            .dispatch_batch(&mut session.engine, frame)
            .unwrap();
    }
    session.bindings.mark_egress_ended(&mut session.engine);
    assert!(session.bindings.is_egress_draining());
    let _ = session.engine.poll();

    // RTT 2: "video" and "audio" SUBSCRIBEs against the draining egress must be served from
    // cached GOPs and immediately have their subgroup streams finished with FIN!
    for (req_id, track_name, expected_kind, uni_index) in [
        (2, "video", MoqStandardTrackKind::Video, 1),
        (4, "audio", MoqStandardTrackKind::Audio, 2),
    ] {
        let (reply, actions) = session.request(subscribe(req_id, "a", track_name)).await;
        assert!(matches!(reply, Message::SubscribeOk(_)), "{reply:?}");
        let mut opened_fin = false;
        let sid = StreamId::new(Side::Server, Dir::Uni, uni_index);
        for action in actions {
            if let Action::OpenUniDataStream {
                context,
                fin,
                initial_bytes,
            } = action
                && let OutboundUniContext::Subgroup { track_kind, .. } = &context
            {
                assert_eq!(*track_kind, expected_kind);
                assert!(!initial_bytes.is_empty());
                opened_fin = fin;
                session.engine.register_opened_uni_stream(&context, sid);
            }
        }
        let follow_up_fin = session.engine.poll().actions.into_iter().any(
            |a| matches!(a, Action::WriteStream { stream_id, fin: true, .. } if stream_id == sid),
        );
        assert!(
            opened_fin || follow_up_fin,
            "2nd-RTT {track_name} subgroup on draining egress must immediately carry FIN"
        );
    }

    // New stream or publish bindings while draining must be rejected with GoingAway.
    let (other_sub, _) = session.request(subscribe(6, "other", "video")).await;
    assert!(
        matches!(other_sub, Message::RequestError(err) if err.error_code == RequestErrorCode::GoingAway)
    );
    let (pub_reply, _) = session.request(publish(8, "a")).await;
    assert!(
        matches!(pub_reply, Message::RequestError(err) if err.error_code == RequestErrorCode::GoingAway)
    );
    session.bindings.close().await;
}
