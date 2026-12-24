use std::time::Duration;

use futures::future::BoxFuture;
use media_core::MediaFrame;
use stream_center::{
    errors::{StreamCenterError, StreamCenterResult},
    events::PublicationId,
};
use stream_types::EndpointInfo;
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;
use yams_diagnostics::{ContextError, Diagnostic, ResultExt, frame, log_failure};

use crate::RelayError;

pub(crate) const DRAIN: Duration = Duration::from_secs(3);
const RELEASE: Duration = Duration::from_secs(2);
const MEDIA_IDLE: Duration = Duration::from_secs(20);

/// A submitted request can commit even when the other half of a transfer
/// finishes first. Keep its reply outside the cancellable media future.
pub(crate) enum Claim<'a, T> {
    Empty,
    Pending(BoxFuture<'a, StreamCenterResult<T>>),
    Owned(T),
}

impl<'a, T> Claim<'a, T> {
    pub(crate) async fn acquire(
        &mut self,
        request: impl Future<Output = StreamCenterResult<T>> + Send + 'a,
    ) -> StreamCenterResult<&mut T> {
        *self = Self::Pending(Box::pin(request));
        let Self::Pending(reply) = self else {
            unreachable!()
        };
        let result = reply.await;
        *self = Self::Empty;
        *self = Self::Owned(result?);
        let Self::Owned(owner) = self else {
            unreachable!()
        };
        Ok(owner)
    }

    /// The caller bounds receipt and close together. Dropping the claim also
    /// drops the receiver or sole owner, preserving the center's RAII fallback.
    pub(crate) async fn close<F: Future<Output = StreamCenterResult<()>>>(
        self,
        close: impl FnOnce(T) -> F,
    ) -> StreamCenterResult<()> {
        let owner = match self {
            Self::Empty => return Ok(()),
            Self::Owned(owner) => owner,
            Self::Pending(reply) => match reply.await {
                Ok(owner) => owner,
                Err(error) => {
                    // A rejected command transferred no ownership.
                    tracing::debug!(
                        operation = "relay.claim",
                        code = error.reason().code(),
                        "in-flight request rejected during shutdown"
                    );
                    return Ok(());
                }
            },
        };
        close(owner).await
    }
}

pub(crate) async fn media_by<T>(
    deadline: Instant,
    stage: &'static str,
    operation: impl Future<Output = T>,
) -> Result<T, RelayError> {
    timeout_at(deadline, operation)
        .await
        .ctx(RelayError::MediaTimeout, |_| {
            frame!(
                "relay.media",
                stage,
                idle_ms = MEDIA_IDLE.as_millis() as u64
            )
        })
}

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
        let cleanup = timeout(RELEASE, close)
            .await
            .ctx(RelayError::CloseTimeout, |_| {
                frame!("relay.release", timeout_ms = RELEASE.as_millis() as u64)
            })
            .and_then(|result| result.map_err(RelayError::Close));
        if let Err(error) = cleanup {
            // The old owner confirmed termination, albeit with a failed source.
            // A lost registry or a deadline does not provide that guarantee.
            if let RelayError::Close(source @ StreamCenterError::SourceFailed) = error {
                return match result {
                    Err(transfer) => Err(transfer),
                    Ok(_) => Err(RelayError::Center(source)),
                };
            }
            let Err(transfer) = result else {
                return Err(error);
            };
            log_failure!(
                WARN,
                "relay.release",
                &error,
                error.diagnostic_or("relay.release"),
                "relay cleanup failed after a transfer failure",
                session_id = tracing::field::display(self.id)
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

    #[tokio::test]
    async fn confirmed_source_failure_preserves_the_transfer_error_and_is_not_a_lost_reply() {
        let failed = || async { Err(StreamCenterError::SourceFailed) };
        let err = Attempt::new()
            .release(Err(RelayError::EmptySource), failed())
            .await
            .unwrap_err();
        assert!(matches!(err, RelayError::EmptySource));
        let err = Attempt::new()
            .release(Ok(SessionEnd::SourceEnded), failed())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            RelayError::Center(StreamCenterError::SourceFailed)
        ));
        let err = Attempt::new()
            .release(Ok(SessionEnd::SourceEnded), async {
                Err(StreamCenterError::Closed)
            })
            .await
            .unwrap_err();
        assert!(matches!(err, RelayError::Close(StreamCenterError::Closed)));
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_keeps_the_elapsed_source_and_operation() {
        let error = media_by(Instant::now(), "ingress", std::future::pending::<()>())
            .await
            .unwrap_err();
        assert!(yams_diagnostics::find_source::<tokio::time::error::Elapsed>(&error).is_some());
        let report = yams_diagnostics::DiagnosticReport::capture(&error).to_string();
        assert!(
            report.contains("relay.media")
                && report.contains("ingress")
                && report.contains("20000"),
            "{report}"
        );
    }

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
            if matches!(*cleanup, RelayError::CloseTimeout(_))));
        assert!(matches!(
            Attempt::new()
                .release(Ok(SessionEnd::Stopped), std::future::pending())
                .await,
            Err(RelayError::CloseTimeout(_))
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
