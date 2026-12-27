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
use futures::StreamExt;
use mp4_adapter::{
    cmaf::CmafSegmenterConfig,
    live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine, FragmentMode},
};
use observability::ObservabilityHub;
use server_utils::auth::AdmissionService;
use stream_center::{
    events::{Publication, PublishRequest, StreamTrackIds},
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
        httpfmp4::{HttpFmp4SessionConfig, errors::HttpFmp4SessionError},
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
        relays: None,
        node: None,
        playback: Default::default(),
        stream_center: handle.clone(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth: AdmissionService::local_development(),
        client_ice_servers: Vec::new(),
        cmaf_packager: packager,
        vod_archive: None,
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

async fn send_aac(publisher: &Publication, samples: u64) {
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
    publisher
        .send(MediaFrame::audio_config(0, AudioConfig::from(asc)).unwrap())
        .await
        .unwrap();
    for i in 0..samples {
        publisher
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
}

#[tokio::test(start_paused = true)]
async fn announced_vvc_and_av2_with_aac_require_explicit_audio_only_playback() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let task = tokio::spawn(async move { center.run().await.unwrap() });
    let packager = CmafPackagerManager::default();
    let app = build_test_app(&handle, packager.clone(), Default::default());
    for (codec, auto_status, video_status) in [
        // VVC has no delivery profile. AV2 can activate if the publisher
        // supplies a sample before the initialization deadline.
        (
            VideoCodecCommon::VVC,
            StatusCode::NOT_ACCEPTABLE,
            StatusCode::NOT_ACCEPTABLE,
        ),
        (
            VideoCodecCommon::AV2,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        // Legacy FLV announcements have no sample representation and keep
        // their existing fallback to the playable AAC track.
        (
            VideoCodecCommon::SorensonH263,
            StatusCode::OK,
            StatusCode::NOT_ACCEPTABLE,
        ),
    ] {
        let sid = StreamIdentifier::new("live".into(), "mixed".into()).unwrap();
        let mut req = PublishRequest::new(PublishProtocol::RTSP, sid);
        req.track_ids = StreamTrackIds {
            announced_audio_codec: Some(AudioCodecCommon::AAC),
            announced_video_codec: Some(codec),
            complete: true,
            ..Default::default()
        };
        let mut publisher = handle.publish(req).await.unwrap();
        publisher.ignore_control();
        send_aac(&publisher, 8).await;
        for path in [
            "/fmp4/v1/live/mixed.mp4",
            "/hls/v1/live/mixed/master.m3u8",
            "/hls/v1/live/mixed/index.m3u8",
            "/dash/v1/live/mixed/manifest.mpd",
        ] {
            let resp = app.clone().oneshot(get_req(path)).await.unwrap();
            assert_eq!(resp.status(), auto_status, "{codec:?} {path}");
        }
        let video = app
            .clone()
            .oneshot(get_req("/fmp4/v1/live/mixed.mp4?tracks=video"))
            .await
            .unwrap();
        assert_eq!(video.status(), video_status, "{codec:?} video-only");
        for path in [
            "/hls/v1/live/mixed/master.m3u8?tracks=audio",
            "/dash/v1/live/mixed/manifest.mpd?tracks=audio",
        ] {
            let resp = app.clone().oneshot(get_req(path)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{codec:?} {path}");
        }
        let resp = app
            .clone()
            .oneshot(get_req("/fmp4/v1/live/mixed.mp4?tracks=audio"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        publisher.close().await.unwrap();
        let bytes = to_bytes(resp.into_body(), 512 * 1024).await.unwrap();
        let mut demux = Fmp4StreamDemuxEngine::new(Default::default());
        let mut frames = Vec::new();
        demux.push_bytes(&bytes, &mut frames).unwrap();
        demux.finish_eof().unwrap();
        assert!(!frames.iter().any(MediaFrame::is_video));
        assert_eq!(
            frames
                .iter()
                .filter(|f| f.audio_codec_id() == Some(AudioCodecCommon::AAC))
                .count(),
            8
        );
    }
    packager.shutdown_and_wait().await;
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn httpfmp4_av2_starts_on_the_activated_sample_and_rejects_a_new_sequence() {
    use codec_common::video::reader::parse_to_nal_units;
    use mp4_adapter::errors::Mp4AdapterError;

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let task = tokio::spawn(async move { center.run().await.unwrap() });
    let packager = CmafPackagerManager::default();
    let app = build_test_app(&handle, packager.clone(), Default::default());
    let sid = StreamIdentifier::new("live".into(), "av2".into()).unwrap();
    let mut publisher = handle
        .publish(PublishRequest::new(PublishProtocol::RTSP, sid))
        .await
        .unwrap();
    publisher.ignore_control();
    let send_key = |bytes: &'static [u8], timestamp_nano| {
        let payload = parse_to_nal_units(bytes, VideoCodecCommon::AV2, None).unwrap();
        let VideoFrameUnit::Av2 { unit } = &payload else {
            panic!()
        };
        [
            MediaFrame::VideoConfig {
                timestamp_nano,
                config: Box::new(VideoConfig::from(unit.config().unwrap().clone())),
                layer_id: None,
            },
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AV2,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(timestamp_nano),
                ),
                payload,
            },
        ]
    };
    let ivf = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
    let gray = include_bytes!("../../../codec/av2/tests/data/gray.obu");
    for frame in send_key(&ivf[44..286], 0) {
        publisher.send(frame).await.unwrap();
    }
    send_aac(&publisher, 1).await;
    let response = app.oneshot(get_req("/fmp4/v1/live/av2.mp4")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    let mut demux = Fmp4StreamDemuxEngine::new(Default::default());
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !out.iter().any(MediaFrame::is_video_key_frame) {
            let bytes = body.next().await.unwrap().unwrap();
            demux.push_bytes(&bytes, &mut out).unwrap();
        }
    })
    .await
    .unwrap();
    let info = demux.file_info().unwrap();
    assert_eq!(info.video_codec, Some(VideoCodecCommon::AV2));
    assert_eq!(info.audio_codec, Some(AudioCodecCommon::AAC));
    assert_eq!((info.width, info.height), (Some(128), Some(96)));
    for frame in send_key(gray, 40_000_000) {
        publisher.send(frame).await.unwrap();
    }
    publisher.close().await.unwrap();
    let err = loop {
        if let Err(err) = body
            .next()
            .await
            .expect("the replacement sequence must fail")
        {
            break err;
        }
    };
    assert!(matches!(
        yams_diagnostics::find_source::<HttpFmp4SessionError>(&err),
        Some(HttpFmp4SessionError::Mux(_))
    ));
    assert!(matches!(
        yams_diagnostics::find_source::<Mp4AdapterError>(&err),
        Some(Mp4AdapterError::VideoConfigurationChanged)
    ));
    assert!(body.next().await.is_none());
    packager.shutdown_and_wait().await;
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn late_vvc_and_av2_fail_the_open_fmp4_body_and_pending_cmaf_playlist() {
    use codec_common::video::reader::parse_to_nal_units;

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let task = tokio::spawn(async move { center.run().await.unwrap() });
    let packager = CmafPackagerManager::default();
    let app = build_test_app(&handle, packager.clone(), Default::default());
    let vtm = include_bytes!("../../../analyzer/inputs/tests/vtm.vvc");
    let ivf = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
    for (codec, bytes) in [
        (VideoCodecCommon::VVC, &vtm[..364]),
        (VideoCodecCommon::AV2, &ivf[44..286]),
    ] {
        let payload = parse_to_nal_units(bytes, codec, None).unwrap();
        let config = match &payload {
            VideoFrameUnit::Vvc { unit } => VideoConfig::from(unit.config().clone()),
            VideoFrameUnit::Av2 { unit } => VideoConfig::from(unit.config().unwrap().clone()),
            _ => unreachable!(),
        };
        for late in [
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(config),
                layer_id: None,
            },
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    codec,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(0),
                ),
                payload,
            },
        ] {
            let sid = StreamIdentifier::new("live".into(), "late_video".into()).unwrap();
            let mut publisher = handle
                .publish(PublishRequest::new(PublishProtocol::RTSP, sid))
                .await
                .unwrap();
            publisher.ignore_control();
            send_aac(&publisher, 1).await;
            let playlist = tokio::spawn(
                app.clone()
                    .oneshot(get_req("/hls/v1/live/late_video/index.m3u8")),
            );
            let stream = app
                .clone()
                .oneshot(get_req("/fmp4/v1/live/late_video.mp4"))
                .await
                .unwrap();
            assert_eq!(stream.status(), StatusCode::OK);
            let mut body = stream.into_body().into_data_stream();
            // The first audio fragment proves the companion probe has ended.
            // One AAC packet cannot yet complete a CMAF part.
            assert!(!body.next().await.unwrap().unwrap().is_empty());
            assert!(!playlist.is_finished());
            publisher.send(late).await.unwrap();
            publisher.close().await.unwrap();
            let err = body
                .next()
                .await
                .expect("late video must terminate the body")
                .unwrap_err();
            assert!(matches!(
                yams_diagnostics::find_source::<HttpFmp4SessionError>(&err),
                Some(HttpFmp4SessionError::NoCompatibleTracks)
            ));
            assert!(body.next().await.is_none());
            assert_eq!(
                playlist.await.unwrap().unwrap().status(),
                StatusCode::NOT_ACCEPTABLE
            );
        }
    }
    packager.shutdown_and_wait().await;
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn mp3_is_delivered_over_continuous_fmp4_and_never_dropped_from_a_cmaf_request() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let packager = CmafPackagerManager::default();
    let app = build_test_app(&handle, packager.clone(), Default::default());

    // MPEG-1 Layer III, 160 kb/s, 48 kHz stereo, zero side information and main data.
    let mut silence = vec![0; 480];
    silence[..4].copy_from_slice(&[0xff, 0xfb, 0xa4, 0x00]);
    let payload = Bytes::from(silence);
    let config = AudioConfig::from_inband_frame(AudioCodecCommon::MP3, payload.clone()).unwrap();
    for with_video in [false, true] {
        let sid = StreamIdentifier::new("live".into(), "mp3".into()).unwrap();
        let mut publisher = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, sid.clone()))
            .await
            .unwrap();
        publisher.ignore_control();
        if with_video {
            publisher.send(vp8_config_frame()).await.unwrap();
        }
        publisher
            .send(MediaFrame::audio_config(0, config.clone()).unwrap())
            .await
            .unwrap();
        if with_video {
            publisher.send(vp8_frame(0, true)).await.unwrap();
        }
        for i in 0..3 {
            publisher
                .send(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::MP3,
                        FrameType::KeyFrame,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        i * 24_000_000,
                    ),
                    payload: payload.clone(),
                })
                .await
                .unwrap();
        }
        for path in [
            "/hls/v1/live/mp3/master.m3u8",
            "/hls/v1/live/mp3/index.m3u8",
            "/dash/v1/live/mp3/manifest.mpd",
        ] {
            let response = app.clone().oneshot(get_req(path)).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::NOT_ACCEPTABLE,
                "{path}, video={with_video}"
            );
        }
        if with_video {
            let video = app
                .clone()
                .oneshot(get_req("/hls/v1/live/mp3/master.m3u8?tracks=video"))
                .await
                .unwrap();
            assert_eq!(video.status(), StatusCode::OK);
        }
        let stream = app
            .clone()
            .oneshot(get_req("/fmp4/v1/live/mp3.mp4"))
            .await
            .unwrap();
        assert_eq!(stream.status(), StatusCode::OK);
        publisher.close().await.unwrap();
        let bytes = to_bytes(stream.into_body(), 512 * 1024).await.unwrap();
        let mut demux = Fmp4StreamDemuxEngine::new(Default::default());
        let mut frames = Vec::new();
        demux.push_bytes(&bytes, &mut frames).unwrap();
        demux.finish_eof().unwrap();
        let mut audio = frames.iter().filter(|f| f.is_audio());
        assert!(
            matches!(audio.next(), Some(MediaFrame::AudioConfig { config: c, .. }) if c.same_decoder_config(&config))
        );
        for i in 0..3 {
            let Some(MediaFrame::Audio {
                frame_info,
                payload: sample,
            }) = audio.next()
            else {
                panic!("missing MP3 sample {i}");
            };
            assert_eq!(frame_info.timestamp_nano, i * 24_000_000);
            assert_eq!(sample, &payload);
        }
        assert!(audio.next().is_none());

        // Posting the very same init must fail before the server claims a publication.
        let ingest = Request::builder()
            .method(Method::POST)
            .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()))
            .uri("/cmaf/v1/live/mp3")
            .body(Body::from(bytes))
            .unwrap();
        let rejected = app.clone().oneshot(ingest).await.unwrap();
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
        assert!(handle.describe(&sid).await.is_err());
    }
    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test(start_paused = true)]
async fn late_mp3_after_the_companion_probe_fails_the_pending_cmaf_playlist() {
    use codec_common::audio::{Mp3Config, MpegVersion};

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let packager = CmafPackagerManager::default();
    let app = build_test_app(&handle, packager.clone(), Default::default());
    let sid = StreamIdentifier::new("live".into(), "late_mp3".into()).unwrap();
    let mut publisher = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    publisher.ignore_control();
    publisher.send(vp8_config_frame()).await.unwrap();
    publisher.send(vp8_frame(0, true)).await.unwrap();
    let playlist = tokio::spawn(app.oneshot(get_req("/hls/v1/live/late_mp3/index.m3u8")));
    // Video has selected a track table, but no part is ready yet.
    tokio::time::sleep(Duration::from_millis(350)).await;
    let mp3 = AudioConfig::Mp3(Mp3Config::try_new(MpegVersion::Mpeg1, 48_000, 2).unwrap());
    publisher
        .send(MediaFrame::audio_config(0, mp3).unwrap())
        .await
        .unwrap();
    publisher.send(vp8_frame(500_000_000, false)).await.unwrap();
    assert_eq!(
        playlist.await.unwrap().unwrap().status(),
        StatusCode::NOT_ACCEPTABLE
    );
    publisher.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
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
    send_aac(&audio_pub, 8).await;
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
                AudioCodecCommon::FLAC,
                FrameType::KeyFrame,
                SampleRate::Hz44100,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from_static(b"fLaC"),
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
