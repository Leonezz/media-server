//! HTTP observability & runtime introspection endpoints:
//! - `GET /metrics` (Prometheus OpenMetrics text)
//! - `GET /rest/v1/server-info` (includes build-time `capabilities`)
//! - `GET /rest/v1/overview` (includes live `cpu` snapshot when `cpu-stats` enabled)
//! - `GET /rest/v1/system/cpu`
//! - `GET /debug/pprof/profile?seconds=5&hz=99&format=json|svg|folded`
//! - `GET /rest/v1/streams` & `GET /rest/v1/streams/{app}/{stream}`
//! - `GET /rest/v1/sessions` & `GET /rest/v1/sessions/{session_id}`
//! - `GET /rest/v1/events` & `GET /rest/v1/events/stream` (SSE)

use std::{collections::VecDeque, convert::Infallible, time::Duration};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
};
use futures::stream;
use observability::{
    EventLevel, EventQuery, EventRecord, ObservabilityCapabilities, ObservabilityError,
};
use serde::{Deserialize, Serialize};

use crate::server::HttpServerContext;

fn apply_obs_cors(headers: &mut HeaderMap) {
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Authorization"),
    );
}

fn json_with_cors<T: serde::Serialize>(status: StatusCode, body: T) -> Response {
    let mut resp = (status, Json(body)).into_response();
    apply_obs_cors(resp.headers_mut());
    resp
}

pub(crate) async fn cors_preflight() -> Response {
    let mut resp = StatusCode::NO_CONTENT.into_response();
    apply_obs_cors(resp.headers_mut());
    resp
}

/// `GET /metrics`
pub(crate) async fn serve_prometheus(State(ctx): State<HttpServerContext>) -> Response {
    match ctx.observability.render_prometheus() {
        Some(text) => {
            let mut resp = (StatusCode::OK, text).into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
            );
            apply_obs_cors(resp.headers_mut());
            resp
        }
        None => {
            let mut resp = (
                StatusCode::NOT_FOUND,
                "prometheus exporter is not enabled in this build",
            )
                .into_response();
            apply_obs_cors(resp.headers_mut());
            resp
        }
    }
}

#[derive(Serialize)]
struct ServerInfoResponse<'a> {
    #[serde(flatten)]
    protocols: &'a crate::config::ServerProtocolsInfo,
    capabilities: ObservabilityCapabilities,
}

/// `GET /rest/v1/server-info`
pub(crate) async fn serve_server_info(State(ctx): State<HttpServerContext>) -> Response {
    json_with_cors(
        StatusCode::OK,
        ServerInfoResponse {
            protocols: &ctx.protocols_info,
            capabilities: ctx.observability.capabilities(),
        },
    )
}

/// `GET /rest/v1/system/cpu`
pub(crate) async fn serve_system_cpu(State(ctx): State<HttpServerContext>) -> Response {
    match ctx.observability.sample_cpu() {
        Some(snap) => json_with_cors(StatusCode::OK, snap),
        None => json_with_cors(
            StatusCode::NOT_IMPLEMENTED,
            serde_json::json!({
                "enabled": false,
                "error": "cpu-stats feature is not enabled in this build",
                "hint": "cargo build --features cpu-profiling"
            }),
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct CpuProfileQueryParams {
    pub seconds: Option<u64>,
    pub hz: Option<u32>,
    pub format: Option<String>,
}

/// `GET /debug/pprof/profile?seconds=5&hz=99&format=json|svg|folded`
pub(crate) async fn serve_cpu_profile(
    State(ctx): State<HttpServerContext>,
    Query(params): Query<CpuProfileQueryParams>,
) -> Response {
    let seconds = params.seconds.unwrap_or(5).clamp(1, 60);
    let hz = params.hz.unwrap_or(99).clamp(19, 999);
    let fmt = params
        .format
        .as_deref()
        .unwrap_or("json")
        .to_ascii_lowercase();

    match ctx.observability.capture_cpu_profile(seconds, hz).await {
        Ok(report) => match fmt.as_str() {
            "svg" | "flamegraph" => {
                let body = if report.flamegraph_svg.is_empty() {
                    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"600\" height=\"80\"><rect width=\"100%\" height=\"100%\" fill=\"#09090b\"/><text x=\"20\" y=\"45\" fill=\"#a1a1aa\" font-family=\"monospace\" font-size=\"13\">0 active CPU samples captured (server idle during window)</text></svg>".to_owned()
                } else {
                    report.flamegraph_svg
                };
                let mut resp = (StatusCode::OK, body).into_response();
                resp.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("image/svg+xml; charset=utf-8"),
                );
                apply_obs_cors(resp.headers_mut());
                resp
            }
            "folded" | "collapsed" => {
                let mut resp = (StatusCode::OK, report.folded_stacks).into_response();
                resp.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; charset=utf-8"),
                );
                apply_obs_cors(resp.headers_mut());
                resp
            }
            "firefox" | "fxprof" => match report.firefox_profile {
                Some(fx_json) => json_with_cors(StatusCode::OK, fx_json),
                None => json_with_cors(
                    StatusCode::OK,
                    serde_json::json!({ "idle": true, "total_samples": 0 }),
                ),
            },
            _ => json_with_cors(StatusCode::OK, report),
        },
        Err(ObservabilityError::ProfilingDisabled) => json_with_cors(
            StatusCode::NOT_IMPLEMENTED,
            serde_json::json!({
                "enabled": false,
                "error": "cpu-profiling feature is not enabled in this build",
                "hint": "RUSTFLAGS=\"-C force-frame-pointers=yes\" cargo run --bin yam_server --features cpu-profiling -- --config config/config.example.ini"
            }),
        ),
        Err(ObservabilityError::ProfilingBusy) => json_with_cors(
            StatusCode::CONFLICT,
            serde_json::json!({
                "busy": true,
                "error": "another CPU profile capture is currently running"
            }),
        ),
        Err(err) => json_with_cors(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": err.to_string() }),
        ),
    }
}

/// `GET /rest/v1/overview`
pub(crate) async fn serve_overview(State(ctx): State<HttpServerContext>) -> Response {
    json_with_cors(StatusCode::OK, ctx.observability.overview())
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct NodeFilterParams {
    pub kind: Option<String>,
    pub include_closed: Option<bool>,
}

/// `GET /rest/v1/streams`
pub(crate) async fn list_streams(
    State(ctx): State<HttpServerContext>,
    Query(params): Query<NodeFilterParams>,
) -> Response {
    let include_closed = params.include_closed.unwrap_or(false);
    let streams = ctx.observability.list_nodes(Some("stream"), include_closed);
    json_with_cors(StatusCode::OK, streams)
}

/// `GET /rest/v1/streams/{app}/{stream}`
pub(crate) async fn get_stream(
    State(ctx): State<HttpServerContext>,
    Path((app, stream)): Path<(String, String)>,
    Query(params): Query<NodeFilterParams>,
) -> Response {
    let include_closed = params.include_closed.unwrap_or(false);
    let key = format!("{app}/{stream}");
    match ctx
        .observability
        .get_node(Some("stream"), &key, include_closed)
    {
        Some(report) => json_with_cors(StatusCode::OK, report),
        None => json_with_cors(
            StatusCode::NOT_FOUND,
            serde_json::json!({ "error": "stream not found", "stream": key }),
        ),
    }
}

/// `GET /rest/v1/sessions`
pub(crate) async fn list_sessions(
    State(ctx): State<HttpServerContext>,
    Query(params): Query<NodeFilterParams>,
) -> Response {
    let include_closed = params.include_closed.unwrap_or(false);
    let sessions = if let Some(ref kind) = params.kind {
        ctx.observability.list_nodes(Some(kind), include_closed)
    } else {
        ctx.observability
            .list_nodes(None, include_closed)
            .into_iter()
            .filter(|rep| rep.meta.kind != "stream")
            .collect()
    };
    json_with_cors(StatusCode::OK, sessions)
}

/// `GET /rest/v1/sessions/{session_id}`
pub(crate) async fn get_session(
    State(ctx): State<HttpServerContext>,
    Path(session_id): Path<String>,
    Query(params): Query<NodeFilterParams>,
) -> Response {
    // Default `include_closed = true` for single-session lookup to aid post-mortem diagnosis
    let include_closed = params.include_closed.unwrap_or(true);
    match ctx
        .observability
        .get_node(params.kind.as_deref(), &session_id, include_closed)
    {
        Some(report) if report.meta.kind != "stream" => json_with_cors(StatusCode::OK, report),
        _ => json_with_cors(
            StatusCode::NOT_FOUND,
            serde_json::json!({ "error": "session not found", "session_id": session_id }),
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct EventsQueryParams {
    pub domain: Option<String>,
    pub kind: Option<String>,
    pub node: Option<String>,
    pub stream: Option<String>,
    pub min_level: Option<String>,
    pub since_seq: Option<u64>,
    pub limit: Option<usize>,
}

fn parse_min_level(s: Option<&str>) -> Option<EventLevel> {
    s.and_then(|v| match v.to_ascii_lowercase().as_str() {
        "info" => Some(EventLevel::Info),
        "warn" | "warning" => Some(EventLevel::Warn),
        "error" | "err" => Some(EventLevel::Error),
        _ => None,
    })
}

fn event_matches_query(rec: &EventRecord, q: &EventQuery) -> bool {
    if let Some(min) = q.min_level
        && rec.level < min
    {
        return false;
    }
    if let Some(ref d) = q.domain
        && rec.domain != *d
    {
        return false;
    }
    if let Some(ref k) = q.kind
        && rec.kind != *k
    {
        return false;
    }
    if let Some(ref n) = q.node
        && rec.node.as_deref() != Some(n.as_str())
    {
        return false;
    }
    if let Some(ref s) = q.stream
        && rec.stream.as_deref() != Some(s.as_str())
    {
        return false;
    }
    if let Some(since) = q.since_seq
        && rec.seq <= since
    {
        return false;
    }
    true
}

/// `GET /rest/v1/events`
pub(crate) async fn list_events(
    State(ctx): State<HttpServerContext>,
    Query(params): Query<EventsQueryParams>,
) -> Response {
    let query = EventQuery {
        domain: params.domain,
        kind: params.kind,
        node: params.node,
        stream: params.stream,
        min_level: parse_min_level(params.min_level.as_deref()),
        since_seq: params.since_seq,
        limit: params.limit,
    };
    json_with_cors(StatusCode::OK, ctx.observability.query_events(&query))
}

/// `GET /rest/v1/events/stream` (Server-Sent Events live stream)
pub(crate) async fn stream_events(
    State(ctx): State<HttpServerContext>,
    Query(params): Query<EventsQueryParams>,
) -> Response {
    let rx = ctx.observability.subscribe_events();
    let query = EventQuery {
        domain: params.domain,
        kind: params.kind,
        node: params.node,
        stream: params.stream,
        min_level: parse_min_level(params.min_level.as_deref()),
        since_seq: params.since_seq,
        limit: params.limit,
    };

    let backlog: VecDeque<EventRecord> = if query.since_seq.is_some() {
        let mut list = ctx.observability.query_events(&query);
        // `query_events` returns newest-first; replay SSE backlog oldest-first.
        list.reverse();
        list.into()
    } else {
        VecDeque::new()
    };

    let last_replayed_seq = backlog
        .back()
        .map(|r| r.seq)
        .or(query.since_seq)
        .unwrap_or(0);

    let event_stream = stream::unfold(
        (backlog, rx, query, last_replayed_seq),
        |(mut backlog, mut rx, query, mut high_water_seq)| async move {
            if let Some(rec) = backlog.pop_front() {
                high_water_seq = high_water_seq.max(rec.seq);
                if let Ok(payload) = serde_json::to_string(&rec) {
                    let evt = SseEvent::default()
                        .event("yams_event")
                        .id(rec.seq.to_string())
                        .data(payload);
                    return Some((
                        Ok::<SseEvent, Infallible>(evt),
                        (backlog, rx, query, high_water_seq),
                    ));
                }
            }

            let rx_ref = rx.as_mut()?;
            loop {
                let rec = rx_ref.recv().await?;
                if rec.seq <= high_water_seq {
                    continue;
                }
                if !event_matches_query(&rec, &query) {
                    continue;
                }
                high_water_seq = rec.seq;
                if let Ok(payload) = serde_json::to_string(&rec) {
                    let evt = SseEvent::default()
                        .event("yams_event")
                        .id(rec.seq.to_string())
                        .data(payload);
                    return Some((Ok(evt), (backlog, rx, query, high_water_seq)));
                }
            }
        },
    );

    let sse = Sse::new(event_stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    );
    let mut resp = sse.into_response();
    apply_obs_cors(resp.headers_mut());
    resp
}

/// Domain probe for HTTP WHIP / WHEP signaling endpoints.
pub(crate) struct WebRtcSignalingObs;

impl WebRtcSignalingObs {
    pub(crate) fn on_offer_accepted(
        endpoint: &'static str,
        stream_key: &str,
        session_id: &str,
        etag: &str,
    ) {
        observability::counter!(
            "yams.webrtc.signaling_requests_total",
            "endpoint" => endpoint,
            "status" => "201"
        )
        .increment(1);
        observability::obs_event!(
            info,
            node = %session_id,
            stream = %stream_key,
            domain = "webrtc",
            kind = "signaling.offer_accepted",
            endpoint = endpoint,
            etag = %etag,
        );
    }

    pub(crate) fn on_offer_rejected(
        endpoint: &'static str,
        stream_key: &str,
        status: StatusCode,
        reason: &str,
    ) {
        observability::counter!(
            "yams.webrtc.signaling_requests_total",
            "endpoint" => endpoint,
            "status" => status.as_u16().to_string()
        )
        .increment(1);
        observability::obs_event!(
            warn,
            stream = %stream_key,
            domain = "webrtc",
            kind = "signaling.rejected",
            endpoint = endpoint,
            status = status.as_u16() as u64,
            reason = %reason,
        );
    }

    pub(crate) fn on_service_unavailable(endpoint: &'static str) {
        observability::counter!(
            "yams.webrtc.signaling_requests_total",
            "endpoint" => endpoint,
            "status" => "503"
        )
        .increment(1);
    }

    pub(crate) fn on_deleted(session_id: &str, deleted: bool) {
        if deleted {
            observability::counter!(
                "yams.webrtc.signaling_requests_total",
                "endpoint" => "delete",
                "status" => "200"
            )
            .increment(1);
            observability::obs_event!(
                info,
                node = %session_id,
                domain = "webrtc",
                kind = "signaling.deleted",
            );
        } else {
            observability::counter!(
                "yams.webrtc.signaling_requests_total",
                "endpoint" => "delete",
                "status" => "404"
            )
            .increment(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use observability::ObservabilityHub;
    use server_utils::service_bus::ServiceBus;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpStream,
        sync::mpsc,
    };
    use tracing_subscriber::layer::SubscriberExt;

    use crate::{
        config::{HttpServerConfig, ProtocolEndpointInfo, ServerProtocolsInfo},
        server::HttpServer,
    };

    #[tokio::test]
    async fn server_info_and_sse_event_stream_work() {
        let (hub, layer) = ObservabilityHub::with_defaults();
        let subscriber = tracing_subscriber::registry().with(layer);
        let _guard = tracing::subscriber::set_default(subscriber);

        let (sc_tx, _sc_rx) = mpsc::unbounded_channel();
        let cfg = HttpServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            workers: 1,
        };
        let info = ServerProtocolsInfo {
            version: "0.1.0".to_owned(),
            http: ProtocolEndpointInfo {
                enabled: true,
                port: 8000,
            },
            rtmp: ProtocolEndpointInfo {
                enabled: true,
                port: 1935,
            },
            rtsp: ProtocolEndpointInfo {
                enabled: true,
                port: 8554,
            },
            webrtc_udp: ProtocolEndpointInfo {
                enabled: true,
                port: 8000,
            },
            monitoring: None,
        };
        let server = HttpServer::new(cfg, sc_tx, ServiceBus::new())
            .with_protocols_info(info)
            .with_observability(hub);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = server.serve_with_listener(listener).await;
        });

        // 1. Verify GET /rest/v1/server-info
        let mut sock = TcpStream::connect(addr).await.unwrap();
        sock.write_all(
            b"GET /rest/v1/server-info HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        let mut raw = String::new();
        sock.read_to_string(&mut raw).await.unwrap();
        assert!(raw.contains("200 OK"), "unexpected response: {raw}");
        assert!(raw.contains("\"port\":1935"));
        assert!(raw.contains("\"port\":8554"));

        // 2. Verify GET /rest/v1/events/stream?stream=live/cam1 SSE push
        let sse_sock = TcpStream::connect(addr).await.unwrap();
        let (rd, mut wr) = sse_sock.into_split();
        wr.write_all(
            b"GET /rest/v1/events/stream?stream=live/cam1 HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\n",
        )
        .await
        .unwrap();

        let mut reader = BufReader::new(rd);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).await.unwrap();
        assert!(status_line.contains("200 OK"), "status: {status_line}");

        // Read until end of HTTP headers
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }

        // Emit an unrelated stream event (should be filtered out) and a matching stream event
        observability::obs_event!(
            info,
            stream = "live/other",
            domain = "rtmp",
            kind = "rtmp.publish_started",
        );
        observability::obs_event!(
            info,
            stream = "live/cam1",
            domain = "rtmp",
            kind = "rtmp.publish_started",
        );

        let mut sse_chunk = String::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.unwrap();
                if n == 0 {
                    break;
                }
                sse_chunk.push_str(&line);
                if sse_chunk.contains("rtmp.publish_started") {
                    break;
                }
            }
        })
        .await
        .expect("timed out waiting for SSE event");

        assert!(sse_chunk.contains("event: yams_event"));
        assert!(sse_chunk.contains("\"stream\":\"live/cam1\""));
        assert!(!sse_chunk.contains("live/other"));
    }
}
