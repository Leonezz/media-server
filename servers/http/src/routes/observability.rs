//! HTTP observability & runtime introspection endpoints:
//! - `GET /metrics` (Prometheus OpenMetrics text)
//! - `GET /rest/v1/overview`
//! - `GET /rest/v1/streams` & `GET /rest/v1/streams/{app}/{stream}`
//! - `GET /rest/v1/sessions` & `GET /rest/v1/sessions/{session_id}`
//! - `GET /rest/v1/events`

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use observability::{EventLevel, EventQuery};
use serde::Deserialize;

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

/// `GET /rest/v1/events`
pub(crate) async fn list_events(
    State(ctx): State<HttpServerContext>,
    Query(params): Query<EventsQueryParams>,
) -> Response {
    let min_level =
        params
            .min_level
            .as_deref()
            .and_then(|s| match s.to_ascii_lowercase().as_str() {
                "info" => Some(EventLevel::Info),
                "warn" | "warning" => Some(EventLevel::Warn),
                "error" | "err" => Some(EventLevel::Error),
                _ => None,
            });
    let query = EventQuery {
        domain: params.domain,
        kind: params.kind,
        node: params.node,
        stream: params.stream,
        min_level,
        since_seq: params.since_seq,
        limit: params.limit,
    };
    json_with_cors(StatusCode::OK, ctx.observability.query_events(&query))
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
