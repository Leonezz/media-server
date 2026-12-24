use std::time::Duration;

use client_utils::{errors::ClientUtilsError, sink::ClientControl};
use media_core::MediaFrame;
use stream_center::{errors::StreamCenterResult, events::PublicationId};
use stream_types::EndpointInfo;
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use yams_diagnostics::{ContextError, Diagnostic, frame, log_failure};

use crate::{JobPhase, JobStatus, RelayError};

const DRAIN: Duration = Duration::from_secs(3);
const STOP: Duration = Duration::from_secs(1);
const RELEASE: Duration = Duration::from_secs(2);
const MEDIA_IDLE: Duration = Duration::from_secs(20);

#[derive(Debug, PartialEq, Eq)]
pub enum SessionEnd {
    Stopped,
    SourceEnded,
    DestinationEnded,
}

pub(crate) enum Direction {
    Pull,
    Push,
}

/// A client owns its protocol shutdown (TEARDOWN, deleteStream, etc.).
/// Keep polling it on local cancellation and preserve any earlier media error.
pub(crate) async fn drive(
    direction: Direction,
    stop: &CancellationToken,
    commands: mpsc::Sender<ClientControl>,
    client: impl Future<Output = Result<(), RelayError>>,
    media: impl Future<Output = Result<(), RelayError>>,
) -> Result<SessionEnd, RelayError> {
    if stop.is_cancelled() {
        return Ok(SessionEnd::Stopped);
    }
    let mut client = Box::pin(client);
    tokio::pin!(media);
    let interrupted = tokio::select! {
        biased;
        _ = stop.cancelled() => Ok(SessionEnd::Stopped),
        result = &mut client => {
            result?;
            return match direction {
                Direction::Push => Ok(SessionEnd::DestinationEnded),
                // EOF closes the sole producer. Consume its accepted tail.
                Direction::Pull => tokio::select! {
                    _ = stop.cancelled() => Ok(SessionEnd::Stopped),
                    result = media => result.map(|()| SessionEnd::SourceEnded),
                },
            };
        }
        result = &mut media => match result {
            Err(error) => Err(error),
            Ok(()) => tokio::select! {
                _ = stop.cancelled() => Ok(SessionEnd::Stopped),
                result = timeout(DRAIN, &mut client) => {
                    result.map_err(|_| RelayError::DrainTimeout)??;
                    return Ok(SessionEnd::SourceEnded);
                }
            },
        },
    };
    // The feedback producer leaves a slot for Stop. A closed receiver
    // means the client has already started its own cleanup.
    if let Err(mpsc::error::TrySendError::Full(_)) = commands.try_send(ClientControl::Stop) {
        tracing::warn!(
            operation = "relay.stop",
            "relay control channel full during shutdown"
        );
    }
    match timeout(STOP, client).await {
        Ok(Ok(())) => {}
        Ok(Err(error))
            if matches!(
                yams_diagnostics::find_source::<ClientUtilsError>(&error),
                Some(ClientUtilsError::Cancelled | ClientUtilsError::SinkClosed)
            ) => {}
        Ok(Err(error)) => log_failure!(
            WARN,
            "relay.stop",
            &error,
            error.diagnostic_or("relay.stop"),
            "client failed during relay shutdown"
        ),
        Err(_) => tracing::warn!(
            operation = "relay.stop",
            "relay client shutdown deadline elapsed"
        ),
    }
    interrupted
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
    async fn local_failure_notifies_transport_and_bounds_shutdown_without_losing_the_cause() {
        let (commands, mut controls) = mpsc::channel(2);
        commands.try_send(ClientControl::RequestKeyFrame).unwrap();
        let mut saw_stop = false;
        let client = async {
            assert_eq!(controls.recv().await, Some(ClientControl::RequestKeyFrame));
            assert_eq!(controls.recv().await, Some(ClientControl::Stop));
            saw_stop = true;
            std::future::pending().await
        };
        let start = Instant::now();
        let result = drive(
            Direction::Pull,
            &CancellationToken::new(),
            commands,
            client,
            async { Err(RelayError::MediaTimeout) },
        )
        .await;
        assert!(saw_stop);
        assert!(matches!(result, Err(RelayError::MediaTimeout)));
        assert_eq!(start.elapsed(), STOP);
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
