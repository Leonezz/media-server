use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    body::{Body, Bytes, to_bytes},
    extract::ConnectInfo,
    http::{Method, StatusCode, header},
};
use tokio::sync::{Notify, watch};
use tower::ServiceExt;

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
    live::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine},
};
use observability::ObservabilityHub;
use server_utils::auth::{
    AccessPolicy, Action, AdmissionService, Approval, AuthCredential, AuthError, AuthFuture,
    AuthProtocol, AuthRequest, Authenticator, Decision, Identity, PlayIntent, PolicyInput,
    RequestMeta, authorize,
};
use stream_center::{
    events::{PublishRequest, StreamTrackIds},
    gop::MediaFrame,
    stream_center::StreamCenter,
    stream_source::PublishProtocol,
};
use stream_types::{
    PlaybackOptions, PublicAttributes, ReplayPolicy, StreamIdentifier, TrackSelection,
};

use crate::{
    config::ServerProtocolsInfo,
    server::{HttpServer, HttpServerContext},
    sessions::cmaf_packager::{CmafPackagerConfig, CmafPackagerManager},
};

use super::{Policy, extract_hls_instance_prefix, inspect_fmp4_fragments, request};

#[tokio::test]
async fn hls_validation_auth_and_missing_stream() {
    let public_auth = AdmissionService::public_playback(vec![PlayIntent {
        stream: StreamIdentifier::new("live".into(), "pubhls".into()).unwrap(),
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
async fn hls_ll_hls_blocking_reload_preload_hint_and_segments_roundtrip() {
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

#[tokio::test]
async fn hls_simulcast_master_routes_layer_variants() {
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

    let sid = StreamIdentifier::new("live".into(), "hls_sim".into()).unwrap();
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

    for (rid, w, h) in [("h", 640u32, 360u32), ("l", 320u32, 180u32)] {
        pub_handle
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(Vp8VideoConfig {
                    width: Some(w),
                    height: Some(h),
                    ..Vp8VideoConfig::default()
                })),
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
            "/hls/v1/live/hls_sim/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(
        to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let hls_formats::playlist::HlsPlaylist::Master(master) =
        hls_formats::parser::parse_playlist(&body).unwrap()
    else {
        panic!("expected master playlist");
    };
    let uris: Vec<&str> = master.variants.iter().map(|v| v.uri.as_str()).collect();
    assert_eq!(uris.len(), 2);
    assert!(uris[0].starts_with("layers/h/instances/") && uris[0].ends_with("/index.m3u8"));
    assert!(uris[1].starts_with("layers/l/instances/") && uris[1].ends_with("/index.m3u8"));

    for uri in uris {
        let layer_resp = app
            .clone()
            .oneshot(request(
                Method::GET,
                &format!("/hls/v1/live/hls_sim/{uri}"),
                Body::empty(),
            ))
            .await
            .unwrap();
        assert_eq!(layer_resp.status(), StatusCode::OK);
        let text = String::from_utf8(
            to_bytes(layer_resp.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(matches!(
            hls_formats::parser::parse_playlist(&text).unwrap(),
            hls_formats::playlist::HlsPlaylist::Media(_)
        ));
    }

    pub_handle.close().await.unwrap();
    packager.shutdown_and_wait().await;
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

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let packager = CmafPackagerManager::default();
    let deny_layers_auth =
        AdmissionService::new(Arc::new(DenyFixedLayers), Arc::new(DenyFixedLayers));
    let app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        stream_center: handle.clone(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth: deny_layers_auth,
        client_ice_servers: Vec::new(),
        cmaf_packager: packager.clone(),
        httpfmp4_config: Default::default(),
    });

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
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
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
    let app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        stream_center: handle.clone(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth: AdmissionService::new(policy.clone(), policy),
        client_ice_servers: Vec::new(),
        cmaf_packager: packager.clone(),
        httpfmp4_config: Default::default(),
    });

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

#[tokio::test]
async fn cmaf_packager_max_limit_eos_eviction_empty_eos_idle_wakeup_and_drop_cleanup() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });

    // 1. max_packagers = 1 rejects 2nd live stream with 503, then evicts eos_grace entry for new stream.
    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .max_packagers(1)
            .eos_grace(Duration::from_secs(10))
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: 200_000_000,
                target_segment_duration_ns: 500_000_000,
                part_target_duration_ns: 100_000_000,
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
                        frame: Bytes::from_static(&[
                            0x30, 0x01, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xB4, 0x00,
                        ]),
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

    // `cap1` is now in `eos_grace`; `cap2` evicts `cap1` and succeeds!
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
    let app2 = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        stream_center: handle.clone(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth: AdmissionService::local_development(),
        client_ice_servers: Vec::new(),
        cmaf_packager: packager2.clone(),
        httpfmp4_config: Default::default(),
    });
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
    let idle_app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        stream_center: handle.clone(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth: AdmissionService::local_development(),
        client_ice_servers: Vec::new(),
        cmaf_packager: fast_idle_packager.clone(),
        httpfmp4_config: Default::default(),
    });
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
        let temp_app = HttpServer::build_router(HttpServerContext {
            protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
            moq_cert_hashes_getter: None,
            stream_center: handle.clone(),
            signaling: None,
            observability: ObservabilityHub::noop(),
            auth: AdmissionService::local_development(),
            client_ice_servers: Vec::new(),
            cmaf_packager: CmafPackagerManager::default(),
            httpfmp4_config: Default::default(),
        });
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

#[tokio::test]
async fn simulcast_audio_only_query_propagation_encoded_rid_eos_grace_and_error_precedence() {
    #[derive(Debug)]
    struct OnlySpecialLayer;
    impl Authenticator for OnlySpecialLayer {
        fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(async { Ok(Identity::authenticated("iss", "viewer")) })
        }
    }
    impl AccessPolicy for OnlySpecialLayer {
        fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
            match input.action {
                Action::Play(play) => match play.options.preferred_layer() {
                    None | Some("h/1") => Ok(Decision::Allow(Approval::default())),
                    Some(_) => Ok(Decision::Deny),
                },
                _ => Ok(Decision::Allow(Approval::default())),
            }
        }
    }

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .init_timeout(Duration::from_millis(120))
            .eos_grace(Duration::from_secs(5))
            .build()
            .unwrap(),
    );
    let app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        stream_center: handle.clone(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth: AdmissionService::new(Arc::new(OnlySpecialLayer), Arc::new(OnlySpecialLayer)),
        client_ice_servers: Vec::new(),
        cmaf_packager: packager.clone(),
        httpfmp4_config: Default::default(),
    });

    // 1. Simulcast stream where layer "denied" is 403 and permitted layer "h/1" has no frames yet ->
    //    must return 503 Service Unavailable (InitTimeout), NOT 403 or 404!
    let silent_sid = StreamIdentifier::new("live".into(), "sim_err".into()).unwrap();
    let mut silent_req = PublishRequest::new(PublishProtocol::WebRTC, silent_sid);
    silent_req.track_ids = StreamTrackIds {
        simulcast_rids: vec!["denied".to_owned(), "h/1".to_owned()],
        announced_video_codec: Some(VideoCodecCommon::VP8),
        announced_audio_codec: Some(AudioCodecCommon::AAC),
        complete: true,
        ..Default::default()
    };
    let mut silent_pub = handle.publish(silent_req).await.unwrap();
    silent_pub.ignore_control();

    for path in [
        "/hls/v1/live/sim_err/master.m3u8",
        "/dash/v1/live/sim_err/manifest.mpd",
    ] {
        let resp = app
            .clone()
            .oneshot(request(Method::GET, path, Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
    }
    silent_pub.close().await.unwrap();

    // 2. Active simulcast stream with slash-containing rid "h/1" + audio track:
    let sid = StreamIdentifier::new("live".into(), "sim_rich".into()).unwrap();
    let mut req = PublishRequest::new(PublishProtocol::WebRTC, sid);
    req.track_ids = StreamTrackIds {
        simulcast_rids: vec!["denied".to_owned(), "h/1".to_owned()],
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
        .send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(acfg),
        })
        .await
        .unwrap();
    pub_handle
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(Vp8VideoConfig {
                width: Some(640),
                height: Some(360),
                ..Default::default()
            })),
            layer_id: Some("h/1".to_owned()),
        })
        .await
        .unwrap();
    for (ts, key) in [(0u64, true), (300_000_000, false), (450_000_000, false)] {
        let mut vinfo = VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            if key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_nano(ts),
        );
        vinfo.layer_id = Some("h/1".to_owned());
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

    // `?tracks=audio` on simulcast stream takes single-stream audio branch and preserves `?tracks=audio`.
    let audio_master = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/sim_rich/master.m3u8?tracks=audio",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(audio_master.status(), StatusCode::OK);
    let audio_master_str = String::from_utf8(
        to_bytes(audio_master.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(audio_master_str.contains("/index.m3u8?tracks=audio"));

    let audio_index = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/sim_rich/index.m3u8?tracks=audio",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(audio_index.status(), StatusCode::OK);
    let audio_index_str = String::from_utf8(
        to_bytes(audio_index.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(audio_index_str.contains("/init.mp4?tracks=audio"));

    let audio_mpd = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/sim_rich/manifest.mpd?tracks=audio",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(audio_mpd.status(), StatusCode::OK);
    let audio_mpd_xml = String::from_utf8(
        to_bytes(audio_mpd.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(audio_mpd_xml.contains("init.mp4?tracks=audio"));
    assert!(audio_mpd_xml.contains("seg_$Number$.m4s?tracks=audio"));

    // Simulcast `?tracks=video` percent-encodes rid `"h/1"` -> `"layers/h%2F1/instances/{id}/index.m3u8?tracks=video"`.
    let video_master = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/sim_rich/master.m3u8?tracks=video",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(video_master.status(), StatusCode::OK);
    let video_master_str = String::from_utf8(
        to_bytes(video_master.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        video_master_str.contains("layers/h%2F1/instances/")
            && video_master_str.contains("/index.m3u8?tracks=video")
    );

    // Query-layer media playlist (`index.m3u8?layer=h%2F1`) propagates `?layer=h%2F1` to segments/parts.
    let qlayer_index = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/sim_rich/index.m3u8?layer=h%2F1",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(qlayer_index.status(), StatusCode::OK);
    let qlayer_str = String::from_utf8(
        to_bytes(qlayer_index.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(qlayer_str.contains("/init.mp4?layer=h%2F1"));

    let sim_mpd = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/dash/v1/live/sim_rich/manifest.mpd",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(sim_mpd.status(), StatusCode::OK);
    let sim_mpd_xml = String::from_utf8(
        to_bytes(sim_mpd.into_body(), 16 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(sim_mpd_xml.contains("<BaseURL>layers/h%2F1/instances/"));

    // Close publisher -> during `eos_grace`, both `master.m3u8` and `manifest.mpd` remain 200 OK!
    pub_handle.close().await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert_eq!(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/sim_rich/master.m3u8",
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
                "/dash/v1/live/sim_rich/manifest.mpd",
                Body::empty()
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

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
        auth: AdmissionService::new(Arc::new(AllowOnlyLowLayer), Arc::new(AllowOnlyLowLayer)),
        client_ice_servers: Vec::new(),
        cmaf_packager: packager.clone(),
        httpfmp4_config: Default::default(),
    });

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

/// Regression test for Comment #3:
/// 1. Same-name republish (`A` 320x180 -> `B` 640x360) binds derived HLS and DASH asset URIs to
///    non-reusable window `instance_id`s so A's saved URLs NEVER return B's 640x360 bytes (serving
///    A's retained 320x180 window during `eos_grace`, and `404` after eviction/close, while fresh
///    manifests serve B's 640x360).
/// 2. Idle timeout eviction while stream remains live returns `404` for old instance URLs without
///    lazily respawning a new packager.
#[tokio::test]
async fn republish_and_idle_eviction_isolate_derived_hls_and_dash_instance_assets() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });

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
                        frame: Bytes::from_static(&[
                            0x30, 0x01, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xB4, 0x00,
                        ]),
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

    // After A's `eos_grace` expires, every single URL from A returns 404 Not Found while B stays live!
    tokio::time::sleep(Duration::from_millis(320)).await;
    for old_url in [
        &hls_a_index_url,
        &hls_a_init_url,
        &hls_a_seg0_url,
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
    for evicted_url in [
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

/// Regression test for Comment #9: when a long GOP without a second keyframe exceeds
/// `max_segment_duration_ns` and force-cuts segment #1 on a non-keyframe (`CodedFrames`),
/// segment #0 starts on a sync keyframe while segment #1 starts on a non-sync frame, and
/// HLS omits `#EXT-X-INDEPENDENT-SEGMENTS` while DASH omits `startWithSAP="1"`.
#[tokio::test]
async fn forced_non_keyframe_segment_cut_omits_hls_independent_segments_and_dash_sap() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });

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
                    frame: Bytes::from_static(&[
                        0x30, 0x01, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xB4, 0x00,
                    ]),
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
                    frame: Bytes::from_static(&[0x31, 0x02, 0x00, 0x01, 0x02]),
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

/// Regression test for Comment #11: if Request A pauses after `describe_layer` (observing stale
/// `pub_key_A`) while Stream B replaces Stream A and Request B commits B's packager, Request A
/// detects the slot generation advance, re-describes B, and returns B's existing packager handle
/// without overwriting or cancelling B.
#[tokio::test]
async fn stale_describe_layer_result_never_overwrites_or_cancels_newer_publication() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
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
                        frame: Bytes::from_static(&[
                            0x30, 0x01, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xB4, 0x00,
                        ]),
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

/// Regression test for Comment #12: if `(msn, part_index)` is inserted into `CmafWindow` and
/// updates `cursor.latest_part = Some((msn, part_index))` right after `rx.borrow_and_update()`
/// and before `get_part_blocking` evaluates the cursor, `get_part_blocking` reads both
/// `part_cache` and `cursor` under one `window.read()` lock and returns the part immediately
/// without false `404` or waiting for a subsequent part.
#[tokio::test]
async fn get_part_blocking_returns_part_arriving_right_before_cursor_check_without_false_404() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });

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

/// Regression test for Round 5 Item [2]:
/// Multi-layer retention isolation across consecutive same-name publications:
/// - Publish A (`320x180`, simulcast RIDs `h`, `l`), fetch HLS master & DASH MPD, close A.
/// - Within retention (`eos_grace`), publish B (`640x360`, simulcast RIDs `h`, `m`), verify live master
///   lists only `h, m`, then close B so BOTH A and B are inside `eos_grace`.
/// - Fetching HLS master and DASH MPD must return 200 listing ONLY `h` and `m` (`640x360`, B's instances),
///   never mixing in A's stale `l` (`320x180`), while A's historical instance URL still reads only A.
#[tokio::test]
async fn retention_master_and_mpd_never_mix_layers_from_previous_publication() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });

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
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });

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
                frame: if is_key {
                    Bytes::from_static(&[0x10, 0x02, 0x00, 0x9d, 0x01, 0x2a])
                } else {
                    Bytes::from_static(&[0x31, 0x02, 0x00, 0x01, 0x02])
                },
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

    // Phase 3: push 4 short 1.0s IDR GOPs (at 6.0s, 7.0s, 8.0s, 9.0s, 10.0s) so forced-cut seg_0 (msn 0)
    // and non-independent seg_1 (msn 1) are evicted from the 3-segment sliding window!
    for idx in 141..=251u64 {
        let is_key = idx >= 150 && (idx - 150) % 25 == 0;
        pub_handle.send(send_25fps(idx, is_key)).await.unwrap();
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

    pub_handle.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test]
async fn low_fps_660ms_vp8_media_playlist_and_mpd_never_exceed_constant_target_duration() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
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
            frame: if is_key {
                Bytes::from_static(&[
                    0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x80, 0x02, 0x68, 0x01, 0x00, 0x00,
                ])
            } else {
                Bytes::from_static(&[0x51, 0x00, 0x00, 0x55, 0x66])
            },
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
    for idx in 4..=17u64 {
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

    // Also verify DASH MPD SegmentTimeline entries never exceed 10000 ms!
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
    for entry in &tpl.timeline {
        assert!(
            entry.d <= 10_000,
            "MPD segment duration {} ms exceeded 10000 ms ceiling in:\n{mpd_raw}",
            entry.d
        );
    }

    packager.shutdown_and_wait().await;
    center_task.abort();
}

#[tokio::test]
async fn simulcast_retained_manifests_keep_fixed_layers_after_unlayered_auto_playlist_request() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let packager = CmafPackagerManager::new(
        CmafPackagerConfig::builder()
            .eos_grace(Duration::from_secs(10))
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
