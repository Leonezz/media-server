use super::*;

/// Regression test for Comment #9: when a long GOP without a second keyframe exceeds
/// `max_segment_duration_ns` and force-cuts segment #1 on a non-keyframe (`CodedFrames`),
/// segment #0 starts on a sync keyframe while segment #1 starts on a non-sync frame, and
/// HLS omits `#EXT-X-INDEPENDENT-SEGMENTS` while DASH omits `startWithSAP="1"`.
#[tokio::test]
async fn forced_non_keyframe_segment_cut_omits_hls_independent_segments_and_dash_sap() {
    let (handle, center_task) = spawn_center();

    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .window_segments(4)
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 200_000_000,
                target_segment_duration_ns: 500_000_000,
                part_target_duration_ns: 100_000_000,
                max_segment_duration_ns: 400_000_000,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let app = cmaf_app(&handle, &packager);

    let sid = StreamIdentifier::new("live".into(), "long_gop".into()).unwrap();
    let mut req = PublishRequest::new(PublishProtocol::WebRTC, sid);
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

    // Start with keyframe at 0ms so `seg_0` is independent.
    for idx in 0..3u64 {
        pub_handle
            .send(MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    if idx == 0 {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(idx * 100_000_000),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: vp8_sample(idx == 0, (320, 180)),
                },
            })
            .await
            .unwrap();
    }

    // Start the packager while only keyframe-aligned frames exist -> `independent_segments == true`.
    let initial_master_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/long_gop/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(initial_master_resp.status(), StatusCode::OK);
    let initial_master_m3u8 = String::from_utf8(
        to_bytes(initial_master_resp.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    // RFC 8216 §4.3.5.1: A Master Playlist `#EXT-X-INDEPENDENT-SEGMENTS` declaration applies to
    // EVERY Media Segment of EVERY Media Playlist referenced by it across the entire session.
    // Because live video with `max_segment_duration_ns > 0` can force-cut on non-keyframes later,
    // the initial live master playlist MUST omit `#EXT-X-INDEPENDENT-SEGMENTS` upfront!
    assert!(
        !initial_master_m3u8.contains("#EXT-X-INDEPENDENT-SEGMENTS"),
        "live video master playlist capable of forced non-keyframe cuts must omit #EXT-X-INDEPENDENT-SEGMENTS:\n{initial_master_m3u8}"
    );

    // Now push non-keyframes past `max_segment_duration_ns = 400ms` up to 1000ms so `seg_0` closes
    // and `seg_1` is force-cut starting on a P-frame (`CodedFrames`) and finalized at 800ms+!
    for idx in 3..11u64 {
        pub_handle
            .send(MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::CodedFrames,
                    MediaFrameTimestamp::with_timestamp_nano(idx * 100_000_000),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: vp8_sample(false, (320, 180)),
                },
            })
            .await
            .unwrap();
    }

    // Wait for `seg_1` to finalize in the sliding window.
    let mut inst_prefix = String::new();
    let mut non_indep_media = None;
    let mut non_indep_media_raw = String::new();
    for _ in 0..40 {
        let resp = app
            .clone()
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/long_gop/index.m3u8",
                Body::empty(),
            ))
            .await
            .unwrap();
        let raw = String::from_utf8(
            to_bytes(resp.into_body(), 32 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let hls_formats::playlist::HlsPlaylist::Media(media) =
            hls_formats::parser::parse_playlist(&raw).unwrap()
        else {
            panic!("expected media playlist");
        };
        if media.segments.len() >= 2 {
            inst_prefix = extract_hls_instance_prefix(&media);
            non_indep_media_raw = raw;
            non_indep_media = Some(media);
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let media = non_indep_media.expect("expected force-cut seg_0 and seg_1");
    assert!(!media.independent_segments);
    assert!(
        !non_indep_media_raw.contains("#EXT-X-INDEPENDENT-SEGMENTS"),
        "HLS media playlist must omit #EXT-X-INDEPENDENT-SEGMENTS after forced non-keyframe cut:\n{non_indep_media_raw}"
    );

    // Master playlist must ALSO omit `#EXT-X-INDEPENDENT-SEGMENTS`!
    let master_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/long_gop/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    let master_raw = String::from_utf8(
        to_bytes(master_resp.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        !master_raw.contains("#EXT-X-INDEPENDENT-SEGMENTS"),
        "HLS master playlist must omit #EXT-X-INDEPENDENT-SEGMENTS when variant has non-independent segment:\n{master_raw}"
    );

    // DASH MPD must omit `startWithSAP="1"`!
    let mpd_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/long_gop/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    let mpd_raw = String::from_utf8(
        to_bytes(mpd_resp.into_body(), 32 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let mpd = dash_formats::parser::parse_mpd(&mpd_raw).unwrap();
    assert_eq!(mpd.periods[0].adaptation_sets[0].start_with_sap, None);
    assert!(!mpd_raw.contains("startWithSAP"));

    // Inspect actual ISO BMFF `seg_0.m4s` and `seg_1.m4s` first sample sync flags!
    let init_bytes = to_bytes(
        app.clone()
            .oneshot(request(
                Method::GET,
                &format!("/hls/v1/live/long_gop/{inst_prefix}init.mp4"),
                Body::empty(),
            ))
            .await
            .unwrap()
            .into_body(),
        256 * 1024,
    )
    .await
    .unwrap();
    let seg0_bytes = to_bytes(
        app.clone()
            .oneshot(request(
                Method::GET,
                &format!("/hls/v1/live/long_gop/{inst_prefix}seg_0.m4s"),
                Body::empty(),
            ))
            .await
            .unwrap()
            .into_body(),
        256 * 1024,
    )
    .await
    .unwrap();
    let seg1_bytes = to_bytes(
        app.clone()
            .oneshot(request(
                Method::GET,
                &format!("/hls/v1/live/long_gop/{inst_prefix}seg_1.m4s"),
                Body::empty(),
            ))
            .await
            .unwrap()
            .into_body(),
        256 * 1024,
    )
    .await
    .unwrap();

    let mut wire0 = init_bytes.to_vec();
    wire0.extend_from_slice(&seg0_bytes);
    let (_, frags0) = inspect_fmp4_fragments(&wire0);
    assert!(
        frags0[0].1,
        "segment #0 first video sample must be a sync keyframe"
    );

    let mut wire1 = init_bytes.to_vec();
    wire1.extend_from_slice(&seg1_bytes);
    let (_, frags1) = inspect_fmp4_fragments(&wire1);
    assert!(
        !frags1[0].1,
        "force-cut segment #1 first video sample must be non-sync"
    );

    pub_handle.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}

/// Regression test for Round 5 Items [5] & [10]:
/// Single-master-read session on a 25 fps long-GOP video stream:
/// 1. `master.m3u8` read once at session start omits `#EXT-X-INDEPENDENT-SEGMENTS` because future
///    segments may be force-cut on non-keyframes.
/// 2. Repeatedly reading the SAME instance `index.m3u8` URL across:
///    - Phase 1: before segment #0 completes (only partial segments present),
///    - Phase 2: after a long-GOP forced cut hits `max_segment_duration_ns`,
///    - Phase 3: after subsequent short GOP segments evict that long segment from the sliding window,
///    keeps `#EXT-X-TARGETDURATION` strictly constant (RFC 8216 §6.2.1) and ensures every segment's
///    rounded `EXTINF` duration is `<= TARGETDURATION` (RFC 8216 §4.3.3.1).
#[tokio::test]
async fn hls_single_master_read_and_constant_target_duration_across_forced_cut_and_eviction() {
    let (handle, center_task) = spawn_center();

    // Window of 3 segments, target = 1s, forced-cut ceiling = 4s (`TARGETDURATION` must stay 4!).
    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .window_segments(3)
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 800_000_000,
                target_segment_duration_ns: 1_000_000_000,
                part_target_duration_ns: 200_000_000,
                max_segment_duration_ns: 4_000_000_000,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let app = cmaf_app(&handle, &packager);

    let sid = StreamIdentifier::new("live".into(), "const_td_25fps".into()).unwrap();
    let mut req = PublishRequest::new(PublishProtocol::RTMP, sid);
    req.track_ids = StreamTrackIds {
        announced_video_codec: Some(VideoCodecCommon::VP8),
        announced_audio_codec: None,
        complete: true,
        ..Default::default()
    };
    let mut pub_handle = handle.publish(req).await.unwrap();
    pub_handle.ignore_control();

    pub_handle
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(Vp8VideoConfig {
                width: Some(640),
                height: Some(360),
                ..Default::default()
            })),
            layer_id: None,
        })
        .await
        .unwrap();

    let send_25fps = |idx: u64, is_key: bool| {
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                if is_key {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_nano(idx * 40_000_000), // 25 fps = 40 ms
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: vp8_sample(is_key, (640, 360)),
            },
        }
    };

    // Phase 1: push 0..=240ms (7 frames, 1 IDR + 6 P-frames) -> 1 partial segment, 0 complete segments.
    for idx in 0..7u64 {
        pub_handle.send(send_25fps(idx, idx == 0)).await.unwrap();
    }

    // Read master playlist ONCE for the entire session.
    let master_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/const_td_25fps/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(master_resp.status(), StatusCode::OK);
    let master_raw = String::from_utf8(
        to_bytes(master_resp.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        !master_raw.contains("#EXT-X-INDEPENDENT-SEGMENTS"),
        "single-read live master must not promise independent segments:\n{master_raw}"
    );
    let hls_formats::playlist::HlsPlaylist::Master(master) =
        hls_formats::parser::parse_playlist(&master_raw).unwrap()
    else {
        panic!("expected master playlist");
    };
    let media_url = format!("/hls/v1/live/const_td_25fps/{}", master.variants[0].uri);

    let fetch_media = |app: axum::Router, url: String| async move {
        let resp = app
            .oneshot(request(Method::GET, &url, Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let raw = String::from_utf8(
            to_bytes(resp.into_body(), 32 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let hls_formats::playlist::HlsPlaylist::Media(media) =
            hls_formats::parser::parse_playlist(&raw).unwrap()
        else {
            panic!("expected media playlist:\n{raw}");
        };
        for seg in &media.segments {
            assert!(
                (seg.duration.round() as u64) <= media.target_duration,
                "RFC 8216 §4.3.3.1 violation: rounded EXTINF {} > TARGETDURATION {} in:\n{raw}",
                seg.duration,
                media.target_duration
            );
        }
        (raw, media)
    };

    // Phase 1 read: before segment #0 completes!
    let (_raw1, media1) = fetch_media(app.clone(), media_url.clone()).await;
    assert!(
        media1.segments.is_empty(),
        "phase 1 must be before seg_0 completes"
    );
    let initial_td = media1.target_duration;
    assert_eq!(initial_td, 4);

    // Phase 2: push P-frames Only up to 5.6s (idx 7..141) so seg_0 is force-cut at 4.0s (100 frames)
    // and seg_1 starts on a non-keyframe!
    for idx in 7..141u64 {
        pub_handle.send(send_25fps(idx, false)).await.unwrap();
    }
    let mut media2_opt = None;
    for _ in 0..40 {
        let (raw, m) = fetch_media(app.clone(), media_url.clone()).await;
        assert_eq!(
            m.target_duration, initial_td,
            "TARGETDURATION mutated during forced cut:\n{raw}"
        );
        if !m.segments.is_empty() {
            media2_opt = Some((raw, m));
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let (raw2, media2) = media2_opt.expect("expected forced-cut seg_0");
    assert_eq!(media2.target_duration, initial_td);
    assert!(
        (media2.segments[0].duration - 4.0).abs() < 0.05,
        "expected ~4.0s forced cut:\n{raw2}"
    );

    // Phase 3: push enough 1s GOPs to leave three full target durations
    // after both forced-cut and non-independent segments leave the window.
    for idx in 141..=451u64 {
        let is_key = idx >= 150 && (idx - 150) % 25 == 0;
        pub_handle.send(send_25fps(idx, is_key)).await.unwrap();
        if idx % 25 == 0 {
            tokio::task::yield_now().await;
        }
    }
    let mut media3_opt = None;
    for _ in 0..40 {
        let (raw, m) = fetch_media(app.clone(), media_url.clone()).await;
        assert_eq!(
            m.target_duration, initial_td,
            "TARGETDURATION mutated after sliding-window eviction:\n{raw}"
        );
        if m.media_sequence >= 2 && m.segments.iter().all(|s| (s.duration - 1.0).abs() < 0.1) {
            media3_opt = Some(m);
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let media3 = media3_opt.expect("expected long segment to be evicted by 1s GOP segments");
    assert_eq!(media3.target_duration, initial_td);
    assert!(media3.segments.iter().map(|s| s.duration).sum::<f64>() >= 3.0 * initial_td as f64);
    let old_url = media_url.replace("index.m3u8", "seg_0.m4s");
    assert_eq!(
        app.clone()
            .oneshot(request(Method::GET, &old_url, Body::empty()))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    pub_handle.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test]
async fn low_fps_660ms_vp8_media_playlist_and_mpd_never_exceed_constant_target_duration() {
    assert_low_fps_timeline(None).await;
}

#[tokio::test]
async fn low_fps_missing_frame_near_ceiling_preserves_hls_and_dash_timeline() {
    assert_low_fps_timeline(Some(15)).await;
}

async fn assert_low_fps_timeline(missing: Option<u64>) {
    let (handle, center_task) = spawn_center();
    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 500_000_000,
                target_segment_duration_ns: 2_000_000_000,
                part_target_duration_ns: 250_000_000,
                max_segment_duration_ns: 10_000_000_000,
                ..Default::default()
            })
            .eos_grace(Duration::from_secs(10))
            .build()
            .unwrap(),
    );
    let app = cmaf_app(&handle, &packager);

    let sid = StreamIdentifier::new("live".into(), "low_fps_660ms".into()).unwrap();
    let mut req = PublishRequest::new(PublishProtocol::WebRTC, sid);
    req.track_ids = StreamTrackIds {
        announced_video_codec: Some(VideoCodecCommon::VP8),
        announced_audio_codec: None,
        complete: true,
        ..Default::default()
    };
    let mut pub_handle = handle.publish(req).await.unwrap();
    pub_handle.ignore_control();

    pub_handle
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(Vp8VideoConfig {
                width: Some(640),
                height: Some(360),
                ..Default::default()
            })),
            layer_id: None,
        })
        .await
        .unwrap();

    let mk_vp8_frame = |idx: u64, is_key: bool| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            if is_key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_nano(idx * 660_000_000),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: vp8_sample(is_key, (640, 360)),
        },
    };

    // Frames 0..=3 (0ms, 660ms, 1320ms, 1980ms; frame 0 is keyframe).
    for idx in 0..=3u64 {
        pub_handle.send(mk_vp8_frame(idx, idx == 0)).await.unwrap();
    }

    // First read of media playlist after frame 3.
    let resp1 = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/low_fps_660ms/index.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let raw1 = String::from_utf8(
        to_bytes(resp1.into_body(), 32 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Media(media1) =
        hls_formats::parser::parse_playlist(&raw1).unwrap()
    else {
        panic!("expected media playlist:\n{raw1}");
    };
    assert_eq!(media1.target_duration, 10);

    // Push remaining frames 4..=17 (frame 16 is keyframe) and close publisher (EOS).
    for idx in (4..=17u64).filter(|idx| Some(*idx) != missing) {
        pub_handle.send(mk_vp8_frame(idx, idx == 16)).await.unwrap();
    }
    pub_handle.close().await.unwrap();

    // Poll same URL until `#EXT-X-ENDLIST` appears.
    let mut final_media = None;
    for _ in 0..40 {
        let resp = app
            .clone()
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/low_fps_660ms/index.m3u8",
                Body::empty(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let raw = String::from_utf8(
            to_bytes(resp.into_body(), 32 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let hls_formats::playlist::HlsPlaylist::Media(media) =
            hls_formats::parser::parse_playlist(&raw).unwrap()
        else {
            panic!("expected media playlist:\n{raw}");
        };
        if media.end_list {
            final_media = Some((raw, media));
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let (raw_eos, media_eos) = final_media.expect("expected ENDLIST after publisher close");
    assert_eq!(
        media_eos.target_duration, 10,
        "TARGETDURATION must stay constant at 10:\n{raw_eos}"
    );
    assert!(
        !media_eos.segments.is_empty(),
        "expected finalized segments:\n{raw_eos}"
    );
    for seg in &media_eos.segments {
        assert!(
            (seg.duration.round() as u64) <= media_eos.target_duration,
            "RFC 8216 §4.3.3.1 violation: rounded EXTINF {} > TARGETDURATION {} in:\n{raw_eos}",
            seg.duration,
            media_eos.target_duration
        );
    }

    // The DASH ceiling applies in the video track's own mdhd ticks.
    let mpd_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/low_fps_660ms/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(mpd_resp.status(), StatusCode::OK);
    let mpd_raw = String::from_utf8(
        to_bytes(mpd_resp.into_body(), 32 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let parsed_mpd = dash_formats::parser::parse_mpd(&mpd_raw).unwrap();
    let tpl = parsed_mpd.periods[0].adaptation_sets[0]
        .segment_template
        .as_ref()
        .or_else(|| {
            parsed_mpd.periods[0].adaptation_sets[0].representations[0]
                .segment_template
                .as_ref()
        })
        .expect("segment template present");
    assert!(
        !tpl.timeline.is_empty(),
        "expected non-empty SegmentTimeline in:\n{mpd_raw}"
    );
    assert_eq!(tpl.timescale, 90_000);
    assert_eq!(tpl.presentation_time_offset.unwrap_or(0), 0);
    let frame_ticks = tpl.timescale * 660 / 1_000;
    assert_eq!(tpl.timeline.len(), media_eos.segments.len());
    for (entry, segment) in tpl.timeline.iter().zip(&media_eos.segments) {
        let duration = entry.d.unwrap();
        assert_eq!(
            duration,
            (segment.duration * tpl.timescale as f64).round() as u64
        );
        assert!(
            duration <= 10 * tpl.timescale,
            "MPD segment duration {} ticks exceeded the 10s ceiling in:\n{mpd_raw}",
            duration
        );
    }

    let boundary = tpl
        .timeline
        .iter()
        .map(|s| {
            let (t, d) = (s.t.unwrap(), s.d.unwrap());
            assert_eq!((t % frame_ticks, d % frame_ticks), (0, 0));
            (t / frame_ticks, d / frame_ticks)
        })
        .collect::<Vec<_>>();
    if missing.is_some() {
        assert_eq!(boundary, [(0, 15), (16, 2)]);
        assert!(media_eos.segments[1].discontinuity, "{raw_eos}");
    } else {
        assert_eq!(boundary, [(0, 15), (15, 1), (16, 2)]);
        assert!(media_eos.segments.iter().all(|s| !s.discontinuity));
    }
    assert_eq!(
        parsed_mpd
            .media_presentation_duration
            .unwrap()
            .as_secs_f64(),
        Some(11.88)
    );

    // Inspect actual sample counts as well as the HLS and DASH declarations.
    let prefix = extract_hls_instance_prefix(&media_eos);
    let get = async |asset: &str| {
        let path = format!("/hls/v1/live/low_fps_660ms/{asset}");
        let response = app
            .clone()
            .oneshot(request(Method::GET, &path, Body::empty()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        to_bytes(response.into_body(), 128 * 1024).await.unwrap()
    };
    let init = get(&format!("{prefix}init.mp4")).await;
    {
        use mp4_formats::{boxes::MovieBox, fourcc::FourCC, header::BoxHeader};
        use wire_codec::{ByteReader, WireDecode};
        let mut reader = ByteReader::from_slice(&init);
        let movie = loop {
            let header = BoxHeader::decode(&mut reader).unwrap();
            let payload = reader
                .read_bytes(header.payload_size.unwrap() as usize)
                .unwrap();
            if header.box_type == FourCC::MOOV {
                break MovieBox::decode_exact(payload).unwrap();
            }
        };
        assert_eq!(movie.tracks.len(), 1);
        assert_eq!(
            u64::from(movie.tracks[0].mdia.mdhd.timescale.get()),
            tpl.timescale
        );
    }
    for (segment, entry) in media_eos.segments.iter().zip(&tpl.timeline) {
        let mut bytes = init.to_vec();
        bytes.extend_from_slice(&get(&segment.uri).await);
        let (_, fragments) = inspect_fmp4_fragments(&bytes);
        let samples: usize = fragments.iter().map(|(count, _)| count).sum();
        assert_eq!(samples, (segment.duration / 0.66).round() as usize);
        assert_eq!(entry.d, Some(samples as u64 * frame_ticks));
    }

    packager.shutdown_and_wait().await;
    center_task.abort();
}
