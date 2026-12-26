//! Publisher admission, bounded replay and per-track media submission.
mod drain;
mod peer;

use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

use client_utils::tap::{TapDir, TapEvent, TapMoqDelivery, TapQosEvent, TapTransportKind, WireTap};
use media_core::MediaFrame;
use moq_adapter::egress::{
    MoqEgressEngine, MoqEgressEvent, MoqStandardTrackKind, PackagedMoqObject, SubscriptionRange,
    SubscriptionSettings,
};
use moq_formats::{
    loc::LocObjectProperties,
    primitives::{FullTrackName, Location, RequestId, SubgroupId, TrackAlias},
    transport::{
        data_streams::ObjectStatus,
        params::{GroupOrder, LocationFilter, MessageParameter},
    },
};
use moq_proto::connection_driver::StreamProgress;
use smallvec::smallvec;
use tokio_util::bytes::Bytes;
use wire_codec::WireEncode;
use yams_diagnostics::{log_failure, reason};

use super::{
    MAX_PENDING_ACCEPT_BYTES, MAX_PENDING_ACCEPT_EVENTS, MoqClientEngine, MoqClientEngineEvent,
    MoqPublishMode, MoqSessionMode,
};
use crate::errors::{MoqClientResult, PublishFailure};
use drain::Drain;
pub(crate) use drain::PublishDrain;

const PENDING_ACCEPT_SOFT_EVENTS: usize = 256;
const PENDING_ACCEPT_SOFT_BYTES: usize = 4 * 1024 * 1024;

fn egress_event_bytes(ev: &MoqEgressEvent) -> usize {
    match ev {
        MoqEgressEvent::GroupEnded { .. } => 32,
        MoqEgressEvent::Object(obj) => obj.retained_bytes(),
    }
}

#[derive(Debug)]
enum PublishTrackState {
    PendingAccept {
        request_id: RequestId,
        alias: TrackAlias,
        sent_at: Instant,
        queued_bytes: usize,
        queue: VecDeque<MoqEgressEvent>,
    },
    Accepted {
        subscription: PeerTrackSubscription,
    },
    // A rejected REQUEST_UPDATE ends the subscription (§9.5.1). Keep
    // the terminal state so another input frame cannot re-open PUBLISH.
    Ended,
}

#[derive(Debug, Clone, Copy)]
struct PeerTrackSubscription {
    request_id: RequestId,
    range: SubscriptionRange,
    track_kind: MoqStandardTrackKind,
    track_alias: TrackAlias,
    settings: SubscriptionSettings,
    // Never replay events already present at acceptance or while paused.
    live_after: Option<Location>,
}

impl PeerTrackSubscription {
    fn includes(&self, object: &PackagedMoqObject) -> bool {
        object.track == self.track_kind && self.permits(object.location())
    }

    fn permits(&self, location: Location) -> bool {
        !self.settings.paused
            && self.live_after.is_none_or(|last| location > last)
            && self.range.permits(location, location)
    }
}

// Only subgroup/datagram records carry a wire alias. A fill contributes to
// the subscription's handoff using its own FETCH_HEADER request ID.
#[derive(Clone, Copy)]
enum Transmission {
    Subgroup {
        alias: TrackAlias,
    },
    Datagram {
        alias: TrackAlias,
    },
    Fill {
        owner: TrackAlias,
        subscription: RequestId,
        subgroup: Option<SubgroupId>,
    },
    Fetch {
        subgroup: Option<SubgroupId>,
    },
}

impl Transmission {
    fn delivery(self) -> TapMoqDelivery {
        match self {
            Self::Subgroup { alias } => TapMoqDelivery::Subgroup {
                track_alias: alias.0,
                // send_subgroup_object opens streams with SubgroupIdMode::Zero.
                subgroup_id: 0,
            },
            Self::Datagram { alias } => TapMoqDelivery::Datagram {
                track_alias: alias.0,
            },
            Self::Fill {
                subscription,
                subgroup,
                ..
            } => TapMoqDelivery::Fill {
                subscription_id: subscription.0,
                subgroup_id: subgroup.map(|id| id.0),
            },
            Self::Fetch { subgroup } => TapMoqDelivery::Fetch {
                subgroup_id: subgroup.map(|id| id.0),
            },
        }
    }
}

enum Namespace {
    Idle,
    Pending(Instant),
    Accepted,
}

pub(super) struct Publisher {
    packager: MoqEgressEngine,
    queued: VecDeque<MoqEgressEvent>,
    queued_bytes: usize,
    produced: HashSet<MoqStandardTrackKind>,
    tracks: HashMap<MoqStandardTrackKind, PublishTrackState>,
    namespace: Namespace,
    // The transport owns each stream after submission, independently of the
    // SUBSCRIBE lifetime. A late STOP still belongs to the submitted alias.
    submitted: HashMap<TrackAlias, (MoqStandardTrackKind, Location)>,
    published_video: BTreeSet<Location>,
    published_audio: BTreeSet<Location>,
    frames_published: u64,
    subscribers: Vec<PeerTrackSubscription>,
    drain: Option<Drain>,
    failure: Option<PublishFailure>,
}

impl Publisher {
    pub(super) fn new() -> Self {
        Self {
            packager: MoqEgressEngine::new(4),
            queued: VecDeque::new(),
            queued_bytes: 0,
            produced: HashSet::new(),
            tracks: HashMap::new(),
            namespace: Namespace::Idle,
            submitted: HashMap::new(),
            published_video: BTreeSet::new(),
            published_audio: BTreeSet::new(),
            frames_published: 0,
            subscribers: Vec::new(),
            drain: None,
            failure: None,
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.handoff_deadline()
            .into_iter()
            .chain(self.packager.media_deadline())
            .min()
    }

    pub(super) fn expire_media(&mut self, now: Instant) {
        self.packager.expire_media(now);
    }

    pub(super) fn record_published_media(
        &mut self,
        track: MoqStandardTrackKind,
        location: Location,
    ) {
        let set = match track {
            MoqStandardTrackKind::Video => &mut self.published_video,
            MoqStandardTrackKind::Audio => &mut self.published_audio,
            MoqStandardTrackKind::Catalog => return,
        };
        // Only cached or queued objects can be submitted again. The cache
        // can evict part of a long single GOP, so a group count alone does
        // not bound this set. Include the current object for other aliases.
        let mut floor = self
            .packager
            .cached_range(track)
            .map_or(location, |(first, _)| first.min(location));
        let first_queued = |queue: &VecDeque<MoqEgressEvent>| {
            queue.iter().find_map(|event| match event {
                MoqEgressEvent::Object(obj) if obj.track == track => Some(obj.location()),
                _ => None,
            })
        };
        if let Some(first) = first_queued(&self.queued) {
            floor = floor.min(first);
        }
        if let Some(PublishTrackState::PendingAccept { queue, .. }) = self.tracks.get(&track)
            && let Some(first) = first_queued(queue)
        {
            floor = floor.min(first);
        }
        while set.first().is_some_and(|first| *first < floor) {
            set.pop_first();
        }
        if set.insert(location) {
            self.frames_published = self.frames_published.saturating_add(1);
        }
    }

    pub(super) fn is_submitted_media_alias(&self, alias: TrackAlias) -> bool {
        self.submitted
            .get(&alias)
            .is_some_and(|&(kind, _)| kind != MoqStandardTrackKind::Catalog)
    }

    fn submitted_tail(&self, kind: MoqStandardTrackKind) -> bool {
        self.submitted.values().any(|&(track, last)| {
            track == kind && Some(last) == self.packager.largest_location(kind)
        })
    }

    pub(super) fn accept_namespace(&mut self) {
        self.namespace = Namespace::Accepted;
    }

    pub(super) fn has_failure(&self) -> bool {
        self.failure.is_some()
    }

    pub(super) fn is_namespace_accepted(&self) -> bool {
        matches!(self.namespace, Namespace::Accepted)
    }

    pub(super) fn has_pending_accept(&self) -> bool {
        self.earliest_pending_accept().is_some()
    }

    pub(super) fn has_accepted_any_track(&self) -> bool {
        self.tracks.values().any(|state| {
            matches!(
                state,
                PublishTrackState::Accepted { .. } | PublishTrackState::Ended
            )
        })
    }

    pub(super) fn is_draining_empty(&self) -> bool {
        self.drain.is_some() && self.tracks.is_empty() && self.queued.is_empty()
    }

    pub(super) fn cancel(&mut self, id: RequestId) {
        self.subscribers.retain(|sub| sub.request_id != id);
        for state in self.tracks.values_mut() {
            if matches!(state, PublishTrackState::Accepted { subscription } if subscription.request_id == id)
            {
                *state = PublishTrackState::Ended;
            }
        }
    }

    fn catalog_pending_accept(&self) -> bool {
        matches!(
            self.tracks.get(&MoqStandardTrackKind::Catalog),
            Some(PublishTrackState::PendingAccept { .. })
        )
    }

    fn queued_catalog_usage(&self) -> (usize, usize) {
        let mut events = 0usize;
        let mut bytes = 0usize;
        for ev in &self.queued {
            if matches!(
                ev,
                MoqEgressEvent::Object(obj) if obj.track == MoqStandardTrackKind::Catalog
            ) {
                events = events.saturating_add(1);
                bytes = bytes.saturating_add(egress_event_bytes(ev));
            }
        }
        (events, bytes)
    }

    fn pending_accept_catalog_usage(&self) -> (usize, usize) {
        match self.tracks.get(&MoqStandardTrackKind::Catalog) {
            Some(PublishTrackState::PendingAccept {
                queued_bytes,
                queue,
                ..
            }) => (queue.len(), *queued_bytes),
            _ => (0, 0),
        }
    }

    /// Keep at most one queued catalog snapshot. A newer snapshot takes the
    /// position of the one it supersedes, or goes behind already-queued media,
    /// so a configuration change never overtakes frames produced before it.
    /// `front` is only for a catalog whose acceptance unblocks deferred media.
    fn coalesce_queued_catalog(&mut self, ev: MoqEgressEvent, front: bool) {
        let mut superseded_at = None;
        let mut index = 0;
        while index < self.queued.len() {
            if matches!(
                &self.queued[index],
                MoqEgressEvent::Object(obj) if obj.track == MoqStandardTrackKind::Catalog
            ) {
                let old = self.queued.remove(index).expect("index within queue");
                self.queued_bytes = self.queued_bytes.saturating_sub(egress_event_bytes(&old));
                superseded_at.get_or_insert(index);
            } else {
                index += 1;
            }
        }
        let ev_bytes = egress_event_bytes(&ev);
        self.queued_bytes = self.queued_bytes.saturating_add(ev_bytes);
        match (front, superseded_at) {
            (true, _) => self.queued.push_front(ev),
            (false, Some(position)) => self.queued.insert(position, ev),
            (false, None) => self.queued.push_back(ev),
        }
    }

    fn queued_counts(&self) -> (usize, usize) {
        let mut events = self.queued.len();
        let mut bytes = self.queued_bytes;
        for state in self.tracks.values() {
            if let PublishTrackState::PendingAccept {
                queued_bytes,
                queue,
                ..
            } = state
            {
                events = events.saturating_add(queue.len());
                bytes = bytes.saturating_add(*queued_bytes);
            }
        }
        (events, bytes)
    }

    fn earliest_pending_accept(&self) -> Option<Instant> {
        let ns = match self.namespace {
            Namespace::Pending(sent_at) => Some(sent_at),
            Namespace::Idle | Namespace::Accepted => None,
        };
        self.tracks
            .values()
            .filter_map(|state| match state {
                PublishTrackState::PendingAccept { sent_at, .. } => Some(*sent_at),
                PublishTrackState::Accepted { .. } | PublishTrackState::Ended => None,
            })
            .chain(ns)
            .min()
    }
}

impl<T: WireTap> MoqClientEngine<T> {
    pub(super) fn fail_publish(&mut self, error: PublishFailure) {
        if self.publisher.failure.is_none() {
            self.publisher.failure = Some(error.clone());
            self.pending_events
                .push(MoqClientEngineEvent::PublishFailed(error));
        }
    }

    pub(super) fn start_push(
        &mut self,
        now: Instant,
        publish_mode: MoqPublishMode,
    ) -> Result<(), PublishFailure> {
        if self.publisher.drain.is_some()
            && let Some(moqt) = self.driver.moqt_mut()
        {
            moqt.set_evict_stale_video_groups(false);
        }
        if publish_mode == MoqPublishMode::PublishNamespace {
            let auth = self.auth_params();
            let ns = self.namespace.clone();
            self.driver
                .moqt_mut()
                .ok_or(PublishFailure::RequestUnavailable)?
                .send_publish_namespace(ns, auth)
                .map_err(PublishFailure::request)?;
            self.publisher.namespace = Namespace::Pending(now);
        }
        self.publisher.queued_bytes = 0;
        for ev in std::mem::take(&mut self.publisher.queued) {
            self.dispatch_egress_event(now, ev)?;
        }
        if publish_mode == MoqPublishMode::PublishTracks {
            // A configuration may have arrived before SETUP without a sample.
            for kind in [MoqStandardTrackKind::Video, MoqStandardTrackKind::Audio] {
                if self.publisher.produced.contains(&kind) {
                    self.ensure_publication(now, kind)?;
                }
            }
            self.pending_events.push(MoqClientEngineEvent::PublishReady);
        }
        Ok(())
    }

    pub(super) fn accept_publish_track(
        &mut self,
        id: RequestId,
        track: FullTrackName,
        alias: TrackAlias,
    ) {
        let Some(kind) = track
            .name_str()
            .and_then(MoqStandardTrackKind::from_track_name)
            .filter(|_| track.namespace == self.namespace)
        else {
            return;
        };
        let Some(state) = self.publisher.tracks.get_mut(&kind) else {
            return;
        };
        if !matches!(state, PublishTrackState::PendingAccept { request_id, alias: pending, .. }
            if *request_id == id && *pending == alias)
        {
            return;
        }
        let subscription = PeerTrackSubscription {
            request_id: id,
            track_kind: kind,
            track_alias: alias,
            live_after: None,
            range: SubscriptionRange::new(LocationFilter::None, None),
            settings: SubscriptionSettings {
                filter: LocationFilter::None,
                order: GroupOrder::Ascending,
                paused: false,
            },
        };
        let PublishTrackState::PendingAccept {
            queue,
            queued_bytes,
            ..
        } = std::mem::replace(state, PublishTrackState::Accepted { subscription })
        else {
            return;
        };
        if kind == MoqStandardTrackKind::Catalog {
            for ev in queue {
                self.publisher.coalesce_queued_catalog(ev, true);
            }
        } else {
            self.publisher.queued_bytes += queued_bytes;
            self.publisher.queued.extend(queue);
        }
    }

    /// Give the transport a turn to open and FIN each queued GOP before
    /// starting the next. Otherwise a delayed REQUEST_OK can evict complete
    /// groups even when QUIC has room for all of them.
    pub(super) fn replay_accepted(&mut self, now: Instant) -> bool {
        if !self.setup_completed
            || self.publisher.queued.is_empty()
            || self.publisher.failure.is_some()
            || !self.driver.can_accept_application_send()
            || (matches!(
                self.mode,
                MoqSessionMode::Push {
                    publish_mode: MoqPublishMode::PublishTracks,
                    ..
                }
            ) && self.publisher.catalog_pending_accept())
        {
            return false;
        }
        let mut progressed = false;
        for _ in 0..32 {
            if let Some(MoqEgressEvent::Object(obj)) = self.publisher.queued.front()
                && obj.track == MoqStandardTrackKind::Video
                && obj.object_id.0 == 0
                && self.driver.is_video_group_window_full()
            {
                break;
            }
            let Some(event) = self.publisher.queued.pop_front() else {
                break;
            };
            self.publisher.queued_bytes -= egress_event_bytes(&event);
            progressed = true;
            let ended = matches!(event, MoqEgressEvent::GroupEnded { .. });
            if let Err(error) = self.dispatch_egress_event(now, event) {
                self.fail_publish(error);
                break;
            }
            if ended {
                break;
            }
        }
        progressed
    }

    /// Returns `true` when both the unaccepted track queue and the QUIC outbound queue
    /// are below their soft backpressure watermarks.
    pub fn can_accept_push_frame(&self) -> bool {
        let (events, bytes) = self.publisher.queued_counts();
        self.publisher.failure.is_none()
            && self.publisher.drain.is_none()
            && events < PENDING_ACCEPT_SOFT_EVENTS
            && (!self.setup_completed || self.publisher.queued.is_empty())
            && bytes < PENDING_ACCEPT_SOFT_BYTES
            && self.driver.can_accept_application_send()
            && !self.driver.is_video_group_window_full()
    }

    pub(crate) fn publish_negotiation_deadline(
        &self,
        timeout: Duration,
    ) -> MoqClientResult<Option<Instant>> {
        self.publisher
            .earliest_pending_accept()
            .map(|sent_at| {
                sent_at
                    .checked_add(timeout)
                    .ok_or(moq_proto::errors::MoqProtoError::TimeoutOverflow("setup").into())
            })
            .transpose()
    }

    pub(crate) fn stream_progress(&self) -> StreamProgress {
        self.driver.stream_progress()
    }

    /// Unique `Video` and `Audio` media objects actually submitted to outbound MOQT streams or
    /// datagrams (excludes `Catalog` updates and frames still buffered awaiting `REQUEST_OK` or a
    /// peer `SUBSCRIBE`).
    pub fn frames_published(&self) -> u64 {
        self.publisher.frames_published
    }

    /// Push a [`MediaFrame`] for outbound packaging and transmission (in `MoqSessionMode::Push`).
    pub fn push_frame(&mut self, now: Instant, frame: &MediaFrame) -> MoqClientResult<()> {
        if let Some(error) = self.publisher.failure.clone() {
            return Err(error.into());
        }
        if self.publisher.drain.is_some() {
            return Err(PublishFailure::InputClosed.into());
        }
        let mut events = self.publisher.packager.push_frame(now, frame)?;
        let publish_tracks = matches!(
            self.mode,
            MoqSessionMode::Push {
                publish_mode: MoqPublishMode::PublishTracks,
                ..
            }
        );
        let configured = match frame {
            MediaFrame::VideoConfig { .. } if publish_tracks => Some(MoqStandardTrackKind::Video),
            MediaFrame::AudioConfig { .. } if publish_tracks => Some(MoqStandardTrackKind::Audio),
            _ => None,
        };
        events.retain(|ev| {
            !matches!(
                ev,
                MoqEgressEvent::GroupEnded {
                    track: MoqStandardTrackKind::Catalog,
                    ..
                }
            )
        });
        if !self.setup_completed {
            let add_bytes: usize = events.iter().map(egress_event_bytes).sum();
            let (cur_events, cur_bytes) = self.publisher.queued_counts();
            let has_catalog = events.iter().any(|ev| {
                matches!(
                    ev,
                    MoqEgressEvent::Object(obj) if obj.track == MoqStandardTrackKind::Catalog
                )
            });
            let (replaced_events, replaced_bytes) = if has_catalog {
                self.publisher.queued_catalog_usage()
            } else {
                (0, 0)
            };
            if cur_events
                .saturating_sub(replaced_events)
                .saturating_add(events.len())
                > MAX_PENDING_ACCEPT_EVENTS
                || cur_bytes
                    .saturating_sub(replaced_bytes)
                    .saturating_add(add_bytes)
                    > MAX_PENDING_ACCEPT_BYTES
            {
                return Err(PublishFailure::QueueFull.into());
            }
            self.publisher.produced.extend(configured);
            for ev in &events {
                if let MoqEgressEvent::Object(obj) = ev {
                    self.publisher.produced.insert(obj.track);
                }
            }
            for ev in events {
                if matches!(
                    &ev,
                    MoqEgressEvent::Object(obj) if obj.track == MoqStandardTrackKind::Catalog
                ) {
                    self.publisher.coalesce_queued_catalog(ev, false);
                } else {
                    self.publisher.queued_bytes = self
                        .publisher
                        .queued_bytes
                        .saturating_add(egress_event_bytes(&ev));
                    self.publisher.queued.push_back(ev);
                }
            }
            return Ok(());
        }

        let has_shared_queue = !self.publisher.queued.is_empty();
        // Mirrors the dispatch loop: a catalog that is about to send its first
        // PUBLISH also defers accepted media that follows it in this batch.
        let mut catalog_pending = publish_tracks && self.publisher.catalog_pending_accept();
        let mut add_events = 0usize;
        let mut add_bytes = 0usize;
        let mut replaced_events = 0usize;
        let mut replaced_bytes = 0usize;
        let mut counted_pending_catalog = false;
        let mut counted_queued_catalog = false;
        for ev in &events {
            let tk = match ev {
                MoqEgressEvent::GroupEnded { track, .. } => *track,
                MoqEgressEvent::Object(obj) => obj.track,
            };
            let is_catalog = tk == MoqStandardTrackKind::Catalog;
            let will_queue = if publish_tracks {
                match self.publisher.tracks.get(&tk) {
                    Some(PublishTrackState::Accepted { .. }) => {
                        has_shared_queue || (!is_catalog && catalog_pending)
                    }
                    Some(PublishTrackState::PendingAccept { .. }) | None => true,
                    Some(PublishTrackState::Ended) => false,
                }
            } else {
                has_shared_queue
            };
            if publish_tracks && is_catalog && !self.publisher.tracks.contains_key(&tk) {
                catalog_pending = true;
            }
            if will_queue {
                if is_catalog {
                    if publish_tracks {
                        match self.publisher.tracks.get(&tk) {
                            Some(PublishTrackState::PendingAccept { .. })
                                if !counted_pending_catalog =>
                            {
                                let (ev_cnt, bytes) = self.publisher.pending_accept_catalog_usage();
                                replaced_events = replaced_events.saturating_add(ev_cnt);
                                replaced_bytes = replaced_bytes.saturating_add(bytes);
                                counted_pending_catalog = true;
                            }
                            Some(PublishTrackState::Accepted { .. })
                                if has_shared_queue && !counted_queued_catalog =>
                            {
                                let (ev_cnt, bytes) = self.publisher.queued_catalog_usage();
                                replaced_events = replaced_events.saturating_add(ev_cnt);
                                replaced_bytes = replaced_bytes.saturating_add(bytes);
                                counted_queued_catalog = true;
                            }
                            _ => {}
                        }
                    } else if has_shared_queue && !counted_queued_catalog {
                        let (ev_cnt, bytes) = self.publisher.queued_catalog_usage();
                        replaced_events = replaced_events.saturating_add(ev_cnt);
                        replaced_bytes = replaced_bytes.saturating_add(bytes);
                        counted_queued_catalog = true;
                    }
                }
                add_events = add_events.saturating_add(1);
                add_bytes = add_bytes.saturating_add(egress_event_bytes(ev));
            }
        }
        if add_events > 0 {
            let (cur_events, cur_bytes) = self.publisher.queued_counts();
            if cur_events
                .saturating_sub(replaced_events)
                .saturating_add(add_events)
                > MAX_PENDING_ACCEPT_EVENTS
                || cur_bytes
                    .saturating_sub(replaced_bytes)
                    .saturating_add(add_bytes)
                    > MAX_PENDING_ACCEPT_BYTES
            {
                return Err(PublishFailure::QueueFull.into());
            }
        }

        for ev in &events {
            if let MoqEgressEvent::Object(obj) = ev {
                self.publisher.produced.insert(obj.track);
            }
        }
        for ev in events {
            let tk = match &ev {
                MoqEgressEvent::GroupEnded { track, .. } => *track,
                MoqEgressEvent::Object(obj) => obj.track,
            };
            let is_catalog = tk == MoqStandardTrackKind::Catalog;
            let defer_media =
                publish_tracks && !is_catalog && self.publisher.catalog_pending_accept();
            let queue_to_shared = if publish_tracks {
                matches!(
                    self.publisher.tracks.get(&tk),
                    Some(PublishTrackState::Accepted { .. })
                ) && (!self.publisher.queued.is_empty() || defer_media)
            } else {
                !self.publisher.queued.is_empty()
            };
            if queue_to_shared {
                if is_catalog {
                    self.publisher.coalesce_queued_catalog(ev, false);
                } else {
                    let ev_bytes = egress_event_bytes(&ev);
                    self.publisher.queued_bytes =
                        self.publisher.queued_bytes.saturating_add(ev_bytes);
                    self.publisher.queued.push_back(ev);
                }
            } else {
                let ended = matches!(ev, MoqEgressEvent::GroupEnded { .. });
                if let Err(error) = self.dispatch_egress_event(now, ev) {
                    self.publisher.failure = Some(error.clone());
                    return Err(error.into());
                }
                if ended {
                    self.drive(now);
                }
            }
        }
        if let Some(kind) = configured {
            self.publisher.produced.insert(kind);
            if let Err(error) = self.ensure_publication(now, kind) {
                self.publisher.failure = Some(error.clone());
                return Err(error.into());
            }
        }
        self.drive(now);
        if let Some(error) = self.publisher.failure.clone() {
            return Err(error.into());
        }
        Ok(())
    }

    // A catalog declaration does not authorize its media tracks. Open each
    // configured track even when the producer has not sent a sample yet.
    fn ensure_publication(
        &mut self,
        now: Instant,
        track_kind: MoqStandardTrackKind,
    ) -> Result<(), PublishFailure> {
        if self.publisher.tracks.contains_key(&track_kind) {
            return Ok(());
        }
        let full_track = FullTrackName::new(self.namespace.clone(), track_kind.track_name());
        let largest = self.publisher.packager.largest_location(track_kind);
        let mut parameters = self.auth_params();
        if let Some(largest) = largest {
            parameters.push(MessageParameter::LargestObject(largest));
        }
        let (request_id, alias) = self
            .driver
            .moqt_mut()
            .ok_or(PublishFailure::RequestUnavailable)?
            .send_publish(full_track, parameters, track_kind.track_properties(true))
            .map_err(PublishFailure::request)?;

        self.publisher.tracks.insert(
            track_kind,
            PublishTrackState::PendingAccept {
                request_id,
                alias,
                sent_at: now,
                queued_bytes: 0,
                queue: VecDeque::new(),
            },
        );
        Ok(())
    }

    fn dispatch_egress_event(
        &mut self,
        now: Instant,
        ev: MoqEgressEvent,
    ) -> Result<(), PublishFailure> {
        if matches!(
            ev,
            MoqEgressEvent::GroupEnded {
                track: MoqStandardTrackKind::Catalog,
                ..
            }
        ) {
            return Ok(());
        }
        let MoqSessionMode::Push { publish_mode, .. } = self.mode else {
            return Ok(());
        };

        match publish_mode {
            MoqPublishMode::PublishTracks => {
                let track_kind = match &ev {
                    MoqEgressEvent::GroupEnded { track, .. } => *track,
                    MoqEgressEvent::Object(obj) => obj.track,
                };
                let ev_bytes = egress_event_bytes(&ev);
                let (cur_events, cur_bytes) = self.publisher.queued_counts();

                self.ensure_publication(now, track_kind)?;
                let state = self
                    .publisher
                    .tracks
                    .get_mut(&track_kind)
                    .expect("registered publication");
                match state {
                    PublishTrackState::PendingAccept {
                        queued_bytes,
                        queue,
                        ..
                    } => {
                        if track_kind == MoqStandardTrackKind::Catalog
                            && matches!(ev, MoqEgressEvent::Object(_))
                        {
                            let next_events = cur_events.saturating_sub(queue.len());
                            let next_bytes = cur_bytes.saturating_sub(*queued_bytes);
                            if next_events.saturating_add(1) > MAX_PENDING_ACCEPT_EVENTS
                                || next_bytes.saturating_add(ev_bytes) > MAX_PENDING_ACCEPT_BYTES
                            {
                                return Err(PublishFailure::QueueFull);
                            }
                            queue.clear();
                            *queued_bytes = ev_bytes;
                            queue.push_back(ev);
                        } else {
                            if cur_events.saturating_add(1) > MAX_PENDING_ACCEPT_EVENTS
                                || cur_bytes.saturating_add(ev_bytes) > MAX_PENDING_ACCEPT_BYTES
                            {
                                return Err(PublishFailure::QueueFull);
                            }
                            *queued_bytes = queued_bytes.saturating_add(ev_bytes);
                            queue.push_back(ev);
                        }
                    }
                    PublishTrackState::Accepted { subscription } => {
                        let sub = *subscription;
                        self.transmit_egress_event(now, sub, &ev);
                    }
                    PublishTrackState::Ended => {}
                }
            }
            MoqPublishMode::PublishNamespace => match ev {
                MoqEgressEvent::GroupEnded { track, group_id } => {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        let name = FullTrackName::new(self.namespace.clone(), track.track_name());
                        moqt.finish_track_group(&name, group_id);
                    }
                }
                MoqEgressEvent::Object(obj) => {
                    for i in 0..self.publisher.subscribers.len() {
                        let sub = self.publisher.subscribers[i];
                        if sub.includes(&obj) {
                            self.transmit_packaged_object(now, sub, &obj);
                        }
                    }
                }
            },
        }
        Ok(())
    }

    fn transmit_egress_event(
        &mut self,
        now: Instant,
        sub: PeerTrackSubscription,
        ev: &MoqEgressEvent,
    ) {
        match ev {
            MoqEgressEvent::GroupEnded { group_id, .. } => {
                if let Some(moqt) = self.driver.moqt_mut() {
                    moqt.finish_subgroup(sub.track_alias, *group_id);
                }
            }
            MoqEgressEvent::Object(obj) if sub.includes(obj) => {
                self.transmit_packaged_object(now, sub, obj);
            }
            MoqEgressEvent::Object(_) => {}
        }
    }

    fn uses_datagrams(&self, kind: MoqStandardTrackKind) -> bool {
        kind == MoqStandardTrackKind::Audio
            && matches!(
                self.mode,
                MoqSessionMode::Push {
                    audio_over_datagram: true,
                    ..
                }
            )
    }

    fn transmit_packaged_object(
        &mut self,
        now: Instant,
        sub: PeerTrackSubscription,
        obj: &PackagedMoqObject,
    ) {
        let alias = sub.track_alias;
        let (transmission, accepted) = if self.uses_datagrams(obj.track) {
            (
                Transmission::Datagram { alias },
                self.driver
                    .moqt_mut()
                    .map(|moqt| moqt.send_datagram_object(alias, obj)),
            )
        } else {
            (
                Transmission::Subgroup { alias },
                self.driver
                    .moqt_mut()
                    .map(|moqt| moqt.send_subgroup_object(alias, obj, sub.settings.order)),
            )
        };
        match accepted {
            Some(Ok(true)) => {}
            Some(Err(error)) => {
                self.fail_publish(PublishFailure::Encoding(error.into()));
                return;
            }
            Some(Ok(false)) | None => {
                self.fail_publish(PublishFailure::ObjectUnavailable);
                return;
            }
        }
        self.record_transmission(now, sub.request_id, transmission, obj);
    }

    fn record_transmission(
        &mut self,
        now: Instant,
        request_id: RequestId,
        transmission: Transmission,
        obj: &PackagedMoqObject,
    ) {
        let location = obj.location();
        if let Transmission::Subgroup { alias: owner }
        | Transmission::Datagram { alias: owner }
        | Transmission::Fill { owner, .. } = transmission
        {
            self.publisher
                .submitted
                .entry(owner)
                .and_modify(|(_, previous)| *previous = (*previous).max(location))
                .or_insert((obj.track, location));
        }
        self.publisher.record_published_media(obj.track, location);
        if T::ENABLED {
            if obj.track == MoqStandardTrackKind::Catalog {
                self.emit_catalog_snapshot(now, TapDir::Tx, obj.catalog_for_inspection());
            }
            let loc_header = match (LocObjectProperties {
                properties: obj.properties.clone(),
            })
            .encode_to_bytes()
            {
                Ok(bytes) => bytes,
                Err(error) => {
                    if let Some(count) = self.inspection_failures.record() {
                        log_failure!(
                            WARN,
                            "moq.inspect_tx",
                            &error,
                            reason!("moq.invalid_properties"),
                            "could not inspect transmitted properties",
                            dropped = count
                        );
                    }
                    return;
                }
            };
            let unit_id = self.tap_seq.next_unit_id();
            self.tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id: unit_id,
                    direction: TapDir::Tx,
                    kind: TapTransportKind::MoqObject {
                        request_id: request_id.0,
                        delivery: transmission.delivery(),
                        group_id: obj.group_id.0,
                        object_id: obj.object_id.0,
                        status: ObjectStatus::Normal.to_wire() as u8,
                        loc_header,
                    },
                    payload: if obj.track == MoqStandardTrackKind::Catalog {
                        Bytes::new()
                    } else {
                        obj.payload.clone()
                    },
                },
            );
            let frame_seq = self.tap_seq.next_frame_seq();
            self.tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    source: None,
                    frame_seq,
                    units: smallvec![unit_id],
                    missing_fragments: 0,
                    is_keyframe: obj.is_keyframe,
                }),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use moq_formats::primitives::{GroupId, ObjectId};
    use tokio_util::bytes::Bytes;

    use super::*;

    fn object(track: MoqStandardTrackKind, group: u64, size: usize) -> MoqEgressEvent {
        MoqEgressEvent::Object(PackagedMoqObject {
            track,
            group_id: GroupId(group),
            object_id: ObjectId(0),
            publisher_priority: track.default_publisher_priority(),
            properties: Vec::new(),
            payload: Bytes::from(vec![0; size]),
            is_keyframe: true,
        })
    }

    fn layout(publisher: &Publisher) -> Vec<(MoqStandardTrackKind, u64)> {
        publisher
            .queued
            .iter()
            .map(|ev| match ev {
                MoqEgressEvent::Object(obj) => (obj.track, obj.group_id.0),
                MoqEgressEvent::GroupEnded { track, group_id } => (*track, group_id.0),
            })
            .collect()
    }

    fn exact_bytes(publisher: &Publisher) -> usize {
        publisher.queued.iter().map(egress_event_bytes).sum()
    }

    #[test]
    fn submitted_locations_follow_the_replayable_object_window_inside_a_group() {
        use MoqStandardTrackKind::Video;

        let mut publisher = Publisher::new();
        publisher.queued.push_back(object(Video, 0, 1));
        let at = |object| Location {
            group: GroupId(0),
            object: ObjectId(object),
        };
        publisher.record_published_media(Video, at(0));
        publisher.record_published_media(Video, at(1));
        publisher.record_published_media(Video, at(0));
        assert_eq!(publisher.frames_published, 2);
        publisher.queued.clear();
        // Supplying a second alias for the current object still counts once.
        for object in 2..2048 {
            publisher.record_published_media(Video, at(object));
            publisher.record_published_media(Video, at(object));
        }
        assert_eq!(publisher.frames_published, 2048);
        assert_eq!(publisher.published_video, BTreeSet::from([at(2047)]));
    }

    #[test]
    fn catalog_update_never_overtakes_media_queued_before_it() {
        use MoqStandardTrackKind::{Catalog, Video};

        let mut publisher = Publisher::new();
        for (group, size) in [(0, 100), (1, 200)] {
            let ev = object(Video, group, size);
            publisher.queued_bytes += egress_event_bytes(&ev);
            publisher.queued.push_back(ev);
        }
        // No catalog queued: a new snapshot goes behind the older media.
        publisher.coalesce_queued_catalog(object(Catalog, 1, 10), false);
        assert_eq!(layout(&publisher), [(Video, 0), (Video, 1), (Catalog, 1)]);

        let later = object(Video, 2, 300);
        publisher.queued_bytes += egress_event_bytes(&later);
        publisher.queued.push_back(later);
        // A newer snapshot replaces the superseded one in place.
        publisher.coalesce_queued_catalog(object(Catalog, 2, 20), false);
        assert_eq!(
            layout(&publisher),
            [(Video, 0), (Video, 1), (Catalog, 2), (Video, 2)]
        );
        assert_eq!(publisher.queued_bytes, exact_bytes(&publisher));

        // Accepting the catalog track releases media that waited behind it.
        publisher.coalesce_queued_catalog(object(Catalog, 3, 30), true);
        assert_eq!(
            layout(&publisher),
            [(Catalog, 3), (Video, 0), (Video, 1), (Video, 2)]
        );
        assert_eq!(publisher.queued_bytes, exact_bytes(&publisher));
    }
}
