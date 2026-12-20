use std::{net::SocketAddr, time::Duration};

use axum::{
    body::{Body, Bytes, to_bytes},
    extract::ConnectInfo,
    http::{Method, Request, StatusCode},
};
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
};
use mp4_adapter::{
    cmaf::CmafSegmenterConfig,
    live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine, FragmentMode},
};
use observability::ObservabilityHub;
use server_utils::auth::AdmissionService;
use stream_center::{
    events::{PublishRequest, StreamTrackIds},
    gop::MediaFrame,
    metadata::StreamMetadata,
    stream_center::{StreamCenter, StreamCenterHandle},
    stream_source::PublishProtocol,
};
use stream_types::StreamIdentifier;
use tokio::sync::watch;
use tower::ServiceExt;

use http_server::{
    config::ServerProtocolsInfo,
    server::{HttpServer, HttpServerContext},
    sessions::{
        cmaf_packager::{CmafPackagerConfig, CmafPackagerManager},
        httpfmp4::HttpFmp4SessionConfig,
    },
};

fn build_test_app(
    handle: &StreamCenterHandle,
    packager: CmafPackagerManager,
    httpfmp4_config: HttpFmp4SessionConfig,
) -> axum::Router {
    HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        stream_center: handle.clone(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth: AdmissionService::local_development(),
        client_ice_servers: Vec::new(),
        cmaf_packager: packager,
        httpfmp4_config,
        httpflv_chunk_size: http_server::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
    })
}

fn get_req(uri: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()))
        .uri(uri)
        .body(Body::empty())
        .unwrap()
}

fn vp8_config_frame() -> MediaFrame {
    MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(Vp8VideoConfig {
            width: Some(320),
            height: Some(180),
            ..Default::default()
        })),
        layer_id: None,
    }
}

fn vp8_frame(ts_ns: u64, is_key: bool) -> MediaFrame {
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            if is_key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_nano(ts_ns),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: if is_key {
                Bytes::from_static(&[0x30, 0, 0, 0x9d, 1, 0x2a, 0x40, 1, 0xb4, 0, 0])
            } else {
                Bytes::from_static(&[0x31, 0, 0, 1])
            },
        },
    }
}

#[tokio::test(start_paused = true)]
async fn slow_unannounced_rtmp_publisher_past_200ms_succeeds_for_cmaf_and_httpfmp4() {
    check_late_first_track(Duration::from_secs(3)).await;
}

#[tokio::test(start_paused = true)]
async fn a_usable_first_track_does_not_time_out_while_waiting_for_optional_audio() {
    check_late_first_track(Duration::from_millis(450)).await;
}

async fn check_late_first_track(init_timeout: Duration) {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });

    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .init_timeout(init_timeout)
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 200_000_000,
                target_segment_duration_ns: 500_000_000,
                part_target_duration_ns: 100_000_000,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let fmp4_cfg = HttpFmp4SessionConfig::default()
        .with_init_timeout(init_timeout)
        .unwrap();
    let app = build_test_app(&handle, packager.clone(), fmp4_cfg);

    // Unannounced RTMP publisher (`TrackState::Unknown` for both audio and video).
    let sid = StreamIdentifier::new("live".into(), "slow_rtmp".into()).unwrap();
    let mut pub_handle = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    pub_handle.ignore_control();

    // Both manifest readers share the packager while the direct stream negotiates independently.
    let hls_fut = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(get_req("/hls/v1/live/slow_rtmp/index.m3u8"))
                .await
                .unwrap()
        }
    });
    let dash_fut = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(get_req("/dash/v1/live/slow_rtmp/manifest.mpd"))
                .await
                .unwrap()
        }
    });
    let fmp4_fut = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(get_req("/fmp4/v1/live/slow_rtmp.mp4"))
                .await
                .unwrap()
        }
    });

    // Wait 320ms (> 200ms companion window!) before sending initial config and frames.
    tokio::time::sleep(Duration::from_millis(320)).await;
    pub_handle
        .send(MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(StreamMetadata::default()),
        })
        .await
        .unwrap();
    pub_handle.send(vp8_config_frame()).await.unwrap();
    for (ts, key) in [(0u64, true), (150_000_000, false), (300_000_000, false)] {
        pub_handle.send(vp8_frame(ts, key)).await.unwrap();
    }

    let hls_resp = hls_fut.await.unwrap();
    let dash_resp = dash_fut.await.unwrap();
    let fmp4_resp = fmp4_fut.await.unwrap();
    assert_eq!(
        (hls_resp.status(), dash_resp.status(), fmp4_resp.status()),
        (StatusCode::OK, StatusCode::OK, StatusCode::OK)
    );

    // Close publisher and verify HTTP-fMP4 stream demuxes cleanly.
    pub_handle.close().await.unwrap();
    let fmp4_bytes = to_bytes(fmp4_resp.into_body(), 512 * 1024).await.unwrap();
    let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut frames = Vec::new();
    demux.push_bytes(&fmp4_bytes, &mut frames).unwrap();
    demux.finish_eof().unwrap();
    assert_eq!(
        frames
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .count(),
        3
    );

    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test]
async fn unannounced_empty_close_returns_404_init_timeout_returns_503_and_incompatible_returns_406()
{
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });

    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .init_timeout(Duration::from_millis(150))
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 200_000_000,
                target_segment_duration_ns: 500_000_000,
                part_target_duration_ns: 100_000_000,
                ..Default::default()
            })
            .build()
            .unwrap(),
    );
    let fmp4_cfg = HttpFmp4SessionConfig::try_new(FragmentMode::EveryKeyframe)
        .unwrap()
        .with_init_timeout(Duration::from_millis(150))
        .unwrap();
    let app = build_test_app(&handle, packager.clone(), fmp4_cfg);

    // 1. Empty-closing unannounced RTMP stream (even after onMetaData) -> 404 Not Found (NOT 406!).
    let empty_sid = StreamIdentifier::new("live".into(), "empty_rtmp".into()).unwrap();
    let mut empty_pub = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, empty_sid))
        .await
        .unwrap();
    empty_pub.ignore_control();
    let hls_empty = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(get_req("/hls/v1/live/empty_rtmp/index.m3u8"))
                .await
                .unwrap()
        }
    });
    let fmp4_empty = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(get_req("/fmp4/v1/live/empty_rtmp.mp4"))
                .await
                .unwrap()
        }
    });
    tokio::time::sleep(Duration::from_millis(25)).await;
    empty_pub
        .send(MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(StreamMetadata::default()),
        })
        .await
        .unwrap();
    empty_pub.close().await.unwrap();
    assert_eq!(hls_empty.await.unwrap().status(), StatusCode::NOT_FOUND);
    assert_eq!(fmp4_empty.await.unwrap().status(), StatusCode::NOT_FOUND);

    // 2. Quiet unannounced RTMP stream timing out before any codec arrives -> 503 Service Unavailable (NOT 406!).
    let quiet_sid = StreamIdentifier::new("live".into(), "quiet_rtmp".into()).unwrap();
    let mut quiet_pub = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, quiet_sid))
        .await
        .unwrap();
    quiet_pub.ignore_control();
    let hls_quiet = app
        .clone()
        .oneshot(get_req("/hls/v1/live/quiet_rtmp/index.m3u8"))
        .await
        .unwrap();
    assert_eq!(hls_quiet.status(), StatusCode::SERVICE_UNAVAILABLE);
    let dash_quiet = app
        .clone()
        .oneshot(get_req("/dash/v1/live/quiet_rtmp/manifest.mpd"))
        .await
        .unwrap();
    assert_eq!(dash_quiet.status(), StatusCode::SERVICE_UNAVAILABLE);
    let fmp4_quiet = app
        .clone()
        .oneshot(get_req("/fmp4/v1/live/quiet_rtmp.mp4"))
        .await
        .unwrap();
    assert_eq!(fmp4_quiet.status(), StatusCode::SERVICE_UNAVAILABLE);
    quiet_pub.close().await.unwrap();

    // 3. Single-track audio-only RTMP stream with 5s init_timeout does NOT stall for 5s (200ms companion cap).
    let fast_packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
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
    let fast_app = build_test_app(
        &handle,
        fast_packager.clone(),
        HttpFmp4SessionConfig::default(),
    );
    let audio_sid = StreamIdentifier::new("live".into(), "audio_only_rtmp".into()).unwrap();
    let mut audio_pub = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, audio_sid))
        .await
        .unwrap();
    audio_pub.ignore_control();
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
    let acfg = AudioConfig::from(asc);
    let afmt = acfg.audio_format().unwrap();
    audio_pub
        .send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(acfg),
        })
        .await
        .unwrap();
    for i in 0..8u64 {
        audio_pub
            .send(MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::AAC,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    i * 40_000_000,
                ),
                payload: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
            })
            .await
            .unwrap();
    }
    let t0 = tokio::time::Instant::now();
    let fmp4_audio_resp = fast_app
        .clone()
        .oneshot(get_req("/fmp4/v1/live/audio_only_rtmp.mp4"))
        .await
        .unwrap();
    assert_eq!(fmp4_audio_resp.status(), StatusCode::OK);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "single-track RTMP companion lookahead must stay ~200ms rather than 5s init_timeout"
    );
    drop(fmp4_audio_resp);
    audio_pub.close().await.unwrap();

    // 4. Unsupported observed codec on unannounced RTMP stream still returns 406 Not Acceptable.
    let unsup_sid = StreamIdentifier::new("live".into(), "unsup_rtmp".into()).unwrap();
    let mut unsup_pub = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, unsup_sid))
        .await
        .unwrap();
    unsup_pub.ignore_control();
    unsup_pub
        .send(MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::MP3,
                FrameType::KeyFrame,
                SampleRate::Hz44100,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from_static(&[0xFF, 0xFB, 0x90, 0x64]),
        })
        .await
        .unwrap();
    assert_eq!(
        fast_app
            .clone()
            .oneshot(get_req("/hls/v1/live/unsup_rtmp/index.m3u8"))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_ACCEPTABLE
    );
    assert_eq!(
        fast_app
            .clone()
            .oneshot(get_req("/fmp4/v1/live/unsup_rtmp.mp4"))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_ACCEPTABLE
    );

    // 5. Known-absent track (`?tracks=audio` on video-only pre-announced WebRTC) returns 406 immediately.
    let v_only_sid = StreamIdentifier::new("live".into(), "webrtc_v_only".into()).unwrap();
    let mut v_only_req = PublishRequest::new(PublishProtocol::WebRTC, v_only_sid);
    v_only_req.track_ids = StreamTrackIds {
        announced_video_codec: Some(VideoCodecCommon::VP8),
        complete: true,
        ..Default::default()
    };
    let mut v_only_pub = handle.publish(v_only_req).await.unwrap();
    v_only_pub.ignore_control();
    assert_eq!(
        fast_app
            .clone()
            .oneshot(get_req("/fmp4/v1/live/webrtc_v_only.mp4?tracks=audio"))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_ACCEPTABLE
    );

    v_only_pub.close().await.unwrap();
    unsup_pub.close().await.unwrap();
    fast_packager.shutdown_and_wait().await;
    packager.shutdown_and_wait().await;
    center_task.abort();
}
