use super::*;
use crate::{
    node::{NodeEvents, NodeReader},
    routes::{NODE_PATH, NODE_WATCH_PATH},
    server::{Capacity, NODE_WATCH_LIMIT, watch_delivery::WRITE_TIMEOUT},
};
use http_body_util::BodyExt;
use hyper::client::conn::http2;
use hyper_util::rt::{TokioExecutor, TokioIo};
use media_events::{ServerInfo, ServerState, Versioned};
use std::time::Duration;
use stream_center::stream_center::StreamCenterReader;
use tokio_util::sync::CancellationToken;

pub(crate) fn short_grant() -> AdmissionService {
    AdmissionService::new(Arc::new(ShortGrant), Arc::new(ShortGrant))
}

pub(crate) async fn service(auth: AdmissionService, capacity: Capacity) -> (StreamCenter, Router) {
    let (center, context) = context(auth).await;
    (
        center,
        HttpServer::build_router_with_capacity(context, capacity),
    )
}

pub(crate) async fn context(auth: AdmissionService) -> (StreamCenter, HttpServerContext) {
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
    let center = StreamCenter::new().with_media_events(reporter);
    let server = HttpServer::try_new(
        tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        center.handle(),
        None,
        auth,
    )
    .unwrap()
    .with_node(events.endpoint(Reader(center.handle().reader())));
    (center, server.context().clone())
}

async fn blocked_h1_watch(
    auth: AdmissionService,
    on_blocked: impl AsyncFnOnce(&Capacity, &CancellationToken),
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let capacity = Capacity::new(1, 1);
    let (mut center, app) = service(auth, capacity.clone()).await;
    let (mut client, server) = tokio::io::duplex(128);
    let stop = CancellationToken::new();
    let check = async {
        client
            .write_all(b"GET /rest/v1/node/watch HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut first = [0; 12];
        client.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"HTTP/1.1 200");
        assert_eq!(capacity.available_node_watches(), NODE_WATCH_LIMIT - 1);
        on_blocked(&capacity, &stop).await;
    };
    let transport = HttpServer::serve_h1_or_h2(
        server,
        false,
        "127.0.0.1:1".parse().unwrap(),
        app,
        stop.clone(),
        false,
    );
    let run = async {
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(check, transport)
        })
        .await
        .expect("a blocked writer must not pin a watch");
        assert_eq!(capacity.available_node_watches(), NODE_WATCH_LIMIT);
        stop.cancel();
    };
    let (_, exit) = tokio::join!(run, center.run_until(stop.cancelled()));
    exit.unwrap();
}

#[tokio::test(start_paused = true)]
async fn h1_watch_releases_lease_with_a_full_socket_and_no_further_body_polls() {
    blocked_h1_watch(short_grant(), async |_, _| {
        tokio::time::advance(Duration::from_millis(50)).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn stalled_watch_yields_at_the_drain_deadline_without_waiting_for_the_write_timeout() {
    use tokio::time::Instant;

    blocked_h1_watch(
        AdmissionService::local_development(),
        async |capacity, stop| {
            let deadline = Instant::now() + Duration::from_millis(250);
            capacity.node_watch_drain().drain_until(deadline).await;
            assert!(Instant::now() >= deadline);
            assert_eq!(capacity.available_node_watches(), NODE_WATCH_LIMIT - 1);
            stop.cancel();
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn drain_closes_admission_and_finishes_as_soon_as_the_last_watch_drops() {
    use tokio::time::Instant;

    let capacity = Capacity::new(1, 1);
    let (mut center, app) = service(AdmissionService::local_development(), capacity.clone()).await;
    let stop = CancellationToken::new();
    let check = async {
        let open = || {
            app.clone()
                .oneshot(request(Method::GET, NODE_WATCH_PATH, Body::empty()))
        };
        let watch = open().await.unwrap();
        assert_eq!(watch.status(), StatusCode::OK);
        let now = Instant::now();
        let drain = capacity
            .node_watch_drain()
            .drain_until(now + Duration::from_secs(1));
        tokio::pin!(drain);
        assert!(futures::poll!(&mut drain).is_pending());
        assert_eq!(
            open().await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        drop(watch);
        drain.await;
        assert_eq!(Instant::now(), now);
        assert_eq!(
            open().await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        stop.cancel();
    };
    let (_, exit) = tokio::join!(check, center.run_until(stop.cancelled()));
    exit.unwrap();
}

fn h2_get(path: &str) -> Request {
    Request::get(format!("https://localhost{path}"))
        .body(Body::empty())
        .unwrap()
}

async fn with_h2(
    auth: AdmissionService,
    window: Option<u32>,
    check: impl AsyncFnOnce(&mut http2::SendRequest<Body>, &Capacity),
) {
    let capacity = Capacity::new(1, 1);
    let (mut center, app) = service(auth, capacity.clone()).await;
    let (client, server) = tokio::io::duplex(32 * 1024);
    let stop = CancellationToken::new();
    let transport = HttpServer::serve_h1_or_h2(
        server,
        true,
        "127.0.0.1:1".parse().unwrap(),
        app,
        stop.clone(),
        false,
    );
    let client = async {
        let (mut tx, conn) = http2::Builder::new(TokioExecutor::new())
            .initial_stream_window_size(window)
            .handshake::<_, Body>(TokioIo::new(client))
            .await
            .unwrap();
        tokio::select! {
            result = conn => panic!("watch cancellation dropped the connection: {result:?}"),
            () = check(&mut tx, &capacity) => {}
        }
    };
    let run = async {
        tokio::select! {
            () = transport => panic!("driver stopped before the client"),
            () = client => {}
        }
        stop.cancel();
    };
    let (_, exit) = tokio::join!(run, center.run_until(stop.cancelled()));
    exit.unwrap();
}

async fn stalled_h2_watches(auth: AdmissionService, elapsed: Duration) {
    with_h2(auth, Some(1), async |tx, capacity| {
        let mut held = Vec::new();
        for _ in 0..NODE_WATCH_LIMIT {
            let response = tx.send_request(h2_get(NODE_WATCH_PATH)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            held.push(response.into_body());
        }
        assert_eq!(
            tx.send_request(h2_get(NODE_WATCH_PATH))
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(capacity.available_node_watches(), 0);
        // No DATA consumption or window updates. A sibling stream
        // on this same connection must remain usable after expiry.
        tokio::time::advance(elapsed).await;
        assert_eq!(
            tx.send_request(h2_get(NODE_PATH)).await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(capacity.available_node_watches(), NODE_WATCH_LIMIT);
        assert_eq!(
            tx.send_request(h2_get(NODE_WATCH_PATH))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        drop(held);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn h2_grant_expires_even_when_the_peer_withholds_window_updates() {
    stalled_h2_watches(short_grant(), Duration::from_millis(50)).await;
}

#[tokio::test(start_paused = true)]
async fn h2_stalled_watch_without_grant_deadline_is_reaped() {
    stalled_h2_watches(
        AdmissionService::local_development(),
        WRITE_TIMEOUT + Duration::from_millis(1),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn h2_idle_watch_with_a_reading_peer_outlives_the_stall_deadline() {
    with_h2(
        AdmissionService::local_development(),
        None,
        async |tx, capacity| {
            let mut body = tx
                .send_request(h2_get(NODE_WATCH_PATH))
                .await
                .unwrap()
                .into_body();
            let until = tokio::time::Instant::now() + WRITE_TIMEOUT * 2;
            while tokio::time::Instant::now() <= until {
                let frame = body.frame().await.expect("healthy watch ended").unwrap();
                assert!(!frame.into_data().unwrap().is_empty());
            }
            assert_eq!(capacity.available_node_watches(), NODE_WATCH_LIMIT - 1);
        },
    )
    .await;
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
    let capacity = Capacity::new(1, 1);
    let (mut center, app) = service(short_grant(), capacity.clone()).await;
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
