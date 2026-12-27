use std::{io, net::Ipv4Addr};

use axum::{
    body::{Body, to_bytes},
    http::{Method, Request as HttpRequest},
};
use serde_json::{Value, json};
use tokio::time::advance;
use tower::ServiceExt;

use cluster_types::NODE_TTL;

use super::{directory::MAX_NODES, *};

const PUBLISH: &str = "/v1/publish/resolve";
const PLAYBACK: &str = "/v1/playback/resolve";
const CAM: &str = "camera01";

fn node(id: u128) -> String {
    format!("/v1/nodes/{}", Uuid::from_u128(id))
}

fn ready(rtmp: u16, http: u16, streams: Value) -> Value {
    json!({
        "state": "ready",
        "protocols": {
            "rtmp": {"enabled":rtmp != 0,"port":rtmp},
            "http": {"enabled":http != 0,"port":http}
        },
        "http_media": {"playback": ["httpflv"]},
        "streams": streams
    })
}

fn stream(id: u128, active: bool) -> Value {
    json!({"app":"live","stream":CAM,"publication_id":Uuid::from_u128(id),"ready":active})
}

fn target(protocol: &str) -> Value {
    json!({"app":"live","stream":CAM,"protocol":protocol})
}

async fn request(
    app: &Router,
    method: Method,
    path: &str,
    ip: IpAddr,
    body: Body,
    status: StatusCode,
) -> Value {
    let request = HttpRequest::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-forwarded-for", "203.0.113.1")
        .extension(ConnectInfo(SocketAddr::new(ip, 45678)))
        .body(body)
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), status, "{path}");
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let bytes = to_bytes(response.into_body(), REPORT_LIMIT).await.unwrap();
    if status == StatusCode::NO_CONTENT {
        assert!(bytes.is_empty());
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    }
}

async fn send(app: &Router, method: Method, path: &str, json: Value, status: StatusCode) -> Value {
    let body = if method == Method::GET {
        Body::empty()
    } else {
        Body::from(json.to_string())
    };
    request(app, method, path, Ipv4Addr::LOCALHOST.into(), body, status).await
}

async fn put_node(app: &Router, id: u128, report: Value) {
    send(app, Method::PUT, &node(id), report, StatusCode::NO_CONTENT).await;
}

async fn list(app: &Router, path: &str) -> Value {
    send(app, Method::GET, path, Value::Null, StatusCode::OK).await
}

async fn play(app: &Router) -> Value {
    send(
        app,
        Method::POST,
        PLAYBACK,
        target("httpflv"),
        StatusCode::OK,
    )
    .await
}

#[tokio::test]
async fn publish_prefers_least_loaded_enabled_peer_and_preserves_occupied_names() {
    let app = router();
    let publish = |status| send(&app, Method::POST, PUBLISH, target("rtmp"), status);
    assert_eq!(
        publish(StatusCode::SERVICE_UNAVAILABLE).await["code"],
        "no_eligible_node"
    );
    put_node(&app, 1, ready(0, 8001, json!([]))).await;
    let mut busy = stream(10, true);
    busy["stream"] = json!("busy");
    put_node(&app, 2, ready(1935, 8002, json!([busy]))).await;
    put_node(&app, 3, ready(1936, 8003, json!([]))).await;
    assert_eq!(
        publish(StatusCode::OK).await["url"],
        "rtmp://127.0.0.1:1936/live/camera01"
    );
    put_node(&app, 3, ready(1936, 8003, json!([stream(11, false)]))).await;
    assert_eq!(
        publish(StatusCode::CONFLICT).await["code"],
        "publication_conflict"
    );
    let result = send(
        &app,
        Method::POST,
        PLAYBACK,
        target("httpflv"),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(result["code"], "stream_not_ready");
    put_node(&app, 3, ready(1936, 8003, json!([]))).await;
    assert_eq!(
        publish(StatusCode::OK).await["url"],
        "rtmp://127.0.0.1:1936/live/camera01"
    );
    assert_eq!(
        send(
            &app,
            Method::POST,
            PLAYBACK,
            target("httpflv"),
            StatusCode::NOT_FOUND
        )
        .await["code"],
        "stream_not_found"
    );
}

#[tokio::test]
async fn playback_rotates_only_ready_http_flv_candidates_across_heartbeats() {
    let app = router();
    let mut unavailable = ready(1935, 8000, json!([stream(1, true)]));
    unavailable["http_media"]["playback"] = json!([]);
    put_node(&app, 1, unavailable).await;
    let result = send(
        &app,
        Method::POST,
        PLAYBACK,
        target("httpflv"),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(result["code"], "no_eligible_node");
    put_node(&app, 2, ready(1936, 8001, json!([stream(2, false)]))).await;
    let third = ready(1937, 8002, json!([stream(3, true)]));
    put_node(&app, 3, third.clone()).await;
    put_node(&app, 4, ready(1938, 8003, json!([stream(4, true)]))).await;
    assert_eq!(
        play(&app).await["url"],
        "http://127.0.0.1:8002/live_stream/v1/live/camera01.flv"
    );
    put_node(&app, 3, third).await;
    assert_eq!(
        play(&app).await["url"],
        "http://127.0.0.1:8003/live_stream/v1/live/camera01.flv"
    );
    assert_eq!(
        play(&app).await["url"],
        "http://127.0.0.1:8002/live_stream/v1/live/camera01.flv"
    );
}

#[tokio::test(start_paused = true)]
async fn lease_expires_at_the_boundary_and_withdrawal_only_removes_its_instance() {
    let app = router();
    let snapshot = ready(1935, 8000, json!([stream(1, true)]));
    put_node(&app, 1, snapshot.clone()).await;
    advance(NODE_TTL - Duration::from_millis(1)).await;
    put_node(&app, 2, ready(1935, 8000, json!([stream(2, true)]))).await;
    put_node(&app, 1, json!({"state":"unavailable"})).await;
    put_node(&app, 1, json!({"state":"unavailable"})).await;
    advance(Duration::from_millis(1)).await;
    let streams = list(&app, "/v1/streams").await;
    assert_eq!(streams["streams"].as_array().unwrap().len(), 1);
    assert_eq!(
        streams["streams"][0]["instance_id"],
        json!(Uuid::from_u128(2))
    );
    assert_eq!(
        streams["streams"][0]["publication_id"],
        json!(Uuid::from_u128(2))
    );
    assert_eq!(streams["streams"][0]["stream"], CAM);
    put_node(&app, 2, snapshot).await;
    advance(NODE_TTL - Duration::from_millis(1)).await;
    assert_eq!(list(&app, "/v1/nodes").await["nodes"][0]["stream_count"], 1);
    advance(Duration::from_millis(1)).await;
    assert_eq!(list(&app, "/v1/streams").await, json!({"streams":[]}));
    assert_eq!(list(&app, "/v1/nodes").await, json!({"nodes":[]}));
    assert_eq!(
        send(
            &app,
            Method::POST,
            PUBLISH,
            target("rtmp"),
            StatusCode::SERVICE_UNAVAILABLE
        )
        .await["code"],
        "no_eligible_node"
    );
}

#[tokio::test]
async fn addresses_come_from_the_peer_and_path_segments_are_encoded_once() {
    let app = router();
    let ip = "::1".parse().unwrap();
    let stream = json!({"app":"a b","stream":"%2Fa+你.flv","publication_id":Uuid::from_u128(9),"ready":true});
    let report = |streams| Body::from(ready(1935, 8000, streams).to_string());
    request(
        &app,
        Method::PUT,
        &node(1),
        ip,
        report(json!([])),
        StatusCode::NO_CONTENT,
    )
    .await;
    let target = |protocol: &str| json!({"app":"a b","stream":"%2Fa+你.flv","protocol":protocol});
    let result = send(&app, Method::POST, PUBLISH, target("rtmp"), StatusCode::OK).await;
    assert_eq!(
        result["url"],
        "rtmp://[::1]:1935/a%20b/%252Fa%2B%E4%BD%A0%2Eflv"
    );
    request(
        &app,
        Method::PUT,
        &node(1),
        ip,
        report(json!([stream])),
        StatusCode::NO_CONTENT,
    )
    .await;
    let conflict = send(
        &app,
        Method::PUT,
        &node(1),
        json!({"state":"unavailable"}),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(conflict["code"], "address_conflict");
    let result = send(
        &app,
        Method::POST,
        PLAYBACK,
        target("httpflv"),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        result["url"],
        "http://[::1]:8000/live_stream/v1/a%20b/%252Fa%2B%E4%BD%A0.flv.flv"
    );
}

#[tokio::test]
async fn invalid_reports_never_replace_the_last_good_snapshot() {
    let app = router();
    put_node(&app, 1, ready(1935, 8000, json!([stream(1, true)]))).await;
    let mut invalid_port = ready(0, 8000, json!([]));
    invalid_port["protocols"]["rtmp"]["enabled"] = json!(true);
    let mut invalid_media = ready(1936, 8001, json!([]));
    invalid_media["http_media"]["playback"] = json!(["rtmp"]);
    for bad in [
        invalid_port,
        invalid_media,
        ready(1936, 8001, json!([stream(2, true), stream(3, true)])),
        json!({"state":"unavailable","address":"sensitive.example"}),
    ] {
        let result = send(&app, Method::PUT, &node(1), bad, StatusCode::BAD_REQUEST).await;
        assert_eq!(result, json!({"code":"invalid_request"}));
    }
    assert_eq!(
        play(&app).await["url"],
        "http://127.0.0.1:8000/live_stream/v1/live/camera01.flv"
    );
    let bad_direction = send(
        &app,
        Method::POST,
        PUBLISH,
        target("httpflv"),
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    assert_eq!(bad_direction["code"], "unsupported_protocol");
    let invalid = send(
        &app,
        Method::POST,
        PLAYBACK,
        json!({"app":"live","stream":"../bad","protocol":"httpflv"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(invalid["code"], "invalid_request");
}

#[tokio::test(start_paused = true)]
async fn body_limits_and_absolute_deadline_apply_before_admission() {
    let app = router();
    let ip = Ipv4Addr::LOCALHOST.into();
    let large = Body::from(vec![b' '; MAX_RESOLVE_BYTES + 1]);
    let result = request(
        &app,
        Method::POST,
        PLAYBACK,
        ip,
        large,
        StatusCode::PAYLOAD_TOO_LARGE,
    )
    .await;
    assert_eq!(result["code"], "payload_too_large");
    let stalled = Body::from_stream(futures::stream::pending::<Result<Vec<u8>, io::Error>>());
    let result = request(
        &app,
        Method::PUT,
        &node(6),
        ip,
        stalled,
        StatusCode::REQUEST_TIMEOUT,
    )
    .await;
    assert_eq!(result["code"], "request_timeout");
    assert_eq!(list(&app, "/v1/nodes").await, json!({"nodes":[]}));
}

#[tokio::test(start_paused = true)]
async fn full_directory_allows_replacement_and_reclaims_expired_slots() {
    let app = router();
    let idle = ready(1935, 8000, json!([]));
    for id in 1..=MAX_NODES {
        put_node(&app, id as u128, idle.clone()).await;
    }
    let extra_id = MAX_NODES as u128 + 1;
    let rejected = send(
        &app,
        Method::PUT,
        &node(extra_id),
        idle.clone(),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(rejected["code"], "busy");
    put_node(&app, 1, ready(1935, 8000, json!([stream(4, true)]))).await;
    assert_eq!(list(&app, "/v1/streams").await["streams"][0]["stream"], CAM);
    advance(NODE_TTL).await;
    put_node(&app, extra_id, idle).await;
    assert_eq!(
        list(&app, "/v1/nodes").await["nodes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
