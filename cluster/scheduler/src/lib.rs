//! In-memory scheduling for a trusted, directly connected test network.
//! The caller owns the listener and shutdown. A resolution is advisory:
//! the media server retains admission and publication ownership.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{
        ConnectInfo, DefaultBodyLimit, Path, Request, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use serde::Serialize;
use tokio::{sync::Semaphore, time::timeout};
use uuid::Uuid;

use cluster_types::{
    HttpMedia, NodeReport, Protocols, REPORT_LIMIT, Resolution, ResolveRequest, Stream,
};

use self::{
    directory::Registry,
    error::{SchedulerError, SchedulerResult},
};

mod directory;
mod error;
#[cfg(test)]
mod tests;

const MAX_REQUESTS: usize = 16;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_RESOLVE_BYTES: usize = 16 * 1024;

/// Serve with `into_make_service_with_connect_info::<SocketAddr>()`.
/// Only the TCP peer can advertise its media ports, never a forwarded header.
pub fn router() -> Router {
    Router::new()
        .route(
            "/v1/nodes/{instance_id}",
            put(report).layer(DefaultBodyLimit::max(REPORT_LIMIT)),
        )
        .route("/v1/nodes", get(nodes))
        .route("/v1/streams", get(streams))
        .route(
            "/v1/publish/resolve",
            post(publish).layer(DefaultBodyLimit::max(MAX_RESOLVE_BYTES)),
        )
        .route(
            "/v1/playback/resolve",
            post(playback).layer(DefaultBodyLimit::max(MAX_RESOLVE_BYTES)),
        )
        .layer(middleware::from_fn_with_state(
            Arc::new(Semaphore::new(MAX_REQUESTS)),
            bounded,
        ))
        .with_state(Arc::new(Registry::default()))
}

async fn bounded(State(slots): State<Arc<Semaphore>>, req: Request, next: Next) -> Response {
    let mut response = if req.uri().query().is_some()
        || req
            .headers()
            .get_all(header::CONTENT_TYPE)
            .iter()
            .nth(1)
            .is_some()
    {
        SchedulerError::InvalidRequest.into_response()
    } else if let Ok(_permit) = slots.try_acquire() {
        match timeout(REQUEST_TIMEOUT, next.run(req)).await {
            Ok(response) => response,
            Err(error) => SchedulerError::from(error).into_response(),
        }
    } else {
        SchedulerError::Busy.into_response()
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

type Payload<T> = Result<Json<T>, JsonRejection>;

async fn report(
    State(registry): State<Arc<Registry>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    instance: Result<Path<Uuid>, PathRejection>,
    body: Payload<NodeReport>,
) -> SchedulerResult<StatusCode> {
    registry
        .report(instance?.0, peer.ip().to_canonical(), body?.0)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn publish(
    State(registry): State<Arc<Registry>>,
    body: Payload<ResolveRequest>,
) -> SchedulerResult<Json<Resolution>> {
    registry.publish(body?.0).await.map(Json)
}

async fn playback(
    State(registry): State<Arc<Registry>>,
    body: Payload<ResolveRequest>,
) -> SchedulerResult<Json<Resolution>> {
    registry.playback(body?.0).await.map(Json)
}

async fn nodes(State(registry): State<Arc<Registry>>) -> Response {
    #[derive(Serialize)]
    struct NodeSummary<'a> {
        instance_id: Uuid,
        ip: IpAddr,
        protocols: &'a Protocols,
        http_media: &'a HttpMedia,
        stream_count: usize,
    }
    #[derive(Serialize)]
    struct Nodes<'a> {
        nodes: Vec<NodeSummary<'a>>,
    }

    let snapshot = registry.snapshot().await;
    Json(Nodes {
        nodes: snapshot
            .iter()
            .map(|node| NodeSummary {
                instance_id: node.id,
                ip: node.ip,
                protocols: &node.protocols,
                http_media: &node.http_media,
                stream_count: node.streams.len(),
            })
            .collect(),
    })
    .into_response()
}

async fn streams(State(registry): State<Arc<Registry>>) -> Response {
    #[derive(Serialize)]
    struct Entry<'a> {
        instance_id: Uuid,
        #[serde(flatten)]
        stream: &'a Stream,
    }
    #[derive(Serialize)]
    struct Streams<'a> {
        streams: Vec<Entry<'a>>,
    }

    let snapshot = registry.snapshot().await;
    Json(Streams {
        streams: snapshot
            .iter()
            .flat_map(|node| {
                node.streams.iter().map(|stream| Entry {
                    instance_id: node.id,
                    stream,
                })
            })
            .collect(),
    })
    .into_response()
}
