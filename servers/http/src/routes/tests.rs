use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{ConnectInfo, Request},
    http::{Method, StatusCode, header},
};
use tokio::sync::watch;
use tower::ServiceExt;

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
use webrtc_signaling::{
    WebRtcSignaling, WebRtcSignalingError, WhepPlayResponse,
    server::{Command, channel},
};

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
    assert_eq!(
        master.variants[0].codecs.as_deref(),
        Some("vp08.00.00.08,mp4a.40.2")
    );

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

#[tokio::test]
async fn cache_control_headers_and_shared_packager_subscription_privacy() {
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

    let policy = Arc::new(Policy::default());
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let packager = CmafPackagerManager::new(CmafPackagerConfig {
        segmenter: CmafSegmenterConfig {
            min_segment_duration_ns: 300_000_000,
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
    }

    // Verify shared CmafPackagerManager subscription does NOT leak first viewer's peer_addr or attributes.
    let desc = handle.describe(&sid).await.unwrap();
    let sub = desc.subscribers.values().next().unwrap();
    assert_eq!(sub.endpoint.peer_addr, None);
    assert_eq!(sub.attributes, PublicAttributes::default());

    for _ in 0..30 {
        let r = app
            .clone()
            .oneshot(authed_get("/hls/v1/live/priv_cc/seg_0.m4s"))
            .await
            .unwrap();
        if r.status() == StatusCode::OK {
            assert_eq!(r.headers()[header::CACHE_CONTROL], "private, no-store");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    for uri in [
        "/hls/v1/live/priv_cc/init.mp4",
        "/hls/v1/live/priv_cc/part_0_0.m4s",
        "/dash/v1/live/priv_cc/init.mp4",
        "/dash/v1/live/priv_cc/seg_0.m4s",
        "/fmp4/v1/live/priv_cc.mp4",
        "/live_stream/v1/live/priv_cc.flv",
    ] {
        let resp = app.clone().oneshot(authed_get(uri)).await.unwrap();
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
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use mp4_adapter::cmaf::CmafSegmenterConfig;
    use stream_center::{events::StreamTrackIds, gop::MediaFrame};

    use crate::sessions::cmaf_packager::{CmafPackagerConfig, CmafPackagerManager};

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });

    // 1. max_packagers = 1 rejects 2nd live stream with 503, then evicts eos_grace entry for new stream.
    let packager = CmafPackagerManager::new(CmafPackagerConfig {
        max_packagers: 1,
        eos_grace: std::time::Duration::from_secs(10),
        segmenter: CmafSegmenterConfig {
            min_segment_duration_ns: 200_000_000,
            target_segment_duration_ns: 500_000_000,
            part_target_duration_ns: 100_000_000,
            ..Default::default()
        },
        ..Default::default()
    });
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
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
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

    // Incompatible track selection (`?tracks=audio` on video-only stream) preserves 406 domain error.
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
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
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

    // 2. Idle timeout wakes blocked `init.mp4` waiter immediately instead of hanging until `init_timeout`,
    //    and dropping embedded `Router` + `CmafPackagerManager` aborts background subscriptions cleanly.
    let idle_sid = StreamIdentifier::new("live".into(), "quiet_idle".into()).unwrap();
    let mut idle_req = PublishRequest::new(PublishProtocol::WebRTC, idle_sid.clone());
    idle_req.track_ids = StreamTrackIds {
        announced_video_codec: Some(VideoCodecCommon::VP8),
        complete: true,
        ..Default::default()
    };
    let mut idle_pub = handle.publish(idle_req).await.unwrap();
    idle_pub.ignore_control();

    let fast_idle_packager = CmafPackagerManager::new(CmafPackagerConfig {
        idle_timeout: std::time::Duration::from_millis(80),
        init_timeout: std::time::Duration::from_secs(5),
        ..Default::default()
    });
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
            "/hls/v1/live/quiet_idle/init.mp4",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(idle_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "idle timeout must wake waiters immediately rather than waiting full 5s init_timeout"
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
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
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
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use stream_center::{events::StreamTrackIds, gop::MediaFrame};

    use crate::sessions::cmaf_packager::{CmafPackagerConfig, CmafPackagerManager};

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
    let packager = CmafPackagerManager::new(CmafPackagerConfig {
        init_timeout: std::time::Duration::from_millis(120),
        eos_grace: std::time::Duration::from_secs(5),
        ..Default::default()
    });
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
    //    - `?tracks=audio` works even if all fixed layers were denied!
    //    - `?tracks=video` and `?layer=h%2F1` preserve query suffixes and percent-encode layer paths!
    //    - After publisher closes, `master.m3u8` and `manifest.mpd` still work during `eos_grace`!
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
    assert!(audio_master_str.contains("index.m3u8?tracks=audio"));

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
    assert!(audio_index_str.contains("init.mp4?tracks=audio"));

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

    // Simulcast `?tracks=video` percent-encodes rid `"h/1"` -> `"layers/h%2F1/index.m3u8?tracks=video"`.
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
    assert!(video_master_str.contains("layers/h%2F1/index.m3u8?tracks=video"));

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
    assert!(qlayer_str.contains("init.mp4?layer=h%2F1"));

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
    assert!(sim_mpd_xml.contains("<BaseURL>layers/h%2F1/</BaseURL>"));

    // Close publisher -> during `eos_grace`, both `master.m3u8` and `manifest.mpd` remain 200 OK!
    pub_handle.close().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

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

#[tokio::test]
async fn ll_hls_rfc_blocking_rules_dash_mpd_compliance_and_cte_eviction_error() {
    use chrono::DateTime;
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use dash_formats::types::{ContentType, MpdType};
    use futures::StreamExt;
    use mp4_adapter::cmaf::CmafSegmenterConfig;
    use server_utils::auth::{RequestMeta, authorize};
    use stream_center::{events::StreamTrackIds, gop::MediaFrame, stream_source::PlayProtocol};
    use stream_types::PlaybackOptions;

    use crate::sessions::cmaf_packager::{
        CmafPackagerConfig, CmafPackagerManager, manager::DashSegmentStream,
    };

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });

    let packager = CmafPackagerManager::new(CmafPackagerConfig {
        window_segments: 2,
        segmenter: CmafSegmenterConfig {
            min_segment_duration_ns: 300_000_000,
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

    let send_av = |pub_handle: &mut stream_center::events::Publication, ts_ns: u64, key: bool| {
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
        let _ = (vf, af, pub_handle);
    };
    let _ = send_av;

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
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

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
    assert!(t0.elapsed() < std::time::Duration::from_secs(1));

    let t1 = tokio::time::Instant::now();
    let future_part = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/ll_spec/part_50_0.m4s",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(future_part.status(), StatusCode::NOT_FOUND);
    assert!(t1.elapsed() < std::time::Duration::from_secs(1));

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
    let sc = live_media.server_control.expect("expected server control");
    assert!(sc.part_hold_back.is_some());
    assert!(sc.hold_back.is_some());

    // 2. Early keyframe rollover while blocking on `_HLS_msn=0&_HLS_part=20` must wait until `(1, 0)` exists!
    let rollover_wait = tokio::spawn({
        let app = app.clone();
        async move {
            let resp = app
                .oneshot(request(
                    Method::GET,
                    "/hls/v1/live/ll_spec/index.m3u8?_HLS_msn=0&_HLS_part=20",
                    Body::empty(),
                ))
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
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    // Keyframe at 1300ms closes segment 0 (current_msn -> 1), BEFORE part_1_0 is emitted.
    push_av(&mut pub_handle, 1_300_000_000, true).await;
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(
        !rollover_wait.is_finished(),
        "blocking reload must wait for part_1_0 after early segment 0 rollover"
    );
    // Frames at 1500ms + 1600ms flush `part_1_0.m4s`, satisfying the rollover reload!
    push_av(&mut pub_handle, 1_500_000_000, false).await;
    push_av(&mut pub_handle, 1_600_000_000, false).await;
    let rolled_m3u8 = tokio::time::timeout(std::time::Duration::from_secs(2), rollover_wait)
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
        .get_or_start(
            PlayProtocol::DASH,
            &sid,
            &PlaybackOptions::default(),
            auth_req.meta(),
            auth_req.grant(),
            &handle,
            &ObservabilityHub::noop(),
        )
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
    for seg_idx in 0..5 {
        push_av(&mut pub_handle, ts, false).await;
        ts += 216_666_667;
        push_av(&mut pub_handle, ts, true).await;
        ts += 216_666_666;
        let _ = seg_idx;
    }
    push_av(&mut pub_handle, ts, false).await;
    push_av(&mut pub_handle, ts + 100_000_000, false).await;
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;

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
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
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

#[tokio::test]
async fn cmaf_ingest_rejects_reinit_moov_and_observability_respects_noop_and_domains() {
    use observability::EventQuery;

    use crate::sessions::cmaf_packager::CmafPackagerManager;

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let center_task = tokio::spawn(async move { center.run().await.unwrap() });
    let hub = ObservabilityHub::with_defaults();
    let packager = CmafPackagerManager::default();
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

    // 1. Concatenating two full fMP4 streams (second `moov` mid-stream) must fail with 400 Bad Request!
    let wire = build_cmaf_vp8_aac_wire();
    let mut double_moov = wire.clone();
    double_moov.extend_from_slice(&wire);
    let reinit_resp = app
        .clone()
        .oneshot(request(
            Method::POST,
            "/cmaf/v1/live/reinit_moov",
            Body::from(double_moov),
        ))
        .await
        .unwrap();
    assert_eq!(reinit_resp.status(), StatusCode::BAD_REQUEST);

    // 2. Failed HTTP-fMP4 404 handshake closes its observability node with an explicit reason (never "dropped").
    let miss_fmp4 = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/fmp4/v1/live/does_not_exist.mp4",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(miss_fmp4.status(), StatusCode::NOT_FOUND);

    // 3. CMAF packager connected and disconnected events share the `"cmaf_packager"` domain.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let body = Body::from_stream(futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    let ingest_task = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(request(Method::POST, "/cmaf/v1/live/obs_dom", body))
                .await
                .unwrap()
        }
    });
    tx.send(Ok(Bytes::from(wire))).await.unwrap();
    let sid = StreamIdentifier::new("live".into(), "obs_dom".into()).unwrap();
    for _ in 0..50 {
        if handle.describe(&sid).await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let hls_ok = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/obs_dom/init.mp4",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(hls_ok.status(), StatusCode::OK);
    drop(tx);
    assert_eq!(ingest_task.await.unwrap().status(), StatusCode::OK);
    packager.shutdown_and_wait().await;

    let events = hub.read_events(&EventQuery::default()).events;
    let connected = events
        .iter()
        .find(|e| e.kind == "cmaf_packager.connected")
        .expect("expected cmaf_packager.connected event");
    let disconnected = events
        .iter()
        .find(|e| e.kind == "cmaf_packager.disconnected")
        .expect("expected cmaf_packager.disconnected event");
    assert_eq!(connected.domain, "cmaf_packager");
    assert_eq!(disconnected.domain, "cmaf_packager");

    let closed_nodes = hub.list_nodes(Some("httpfmp4_session"), true);
    assert!(
        closed_nodes
            .iter()
            .all(|n| !format!("{:?}", n.lifecycle).contains("dropped")),
        "failed HTTP-fMP4 handshakes must not archive `dropped` close_reason: {closed_nodes:?}"
    );

    center_task.abort();
}

#[tokio::test]
async fn grant_expiry_during_lookahead_aborts_fmp4_and_flv_and_ended_non_part_hls_omits_server_control()
 {
    use mp4_adapter::cmaf::{CmafInitSegment, CmafSegment};

    use crate::sessions::{
        cmaf_packager::window::CmafWindow,
        httpflv::session::{HttpFlvSession, HttpFlvSessionConfig},
        httpfmp4::session::{HttpFmp4Session, HttpFmp4SessionConfig},
    };

    // 1. Ended non-part `CmafWindow` omits `#EXT-X-SERVER-CONTROL`, while live pre-part window includes `PART-HOLD-BACK`.
    let mut win = CmafWindow::new(4);
    win.set_init(CmafInitSegment {
        bytes: Bytes::from_static(b"init"),
        video_codec_rfc6381: Some("vp08".into()),
        audio_codec_rfc6381: None,
        video_dimensions: Some((320, 180)),
        has_video: true,
        has_audio: false,
    });
    let live_pre_part = win.render_hls_media_playlist(250_000_000, 2_000_000_000, "");
    assert!(live_pre_part.part_inf.is_some());
    assert!(
        live_pre_part
            .server_control
            .is_some_and(|sc| sc.part_hold_back.is_some() && sc.hold_back.is_some()),
        "live playlist with #EXT-X-PART-INF must emit PART-HOLD-BACK and HOLD-BACK"
    );
    win.push_segment(CmafSegment {
        msn: 0,
        start_ns: 0,
        duration_ns: 2_000_000_000,
        independent: true,
        parts: Vec::new(),
        bytes: Bytes::from_static(b"seg0"),
    });
    win.mark_ended();
    let ended_no_parts = win.render_hls_media_playlist(250_000_000, 2_000_000_000, "");
    assert!(ended_no_parts.part_inf.is_none());
    assert!(ended_no_parts.server_control.is_none());
    assert!(ended_no_parts.end_list);

    // 2. Expiring grant mid-lookahead aborts `HttpFmp4Session` and `HttpFlvSession` (Standard) with `Forbidden`.
    #[derive(Debug)]
    struct ShortGrant;
    impl Authenticator for ShortGrant {
        fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(async {
                Ok(Identity {
                    subject: server_utils::auth::Subject::Authenticated {
                        issuer: "test".into(),
                        id: "u".into(),
                    },
                    expires_at: Some(
                        tokio::time::Instant::now() + std::time::Duration::from_millis(35),
                    ),
                })
            })
        }
    }
    impl AccessPolicy for ShortGrant {
        fn evaluate(&self, _: PolicyInput<'_>) -> Result<Decision, AuthError> {
            Ok(Decision::Allow(Approval::default()))
        }
    }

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

    let short_auth = AdmissionService::new(Arc::new(ShortGrant), Arc::new(ShortGrant));

    let fmp4_req = server_utils::auth::authorize(
        &short_auth,
        server_utils::auth::RequestMeta::new(AuthProtocol::HttpFmp4, None, None),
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
    assert!(matches!(
        fmp4_res,
        Err(crate::sessions::httpfmp4::errors::HttpFmp4SessionError::Forbidden)
    ));

    let flv_req = server_utils::auth::authorize(
        &short_auth,
        server_utils::auth::RequestMeta::new(AuthProtocol::HttpFlv, None, None),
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
    assert!(matches!(
        flv_res,
        Err(crate::sessions::httpflv::errors::HttpFlvSessionError::Forbidden)
    ));

    quiet_pub.close().await.unwrap();
    center_task.abort();
}
