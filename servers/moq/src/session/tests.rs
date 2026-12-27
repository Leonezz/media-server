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
        Self::with_playback(auth, options, Default::default()).await
    }

    async fn with_playback(
        auth: AdmissionService,
        options: Vec<SetupOption>,
        playback: server_utils::playback::Playback,
    ) -> Self {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        tokio::spawn(async move { center.run().await.unwrap() });
        let mut bindings = SessionBindings::new(
            "127.0.0.1:55000".parse().unwrap(),
            handle.clone(),
            auth,
            playback,
        );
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
        self.request_at(Instant::now(), request).await
    }

    async fn request_at(&mut self, now: Instant, request: Message) -> (Message, Vec<Action>) {
        let request_id = request.request_id();
        let sid = StreamId::new(Side::Client, Dir::Bi, request_id.0 / 2 + 1);
        self.engine
            .handle_bi_stream_data(sid, &request.encode_to_bytes().unwrap(), false);
        for event in self.engine.poll().events {
            self.bindings
                .handle_event(&mut self.engine, now, event)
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
        if matches!(reply, Message::SubscribeOk(_)) {
            // The priority change belongs to the reply. Return only the
            // remaining actions so callers can still assert no media was sent.
            let before = pos
                .checked_sub(1)
                .expect("prioritize before writing SUBSCRIBE_OK");
            assert!(matches!(
                actions.remove(before),
                Action::SetStreamPriority { stream_id, .. } if stream_id == sid
            ));
        }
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
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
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

fn publish_named(id: u64, stream: &str, name: &str, alias: u64) -> Message {
    Message::Publish(PublishRequest {
        request_id: RequestId(id),
        track: track(stream, name),
        track_alias: TrackAlias(alias),
        group_order: GroupOrder::Ascending,
        largest_location: None,
        forward: true,
        parameters: vec![],
    })
}

#[allow(clippy::too_many_arguments)]
async fn push_inbound_object(
    session: &mut Session,
    now: Instant,
    request_id: RequestId,
    stream: &str,
    name: &str,
    alias: TrackAlias,
    group: u64,
    object: u64,
    properties: Vec<moq_formats::loc::LocProperty>,
    payload: Bytes,
) {
    session
        .bindings
        .handle_event(
            &mut session.engine,
            now,
            MoqtSessionEvent::InboundObject {
                request_id,
                track: track(stream, name),
                track_alias: alias,
                group_id: GroupId(group),
                subgroup_id: moq_formats::primitives::SubgroupId(0),
                object_id: ObjectId(object),
                status: moq_formats::transport::data_streams::ObjectStatus::Normal,
                properties,
                payload,
                from_datagram: false,
            },
        )
        .await;
}

#[tokio::test]
async fn ingest_incremental_catalog_preserves_early_audio_and_ignores_stale_catalog() {
    use codec_common::{
        audio::{AudioConfig, OpusConfig},
        video::{VideoConfig, Vp8VideoConfig},
    };
    use moq_adapter::codec_bridge::{build_audio_msf_track, build_video_msf_track};
    use moq_formats::{
        loc::LocProperty,
        msf::{MsfCatalog, MsfCatalogDocument},
    };
    use stream_center::{events::SubscribeRequest as CenterSubscribe, stream_source::PlayProtocol};

    let mut session = Session::new().await;
    let t0 = Instant::now();
    for (req_id, name, alias) in [(0, "catalog", 1), (2, "video", 2), (4, "audio", 3)] {
        assert!(matches!(
            session
                .request_at(t0, publish_named(req_id, "inc", name, alias))
                .await
                .0,
            Message::PublishOk(_)
        ));
    }

    let id = StreamIdentifier::new("live".to_owned(), "inc".to_owned()).unwrap();
    let mut sub = session
        .center
        .subscribe(CenterSubscribe::current(
            PlayProtocol::MoQ,
            id,
            stream_types::PlaybackOptions::default(),
        ))
        .await
        .unwrap();

    let (video, _) = build_video_msf_track(
        &VideoConfig::Vp8(Vp8VideoConfig::default()),
        None,
        None,
        None,
        None,
    )
    .unwrap();
    let (audio, _) =
        build_audio_msf_track(&AudioConfig::Opus(OpusConfig::default()), Some(64_000)).unwrap();
    let encode = |tracks| {
        Bytes::from(
            MsfCatalogDocument::Snapshot(MsfCatalog {
                tracks,
                ..Default::default()
            })
            .to_json_vec()
            .unwrap(),
        )
    };
    let video_only = encode(vec![video.clone()]);
    let video_and_audio = encode(vec![video, audio]);
    let opus = Bytes::from_static(&[0x84, 0xff, 0xfe]);

    // Audio objects 0 and 1 arrive before Catalog #0 (video-only).
    for (obj, ts_us) in [(0, 0), (1, 20_000)] {
        push_inbound_object(
            &mut session,
            t0,
            RequestId(4),
            "inc",
            "audio",
            TrackAlias(3),
            0,
            obj,
            vec![LocProperty::Timestamp(ts_us)],
            opus.clone(),
        )
        .await;
    }
    push_inbound_object(
        &mut session,
        t0,
        RequestId(0),
        "inc",
        "catalog",
        TrackAlias(1),
        0,
        0,
        vec![],
        video_only.clone(),
    )
    .await;

    // Audio objects 2 and 3 arrive between Catalog #0 and Catalog #1.
    for (obj, ts_us) in [(2, 40_000), (3, 60_000)] {
        push_inbound_object(
            &mut session,
            t0,
            RequestId(4),
            "inc",
            "audio",
            TrackAlias(3),
            0,
            obj,
            vec![LocProperty::Timestamp(ts_us)],
            opus.clone(),
        )
        .await;
    }
    push_inbound_object(
        &mut session,
        t0,
        RequestId(0),
        "inc",
        "catalog",
        TrackAlias(1),
        1,
        0,
        vec![],
        video_and_audio,
    )
    .await;

    // Out-of-order stale Catalog #0 arrives after Catalog #1 and must be ignored.
    push_inbound_object(
        &mut session,
        t0,
        RequestId(0),
        "inc",
        "catalog",
        TrackAlias(1),
        0,
        0,
        vec![],
        video_only,
    )
    .await;
    push_inbound_object(
        &mut session,
        t0,
        RequestId(4),
        "inc",
        "audio",
        TrackAlias(3),
        0,
        4,
        vec![LocProperty::Timestamp(80_000)],
        opus,
    )
    .await;

    session.bindings.close().await;
    let mut got_acfg = false;
    let mut audio_ts = Vec::new();
    while let Some(frame) = sub.recv().await.unwrap() {
        match frame {
            MediaFrame::AudioConfig { .. } => got_acfg = true,
            MediaFrame::Audio { frame_info, .. } => audio_ts.push(frame_info.timestamp_nano),
            _ => {}
        }
    }
    assert!(got_acfg);
    assert_eq!(
        audio_ts,
        vec![0, 20_000_000, 40_000_000, 60_000_000, 80_000_000]
    );
}

#[tokio::test]
async fn ingest_idle_expiry_cancel_and_drop_warn_with_publication_id_and_code() {
    use std::time::Duration;

    use moq_adapter::ingest::DEFAULT_PENDING_TRACK_EXPIRY;
    use moq_formats::loc::LocProperty;

    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);

    let mut session = Session::new().await;
    let t0 = Instant::now();
    let stream_name = "PRIVATE_EXPIRY_STREAM";
    assert!(matches!(
        session
            .request_at(t0, publish_named(0, stream_name, "catalog", 1))
            .await
            .0,
        Message::PublishOk(_)
    ));
    assert!(matches!(
        session
            .request_at(t0, publish_named(2, stream_name, "audio", 2))
            .await
            .0,
        Message::PublishOk(_)
    ));
    let pub_id = session
        .bindings
        .ingest()
        .unwrap()
        .publication
        .id()
        .to_string();
    assert_eq!(
        session.bindings.next_ingest_expiry(),
        Some(t0 + DEFAULT_PENDING_TRACK_EXPIRY)
    );

    let opus = Bytes::from_static(&[0x84, 0xff, 0xfe]);
    push_inbound_object(
        &mut session,
        t0,
        RequestId(2),
        stream_name,
        "audio",
        TrackAlias(2),
        0,
        0,
        vec![LocProperty::Timestamp(0)],
        opus.clone(),
    )
    .await;
    assert_eq!(session.bindings.ingest().unwrap().pending_objects(), 1);
    assert_eq!(
        session
            .bindings
            .expire_pending_ingest(t0 + Duration::from_secs(4)),
        0
    );
    assert_eq!(
        session
            .bindings
            .expire_pending_ingest(t0 + DEFAULT_PENDING_TRACK_EXPIRY),
        1
    );
    assert_eq!(session.bindings.ingest().unwrap().pending_objects(), 0);
    assert_eq!(session.bindings.next_ingest_expiry(), None);

    // Cancel an undeclared track: pending object drops and next object does not re-buffer.
    assert!(matches!(
        session
            .request_at(t0, publish_named(4, stream_name, "aux_a", 3))
            .await
            .0,
        Message::PublishOk(_)
    ));
    push_inbound_object(
        &mut session,
        t0,
        RequestId(4),
        stream_name,
        "aux_a",
        TrackAlias(3),
        0,
        0,
        vec![LocProperty::Timestamp(0)],
        opus.clone(),
    )
    .await;
    assert_eq!(session.bindings.ingest().unwrap().pending_objects(), 1);
    session
        .bindings
        .handle_event(
            &mut session.engine,
            t0,
            MoqtSessionEvent::RequestCancelled {
                request_id: RequestId(4),
            },
        )
        .await;
    assert_eq!(session.bindings.ingest().unwrap().pending_objects(), 0);
    push_inbound_object(
        &mut session,
        t0,
        RequestId(4),
        stream_name,
        "aux_a",
        TrackAlias(3),
        0,
        1,
        vec![LocProperty::Timestamp(20_000)],
        opus.clone(),
    )
    .await;
    assert_eq!(session.bindings.ingest().unwrap().pending_objects(), 0);

    // Unfinished pending object warns on drop via IngestDepackager.
    assert!(matches!(
        session
            .request_at(t0, publish_named(6, stream_name, "aux_b", 4))
            .await
            .0,
        Message::PublishOk(_)
    ));
    push_inbound_object(
        &mut session,
        t0,
        RequestId(6),
        stream_name,
        "aux_b",
        TrackAlias(4),
        0,
        0,
        vec![LocProperty::Timestamp(0)],
        opus,
    )
    .await;
    assert_eq!(session.bindings.ingest().unwrap().pending_objects(), 1);
    session.bindings.close().await;

    let output = logs.contents();
    for expected in [
        "moq.ingest.expire_pending",
        "moq.pending_track_expired",
        "moq.ingest.discard_pending",
        "moq.pending_track_cancelled",
        "moq.ingest.finish",
        "moq.pending_objects_unfinished",
        &format!("publication_id={pub_id}"),
    ] {
        assert!(
            output.contains(expected),
            "missing {expected} in:\n{output}"
        );
    }
    assert!(
        !output.contains(stream_name),
        "leaked stream name in:\n{output}"
    );
}

#[tokio::test]
async fn ingest_rejects_excess_published_tracks() {
    use moq_adapter::ingest::DEFAULT_MAX_EXPECTED_TRACKS;

    let mut session = Session::new().await;
    let t0 = Instant::now();
    for i in 0..DEFAULT_MAX_EXPECTED_TRACKS {
        let req_id = (i as u64) * 2;
        let name = format!("track_{i}");
        let alias = i as u64 + 1;
        assert!(matches!(
            session
                .request_at(t0, publish_named(req_id, "cap", &name, alias))
                .await
                .0,
            Message::PublishOk(_)
        ));
    }

    let overflow_id = DEFAULT_MAX_EXPECTED_TRACKS as u64 * 2;
    let (reply, _) = session
        .request_at(
            t0,
            publish_named(overflow_id, "cap", "overflow", overflow_id + 1),
        )
        .await;
    let Message::RequestError(err) = reply else {
        panic!("expected RequestError, got {reply:?}");
    };
    assert_eq!(err.error_code, RequestErrorCode::NotSupported);

    // Cancelling one published track frees capacity for another.
    session
        .bindings
        .handle_event(
            &mut session.engine,
            t0,
            MoqtSessionEvent::RequestCancelled {
                request_id: RequestId(0),
            },
        )
        .await;
    assert!(matches!(
        session
            .request_at(
                t0,
                publish_named(overflow_id + 2, "cap", "replacement", overflow_id + 3)
            )
            .await
            .0,
        Message::PublishOk(_)
    ));
    session.bindings.close().await;
}

mod admission;
mod audio;
mod demand;
mod drain;

#[tokio::test]
async fn publish_cancel_cycles_leave_no_per_track_state_and_catalog_expiry_is_attributed() {
    use std::time::Duration;

    use moq_adapter::ingest::DEFAULT_PENDING_TRACK_EXPIRY;
    use moq_formats::{
        loc::LocProperty,
        msf::{MsfCatalog, MsfCatalogDocument},
    };

    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);

    let mut session = Session::new().await;
    let t0 = Instant::now();
    let opus = Bytes::from_static(&[0x84, 0xff, 0xfe]);
    assert!(matches!(
        session
            .request_at(t0, publish_named(0, "cycle", "catalog", 1))
            .await
            .0,
        Message::PublishOk(_)
    ));

    // More undeclared PUBLISH/cancel cycles than the published-track cap.
    for i in 0..40u64 {
        let request_id = 2 + i * 2;
        let alias = 2 + i;
        let name = format!("tmp_{i}");
        assert!(matches!(
            session
                .request_at(t0, publish_named(request_id, "cycle", &name, alias))
                .await
                .0,
            Message::PublishOk(_)
        ));
        push_inbound_object(
            &mut session,
            t0,
            RequestId(request_id),
            "cycle",
            &name,
            TrackAlias(alias),
            0,
            0,
            vec![LocProperty::Timestamp(0)],
            opus.clone(),
        )
        .await;
        session
            .bindings
            .handle_event(
                &mut session.engine,
                t0,
                MoqtSessionEvent::RequestCancelled {
                    request_id: RequestId(request_id),
                },
            )
            .await;
    }
    let ingest = session.bindings.ingest().unwrap();
    assert_eq!(ingest.pending_objects(), 0);
    assert!(
        ingest.snapshots().all(|s| s.objects_total == 0),
        "cancelled undeclared tracks must not keep statistics"
    );
    assert_eq!(ingest.snapshots().count(), 0);

    // An undeclared track that is overdue when a catalog arrives is reported as
    // an expiry by the session owner, not as an unknown track from replay.
    let aux_request = 2 + 40 * 2;
    assert!(matches!(
        session
            .request_at(t0, publish_named(aux_request, "cycle", "aux", 100))
            .await
            .0,
        Message::PublishOk(_)
    ));
    push_inbound_object(
        &mut session,
        t0,
        RequestId(aux_request),
        "cycle",
        "aux",
        TrackAlias(100),
        0,
        0,
        vec![LocProperty::Timestamp(0)],
        opus,
    )
    .await;
    let (video, _) = moq_adapter::codec_bridge::build_video_msf_track(
        &codec_common::video::VideoConfig::Vp8(Default::default()),
        None,
        None,
        None,
        None,
    )
    .unwrap();
    let catalog = MsfCatalogDocument::Snapshot(MsfCatalog {
        tracks: vec![video],
        ..Default::default()
    })
    .to_json_vec()
    .unwrap();
    push_inbound_object(
        &mut session,
        t0 + DEFAULT_PENDING_TRACK_EXPIRY + Duration::from_millis(1),
        RequestId(0),
        "cycle",
        "catalog",
        TrackAlias(1),
        0,
        0,
        vec![],
        Bytes::from(catalog),
    )
    .await;
    assert_eq!(session.bindings.ingest().unwrap().pending_objects(), 0);
    session.bindings.close().await;

    let output = logs.contents();
    assert!(
        output.contains("moq.pending_track_expired") && output.contains("publication_id="),
        "{output}"
    );
    assert!(!output.contains("moq.replay_early_object"), "{output}");
    assert!(
        !output.contains("tmp_") && !output.contains("aux"),
        "{output}"
    );
}
