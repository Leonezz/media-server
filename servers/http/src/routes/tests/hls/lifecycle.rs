use super::*;

#[tokio::test]
async fn cmaf_packager_max_limit_eos_eviction_empty_eos_idle_wakeup_and_drop_cleanup() {
    let (handle, center_task) = spawn_center();

    // An advertised EOS segment still owns capacity until its lease expires.
    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .max_packagers(1)
            .eos_grace(Duration::from_millis(250))
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 200_000_000,
                target_segment_duration_ns: 500_000_000,
                part_target_duration_ns: 100_000_000,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let app = cmaf_app(&handle, &packager);

    let publish_video = |name: &'static str| {
        let handle = handle.clone();
        async move {
            let sid = StreamIdentifier::new("live".into(), name.into()).unwrap();
            let mut req = PublishRequest::new(PublishProtocol::WebRTC, sid);
            req.track_ids = StreamTrackIds {
                announced_video_codec: Some(VideoCodecCommon::VP8),
                complete: true,
                ..Default::default()
            };
            let mut p = handle.publish(req).await.unwrap();
            p.ignore_control();
            p.send(MediaFrame::VideoConfig {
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
            for (ts, key) in [(0u64, true), (150_000_000, false), (300_000_000, false)] {
                p.send(MediaFrame::Video {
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
                        frame: vp8_sample(key, (320, 180)),
                    },
                })
                .await
                .unwrap();
            }
            p
        }
    };

    // Empty stream closing immediately must NOT occupy eos_grace capacity!
    let empty_sid = StreamIdentifier::new("live".into(), "empty_grace".into()).unwrap();
    let mut empty_req = PublishRequest::new(PublishProtocol::WebRTC, empty_sid);
    empty_req.track_ids = StreamTrackIds {
        announced_video_codec: Some(VideoCodecCommon::VP8),
        complete: true,
        ..Default::default()
    };
    let mut empty_pub = handle.publish(empty_req).await.unwrap();
    empty_pub.ignore_control();
    let waiter = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(request(
                Method::GET,
                "/hls/v1/live/empty_grace/index.m3u8",
                Body::empty(),
            ))
            .await
            .unwrap()
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    empty_pub.close().await.unwrap();
    assert_eq!(waiter.await.unwrap().status(), StatusCode::NOT_FOUND);
    assert_eq!(packager.active_packager_count(), 0);

    let pub1 = publish_video("cap1").await;
    let pub2 = publish_video("cap2").await;

    assert_eq!(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/cap1/index.m3u8",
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
                "/hls/v1/live/cap2/index.m3u8",
                Body::empty()
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );

    pub1.close().await.unwrap();
    for _ in 0..30 {
        let r = app
            .clone()
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/cap1/index.m3u8",
                Body::empty(),
            ))
            .await
            .unwrap();
        let text =
            String::from_utf8(to_bytes(r.into_body(), 16 * 1024).await.unwrap().to_vec()).unwrap();
        if text.contains("#EXT-X-ENDLIST") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/cap2/index.m3u8",
                Body::empty()
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/cap2/index.m3u8",
                Body::empty()
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    packager.shutdown_and_wait().await;

    // `?tracks=audio` on video-only `cap2` returns 406 Not Acceptable, and `/layers/missing/` returns 404.
    let packager2 = CmafPackagerManager::default();
    let app2 = cmaf_app(&handle, &packager2);
    assert_eq!(
        app2.clone()
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/cap2/index.m3u8?tracks=audio",
                Body::empty()
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_ACCEPTABLE
    );
    assert_eq!(
        app2.clone()
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/cap2/layers/missing/index.m3u8",
                Body::empty()
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    pub2.close().await.unwrap();
    packager2.shutdown_and_wait().await;

    // 2. Idle timeout wakes blocked `index.m3u8` waiter immediately instead of hanging until 5s `init_timeout`,
    //    and dropping embedded `Router` + `CmafPackagerManager` aborts background subscriptions cleanly.
    let idle_sid = StreamIdentifier::new("live".into(), "quiet_idle".into()).unwrap();
    let mut idle_req = PublishRequest::new(PublishProtocol::WebRTC, idle_sid);
    idle_req.track_ids = StreamTrackIds {
        announced_video_codec: Some(VideoCodecCommon::VP8),
        complete: true,
        ..Default::default()
    };
    let mut idle_pub = handle.publish(idle_req).await.unwrap();
    idle_pub.ignore_control();

    let fast_idle_packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .idle_timeout(Duration::from_secs(1))
            .init_timeout(Duration::from_secs(5))
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 200_000_000,
                target_segment_duration_ns: 500_000_000,
                part_target_duration_ns: 100_000_000,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let idle_app = cmaf_app(&handle, &fast_idle_packager);
    let started = tokio::time::Instant::now();
    let idle_resp = idle_app
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/quiet_idle/index.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(idle_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "idle timeout must wake waiters promptly rather than waiting full 5s init_timeout"
    );
    drop(fast_idle_packager);

    // Embedded drop cleanup test: start a live packager and drop all manager/router clones without calling shutdown.
    let drop_pub = publish_video("drop_clean").await;
    let drop_sid = StreamIdentifier::new("live".into(), "drop_clean".into()).unwrap();
    {
        let temp_app = cmaf_router(
            &handle,
            CmafPackagerManager::default(),
            AdmissionService::local_development(),
            ObservabilityHub::noop(),
        );
        assert_eq!(
            temp_app
                .oneshot(request(
                    Method::GET,
                    "/hls/v1/live/drop_clean/index.m3u8",
                    Body::empty()
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            handle.describe(&drop_sid).await.unwrap().subscribers.len(),
            1
        );
    }
    tokio::time::timeout(Duration::from_secs(1), async {
        while !handle
            .describe(&drop_sid)
            .await
            .unwrap()
            .subscribers
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect(
        "dropping CmafPackagerManager must abort background packager task and release subscription",
    );

    drop_pub.close().await.unwrap();
    idle_pub.close().await.unwrap();
    center_task.abort();
}

/// Regression test for Comment #3:
/// 1. Same-name republish (`A` 320x180 -> `B` 640x360) binds derived HLS and DASH asset URIs to
///    non-reusable window `instance_id`s so A's saved URLs NEVER return B's 640x360 bytes (serving
///    A's retained 320x180 window during `eos_grace`, and `404` after eviction/close, while fresh
///    manifests serve B's 640x360).
/// 2. Idle timeout eviction while stream remains live returns `404` for old instance URLs without
///    lazily respawning a new packager.
#[tokio::test]
async fn republish_and_idle_eviction_isolate_derived_hls_and_dash_instance_assets() {
    let (handle, center_task) = spawn_center();

    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .idle_timeout(Duration::from_millis(1000))
            .eos_grace(Duration::from_millis(250))
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 200_000_000,
                target_segment_duration_ns: 500_000_000,
                part_target_duration_ns: 100_000_000,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let app = cmaf_app(&handle, &packager);

    let publish_with_resolution = |name: &'static str, width: u32, height: u32| {
        let handle = handle.clone();
        async move {
            let sid = StreamIdentifier::new("live".into(), name.into()).unwrap();
            let mut req = PublishRequest::new(PublishProtocol::WebRTC, sid);
            req.track_ids = StreamTrackIds {
                announced_video_codec: Some(VideoCodecCommon::VP8),
                complete: true,
                ..Default::default()
            };
            let mut p = handle.publish(req).await.unwrap();
            p.ignore_control();
            p.send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(Vp8VideoConfig {
                    width: Some(width),
                    height: Some(height),
                    ..Default::default()
                })),
                layer_id: None,
            })
            .await
            .unwrap();
            for (ts, key) in [
                (0u64, true),
                (150_000_000, false),
                (300_000_000, true),
                (450_000_000, false),
            ] {
                p.send(MediaFrame::Video {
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
                        frame: vp8_sample(key, (width, height)),
                    },
                })
                .await
                .unwrap();
            }
            p
        }
    };

    // --- Part 1: Publisher A (320x180) -> Publisher B (640x360) under same stream name ---
    let pub_a = publish_with_resolution("repub", 320, 180).await;

    let hls_a_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/repub/index.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(hls_a_resp.status(), StatusCode::OK);
    let hls_a_body = String::from_utf8(
        to_bytes(hls_a_resp.into_body(), 32 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Media(hls_a_media) =
        hls_formats::parser::parse_playlist(&hls_a_body).unwrap()
    else {
        panic!("expected media playlist");
    };
    let prefix_a = extract_hls_instance_prefix(&hls_a_media);

    let mpd_a_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/repub/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(mpd_a_resp.status(), StatusCode::OK);
    let mpd_a_xml = String::from_utf8(
        to_bytes(mpd_a_resp.into_body(), 32 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let mpd_a = dash_formats::parser::parse_mpd(&mpd_a_xml).unwrap();
    let dash_base_a = mpd_a.periods[0].adaptation_sets[0].representations[0]
        .base_url
        .clone()
        .unwrap();
    assert_eq!(dash_base_a, prefix_a);

    // Wait until `seg_0.m4s` is finalized on A before closing A.
    let hls_a_init_url = format!("/hls/v1/live/repub/{prefix_a}init.mp4");
    let hls_a_seg0_url = format!("/hls/v1/live/repub/{prefix_a}seg_0.m4s");
    let hls_a_part0_url = format!("/hls/v1/live/repub/{prefix_a}part_0_0.m4s");
    let hls_a_index_url = format!("/hls/v1/live/repub/{prefix_a}index.m3u8");
    let dash_a_init_url = format!("/dash/v1/live/repub/{dash_base_a}init.mp4");
    let dash_a_seg0_url = format!("/dash/v1/live/repub/{dash_base_a}seg_0.m4s");

    for _ in 0..30 {
        let r = app
            .clone()
            .oneshot(request(Method::GET, &hls_a_seg0_url, Body::empty()))
            .await
            .unwrap();
        if r.status() == StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Close Publisher A and immediately republish Publisher B (640x360) with the SAME stream name!
    // The initial snapshot can contain only a PART. Obtain the playlist
    // advertising the parent before relying on its availability promise.
    let published = app
        .clone()
        .oneshot(request(Method::GET, &hls_a_index_url, Body::empty()))
        .await
        .unwrap();
    let published = String::from_utf8(
        to_bytes(published.into_body(), 32 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(published.contains("seg_0.m4s"));
    pub_a.close().await.unwrap();
    let pub_b = publish_with_resolution("repub", 640, 360).await;

    // Fresh manifest/playlist requests resolve to Publisher B (640x360) with a distinct instance_id.
    let hls_b_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/repub/index.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(hls_b_resp.status(), StatusCode::OK);
    let hls_b_text = String::from_utf8(
        to_bytes(hls_b_resp.into_body(), 32 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Media(hls_b_media) =
        hls_formats::parser::parse_playlist(&hls_b_text).unwrap()
    else {
        panic!("expected media playlist");
    };
    let prefix_b = extract_hls_instance_prefix(&hls_b_media);
    assert_ne!(prefix_a, prefix_b);

    let mpd_b_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/repub/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    let mpd_b_bytes = to_bytes(mpd_b_resp.into_body(), 32 * 1024).await.unwrap();
    let mpd_b =
        dash_formats::parser::parse_mpd(std::str::from_utf8(&mpd_b_bytes).unwrap()).unwrap();
    assert_eq!(
        mpd_b.periods[0].adaptation_sets[0].representations[0].width,
        Some(640)
    );
    assert_eq!(
        mpd_b.periods[0].adaptation_sets[0].representations[0]
            .base_url
            .as_deref(),
        Some(prefix_b.as_str())
    );

    // While A is still in `eos_grace`, A's saved URLs serve ONLY A's 320x180 bytes (NEVER B's 640x360)!
    for (init_u, seg_u) in [
        (&hls_a_init_url, &hls_a_seg0_url),
        (&dash_a_init_url, &dash_a_seg0_url),
    ] {
        let init_resp = app
            .clone()
            .oneshot(request(Method::GET, init_u, Body::empty()))
            .await
            .unwrap();
        if init_resp.status() == StatusCode::OK {
            let mut combined = to_bytes(init_resp.into_body(), 256 * 1024)
                .await
                .unwrap()
                .to_vec();
            let seg_resp = app
                .clone()
                .oneshot(request(Method::GET, seg_u, Body::empty()))
                .await
                .unwrap();
            assert_eq!(seg_resp.status(), StatusCode::OK);
            combined.extend_from_slice(&to_bytes(seg_resp.into_body(), 256 * 1024).await.unwrap());
            let (dims, _) = inspect_fmp4_fragments(&combined);
            assert_eq!(
                dims,
                Some((320, 180)),
                "A's instance URL must never serve B's 640x360 bytes"
            );
        } else {
            assert_eq!(init_resp.status(), StatusCode::NOT_FOUND);
        }
    }

    // The playlist is withdrawn first. A late segment GET must still see A.
    tokio::time::sleep(Duration::from_millis(320)).await;
    let mut saved = Vec::new();
    for old_url in [&hls_a_init_url, &hls_a_seg0_url] {
        let resp = app
            .clone()
            .oneshot(request(Method::GET, old_url, Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{old_url}");
        saved.extend_from_slice(&to_bytes(resp.into_body(), 256 * 1024).await.unwrap());
    }
    assert_eq!(inspect_fmp4_fragments(&saved).0, Some((320, 180)));
    let wrong_tracks = format!("{hls_a_seg0_url}?tracks=audio");
    assert_eq!(
        app.clone()
            .oneshot(request(Method::GET, &wrong_tracks, Body::empty()))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    for old_url in [
        &hls_a_index_url,
        &hls_a_part0_url,
        &dash_a_init_url,
        &dash_a_seg0_url,
    ] {
        let resp = app
            .clone()
            .oneshot(request(Method::GET, old_url, Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{old_url}");
    }

    // Meanwhile B's instance URLs serve B's 640x360 init segment cleanly!
    let b_init_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/hls/v1/live/repub/{prefix_b}init.mp4"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(b_init_resp.status(), StatusCode::OK);
    let b_init_bytes = to_bytes(b_init_resp.into_body(), 256 * 1024).await.unwrap();
    let mut b_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    b_demux.push_bytes(&b_init_bytes, &mut Vec::new()).unwrap();
    assert_eq!(
        b_demux.file_info().and_then(|i| i.width.zip(i.height)),
        Some((640, 360))
    );

    // --- Part 2: Idle eviction while B is STILL live -> old instance URLs return 404 and do NOT respawn! ---
    tokio::time::timeout(Duration::from_secs(3), async {
        while packager.active_packager_count() > 0 {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("timed out waiting for idle packager eviction");
    assert_eq!(packager.active_packager_count(), 0);
    // B may also have advertised a complete segment before going idle.
    tokio::time::sleep(Duration::from_millis(750)).await;
    for evicted_url in [
        hls_a_init_url,
        hls_a_seg0_url,
        format!("/hls/v1/live/repub/{prefix_b}index.m3u8"),
        format!("/hls/v1/live/repub/{prefix_b}init.mp4"),
        format!("/hls/v1/live/repub/{prefix_b}part_0_0.m4s"),
        format!("/dash/v1/live/repub/{prefix_b}init.mp4"),
        format!("/dash/v1/live/repub/{prefix_b}seg_0.m4s"),
    ] {
        let resp = app
            .clone()
            .oneshot(request(Method::GET, &evicted_url, Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{evicted_url}");
        assert_eq!(
            packager.active_packager_count(),
            0,
            "evicted instance URL `{evicted_url}` must never lazily respawn a packager"
        );
    }

    pub_b.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}

/// Regression test for Comment #11: if Request A pauses after `describe_layer` (observing stale
/// `pub_key_A`) while Stream B replaces Stream A and Request B commits B's packager, Request A
/// detects the slot generation advance, re-describes B, and returns B's existing packager handle
/// without overwriting or cancelling B.
#[tokio::test]
async fn stale_describe_layer_result_never_overwrites_or_cancels_newer_publication() {
    let (handle, center_task) = spawn_center();
    let packager = CmafPackagerManager::default();
    let local_auth = AdmissionService::local_development();
    let loopback = Some("127.0.0.1:4321".parse().unwrap());
    let sid = StreamIdentifier::new("live".into(), "race_slot".into()).unwrap();

    let publish_gen = |width: u32, height: u32| {
        let handle = handle.clone();
        let sid = sid.clone();
        async move {
            let mut req = PublishRequest::new(PublishProtocol::WebRTC, sid);
            req.track_ids = StreamTrackIds {
                announced_video_codec: Some(VideoCodecCommon::VP8),
                complete: true,
                ..Default::default()
            };
            let mut p = handle.publish(req).await.unwrap();
            p.ignore_control();
            p.send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(Vp8VideoConfig {
                    width: Some(width),
                    height: Some(height),
                    ..Default::default()
                })),
                layer_id: None,
            })
            .await
            .unwrap();
            for (ts, key) in [(0u64, true), (250_000_000, false), (350_000_000, false)] {
                p.send(MediaFrame::Video {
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
                        frame: vp8_sample(key, (width, height)),
                    },
                })
                .await
                .unwrap();
            }
            p
        }
    };

    let pub_a = publish_gen(320, 180).await;

    let entered_hook = Arc::new(Notify::new());
    let release_hook = Arc::new(Notify::new());
    {
        let entered = entered_hook.clone();
        let release = release_hook.clone();
        packager.set_after_describe_hook(async move {
            entered.notify_one();
            release.notified().await;
        });
    }

    let auth_req_a = authorize(
        &local_auth,
        RequestMeta::new(AuthProtocol::Hls, loopback, None),
        PlayIntent {
            stream: sid.clone(),
            options: PlaybackOptions::default(),
        },
        &AuthCredential::None,
    )
    .await
    .unwrap();

    let req_a_task = tokio::spawn({
        let packager = packager.clone();
        let handle = handle.clone();
        let auth_req_a = auth_req_a.clone();
        async move {
            packager
                .get_or_start(&auth_req_a, &handle, &ObservabilityHub::noop())
                .await
                .unwrap()
        }
    });

    // Wait until Request A has completed `describe_layer` for Stream A and paused before locking!
    entered_hook.notified().await;

    // Close Stream A, publish Stream B (640x360), and let Request B register B's packager!
    pub_a.close().await.unwrap();
    let pub_b = publish_gen(640, 360).await;

    let auth_req_b = authorize(
        &local_auth,
        RequestMeta::new(AuthProtocol::Hls, loopback, None),
        PlayIntent {
            stream: sid,
            options: PlaybackOptions::default(),
        },
        &AuthCredential::None,
    )
    .await
    .unwrap();
    let handle_b = packager
        .get_or_start(&auth_req_b, &handle, &ObservabilityHub::noop())
        .await
        .unwrap();
    let init_b = handle_b.get_init(auth_req_b.grant()).await.unwrap();
    assert_eq!(init_b.video_dimensions, Some((640, 360)));

    // Release Request A -> it must NOT overwrite or cancel B; it must return B's exact handle!
    release_hook.notify_one();
    let handle_from_a = req_a_task.await.unwrap();
    assert!(
        Arc::ptr_eq(&handle_from_a, &handle_b),
        "stale Request A must adopt B's handle rather than overwriting B"
    );
    assert_eq!(handle_from_a.instance_id(), handle_b.instance_id());
    assert!(!handle_b.is_closed_or_failed());

    handle_b.wait_ready(auth_req_b.grant()).await.unwrap();
    let init_after = handle_b.get_init(auth_req_b.grant()).await.unwrap();
    assert_eq!(init_after.video_dimensions, Some((640, 360)));

    pub_b.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}
