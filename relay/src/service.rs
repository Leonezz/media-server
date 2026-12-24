//! One independently supervised worker per configured route. Workers own all
//! connection attempts sequentially, including cleanup and retry deadlines.
use std::{fmt, sync::Arc};

use stream_center::{events::PublicationId, stream_center::StreamCenterHandle};
use stream_types::StreamIdentifier;
use tokio::{
    sync::watch,
    task::JoinError,
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use yams_diagnostics::{Diagnostic, DiagnosticReport, Reason, log_failure, reason};

use crate::{
    Direction, Protocol, RelayError, SessionEnd, Transfer, retry::Backoff, session::Attempt,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JobPhase {
    #[default]
    Pending,
    Dormant,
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
    pub(crate) playable_since: Option<Instant>,
    pub(crate) audio_sample: bool,
    pub(crate) video_key: bool,
}

mod control;
mod demand;
mod registry;

pub use control::{ControlError, RelayHandle};
pub use demand::{DemandCoordinator, DemandError, DemandLease};
pub use registry::RelayService;

#[derive(Clone, Debug)]
pub struct JobMonitor {
    /// Changes when the job is recreated or explicitly restarted, not on retries.
    pub revision: Uuid,
    /// Configured jobs can be stopped but only runtime jobs can be deleted.
    pub managed: bool,
    pub id: String,
    pub local: StreamIdentifier,
    pub direction: Direction,
    pub protocol: Protocol,
    status: watch::Receiver<JobStatus>,
    usage: Option<watch::Receiver<demand::Usage>>,
}

impl JobMonitor {
    /// Includes requests waiting for their first playable generation.
    pub fn demand(&self) -> Option<usize> {
        self.usage.as_ref().map(|usage| usage.borrow().count)
    }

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
    revision: Uuid,
    template: Option<String>,
    demand: Option<Arc<demand::Demand>>,
    transfer: Arc<Transfer>,
    status: watch::Sender<JobStatus>,
}

fn status_code(error: &RelayError, fallback: &'static str) -> &'static str {
    DiagnosticReport::attached_reason(error)
        .map_or_else(|| error.diagnostic_or(fallback).code(), Reason::code)
}

impl Job {
    fn monitor(&self) -> JobMonitor {
        let (direction, protocol) = match self.transfer.as_ref() {
            Transfer::Pull(pull) => (Direction::Pull, pull.protocol()),
            Transfer::Push(push) => (Direction::Push, push.protocol()),
        };
        JobMonitor {
            revision: self.revision,
            managed: self.template.is_some(),
            id: self.id.clone(),
            local: self.transfer.local().clone(),
            direction,
            protocol,
            status: self.status.subscribe(),
            usage: self.demand.as_ref().map(|d| d.subscribe()),
        }
    }

    async fn run(
        &self,
        center: &StreamCenterHandle,
        stop: &CancellationToken,
    ) -> Result<(), ServiceError> {
        if let Some(demand) = &self.demand {
            return demand.run(self, center, stop).await;
        }
        self.run_active(center, stop).await
    }

    async fn run_active(
        &self,
        center: &StreamCenterHandle,
        stop: &CancellationToken,
    ) -> Result<(), ServiceError> {
        let mut backoff = Backoff::default();
        while !stop.is_cancelled() {
            let mut attempt = Attempt::monitored(&self.status);
            let outcome = match self.transfer.as_ref() {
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
                        && matches!(self.transfer.as_ref(), Transfer::Push(_)) =>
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
                        revision = tracing::field::display(self.revision),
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
                    revision = tracing::field::display(self.revision),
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
            revision: Uuid::now_v7(),
            managed: false,
            id: "camera".into(),
            local: StreamIdentifier::new("live".into(), "camera".into()).unwrap(),
            direction: Direction::Pull,
            protocol: Protocol::Rtmp,
            status: rx,
            usage: None,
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
