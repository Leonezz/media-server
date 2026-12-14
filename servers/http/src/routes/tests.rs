use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use webrtc_signaling::{
    WebRtcSignaling, WebRtcSignalingError, WhepPlayResponse,
    server::{Command, channel},
};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{ConnectInfo, Request},
    http::{Method, StatusCode, header},
};
use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use observability::ObservabilityHub;
use server_utils::auth::{
    AccessPolicy, Action, AdmissionService, Approval, AuthCredential, AuthError, AuthFuture,
    AuthProtocol, AuthRequest, Authenticator, Decision, Identity, PlayIntent, PolicyInput,
    ResourceAction,
};
use stream_center::{
    events::PublishRequest, stream_center::StreamCenter, stream_source::PublishProtocol,
};
use stream_types::{
    LayerId, LayerSelection, PublicAttributes, ReplayPolicy, StreamIdentifier, TrackSelection,
};
use tokio::sync::watch;
use tower::ServiceExt;

use crate::{
    config::ServerProtocolsInfo,
    server::{HttpServer, HttpServerContext},
};

fn router(auth: AdmissionService, bus: WebRtcSignaling, center: &StreamCenter) -> Router {
    HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        stream_center: center.handle(),
        signaling: Some(bus),
        observability: ObservabilityHub::noop(),
        auth,
        client_ice_servers: Vec::new(),
        cmaf_packager: Default::default(),
        httpfmp4_config: Default::default(),
    })
}

fn request(method: Method, uri: &str, body: Body) -> Request {
    Request::builder()
        .method(method)
        .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()))
        .uri(uri)
        .body(body)
        .unwrap()
}

#[derive(Debug, Default)]
struct Policy {
    plays: Mutex<Vec<(AuthProtocol, PlayIntent)>>,
    controls: Mutex<Vec<ResourceAction>>,
}

impl Authenticator for Policy {
    fn authenticate<'a>(&'a self, req: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async move {
            match req.credential {
                AuthCredential::None => Err(AuthError::unauthorized("private-policy-reason")),
                AuthCredential::Bearer(v) if v == "approved" => {
                    Ok(Identity::authenticated("test", "viewer"))
                }
                _ => Err(AuthError::forbidden("private-policy-reason")),
            }
        })
    }
}

#[tokio::test]
async fn paths_and_parameters_have_one_unambiguous_representation() {
    let app = router(
        server_utils::auth::AdmissionService::local_development(),
        channel().0,
        &StreamCenter::new(),
    );
    for (method, path, status) in [
        (Method::POST, "/webrtc/v1/whep?app=live&stream=x", 404),
        (Method::POST, "/webrtc/v1/whip?app=live&stream=x", 404),
        (Method::POST, "/webrtc/v1/whip/live/x?tracks=video", 400),
        (Method::POST, "/webrtc/v1/whep/live/x?app=other", 400),
        (Method::POST, "/webrtc/v1/whep/live/x?token=secret", 400),
        (Method::POST, "/webrtc/v1/whep/live/%2F", 400),
        (Method::POST, "/webrtc/v1/whep/live/%FF", 400),
        (Method::POST, "/webrtc/v1/whep/live/%2", 400),
        (Method::POST, "/webrtc/v1/whep/live/x?flv=standard", 400),
        (
            Method::POST,
            "/webrtc/v1/whep/live/x?tracks=audio&layer=h",
            400,
        ),
        (
            Method::POST,
            "/webrtc/v1/whep/live/x?tracks=video&%74racks=audio",
            400,
        ),
        (Method::GET, "/live_stream/v1/live/.flv", 400),
        (Method::GET, "/live_stream/v1/live/name", 400),
        (
            Method::GET,
            "/live_stream/v1/live/cam.flv?videoOnly=false",
            400,
        ),
        (Method::GET, "/live_stream/v1/live/cam.flv?legacy=true", 400),
        (Method::PATCH, "/webrtc/v1/resource/s?token=secret", 400),
        (Method::POST, "/webrtc/v1/resource/s/layer", 405),
    ] {
        let resp = app
            .clone()
            .oneshot(request(method, path, Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), status, "{path}");
    }
    for credentials in [
        vec!["Bearer"],
        vec!["Bearer x", "Bearer y"],
        vec!["Bearer x, Bearer y"],
    ] {
        let mut req = request(Method::POST, "/webrtc/v1/whep/live/x", Body::empty());
        for value in credentials {
            req.headers_mut()
                .append(header::AUTHORIZATION, value.parse().unwrap());
        }
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }
}

#[tokio::test]
async fn denial_precedes_body_reads_and_each_control_needs_fresh_authorization() {
    let policy = Arc::new(Policy::default());
    let app = router(
        AdmissionService::new(policy.clone(), policy.clone()),
        channel().0,
        &StreamCenter::new(),
    );
    for (method, uri) in [
        (Method::POST, "/webrtc/v1/whip/a/b"),
        (Method::POST, "/webrtc/v1/whep/a/b"),
        (Method::PATCH, "/webrtc/v1/resource/session"),
        (Method::DELETE, "/webrtc/v1/resource/session"),
        (Method::PATCH, "/webrtc/v1/resource/session/layer"),
        (Method::DELETE, "/webrtc/v1/resource/session/layer"),
    ] {
        let stream = futures::stream::poll_fn::<Result<Bytes, std::io::Error>, _>(|_| {
            panic!("polled a denied body")
        });
        let resp = app
            .clone()
            .oneshot(request(method, uri, Body::from_stream(stream)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(resp.headers()[header::WWW_AUTHENTICATE], "Bearer");
        assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert!(to_bytes(resp.into_body(), 1024).await.unwrap().is_empty());
    }
    assert!(
        policy.controls.lock().unwrap().is_empty(),
        "denied identities must never reach policy"
    );
    let mut req = request(Method::GET, "/live_stream/v1/live/x.flv", Body::empty());
    req.headers_mut()
        .insert(header::AUTHORIZATION, "Bearer forbidden".parse().unwrap());
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(to_bytes(resp.into_body(), 1024).await.unwrap().is_empty());
}

#[tokio::test]
async fn flv_and_whep_share_the_authorized_target_options_and_trusted_peer() {
    let policy = Arc::new(Policy::default());
    let (bus, mut whep) = channel();
    let mut center = StreamCenter::new();
    let app = router(
        AdmissionService::new(policy.clone(), policy.clone()),
        bus,
        &center,
    );
    let handle = center.handle();
    let task = tokio::spawn(async move { center.run().await.unwrap() });
    let peer: SocketAddr = "127.0.0.1:4567".parse().unwrap();
    let stream = StreamIdentifier::new("app".into(), "cam%2F.flv".into()).unwrap();
    let _publication = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, stream.clone()))
        .await
        .unwrap();
    let authorized = |method, uri| {
        let mut req = request(method, uri, Body::empty());
        req.extensions_mut().insert(ConnectInfo(peer));
        req.headers_mut()
            .insert(header::AUTHORIZATION, "Bearer approved".parse().unwrap());
        req.headers_mut()
            .insert("x-forwarded-for", "203.0.113.1".parse().unwrap());
        req
    };
    let flv = app
        .clone()
        .oneshot(authorized(
            Method::GET,
            "/live_stream/v1/%61pp/cam%252F.flv.flv?tracks=video&replayGops=0&flv=enhanced",
        ))
        .await
        .unwrap();
    assert_eq!(flv.status(), StatusCode::OK);
    let desc = handle.describe(&stream).await.unwrap();
    let sub = desc.subscribers.values().next().unwrap();
    assert_eq!(sub.endpoint.peer_addr, Some(peer));
    assert_eq!(sub.attributes.label(), Some("retained"));
    assert_eq!(sub.options.tracks(), TrackSelection::VideoOnly);
    assert_eq!(sub.options.replay(), ReplayPolicy::LiveOnly);
    let req = authorized(
        Method::POST,
        "/webrtc/v1/whep/app/cam%252F.flv?tracks=video&replayGops=0",
    );
    let handler = async {
        let Command::Play(call) = whep.recv().await.unwrap() else {
            panic!()
        };
        let auth = &call.request.authorization;
        assert_eq!(auth.meta().peer_addr, Some(peer));
        assert_eq!(auth.payload().stream, stream);
        assert_eq!(auth.payload().options, sub.options);
        assert_eq!(auth.grant().attributes, sub.attributes);
        assert!(call.request.offer_sdp.is_none());
        assert!(
            call.responder
                .offer(
                    WhepPlayResponse {
                        session_id: "session".into(),
                        sdp: "sdp".into(),
                        etag: "etag".into(),
                        has_simulcast: true,
                    },
                    3,
                    || true,
                    std::future::pending()
                )
                .await
        );
    };
    let (response, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(app.oneshot(req), handler)
    })
    .await
    .unwrap();
    let response = response.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/webrtc/v1/resource/session"
    );
    assert!(response.headers().contains_key(header::LINK));
    let plays = policy.plays.lock().unwrap();
    assert_eq!(plays[0].0, AuthProtocol::HttpFlv);
    assert_eq!(plays[1].0, AuthProtocol::Whep);
    assert_eq!(plays[0].1, plays[1].1);
    task.abort();
}

#[tokio::test]
async fn authorized_bodies_are_bounded_and_layer_reset_has_its_own_verb() {
    let (bus, mut layers) = channel();
    let app = router(
        server_utils::auth::AdmissionService::local_development(),
        bus,
        &StreamCenter::new(),
    );
    let layer = "/webrtc/v1/resource/session/layer";
    let json = |body| {
        Request::builder()
            .method(Method::PATCH)
            .uri(layer)
            .header(header::CONTENT_TYPE, "application/json")
            .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()))
            .body(Body::from(body))
            .unwrap()
    };
    for bad in [
        "{}",
        r#"{"rid":"h"}"#,
        r#"{"layer":""}"#,
        r#"{"layer":"h","other":"x"}"#,
        r#"{"layer":"h","layer":"l"}"#,
        r#"{"layer":" l "}"#,
    ] {
        assert_eq!(
            app.clone().oneshot(json(bad)).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }
    for (req, expected, action) in [
        (
            json(r#"{"layer":"auto"}"#),
            LayerSelection::Fixed(LayerId::new("auto".into()).unwrap()),
            ResourceAction::SelectLayer,
        ),
        (
            request(Method::DELETE, layer, Body::empty()),
            LayerSelection::Auto,
            ResourceAction::ResetLayer,
        ),
    ] {
        let handler = async {
            let Command::SelectLayer(call) = layers.recv().await.unwrap() else {
                panic!()
            };
            assert_eq!(call.request.layer, expected);
            assert_eq!(call.request.authorization.payload().action, action);
            call.responder
                .send(Err(WebRtcSignalingError::BadRequest(
                    "private-service-diagnostic".into(),
                )))
                .unwrap();
        };
        let (response, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(app.clone().oneshot(req), handler)
        })
        .await
        .unwrap();
        let response = response.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .is_empty()
        );
    }
    let mut oversized = request(
        Method::POST,
        "/webrtc/v1/whip/live/x",
        Body::from(vec![0; 1024 * 1024 + 1]),
    );
    oversized
        .headers_mut()
        .insert(header::CONTENT_TYPE, "application/sdp".parse().unwrap());
    assert_eq!(
        app.oneshot(oversized).await.unwrap().status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[tokio::test]
async fn flv_rejects_incompatible_output_before_response_headers() {
    let mut center = StreamCenter::new();
    let app = router(
        server_utils::auth::AdmissionService::local_development(),
        channel().0,
        &center,
    );
    let handle = center.handle();
    let task = tokio::spawn(async move { center.run().await.unwrap() });
    let id = StreamIdentifier::new("live".into(), "quiet".into()).unwrap();
    let mut publish = PublishRequest::new(PublishProtocol::WebRTC, id.clone());
    publish.track_ids.announced_audio_codec = Some(AudioCodecCommon::OPUS);
    publish.track_ids.announced_video_codec = Some(VideoCodecCommon::VP8);
    publish.track_ids.complete = true;
    let _publication = handle.publish(publish).await.unwrap();
    for (mode, expected) in [
        ("standard", StatusCode::NOT_ACCEPTABLE),
        ("enhanced", StatusCode::OK),
        ("enhanced-modex", StatusCode::OK),
    ] {
        let uri = format!("/live_stream/v1/live/quiet.flv?flv={mode}");
        let response = app
            .clone()
            .oneshot(request(Method::GET, &uri, Body::empty()))
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        drop(response);
        assert!(handle.describe(&id).await.unwrap().subscribers.is_empty());
    }
    task.abort();
}

impl AccessPolicy for Policy {
    fn evaluate(&self, req: PolicyInput<'_>) -> Result<Decision, AuthError> {
        match req.action {
            Action::Play(play) => self
                .plays
                .lock()
                .unwrap()
                .push((req.meta.protocol, play.clone())),
            Action::Resource(resource) => self.controls.lock().unwrap().push(resource.action),
            _ => {}
        }
        Ok(Decision::Allow(Approval {
            attributes: PublicAttributes::new("retained".into()).unwrap(),
            ..Default::default()
        }))
    }
}

#[tokio::test]
async fn management_errors_and_stream_preflight_share_cors_and_head_has_no_side_effects() {
    let policy = Arc::new(Policy::default());
    let app = router(
        AdmissionService::new(policy.clone(), policy),
        channel().0,
        &StreamCenter::new(),
    );
    for (method, path, status) in [
        (
            Method::GET,
            "/rest/v1/server-info",
            StatusCode::UNAUTHORIZED,
        ),
        (
            Method::OPTIONS,
            "/rest/v1/events/stream",
            StatusCode::NO_CONTENT,
        ),
        (
            Method::HEAD,
            "/rest/v1/events/stream",
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        (
            Method::HEAD,
            "/debug/pprof/profile",
            StatusCode::METHOD_NOT_ALLOWED,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(request(method, path, Body::empty()))
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS]
                .to_str()
                .unwrap()
                .contains("Last-Event-ID")
        );
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS],
            "WWW-Authenticate"
        );
    }
}

#[tokio::test]
async fn public_discovery_exposes_only_the_active_moq_endpoint() {
    let auth = AdmissionService::public_playback(vec![PlayIntent {
        stream: StreamIdentifier::new("live".into(), "x".into()).unwrap(),
        options: Default::default(),
    }])
    .unwrap();
    let mut info = ServerProtocolsInfo::from_http_port(8080);
    info.moq = crate::config::MoqEndpointInfo {
        enabled: true,
        port: 4443,
        webtransport_path: "/moq".into(),
        cert_sha256_hashes: vec!["old".into()],
    };
    let (tx, protocols_info) = watch::channel(info);
    let app = HttpServer::build_router(HttpServerContext {
        protocols_info,
        moq_cert_hashes_getter: Some(Arc::new(|| vec!["ab".repeat(32)])),
        stream_center: StreamCenter::new().handle(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth,
        client_ice_servers: Vec::new(),
        cmaf_packager: Default::default(),
        httpfmp4_config: Default::default(),
    });
    let fetch = |path| {
        app.clone()
            .oneshot(request(Method::GET, path, Body::empty()))
    };
    for path in [
        "/rest/v1/server-info",
        "/rest/v1/overview",
        "/rest/v1/streams",
    ] {
        assert_eq!(fetch(path).await.unwrap().status(), StatusCode::FORBIDDEN);
    }
    for enabled in [true, false] {
        tx.send_modify(|info| info.moq.enabled = enabled);
        let res = fetch("/rest/v1/moq-endpoint").await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(res.into_body(), 1024).await.unwrap()).unwrap();
        let expected = if enabled {
            serde_json::json!({"enabled": true, "port": 4443, "webtransport_path": "/moq", "cert_sha256_hashes": ["ab".repeat(32)]})
        } else {
            serde_json::json!({"enabled": false, "port": 0, "webtransport_path": "", "cert_sha256_hashes": []})
        };
        assert_eq!(json, expected);
    }
}

fn build_cmaf_vp8_aac_wire() -> Vec<u8> {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine};
    use stream_center::gop::MediaFrame;

    let vcfg = VideoConfig::from(Vp8VideoConfig {
        width: Some(320),
        height: Some(180),
        ..Vp8VideoConfig::default()
    });
    let acfg = AudioConfig::from(AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap());
    let afmt = acfg.audio_format().unwrap();
    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig::default()).unwrap();
    let mut out = Vec::new();
    let frames = [
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        },
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(acfg),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[
                    0x30, 0x01, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xB4, 0x00,
                ]),
            },
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from_static(&[0x21, 0x00, 0x49, 0x90]),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_nano(33_333_333),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[0x31, 0x02, 0x00, 0x01, 0x02]),
            },
        },
    ];
    for frame in &frames {
        if let Some(chunk) = mux.push_frame(frame).unwrap() {
            out.extend_from_slice(&chunk);
        }
    }
    if let Some(tail) = mux.flush().unwrap() {
        out.extend_from_slice(&tail);
    }
    let mut check_demux = mp4_adapter::live::Fmp4StreamDemuxEngine::new(
        mp4_adapter::live::Fmp4StreamDemuxConfig::default(),
    );
    let mut check_frames = Vec::new();
    check_demux.push_bytes(&out, &mut check_frames).unwrap();
    check_demux.finish_eof().unwrap();
    out
}

#[tokio::test]
async fn httpfmp4_and_cmaf_ingest_auth_methods_and_conflict() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });

    // 1. Public playback allows /fmp4/v1/... and denies /cmaf/v1/... before body read.
    let public_auth = AdmissionService::public_playback(vec![PlayIntent {
        stream: StreamIdentifier::new("live".into(), "pubok".into()).unwrap(),
        options: Default::default(),
    }])
    .unwrap();
    let app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        stream_center: handle.clone(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth: public_auth,
        client_ice_servers: Vec::new(),
        cmaf_packager: Default::default(),
        httpfmp4_config: Default::default(),
    });
    let denied_push = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/cmaf/v1/live/pubok",
            Body::from("not-even-read"),
        ))
        .await
        .unwrap();
    assert_eq!(denied_push.status(), StatusCode::FORBIDDEN);

    let missing_pull = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/fmp4/v1/live/pubok.mp4",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(missing_pull.status(), StatusCode::NOT_FOUND);

    // 2. Local development auth checks HEAD rejection (405), malformed init (400), and DuplicateStream (409).
    let dev_app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        stream_center: handle.clone(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth: AdmissionService::local_development(),
        client_ice_servers: Vec::new(),
        cmaf_packager: Default::default(),
        httpfmp4_config: Default::default(),
    });
    assert_eq!(
        dev_app
            .clone()
            .oneshot(request(
                Method::HEAD,
                "/fmp4/v1/live/test.mp4",
                Body::empty()
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        dev_app
            .clone()
            .oneshot(request(Method::HEAD, "/cmaf/v1/live/test", Body::empty()))
            .await
            .unwrap()
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        dev_app
            .clone()
            .oneshot(request(
                Method::POST,
                "/cmaf/v1/live/bad",
                Body::from(&b"\x00\x00\x00\x08moof"[..]),
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    let id = StreamIdentifier::new("live".into(), "busy".into()).unwrap();
    let _active_pub = handle
        .publish(PublishRequest::new(PublishProtocol::RTMP, id))
        .await
        .unwrap();
    let wire = build_cmaf_vp8_aac_wire();
    let conflict = dev_app
        .oneshot(request(
            Method::POST,
            "/cmaf/v1/live/busy",
            Body::from(wire),
        ))
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    center_task.abort();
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
        stream_center: handle.clone(),
        signaling: None,
        observability: hub.clone(),
        auth: AdmissionService::local_development(),
        client_ice_servers: Vec::new(),
        cmaf_packager: Default::default(),
        httpfmp4_config: Default::default(),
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
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if handle.describe(&stream_id).await.is_ok() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for CMAF stream"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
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

    // Close CMAF ingest cleanly so pull stream also reaches EOF cleanly.
    drop(tx);
    let ingest_res = ingest_task.await.unwrap().unwrap();
    assert_eq!(ingest_res.status(), StatusCode::OK);

    let pulled_bytes = to_bytes(pull_resp.into_body(), 1024 * 1024).await.unwrap();
    let mut demux = mp4_adapter::live::Fmp4StreamDemuxEngine::new(
        mp4_adapter::live::Fmp4StreamDemuxConfig::default(),
    );
    let mut frames = Vec::new();
    demux.push_bytes(&pulled_bytes, &mut frames).unwrap();
    demux.finish_eof().unwrap();
    assert!(
        frames
            .iter()
            .any(|f| matches!(f, stream_center::gop::MediaFrame::Video { .. }))
    );
    assert!(
        frames
            .iter()
            .any(|f| matches!(f, stream_center::gop::MediaFrame::Audio { .. }))
    );

    let active_sessions = hub.list_nodes(None, false);
    assert!(
        !active_sessions
            .iter()
            .any(|s| s.meta.kind == "cmaf_ingest_session" || s.meta.kind == "httpfmp4_session"),
        "expected closed sessions only after roundtrip completion"
    );
    let all_sessions = hub.list_nodes(None, true);
    assert!(
        all_sessions
            .iter()
            .any(|s| s.meta.kind == "cmaf_ingest_session"),
        "expected cmaf_ingest_session archive"
    );
    assert!(
        all_sessions
            .iter()
            .any(|s| s.meta.kind == "httpfmp4_session"),
        "expected httpfmp4_session archive"
    );
    center_task.abort();
}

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
    for bad in [
        "/hls/v1/live/pubhls/index.m3u8?_HLS_part=1",
        "/hls/v1/live/pubhls/init.mp4?_HLS_msn=0",
        "/hls/v1/live/pubhls/layers/h/master.m3u8",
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
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use mp4_adapter::cmaf::CmafSegmenterConfig;
    use stream_center::gop::MediaFrame;

    use crate::sessions::cmaf_packager::{CmafPackagerConfig, CmafPackagerManager};

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let hub = ObservabilityHub::with_defaults();

    let packager = CmafPackagerManager::new(CmafPackagerConfig {
        segmenter: CmafSegmenterConfig {
            min_segment_duration_ns: 400_000_000,
            target_segment_duration_ns: 1_000_000_000,
            part_target_duration_ns: 150_000_000,
            ..Default::default()
        },
        ..Default::default()
    });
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
    assert_eq!(master.variants.len(), 1);
    assert_eq!(master.variants[0].uri, "index.m3u8");
    assert_eq!(master.variants[0].codecs.as_deref(), Some("vp08,mp4a.40.2"));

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
    assert!(
        live_media
            .server_control
            .is_some_and(|s| s.can_block_reload)
    );
    assert!(!live_media.end_list);
    assert!(!live_media.preload_hints.is_empty());

    // Start blocking playlist reload for msn=1, part=0 AND blocking preload part_1_0.m4s BEFORE segment 1 closes.
    let reload_task = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(request(
                Method::GET,
                "/hls/v1/live/hls_rt/index.m3u8?_HLS_msn=1&_HLS_part=0",
                Body::empty(),
            ))
            .await
            .unwrap()
        }
    });
    let preload_task = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(request(
                Method::GET,
                "/hls/v1/live/hls_rt/part_1_0.m4s",
                Body::empty(),
            ))
            .await
            .unwrap()
        }
    });

    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    // Keyframe at 500ms cuts segment 0; frames at 700ms emit part_1_0.m4s.
    send_pair(&mut pub_handle, 500_000_000, true).await;
    send_pair(&mut pub_handle, 700_000_000, false).await;

    let reload_resp = tokio::time::timeout(std::time::Duration::from_secs(3), reload_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reload_resp.status(), StatusCode::OK);
    let part_resp = tokio::time::timeout(std::time::Duration::from_secs(3), preload_task)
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
                    "/hls/v1/live/hls_rt/index.m3u8",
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
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        parsed.expect("expected ENDLIST after publisher close")
    };
    assert!(vod_like.end_list);
    assert!(vod_like.segments.len() >= 2);

    let init_bytes = to_bytes(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/hls/v1/live/hls_rt/init.mp4",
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
                "/hls/v1/live/hls_rt/seg_0.m4s",
                Body::empty(),
            ))
            .await
            .unwrap()
            .into_body(),
        1024 * 1024,
    )
    .await
    .unwrap();
    let mut demux = mp4_adapter::live::Fmp4StreamDemuxEngine::new(
        mp4_adapter::live::Fmp4StreamDemuxConfig::default(),
    );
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
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use stream_center::{events::StreamTrackIds, gop::MediaFrame};

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let packager = crate::sessions::cmaf_packager::CmafPackagerManager::default();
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
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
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
    assert_eq!(uris, vec!["layers/h/index.m3u8", "layers/l/index.m3u8"]);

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
    for bad in [
        "/dash/v1/live/pubdash/layers/h/manifest.mpd",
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
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use dash_formats::types::MpdType;
    use mp4_adapter::cmaf::CmafSegmenterConfig;
    use stream_center::gop::MediaFrame;

    use crate::sessions::cmaf_packager::{CmafPackagerConfig, CmafPackagerManager};

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let hub = ObservabilityHub::with_defaults();

    let packager = CmafPackagerManager::new(CmafPackagerConfig {
        segmenter: CmafSegmenterConfig {
            min_segment_duration_ns: 400_000_000,
            target_segment_duration_ns: 1_000_000_000,
            part_target_duration_ns: 150_000_000,
            ..Default::default()
        },
        ..Default::default()
    });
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
    let tpl = mpd.periods[0].adaptation_sets[0].representations[0]
        .segment_template
        .as_ref()
        .unwrap();
    assert_eq!(tpl.availability_time_complete, Some(false));
    assert_eq!(tpl.start_number, 0);
    assert_eq!(tpl.timeline.len(), 1);

    // Concurrent HLS fetch shares the exact same CmafPackagerManager session node.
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

    // Start LL-DASH chunked transfer request on active seg_0.m4s BEFORE segment 0 closes.
    let cte_task = tokio::spawn({
        let app = app.clone();
        async move {
            let resp = app
                .oneshot(request(
                    Method::GET,
                    "/dash/v1/live/dash_rt/seg_0.m4s",
                    Body::empty(),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            to_bytes(resp.into_body(), 1024 * 1024).await.unwrap()
        }
    });

    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    // Keyframe at 500ms closes segment 0 (completing the CTE stream), and 700ms starts segment 1.
    send_pair(&mut pub_handle, 500_000_000, true).await;
    send_pair(&mut pub_handle, 700_000_000, false).await;

    let cte_seg0 = tokio::time::timeout(std::time::Duration::from_secs(3), cte_task)
        .await
        .unwrap()
        .unwrap();
    assert!(!cte_seg0.is_empty());

    let init_bytes = to_bytes(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/dash/v1/live/dash_rt/init.mp4",
                Body::empty(),
            ))
            .await
            .unwrap()
            .into_body(),
        1024 * 1024,
    )
    .await
    .unwrap();
    let completed_seg0 = to_bytes(
        app.clone()
            .oneshot(request(
                Method::GET,
                "/dash/v1/live/dash_rt/seg_0.m4s",
                Body::empty(),
            ))
            .await
            .unwrap()
            .into_body(),
        1024 * 1024,
    )
    .await
    .unwrap();
    assert_eq!(cte_seg0, completed_seg0);

    let mut demux = mp4_adapter::live::Fmp4StreamDemuxEngine::new(
        mp4_adapter::live::Fmp4StreamDemuxConfig::default(),
    );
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
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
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
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use stream_center::{events::StreamTrackIds, gop::MediaFrame};

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let packager = crate::sessions::cmaf_packager::CmafPackagerManager::default();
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
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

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
    assert_eq!(reps[0].base_url.as_deref(), Some("layers/h/"));
    assert_eq!(reps[1].id, "l");
    assert_eq!(reps[1].base_url.as_deref(), Some("layers/l/"));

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
async fn hls_and_dash_enforce_head_405_query_scope_ended_empty_404_and_sublayer_auth() {
    use codec_common::{
        audio::AudioCodecCommon,
        video::{VideoCodecCommon, VideoConfig, Vp8VideoConfig},
    };
    use server_utils::auth::{
        AccessPolicy, Approval, AuthFuture, AuthRequest, Authenticator, Decision, Identity,
        PolicyInput,
    };
    use stream_center::{events::StreamTrackIds, gop::MediaFrame};

    #[derive(Debug)]
    struct DenyFixedLayers;
    impl Authenticator for DenyFixedLayers {
        fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(async { Ok(Identity::authenticated("iss", "viewer")) })
        }
    }
    impl AccessPolicy for DenyFixedLayers {
        fn evaluate(
            &self,
            input: PolicyInput<'_>,
        ) -> Result<Decision, server_utils::auth::AuthError> {
            match input.action {
                server_utils::auth::Action::Play(play) => match play.options.preferred_layer() {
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
    let packager = crate::sessions::cmaf_packager::CmafPackagerManager::default();
    let deny_layers_auth = AdmissionService::new(
        std::sync::Arc::new(DenyFixedLayers),
        std::sync::Arc::new(DenyFixedLayers),
    );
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

    // 1. HEAD is rejected with 405 Method Not Allowed on HLS and DASH routes.
    for path in ["/hls/v1/live/s/index.m3u8", "/dash/v1/live/s/manifest.mpd"] {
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
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    empty_pub.close().await.unwrap();
    let empty_resp = tokio::time::timeout(std::time::Duration::from_secs(1), fetch_task)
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

    sim_pub.close().await.unwrap();
    packager.shutdown_and_wait().await;
    center_task.abort();
}
