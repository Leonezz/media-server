//! Bound the serialized response, independently of the directory read and
//! of transport queuing. All listeners clone the same endpoint and budget.
use std::{
    io::{self, Write},
    sync::Arc,
};

use axum::body::Bytes;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use yams_diagnostics::ResultExt;

use super::{NodeEndpoint, NodeError, NodeSnapshot};

const SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;
const INITIAL_BYTES: u32 = 4096;

#[derive(Clone)]
pub(super) struct Budget(Arc<Semaphore>);

impl Default for Budget {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(SNAPSHOT_BYTES)))
    }
}

pub(super) enum Format {
    Json,
    Event,
}

impl NodeEndpoint {
    pub(crate) async fn snapshot_json(&self) -> Result<Bytes, NodeError> {
        let buffer = self.snapshots.reserve()?;
        buffer.encode(&self.snapshot().await?, Format::Json)
    }
}

impl Budget {
    pub(super) fn reserve(&self) -> Result<Buffer, NodeError> {
        let permit = self
            .0
            .clone()
            .try_acquire_many_owned(INITIAL_BYTES)
            .at(NodeError::SnapshotBudget)?;
        Ok(Buffer {
            bytes: Vec::with_capacity(permit.num_permits()),
            permit,
        })
    }
}

pub(super) struct Buffer {
    bytes: Vec<u8>,
    permit: OwnedSemaphorePermit,
}

impl Buffer {
    pub(super) fn encode(
        mut self,
        state: &NodeSnapshot,
        format: Format,
    ) -> Result<Bytes, NodeError> {
        // Compact JSON escapes CR and LF in strings. Keep the SSE envelope
        // in this same allocation so the initial event is charged exactly once.
        if matches!(format, Format::Event) {
            self.write_all(b"event: snapshot\ndata: ")
                .at(NodeError::SnapshotBudget)?;
        }
        let result = serde_json::to_writer(&mut self, state);
        if result
            .as_ref()
            .is_err_and(|e| e.io_error_kind() == Some(io::ErrorKind::WouldBlock))
        {
            result.at(NodeError::SnapshotBudget)?;
        } else {
            result.at(NodeError::Encode)?;
        }
        if matches!(format, Format::Event) {
            self.write_all(b"\n\n").at(NodeError::SnapshotBudget)?;
        }
        Ok(Bytes::from_owner(self))
    }
}

impl AsRef<[u8]> for Buffer {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Write for Buffer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let charged = self.permit.num_permits();
        let needed = self.bytes.len().saturating_add(data.len());
        if needed > charged {
            // Charge allocated capacity, including unused space. Never grow
            // first and attempt to recover the budget after serialization.
            let capacity = needed
                .checked_next_power_of_two()
                .ok_or(io::ErrorKind::OutOfMemory)?;
            let extra =
                u32::try_from(capacity - charged).map_err(|_| io::ErrorKind::OutOfMemory)?;
            let permit = self
                .permit
                .semaphore()
                .clone()
                .try_acquire_many_owned(extra)
                .map_err(|error| io::Error::new(io::ErrorKind::WouldBlock, error))?;
            self.permit.merge(permit);
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error))?;
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::Body,
        http::{Method, StatusCode, header},
        response::Response,
    };
    use http_body_util::BodyExt;
    use server_utils::auth::AdmissionService;
    use stream_center::{events::PublishRequest, stream_source::PublishProtocol};
    use stream_types::StreamIdentifier;
    use tokio_util::sync::CancellationToken;
    use tower::ServiceExt;

    use crate::{
        routes::{
            NODE_PATH, NODE_WATCH_PATH,
            tests::{node::context, request},
        },
        server::{Capacity, HttpServer, NODE_WATCH_LIMIT},
    };

    async fn get(app: &Router, path: &str) -> Response {
        app.clone()
            .oneshot(request(Method::GET, path, Body::empty()))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn snapshot_budget_follows_the_last_data_slice_across_listeners_and_watch_bootstrap() {
        let (mut center, mut ctx) = context(AdmissionService::local_development()).await;
        let capacity = Capacity::new(1, 1);
        let budget = Arc::new(Semaphore::new(2 * INITIAL_BYTES as usize));
        ctx.node.as_mut().unwrap().snapshots = Budget(budget.clone());
        let http = HttpServer::build_router_with_capacity(ctx.clone(), capacity.clone());
        let https = HttpServer::build_router_with_capacity(ctx, capacity.clone());
        let stop = CancellationToken::new();
        let check = async {
            let response = get(&http, NODE_PATH).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            let bytes = response
                .into_body()
                .frame()
                .await
                .unwrap()
                .unwrap()
                .into_data()
                .unwrap();
            let last_slice = bytes.slice(1..2);
            let mut live = get(&https, NODE_WATCH_PATH).await.into_body();
            let first = live.frame().await.unwrap().unwrap().into_data().unwrap();
            assert_eq!(
                first
                    .strip_prefix(b"event: snapshot\ndata: ")
                    .unwrap()
                    .strip_suffix(b"\n\n")
                    .unwrap(),
                bytes.as_ref()
            );
            drop(bytes);
            assert_eq!(budget.available_permits(), 0);
            for path in [NODE_PATH, NODE_WATCH_PATH] {
                assert_eq!(
                    get(&http, path).await.status(),
                    StatusCode::SERVICE_UNAVAILABLE
                );
            }
            assert_eq!(capacity.available_node_watches(), NODE_WATCH_LIMIT - 1);
            assert_eq!(get(&https, "/rest/v1/hello").await.status(), StatusCode::OK);
            drop(last_slice);
            let unread = get(&https, NODE_PATH).await;
            assert_eq!(unread.status(), StatusCode::OK);
            assert_eq!(budget.available_permits(), 0);
            drop((first, unread));
            // The live receiver does not retain the consumed snapshot.
            assert_eq!(budget.available_permits(), 2 * INITIAL_BYTES as usize);
            assert!(
                live.frame()
                    .await
                    .unwrap()
                    .unwrap()
                    .into_data()
                    .unwrap()
                    .starts_with(b"event: synced")
            );
            drop(live);
            assert_eq!(capacity.available_node_watches(), NODE_WATCH_LIMIT);
            stop.cancel();
        };
        let (_, exit) = tokio::join!(check, center.run_until(stop.cancelled()));
        exit.unwrap();
    }

    #[tokio::test]
    async fn refused_growth_returns_all_partial_charges_and_unsubscribes_before_headers() {
        let (mut center, mut ctx) = context(AdmissionService::local_development()).await;
        let handle = center.handle();
        let endpoint = ctx.node.as_mut().unwrap();
        let events = endpoint.events.upgrade().unwrap();
        let limit = 2 * INITIAL_BYTES as usize;
        let pool = Arc::new(Semaphore::new(limit));
        endpoint.snapshots = Budget(pool.clone());
        let app = HttpServer::build_router(ctx);
        let stop = CancellationToken::new();
        let check = async {
            let mut request = PublishRequest::new(
                PublishProtocol::RTMP,
                StreamIdentifier::new("live".into(), "camera".into()).unwrap(),
            );
            request.track_ids.simulcast_rids = (0..32).map(|n| format!("rid{n:0253}")).collect();
            let publication = handle.publish(request).await.unwrap();
            for path in [NODE_PATH, NODE_WATCH_PATH] {
                assert_eq!(
                    get(&app, path).await.status(),
                    StatusCode::SERVICE_UNAVAILABLE
                );
                assert_eq!(pool.available_permits(), limit);
                assert_eq!(events.receiver_count(), 0);
            }
            // The same directory now fits. The enlarged allocation stays
            // charged until the last copy of its frame has been released.
            pool.add_permits(limit);
            let mut body = get(&app, NODE_PATH).await.into_body();
            let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
            assert!(frame.len() > limit);
            assert_eq!(pool.available_permits(), 0);
            drop(frame);
            assert_eq!(pool.available_permits(), 2 * limit);
            publication.close().await.unwrap();
            assert_eq!(get(&app, NODE_PATH).await.status(), StatusCode::OK);
            stop.cancel();
        };
        let (_, exit) = tokio::join!(check, center.run_until(stop.cancelled()));
        exit.unwrap();
    }
}
