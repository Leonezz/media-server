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

fn vp8_sample(payload: &[u8]) -> Bytes {
    // 64x64 keyframe with a one-byte first partition. The tail distinguishes publications.
    Bytes::from([&[0x30, 0, 0, 0x9d, 1, 0x2a, 64, 0, 64, 0, 0][..], payload].concat())
}

fn vp8(ms: u64, payload: &'static [u8]) -> MediaFrame {
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(ms),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: vp8_sample(payload),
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
    fetch_track(id, stream, "video")
}

fn fetch_track(id: u64, stream: &str, name: &str) -> Message {
    Message::Fetch(FetchRequest {
        request_id: RequestId(id),
        subscriber_priority: Default::default(),
        group_order: GroupOrder::Ascending,
        mode: FetchMode::Standalone {
            track: track(stream, name),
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
async fn unavailable_catalog_credit_is_reported_without_pinning_the_failed_subscription() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(logs.writer())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let mut session = Session::with_auth(
        AdmissionService::local_development(),
        vec![SetupOption::MaxRequestId(RequestId(0))],
    )
    .await;
    let (reply, actions) = session.request(announce(0, "PRIVATE_STREAM")).await;
    assert!(matches!(reply, Message::RequestOk(_)));
    assert!(actions.is_empty());

    let ingest = session.bindings.receivers().0.unwrap();
    for _ in 1..7 {
        ingest.subscribe_catalog(&mut session.engine);
    }
    assert_eq!(session.engine.requests_tx(), 0);
    let output = logs.contents();
    assert_eq!(
        output
            .lines()
            .filter(|line| line.contains("moq.ingest.subscribe"))
            .count(),
        3
    );
    assert!(output.contains("moq.request_unavailable"));
    assert!(output.contains("failures=4"));
    assert!(!output.contains("PRIVATE_STREAM"));

    let credit = ControlStreamMessage::MaxRequestId(RequestId(3));
    session.engine.handle_bi_stream_data(
        StreamId::new(Side::Client, Dir::Bi, 0),
        &credit.encode_to_bytes().unwrap(),
        false,
    );
    ingest.subscribe_catalog(&mut session.engine);
    ingest.subscribe_catalog(&mut session.engine);
    assert!(matches!(
        session.engine.poll().actions.as_slice(),
        [Action::OpenBiRequestStream {
            request_id: RequestId::SERVER_INITIAL,
            ..
        }]
    ));
    session.bindings.close().await;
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
    assert_eq!(record.payload, vp8_sample(b"original"));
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

mod admission;
mod audio;
mod drain;
