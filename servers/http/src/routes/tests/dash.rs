use std::time::Duration;

use axum::{
    body::{Body, Bytes, to_bytes},
    http::{Method, StatusCode},
};
use chrono::DateTime;
use futures::StreamExt;
use tokio::sync::watch;
use tower::ServiceExt;

use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
};
use dash_formats::types::{ContentType, MpdType};
use mp4_adapter::{
    cmaf::CmafSegmenterConfig,
    live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine},
};
use observability::ObservabilityHub;
use server_utils::auth::{
    AdmissionService, AuthCredential, AuthProtocol, PlayIntent, RequestMeta, authorize,
};
use stream_center::{
    events::{PublishRequest, StreamTrackIds},
    gop::MediaFrame,
    stream_center::StreamCenter,
    stream_source::PublishProtocol,
};
use stream_types::{PlaybackOptions, StreamIdentifier};

use crate::{
    config::ServerProtocolsInfo,
    server::{HttpServer, HttpServerContext},
    sessions::cmaf_packager::{CmafPackagerConfig, CmafPackagerManager, DashSegmentStream},
};

use super::{extract_hls_instance_prefix, request};

#[tokio::test]
async fn dash_validation_auth_and_missing_stream() {
    let public_auth = AdmissionService::public_playback(vec![PlayIntent {
        stream: StreamIdentifier::new("live".into(), "pubdash".into()).unwrap(),
        options: Default::default(),
    }])
    .unwrap();
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });

    let app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        stream_center: handle,
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth: public_auth,
        client_ice_servers: Vec::new(),
        cmaf_packager: Default::default(),
        httpfmp4_config: Default::default(),
    });

    assert_eq!(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/dash/v1/live/pubdash/manifest.mpd",
                Body::empty(),
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    // Un-instanced direct derived assets return 404 when authorized, 403 when unauthorized.
    for uninstanced in [
        "/dash/v1/live/pubdash/init.mp4",
        "/dash/v1/live/pubdash/seg_0.m4s",
        "/dash/v1/live/pubdash/layers/h/init.mp4",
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
                "/dash/v1/live/other/manifest.mpd",
                Body::empty(),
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
                "/dash/v1/live/other/init.mp4",
                Body::empty(),
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    for bad in [
        "/dash/v1/live/pubdash/layers/h/manifest.mpd",
        "/dash/v1/live/pubdash/instances/abc123/manifest.mpd",
        "/dash/v1/live/pubdash/layers/h/instances/abc123/manifest.mpd",
        "/dash/v1/live/pubdash/layers/h/init.mp4?layer=l",
        "/dash/v1/live/pubdash/unknown.bin",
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
async fn dash_ll_dash_manifest_cte_and_completed_segment_roundtrip() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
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
    let app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        stream_center: handle.clone(),
        signaling: None,
        observability: hub.clone(),
        auth: AdmissionService::local_development(),
        client_ice_servers: Vec::new(),
        cmaf_packager: packager.clone(),
        httpfmp4_config: Default::default(),
    });

    let sid = StreamIdentifier::new("live".into(), "dash_rt".into()).unwrap();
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

    // Initial 200ms emits first CMAF part in active segment 0 without completing segment 0 yet.
    send_pair(&mut pub_handle, 0, true).await;
    send_pair(&mut pub_handle, 200_000_000, false).await;

    let mpd_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/dash_rt/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(mpd_resp.status(), StatusCode::OK);
    let mpd_xml = String::from_utf8(
        to_bytes(mpd_resp.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let mpd = dash_formats::parser::parse_mpd(&mpd_xml).unwrap();
    assert_eq!(mpd.mpd_type, MpdType::Dynamic);
    assert!(!mpd.service_descriptions.is_empty());
    assert!(mpd.service_descriptions[0].latency.is_some());
    assert!(!mpd.utc_timings.is_empty());
    assert_eq!(mpd.periods[0].adaptation_sets[0].start_with_sap, Some(1));
    let rep = &mpd.periods[0].adaptation_sets[0].representations[0];
    let base_url = rep
        .base_url
        .clone()
        .expect("expected instances/{id}/ BaseURL on representation");
    assert!(base_url.starts_with("instances/") && base_url.ends_with('/'));
    let tpl = rep.segment_template.as_ref().unwrap();
    assert_eq!(tpl.availability_time_complete, Some(false));
    assert_eq!(tpl.start_number, 0);
    assert_eq!(tpl.timeline.len(), 1);

    // Concurrent HLS fetch shares the exact same CmafPackagerManager session node and instance_id!
    let hls_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/dash_rt/index.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(hls_resp.status(), StatusCode::OK);
    let hls_text = String::from_utf8(
        to_bytes(hls_resp.into_body(), 32 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Media(hls_media) =
        hls_formats::parser::parse_playlist(&hls_text).unwrap()
    else {
        panic!("expected media playlist");
    };
    assert_eq!(extract_hls_instance_prefix(&hls_media), base_url);

    // Start LL-DASH chunked transfer request on active seg_0.m4s BEFORE segment 0 closes.
    let seg0_path = format!("/dash/v1/live/dash_rt/{base_url}seg_0.m4s");
    let init_path = format!("/dash/v1/live/dash_rt/{base_url}init.mp4");
    let cte_task = tokio::spawn({
        let app = app.clone();
        let seg0_path = seg0_path.clone();
        async move {
            let resp = app
                .oneshot(request(Method::GET, &seg0_path, Body::empty()))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            to_bytes(resp.into_body(), 1024 * 1024).await.unwrap()
        }
    });

    tokio::time::sleep(Duration::from_millis(30)).await;
    // Keyframe at 500ms closes segment 0 (completing the CTE stream), and 700ms starts segment 1.
    send_pair(&mut pub_handle, 500_000_000, true).await;
    send_pair(&mut pub_handle, 700_000_000, false).await;

    let cte_seg0 = tokio::time::timeout(Duration::from_secs(3), cte_task)
        .await
        .unwrap()
        .unwrap();
    assert!(!cte_seg0.is_empty());

    let init_bytes = to_bytes(
        app.clone()
            .oneshot(request(Method::GET, &init_path, Body::empty()))
            .await
            .unwrap()
            .into_body(),
        1024 * 1024,
    )
    .await
    .unwrap();
    let completed_seg0 = to_bytes(
        app.clone()
            .oneshot(request(Method::GET, &seg0_path, Body::empty()))
            .await
            .unwrap()
            .into_body(),
        1024 * 1024,
    )
    .await
    .unwrap();
    assert_eq!(cte_seg0, completed_seg0);

    let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut out_frames = Vec::new();
    demux.push_bytes(&init_bytes, &mut out_frames).unwrap();
    demux.push_bytes(&cte_seg0, &mut out_frames).unwrap();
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

    // Close publisher -> manifest transitions to Static VOD-like MPD with total duration.
    pub_handle.close().await.unwrap();
    let static_mpd = {
        let mut parsed = None;
        for _ in 0..30 {
            let resp = app
                .clone()
                .oneshot(request(
                    Method::GET,
                    "/dash/v1/live/dash_rt/manifest.mpd",
                    Body::empty(),
                ))
                .await
                .unwrap();
            let xml = String::from_utf8(
                to_bytes(resp.into_body(), 64 * 1024)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            let candidate = dash_formats::parser::parse_mpd(&xml).unwrap();
            if candidate.mpd_type == MpdType::Static {
                parsed = Some(candidate);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        parsed.expect("expected Static MPD after publisher close")
    };
    assert!(static_mpd.media_presentation_duration.is_some());

    // Ensure only one shared CMAF packager node was created across DASH + HLS.
    let hls_nodes = hub
        .list_nodes(None, true)
        .into_iter()
        .filter(|n| n.meta.kind == "cmaf_packager_session")
        .count();
    assert_eq!(hls_nodes, 1);

    packager.shutdown();
    center_task.abort();
}

#[tokio::test]
async fn dash_simulcast_manifest_routes_layer_representations() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let packager = CmafPackagerManager::default();
    let app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        stream_center: handle.clone(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth: AdmissionService::local_development(),
        client_ice_servers: Vec::new(),
        cmaf_packager: packager.clone(),
        httpfmp4_config: Default::default(),
    });

    let sid = StreamIdentifier::new("live".into(), "dash_sim".into()).unwrap();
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
    for (rid, w, h) in [("h", 1280u32, 720u32), ("l", 640u32, 360u32)] {
        let vcfg = VideoConfig::from(Vp8VideoConfig {
            width: Some(w),
            height: Some(h),
            ..Vp8VideoConfig::default()
        });
        pub_handle
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(vcfg),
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
            "/dash/v1/live/dash_sim/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let xml = String::from_utf8(
        to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let mpd = dash_formats::parser::parse_mpd(&xml).unwrap();
    let reps = &mpd.periods[0].adaptation_sets[0].representations;
    assert_eq!(reps.len(), 2);
    assert_eq!(reps[0].id, "h");
    assert!(
        reps[0]
            .base_url
            .as_deref()
            .is_some_and(|b| b.starts_with("layers/h/instances/") && b.ends_with('/'))
    );
    assert_eq!(reps[1].id, "l");
    assert!(
        reps[1]
            .base_url
            .as_deref()
            .is_some_and(|b| b.starts_with("layers/l/instances/") && b.ends_with('/'))
    );

    for rep in reps {
        let base = rep.base_url.as_deref().unwrap();
        let init_resp = app
            .clone()
            .oneshot(request(
                Method::GET,
                &format!("/dash/v1/live/dash_sim/{base}init.mp4"),
                Body::empty(),
            ))
            .await
            .unwrap();
        assert_eq!(init_resp.status(), StatusCode::OK);
    }

    pub_handle.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test]
async fn ll_hls_rfc_blocking_rules_dash_mpd_compliance_and_cte_eviction_error() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });

    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .window_segments(2)
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 300_000_000,
                target_segment_duration_ns: 1_000_000_000,
                part_target_duration_ns: 150_000_000,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        stream_center: handle.clone(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth: AdmissionService::local_development(),
        client_ice_servers: Vec::new(),
        cmaf_packager: packager.clone(),
        httpfmp4_config: Default::default(),
    });

    let sid = StreamIdentifier::new("live".into(), "ll_spec".into()).unwrap();
    let mut req = PublishRequest::new(PublishProtocol::WebRTC, sid.clone());
    req.track_ids = StreamTrackIds {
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

    async fn push_av(pub_handle: &mut stream_center::events::Publication, ts_ns: u64, key: bool) {
        pub_handle
            .send(MediaFrame::Video {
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
                    ts_ns,
                ),
                payload: Bytes::from_static(&[0x21, 0x00, 0x49, 0x90]),
            })
            .await
            .unwrap();
    }

    // Pre-populate 1 multi-part GOP into StreamCenter BEFORE starting the packager so GOP replay bursts >1s immediately.
    push_av(&mut pub_handle, 0, true).await;
    push_av(&mut pub_handle, 200_000_000, false).await;
    push_av(&mut pub_handle, 400_000_000, false).await;
    push_av(&mut pub_handle, 600_000_000, false).await;
    push_av(&mut pub_handle, 800_000_000, false).await;
    push_av(&mut pub_handle, 1_100_000_000, false).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // 1. Future `_HLS_msn` (> current_msn + 1) immediately returns 400, and future part returns 404.
    let t0 = tokio::time::Instant::now();
    let future_msn = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/ll_spec/index.m3u8?_HLS_msn=50&_HLS_part=0",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(future_msn.status(), StatusCode::BAD_REQUEST);
    assert!(t0.elapsed() < Duration::from_secs(1));

    // Check `#EXT-X-SERVER-CONTROL` has both `PART-HOLD-BACK` and `HOLD-BACK`.
    let live_idx = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/ll_spec/index.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    let live_m3u8 = String::from_utf8(
        to_bytes(live_idx.into_body(), 32 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Media(live_media) =
        hls_formats::parser::parse_playlist(&live_m3u8).unwrap()
    else {
        panic!("expected media playlist");
    };
    let inst_prefix = extract_hls_instance_prefix(&live_media);
    let sc = live_media.server_control.expect("expected server control");
    assert!(sc.part_hold_back.is_some());
    assert!(sc.hold_back.is_some());

    let t1 = tokio::time::Instant::now();
    let future_part = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/hls/v1/live/ll_spec/{inst_prefix}part_50_0.m4s"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(future_part.status(), StatusCode::NOT_FOUND);
    assert!(t1.elapsed() < Duration::from_secs(1));

    // 2. Early keyframe rollover while blocking on `_HLS_msn=0&_HLS_part=20` must wait until `(1, 0)` exists!
    let rollover_wait = tokio::spawn({
        let app = app.clone();
        let inst_index =
            format!("/hls/v1/live/ll_spec/{inst_prefix}index.m3u8?_HLS_msn=0&_HLS_part=20");
        async move {
            let resp = app
                .oneshot(request(Method::GET, &inst_index, Body::empty()))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            String::from_utf8(
                to_bytes(resp.into_body(), 32 * 1024)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap()
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    // Keyframe at 1300ms closes segment 0 (current_msn -> 1), BEFORE part_1_0 is emitted.
    push_av(&mut pub_handle, 1_300_000_000, true).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !rollover_wait.is_finished(),
        "blocking reload must wait for part_1_0 after early segment 0 rollover"
    );
    // Frames at 1500ms + 1600ms flush `part_1_0.m4s`, satisfying the rollover reload!
    push_av(&mut pub_handle, 1_500_000_000, false).await;
    push_av(&mut pub_handle, 1_600_000_000, false).await;
    let rolled_m3u8 = tokio::time::timeout(Duration::from_secs(2), rollover_wait)
        .await
        .unwrap()
        .unwrap();
    assert!(rolled_m3u8.contains("part_1_0.m4s"));

    // 3. DASH CTE truncation detection when slow reader lags past `part_window_segments`.
    let auth_req = authorize(
        &AdmissionService::local_development(),
        RequestMeta::new(
            AuthProtocol::Dash,
            Some("127.0.0.1:1234".parse().unwrap()),
            None,
        ),
        PlayIntent {
            stream: sid.clone(),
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
    let DashSegmentStream::Chunked(mut cte_stream) = pkg_handle
        .open_dash_segment(1, auth_req.grant())
        .await
        .unwrap()
    else {
        panic!("expected active segment 1 to open in Chunked CTE mode");
    };
    // Read `styp` and `part_1_0`, leaving subsequent parts unread while advancing 5 full segments so segment 1's parts evict.
    assert!(cte_stream.next().await.unwrap().is_ok());
    assert!(cte_stream.next().await.unwrap().is_ok());

    // Advance segments 1 -> 2 -> 3 -> 4 -> 5 -> 6 with non-integer ms timestamps to also test gapless rounding.
    let mut ts = 1_766_666_667u64;
    for _ in 0..5 {
        push_av(&mut pub_handle, ts, false).await;
        ts += 216_666_667;
        push_av(&mut pub_handle, ts, true).await;
        ts += 216_666_666;
    }
    push_av(&mut pub_handle, ts, false).await;
    push_av(&mut pub_handle, ts + 100_000_000, false).await;
    tokio::time::sleep(Duration::from_millis(40)).await;

    let lagged_item = cte_stream.next().await;
    assert!(
        matches!(lagged_item, Some(Err(ref e)) if e.kind() == std::io::ErrorKind::BrokenPipe),
        "expected BrokenPipe when DASH CTE client lagged behind part eviction, got {lagged_item:?}"
    );

    // 4. Dynamic MPD checks: Muxed contentType, isoff-live profile (no cmaf:2019), anchored AST, gapless timeline.
    let dyn_mpd_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/ll_spec/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    let dyn_mpd_xml = String::from_utf8(
        to_bytes(dyn_mpd_resp.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let dyn_mpd = dash_formats::parser::parse_mpd(&dyn_mpd_xml).unwrap();
    assert_eq!(dyn_mpd.mpd_type, MpdType::Dynamic);
    assert_eq!(dyn_mpd.profiles, "urn:mpeg:dash:profile:isoff-live:2011");
    let aset = &dyn_mpd.periods[0].adaptation_sets[0];
    assert_eq!(aset.content_type, Some(ContentType::Muxed));
    assert_eq!(aset.segment_alignment, Some(true));
    let ast = DateTime::parse_from_rfc3339(dyn_mpd.availability_start_time.as_deref().unwrap())
        .unwrap()
        .timestamp_millis();
    let pub_time = DateTime::parse_from_rfc3339(dyn_mpd.publish_time.as_deref().unwrap())
        .unwrap()
        .timestamp_millis();
    assert!(
        ast <= pub_time,
        "AST ({ast}) must not be after publishTime ({pub_time})"
    );
    let tl = &aset.representations[0]
        .segment_template
        .as_ref()
        .unwrap()
        .timeline;
    for pair in tl.windows(2) {
        assert_eq!(
            pair[0].t.unwrap() + pair[0].d,
            pair[1].t.unwrap(),
            "SegmentTimeline must be contiguous without rounding gaps or overlaps"
        );
    }

    // Video-only MPD (`?tracks=video`) uses ContentType::Video and includes `cmaf:2019` profile.
    let vid_mpd_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/ll_spec/manifest.mpd?tracks=video",
            Body::empty(),
        ))
        .await
        .unwrap();
    let vid_mpd_bytes = to_bytes(vid_mpd_resp.into_body(), 64 * 1024).await.unwrap();
    let vid_mpd =
        dash_formats::parser::parse_mpd(std::str::from_utf8(&vid_mpd_bytes).unwrap()).unwrap();
    assert!(vid_mpd.profiles.contains("urn:mpeg:dash:profile:cmaf:2019"));
    assert_eq!(
        vid_mpd.periods[0].adaptation_sets[0].content_type,
        Some(ContentType::Video)
    );

    // 5. Static EOS MPD after sliding-window eviction sets `presentationTimeOffset` to first retained `t`
    //    and non-inflated `mediaPresentationDuration`.
    pub_handle.close().await.unwrap();
    let static_mpd = {
        let mut out = None;
        for _ in 0..30 {
            let r = app
                .clone()
                .oneshot(request(
                    Method::GET,
                    "/dash/v1/live/ll_spec/manifest.mpd",
                    Body::empty(),
                ))
                .await
                .unwrap();
            let body_bytes = to_bytes(r.into_body(), 64 * 1024).await.unwrap();
            let m =
                dash_formats::parser::parse_mpd(std::str::from_utf8(&body_bytes).unwrap()).unwrap();
            if m.mpd_type == MpdType::Static {
                out = Some(m);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        out.expect("expected Static MPD at EOS")
    };
    let static_tpl = static_mpd.periods[0].adaptation_sets[0].representations[0]
        .segment_template
        .as_ref()
        .unwrap();
    let first_t = static_tpl.timeline[0].t.unwrap();
    assert!(first_t > 0, "expected evicted window with first_t > 0");
    assert_eq!(static_tpl.presentation_time_offset, Some(first_t));
    let retained_sum_ms: u64 = static_tpl.timeline.iter().map(|e| e.d).sum();
    let mpd_dur_ms = (static_mpd
        .media_presentation_duration
        .unwrap()
        .as_secs_f64()
        * 1000.0)
        .round() as u64;
    assert_eq!(mpd_dur_ms, retained_sum_ms);

    packager.shutdown_and_wait().await;
    center_task.abort();
}
