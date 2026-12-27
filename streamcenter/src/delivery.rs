//! Subscriber-local handoff. A single lock serializes replay reads, live
//! offers, seek/recovery, and the terminal state. No I/O runs under this lock.
use futures::task::AtomicWaker;
use media_core::{
    MediaFrame,
    delivery::{DeliveryError, DeliveryPolicy, LiveBacklog, Offer, QueueLimits, VideoDependencies},
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Instant,
};
use tokio::sync::Semaphore;

use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    events::TryRecvError,
};

const MAX_REPLAY_BYTES: usize = 64 * 1024 * 1024;
const MAX_REPLAY_FRAMES: usize = 12_004;
pub(crate) fn default_policy(protocol: &crate::stream_source::PlayProtocol) -> DeliveryPolicy {
    // MoQ packages a single stream for independent audio, video and FETCH.
    // Trimming at a video boundary would silently truncate another alias.
    if *protocol == crate::stream_source::PlayProtocol::MoQ {
        DeliveryPolicy::ordered()
    } else {
        DeliveryPolicy::live()
    }
}

/// Split the global media cap evenly between history and delivery. A full
/// subscriber pool cannot prevent a publisher from recording its next GOP.
#[derive(Clone, Debug)]
pub(crate) struct MediaPools {
    pub cache: Arc<Semaphore>,
    pub delivery: Arc<Semaphore>,
}
impl MediaPools {
    pub fn new(bytes_per_pool: usize) -> Self {
        Self {
            cache: Arc::new(Semaphore::new(bytes_per_pool)),
            delivery: Arc::new(Semaphore::new(bytes_per_pool)),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct MediaBudget {
    global: Arc<Semaphore>,
    source: Arc<Semaphore>,
}
impl MediaBudget {
    pub fn new(global: Arc<Semaphore>) -> Self {
        Self {
            global,
            source: Arc::new(Semaphore::new(128 * 1024 * 1024)),
        }
    }
    pub fn account(&self) -> Account {
        Account {
            budget: self.clone(),
            held: 0,
        }
    }
}
#[derive(Debug)]
pub(crate) struct Account {
    budget: MediaBudget,
    held: usize,
}
impl Account {
    pub fn set(&mut self, bytes: usize) -> Result<(), DeliveryError> {
        if bytes > self.held {
            let diff = u32::try_from(bytes - self.held).map_err(|_| DeliveryError::Overloaded)?;
            let global = self
                .budget
                .global
                .try_acquire_many(diff)
                .map_err(|_| DeliveryError::Overloaded)?;
            let local = self
                .budget
                .source
                .try_acquire_many(diff)
                .map_err(|_| DeliveryError::Overloaded)?;
            global.forget();
            local.forget();
        } else if bytes < self.held {
            self.budget.global.add_permits(self.held - bytes);
            self.budget.source.add_permits(self.held - bytes);
        }
        self.held = bytes;
        Ok(())
    }
}
impl Drop for Account {
    fn drop(&mut self) {
        let _ = self.set(0);
    }
}

/// Only immutable references are frozen under the source's sequence barrier.
/// Headers are synthesized once, payload descriptors are cloned only on read.
#[derive(Debug, Default)]
pub(crate) struct ReplayCursor {
    frames: VecDeque<Arc<MediaFrame>>,
    bytes: usize,
    through: u64,
}
impl ReplayCursor {
    pub fn new(through: u64) -> Self {
        Self {
            through,
            ..Default::default()
        }
    }
    pub fn push(&mut self, frame: Arc<MediaFrame>) -> StreamCenterResult<()> {
        let bytes = self.bytes.saturating_add(frame.retained_bytes());
        if self.frames.len() >= MAX_REPLAY_FRAMES || bytes > MAX_REPLAY_BYTES {
            return Err(StreamCenterError::ReplayTooLarge);
        }
        self.bytes = bytes;
        self.frames.push_back(frame);
        Ok(())
    }
    pub fn has_keyframe(&self) -> bool {
        self.frames.iter().any(|f| f.is_video_key_frame())
    }
    fn pop(&mut self) -> Option<MediaFrame> {
        let frame = self.frames.pop_front()?;
        self.bytes -= frame.retained_bytes();
        let mut frame = Arc::unwrap_or_clone(frame);
        frame.set_ingested_at(tokio::time::Instant::now().into_std());
        Some(frame)
    }
}

#[derive(Debug)]
struct Ordered {
    queue: VecDeque<(Instant, Arc<MediaFrame>)>,
    limits: QueueLimits,
    bytes: usize,
    dependencies: VideoDependencies,
}
#[derive(Debug)]
enum Backlog {
    Live(Box<LiveBacklog<Arc<MediaFrame>>>),
    Ordered(Ordered),
}
impl Backlog {
    fn len(&self) -> usize {
        match self {
            Self::Live(q) => q.len(),
            Self::Ordered(q) => q.queue.len(),
        }
    }
    fn waiting(&self) -> bool {
        matches!(self, Self::Live(q) if q.waiting_for_keyframe())
    }
    fn bytes(&self) -> usize {
        match self {
            Self::Live(q) => q.retained_bytes(),
            Self::Ordered(q) => q.bytes + q.dependencies.retained_bytes(),
        }
    }
    fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Live(q) => q.deadline(),
            Self::Ordered(q) => q.queue.front().map(|(at, _)| *at + q.limits.max_age()),
        }
    }
    fn pop(&mut self) -> Option<MediaFrame> {
        match self {
            Self::Live(q) => q.pop_front().map(Arc::unwrap_or_clone),
            Self::Ordered(q) => {
                let (_, frame) = q.queue.pop_front()?;
                q.bytes -= frame.retained_bytes();
                Some(Arc::unwrap_or_clone(frame))
            }
        }
    }
    fn offer<const N: usize>(
        &mut self,
        frames: &[&MediaFrame; N],
        now: Instant,
        account: &mut Account,
        replay_bytes: usize,
    ) -> Result<Offer, DeliveryError> {
        match self {
            Self::Live(q) => {
                let mut outcome = Offer::Accepted;
                for frame in frames {
                    let result = q.offer(Arc::new((*frame).clone()), now)?;
                    if result != Offer::Accepted {
                        outcome = result
                    }
                }
                Ok(outcome)
            }
            Self::Ordered(q) => {
                // A layer switch supplies its new header and key as one batch.
                let mut next = if matches!(
                    frames.as_slice(),
                    [MediaFrame::VideoConfig { .. }, MediaFrame::Video { .. }]
                ) {
                    VideoDependencies::default()
                } else {
                    q.dependencies.clone()
                };
                for frame in frames {
                    next.advance(frame)?;
                }
                // Cloning a picture can shrink its backing vectors. Charge the
                // very allocations that pop() and restrict_tracks() release.
                let batch = frames.map(|frame| Arc::new(frame.clone()));
                let bytes = batch.iter().map(|f| f.retained_bytes()).sum::<usize>();
                let retained = bytes + next.retained_bytes();
                if frames.len() > q.limits.max_frames() || retained > q.limits.max_bytes() {
                    return Err(DeliveryError::FrameTooLarge);
                }
                if q.queue.len() + frames.len() > q.limits.max_frames()
                    || q.bytes + retained > q.limits.max_bytes()
                    || q.queue.front().is_some_and(|(at, _)| {
                        now.saturating_duration_since(*at) >= q.limits.max_age()
                    })
                {
                    return Err(DeliveryError::Overloaded);
                }
                // Reserve the complete batch before mutating the ordered prefix.
                account.set(replay_bytes + q.bytes + retained)?;
                q.dependencies = next;
                q.queue.extend(batch.map(|frame| (now, frame)));
                q.bytes += bytes;
                Ok(Offer::Accepted)
            }
        }
    }
}

#[derive(Debug)]
struct State {
    replay: ReplayCursor,
    backlog: Backlog,
    account: Account,
    closed: bool,
    receiver_gone: bool,
    error: Option<StreamCenterError>,
    last_sequence: u64,
    recoveries: u64,
    feedback: bool,
    audio: bool,
    video: bool,
}
impl State {
    fn charge(&mut self) -> Result<(), DeliveryError> {
        self.account.set(self.replay.bytes + self.backlog.bytes())
    }
    fn terminate(&mut self, error: StreamCenterError) {
        if !self.closed {
            self.closed = true;
            self.error = Some(error);
            if matches!(self.backlog, Backlog::Live(_)) {
                self.replay = ReplayCursor::default();
                // A failed live batch may be partially staged, never expose it.
                self.backlog = Backlog::Ordered(Ordered {
                    limits: DeliveryPolicy::live().limits(),
                    queue: VecDeque::new(),
                    bytes: 0,
                    dependencies: VideoDependencies::default(),
                });
            }
            let _ = self.charge();
        }
    }
    fn apply(
        &mut self,
        outcome: Result<Offer, DeliveryError>,
        was_waiting: bool,
    ) -> StreamCenterResult<Offer> {
        let result = outcome.and_then(|outcome| {
            if outcome != Offer::Accepted {
                if outcome == Offer::Recovered {
                    self.recoveries = self.recoveries.saturating_add(1);
                }
                if !self.replay.frames.is_empty() {
                    tracing::debug!(
                        through = self.replay.through,
                        sequence = self.last_sequence,
                        skipped = self.replay.frames.len(),
                        "invalidated subscriber replay"
                    );
                }
                self.replay = ReplayCursor::default();
            }
            self.feedback = self.backlog.waiting() && (self.feedback || !was_waiting);
            self.charge()?;
            Ok(outcome)
        });
        result.map_err(|error| {
            self.terminate(error.into());
            StreamCenterError::Delivery(error)
        })
    }
    fn pop(&mut self) -> Option<MediaFrame> {
        let frame = self.replay.pop().or_else(|| self.backlog.pop())?;
        let _ = self.charge();
        Some(frame)
    }
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    waker: AtomicWaker,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubscriberRetention {
    Keep,
    Disconnected,
    Evicted(DeliveryError),
}

#[derive(Debug)]
pub(crate) struct MediaSender {
    shared: Arc<Shared>,
    capacity: usize,
}
#[derive(Debug)]
pub(crate) struct MediaReceiver(Arc<Shared>);

pub(crate) fn channel(
    policy: DeliveryPolicy,
    video: bool,
    announced_video: bool,
    replay: ReplayCursor,
    budget: &MediaBudget,
    now: Instant,
) -> StreamCenterResult<(MediaSender, MediaReceiver)> {
    policy
        .validate()
        .map_err(|_| StreamCenterError::InvalidLimits)?;
    let backlog = match policy {
        DeliveryPolicy::Live {
            limits,
            recovery_timeout,
        } => {
            let mut q = LiveBacklog::new(limits, recovery_timeout, video)
                .map_err(|_| StreamCenterError::InvalidLimits)?;
            for frame in &replay.frames {
                if frame.is_metadata() || frame.is_sequence_header() || frame.is_video() {
                    q.seed(frame.clone(), now)?;
                }
            }
            if announced_video {
                q.wait_for_keyframe(now);
            }
            Backlog::Live(Box::new(q))
        }
        DeliveryPolicy::Ordered { limits, .. } => {
            let mut dependencies = VideoDependencies::default();
            for frame in &replay.frames {
                dependencies.advance(frame)?;
            }
            if dependencies.retained_bytes() > limits.max_bytes() {
                return Err(StreamCenterError::ReplayTooLarge);
            }
            Backlog::Ordered(Ordered {
                queue: VecDeque::new(),
                limits,
                bytes: 0,
                dependencies,
            })
        }
    };
    let mut state = State {
        last_sequence: replay.through,
        recoveries: 0,
        replay,
        backlog,
        account: budget.account(),
        closed: false,
        receiver_gone: false,
        error: None,
        feedback: false,
        audio: true,
        video,
    };
    state
        .charge()
        .map_err(|_| StreamCenterError::ReplayTooLarge)?;
    let shared = Arc::new(Shared {
        state: Mutex::new(state),
        waker: AtomicWaker::new(),
    });
    Ok((
        MediaSender {
            shared: shared.clone(),
            capacity: policy.limits().max_frames(),
        },
        MediaReceiver(shared),
    ))
}

impl MediaSender {
    pub fn max_capacity(&self) -> usize {
        self.capacity
    }
    pub fn capacity(&self) -> usize {
        self.capacity
            .saturating_sub(self.shared.state.lock().unwrap().backlog.len())
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.shared.state.lock().unwrap().backlog.deadline()
    }
    pub fn expects_video(&self) -> bool {
        self.shared.state.lock().unwrap().video
    }
    pub fn take_feedback(&self) -> bool {
        std::mem::take(&mut self.shared.state.lock().unwrap().feedback)
    }
    pub fn offer<const N: usize>(
        &self,
        seq: u64,
        frames: &[&MediaFrame; N],
        now: Instant,
    ) -> StreamCenterResult<Offer> {
        const { assert!(N > 0) };
        let mut state = self.shared.state.lock().unwrap();
        if state.closed || state.receiver_gone {
            return Err(StreamCenterError::Closed);
        }
        debug_assert!(seq > state.last_sequence);
        state.last_sequence = seq;
        if (frames[0].is_audio() && !state.audio) || (frames[0].is_video() && !state.video) {
            return Ok(Offer::Accepted);
        }
        let was_waiting = state.backlog.waiting();
        let State {
            backlog,
            account,
            replay,
            ..
        } = &mut *state;
        let result = backlog.offer(frames, now, account, replay.bytes);
        let result = state.apply(result, was_waiting);
        let wake = result.is_err() || state.backlog.len() != 0;
        drop(state);
        if wake {
            self.shared.waker.wake();
        }
        result
    }
    pub fn expire(&self, now: Instant) -> SubscriberRetention {
        let mut state = self.shared.state.lock().unwrap();
        if state.closed || state.receiver_gone {
            return SubscriberRetention::Disconnected;
        }
        if state.backlog.deadline().is_none_or(|d| d > now) {
            return SubscriberRetention::Keep;
        }
        let was_waiting = state.backlog.waiting();
        let result = match &mut state.backlog {
            Backlog::Live(q) => q.expire(now),
            Backlog::Ordered(_) => Err(DeliveryError::Overloaded),
        };
        let retention = match state.apply(result, was_waiting) {
            Ok(_) => SubscriberRetention::Keep,
            Err(StreamCenterError::Delivery(err)) => SubscriberRetention::Evicted(err),
            Err(_) => SubscriberRetention::Disconnected,
        };
        drop(state);
        self.shared.waker.wake();
        retention
    }
    pub fn failed(&self) {
        self.shared
            .state
            .lock()
            .unwrap()
            .terminate(StreamCenterError::SourceFailed);
        self.shared.waker.wake();
    }
}
impl Drop for MediaSender {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().closed = true;
        self.shared.waker.wake();
    }
}

impl MediaReceiver {
    pub fn expects_video(&self) -> bool {
        self.0.state.lock().unwrap().video
    }

    pub fn stats(&self) -> crate::events::DeliveryStats {
        let state = self.0.state.lock().unwrap();
        let (oldest, waiting) = match &state.backlog {
            Backlog::Live(q) => (q.oldest_queued_at(), q.waiting_for_keyframe()),
            Backlog::Ordered(q) => (q.queue.front().map(|(at, _)| *at), false),
        };
        crate::events::DeliveryStats {
            live_frames: state.backlog.len(),
            replay_frames: state.replay.frames.len(),
            retained_bytes: state.account.held,
            oldest_live_age: oldest.map(|at| {
                tokio::time::Instant::now()
                    .into_std()
                    .saturating_duration_since(at)
            }),
            recoveries: state.recoveries,
            waiting_for_keyframe: waiting,
            last_sequence: state.last_sequence,
        }
    }

    pub fn restrict_tracks(&mut self, audio: bool, video: bool) {
        let mut state = self.0.state.lock().unwrap();
        state.audio &= audio;
        state.video &= video;
        state.feedback &= video;
        let keep =
            |frame: &Arc<MediaFrame>| (!frame.is_audio() || audio) && (!frame.is_video() || video);
        state.replay.frames.retain(keep);
        state.replay.bytes = state.replay.frames.iter().map(|f| f.retained_bytes()).sum();
        match &mut state.backlog {
            Backlog::Live(q) => q.restrict_tracks(audio, video),
            Backlog::Ordered(q) => {
                q.queue.retain(|(_, frame)| keep(frame));
                if !video {
                    q.dependencies = VideoDependencies::default();
                }
                q.bytes = q.queue.iter().map(|(_, f)| f.retained_bytes()).sum();
            }
        }
        let _ = state.charge();
    }

    pub fn len(&self) -> usize {
        let state = self.0.state.lock().unwrap();
        state.replay.frames.len() + state.backlog.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn pop(&mut self) -> Option<MediaFrame> {
        self.0.state.lock().unwrap().pop()
    }
    pub fn try_recv(&mut self) -> Result<Option<MediaFrame>, TryRecvError> {
        let mut state = self.0.state.lock().unwrap();
        if let Some(frame) = state.pop() {
            return Ok(Some(frame));
        }
        if let Some(error) = state.error.take() {
            return Err(error.into());
        }
        if state.closed {
            Ok(None)
        } else {
            Err(TryRecvError::Empty)
        }
    }
    pub fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<StreamCenterResult<Option<MediaFrame>>> {
        self.0.waker.register(cx.waker());
        match self.try_recv() {
            Ok(frame) => Poll::Ready(Ok(frame)),
            Err(TryRecvError::Empty) => Poll::Pending,
            Err(TryRecvError::Failed(error)) => Poll::Ready(Err(error)),
        }
    }
}
impl Drop for MediaReceiver {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().receiver_gone = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn dropped_receiver_reports_disconnected_instead_of_eviction() {
        let now = Instant::now();
        let pools = MediaPools::new(1024 * 1024);
        let budget = MediaBudget::new(pools.delivery);
        let policy = DeliveryPolicy::Ordered {
            limits: QueueLimits::new(2, 1024 * 1024, Duration::from_millis(50)).unwrap(),
            stall_timeout: Duration::from_millis(50),
        };
        let (sender, receiver) =
            channel(policy, false, false, ReplayCursor::default(), &budget, now).unwrap();
        drop(receiver);
        let frame = MediaFrame::Audio {
            frame_info: codec_common::audio::AudioFrameInfo::new(
                codec_common::audio::AudioCodecCommon::OPUS,
                codec_common::FrameType::CodedFrames,
                codec_common::audio::SampleRate::Hz48000,
                codec_common::audio::SampleFormat::S16,
                codec_common::audio::ChannelLayout::Stereo,
                0,
            ),
            payload: tokio_util::bytes::Bytes::from_static(b"audio"),
        };
        assert!(matches!(
            sender.offer(1, &[&frame], now),
            Err(StreamCenterError::Closed)
        ));
        assert_eq!(
            sender.expire(now + Duration::from_secs(10)),
            SubscriberRetention::Disconnected
        );
    }
}
