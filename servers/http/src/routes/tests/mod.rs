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

use codec_common::{FrameType, audio::AudioCodecCommon, video::VideoCodecCommon};
use observability::ObservabilityHub;
use server_utils::auth::{
    AccessPolicy, Action, AdmissionService, Approval, AuthCredential, AuthError, AuthFuture,
    AuthProtocol, AuthRequest, Authenticator, Decision, Identity, PlayIntent, PolicyInput,
    ResourceAction,
};
use stream_center::{
    events::PublishRequest,
    gop::MediaFrame,
    stream_center::{StreamCenter, StreamCenterHandle},
    stream_source::PublishProtocol,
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
    sessions::cmaf_packager::CmafPackagerManager,
    vp8_sample,
};

const PACKAGER_KIND: &str = "cmaf_packager_session";

mod cmaf_ingest;
mod dash;
mod delivery;
mod hls;
mod httpfmp4;
mod packager;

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

fn spawn_center() -> (StreamCenterHandle, tokio::task::JoinHandle<()>) {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let task = tokio::spawn(async move { center.run().await.unwrap() });
    (handle, task)
}

fn cmaf_app(handle: &StreamCenterHandle, packager: &CmafPackagerManager) -> Router {
    cmaf_router(
        handle,
        packager.clone(),
        AdmissionService::local_development(),
        ObservabilityHub::noop(),
    )
}

fn cmaf_router(
    handle: &StreamCenterHandle,
    cmaf_packager: CmafPackagerManager,
    auth: AdmissionService,
    observability: ObservabilityHub,
) -> Router {
    playback_router(
        handle,
        cmaf_packager,
        auth,
        observability,
        Default::default(),
    )
}

fn playback_router(
    handle: &StreamCenterHandle,
    cmaf_packager: CmafPackagerManager,
    auth: AdmissionService,
    observability: ObservabilityHub,
    playback: server_utils::playback::Playback,
) -> Router {
    HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        relays: None,
        node: None,
        playback,
        stream_center: handle.clone(),
        signaling: None,
        observability,
        auth,
        client_ice_servers: Vec::new(),
        cmaf_packager,
        vod_archive: None,
        httpfmp4_config: Default::default(),
        httpflv_chunk_size: crate::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
    })
}

pub(super) fn router(
    auth: AdmissionService,
    bus: WebRtcSignaling,
    center: &StreamCenter,
) -> Router {
    HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        relays: None,
        node: None,
        playback: Default::default(),
        stream_center: center.handle(),
        signaling: Some(bus),
        observability: ObservabilityHub::noop(),
        auth,
        client_ice_servers: Vec::new(),
        cmaf_packager: Default::default(),
        vod_archive: None,
        httpfmp4_config: Default::default(),
        httpflv_chunk_size: crate::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
    })
}

pub(super) fn request(method: Method, uri: &str, body: Body) -> Request {
    Request::builder()
        .method(method)
        .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()))
        .uri(uri)
        .body(body)
        .unwrap()
}

#[derive(Debug, Default)]
pub(super) struct Policy {
    pub(super) plays: Mutex<Vec<(AuthProtocol, PlayIntent)>>,
    pub(super) controls: Mutex<Vec<ResourceAction>>,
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

pub(super) fn build_cmaf_vp8_aac_wire() -> Vec<u8> {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::{
        MediaFrameTimestamp,
        audio::{AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
        video::{VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine};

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
                frame: vp8_sample(true, (320, 180)),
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
                frame: vp8_sample(false, (320, 180)),
            },
        },
    ];
    for frame in &frames {
        if let Some(chunk) = mux.push_frame(frame).unwrap() {
            out.extend_from_slice(&chunk);
        }
    }
    if let Some(tail) = mux.finish_eof().unwrap() {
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

pub(super) type InspectedFragments = (Option<(u32, u32)>, Vec<(usize, bool)>);

/// Inspects an fMP4 / CMAF byte stream (`[ftyp][moov]` + `[styp]?[moof][mdat]...`), returning
/// `(video_sample_count, first_video_is_sync_keyframe)` for every `moof`/`mdat` fragment in order.
pub(super) fn inspect_fmp4_fragments(init_and_fragments: &[u8]) -> InspectedFragments {
    let mut demux = mp4_adapter::live::Fmp4StreamDemuxEngine::new(
        mp4_adapter::live::Fmp4StreamDemuxConfig::default(),
    );
    let mut all_frames = Vec::new();
    let mut moof_count = 0usize;
    let mut fragments = Vec::new();
    demux
        .push_bytes_traced(
            init_and_fragments,
            &mut all_frames,
            |box_type, _raw, emitted| {
                if box_type.as_bytes() == b"moof" {
                    moof_count += 1;
                } else if box_type.as_bytes() == b"mdat" {
                    let mut video_count = 0usize;
                    let mut first_video_sync = None;
                    for f in emitted {
                        if let MediaFrame::Video { frame_info, .. } = f {
                            video_count += 1;
                            if first_video_sync.is_none() {
                                first_video_sync =
                                    Some(frame_info.frame_type == FrameType::KeyFrame);
                            }
                        }
                    }
                    fragments.push((video_count, first_video_sync.unwrap_or(false)));
                }
            },
        )
        .unwrap();
    demux.finish_eof().unwrap();
    assert_eq!(
        moof_count,
        fragments.len(),
        "every moof must pair 1:1 with an mdat fragment"
    );
    let dims = demux
        .file_info()
        .and_then(|info| info.width.zip(info.height));
    (dims, fragments)
}

/// Extract `"instances/{id}/"` from an entry-point HLS media playlist's `#EXT-X-MAP:URI="..."`.
pub(super) fn extract_hls_instance_prefix(media: &hls_formats::playlist::MediaPlaylist) -> String {
    let map_uri = media
        .init_map
        .as_ref()
        .or_else(|| media.segments.first().and_then(|s| s.init_map.as_ref()))
        .map(|m| m.uri.as_str())
        .expect("expected #EXT-X-MAP in HLS media playlist");
    let path_only = map_uri.split('?').next().unwrap_or(map_uri);
    let prefix = path_only
        .strip_suffix("init.mp4")
        .expect("expected init.mp4 suffix in #EXT-X-MAP");
    assert!(
        prefix.starts_with("instances/") && prefix.ends_with('/'),
        "expected instances/{{id}}/ prefix on entry-point HLS media playlist, got `{map_uri}`"
    );
    prefix.to_owned()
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
    for values in [vec!["true"], vec!["1", "1"], vec!["1,1"]] {
        let mut req = request(Method::POST, "/webrtc/v1/whep/live/x", Body::empty());
        for value in values {
            req.headers_mut()
                .append("yams-follow-tracks", value.parse().unwrap());
        }
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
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
async fn unavailable_optional_ice_authorization_omits_secrets_and_keeps_the_offer() {
    #[derive(Debug)]
    struct DenyIce;
    impl AccessPolicy for DenyIce {
        fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
            if matches!(input.action, Action::DiscoverIce(_)) {
                Err(AuthError::unavailable())
            } else {
                Ok(Decision::Allow(Approval::default()))
            }
        }
    }
    let (bus, mut dispatcher) = channel();
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let app = HttpServer::build_router(HttpServerContext {
        protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
        moq_cert_hashes_getter: None,
        relays: None,
        node: None,
        playback: Default::default(),
        stream_center: StreamCenter::new().handle(),
        signaling: Some(bus),
        observability: ObservabilityHub::noop(),
        auth: AdmissionService::new(Arc::new(Policy::default()), Arc::new(DenyIce)),
        client_ice_servers: vec![ice_formats::IceServerConfig::turn(
            "turn:example.test",
            "PRIVATE_USER",
            "PRIVATE_PASS",
        )],
        cmaf_packager: Default::default(),
        vod_archive: None,
        httpfmp4_config: Default::default(),
        httpflv_chunk_size: crate::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
    });
    let mut req = request(
        Method::POST,
        "/webrtc/v1/whep/app/PRIVATE_STREAM",
        Body::empty(),
    );
    req.headers_mut()
        .insert(header::AUTHORIZATION, "Bearer approved".parse().unwrap());
    let (response, claimed) = tokio::join!(app.oneshot(req), async {
        let Command::Play(call) = dispatcher.recv().await.unwrap() else {
            panic!("expected WHEP")
        };
        call.responder
            .offer(
                WhepPlayResponse {
                    session_id: "session".into(),
                    sdp: "sdp".into(),
                    etag: "etag".into(),
                    has_simulcast: false,
                },
                3,
                || true,
                std::future::pending(),
            )
            .await
    });
    let response = response.unwrap();
    assert!(claimed);
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(!response.headers().contains_key(header::LINK));
    let text = logs.contents();
    assert_eq!(
        text.matches("operation=\"http.ice_disclosure\"").count(),
        1,
        "{text}"
    );
    assert!(
        text.contains("auth.unavailable") && text.contains("cause=provider"),
        "{text}"
    );
    assert!(!text.contains("PRIVATE"));
}

#[tokio::test(start_paused = true)]
async fn authorization_outage_is_reported_once_before_any_body_or_dispatch() {
    #[derive(Debug)]
    struct Slow;
    impl Authenticator for Slow {
        fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(std::future::pending())
        }
    }

    let (bus, mut dispatcher) = channel();
    let app = router(
        AdmissionService::new(Arc::new(Slow), Arc::new(Policy::default())),
        bus,
        &StreamCenter::new(),
    );
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let stream = futures::stream::poll_fn::<Result<Bytes, std::io::Error>, _>(|_| {
        panic!("read denied body")
    });
    let mut req = request(
        Method::POST,
        "/webrtc/v1/whip/live/PRIVATE_STREAM",
        Body::from_stream(stream),
    );
    req.headers_mut().insert(
        header::AUTHORIZATION,
        "Bearer PRIVATE_TOKEN".parse().unwrap(),
    );
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        to_bytes(response.into_body(), 1024)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(dispatcher.recv().await.is_none());
    let text = logs.contents();
    assert_eq!(
        text.matches("code=\"auth.unavailable\"").count(),
        1,
        "{text}"
    );
    for field in ["cause=timeout", "timeout_ms=3000", "admission.rs:"] {
        assert!(text.contains(field), "{text}");
    }
    assert!(!text.contains("PRIVATE"));
}

#[tokio::test(start_paused = true)]
async fn delete_keeps_known_replies_and_marks_only_unconfirmed_commits_unknown() {
    use tokio_util::sync::CancellationToken;
    for case in [
        "confirmed_shutdown",
        "closed_before",
        "closed_after",
        "deadline_before",
        "deadline_after",
    ] {
        let stop = CancellationToken::new();
        let (bus, mut dispatcher) = channel();
        let app = router(
            AdmissionService::local_development(),
            bus,
            &StreamCenter::new(),
        );
        let mut req = request(Method::DELETE, "/webrtc/v1/resource/session", Body::empty());
        req.extensions_mut().insert(stop.clone());
        let mut response = Box::pin(app.oneshot(req));
        let Command::Delete(call) = (tokio::select! {
            cmd = dispatcher.recv() => cmd.unwrap(),
            res = &mut response => panic!("early response {res:?}"),
        }) else {
            panic!("expected delete")
        };
        if !case.ends_with("before") {
            assert!(call.responder.begin_mutation());
        }
        if case == "confirmed_shutdown" {
            call.responder
                .send(Ok(webrtc_signaling::WebRtcDeleteSessionResponse {
                    deleted: true,
                }))
                .unwrap();
            stop.cancel();
            assert_eq!(response.await.unwrap().status(), StatusCode::OK);
            continue;
        }
        let mut responder = Some(call.responder);
        if case.starts_with("closed") {
            drop(responder.take());
        } else {
            tokio::time::advance(std::time::Duration::from_secs(11)).await;
        }
        let res = response.await.unwrap();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = to_bytes(res.into_body(), 1024).await.unwrap();
        if case.ends_with("before") {
            assert!(body.is_empty(), "{case}");
        } else {
            assert_eq!(&body[..], br#"{"code":"outcome_unknown"}"#, "{case}");
        }
        if let Some(responder) = responder {
            assert!(!responder.begin_mutation());
        }
    }
}

#[test]
fn signaling_response_failure_retains_only_header_identity_and_source() {
    use crate::routes::whip::build_sdp_created_response;
    for (id, etag, header) in [
        ("PRIVATE\n", "ok", "location"),
        ("session", "PRIVATE\n", "etag"),
    ] {
        let error = build_sdp_created_response(id, etag, Bytes::from_static(b"PRIVATE_SDP"), &[])
            .unwrap_err();
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(yams_diagnostics::find_source::<header::InvalidHeaderValue>(&error).is_some());
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "signaling.invalid_header");
        assert!(report.to_string().contains(&format!("field={header}")));
        assert!(!format!("{report} {error:?} {error}").contains("PRIVATE"));
    }
}

#[tokio::test(start_paused = true)]
async fn resource_shutdown_cannot_hide_a_committed_mutation_or_start_a_queued_one() {
    use tokio_util::sync::CancellationToken;

    for (method, suffix) in [
        (Method::DELETE, ""),
        (Method::PATCH, ""),
        (Method::PATCH, "/layer"),
        (Method::DELETE, "/layer"),
    ] {
        for committed in [false, true] {
            let stop = CancellationToken::new();
            let (bus, mut dispatcher) = channel();
            let app = router(
                AdmissionService::local_development(),
                bus,
                &StreamCenter::new(),
            );
            let path = format!("/webrtc/v1/resource/session{suffix}");
            let (content_type, body) = if suffix.is_empty() {
                ("application/sdp", "v=0\r\n")
            } else {
                ("application/json", r#"{"layer":"low"}"#)
            };
            let mut req = request(method.clone(), &path, Body::from(body));
            req.extensions_mut().insert(stop.clone());
            req.headers_mut()
                .insert(header::CONTENT_TYPE, content_type.parse().unwrap());
            let mut response = Box::pin(app.oneshot(req));
            let command = tokio::select! {
                command = dispatcher.recv() => command.unwrap(),
                res = &mut response => panic!("early response {res:?}"),
            };
            let begin = || match &command {
                Command::Patch(call) => call.responder.begin_mutation(),
                Command::Delete(call) => call.responder.begin_mutation(),
                Command::SelectLayer(call) => call.responder.begin_mutation(),
                _ => panic!("unexpected open"),
            };
            if committed {
                assert!(begin());
            }
            stop.cancel();
            let res = response.await.unwrap();
            assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = to_bytes(res.into_body(), 1024).await.unwrap();
            if committed {
                assert_eq!(
                    &body[..],
                    br#"{"code":"outcome_unknown"}"#,
                    "{method} {suffix}"
                );
            } else {
                assert!(body.is_empty());
            }
            assert!(!begin());
        }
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

#[tokio::test(start_paused = true)]
async fn interrupted_signaling_body_keeps_the_io_error_and_never_dispatches() {
    use futures::{FutureExt, stream};
    use std::io;
    use yams_diagnostics::{DiagnosticReport, find_source};
    let interrupted = || {
        Body::from_stream(stream::iter([
            Ok(Bytes::from_static(b"v=0\r\n")),
            Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "a=ice-pwd:private",
            )),
        ]))
    };
    let error = super::whip::bounded_body(interrupted(), 4096)
        .await
        .unwrap_err();
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        find_source::<io::Error>(&error).unwrap().kind(),
        io::ErrorKind::ConnectionReset
    );
    let report = DiagnosticReport::capture(&error).with_fallback(error.reason());
    assert!(report.to_string().contains("limit=4096"));
    assert!(!format!("{error:?} {report}").contains("private"));

    let (bus, mut commands) = channel();
    let app = router(
        AdmissionService::local_development(),
        bus,
        &StreamCenter::new(),
    );
    let pending = Body::from_stream(stream::pending::<io::Result<Bytes>>());
    for (body, status) in [
        (interrupted(), StatusCode::BAD_REQUEST),
        (pending, StatusCode::REQUEST_TIMEOUT),
    ] {
        let mut req = request(Method::POST, "/webrtc/v1/whip/live/x", body);
        req.headers_mut()
            .insert(header::CONTENT_TYPE, "application/sdp".parse().unwrap());
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), status);
        assert!(
            to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(commands.recv().now_or_never().is_none());
    }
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

#[tokio::test]
async fn studio_cors_covers_discovery_streaming_upload_and_webrtc_without_opening_sessions() {
    let origin = "https://yams.zhuwenq.cc";
    let auth = AdmissionService::local_development_with_origins(origin).unwrap();
    let (bus, mut signaling) = channel();
    let app = router(auth, bus, &StreamCenter::new());
    for (path, method, header_name) in [
        ("/rest/v1/hello", "GET", "Authorization"),
        ("/rest/v1/server-info", "GET", "Authorization"),
        ("/rest/v1/events/stream", "GET", "Last-Event-ID"),
        ("/metrics", "GET", "Authorization"),
        ("/live_stream/v1/live/a.flv", "GET", "Range"),
        ("/fmp4/v1/live/a.mp4", "GET", "Range"),
        ("/hls/v1/live/a/master.m3u8", "GET", "Range"),
        ("/dash/v1/live/a/manifest.mpd", "GET", "Range"),
        ("/cmaf/v1/live/a", "PUT", "Content-Type"),
        ("/webrtc/v1/whip/live/a", "POST", "Content-Type"),
        ("/webrtc/v1/whep/live/a", "POST", "Authorization"),
        ("/webrtc/v1/resource/a", "PATCH", "If-Match"),
        ("/webrtc/v1/resource/a/layer", "DELETE", "Authorization"),
    ] {
        let mut req = request(Method::OPTIONS, path, Body::empty());
        let headers = req.headers_mut();
        headers.insert(header::ORIGIN, origin.parse().unwrap());
        headers.insert(
            header::ACCESS_CONTROL_REQUEST_METHOD,
            method.parse().unwrap(),
        );
        headers.insert(
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            header_name.parse().unwrap(),
        );
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT, "{path}");
        let h = response.headers();
        assert_eq!(h[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
        assert!(
            h[header::ACCESS_CONTROL_ALLOW_METHODS]
                .to_str()
                .unwrap()
                .split(", ")
                .any(|v| v == method)
        );
        assert!(
            h[header::ACCESS_CONTROL_ALLOW_HEADERS]
                .to_str()
                .unwrap()
                .split(", ")
                .any(|v| v == header_name)
        );
        assert!(h.get_all(header::VARY).iter().any(|v| v == "Origin"));
        assert!(!h.contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS));
        assert!(!h.contains_key(header::LINK));
    }
    drop(app);
    assert!(signaling.recv().await.is_none());
}

#[tokio::test]
async fn preflight_rejects_unknown_methods_and_headers_instead_of_discovering_ice() {
    let app = router(
        AdmissionService::local_development(),
        channel().0,
        &StreamCenter::new(),
    );
    for (method, headers, status) in [
        (
            Some("POST"),
            "content-type, authorization",
            StatusCode::NO_CONTENT,
        ),
        (Some("GET"), "Authorization", StatusCode::FORBIDDEN),
        (
            Some("POST"),
            "Content-Type, X-Not-Allowed",
            StatusCode::FORBIDDEN,
        ),
        (None, "Authorization", StatusCode::FORBIDDEN),
    ] {
        let mut req = request(Method::OPTIONS, "/webrtc/v1/whip/live/a", Body::empty());
        req.headers_mut()
            .insert(header::ORIGIN, "http://localhost:5173".parse().unwrap());
        req.headers_mut().insert(
            header::ACCESS_CONTROL_REQUEST_HEADERS,
            headers.parse().unwrap(),
        );
        if let Some(method) = method {
            req.headers_mut().insert(
                header::ACCESS_CONTROL_REQUEST_METHOD,
                method.parse().unwrap(),
            );
        }
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), status);
        assert!(!response.headers().contains_key(header::LINK));
    }
}

#[tokio::test]
async fn local_browser_origins_are_checked_before_dispatch_including_simple_requests() {
    let official = "https://yams.zhuwenq.cc";
    let auth = AdmissionService::local_development_with_origins(official).unwrap();
    let app = router(auth, channel().0, &StreamCenter::new());
    for origin in [official, "http://127.0.0.1:5173", "http://localhost:5173"] {
        let mut req = request(Method::GET, "/rest/v1/server-info", Body::empty());
        req.headers_mut()
            .insert(header::ORIGIN, origin.parse().unwrap());
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            origin
        );
    }
    for origins in [
        vec!["null"],
        vec!["https://yams.zhuwenq.cc.evil.example"],
        vec!["http://yams.zhuwenq.cc"],
        vec![official, official],
    ] {
        for (method, path) in [
            (Method::GET, "/rest/v1/server-info"),
            (Method::OPTIONS, "/webrtc/v1/whip/live/test"),
            (Method::POST, "/cmaf/v1/live/test"),
        ] {
            let mut req = request(method, path, Body::empty());
            for origin in &origins {
                req.headers_mut()
                    .append(header::ORIGIN, origin.parse().unwrap());
            }
            let response = app.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert!(
                !response
                    .headers()
                    .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            );
        }
    }
    let response = app
        .oneshot(request(Method::GET, "/rest/v1/server-info", Body::empty()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        !response
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );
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
        (Method::GET, "/rest/v1/node", StatusCode::UNAUTHORIZED),
        (Method::GET, "/rest/v1/node/watch", StatusCode::UNAUTHORIZED),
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
        (Method::OPTIONS, "/rest/v1/node", StatusCode::NO_CONTENT),
        (
            Method::OPTIONS,
            "/rest/v1/node/watch",
            StatusCode::NO_CONTENT,
        ),
        (
            Method::HEAD,
            "/rest/v1/node",
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        (
            Method::HEAD,
            "/rest/v1/node/watch",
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
async fn node_routes_require_distinct_permissions_before_disclosing_availability() {
    use server_utils::auth::ManagementAction::{self, LiveEvents, ReadNode, WatchNode};

    #[derive(Debug)]
    struct OnePermission(ManagementAction);
    impl AccessPolicy for OnePermission {
        fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
            Ok(match input.action {
                Action::Management(action) if *action == self.0 => {
                    Decision::Allow(Approval::default())
                }
                _ => Decision::Deny,
            })
        }
    }

    // An absent reader returns 404 only after admission for this exact action.
    let center = StreamCenter::new();
    for (permission, snapshot, watch) in [
        (LiveEvents, StatusCode::FORBIDDEN, StatusCode::FORBIDDEN),
        (ReadNode, StatusCode::NOT_FOUND, StatusCode::FORBIDDEN),
        (WatchNode, StatusCode::FORBIDDEN, StatusCode::NOT_FOUND),
    ] {
        let service = AdmissionService::new(
            Arc::new(Policy::default()),
            Arc::new(OnePermission(permission)),
        );
        let app = router(service, channel().0, &center);
        for (path, expected) in [("/rest/v1/node", snapshot), ("/rest/v1/node/watch", watch)] {
            let mut req = request(Method::GET, path, Body::empty());
            req.headers_mut()
                .insert(header::AUTHORIZATION, "Bearer approved".parse().unwrap());
            assert_eq!(
                app.clone().oneshot(req).await.unwrap().status(),
                expected,
                "{path}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn node_watch_capacity_is_isolated_and_returns_on_drop_shutdown_and_expiry() {
    use crate::{
        node::{NodeEvents, NodeReader},
        server::{Capacity, NODE_WATCH_LIMIT},
    };
    use http_body_util::BodyExt;
    use media_events::{ServerInfo, ServerState, Versioned};
    use stream_center::stream_center::StreamCenterReader;
    use tokio_util::sync::CancellationToken;

    struct Reader(StreamCenterReader);
    impl NodeReader for Reader {
        fn server(&self) -> Option<ServerInfo> {
            Some(ServerInfo {
                instance_id: uuid::Uuid::from_u128(1),
                started_at: std::time::UNIX_EPOCH,
                state: Versioned {
                    revision: Default::default(),
                    value: ServerState::Ready,
                },
                listeners: Arc::default(),
            })
        }

        fn streams(&self) -> &StreamCenterReader {
            &self.0
        }
    }

    let mut reporter = media_event_dispatch::Reporter::default();
    let events = NodeEvents::register(&mut reporter);
    let mut center = StreamCenter::new().with_media_events(reporter);
    let auth = AdmissionService::new(Arc::new(ShortGrant), Arc::new(ShortGrant));
    let server = HttpServer::try_new(
        tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        center.handle(),
        None,
        auth,
    )
    .unwrap()
    .with_node(events.endpoint(Reader(center.handle().reader())));
    let capacity = Capacity::new(1, 1);
    let app = HttpServer::build_router_with_capacity(server.context().clone(), capacity.clone());
    let shutdown = CancellationToken::new();
    let get = |path, cancel: CancellationToken| {
        let mut req = request(Method::GET, path, Body::empty());
        req.extensions_mut().insert(cancel);
        app.clone().oneshot(req)
    };
    let watch = |cancel| get("/rest/v1/node/watch", cancel);
    let check = async {
        for path in [
            "/rest/v1/node?stream=private",
            "/rest/v1/node/watch?cursor=1",
        ] {
            assert_eq!(
                get(path, CancellationToken::new()).await.unwrap().status(),
                StatusCode::BAD_REQUEST
            );
        }
        let mut held = Vec::new();
        for _ in 0..NODE_WATCH_LIMIT {
            let res = watch(CancellationToken::new()).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            held.push(res.into_body());
        }
        assert_eq!(capacity.available_streams(), 1);
        assert_eq!(
            watch(CancellationToken::new()).await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            get("/rest/v1/node", CancellationToken::new())
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        drop(held.pop().unwrap());
        let stop = CancellationToken::new();
        let response = watch(stop.clone()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut stopped = response.into_body();
        stop.cancel();
        assert!(stopped.frame().await.is_none());
        let response = watch(CancellationToken::new()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut expiring = response.into_body();
        assert!(matches!(expiring.frame().await, Some(Ok(_))));
        tokio::time::advance(std::time::Duration::from_millis(50)).await;
        assert!(expiring.frame().await.is_none());
        assert_eq!(
            watch(CancellationToken::new()).await.unwrap().status(),
            StatusCode::OK
        );
        shutdown.cancel();
    };
    let ((), result) = tokio::join!(check, center.run_until(shutdown.cancelled()));
    result.unwrap();
}

#[tokio::test]
async fn relay_list_requires_node_wide_management_and_never_accepts_a_target() {
    use server_utils::auth::ManagementAction;

    #[derive(Debug)]
    struct RelayOnly {
        restricted: bool,
    }
    impl AccessPolicy for RelayOnly {
        fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
            if !matches!(
                input.action,
                Action::Management(ManagementAction::ListRelays)
            ) {
                return Ok(Decision::Deny);
            }
            Ok(Decision::Allow(Approval {
                instance_id: self.restricted.then(|| "one-stream".into()),
                ..Default::default()
            }))
        }
    }

    let center = StreamCenter::new();
    for restricted in [true, false] {
        let auth = AdmissionService::new(
            Arc::new(Policy::default()),
            Arc::new(RelayOnly { restricted }),
        );
        let app = cmaf_router(
            &center.handle(),
            Default::default(),
            auth,
            ObservabilityHub::noop(),
        );
        let fetch = |method, path| {
            let mut req = request(method, path, Body::empty());
            req.headers_mut()
                .insert(header::AUTHORIZATION, "Bearer approved".parse().unwrap());
            app.clone().oneshot(req)
        };
        let response = fetch(Method::GET, "/rest/v1/relays").await.unwrap();
        if restricted {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            continue;
        }
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(to_bytes(response.into_body(), 16).await.unwrap(), "[]");
        let bad = fetch(Method::GET, "/rest/v1/relays?url=ignored")
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let write = fetch(Method::POST, "/rest/v1/relays").await.unwrap();
        assert_eq!(write.status(), StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn relay_creation_reauthorizes_the_concrete_template_and_never_exposes_a_url() {
    use server_utils::auth::ManagementAction;

    #[derive(Debug)]
    struct OneTemplate;
    impl AccessPolicy for OneTemplate {
        fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
            use ManagementAction::*;
            let allowed = match input.action {
                Action::Management(CreateRelay) => true,
                Action::Management(InstantiateRelay { id, template }) => {
                    id == "job" && template == "approved"
                }
                Action::Management(StopRelay(id)) => id == "job",
                _ => false,
            };
            Ok(if allowed {
                Decision::Allow(Approval::default())
            } else {
                Decision::Deny
            })
        }
    }
    let center = StreamCenter::new();
    let app = cmaf_router(
        &center.handle(),
        Default::default(),
        AdmissionService::new(Arc::new(Policy::default()), Arc::new(OneTemplate)),
        ObservabilityHub::noop(),
    );
    for (path, body, status) in [
        (
            "",
            r#"{"id":"job","template":"other"}"#,
            StatusCode::FORBIDDEN,
        ),
        (
            "",
            r#"{"id":"another","template":"approved"}"#,
            StatusCode::FORBIDDEN,
        ),
        (
            "",
            r#"{"id":"job","template":"approved"}"#,
            StatusCode::NOT_FOUND,
        ),
        (
            "",
            r#"{"id":"job","id":"other","template":"approved"}"#,
            StatusCode::BAD_REQUEST,
        ),
        ("/job/stop", "", StatusCode::PRECONDITION_REQUIRED),
        ("/other/stop", "", StatusCode::FORBIDDEN),
        ("/job/start", "", StatusCode::FORBIDDEN),
    ] {
        let mut req = request(
            Method::POST,
            &format!("/rest/v1/relays{path}"),
            Body::from(body),
        );
        req.headers_mut()
            .insert(header::AUTHORIZATION, "Bearer approved".parse().unwrap());
        req.headers_mut()
            .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), status);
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
        relays: None,
        node: None,
        playback: Default::default(),
        stream_center: StreamCenter::new().handle(),
        signaling: None,
        observability: ObservabilityHub::noop(),
        auth,
        client_ice_servers: Vec::new(),
        cmaf_packager: Default::default(),
        vod_archive: None,
        httpfmp4_config: Default::default(),
        httpflv_chunk_size: crate::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
    });
    let fetch = |path| {
        app.clone()
            .oneshot(request(Method::GET, path, Body::empty()))
    };
    for path in [
        "/rest/v1/server-info",
        "/rest/v1/overview",
        "/rest/v1/relays",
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

#[tokio::test(start_paused = true)]
async fn only_authorized_playback_can_acquire_a_source_and_expiry_cancels_the_wait() {
    use server_utils::playback::{Playback, SourceProvider, SourceReply};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Waiting(Arc<AtomicUsize>);
    impl SourceProvider for Waiting {
        fn retain(
            &self,
            _: &stream_types::PublicationKey,
        ) -> stream_center::errors::StreamCenterResult<Option<server_utils::playback::SourceLease>>
        {
            panic!("initial playback must acquire by authorized stream")
        }

        fn acquire<'a>(
            &'a self,
            stream: &'a StreamIdentifier,
            tracks: TrackSelection,
        ) -> SourceReply<'a> {
            assert_eq!(stream.stream_name(), "cam");
            assert_eq!(tracks, TrackSelection::VideoOnly);
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::pending())
        }
    }
    let center = StreamCenter::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let app = |auth| {
        playback_router(
            &center.handle(),
            Default::default(),
            auth,
            ObservabilityHub::noop(),
            Playback::new(Waiting(calls.clone())),
        )
    };
    let policy = Arc::new(Policy::default());
    let denied = app(AdmissionService::new(policy.clone(), policy));
    let approved = app(AdmissionService::new(
        Arc::new(ShortGrant),
        Arc::new(ShortGrant),
    ));
    for uri in [
        "/live_stream/v1/live/cam.flv?tracks=video",
        "/fmp4/v1/live/cam.mp4?tracks=video",
    ] {
        let req = || request(Method::GET, uri, Body::empty());
        let before = calls.load(Ordering::SeqCst);
        assert_eq!(
            denied.clone().oneshot(req()).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(calls.load(Ordering::SeqCst), before);
        let start = tokio::time::Instant::now();
        assert_eq!(
            approved.clone().oneshot(req()).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(calls.load(Ordering::SeqCst), before + 1);
        assert!(start.elapsed() < std::time::Duration::from_millis(100));
    }

    // WS-FLV and WS-fMP4 must also route through ctx.playback.
    for uri in [
        "/ws/v1/flv/live/cam.flv?tracks=video",
        "/ws/v1/fmp4/live/cam.mp4?tracks=video",
    ] {
        let ws_req = || {
            Request::builder()
                .method(Method::GET)
                .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()))
                .uri(uri)
                .header(header::UPGRADE, "websocket")
                .header(header::CONNECTION, "Upgrade")
                .header(header::SEC_WEBSOCKET_VERSION, "13")
                .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
                .body(Body::empty())
                .unwrap()
        };
        let before = calls.load(Ordering::SeqCst);
        assert_eq!(
            denied.clone().oneshot(ws_req()).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(calls.load(Ordering::SeqCst), before);
        let start = tokio::time::Instant::now();
        assert_eq!(
            approved.clone().oneshot(ws_req()).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(calls.load(Ordering::SeqCst), before + 1);
        assert!(start.elapsed() < std::time::Duration::from_millis(100));
    }
}
