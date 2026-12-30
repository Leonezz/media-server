//! One independently supervised worker per configured route. Workers own all
//! connection attempts sequentially, including cleanup and retry deadlines.
use std::{fmt, sync::Arc};

use futures::future::BoxFuture;
use media_event_dispatch::StateReader;
use media_events::Versioned;
use stream_center::{events::PublicationTracks, stream_center::StreamCenterHandle};
use stream_types::{PublicationId, StreamIdentifier};
use tokio::{
    sync::watch,
    task::JoinError,
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use yams_diagnostics::{Diagnostic, DiagnosticReport, Reason, log_failure, reason};

use crate::{
    Direction, JobPhase, Protocol, RelayError, SessionEnd, Transfer, retry::Backoff,
    session::Attempt,
};

/// A latest-value view. No endpoint, credential, transport message or media.
#[derive(Clone, Debug, Default)]
pub struct JobStatus {
    pub phase: JobPhase,
    /// Client attempts, including media probing before any transport dial.
    pub attempts: u64,
    pub retries: u64,
    pub session_id: Option<Uuid>,
    pub publication: Option<PublicationId>,
    /// Same acceptance boundary as SessionReport. Updated at most once per
    /// second during steady delivery, then once more at release.
    pub samples: u64,
    pub last_error: Option<&'static str>,
    pub retry_at: Option<Instant>,
    // The center announces publication before replying to its owner.
    pub(crate) claiming: bool,
    // A receiver never owns the source. Read the timeline directly during
    // acquisition so that a config change cannot leave a stale ready bit here.
    pub(crate) tracks: Option<PublicationTracks>,
}

mod control;
mod demand;
mod registry;
mod status;

pub(crate) use status::StatusWriter;

pub use control::{ControlError, RelayHandle, RelayReader};
pub use demand::{DemandCoordinator, DemandError, DemandLease};
pub use registry::RelayService;

#[derive(Clone, Debug)]
pub struct JobMonitor {
    /// Directory revision at admission. Never compare to the job state revision.
    pub admitted_at: media_events::StateRevision,
    /// Changes when the job is recreated or explicitly restarted, not on retries.
    pub revision: Uuid,
    /// Only runtime jobs have a public template ID and can be deleted.
    pub template: Option<String>,
    pub id: String,
    pub local: StreamIdentifier,
    pub direction: Direction,
    pub protocol: Protocol,
    status: StateReader<JobStatus>,
    usage: Option<watch::Receiver<demand::Usage>>,
}

impl JobMonitor {
    /// Includes requests waiting for their first playable generation.
    pub fn demand(&self) -> Option<usize> {
        self.usage.as_ref().map(|usage| usage.borrow().count())
    }

    /// Return an owned value so observers cannot hold a watch read guard
    /// across an await and block the worker that updates it.
    pub fn snapshot(&self) -> JobStatus {
        self.status.snapshot().value
    }

    /// The same redacted projection and local revision as RelayChanged.
    /// Retry counters, demand and sample progress are sampled separately.
    pub fn state(&self) -> Versioned<media_events::relay::State> {
        let status = self.status.snapshot();
        Versioned {
            revision: status.revision,
            value: status::project(&status.value),
        }
    }

    /// Each monitor follows exactly one revision. A terminal snapshot remains
    /// readable while the registry holds the route for a possible restart.
    pub async fn wait_for(
        &mut self,
        mut ready: impl FnMut(&JobStatus) -> bool,
    ) -> Result<JobStatus, JobWaitError> {
        loop {
            let status = self.status.snapshot_and_update().value;
            if ready(&status) {
                return Ok(status);
            }
            if matches!(status.phase, JobPhase::Stopped | JobPhase::Failed) {
                return Err(JobWaitError::Terminated(status.phase));
            }
            self.status.changed().await?;
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum JobWaitError {
    #[error("relay revision ended in {0:?} before the requested state")]
    Terminated(JobPhase),
    #[error("relay status owner closed")]
    Closed(#[from] watch::error::RecvError),
}

// Only the registry publishes a terminal phase, after observing the join.
enum WorkerExit {
    Stopped,
    Failed(&'static str),
    Unconfirmed(Box<RelayError>),
}

#[derive(thiserror::Error)]
pub enum ServiceError {
    #[error("relay worker terminated unexpectedly")]
    Worker {
        job_id: String,
        #[source]
        source: JoinError,
    },
    #[error("relay task could not confirm local release")]
    Release {
        job_id: String,
        #[source]
        source: Box<RelayError>,
    },
}

impl fmt::Debug for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Diagnostic for ServiceError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Worker { source, .. } => {
                reason!("relay.worker_exit", cancelled = source.is_cancelled())
            }
            Self::Release { .. } => reason!("relay.release_unconfirmed"),
        })
    }
}

struct Job {
    template: Option<String>,
    demand: Option<Arc<demand::Demand>>,
    transfer: Arc<Transfer>,
    status: Arc<StatusWriter>,
}

fn status_code(error: &RelayError, fallback: &'static str) -> &'static str {
    DiagnosticReport::attached_reason(error)
        .map_or_else(|| error.diagnostic_or(fallback).code(), Reason::code)
}

impl Job {
    fn identity(&self) -> &media_events::relay::Job {
        &self.status.identity
    }

    fn monitor(&self) -> JobMonitor {
        let identity = self.identity();
        JobMonitor {
            admitted_at: identity.admitted_at,
            revision: identity.revision,
            template: self.template.clone(),
            id: identity.id.clone(),
            local: identity.local.clone(),
            direction: identity.direction,
            protocol: identity.protocol,
            status: self.status.subscribe(),
            usage: self.demand.as_ref().map(|d| d.subscribe()),
        }
    }

    async fn run(&self, center: &StreamCenterHandle, stop: &CancellationToken) -> WorkerExit {
        if let Some(demand) = &self.demand {
            return demand.run(self, center, stop).await;
        }
        self.run_active(center, stop).await
    }

    async fn run_active(
        &self,
        center: &StreamCenterHandle,
        stop: &CancellationToken,
    ) -> WorkerExit {
        let mut backoff = Backoff::default();
        while !stop.is_cancelled() {
            if self.demand.as_ref().is_some_and(|d| !d.has_waiters()) {
                break;
            }
            let mut attempt = Attempt::monitored(&self.status);
            // Both attempts are already heap-pinned. Keep their protocol and
            // media types out of the supervising worker's Send proof.
            let run: BoxFuture<'_, _> = match self.transfer.as_ref() {
                Transfer::Pull(pull) => Box::pin(pull.run_once(center, stop, &mut attempt)),
                Transfer::Push(push) => Box::pin(push.run_once(center, stop, &mut attempt, true)),
            };
            let outcome = run.await;
            if let Some(demand) = &self.demand {
                demand.end_generation();
            }
            backoff.record_progress(attempt.media_duration());
            let error = match outcome {
                Ok(report) if report.end == SessionEnd::Stopped => break,
                Ok(report)
                    if report.end == SessionEnd::SourceEnded
                        && matches!(self.transfer.as_ref(), Transfer::Push(_)) =>
                {
                    // Return immediately to event-driven waiting for a new local generation.
                    continue;
                }
                Ok(_) => None,
                Err(error) if error.retryable() => Some(error),
                Err(error) => {
                    log_failure!(
                        ERROR,
                        "relay.run",
                        &error,
                        error.diagnostic_or("relay.failed"),
                        "relay job stopped",
                        job_id = self.identity().id.as_str(),
                        revision = tracing::field::display(self.identity().revision),
                        session_id = tracing::field::display(attempt.id)
                    );
                    return match error {
                        RelayError::Close(_)
                        | RelayError::CloseTimeout(_)
                        | RelayError::Unconfirmed { .. } => {
                            WorkerExit::Unconfirmed(Box::new(error))
                        }
                        _ => WorkerExit::Failed(status_code(&error, "relay.failed")),
                    };
                }
            };
            if stop.is_cancelled() || self.demand.as_ref().is_some_and(|d| !d.has_waiters()) {
                // Releasing the generation removes its bound viewers. A failed
                // transfer is still observable even when nobody needs a retry.
                if let Some(error) = error {
                    let code = status_code(&error, "relay.interrupted");
                    self.status.update(|s| s.last_error = Some(code));
                    log_failure!(
                        WARN,
                        "relay.interrupted",
                        &error,
                        error.diagnostic_or("relay.interrupted"),
                        "relay transfer ended without retry",
                        job_id = self.identity().id.as_str(),
                        revision = tracing::field::display(self.identity().revision),
                        session_id = tracing::field::display(attempt.id)
                    );
                }
                break;
            }
            let delay = backoff.next().max(
                error
                    .as_ref()
                    .map_or(std::time::Duration::ZERO, RelayError::minimum_backoff),
            );
            let Some(until) = Instant::now().checked_add(delay) else {
                // A peer-provided retry time can exceed the local clock range.
                // Retrying early would violate the requested minimum.
                return WorkerExit::Failed("relay.retry_overflow");
            };
            let code = error.as_ref().map(|e| status_code(e, "relay.retry"));
            self.status.update(|s| {
                s.phase = JobPhase::Backoff;
                s.claiming = false;
                s.retries = s.retries.saturating_add(1);
                s.last_error = code;
                s.retry_at = Some(until);
            });
            if let Some(error) = error
                && let Some(count) = backoff.log_count()
            {
                log_failure!(
                    WARN,
                    "relay.retry",
                    &error,
                    error.diagnostic_or("relay.retry"),
                    "relay will retry after backoff",
                    job_id = self.identity().id.as_str(),
                    revision = tracing::field::display(self.identity().revision),
                    session_id = tracing::field::display(attempt.id),
                    count = count,
                    delay_ms = delay.as_millis() as u64
                );
            }
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = sleep_until(until) => {}
            }
        }
        WorkerExit::Stopped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stream_center::errors::StreamCenterError;
    use yams_diagnostics::find_source;

    #[tokio::test]
    async fn observers_see_owned_values_and_the_final_state_after_close() {
        let local = StreamIdentifier::new("live".into(), "camera".into()).unwrap();
        let transfer = Arc::new(Transfer::Pull(
            crate::Pull::try_new("rtmp://localhost/live/camera", local).unwrap(),
        ));
        let job = Job {
            template: None,
            demand: None,
            status: StatusWriter::new(
                "camera".into(),
                &transfer,
                Default::default(),
                Default::default(),
            ),
            transfer,
        };
        let mut watcher = job.monitor();
        let original = watcher.snapshot();
        job.status
            .update(|status| status.phase = JobPhase::Delivering);
        drop(job);
        let latest = watcher
            .wait_for(|s| s.phase == JobPhase::Delivering)
            .await
            .unwrap();
        assert_eq!(original.phase, JobPhase::Pending);
        assert_eq!(latest.phase, JobPhase::Delivering);
        assert_eq!(watcher.state().revision.0, 1);
        assert_eq!(watcher.state().value.phase, latest.phase);
        assert!(watcher.wait_for(|_| false).await.is_err());
    }

    #[tokio::test]
    async fn service_errors_retain_the_original_failure_without_formatting_panic_payloads() {
        let join = tokio::spawn(async { panic!("private panic text") })
            .await
            .unwrap_err();
        let worker = ServiceError::Worker {
            job_id: "edge".into(),
            source: join,
        };
        assert!(find_source::<JoinError>(&worker).unwrap().is_panic());
        assert!(!format!("{worker:?} {worker}").contains("private"));
        let release = ServiceError::Release {
            job_id: "edge".into(),
            source: Box::new(RelayError::Close(StreamCenterError::Closed)),
        };
        assert!(matches!(
            find_source::<StreamCenterError>(&release),
            Some(StreamCenterError::Closed)
        ));
        assert_eq!(
            release.diagnostic().unwrap().code(),
            "relay.release_unconfirmed"
        );
    }
}
