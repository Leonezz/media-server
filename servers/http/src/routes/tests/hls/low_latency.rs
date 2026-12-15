use super::*;

#[tokio::test]
async fn cold_blocking_reload_rejects_impossible_future_msn_before_init() {
    let (handle, center_task) = spawn_center();
    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .block_timeout(Duration::from_millis(300))
            .build()
            .unwrap(),
    );
    let app = cmaf_app(&handle, &packager);
    let sid = StreamIdentifier::new("live".into(), "cold".into()).unwrap();
    let mut publication = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    publication.ignore_control();
    let response = app
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/cold/index.m3u8?_HLS_msn=999999&_HLS_part=0",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    publication.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test]
async fn hls_ll_hls_blocking_reload_preload_hint_and_segments_roundtrip() {
    let (handle, center_task) = spawn_center();
    let hub = ObservabilityHub::with_defaults();

    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 400_000_000,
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
        AdmissionService::local_development(),
        hub.clone(),
    );

    let sid = StreamIdentifier::new("live".into(), "hls_rt".into()).unwrap();
    let mut pub_handle = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    pub_handle.ignore_control();

    let vcfg = VideoConfig::from(Vp8VideoConfig {
        width: Some(320),
        height: Some(180),
        ..Vp8VideoConfig::default()
    });
    let acfg = AudioConfig::from(AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap());
    let afmt = acfg.audio_format().unwrap();
    pub_handle
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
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

    async fn send_pair(pub_handle: &mut stream_center::events::Publication, ts_ns: u64, key: bool) {
        let vf = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                if key {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_nano(ts_ns),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[
                    0x30, 0x01, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xB4, 0x00,
                ]),
            },
        };
        let af = MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                ts_ns,
            ),
            payload: Bytes::from_static(&[0x21, 0x00, 0x49, 0x90]),
        };
        pub_handle.send(vf).await.unwrap();
        pub_handle.send(af).await.unwrap();
    }

    // Initial 300ms: triggers 1 part (at 200ms).
    send_pair(&mut pub_handle, 0, true).await;
    send_pair(&mut pub_handle, 200_000_000, false).await;

    let master_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/hls_rt/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(master_resp.status(), StatusCode::OK);
    let master_text = String::from_utf8(
        to_bytes(master_resp.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Master(master) =
        hls_formats::parser::parse_playlist(&master_text).unwrap()
    else {
        panic!("expected master playlist");
    };
    assert!(
        !master.independent_segments,
        "live video master must not declare #EXT-X-INDEPENDENT-SEGMENTS when non-keyframe ceiling cuts are enabled"
    );
    // Live audio-only master (`?tracks=audio`) guarantees every segment is independent.
    let audio_master_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/hls_rt/master.m3u8?tracks=audio",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(audio_master_resp.status(), StatusCode::OK);
    let audio_master_text = String::from_utf8(
        to_bytes(audio_master_resp.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Master(audio_master) =
        hls_formats::parser::parse_playlist(&audio_master_text).unwrap()
    else {
        panic!("expected audio master");
    };
    assert!(audio_master.independent_segments);
    assert_eq!(master.variants.len(), 1);
    let variant_uri = &master.variants[0].uri;
    let inst_prefix = variant_uri
        .strip_suffix("index.m3u8")
        .expect("expected instances/{id}/index.m3u8 variant URI");
    assert!(inst_prefix.starts_with("instances/") && inst_prefix.ends_with('/'));
    assert_eq!(
        master.variants[0].codecs.as_deref(),
        Some("vp08.00.00.08,mp4a.40.2")
    );

    // Entry-point `index.m3u8` prefixes derived assets with `instances/{id}/`.
    let live_index = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/hls_rt/index.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(live_index.status(), StatusCode::OK);
    let live_text = String::from_utf8(
        to_bytes(live_index.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Media(live_media) =
        hls_formats::parser::parse_playlist(&live_text).unwrap()
    else {
        panic!("expected media playlist");
    };
    assert_eq!(extract_hls_instance_prefix(&live_media), inst_prefix);
    assert!(live_media.independent_segments);
    assert!(
        live_media
            .server_control
            .is_some_and(|s| s.can_block_reload)
    );
    assert!(!live_media.end_list);
    assert!(!live_media.preload_hints.is_empty());
    assert!(live_media.preload_hints[0].uri.starts_with(inst_prefix));

    // Instance-bound `instances/{id}/index.m3u8` emits sibling relative URIs (`init.mp4`, `part_...`).
    let bound_index = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/hls/v1/live/hls_rt/{variant_uri}"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(bound_index.status(), StatusCode::OK);
    let bound_text = String::from_utf8(
        to_bytes(bound_index.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Media(bound_media) =
        hls_formats::parser::parse_playlist(&bound_text).unwrap()
    else {
        panic!("expected media playlist");
    };
    assert_eq!(bound_media.init_map.as_ref().unwrap().uri, "init.mp4");

    // Start blocking playlist reload for msn=1, part=0 AND blocking preload part_1_0.m4s BEFORE segment 1 closes.
    let reload_uri = format!("/hls/v1/live/hls_rt/{variant_uri}?_HLS_msn=1&_HLS_part=0");
    let part_uri = format!("/hls/v1/live/hls_rt/{inst_prefix}part_1_0.m4s");
    let reload_task = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(request(Method::GET, &reload_uri, Body::empty()))
                .await
                .unwrap()
        }
    });
    let preload_task = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(request(Method::GET, &part_uri, Body::empty()))
                .await
                .unwrap()
        }
    });

    tokio::time::sleep(Duration::from_millis(30)).await;
    // Keyframe at 500ms cuts segment 0; frames at 700ms emit part_1_0.m4s.
    send_pair(&mut pub_handle, 500_000_000, true).await;
    send_pair(&mut pub_handle, 700_000_000, false).await;

    let reload_resp = tokio::time::timeout(Duration::from_secs(3), reload_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reload_resp.status(), StatusCode::OK);
    let part_resp = tokio::time::timeout(Duration::from_secs(3), preload_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(part_resp.status(), StatusCode::OK);
    assert!(
        !to_bytes(part_resp.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .is_empty()
    );

    // Finish publication -> final playlist has #EXT-X-ENDLIST and full seg_*.m4s demuxes cleanly.
    pub_handle.close().await.unwrap();
    let vod_like = {
        let mut parsed = None;
        for _ in 0..30 {
            let final_index = app
                .clone()
                .oneshot(request(
                    Method::GET,
                    &format!("/hls/v1/live/hls_rt/{variant_uri}"),
                    Body::empty(),
                ))
                .await
                .unwrap();
            assert_eq!(final_index.status(), StatusCode::OK);
            let final_text = String::from_utf8(
                to_bytes(final_index.into_body(), 64 * 1024)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            let hls_formats::playlist::HlsPlaylist::Media(media) =
                hls_formats::parser::parse_playlist(&final_text).unwrap()
            else {
                panic!("expected media playlist");
            };
            if media.end_list {
                parsed = Some(media);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        parsed.expect("expected ENDLIST after publisher close")
    };
    assert!(vod_like.end_list);
    assert!(vod_like.segments.len() >= 2);
    // Once ended with all-IDR segments, the retained VOD-like master CAN truthfully declare `#EXT-X-INDEPENDENT-SEGMENTS`.
    let ended_master_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/hls_rt/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(ended_master_resp.status(), StatusCode::OK);
    let ended_master_text = String::from_utf8(
        to_bytes(ended_master_resp.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Master(ended_master) =
        hls_formats::parser::parse_playlist(&ended_master_text).unwrap()
    else {
        panic!("expected ended master");
    };
    assert!(ended_master.independent_segments);

    let init_bytes = to_bytes(
        app.clone()
            .oneshot(request(
                Method::GET,
                &format!("/hls/v1/live/hls_rt/{inst_prefix}init.mp4"),
                Body::empty(),
            ))
            .await
            .unwrap()
            .into_body(),
        1024 * 1024,
    )
    .await
    .unwrap();
    let seg0_bytes = to_bytes(
        app.clone()
            .oneshot(request(
                Method::GET,
                &format!("/hls/v1/live/hls_rt/{inst_prefix}seg_0.m4s"),
                Body::empty(),
            ))
            .await
            .unwrap()
            .into_body(),
        1024 * 1024,
    )
    .await
    .unwrap();
    let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut out_frames = Vec::new();
    demux.push_bytes(&init_bytes, &mut out_frames).unwrap();
    demux.push_bytes(&seg0_bytes, &mut out_frames).unwrap();
    demux.finish_eof().unwrap();
    assert!(
        out_frames
            .iter()
            .any(|f| matches!(f, MediaFrame::Video { .. }))
    );
    assert!(
        out_frames
            .iter()
            .any(|f| matches!(f, MediaFrame::Audio { .. }))
    );

    assert!(
        hub.list_nodes(None, true)
            .iter()
            .any(|s| s.meta.kind == "cmaf_packager_session"),
        "expected cmaf_packager_session observability node"
    );

    packager.shutdown();
    center_task.abort();
}

/// Regression test for Comment #12: if `(msn, part_index)` is inserted into `CmafWindow` and
/// updates `cursor.latest_part = Some((msn, part_index))` right after `rx.borrow_and_update()`
/// and before `get_part_blocking` evaluates the cursor, `get_part_blocking` reads both
/// `part_cache` and `cursor` under one `window.read()` lock and returns the part immediately
/// without false `404` or waiting for a subsequent part.
#[tokio::test]
async fn get_part_blocking_returns_part_arriving_right_before_cursor_check_without_false_404() {
    let (handle, center_task) = spawn_center();

    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 400_000_000,
                target_segment_duration_ns: 1_000_000_000,
                part_target_duration_ns: 150_000_000,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let local_auth = AdmissionService::local_development();
    let loopback = Some("127.0.0.1:4321".parse().unwrap());
    let sid = StreamIdentifier::new("live".into(), "part_race".into()).unwrap();

    let mut req = PublishRequest::new(PublishProtocol::WebRTC, sid.clone());
    req.track_ids = StreamTrackIds {
        announced_video_codec: Some(VideoCodecCommon::VP8),
        complete: true,
        ..Default::default()
    };
    let mut pub_handle = handle.publish(req).await.unwrap();
    pub_handle.ignore_control();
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

    // Emit `part_0_0` (frames at 0ms and 160ms), leaving `part_0_1` NOT YET produced.
    for (ts, key) in [(0u64, true), (160_000_000, false)] {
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
    }

    let auth_req = authorize(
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
    let pkg_handle = packager
        .get_or_start(&auth_req, &handle, &ObservabilityHub::noop())
        .await
        .unwrap();
    pkg_handle.wait_ready(auth_req.grant()).await.unwrap();

    // Install deterministic hook right after `rx.borrow_and_update()` and before `window.read()`
    // inside `get_part_blocking(0, 1)`.
    let hook_entered = Arc::new(Notify::new());
    let hook_release = Arc::new(Notify::new());
    {
        let entered = hook_entered.clone();
        let release = hook_release.clone();
        pkg_handle.set_before_part_lock_hook(async move {
            entered.notify_one();
            release.notified().await;
        });
    }

    let part_task = tokio::spawn({
        let pkg_handle = pkg_handle.clone();
        let grant = auth_req.grant().clone();
        async move { pkg_handle.get_part_blocking(0, 1, &grant).await }
    });

    hook_entered.notified().await;

    // Produce `part_0_1` (without producing `part_0_2`!) while `get_part_blocking` is paused at the hook.
    for ts in [200_000_000u64, 360_000_000u64] {
        pub_handle
            .send(MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::CodedFrames,
                    MediaFrameTimestamp::with_timestamp_nano(ts),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: Bytes::from_static(&[0x31, 0x02, 0x00, 0x01, 0x02]),
                },
            })
            .await
            .unwrap();
    }

    // Wait until `part_0_1` is actually committed into the window (`wait_for_playlist(Some(0), Some(1))`).
    pkg_handle
        .wait_for_playlist(Some(0), Some(1), auth_req.grant())
        .await
        .unwrap();

    // Release `get_part_blocking(0, 1)` -> must return `Ok(bytes)` immediately!
    hook_release.notify_one();
    let part_bytes = tokio::time::timeout(Duration::from_millis(500), part_task)
        .await
        .expect("get_part_blocking must not block for a subsequent part")
        .unwrap()
        .expect("get_part_blocking must not return false 404 NotFound");
    assert!(!part_bytes.is_empty());

    pub_handle.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}
