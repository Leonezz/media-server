//! Subscription EOF is valid only after negotiation. Drain the accepted
//! prefix after transport shutdown and preserve the first protocol failure.
use client_utils::{
    errors::{ClientUtilsError, ClientUtilsResult},
    sink::{ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, settle_delivery},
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
    Eof,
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
        if matches!(
            result,
            Ok(PullEnd::Stopped) | Err(MoqClientError::ClientUtils(ClientUtilsError::Cancelled))
        ) {
            return self.finish(result.map(drop)).await;
        }
        let result = self.finish(result.map(drop)).await;
        let drained =
            drain_delivery_before_exit(&config.session, &mut delivery, &mut control_rx).await;
        settle_delivery("moq.subscription.drain", result, drained)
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
                    MoqClientEngineEvent::ProtocolError(error) => MoqClientError::Proto(error),
                    MoqClientEngineEvent::Closed(reason) => {
                        if reason == ConnectionClose::UpstreamEnded
                            && self.engine.can_accept_clean_upstream_eof()
                            && !controls.has_fetches()
                        {
                            return Ok(PullEnd::Eof);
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
                return Err(failure);
            }

            let now = clock_now();
            self.engine.drive(now);
            let next_deadline = self.flush().await?;

            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(ClientUtilsError::Cancelled.into());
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
                    self.handle_timeout()?;
                }
            }
        }
    }
}

async fn drain_delivery_before_exit<S: FrameSink, C: Into<MoqControl> + Send>(
    session: &client_utils::sink::SessionOptions,
    delivery: &mut DeliveryDriver<S>,
    control_rx: &mut Option<mpsc::Receiver<C>>,
) -> ClientUtilsResult<()> {
    let finish_media = delivery.drain(true);
    tokio::pin!(finish_media);
    loop {
        tokio::select! {
            _ = session.cancellation.cancelled() => return Err(ClientUtilsError::Cancelled),
            ctrl = control::receive(control_rx) => match ctrl.map(Into::into) {
                Some(MoqControl::Client(ClientControl::Stop)) => return Ok(()),
                Some(_) => {}
                None => *control_rx = None,
            },
            result = &mut finish_media => return result,
        }
    }
}
