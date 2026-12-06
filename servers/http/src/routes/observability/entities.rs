use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::Response,
};
use serde::Deserialize;

use crate::server::HttpServerContext;

use super::json_with_cors;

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
