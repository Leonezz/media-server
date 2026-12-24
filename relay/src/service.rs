//! One independently supervised worker per configured route. Workers own all
//! connection attempts sequentially, including cleanup and retry deadlines.
use std::collections::HashMap;

use stream_center::{events::PublicationId, stream_center::StreamCenterHandle};
use stream_types::StreamIdentifier;
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use yams_diagnostics::{Diagnostic, Reason, log_failure, log_task_exit, reason};

use crate::{RelayError, RelayPlan, SessionEnd, Transfer, retry::Backoff, session::Attempt};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JobPhase {
    #[default]
    Pending,
    Waiting,
    Connecting,
    Delivering,
    Releasing,
    Backoff,
    Failed,
    Stopped,
}

/// A latest-value view. No endpoint, credential, transport message or media.
#[derive(Clone, Debug, Default)]
pub struct JobStatus {
    pub phase: JobPhase,
    pub attempts: u64,
    pub retries: u64,
    pub session_id: Option<Uuid>,
    pub publication: Option<PublicationId>,
    /// Same acceptance boundary as SessionReport. Updated at most once per
    /// second during steady delivery, then once more at release.
    pub samples: u64,
    pub last_error: Option<&'static str>,
    pub retry_at: Option<Instant>,
}

/// Read-only descriptor and latest status. Retaining a view does not keep the
/// route, its credentials, the publisher or the worker alive.
pub struct JobMonitor {
    pub id: String,
    pub local: StreamIdentifier,
    pub direction: &'static str,
    pub protocol: &'static str,
    status: watch::Receiver<JobStatus>,
}

impl JobMonitor {
    pub fn snapshot(&self) -> JobStatus {
        self.status.borrow().clone()
    }
}

#[derive(Debug, thiserror::Error)]
#[error("one or more relay tasks could not confirm local release")]
pub struct ServiceError;

impl Diagnostic for ServiceError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(reason!("relay.release_unconfirmed"))
    }
}

struct Job {
    id: String,
    transfer: Transfer,
    status: watch::Sender<JobStatus>,
}

pub struct RelayService {
    center: StreamCenterHandle,
    jobs: Vec<Job>,
}

impl RelayService {
    /// Prepare without spawning tasks or dialing any endpoints.
    pub fn new(center: StreamCenterHandle, plan: RelayPlan) -> Self {
        let jobs = plan
            .jobs
            .into_iter()
            .map(|(id, transfer)| Job {
                id,
                transfer,
                status: watch::Sender::new(JobStatus::default()),
            })
            .collect();
        Self { center, jobs }
    }

    pub fn watch(&self, id: &str) -> Option<watch::Receiver<JobStatus>> {
        self.jobs
            .iter()
            .find(|job| job.id == id)
            .map(|job| job.status.subscribe())
    }

    pub fn monitors(&self) -> Vec<JobMonitor> {
        self.jobs
            .iter()
            .map(|job| {
                let (direction, protocol) = match &job.transfer {
                    Transfer::Pull(pull) => ("pull", pull.protocol()),
                    Transfer::Push(push) => ("push", push.protocol()),
                };
                JobMonitor {
                    id: job.id.clone(),
                    local: job.transfer.local().clone(),
                    direction,
                    protocol,
                    status: job.status.subscribe(),
                }
            })
            .collect()
    }

    /// A terminal route failure leaves other jobs and the host running. Even
    /// after every job failed, the service remains owned until host shutdown.
    pub async fn run_until(self, stop: CancellationToken) -> Result<(), ServiceError> {
        let mut workers = JoinSet::new();
        let mut statuses = HashMap::new();
        for job in self.jobs {
            let status = job.status.clone();
            let center = self.center.clone();
            let shutdown = stop.clone();
            let handle = workers.spawn(async move { job.run(&center, &shutdown).await });
            statuses.insert(handle.id(), status);
        }
        let mut result = Ok(());
        while let Some(exit) = workers.join_next_with_id().await {
            let id = match exit {
                Ok((id, completed)) => {
                    result = result.and(completed);
                    id
                }
                Err(error) => {
                    log_task_exit!("relay.worker", &error);
                    if let Some(status) = statuses.get(&error.id()) {
                        status.send_modify(|s| {
                            s.phase = JobPhase::Failed;
                            s.last_error = Some("relay.worker_exit");
                            s.retry_at = None;
                        });
                    }
                    result = Err(ServiceError);
                    error.id()
                }
            };
            statuses.remove(&id);
        }
        stop.cancelled().await;
        result
    }
}

impl Job {
    async fn run(
        &self,
        center: &StreamCenterHandle,
        stop: &CancellationToken,
    ) -> Result<(), ServiceError> {
        let mut backoff = Backoff::default();
        while !stop.is_cancelled() {
            let mut attempt = Attempt::monitored(&self.status);
            let outcome = match &self.transfer {
                Transfer::Pull(pull) => Box::pin(pull.run_once(center, stop, &mut attempt)).await,
                Transfer::Push(push) => {
                    Box::pin(push.run_once(center, stop, &mut attempt, true)).await
                }
            };
            let error = match outcome {
                Ok(report) if report.end == SessionEnd::Stopped => break,
                Ok(report)
                    if report.end == SessionEnd::SourceEnded
                        && matches!(self.transfer, Transfer::Push(_)) =>
                {
                    // Return immediately to event-driven waiting for a new local generation.
                    continue;
                }
                Ok(_) => None,
                Err(error) if error.retryable() => Some(error),
                Err(error) => {
                    self.status.send_modify(|s| {
                        s.last_error = Some(error.diagnostic_or("relay.failed").code());
                        s.phase = JobPhase::Failed;
                    });
                    log_failure!(
                        ERROR,
                        "relay.run",
                        &error,
                        error.diagnostic_or("relay.failed"),
                        "relay job stopped",
                        job_id = self.id.as_str(),
                        session_id = tracing::field::display(attempt.id)
                    );
                    return match error {
                        RelayError::Close(_)
                        | RelayError::CloseTimeout
                        | RelayError::Unconfirmed { .. } => Err(ServiceError),
                        _ => Ok(()),
                    };
                }
            };
            if stop.is_cancelled() {
                break;
            }
            let delay = backoff.next(attempt.media_duration());
            let until = Instant::now() + delay;
            self.status.send_modify(|s| {
                s.phase = JobPhase::Backoff;
                s.retries = s.retries.saturating_add(1);
                s.last_error = error
                    .as_ref()
                    .map(|e| e.diagnostic_or("relay.retry").code());
                s.retry_at = Some(until);
            });
            if let Some(error) = error {
                log_failure!(
                    WARN,
                    "relay.retry",
                    &error,
                    error.diagnostic_or("relay.retry"),
                    "relay will retry after backoff",
                    job_id = self.id.as_str(),
                    session_id = tracing::field::display(attempt.id),
                    delay_ms = delay.as_millis() as u64
                );
            }
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = sleep_until(until) => {}
            }
        }
        self.status.send_modify(|s| {
            s.phase = JobPhase::Stopped;
            s.retry_at = None;
        });
        Ok(())
    }
}
