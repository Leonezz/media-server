//! Preserve distinct fill requests during setup. Stop remains immediately actionable.
use std::{collections::VecDeque, future::pending, ops::ControlFlow, time::Instant};

use client_utils::{sink::ClientControl, tap::WireTap};
use moq_formats::{
    primitives::FullTrackName,
    transport::params::{GroupOrder, LocationFilter},
};
use tokio::{sync::mpsc, time};

use super::MoqControl;
use crate::{
    engine::{MAX_PENDING_FILLS, MoqClientEngine},
    errors::{MoqClientError, MoqClientResult, TimeoutStage},
};

pub(super) async fn receive<C>(rx: &mut Option<mpsc::Receiver<C>>) -> Option<C> {
    match rx {
        Some(r) => r.recv().await,
        None => pending().await,
    }
}

/// During DNS, SETUP and catalog negotiation only Stop is immediately
/// actionable. Layer choice is a preference; fill requests are distinct.
#[derive(Default)]
pub(super) struct PendingControls {
    layer: Option<String>,
    keyframe: bool,
    fills: VecDeque<(FullTrackName, LocationFilter, Option<GroupOrder>)>,
}

impl PendingControls {
    pub(super) fn queue(&mut self, command: MoqControl) -> MoqClientResult<ControlFlow<()>> {
        match command {
            MoqControl::Client(ClientControl::Stop) => return Ok(ControlFlow::Break(())),
            MoqControl::Client(ClientControl::SelectLayer(name)) => self.layer = Some(name),
            MoqControl::Client(ClientControl::RequestKeyFrame) => self.keyframe = true,
            MoqControl::Fill {
                track,
                filter,
                group_order,
            } => {
                if self.fills.len() >= MAX_PENDING_FILLS {
                    return Err(MoqClientError::ControlQueueFull);
                }
                self.fills.push_back((track, filter, group_order));
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    pub(super) fn has_fills(&self) -> bool {
        !self.fills.is_empty()
    }

    pub(super) fn dispatch<T: WireTap>(&mut self, now: Instant, engine: &mut MoqClientEngine<T>) {
        if let Some(name) = self.layer.take() {
            engine.select_video_track(now, name);
        }
        if !engine.is_subscribe_setup_completed() || engine.protocol_failure().is_some() {
            return;
        }
        if std::mem::take(&mut self.keyframe) {
            let _ = engine.request_keyframe(now);
        }
        while let Some((track, filter, order)) = self.fills.pop_front() {
            if engine.request_fill(now, &track, filter, order).is_none() {
                // A peer may limit outstanding updates per request stream.
                // Retry only an update that was never committed.
                if engine.protocol_failure().is_none() {
                    self.fills.push_front((track, filter, order));
                }
                break;
            }
        }
    }
}

pub(super) enum SetupOutcome<V> {
    Connected(V),
    Stopped,
}

pub(super) async fn await_setup_with_controls<V, C: Into<MoqControl>>(
    setup_deadline: Instant,
    session: &client_utils::sink::SessionOptions,
    control_rx: &mut Option<mpsc::Receiver<C>>,
    controls: &mut PendingControls,
    timeout_stage: TimeoutStage,
    fut: impl std::future::Future<Output = MoqClientResult<V>>,
) -> MoqClientResult<SetupOutcome<V>> {
    tokio::pin!(fut);
    let deadline = time::Instant::from_std(setup_deadline);
    loop {
        tokio::select! {
            biased;
            _ = session.cancellation.cancelled() => {
                return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
            }
            _ = time::sleep_until(deadline) => {
                return Err(MoqClientError::Timeout(timeout_stage));
            }
            ctrl = receive(control_rx) => {
                if let Some(command) = ctrl {
                    if controls.queue(command.into())?.is_break() {
                        return Ok(SetupOutcome::Stopped);
                    }
                } else {
                    *control_rx = None;
                }
            }
            res = &mut fut => {
                return res.map(SetupOutcome::Connected);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use client_utils::{errors::ClientUtilsError, sink::SessionOptions};

    use super::*;

    #[test]
    fn early_fills_are_distinct_and_bounded_while_stop_is_always_available() {
        use moq_formats::primitives::TrackNamespace;

        let mut pending = PendingControls::default();
        let fill = |groups| MoqControl::Fill {
            track: FullTrackName::new(TrackNamespace::from_yams_stream("live", "demo"), "video"),
            filter: LocationFilter::RelativeStart { groups },
            group_order: None,
        };
        for n in 0..MAX_PENDING_FILLS {
            assert!(pending.queue(fill(n as u64)).unwrap().is_continue());
        }
        assert!(matches!(
            pending.queue(fill(99)),
            Err(MoqClientError::ControlQueueFull)
        ));
        assert_eq!(pending.fills.len(), MAX_PENDING_FILLS);
        assert!(
            pending
                .queue(ClientControl::Stop.into())
                .unwrap()
                .is_break()
        );
    }

    #[tokio::test]
    async fn await_setup_with_controls_honors_stop_and_cancellation_during_dns_connect() {
        let session = SessionOptions::default();
        let (ctrl_tx, ctrl_rx) = mpsc::channel(4);
        let mut control_rx = Some(ctrl_rx);
        let mut early = PendingControls::default();
        ctrl_tx.send(ClientControl::RequestKeyFrame).await.unwrap();
        ctrl_tx.send(ClientControl::Stop).await.unwrap();

        let outcome = await_setup_with_controls(
            Instant::now() + Duration::from_secs(5),
            &session,
            &mut control_rx,
            &mut early,
            TimeoutStage::SubscribeSetup,
            pending::<MoqClientResult<()>>(),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, SetupOutcome::Stopped));
        assert!(early.keyframe);

        let cancel_session = SessionOptions::default();
        cancel_session.cancellation.cancel();
        let mut no_ctrl: Option<mpsc::Receiver<ClientControl>> = None;
        let err = await_setup_with_controls(
            Instant::now() + Duration::from_secs(5),
            &cancel_session,
            &mut no_ctrl,
            &mut PendingControls::default(),
            TimeoutStage::PublishSetup,
            pending::<MoqClientResult<()>>(),
        )
        .await
        .err()
        .expect("cancelled token must fail setup");
        assert!(matches!(
            err,
            MoqClientError::ClientUtils(ClientUtilsError::Cancelled)
        ));
    }
}
