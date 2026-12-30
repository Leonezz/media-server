use std::{future::poll_fn, pin::Pin, time::Duration};

use http_body::Body as _;
use serde_json::Value;
use stream_center::test_support::{self, StreamCenterEvent};
use tokio_util::sync::CancellationToken;

use super::*;

pub(super) async fn overview(app: &Router) -> Value {
    let response = app
        .clone()
        .oneshot(request(Method::GET, "/rest/v1/overview", Body::empty()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(response.into_body(), 128 * 1024).await.unwrap()).unwrap()
}

#[tokio::test(start_paused = true)]
async fn cancelling_before_headers_is_one_request_without_a_status_or_body() {
    let (handle, mut events) = test_support::channel();
    let app = cmaf_router(
        &handle,
        Default::default(),
        AdmissionService::local_development(),
        ObservabilityHub::with_defaults(),
    );
    let path = "/fmp4/v1/live/wait.mp4";
    let task = tokio::spawn(
        app.clone()
            .oneshot(request(Method::GET, path, Body::empty())),
    );
    let Some(StreamCenterEvent::Subscribe { result_sender, .. }) = events.recv().await else {
        panic!("expected a subscription");
    };
    let pending = overview(&app).await;
    let stats = &pending["http_delivery"]["httpfmp4"];
    assert_eq!(stats["requests"], 1);
    assert_eq!(stats["active_bodies"], 0);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(result_sender.is_closed());
    let after = overview(&app).await;
    let stats = &after["http_delivery"]["httpfmp4"];
    assert_eq!(stats["requests"], 1);
    assert_eq!(stats["cancelled_before_headers"], 1);
    assert_eq!(stats["request_errors"], 0);
    assert_eq!(stats["dropped"], 0);

    let head = app
        .clone()
        .oneshot(request(Method::HEAD, path, Body::empty()))
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(events.try_recv().is_err());
    let after = overview(&app).await;
    let stats = &after["http_delivery"]["httpfmp4"];
    assert_eq!(stats["requests"], 2);
    assert_eq!(stats["request_errors"], 1);
    assert_eq!(stats["cancelled_before_headers"], 1);
}

#[tokio::test]
async fn rejected_requests_are_not_deliveries_and_are_listener_local() {
    let (handle, task) = spawn_center();
    let make = || {
        cmaf_router(
            &handle,
            Default::default(),
            AdmissionService::local_development(),
            ObservabilityHub::with_defaults(),
        )
    };
    let app = make();
    let info = app
        .clone()
        .oneshot(request(Method::GET, "/rest/v1/server-info", Body::empty()))
        .await
        .unwrap();
    let info: Value =
        serde_json::from_slice(&to_bytes(info.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(
        info["http_media"]["playback"],
        serde_json::json!(["httpflv", "httpfmp4", "hls", "dash", "hls-ts", "dash-isoff"])
    );
    assert_eq!(info["http_media"]["publish"], serde_json::json!(["cmaf"]));
    for method in [Method::OPTIONS, Method::GET] {
        let resp = app
            .clone()
            .oneshot(request(
                method.clone(),
                "/hls/v1/live/missing/master.m3u8",
                Body::empty(),
            ))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            if method == Method::OPTIONS {
                StatusCode::NO_CONTENT
            } else {
                StatusCode::NOT_FOUND
            }
        );
    }
    let snapshot = overview(&app).await;
    let hls = &snapshot["http_delivery"]["hls"];
    assert_eq!(hls["requests"], 1);
    assert_eq!(hls["request_errors"], 1);
    assert_eq!(hls["completed"], 0);
    assert_eq!(hls["active_bodies"], 0);
    assert_eq!(
        overview(&make()).await["http_delivery"]["hls"]["requests"],
        0
    );
    assert!(
        overview(&cmaf_app(&handle, &Default::default()))
            .await
            .get("http_delivery")
            .is_none()
    );
    task.abort();
}

#[tokio::test]
async fn shutdown_does_not_masquerade_as_client_disconnect() {
    let (handle, task) = spawn_center();
    let hub = ObservabilityHub::with_defaults();
    let app = cmaf_router(
        &handle,
        Default::default(),
        AdmissionService::local_development(),
        hub.clone(),
    );
    let _publication = handle
        .publish(PublishRequest::new(
            PublishProtocol::RTMP,
            StreamIdentifier::new("live".into(), "watch".into()).unwrap(),
        ))
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let mut req = request(Method::GET, "/live_stream/v1/live/watch.flv", Body::empty());
    req.extensions_mut().insert(stop.clone());
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        overview(&app).await["http_delivery"]["httpflv"]["active_bodies"],
        1
    );
    stop.cancel();
    drop(resp);
    let report = hub.list_nodes(Some("httpflv_session"), true).pop().unwrap();
    assert_eq!(report.snapshot["channel_closed_errors"], 0);
    assert_eq!(
        serde_json::to_value(report.lifecycle).unwrap()["reason"],
        "shutdown"
    );
    let after = overview(&app).await;
    assert_eq!(after["http_delivery"]["httpflv"]["shutdown"], 1);
    assert_eq!(after["http_delivery"]["httpflv"]["active_bodies"], 0);
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn active_cmaf_and_fmp4_close_once_at_their_terminal_boundary() {
    use futures::StreamExt;

    for (reason, status, outcome) in [
        (
            "shutdown",
            Some(StatusCode::SERVICE_UNAVAILABLE),
            "shutdown",
        ),
        (
            "grant_expired",
            Some(StatusCode::FORBIDDEN),
            "grant_expired",
        ),
        ("client_disconnected", None, "dropped"),
    ] {
        let (handle, center) = spawn_center();
        let hub = ObservabilityHub::with_defaults();
        let auth = AdmissionService::new(Arc::new(ShortGrant), Arc::new(ShortGrant));
        let app = cmaf_router(&handle, Default::default(), auth, hub.clone());
        let stop = CancellationToken::new();
        let (ready, published) = tokio::sync::oneshot::channel();
        let body = Body::from_stream(
            futures::stream::once(async {
                Ok::<_, std::io::Error>(Bytes::from(build_cmaf_vp8_aac_wire()))
            })
            .chain(futures::stream::once(async move {
                // The next read starts only after the initial frames were published.
                ready.send(()).unwrap();
                std::future::pending().await
            })),
        );
        let mut push = request(Method::POST, "/cmaf/v1/live/open", body);
        push.extensions_mut().insert(stop.clone());
        let ingest = tokio::spawn(app.clone().oneshot(push));
        published.await.unwrap();

        let mut pull = request(Method::GET, "/fmp4/v1/live/open.mp4", Body::empty());
        pull.extensions_mut().insert(stop.clone());
        let response = app.clone().oneshot(pull).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        if let Some(expected) = status {
            if expected == StatusCode::FORBIDDEN {
                tokio::time::advance(Duration::from_millis(40)).await;
            } else {
                stop.cancel();
            }
            assert!(
                poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
                    .await
                    .is_none()
            );
            assert_eq!(ingest.await.unwrap().unwrap().status(), expected);
        } else {
            ingest.abort();
            assert!(ingest.await.unwrap_err().is_cancelled());
        }
        drop(body);
        stop.cancel();

        let stream = StreamIdentifier::new("live".into(), "open".into()).unwrap();
        tokio::time::timeout(Duration::from_millis(100), async {
            while handle.describe(&stream).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("dropping the upload must release the publication");
        for kind in ["cmaf_ingest_session", "httpfmp4_session"] {
            let reports = hub.list_nodes(Some(kind), true);
            assert_eq!(reports.len(), 1);
            let report = &reports[0];
            assert!(report.snapshot["publication_id"].is_string());
            assert!(
                matches!(report.lifecycle, observability::NodeLifecycle::Closed { reason: ref r, .. } if r == reason)
            );
            if kind == "httpfmp4_session" {
                assert_eq!(
                    report.snapshot["channel_closed_errors"],
                    u64::from(status.is_none())
                );
            }
        }
        let snapshot = overview(&app).await;
        let stats = &snapshot["http_delivery"]["httpfmp4"];
        assert_eq!(stats[outcome], 1);
        assert_eq!(stats["active_bodies"], 0);
        assert_eq!(stats["completed"], 0);
        center.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn expiry_after_headers_is_a_separate_terminal_outcome() {
    let (handle, task) = spawn_center();
    let hub = ObservabilityHub::with_defaults();
    let auth = AdmissionService::new(Arc::new(ShortGrant), Arc::new(ShortGrant));
    let app = cmaf_router(&handle, Default::default(), auth, hub.clone());
    let publication = handle
        .publish(PublishRequest::new(
            PublishProtocol::RTMP,
            StreamIdentifier::new("live".into(), "quiet".into()).unwrap(),
        ))
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let mut req = request(Method::GET, "/live_stream/v1/live/quiet.flv", Body::empty());
    req.extensions_mut().insert(stop.clone());
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let key = resp.headers()["x-yams-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    tokio::time::advance(Duration::from_millis(40)).await;
    let mut body = resp.into_body();
    assert!(
        poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
            .await
            .is_none()
    );
    assert!(
        handle
            .describe(&publication.key().stream_id)
            .await
            .unwrap()
            .subscribers
            .is_empty()
    );
    stop.cancel();
    drop(body);
    let report = hub.get_node(Some("httpflv_session"), &key, true).unwrap();
    assert_eq!(report.snapshot["channel_closed_errors"], 0);
    assert!(
        matches!(report.lifecycle, observability::NodeLifecycle::Closed { ref reason, .. } if reason == "grant_expired")
    );
    let after = overview(&app).await;
    let flv = &after["http_delivery"]["httpflv"];
    assert_eq!(flv["grant_expired"], 1);
    assert_eq!(flv["completed"], 0);
    assert_eq!(flv["first_byte"]["count"], 0);
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn centre_wait_is_cancelled_before_the_session_can_activate() {
    for (method, path, kind) in [
        (Method::POST, "/cmaf/v1/live/start", "cmaf_ingest_session"),
        (
            Method::GET,
            "/live_stream/v1/live/start.flv",
            "httpflv_session",
        ),
        (Method::GET, "/fmp4/v1/live/start.mp4", "httpfmp4_session"),
    ] {
        for shutdown in [false, true] {
            let (handle, mut events) = test_support::channel();
            let hub = ObservabilityHub::with_defaults();
            let auth = AdmissionService::new(Arc::new(ShortGrant), Arc::new(ShortGrant));
            let app = cmaf_router(&handle, Default::default(), auth, hub.clone());
            let stop = CancellationToken::new();
            let data = if method == Method::POST {
                Body::from(build_cmaf_vp8_aac_wire())
            } else {
                Body::empty()
            };
            let mut req = request(method.clone(), path, data);
            req.extensions_mut().insert(stop.clone());
            let task = tokio::spawn(app.oneshot(req));
            let pending = events.recv().await.expect("waiting for the centre");
            let (status, reason) = if shutdown {
                stop.cancel();
                (StatusCode::SERVICE_UNAVAILABLE, "shutdown")
            } else {
                tokio::time::advance(Duration::from_millis(40)).await;
                (StatusCode::FORBIDDEN, "grant_expired")
            };
            let response = tokio::time::timeout(Duration::from_millis(10), task)
                .await
                .expect("cancellation cannot wait for a centre reply")
                .unwrap()
                .unwrap();
            assert_eq!(response.status(), status);
            assert!(match pending {
                StreamCenterEvent::Publish { result_sender, .. } => result_sender.is_closed(),
                StreamCenterEvent::Subscribe { result_sender, .. } => result_sender.is_closed(),
                _ => panic!("unexpected centre command"),
            });
            let report = hub.list_nodes(Some(kind), true).pop().unwrap();
            assert!(
                matches!(report.lifecycle, observability::NodeLifecycle::Closed { reason: ref r, .. } if r == reason)
            );
            assert!(report.snapshot.get("publication_id").is_none());
        }
    }
}

#[tokio::test]
async fn listener_shutdown_rejects_the_pending_pull_before_closing_the_socket() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (handle, mut events) = test_support::channel();
    let hub = ObservabilityHub::with_defaults();
    let server = HttpServer::try_new(
        listener,
        handle,
        None,
        AdmissionService::local_development(),
    )
    .unwrap()
    .with_observability(hub.clone());
    let stop = CancellationToken::new();
    let task = tokio::spawn(server.run_until(stop.clone()));
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut socket = TcpStream::connect(addr).await.unwrap();
        socket
            .write_all(b"GET /fmp4/v1/live/wait.mp4 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let Some(StreamCenterEvent::Subscribe { result_sender, .. }) = events.recv().await else {
            panic!("expected a subscription");
        };
        stop.cancel();
        let mut response = Vec::new();
        socket.read_to_end(&mut response).await.unwrap();
        assert!(response.starts_with(b"HTTP/1.1 503 "));
        task.await.unwrap().unwrap();
        assert!(result_sender.is_closed());
    })
    .await
    .expect("the HTTP server must drain without waiting on the centre");
    let report = hub
        .list_nodes(Some("httpfmp4_session"), true)
        .pop()
        .unwrap();
    assert!(
        matches!(report.lifecycle, observability::NodeLifecycle::Closed { ref reason, .. } if reason == "shutdown")
    );
    assert_eq!(report.snapshot["channel_closed_errors"], 0);
}
