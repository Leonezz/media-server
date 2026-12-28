use super::{FrameSink, SequencedMediaFrame};
use crate::errors::{ClientUtilsError, ClientUtilsResult};
use media_core::delivery::{DeliveryError, DeliveryPolicy, LiveBacklog, Offer};
use std::{
    collections::VecDeque,
    future::poll_fn,
    pin::Pin,
    task::{Context, Poll},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use yams_diagnostics::log_failure;

/// A parser or transport can fail after producing a valid prefix. Return
/// that first error even if the Sink fails while accepting or draining it.
/// After a clean upstream result, the Sink owns the outcome.
pub fn settle_delivery<T, E: From<ClientUtilsError>>(
    stage: &'static str,
    upstream: Result<(), E>,
    delivery: ClientUtilsResult<T>,
) -> Result<T, E> {
    match upstream {
        Ok(()) => delivery.map_err(Into::into),
        Err(primary) => {
            if let Err(error) = delivery
                && !matches!(
                    error,
                    ClientUtilsError::Cancelled | ClientUtilsError::SinkClosed
                )
            {
                log_failure!(
                    WARN,
                    "client.delivery",
                    &error,
                    error.reason(),
                    "secondary failure delivering the accepted prefix",
                    stage = stage
                );
            }
            Err(primary)
        }
    }
}

#[derive(Clone, Debug)]
pub struct SessionOptions {
    pub delivery: DeliveryPolicy,
    /// Independent of the bounded feedback channel. A cloned client may use
    /// child tokens so terminating one session never cancels its siblings.
    pub cancellation: CancellationToken,
}
impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            delivery: DeliveryPolicy::live(),
            cancellation: CancellationToken::new(),
        }
    }
}
impl SessionOptions {
    pub fn ordered() -> Self {
        Self {
            delivery: DeliveryPolicy::ordered(),
            cancellation: CancellationToken::new(),
        }
    }
    /// During setup these protocols have no negotiated feedback path yet.
    /// A closed feedback channel is inert. Explicit Stop still interrupts DNS,
    /// TLS, authentication and the initial media probe.
    pub async fn setup<T, E: From<ClientUtilsError>>(
        &self,
        controls: &mut Option<&mut tokio::sync::mpsc::Receiver<super::ClientControl>>,
        operation: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        self.until_stopped(controls, operation)
            .await?
            .ok_or_else(|| ClientUtilsError::Cancelled.into())
    }

    /// Keep one operation in flight when feedback no longer applies. A Stop
    /// is a clean interruption (None), independent of hard cancellation.
    pub async fn until_stopped<T, E: From<ClientUtilsError>>(
        &self,
        controls: &mut Option<&mut tokio::sync::mpsc::Receiver<super::ClientControl>>,
        operation: impl Future<Output = Result<T, E>>,
    ) -> Result<Option<T>, E> {
        tokio::pin!(operation);
        loop {
            if self.cancellation.is_cancelled() {
                return Err(ClientUtilsError::Cancelled.into());
            }
            tokio::select! {
                _ = self.cancellation.cancelled() => return Err(ClientUtilsError::Cancelled.into()),
                command = async { controls.as_deref_mut().unwrap().recv().await }, if controls.is_some() => match command {
                    Some(super::ClientControl::Stop) => return Ok(None),
                    Some(_) => {},
                    None => *controls = None,
                },
                result = &mut operation => return result.map(Some),
            }
        }
    }

    pub async fn until_cancelled<T, E: From<ClientUtilsError>>(
        &self,
        operation: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        tokio::select! {
            biased;
            _=self.cancellation.cancelled()=>Err(ClientUtilsError::Cancelled.into()),
            result=operation=>result,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryProgress {
    Advanced,
    RequestKeyframe,
    ConsumerClosed,
}
enum Queue {
    Ordered {
        items: VecDeque<(Instant, SequencedMediaFrame)>,
        bytes: usize,
    },
    Live(Box<LiveBacklog<SequencedMediaFrame>>),
}
/// Keep the sole in-flight operation in the Sink. Dropping progress() only
/// cancels the wait. Never submit an item twice after start_send succeeds.
pub struct DeliveryDriver<S> {
    sink: S,
    queue: Queue,
    policy: DeliveryPolicy,
    ready_due: Option<Instant>,
    flush_due: Option<Instant>,
    feedback: bool,
    submitted: u64,
    delivered: u64,
    // Never poll a failed or closed Sink again, even from an error drain.
    terminated: bool,
}

impl<S: FrameSink> DeliveryDriver<S> {
    /// `video` enables decoder recovery. The caller confirms the track once
    /// playback starts, since a requested video track may be negotiated away.
    pub fn new(sink: S, policy: DeliveryPolicy, video: bool) -> ClientUtilsResult<Self> {
        policy.validate()?;
        let queue = match policy {
            DeliveryPolicy::Ordered { .. } => Queue::Ordered {
                items: VecDeque::new(),
                bytes: 0,
            },
            DeliveryPolicy::Live {
                limits,
                recovery_timeout,
            } => Queue::Live(Box::new(LiveBacklog::new(limits, recovery_timeout, video)?)),
        };
        Ok(Self {
            sink,
            queue,
            policy,
            ready_due: None,
            flush_due: None,
            feedback: false,
            submitted: 0,
            delivered: 0,
            terminated: false,
        })
    }
    /// Start the first-keyframe deadline only for a confirmed active track.
    /// Repeated announcements never extend an outstanding deadline.
    pub fn set_video_track(&mut self, active: bool) {
        if let Queue::Live(q) = &mut self.queue {
            let waiting = q.waiting_for_keyframe();
            q.set_video_track(active, tokio::time::Instant::now().into_std());
            self.feedback = q.waiting_for_keyframe() && (!waiting || self.feedback);
        }
    }
    pub fn require_video_keyframe(&mut self) {
        if let Queue::Live(q) = &mut self.queue {
            let waiting = q.waiting_for_keyframe();
            q.require_video_keyframe(tokio::time::Instant::now().into_std());
            self.feedback = q.waiting_for_keyframe() && (!waiting || self.feedback);
        }
    }

    pub fn offer(&mut self, item: SequencedMediaFrame) -> ClientUtilsResult<()> {
        if self.terminated {
            return Err(ClientUtilsError::SinkClosed);
        }
        let now = tokio::time::Instant::now().into_std();
        match &mut self.queue {
            Queue::Live(q) => {
                // A decoder restart requests one keyframe. Deltas received
                // while waiting must not each generate fresh RTCP feedback.
                let waiting = q.waiting_for_keyframe();
                if let Err(error) = q.offer(item, now) {
                    // Expiry is terminal whichever of offer and progress sees
                    // it first. A rejected batch still allows a prefix drain.
                    self.terminated = error == DeliveryError::RecoveryTimeout;
                    return Err(error.into());
                }
                self.feedback = q.waiting_for_keyframe() && (!waiting || self.feedback);
            }
            Queue::Ordered { items, bytes } => {
                let limits = self.policy.limits();
                let size = item.frame.retained_bytes();
                if size > limits.max_bytes() {
                    return Err(DeliveryError::FrameTooLarge.into());
                }
                if items.len() >= limits.max_frames() || *bytes + size > limits.max_bytes() {
                    return Err(DeliveryError::Overloaded.into());
                }
                *bytes += size;
                items.push_back((now, item));
            }
        }
        Ok(())
    }
    /// A pausable transport can keep the next frame outside the driver and
    /// continue to service cancellation while ordered delivery drains.
    pub fn can_accept(&self, item: &SequencedMediaFrame) -> bool {
        if self.terminated {
            return false;
        }
        match &self.queue {
            Queue::Live(_) => true,
            Queue::Ordered { items, bytes } => {
                let limits = self.policy.limits();
                let size = item.frame.retained_bytes();
                size > limits.max_bytes()
                    || (items.len() < limits.max_frames() && *bytes + size <= limits.max_bytes())
            }
        }
    }
    /// Frames handed to [`FrameSink::start_send`], including any item still awaiting [`FrameSink::poll_flush`].
    pub fn submitted(&self) -> u64 {
        self.submitted
    }
    /// Frames accepted and flushed by the [`FrameSink`] (`poll_flush` returned `Ready(Ok(()))`).
    pub fn delivered(&self) -> u64 {
        self.delivered
    }
    /// Settle an already-completed in-flight flush without waiting on a blocked [`FrameSink`].
    ///
    /// Returns `Ok(())` when no flush is pending, when the flush is still `Poll::Pending`, when it
    /// succeeds (`delivered` increments by 1), or when the consumer closed (`SinkClosed`). Any
    /// other terminal `FrameSink` error is propagated so `Stop` never masks an I/O failure.
    pub fn flush_ready(&mut self) -> ClientUtilsResult<()> {
        if self.terminated || self.flush_due.is_none() {
            return Ok(());
        }
        let mut cx = Context::from_waker(std::task::Waker::noop());
        match Pin::new(&mut self.sink).poll_flush(&mut cx) {
            Poll::Ready(Ok(())) => {
                self.flush_due = None;
                self.delivered += 1;
                Ok(())
            }
            Poll::Ready(Err(err)) => {
                self.terminated = true;
                match err.into() {
                    ClientUtilsError::SinkClosed => Ok(()),
                    other => Err(other),
                }
            }
            Poll::Pending => Ok(()),
        }
    }
    /// Explicit Stop with a borrowed sink: commit the immediately writable
    /// prefix, including the last flush, without waiting for future readiness.
    /// Do not close a sink owned by the caller.
    pub fn drain_ready(&mut self) -> ClientUtilsResult<()> {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        while !self.terminated && !self.is_idle() {
            match self.poll_sink(&mut cx) {
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(error)) => {
                    self.terminated = true;
                    return match error {
                        ClientUtilsError::SinkClosed => Ok(()),
                        error => Err(error),
                    };
                }
                Poll::Pending => break,
            }
        }
        Ok(())
    }

    /// A terminal Sink no longer accepts work, even if a prefix remains queued.
    pub fn is_terminated(&self) -> bool {
        self.terminated
    }
    pub fn is_idle(&self) -> bool {
        self.empty() && self.flush_due.is_none()
    }
    fn empty(&self) -> bool {
        match &self.queue {
            Queue::Live(q) => q.is_empty(),
            Queue::Ordered { items, .. } => items.is_empty(),
        }
    }
    fn deadline(&self) -> Option<Instant> {
        let queued = match &self.queue {
            Queue::Live(q) => q.deadline(),
            Queue::Ordered { items, .. } => items
                .front()
                .map(|(at, _)| *at + self.policy.limits().max_age()),
        };
        queued
            .into_iter()
            .chain(self.ready_due)
            .chain(self.flush_due)
            .min()
    }
    fn poll_sink(&mut self, cx: &mut Context<'_>) -> Poll<ClientUtilsResult<DeliveryProgress>> {
        let now = tokio::time::Instant::now().into_std();
        if self.flush_due.is_some_and(|due| due <= now)
            || self.ready_due.is_some_and(|due| due <= now)
        {
            return Poll::Ready(Err(ClientUtilsError::DeliveryTimeout));
        }
        if self.deadline().is_some_and(|due| due <= now) {
            match &mut self.queue {
                Queue::Live(q) => self.feedback |= q.expire(now)? == Offer::WaitingForKeyframe,
                Queue::Ordered { .. } => return Poll::Ready(Err(DeliveryError::Overloaded.into())),
            }
        }
        if std::mem::take(&mut self.feedback) {
            return Poll::Ready(Ok(DeliveryProgress::RequestKeyframe));
        }
        if self.flush_due.is_some() {
            std::task::ready!(Pin::new(&mut self.sink).poll_flush(cx)).map_err(Into::into)?;
            self.flush_due = None;
            self.delivered += 1;
            return Poll::Ready(Ok(DeliveryProgress::Advanced));
        }
        if self.empty() {
            return Poll::Pending;
        }
        std::task::ready!(Pin::new(&mut self.sink).poll_ready(cx)).map_err(Into::into)?;
        self.ready_due = None;
        let item = match &mut self.queue {
            Queue::Live(q) => q.pop_front().unwrap(),
            Queue::Ordered { items, bytes } => {
                let (_, item) = items.pop_front().unwrap();
                *bytes -= item.frame.retained_bytes();
                item
            }
        };
        Pin::new(&mut self.sink)
            .start_send(item)
            .map_err(Into::into)?;
        self.submitted += 1;
        self.flush_due = Some(
            now + match self.policy {
                DeliveryPolicy::Ordered { stall_timeout, .. } => stall_timeout,
                DeliveryPolicy::Live {
                    recovery_timeout, ..
                } => recovery_timeout,
            },
        );
        Poll::Ready(Ok(DeliveryProgress::Advanced))
    }
    pub async fn progress(&mut self) -> ClientUtilsResult<DeliveryProgress> {
        if self.terminated {
            return Ok(DeliveryProgress::ConsumerClosed);
        }
        loop {
            // Keep the original readiness deadline across cancelled progress
            // futures. Waiting for capacity is part of an ordered sink stall.
            if self.flush_due.is_none()
                && !self.empty()
                && let DeliveryPolicy::Ordered { stall_timeout, .. } = self.policy
            {
                self.ready_due
                    .get_or_insert_with(|| tokio::time::Instant::now().into_std() + stall_timeout);
            }
            let deadline = self.deadline();
            tokio::select! {
                result = poll_fn(|cx| self.poll_sink(cx)) => {
                    self.terminated = result.is_err();
                    return match result {
                        Err(ClientUtilsError::SinkClosed) => Ok(DeliveryProgress::ConsumerClosed),
                        result => result,
                    };
                },
                _=async{tokio::time::sleep_until(deadline.unwrap().into()).await},if deadline.is_some()=>{}
            }
        }
    }
    pub async fn drain(&mut self, owned: bool) -> ClientUtilsResult<()> {
        if self.terminated {
            return Ok(());
        }
        let limit = match self.policy {
            DeliveryPolicy::Ordered { stall_timeout, .. } => stall_timeout,
            DeliveryPolicy::Live {
                recovery_timeout, ..
            } => recovery_timeout,
        };
        let result = tokio::time::timeout(limit, async {
            while !self.is_idle() {
                if self.progress().await? == DeliveryProgress::ConsumerClosed {
                    return Ok(());
                }
            }
            if owned {
                poll_fn(|cx| Pin::new(&mut self.sink).poll_close(cx))
                    .await
                    .map_err(Into::into)?;
            }
            Ok(())
        })
        .await
        .unwrap_or(Err(ClientUtilsError::DeliveryTimeout));
        self.terminated |= owned || result.is_err();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{pin_mut, poll};
    use media_core::delivery::QueueLimits;
    use media_core::{MediaFrame, StreamMetadata};
    use std::time::Duration;
    use tokio::sync::oneshot;
    fn frame(seq: u64) -> SequencedMediaFrame {
        SequencedMediaFrame {
            frame_seq: seq,
            received_at: Instant::now(),
            frame: MediaFrame::Metadata {
                timestamp_nano: seq,
                metadata: Box::new(StreamMetadata::default()),
            },
        }
    }
    fn capture_delivery_logs() -> (
        yams_diagnostics::testing::LogBuffer,
        tracing::subscriber::DefaultGuard,
    ) {
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        (logs, yams_diagnostics::testing::set_default!(subscriber))
    }

    #[test]
    fn only_a_secondary_failure_is_logged_and_never_its_payload() {
        let (logs, _guard) = capture_delivery_logs();
        let first = || Err::<(), _>(ClientUtilsError::DeliveryTimeout);
        let io_error = || {
            Err::<(), _>(ClientUtilsError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "PRIVATE",
            )))
        };
        assert!(matches!(
            settle_delivery("test.prefix", first(), io_error()),
            Err(ClientUtilsError::DeliveryTimeout)
        ));
        assert!(matches!(
            settle_delivery::<_, ClientUtilsError>("test.eof", Ok(()), io_error()),
            Err(ClientUtilsError::Io(_))
        ));
        for expected in [ClientUtilsError::Cancelled, ClientUtilsError::SinkClosed] {
            assert!(matches!(
                settle_delivery("test.stopped", first(), Err::<(), _>(expected)),
                Err(ClientUtilsError::DeliveryTimeout)
            ));
        }
        let output = logs.contents();
        assert_eq!(output.matches("test.prefix").count(), 1, "{output}");
        assert!(output.contains("io.broken_pipe"), "{output}");
        for marker in ["test.eof", "test.stopped", "PRIVATE"] {
            assert!(!output.contains(marker), "{output}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn silence_times_out_only_after_video_is_confirmed() {
        let (sink, _rx) = crate::sink::frame_channel(1);
        let policy = DeliveryPolicy::Live {
            limits: QueueLimits::new(2, 4096, Duration::from_secs(3)).unwrap(),
            recovery_timeout: Duration::from_millis(20),
        };
        let mut driver = DeliveryDriver::new(sink, policy, true).unwrap();
        assert!(driver.deadline().is_none());
        driver.set_video_track(false);
        assert!(driver.deadline().is_none());
        driver.set_video_track(true);
        assert_eq!(
            driver.progress().await.unwrap(),
            DeliveryProgress::RequestKeyframe
        );
        assert!(matches!(
            driver.progress().await,
            Err(ClientUtilsError::Delivery(DeliveryError::RecoveryTimeout))
        ));
        assert!(driver.is_terminated());
        driver.drain(false).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn live_offer_timeout_is_terminal_and_not_reported_again_on_drain() {
        let (sink, _rx) = crate::sink::frame_channel(1);
        let recovery_timeout = Duration::from_millis(20);
        let policy = DeliveryPolicy::Live {
            limits: QueueLimits::new(2, 4096, Duration::from_secs(3)).unwrap(),
            recovery_timeout,
        };
        let mut driver = DeliveryDriver::new(sink, policy, true).unwrap();
        driver.set_video_track(true);
        driver.offer(frame(1)).unwrap();
        assert!(!driver.is_idle());
        tokio::time::advance(recovery_timeout).await;

        // The next packet wins the race with the driver's deadline poll.
        let (logs, _guard) = capture_delivery_logs();
        let primary = driver.offer(frame(2));
        assert!(driver.is_terminated());
        let drained = driver.drain(false).await;
        assert!(drained.is_ok(), "{drained:?}");
        assert!(matches!(
            settle_delivery("test.recovery", primary, drained),
            Err(ClientUtilsError::Delivery(DeliveryError::RecoveryTimeout))
        ));
        let output = logs.contents();
        assert!(output.is_empty(), "{output}");
        assert_eq!(driver.submitted(), 0);
        assert!(!driver.can_accept(&frame(3)));
        assert!(matches!(
            driver.offer(frame(3)),
            Err(ClientUtilsError::SinkClosed)
        ));
    }

    #[tokio::test]
    async fn ordered_overload_still_drains_the_accepted_prefix_once() {
        use futures::StreamExt;

        let (sink, mut rx) = crate::sink::frame_channel(2);
        let policy = DeliveryPolicy::Ordered {
            limits: QueueLimits::new(1, 4096, Duration::from_secs(2)).unwrap(),
            stall_timeout: Duration::from_secs(2),
        };
        let mut driver = DeliveryDriver::new(sink, policy, false).unwrap();
        driver.offer(frame(1)).unwrap();
        assert!(matches!(
            driver.offer(frame(2)),
            Err(ClientUtilsError::Delivery(DeliveryError::Overloaded))
        ));
        assert!(!driver.is_terminated());
        driver.drain(true).await.unwrap();
        assert_eq!(driver.submitted(), 1);
        drop(driver);
        assert_eq!(rx.next().await.unwrap().frame_seq, 1);
        assert!(rx.next().await.is_none());
    }

    #[tokio::test]
    async fn repeated_progress_cancellation_never_resubmits_an_accepted_frame() {
        let (start, mut started) = oneshot::channel();
        let (finish, done) = oneshot::channel();
        let sink = Box::pin(futures::sink::unfold(
            (Some(start), Some(done)),
            |(mut start, mut done), item: SequencedMediaFrame| async move {
                start.take().unwrap().send(item.frame_seq).unwrap();
                done.take().unwrap().await.unwrap();
                Ok::<_, ClientUtilsError>((start, done))
            },
        ));
        let mut driver =
            DeliveryDriver::new(sink, SessionOptions::ordered().delivery, false).unwrap();
        driver.offer(frame(42)).unwrap();
        assert_eq!(driver.progress().await.unwrap(), DeliveryProgress::Advanced);
        for _ in 0..10 {
            let progress = driver.progress();
            pin_mut!(progress);
            assert!(poll!(progress).is_pending());
        }
        assert_eq!(started.try_recv().unwrap(), 42);
        finish.send(()).unwrap();
        driver.drain(true).await.unwrap();
        assert_eq!(driver.submitted(), 1);
        assert!(driver.is_idle());
    }
    #[tokio::test]
    async fn sink_failure_remains_distinct_from_consumer_close() {
        for closed in [true, false] {
            let sink = Box::pin(futures::sink::unfold(
                (),
                move |(), _: SequencedMediaFrame| async move {
                    Err::<(), _>(if closed {
                        ClientUtilsError::SinkClosed
                    } else {
                        ClientUtilsError::Io(std::io::Error::other("write failed"))
                    })
                },
            ));
            let mut driver =
                DeliveryDriver::new(sink, SessionOptions::ordered().delivery, false).unwrap();
            driver.offer(frame(1)).unwrap();
            driver.progress().await.unwrap();
            let outcome = driver.progress().await;
            if closed {
                assert!(matches!(outcome, Ok(DeliveryProgress::ConsumerClosed)))
            } else {
                assert!(matches!(outcome, Err(ClientUtilsError::Io(_))))
            }
            assert!(driver.is_terminated());
            assert!(!driver.can_accept(&frame(2)));
            assert!(matches!(
                driver.offer(frame(2)),
                Err(ClientUtilsError::SinkClosed)
            ));
            driver.drain(true).await.unwrap();
            assert_eq!(
                driver.progress().await.unwrap(),
                DeliveryProgress::ConsumerClosed
            );
            assert_eq!(driver.submitted(), 1);
            assert_eq!(driver.delivered(), 0);
        }
    }
    #[tokio::test]
    async fn ordered_stall_covers_poll_ready_before_any_frame_is_submitted() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(frame(0).frame).unwrap();
        let sink = crate::sink::TokioMpscMediaSink::new(tx);
        let policy = DeliveryPolicy::Ordered {
            limits: QueueLimits::new(1, 4096, Duration::from_secs(2)).unwrap(),
            stall_timeout: Duration::from_millis(20),
        };
        let mut driver = DeliveryDriver::new(sink, policy, false).unwrap();
        driver.offer(frame(1)).unwrap();
        assert!(!driver.can_accept(&frame(2)));
        assert!(matches!(
            driver.progress().await,
            Err(ClientUtilsError::DeliveryTimeout)
        ));
        assert_eq!(driver.submitted(), 0);
    }

    #[tokio::test]
    async fn no_next_frame_is_required_to_drive_flush_or_timeout() {
        let sink = Box::pin(futures::sink::unfold((), |(), _: SequencedMediaFrame| {
            std::future::pending::<Result<(), ClientUtilsError>>()
        }));
        let policy = DeliveryPolicy::Ordered {
            limits: QueueLimits::new(2, 4096, Duration::from_secs(1)).unwrap(),
            stall_timeout: Duration::from_millis(20),
        };
        let mut driver = DeliveryDriver::new(sink, policy, false).unwrap();
        driver.offer(frame(1)).unwrap();
        driver.progress().await.unwrap();
        assert!(matches!(
            driver.progress().await,
            Err(ClientUtilsError::DeliveryTimeout)
        ));
        assert_eq!(driver.submitted(), 1);
        assert_eq!(driver.delivered(), 0);
    }

    #[tokio::test]
    async fn delivered_excludes_unflushed_frame_until_sink_flushes_or_settles() {
        let (finish, done) = oneshot::channel();
        let sink = Box::pin(futures::sink::unfold(
            Some(done),
            |mut done, _: SequencedMediaFrame| async move {
                done.take().unwrap().await.unwrap();
                Ok::<_, ClientUtilsError>(done)
            },
        ));
        let mut driver =
            DeliveryDriver::new(sink, SessionOptions::ordered().delivery, false).unwrap();
        driver.offer(frame(1)).unwrap();
        assert_eq!(driver.progress().await.unwrap(), DeliveryProgress::Advanced);
        assert_eq!(driver.submitted(), 1);
        assert_eq!(driver.delivered(), 0);
        driver.flush_ready().unwrap();
        assert_eq!(driver.delivered(), 0);
        finish.send(()).unwrap();
        driver.drain(true).await.unwrap();
        assert_eq!(driver.delivered(), 1);

        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let mut immediate = DeliveryDriver::new(
            crate::sink::TokioMpscMediaSink::new(tx),
            SessionOptions::ordered().delivery,
            false,
        )
        .unwrap();
        immediate.offer(frame(7)).unwrap();
        assert_eq!(
            immediate.progress().await.unwrap(),
            DeliveryProgress::Advanced
        );
        assert_eq!(immediate.submitted(), 1);
        assert_eq!(immediate.delivered(), 0);
        immediate.flush_ready().unwrap();
        assert_eq!(immediate.delivered(), 1);
        assert!(rx.recv().await.is_some());
    }

    #[tokio::test]
    async fn stop_drains_the_ready_prefix_and_does_not_block_on_the_next_slot() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut sink = crate::sink::TokioMpscMediaSink::new(tx);
        let mut driver =
            DeliveryDriver::new(&mut sink, SessionOptions::ordered().delivery, false).unwrap();
        driver.offer(frame(1)).unwrap();
        driver.offer(frame(2)).unwrap();
        driver.drain_ready().unwrap();
        assert_eq!(driver.delivered(), 1);
        assert!(!driver.is_idle());
        assert_eq!(rx.try_recv().unwrap().get_presentation_timestamp_ns(), 1);
        driver.drain_ready().unwrap();
        assert_eq!(driver.delivered(), 2);
        assert!(driver.is_idle());
        assert_eq!(rx.try_recv().unwrap().get_presentation_timestamp_ns(), 2);
        drop(driver);
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn flush_ready_propagates_io_failure_while_treating_sink_closed_as_clean_stop() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct OneShotFlushSink {
            closed: bool,
            flushes: Arc<AtomicUsize>,
        }

        impl futures::Sink<SequencedMediaFrame> for OneShotFlushSink {
            type Error = ClientUtilsError;

            fn poll_ready(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }

            fn start_send(self: Pin<&mut Self>, _: SequencedMediaFrame) -> Result<(), Self::Error> {
                Ok(())
            }

            fn poll_flush(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                assert_eq!(
                    self.flushes.fetch_add(1, Ordering::Relaxed),
                    0,
                    "failed or closed sink must not be polled again"
                );
                Poll::Ready(Err(if self.closed {
                    ClientUtilsError::SinkClosed
                } else {
                    ClientUtilsError::Io(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
                }))
            }

            fn poll_close(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                self.poll_flush(cx)
            }
        }

        for closed in [true, false] {
            let flushes = Arc::new(AtomicUsize::new(0));
            let mut driver = DeliveryDriver::new(
                OneShotFlushSink {
                    closed,
                    flushes: flushes.clone(),
                },
                SessionOptions::ordered().delivery,
                false,
            )
            .unwrap();
            driver.offer(frame(1)).unwrap();
            assert_eq!(driver.progress().await.unwrap(), DeliveryProgress::Advanced);
            let res = driver.flush_ready();
            if closed {
                assert!(res.is_ok());
            } else {
                assert!(matches!(res, Err(ClientUtilsError::Io(_))));
            }
            assert!(driver.is_terminated());
            assert_eq!(driver.delivered(), 0);
            assert!(driver.flush_ready().is_ok());
            assert!(driver.drain(true).await.is_ok());
            assert_eq!(flushes.load(Ordering::Relaxed), 1);
        }
    }
}
