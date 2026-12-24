use axum::{
    Extension,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use crate::server::HttpServerContext;

use super::json_response;

/// `GET /rest/v1/relays` is a node-wide management action. Instance-only
/// grants are rejected during admission. Reading never starts a relay.
pub(crate) async fn list_relays(
    State(ctx): State<HttpServerContext>,
    uri: axum::http::Uri,
) -> Response {
    if uri.query().is_some_and(|query| !query.is_empty()) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let jobs = ctx.relay_status_getter.map_or_else(Vec::new, |get| get());
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        axum::Json(jobs),
    )
        .into_response()
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct NodeFilterParams {
    pub kind: Option<String>,
    pub instance_id: Option<String>,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
    pub include_closed: Option<bool>,
}

impl NodeFilterParams {
    fn page(
        &self,
        ctx: &HttpServerContext,
        kind: Option<&str>,
        exclude: Option<&str>,
    ) -> Vec<observability::NodeReport> {
        let include_closed = self.include_closed.unwrap_or(false);
        let offset = self.offset.unwrap_or(0);
        let limit = self.limit.unwrap_or(200);
        if let Some(id) = &self.instance_id {
            if offset != 0 || limit == 0 {
                return Vec::new();
            }
            return ctx
                .observability
                .get_instance(id)
                .filter(|r| {
                    kind.is_none_or(|k| k == r.meta.kind)
                        && exclude != Some(r.meta.kind.as_str())
                        && (include_closed || r.lifecycle == observability::NodeLifecycle::Active)
                })
                .into_iter()
                .collect();
        }
        ctx.observability
            .list_page(kind, include_closed, offset, limit, exclude)
    }
    fn lookup(
        &self,
        ctx: &HttpServerContext,
        kind: Option<&str>,
        key: &str,
        include_closed: bool,
    ) -> Option<observability::NodeReport> {
        match &self.instance_id {
            Some(id) => ctx.observability.get_instance(id).filter(|r| {
                r.meta.key == key
                    && kind.is_none_or(|k| k == r.meta.kind)
                    && (include_closed || r.lifecycle == observability::NodeLifecycle::Active)
            }),
            None => ctx.observability.get_node(kind, key, include_closed),
        }
    }
}

pub(crate) async fn list_streams(
    State(ctx): State<HttpServerContext>,
    Extension(scope): Extension<server_utils::auth::AccessScope>,
    Query(mut params): Query<NodeFilterParams>,
) -> Response {
    if !super::narrow_instance(&mut params.instance_id, &scope) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let streams = params.page(&ctx, Some("stream"), None);
    json_response(StatusCode::OK, streams)
}

/// `GET /rest/v1/streams/{app}/{stream}`
pub(crate) async fn get_stream(
    State(ctx): State<HttpServerContext>,
    Path((app, stream)): Path<(String, String)>,
    Extension(scope): Extension<server_utils::auth::AccessScope>,
    Query(mut params): Query<NodeFilterParams>,
) -> Response {
    if !super::narrow_instance(&mut params.instance_id, &scope) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let include_closed = params.include_closed.unwrap_or(false);
    let key = format!("{app}/{stream}");
    match params.lookup(&ctx, Some("stream"), &key, include_closed) {
        Some(report) => json_response(StatusCode::OK, report),
        None => json_response(
            StatusCode::NOT_FOUND,
            serde_json::json!({ "error": "stream not found", "stream": key }),
        ),
    }
}

/// `GET /rest/v1/sessions`
pub(crate) async fn list_sessions(
    State(ctx): State<HttpServerContext>,
    Extension(scope): Extension<server_utils::auth::AccessScope>,
    Query(mut params): Query<NodeFilterParams>,
) -> Response {
    if !super::narrow_instance(&mut params.instance_id, &scope) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let sessions = params.page(&ctx, params.kind.as_deref(), Some("stream"));
    json_response(StatusCode::OK, sessions)
}

/// `GET /rest/v1/sessions/{session_id}`
pub(crate) async fn get_session(
    State(ctx): State<HttpServerContext>,
    Path(session_id): Path<String>,
    Extension(scope): Extension<server_utils::auth::AccessScope>,
    Query(mut params): Query<NodeFilterParams>,
) -> Response {
    if !super::narrow_instance(&mut params.instance_id, &scope) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let include_closed = params.include_closed.unwrap_or(true);
    match params.lookup(&ctx, params.kind.as_deref(), &session_id, include_closed) {
        Some(report) if report.meta.kind != "stream" => json_response(StatusCode::OK, report),
        _ => json_response(
            StatusCode::NOT_FOUND,
            serde_json::json!({ "error": "session not found", "session_id": session_id }),
        ),
    }
}
