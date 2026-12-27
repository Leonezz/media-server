//! Node-wide authorization, expiry and long-response quotas live in the
//! management and request layers, including for HTTP/3.
use std::time::Duration;

use axum::{
    Json,
    extract::State,
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response, Sse, sse::KeepAlive},
};

use crate::{
    node::{NodeEndpoint, NodeError},
    server::HttpServerContext,
};

const NO_STORE: [(header::HeaderName, &str); 1] = [(header::CACHE_CONTROL, "no-store")];

fn endpoint(ctx: HttpServerContext, uri: Uri) -> Result<NodeEndpoint, StatusCode> {
    if uri.query().is_some_and(|query| !query.is_empty()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    ctx.node.ok_or(StatusCode::NOT_FOUND)
}

pub(crate) async fn snapshot(
    State(ctx): State<HttpServerContext>,
    uri: Uri,
) -> Result<Response, StatusCode> {
    let state = endpoint(ctx, uri)?
        .snapshot()
        .await
        .map_err(NodeError::report)?;
    Ok((NO_STORE, Json(state)).into_response())
}

pub(crate) async fn watch(
    State(ctx): State<HttpServerContext>,
    uri: Uri,
) -> Result<Response, StatusCode> {
    let stream = endpoint(ctx, uri)?
        .watch()
        .await
        .map_err(NodeError::report)?;
    let response = Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(2)));
    Ok((NO_STORE, response).into_response())
}
