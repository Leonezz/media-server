use std::time::Duration;

use axum::{
    body::{Body, Bytes, to_bytes},
    http::{Method, StatusCode},
};
use chrono::DateTime;
use futures::StreamExt;
use tower::ServiceExt;

use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
};
use dash_formats::types::{AudioSamplingRate, ContentType, MpdType};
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
    stream_source::PublishProtocol,
};
use stream_types::{PlaybackOptions, StreamIdentifier};

use crate::sessions::cmaf_packager::{CmafPackagerConfig, CmafPackagerManager, DashSegmentStream};

use super::{
    PACKAGER_KIND, cmaf_router, extract_hls_instance_prefix, request, spawn_center, vp8_sample,
};

#[tokio::test]
async fn dash_validation_auth_and_missing_stream() {
    let public_auth = AdmissionService::public_playback(vec![PlayIntent {
        stream: StreamIdentifier::new("live".into(), "pubdash".into()).unwrap(),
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
        "/dash/v1/live/pubdash/video_init.mp4",
        "/dash/v1/live/pubdash/audio_seg_0.m4s",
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
    // Explicit 96 kHz AAC-LC. The legacy 16.16 field alone would report 48 kHz.
    let acfg =
        AudioConfig::from(AudioSpecificConfig::parse(&[0x17, 0x80, 0xbb, 0x80, 0x10]).unwrap());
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
                frame: vp8_sample(key, (320, 180)),
            },
        };
        let af = MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::KeyFrame,
                SampleRate::Hz96000,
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
    assert!(mpd_xml.contains(r#"<ServiceDescription id="0">"#));
    assert_eq!(mpd.service_descriptions[0].id, 0);
    assert_eq!(mpd.service_descriptions[0].latencies.len(), 1);
    assert!(!mpd.utc_timings.is_empty());
    assert_eq!(mpd.periods[0].adaptation_sets[0].start_with_sap, Some(1));
    let rep = &mpd.periods[0].adaptation_sets[0].representations[0];
    let audio = &mpd.periods[0].adaptation_sets[1].representations[0];
    assert!(rep.audio_sampling_rate.is_none());
    assert!(audio.width.is_none() && audio.height.is_none());
    assert_eq!(
        audio.audio_sampling_rate,
        Some(AudioSamplingRate::Single(96_000))
    );
    let base_url = rep
        .base_url
        .clone()
        .expect("expected instances/{id}/ BaseURL on representation");
    assert!(base_url.starts_with("instances/") && base_url.ends_with('/'));
    let tpl = rep.segment_template.as_ref().unwrap();
    assert_eq!(tpl.availability_time_complete, Some(false));
    assert_eq!(tpl.start_number, 0);
    assert_eq!(tpl.timeline.len(), 1);
    assert_eq!(audio.base_url, rep.base_url);
    assert_ne!(rep.id, audio.id);
    let mut views = Vec::new();
    for (representation, prefix, mime) in
        [(rep, "video", "video/mp4"), (audio, "audio", "audio/mp4")]
    {
        let template = representation.segment_template.as_ref().unwrap();
        assert_eq!(
            template.timescale,
            if prefix == "video" { 90_000 } else { 96_000 }
        );
        assert_eq!(template.timeline.len(), 1);
        assert_eq!(template.timeline[0].t, Some(0));
        assert!(template.timeline[0].d.is_some_and(|d| d > 0));
        assert_eq!(
            template.initialization.as_ref().unwrap(),
            &format!("{prefix}_init.mp4")
        );
        assert_eq!(
            template.media.as_ref().unwrap(),
            &format!("{prefix}_seg_$Number$.m4s")
        );
        assert_eq!(representation.mime_type.as_deref(), Some(mime));
        let base = format!("/dash/v1/live/dash_rt/{base_url}");
        let segment = format!(
            "{}{}",
            base,
            template.media.as_ref().unwrap().replace("$Number$", "0")
        );
        let init = format!("{}{}", base, template.initialization.as_ref().unwrap());
        let fetch = {
            let app = app.clone();
            move |url: String| {
                let app = app.clone();
                async move {
                    let response = app
                        .oneshot(request(Method::GET, &url, Body::empty()))
                        .await
                        .unwrap();
                    assert_eq!(response.status(), StatusCode::OK, "{url}");
                    assert_eq!(response.headers()["content-type"], mime);
                    to_bytes(response.into_body(), 1024 * 1024).await.unwrap()
                }
            }
        };
        let init = fetch(init).await;
        let chunks = tokio::spawn(fetch(segment.clone()));
        views.push((prefix, init, segment, chunks, fetch));
    }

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
    for (kind, init, segment, task, fetch) in views {
        let streamed = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        let closed = fetch(segment).await;
        assert_eq!(streamed, closed);
        let mut reader = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut frames = Vec::new();
        reader.push_bytes(&init, &mut frames).unwrap();
        reader.push_bytes(&closed, &mut frames).unwrap();
        reader.finish_eof().unwrap();
        let video = kind == "video";
        assert_eq!(reader.file_info().unwrap().video_track_id.is_some(), video);
        assert_eq!(reader.file_info().unwrap().audio_track_id.is_some(), !video);
        assert_eq!(
            frames.iter().any(|f| matches!(f, MediaFrame::Video { .. })),
            video
        );
        assert_eq!(
            frames.iter().any(|f| matches!(f, MediaFrame::Audio { .. })),
            !video
        );
    }
    // Requesting a narrower grant cannot open the other track of a paired window.
    for path in [
        "audio_init.mp4?tracks=video",
        "video_seg_0.m4s?tracks=audio",
    ] {
        let uri = format!("/dash/v1/live/dash_rt/{base_url}{path}");
        let status = app
            .clone()
            .oneshot(request(Method::GET, &uri, Body::empty()))
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut out_frames = Vec::new();
    demux.push_bytes(&init_bytes, &mut out_frames).unwrap();
    demux.push_bytes(&cte_seg0, &mut out_frames).unwrap();
    demux.finish_eof().unwrap();
    assert!(out_frames.iter().any(|f| {
        matches!(f, MediaFrame::AudioConfig { audio_format, .. }
            if audio_format.sample_rate == SampleRate::Hz96000)
    }));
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
    let nodes = hub.list_nodes(Some(PACKAGER_KIND), true);
    assert_eq!(nodes.len(), 1);
    assert_eq!(
        nodes[0].snapshot["delivery"]["hls"]["body_bytes"],
        hls_text.len()
    );

    packager.shutdown();
    center_task.abort();
}

#[tokio::test]
async fn dash_simulcast_manifest_routes_layer_representations() {
    let (handle, center_task) = spawn_center();
    let packager = CmafPackagerManager::default();
    let hub = ObservabilityHub::with_defaults();
    let app = cmaf_router(
        &handle,
        packager.clone(),
        AdmissionService::local_development(),
        hub.clone(),
    );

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
                        frame: vp8_sample(
                            is_key,
                            if rid == "h" { (1280, 720) } else { (640, 360) },
                        ),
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
        let id = base.trim_end_matches('/').rsplit('/').next().unwrap();
        let node = hub.get_node(Some(PACKAGER_KIND), id, false).unwrap();
        assert_eq!(node.snapshot["publication_id"], pub_handle.id().to_string());
        assert_eq!(node.snapshot["layer"], rep.id);
        assert_eq!(node.snapshot["selected_layer"], rep.id);
        assert_eq!(node.snapshot["tracks"], "auto");
        assert_eq!(node.snapshot["delivery"]["dash"]["requests"], 0);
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
    let (handle, center_task) = spawn_center();

    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .window_segments(2)
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 300_000_000,
                target_segment_duration_ns: 1_000_000_000,
                max_segment_duration_ns: 2_000_000_000,
                part_target_duration_ns: 150_000_000,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let hub = ObservabilityHub::with_defaults();
    let app = cmaf_router(
        &handle,
        packager.clone(),
        AdmissionService::local_development(),
        hub.clone(),
    );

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
                    frame: vp8_sample(key, (320, 180)),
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
        .open_dash_segment(1, None, auth_req.grant())
        .await
        .unwrap()
    else {
        panic!("expected active segment 1 to open in Chunked CTE mode");
    };
    // Read `styp` and `part_1_0`, leaving subsequent parts unread until eviction.
    assert!(cte_stream.next().await.unwrap().is_ok());
    assert!(cte_stream.next().await.unwrap().is_ok());

    // The shared HLS playlist has already advertised a 2 s target. Produce
    // over 6 s after segment 0 so the shared window may actually evict it.
    // Non-integer ms timestamps also exercise gapless rounding in DASH.
    assert_eq!(live_media.target_duration, 2);
    let mut ts = 1_766_666_667u64;
    for _ in 0..16 {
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
    assert_eq!(aset.content_type, Some(ContentType::Video));
    let audio = &dyn_mpd.periods[0].adaptation_sets[1];
    assert_eq!(audio.content_type, Some(ContentType::Audio));
    assert!(aset.representations[0].audio_sampling_rate.is_none());
    assert_eq!(
        audio.representations[0].audio_sampling_rate,
        Some(AudioSamplingRate::Single(48_000))
    );
    assert_eq!(aset.segment_alignment, Some(true));
    let ast_text = dyn_mpd.availability_start_time.as_deref().unwrap();
    let ast = DateTime::parse_from_rfc3339(ast_text).unwrap();
    assert_eq!(
        ast.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        ast_text
    );
    let ast = ast.timestamp_millis();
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
            pair[0].t.unwrap() + pair[0].d.unwrap(),
            pair[1].t.unwrap(),
            "SegmentTimeline must be contiguous without rounding gaps or overlaps"
        );
    }

    // A single track uses the same native clock as its projected counterpart.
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
    assert_eq!(vid_mpd.profiles, "urn:mpeg:dash:profile:isoff-live:2011");
    let video = &vid_mpd.periods[0].adaptation_sets[0].representations[0];
    assert_eq!(video.segment_template.as_ref().unwrap().timescale, 90_000);
    assert!(video.audio_sampling_rate.is_none());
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
    let retained = hub
        .get_node(Some(PACKAGER_KIND), pkg_handle.instance_id(), false)
        .unwrap();
    assert_eq!(retained.snapshot["first_msn"], static_tpl.start_number);
    assert!(static_tpl.start_number > 0);
    assert_eq!(
        retained.snapshot["current_msn"],
        static_tpl.start_number + static_tpl.timeline.len() as u64
    );
    assert_eq!(retained.snapshot["ended"], true);
    let first_t = static_tpl.timeline[0].t.unwrap();
    assert!(first_t > 0, "expected evicted window with first_t > 0");
    let mut anchored = false;
    let mut retained_span_ms = 0;
    for set in &static_mpd.periods[0].adaptation_sets {
        let tpl = set.representations[0].segment_template.as_ref().unwrap();
        let first = tpl.timeline[0].t.unwrap();
        let offset = tpl.presentation_time_offset.unwrap();
        assert!(offset <= first, "PTO clips retained samples");
        anchored |= offset == first;
        let last = tpl.timeline.last().unwrap();
        let ticks = last.t.unwrap() + last.d.unwrap() - offset;
        retained_span_ms = retained_span_ms.max((ticks * 1_000).div_ceil(tpl.timescale));
    }
    assert!(anchored);
    let mpd_dur_ms = (static_mpd
        .media_presentation_duration
        .unwrap()
        .as_secs_f64()
        .unwrap()
        * 1000.0)
        .round() as u64;
    assert_eq!(mpd_dur_ms, retained_span_ms);

    packager.shutdown_and_wait().await;
    center_task.abort();
}

async fn publish_vp8_aac_configs(pub_handle: &mut stream_center::events::Publication) {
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
}

async fn push_vp8_aac_pair(
    pub_handle: &mut stream_center::events::Publication,
    ts_ns: u64,
    key: bool,
) {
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
                frame: vp8_sample(key, (320, 180)),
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

#[tokio::test]
async fn dash_segment_waits_across_next_msn_rollover_and_rejects_invalid_or_stale_immediately() {
    let (handle, center_task) = spawn_center();
    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .window_segments(2)
            .eos_grace(Duration::from_millis(200))
            .block_timeout(Duration::from_secs(3))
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
        AdmissionService::local_development(),
        ObservabilityHub::noop(),
    );

    let sid = StreamIdentifier::new("live".into(), "dash_rollover".into()).unwrap();
    let mut pub_handle = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid.clone()))
        .await
        .unwrap();
    pub_handle.ignore_control();
    publish_vp8_aac_configs(&mut pub_handle).await;

    // Initial 200ms leaves segment 0 active (`current_msn == 0`).
    push_vp8_aac_pair(&mut pub_handle, 0, true).await;
    push_vp8_aac_pair(&mut pub_handle, 200_000_000, false).await;

    let mpd_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/dash_rollover/manifest.mpd",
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
    let base_url_1 = mpd.periods[0].adaptation_sets[0].representations[0]
        .base_url
        .clone()
        .expect("expected instance BaseURL");
    let id1 = base_url_1
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();

    // 1. Request `seg_1.m4s` (`current_msn + 1`) while `seg_0` is still active.
    let seg1_path = format!("/dash/v1/live/dash_rollover/{base_url_1}seg_1.m4s");
    let init1_path = format!("/dash/v1/live/dash_rollover/{base_url_1}init.mp4");
    let seg1_wait = tokio::spawn({
        let app = app.clone();
        let seg1_path = seg1_path.clone();
        async move {
            let resp = app
                .oneshot(request(Method::GET, &seg1_path, Body::empty()))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            to_bytes(resp.into_body(), 1024 * 1024).await.unwrap()
        }
    });

    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !seg1_wait.is_finished(),
        "seg_1.m4s (current_msn + 1) must wait across seg_0 rollover instead of returning 404"
    );

    // Keyframe at 500ms seals seg_0 (`current_msn` -> 1); frames + keyframe at 1100ms seal seg_1.
    push_vp8_aac_pair(&mut pub_handle, 500_000_000, true).await;
    push_vp8_aac_pair(&mut pub_handle, 700_000_000, false).await;
    push_vp8_aac_pair(&mut pub_handle, 1_100_000_000, true).await;
    push_vp8_aac_pair(&mut pub_handle, 1_300_000_000, false).await;

    let streamed_seg1 = tokio::time::timeout(Duration::from_secs(3), seg1_wait)
        .await
        .unwrap()
        .unwrap();
    assert!(!streamed_seg1.is_empty());

    let completed_seg1 = {
        let mut out = None;
        for _ in 0..30 {
            let resp = app
                .clone()
                .oneshot(request(Method::GET, &seg1_path, Body::empty()))
                .await
                .unwrap();
            if resp.status() == StatusCode::OK {
                out = Some(to_bytes(resp.into_body(), 1024 * 1024).await.unwrap());
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        out.expect("expected completed seg_1.m4s")
    };
    assert_eq!(streamed_seg1, completed_seg1);

    let init_bytes = to_bytes(
        app.clone()
            .oneshot(request(Method::GET, &init1_path, Body::empty()))
            .await
            .unwrap()
            .into_body(),
        1024 * 1024,
    )
    .await
    .unwrap();
    let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut frames = Vec::new();
    demux.push_bytes(&init_bytes, &mut frames).unwrap();
    demux.push_bytes(&streamed_seg1, &mut frames).unwrap();
    demux.finish_eof().unwrap();
    assert!(frames.iter().any(|f| matches!(f, MediaFrame::Video { .. })));
    assert!(frames.iter().any(|f| matches!(f, MediaFrame::Audio { .. })));

    // 2. Far-future msn (> current_msn + 1) immediately returns 404.
    let t0 = tokio::time::Instant::now();
    let far_future = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/dash/v1/live/dash_rollover/{base_url_1}seg_50.m4s"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(far_future.status(), StatusCode::NOT_FOUND);
    assert!(t0.elapsed() < Duration::from_secs(1));

    // 3. Evicted msn (< first_msn) immediately returns 404.
    for ts in [1_600_000_000u64, 2_000_000_000, 2_400_000_000] {
        push_vp8_aac_pair(&mut pub_handle, ts, true).await;
    }
    push_vp8_aac_pair(&mut pub_handle, 2_600_000_000, false).await;
    let evicted_start = {
        let mut start = 0;
        for _ in 0..30 {
            let r = app
                .clone()
                .oneshot(request(
                    Method::GET,
                    "/dash/v1/live/dash_rollover/manifest.mpd",
                    Body::empty(),
                ))
                .await
                .unwrap();
            let xml = String::from_utf8(to_bytes(r.into_body(), 64 * 1024).await.unwrap().to_vec())
                .unwrap();
            let m = dash_formats::parser::parse_mpd(&xml).unwrap();
            let sn = m.periods[0].adaptation_sets[0].representations[0]
                .segment_template
                .as_ref()
                .unwrap()
                .start_number;
            if sn > 0 {
                start = sn;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(start > 0, "expected seg_0 to be evicted");
        start
    };
    let t1 = tokio::time::Instant::now();
    let evicted = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/dash/v1/live/dash_rollover/{base_url_1}seg_0.m4s"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(evicted.status(), StatusCode::NOT_FOUND);
    assert!(t1.elapsed() < Duration::from_secs(1));

    // Grab the handle before closing so we can also test a closed handle directly.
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
    let old_handle = packager.get_by_instance(&auth_req, &id1).unwrap();

    // 4. Ended window immediately returns 404 for current_msn and current_msn + 1.
    pub_handle.close().await.unwrap();
    let static_mpd = {
        let mut parsed = None;
        for _ in 0..30 {
            let r = app
                .clone()
                .oneshot(request(
                    Method::GET,
                    "/dash/v1/live/dash_rollover/manifest.mpd",
                    Body::empty(),
                ))
                .await
                .unwrap();
            let xml = String::from_utf8(to_bytes(r.into_body(), 64 * 1024).await.unwrap().to_vec())
                .unwrap();
            let m = dash_formats::parser::parse_mpd(&xml).unwrap();
            if m.mpd_type == MpdType::Static {
                parsed = Some(m);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        parsed.expect("expected Static MPD after close")
    };
    let static_tpl = static_mpd.periods[0].adaptation_sets[0].representations[0]
        .segment_template
        .as_ref()
        .unwrap();
    let ended_current_msn = static_tpl.start_number + static_tpl.timeline.len() as u64;
    for missing_msn in [ended_current_msn, ended_current_msn + 1] {
        let t = tokio::time::Instant::now();
        let resp = app
            .clone()
            .oneshot(request(
                Method::GET,
                &format!("/dash/v1/live/dash_rollover/{base_url_1}seg_{missing_msn}.m4s"),
                Body::empty(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "msn={missing_msn}");
        assert!(t.elapsed() < Duration::from_secs(1));
    }

    // 5. Replacement generation gets a new instance_id; stale instance_id never serves it.
    let mut pub_handle_2 = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    pub_handle_2.ignore_control();
    publish_vp8_aac_configs(&mut pub_handle_2).await;
    push_vp8_aac_pair(&mut pub_handle_2, 0, true).await;
    push_vp8_aac_pair(&mut pub_handle_2, 200_000_000, false).await;

    let base_url_2 = {
        let mut found = None;
        for _ in 0..30 {
            let r = app
                .clone()
                .oneshot(request(
                    Method::GET,
                    "/dash/v1/live/dash_rollover/manifest.mpd",
                    Body::empty(),
                ))
                .await
                .unwrap();
            let xml = String::from_utf8(to_bytes(r.into_body(), 64 * 1024).await.unwrap().to_vec())
                .unwrap();
            let m = dash_formats::parser::parse_mpd(&xml).unwrap();
            if m.mpd_type == MpdType::Dynamic {
                found = m.periods[0].adaptation_sets[0].representations[0]
                    .base_url
                    .clone();
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        found.expect("expected Dynamic MPD for replacement generation")
    };
    assert_ne!(base_url_2, base_url_1);

    // Wait for old instance EOS grace to elapse and verify closed handle returns NotFound immediately.
    tokio::time::timeout(Duration::from_secs(2), async {
        while !old_handle.is_closed_or_failed() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("expected old packager instance to close after eos_grace");
    let t_closed = tokio::time::Instant::now();
    assert!(matches!(
        old_handle
            .open_dash_segment(evicted_start, None, auth_req.grant())
            .await,
        Err(crate::sessions::cmaf_packager::errors::CmafPackagerError::NotFound)
    ));
    assert!(t_closed.elapsed() < Duration::from_secs(1));

    for stale_path in [
        format!("/dash/v1/live/dash_rollover/{base_url_1}seg_0.m4s"),
        format!("/dash/v1/live/dash_rollover/{base_url_1}init.mp4"),
    ] {
        let resp = app
            .clone()
            .oneshot(request(Method::GET, &stale_path, Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{stale_path}");
    }
    let gen2_init = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/dash/v1/live/dash_rollover/{base_url_2}init.mp4"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(gen2_init.status(), StatusCode::OK);

    pub_handle_2.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test]
async fn dash_segment_wait_handles_eos_timeout_and_refreshes_deadline_on_rollover() {
    // 1. EOS while waiting for `current_msn + 1` must return 404 (never 200 + broken CTE body).
    {
        let (handle, center_task) = spawn_center();
        let packager = CmafPackagerManager::new(
            CmafPackagerConfig::builder()
                .eos_grace(Duration::from_millis(500))
                .block_timeout(Duration::from_secs(3))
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
            AdmissionService::local_development(),
            ObservabilityHub::noop(),
        );
        let sid = StreamIdentifier::new("live".into(), "dash_eos_wait".into()).unwrap();
        let mut pub_handle = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
            .await
            .unwrap();
        pub_handle.ignore_control();
        publish_vp8_aac_configs(&mut pub_handle).await;
        push_vp8_aac_pair(&mut pub_handle, 0, true).await;
        push_vp8_aac_pair(&mut pub_handle, 200_000_000, false).await;

        let mpd_resp = app
            .clone()
            .oneshot(request(
                Method::GET,
                "/dash/v1/live/dash_eos_wait/manifest.mpd",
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
        let base_url = mpd.periods[0].adaptation_sets[0].representations[0]
            .base_url
            .clone()
            .expect("expected instance BaseURL");
        let seg1_path = format!("/dash/v1/live/dash_eos_wait/{base_url}seg_1.m4s");

        let seg1_wait = tokio::spawn({
            let app = app.clone();
            async move {
                app.oneshot(request(Method::GET, &seg1_path, Body::empty()))
                    .await
                    .unwrap()
                    .status()
            }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !seg1_wait.is_finished(),
            "seg_1.m4s must wait while seg_0 is active"
        );

        pub_handle.close().await.unwrap();
        let status = tokio::time::timeout(Duration::from_secs(2), seg1_wait)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "EOS while waiting for current_msn + 1 must return 404, not 200"
        );

        packager.shutdown_and_wait().await;
        center_task.abort();
    }

    // 2. BlockTimeout while waiting for `current_msn + 1` returns 503.
    {
        let (handle, center_task) = spawn_center();
        let packager = CmafPackagerManager::new(
            CmafPackagerConfig::builder()
                .block_timeout(Duration::from_millis(120))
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
            AdmissionService::local_development(),
            ObservabilityHub::noop(),
        );
        let sid = StreamIdentifier::new("live".into(), "dash_timeout".into()).unwrap();
        let mut pub_handle = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
            .await
            .unwrap();
        pub_handle.ignore_control();
        publish_vp8_aac_configs(&mut pub_handle).await;
        push_vp8_aac_pair(&mut pub_handle, 0, true).await;
        push_vp8_aac_pair(&mut pub_handle, 200_000_000, false).await;

        let mpd_resp = app
            .clone()
            .oneshot(request(
                Method::GET,
                "/dash/v1/live/dash_timeout/manifest.mpd",
                Body::empty(),
            ))
            .await
            .unwrap();
        let mpd_xml = String::from_utf8(
            to_bytes(mpd_resp.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let mpd = dash_formats::parser::parse_mpd(&mpd_xml).unwrap();
        let base_url = mpd.periods[0].adaptation_sets[0].representations[0]
            .base_url
            .clone()
            .unwrap();

        let resp = app
            .clone()
            .oneshot(request(
                Method::GET,
                &format!("/dash/v1/live/dash_timeout/{base_url}seg_1.m4s"),
                Body::empty(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        pub_handle.close().await.unwrap();
        packager.shutdown_and_wait().await;
        center_task.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn dash_rollover_refreshes_cte_deadline_and_idle_closed_handle_returns_not_found() {
    // Part A: Sealing `seg_0` refreshes the CTE chunk deadline for `seg_1`.
    {
        let (handle, center_task) = spawn_center();
        let packager = CmafPackagerManager::new(
            CmafPackagerConfig::builder()
                .idle_timeout(Duration::from_secs(30))
                .block_timeout(Duration::from_secs(2))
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
            AdmissionService::local_development(),
            ObservabilityHub::noop(),
        );
        let sid = StreamIdentifier::new("live".into(), "dash_refresh".into()).unwrap();
        let mut pub_handle = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
            .await
            .unwrap();
        pub_handle.ignore_control();
        publish_vp8_aac_configs(&mut pub_handle).await;
        push_vp8_aac_pair(&mut pub_handle, 0, true).await;
        push_vp8_aac_pair(&mut pub_handle, 200_000_000, false).await;

        let mpd_resp = app
            .clone()
            .oneshot(request(
                Method::GET,
                "/dash/v1/live/dash_refresh/manifest.mpd",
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
        let base_url = mpd.periods[0].adaptation_sets[0].representations[0]
            .base_url
            .clone()
            .unwrap();
        let seg1_path = format!("/dash/v1/live/dash_refresh/{base_url}seg_1.m4s");
        let init_bytes = to_bytes(
            app.clone()
                .oneshot(request(
                    Method::GET,
                    &format!("/dash/v1/live/dash_refresh/{base_url}init.mp4"),
                    Body::empty(),
                ))
                .await
                .unwrap()
                .into_body(),
            1024 * 1024,
        )
        .await
        .unwrap();

        let seg1_wait = tokio::spawn({
            let app = app.clone();
            async move {
                let resp = app
                    .oneshot(request(Method::GET, &seg1_path, Body::empty()))
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                to_bytes(resp.into_body(), 1024 * 1024).await.unwrap()
            }
        });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_millis(20)).await;
        tokio::time::advance(Duration::from_millis(1_500)).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(!seg1_wait.is_finished());

        // Seal seg_0 (`current_msn` -> 1) without emitting seg_1 part 0 yet.
        push_vp8_aac_pair(&mut pub_handle, 500_000_000, true).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_millis(20)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        // Total virtual elapsed (3.04s) now exceeds block_timeout (2s), while time since rollover is 1.5s.
        tokio::time::advance(Duration::from_millis(1_500)).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        push_vp8_aac_pair(&mut pub_handle, 700_000_000, false).await;
        push_vp8_aac_pair(&mut pub_handle, 1_100_000_000, true).await;
        push_vp8_aac_pair(&mut pub_handle, 1_300_000_000, false).await;

        let seg1_bytes = tokio::time::timeout(Duration::from_secs(2), seg1_wait)
            .await
            .unwrap()
            .unwrap();
        let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut frames = Vec::new();
        demux.push_bytes(&init_bytes, &mut frames).unwrap();
        demux.push_bytes(&seg1_bytes, &mut frames).unwrap();
        demux.finish_eof().unwrap();
        assert!(frames.iter().any(|f| matches!(f, MediaFrame::Video { .. })));
        assert!(frames.iter().any(|f| matches!(f, MediaFrame::Audio { .. })));

        pub_handle.close().await.unwrap();
        packager.shutdown_and_wait().await;
        center_task.abort();
    }

    // Part B: Genuine `!ended && closed` handle (closed via idle_timeout while publisher is live).
    {
        let (handle, center_task) = spawn_center();
        let packager = CmafPackagerManager::new(
            CmafPackagerConfig::builder()
                .idle_timeout(Duration::from_secs(3))
                .block_timeout(Duration::from_secs(2))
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
            AdmissionService::local_development(),
            ObservabilityHub::noop(),
        );
        let sid = StreamIdentifier::new("live".into(), "dash_idle_closed".into()).unwrap();
        let mut pub_handle = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, sid.clone()))
            .await
            .unwrap();
        pub_handle.ignore_control();
        publish_vp8_aac_configs(&mut pub_handle).await;
        push_vp8_aac_pair(&mut pub_handle, 0, true).await;
        push_vp8_aac_pair(&mut pub_handle, 200_000_000, false).await;

        let mpd_resp = app
            .clone()
            .oneshot(request(
                Method::GET,
                "/dash/v1/live/dash_idle_closed/manifest.mpd",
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
        let base_url = mpd.periods[0].adaptation_sets[0].representations[0]
            .base_url
            .clone()
            .unwrap();
        let id = base_url.trim_end_matches('/').rsplit('/').next().unwrap();
        let auth_req = authorize(
            &AdmissionService::local_development(),
            RequestMeta::new(
                AuthProtocol::Dash,
                Some("127.0.0.1:1234".parse().unwrap()),
                None,
            ),
            PlayIntent {
                stream: sid,
                options: PlaybackOptions::default(),
            },
            &AuthCredential::None,
        )
        .await
        .unwrap();
        let idle_handle = packager.get_by_instance(&auth_req, id).unwrap();

        for _ in 0..6 {
            if idle_handle.is_closed_or_failed() {
                break;
            }
            tokio::time::advance(Duration::from_secs(1)).await;
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
        }
        assert!(
            idle_handle.is_closed_or_failed(),
            "expected packager handle to close after idle_timeout"
        );
        assert!(
            !idle_handle.is_ended(),
            "expected publisher to remain live so window is !ended && closed"
        );

        let t0 = tokio::time::Instant::now();
        for msn in [0, 1] {
            assert!(
                matches!(
                    idle_handle
                        .open_dash_segment(msn, None, auth_req.grant())
                        .await,
                    Err(crate::sessions::cmaf_packager::errors::CmafPackagerError::NotFound)
                ),
                "expected immediate NotFound on !ended && closed handle for msn={msn}"
            );
        }
        assert!(t0.elapsed().is_zero());

        pub_handle.close().await.unwrap();
        packager.shutdown_and_wait().await;
        center_task.abort();
    }
}

#[tokio::test]
async fn dash_metrics_and_logs_classify_asset_and_stage_without_leaking_secrets() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let _metrics_guard = metrics::set_default_local_recorder(&recorder);
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _log_guard = yams_diagnostics::testing::set_default!(subscriber);

    let (handle, center_task) = spawn_center();
    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .block_timeout(Duration::from_millis(120))
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 300_000_000,
                target_segment_duration_ns: 1_000_000_000,
                part_target_duration_ns: 150_000_000,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let hub = ObservabilityHub::with_defaults();
    let app = cmaf_router(
        &handle,
        packager.clone(),
        AdmissionService::local_development(),
        hub.clone(),
    );

    let stream = "PRIVATE_STREAM";
    let missing_manifest = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/dash/v1/live/{stream}/manifest.mpd"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(missing_manifest.status(), StatusCode::NOT_FOUND);

    let sid = StreamIdentifier::new("live".into(), stream.into()).unwrap();
    let mut pub_handle = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    pub_handle.ignore_control();
    publish_vp8_aac_configs(&mut pub_handle).await;
    push_vp8_aac_pair(&mut pub_handle, 0, true).await;
    push_vp8_aac_pair(&mut pub_handle, 200_000_000, false).await;

    let mpd_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/dash/v1/live/{stream}/manifest.mpd"),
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
    let base_url = mpd.periods[0].adaptation_sets[0].representations[0]
        .base_url
        .clone()
        .expect("expected instance BaseURL");
    let id = base_url.trim_end_matches('/').rsplit('/').next().unwrap();

    // Seal seg_0 after manifest.mpd starts the packager so seg_0.m4s returns Complete(bytes).
    push_vp8_aac_pair(&mut pub_handle, 500_000_000, true).await;
    push_vp8_aac_pair(&mut pub_handle, 700_000_000, false).await;
    let next_rollover_msn = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(node) = hub.get_node(Some(PACKAGER_KIND), id, false)
                && node.snapshot["latest_msn"] == 0
                && let Some(current_msn) = node.snapshot["current_msn"].as_u64()
            {
                break current_msn + 1;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected seg_0 to be sealed into a complete segment");

    let cases = [
        (format!("{base_url}init.mp4"), StatusCode::OK),
        (format!("{base_url}seg_0.m4s"), StatusCode::OK),
        (format!("{base_url}seg_999.m4s"), StatusCode::NOT_FOUND),
        (
            format!("{base_url}seg_{next_rollover_msn}.m4s"),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            "instances/stale_id/seg_0.m4s".to_owned(),
            StatusCode::NOT_FOUND,
        ),
        (
            "instances/PRIVATE_STALE_ID/seg_0.m4s".to_owned(),
            StatusCode::NOT_FOUND,
        ),
        (
            "instances/stale_id/init.mp4".to_owned(),
            StatusCode::NOT_FOUND,
        ),
        ("manifest%2Empd".to_owned(), StatusCode::OK),
        ("seg_bad".to_owned(), StatusCode::BAD_REQUEST),
        (format!("{base_url}manifest.mpd"), StatusCode::BAD_REQUEST),
        (
            "unknown.bin?token=PRIVATE_SECRET".to_owned(),
            StatusCode::BAD_REQUEST,
        ),
    ];
    for (suffix, expected_status) in cases {
        let resp = app
            .clone()
            .oneshot(request(
                Method::GET,
                &format!("/dash/v1/live/{stream}/{suffix}"),
                Body::empty(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), expected_status, "{suffix}");
        let _ = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    }

    let rendered = recorder.handle().render();
    let records: Vec<_> = rendered
        .lines()
        .filter(|line| line.starts_with("yams_dash_requests_total{"))
        .collect();
    let expected = [
        ("manifest", "pre_bind", "404", 1),
        ("manifest", "pre_bind", "200", 2),
        ("init", "bound", "200", 1),
        ("segment", "bound", "200", 1),
        ("segment", "bound", "404", 1),
        ("segment", "bound", "503", 1),
        ("segment", "pre_bind", "404", 2),
        ("init", "pre_bind", "404", 1),
        ("other", "pre_bind", "400", 3),
    ];
    for (asset, stage, status, count) in expected {
        assert!(
            records.iter().any(|line| {
                line.contains(&format!("asset=\"{asset}\""))
                    && line.contains(&format!("stage=\"{stage}\""))
                    && line.contains(&format!("status=\"{status}\""))
                    && line.ends_with(&format!(" {count}"))
            }),
            "missing metric ({asset}, {stage}, {status}, {count}) in {records:?}"
        );
    }
    assert_eq!(records.len(), expected.len(), "{rendered}");
    assert!(!rendered.contains("PRIVATE"), "{rendered}");

    let log_text = logs.contents();
    let dash_logs: Vec<_> = log_text
        .lines()
        .filter(|line| line.contains("operation=\"dash.request\""))
        .collect();
    let expected_total: usize = expected.iter().map(|(_, _, _, c)| *c).sum();
    assert_eq!(dash_logs.len(), expected_total, "{log_text}");
    for (asset, stage, status, count) in expected {
        let matched = dash_logs
            .iter()
            .filter(|line| {
                line.contains(&format!("asset=\"{asset}\""))
                    && line.contains(&format!("stage=\"{stage}\""))
                    && line.contains(&format!("status={status}"))
            })
            .count();
        assert_eq!(
            matched, count,
            "missing log ({asset}, {stage}, {status}, {count}) in {log_text}"
        );
    }
    for line in &dash_logs {
        assert!(
            line.contains("DEBUG") && !line.contains("WARN"),
            "dash.request must log once at DEBUG without duplicate 5xx WARN: {line}"
        );
        assert!(
            line.contains("http.route="),
            "dash.request must run inside the http.request span: {line}"
        );
        if line.contains("stage=\"bound\"") {
            assert!(
                line.contains(&format!("instance_id=\"{id}\"")),
                "bound dash.request must carry server-minted instance_id: {line}"
            );
        } else {
            assert!(
                !line.contains("instance_id="),
                "pre_bind dash.request must not log instance_id: {line}"
            );
        }
    }
    assert!(!log_text.contains("PRIVATE"), "{log_text}");

    pub_handle.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}
