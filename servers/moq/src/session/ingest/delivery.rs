//! A fill can arrive before SUBSCRIBE_OK, and live subgroups can overtake the
//! fill. The response fixes both the alias and the boundary between them.
mod catalog_repair;
pub(super) use catalog_repair::CatalogWait;

use std::time::Instant;

use moq_adapter::{
    egress::{SubscriptionRange, SubscriptionSettings},
    ingest::{
        DEFAULT_MAX_PENDING_BYTES, DEFAULT_MAX_PENDING_OBJECTS, DEFAULT_PENDING_TRACK_EXPIRY,
        MoqIngestObject,
    },
};
use moq_formats::{
    loc::LocProperty,
    primitives::{FullTrackName, Location, RequestId, SubgroupId, TrackAlias},
    transport::{
        data_streams::{FetchObjectRecord, ObjectStatus},
        messages::PublishRequest,
        params::{LocationFilter, MessageParameter},
    },
};
use moq_proto::moqt_engine::{MoqtSessionEngine, MoqtSessionEvent};
use tokio_util::bytes::Bytes;

use super::Ingest;
use crate::obs::MoqSessionObs;

enum Origin {
    Published,
    Subscribed,
}

const CURRENT_GROUP: LocationFilter = LocationFilter::RelativeStart { groups: 1 };

fn fill_deadline(now: Instant) -> Instant {
    now.checked_add(DEFAULT_PENDING_TRACK_EXPIRY).unwrap_or(now)
}

#[derive(Clone, Copy)]
enum Fill {
    // An UPDATE uses a fresh FETCH ID but keeps the original alias and live range.
    AwaitingUpdate {
        id: RequestId,
        finished: bool,
    },
    Receiving {
        id: RequestId,
        range: (Location, Location),
    },
}

enum Phase {
    Awaiting {
        finished: bool,
    },
    Accepted {
        alias: TrackAlias,
        live: SubscriptionRange,
        fill: Option<Fill>,
    },
}

pub(super) struct Object {
    // FETCH carries a request ID. Only live data carries a track alias.
    alias: Option<TrackAlias>,
    location: Location,
    subgroup: Option<SubgroupId>,
    properties: Vec<LocProperty>,
    payload: Bytes,
    property_bytes: usize,
}

impl Object {
    fn retained(&self) -> usize {
        size_of::<Self>()
            .saturating_add(self.payload.len())
            .saturating_add(self.property_bytes)
            .saturating_add(size_of_val(self.properties.as_slice()))
    }
}

pub(super) struct Track {
    pub(super) name: FullTrackName,
    origin: Origin,
    phase: Phase,
    // The publisher's observed position guides feedback only. It must never
    // move the frozen subscription and fill boundaries for in-flight objects.
    largest: Option<Location>,
    paused: bool,
    dynamic_groups: bool,
    requested_group: Option<u64>,
    deadline: Option<Instant>,
    pending: Vec<Object>,
}

impl Track {
    pub(super) fn subscribing(name: FullTrackName) -> Self {
        Self {
            name,
            origin: Origin::Subscribed,
            phase: Phase::Awaiting { finished: false },
            largest: None,
            paused: false,
            dynamic_groups: false,
            requested_group: None,
            deadline: None,
            pending: Vec::new(),
        }
    }

    pub(super) fn published(request: &PublishRequest, now: Instant, dynamic_groups: bool) -> Self {
        let largest = request.largest_object();
        let settings = SubscriptionSettings::from_parameters(&request.parameters);
        let fill = settings
            .fill(request.fill_parameters())
            .and_then(|fill| SubscriptionRange::fill(fill.filter, largest));
        Self {
            name: request.track.clone(),
            origin: Origin::Published,
            phase: Phase::Accepted {
                alias: request.track_alias,
                live: SubscriptionRange::new(settings.filter, largest),
                fill: fill.map(|range| Fill::Receiving {
                    id: request.request_id,
                    range,
                }),
            },
            largest,
            paused: settings.paused,
            dynamic_groups,
            requested_group: None,
            deadline: fill.map(|_| fill_deadline(now)),
            pending: Vec::new(),
        }
    }

    pub(super) fn is_subscribed(&self) -> bool {
        matches!(self.origin, Origin::Subscribed)
    }

    pub(super) fn new_group_request(&self) -> Option<u64> {
        if !self.dynamic_groups || self.paused || !matches!(self.phase, Phase::Accepted { .. }) {
            return None;
        }
        // §9.19.19. Zero means unknown. A request remains outstanding until
        // the publisher advances to the next group, even after REQUEST_OK.
        let next = match self.largest {
            Some(last) => last.group.0.checked_add(1)?,
            None => 0,
        };
        (self.requested_group != Some(next)).then_some(next)
    }

    pub(super) fn requested_group(&mut self, group: u64) {
        self.requested_group = Some(group);
    }

    fn fill_id(&self, parent: RequestId) -> Option<RequestId> {
        match self.phase {
            Phase::Awaiting { .. } => Some(parent),
            Phase::Accepted { fill, .. } => fill.map(|fill| match fill {
                Fill::AwaitingUpdate { id, .. } | Fill::Receiving { id, .. } => id,
            }),
        }
    }

    pub(super) fn catalog_fill_end(&self) -> Option<Location> {
        if self.name.name == FullTrackName::CATALOG_TRACK_NAME
            && let Phase::Accepted {
                fill:
                    Some(Fill::Receiving {
                        range: (_, end), ..
                    }),
                ..
            } = self.phase
        {
            Some(end)
        } else {
            None
        }
    }

    fn can_accept(&self, track: &FullTrackName) -> bool {
        self.name == *track && matches!(self.phase, Phase::Awaiting { .. })
    }
}

impl Ingest {
    pub(in crate::session) fn notification(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        event: MoqtSessionEvent,
        obs: Option<&MoqSessionObs>,
    ) {
        let parent = match event {
            MoqtSessionEvent::ServerSubscribeAccepted {
                request_id,
                track,
                track_alias,
                largest_object,
                track_properties,
            } => {
                if !self
                    .tracks
                    .get(&request_id)
                    .is_some_and(|t| t.can_accept(&track))
                {
                    return;
                }
                let Ok(properties) = Self::validate_properties(&track_properties) else {
                    moqt.cancel_request(request_id);
                    self.cancel_track(request_id);
                    return;
                };
                let Ok(items) = self
                    .depackager
                    .set_track_properties(&track, &properties.loc)
                else {
                    moqt.cancel_request(request_id);
                    self.cancel_track(request_id);
                    return;
                };
                self.publish_items(moqt, track_alias, items);
                let channel = self.tracks.get_mut(&request_id).unwrap();
                let Phase::Awaiting { finished } = channel.phase else {
                    unreachable!()
                };
                channel.dynamic_groups = properties.dynamic_groups;
                channel.largest = channel.largest.max(largest_object);
                let fill = SubscriptionRange::fill(CURRENT_GROUP, largest_object);
                channel.phase = Phase::Accepted {
                    alias: track_alias,
                    live: SubscriptionRange::new(LocationFilter::NextObject, largest_object),
                    fill: fill.map(|range| Fill::Receiving {
                        id: request_id,
                        range,
                    }),
                };
                channel.deadline = fill.map(|_| fill_deadline(now));
                if let Some(end) = channel.catalog_fill_end() {
                    self.begin_catalog_fill(end);
                }
                self.release(moqt, now, request_id);
                if finished {
                    self.finish_fill(moqt, now, request_id);
                }
                request_id
            }
            MoqtSessionEvent::PublishStateNotified { request_id, state } => {
                if let Some(track) = self.tracks.get_mut(&request_id) {
                    track.largest = track.largest.max(state.largest_object());
                    // §9.10 is informational. A pause suppresses new feedback,
                    // but a notification may overtake media already in flight.
                    for parameter in state.parameters {
                        if let MessageParameter::Paused(paused) = parameter {
                            track.paused = paused;
                        }
                    }
                }
                request_id
            }
            MoqtSessionEvent::RequestUpdated {
                request_id,
                update_id,
                largest_object,
            } => {
                self.confirm_update(moqt, now, request_id, update_id, largest_object);
                request_id
            }
            MoqtSessionEvent::InboundDataReset {
                subgroup: Some((name, alias, group, id)),
                ..
            } => {
                if let Some(track) = self.tracks.get(&id)
                    && track.name == name
                    && matches!(track.phase, Phase::Accepted { alias: current, .. } if alias == current)
                {
                    self.order.interrupt(id, group);
                }
                return;
            }
            MoqtSessionEvent::InboundObject {
                request_id,
                track,
                track_alias,
                group_id,
                object_id,
                subgroup_id,
                properties,
                payload,
                raw_properties,
                status: ObjectStatus::Normal,
                from_datagram,
            } => {
                if let Some(obs) = obs {
                    obs.on_media_received(now, payload.len());
                }
                self.receive(
                    moqt,
                    now,
                    request_id,
                    &track,
                    Object {
                        alias: Some(track_alias),
                        location: Location {
                            group: group_id,
                            object: object_id,
                        },
                        subgroup: (!from_datagram).then_some(subgroup_id),
                        properties,
                        payload,
                        property_bytes: raw_properties.len(),
                    },
                );
                request_id
            }
            MoqtSessionEvent::InboundFetchObject {
                request_id,
                track,
                raw_properties,
                record:
                    FetchObjectRecord::Object {
                        group_id,
                        subgroup_id,
                        object_id,
                        properties,
                        payload,
                        ..
                    },
            } => {
                let Some(parent) = self.fill_owner(request_id) else {
                    return;
                };
                if let Some(obs) = obs {
                    obs.on_media_received(now, payload.len());
                }
                self.receive(
                    moqt,
                    now,
                    parent,
                    &track,
                    Object {
                        alias: None,
                        location: Location {
                            group: group_id,
                            object: object_id,
                        },
                        subgroup: subgroup_id,
                        properties,
                        payload,
                        property_bytes: raw_properties.len(),
                    },
                );
                parent
            }
            MoqtSessionEvent::FetchStreamFinished { request_id } => {
                let Some(parent) = self.fill_owner(request_id) else {
                    return;
                };
                self.finish_fill(moqt, now, parent);
                parent
            }
            MoqtSessionEvent::FillAborted {
                request_id,
                subscription,
            } if self.fill_owner(request_id) == Some(subscription) => {
                self.finish_fill(moqt, now, subscription);
                subscription
            }
            // The protocol engine has already drained the advertised streams or
            // reached the delivery timeout by the time PUBLISH_DONE is surfaced.
            MoqtSessionEvent::PublishDone { request_id, .. } => {
                self.finish_fill(moqt, now, request_id);
                if let Some(wait) = &mut self.catalog_wait
                    && wait.media.iter().any(|(id, ..)| *id == request_id)
                {
                    // The transport is done, but these accepted objects still
                    // need the repaired catalog before the track is retired.
                    if !wait.ended.contains(&request_id) {
                        wait.ended.push(request_id);
                    }
                } else if !self.cancel_repair(moqt, request_id) {
                    self.cancel_track(request_id);
                }
                return;
            }
            MoqtSessionEvent::RequestRejected { request_id, .. } => {
                if !self.cancel_repair(moqt, request_id) {
                    self.cancel_track(request_id);
                }
                return;
            }
            _ => return,
        };
        // Check once after draining queued data. A live snapshot can supersede
        // an interrupted Fill before we need to ask for another one.
        self.repair_catalog(moqt, now, parent);
    }

    fn receive(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        id: RequestId,
        name: &FullTrackName,
        object: Object,
    ) {
        let Some(channel) = self.tracks.get(&id) else {
            return;
        };
        if &channel.name != name
            || name.namespace != self.namespace
            || self
                .catalog_wait
                .as_ref()
                .is_some_and(|wait| wait.ended.contains(&id))
        {
            return;
        }
        if name.name == FullTrackName::CATALOG_TRACK_NAME && object.subgroup != Some(SubgroupId(0))
        {
            moqt.close_session("invalid MSF catalog subgroup");
            return;
        }
        let ready = match channel.phase {
            Phase::Awaiting { .. } => false,
            Phase::Accepted { alias, live, fill } => {
                if let Some(observed) = object.alias {
                    if observed != alias || !live.permits(object.location, object.location) {
                        return;
                    }
                    fill.is_none()
                } else {
                    let Some(fill) = fill else { return };
                    match fill {
                        Fill::AwaitingUpdate { .. } => false,
                        Fill::Receiving {
                            range: (first, last),
                            ..
                        } => {
                            if !(first..=last).contains(&object.location) {
                                return;
                            }
                            true
                        }
                    }
                }
            }
        };
        if !ready {
            if !self.can_hold(1, object.retained()) {
                // A stalled fill must not take down other tracks or force an
                // unbounded live queue. Only an accepted alias may go live.
                if channel.fill_id(id).is_some_and(|fill| fill != id) {
                    self.fail_repair(moqt, id, "MSF catalog repair buffer full");
                } else if matches!(channel.phase, Phase::Awaiting { .. }) {
                    moqt.cancel_request(id);
                    self.cancel_track(id);
                } else {
                    moqt.cancel_fill(id);
                    self.finish_fill(moqt, now, id);
                    self.receive(moqt, now, id, name, object);
                }
                return;
            }
            let channel = self.tracks.get_mut(&id).unwrap();
            if channel.deadline.is_none() {
                channel.deadline = Some(fill_deadline(now));
            }
            channel.pending.push(object);
            return;
        }
        let channel = self.tracks.get_mut(&id).expect("an accepted track");
        channel.largest = channel.largest.max(Some(object.location));
        if name.name != FullTrackName::CATALOG_TRACK_NAME && self.catalog_wait.is_some() {
            if !self.can_hold(1, object.retained()) {
                moqt.close_session("MSF catalog wait buffer full");
            } else if let Some(wait) = &mut self.catalog_wait {
                wait.media.push((id, object));
            }
            return;
        }
        self.deliver(moqt, now, id, object);
    }

    /// Preserve the provisional prefix only when the first authoritative
    /// mapping confirms independent streams. A later reconfiguration cannot
    /// use samples still waiting under the previous decoder contract.
    pub(super) fn reconcile_object_streams(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        provisional: &std::collections::HashSet<RequestId>,
    ) {
        let mut released = Vec::new();
        let mut gaps = Vec::new();
        for (&id, track) in &self.tracks {
            if self.depackager.awaits_catalog(&track.name)
                || self.depackager.continues_object_streams(&track.name)
            {
                continue;
            }
            if provisional.contains(&id) && self.depackager.is_declared(&track.name) {
                if !self.depackager.uses_object_streams(&track.name) {
                    for object in self.order.release_group_mapping(id) {
                        released.push((id, track.name.clone(), object));
                    }
                }
            } else if let Some(position) = self.order.retire(id) {
                gaps.push((id, position));
            }
        }
        for (id, position) in gaps {
            self.report_gap(id, position);
        }
        for (id, name, object) in released {
            self.receive(moqt, now, id, &name, object);
        }
    }

    /// Both the immediate and the deferred path must see the final catalog.
    /// FETCH is already ordered. Only independent live streams need a window.
    fn deliver(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        id: RequestId,
        object: Object,
    ) {
        let Some(channel) = self.tracks.get(&id) else {
            return;
        };
        let Phase::Accepted { alias, live, .. } = channel.phase else {
            return;
        };
        let name = channel.name.clone();
        if self.depackager.uses_object_streams(&name) || self.depackager.awaits_catalog(&name) {
            let position = object.location;
            if (object.alias.is_none() && live.permits(position, position))
                || (object.alias.is_some() && object.subgroup.is_some())
            {
                self.expire_pending(now);
                let retained = object.retained();
                let ordered = if object.alias.is_none() {
                    self.order
                        .push_fill(now, id, live, position, object, retained)
                } else {
                    self.order.push(now, id, live, position, object, retained)
                };
                match ordered {
                    Ok(batch) => {
                        if batch.ready.is_empty() && !self.can_hold(0, 0) {
                            self.order.interrupt(id, position.group);
                            self.report_gap(id, position);
                        }
                        if let Some(pos) = batch.skipped {
                            self.report_gap(id, pos);
                        }
                        for item in batch.ready {
                            self.decode(moqt, now, id, &name, alias, item);
                        }
                    }
                    Err(_) => {
                        self.order.interrupt(id, position.group);
                        self.report_gap(id, position);
                    }
                }
                return;
            }
        }
        self.decode(moqt, now, id, &name, alias, object);
    }

    fn decode(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        id: RequestId,
        name: &FullTrackName,
        alias: TrackAlias,
        object: Object,
    ) {
        self.push_object(
            moqt,
            now,
            id,
            name.clone(),
            alias,
            MoqIngestObject {
                location: object.location,
                subgroup: object.subgroup,
                properties: &object.properties,
                payload: object.payload,
            },
        );
    }

    fn can_hold(&self, mut count: usize, mut bytes: usize) -> bool {
        count += self.order.pending_objects();
        bytes = bytes.saturating_add(self.order.pending_bytes());
        let cost = self
            .tracks
            .values()
            .flat_map(|track| &track.pending)
            .map(Object::retained)
            .chain(self.catalog_wait.iter().flat_map(CatalogWait::retained));
        for size in cost {
            count += 1;
            bytes = bytes.saturating_add(size);
        }
        count <= DEFAULT_MAX_PENDING_OBJECTS && bytes <= DEFAULT_MAX_PENDING_BYTES
    }

    fn fill_owner(&self, id: RequestId) -> Option<RequestId> {
        if let Some(track) = self.tracks.get(&id) {
            return (track.fill_id(id) == Some(id)).then_some(id);
        }
        // Only the catalog can issue a repair, and at most one can be active.
        self.tracks
            .iter()
            .find_map(|(&parent, track)| (track.fill_id(parent) == Some(id)).then_some(parent))
    }

    fn finish_fill(&mut self, moqt: &mut MoqtSessionEngine, now: Instant, parent: RequestId) {
        let Some(channel) = self.tracks.get_mut(&parent) else {
            return;
        };
        match &mut channel.phase {
            Phase::Awaiting { finished }
            | Phase::Accepted {
                fill: Some(Fill::AwaitingUpdate { finished, .. }),
                ..
            } => {
                *finished = true;
            }
            Phase::Accepted { fill, .. } => {
                let Some(Fill::Receiving {
                    id,
                    range: (_, last),
                }) = fill.take()
                else {
                    return;
                };
                channel.deadline = None;
                if channel.name.name == FullTrackName::CATALOG_TRACK_NAME {
                    self.depackager.note_catalog_gap(last);
                }
                self.drain_fill(moqt, now, parent, id != parent);
            }
        }
    }

    fn drain_fill(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        parent: RequestId,
        repair: bool,
    ) {
        let missing = self.depackager.catalog_gap();
        if self.catalog_wait.is_none()
            && let Some(track) = self.tracks.get(&parent)
            && let Phase::Accepted { alias, .. } = track.phase
        {
            let name = track.name.clone();
            for object in self.order.after_fill(parent) {
                self.decode(moqt, now, parent, &name, alias, object);
            }
        }
        self.release(moqt, now, parent);
        // Only the gap that triggered this repair is terminal. After reaching
        // it, queued live objects can reveal a new, independent missing delta.
        if repair && self.depackager.last_catalog_location() < missing {
            self.fail_repair(moqt, parent, "MSF catalog still incomplete after repair");
        } else if !moqt.is_closed()
            && self.depackager.catalog_gap().is_none()
            && let Some(track) = self.tracks.get(&parent)
            && track.name.name == FullTrackName::CATALOG_TRACK_NAME
            && let Phase::Accepted { alias, .. } = track.phase
        {
            self.release_catalog(moqt, now, alias);
        }
    }

    fn release(&mut self, moqt: &mut MoqtSessionEngine, now: Instant, id: RequestId) {
        let Some(channel) = self.tracks.get_mut(&id) else {
            return;
        };
        let name = channel.name.clone();
        let mut queued = std::mem::take(&mut channel.pending);
        queued.sort_by_key(|item| (item.alias.is_some(), item.location));
        for object in queued {
            self.receive(moqt, now, id, &name, object);
        }
    }

    pub(super) fn next_fill_deadline(&self) -> Option<Instant> {
        self.tracks.values().filter_map(|t| t.deadline).min()
    }

    pub(in crate::session) fn expire_fills(&mut self, moqt: &mut MoqtSessionEngine, now: Instant) {
        let expired: Vec<_> = self
            .tracks
            .iter()
            .filter_map(|(&id, track)| {
                track.deadline.filter(|&t| t <= now).map(|_| {
                    (
                        id,
                        track.fill_id(id),
                        matches!(track.phase, Phase::Awaiting { .. }),
                    )
                })
            })
            .collect();
        for (id, fill, awaiting) in expired {
            if awaiting {
                moqt.cancel_request(id);
                self.cancel_track(id);
            } else if let Some(fill) = fill {
                moqt.cancel_fill(fill);
                if matches!(
                    self.tracks.get(&id).map(|track| &track.phase),
                    Some(Phase::Accepted {
                        fill: Some(Fill::AwaitingUpdate { .. }),
                        ..
                    })
                ) {
                    self.fail_repair(moqt, id, "MSF catalog repair response timed out");
                } else {
                    self.finish_fill(moqt, now, id);
                    self.repair_catalog(moqt, now, id);
                }
            }
        }
    }
}
