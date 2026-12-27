//! Read-only node state supplied by the host. HTTP owns its live feed and
//! recovery policy. No client, Relay controller or observation hub is needed.
use std::{sync::Arc, time::Duration};

use axum::http::StatusCode;
use media_event_dispatch::Reporter;
use media_events::{
    MediaEvent, PublicationInfo, ServerInfo, ServerState, StreamCapacity, Versioned, relay,
};
use stream_center::{errors::StreamCenterError, stream_center::StreamCenterReader};
use tokio::{sync::broadcast, time::timeout};
use yams_diagnostics::{Diagnostic, log_failure, reason, with_context};

mod json;
mod snapshot;
mod watch;

/// Host-owned state. Each read returns an owned projection and releases
/// its owner's guards before the next read or any response I/O.
pub trait NodeReader: Send + Sync {
    /// None if an owner has gone away without a terminal state.
    fn server(&self) -> Option<ServerInfo>;
    fn streams(&self) -> &StreamCenterReader;
    /// None means that Relay is not installed.
    fn relays(&self) -> Option<Versioned<Vec<NodeJob>>> {
        None
    }
}

pub struct NodeJob {
    pub job: relay::Job,
    pub state: Versioned<relay::State>,
}

pub(crate) struct NodeSnapshot {
    pub server: ServerInfo,
    pub publications: Versioned<Vec<PublicationInfo>>,
    pub relays: Option<Versioned<Vec<NodeJob>>>,
    pub capacity: StreamCapacity,
}

impl serde::Serialize for NodeSnapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        json::snapshot(self).serialize(serializer)
    }
}

// Bounded across listeners. A new receiver sees no history.
const WATCH_CAPACITY: usize = 512;
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Register before cloning the reporter into the server and media owners.
#[must_use]
pub struct NodeEvents(broadcast::WeakSender<Arc<MediaEvent>>);

impl NodeEvents {
    pub fn register(reporter: &mut Reporter) -> Self {
        let events = broadcast::Sender::new(WATCH_CAPACITY);
        let feed = Self(events.downgrade());
        reporter.attach_live(events);
        feed
    }

    /// Finish assembly once the listeners and job registry exist.
    pub fn endpoint(self, reader: impl NodeReader + 'static) -> NodeEndpoint {
        NodeEndpoint {
            reader: Arc::new(reader),
            events: self.0,
            snapshots: snapshot::Budget::default(),
        }
    }
}

#[derive(Clone)]
pub struct NodeEndpoint {
    reader: Arc<dyn NodeReader>,
    events: broadcast::WeakSender<Arc<MediaEvent>>,
    snapshots: snapshot::Budget,
}

impl NodeEndpoint {
    fn ready(&self) -> Result<ServerInfo, NodeError> {
        self.reader
            .server()
            .filter(|server| server.state.value == ServerState::Ready)
            .ok_or(NodeError::Unavailable)
    }

    async fn snapshot(&self) -> Result<NodeSnapshot, NodeError> {
        timeout(READ_TIMEOUT, async {
            let streams = self.reader.streams();
            let publications = streams.publications().await?;
            let capacity = streams.capacity().await?;
            let relays = self.reader.relays();
            let server = self.ready()?;
            Ok(NodeSnapshot {
                server,
                publications,
                relays,
                capacity,
            })
        })
        .await?
    }
}

#[with_context]
#[derive(thiserror::Error)]
pub(crate) enum NodeError {
    #[error("node state is unavailable")]
    Unavailable,
    #[error("node state read failed")]
    Read(#[from] StreamCenterError),
    #[context(from = tokio::time::error::Elapsed)]
    #[error("node state read timed out")]
    Timeout,
    #[error("node watch lost {0} changes")]
    Gap(u64),
    #[error("node state revision exhausted")]
    Saturated,
    #[context]
    #[error("node snapshot response byte budget exhausted")]
    SnapshotBudget,
    #[context(from = axum::Error)]
    #[error("node event encoding failed")]
    Encode,
}

impl std::fmt::Debug for NodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl NodeError {
    pub(crate) fn report(self) -> StatusCode {
        let reason = match &self {
            Self::Unavailable => reason!("node.unavailable"),
            Self::Read(error) => error.reason(),
            Self::Timeout(error) => error.diagnostic_or("node.timeout"),
            Self::Gap(lost) => reason!("node.watch_lagged", lost = *lost),
            Self::Saturated => reason!("node.revision_exhausted"),
            Self::SnapshotBudget(error) => error.diagnostic_or("node.snapshot_budget"),
            Self::Encode(error) => error.diagnostic_or("node.encode"),
        };
        log_failure!(
            WARN,
            "http.node",
            &self,
            reason,
            "Node state delivery failed"
        );
        match self {
            Self::Encode(_) => StatusCode::INTERNAL_SERVER_ERROR,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}
