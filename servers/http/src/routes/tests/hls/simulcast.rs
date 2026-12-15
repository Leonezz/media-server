use super::*;

#[tokio::test]
async fn hls_simulcast_master_routes_layer_variants() {
    let (handle, center_task) = spawn_center();
    let packager = CmafPackagerManager::default();
    let app = cmaf_app(&handle, &packager);

    let sid = StreamIdentifier::new("live".into(), "hls_sim".into()).unwrap();
    let mut req = PublishRequest::new(PublishProtocol::WebRTC, sid);
    req.track_ids = StreamTrackIds {
        simulcast_rids: vec!["h".to_owned(), "l".to_owned()],
        announced_video_codec: Some(VideoCodecCommon::VP8),
        announced_audio_codec: Some(AudioCodecCommon::AAC),
        ..Default::default()
    };
    let mut pub_handle = handle.publish(req).await.unwrap();
    pub_handle.ignore_control();

    let acfg = AudioConfig::from(AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap());
    let afmt = acfg.audio_format().unwrap();
    pub_handle
        .send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(acfg),
        })
        .await
        .unwrap();

    for (rid, w, h) in [("h", 640u32, 360u32), ("l", 320u32, 180u32)] {
        pub_handle
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(Vp8VideoConfig {
                    width: Some(w),
                    height: Some(h),
                    ..Vp8VideoConfig::default()
                })),
                layer_id: Some(rid.to_owned()),
            })
            .await
            .unwrap();
    }

    for (ts, is_key) in [
        (0u64, true),
        (150_000_000u64, false),
        (300_000_000u64, false),
        (360_000_000u64, false),
    ] {
        for rid in ["h", "l"] {
            let mut info = VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                if is_key {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_nano(ts),
            );
            info.layer_id = Some(rid.to_owned());
            pub_handle
                .send(MediaFrame::Video {
                    frame_info: info,
                    payload: VideoFrameUnit::Vp8 {
                        frame: Bytes::from_static(&[
                            0x30, 0x01, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xB4, 0x00,
                        ]),
                    },
                })
                .await
                .unwrap();
        }
        pub_handle
            .send(MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::AAC,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    ts,
                ),
                payload: Bytes::from_static(&[0x21, 0x00, 0x49, 0x90]),
            })
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/hls_sim/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(
        to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Master(master) =
        hls_formats::parser::parse_playlist(&body).unwrap()
    else {
        panic!("expected master playlist");
    };
    let uris: Vec<&str> = master.variants.iter().map(|v| v.uri.as_str()).collect();
    assert_eq!(uris.len(), 2);
    assert!(uris[0].starts_with("layers/h/instances/") && uris[0].ends_with("/index.m3u8"));
    assert!(uris[1].starts_with("layers/l/instances/") && uris[1].ends_with("/index.m3u8"));

    for uri in uris {
        let layer_resp = app
            .clone()
            .oneshot(request(
                Method::GET,
                &format!("/hls/v1/live/hls_sim/{uri}"),
                Body::empty(),
            ))
            .await
            .unwrap();
        assert_eq!(layer_resp.status(), StatusCode::OK);
        let text = String::from_utf8(
            to_bytes(layer_resp.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(matches!(
            hls_formats::parser::parse_playlist(&text).unwrap(),
            hls_formats::playlist::HlsPlaylist::Media(_)
        ));
    }

    pub_handle.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test]
async fn simulcast_audio_only_query_propagation_encoded_rid_eos_grace_and_error_precedence() {
    #[derive(Debug)]
    struct OnlySpecialLayer;
    impl Authenticator for OnlySpecialLayer {
        fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(async { Ok(Identity::authenticated("iss", "viewer")) })
        }
    }
    impl AccessPolicy for OnlySpecialLayer {
        fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
            match input.action {
                Action::Play(play) => match play.options.preferred_layer() {
                    None | Some("h/1") => Ok(Decision::Allow(Approval::default())),
                    Some(_) => Ok(Decision::Deny),
                },
                _ => Ok(Decision::Allow(Approval::default())),
            }
        }
    }

    let (handle, center_task) = spawn_center();
    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .init_timeout(Duration::from_millis(120))
            .eos_grace(Duration::from_secs(5))
            .build()
            .unwrap(),
    );
    let app = cmaf_router(
        &handle,
        packager.clone(),
        AdmissionService::new(Arc::new(OnlySpecialLayer), Arc::new(OnlySpecialLayer)),
        ObservabilityHub::noop(),
    );

    // 1. Simulcast stream where layer "denied" is 403 and permitted layer "h/1" has no frames yet ->
    //    must return 503 Service Unavailable (InitTimeout), NOT 403 or 404!
    let silent_sid = StreamIdentifier::new("live".into(), "sim_err".into()).unwrap();
    let mut silent_req = PublishRequest::new(PublishProtocol::WebRTC, silent_sid);
    silent_req.track_ids = StreamTrackIds {
        simulcast_rids: vec!["denied".to_owned(), "h/1".to_owned()],
        announced_video_codec: Some(VideoCodecCommon::VP8),
        announced_audio_codec: Some(AudioCodecCommon::AAC),
        complete: true,
        ..Default::default()
    };
    let mut silent_pub = handle.publish(silent_req).await.unwrap();
    silent_pub.ignore_control();

    for path in [
        "/hls/v1/live/sim_err/master.m3u8",
        "/dash/v1/live/sim_err/manifest.mpd",
    ] {
        let resp = app
            .clone()
            .oneshot(request(Method::GET, path, Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
    }
    silent_pub.close().await.unwrap();

    // 2. Active simulcast stream with slash-containing rid "h/1" + audio track:
    let sid = StreamIdentifier::new("live".into(), "sim_rich".into()).unwrap();
    let mut req = PublishRequest::new(PublishProtocol::WebRTC, sid);
    req.track_ids = StreamTrackIds {
        simulcast_rids: vec!["denied".to_owned(), "h/1".to_owned()],
        announced_video_codec: Some(VideoCodecCommon::VP8),
        announced_audio_codec: Some(AudioCodecCommon::AAC),
        complete: true,
        ..Default::default()
    };
    let mut pub_handle = handle.publish(req).await.unwrap();
    pub_handle.ignore_control();

    let acfg = AudioConfig::from(AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap());
    let afmt = acfg.audio_format().unwrap();
    pub_handle
        .send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(acfg),
        })
        .await
        .unwrap();
    pub_handle
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(Vp8VideoConfig {
                width: Some(640),
                height: Some(360),
                ..Default::default()
            })),
            layer_id: Some("h/1".to_owned()),
        })
        .await
        .unwrap();
    for (ts, key) in [(0u64, true), (300_000_000, false), (450_000_000, false)] {
        let mut vinfo = VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            if key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_nano(ts),
        );
        vinfo.layer_id = Some("h/1".to_owned());
        pub_handle
            .send(MediaFrame::Video {
                frame_info: vinfo,
                payload: VideoFrameUnit::Vp8 {
                    frame: Bytes::from_static(&[
                        0x30, 0x01, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xB4, 0x00,
                    ]),
                },
            })
            .await
            .unwrap();
        pub_handle
            .send(MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::AAC,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    ts,
                ),
                payload: Bytes::from_static(&[0x21, 0x00, 0x49, 0x90]),
            })
            .await
            .unwrap();
    }

    // `?tracks=audio` on simulcast stream takes single-stream audio branch and preserves `?tracks=audio`.
    let audio_master = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/sim_rich/master.m3u8?tracks=audio",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(audio_master.status(), StatusCode::OK);
    let audio_master_str = String::from_utf8(
        to_bytes(audio_master.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(audio_master_str.contains("/index.m3u8?tracks=audio"));

    let audio_index = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/sim_rich/index.m3u8?tracks=audio",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(audio_index.status(), StatusCode::OK);
    let audio_index_str = String::from_utf8(
        to_bytes(audio_index.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(audio_index_str.contains("/init.mp4?tracks=audio"));

    let audio_mpd = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/sim_rich/manifest.mpd?tracks=audio",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(audio_mpd.status(), StatusCode::OK);
    let audio_mpd_xml = String::from_utf8(
        to_bytes(audio_mpd.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(audio_mpd_xml.contains("init.mp4?tracks=audio"));
    assert!(audio_mpd_xml.contains("seg_$Number$.m4s?tracks=audio"));

    // Simulcast `?tracks=video` percent-encodes rid `"h/1"` -> `"layers/h%2F1/instances/{id}/index.m3u8?tracks=video"`.
    let video_master = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/sim_rich/master.m3u8?tracks=video",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(video_master.status(), StatusCode::OK);
    let video_master_str = String::from_utf8(
        to_bytes(video_master.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        video_master_str.contains("layers/h%2F1/instances/")
            && video_master_str.contains("/index.m3u8?tracks=video")
    );

    // Query-layer media playlist (`index.m3u8?layer=h%2F1`) propagates `?layer=h%2F1` to segments/parts.
    let qlayer_index = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/sim_rich/index.m3u8?layer=h%2F1",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(qlayer_index.status(), StatusCode::OK);
    let qlayer_str = String::from_utf8(
        to_bytes(qlayer_index.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(qlayer_str.contains("/init.mp4?layer=h%2F1"));

    let sim_mpd = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/sim_rich/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(sim_mpd.status(), StatusCode::OK);
    let sim_mpd_xml = String::from_utf8(
        to_bytes(sim_mpd.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(sim_mpd_xml.contains("<BaseURL>layers/h%2F1/instances/"));

    // Close publisher -> during `eos_grace`, both `master.m3u8` and `manifest.mpd` remain 200 OK!
    pub_handle.close().await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert_eq!(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/sim_rich/master.m3u8",
                Body::empty()
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/dash/v1/live/sim_rich/manifest.mpd",
                Body::empty()
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    packager.shutdown_and_wait().await;
    center_task.abort();
}
