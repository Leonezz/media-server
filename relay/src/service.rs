//! One independently supervised worker per configured route. Workers own all
//! connection attempts sequentially, including cleanup and retry deadlines.
use std::{collections::HashMap, fmt};

use stream_center::{events::PublicationId, stream_center::StreamCenterHandle};
use stream_types::StreamIdentifier;
use tokio::{
    sync::watch,
    task::{JoinError, JoinSet},
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use yams_diagnostics::{Diagnostic, DiagnosticReport, Reason, log_failure, reason};

use crate::{
    Direction, Protocol, RelayError, RelayPlan, SessionEnd, Transfer, retry::Backoff,
    session::Attempt,
};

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
}

/// Read-only descriptor and latest status. Retaining a view does not keep the
/// route, its credentials, the publisher or the worker alive.
#[derive(Clone)]
pub struct JobMonitor {
    pub id: String,
    pub local: StreamIdentifier,
    pub direction: Direction,
    pub protocol: Protocol,
    status: watch::Receiver<JobStatus>,
}

impl JobMonitor {
    /// Return an owned value so observers cannot hold a watch read guard
    /// across an await and block the worker that updates it.
    pub fn snapshot(&self) -> JobStatus {
        self.status.borrow().clone()
    }

    pub async fn wait_for(
        &mut self,
        mut ready: impl FnMut(&JobStatus) -> bool,
    ) -> Result<JobStatus, watch::error::RecvError> {
        loop {
            let status = self.status.borrow_and_update().clone();
            if ready(&status) {
                return Ok(status);
            }
            self.status.changed().await?;
        }
    }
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

    pub fn watch(&self, id: &str) -> Option<JobMonitor> {
        self.jobs.iter().find(|job| job.id == id).map(Job::monitor)
    }

    pub fn monitors(&self) -> Vec<JobMonitor> {
        self.jobs.iter().map(Job::monitor).collect()
    }

    /// A terminal route failure leaves other jobs and the host running. Even
    /// after every job failed, the service remains owned until host shutdown.
    pub async fn run_until(self, stop: CancellationToken) -> Result<(), ServiceError> {
        let mut workers = JoinSet::new();
        let mut statuses = HashMap::new();
        for job in self.jobs {
            let status = (job.id.clone(), job.status.clone());
            let center = self.center.clone();
            let shutdown = stop.clone();
            let handle = workers.spawn(async move { job.run(&center, &shutdown).await });
            statuses.insert(handle.id(), status);
        }
        let mut result = Ok(());
        while let Some(exit) = workers.join_next_with_id().await {
            let (id, completed) = match exit {
                Ok(exit) => exit,
                Err(source) => {
                    let id = source.id();
                    let (job_id, status) = statuses.get(&id).expect("registered relay worker");
                    status.send_modify(|s| {
                        s.phase = JobPhase::Failed;
                        s.last_error = Some("relay.worker_exit");
                        s.retry_at = None;
                    });
                    let error = ServiceError::Worker {
                        job_id: job_id.clone(),
                        source,
                    };
                    log_failure!(
                        ERROR,
                        "relay.worker",
                        &error,
                        error.diagnostic_or("relay.worker_exit"),
                        "relay worker terminated unexpectedly",
                        job_id = job_id.as_str()
                    );
                    (id, Err(error))
                }
            };
            result = result.and(completed);
            statuses.remove(&id);
        }
        stop.cancelled().await;
        result
    }
}

fn status_code(error: &RelayError, fallback: &'static str) -> &'static str {
    DiagnosticReport::attached_reason(error)
        .map_or_else(|| error.diagnostic_or(fallback).code(), Reason::code)
}

impl Job {
    fn monitor(&self) -> JobMonitor {
        let (direction, protocol) = match &self.transfer {
            Transfer::Pull(pull) => (Direction::Pull, pull.protocol()),
            Transfer::Push(push) => (Direction::Push, push.protocol()),
        };
        JobMonitor {
            id: self.id.clone(),
            local: self.transfer.local().clone(),
            direction,
            protocol,
            status: self.status.subscribe(),
        }
    }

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
            backoff.record_progress(attempt.media_duration());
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
                    let code = status_code(&error, "relay.failed");
                    self.status.send_modify(|s| {
                        s.last_error = Some(code);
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
                        | RelayError::CloseTimeout(_)
                        | RelayError::Unconfirmed { .. } => Err(ServiceError::Release {
                            job_id: self.id.clone(),
                            source: Box::new(error),
                        }),
                        _ => Ok(()),
                    };
                }
            };
            if stop.is_cancelled() {
                break;
            }
            let delay = backoff.next();
            let until = Instant::now() + delay;
            let code = error.as_ref().map(|e| status_code(e, "relay.retry"));
            self.status.send_modify(|s| {
                s.phase = JobPhase::Backoff;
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
                    job_id = self.id.as_str(),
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
        self.status.send_modify(|s| {
            s.phase = JobPhase::Stopped;
            s.retry_at = None;
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stream_center::errors::StreamCenterError;
    use yams_diagnostics::find_source;

    #[tokio::test]
    async fn observers_see_owned_values_and_the_final_state_after_close() {
        let (tx, rx) = watch::channel(JobStatus::default());
        let mut watcher = JobMonitor {
            id: "camera".into(),
            local: StreamIdentifier::new("live".into(), "camera".into()).unwrap(),
            direction: Direction::Pull,
            protocol: Protocol::Rtmp,
            status: rx,
        };
        let original = watcher.snapshot();
        tx.send_modify(|s| s.phase = JobPhase::Delivering);
        drop(tx);
        let latest = watcher
            .wait_for(|s| s.phase == JobPhase::Delivering)
            .await
            .unwrap();
        assert_eq!(original.phase, JobPhase::Pending);
        assert_eq!(latest.phase, JobPhase::Delivering);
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
