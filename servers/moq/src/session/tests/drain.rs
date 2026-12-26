use super::*;

#[tokio::test]
async fn overlapping_video_subscriptions_fill_on_fetch_and_cancel_independently() {
    let mut session = Session::new().await;
    let id = StreamIdentifier::new("live".to_owned(), "a".to_owned()).unwrap();
    let publisher = session
        .center
        .publish(CenterPublish::new(PublishProtocol::RTMP, id))
        .await
        .unwrap();
    let (Message::SubscribeOk(first), empty) = session.request(subscribe(0, "a", "video")).await
    else {
        panic!("expected first subscription")
    };
    assert!(empty.is_empty());
    assert_eq!(first.largest_object(), None);
    session.inject(vp8(0, b"first"));
    let actions = session.engine.poll().actions;
    let [
        Action::OpenUniDataStream {
            context,
            initial_bytes,
            ..
        },
    ] = actions.as_slice()
    else {
        panic!("expected a live object {actions:?}");
    };
    let (UniStreamHeader::Subgroup(header), _) =
        UniStreamHeader::decode_prefix(initial_bytes.clone()).unwrap()
    else {
        panic!("missing live subgroup")
    };
    assert_eq!(header.track_alias, first.track_alias);
    let stream = StreamId::new(Side::Server, Dir::Uni, 1);
    session.engine.register_opened_uni_stream(context, stream);
    let (Message::SubscribeOk(second), actions) = session.request(subscribe(2, "a", "video")).await
    else {
        panic!("expected second subscription")
    };
    assert_ne!(first.track_alias, second.track_alias);
    let cut = Location {
        group: header.group_id,
        object: ObjectId(0),
    };
    assert_eq!(second.largest_object(), Some(cut));
    assert_eq!(
        fetched(&actions, RequestId(2)),
        [(cut, vp8_sample(b"first"))]
    );
    assert_eq!(
        actions.len(),
        1,
        "history must never also be sent on SUBGROUP"
    );

    // Per-alias video group retention does not cap the number of subscribers.
    let (Message::SubscribeOk(third), actions) = session.request(subscribe(4, "a", "video")).await
    else {
        panic!("expected a third independent alias")
    };
    assert_ne!(third.track_alias, first.track_alias);
    assert_ne!(third.track_alias, second.track_alias);
    assert_eq!(third.largest_object(), Some(cut));
    assert_eq!(
        fetched(&actions, RequestId(4)),
        [(cut, vp8_sample(b"first"))]
    );
    session.engine.handle_stream_reset(
        request_stream(RequestId(4)),
        StreamResetErrorCode::Cancelled,
    );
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
            .is_subscribed(RequestId(4))
    );
    assert!(
        session
            .bindings
            .egress()
            .unwrap()
            .is_subscribed(RequestId(2))
    );

    session.engine.handle_stream_reset(
        request_stream(RequestId(0)),
        StreamResetErrorCode::Cancelled,
    );
    let poll = session.engine.poll();
    assert!(
        poll.actions
            .iter()
            .any(|a| matches!(a, Action::ResetStream {stream_id, ..} if *stream_id == stream))
    );
    for event in poll.events {
        session
            .bindings
            .handle_event(&mut session.engine, Instant::now(), event)
            .await;
    }
    let MediaFrame::Video { mut frame_info, .. } = vp8(33, b"") else {
        unreachable!()
    };
    frame_info.frame_type = FrameType::CodedFrames;
    session.inject(MediaFrame::Video {
        frame_info,
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from_static(&[0x11, 0, 0, 0xaa, 0xbb]),
        },
    });
    let actions = session.engine.poll().actions;
    let [
        Action::OpenUniDataStream {
            context: context @ OutboundUniContext::Subgroup { key, .. },
            ..
        },
    ] = actions.as_slice()
    else {
        panic!("expected a new live subgroup on the remaining alias: {actions:?}")
    };
    assert_eq!(key.track_alias, second.track_alias);
    assert_eq!(key.group_id, cut.group);
    let next = StreamId::new(Side::Server, Dir::Uni, 3);
    session.engine.register_opened_uni_stream(context, next);
    session
        .bindings
        .finish_egress(&mut session.engine, PublishDoneCode::TrackEnded);
    assert!(
        session
            .engine
            .poll()
            .actions
            .iter()
            .any(|action| matches!(action,
        Action::WriteStream { stream_id, fin: true, .. } if *stream_id == next))
    );
    session.engine.notify_uni_stream_flushed(next);
    assert!(!session.engine.has_unfinished_subgroups());
    session.bindings.close().await;
    publisher.close().await.unwrap();
}

#[tokio::test]
async fn requester_fin_keeps_subscription_until_publisher_finishes() {
    let mut session = Session::new().await;
    let id = StreamIdentifier::new("live".to_owned(), "a".to_owned()).unwrap();
    let publisher = session
        .center
        .publish(CenterPublish::new(PublishProtocol::RTMP, id))
        .await
        .unwrap();
    let sid = request_stream(RequestId(0));
    let (reply, actions) = session
        .exchange(Instant::now(), sid, subscribe(0, "a", "video"), true)
        .await;
    assert!(matches!(reply, Message::SubscribeOk(_)));
    assert!(
        actions.is_empty()
            && session
                .bindings
                .egress()
                .unwrap()
                .is_subscribed(RequestId(0))
    );
    publisher.close().await.unwrap();
    session.drain_source().await;
    let poll = session.engine.poll();
    assert!(
        poll.actions.iter().any(|action| matches!(action,
            Action::WriteStream { stream_id, bytes, fin: true } if *stream_id == sid &&
                matches!(Message::decode_exact(bytes.clone()).unwrap(), Message::PublishDone(done)
                    if done.status_code == PublishDoneCode::TrackEnded && done.stream_count == 0)
        )),
        "{poll:?}"
    );
    session.bindings.close().await;
}

#[tokio::test]
async fn ended_egress_bootstraps_the_last_audio_group_when_video_closed_it() {
    let mut session = Session::new().await;
    let id = StreamIdentifier::new("live".to_owned(), "a".to_owned()).unwrap();
    let publisher = session
        .center
        .publish(CenterPublish::new(PublishProtocol::RTMP, id))
        .await
        .unwrap();
    let (reply, _) = session.request(subscribe(0, "a", "catalog")).await;
    assert!(matches!(reply, Message::SubscribeOk(_)));
    let audio = MediaFrame::Audio {
        frame_info: codec_common::audio::AudioFrameInfo::new(
            codec_common::audio::AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            codec_common::audio::SampleRate::Hz48000,
            codec_common::audio::SampleFormat::S16,
            codec_common::audio::ChannelLayout::Stereo,
            0,
        ),
        payload: Bytes::from_static(b"\x84\xff\xfe"),
    };
    for frame in [audio, vp8(0, b"gop0")] {
        session.inject(frame);
    }
    publisher.close().await.unwrap();
    session
        .bindings
        .finish_egress(&mut session.engine, PublishDoneCode::TrackEnded);
    let _ = session.engine.poll();
    let (reply, actions) = session.request(subscribe(2, "a", "audio")).await;
    assert!(matches!(reply, Message::SubscribeOk(_)));
    assert_eq!(
        fetched(&actions, RequestId(2))[0].1,
        Bytes::from_static(b"\x84\xff\xfe")
    );
    assert!(!actions.iter().any(|action| matches!(
        action,
        Action::OpenUniDataStream {
            context: OutboundUniContext::Subgroup { .. },
            ..
        }
    )));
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
                .register_opened_uni_stream(&context, StreamId::new(Side::Server, Dir::Uni, 1));
        }
    }

    // Upstream closes immediately after the single GOP; drain buffered frames into Egress and mark ended.
    publisher.close().await.unwrap();
    session.drain_source().await;
    assert!(session.bindings.is_egress_draining());
    session.engine.poll();

    // Each late reader gets a finite fill cut from the same sealed timeline.
    for (req_id, track_name, expected) in [
        (2, "video", vp8_sample(b"gop0")),
        (4, "audio", Bytes::from_static(b"\x84\xff\xfe")),
    ] {
        let (reply, actions) = session.request(subscribe(req_id, "a", track_name)).await;
        let Message::SubscribeOk(ok) = reply else {
            panic!("unexpected response {reply:?}")
        };
        let objects = fetched(&actions, RequestId(req_id));
        assert_eq!(
            objects.last().unwrap(),
            &(ok.largest_object().unwrap(), expected)
        );
        assert!(!actions.iter().any(|action| matches!(
            action,
            Action::OpenUniDataStream {
                context: OutboundUniContext::Subgroup { .. },
                ..
            }
        )));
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
