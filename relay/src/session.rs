use std::time::Duration;

use media_core::MediaFrame;
use stream_center::{errors::StreamCenterResult, events::PublicationId};
use stream_types::EndpointInfo;
use tokio::{
    sync::watch,
    time::{Instant, timeout},
};
use uuid::Uuid;
use yams_diagnostics::{ContextError, Diagnostic, frame, log_failure};

use crate::{JobPhase, JobStatus, RelayError};

pub(crate) const DRAIN: Duration = Duration::from_secs(3);
const RELEASE: Duration = Duration::from_secs(2);
const MEDIA_IDLE: Duration = Duration::from_secs(20);

#[derive(Debug, PartialEq, Eq)]
pub enum SessionEnd {
    Stopped,
    SourceEnded,
    DestinationEnded,
}

#[derive(Debug)]
pub struct SessionReport {
    pub session_id: Uuid,
    pub publication: Option<PublicationId>,
    /// Encoded audio/video samples accepted by the local publication (Pull)
    /// or handed to the bounded client input (Push). This is not a remote ACK.
    pub samples: u64,
    pub end: SessionEnd,
}

pub(crate) struct Attempt {
    pub(crate) id: Uuid,
    publication: Option<PublicationId>,
    pub(crate) samples: u64,
    pub(crate) deadline: Instant,
    first_sample: Option<Instant>,
    next_update: Instant,
    status: Option<watch::Sender<JobStatus>>,
}

impl Attempt {
    pub(crate) fn new() -> Self {
        Self {
            id: Uuid::now_v7(),
            publication: None,
            samples: 0,
            deadline: Instant::now() + MEDIA_IDLE,
            first_sample: None,
            next_update: Instant::now(),
            status: None,
        }
    }

    pub(crate) fn monitored(status: &watch::Sender<JobStatus>) -> Self {
        status.send_modify(|s| {
            s.phase = JobPhase::Waiting;
            s.session_id = None;
            s.publication = None;
            s.samples = 0;
            s.retry_at = None;
        });
        Self {
            status: Some(status.clone()),
            ..Self::new()
        }
    }

    pub(crate) fn connecting(&mut self) {
        // An inactive local source may have waited arbitrarily long.
        self.deadline = Instant::now() + MEDIA_IDLE;
        if let Some(status) = &self.status {
            status.send_modify(|s| {
                s.phase = JobPhase::Connecting;
                s.session_id = Some(self.id);
                s.attempts = s.attempts.saturating_add(1);
            });
        }
    }

    pub(crate) fn bound(&mut self, id: PublicationId) {
        self.publication = Some(id);
        if let Some(status) = &self.status {
            status.send_modify(|s| s.publication = Some(id));
        }
    }

    pub(crate) fn media_duration(&self) -> Duration {
        self.first_sample.map_or(Duration::ZERO, |first| {
            (self.deadline - MEDIA_IDLE).saturating_duration_since(first)
        })
    }

    pub(crate) fn endpoint(&self) -> EndpointInfo {
        EndpointInfo::new(Some(self.id.to_string()), None)
    }

    pub(crate) fn sample(frame: &MediaFrame) -> bool {
        matches!(frame, MediaFrame::Audio { .. } | MediaFrame::Video { .. })
    }

    pub(crate) fn accepted(&mut self) {
        let now = Instant::now();
        self.samples = self.samples.saturating_add(1);
        self.deadline = now + MEDIA_IDLE;
        self.first_sample.get_or_insert(now);
        if now >= self.next_update
            && let Some(status) = &self.status
        {
            status.send_modify(|s| {
                s.phase = JobPhase::Delivering;
                s.samples = self.samples;
                s.last_error = None;
            });
            self.next_update = now + Duration::from_secs(1);
        }
    }

    pub(crate) fn finish(&self, end: SessionEnd) -> SessionReport {
        SessionReport {
            session_id: self.id,
            publication: self.publication,
            samples: self.samples,
            end,
        }
    }

    pub(crate) async fn release(
        &self,
        result: Result<SessionEnd, RelayError>,
        close: impl Future<Output = StreamCenterResult<()>>,
    ) -> Result<SessionReport, RelayError> {
        if let Some(status) = &self.status {
            status.send_modify(|s| {
                s.phase = JobPhase::Releasing;
                s.samples = self.samples;
            });
        }
        let cleanup = match timeout(RELEASE, close).await {
            Ok(result) => result.map_err(RelayError::Close),
            Err(_) => Err(RelayError::CloseTimeout),
        };
        if let Err(error) = cleanup {
            let Err(transfer) = result else {
                return Err(error);
            };
            log_failure!(
                WARN,
                "relay.release",
                &error,
                error.diagnostic_or("relay.release"),
                "relay cleanup failed after a transfer failure",
                session_id = self.id.to_string()
            );
            let context = frame!("relay.transfer").with_reason(transfer.diagnostic());
            return Err(RelayError::Unconfirmed {
                source: ContextError::with_frame(transfer, context),
                cleanup: Box::new(error),
            });
        }
        result.map(|end| self.finish(end))
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn release_timeout_preserves_the_transfer_failure_and_forbids_blind_retry() {
        let result = Attempt::new()
            .release(Err(RelayError::EmptySource), std::future::pending())
            .await
            .unwrap_err();
        let primary =
            yams_diagnostics::find_source::<RelayError>(result.source().unwrap()).unwrap();
        assert!(matches!(primary, RelayError::EmptySource));
        assert!(matches!(result, RelayError::Unconfirmed { cleanup, .. }
            if matches!(*cleanup, RelayError::CloseTimeout)));
        assert!(matches!(
            Attempt::new()
                .release(Ok(SessionEnd::Stopped), std::future::pending())
                .await,
            Err(RelayError::CloseTimeout)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn binding_after_a_long_wait_gets_a_fresh_connection_deadline() {
        let mut attempt = Attempt::new();
        tokio::time::advance(MEDIA_IDLE * 4).await;
        assert!(Instant::now() > attempt.deadline);
        attempt.connecting();
        assert_eq!(attempt.deadline, Instant::now() + MEDIA_IDLE);
        assert_eq!(attempt.media_duration(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn each_media_sample_extends_the_idle_deadline() {
        let mut attempt = Attempt::new();
        let first = attempt.deadline;
        for _ in 0..4 {
            tokio::time::advance(MEDIA_IDLE / 2).await;
            assert!(Instant::now() < attempt.deadline);
            attempt.accepted();
        }
        assert!(Instant::now() > first && attempt.samples == 4);
    }
}
