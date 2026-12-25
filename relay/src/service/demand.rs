//! A configured Pull owns its worker for the lifetime of the service.
//! Viewers only own interest in that worker, never a socket or a stop token.
use std::{collections::HashMap, sync::Arc, time::Duration};

use stream_center::{
    errors::StreamCenterError,
    events::{PublicationId, PublicationKey},
    stream_center::StreamCenterHandle,
};
use stream_types::{StreamIdentifier, TrackSelection};
use tokio::{
    sync::{Mutex, Semaphore, SemaphorePermit, watch},
    time::{Instant, error::Elapsed, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, Reason, reason};

use super::{Job, JobPhase, JobStatus, WorkerExit};

const OPEN: Duration = Duration::from_secs(5);
const WAITERS: usize = 256;
// One ready notification can wake all waiters. Leave room in the source's
// normal command queue for controls, discovery and other local consumers.
const REGISTRATIONS: usize = 16;
// RTP may deliver the first audio and video packets separately. Give Auto
// one bounded discovery window per publication before fixing an SDP.
const DISCOVERY: Duration = Duration::from_millis(150);

#[derive(Debug, thiserror::Error)]
pub enum DemandError {
    #[error("local publication lookup failed")]
    Center(#[from] StreamCenterError),
    #[error("too many requests waiting for an upstream")]
    Busy,
    #[error("relay owner is closed")]
    Closed,
    #[error("upstream did not become ready in time")]
    Timeout(#[source] Elapsed),
    #[error("configured upstream failed")]
    Failed { code: &'static str },
}

impl Diagnostic for DemandError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Center(error) => return error.diagnostic(),
            Self::Busy => reason!("relay.demand_busy"),
            Self::Closed => reason!("relay.closed"),
            Self::Timeout(_) => {
                reason!("relay.demand_timeout", timeout_ms = OPEN.as_millis() as u64)
            }
            Self::Failed { code } => reason!("relay.demand_failed", cause = *code),
        })
    }
}

/// Only pass this capability to authorized playback paths. It exposes neither
/// the configured route nor a way to supply a new endpoint.
#[derive(Clone)]
pub struct DemandCoordinator {
    center: StreamCenterHandle,
    routes: Arc<HashMap<StreamIdentifier, Route>>,
}

struct Route {
    demand: Arc<Demand>,
    status: watch::Receiver<JobStatus>,
}

impl DemandCoordinator {
    pub(super) fn new<'a>(center: StreamCenterHandle, jobs: impl Iterator<Item = &'a Job>) -> Self {
        let routes = jobs
            .filter_map(|job| {
                let demand = job.demand.clone()?;
                Some((
                    job.transfer.local().clone(),
                    Route {
                        demand,
                        status: job.status.subscribe(),
                    },
                ))
            })
            .collect();
        Self {
            center,
            routes: Arc::new(routes),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    /// Pace one center command for a mapped stream. Does not start a worker
    /// or count as a viewer. The caller's original deadline covers queueing.
    pub fn registration<'a>(
        &'a self,
        stream: &StreamIdentifier,
    ) -> Option<impl Future<Output = Result<SemaphorePermit<'a>, StreamCenterError>> + Send + use<'a>>
    {
        let demand = &self.routes.get(stream)?.demand;
        Some(async move {
            let _pending = demand
                .waiters
                .try_acquire()
                .map_err(|_| StreamCenterError::Busy)?;
            demand.registration().await
        })
    }

    pub fn is_mapped(&self, stream: &StreamIdentifier) -> bool {
        self.routes.contains_key(stream)
    }

    /// Join an already bound live publication without initiating a lookup
    /// or a dial. Exact assets and historical reads must not even call this.
    pub fn retain(&self, key: &PublicationKey) -> Result<Option<DemandLease>, StreamCenterError> {
        let Some(route) = self.routes.get(&key.stream_id) else {
            return Ok(None);
        };
        route
            .status
            .has_changed()
            .map_err(|_| StreamCenterError::Closed)?;
        let mut result = Ok(None);
        route.demand.usage.send_if_modified(|usage| {
            let view = route.status.borrow();
            // The center can expose a new publication just before the worker
            // receives its publish reply. Do not classify it as an unrelated
            // publisher and leave a live consumer without an interest.
            if view.claiming && view.publication.is_none() {
                result = Err(StreamCenterError::Busy);
                return false;
            }
            if view.publication != Some(key.id) {
                // A local publisher can already own a mapped name. The center
                // still enforces the requested generation at registration.
                if matches!(view.phase, JobPhase::Delivering | JobPhase::Releasing) {
                    result = Err(StreamCenterError::PublicationChanged);
                }
                return false;
            }
            if usage.retiring || !matches!(view.phase, JobPhase::Connecting | JobPhase::Delivering)
            {
                result = Err(StreamCenterError::PublicationChanged);
                return false;
            }
            usage.retain(key.id);
            result = Ok(Some(DemandLease {
                key: key.clone(),
                _interest: Some(Interest {
                    owner: route.demand.clone(),
                    generation: Some(key.id),
                }),
            }));
            true
        });
        result
    }

    /// None means ordinary local playback. A mapped stream always returns
    /// a generation to pin, even when a local publisher was already present.
    pub async fn acquire(
        &self,
        stream: &StreamIdentifier,
        tracks: TrackSelection,
    ) -> Result<Option<DemandLease>, DemandError> {
        let Some(route) = self.routes.get(stream) else {
            return Ok(None);
        };
        let _permit = route
            .demand
            .waiters
            .try_acquire()
            .map_err(|_| DemandError::Busy)?;
        timeout(OPEN, route.acquire(&self.center, stream, tracks))
            .await
            .map_err(DemandError::Timeout)?
            .map(Some)
    }
}

impl Route {
    // An independent publisher never contributes to demand. A center reply
    // racing our own Publish must not expose that generation without a lease.
    async fn local(
        &self,
        center: &StreamCenterHandle,
        stream: &StreamIdentifier,
    ) -> Result<Option<DemandLease>, DemandError> {
        // acquire already holds the caller's waiter permit. Only charge the
        // center command here, including probes during backoff and failure.
        let _slot = self.demand.registration().await?;
        match center.describe(stream).await {
            Ok(local) => Ok(Some(DemandLease {
                key: local.key(),
                _interest: None,
            })),
            Err(StreamCenterError::StreamNotFound(_)) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn wait_for_local(
        &self,
        center: &StreamCenterHandle,
        stream: &StreamIdentifier,
    ) -> Result<DemandLease, DemandError> {
        // One listener per route. Every caller also waits on the worker, so
        // confirmation of our claim immediately cancels this lookup.
        let _listener = self.demand.listener.lock().await;
        loop {
            let arrival = center.publication_arrival(stream)?;
            if let Some(local) = self.local(center, stream).await? {
                return Ok(local);
            }
            arrival.await?;
        }
    }

    async fn acquire(
        &self,
        center: &StreamCenterHandle,
        stream: &StreamIdentifier,
        tracks: TrackSelection,
    ) -> Result<DemandLease, DemandError> {
        let mut status = self.status.clone();
        let mut interest = {
            let _probe = self.demand.probe.lock().await;
            status.has_changed().map_err(|_| DemandError::Closed)?;
            let vacant = self.demand.usage.borrow().count() == 0
                && matches!(status.borrow().phase, JobPhase::Pending | JobPhase::Dormant);
            if vacant && let Some(local) = self.local(center, stream).await? {
                return Ok(local);
            }
            self.demand.enter()
        };
        loop {
            let view = status.borrow_and_update().clone();
            let retiring = self.demand.usage.borrow().retiring;
            match view.phase {
                JobPhase::Failed => {
                    // A terminal upstream decision is not a ban on an
                    // independent publisher taking the same local name.
                    if !view.claiming
                        && let Some(local) = self.local(center, stream).await?
                        && view.publication != Some(local.key.id)
                    {
                        return Ok(local);
                    }
                    return Err(DemandError::Failed {
                        code: view.last_error.unwrap_or("relay.failed"),
                    });
                }
                JobPhase::Stopped if !retiring => return Err(DemandError::Closed),
                JobPhase::Delivering
                    if !retiring
                        && ((tracks.audio() && view.audio_sample)
                            || (tracks.video() && view.video_key)) =>
                {
                    if tracks == TrackSelection::Auto
                        && !(view.audio_sample && view.video_key)
                        && let Some(at) = view.playable_since.map(|start| start + DISCOVERY)
                        && Instant::now() < at
                    {
                        tokio::select! {
                            _ = sleep_until(at) => {}
                            changed = status.changed() => changed.map_err(|_| DemandError::Closed)?,
                        }
                        continue;
                    }
                    if let Some(id) = view.publication
                        && interest.bind(&status, id)
                    {
                        return Ok(DemandLease {
                            key: PublicationKey {
                                stream_id: stream.clone(),
                                id,
                            },
                            _interest: Some(interest),
                        });
                    }
                }
                JobPhase::Connecting | JobPhase::Backoff
                    if !retiring
                        && !view.claiming
                        && (view.phase == JobPhase::Backoff || view.publication.is_none()) =>
                {
                    tokio::select! {
                        biased;
                        change = status.changed() => change.map_err(|_|DemandError::Closed)?,
                        local = self.wait_for_local(center, stream) => {
                            if !status.has_changed().map_err(|_|DemandError::Closed)? {
                                return local;
                            }
                        }
                    }
                    continue;
                }
                _ => {}
            }
            status.changed().await.map_err(|_| DemandError::Closed)?;
        }
    }
}

#[must_use = "keep the lease until the consumer has released this generation"]
pub struct DemandLease {
    key: PublicationKey,
    _interest: Option<Interest>,
}

impl DemandLease {
    pub fn key(&self) -> &PublicationKey {
        &self.key
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Usage {
    waiting: usize,
    bound: Option<(PublicationId, usize)>,
    idle_at: Option<Instant>,
    retiring: bool,
}

impl Usage {
    pub(super) fn count(&self) -> usize {
        self.waiting + self.bound.map_or(0, |(_, count)| count)
    }

    fn retain(&mut self, id: PublicationId) {
        let (current, count) = self.bound.get_or_insert((id, 0));
        debug_assert_eq!(*current, id);
        *count += 1;
        self.idle_at = None;
    }
}

pub(super) struct Demand {
    idle: Duration,
    usage: watch::Sender<Usage>,
    probe: Mutex<()>,
    listener: Mutex<()>,
    waiters: Semaphore,
    registrations: Semaphore,
}

struct Interest {
    owner: Arc<Demand>,
    generation: Option<PublicationId>,
}

impl Interest {
    fn bind(&mut self, status: &watch::Receiver<JobStatus>, id: PublicationId) -> bool {
        self.owner.usage.send_if_modified(|usage| {
            let view = status.borrow();
            if usage.retiring || view.phase != JobPhase::Delivering || view.publication != Some(id)
            {
                return false;
            }
            usage.waiting -= 1;
            usage.retain(id);
            self.generation = Some(id);
            true
        })
    }
}

impl Drop for Interest {
    fn drop(&mut self) {
        self.owner.usage.send_if_modified(|usage| {
            if let Some(id) = self.generation {
                let Some((current, count)) = &mut usage.bound else {
                    return false;
                };
                if *current != id {
                    return false;
                }
                *count -= 1;
            } else {
                usage.waiting -= 1;
            }
            if usage.count() == 0 {
                usage.idle_at = Some(Instant::now() + self.owner.idle);
            }
            true
        });
    }
}

impl Demand {
    pub(super) fn new(idle: Duration) -> Self {
        Self {
            idle,
            usage: watch::Sender::new(Usage::default()),
            probe: Mutex::new(()),
            listener: Mutex::new(()),
            waiters: Semaphore::new(WAITERS),
            registrations: Semaphore::new(REGISTRATIONS),
        }
    }

    async fn registration(&self) -> Result<SemaphorePermit<'_>, StreamCenterError> {
        self.registrations
            .acquire()
            .await
            .map_err(|_| StreamCenterError::Closed)
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<Usage> {
        self.usage.subscribe()
    }

    fn enter(self: &Arc<Self>) -> Interest {
        self.usage.send_modify(|usage| {
            usage.waiting += 1;
            usage.idle_at = None;
        });
        Interest {
            owner: self.clone(),
            generation: None,
        }
    }

    pub(super) fn has_waiters(&self) -> bool {
        self.usage.borrow().waiting != 0
    }

    // Once the attempt has released its claim, only unbound waiters may
    // cause a retry. A late Drop for this generation must be a no-op.
    pub(super) fn end_generation(&self) {
        self.usage
            .send_if_modified(|usage| usage.bound.take().is_some());
    }

    async fn expire(&self, changes: &mut watch::Receiver<Usage>) {
        loop {
            let deadline = changes.borrow_and_update().idle_at;
            if let Some(at) = deadline {
                tokio::select! {
                    _ = sleep_until(at) => {
                        if self.usage.send_if_modified(|usage| {
                            if usage.count() != 0 || usage.idle_at != Some(at) { return false; }
                            usage.retiring = true;
                            true
                        }) { return; }
                    }
                    _ = changes.changed() => {}
                }
            } else {
                changes.changed().await.expect("owner holds the sender");
            }
        }
    }

    pub(super) async fn run(
        &self,
        job: &Job,
        center: &StreamCenterHandle,
        stop: &CancellationToken,
    ) -> WorkerExit {
        let mut changes = self.subscribe();
        loop {
            job.status.send_modify(|view| {
                *view = JobStatus {
                    phase: JobPhase::Dormant,
                    attempts: view.attempts,
                    retries: view.retries,
                    ..JobStatus::default()
                };
            });
            self.usage.send_modify(|usage| usage.retiring = false);
            tokio::select! {
                biased;
                _ = stop.cancelled() => {
                    return WorkerExit::Stopped;
                }
                _ = changes.wait_for(|usage| usage.waiting > 0) => {}
            }
            let active_stop = stop.child_token();
            let active = job.run_active(center, &active_stop);
            tokio::pin!(active);
            let result = tokio::select! {
                biased;
                result = &mut active => result,
                _ = self.expire(&mut changes) => {
                    active_stop.cancel();
                    // Never overlap two claims on this local name. A terminal
                    // failure, including unconfirmed release, stays terminal.
                    active.await
                }
            };
            if stop.is_cancelled() || !matches!(result, WorkerExit::Stopped) {
                return result;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::poll;
    use stream_center::{events::PublicationId, stream_center::StreamCenter};

    use super::*;

    fn setup() -> (
        DemandCoordinator,
        watch::Sender<JobStatus>,
        Arc<Demand>,
        StreamIdentifier,
    ) {
        let stream = StreamIdentifier::new("live".into(), "cam".into()).unwrap();
        let (tx, status) = watch::channel(JobStatus {
            phase: JobPhase::Connecting,
            claiming: true,
            ..Default::default()
        });
        let demand = Arc::new(Demand::new(Duration::from_millis(100)));
        let route = Route {
            demand: demand.clone(),
            status,
        };
        let coordinator = DemandCoordinator {
            center: StreamCenter::new().handle(),
            routes: Arc::new(HashMap::from([(stream.clone(), route)])),
        };
        (coordinator, tx, demand, stream)
    }

    #[tokio::test(start_paused = true)]
    async fn local_probe_shares_registration_slots_but_charges_a_waiter_only_once() {
        use stream_center::{events::PublishRequest, stream_source::PublishProtocol};
        let (mut coordinator, status, demand, stream) = setup();
        let mut center = StreamCenter::new();
        coordinator.center = center.handle();
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let worker = tokio::spawn(async move { center.run_until(stopped.cancelled()).await });
        let local = coordinator
            .center
            .publish(PublishRequest::new(PublishProtocol::RTMP, stream.clone()))
            .await
            .unwrap();
        status.send_modify(|s| {
            s.phase = JobPhase::Dormant;
            s.claiming = false;
        });
        let mut slots = Vec::new();
        for _ in 0..REGISTRATIONS {
            slots.push(coordinator.registration(&stream).unwrap().await.unwrap());
        }
        let others = demand
            .waiters
            .try_acquire_many((WAITERS - 1) as u32)
            .unwrap();
        let probe = || coordinator.acquire(&stream, TrackSelection::Auto);
        assert!(timeout(Duration::from_millis(50), probe()).await.is_err());
        assert_eq!(demand.waiters.available_permits(), 1);
        let mut pending = Box::pin(probe());
        assert!(poll!(&mut pending).is_pending());
        assert_eq!(demand.waiters.available_permits(), 0);
        assert_eq!(demand.usage.borrow().count(), 0);
        drop(slots.pop().unwrap());
        let lease = pending.await.unwrap().unwrap();
        assert_eq!(lease.key(), local.key());
        assert_eq!(demand.waiters.available_permits(), 1);
        assert_eq!(demand.registrations.available_permits(), 1);
        assert_eq!(demand.usage.borrow().count(), 0);
        drop((lease, slots, others));
        local.close().await.unwrap();
        stop.cancel();
        worker.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn registration_uses_the_waiter_budget_without_creating_live_demand() {
        let (coordinator, _status, demand, stream) = setup();
        let other = StreamIdentifier::new("live".into(), "elsewhere".into()).unwrap();
        assert!(coordinator.registration(&other).is_none());
        let mut active = Vec::new();
        for _ in 0..REGISTRATIONS {
            active.push(coordinator.registration(&stream).unwrap().await.unwrap());
        }
        let mut queued = Box::pin(coordinator.registration(&stream).unwrap());
        assert!(poll!(&mut queued).is_pending());
        assert_eq!(demand.waiters.available_permits(), WAITERS - 1);
        let rest = demand
            .waiters
            .try_acquire_many((WAITERS - 1) as u32)
            .unwrap();
        assert!(matches!(
            coordinator.registration(&stream).unwrap().await,
            Err(StreamCenterError::Busy)
        ));
        drop(queued);
        assert_eq!(demand.waiters.available_permits(), 1);
        let mut next = Box::pin(coordinator.registration(&stream).unwrap());
        assert!(poll!(&mut next).is_pending());
        drop(active.pop());
        let permit = next.await.unwrap();
        assert_eq!(demand.usage.borrow().count(), 0);
        assert!(demand.usage.borrow().idle_at.is_none());
        drop((permit, active, rest));
        assert_eq!(demand.registrations.available_permits(), REGISTRATIONS);
        assert_eq!(demand.waiters.available_permits(), WAITERS);
    }

    #[tokio::test]
    async fn retaining_a_generation_requires_a_confirmed_and_open_owner() {
        let (coordinator, status, demand, stream) = setup();
        let key = PublicationKey {
            stream_id: stream,
            id: PublicationId::default(),
        };
        assert!(matches!(
            coordinator.retain(&key),
            Err(StreamCenterError::Busy)
        ));
        status.send_modify(|s| s.claiming = false);
        assert!(coordinator.retain(&key).unwrap().is_none());
        status.send_modify(|s| s.publication = Some(key.id));
        drop(status);
        assert!(matches!(
            coordinator.retain(&key),
            Err(StreamCenterError::Closed)
        ));
        assert_eq!(demand.usage.borrow().count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn waiter_limits_and_deadlines_are_independent_of_the_worker() {
        let (coordinator, _status, demand, stream) = setup();
        let mut pending = Vec::new();
        for _ in 0..WAITERS {
            // Each simulated caller must get its own cooperative poll budget.
            tokio::task::yield_now().await;
            let mut request = Box::pin(coordinator.acquire(&stream, TrackSelection::Auto));
            assert!(poll!(&mut request).is_pending());
            pending.push(request);
        }
        assert_eq!(demand.usage.borrow().count(), WAITERS);
        assert!(matches!(
            coordinator.acquire(&stream, TrackSelection::Auto).await,
            Err(DemandError::Busy)
        ));
        let last = pending.pop().unwrap();
        drop(pending);
        assert_eq!(demand.usage.borrow().count(), 1);
        assert!(matches!(last.await, Err(DemandError::Timeout(_))));
        assert_eq!(demand.usage.borrow().count(), 0);
        assert_eq!(demand.waiters.available_permits(), WAITERS);
    }

    #[tokio::test(start_paused = true)]
    async fn automatic_discovery_is_per_generation_and_never_delays_explicit_tracks() {
        let (coordinator, status, _, stream) = setup();
        let first = Instant::now();
        status.send_modify(|s| {
            s.phase = JobPhase::Delivering;
            s.publication = Some(PublicationId::default());
            s.playable_since = Some(first);
            s.video_key = true;
        });
        let auto = coordinator.acquire(&stream, TrackSelection::Auto);
        tokio::pin!(auto);
        assert!(poll!(&mut auto).is_pending());
        let video = coordinator
            .acquire(&stream, TrackSelection::VideoOnly)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Instant::now(), first);
        tokio::time::advance(DISCOVERY / 2).await;
        assert!(poll!(&mut auto).is_pending());
        status.send_modify(|s| s.audio_sample = true);
        let both = auto.await.unwrap().unwrap();
        assert_eq!(both.key(), video.key());
        assert_eq!(Instant::now(), first + DISCOVERY / 2);
        let (coordinator, status, _, stream) = setup();
        status.send_modify(|s| {
            s.phase = JobPhase::Delivering;
            s.publication = Some(PublicationId::default());
            s.playable_since = Some(first);
            s.video_key = true;
        });
        let single = coordinator
            .acquire(&stream, TrackSelection::Auto)
            .await
            .unwrap()
            .unwrap();
        let elapsed = first.elapsed();
        assert!(elapsed >= DISCOVERY && elapsed < DISCOVERY + Duration::from_millis(5));
        let later = coordinator
            .acquire(&stream, TrackSelection::Auto)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(single.key(), later.key());
        assert_eq!(first.elapsed(), elapsed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiter_for_another_track_survives_the_end_of_a_bound_generation() {
        let (coordinator, status, demand, stream) = setup();
        status.send_modify(|s| {
            s.phase = JobPhase::Delivering;
            s.claiming = false;
            s.publication = Some(PublicationId::default());
            s.audio_sample = true;
        });
        let audio = coordinator
            .acquire(&stream, TrackSelection::AudioOnly)
            .await
            .unwrap()
            .unwrap();
        let video = coordinator.acquire(&stream, TrackSelection::VideoOnly);
        tokio::pin!(video);
        assert!(poll!(&mut video).is_pending());
        assert_eq!(demand.usage.borrow().count(), 2);
        status.send_modify(|s| s.phase = JobPhase::Releasing);
        demand.end_generation();
        drop(audio);
        assert!(demand.has_waiters());
        assert_eq!(demand.usage.borrow().count(), 1);
        assert!(demand.usage.borrow().idle_at.is_none());
        assert!(poll!(&mut video).is_pending());
        status.send_modify(|s| {
            s.phase = JobPhase::Delivering;
            s.video_key = true;
            s.audio_sample = false;
        });
        let lease = video.await.unwrap().unwrap();
        assert!(!demand.has_waiters());
        assert_eq!(demand.usage.borrow().count(), 1);
        drop(lease);
        assert_eq!(demand.usage.borrow().count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn retirement_wins_before_reentry_and_audio_cannot_satisfy_video() {
        let (coordinator, status, demand, stream) = setup();
        let mut usage = demand.subscribe();
        status.send_modify(|s| {
            s.phase = JobPhase::Delivering;
            s.publication = Some(PublicationId::default());
            s.audio_sample = true;
            s.video_key = true;
        });
        drop(
            coordinator
                .acquire(&stream, TrackSelection::AudioOnly)
                .await
                .unwrap()
                .unwrap(),
        );
        let key = PublicationKey {
            stream_id: stream.clone(),
            id: PublicationId::default(),
        };
        let extra = coordinator.retain(&key).unwrap().unwrap();
        assert_eq!(usage.borrow().count(), 1);
        assert!(usage.borrow().idle_at.is_none());
        drop(extra);
        demand.expire(&mut usage).await;
        assert!(matches!(
            coordinator.retain(&key),
            Err(StreamCenterError::PublicationChanged)
        ));
        assert_eq!(usage.borrow().count(), 0);
        let next = coordinator.acquire(&stream, TrackSelection::VideoOnly);
        tokio::pin!(next);
        assert!(poll!(&mut next).is_pending());
        status.send_modify(|s| s.phase = JobPhase::Stopped);
        assert!(poll!(&mut next).is_pending());
        status.send_modify(|s| {
            s.phase = JobPhase::Dormant;
            s.video_key = false;
        });
        demand.usage.send_modify(|u| u.retiring = false);
        status.send_modify(|s| s.phase = JobPhase::Delivering);
        assert!(poll!(&mut next).is_pending());
        let other = coordinator
            .acquire(&stream, TrackSelection::AudioOnly)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(usage.borrow().count(), 2);
        status.send_modify(|s| s.video_key = true);
        let lease = next.await.unwrap().unwrap();
        assert_eq!(lease.key(), other.key());
        drop((other, lease));
        assert_eq!(usage.borrow().count(), 0);
    }
}
