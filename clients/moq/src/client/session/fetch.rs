//! Standalone FETCH shares the connection lifecycle with persistent sessions.
use client_utils::tap::WireTap;
use tokio::time;

use super::{Session, clock_now, sleep_until_optional};
use crate::{
    engine::{MoqClientEngineEvent, MoqFetchBatch},
    errors::{MoqClientError, MoqClientResult, TimeoutStage},
};

impl<T: WireTap> Session<'_, T> {
    pub(in crate::client) async fn fetch(&mut self) -> MoqClientResult<MoqFetchBatch> {
        let cancel = &self.config.session.cancellation;
        let overall_deadline = time::Instant::now()
            .checked_add(self.config.idle_timeout)
            .ok_or(moq_proto::errors::MoqProtoError::TimeoutOverflow("idle"))?
            .into_std();

        loop {
            self.flush().await?;

            for ev in self.engine.poll_events() {
                match ev {
                    MoqClientEngineEvent::FetchCompleted(mut batch) => {
                        batch.bytes_received = self.bytes_received;
                        batch.bytes_sent = self.bytes_sent;
                        return Ok(batch);
                    }
                    // A required catalog subscription failed before the batch was ready.
                    MoqClientEngineEvent::ObjectRejected { error, .. } => return Err(error.into()),
                    MoqClientEngineEvent::PublishFailed(error) => return Err(error.into()),
                    MoqClientEngineEvent::RequestRejected { code, .. } => {
                        return Err(MoqClientError::RequestRejected { code });
                    }
                    MoqClientEngineEvent::ProtocolError(error) => {
                        return Err(MoqClientError::Proto(error));
                    }
                    MoqClientEngineEvent::Closed(reason) => {
                        return Err(MoqClientError::ConnectionClosed(reason));
                    }
                    MoqClientEngineEvent::SetupCompleted { .. }
                    | MoqClientEngineEvent::VideoTrack { .. }
                    | MoqClientEngineEvent::MediaInterrupted { .. }
                    | MoqClientEngineEvent::Frame(_)
                    | MoqClientEngineEvent::PublishReady
                    | MoqClientEngineEvent::KeyframeRequested
                    | MoqClientEngineEvent::Goaway { .. } => {}
                }
            }

            let now = clock_now();
            if now >= overall_deadline {
                return Err(MoqClientError::Timeout(TimeoutStage::StandaloneFetch));
            }

            self.engine.drive(now);
            let next = self.flush().await?;
            let next_deadline = Some(next.map_or(overall_deadline, |d| d.min(overall_deadline)));

            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                }
                result = self.receive() => result?,

                () = sleep_until_optional(next_deadline) => {
                    self.handle_timeout()?;
                }
            }
        }
    }
}
