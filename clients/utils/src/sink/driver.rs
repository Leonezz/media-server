use super::{FrameSink, PlaybackTracks, SequencedMediaFrame};
use crate::{
    errors::{ClientUtilsError, ClientUtilsResult},
    tap::{NoopTap, TapDeliveryStep, TapEvent, TapQosEvent, WireTap},
};
use media_core::delivery::{
    DeliveryError, DeliveryPolicy, LiveBacklog, LiveQueueDecision, Offer, QueueEffect, QueueTrigger,
};
use std::{
    collections::VecDeque,
    future::poll_fn,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Instant,
};
use tokio::sync::watch;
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

// The observation outlives individual progress and drain futures. Retain one
// frame identity only after start_send has transferred the frame to the sink.
struct DeliveryTrace<T: WireTap> {
    tap: Option<Arc<Mutex<T>>>,
    pending: Option<(u64, u64)>,
}

impl<T: WireTap> DeliveryTrace<T> {
    fn emit(&self, frame_seq: u64, submission: Option<u64>, step: TapDeliveryStep) {
        self.emit_qos(|| TapQosEvent::FrameDelivery {
            frame_seq,
            submission,
            step,
        });
    }

    fn queue(&self, trigger: QueueTrigger) -> impl FnMut(QueueEffect<&SequencedMediaFrame>) + '_ {
        move |effect| {
            self.emit_qos(|| {
                TapQosEvent::LiveQueue(LiveQueueDecision {
                    trigger,
                    effect: effect.map(|item| item.frame_seq),
                })
            })
        }
    }

    fn emit_qos(&self, event: impl FnOnce() -> TapQosEvent) {
        if !T::ENABLED {
            return;
        }
        let Some(tap) = &self.tap else { return };
        let Ok(mut guard) = tap.lock() else { return };
        // Keep the guard outside the unwind boundary. An observer failure
        // must neither poison the shared tap nor replace the sink's result.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            guard.on_event(
                tokio::time::Instant::now().into_std(),
                TapEvent::Qos(event()),
            );
        }));
    }

    fn submitted(&mut self, frame_seq: u64, submission: u64) {
        if T::ENABLED {
            self.pending = Some((frame_seq, submission));
            self.emit(frame_seq, Some(submission), TapDeliveryStep::Submitted);
        }
    }

    fn settle(&mut self, step: TapDeliveryStep) {
        if T::ENABLED
            && let Some((frame_seq, submission)) = self.pending.take()
        {
            self.emit(frame_seq, Some(submission), step);
        }
    }
}

impl<T: WireTap> Drop for DeliveryTrace<T> {
    fn drop(&mut self) {
        // The caller can supply another shared tap inside the driver's lock.
        // Only invoke the nonblocking hook, all the way down to the recorder.
        if T::ENABLED
            && let Some((frame_seq, submission)) = self.pending.take()
            && let Some(tap) = &mut self.tap
        {
            tap.try_on_flush_cancelled(
                tokio::time::Instant::now().into_std(),
                frame_seq,
                submission,
            );
        }
    }
}

struct PendingFlush {
    due: Instant,
    video_seq: Option<u64>,
}

/// Keep the sole in-flight operation in the Sink. Dropping progress() only
/// cancels the wait. Never submit an item twice after start_send succeeds.
pub struct DeliveryDriver<S, T: WireTap = NoopTap> {
    trace: DeliveryTrace<T>,
    sink: S,
    queue: Queue,
    policy: DeliveryPolicy,
    track_selection: Option<watch::Sender<Option<PlaybackTracks>>>,
    ready_due: Option<Instant>,
    flush: Option<PendingFlush>,
    delivered_video_seq: Option<u64>,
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
        Self::prepare(sink, policy, video, None)
    }
}

impl<S: FrameSink, T: WireTap> DeliveryDriver<S, T> {
    /// Share the session's existing tap and use the incoming frame sequence
    /// unchanged. Disabled taps require no allocation, lock or callback.
    pub fn new_with_tap(
        sink: S,
        policy: DeliveryPolicy,
        video: bool,
        tap: &Arc<Mutex<T>>,
    ) -> ClientUtilsResult<Self> {
        Self::prepare(sink, policy, video, T::ENABLED.then(|| Arc::clone(tap)))
    }

    fn prepare(
        sink: S,
        policy: DeliveryPolicy,
        video: bool,
        tap: Option<Arc<Mutex<T>>>,
    ) -> ClientUtilsResult<Self> {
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
            trace: DeliveryTrace { tap, pending: None },
            sink,
            queue,
            policy,
            track_selection: None,
            ready_due: None,
            flush: None,
            delivered_video_seq: None,
            feedback: false,
            submitted: 0,
            delivered: 0,
            terminated: false,
        })
    }
    /// Publish the actual negotiated track selection before the first sample.
    /// The constructor's video preference is not evidence of a selected track.
    pub fn with_track_selection(
        mut self,
        selection: Option<watch::Sender<Option<PlaybackTracks>>>,
    ) -> Self {
        self.track_selection = selection;
        self
    }

    /// A transport retry before media invalidates the previous selection.
    pub fn set_playback_tracks(&mut self, tracks: Option<PlaybackTracks>) {
        if let Some(selection) = &self.track_selection {
            selection.send_replace(tracks);
        }
        self.set_video_track(tracks.is_some_and(|tracks| tracks.video));
    }

    /// Start the first-keyframe deadline only for a confirmed active track.
    /// Repeated announcements never extend an outstanding deadline.
    pub fn set_video_track(&mut self, active: bool) {
        if let Queue::Live(q) = &mut self.queue {
            let waiting = q.waiting_for_keyframe();
            let trigger = if active {
                QueueTrigger::VideoSelected
            } else {
                QueueTrigger::VideoWithdrawn
            };
            q.set_video_track_with(
                active,
                tokio::time::Instant::now().into_std(),
                self.trace.queue(trigger),
            );
            self.feedback = q.waiting_for_keyframe() && (!waiting || self.feedback);
        }
    }
    pub fn require_video_keyframe(&mut self) {
        if let Queue::Live(q) = &mut self.queue {
            let waiting = q.waiting_for_keyframe();
            q.require_video_keyframe_with(
                tokio::time::Instant::now().into_std(),
                self.trace.queue(QueueTrigger::KeyframeRequired),
            );
            self.feedback = q.waiting_for_keyframe() && (!waiting || self.feedback);
        }
    }

    /// Layer whose references are subject to live decoder recovery.
    pub fn active_video_layer(&self) -> Option<&str> {
        match &self.queue {
            Queue::Live(q) => q.active_video_layer(),
            Queue::Ordered { .. } => None,
        }
    }

    /// A replacement sender cannot have received its predecessor's feedback.
    /// Re-arm one request without extending an existing recovery deadline.
    pub fn on_video_source_changed(&mut self) {
        if let Queue::Live(q) = &mut self.queue {
            q.require_video_keyframe_with(
                tokio::time::Instant::now().into_std(),
                self.trace.queue(QueueTrigger::SourceChanged),
            );
            self.feedback = q.waiting_for_keyframe();
        }
    }

    pub fn offer(&mut self, item: SequencedMediaFrame) -> ClientUtilsResult<()> {
        let frame_seq = item.frame_seq;
        let result = self.offer_to_queue(item);
        self.trace.emit(
            frame_seq,
            None,
            if result.is_ok() {
                TapDeliveryStep::Offered
            } else {
                TapDeliveryStep::OfferRejected
            },
        );
        result
    }

    fn offer_to_queue(&mut self, item: SequencedMediaFrame) -> ClientUtilsResult<()> {
        if self.terminated {
            return Err(ClientUtilsError::SinkClosed);
        }
        let now = tokio::time::Instant::now().into_std();
        match &mut self.queue {
            Queue::Live(q) => {
                // A decoder restart requests one keyframe. Deltas received
                // while waiting must not each generate fresh RTCP feedback.
                let waiting = q.waiting_for_keyframe();
                let trigger = QueueTrigger::Offer {
                    frame_seq: item.frame_seq,
                };
                if let Err(error) = q.offer_with(item, now, self.trace.queue(trigger)) {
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
    /// Source sequence of the last coded video frame successfully flushed.
    /// Neither a sequence header nor an in-flight write advances this cursor.
    pub fn delivered_video_seq(&self) -> Option<u64> {
        self.delivered_video_seq
    }

    // Both the normal progress path and non-blocking stop observe this same
    // flush. Pending keeps its original deadline and frame identity.
    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<ClientUtilsResult<()>> {
        match std::task::ready!(Pin::new(&mut self.sink).poll_flush(cx)) {
            Ok(()) => {
                let flush = self.flush.take().expect("a write was pending");
                if let Some(seq) = flush.video_seq {
                    self.delivered_video_seq = Some(seq);
                }
                self.delivered += 1;
                self.trace.settle(TapDeliveryStep::Flushed);
                Poll::Ready(Ok(()))
            }
            Err(error) => {
                self.trace.settle(TapDeliveryStep::FlushFailed);
                Poll::Ready(Err(error.into()))
            }
        }
    }

    /// Settle an already-completed in-flight flush without waiting on a blocked [`FrameSink`].
    ///
    /// Returns `Ok(())` when no flush is pending, when the flush is still `Poll::Pending`, when it
    /// succeeds (`delivered` increments by 1), or when the consumer closed (`SinkClosed`). Any
    /// other terminal `FrameSink` error is propagated so `Stop` never masks an I/O failure.
    pub fn flush_ready(&mut self) -> ClientUtilsResult<()> {
        if self.terminated || self.flush.is_none() {
            return Ok(());
        }
        let mut cx = Context::from_waker(std::task::Waker::noop());
        match self.poll_flush(&mut cx) {
            Poll::Ready(Ok(())) | Poll::Pending => Ok(()),
            Poll::Ready(Err(err)) => {
                self.terminated = true;
                match err {
                    ClientUtilsError::SinkClosed => Ok(()),
                    other => Err(other),
                }
            }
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
        self.empty() && self.flush.is_none()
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
            .chain(self.flush.as_ref().map(|flush| flush.due))
            .min()
    }
    fn poll_sink(&mut self, cx: &mut Context<'_>) -> Poll<ClientUtilsResult<DeliveryProgress>> {
        let now = tokio::time::Instant::now().into_std();
        if self.flush.as_ref().is_some_and(|flush| flush.due <= now) {
            self.trace.settle(TapDeliveryStep::FlushTimedOut);
            return Poll::Ready(Err(ClientUtilsError::DeliveryTimeout));
        }
        if self.ready_due.is_some_and(|due| due <= now) {
            return Poll::Ready(Err(ClientUtilsError::DeliveryTimeout));
        }
        if self.deadline().is_some_and(|due| due <= now) {
            match &mut self.queue {
                Queue::Live(q) => {
                    self.feedback |= q.expire_with(now, self.trace.queue(QueueTrigger::Deadline))?
                        == Offer::WaitingForKeyframe
                }
                Queue::Ordered { .. } => return Poll::Ready(Err(DeliveryError::Overloaded.into())),
            }
        }
        if std::mem::take(&mut self.feedback) {
            return Poll::Ready(Ok(DeliveryProgress::RequestKeyframe));
        }
        if self.flush.is_some() {
            std::task::ready!(self.poll_flush(cx))?;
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
        let frame_seq = item.frame_seq;
        let video_seq = item.frame.coded_video_timing().map(|_| frame_seq);
        if let Err(error) = Pin::new(&mut self.sink).start_send(item) {
            self.trace
                .emit(frame_seq, None, TapDeliveryStep::SubmitFailed);
            return Poll::Ready(Err(error.into()));
        }
        self.submitted += 1;
        self.flush = Some(PendingFlush {
            video_seq,
            due: now
                + match self.policy {
                    DeliveryPolicy::Ordered { stall_timeout, .. } => stall_timeout,
                    DeliveryPolicy::Live {
                        recovery_timeout, ..
                    } => recovery_timeout,
                },
        });
        self.trace.submitted(frame_seq, self.submitted);
        Poll::Ready(Ok(DeliveryProgress::Advanced))
    }
    pub async fn progress(&mut self) -> ClientUtilsResult<DeliveryProgress> {
        if self.terminated {
            return Ok(DeliveryProgress::ConsumerClosed);
        }
        loop {
            // Keep the original readiness deadline across cancelled progress
            // futures. Waiting for capacity is part of an ordered sink stall.
            if self.flush.is_none()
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
        self.drain_with_prefix(owned, VecDeque::new()).await
    }

    /// Finish frames already assembled by the transport, including those
    /// held for A/V synchronization. Use one stall budget across all frames
    /// and the final flush, even when the ordered queue has just one slot.
    pub async fn drain_with_prefix(
        &mut self,
        owned: bool,
        prefix: VecDeque<SequencedMediaFrame>,
    ) -> ClientUtilsResult<()> {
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
            let mut accepted = Ok(());
            for item in prefix {
                while !self.can_accept(&item) {
                    if self.progress().await? == DeliveryProgress::ConsumerClosed {
                        return Ok(());
                    }
                }
                if let Err(error) = self.offer(item) {
                    // Once an offer terminates the driver, progress would report
                    // ConsumerClosed and hide the failure observed by this drain.
                    if self.terminated {
                        return Err(error);
                    }
                    accepted = Err(error);
                    break;
                }
            }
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
            accepted
        })
        .await
        .unwrap_or_else(|_| {
            self.trace.settle(TapDeliveryStep::FlushTimedOut);
            Err(ClientUtilsError::DeliveryTimeout)
        });
        self.terminated |= owned || result.is_err();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tap::{MemoryTap, TapDeliveryStep::*};
    use futures::{pin_mut, poll};
    use media_core::delivery::QueueLimits;
    use media_core::{MediaFrame, StreamMetadata};
    use std::time::Duration;
    use tokio::sync::oneshot;

    fn traced<S: FrameSink>(
        sink: S,
        policy: DeliveryPolicy,
    ) -> (DeliveryDriver<S, MemoryTap>, MemoryTap) {
        let tap = MemoryTap::new();
        let shared = Arc::new(Mutex::new(tap.clone()));
        (
            DeliveryDriver::new_with_tap(sink, policy, false, &shared).unwrap(),
            tap,
        )
    }

    fn steps(tap: &MemoryTap) -> Vec<(u64, Option<u64>, TapDeliveryStep)> {
        tap.snapshot()
            .into_iter()
            .map(|(_, event)| match event {
                TapEvent::Qos(TapQosEvent::FrameDelivery {
                    frame_seq,
                    submission,
                    step,
                }) => (frame_seq, submission, step),
                other => panic!("unexpected tap event: {other:?}"),
            })
            .collect()
    }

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
    async fn playback_tracks_follow_confirmation_and_pre_media_fallback_in_both_modes() {
        for policy in [DeliveryPolicy::live(), DeliveryPolicy::ordered()] {
            let (sink, _frames) = crate::sink::frame_channel(1);
            let (tx, mut first) = watch::channel(None);
            let second = first.clone();
            let mut driver = DeliveryDriver::new(sink, policy, true)
                .unwrap()
                .with_track_selection(Some(tx));
            assert_eq!(*first.borrow(), None, "the request is provisional");
            let both = Some(PlaybackTracks {
                audio: true,
                video: true,
            });
            for tracks in [
                Some(PlaybackTracks {
                    audio: false,
                    video: true,
                }),
                None,
                Some(PlaybackTracks {
                    audio: true,
                    video: false,
                }),
                None,
                both,
            ] {
                driver.set_playback_tracks(tracks);
                assert!(first.has_changed().unwrap());
                assert_eq!(*first.borrow_and_update(), tracks);
                assert_eq!(*second.borrow(), tracks);
                let live_video = matches!(policy, DeliveryPolicy::Live { .. })
                    && tracks.is_some_and(|tracks| tracks.video);
                assert_eq!(driver.deadline().is_some(), live_video);
            }
            assert_eq!(driver.delivered(), 0);
            drop(driver);
            assert_eq!(
                *first.borrow(),
                both,
                "a short source may finish before the worker reads"
            );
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
    async fn keyframe_timeout_belongs_to_the_expiring_operation() {
        use media_core::delivery::QueueEffect::*;
        for on_offer in [true, false] {
            let recovery_timeout = Duration::from_secs(3);
            let policy = DeliveryPolicy::Live {
                limits: QueueLimits::new(1, 4096, Duration::from_secs(1)).unwrap(),
                recovery_timeout,
            };
            let (sink, _receiver) = crate::sink::frame_channel(1);
            let (mut driver, tap) = traced(sink, policy);
            driver.set_video_track(true);
            driver.set_video_track(true);
            assert_eq!(
                driver.progress().await.unwrap(),
                DeliveryProgress::RequestKeyframe
            );
            tokio::time::advance(recovery_timeout).await;
            let trigger = if on_offer {
                driver.offer(frame(7)).unwrap_err();
                QueueTrigger::Offer { frame_seq: 7 }
            } else {
                driver.progress().await.unwrap_err();
                QueueTrigger::Deadline
            };
            assert!(driver.is_terminated());
            assert_eq!(
                driver.progress().await.unwrap(),
                DeliveryProgress::ConsumerClosed
            );
            let log: Vec<_> = tap
                .snapshot()
                .into_iter()
                .filter_map(|(_, event)| match event {
                    TapEvent::Qos(TapQosEvent::LiveQueue(decision)) => Some(decision),
                    _ => None,
                })
                .collect();
            assert_eq!(
                log,
                [
                    LiveQueueDecision {
                        trigger: QueueTrigger::VideoSelected,
                        effect: WaitingForKeyframe
                    },
                    LiveQueueDecision {
                        trigger,
                        effect: RecoveryTimedOut
                    },
                ]
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn video_source_changes_rearm_feedback_without_extending_a_live_recovery_deadline() {
        let (sink, _frames) = crate::sink::frame_channel(1);
        let mut driver = DeliveryDriver::new(sink, DeliveryPolicy::live(), true).unwrap();
        driver.set_video_track(true);
        let deadline = driver.deadline().unwrap();
        assert_eq!(
            driver.progress().await.unwrap(),
            DeliveryProgress::RequestKeyframe
        );
        for _ in 0..2 {
            tokio::time::advance(Duration::from_millis(50)).await;
            driver.require_video_keyframe();
            assert_eq!(driver.deadline(), Some(deadline));
            assert!(!driver.feedback, "same sender already received feedback");
            driver.on_video_source_changed();
            driver.require_video_keyframe();
            assert_eq!(driver.deadline(), Some(deadline));
            assert_eq!(
                driver.progress().await.unwrap(),
                DeliveryProgress::RequestKeyframe
            );
            assert!(!driver.feedback);
        }
        tokio::time::sleep_until(deadline.into()).await;
        assert!(matches!(
            driver.progress().await,
            Err(ClientUtilsError::Delivery(DeliveryError::RecoveryTimeout))
        ));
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

    #[tokio::test(start_paused = true)]
    async fn first_recovery_timeout_during_drain_survives_queued_and_unflushed_work() {
        for submitted in [false, true] {
            let (sink, _rx) = crate::sink::frame_channel(1);
            let recovery_timeout = Duration::from_millis(20);
            let policy = DeliveryPolicy::Live {
                limits: QueueLimits::new(2, 4096, Duration::from_secs(3)).unwrap(),
                recovery_timeout,
            };
            let mut driver = DeliveryDriver::new(sink, policy, true).unwrap();
            driver.set_video_track(true);
            driver.offer(frame(1)).unwrap();
            if submitted {
                assert_eq!(
                    driver.progress().await.unwrap(),
                    DeliveryProgress::RequestKeyframe
                );
                assert_eq!(driver.progress().await.unwrap(), DeliveryProgress::Advanced);
            }
            assert!(!driver.is_idle());
            tokio::time::advance(recovery_timeout).await;
            let result = driver
                .drain_with_prefix(false, VecDeque::from([frame(2)]))
                .await;
            assert!(
                matches!(
                    result,
                    Err(ClientUtilsError::Delivery(DeliveryError::RecoveryTimeout))
                ),
                "{result:?}"
            );
            assert!(driver.is_terminated());
            driver.drain(false).await.unwrap();
            assert_eq!(
                (driver.submitted(), driver.delivered()),
                (u64::from(submitted), 0)
            );
        }
    }

    #[tokio::test]
    async fn prefix_drain_still_treats_consumer_close_as_clean() {
        let (sink, rx) = crate::sink::frame_channel(1);
        let mut driver = DeliveryDriver::new(sink, DeliveryPolicy::live(), false).unwrap();
        drop(rx);
        driver
            .drain_with_prefix(false, VecDeque::from([frame(1)]))
            .await
            .unwrap();
        assert!(driver.is_terminated());
        assert_eq!(driver.submitted(), 0);
    }

    #[tokio::test]
    async fn playout_prefix_waits_for_ordered_capacity_and_flushes_once() {
        use futures::StreamExt;

        let (sink, mut rx) = crate::sink::frame_channel(3);
        let policy = DeliveryPolicy::Ordered {
            limits: QueueLimits::new(1, 4096, Duration::from_secs(2)).unwrap(),
            stall_timeout: Duration::from_secs(2),
        };
        let (mut driver, _) = traced(sink, policy);
        driver.offer(frame(1)).unwrap();
        driver
            .drain_with_prefix(true, VecDeque::from([frame(2), frame(3)]))
            .await
            .unwrap();
        assert_eq!(driver.submitted(), 3);
        assert_eq!(driver.delivered(), 3);
        for sequence in 1..=3 {
            assert_eq!(rx.next().await.unwrap().frame_seq, sequence);
        }
        assert!(rx.next().await.is_none());
    }

    #[tokio::test]
    async fn ordered_overload_still_drains_the_accepted_prefix_once() {
        use futures::StreamExt;

        let (sink, mut rx) = crate::sink::frame_channel(2);
        let policy = DeliveryPolicy::Ordered {
            limits: QueueLimits::new(1, 4096, Duration::from_secs(2)).unwrap(),
            stall_timeout: Duration::from_secs(2),
        };
        let (mut driver, tap) = traced(sink, policy);
        driver.offer(frame(1)).unwrap();
        assert!(matches!(
            driver.offer(frame(2)),
            Err(ClientUtilsError::Delivery(DeliveryError::Overloaded))
        ));
        assert!(!driver.is_terminated());
        driver.drain(true).await.unwrap();
        assert_eq!(driver.submitted(), 1);
        drop(driver);
        assert_eq!(
            steps(&tap),
            [
                (1, None, Offered),
                (2, None, OfferRejected),
                (1, Some(1), Submitted),
                (1, Some(1), Flushed)
            ]
        );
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
        let (mut driver, tap) = traced(sink, SessionOptions::ordered().delivery);
        driver.offer(frame(42)).unwrap();
        assert_eq!(driver.progress().await.unwrap(), DeliveryProgress::Advanced);
        for _ in 0..10 {
            let progress = driver.progress();
            pin_mut!(progress);
            assert!(poll!(progress).is_pending());
        }
        assert_eq!(started.try_recv().unwrap(), 42);
        assert_eq!(steps(&tap), [(42, None, Offered), (42, Some(1), Submitted)]);
        finish.send(()).unwrap();
        driver.drain(true).await.unwrap();
        assert_eq!(driver.submitted(), 1);
        assert!(driver.is_idle());
        drop(driver);
        assert_eq!(
            steps(&tap),
            [
                (42, None, Offered),
                (42, Some(1), Submitted),
                (42, Some(1), Flushed)
            ]
        );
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
            let (mut driver, tap) = traced(sink, SessionOptions::ordered().delivery);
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
            drop(driver);
            assert_eq!(
                steps(&tap),
                [
                    (1, None, Offered),
                    (1, Some(1), Submitted),
                    (1, Some(1), FlushFailed),
                    (2, None, OfferRejected)
                ]
            );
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
        let (mut driver, tap) = traced(sink, policy);
        driver.offer(frame(1)).unwrap();
        assert!(!driver.can_accept(&frame(2)));
        assert!(matches!(
            driver.progress().await,
            Err(ClientUtilsError::DeliveryTimeout)
        ));
        assert_eq!(driver.submitted(), 0);
        drop(driver);
        assert_eq!(steps(&tap), [(1, None, Offered)]);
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
        let (mut driver, tap) = traced(sink, policy);
        driver.offer(frame(1)).unwrap();
        driver.progress().await.unwrap();
        assert!(matches!(
            driver.progress().await,
            Err(ClientUtilsError::DeliveryTimeout)
        ));
        assert_eq!(driver.submitted(), 1);
        assert_eq!(driver.delivered(), 0);
        drop(driver);
        assert_eq!(
            steps(&tap),
            [
                (1, None, Offered),
                (1, Some(1), Submitted),
                (1, Some(1), FlushTimedOut)
            ]
        );
    }

    #[tokio::test]
    async fn abandoning_the_owner_only_cancels_the_outstanding_flush() {
        let sink = Box::pin(futures::sink::unfold((), |(), _: SequencedMediaFrame| {
            std::future::pending::<Result<(), ClientUtilsError>>()
        }));
        let (mut driver, tap) = traced(sink, SessionOptions::ordered().delivery);
        driver.offer(frame(9)).unwrap();
        driver.offer(frame(11)).unwrap();
        driver.progress().await.unwrap();
        {
            let drain = driver.drain(false);
            pin_mut!(drain);
            assert!(poll!(drain).is_pending());
        }
        driver.flush_ready().unwrap();
        assert_eq!(
            steps(&tap),
            [
                (9, None, Offered),
                (11, None, Offered),
                (9, Some(1), Submitted)
            ]
        );
        drop(driver);
        assert_eq!(
            steps(&tap),
            [
                (9, None, Offered),
                (11, None, Offered),
                (9, Some(1), Submitted),
                (9, Some(1), FlushCancelled)
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn outer_drain_timeout_settles_the_last_submission_exactly_once() {
        let sink = Box::pin(futures::sink::unfold(
            (),
            |(), item: SequencedMediaFrame| async move {
                tokio::time::sleep(Duration::from_millis(if item.frame_seq == 1 {
                    10
                } else {
                    30
                }))
                .await;
                Ok::<_, ClientUtilsError>(())
            },
        ));
        let policy = DeliveryPolicy::Ordered {
            limits: QueueLimits::new(2, 4096, Duration::from_secs(1)).unwrap(),
            stall_timeout: Duration::from_millis(20),
        };
        let (mut driver, tap) = traced(sink, policy);
        driver.offer(frame(1)).unwrap();
        driver.offer(frame(2)).unwrap();
        assert!(matches!(
            driver.drain(false).await,
            Err(ClientUtilsError::DeliveryTimeout)
        ));
        assert_eq!((driver.submitted(), driver.delivered()), (2, 1));
        drop(driver);
        assert_eq!(
            steps(&tap),
            [
                (1, None, Offered),
                (2, None, Offered),
                (1, Some(1), Submitted),
                (1, Some(1), Flushed),
                (2, Some(2), Submitted),
                (2, Some(2), FlushTimedOut)
            ]
        );
    }

    struct RejectOnSubmit;

    impl futures::Sink<SequencedMediaFrame> for RejectOnSubmit {
        type Error = ClientUtilsError;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<ClientUtilsResult<()>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _: SequencedMediaFrame) -> ClientUtilsResult<()> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe).into())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<ClientUtilsResult<()>> {
            panic!("failed submission cannot be flushed")
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<ClientUtilsResult<()>> {
            panic!("failed sink cannot be closed")
        }
    }

    #[tokio::test]
    async fn ready_does_not_commit_a_rejected_submission() {
        let (mut driver, tap) = traced(RejectOnSubmit, SessionOptions::ordered().delivery);
        driver.offer(frame(42)).unwrap();
        assert!(matches!(
            driver.progress().await,
            Err(ClientUtilsError::Io(_))
        ));
        assert_eq!((driver.submitted(), driver.delivered()), (0, 0));
        drop(driver);
        assert_eq!(steps(&tap), [(42, None, Offered), (42, None, SubmitFailed)]);
    }

    #[tokio::test]
    async fn dropping_a_driver_never_waits_for_a_nested_shared_tap() {
        for busy in [false, true] {
            let tap = MemoryTap::new();
            let inner = Arc::new(Mutex::new(tap.clone()));
            let outer = Arc::new(Mutex::new(inner.clone()));
            let (sink, _rx) = crate::sink::frame_channel(1);
            let mut driver = DeliveryDriver::new_with_tap(
                sink,
                SessionOptions::ordered().delivery,
                false,
                &outer,
            )
            .unwrap();
            driver.offer(frame(8)).unwrap();
            driver.progress().await.unwrap();
            assert_eq!((driver.submitted(), driver.delivered()), (1, 0));

            // Release the lock even on regression so a blocking destructor
            // yields a test failure instead of hanging the entire process.
            let held = busy.then(|| inner.lock().unwrap());
            let (tx, rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                drop(driver);
                tx.send(()).unwrap();
            });
            let dropped = rx.recv_timeout(Duration::from_secs(5));
            drop(held);
            worker.join().unwrap();
            dropped.expect("driver waited for the inner tap");
            let mut expected = vec![(8, None, Offered), (8, Some(1), Submitted)];
            if !busy {
                expected.push((8, Some(1), FlushCancelled));
            }
            assert_eq!(steps(&tap), expected);
        }
    }

    #[tokio::test]
    async fn destruction_never_invokes_the_ordinary_observer() {
        struct OrdinaryTap(MemoryTap);
        impl WireTap for OrdinaryTap {
            const ENABLED: bool = true;
            fn on_event(&mut self, now: Instant, event: TapEvent) {
                self.0.on_event(now, event);
            }
        }
        let tap = MemoryTap::new();
        let shared = Arc::new(Mutex::new(OrdinaryTap(tap.clone())));
        let (sink, _rx) = crate::sink::frame_channel(1);
        let mut driver =
            DeliveryDriver::new_with_tap(sink, SessionOptions::ordered().delivery, false, &shared)
                .unwrap();
        driver.offer(frame(4)).unwrap();
        driver.progress().await.unwrap();
        drop(driver);
        assert_eq!(steps(&tap), [(4, None, Offered), (4, Some(1), Submitted)]);
    }

    #[tokio::test]
    async fn observer_failure_does_not_replace_an_error_or_panic_during_drop() {
        struct FailingTap;
        impl WireTap for FailingTap {
            const ENABLED: bool = true;
            fn try_on_flush_cancelled(&mut self, _: Instant, _: u64, _: u64) {
                panic!("observer failed during cancellation");
            }
            fn on_event(&mut self, _: Instant, event: TapEvent) {
                if let TapEvent::Qos(TapQosEvent::FrameDelivery {
                    step: SubmitFailed, ..
                }) = event
                {
                    panic!("observer failed");
                }
            }
        }

        let tap = Arc::new(Mutex::new(FailingTap));
        let policy = SessionOptions::ordered().delivery;
        let mut driver = DeliveryDriver::new_with_tap(RejectOnSubmit, policy, false, &tap).unwrap();
        driver.offer(frame(1)).unwrap();
        assert!(matches!(
            driver.progress().await,
            Err(ClientUtilsError::Io(_))
        ));
        drop(driver);
        assert!(!tap.is_poisoned());

        let (sink, _rx) = crate::sink::frame_channel(1);
        let outer = Arc::new(Mutex::new(tap.clone()));
        let mut driver = DeliveryDriver::new_with_tap(sink, policy, false, &outer).unwrap();
        driver.offer(frame(2)).unwrap();
        driver.progress().await.unwrap();
        drop(driver);
        assert!(!outer.is_poisoned());
        assert!(!tap.is_poisoned());

        // A synchronous teardown can run with the observer already borrowed.
        let (sink, _rx) = crate::sink::frame_channel(1);
        let mut driver = DeliveryDriver::new_with_tap(sink, policy, false, &tap).unwrap();
        driver.offer(frame(3)).unwrap();
        driver.progress().await.unwrap();
        let _guard = tap.lock().unwrap();
        drop(driver);
    }

    #[tokio::test]
    async fn disabled_observation_does_not_retain_the_tap_or_change_submit_errors() {
        let noop = Arc::new(Mutex::new(NoopTap));
        let policy = SessionOptions::ordered().delivery;
        let mut disabled =
            DeliveryDriver::new_with_tap(RejectOnSubmit, policy, false, &noop).unwrap();
        assert_eq!(Arc::strong_count(&noop), 1);
        disabled.offer(frame(3)).unwrap();
        assert!(matches!(
            disabled.progress().await,
            Err(ClientUtilsError::Io(_))
        ));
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
        let (mut immediate, tap) = traced(
            crate::sink::TokioMpscMediaSink::new(tx),
            SessionOptions::ordered().delivery,
        );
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
        drop(immediate);
        assert_eq!(
            steps(&tap),
            [
                (7, None, Offered),
                (7, Some(1), Submitted),
                (7, Some(1), Flushed)
            ]
        );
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
            let (mut driver, tap) = traced(
                OneShotFlushSink {
                    closed,
                    flushes: flushes.clone(),
                },
                SessionOptions::ordered().delivery,
            );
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
            drop(driver);
            assert_eq!(
                steps(&tap),
                [
                    (1, None, Offered),
                    (1, Some(1), Submitted),
                    (1, Some(1), FlushFailed)
                ]
            );
        }
    }
}
