use super::*;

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
