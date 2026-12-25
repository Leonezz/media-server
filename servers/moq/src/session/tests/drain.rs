use super::*;

#[tokio::test]
async fn overlapping_video_subscriptions_replay_separately_and_finish_after_cancellation() {
    let mut session = Session::new().await;
    let id = StreamIdentifier::new("live".to_owned(), "a".to_owned()).unwrap();
    let publisher = session
        .center
        .publish(CenterPublish::new(PublishProtocol::RTMP, id))
        .await
        .unwrap();
    let mut aliases = Vec::new();
    let mut streams = Vec::new();
    for request_id in [0, 2] {
        let (reply, mut actions) = session.request(subscribe(request_id, "a", "video")).await;
        let Message::SubscribeOk(ok) = reply else {
            panic!("expected subscription")
        };
        if request_id == 0 {
            session
                .bindings
                .dispatch_batch(&mut session.engine, vp8(0, b"first"))
                .unwrap();
            actions.extend(session.engine.poll().actions);
        }
        let [
            Action::OpenUniDataStream {
                context,
                initial_bytes,
                ..
            },
        ] = actions.as_slice()
        else {
            panic!("expected one independent replay: {actions:?}");
        };
        let (UniStreamHeader::Subgroup(header), _) =
            UniStreamHeader::decode_prefix(initial_bytes.clone()).unwrap()
        else {
            panic!("expected subgroup")
        };
        assert_eq!(header.track_alias, ok.track_alias);
        assert_eq!(header.group_id, GroupId(0));
        aliases.push(header.track_alias);
        let stream = StreamId::new(Side::Server, Dir::Uni, request_id / 2);
        session.engine.register_opened_uni_stream(context, stream);
        streams.push(stream);
    }
    assert_ne!(aliases[0], aliases[1]);
    let (reply, actions) = session.request(subscribe(4, "a", "video")).await;
    assert!(
        matches!(reply, Message::RequestError(err) if err.error_code == RequestErrorCode::NotSupported)
    );
    assert!(actions.is_empty());
    assert!(
        !session
            .bindings
            .egress()
            .unwrap()
            .is_subscribed(RequestId(4))
    );

    session
        .engine
        .handle_bi_stream_data(StreamId::new(Side::Client, Dir::Bi, 1), &[], true);
    for event in session.engine.poll().events {
        session
            .bindings
            .handle_event(&mut session.engine, Instant::now(), event)
            .await;
    }
    let MediaFrame::Video { mut frame_info, .. } = vp8(33, b"") else {
        unreachable!()
    };
    frame_info.frame_type = FrameType::CodedFrames;
    let delta = MediaFrame::Video {
        frame_info,
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from_static(&[0x11, 0, 0, 0xaa, 0xbb]),
        },
    };
    session
        .bindings
        .dispatch_batch(&mut session.engine, delta)
        .unwrap();
    assert!(matches!(session.engine.poll().actions.as_slice(),
        [Action::WriteStream { stream_id, bytes, fin: false }] if *stream_id == streams[1] && !bytes.is_empty()));
    session.bindings.mark_egress_ended(&mut session.engine);
    let fins = session.engine.poll().actions;
    for stream in streams {
        assert!(fins.iter().any(|action| matches!(action,
            Action::WriteStream { stream_id, fin: true, .. } if *stream_id == stream)));
        session.engine.notify_uni_stream_flushed(stream);
    }
    assert!(!session.engine.has_unfinished_subgroups());
    session.bindings.close().await;
    publisher.close().await.unwrap();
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
        session
            .bindings
            .dispatch_batch(&mut session.engine, frame)
            .unwrap();
    }
    publisher.close().await.unwrap();
    session.bindings.mark_egress_ended(&mut session.engine);
    let _ = session.engine.poll();
    let (reply, actions) = session.request(subscribe(2, "a", "audio")).await;
    assert!(matches!(reply, Message::SubscribeOk(_)));
    assert!(
        actions.iter().any(|action| matches!(
            action,
            Action::OpenUniDataStream {
                context: OutboundUniContext::Subgroup {
                    track_kind: MoqStandardTrackKind::Audio,
                    ..
                },
                ..
            }
        )),
        "{actions:?}"
    );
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
