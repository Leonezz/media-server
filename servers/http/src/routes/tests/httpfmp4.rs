use std::{sync::Arc, time::Duration};

use axum::{
    body::{Body, Bytes, to_bytes},
    http::{Method, StatusCode, header},
};
use futures::StreamExt;
use tokio::sync::watch;
use tower::ServiceExt;

use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
};
use mp4_adapter::{
    cmaf::{CmafInitSegment, CmafSegment, CmafSegmenterConfig},
    live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine, FragmentMode},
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
use stream_types::StreamIdentifier;

use crate::{
    config::ServerProtocolsInfo,
    server::{HttpServer, HttpServerContext},
    sessions::{
        cmaf_packager::{
            CmafPackagerConfig, CmafPackagerConfigError, CmafPackagerManager, CmafWindow,
            MAX_CMAF_BLOCK_TIMEOUT, MAX_CMAF_INIT_TIMEOUT,
        },
        httpflv::{
            errors::HttpFlvSessionError,
            session::{HttpFlvSession, HttpFlvSessionConfig},
        },
        httpfmp4::{
            errors::HttpFmp4SessionError,
            session::{HttpFmp4Session, HttpFmp4SessionConfig, HttpFmp4SessionConfigError},
        },
    },
};

use super::{build_cmaf_vp8_aac_wire, inspect_fmp4_fragments, request, vp8_sample};

#[tokio::test]
async fn failure_after_headers_preserves_the_source_and_logs_only_once() {
    use mp4_adapter::errors::Mp4AdapterError;
    use yams_diagnostics::find_source;

    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let response = crate::routes::media::live_response(
        "video/mp4",
        "test-session".to_owned(),
        Default::default(),
        futures::stream::iter([
            Ok(Bytes::from_static(b"prefix")),
            Err(HttpFmp4SessionError::Mp4AdapterError(
                Mp4AdapterError::InvalidFragment("PRIVATE_STREAM".to_owned()),
            )),
        ]),
    );
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    assert_eq!(stream.next().await.unwrap().unwrap(), "prefix");
    assert!(logs.contents().is_empty());
    let error = stream.next().await.unwrap().unwrap_err();
    assert!(matches!(
        find_source::<Mp4AdapterError>(&error),
        Some(Mp4AdapterError::InvalidFragment(_))
    ));
    assert!(stream.next().await.is_none());
    let output = logs.contents();
    assert_eq!(output.lines().count(), 1);
    for token in ["http.live_body", "mp4.invalid_fragment", "test-session"] {
        assert!(output.contains(token), "{output}");
    }
    assert!(!output.contains("PRIVATE_"));
}

#[tokio::test]
async fn cmaf_ingest_post_and_httpfmp4_pull_roundtrip_with_observability() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let hub = ObservabilityHub::with_defaults();
    let app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        relays: None,
        node: None,
        playback: Default::default(),
        stream_center: handle.clone(),
        signaling: None,
        observability: hub.clone(),
        auth: AdmissionService::local_development(),
        client_ice_servers: Vec::new(),
        cmaf_packager: Default::default(),
        vod_archive: None,
        httpfmp4_config: Default::default(),
        httpflv_chunk_size: crate::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
    });

    let wire = build_cmaf_vp8_aac_wire();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
    let body = Body::from_stream(futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    let ingest_task = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(request(Method::POST, "/cmaf/v1/live/cmaf_rt", body))
                .await
        }
    });

    // Send fMP4 stream in chunks so publish commits while stream remains active.
    tx.send(Ok(Bytes::copy_from_slice(&wire))).await.unwrap();

    // Wait for stream registration in StreamCenter.
    let stream_id = StreamIdentifier::new("live".into(), "cmaf_rt".into()).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if handle.describe(&stream_id).await.is_ok() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for CMAF stream"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let pull_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/fmp4/v1/live/cmaf_rt.mp4",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(pull_resp.status(), StatusCode::OK);
    assert_eq!(pull_resp.headers()[header::CONTENT_TYPE], "video/mp4");
    let session_id = pull_resp.headers()["x-yams-session-id"]
        .to_str()
        .unwrap()
        .to_owned();

    // Close CMAF ingest cleanly so pull stream also reaches EOF cleanly.
    drop(tx);
    let ingest_res = ingest_task.await.unwrap().unwrap();
    assert_eq!(ingest_res.status(), StatusCode::OK);

    let pulled_bytes = to_bytes(pull_resp.into_body(), 1024 * 1024).await.unwrap();
    let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut frames = Vec::new();
    demux.push_bytes(&pulled_bytes, &mut frames).unwrap();
    demux.finish_eof().unwrap();
    assert!(frames.iter().any(|f| matches!(f, MediaFrame::Video { .. })));
    assert!(frames.iter().any(|f| matches!(f, MediaFrame::Audio { .. })));

    let active_sessions = hub.list_nodes(None, false);
    assert!(
        !active_sessions
            .iter()
            .any(|s| s.meta.kind == "cmaf_ingest_session" || s.meta.kind == "httpfmp4_session"),
        "expected closed sessions only after roundtrip completion"
    );
    let all_sessions = hub.list_nodes(None, true);
    let ingest = all_sessions
        .iter()
        .find(|s| s.meta.kind == "cmaf_ingest_session")
        .expect("expected cmaf_ingest_session archive");
    let pull = all_sessions
        .iter()
        .find(|s| s.meta.kind == "httpfmp4_session")
        .expect("expected httpfmp4_session archive");
    assert_eq!(pull.meta.key, session_id);
    assert!(ingest.snapshot["publication_id"].is_string());
    assert_eq!(
        pull.snapshot["publication_id"],
        ingest.snapshot["publication_id"]
    );
    center_task.abort();
}

#[tokio::test]
async fn grant_expiry_during_lookahead_aborts_fmp4_and_flv_and_ended_non_part_hls_omits_server_control()
 {
    // 1. Ended non-part `CmafWindow` omits `#EXT-X-SERVER-CONTROL`, while live pre-part window includes `PART-HOLD-BACK`.
    let mut win = CmafWindow::new(4);
    win.set_init(CmafInitSegment {
        bytes: Bytes::from_static(b"init"),
        video_codec_rfc6381: Some("vp08".into()),
        audio_codec_rfc6381: None,
        audio_config: None,
        video_dimensions: Some((320, 180)),
        has_video: true,
        has_audio: false,
        cenc: None,
    })
    .unwrap();
    let live_pre_part =
        win.render_hls_media_playlist(250_000_000, 2_000_000_000, 10_000_000_000, "", "");
    assert!(live_pre_part.part_inf.is_some());
    assert!(
        live_pre_part
            .server_control
            .is_some_and(|sc| sc.part_hold_back.is_some() && sc.hold_back.is_some()),
        "live playlist with #EXT-X-PART-INF must emit PART-HOLD-BACK and HOLD-BACK"
    );
    win.push_segment(CmafSegment {
        msn: 0,
        discontinuity: false,
        start_ns: 0,
        duration_ns: 2_000_000_000,
        independent: true,
        parts: Vec::new(),
        events: Vec::new(),
        bytes: Bytes::from_static(b"seg0"),
        archive_bytes: Bytes::from_static(b"seg0"),
        raw_moof_mdat: Bytes::from_static(b"seg0"),
    })
    .unwrap();
    win.mark_ended();
    let ended_no_parts =
        win.render_hls_media_playlist(250_000_000, 2_000_000_000, 10_000_000_000, "", "");
    assert!(ended_no_parts.part_inf.is_none());
    assert!(ended_no_parts.server_control.is_none());
    assert!(ended_no_parts.end_list);

    // 2. Expiring grant mid-lookahead aborts `HttpFmp4Session` and `HttpFlvSession` (Standard) with `Forbidden`.
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let quiet_sid = StreamIdentifier::new("live".into(), "quiet_exp".into()).unwrap();
    let mut quiet_pub = handle
        .publish(PublishRequest::new(
            PublishProtocol::RTMP,
            quiet_sid.clone(),
        ))
        .await
        .unwrap();
    quiet_pub.ignore_control();

    let short_auth =
        AdmissionService::new(Arc::new(super::ShortGrant), Arc::new(super::ShortGrant));

    let fmp4_req = authorize(
        &short_auth,
        RequestMeta::new(AuthProtocol::HttpFmp4, None, None),
        PlayIntent {
            stream: quiet_sid.clone(),
            options: Default::default(),
        },
        &AuthCredential::None,
    )
    .await
    .unwrap();
    let fmp4_res = HttpFmp4Session::new(HttpFmp4SessionConfig::default(), handle.clone(), fmp4_req)
        .into_body_stream()
        .await;
    assert!(matches!(fmp4_res, Err(HttpFmp4SessionError::Forbidden)));

    let flv_req = authorize(
        &short_auth,
        RequestMeta::new(AuthProtocol::HttpFlv, None, None),
        PlayIntent {
            stream: quiet_sid,
            options: Default::default(),
        },
        &AuthCredential::None,
    )
    .await
    .unwrap();
    let flv_res = HttpFlvSession::new(
        HttpFlvSessionConfig {
            chunk_size: 4096,
            mode: server_utils::params::FlvMode::Standard,
        },
        handle,
        flv_req,
    )
    .into_body_stream()
    .await;
    assert!(matches!(flv_res, Err(HttpFlvSessionError::Forbidden)));

    quiet_pub.close().await.unwrap();
    center_task.abort();
}

/// Regression test for Comment #13: library constructors reject invalid bounds instead of silently clamping.
#[test]
fn http_server_and_library_configs_reject_invalid_bounds_without_clamping() {
    assert_eq!(
        CmafPackagerConfig::builder().window_segments(1).build(),
        Err(CmafPackagerConfigError::InvalidWindowSegments)
    );
    assert_eq!(
        CmafPackagerConfig::builder().window_segments(129).build(),
        Err(CmafPackagerConfigError::InvalidWindowSegments)
    );
    assert_eq!(
        CmafPackagerConfig::builder().max_packagers(0).build(),
        Err(CmafPackagerConfigError::InvalidMaxPackagers)
    );
    assert_eq!(
        CmafPackagerConfig::builder()
            .segmenter(CmafSegmenterConfig {
                target_segment_duration_ns: 2_000_000_000,
                part_target_duration_ns: 2_000_000_000,
                ..Default::default()
            })
            .build(),
        Err(CmafPackagerConfigError::InvalidPartTargetDuration)
    );
    assert_eq!(
        CmafPackagerConfig::builder()
            .idle_timeout(Duration::from_millis(3999))
            .segmenter(CmafSegmenterConfig {
                target_segment_duration_ns: 2_000_000_000,
                ..Default::default()
            })
            .build(),
        Err(CmafPackagerConfigError::InvalidIdleTimeout)
    );
    assert_eq!(
        HttpFmp4SessionConfig::try_new(FragmentMode::LowLatency {
            max_fragment_duration_ns: 0,
            flush_on_video_frame: true,
        }),
        Err(HttpFmp4SessionConfigError::InvalidMaxFragmentDuration)
    );
    assert_eq!(
        HttpFmp4SessionConfig::try_new(FragmentMode::LowLatency {
            max_fragment_duration_ns: 60_000_000_001,
            flush_on_video_frame: true,
        }),
        Err(HttpFmp4SessionConfigError::InvalidMaxFragmentDuration)
    );

    assert_eq!(
        CmafPackagerConfig::builder()
            .init_timeout(Duration::ZERO)
            .build(),
        Err(CmafPackagerConfigError::InvalidInitTimeout)
    );
    assert_eq!(
        CmafPackagerConfig::builder()
            .init_timeout(Duration::MAX)
            .build(),
        Err(CmafPackagerConfigError::InvalidInitTimeout)
    );
    assert_eq!(
        CmafPackagerConfig::builder()
            .init_timeout(MAX_CMAF_INIT_TIMEOUT + Duration::from_nanos(1))
            .build(),
        Err(CmafPackagerConfigError::InvalidInitTimeout)
    );
    assert!(
        CmafPackagerConfig::builder()
            .init_timeout(MAX_CMAF_INIT_TIMEOUT)
            .build()
            .is_ok()
    );
    assert_eq!(
        CmafPackagerConfig::builder()
            .block_timeout(Duration::ZERO)
            .build(),
        Err(CmafPackagerConfigError::InvalidBlockTimeout)
    );
    assert_eq!(
        CmafPackagerConfig::builder()
            .block_timeout(Duration::MAX)
            .build(),
        Err(CmafPackagerConfigError::InvalidBlockTimeout)
    );
    assert_eq!(
        CmafPackagerConfig::builder()
            .block_timeout(MAX_CMAF_BLOCK_TIMEOUT + Duration::from_nanos(1))
            .build(),
        Err(CmafPackagerConfigError::InvalidBlockTimeout)
    );
    assert!(
        CmafPackagerConfig::builder()
            .block_timeout(MAX_CMAF_BLOCK_TIMEOUT)
            .build()
            .is_ok()
    );

    let valid = CmafPackagerConfig::builder()
        .window_segments(2)
        .max_packagers(3)
        .build()
        .unwrap();
    let mgr = CmafPackagerManager::new(valid);
    assert_eq!(mgr.config().window_segments(), 2);
    assert_eq!(mgr.config().max_packagers(), 3);
}

/// Regression test for Comment #8: `HttpFmp4BodyStream` uses engine-driven flush deadlines
/// (`poll_flush_delay` / `poll_timeout` / `finish_eof`) instead of a hardcoded 50 ms sleep.
#[tokio::test(start_paused = true)]
async fn httpfmp4_every_keyframe_and_low_latency_follow_engine_deadlines() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let loopback = Some("127.0.0.1:4321".parse().unwrap());
    let local_auth = AdmissionService::local_development();

    // 1. `FragmentMode::EveryKeyframe`: 25 fps (40 ms/frame), GOP = 50 frames (2.0 s),
    //    113 frames total (3 keyframes at indices 0, 50, 100). Advancing paused clock 40 ms
    //    per frame must NOT trigger any premature 50 ms flush: exactly 3 `moof` fragments
    //    (50 + 50 + 13 samples) must be produced, and EVERY `moof`'s first sample must be sync!
    let sid_kf = StreamIdentifier::new("live".into(), "fmp4_kf".into()).unwrap();
    let mut pub_kf_req = PublishRequest::new(PublishProtocol::WebRTC, sid_kf.clone());
    pub_kf_req.track_ids = StreamTrackIds {
        announced_video_codec: Some(VideoCodecCommon::VP8),
        complete: true,
        ..Default::default()
    };
    let mut pub_kf = handle.publish(pub_kf_req).await.unwrap();
    pub_kf.ignore_control();
    pub_kf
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

    let auth_kf = authorize(
        &local_auth,
        RequestMeta::new(AuthProtocol::HttpFmp4, loopback, None),
        PlayIntent {
            stream: sid_kf,
            options: Default::default(),
        },
        &AuthCredential::None,
    )
    .await
    .unwrap();
    let kf_cfg = HttpFmp4SessionConfig::try_new(FragmentMode::EveryKeyframe).unwrap();
    let session = HttpFmp4Session::new(kf_cfg, handle.clone(), auth_kf);
    let session_id = session.session_id().to_owned();
    let mut kf_stream = session.into_body_stream().await.unwrap();
    // The subscription must keep its business identity with observation disabled.
    let description = handle.describe(&pub_kf.key().stream_id).await.unwrap();
    let subscriber = description.subscribers.values().next().unwrap();
    assert_eq!(subscriber.endpoint.session_id.as_ref(), Some(&session_id));

    let collect_kf = tokio::spawn(async move {
        let mut wire = Vec::new();
        while let Some(item) = kf_stream.next().await {
            wire.extend_from_slice(&item.unwrap());
        }
        wire
    });
    tokio::task::yield_now().await;

    for idx in 0..113u64 {
        let is_key = idx % 50 == 0;
        let ts_ns = idx * 40_000_000;
        pub_kf
            .send(MediaFrame::Video {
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
                    frame: vp8_sample(is_key, (640, 360)),
                },
            })
            .await
            .unwrap();
        tokio::time::advance(Duration::from_millis(40)).await;
        tokio::task::yield_now().await;
    }
    pub_kf.close().await.unwrap();

    let kf_wire = collect_kf.await.unwrap();
    let (dims, kf_fragments) = inspect_fmp4_fragments(&kf_wire);
    assert_eq!(dims, Some((640, 360)));
    assert_eq!(
        kf_fragments,
        vec![(50, true), (50, true), (13, true)],
        "EveryKeyframe mode must emit exactly 3 GOP-aligned moof fragments all starting on sync keyframes"
    );

    // 2. `FragmentMode::LowLatency { max_fragment_duration_ns: 200ms, flush_on_video_frame: false }`:
    //    Send 2 frames (0ms and 40ms) then go quiet: must NOT flush at 50ms, and MUST flush via
    //    `poll_timeout()` once the 200ms engine deadline expires!
    let sid_ll = StreamIdentifier::new("live".into(), "fmp4_ll_timer".into()).unwrap();
    let mut pub_ll_req = PublishRequest::new(PublishProtocol::WebRTC, sid_ll.clone());
    pub_ll_req.track_ids = StreamTrackIds {
        announced_video_codec: Some(VideoCodecCommon::VP8),
        complete: true,
        ..Default::default()
    };
    let mut pub_ll = handle.publish(pub_ll_req).await.unwrap();
    pub_ll.ignore_control();
    pub_ll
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

    let auth_ll = authorize(
        &local_auth,
        RequestMeta::new(AuthProtocol::HttpFmp4, loopback, None),
        PlayIntent {
            stream: sid_ll,
            options: Default::default(),
        },
        &AuthCredential::None,
    )
    .await
    .unwrap();
    let ll_cfg = HttpFmp4SessionConfig::try_new(FragmentMode::LowLatency {
        max_fragment_duration_ns: 200_000_000,
        flush_on_video_frame: false,
    })
    .unwrap();
    let mut ll_stream = HttpFmp4Session::new(ll_cfg, handle, auth_ll)
        .into_body_stream()
        .await
        .unwrap();

    let next_chunk = tokio::spawn(async move {
        let first = ll_stream.next().await.unwrap().unwrap();
        (first, ll_stream)
    });
    tokio::task::yield_now().await;

    for (idx, is_key) in [(0u64, true), (1u64, false)] {
        pub_ll
            .send(MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    if is_key {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(idx * 40_000_000),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: vp8_sample(is_key, (320, 180)),
                },
            })
            .await
            .unwrap();
    }
    tokio::task::yield_now().await;

    // At +80ms (< 200ms engine deadline), must NOT have flushed yet!
    tokio::time::advance(Duration::from_millis(80)).await;
    tokio::task::yield_now().await;
    assert!(
        !next_chunk.is_finished(),
        "LowLatency stream flushed prematurely before its 200ms engine deadline"
    );

    // Advance past 200ms -> `poll_timeout()` fires and emits `[ftyp][moov][moof][mdat]`!
    tokio::time::advance(Duration::from_millis(130)).await;
    let (chunk, remaining_stream) = next_chunk.await.unwrap();
    let (ll_dims, ll_frags) = inspect_fmp4_fragments(&chunk);
    assert_eq!(ll_dims, Some((320, 180)));
    assert_eq!(ll_frags, vec![(2, true)]);

    drop(remaining_stream);
    pub_ll.close().await.unwrap();
    center_task.abort();
}

#[tokio::test(start_paused = true)]
async fn stalled_center_times_out_fmp4_subscribe_with_503_and_respects_shorter_grant() {
    use axum::response::IntoResponse;
    use yams_diagnostics::find_source;

    #[derive(Debug)]
    struct ExpiringGrant(Duration);
    impl server_utils::auth::Authenticator for ExpiringGrant {
        fn authenticate<'a>(
            &'a self,
            _: &'a server_utils::auth::AuthRequest<'_>,
        ) -> server_utils::auth::AuthFuture<'a> {
            let ttl = self.0;
            Box::pin(async move {
                Ok(server_utils::auth::Identity {
                    subject: server_utils::auth::Subject::Authenticated {
                        issuer: "test".into(),
                        id: "u".into(),
                    },
                    expires_at: Some(tokio::time::Instant::now() + ttl),
                })
            })
        }
    }
    impl server_utils::auth::AccessPolicy for ExpiringGrant {
        fn evaluate(
            &self,
            _: server_utils::auth::PolicyInput<'_>,
        ) -> Result<server_utils::auth::Decision, server_utils::auth::AuthError> {
            Ok(server_utils::auth::Decision::Allow(Default::default()))
        }
    }

    let _center = StreamCenter::new();
    let id = StreamIdentifier::new("live".into(), "stalled_fmp4".into()).unwrap();
    let auth = authorize(
        &AdmissionService::local_development(),
        RequestMeta::new(
            AuthProtocol::HttpFmp4,
            Some("127.0.0.1:1234".parse().unwrap()),
            None,
        ),
        PlayIntent {
            stream: id.clone(),
            options: Default::default(),
        },
        &AuthCredential::None,
    )
    .await
    .unwrap();

    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);

    let err = HttpFmp4Session::new(HttpFmp4SessionConfig::default(), _center.handle(), auth)
        .into_body_stream()
        .await
        .err()
        .unwrap();
    assert!(matches!(err, HttpFmp4SessionError::ControlTimeout(_)));
    assert!(find_source::<tokio::time::error::Elapsed>(&err).is_some());
    let http = crate::errors::HttpServerError::from(err);
    assert_eq!(http.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(http.reason().code(), "http.fmp4.subscribe_timeout");
    assert_eq!(
        http.into_response().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let output = logs.contents();
    assert_eq!(output.lines().count(), 1, "{output}");
    assert!(
        output.contains("WARN") && output.contains("http.fmp4.subscribe_timeout"),
        "{output}"
    );

    let short_auth = AdmissionService::new(
        Arc::new(ExpiringGrant(Duration::from_secs(1))),
        Arc::new(ExpiringGrant(Duration::from_secs(1))),
    );
    let auth = authorize(
        &short_auth,
        RequestMeta::new(AuthProtocol::HttpFmp4, None, None),
        PlayIntent {
            stream: id,
            options: Default::default(),
        },
        &AuthCredential::None,
    )
    .await
    .unwrap();
    let err = HttpFmp4Session::new(HttpFmp4SessionConfig::default(), _center.handle(), auth)
        .into_body_stream()
        .await
        .err()
        .unwrap();
    assert!(matches!(err, HttpFmp4SessionError::Forbidden));
}
