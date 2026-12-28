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
                    MoqClientEngineEvent::FetchCompleted(batch) => {
                        return Ok(batch);
                    }
                    // A required catalog subscription failed before the batch was ready.
                    MoqClientEngineEvent::ObjectRejected { error, .. } => return Err(error.into()),
                    MoqClientEngineEvent::PublishFailed(error) => return Err(error.into()),
                    MoqClientEngineEvent::RequestRejected {
                        code, retry_after, ..
                    } => {
                        return Err(MoqClientError::RequestRejected { code, retry_after });
                    }
                    MoqClientEngineEvent::ProtocolError(error) => {
                        return Err(MoqClientError::Proto(error));
                    }
                    MoqClientEngineEvent::Closed(reason) => {
                        return Err(MoqClientError::ConnectionClosed(reason));
                    }
                    MoqClientEngineEvent::PublishDone { status_code, .. }
                        if status_code
                            != moq_formats::transport::error_codes::PublishDoneCode::TrackEnded =>
                    {
                        return Err(MoqClientError::PublishDone { status_code });
                    }
                    MoqClientEngineEvent::PublishDone { .. }
                    | MoqClientEngineEvent::FillAborted { .. }
                    | MoqClientEngineEvent::SetupCompleted { .. }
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
