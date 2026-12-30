//! Synchronous delivery decisions for one publication and one selected video layer.
//! All time comes from the caller, including timer ticks on a quiet source.
pub mod interleave;

use crate::MediaFrame;
use codec_common::video::VideoFrameUnit;
use codec_vvc::VvcSuffixHistory;
use std::{
    collections::VecDeque,
    num::NonZeroUsize,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::Arc,
    time::{Duration, Instant},
};
pub use stream_types::delivery::{
    LiveQueueDecision, QueueEffect, QueueFrameAction, QueueTrigger, RecoveryCause,
    VideoConfigChange,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("queue limits and deadlines must be positive and representable")]
pub struct InvalidLimits;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueLimits {
    max_frames: NonZeroUsize,
    max_bytes: NonZeroUsize,
    max_age: Duration,
}

pub const DURATION_HEADROOM: Duration = Duration::from_secs(3600);

pub fn validate_duration(duration: Duration) -> Result<(), InvalidLimits> {
    let Some(with_headroom) = duration.checked_add(DURATION_HEADROOM) else {
        return Err(InvalidLimits);
    };
    if duration.is_zero()
        || i64::try_from(with_headroom.as_nanos()).is_err()
        || Instant::now().checked_add(with_headroom).is_none()
    {
        return Err(InvalidLimits);
    }
    Ok(())
}

fn validate_time(duration: Duration) -> Result<(), InvalidLimits> {
    validate_duration(duration)
}

impl QueueLimits {
    pub fn new(
        max_frames: usize,
        max_bytes: usize,
        max_age: Duration,
    ) -> Result<Self, InvalidLimits> {
        validate_time(max_age)?;
        Ok(Self {
            max_frames: NonZeroUsize::new(max_frames).ok_or(InvalidLimits)?,
            max_bytes: NonZeroUsize::new(max_bytes).ok_or(InvalidLimits)?,
            max_age,
        })
    }
    pub fn max_frames(self) -> usize {
        self.max_frames.get()
    }
    pub fn max_bytes(self) -> usize {
        self.max_bytes.get()
    }
    pub fn max_age(self) -> Duration {
        self.max_age
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryPolicy {
    Ordered {
        limits: QueueLimits,
        stall_timeout: Duration,
    },
    Live {
        limits: QueueLimits,
        recovery_timeout: Duration,
    },
}
impl DeliveryPolicy {
    pub const DEFAULT_ORDERED_STALL_TIMEOUT: Duration = Duration::from_secs(5);
    pub const DEFAULT_RECOVERY_TIMEOUT: Duration = Duration::from_secs(8);

    /// Shared playback budgets. Protocol owners choose whether loss is allowed.
    pub fn live() -> Self {
        Self::Live {
            limits: QueueLimits::new(180, 8 * 1024 * 1024, Duration::from_secs(3)).unwrap(),
            recovery_timeout: Self::DEFAULT_RECOVERY_TIMEOUT,
        }
    }

    pub fn ordered() -> Self {
        Self::try_ordered(Self::DEFAULT_ORDERED_STALL_TIMEOUT).unwrap()
    }

    pub fn try_ordered(stall_timeout: Duration) -> Result<Self, InvalidLimits> {
        Ok(Self::Ordered {
            limits: QueueLimits::new(512, 16 * 1024 * 1024, stall_timeout)?,
            stall_timeout,
        })
    }

    pub fn limits(self) -> QueueLimits {
        match self {
            Self::Live { limits, .. } | Self::Ordered { limits, .. } => limits,
        }
    }
    pub fn validate(self) -> Result<(), InvalidLimits> {
        match self {
            Self::Live {
                recovery_timeout, ..
            } => validate_time(recovery_timeout),
            Self::Ordered { stall_timeout, .. } => validate_time(stall_timeout),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    Accepted,
    /// Discard any replay cursor. The new prefix is self-contained.
    Recovered,
    WaitingForKeyframe,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DeliveryError {
    #[error("frame or required decoder batch exceeds the delivery budget")]
    FrameTooLarge,
    #[error("timed out waiting for a decodable keyframe")]
    RecoveryTimeout,
    #[error("ordered delivery exhausted its budget")]
    Overloaded,
    #[error("a required video parameter was not delivered before this picture")]
    MissingVideoDependency,
}

/// Parameter sets actually delivered since the current entry point. A track
/// declaration alone cannot establish that an earlier picture was delivered.
#[derive(Clone, Debug, Default)]
pub struct VideoDependencies {
    suffixes: VvcSuffixHistory,
}

impl VideoDependencies {
    pub fn advance(&mut self, frame: &MediaFrame) -> Result<(), DeliveryError> {
        if let MediaFrame::Video { payload, .. } = frame {
            match payload {
                VideoFrameUnit::Vvc { unit } => {
                    if !self.suffixes.advance(unit) {
                        return Err(DeliveryError::MissingVideoDependency);
                    }
                }
                _ => *self = Self::default(),
            }
        }
        Ok(())
    }

    pub fn retained_bytes(&self) -> usize {
        self.suffixes.retained_heap_bytes()
    }
}

#[derive(Debug, Clone)]
struct Entry<T> {
    item: Arc<T>,
    bytes: usize,
    at: Instant,
    // A video configuration change (including a RID switch) invalidates
    // earlier keyframes even if their DTS and codec are identical.
    generation: u64,
}

impl<T> Entry<T> {
    fn effect(&self, action: QueueFrameAction) -> QueueEffect<&T> {
        QueueEffect::Frame {
            frame: &self.item,
            action,
        }
    }
}

// The callback borrows items that can be discarded before the operation
// finishes. Defer only its panic, without retaining frames or buffering events.
struct QueueObserver<F> {
    emit: F,
    status: std::thread::Result<()>,
}

impl<F> QueueObserver<F> {
    fn run<R>(emit: F, operation: impl FnOnce(&mut Self) -> R) -> R {
        let mut observer = Self {
            emit,
            status: Ok(()),
        };
        let result = operation(&mut observer);
        if let Err(payload) = observer.status {
            resume_unwind(payload);
        }
        result
    }

    fn callback<T>(&mut self) -> impl FnMut(QueueEffect<&T>)
    where
        F: FnMut(QueueEffect<&T>),
    {
        move |effect| {
            if self.status.is_ok() {
                // The observer is never re-entered after an unwind.
                self.status = catch_unwind(AssertUnwindSafe(|| (self.emit)(effect)));
            }
        }
    }
}

/// Live delivery backlog for one publication and video layer.
///
/// If an observer passed to a `*_with` method unwinds, further notifications
/// for this call stop. The queue finishes the operation before resuming the
/// original panic. Catching that panic does not roll the operation back.
#[derive(Debug, Clone)]
pub struct LiveBacklog<T = MediaFrame> {
    limits: QueueLimits,
    recovery_timeout: Duration,
    queue: VecDeque<Entry<T>>,
    headers: [Option<Entry<T>>; 3],
    bytes: usize,
    generation: u64,
    video: bool,
    decodable: bool,
    waiting_until: Option<Instant>,
    restore_headers: bool,
    pending_video_config: bool,
    dependencies: VideoDependencies,
}

impl<T: AsRef<MediaFrame> + Clone> LiveBacklog<T> {
    pub fn new(
        limits: QueueLimits,
        recovery_timeout: Duration,
        video: bool,
    ) -> Result<Self, InvalidLimits> {
        validate_time(recovery_timeout)?;
        Ok(Self {
            limits,
            recovery_timeout,
            queue: VecDeque::new(),
            headers: [None, None, None],
            bytes: 0,
            generation: 0,
            video,
            decodable: false,
            waiting_until: None,
            restore_headers: false,
            pending_video_config: false,
            dependencies: VideoDependencies::default(),
        })
    }
    pub fn len(&self) -> usize {
        self.queue.len()
    }
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
    pub fn retained_bytes(&self) -> usize {
        self.bytes + self.dependencies.retained_bytes()
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.queue
            .front()
            .map(|entry| entry.at + self.limits.max_age())
            .into_iter()
            .chain(self.waiting_until)
            .min()
    }
    pub fn oldest_queued_at(&self) -> Option<Instant> {
        self.queue.front().map(|item| item.at)
    }
    pub fn front(&self) -> Option<&T> {
        self.queue.front().map(|e| e.item.as_ref())
    }
    pub fn waiting_for_keyframe(&self) -> bool {
        self.waiting_until.is_some()
    }
    /// The retained decoder configuration selects the layer even when the
    /// queue is empty or a replacement keyframe is still pending.
    pub fn active_video_layer(&self) -> Option<&str> {
        self.headers[2]
            .as_ref()?
            .item
            .as_ref()
            .as_ref()
            .video_layer()
    }
    /// A server offer can be narrowed by the answer. Remove rejected tracks
    /// from both queued media and decoder state before further recovery.
    pub fn restrict_tracks(&mut self, audio: bool, video: bool) {
        self.restrict_tracks_with(audio, video, |_| {});
    }

    fn restrict_tracks_with(
        &mut self,
        audio: bool,
        video: bool,
        mut emit: impl FnMut(QueueEffect<&T>),
    ) {
        self.queue.retain(|entry| {
            let frame = entry.item.as_ref().as_ref();
            let keep = (!frame.is_audio() || audio) && (!frame.is_video() || video);
            if !keep {
                emit(entry.effect(QueueFrameAction::TrackRemoved));
            }
            keep
        });
        if !audio {
            self.headers[1] = None;
        }
        if !video {
            if self.pending_video_config
                && let Some(header) = &self.headers[2]
            {
                emit(header.effect(QueueFrameAction::TrackRemoved));
            }
            self.headers[2] = None;
            self.dependencies = VideoDependencies::default();
            self.pending_video_config = false;
            self.video = false;
            if self.waiting_until.take().is_some() {
                emit(QueueEffect::WaitCancelled);
            }
            self.decodable = false;
        }
        self.bytes = self.header_bytes()
            + self
                .queue
                .iter()
                .filter(|e| !self.is_header_ref(e))
                .map(|e| e.bytes)
                .sum::<usize>();
    }

    /// A negotiated video track may be silent before its first config or AU.
    /// Withdrawing it also invalidates decoder state for a future rendition.
    pub fn set_video_track(&mut self, active: bool, now: Instant) {
        self.update_video_track(active, now, |_| {});
    }

    /// Report only actual transitions, including queue removals on withdrawal.
    pub fn set_video_track_with(
        &mut self,
        active: bool,
        now: Instant,
        emit: impl FnMut(QueueEffect<&T>),
    ) {
        QueueObserver::run(emit, |observer| {
            self.update_video_track(active, now, observer.callback())
        });
    }

    fn update_video_track(
        &mut self,
        active: bool,
        now: Instant,
        emit: impl FnMut(QueueEffect<&T>),
    ) {
        if active {
            self.video = true;
            self.begin_wait(now, emit);
        } else {
            self.restrict_tracks_with(true, false, emit);
        }
    }

    /// A gap or stream restart invalidates inter-frame dependencies even
    /// when the next decoder configuration compares equal to the old one.
    pub fn require_video_keyframe(&mut self, now: Instant) {
        self.invalidate_video(now, |_| {});
    }

    pub fn require_video_keyframe_with(&mut self, now: Instant, emit: impl FnMut(QueueEffect<&T>)) {
        QueueObserver::run(emit, |observer| {
            self.invalidate_video(now, observer.callback())
        });
    }

    fn invalidate_video(&mut self, now: Instant, emit: impl FnMut(QueueEffect<&T>)) {
        self.dependencies = VideoDependencies::default();
        if self.video && self.decodable {
            self.generation += 1;
            self.decodable = false;
        }
        self.begin_wait(now, emit);
    }

    pub fn wait_for_keyframe(&mut self, now: Instant) {
        self.begin_wait(now, |_| {});
    }

    fn begin_wait(&mut self, now: Instant, mut emit: impl FnMut(QueueEffect<&T>)) {
        if self.video && !self.decodable && self.waiting_until.is_none() {
            self.waiting_until = Some(now + self.recovery_timeout);
            emit(QueueEffect::WaitingForKeyframe);
        }
    }

    pub fn pop_front(&mut self) -> Option<T> {
        let entry = self.queue.pop_front()?;
        if !self.is_header_ref(&entry) {
            self.bytes -= entry.bytes;
        }
        Some(Arc::unwrap_or_clone(entry.item))
    }

    fn is_header_ref(&self, entry: &Entry<T>) -> bool {
        self.headers
            .iter()
            .flatten()
            .any(|h| Arc::ptr_eq(&h.item, &entry.item))
    }
    fn header_bytes(&self) -> usize {
        self.headers.iter().flatten().map(|h| h.bytes).sum()
    }
    fn observe(
        &mut self,
        item: T,
        at: Instant,
        mut emit: impl FnMut(QueueEffect<&T>),
    ) -> Result<(Entry<T>, Option<usize>), DeliveryError> {
        let frame = item.as_ref();
        let bytes = frame.retained_bytes();
        let header: Option<usize> = match frame {
            MediaFrame::Metadata { .. } => Some(0),
            MediaFrame::AudioConfig { .. } => Some(1),
            MediaFrame::VideoConfig { .. } => Some(2),
            _ => None,
        };
        // A decoder batch needs every retained header and this item. Check
        // it before changing the generation, ending a wait or releasing a
        // pending header. A replaced header counts only in the old prefix.
        let replaced = header.and_then(|slot| self.headers[slot].as_ref());
        let kept_bytes = self.header_bytes() - replaced.map_or(0, |entry| entry.bytes);
        let kept_frames = self.headers.iter().flatten().count() - usize::from(replaced.is_some());
        if kept_frames >= self.limits.max_frames() || bytes > self.limits.max_bytes() - kept_bytes {
            return Err(DeliveryError::FrameTooLarge);
        }
        let change = if let MediaFrame::VideoConfig {
            config, layer_id, ..
        } = frame
        {
            let prior = self.headers[2]
                .as_ref()
                .and_then(|old| match old.item.as_ref().as_ref() {
                    MediaFrame::VideoConfig {
                        config,
                        layer_id: rid,
                        ..
                    } if rid == layer_id => Some(config),
                    _ => None,
                });
            match prior {
                Some(old) if old.same_decoder_config(config) => None,
                Some(old) if old.is_inband_update(config) => Some(VideoConfigChange::InBand),
                _ => Some(VideoConfigChange::Restart),
            }
        } else {
            None
        };
        // Restart releases the old history. Every other replacement must leave
        // room for it alongside the retained headers, including during seed.
        if header.is_some()
            && change != Some(VideoConfigChange::Restart)
            && self.dependencies.retained_bytes() > self.limits.max_bytes() - kept_bytes - bytes
        {
            return Err(DeliveryError::FrameTooLarge);
        }
        if let Some(change) = change {
            // Recovery only retains the latest header. In-order delivery can
            // keep the current GOP across an in-band update.
            self.generation += 1;
            emit(QueueEffect::Frame {
                frame: &item,
                action: QueueFrameAction::Configuration { change },
            });
            if change == VideoConfigChange::Restart {
                self.dependencies = VideoDependencies::default();
                self.pending_video_config = self.headers[2].is_some() || self.decodable;
                self.decodable = false;
                self.begin_wait(at, &mut emit);
            }
        }
        if frame.is_video_key_frame() {
            self.decodable = true;
            if self.waiting_until.take().is_some() {
                emit(QueueEffect::Frame {
                    frame: &item,
                    action: QueueFrameAction::KeyframeResumed,
                });
            }
        }
        let entry = Entry {
            item: Arc::new(item),
            bytes,
            at,
            generation: self.generation,
        };
        Ok((entry, header))
    }

    fn replace_header(&mut self, slot: usize, entry: Entry<T>) -> Option<Entry<T>> {
        let bytes = entry.bytes;
        let previous = self.headers[slot].replace(entry);
        if let Some(old) = &previous
            && !self.queue.iter().any(|e| Arc::ptr_eq(&old.item, &e.item))
        {
            self.bytes -= old.bytes;
        }
        self.bytes += bytes;
        previous
    }

    /// Register decoder state from the separately budgeted replay prefix.
    pub fn seed(&mut self, item: T, at: Instant) -> Result<(), DeliveryError> {
        if matches!(item.as_ref(), MediaFrame::Video { .. }) {
            let next = self.next_dependencies(item.as_ref(), 0)?;
            self.dependencies = next;
            if item.as_ref().is_video_key_frame() {
                self.decodable = true;
                self.waiting_until = None;
            }
        } else if let (entry, Some(slot)) = self.observe(item, at, |_| {})? {
            self.replace_header(slot, entry);
        }
        Ok(())
    }

    fn over_budget(&self) -> Option<RecoveryCause> {
        if self.queue.len() + usize::from(self.pending_video_config) > self.limits.max_frames() {
            Some(RecoveryCause::FrameLimit)
        } else if self.retained_bytes() > self.limits.max_bytes() {
            Some(RecoveryCause::ByteLimit)
        } else {
            None
        }
    }

    fn next_dependencies(
        &self,
        frame: &MediaFrame,
        bytes: usize,
    ) -> Result<VideoDependencies, DeliveryError> {
        let mut next = self.dependencies.clone();
        next.advance(frame)?;
        let minimum = self
            .header_bytes()
            .saturating_add(bytes)
            .saturating_add(next.retained_bytes());
        if minimum > self.limits.max_bytes() {
            return Err(DeliveryError::FrameTooLarge);
        }
        Ok(next)
    }

    pub fn offer(&mut self, item: T, now: Instant) -> Result<Offer, DeliveryError> {
        self.offer_inner(item, now, |_| {})
    }

    /// Emit committed decisions at the policy branch that made them.
    /// Observers borrow items only for the duration of a callback.
    pub fn offer_with(
        &mut self,
        item: T,
        now: Instant,
        emit: impl FnMut(QueueEffect<&T>),
    ) -> Result<Offer, DeliveryError> {
        QueueObserver::run(emit, |observer| {
            self.offer_inner(item, now, observer.callback())
        })
    }

    fn offer_inner(
        &mut self,
        item: T,
        now: Instant,
        mut emit: impl FnMut(QueueEffect<&T>),
    ) -> Result<Offer, DeliveryError> {
        if self.waiting_until.is_some_and(|t| t <= now) {
            emit(QueueEffect::RecoveryTimedOut);
            return Err(DeliveryError::RecoveryTimeout);
        }
        let frame = item.as_ref();
        let skipped = |action| QueueEffect::Frame {
            frame: &item,
            action,
        };
        if self.video && matches!(frame, MediaFrame::Video { .. }) {
            if let Some(config) = &self.headers[2]
                && (config.item.as_ref().as_ref().video_layer() != frame.video_layer()
                    || config.item.as_ref().as_ref().get_codec_name() != frame.get_codec_name())
            {
                emit(skipped(QueueFrameAction::SkippedIncompatibleVideo));
                return if self.waiting_for_keyframe() {
                    self.recover(now, RecoveryCause::IncompatibleVideo, emit)
                } else {
                    Ok(Offer::Accepted)
                };
            }
            if !frame.is_video_key_frame() && !self.decodable {
                self.begin_wait(now, &mut emit);
                emit(skipped(QueueFrameAction::SkippedWaitingForKeyframe));
                return self.recover(now, RecoveryCause::WaitingForKeyframe, emit);
            }
        }
        // Recovery invalidates the separate replay prefix, including its
        // audio config. Align subsequent media to the next decodable video.
        if self.restore_headers
            && self.waiting_for_keyframe()
            && matches!(frame, MediaFrame::Audio { .. })
        {
            emit(skipped(QueueFrameAction::SkippedWaitingForKeyframe));
            return Ok(Offer::WaitingForKeyframe);
        }
        let restore = self.restore_headers
            && (frame.is_video_key_frame()
                || (!self.waiting_for_keyframe() && matches!(frame, MediaFrame::Audio { .. })));
        let keyframe = frame.is_video_key_frame();
        let video_config = matches!(frame, MediaFrame::VideoConfig { .. });
        let next = if matches!(frame, MediaFrame::Video { .. }) {
            match self.next_dependencies(frame, frame.retained_bytes()) {
                Ok(next) => Some(next),
                Err(DeliveryError::MissingVideoDependency) if self.video => {
                    self.invalidate_video(now, &mut emit);
                    emit(skipped(QueueFrameAction::SkippedMissingDependency));
                    return self.recover(now, RecoveryCause::MissingDependency, emit);
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let replacing_pending = self.pending_video_config;
        let (entry, header) = self.observe(item, now, &mut emit)?;
        if let Some(next) = next {
            self.dependencies = next;
        }
        let previous_bytes = self.bytes;
        let previous_header = header.and_then(|slot| self.replace_header(slot, entry.clone()));
        if video_config && self.pending_video_config {
            // Preserve already queued media of the preceding generation.
            // The new header becomes readable atomically with its keyframe.
            if replacing_pending && let Some(previous) = previous_header {
                emit(previous.effect(QueueFrameAction::PendingHeaderReplaced));
            }
            emit(entry.effect(QueueFrameAction::HeaderDeferred));
            return if let Some(cause) = self.over_budget() {
                self.recover(now, cause, emit)
            } else {
                Ok(Offer::Accepted)
            };
        }
        if keyframe
            && std::mem::take(&mut self.pending_video_config)
            && !restore
            && let Some(header) = &self.headers[2]
        {
            self.queue.push_back(Entry {
                at: now,
                ..header.clone()
            });
            emit(header.effect(QueueFrameAction::HeaderScheduled));
        }
        if header.is_none() {
            self.bytes += entry.bytes;
        }
        self.queue.push_back(entry);
        let cause = self
            .over_budget()
            .or_else(|| {
                self.queue
                    .front()
                    .is_some_and(|e| now.saturating_duration_since(e.at) >= self.limits.max_age())
                    .then_some(RecoveryCause::AgeLimit)
            })
            .or(restore.then_some(RecoveryCause::RestoreHeaders));
        if let Some(cause) = cause {
            return self.recover(now, cause, emit).inspect_err(|_| {
                // Recovery rejected the new header with an earlier keyframe.
                // A new generation has no earlier candidate, and an incoming
                // keyframe was already checked against all retained headers.
                self.queue.pop_back();
                if let Some(slot) = header {
                    self.headers[slot] = previous_header;
                }
                self.bytes = previous_bytes;
            });
        }
        Ok(Offer::Accepted)
    }

    pub fn expire(&mut self, now: Instant) -> Result<Offer, DeliveryError> {
        self.expire_inner(now, |_| {})
    }

    pub fn expire_with(
        &mut self,
        now: Instant,
        emit: impl FnMut(QueueEffect<&T>),
    ) -> Result<Offer, DeliveryError> {
        QueueObserver::run(emit, |observer| self.expire_inner(now, observer.callback()))
    }

    fn expire_inner(
        &mut self,
        now: Instant,
        mut emit: impl FnMut(QueueEffect<&T>),
    ) -> Result<Offer, DeliveryError> {
        if self.waiting_until.is_some_and(|t| t <= now) {
            emit(QueueEffect::RecoveryTimedOut);
            return Err(DeliveryError::RecoveryTimeout);
        }
        if self.deadline().is_some_and(|t| t <= now) {
            self.recover(now, RecoveryCause::AgeLimit, emit)
        } else {
            Ok(Offer::Accepted)
        }
    }

    fn recover(
        &mut self,
        now: Instant,
        cause: RecoveryCause,
        mut emit: impl FnMut(QueueEffect<&T>),
    ) -> Result<Offer, DeliveryError> {
        // Validate the recovery point before discarding any accepted prefix.
        let header_bytes = self.header_bytes();
        let n_headers = self.headers.iter().flatten().count();
        let max_age = self.limits.max_age();
        let is_recent = |e: &Entry<T>| now.saturating_duration_since(e.at) < max_age;
        let video = self.video
            && (self.decodable || self.headers[2].is_some() || self.waiting_until.is_some());
        let mut dependencies = VideoDependencies::default();
        let mut trimmed =
            |entry: &Entry<T>| emit(entry.effect(QueueFrameAction::Trimmed { cause }));
        if video {
            let candidate = self.queue.iter().rposition(|e| {
                e.generation == self.generation
                    && is_recent(e)
                    && e.item.as_ref().as_ref().is_video_key_frame()
            });
            if let Some(i) = candidate {
                let key = &self.queue[i];
                dependencies.advance(key.item.as_ref().as_ref())?;
                if key.bytes.saturating_add(dependencies.retained_bytes())
                    > self.limits.max_bytes() - header_bytes
                    || n_headers >= self.limits.max_frames()
                {
                    return Err(DeliveryError::FrameTooLarge);
                }
                for entry in self.queue.drain(..i) {
                    trimmed(&entry);
                }
            } else {
                for entry in self.queue.drain(..) {
                    trimmed(&entry);
                }
            }
        }
        let mut queue = std::mem::take(&mut self.queue);
        self.bytes = header_bytes;
        queue.retain(|e| {
            let frame = e.item.as_ref().as_ref();
            let keep = is_recent(e) && !frame.is_sequence_header() && !frame.is_metadata();
            if !keep {
                trimmed(e);
            }
            keep
        });
        // The previous history may include suffixes from a discarded GOP or
        // a separately budgeted replay cursor. Validate only the kept prefix.
        self.dependencies = dependencies;
        if video
            && queue.iter().skip(1).any(|entry| {
                self.dependencies
                    .advance(entry.item.as_ref().as_ref())
                    .is_err()
            })
        {
            for entry in queue.drain(..) {
                trimmed(&entry);
            }
        }
        self.bytes += queue.iter().map(|e| e.bytes).sum::<usize>();
        while !queue.is_empty()
            && (queue.len() + n_headers > self.limits.max_frames()
                || self.retained_bytes() > self.limits.max_bytes())
        {
            if video {
                for entry in queue.drain(..) {
                    trimmed(&entry);
                }
                self.bytes = header_bytes;
            } else if let Some(old) = queue.pop_front() {
                trimmed(&old);
                self.bytes -= old.bytes;
            }
        }
        self.restore_headers = queue.is_empty();
        if queue.is_empty() && video {
            self.dependencies = VideoDependencies::default();
            self.decodable = false;
            self.begin_wait(now, emit);
            return Ok(Offer::WaitingForKeyframe);
        }
        if !queue.is_empty() {
            for header in self.headers.iter().flatten() {
                self.queue.push_back(Entry {
                    at: queue[0].at,
                    ..header.clone()
                });
                emit(header.effect(QueueFrameAction::HeaderScheduled));
            }
            emit(queue[0].effect(QueueFrameAction::RecoveryPoint { cause }));
            self.queue.append(&mut queue);
        }
        Ok(Offer::Recovered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
            SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };

    #[test]
    fn hevc_retention_counts_each_owned_profile_table() {
        use codec_common::video::HevcVideoConfig;
        // Two parameter sets with six temporal slots each. Even slots
        // without optional profiles take up space in the retained table.
        let vps = Bytes::from_static(&[
            64, 1, 12, 13, 255, 255, 1, 96, 0, 0, 3, 0, 176, 0, 0, 3, 0, 0, 3, 0, 120, 0, 0, 44, 9,
        ]);
        let sps = Bytes::from_static(&[
            66, 1, 13, 1, 96, 0, 0, 3, 0, 176, 0, 0, 3, 0, 0, 3, 0, 120, 0, 0, 160, 32, 129, 5,
            148, 191, 194, 8,
        ]);
        let mut parsed = HevcVideoConfig::from_parameter_sets(&[vps], &[sps], &[])
            .unwrap()
            .unwrap();
        parsed.hvcc = None;
        let slots = parsed.sps.as_ref().unwrap().profile_tier_level.sub_layers();
        assert_eq!(slots.len(), 6);
        let tables = 2 * size_of_val(slots);
        let frame = MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(parsed.into()),
            layer_id: None,
        };
        assert_eq!(
            frame.retained_bytes(),
            size_of::<MediaFrame>()
                + size_of::<VideoConfig>()
                + size_of::<HevcVideoConfig>()
                + tables
        );
    }

    fn video(time: u64, key: bool, rid: &str) -> MediaFrame {
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                if key {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_ms(time),
            )
            .with_layer(Some(rid.into())),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(b"payload"),
            },
        }
    }
    #[test]
    fn video_receipts_retain_only_coded_sample_timing() {
        let mut sample = video(40, true, "q");
        let timing = sample.coded_video_timing().unwrap();
        assert_eq!(timing.dts_ns, 40_000_000);
        assert!(timing.keyframe);
        assert!(!video(80, false, "q").coded_video_timing().unwrap().keyframe);
        assert!(header(640, "q").coded_video_timing().is_none());
        for marker in [FrameType::SequenceStart, FrameType::SequenceEnd] {
            let MediaFrame::Video { frame_info, .. } = &mut sample else {
                unreachable!()
            };
            frame_info.frame_type = marker;
            assert!(sample.coded_video_timing().is_none());
        }
    }

    fn header(width: u32, rid: &str) -> MediaFrame {
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Vp8(Vp8VideoConfig {
                width: Some(width),
                height: Some(180),
                ..Default::default()
            })),
            layer_id: Some(rid.into()),
        }
    }
    fn audio_header(opus: OpusConfig) -> MediaFrame {
        let config = AudioConfig::Opus(opus);
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: config.audio_format().unwrap(),
            config: Box::new(config),
        }
    }
    fn audio(time: u64) -> MediaFrame {
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                time * 1_000_000,
            ),
            payload: Bytes::from_static(b"audio"),
        }
    }
    fn queue(n: usize, video: bool) -> LiveBacklog {
        LiveBacklog::new(
            QueueLimits::new(n, 1024 * 1024, Duration::from_secs(2)).unwrap(),
            Duration::from_secs(3),
            video,
        )
        .unwrap()
    }

    #[test]
    fn rolling_audio_reports_the_evicted_entry_and_the_retained_boundary() {
        use QueueFrameAction::{RecoveryPoint, Trimmed};
        let now = Instant::now();
        let age = Duration::from_secs(2);
        let bytes = audio(1).retained_bytes();
        for (frames, budget, interval, cause) in [
            (1, 2 * bytes, Duration::ZERO, RecoveryCause::FrameLimit),
            (2, bytes, Duration::ZERO, RecoveryCause::ByteLimit),
            (2, 2 * bytes, age, RecoveryCause::AgeLimit),
        ] {
            let limits = QueueLimits::new(frames, budget, age).unwrap();
            let mut q = LiveBacklog::new(limits, age, false).unwrap();
            q.offer(audio(10), now).unwrap();
            let mut plain = q.clone();
            let mut observed = Vec::new();
            let result = q.offer_with(audio(20), now + interval, |effect| {
                observed.push(effect.map(MediaFrame::get_decode_timestamp_ms));
            });
            assert_eq!(plain.offer(audio(20), now + interval), result);
            assert_eq!(result, Ok(Offer::Recovered));
            assert_eq!(
                observed,
                [
                    QueueEffect::Frame {
                        frame: 10,
                        action: Trimmed { cause }
                    },
                    QueueEffect::Frame {
                        frame: 20,
                        action: RecoveryPoint { cause }
                    },
                ]
            );
            assert_eq!(plain.deadline(), q.deadline());
            assert_eq!(plain.retained_bytes(), q.retained_bytes());
            assert_eq!(q.pop_front().unwrap().get_decode_timestamp_ms(), 20);
            assert!(q.is_empty());
        }
    }

    #[test]
    fn observer_unwind_finishes_audio_recovery_before_propagating() {
        use std::panic::panic_any;

        let now = Instant::now();
        let mut q = queue(1, false);
        q.offer(audio(10), now).unwrap();
        let mut calls = 0;
        let panic = catch_unwind(AssertUnwindSafe(|| {
            q.offer_with(audio(20), now, |effect| {
                calls += 1;
                panic_any(effect.map(MediaFrame::get_decode_timestamp_ms));
            })
        }))
        .unwrap_err();
        assert_eq!(
            *panic.downcast::<QueueEffect<u64>>().unwrap(),
            QueueEffect::Frame {
                frame: 10,
                action: QueueFrameAction::Trimmed {
                    cause: RecoveryCause::FrameLimit,
                },
            }
        );
        assert_eq!(calls, 1);
        assert_eq!(q.retained_bytes(), audio(20).retained_bytes());
        assert_eq!(q.pop_front().unwrap().get_decode_timestamp_ms(), 20);
        assert!(q.is_empty());
        assert_eq!(q.retained_bytes(), 0);
    }

    #[test]
    fn observer_unwind_finishes_expiry_and_track_withdrawal() {
        let now = Instant::now();
        let mut q = queue(4, true);
        q.offer(header(320, "a"), now).unwrap();
        q.offer(video(1, true, "a"), now).unwrap();
        let at = q.deadline().unwrap();
        let expired = catch_unwind(AssertUnwindSafe(|| q.expire_with(at, |_| panic!("expiry"))));
        assert!(expired.is_err());
        assert!(q.is_empty());
        assert!(q.waiting_for_keyframe());
        assert_eq!(q.retained_bytes(), header(320, "a").retained_bytes());
        assert_eq!(q.deadline(), Some(at + q.recovery_timeout));

        q.offer(video(2, true, "a"), at).unwrap();
        q.offer(audio(3), at).unwrap();
        let removed = catch_unwind(AssertUnwindSafe(|| {
            q.set_video_track_with(false, at, |_| panic!("withdrawal"));
        }));
        assert!(removed.is_err());
        assert_eq!(q.active_video_layer(), None);
        assert_eq!(q.retained_bytes(), audio(3).retained_bytes());
        assert_eq!(q.pop_front().unwrap().get_decode_timestamp_ms(), 3);
        assert!(q.is_empty());
    }

    #[test]
    fn observer_unwind_keeps_the_new_configuration_and_keyframe_deadline() {
        let now = Instant::now();
        let mut q = queue(4, true);
        q.offer(header(320, "a"), now).unwrap();
        q.offer(video(1, true, "a"), now).unwrap();
        let changed = catch_unwind(AssertUnwindSafe(|| {
            q.offer_with(header(640, "b"), now, |_| panic!("configuration"))
        }));
        assert!(changed.is_err());
        assert_eq!(q.active_video_layer(), Some("b"));
        assert!(q.waiting_for_keyframe());
        assert_eq!(q.offer(video(2, true, "b"), now), Ok(Offer::Accepted));
        assert!(!q.waiting_for_keyframe());

        let required = catch_unwind(AssertUnwindSafe(|| {
            q.require_video_keyframe_with(now, |_| panic!("keyframe"));
        }));
        assert!(required.is_err());
        assert!(q.waiting_for_keyframe());
        assert_eq!(q.waiting_until, Some(now + q.recovery_timeout));
    }

    #[test]
    fn a_pending_header_is_replaced_before_its_successor_is_scheduled() {
        use QueueFrameAction::*;
        let mut q = queue(8, true);
        let now = Instant::now();
        q.offer(header(320, "a"), now).unwrap();
        q.offer(video(1, true, "a"), now).unwrap();
        let mut observed = vec![];
        let mut emit = |effect: QueueEffect<&MediaFrame>| {
            observed.push(effect.map(MediaFrame::get_decode_timestamp_ms));
        };
        for (seq, layer) in [(2, "b"), (3, "c")] {
            let mut config = header(640, layer);
            config.set_decode_timestamp_ms(seq);
            q.offer_with(config, now, &mut emit).unwrap();
        }
        q.offer_with(video(4, true, "b"), now, &mut emit).unwrap();
        q.offer_with(video(5, true, "c"), now, &mut emit).unwrap();
        let at = |frame, action| QueueEffect::Frame { frame, action };
        let restart = Configuration {
            change: VideoConfigChange::Restart,
        };
        let cause = RecoveryCause::IncompatibleVideo;
        assert_eq!(
            observed,
            [
                at(2, restart),
                QueueEffect::WaitingForKeyframe,
                at(2, HeaderDeferred),
                at(3, restart),
                at(2, PendingHeaderReplaced),
                at(3, HeaderDeferred),
                at(4, SkippedIncompatibleVideo),
                at(0, Trimmed { cause }),
                at(1, Trimmed { cause }),
                at(5, KeyframeResumed),
                at(3, HeaderScheduled),
                at(
                    5,
                    RecoveryPoint {
                        cause: RecoveryCause::RestoreHeaders
                    }
                ),
            ]
        );
        assert_eq!(q.pop_front().unwrap().get_decode_timestamp_ms(), 3);
        assert_eq!(q.pop_front().unwrap().get_decode_timestamp_ms(), 5);
        assert!(q.is_empty());
    }

    #[test]
    fn a_pending_header_can_leave_and_reenter_the_queue_during_one_offer() {
        use QueueFrameAction::*;
        let mut q = queue(3, true);
        let now = Instant::now();
        let mut next = header(640, "b");
        next.set_decode_timestamp_ms(2);
        for frame in [header(320, "a"), video(1, true, "a"), next] {
            q.offer(frame, now).unwrap();
        }
        let mut effects = Vec::new();
        let outcome = q.offer_with(video(3, true, "b"), now, |effect| {
            effects.push(effect.map(MediaFrame::get_decode_timestamp_ms));
        });
        assert_eq!(outcome, Ok(Offer::Recovered));
        let at = |frame, action| QueueEffect::Frame { frame, action };
        let cause = RecoveryCause::FrameLimit;
        assert_eq!(
            effects,
            [
                at(3, KeyframeResumed),
                at(2, HeaderScheduled),
                at(0, Trimmed { cause }),
                at(1, Trimmed { cause }),
                at(2, Trimmed { cause }),
                at(2, HeaderScheduled),
                at(3, RecoveryPoint { cause }),
            ]
        );
        assert_eq!(q.pop_front().unwrap().get_decode_timestamp_ms(), 2);
        assert_eq!(q.pop_front().unwrap().get_decode_timestamp_ms(), 3);
        assert!(q.is_empty());
    }

    #[test]
    fn quiet_expiry_and_withdrawal_report_real_wait_transitions_once() {
        let mut q = queue(4, true);
        let now = Instant::now();
        q.offer(video(1, true, "a"), now).unwrap();
        let at = q.deadline().unwrap();
        let mut log = Vec::new();
        let mut emit = |event: QueueEffect<&MediaFrame>| {
            log.push(event.map(MediaFrame::get_decode_timestamp_ms));
        };
        assert_eq!(q.expire_with(at, &mut emit), Ok(Offer::WaitingForKeyframe));
        let deadline = q.deadline();
        q.offer_with(video(2, false, "a"), at, &mut emit).unwrap();
        q.offer_with(audio(3), at, &mut emit).unwrap();
        q.require_video_keyframe_with(at, &mut emit);
        assert_eq!(q.deadline(), deadline);
        q.set_video_track_with(false, at, &mut emit);
        q.set_video_track_with(false, at, &mut emit);
        assert_eq!(q.deadline(), None);
        assert_eq!(
            log,
            [
                QueueEffect::Frame {
                    frame: 1,
                    action: QueueFrameAction::Trimmed {
                        cause: RecoveryCause::AgeLimit
                    }
                },
                QueueEffect::WaitingForKeyframe,
                QueueEffect::Frame {
                    frame: 2,
                    action: QueueFrameAction::SkippedWaitingForKeyframe
                },
                QueueEffect::Frame {
                    frame: 3,
                    action: QueueFrameAction::SkippedWaitingForKeyframe
                },
                QueueEffect::WaitCancelled,
            ]
        );
    }
    #[test]
    fn ordered_limits_follow_the_validated_stall_timeout() {
        let timeout = Duration::from_secs(12);
        let policy = DeliveryPolicy::try_ordered(timeout).unwrap();
        assert_eq!(policy.limits().max_age(), timeout);
        assert_eq!(
            policy.limits().max_bytes(),
            DeliveryPolicy::ordered().limits().max_bytes()
        );
        assert_eq!(
            policy.limits().max_frames(),
            DeliveryPolicy::ordered().limits().max_frames()
        );
        assert_eq!(
            DeliveryPolicy::try_ordered(Duration::ZERO),
            Err(InvalidLimits)
        );
        assert_eq!(
            DeliveryPolicy::try_ordered(Duration::from_secs(9_223_372_035)),
            Err(InvalidLimits)
        );
        assert_eq!(
            DeliveryPolicy::try_ordered(Duration::MAX),
            Err(InvalidLimits)
        );
    }

    #[test]
    fn budget_includes_headers_and_non_payload_memory() {
        let now = Instant::now();
        let config = header(320, "low");
        let size = config.retained_bytes();
        assert!(size > config.payload_bytes_len());
        assert!(QueueLimits::new(0, size, Duration::from_secs(1)).is_err());
        assert!(QueueLimits::new(2, size, Duration::ZERO).is_err());
        let mut q = LiveBacklog::new(
            QueueLimits::new(2, size, Duration::from_secs(1)).unwrap(),
            Duration::from_secs(1),
            true,
        )
        .unwrap();
        q.offer(config, now).unwrap();
        q.pop_front();
        assert_eq!(q.retained_bytes(), size);
        assert_eq!(
            q.offer(video(0, true, "low"), now),
            Err(DeliveryError::FrameTooLarge)
        );
    }

    #[test]
    fn a_new_header_that_cannot_fit_with_the_keyframe_keeps_the_accepted_prefix() {
        let now = Instant::now();
        let key_at = now + Duration::from_millis(10);
        let config = header(320, "low");
        let key = video(1, true, "low");
        let prefix_bytes = config.retained_bytes() + key.retained_bytes();
        for extra in [
            MediaFrame::Metadata {
                timestamp_nano: 0,
                metadata: Box::default(),
            },
            audio_header(OpusConfig::default()),
        ] {
            let total = prefix_bytes + extra.retained_bytes();
            for (frames, bytes) in [(2, total), (3, total - 1)] {
                let limits = QueueLimits::new(frames, bytes, Duration::from_secs(2)).unwrap();
                let mut q = LiveBacklog::new(limits, Duration::from_secs(3), true).unwrap();
                q.offer(config.clone(), now).unwrap();
                q.offer(key.clone(), key_at).unwrap();
                let generation = q.generation;
                let deadline = q.deadline();
                let mut effects = Vec::new();
                assert_eq!(
                    q.offer_with(extra.clone(), key_at, |event| effects
                        .push(event.map(|_| ()))),
                    Err(DeliveryError::FrameTooLarge)
                );
                assert!(
                    effects.is_empty(),
                    "a rolled back header cannot trim the prefix"
                );
                assert_eq!(q.retained_bytes(), prefix_bytes);
                assert_eq!(q.generation, generation);
                assert_eq!(q.deadline(), deadline);
                assert!(!q.waiting_for_keyframe());
                assert!(q.pop_front().unwrap().is_sequence_header());
                assert_eq!(q.oldest_queued_at(), Some(key_at));
                let first = q.pop_front().unwrap();
                assert!(first.is_video_key_frame());
                assert_eq!(first.get_decode_timestamp_ms(), 1);
                assert!(q.is_empty());
                assert_eq!(q.retained_bytes(), config.retained_bytes());
                assert_eq!(q.offer(video(2, false, "low"), key_at), Ok(Offer::Accepted));
            }
        }
    }

    #[test]
    fn failed_audio_replacement_restores_the_header_for_later_recovery() {
        use codec_opus::head::OpusChannelMapping;

        let now = Instant::now();
        let audio = audio_header(OpusConfig::default());
        let config = header(320, "low");
        let key = video(1, true, "low");
        let budget = audio.retained_bytes() + config.retained_bytes() + key.retained_bytes();
        let limits = QueueLimits::new(3, budget, Duration::from_secs(2)).unwrap();
        let key_at = now + Duration::from_secs(1);
        let replacement = audio_header(OpusConfig {
            channel_mapping: Some(OpusChannelMapping::Family255Discrete {
                stream_count: 1.try_into().unwrap(),
                coupled_count: 1,
                mapping: vec![0u8.into(), 1u8.into()],
            }),
            ..Default::default()
        });
        for queued in [false, true] {
            let mut q = LiveBacklog::new(limits, Duration::from_secs(3), true).unwrap();
            if queued {
                q.offer(audio.clone(), now).unwrap();
            } else {
                q.seed(audio.clone(), now).unwrap();
            }
            q.offer(config.clone(), now).unwrap();
            q.offer(key.clone(), key_at).unwrap();
            assert_eq!(
                q.offer(replacement.clone(), key_at),
                Err(DeliveryError::FrameTooLarge)
            );
            assert_eq!(q.retained_bytes(), budget);
            assert_eq!(q.expire(now + limits.max_age()), Ok(Offer::Recovered));
            assert_eq!(q.oldest_queued_at(), Some(key_at));
            let restored = q.pop_front().unwrap();
            assert!(matches!(restored, MediaFrame::AudioConfig { .. }));
            assert_eq!(restored.retained_bytes(), audio.retained_bytes());
            assert!(q.pop_front().unwrap().is_sequence_header());
            assert!(q.pop_front().unwrap().is_video_key_frame());
            assert!(q.is_empty());
        }
    }

    #[test]
    fn latest_complete_keyframe_replaces_history_at_equal_dts() {
        let now = Instant::now();
        let mut q = queue(4, true);
        for frame in [
            header(320, "low"),
            video(0, true, "low"),
            video(1, false, "low"),
            video(1, true, "low"),
        ] {
            q.offer(frame, now).unwrap();
        }
        assert_eq!(q.offer(video(2, false, "low"), now), Ok(Offer::Recovered));
        assert!(q.pop_front().unwrap().is_sequence_header());
        let first = q.pop_front().unwrap();
        assert!(first.is_video_key_frame());
        assert_eq!(first.get_decode_timestamp_ms(), 1);
        assert_eq!(q.pop_front().unwrap().get_decode_timestamp_ms(), 2);
        assert!(q.is_empty());
    }
    #[test]
    fn config_and_layer_changes_exclude_stale_candidates() {
        let now = Instant::now();
        for rid in ["high", "low"] {
            let mut q = queue(3, true);
            assert_eq!(q.active_video_layer(), None);
            q.offer(header(320, "low"), now).unwrap();
            q.offer(video(1, true, "low"), now).unwrap();
            assert_eq!(q.active_video_layer(), Some("low"));
            q.offer(header(640, rid), now).unwrap();
            assert_eq!(q.offer(audio(2), now), Ok(Offer::WaitingForKeyframe));
            assert!(q.is_empty());
            assert_eq!(q.active_video_layer(), Some(rid));
            assert_eq!(
                q.offer(video(3, false, rid), now),
                Ok(Offer::WaitingForKeyframe)
            );
            assert_eq!(q.offer(video(4, true, rid), now), Ok(Offer::Recovered));
            assert_eq!(q.pop_front().unwrap().video_layer(), Some(rid));
            assert!(q.pop_front().unwrap().is_video_key_frame());
            assert_eq!(q.active_video_layer(), Some(rid));
            q.restrict_tracks(true, false);
            assert_eq!(q.active_video_layer(), None);
        }
    }
    #[test]
    fn unread_replay_cannot_leak_audio_before_its_header_is_restored() {
        let now = Instant::now();
        let mut q = queue(16, true);
        q.seed(audio_header(OpusConfig::default()), now).unwrap();
        q.seed(header(320, "low"), now).unwrap();
        q.offer(video(1, true, "low"), now).unwrap();
        let expiry = q.deadline().unwrap();
        assert_eq!(q.expire(expiry), Ok(Offer::WaitingForKeyframe));
        assert_eq!(q.offer(audio(2), expiry), Ok(Offer::WaitingForKeyframe));
        assert!(q.is_empty());
        assert_eq!(q.offer(video(3, true, "low"), expiry), Ok(Offer::Recovered));
        assert!(matches!(
            q.pop_front(),
            Some(MediaFrame::AudioConfig { .. })
        ));
        assert!(q.pop_front().unwrap().is_sequence_header());
        assert!(q.pop_front().unwrap().is_video_key_frame());
    }

    #[test]
    fn changed_video_config_is_published_with_its_keyframe() {
        let now = Instant::now();
        let mut q = queue(16, true);
        q.seed(header(320, "low"), now).unwrap();
        q.seed(video(1, true, "low"), now).unwrap();
        q.offer(header(640, "low"), now).unwrap();
        assert!(q.waiting_for_keyframe());
        assert!(q.is_empty());
        q.offer(video(2, true, "low"), now).unwrap();
        assert!(q.pop_front().unwrap().is_sequence_header());
        assert!(q.pop_front().unwrap().is_video_key_frame());
    }

    #[test]
    fn rejected_keyframe_keeps_the_prefix_and_pending_config_until_a_pair_fits() {
        let now = Instant::now();
        let config = header(640, "low");
        let key = video(2, true, "low");
        let budget = config.retained_bytes() + key.retained_bytes();
        let mut oversized_pair = key.clone();
        let MediaFrame::Video {
            payload: VideoFrameUnit::Vp8 { frame },
            ..
        } = &mut oversized_pair
        else {
            unreachable!()
        };
        *frame = Bytes::from_static(b"payload!");
        assert!(oversized_pair.retained_bytes() <= budget);

        let limits = QueueLimits::new(2, budget, Duration::from_secs(5)).unwrap();
        let mut q = LiveBacklog::new(limits, Duration::from_secs(3), true).unwrap();
        q.seed(header(320, "low"), now).unwrap();
        q.offer(video(1, true, "low"), now).unwrap();
        q.offer(config, now).unwrap();
        let deadline = q.deadline().unwrap();
        assert_eq!(
            q.offer(oversized_pair, now),
            Err(DeliveryError::FrameTooLarge)
        );
        assert_eq!(q.retained_bytes(), budget);
        assert_eq!(q.pop_front().unwrap().get_decode_timestamp_ms(), 1);
        assert!(q.is_empty());
        assert_eq!(q.deadline(), Some(deadline));
        assert!(q.waiting_for_keyframe());

        assert_eq!(q.offer(key, now), Ok(Offer::Accepted));
        assert!(q.pop_front().unwrap().is_sequence_header());
        assert_eq!(q.pop_front().unwrap().get_decode_timestamp_ms(), 2);
        assert!(q.is_empty());
        assert_eq!(q.deadline(), None);
    }

    #[test]
    fn a_one_frame_limit_cannot_publish_half_a_decoder_batch_or_reset_recovery() {
        let now = Instant::now();
        let mut q = queue(1, true);
        q.seed(header(320, "low"), now).unwrap();
        q.seed(video(1, true, "low"), now).unwrap();
        q.offer(header(640, "low"), now).unwrap();
        let deadline = q.deadline().unwrap();
        let bytes = q.retained_bytes();
        assert_eq!(
            q.offer(video(2, true, "low"), now),
            Err(DeliveryError::FrameTooLarge)
        );
        assert!(q.is_empty());
        assert_eq!(q.retained_bytes(), bytes);
        assert_eq!(q.deadline(), Some(deadline));
        assert_eq!(
            q.offer(video(3, true, "low"), deadline),
            Err(DeliveryError::RecoveryTimeout)
        );
    }

    #[test]
    fn rejected_replacement_leaves_the_pending_layer_and_cached_headers_intact() {
        let now = Instant::now();
        let metadata = MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::default(),
        };
        let key = video(2, true, "low");
        let config = header(640, "low");
        let pair_bytes = config.retained_bytes() + key.retained_bytes();
        let budget = metadata.retained_bytes() + pair_bytes;
        let limits = QueueLimits::new(3, budget, Duration::from_secs(5)).unwrap();
        let mut q = LiveBacklog::new(limits, Duration::from_secs(3), true).unwrap();
        q.seed(metadata, now).unwrap();
        q.seed(header(320, "low"), now).unwrap();
        q.seed(video(1, true, "low"), now).unwrap();
        q.offer(config, now).unwrap();
        let prior_bytes = q.retained_bytes();
        let replacement = header(1280, &"x".repeat("low".len() + key.retained_bytes() + 1));
        assert_eq!(replacement.retained_bytes(), pair_bytes + 1);
        assert_eq!(q.offer(replacement, now), Err(DeliveryError::FrameTooLarge));
        assert_eq!(q.retained_bytes(), prior_bytes);
        assert_eq!(q.offer(key, now), Ok(Offer::Accepted));
        assert_eq!(q.pop_front().unwrap().video_layer(), Some("low"));
        assert!(q.pop_front().unwrap().is_video_key_frame());
        assert!(q.is_empty());
    }

    #[test]
    fn age_and_recovery_deadlines_fire_on_a_quiet_source() {
        let now = Instant::now();
        let mut q = queue(4, true);
        q.offer(video(1, true, "low"), now).unwrap();
        let expiry = q.deadline().unwrap();
        assert_eq!(expiry, now + Duration::from_secs(2));
        assert_eq!(q.expire(expiry), Ok(Offer::WaitingForKeyframe));
        let end = q.deadline().unwrap();
        q.offer(video(10, false, "low"), expiry + Duration::from_millis(500))
            .unwrap();
        assert_eq!(q.deadline(), Some(end));
        assert_eq!(q.expire(end), Err(DeliveryError::RecoveryTimeout));
    }
    #[test]
    fn decoder_restart_with_unchanged_config_has_one_recovery_deadline() {
        let now = Instant::now();
        let mut q = queue(10, true);
        q.offer(header(320, "low"), now).unwrap();
        q.offer(video(0, true, "low"), now).unwrap();
        while q.pop_front().is_some() {}
        q.require_video_keyframe(now);
        let end = q.deadline().unwrap();
        q.require_video_keyframe(now + Duration::from_secs(1));
        assert_eq!(q.deadline(), Some(end));
        assert_eq!(q.expire(end), Err(DeliveryError::RecoveryTimeout));
        q.set_video_track(false, end);
        assert_eq!(q.deadline(), None);
    }

    #[test]
    fn negotiated_video_wait_survives_audio_and_clears_on_keyframe_or_withdrawal() {
        let now = Instant::now();
        let mut q = queue(10, true);
        assert_eq!(q.deadline(), None);
        q.set_video_track(true, now);
        let end = q.deadline().unwrap();
        q.offer(audio(0), now).unwrap();
        q.pop_front().unwrap();
        q.set_video_track(true, now + Duration::from_millis(1));
        assert_eq!(q.deadline(), Some(end));
        assert_eq!(q.expire(end), Err(DeliveryError::RecoveryTimeout));

        let mut q = queue(10, true);
        q.set_video_track(true, now);
        q.set_video_track(false, now);
        assert_eq!(q.deadline(), None);
        q.set_video_track(true, end);
        assert!(q.waiting_for_keyframe());
        q.offer(video(1, true, "new"), end).unwrap();
        assert!(q.pop_front().unwrap().is_video_key_frame());
        assert_eq!(q.deadline(), None);
    }

    #[test]
    fn pure_audio_rolls_without_requesting_video() {
        let now = Instant::now();
        let mut q = queue(3, false);
        for i in 0..450 {
            q.offer(audio(i), now).unwrap();
            assert!(q.len() <= 3);
            assert!(!q.waiting_for_keyframe());
        }
        assert_eq!(q.pop_front().unwrap().get_decode_timestamp_ms(), 447);
        assert_eq!(q.expire(now + Duration::from_secs(3)), Ok(Offer::Recovered));
        assert!(q.is_empty());
    }
}
