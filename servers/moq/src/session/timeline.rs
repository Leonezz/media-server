//! A service owns at most one object clock per publication, namespace and RID.
//! The producer owns the center subscription. Readers never drive that subscription
//! or wait on one another's QUIC writes. A watch notification is only a wake-up.
use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroUsize,
    sync::{Arc, Mutex, Weak},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use moq_adapter::{
    codec_bridge::{supports_audio_codec, supports_video_codec},
    egress::{
        FetchWindow, MAX_CACHED_MEDIA_AGE, MoqEgressEngine, MoqEgressEvent, MoqStandardTrackKind,
        SubscriptionRange,
    },
    errors::MoqAdapterError,
};
use moq_formats::{
    primitives::{GroupId, Location, TrackNamespace},
    transport::{
        error_codes::{PublishDoneCode, RequestErrorCode},
        params::LocationFilter,
    },
};
use stream_center::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{ResourceLifetime, Subscription, TrackSnapshot, TryRecvError},
    gop::{CodedVideoTiming, MediaFrame},
};
use stream_types::{PublicationKey, SubscriptionId, TrackState};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
};
use yams_diagnostics::{FailureCount, log_failure, log_task_exit};

// A service-local allocator never needs to keep a tombstone per retired name.
// A clock that exhausts its reservation stops before exposing another clock's ID.
const GROUP_RESERVATION: u64 = 1 << 32;
const CACHED_GROUPS: usize = 2;
pub(super) const MAX_EVENTS: usize = 2048;
const MAX_EVENT_BYTES: usize = 32 * 1024 * 1024;
const DELIVERY_BATCH: usize = 32;

#[derive(Hash, PartialEq, Eq, Clone)]
struct TimelineKey {
    publication: PublicationKey,
    namespace: TrackNamespace,
    layer: Option<String>,
}

struct Registry {
    limit: usize,
    next_group: u64,
    entries: HashMap<TimelineKey, Weak<Shared>>,
    owners: JoinSet<()>,
}

#[derive(Clone)]
pub(crate) struct Timelines(Arc<Mutex<Registry>>);

impl Timelines {
    pub(crate) fn new(limit: NonZeroUsize) -> Self {
        // Time distinguishes fresh service instances. Within this service only
        // the checked counter advances the clock, even if wall time rolls back.
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self(Arc::new(Mutex::new(Registry {
            limit: limit.get(),
            next_group: epoch.as_micros().try_into().unwrap_or(u64::MAX),
            entries: HashMap::new(),
            owners: JoinSet::new(),
        })))
    }

    pub(super) fn lookup(
        &self,
        publication: PublicationKey,
        namespace: TrackNamespace,
        layer: Option<String>,
    ) -> Option<Timeline> {
        let key = TimelineKey {
            publication,
            namespace,
            layer,
        };
        let shared = self.0.lock().unwrap().entries.get(&key)?.upgrade()?;
        // Do not expose an intermediate Largest Object while a new owner
        // is still packaging the initial replay prefix.
        let ready = *shared.wake.borrow() && shared.prepared.lock().unwrap().is_none();
        ready.then(|| Timeline::join(shared))
    }

    pub(super) async fn attach(
        &self,
        subscription: Subscription,
        namespace: &TrackNamespace,
    ) -> StreamCenterResult<Timeline> {
        let shared = self.reserve(subscription, namespace)?;
        let mut wake = shared.wake.clone();
        wake.wait_for(|ready| *ready)
            .await
            .map_err(|_| StreamCenterError::SourceFailed)?;
        Ok(Timeline::join(shared))
    }

    fn reserve(
        &self,
        subscription: Subscription,
        namespace: &TrackNamespace,
    ) -> StreamCenterResult<Arc<Shared>> {
        let key = TimelineKey {
            publication: subscription.publication().clone(),
            namespace: namespace.clone(),
            layer: subscription.selected_layer().map(str::to_owned),
        };
        let mut registry = self.0.lock().unwrap();
        while let Some(result) = registry.owners.try_join_next() {
            if let Err(error) = result {
                log_task_exit!("moq.timeline", &error);
            }
        }
        if let Some(shared) = registry.entries.get(&key).and_then(Weak::upgrade) {
            // Registration pinned and checked the generation for this caller.
            // Its unclaimed receiver is returned via its prepaid cleanup ticket.
            drop(registry);
            drop(subscription);
            return Ok(shared);
        }
        registry.entries.retain(|_, weak| weak.strong_count() != 0);
        if registry.entries.len() >= registry.limit || registry.owners.len() >= registry.limit {
            return Err(StreamCenterError::Busy);
        }
        let initial = registry.next_group;
        let end = initial
            .checked_add(GROUP_RESERVATION)
            .ok_or(StreamCenterError::Busy)?;
        registry.next_group = end;
        let window = Arc::new(Mutex::new(Window::new(
            &subscription,
            GroupId(initial),
            end,
        )));
        let (changed, wake) = watch::channel(false);
        // A pending PLI already covers any concurrent readers of this RID.
        let (keyframe, controls) = mpsc::channel(1);
        let shared = Arc::new(Shared {
            key: key.clone(),
            subscription_id: subscription.id(),
            lifetime: subscription.lifetime(),
            window: window.clone(),
            prepared: Mutex::new(None),
            wake,
            keyframe,
        });
        registry.entries.insert(key, Arc::downgrade(&shared));
        let initial_frames = subscription.len();
        registry.owners.spawn(produce(
            Arc::downgrade(&shared),
            subscription,
            initial_frames,
            window,
            changed,
            controls,
        ));
        Ok(shared)
    }

    // Called after the connection tasks and their admission jobs have exited.
    pub(crate) async fn shutdown(&self) {
        let mut owners = std::mem::take(&mut self.0.lock().unwrap().owners);
        while let Some(result) = owners.join_next().await {
            if let Err(error) = result {
                log_task_exit!("moq.timeline", &error);
            }
        }
    }
}

// The first successful commit transfers the unique receiver to its task.
// If all requests are cancelled before that commit, dropping this offer
// enqueues center cleanup synchronously, before the next lookup can run.
struct PreparedReceiver {
    subscription: Subscription,
    claim: oneshot::Sender<Subscription>,
}

struct Shared {
    key: TimelineKey,
    subscription_id: SubscriptionId,
    lifetime: ResourceLifetime,
    window: Arc<Mutex<Window>>,
    prepared: Mutex<Option<PreparedReceiver>>,
    wake: watch::Receiver<bool>,
    keyframe: mpsc::Sender<()>,
}

pub(super) struct Timeline {
    shared: Arc<Shared>,
    changed: watch::Receiver<bool>,
    next: u64,
}

pub(super) enum Selection {
    Status,
    Fetch(LocationFilter),
    Fill(LocationFilter),
}

pub(super) struct Snapshot {
    pub(super) next: u64,
    pub(super) largest: Option<Location>,
    // A valid standalone FETCH always gets a stream, even for an empty
    // selection. A fill with an empty range opens no stream (§3.4.1).
    pub(super) history: Option<FetchWindow>,
}

pub(super) enum Delivery {
    Media(MoqEgressEvent),
    Withdrawn {
        kind: MoqStandardTrackKind,
        withdraw_catalog: bool,
    },
}

pub(super) struct Event {
    pub(super) serial: u64,
    pub(super) content: Delivery,
    pub(super) ingested_at: Option<Instant>,
    queued_at: Instant,
    pub(super) video: Option<CodedVideoTiming>,
    bytes: usize,
}

pub(super) struct Batch {
    pub(super) events: Vec<Arc<Event>>,
    pub(super) end: Option<PublishDoneCode>,
}

impl Timeline {
    fn join(shared: Arc<Shared>) -> Self {
        let next = shared.window.lock().unwrap().next;
        Self {
            changed: shared.wake.clone(),
            shared,
            next,
        }
    }

    // Pending PUBLISHes retain a cursor, never a copy of every Fill payload.
    // A delayed REQUEST_OK reads this exact range, including any newly gone prefix.
    pub(super) fn reader_at(&self, snapshot: &Snapshot) -> Self {
        Self {
            shared: self.shared.clone(),
            changed: self.shared.wake.clone(),
            next: snapshot.next,
        }
    }

    pub(super) fn resume_fill(
        &self,
        kind: MoqStandardTrackKind,
        filter: LocationFilter,
        snapshot: &mut Snapshot,
    ) {
        if let Some((start, end)) = SubscriptionRange::fill(filter, snapshot.largest) {
            let mut window = self.shared.window.lock().unwrap();
            snapshot.history = Some(window.history(kind, start, end));
        }
    }

    pub(super) fn publication(&self) -> &PublicationKey {
        &self.shared.key.publication
    }

    pub(super) fn namespace(&self) -> &TrackNamespace {
        &self.shared.key.namespace
    }

    pub(super) fn id(&self) -> SubscriptionId {
        self.shared.subscription_id
    }

    pub(super) fn claim(&self) {
        let prepared = self.shared.prepared.lock().unwrap().take();
        if let Some(PreparedReceiver {
            subscription,
            claim,
        }) = prepared
        {
            // A failed owner also closes the watch. The next batch then
            // terminates this reader with INTERNAL_ERROR.
            let _ = claim.send(subscription);
        }
    }

    pub(super) fn request_keyframe(&self) -> StreamCenterResult<()> {
        match self.shared.keyframe.try_send(()) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(())) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(())) => Err(StreamCenterError::Closed),
        }
    }

    pub(super) async fn close(self) -> StreamCenterResult<()> {
        drop(self.changed);
        if let Some(shared) = Arc::into_inner(self.shared) {
            // Closing the final control sender wakes even a silent publication.
            drop(shared.keyframe);
            drop(shared.prepared);
            shared.lifetime.released().await?;
        }
        Ok(())
    }

    pub(super) fn largest(&self, kind: MoqStandardTrackKind) -> Option<Location> {
        self.shared
            .window
            .lock()
            .unwrap()
            .packager
            .largest_location(kind)
    }

    pub(super) fn snapshot(
        &self,
        kind: MoqStandardTrackKind,
        selection: Selection,
    ) -> Result<Snapshot, RequestErrorCode> {
        let mut window = self.shared.window.lock().unwrap();
        if window.end == Some(PublishDoneCode::InternalError) {
            return Err(RequestErrorCode::InternalError);
        }
        window.tracks.check(kind)?;
        let clock = &window.packager;
        let largest = clock.largest_location(kind);
        let bounds = match selection {
            Selection::Status => None,
            Selection::Fetch(filter) => Some(
                SubscriptionRange::fetch(filter, largest).ok_or(RequestErrorCode::InvalidRange)?,
            ),
            Selection::Fill(filter) => SubscriptionRange::fill(filter, largest),
        };
        let history = bounds.map(|(start, end)| window.history(kind, start, end));
        Ok(Snapshot {
            largest,
            next: window.next,
            history,
        })
    }

    fn has_batch(&self) -> bool {
        let window = self.shared.window.lock().unwrap();
        window.next != self.next || window.end.is_some()
    }

    pub(super) async fn ready(&mut self) {
        while !self.has_batch() {
            if self.changed.changed().await.is_err() {
                return;
            }
        }
    }

    // One cheap, rearmable notification per independent child cursor. Arm
    // before reading the window so concurrent appends cannot go unnoticed.
    pub(super) fn notification(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut changes = self.changed.clone();
        changes.mark_unchanged();
        let ready = self.has_batch();
        async move {
            if !ready {
                let _ = changes.changed().await;
            }
        }
    }

    pub(super) fn batch(&mut self) -> Batch {
        let mut window = self.shared.window.lock().unwrap();
        window.expire();
        let start = window.next - window.events.len() as u64;
        if self.next < start {
            self.next = window.next;
            return Batch {
                events: Vec::new(),
                end: Some(PublishDoneCode::TooFarBehind),
            };
        }
        let events: Vec<_> = window
            .events
            .range((self.next - start) as usize..)
            .take(DELIVERY_BATCH)
            .cloned()
            .collect();
        self.next += events.len() as u64;
        let end = if self.next != window.next {
            None
        } else if window.end.is_some() {
            window.end
        } else {
            self.changed
                .has_changed()
                .is_err()
                .then_some(PublishDoneCode::InternalError)
        };
        Batch { events, end }
    }

    #[cfg(test)]
    pub(super) fn cache_deadline(&self) -> Option<Instant> {
        self.shared.window.lock().unwrap().deadline()
    }

    #[cfg(test)]
    pub(super) fn inject(&self, frame: MediaFrame) {
        self.shared.window.lock().unwrap().push(frame);
    }
}

// TRACK_STATUS and SUBSCRIBE must agree even before a timeline exists.
// Unknown tracks can still appear. An exhaustive announcement can exclude one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Availability {
    Unknown,
    Absent,
    Available,
    Unsupported,
}

pub(super) struct Tracks {
    audio: Availability,
    video: Availability,
}

impl Tracks {
    pub(super) fn announced(snapshot: &TrackSnapshot) -> Self {
        fn classify<C: Copy>(
            state: &TrackState<C>,
            supported: impl FnOnce(C) -> bool,
        ) -> Availability {
            match state {
                TrackState::Unknown => Availability::Unknown,
                TrackState::Absent => Availability::Absent,
                TrackState::Present { codec, .. } if supported(*codec) => Availability::Available,
                TrackState::Present { .. } => Availability::Unsupported,
            }
        }
        Self {
            video: classify(&snapshot.video, supports_video_codec),
            audio: classify(&snapshot.audio, supports_audio_codec),
        }
    }

    pub(super) fn check(&self, kind: MoqStandardTrackKind) -> Result<(), RequestErrorCode> {
        use Availability::*;
        let state = match kind {
            MoqStandardTrackKind::Video => self.video,
            MoqStandardTrackKind::Audio => self.audio,
            MoqStandardTrackKind::Catalog => match (self.video, self.audio) {
                (Absent, Absent) => Absent,
                (Available, _) | (_, Available) => Available,
                (Unsupported, _) | (_, Unsupported) => Unsupported,
                _ => Unknown,
            },
        };
        match state {
            Absent => Err(RequestErrorCode::DoesNotExist),
            Unsupported => Err(RequestErrorCode::NotSupported),
            Unknown | Available => Ok(()),
        }
    }
}

struct Window {
    packager: MoqEgressEngine,
    group_end: u64,
    tracks: Tracks,
    events: VecDeque<Arc<Event>>,
    retained: usize,
    next: u64,
    end: Option<PublishDoneCode>,
    failures: FailureCount,
}

impl Window {
    fn deadline(&self) -> Option<Instant> {
        self.packager
            .media_deadline()
            .into_iter()
            .chain(
                self.events
                    .front()
                    .and_then(|e| e.queued_at.checked_add(MAX_CACHED_MEDIA_AGE)),
            )
            .min()
    }

    fn expire(&mut self) {
        let now = tokio::time::Instant::now().into_std();
        self.packager.expire_media(now);
        self.trim_events(now);
    }

    fn history(
        &mut self,
        kind: MoqStandardTrackKind,
        start: Location,
        end: Location,
    ) -> FetchWindow {
        // Take the expiry decision inside the snapshot lock. A reader can
        // reach this boundary before the timer task gets its next turn.
        self.expire();
        let history = self.packager.fetch_window(kind, start, end);
        if self.end == Some(PublishDoneCode::TrackEnded)
            && self.packager.largest_location(kind) == Some(end)
        {
            history.with_track_end(end)
        } else {
            history
        }
    }

    fn new(subscription: &Subscription, start: GroupId, group_end: u64) -> Self {
        Self {
            packager: MoqEgressEngine::with_initial_group(CACHED_GROUPS, start),
            group_end,
            tracks: Tracks::announced(subscription.snapshot()),
            events: VecDeque::new(),
            retained: 0,
            next: 0,
            end: None,
            failures: FailureCount::default(),
        }
    }

    fn push(&mut self, frame: MediaFrame) {
        if self.end.is_some() {
            return;
        }
        let now = tokio::time::Instant::now().into_std();
        let events = match self.packager.push_frame(now, &frame) {
            Ok(events) => {
                if frame.is_video() {
                    self.tracks.video = Availability::Available;
                } else if frame.is_audio() {
                    self.tracks.audio = Availability::Available;
                }
                events
            }
            Err(
                error @ (MoqAdapterError::UnsupportedAudioCodec
                | MoqAdapterError::UnsupportedVideoCodec),
            ) => {
                let video = matches!(error, MoqAdapterError::UnsupportedVideoCodec);
                let (kind, state) = if video {
                    (MoqStandardTrackKind::Video, &mut self.tracks.video)
                } else {
                    (MoqStandardTrackKind::Audio, &mut self.tracks.audio)
                };
                if *state == Availability::Unsupported {
                    return;
                }
                *state = Availability::Unsupported;
                self.append(
                    now,
                    Delivery::Withdrawn {
                        kind,
                        withdraw_catalog: self.tracks.check(MoqStandardTrackKind::Catalog).is_err(),
                    },
                    &frame,
                );
                let withdrawal = if video {
                    self.packager.withdraw_video(now)
                } else {
                    self.packager.withdraw_audio(now)
                };
                match withdrawal {
                    Ok(events) => events,
                    Err(error) => {
                        log_failure!(
                            WARN,
                            "moq.withdraw_track",
                            &error,
                            error.reason(),
                            "MoQ catalog update failed after retiring a track",
                            track = kind.track_name()
                        );
                        self.end = Some(PublishDoneCode::InternalError);
                        return;
                    }
                }
            }
            Err(error) => {
                if let Some(count) = self.failures.record() {
                    log_failure!(
                        WARN,
                        "moq.package",
                        &error,
                        error.reason(),
                        "MoQ frame dropped",
                        dts_ns = frame.get_decode_timestamp_ns(),
                        dropped = count
                    );
                }
                if matches!(error, MoqAdapterError::LocationExhausted) {
                    self.end = Some(PublishDoneCode::InternalError);
                }
                return;
            }
        };
        for event in events {
            if matches!(&event, MoqEgressEvent::Object(obj) if obj.group_id.0 >= self.group_end) {
                self.end = Some(PublishDoneCode::InternalError);
                return;
            }
            self.append(now, Delivery::Media(event), &frame);
        }
    }

    fn append(&mut self, now: Instant, content: Delivery, frame: &MediaFrame) {
        let bytes = match &content {
            Delivery::Media(MoqEgressEvent::Object(obj)) => {
                // Includes any codec-specific backing allocations retained by LOC.
                obj.retained_bytes()
            }
            _ => 0,
        };
        let event = Event {
            serial: self.next,
            ingested_at: frame.ingested_at(),
            queued_at: now,
            video: frame.coded_video_timing(),
            content,
            bytes,
        };
        self.next += 1;
        self.events.push_back(Arc::new(event));
        self.retained = self.retained.saturating_add(bytes);
        self.trim_events(now);
    }

    fn trim_events(&mut self, now: Instant) {
        while self.events.len() > MAX_EVENTS
            || self.retained > MAX_EVENT_BYTES
            || self
                .events
                .front()
                .is_some_and(|e| now.saturating_duration_since(e.queued_at) >= MAX_CACHED_MEDIA_AGE)
        {
            let expired = self.events.pop_front().unwrap();
            self.retained -= expired.bytes;
        }
    }
}

// Only the producer inserts objects. While it waits, the oldest deadline
// can only move later, including when a reader prunes an expired prefix.
async fn expire_until_empty(window: &Mutex<Window>) {
    loop {
        let Some(deadline) = window.lock().unwrap().deadline() else {
            return;
        };
        tokio::time::sleep_until(deadline.into()).await;
        window.lock().unwrap().expire();
    }
}

async fn wait_with_expiry<F: Future>(window: &Mutex<Window>, operation: F) -> F::Output {
    tokio::pin!(operation);
    tokio::select! {
        result = &mut operation => result,
        () = expire_until_empty(window) => operation.await,
    }
}

async fn produce(
    shared: Weak<Shared>,
    mut subscription: Subscription,
    mut initial_frames: usize,
    window: Arc<Mutex<Window>>,
    changed: watch::Sender<bool>,
    mut controls: mpsc::Receiver<()>,
) {
    // Freeze the initial count once. A large GOP can span many fair turns,
    // but every reader must await its end before taking the first snapshot.
    // Never wait for an extra frame if LiveBacklog invalidates the replay.
    while initial_frames != 0 && !controls.is_closed() {
        {
            let mut w = window.lock().unwrap();
            for _ in 0..initial_frames.min(DELIVERY_BATCH) {
                match subscription.try_recv() {
                    Ok(Some(frame)) => w.push(frame),
                    Ok(None) | Err(TryRecvError::Empty) => {
                        initial_frames = 0;
                        break;
                    }
                    Err(TryRecvError::Failed(error)) => {
                        log_failure!(
                            WARN,
                            "moq.replay",
                            &error,
                            error.reason(),
                            "MoQ replay failed",
                            subscription_id = tracing::field::display(subscription.id())
                        );
                        w.end = Some(PublishDoneCode::InternalError);
                    }
                }
                if w.end.is_some() {
                    initial_frames = 0;
                    break;
                }
                initial_frames -= 1;
            }
            // These objects remain in the bounded history only. No live
            // cursor can exist until the complete prefix has been published.
            w.events.clear();
            w.retained = 0;
        }
        if initial_frames != 0 {
            tokio::task::yield_now().await;
        }
    }
    let Some(owner) = shared.upgrade() else {
        return close_subscription(subscription).await;
    };
    let (claim, claimed) = oneshot::channel();
    *owner.prepared.lock().unwrap() = Some(PreparedReceiver {
        subscription,
        claim,
    });
    drop(owner);
    changed.send_replace(true);
    let Ok(mut subscription) = wait_with_expiry(&window, claimed).await else {
        return;
    };
    let mut failures = FailureCount::default();
    let mut batch = Vec::with_capacity(DELIVERY_BATCH);
    while !controls.is_closed() {
        tokio::select! {
            command = controls.recv() => {
                if command.is_none() {
                    break;
                }
                if let Err(error) = subscription.request_keyframe()
                    && let Some(count) = failures.record()
                {
                    log_failure!(DEBUG, "moq.keyframe", &error, error.reason(),
                        "MoQ keyframe request was not delivered", count = count,
                        subscription_id = tracing::field::display(subscription.id()));
                }
            }
            result = wait_with_expiry(&window, subscription.recv_many(&mut batch, DELIVERY_BATCH)) => {
                let ended = {
                    let mut w = window.lock().unwrap();
                    match result {
                        Ok(0) => w.end = Some(PublishDoneCode::TrackEnded),
                        Ok(_) => {
                            for frame in batch.drain(..) {
                                w.push(frame);
                            }
                        }
                        Err(error) => {
                            log_failure!(WARN, "moq.receive", &error, error.reason(),
                                "MoQ subscription failed", subscription_id = tracing::field::display(subscription.id()));
                            w.end = Some(PublishDoneCode::InternalError);
                        }
                    }
                    w.end.is_some()
                };
                changed.send_replace(true);
                if ended {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
    }
    close_subscription(subscription).await;
    // Ended generations may still serve late FETCH requests. The cache
    // must not keep the center subscription or the last session alive.
    tokio::select! {
        () = changed.closed() => {},
        () = expire_until_empty(&window) => {},
    }
}

async fn close_subscription(subscription: Subscription) {
    if let Err(error) = subscription.close().await {
        log_failure!(
            DEBUG,
            "moq.unsubscribe",
            &error,
            error.reason(),
            "MoQ subscription close was not confirmed"
        );
    }
}
