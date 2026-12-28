//! Subscription EOF is valid only after negotiation. Drain the accepted
//! prefix after transport shutdown and preserve the first protocol failure.
use std::sync::Arc;

use client_utils::{
    errors::{ClientUtilsError, ClientUtilsResult},
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SequencedMediaFrame,
        SessionOptions, settle_delivery,
    },
    tap::WireTap,
};
use media_core::delivery::DeliveryPolicy;
use moq_proto::connection_driver::ConnectionClose;
use tokio::sync::mpsc;
use yams_diagnostics::{Diagnostic, FailureCount, log_failure};

use super::{Session, clock_now, sleep_until_optional};
use crate::{
    client::{
        MoqControl, MoqSessionReport,
        control::{self, PendingControls},
    },
    engine::MoqClientEngineEvent,
    errors::{MoqClientError, MoqClientResult, ObjectFailure},
};

fn handle_rejected_object(
    policy: &DeliveryPolicy,
    error: Arc<ObjectFailure>,
    dropped: &mut FailureCount,
) -> MoqClientResult<()> {
    if !matches!(policy, DeliveryPolicy::Live { .. })
        || matches!(
            *error,
            ObjectFailure::Catalog(_) | ObjectFailure::TrackProperties(_)
        )
    {
        return Err(error.into());
    }
    if let Some(count) = dropped.record() {
        log_failure!(
            WARN,
            "moq.live_drop",
            error.as_ref(),
            error.diagnostic_or("moq.invalid_object"),
            "MoQ media object dropped",
            dropped = count
        );
    }
    Ok(())
}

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
    ) -> MoqClientResult<MoqSessionReport> {
        let config = self.config;
        let result = self
            .subscribe(&mut delivery, &mut control_rx, &mut controls)
            .await;
        if matches!(
            result,
            Ok(PullEnd::Stopped) | Err(MoqClientError::ClientUtils(ClientUtilsError::Cancelled))
        ) {
            let settled = settle_delivery(
                "moq.subscription.settle",
                result.map(drop),
                delivery.flush_ready(),
            );
            return self.finish_report(settled, delivery.delivered()).await;
        }
        let (result, report) = self.finish_measured(result.map(drop)).await;
        let drained = drain_delivery_before_exit(&config.session, &mut delivery, &mut control_rx)
            .await
            .and_then(|()| delivery.flush_ready());
        let () = settle_delivery("moq.subscription.drain", result, drained)?;
        Ok(MoqSessionReport {
            frames_delivered: delivery.delivered(),
            ..report
        })
    }

    async fn subscribe<S: FrameSink, C: Into<MoqControl> + Send>(
        &mut self,
        delivery: &mut DeliveryDriver<S>,
        control_rx: &mut Option<mpsc::Receiver<C>>,
        controls: &mut PendingControls,
    ) -> MoqClientResult<PullEnd> {
        let cancel = &self.config.session.cancellation;
        let mut dropped = FailureCount::default();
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
                    MoqClientEngineEvent::ObjectRejected {
                        error,
                        needs_video_keyframe,
                    } => {
                        handle_rejected_object(&self.config.session.delivery, error, &mut dropped)?;
                        if needs_video_keyframe {
                            delivery.require_video_keyframe();
                        }
                        continue;
                    }
                    MoqClientEngineEvent::Frame(item) => {
                        if !offer_frame(&self.config.session, delivery, control_rx, controls, item)
                            .await?
                        {
                            return Ok(PullEnd::Stopped);
                        }
                        continue;
                    }
                    MoqClientEngineEvent::RequestRejected {
                        code, retry_after, ..
                    } => MoqClientError::RequestRejected { code, retry_after },
                    MoqClientEngineEvent::ProtocolError(error) => MoqClientError::Proto(error),
                    MoqClientEngineEvent::Closed(reason) => {
                        if reason == ConnectionClose::UpstreamEnded
                            && self.engine.can_accept_clean_upstream_eof()
                            && !controls.has_fills()
                        {
                            return Ok(PullEnd::Eof);
                        }
                        MoqClientError::ConnectionClosed(reason)
                    }
                    MoqClientEngineEvent::PublishFailed(error) => error.into(),
                    MoqClientEngineEvent::PublishDone { status_code, .. }
                        if status_code
                            != moq_formats::transport::error_codes::PublishDoneCode::TrackEnded =>
                    {
                        return Err(MoqClientError::PublishDone { status_code });
                    }
                    MoqClientEngineEvent::PublishDone { .. }
                    | MoqClientEngineEvent::FillAborted { .. }
                    | MoqClientEngineEvent::SetupCompleted { .. }
                    | MoqClientEngineEvent::FetchCompleted(_)
                    | MoqClientEngineEvent::PublishReady
                    | MoqClientEngineEvent::KeyframeRequested
                    | MoqClientEngineEvent::Goaway { .. } => continue,
                };
                return Err(failure);
            }

            if self.engine.subscriptions_finished() && !controls.has_fills() {
                return Ok(PullEnd::Eof);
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

/// A single QUIC poll may release an entire fill and queued live objects. Give a ready
/// sink its start/flush steps between frames. Only wait when Ordered has run
/// out of capacity, keeping Stop, cancellation and the sink deadlines live.
async fn offer_frame<S: FrameSink, C: Into<MoqControl> + Send>(
    session: &SessionOptions,
    delivery: &mut DeliveryDriver<S>,
    control_rx: &mut Option<mpsc::Receiver<C>>,
    controls: &mut PendingControls,
    item: SequencedMediaFrame,
) -> MoqClientResult<bool> {
    let mut steps = 0;
    while !delivery.is_idle() || delivery.is_terminated() {
        let room = delivery.can_accept(&item);
        if room && steps >= 2 {
            break;
        }
        tokio::select! {
            biased;
            _ = session.cancellation.cancelled() => return Err(ClientUtilsError::Cancelled.into()),
            command = control::receive(control_rx) => match command {
                Some(command) => if controls.queue(command.into())?.is_break() {
                    return Ok(false);
                },
                None => *control_rx = None,
            },
            progress = delivery.progress() => {
                match progress? {
                    DeliveryProgress::Advanced => steps += 1,
                    DeliveryProgress::RequestKeyframe => {
                        let _ = controls.queue(MoqControl::Client(ClientControl::RequestKeyFrame))?;
                    }
                    DeliveryProgress::ConsumerClosed => return Ok(false),
                }
            }
            _ = std::future::ready(()), if room => break,
        }
    }
    delivery.offer(item)?;
    Ok(true)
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

#[test]
fn late_subscription_objects_are_visible_live_drops_and_ordered_failures() {
    use moq_formats::primitives::{GroupId, ObjectId, SubgroupId, TrackAlias};
    let error = Arc::new(ObjectFailure::LateGroup {
        alias: TrackAlias(2),
        group: GroupId(5),
        subgroup: Some(SubgroupId(0)),
        object: ObjectId(8),
        newer: GroupId(7),
    });
    let reason = yams_diagnostics::Diagnostic::diagnostic(error.as_ref()).unwrap();
    assert!(!reason.fields().iter().any(|f| f.key == "datagram"));
    assert!(reason.fields().contains(&yams_diagnostics::Field {
        key: "subgroup",
        value: 0u64.into()
    }));
    let mut dropped = FailureCount::default();
    let result = handle_rejected_object(&DeliveryPolicy::ordered(), error.clone(), &mut dropped);
    assert!(matches!(result, Err(MoqClientError::Object(e)) if Arc::ptr_eq(&error, &e)));
    assert_eq!(dropped.total(), 0);
    handle_rejected_object(&DeliveryPolicy::live(), error, &mut dropped).unwrap();
    assert_eq!(dropped.total(), 1);
}

#[test]
fn only_live_media_recovery_logs_sampled_rejections() {
    use yams_diagnostics::{ContextError, DiagnosticReport, frame, reason, testing::LogBuffer};
    let logs = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let mut dropped = FailureCount::default();
    let make = |wrap: fn(ContextError) -> ObjectFailure| {
        Arc::new(
            ContextError::with_frame(
                std::io::Error::other("PRIVATE_PAYLOAD"),
                frame!("moq.fetch_object", request = 2u64, object = 9u64)
                    .with_reason(reason!("moq.test_invalid")),
            )
            .into_variant(wrap),
        )
    };
    for (policy, error) in [
        (DeliveryPolicy::ordered(), make(ObjectFailure::Fetch)),
        (DeliveryPolicy::ordered(), make(ObjectFailure::Subscription)),
        (DeliveryPolicy::live(), make(ObjectFailure::Catalog)),
    ] {
        let err = handle_rejected_object(&policy, error, &mut dropped).unwrap_err();
        assert!(matches!(err, MoqClientError::Object(_)));
        assert!(
            DiagnosticReport::capture(&err)
                .to_string()
                .contains("object=9")
        );
    }
    assert_eq!(dropped.total(), 0);
    assert!(logs.contents().is_empty());
    for _ in 0..7 {
        handle_rejected_object(
            &DeliveryPolicy::live(),
            make(ObjectFailure::Fetch),
            &mut dropped,
        )
        .unwrap();
    }
    let text = logs.contents();
    assert_eq!(dropped.total(), 7);
    assert_eq!(text.matches("moq.live_drop").count(), 3, "{text}");
    assert!(
        text.contains("request=2") && text.contains("object=9"),
        "{text}"
    );
    assert!(!text.contains("PRIVATE_PAYLOAD"));
}

#[tokio::test]
async fn large_fill_burst_gives_a_writable_ordered_sink_capacity_between_frames() {
    use client_utils::sink::frame_channel;
    use media_core::MediaFrame;

    let session = SessionOptions::ordered();
    let (sink, _rx) = frame_channel(600);
    let mut delivery = DeliveryDriver::new(sink, session.delivery, false).unwrap();
    let mut controls = PendingControls::default();
    let mut rx = None::<mpsc::Receiver<MoqControl>>;
    for frame_seq in 1..=513 {
        let item = SequencedMediaFrame {
            frame_seq,
            received_at: clock_now(),
            frame: MediaFrame::Metadata {
                timestamp_nano: frame_seq,
                metadata: Box::default(),
            },
        };
        assert!(
            offer_frame(&session, &mut delivery, &mut rx, &mut controls, item)
                .await
                .unwrap()
        );
    }
    delivery.drain(false).await.unwrap();
    assert_eq!(delivery.delivered(), 513);
}
