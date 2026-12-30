use std::{sync::Arc, time::Duration};

use client_utils::{errors::ClientUtilsError, sink::ClientControl};
use futures::future::BoxFuture;
use media_core::MediaFrame;
use stream_center::{
    errors::{StreamCenterError, StreamCenterResult},
    events::PublicationTracks,
};
use stream_types::{EndpointInfo, PublicationId};
use tokio::{
    sync::mpsc,
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use yams_diagnostics::{ContextError, Diagnostic, ResultExt, frame, log_failure};

use crate::{Direction, JobPhase, RelayError, service::StatusWriter};

const DRAIN: Duration = Duration::from_secs(3);
const STOP: Duration = Duration::from_secs(1);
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

/// A client owns its protocol shutdown (TEARDOWN, deleteStream, etc.).
/// Keep polling it on local cancellation and preserve any earlier media error.
pub(crate) async fn drive(
    direction: Direction,
    session_id: Uuid,
    stop: &CancellationToken,
    commands: mpsc::Sender<ClientControl>,
    client: impl Future<Output = Result<(), RelayError>> + Send,
    media: impl Future<Output = Result<(), RelayError>>,
) -> Result<SessionEnd, RelayError> {
    if stop.is_cancelled() {
        return Ok(SessionEnd::Stopped);
    }
    // Prove Send here so the worker's nested select and drain futures
    // don't have to traverse the client's entire mux state.
    let mut client: BoxFuture<'_, _> = Box::pin(client);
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
                    result.ctx(RelayError::DrainTimeout, |_| frame!("relay.drain",timeout_ms = DRAIN.as_millis() as u64))??;
                    return Ok(SessionEnd::SourceEnded);
                }
            },
        },
    };
    // The feedback producer leaves a slot for Stop. A closed receiver
    // means the client has already started its own cleanup.
    if let Err(mpsc::error::TrySendError::Full(_)) = commands.try_send(ClientControl::Stop) {
        tracing::warn!(
            operation = "relay.stop", code = "relay.control_full", %session_id,
            capacity = commands.max_capacity(), timeout_ms = STOP.as_millis() as u64,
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
            "client failed during relay shutdown",
            session_id = tracing::field::display(session_id)
        ),
        Err(error) => log_failure!(
            WARN,
            "relay.stop",
            &error,
            yams_diagnostics::reason!("relay.stop_timeout", timeout_ms = STOP.as_millis() as u64),
            "relay client shutdown deadline elapsed",
            session_id = tracing::field::display(session_id)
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
    status: Option<Arc<StatusWriter>>,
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

    pub(crate) fn monitored(status: &Arc<StatusWriter>) -> Self {
        status.update(|s| {
            s.phase = JobPhase::Waiting;
            s.session_id = None;
            s.publication = None;
            s.claiming = false;
            s.samples = 0;
            s.tracks = None;
            s.retry_at = None;
        });
        Self {
            status: Some(status.clone()),
            ..Self::new()
        }
    }

    /// Identity travels with the center request. A cancelled claim can still
    /// commit and be released without ever starting a client connection.
    pub(crate) fn session(&self, protocol: crate::Protocol) -> media_events::relay::Session {
        media_events::relay::Session {
            id: self.id,
            job_revision: self.status.as_deref().map(StatusWriter::revision),
            protocol,
        }
    }

    pub(crate) fn connecting(&mut self) {
        // An inactive local source may have waited arbitrarily long.
        self.deadline = Instant::now() + MEDIA_IDLE;
        if let Some(status) = &self.status {
            status.update(|s| {
                s.phase = JobPhase::Connecting;
                s.session_id = Some(self.id);
                s.attempts = s.attempts.saturating_add(1);
            });
        }
    }

    pub(crate) fn claiming(&self) {
        if let Some(status) = &self.status {
            status.update(|s| s.claiming = true);
        }
    }

    pub(crate) fn bound(&mut self, id: PublicationId, tracks: Option<PublicationTracks>) {
        self.publication = Some(id);
        if let Some(status) = &self.status {
            status.update(|s| {
                s.claiming = false;
                s.publication = Some(id);
                s.tracks = tracks;
            });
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
            status.update(|s| {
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
            status.update(|s| {
                s.phase = JobPhase::Releasing;
                s.samples = self.samples;
            });
        }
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
    async fn drain_timeout_keeps_the_source_and_budget() {
        let (commands, _controls) = mpsc::channel(1);
        let error = drive(
            Direction::Push,
            Uuid::now_v7(),
            &CancellationToken::new(),
            commands,
            std::future::pending(),
            async { Ok(()) },
        )
        .await
        .unwrap_err();
        assert!(matches!(error, RelayError::DrainTimeout(_)));
        assert!(yams_diagnostics::find_source::<tokio::time::error::Elapsed>(&error).is_some());
        let report = yams_diagnostics::DiagnosticReport::capture(&error).to_string();
        assert!(
            report.contains("relay.drain") && report.contains("timeout_ms=3000"),
            "{report}"
        );
    }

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
            Uuid::now_v7(),
            &CancellationToken::new(),
            commands,
            client,
            async { Err(RelayError::EmptySource) },
        )
        .await;
        assert!(saw_stop);
        assert!(matches!(result, Err(RelayError::EmptySource)));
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
            if matches!(*cleanup, RelayError::CloseTimeout(_))));
        assert!(matches!(
            Attempt::new()
                .release(Ok(SessionEnd::Stopped), std::future::pending())
                .await,
            Err(RelayError::CloseTimeout(_))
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
