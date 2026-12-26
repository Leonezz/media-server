//! Admission for live datagram publishers. An overloaded source can drop a sample,
//! but the demuxer may never repeat the configuration needed by the next sample.
use std::ops::ControlFlow;

use media_core::MediaFrame;
use stream_center::events::{Publication, PublishError};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use yams_diagnostics::FailureCount;

pub struct LiveIngress<'a> {
    publication: &'a Publication,
    stop: &'a CancellationToken,
    expires_at: Option<Instant>,
    session_id: &'a str,
    drops: FailureCount,
}

impl<'a> LiveIngress<'a> {
    pub fn new(
        publication: &'a Publication,
        stop: &'a CancellationToken,
        expires_at: Option<Instant>,
        session_id: &'a str,
    ) -> Self {
        Self {
            publication,
            stop,
            expires_at,
            session_id,
            drops: FailureCount::default(),
        }
    }

    /// Keep the frame in the session task until admitted. No task or timer is
    /// created on the uncontended path. A break always ends this publication.
    pub async fn send(&mut self, frame: MediaFrame, idle: std::time::Instant) -> ControlFlow<()> {
        let deadline = self
            .expires_at
            .map_or(Instant::from_std(idle), |expiry| expiry.min(idle.into()));
        if self.stop.is_cancelled() || Instant::now() >= deadline {
            return ControlFlow::Break(());
        }
        let result = match self.publication.try_send(frame) {
            Err(PublishError::Full(frame)) if frame.is_sequence_header() => {
                tokio::select! {
                    biased;
                    _ = self.stop.cancelled() => return ControlFlow::Break(()),
                    _ = tokio::time::sleep_until(deadline) => {
                        tracing::warn!(operation = "live.ingress_timeout", session_id = self.session_id,
                            "configuration admission exceeded the session deadline");
                        return ControlFlow::Break(());
                    }
                    result = self.publication.send(*frame) => result,
                }
            }
            Err(PublishError::Full(_)) => {
                if let Some(count) = self.drops.record() {
                    tracing::debug!(
                        operation = "live.ingress_full",
                        session_id = self.session_id,
                        count,
                        "live publication dropped a sample"
                    );
                }
                return ControlFlow::Continue(());
            }
            result => result,
        };
        if let Err(err) = result {
            tracing::warn!(
                operation = "live.ingress",
                session_id = self.session_id,
                code = err.reason().code(),
                "publication rejected a frame"
            );
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}
