use std::{convert::Infallible, time::Duration};

use axum::Extension;
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
};
use futures::stream;
use observability::EventQuery;
use server_utils::auth::AccessScope;

use super::{apply_obs_cors, json_with_cors};
use crate::server::HttpServerContext;

pub(crate) async fn list_events(
    State(ctx): State<HttpServerContext>,
    Extension(scope): Extension<AccessScope>,
    Query(mut query): Query<EventQuery>,
) -> Response {
    if !super::narrow_instance(&mut query.instance_id, &scope) {
        return StatusCode::FORBIDDEN.into_response();
    }
    query.access_scope = scope.partition;
    json_with_cors(StatusCode::OK, ctx.observability.read_events(&query))
}

pub(crate) async fn stream_events(
    State(ctx): State<HttpServerContext>,
    Extension(scope): Extension<AccessScope>,
    Query(mut query): Query<EventQuery>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !super::narrow_instance(&mut query.instance_id, &scope) {
        return StatusCode::FORBIDDEN.into_response();
    }
    query.access_scope = scope.partition;
    if let Some(cursor) = headers.get("last-event-id").and_then(|v| v.to_str().ok()) {
        query.cursor = Some(cursor.to_owned());
    }
    let Some(rx) = ctx.observability.subscribe_events(query) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let event_stream = stream::unfold(rx, |mut rx| async move {
        let page = rx.recv().await?;
        let event = SseEvent::default()
            .event("yams_event")
            .id(&page.cursor)
            .json_data(&page)
            .ok()?;
        Some((Ok::<_, Infallible>(event), rx))
    });

    let sse = Sse::new(event_stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    );
    let mut resp = sse.into_response();
    apply_obs_cors(resp.headers_mut());
    resp
}
