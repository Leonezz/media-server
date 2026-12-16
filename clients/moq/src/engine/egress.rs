use std::{
    collections::{HashMap, HashSet, VecDeque},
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
    primitives::{FullTrackName, Location, RequestId, TrackAlias},
    transport::{
        data_streams::ObjectStatus,
        error_codes::RequestErrorCode,
        messages::{FetchMode, FetchRequest, SubscribeRequest},
        params::{GroupOrder, SubscriptionFilter},
    },
};
use moq_proto::connection_driver::StreamProgress;
use smallvec::smallvec;

use super::{
    MoqClientEngine, MoqClientEngineEvent, MoqPublishMode, MoqSessionMode, encode_loc_header_bytes,
};
use crate::errors::{MoqClientResult, PublishFailure};

const PENDING_ACCEPT_SOFT_EVENTS: usize = 256;
const PENDING_ACCEPT_SOFT_BYTES: usize = 4 * 1024 * 1024;
const MAX_PENDING_ACCEPT_EVENTS: usize = 1024;
const MAX_PENDING_ACCEPT_BYTES: usize = 16 * 1024 * 1024;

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

pub(crate) struct PublishDrain {
    last_change: Instant,
    progress: StreamProgress,
}

impl PublishDrain {
    pub(crate) fn new(now: Instant, progress: StreamProgress) -> Self {
        Self {
            last_change: now,
            progress,
        }
    }

    pub(crate) fn deadline(
        &mut self,
        now: Instant,
        progress: StreamProgress,
        idle: Duration,
    ) -> MoqClientResult<Instant> {
        // All three counters belong exclusively to this client's subgroup streams.
        if progress != self.progress {
            self.progress = progress;
            self.last_change = now;
        }
        self.last_change
            .checked_add(idle)
            .ok_or(moq_proto::errors::MoqProtoError::TimeoutOverflow("idle").into())
    }
}

pub(super) struct Publisher {
    packager: MoqEgressEngine,
    queued: VecDeque<MoqEgressEvent>,
    queued_bytes: usize,
    produced: HashSet<MoqStandardTrackKind>,
    tracks: HashMap<MoqStandardTrackKind, PublishTrackState>,
    next_alias: u64,
    namespace_requested_at: Option<Instant>,
    namespace_accepted: bool,
    subscribed_tracks: HashSet<MoqStandardTrackKind>,
    subscribers: Vec<PeerTrackSubscription>,
    drain: Option<PublishDrain>,
    subgroups_finished: bool,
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
            namespace_requested_at: None,
            namespace_accepted: false,
            subscribed_tracks: HashSet::new(),
            subscribers: Vec::new(),
            drain: None,
            subgroups_finished: false,
            failure: None,
        }
    }

    pub(super) fn is_subscribed_media_alias(&self, alias: TrackAlias) -> bool {
        self.subscribers
            .iter()
            .any(|sub| sub.track_alias == alias && sub.track_kind != MoqStandardTrackKind::Catalog)
    }

    pub(super) fn accept_namespace(&mut self) {
        self.namespace_requested_at = None;
        self.namespace_accepted = true;
    }

    pub(super) fn cancel(&mut self, id: RequestId) {
        self.subscribers.retain(|sub| sub.request_id != id);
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
        let ns = (!self.namespace_accepted)
            .then_some(self.namespace_requested_at)
            .flatten();
        self.tracks
            .values()
            .filter_map(|state| match state {
                PublishTrackState::PendingAccept { sent_at, .. } => Some(*sent_at),
                PublishTrackState::Accepted { .. } => None,
            })
            .chain(ns)
            .min()
    }

    fn ready_to_finish(&self, publish_mode: MoqPublishMode, has_pending_subgroups: bool) -> bool {
        if self.failure.is_some()
            || self.drain.is_none()
            || self.subgroups_finished
            || !self.queued.is_empty()
        {
            return false;
        }
        match publish_mode {
            MoqPublishMode::PublishTracks => self.produced.iter().all(|tk| {
                matches!(
                    self.tracks.get(tk),
                    Some(PublishTrackState::Accepted { .. })
                )
            }),
            MoqPublishMode::PublishNamespace => {
                if !self.namespace_accepted {
                    return false;
                }
                if self.produced.is_empty() {
                    return true;
                }
                let has_produced_media = self
                    .produced
                    .iter()
                    .any(|&tk| tk != MoqStandardTrackKind::Catalog);
                if !has_produced_media {
                    return self
                        .subscribed_tracks
                        .contains(&MoqStandardTrackKind::Catalog);
                }
                let all_media_subscribed = self
                    .produced
                    .iter()
                    .filter(|&&tk| tk != MoqStandardTrackKind::Catalog)
                    .all(|tk| self.subscribed_tracks.contains(tk));
                if all_media_subscribed {
                    return true;
                }
                let any_media_subscribed = self.produced.iter().any(|&tk| {
                    tk != MoqStandardTrackKind::Catalog && self.subscribed_tracks.contains(&tk)
                });
                any_media_subscribed && !has_pending_subgroups
            }
        }
    }
}

impl<T: WireTap> MoqClientEngine<T> {
    pub(super) fn fail_publish(&mut self, error: PublishFailure) {
        if self.publisher.failure.is_none() {
            self.publisher.failure = Some(error);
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
                .and_then(|moqt| moqt.send_publish_namespace(ns, auth))
                .ok_or(PublishFailure::RequestUnavailable)?;
            self.publisher.namespace_requested_at = Some(now);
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
        if let Some(kind) = MoqStandardTrackKind::from_track_name(&track.name) {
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
                self.publisher.queued_bytes += queued_bytes;
                self.publisher.queued.extend(queue);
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

    /// Push a [`MediaFrame`] for outbound packaging and transmission (in `MoqSessionMode::Push`).
    pub fn push_frame(&mut self, now: Instant, frame: &MediaFrame) -> MoqClientResult<()> {
        if let Some(error) = self.publisher.failure {
            return Err(error.into());
        }
        if self.publisher.drain.is_some() {
            return Err(PublishFailure::InputClosed.into());
        }
        let events = self.publisher.packager.push_frame(frame)?;
        if !self.setup_completed {
            let add_bytes: usize = events.iter().map(egress_event_bytes).sum();
            let (cur_events, cur_bytes) = self.publisher.queued_counts();
            if cur_events.saturating_add(events.len()) > MAX_PENDING_ACCEPT_EVENTS
                || cur_bytes.saturating_add(add_bytes) > MAX_PENDING_ACCEPT_BYTES
            {
                return Err(PublishFailure::QueueFull.into());
            }
            for ev in &events {
                if let MoqEgressEvent::Object(obj) = ev {
                    self.publisher.produced.insert(obj.track);
                }
            }
            self.publisher.queued_bytes = self.publisher.queued_bytes.saturating_add(add_bytes);
            self.publisher.queued.extend(events);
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
        let mut add_events = 0usize;
        let mut add_bytes = 0usize;
        for ev in &events {
            let tk = match ev {
                MoqEgressEvent::GroupEnded { track, .. } => *track,
                MoqEgressEvent::Object(obj) => obj.track,
            };
            let will_queue = if publish_tracks {
                match self.publisher.tracks.get(&tk) {
                    Some(PublishTrackState::Accepted { .. }) => has_shared_queue,
                    Some(PublishTrackState::PendingAccept { .. }) | None => true,
                }
            } else {
                has_shared_queue
            };
            if will_queue {
                add_events = add_events.saturating_add(1);
                add_bytes = add_bytes.saturating_add(egress_event_bytes(ev));
            }
        }
        if add_events > 0 {
            let (cur_events, cur_bytes) = self.publisher.queued_counts();
            if cur_events.saturating_add(add_events) > MAX_PENDING_ACCEPT_EVENTS
                || cur_bytes.saturating_add(add_bytes) > MAX_PENDING_ACCEPT_BYTES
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
            let queue_to_shared = if publish_tracks {
                matches!(
                    self.publisher.tracks.get(&tk),
                    Some(PublishTrackState::Accepted { .. })
                ) && !self.publisher.queued.is_empty()
            } else {
                !self.publisher.queued.is_empty()
            };
            if queue_to_shared {
                let ev_bytes = egress_event_bytes(&ev);
                self.publisher.queued_bytes = self.publisher.queued_bytes.saturating_add(ev_bytes);
                self.publisher.queued.push_back(ev);
            } else {
                let ended = matches!(ev, MoqEgressEvent::GroupEnded { .. });
                if let Err(error) = self.dispatch_egress_event(now, ev) {
                    self.publisher.failure = Some(error);
                    return Err(error.into());
                }
                if ended {
                    self.drive(now);
                }
            }
        }
        self.drive(now);
        Ok(())
    }

    /// Request graceful push drain after the caller finishes feeding all [`MediaFrame`]s.
    pub fn begin_graceful_push_drain(&mut self, now: Instant) {
        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.set_evict_stale_video_groups(false);
        }
        self.publisher
            .drain
            .get_or_insert_with(|| PublishDrain::new(now, self.driver.stream_progress()));
        self.drive(now);
    }

    pub(crate) fn drain_deadline(
        &mut self,
        now: Instant,
        idle: Duration,
    ) -> MoqClientResult<Option<Instant>> {
        self.publisher
            .drain
            .as_mut()
            .map(|drain| drain.deadline(now, self.driver.stream_progress(), idle))
            .transpose()
    }

    /// Returns `true` once all pushed media tracks have been bound, closed with `FIN`, and ACKed by the server.
    pub fn is_push_drain_complete(&self) -> bool {
        !self.closed_event_emitted
            && self.publisher.failure.is_none()
            && self.publisher.subgroups_finished
            && !self.driver.has_pending_subgroups()
    }

    fn dispatch_egress_event(
        &mut self,
        now: Instant,
        ev: MoqEgressEvent,
    ) -> Result<(), PublishFailure> {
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
                            if cur_events.saturating_add(1) > MAX_PENDING_ACCEPT_EVENTS
                                || cur_bytes.saturating_add(ev_bytes) > MAX_PENDING_ACCEPT_BYTES
                            {
                                return Err(PublishFailure::QueueFull);
                            }
                            *queued_bytes = queued_bytes.saturating_add(ev_bytes);
                            queue.push_back(ev);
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
                self.publisher.next_alias += 1;
                let full_track =
                    FullTrackName::new(self.namespace.clone(), track_kind.track_name());
                let largest = self.publisher.packager.largest_location(track_kind);
                let auth_params = self.auth_params();

                self.driver
                    .moqt_mut()
                    .and_then(|moqt| {
                        moqt.send_publish(
                            full_track,
                            alias,
                            GroupOrder::Ascending,
                            largest,
                            true,
                            auth_params,
                        )
                    })
                    .ok_or(PublishFailure::RequestUnavailable)?;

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
                    for index in 0..self.publisher.subscribers.len() {
                        let sub = self.publisher.subscribers[index];
                        if obj.track == sub.track_kind && sub.range.includes(&obj) {
                            self.transmit_packaged_object(
                                now,
                                sub.track_alias,
                                sub.group_order,
                                &obj,
                            );
                        }
                    }
                }
            },
        }
        Ok(())
    }

    pub(super) fn on_peer_subscribe_requested(&mut self, now: Instant, req: SubscribeRequest) {
        if self.publisher.subgroups_finished {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::GoingAway,
                    "publication ended",
                );
            }
            return;
        }
        let MoqSessionMode::Push {
            publish_mode: MoqPublishMode::PublishNamespace,
            ..
        } = self.mode
        else {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::NotSupported,
                    "endpoint is not publishing namespace",
                );
            }
            return;
        };

        if req.track.namespace != self.namespace {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::TrackDoesNotExist,
                    "namespace mismatch",
                );
            }
            return;
        }

        let Some(track_kind) = MoqStandardTrackKind::from_track_name(&req.track.name) else {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::TrackDoesNotExist,
                    "unknown track",
                );
            }
            return;
        };

        let group_order = req.group_order();
        let filter = req.filter();
        let Some(alias) = self.driver.moqt_mut().map(|moqt| {
            moqt.accept_subscribe(
                req.request_id,
                &req.track,
                track_kind.default_publisher_priority(),
            )
        }) else {
            return;
        };

        let range =
            SubscriptionRange::new(filter, self.publisher.packager.largest_location(track_kind));
        self.publisher.subscribed_tracks.insert(track_kind);
        self.publisher.subscribers.push(PeerTrackSubscription {
            request_id: req.request_id,
            range,
            track_kind,
            track_alias: alias,
            group_order,
        });

        if filter != SubscriptionFilter::NextGroupStart {
            for obj in self.publisher.packager.latest_cached_group(track_kind) {
                if range.includes(&obj) {
                    self.transmit_packaged_object(now, alias, group_order, &obj);
                }
            }
        }
        if self.publisher.drain.is_some()
            && self.publisher.queued.is_empty()
            && let Some(moqt) = self.driver.moqt_mut()
        {
            moqt.finish_all_subgroups();
        }
    }

    pub(super) fn on_peer_fetch_requested(&mut self, req: FetchRequest) {
        let (track_kind, start, end) = match &req.mode {
            FetchMode::Standalone { track, start, end } => {
                let Some(kind) = MoqStandardTrackKind::from_track_name(&track.name)
                    .filter(|_| track.namespace == self.namespace)
                else {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_request(
                            req.request_id,
                            RequestErrorCode::TrackDoesNotExist,
                            "unknown track",
                        );
                    }
                    return;
                };
                (kind, *start, *end)
            }
            mode => {
                let mut parent = None;
                let Some(range) = self.publisher.packager.joining_range(mode, |id| {
                    parent = self
                        .publisher
                        .subscribers
                        .iter()
                        .find(|sub| sub.request_id == id);
                    parent.map(|sub| sub.track_kind)
                }) else {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_request(
                            req.request_id,
                            RequestErrorCode::InvalidJoiningRequestId,
                            "unknown joining_request_id",
                        );
                    }
                    return;
                };
                if !parent.is_some_and(|sub| sub.range.permits(range.1, range.2)) {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_request(
                            req.request_id,
                            RequestErrorCode::InvalidRange,
                            "FETCH outside parent range",
                        );
                    }
                    return;
                }
                range
            }
        };

        let objs = self.publisher.packager.fetch_range(track_kind, start, end);
        let end_loc = objs.last().map_or(end, |o| Location {
            group: o.group_id,
            object: o.object_id,
        });
        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.fulfill_fetch(req.request_id, req.group_order, end_loc, &objs);
        }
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
                    frame_seq,
                    units: smallvec![unit_id],
                    missing_fragments: 0,
                    is_keyframe: obj.is_keyframe,
                }),
            );
        }

        if let Some(moqt) = self.driver.moqt_mut() {
            if use_datagram {
                moqt.send_datagram_object(alias, obj);
            } else {
                moqt.send_subgroup_object(alias, obj, group_order);
            }
        }
    }

    pub(super) fn check_and_advance_push_drain(&mut self) -> bool {
        if !self.setup_completed {
            return false;
        }

        let MoqSessionMode::Push { publish_mode, .. } = self.mode else {
            return false;
        };

        let mut flushed_open_fins = false;
        if publish_mode == MoqPublishMode::PublishNamespace
            && self.publisher.failure.is_none()
            && self.publisher.drain.is_some()
            && !self.publisher.subgroups_finished
            && self.publisher.queued.is_empty()
            && self.publisher.namespace_accepted
            && let Some(moqt) = self.driver.moqt_mut()
            && moqt.has_unfinished_subgroups()
        {
            moqt.finish_all_subgroups();
            flushed_open_fins = true;
        }

        let has_pending_subgroups = self.driver.has_pending_subgroups();
        if !self
            .publisher
            .ready_to_finish(publish_mode, has_pending_subgroups)
        {
            return flushed_open_fins;
        }

        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.finish_all_subgroups();
        }
        self.publisher.subgroups_finished = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_needs_confirmed_progress_not_retransmissions_or_control_acknowledgements() {
        let start = Instant::now();
        let idle = Duration::from_secs(2);
        let sample = |stream_bytes_written, released_bytes, finished_streams| StreamProgress {
            stream_bytes_written,
            released_bytes,
            finished_streams,
        };
        let mut drain = PublishDrain {
            last_change: start,
            progress: sample(1024, 1, 0),
        };
        for (t, progress, deadline) in [
            // No stream progress (e.g. only keep-alive PINGs ACKed & STREAM PTOs dropped)
            (1, sample(1024, 1, 0), 2),
            // Steady ACK of already-transmitted stream packet over slow link (even with 0 new writes)
            (1, sample(1024, 2, 0), 3),
            // Flow-control window opened and accepted more queued bytes into QUIC SendStream
            (2, sample(2048, 2, 0), 4),
            // One stream's FIN confirmed by peer
            (3, sample(2048, 2, 1), 5),
            // Further PINGs / retransmissions without stream ACKs do not extend deadline
            (4, sample(2048, 2, 1), 5),
            (5, sample(2048, 2, 1), 5),
        ] {
            assert_eq!(
                drain
                    .deadline(start + Duration::from_secs(t), progress, idle)
                    .unwrap(),
                start + Duration::from_secs(deadline)
            );
        }
        assert!(
            drain
                .deadline(start, sample(2048, 2, 1), Duration::MAX)
                .is_err()
        );
    }
}
