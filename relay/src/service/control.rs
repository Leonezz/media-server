//! The owner serializes mutations. The public handle never carries addresses.
use std::{sync::Arc, time::Duration};

use media_events::Versioned;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    time::{Instant, timeout_at},
};
use uuid::Uuid;
use yams_diagnostics::{Diagnostic, Reason, reason};

use super::JobMonitor;
use crate::{PlanError, plan::validate_id};

const COMMANDS: usize = 64;
const CLEANUPS: usize = 16;
const MAX_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("relay plan rejected the request")]
    Plan(#[from] PlanError),
    #[error("unknown relay template")]
    UnknownTemplate,
    #[error("unknown relay job")]
    NotFound,
    #[error("relay job ID already belongs to another route")]
    Conflict,
    #[error("relay job revision changed")]
    Stale,
    #[error("operation is owned by configured relay policy")]
    Configured,
    #[error("relay job is being released")]
    Releasing,
    #[error("relay release could not be confirmed")]
    Unconfirmed,
    #[error("relay command capacity exhausted")]
    Busy,
    #[error("relay owner is closed")]
    Closed,
    #[error("relay command expired before execution")]
    Expired,
    #[error("relay command submitted but outcome unknown")]
    OutcomeUnknown,
}

impl Diagnostic for ControlError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Plan(e) => return e.diagnostic(),
            Self::UnknownTemplate => reason!("relay.unknown_template"),
            Self::NotFound => reason!("relay.not_found"),
            Self::Conflict => reason!("relay.conflict"),
            Self::Stale => reason!("relay.stale_revision"),
            Self::Configured => reason!("relay.configured"),
            Self::Releasing => reason!("relay.releasing"),
            Self::Unconfirmed => reason!("relay.release_unconfirmed"),
            Self::Busy => reason!("relay.busy"),
            Self::Closed => reason!("relay.closed"),
            Self::Expired => reason!("relay.expired"),
            Self::OutcomeUnknown => reason!("relay.outcome_unknown"),
        })
    }
}

pub(super) enum Mutation {
    Create { template: String },
    Start(Uuid),
    Stop(Uuid),
    Delete(Uuid),
}

pub(super) type Response = Result<JobMonitor, ControlError>;

pub(super) struct Command {
    pub id: String,
    pub action: Mutation,
    pub deadline: Instant,
    pub reply: oneshot::Sender<Response>,
    // Covers both the FIFO and pending close acknowledgements. IDs are
    // checked before copying and the envelope retains no request body.
    _capacity: OwnedSemaphorePermit,
}

impl Command {
    pub fn reply(self, result: Response) {
        // An accepted operation belongs to the registry even if the requester
        // has timed out or gone away. The monitor remains queryable.
        if self.reply.send(result).is_err() {
            tracing::debug!(
                operation = "relay.reply",
                job_id = self.id,
                "relay caller departed"
            );
        }
    }
}

/// Read-only registry capability. No command sender, job ownership, or
/// routing credentials. A replacement changes both membership and job identity.
#[derive(Clone)]
pub struct RelayReader(watch::Receiver<Versioned<Vec<JobMonitor>>>);

impl RelayReader {
    pub fn jobs(&self) -> Versioned<Vec<JobMonitor>> {
        self.0.borrow().clone()
    }

    pub fn watch(&self, id: &str) -> Option<JobMonitor> {
        self.0.borrow().value.iter().find(|j| j.id == id).cloned()
    }

    pub fn is_closed(&self) -> bool {
        self.0.has_changed().is_err()
    }
}

#[derive(Clone)]
pub struct RelayHandle {
    directory: RelayReader,
    tx: mpsc::Sender<Command>,
    commands: Arc<Semaphore>,
    cleanups: Arc<Semaphore>,
}

impl RelayHandle {
    pub(super) fn new(
        jobs: watch::Receiver<Versioned<Vec<JobMonitor>>>,
    ) -> (Self, mpsc::Receiver<Command>) {
        let (tx, rx) = mpsc::channel(COMMANDS + CLEANUPS);
        (
            Self {
                directory: RelayReader(jobs),
                tx,
                commands: Arc::new(Semaphore::new(COMMANDS)),
                cleanups: Arc::new(Semaphore::new(CLEANUPS)),
            },
            rx,
        )
    }

    pub fn reader(&self) -> RelayReader {
        self.directory.clone()
    }

    pub fn monitors(&self) -> Vec<JobMonitor> {
        self.directory.jobs().value
    }

    pub fn watch(&self, id: &str) -> Option<JobMonitor> {
        self.directory.watch(id)
    }

    /// Replaying the same ID and template never starts another worker.
    pub async fn create(&self, id: &str, template: &str, deadline: Instant) -> Response {
        validate_id(template)?;
        self.submit(
            id,
            Mutation::Create {
                template: template.into(),
            },
            deadline,
        )
        .await
    }

    pub async fn start(&self, id: &str, revision: Uuid, deadline: Instant) -> Response {
        self.submit(id, Mutation::Start(revision), deadline).await
    }

    /// A successful stop confirms that the worker has finished cleanup.
    pub async fn stop(&self, id: &str, revision: Uuid, deadline: Instant) -> Response {
        self.submit(id, Mutation::Stop(revision), deadline).await
    }

    /// Delete also stops an active job. Its route remains reserved until join.
    pub async fn delete(&self, id: &str, revision: Uuid, deadline: Instant) -> Response {
        self.submit(id, Mutation::Delete(revision), deadline).await
    }

    async fn submit(&self, id: &str, action: Mutation, deadline: Instant) -> Response {
        validate_id(id)?;
        let now = Instant::now();
        if deadline <= now {
            return Err(ControlError::Expired);
        }
        let deadline = deadline.min(now + MAX_WAIT);
        let budget = match action {
            Mutation::Stop(_) | Mutation::Delete(_) => &self.cleanups,
            _ => &self.commands,
        };
        let permit = budget
            .clone()
            .try_acquire_owned()
            .map_err(|_| ControlError::Busy)?;
        let (reply, rx) = oneshot::channel();
        self.tx
            .try_send(Command {
                id: id.into(),
                action,
                deadline,
                reply,
                _capacity: permit,
            })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => ControlError::Busy,
                mpsc::error::TrySendError::Closed(_) => ControlError::Closed,
            })?;
        match timeout_at(deadline, rx).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) | Err(_) => Err(ControlError::OutcomeUnknown),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::poll;

    #[tokio::test(start_paused = true)]
    async fn capacity_follows_commands_and_cleanup_has_its_own_reservation() {
        let (_directory, jobs) = watch::channel(Versioned::default());
        let (handle, mut owner) = RelayHandle::new(jobs);
        let deadline = Instant::now() + MAX_WAIT;
        let mut pending = Vec::new();
        for _ in 0..COMMANDS {
            let mut request = Box::pin(handle.create("test", "camera", deadline));
            assert!(poll!(&mut request).is_pending());
            pending.push(request);
        }
        let admitted = owner.recv().await.unwrap();
        assert!(matches!(
            handle.create("extra", "camera", deadline).await,
            Err(ControlError::Busy)
        ));
        let mut cleanup = Box::pin(handle.stop("test", Uuid::now_v7(), deadline));
        assert!(poll!(&mut cleanup).is_pending());
        admitted.reply(Err(ControlError::UnknownTemplate));
        assert!(matches!(
            pending.remove(0).await,
            Err(ControlError::UnknownTemplate)
        ));
        tokio::time::advance(MAX_WAIT).await;
        assert!(matches!(cleanup.await, Err(ControlError::OutcomeUnknown)));
        drop(owner);
        assert!(matches!(
            handle
                .create("extra", "camera", Instant::now() + MAX_WAIT)
                .await,
            Err(ControlError::Closed)
        ));
    }
}
