use axum::{
    body::{Body, Bytes, to_bytes},
    http::{Method, StatusCode},
};
use tokio::sync::watch;
use tower::ServiceExt;

use observability::{EventQuery, ObservabilityHub};
use server_utils::auth::{AdmissionService, PlayIntent};
use stream_center::{
    events::PublishRequest, stream_center::StreamCenter, stream_source::PublishProtocol,
};
use stream_types::StreamIdentifier;

use crate::{
    config::ServerProtocolsInfo,
    server::{HttpServer, HttpServerContext},
    sessions::cmaf_packager::CmafPackagerManager,
};

use super::{build_cmaf_vp8_aac_wire, request};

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
        httpflv_chunk_size: crate::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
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
        httpflv_chunk_size: crate::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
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
async fn cmaf_ingest_rejects_reinit_moov_and_observability_respects_noop_and_domains() {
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
        httpflv_chunk_size: crate::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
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
    let master_resp = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/hls/v1/live/obs_dom/master.m3u8",
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(master_resp.status(), StatusCode::OK);
    let master_text = String::from_utf8(
        to_bytes(master_resp.into_body(), 32 * 1024)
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
    let inst_prefix = master.variants[0]
        .uri
        .strip_suffix("index.m3u8")
        .expect("expected instances/{id}/index.m3u8 variant URI");
    let hls_ok = app
        .clone()
        .oneshot(request(
            Method::GET,
            &format!("/hls/v1/live/obs_dom/{inst_prefix}init.mp4"),
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(hls_ok.status(), StatusCode::OK);
    let init = to_bytes(hls_ok.into_body(), 64 * 1024).await.unwrap();
    assert!(!init.is_empty());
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
