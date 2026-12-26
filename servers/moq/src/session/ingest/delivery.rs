//! A fill can arrive before SUBSCRIBE_OK, and live subgroups can overtake the
//! fill. The response fixes both the alias and the boundary between them.
use std::time::Instant;

use moq_adapter::{
    egress::{SubscriptionRange, SubscriptionSettings},
    ingest::{
        DEFAULT_MAX_PENDING_BYTES, DEFAULT_MAX_PENDING_OBJECTS, DEFAULT_PENDING_TRACK_EXPIRY,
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

enum Phase {
    Awaiting {
        finished: bool,
    },
    Accepted {
        alias: TrackAlias,
        live: SubscriptionRange,
        fill: Option<(Location, Location)>,
    },
}

struct Object {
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
                fill,
            },
            largest,
            paused: settings.paused,
            dynamic_groups,
            requested_group: None,
            deadline: fill.and_then(|_| now.checked_add(DEFAULT_PENDING_TRACK_EXPIRY)),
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
        match event {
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
                let fill = SubscriptionRange::fill(
                    LocationFilter::RelativeStart { groups: 1 },
                    largest_object,
                );
                channel.phase = Phase::Accepted {
                    alias: track_alias,
                    live: SubscriptionRange::new(LocationFilter::NextObject, largest_object),
                    fill,
                };
                channel.deadline = fill.and_then(|_| now.checked_add(DEFAULT_PENDING_TRACK_EXPIRY));
                self.release(moqt, now, request_id);
                if finished {
                    self.finish_fill(moqt, now, request_id);
                }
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
            }
            MoqtSessionEvent::RequestUpdated {
                request_id,
                largest_object,
                ..
            } => {
                if let Some(track) = self.tracks.get_mut(&request_id) {
                    track.largest = track.largest.max(largest_object);
                }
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
                if let Some(obs) = obs {
                    obs.on_media_received(now, payload.len());
                }
                self.receive(
                    moqt,
                    now,
                    request_id,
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
            }
            MoqtSessionEvent::FetchStreamFinished { request_id } => {
                self.finish_fill(moqt, now, request_id)
            }
            MoqtSessionEvent::FillAborted {
                request_id,
                subscription,
            } if request_id == subscription => {
                self.finish_fill(moqt, now, subscription);
            }
            // The protocol engine has already drained the advertised streams or
            // reached the delivery timeout by the time PUBLISH_DONE is surfaced.
            MoqtSessionEvent::PublishDone { request_id, .. } => {
                self.finish_fill(moqt, now, request_id);
                self.cancel_track(request_id);
            }
            MoqtSessionEvent::RequestRejected { request_id, .. } => self.cancel_track(request_id),
            _ => {}
        }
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
        if &channel.name != name || name.namespace != self.namespace {
            return;
        }
        if name.name == FullTrackName::CATALOG_TRACK_NAME && object.subgroup != Some(SubgroupId(0))
        {
            moqt.close_session("invalid MSF catalog subgroup");
            return;
        }
        let alias = match channel.phase {
            Phase::Awaiting { .. } => None,
            Phase::Accepted { alias, live, fill } => {
                if let Some(observed) = object.alias {
                    if observed != alias || !live.permits(object.location, object.location) {
                        return;
                    }
                    fill.is_none().then_some(alias)
                } else {
                    let Some((first, last)) = fill else { return };
                    if !(first..=last).contains(&object.location) {
                        return;
                    }
                    Some(alias)
                }
            }
        };
        let Some(alias) = alias else {
            let mut bytes = object.retained();
            let mut objects = 1;
            for item in self.tracks.values().flat_map(|track| &track.pending) {
                bytes = bytes.saturating_add(item.retained());
                objects += 1;
            }
            if bytes > DEFAULT_MAX_PENDING_BYTES || objects > DEFAULT_MAX_PENDING_OBJECTS {
                // A stalled fill must not take down other tracks or force an
                // unbounded live queue. Only an accepted alias may go live.
                if matches!(channel.phase, Phase::Awaiting { .. }) {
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
                channel.deadline = now.checked_add(DEFAULT_PENDING_TRACK_EXPIRY);
            }
            channel.pending.push(object);
            return;
        };
        let channel = self.tracks.get_mut(&id).expect("an accepted track");
        channel.largest = channel.largest.max(Some(object.location));
        self.push_object(
            moqt,
            now,
            name.clone(),
            alias,
            object.location.group,
            object.location.object,
            &object.properties,
            object.payload,
        );
    }

    fn finish_fill(&mut self, moqt: &mut MoqtSessionEngine, now: Instant, id: RequestId) {
        let Some(channel) = self.tracks.get_mut(&id) else {
            return;
        };
        match &mut channel.phase {
            Phase::Awaiting { finished } => *finished = true,
            Phase::Accepted { fill, .. } => {
                *fill = None;
                channel.deadline = None;
                self.release(moqt, now, id);
            }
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
                track
                    .deadline
                    .filter(|&t| t <= now)
                    .map(|_| (id, matches!(track.phase, Phase::Awaiting { .. })))
            })
            .collect();
        for (id, awaiting) in expired {
            if awaiting {
                moqt.cancel_request(id);
                self.cancel_track(id);
            } else {
                moqt.cancel_fill(id);
                self.finish_fill(moqt, now, id);
            }
        }
    }
}
