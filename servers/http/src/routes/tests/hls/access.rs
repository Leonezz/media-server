use super::*;

#[tokio::test]
async fn hls_validation_auth_and_missing_stream() {
    let public_auth = AdmissionService::public_playback(vec![PlayIntent {
        stream: StreamIdentifier::new("live".into(), "pubhls".into()).unwrap(),
        options: Default::default(),
    }])
    .unwrap();
    let (handle, center_task) = spawn_center();

    let app = cmaf_router(
        &handle,
        Default::default(),
        public_auth,
        ObservabilityHub::noop(),
    );

    assert_eq!(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/pubhls/master.m3u8",
                Body::empty()
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    // Un-instanced direct derived assets return 404 when authorized, 403 when unauthorized.
    for uninstanced in [
        "/hls/v1/live/pubhls/init.mp4",
        "/hls/v1/live/pubhls/seg_0.m4s",
        "/hls/v1/live/pubhls/part_0_0.m4s",
        "/hls/v1/live/pubhls/layers/h/init.mp4",
    ] {
        assert_eq!(
            app.clone()
                .oneshot(request(Method::GET, uninstanced, Body::empty()))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND,
            "{uninstanced}"
        );
    }
    assert_eq!(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/other/master.m3u8",
                Body::empty()
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/other/init.mp4",
                Body::empty()
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    for bad in [
        "/hls/v1/live/pubhls/layers/%2E/index.m3u8",
        "/dash/v1/live/pubhls/layers/%2E%2E/manifest.mpd",
        "/hls/v1/live/pubhls/index.m3u8?layer=..",
        "/hls/v1/live/pubhls/index.m3u8?_HLS_part=1",
        "/hls/v1/live/pubhls/init.mp4?_HLS_msn=0",
        "/hls/v1/live/pubhls/instances/abc123/init.mp4?_HLS_msn=0",
        "/hls/v1/live/pubhls/layers/h/master.m3u8",
        "/hls/v1/live/pubhls/instances/abc123/master.m3u8",
        "/hls/v1/live/pubhls/layers/h/instances/abc123/master.m3u8",
        "/hls/v1/live/pubhls/layers/h/index.m3u8?layer=l",
        "/hls/v1/live/pubhls/unknown.txt",
    ] {
        assert_eq!(
            app.clone()
                .oneshot(request(Method::GET, bad, Body::empty()))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
    center_task.abort();
}

#[tokio::test]
async fn hls_and_dash_enforce_head_405_query_scope_ended_empty_404_and_sublayer_auth() {
    #[derive(Debug)]
    struct DenyFixedLayers;
    impl Authenticator for DenyFixedLayers {
        fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(async { Ok(Identity::authenticated("iss", "viewer")) })
        }
    }
    impl AccessPolicy for DenyFixedLayers {
        fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
            match input.action {
                Action::Play(play) => match play.options.preferred_layer() {
                    None => Ok(Decision::Allow(Approval::default())),
                    Some(_) => Ok(Decision::Deny),
                },
                _ => Ok(Decision::Allow(Approval::default())),
            }
        }
    }

    let (handle, center_task) = spawn_center();
    let packager = CmafPackagerManager::default();
    let deny_layers_auth =
        AdmissionService::new(Arc::new(DenyFixedLayers), Arc::new(DenyFixedLayers));
    let app = cmaf_router(
        &handle,
        packager.clone(),
        deny_layers_auth,
        ObservabilityHub::noop(),
    );

    // 1. HEAD is rejected with 405 Method Not Allowed on entry-point AND instance-bound HLS/DASH routes.
    for path in [
        "/hls/v1/live/s/index.m3u8",
        "/hls/v1/live/s/instances/abc123/index.m3u8",
        "/hls/v1/live/s/layers/h/instances/abc123/seg_0.m4s",
        "/dash/v1/live/s/manifest.mpd",
        "/dash/v1/live/s/instances/abc123/seg_0.m4s",
        "/dash/v1/live/s/layers/h/instances/abc123/seg_0.m4s",
    ] {
        let resp = app
            .clone()
            .oneshot(request(Method::HEAD, path, Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
    }

    // 2. OPTIONS exposes GET, OPTIONS (without HEAD) for HLS and DASH.
    let opts = app
        .clone()
        .oneshot(request(
            Method::OPTIONS,
            "/dash/v1/live/s/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(
        opts.headers()
            .get(header::ACCESS_CONTROL_ALLOW_METHODS)
            .and_then(|v| v.to_str().ok()),
        Some("GET, OPTIONS")
    );

    // 3. DASH rejects `replayGops` with 400 Bad Request.
    let dash_bad = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/s/manifest.mpd?replayGops=1",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(dash_bad.status(), StatusCode::BAD_REQUEST);

    // 4. Publisher closes before producing any init -> 404 immediately instead of hanging until timeout.
    let empty_sid = StreamIdentifier::new("live".into(), "empty_close".into()).unwrap();
    let mut empty_req = PublishRequest::new(PublishProtocol::WebRTC, empty_sid);
    empty_req.track_ids = StreamTrackIds {
        announced_video_codec: Some(VideoCodecCommon::VP8),
        ..Default::default()
    };
    let mut empty_pub = handle.publish(empty_req).await.unwrap();
    empty_pub.ignore_control();
    let empty_app = app.clone();
    let fetch_task = tokio::spawn(async move {
        empty_app
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/empty_close/index.m3u8",
                Body::empty(),
            ))
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    empty_pub.close().await.unwrap();
    let empty_resp = tokio::time::timeout(Duration::from_secs(1), fetch_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(empty_resp.status(), StatusCode::NOT_FOUND);

    // 5. Simulcast master/manifest with all sub-layers denied by policy -> 403 Forbidden.
    let sim_sid = StreamIdentifier::new("live".into(), "auth_sim".into()).unwrap();
    let mut sim_req = PublishRequest::new(PublishProtocol::WebRTC, sim_sid);
    sim_req.track_ids = StreamTrackIds {
        simulcast_rids: vec!["h".to_owned(), "l".to_owned()],
        announced_video_codec: Some(VideoCodecCommon::VP8),
        announced_audio_codec: Some(AudioCodecCommon::AAC),
        ..Default::default()
    };
    let mut sim_pub = handle.publish(sim_req).await.unwrap();
    sim_pub.ignore_control();
    sim_pub
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(Vp8VideoConfig::default())),
            layer_id: Some("h".to_owned()),
        })
        .await
        .unwrap();

    for path in [
        "/hls/v1/live/auth_sim/master.m3u8",
        "/dash/v1/live/auth_sim/manifest.mpd",
    ] {
        let resp = app
            .clone()
            .oneshot(request(Method::GET, path, Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(packager.active_packager_count(), 0);

    sim_pub.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test]
async fn cache_control_headers_and_shared_packager_subscription_privacy() {
    let policy = Arc::new(Policy::default());
    let (handle, center_task) = spawn_center();
    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 300_000_000,
                target_segment_duration_ns: 1_000_000_000,
                part_target_duration_ns: 150_000_000,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let app = cmaf_router(
        &handle,
        packager.clone(),
        AdmissionService::new(policy.clone(), policy),
        ObservabilityHub::noop(),
    );

    let sid = StreamIdentifier::new("live".into(), "priv_cc".into()).unwrap();
    let mut pub_handle = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid.clone()))
        .await
        .unwrap();
    pub_handle.ignore_control();

    let acfg = AudioConfig::from(AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap());
    let afmt = acfg.audio_format().unwrap();
    pub_handle
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(Vp8VideoConfig {
                width: Some(320),
                height: Some(180),
                ..Default::default()
            })),
            layer_id: None,
        })
        .await
        .unwrap();
    pub_handle
        .send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(acfg),
        })
        .await
        .unwrap();
    for (ts, key) in [
        (0u64, true),
        (200_000_000, false),
        (400_000_000, true),
        (600_000_000, false),
    ] {
        pub_handle
            .send(MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    if key {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(ts),
                ),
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

    let authed_get = |uri: &str| {
        let mut req = request(Method::GET, uri, Body::empty());
        req.extensions_mut().insert(ConnectInfo(
            "198.51.100.77:54321".parse::<SocketAddr>().unwrap(),
        ));
        req.headers_mut()
            .insert(header::AUTHORIZATION, "Bearer approved".parse().unwrap());
        req
    };

    let mut inst_prefix = None;
    for uri in [
        "/hls/v1/live/priv_cc/master.m3u8",
        "/hls/v1/live/priv_cc/index.m3u8",
        "/dash/v1/live/priv_cc/manifest.mpd",
    ] {
        let resp = app.clone().oneshot(authed_get(uri)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        assert_eq!(
            resp.headers()[header::CACHE_CONTROL],
            "private, no-cache, no-store",
            "{uri}"
        );
        if uri.ends_with("index.m3u8") {
            let text = String::from_utf8(
                to_bytes(resp.into_body(), 32 * 1024)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            let hls_formats::playlist::HlsPlaylist::Media(media) =
                hls_formats::parser::parse_playlist(&text).unwrap()
            else {
                panic!("expected media playlist");
            };
            inst_prefix = Some(extract_hls_instance_prefix(&media));
        }
    }
    let inst_prefix = inst_prefix.unwrap();

    // Verify shared CmafPackagerManager subscription does NOT leak first viewer's peer_addr or attributes.
    let desc = handle.describe(&sid).await.unwrap();
    let sub = desc.subscribers.values().next().unwrap();
    assert_eq!(sub.endpoint.peer_addr, None);
    assert_eq!(sub.attributes, PublicAttributes::default());

    let hls_seg0 = format!("/hls/v1/live/priv_cc/{inst_prefix}seg_0.m4s");
    for _ in 0..30 {
        let r = app.clone().oneshot(authed_get(&hls_seg0)).await.unwrap();
        if r.status() == StatusCode::OK {
            assert_eq!(r.headers()[header::CACHE_CONTROL], "private, no-store");
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    for uri in [
        format!("/hls/v1/live/priv_cc/{inst_prefix}init.mp4"),
        format!("/hls/v1/live/priv_cc/{inst_prefix}part_0_0.m4s"),
        format!("/dash/v1/live/priv_cc/{inst_prefix}init.mp4"),
        format!("/dash/v1/live/priv_cc/{inst_prefix}seg_0.m4s"),
        "/fmp4/v1/live/priv_cc.mp4".to_owned(),
        "/live_stream/v1/live/priv_cc.flv".to_owned(),
    ] {
        let resp = app.clone().oneshot(authed_get(&uri)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        assert_eq!(
            resp.headers()[header::CACHE_CONTROL],
            "private, no-store",
            "{uri}"
        );
    }

    pub_handle.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}

/// Regression test for Comment #14: `authorize_sub_play` binds `AuthorizedRequest<PlayIntent>`
/// directly to `CmafPackagerManager::get_or_start`, so the permitted sub-layer's RID, tracks,
/// and replay options match the actual `StreamCenter` subscription while denied layers never
/// spawn a packager.
#[tokio::test]
async fn simulcast_sub_play_binds_authorized_rid_tracks_and_options_to_subscription() {
    #[derive(Debug)]
    struct AllowOnlyLowLayer;
    impl Authenticator for AllowOnlyLowLayer {
        fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(async { Ok(Identity::authenticated("iss", "sub-viewer")) })
        }
    }
    impl AccessPolicy for AllowOnlyLowLayer {
        fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
            match input.action {
                Action::Play(play) => match play.options.preferred_layer() {
                    None | Some("l") => Ok(Decision::Allow(Approval::default())),
                    Some(_) => Ok(Decision::Deny),
                },
                _ => Ok(Decision::Deny),
            }
        }
    }

    let (handle, center_task) = spawn_center();
    let packager = CmafPackagerManager::default();
    let app = cmaf_router(
        &handle,
        packager.clone(),
        AdmissionService::new(Arc::new(AllowOnlyLowLayer), Arc::new(AllowOnlyLowLayer)),
        ObservabilityHub::noop(),
    );

    let sid = StreamIdentifier::new("live".into(), "sim_sub_bind".into()).unwrap();
    let mut req = PublishRequest::new(PublishProtocol::WebRTC, sid.clone());
    req.track_ids = StreamTrackIds {
        simulcast_rids: vec!["denied".to_owned(), "l".to_owned(), "h".to_owned()],
        announced_video_codec: Some(VideoCodecCommon::VP8),
        announced_audio_codec: Some(AudioCodecCommon::AAC),
        complete: true,
        ..Default::default()
    };
    let mut pub_handle = handle.publish(req).await.unwrap();
    pub_handle.ignore_control();

    for (rid, w, h) in [("denied", 1920, 1080), ("h", 1280, 720), ("l", 320, 180)] {
        pub_handle
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(Vp8VideoConfig {
                    width: Some(w),
                    height: Some(h),
                    ..Default::default()
                })),
                layer_id: Some(rid.to_owned()),
            })
            .await
            .unwrap();
        let mut vinfo = VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_nano(0),
        );
        vinfo.layer_id = Some(rid.to_owned());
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
    }

    let resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/sim_sub_bind/master.m3u8?tracks=video",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let m3u8 = String::from_utf8(
        to_bytes(resp.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Master(master) =
        hls_formats::parser::parse_playlist(&m3u8).unwrap()
    else {
        panic!("expected master playlist");
    };
    assert_eq!(master.variants.len(), 1);
    assert!(
        master.variants[0].uri.starts_with("layers/l/instances/")
            && master.variants[0].uri.ends_with("/index.m3u8?tracks=video")
    );
    assert_eq!(packager.active_packager_count(), 1);

    let desc = handle.describe(&sid).await.unwrap();
    assert_eq!(
        desc.subscribers.len(),
        1,
        "denied layers must never spawn a packager or StreamCenter subscription"
    );
    let sub = desc.subscribers.values().next().unwrap();
    assert_eq!(sub.options.preferred_layer(), Some("l"));
    assert_eq!(sub.options.tracks(), TrackSelection::VideoOnly);
    assert_eq!(sub.options.replay(), ReplayPolicy::default());

    pub_handle.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}
