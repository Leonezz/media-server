use std::time::Instant;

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
        error_codes::RequestErrorCode,
        messages::{
            ControlStreamMessage, FetchMode, FetchRequest, PublishNamespaceRequest, PublishRequest,
            RequestStreamMessage as Message, SetupMessage, SubscribeRequest,
        },
        params::GroupOrder,
    },
};
use moq_proto::moqt_engine::{
    MoqtSessionEngine, MoqtTransportAction as Action, OutboundUniContext,
};
use quinn_proto::{Dir, Side, StreamId};
use server_utils::auth::noop_auth_middleware;
use stream_center::{
    events::StreamCenterEvent,
    gop::MediaFrame,
    stream_center::StreamCenter,
    stream_source::{PublishProtocol, StreamIdentifier},
};
use tokio_util::bytes::Bytes;
use wire_codec::{WireDecode, WireEncode};

use super::binding::SessionBindings;

struct Session {
    tx: tokio::sync::mpsc::UnboundedSender<StreamCenterEvent>,
    engine: MoqtSessionEngine,
    bindings: SessionBindings,
}

impl Session {
    async fn new() -> Self {
        let mut center = StreamCenter::new();
        let tx = center.get_event_sender();
        tokio::spawn(async move { center.run().await.unwrap() });
        let mut bindings = SessionBindings::new(
            "127.0.0.1:55000".parse().unwrap(),
            tx.clone(),
            noop_auth_middleware(),
        );
        let mut engine =
            MoqtSessionEngine::new(Instant::now(), MoqtVersion::V1, None, Default::default());
        let setup = ControlStreamMessage::Setup(SetupMessage { options: vec![] });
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
            tx,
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
        let reply = Message::decode_from_bytes(bytes).unwrap();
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
    let id = StreamIdentifier {
        app: "live".into(),
        stream_name: "a".into(),
    };
    assert!(StreamCenter::describe(&session.tx, &id).await.is_err());
}

#[tokio::test]
async fn second_track_and_fetch_dispatch_queued_video_and_finish_groups() {
    for follow_up in [subscribe(2, "a", "audio"), fetch(2, "a")] {
        let mut session = Session::new().await;
        let id = StreamIdentifier {
            app: "live".to_owned(),
            stream_name: "a".to_owned(),
        };
        let tx = session.tx.clone();
        let publisher = StreamCenter::publish(&tx, PublishProtocol::RTMP, &id, &Default::default())
            .await
            .unwrap();
        let (Message::SubscribeOk(sub), _) = session.request(subscribe(0, "a", "video")).await
        else {
            panic!("expected video subscription")
        };
        for ms in [10, 20] {
            publisher
                .frame_sender
                .send(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::VP8,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ms),
                    ),
                    payload: VideoFrameUnit::Vp8 {
                        frame: Bytes::from_static(b"test"),
                    },
                })
                .await
                .unwrap();
        }
        // Force all accepted frames into the receiver before handling the next request.
        StreamCenter::unpublish(&tx, &id).await.unwrap();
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
async fn closing_a_retired_publisher_keeps_its_replacement() {
    let mut session = Session::new().await;
    let id = StreamIdentifier {
        app: "live".to_owned(),
        stream_name: "a".to_owned(),
    };
    assert!(matches!(
        session.request(publish(0, "a")).await.0,
        Message::PublishOk(_)
    ));
    StreamCenter::unpublish(&session.tx, &id).await.unwrap();
    let _replacement =
        StreamCenter::publish(&session.tx, PublishProtocol::RTMP, &id, &Default::default())
            .await
            .unwrap();
    session.bindings.close().await;
    assert_eq!(
        StreamCenter::describe(&session.tx, &id)
            .await
            .unwrap()
            .publish_protocol,
        PublishProtocol::RTMP
    );
    StreamCenter::unpublish(&session.tx, &id).await.unwrap();
}
