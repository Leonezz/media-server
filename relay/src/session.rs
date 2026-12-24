use std::time::Duration;

use media_core::MediaFrame;
use stream_center::{errors::StreamCenterResult, events::PublicationId};
use stream_types::EndpointInfo;
use tokio::time::{Instant, timeout};
use uuid::Uuid;
use yams_diagnostics::{ContextError, Diagnostic, frame, log_failure};

use crate::RelayError;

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
    id: Uuid,
    pub(crate) publication: Option<PublicationId>,
    pub(crate) samples: u64,
    pub(crate) deadline: Instant,
}

impl Attempt {
    pub(crate) fn new() -> Self {
        Self {
            id: Uuid::now_v7(),
            publication: None,
            samples: 0,
            deadline: Instant::now() + MEDIA_IDLE,
        }
    }

    pub(crate) fn endpoint(&self) -> EndpointInfo {
        EndpointInfo::new(Some(self.id.to_string()), None)
    }

    pub(crate) fn sample(frame: &MediaFrame) -> bool {
        matches!(frame, MediaFrame::Audio { .. } | MediaFrame::Video { .. })
    }

    pub(crate) fn accepted(&mut self) {
        self.samples = self.samples.saturating_add(1);
        self.deadline = Instant::now() + MEDIA_IDLE;
    }

    pub(crate) fn finish(self, end: SessionEnd) -> SessionReport {
        SessionReport {
            session_id: self.id,
            publication: self.publication,
            samples: self.samples,
            end,
        }
    }

    pub(crate) async fn release(
        self,
        result: Result<SessionEnd, RelayError>,
        close: impl Future<Output = StreamCenterResult<()>>,
    ) -> Result<SessionReport, RelayError> {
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
