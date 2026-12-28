use codec_common::{
    FrameType,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
    },
    video::{VideoConfig, Vp8VideoConfig, Vp9VideoConfig},
};

use super::*;

async fn layered_source(center: &StreamCenterHandle) -> Publication {
    let mut request = PublishRequest::new(PublishProtocol::WebRTC, test_id());
    request.track_ids.simulcast_rids = vec!["high".into(), "low".into()];
    let publication = center.publish(request).await.unwrap();
    for (rid, config) in [
        ("high", VideoConfig::Vp9(Vp9VideoConfig::default())),
        ("low", VideoConfig::Vp8(Vp8VideoConfig::default())),
    ] {
        publication
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(config),
                layer_id: Some(rid.to_owned()),
            })
            .await
            .unwrap();
    }
    let audio = AudioConfig::Opus(Default::default());
    publication
        .send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: audio.audio_format().unwrap(),
            config: Box::new(audio),
        })
        .await
        .unwrap();
    // Audio is last in the input FIFO. Its visibility proves both RIDs are ready.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let description = center.describe(&test_id()).await.unwrap();
            if description.audio_config.is_some() {
                assert_eq!(description.selected_layer.as_deref(), Some("high"));
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    publication
}

#[tokio::test]
async fn describe_filters_setup_tracks_and_pins_the_requested_decoder_through_play() {
    let center = spawn_stream_center();
    let publication = layered_source(&center).await;
    let mut client = spawn_rtsp_session(center.clone());
    let describe = |query: &str| {
        control(RtspMethod::Describe, &format!("source?{query}"))
            .build()
            .unwrap()
    };
    let duplicate = control(RtspMethod::Describe, "source")
        .header(RtspHeader::Authorization, "Bearer PRIVATE_AUTH_A")
        .unwrap()
        .header(RtspHeader::Authorization, "Bearer PRIVATE_AUTH_B")
        .unwrap()
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, duplicate)
            .await
            .status(),
        RtspStatus::BadRequest
    );
    for (invalid, status) in [
        ("layer=unknown", RtspStatus::NotAcceptable),
        ("audioOnly&videoOnly", RtspStatus::BadRequest),
        ("tracks=audio&layer=low", RtspStatus::BadRequest),
        ("tracks=video&tracks=audio", RtspStatus::BadRequest),
        ("token=DO_NOT_RETAIN", RtspStatus::BadRequest),
    ] {
        assert_eq!(
            send_and_recv_response(&mut client, describe(invalid))
                .await
                .status(),
            status
        );
    }

    for (query, track, excluded, conflict) in [
        ("tracks=video&layer=low", "video", "audio", "layer=high"),
        ("tracks=audio", "audio", "video", "tracks=video"),
    ] {
        let response = send_and_recv_response(&mut client, describe(query)).await;
        assert_eq!(response.status(), RtspStatus::OK);
        let sdp = response.body_text().unwrap().unwrap();
        assert!(sdp.contains(&format!("control={track}")));
        assert!(!sdp.contains(&format!("control={excluded}")));
        assert_eq!(sdp.contains("telephone-event/48000"), track == "audio");
        assert!(!sdp.contains("telephone-event/8000"));
        assert_eq!(sdp.contains("VP8/90000"), track == "video");
        assert!(!sdp.contains("VP9/90000"));

        let setup = |kind: &str| {
            control(RtspMethod::Setup, &format!("source/control={kind}"))
                .header(RtspHeader::Transport, PLAY_TRANSPORT)
                .unwrap()
                .build()
                .unwrap()
        };
        assert_eq!(
            send_and_recv_response(&mut client, setup(excluded))
                .await
                .status(),
            RtspStatus::NotFound
        );
        let sid = session_id(&send_and_recv_response(&mut client, setup(track)).await);
        let conflicting = control(RtspMethod::Play, &format!("source?{conflict}"))
            .header(RtspHeader::Session, &sid)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            send_and_recv_response(&mut client, conflicting)
                .await
                .status(),
            RtspStatus::MethodNotValidInThisState
        );
        assert!(
            center
                .describe(&test_id())
                .await
                .unwrap()
                .subscribers
                .is_empty()
        );

        // Omitting the query at PLAY cannot widen the offer or unpin its RID.
        assert_eq!(
            send_and_recv_response(&mut client, play(&sid))
                .await
                .status(),
            RtspStatus::OK
        );
        let description = center.describe(&test_id()).await.unwrap();
        assert_eq!(description.subscribers.len(), 1);
        let options = &description.subscribers.values().next().unwrap().options;
        assert_eq!(!options.tracks().video(), track == "audio");
        assert_eq!(!options.tracks().audio(), track == "video");
        assert_eq!(
            options.preferred_layer(),
            (track == "video").then_some("low")
        );
        let teardown = control(RtspMethod::TearDown, "source")
            .header(RtspHeader::Session, &sid)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            send_and_recv_response(&mut client, teardown).await.status(),
            RtspStatus::OK
        );
    }
    publication.close().await.unwrap();
}

#[tokio::test]
async fn play_can_narrow_a_two_track_setup() {
    let center = spawn_stream_center();
    let publication = layered_source(&center).await;
    let mut client = spawn_rtsp_session(center.clone());
    let sid = session_id(&setup_player(&mut client, PLAY_TRANSPORT).await);
    let setup_audio = control(RtspMethod::Setup, "source/control=audio")
        .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;interleaved=2-3")
        .unwrap()
        .header(RtspHeader::Session, &sid)
        .unwrap()
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, setup_audio)
            .await
            .status(),
        RtspStatus::OK
    );
    let audio_only = control(RtspMethod::Play, "source?tracks=audio")
        .header(RtspHeader::Session, &sid)
        .unwrap()
        .build()
        .unwrap();
    assert_eq!(
        send_and_recv_response(&mut client, audio_only)
            .await
            .status(),
        RtspStatus::OK
    );
    let description = center.describe(&test_id()).await.unwrap();
    let options = &description.subscribers.values().next().unwrap().options;
    assert!(
        !options.tracks().video()
            && options.tracks().audio()
            && options.preferred_layer().is_none()
    );
    // No video keyframe will arrive. Draining the publication must still
    // deliver the Opus frame over the negotiated audio channel.
    let payload = Bytes::from_static(&[0xFC, 0x10, 0x20, 0x30]);
    publication
        .send(MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: payload.clone(),
        })
        .await
        .unwrap();
    publication.close().await.unwrap();
    let rtp = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let RtspMessage::Interleaved(packet) = client.next().await.unwrap().unwrap()
                && packet.channel_id == 2
            {
                break RtpTrivialPacket::decode_exact(packet.into_payload()).unwrap();
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(rtp.payload, payload);
}
