//! Publisher admission, bounded replay and per-track media submission.
mod drain;
mod peer;

use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

use client_utils::tap::{
    TapDir, TapEvent, TapQosEvent, TapSignalingEvent, TapTransportKind, WireTap,
};
use media_core::MediaFrame;
use moq_adapter::egress::{
    MoqEgressEngine, MoqEgressEvent, MoqStandardTrackKind, PackagedMoqObject, SubscriptionRange,
};
use moq_formats::{
    primitives::{FullTrackName, GroupId, Location, ObjectId, RequestId, TrackAlias},
    transport::{data_streams::ObjectStatus, params::GroupOrder},
};
use moq_proto::connection_driver::StreamProgress;
use smallvec::smallvec;

use super::{
    MAX_PENDING_ACCEPT_BYTES, MAX_PENDING_ACCEPT_EVENTS, MoqClientEngine, MoqClientEngineEvent,
    MoqPublishMode, MoqSessionMode, encode_loc_header_bytes,
};
use crate::errors::{MoqClientResult, PublishFailure};
use drain::Drain;
pub(crate) use drain::PublishDrain;

const PENDING_ACCEPT_SOFT_EVENTS: usize = 256;
const PENDING_ACCEPT_SOFT_BYTES: usize = 4 * 1024 * 1024;

fn egress_event_bytes(ev: &MoqEgressEvent) -> usize {
    match ev {
        MoqEgressEvent::GroupEnded { .. } => 32,
        MoqEgressEvent::Object(obj) => obj.payload.len().saturating_add(64),
    }
}

#[derive(Debug)]
enum PublishTrackState {
    PendingAccept {
        sent_at: Instant,
        queued_bytes: usize,
        queue: VecDeque<MoqEgressEvent>,
    },
    Accepted {
        alias: TrackAlias,
        forward: bool,
        group_order: GroupOrder,
    },
}

#[derive(Debug, Clone, Copy)]
struct PeerTrackSubscription {
    request_id: RequestId,
    range: SubscriptionRange,
    track_kind: MoqStandardTrackKind,
    track_alias: TrackAlias,
    group_order: GroupOrder,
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
    next_alias: u64,
    namespace: Namespace,
    // The transport owns each stream after submission, independently of the
    // SUBSCRIBE lifetime. TrackAlias is canonical for a track in this session.
    submitted: HashMap<MoqStandardTrackKind, (TrackAlias, Location)>,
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
            next_alias: 1,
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
        let mut floor_group = self
            .packager
            .largest_location(track)
            .map_or(location.group.0, |largest| {
                largest.group.0.saturating_sub(4)
            });
        for ev in &self.queued {
            if let MoqEgressEvent::Object(obj) = ev
                && obj.track == track
            {
                floor_group = floor_group.min(obj.group_id.0);
                break;
            }
        }
        if let Some(PublishTrackState::PendingAccept { queue, .. }) = self.tracks.get(&track) {
            for ev in queue {
                if let MoqEgressEvent::Object(obj) = ev {
                    floor_group = floor_group.min(obj.group_id.0);
                    break;
                }
            }
        }
        if floor_group > 0 {
            let split = Location {
                group: GroupId(floor_group),
                object: ObjectId(0),
            };
            *set = set.split_off(&split);
        }
        if set.insert(location) {
            self.frames_published = self.frames_published.saturating_add(1);
        }
    }

    pub(super) fn is_submitted_media_alias(&self, alias: TrackAlias) -> bool {
        self.submitted
            .iter()
            .any(|(&kind, &(sent, _))| kind != MoqStandardTrackKind::Catalog && sent == alias)
    }

    fn submitted_tail(&self, kind: MoqStandardTrackKind) -> bool {
        self.submitted
            .get(&kind)
            .is_some_and(|&(_, last)| Some(last) == self.packager.largest_location(kind))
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
        self.tracks
            .values()
            .any(|state| matches!(state, PublishTrackState::Accepted { .. }))
    }

    pub(super) fn is_draining_empty(&self) -> bool {
        self.drain.is_some() && self.tracks.is_empty() && self.queued.is_empty()
    }

    pub(super) fn cancel(&mut self, id: RequestId) {
        self.subscribers.retain(|sub| sub.request_id != id);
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
                PublishTrackState::Accepted { .. } => None,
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
            self.pending_events.push(MoqClientEngineEvent::PublishReady);
        }
        Ok(())
    }

    pub(super) fn accept_publish_track(
        &mut self,
        track: FullTrackName,
        track_alias: TrackAlias,
        forward: bool,
        group_order: GroupOrder,
    ) {
        if let Some(kind) = track
            .name_str()
            .and_then(MoqStandardTrackKind::from_track_name)
        {
            let accepted = PublishTrackState::Accepted {
                alias: track_alias,
                forward,
                group_order,
            };
            if let Some(PublishTrackState::PendingAccept {
                queue,
                queued_bytes,
                ..
            }) = self.publisher.tracks.insert(kind, accepted)
                && forward
            {
                if kind == MoqStandardTrackKind::Catalog {
                    // Media accepted earlier was deferred behind this catalog.
                    for ev in queue {
                        self.publisher.coalesce_queued_catalog(ev, true);
                    }
                } else {
                    self.publisher.queued_bytes += queued_bytes;
                    self.publisher.queued.extend(queue);
                }
            }
        }
    }

    /// Give the transport a turn to open and FIN each queued GOP before
    /// starting the next. Otherwise a delayed PUBLISH_OK can evict complete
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
    /// datagrams (excludes `Catalog` updates and frames still buffered awaiting `PUBLISH_OK` or a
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
        let mut events = self.publisher.packager.push_frame(frame)?;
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

        let publish_tracks = matches!(
            self.mode,
            MoqSessionMode::Push {
                publish_mode: MoqPublishMode::PublishTracks,
                ..
            }
        );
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
        self.drive(now);
        if let Some(error) = self.publisher.failure.clone() {
            return Err(error.into());
        }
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

                if let Some(state) = self.publisher.tracks.get_mut(&track_kind) {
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
                                    || next_bytes.saturating_add(ev_bytes)
                                        > MAX_PENDING_ACCEPT_BYTES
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
                        PublishTrackState::Accepted {
                            alias,
                            forward,
                            group_order,
                        } => {
                            if *forward {
                                let alias_val = *alias;
                                let order_val = *group_order;
                                self.transmit_egress_event_to_alias(now, alias_val, order_val, &ev);
                            }
                        }
                    }
                    return Ok(());
                }

                if cur_events.saturating_add(1) > MAX_PENDING_ACCEPT_EVENTS
                    || cur_bytes.saturating_add(ev_bytes) > MAX_PENDING_ACCEPT_BYTES
                {
                    return Err(PublishFailure::QueueFull);
                }

                let alias = TrackAlias(self.publisher.next_alias);
                let full_track =
                    FullTrackName::new(self.namespace.clone(), track_kind.track_name());
                let largest = self.publisher.packager.largest_location(track_kind);
                let auth_params = self.auth_params();

                self.driver
                    .moqt_mut()
                    .ok_or(PublishFailure::RequestUnavailable)?
                    .send_publish(
                        full_track,
                        alias,
                        GroupOrder::Ascending,
                        largest,
                        true,
                        auth_params,
                    )
                    .map_err(PublishFailure::request)?;

                self.publisher.next_alias += 1;
                let mut queue = VecDeque::with_capacity(8);
                queue.push_back(ev);
                self.publisher.tracks.insert(
                    track_kind,
                    PublishTrackState::PendingAccept {
                        sent_at: now,
                        queued_bytes: ev_bytes,
                        queue,
                    },
                );
            }
            MoqPublishMode::PublishNamespace => match ev {
                MoqEgressEvent::GroupEnded { track, group_id } => {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        let name = FullTrackName::new(self.namespace.clone(), track.track_name());
                        moqt.finish_track_group(&name, group_id);
                    }
                }
                MoqEgressEvent::Object(obj) => {
                    // Overlapping requests share a single canonical alias.
                    if let Some(&sub) = self
                        .publisher
                        .subscribers
                        .iter()
                        .find(|sub| obj.track == sub.track_kind && sub.range.includes(&obj))
                    {
                        self.transmit_packaged_object(now, sub.track_alias, sub.group_order, &obj);
                    }
                }
            },
        }
        Ok(())
    }

    fn transmit_egress_event_to_alias(
        &mut self,
        now: Instant,
        alias: TrackAlias,
        group_order: GroupOrder,
        ev: &MoqEgressEvent,
    ) {
        match ev {
            MoqEgressEvent::GroupEnded { group_id, .. } => {
                if let Some(moqt) = self.driver.moqt_mut() {
                    moqt.finish_subgroup(alias, *group_id);
                }
            }
            MoqEgressEvent::Object(obj) => {
                self.transmit_packaged_object(now, alias, group_order, obj);
            }
        }
    }

    fn transmit_packaged_object(
        &mut self,
        now: Instant,
        alias: TrackAlias,
        group_order: GroupOrder,
        obj: &PackagedMoqObject,
    ) {
        let use_datagram = matches!(
            self.mode,
            MoqSessionMode::Push {
                audio_over_datagram: true,
                ..
            }
        ) && obj.track == MoqStandardTrackKind::Audio;

        let accepted = self.driver.moqt_mut().map(|moqt| {
            if use_datagram {
                moqt.send_datagram_object(alias, obj)
            } else {
                moqt.send_subgroup_object(alias, obj, group_order)
            }
        });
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
        let location = Location {
            group: obj.group_id,
            object: obj.object_id,
        };
        self.publisher
            .submitted
            .entry(obj.track)
            .and_modify(|(prev_alias, prev_loc)| {
                *prev_alias = alias;
                if location > *prev_loc {
                    *prev_loc = location;
                }
            })
            .or_insert((alias, location));
        self.publisher.record_published_media(obj.track, location);
        if T::ENABLED {
            if obj.track == MoqStandardTrackKind::Catalog {
                self.tap.on_event(
                    now,
                    TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                        namespace: self.namespace.to_string(),
                        raw_json: obj.payload.clone(),
                    }),
                );
            }
            let unit_id = self.tap_seq.next_unit_id();
            self.tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id: unit_id,
                    direction: TapDir::Tx,
                    kind: TapTransportKind::MoqObject {
                        track_alias: alias.0,
                        group_id: obj.group_id.0,
                        subgroup_id: (!use_datagram).then_some(0),
                        object_id: obj.object_id.0,
                        status: ObjectStatus::Normal.to_wire() as u8,
                        loc_header: encode_loc_header_bytes(&obj.properties),
                    },
                    payload: obj.payload.clone(),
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
