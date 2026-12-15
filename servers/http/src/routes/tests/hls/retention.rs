use super::*;

/// Regression test for Round 5 Item [2]:
/// Multi-layer retention isolation across consecutive same-name publications:
/// - Publish A (`320x180`, simulcast RIDs `h`, `l`), fetch HLS master & DASH MPD, close A.
/// - Within retention (`eos_grace`), publish B (`640x360`, simulcast RIDs `h`, `m`), verify live master
///   lists only `h, m`, then close B so BOTH A and B are inside `eos_grace`.
/// - Fetching HLS master and DASH MPD must return 200 listing ONLY `h` and `m` (`640x360`, B's instances),
///   never mixing in A's stale `l` (`320x180`), while A's historical instance URL still reads only A.
#[tokio::test]
async fn retention_master_and_mpd_never_mix_layers_from_previous_publication() {
    let (handle, center_task) = spawn_center();

    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .eos_grace(Duration::from_secs(15))
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 200_000_000,
                target_segment_duration_ns: 500_000_000,
                part_target_duration_ns: 100_000_000,
                max_segment_duration_ns: 1_000_000_000,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let app = cmaf_app(&handle, &packager);

    let sid = StreamIdentifier::new("live".into(), "multi_gen_sim".into()).unwrap();

    // 1. Publish A (320x180, RIDs h, l).
    let mut req_a = PublishRequest::new(PublishProtocol::WebRTC, sid.clone());
    req_a.track_ids = StreamTrackIds {
        simulcast_rids: vec!["h".to_owned(), "l".to_owned()],
        announced_video_codec: Some(VideoCodecCommon::VP8),
        announced_audio_codec: None,
        complete: true,
        ..Default::default()
    };
    let mut pub_a = handle.publish(req_a).await.unwrap();
    pub_a.ignore_control();
    for rid in ["h", "l"] {
        pub_a
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(Vp8VideoConfig {
                    width: Some(320),
                    height: Some(180),
                    ..Default::default()
                })),
                layer_id: Some(rid.to_owned()),
            })
            .await
            .unwrap();
        for (idx, ts) in [0u64, 150_000_000, 300_000_000].into_iter().enumerate() {
            let mut info = VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                if idx == 0 {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_nano(ts),
            );
            info.layer_id = Some(rid.to_owned());
            pub_a
                .send(MediaFrame::Video {
                    frame_info: info,
                    payload: VideoFrameUnit::Vp8 {
                        frame: Bytes::from_static(&[0x10, 0x02, 0x00, 0x9d, 0x01, 0x2a]),
                    },
                })
                .await
                .unwrap();
        }
    }

    let master_a_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/multi_gen_sim/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(master_a_resp.status(), StatusCode::OK);
    let master_a_raw = String::from_utf8(
        to_bytes(master_a_resp.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Master(master_a) =
        hls_formats::parser::parse_playlist(&master_a_raw).unwrap()
    else {
        panic!("expected master A");
    };
    assert_eq!(master_a.variants.len(), 2);
    let a_l_uri = master_a
        .variants
        .iter()
        .find(|v| v.uri.starts_with("layers/l/"))
        .expect("A must list layer l")
        .uri
        .clone();
    let a_l_init_path = format!(
        "/hls/v1/live/multi_gen_sim/{}",
        a_l_uri.replace("index.m3u8", "init.mp4")
    );
    let mpd_a_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/multi_gen_sim/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(mpd_a_resp.status(), StatusCode::OK);

    // Close A (enters 15s retention).
    pub_a.close().await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 2. Within retention, publish B (640x360, RIDs h, m).
    let mut req_b = PublishRequest::new(PublishProtocol::WebRTC, sid.clone());
    req_b.track_ids = StreamTrackIds {
        simulcast_rids: vec!["h".to_owned(), "m".to_owned()],
        announced_video_codec: Some(VideoCodecCommon::VP8),
        announced_audio_codec: None,
        complete: true,
        ..Default::default()
    };
    let mut pub_b = handle.publish(req_b).await.unwrap();
    pub_b.ignore_control();
    for rid in ["h", "m"] {
        pub_b
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(Vp8VideoConfig {
                    width: Some(640),
                    height: Some(360),
                    ..Default::default()
                })),
                layer_id: Some(rid.to_owned()),
            })
            .await
            .unwrap();
        for (idx, ts) in [0u64, 150_000_000, 300_000_000].into_iter().enumerate() {
            let mut info = VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                if idx == 0 {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_nano(ts),
            );
            info.layer_id = Some(rid.to_owned());
            pub_b
                .send(MediaFrame::Video {
                    frame_info: info,
                    payload: VideoFrameUnit::Vp8 {
                        frame: Bytes::from_static(&[0x10, 0x02, 0x00, 0x9d, 0x01, 0x2a]),
                    },
                })
                .await
                .unwrap();
        }
    }

    // While B is live, request HLS master and DASH MPD -> only h and m (640x360).
    let live_b_master_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/multi_gen_sim/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(live_b_master_resp.status(), StatusCode::OK);
    let live_b_raw = String::from_utf8(
        to_bytes(live_b_master_resp.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Master(live_b_master) =
        hls_formats::parser::parse_playlist(&live_b_raw).unwrap()
    else {
        panic!("expected live B master");
    };
    assert_eq!(live_b_master.variants.len(), 2);
    assert!(
        live_b_master
            .variants
            .iter()
            .all(|v| !v.uri.starts_with("layers/l/"))
    );
    let live_b_mpd_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/multi_gen_sim/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(live_b_mpd_resp.status(), StatusCode::OK);

    // 3. Close B so BOTH A and B are now in retention!
    pub_b.close().await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    let ret_master_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/multi_gen_sim/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(ret_master_resp.status(), StatusCode::OK);
    let ret_master_raw = String::from_utf8(
        to_bytes(ret_master_resp.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Master(ret_master) =
        hls_formats::parser::parse_playlist(&ret_master_raw).unwrap()
    else {
        panic!("expected retained B master");
    };
    assert_eq!(
        ret_master.variants.len(),
        2,
        "retained master must only list B's 2 layers (h, m), got:\n{ret_master_raw}"
    );
    for v in &ret_master.variants {
        assert!(
            v.uri.starts_with("layers/h/") || v.uri.starts_with("layers/m/"),
            "unexpected layer from generation A in retained master: {}",
            v.uri
        );
        assert_eq!(v.resolution.map(|r| (r.width, r.height)), Some((640, 360)));
    }

    let ret_mpd_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/multi_gen_sim/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(ret_mpd_resp.status(), StatusCode::OK);
    let ret_mpd_raw = String::from_utf8(
        to_bytes(ret_mpd_resp.into_body(), 32 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let ret_mpd = dash_formats::parser::parse_mpd(&ret_mpd_raw).unwrap();
    let rep_ids: Vec<&str> = ret_mpd.periods[0].adaptation_sets[0]
        .representations
        .iter()
        .map(|r| r.id.as_str())
        .collect();
    assert_eq!(
        rep_ids,
        vec!["h", "m"],
        "retained DASH MPD must not mix A's layer l:\n{ret_mpd_raw}"
    );
    for r in &ret_mpd.periods[0].adaptation_sets[0].representations {
        assert_eq!((r.width, r.height), (Some(640), Some(360)));
    }

    // Meanwhile A's historical instance URL still reads strictly A's 320x180 init (never B).
    let a_l_init_resp = app
        .clone()
        .oneshot(request(Method::GET, &a_l_init_path, Body::empty()))
        .await
        .unwrap();
    assert_eq!(a_l_init_resp.status(), StatusCode::OK);
    let a_l_init_bytes = to_bytes(a_l_init_resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    let mut demux = mp4_adapter::live::Fmp4StreamDemuxEngine::new(Default::default());
    let mut out = Vec::new();
    demux.push_bytes(&a_l_init_bytes, &mut out).unwrap();
    assert_eq!(demux.file_info().unwrap().width, Some(320));
    assert_eq!(demux.file_info().unwrap().height, Some(180));

    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test]
async fn simulcast_retained_manifests_keep_fixed_layers_after_unlayered_auto_playlist_request() {
    let (handle, center_task) = spawn_center();
    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .eos_grace(Duration::from_secs(10))
            .build()
            .unwrap(),
    );
    let app = cmaf_app(&handle, &packager);

    let sid = StreamIdentifier::new("live".into(), "sim_auto_and_fixed".into()).unwrap();
    let mut req = PublishRequest::new(PublishProtocol::WebRTC, sid);
    req.track_ids = StreamTrackIds {
        simulcast_rids: vec!["h".to_owned(), "m".to_owned()],
        announced_video_codec: Some(VideoCodecCommon::VP8),
        announced_audio_codec: None,
        complete: true,
        ..Default::default()
    };
    let mut pub_handle = handle.publish(req).await.unwrap();
    pub_handle.ignore_control();

    for (rid, w, h) in [("h", 1280u32, 720u32), ("m", 640u32, 360u32)] {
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
        for (ts_ms, is_key) in [(0u64, true), (300u64, false)] {
            let mut vinfo = VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                if is_key {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_nano(ts_ms * 1_000_000),
            );
            vinfo.layer_id = Some(rid.to_owned());
            pub_handle
                .send(MediaFrame::Video {
                    frame_info: vinfo,
                    payload: VideoFrameUnit::Vp8 {
                        frame: if is_key {
                            Bytes::from_static(&[
                                0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x80, 0x02, 0x68, 0x01, 0x00,
                                0x00,
                            ])
                        } else {
                            Bytes::from_static(&[0x51, 0x00, 0x00, 0x55, 0x66])
                        },
                    },
                })
                .await
                .unwrap();
        }
    }

    // 1. While live, request HLS master and DASH MPD -> caches fixed layers `Some("h")` and `Some("m")`.
    let live_master = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/sim_auto_and_fixed/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(live_master.status(), StatusCode::OK);
    let live_master_str = String::from_utf8(
        to_bytes(live_master.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(live_master_str.contains("layers/h/instances/"));
    assert!(live_master_str.contains("layers/m/instances/"));

    let live_mpd = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/sim_auto_and_fixed/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(live_mpd.status(), StatusCode::OK);
    let live_mpd_str = String::from_utf8(
        to_bytes(live_mpd.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(live_mpd_str.contains("id=\"h\""));
    assert!(live_mpd_str.contains("id=\"m\""));

    // 2. Another client requests the un-layered `/index.m3u8` -> also caches `None` under the same PublicationKey!
    let auto_index = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/sim_auto_and_fixed/index.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(auto_index.status(), StatusCode::OK);

    // 3. Stop publisher and re-read HLS master & DASH MPD during `eos_grace` retention:
    //    both `h` and `m` fixed layers MUST still be listed instead of collapsing to `main`!
    pub_handle.close().await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    let ret_master = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/sim_auto_and_fixed/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(ret_master.status(), StatusCode::OK);
    let ret_master_str = String::from_utf8(
        to_bytes(ret_master.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        ret_master_str.contains("layers/h/instances/")
            && ret_master_str.contains("layers/m/instances/"),
        "retained HLS master must preserve fixed layers h and m after unlayered index.m3u8 request:\n{ret_master_str}"
    );

    let ret_mpd = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/sim_auto_and_fixed/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(ret_mpd.status(), StatusCode::OK);
    let ret_mpd_str = String::from_utf8(
        to_bytes(ret_mpd.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        ret_mpd_str.contains("id=\"h\"") && ret_mpd_str.contains("id=\"m\""),
        "retained DASH MPD must preserve fixed Representations h and m after unlayered index.m3u8 request:\n{ret_mpd_str}"
    );
    assert!(
        !ret_mpd_str.contains("id=\"main\""),
        "retained DASH MPD must not collapse to auto-layer id=\"main\":\n{ret_mpd_str}"
    );

    packager.shutdown_and_wait().await;
    center_task.abort();
}
