//! Subscription EOF is valid only after negotiation. Drain the accepted
//! prefix after transport shutdown and preserve the first protocol failure.
use client_utils::{
    sink::{ClientControl, DeliveryDriver, DeliveryProgress, FrameSink},
    tap::WireTap,
};
use media_core::delivery::DeliveryPolicy;
use moq_proto::connection_driver::ConnectionClose;
use tokio::sync::mpsc;

use super::{Session, clock_now, sleep_until_optional};
use crate::{
    client::{
        MoqControl,
        control::{self, PendingControls},
    },
    engine::MoqClientEngineEvent,
    errors::{MoqClientError, MoqClientResult},
};

enum PullEnd {
    Stopped,
    Drain(MoqClientResult<()>),
}

impl<T: WireTap> Session<'_, T> {
    pub(in crate::client) async fn pull<S: FrameSink, C: Into<MoqControl> + Send>(
        mut self,
        mut delivery: DeliveryDriver<S>,
        mut control_rx: Option<mpsc::Receiver<C>>,
        mut controls: PendingControls,
    ) -> MoqClientResult<()> {
        let config = self.config;
        let result = self
            .subscribe(&mut delivery, &mut control_rx, &mut controls)
            .await;
        match result {
            Ok(PullEnd::Drain(result)) => {
                let result = self.finish(result).await;
                let drained =
                    drain_delivery_before_exit(&config.session, &mut delivery, &mut control_rx)
                        .await;
                result.and(drained)
            }
            immediate => self.finish(immediate.map(drop)).await,
        }
    }

    async fn subscribe<S: FrameSink, C: Into<MoqControl> + Send>(
        &mut self,
        delivery: &mut DeliveryDriver<S>,
        control_rx: &mut Option<mpsc::Receiver<C>>,
        controls: &mut PendingControls,
    ) -> MoqClientResult<PullEnd> {
        let cancel = &self.config.session.cancellation;
        loop {
            controls.dispatch(clock_now(), &mut self.engine);
            self.flush().await?;

            for ev in self.engine.poll_events() {
                let failure = match ev {
                    MoqClientEngineEvent::VideoTrack { active } => {
                        delivery.set_video_track(active);
                        continue;
                    }
                    MoqClientEngineEvent::MediaInterrupted {
                        code,
                        needs_video_keyframe,
                    } => {
                        if matches!(self.config.session.delivery, DeliveryPolicy::Live { .. }) {
                            if needs_video_keyframe {
                                delivery.require_video_keyframe();
                            }
                            continue;
                        }
                        MoqClientError::MediaInterrupted(code)
                    }
                    MoqClientEngineEvent::Frame(item) => {
                        let Err(error) = delivery.offer(item) else {
                            continue;
                        };
                        error.into()
                    }
                    MoqClientEngineEvent::RequestRejected { code, .. } => {
                        MoqClientError::RequestRejected { code }
                    }
                    MoqClientEngineEvent::ProtocolError(reason) => {
                        moq_proto::errors::MoqProtoError::Protocol(reason).into()
                    }
                    MoqClientEngineEvent::Closed(reason) => {
                        if reason == ConnectionClose::UpstreamEnded
                            && self.engine.can_accept_clean_upstream_eof()
                            && !controls.has_fetches()
                        {
                            return Ok(PullEnd::Drain(Ok(())));
                        }
                        MoqClientError::ConnectionClosed(reason)
                    }
                    MoqClientEngineEvent::PublishFailed(error) => error.into(),
                    MoqClientEngineEvent::SetupCompleted { .. }
                    | MoqClientEngineEvent::FetchCompleted(_)
                    | MoqClientEngineEvent::PublishReady
                    | MoqClientEngineEvent::KeyframeRequested
                    | MoqClientEngineEvent::Goaway { .. } => continue,
                };
                return Ok(PullEnd::Drain(Err(failure)));
            }

            let now = clock_now();
            self.engine.drive(now);
            let mut next_deadline = self.flush().await?;
            if !self.engine.is_subscribe_setup_completed() {
                let now = clock_now();
                if now >= self.setup_deadline {
                    return Err(MoqClientError::Timeout("subscribe setup"));
                }
                next_deadline =
                    Some(next_deadline.map_or(self.setup_deadline, |d| d.min(self.setup_deadline)));
            }

            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                }

                result = delivery.progress() => match result? {
                    DeliveryProgress::Advanced => {}
                    DeliveryProgress::RequestKeyframe => { let _ = self.engine.request_keyframe(clock_now()); }
                    DeliveryProgress::ConsumerClosed => {
                        return Ok(PullEnd::Stopped);
                    }
                },
                ctrl = control::receive(control_rx) => {
                    let Some(command) = ctrl else {
                        *control_rx = None;
                        continue;
                    };
                    if controls.queue(command.into())?.is_break() {
                        return Ok(PullEnd::Stopped);
                    }
                }

                result = self.receive() => result?,

                () = sleep_until_optional(next_deadline) => {
                    self.engine.handle_timeout(clock_now());
                }
            }
        }
    }
}

async fn drain_delivery_before_exit<S: FrameSink, C: Into<MoqControl> + Send>(
    session: &client_utils::sink::SessionOptions,
    delivery: &mut DeliveryDriver<S>,
    control_rx: &mut Option<mpsc::Receiver<C>>,
) -> MoqClientResult<()> {
    let finish_media = delivery.drain(true);
    tokio::pin!(finish_media);
    loop {
        tokio::select! {
            _ = session.cancellation.cancelled() => return Err(client_utils::errors::ClientUtilsError::Cancelled.into()),
            ctrl = control::receive(control_rx) => match ctrl.map(Into::into) {
                Some(MoqControl::Client(ClientControl::Stop)) => return Ok(()),
                Some(_) => {}
                None => *control_rx = None,
            },
            result = &mut finish_media => return result.map_err(Into::into),
        }
    }
}
