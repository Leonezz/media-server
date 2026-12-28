//! One bounded directory. A complete report replaces one instance atomically;
//! clients can read a point-in-time snapshot without holding a lock during I/O.

use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use tokio::{
    sync::{Mutex, MutexGuard},
    time::Instant,
};
use uuid::Uuid;

use cluster_types::{
    HttpMedia, MAX_STREAMS, NODE_TTL, NodeReport, Protocol, Protocols, Resolution, ResolveRequest,
    Stream,
};
use stream_types::StreamIdentifier;

use super::error::{SchedulerError, SchedulerResult};

// In addition to the HTTP byte limits, bound retained state and diagnostic lists.
pub(super) const MAX_NODES: usize = 64;

pub(super) struct Node {
    pub id: Uuid,
    pub ip: IpAddr,
    pub protocols: Protocols,
    pub http_media: HttpMedia,
    pub streams: Vec<Stream>,
    seen: Instant,
}

#[derive(Default)]
pub(super) struct Registry {
    nodes: Mutex<Vec<Arc<Node>>>,
}

impl Registry {
    // Every read and write enforces the same deadline, even after a long idle.
    // No background reaper or per-instance timer is needed.
    async fn live(&self) -> MutexGuard<'_, Vec<Arc<Node>>> {
        let mut nodes = self.nodes.lock().await;
        let now = Instant::now();
        nodes.retain(|node| {
            let live = now.duration_since(node.seen) < NODE_TTL;
            if !live {
                tracing::info!(operation = "scheduler.expire", instance_id = %node.id, "Node report expired");
            }
            live
        });
        nodes
    }

    pub async fn snapshot(&self) -> Vec<Arc<Node>> {
        self.live().await.clone()
    }

    pub async fn report(&self, id: Uuid, ip: IpAddr, report: NodeReport) -> SchedulerResult<()> {
        if id.is_nil() {
            return Err(SchedulerError::InvalidRequest);
        }
        if let NodeReport::Ready {
            protocols,
            http_media,
            streams,
        } = &report
        {
            if streams.len() > MAX_STREAMS {
                return Err(SchedulerError::Busy);
            }
            let mut keys = HashSet::with_capacity(streams.len());
            let valid_http = http_media.playback.is_empty()
                || (protocols.http.port().is_some() && http_media.playback == [Protocol::HttpFlv]);
            if !valid_http || streams.iter().any(|stream| !keys.insert(&stream.key)) {
                return Err(SchedulerError::InvalidRequest);
            }
        }
        let mut nodes = self.live().await;
        let existing = nodes.iter().position(|node| node.id == id);
        if existing.is_some_and(|i| nodes[i].ip != ip) {
            return Err(SchedulerError::AddressConflict);
        }
        let NodeReport::Ready {
            protocols,
            http_media,
            streams,
        } = report
        else {
            if let Some(i) = existing {
                nodes.remove(i);
                tracing::info!(operation = "scheduler.withdraw", instance_id = %id, "Node withdrawn");
            }
            return Ok(());
        };
        let other_streams: usize = nodes
            .iter()
            .filter(|node| node.id != id)
            .map(|node| node.streams.len())
            .sum();
        if (existing.is_none() && nodes.len() >= MAX_NODES)
            || other_streams + streams.len() > MAX_STREAMS
        {
            return Err(SchedulerError::Busy);
        }
        let node = Arc::new(Node {
            id,
            ip,
            protocols,
            http_media,
            streams,
            seen: Instant::now(),
        });
        if let Some(i) = existing {
            nodes[i] = node;
        } else {
            tracing::info!(operation = "scheduler.register", instance_id = %id, "Node registered");
            nodes.push(node);
        }
        Ok(())
    }

    pub async fn publish(&self, request: ResolveRequest) -> SchedulerResult<Resolution> {
        if request.protocol != Protocol::Rtmp {
            return Err(SchedulerError::UnsupportedProtocol);
        }
        let nodes = self.live().await;
        if nodes
            .iter()
            .any(|node| node.streams.iter().any(|s| s.key == request.key))
        {
            return Err(SchedulerError::PublicationConflict);
        }
        let (_, endpoint) = nodes
            .iter()
            .filter_map(|node| {
                let port = node.protocols.rtmp.port()?;
                Some((node.streams.len(), SocketAddr::new(node.ip, port)))
            })
            .min_by_key(|&(load, _)| load)
            .ok_or(SchedulerError::NoEligibleNode)?;
        Ok(resolve(endpoint, Protocol::Rtmp, &request.key))
    }

    pub async fn playback(&self, request: ResolveRequest) -> SchedulerResult<Resolution> {
        if request.protocol != Protocol::HttpFlv {
            return Err(SchedulerError::UnsupportedProtocol);
        }
        let mut nodes = self.live().await;
        let mut missing = SchedulerError::StreamNotFound;
        for (i, node) in nodes.iter().enumerate() {
            let Some(stream) = node.streams.iter().find(|s| s.key == request.key) else {
                continue;
            };
            if !stream.ready {
                if matches!(missing, SchedulerError::StreamNotFound) {
                    missing = SchedulerError::StreamNotReady;
                }
                continue;
            }
            let Some(port) = node
                .protocols
                .http
                .port()
                .filter(|_| node.http_media.playback.contains(&Protocol::HttpFlv))
            else {
                missing = SchedulerError::NoEligibleNode;
                continue;
            };
            let endpoint = SocketAddr::new(node.ip, port);
            // Rotate the selected node behind its peers. A heartbeat replaces
            // its slot in place, preserving fairness without a per-viewer cursor.
            nodes.rotate_left(i + 1);
            return Ok(resolve(endpoint, Protocol::HttpFlv, &request.key));
        }
        Err(missing)
    }
}

fn resolve(endpoint: SocketAddr, protocol: Protocol, key: &StreamIdentifier) -> Resolution {
    // The input is a decoded logical stream name. Keep only RFC 3986 unreserved
    // characters; a literal '%' must survive exactly one decode at the node.
    const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    let app = utf8_percent_encode(key.app(), SEGMENT);
    let url = match protocol {
        Protocol::Rtmp => {
            // FFmpeg treats a literal .flv suffix as a file extension and
            // strips it before PUBLISH. Preserve the logical name on the wire.
            const RTMP_STREAM: &AsciiSet = &SEGMENT.add(b'.');
            let stream = utf8_percent_encode(key.stream_name(), RTMP_STREAM);
            format!("rtmp://{endpoint}/{app}/{stream}")
        }
        Protocol::HttpFlv => {
            let stream = utf8_percent_encode(key.stream_name(), SEGMENT);
            format!("http://{endpoint}/live_stream/v1/{app}/{stream}.flv")
        }
    };
    Resolution { url }
}
