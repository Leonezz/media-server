//! Live routes are keyed by the binary Full Track Name and a per-session
//! request ID. A newly published generation never inherits a retired cache.
mod handoff;
mod lifecycle;
mod streams;
#[cfg(test)]
mod tests;
mod upstream;

use super::delivery::{Live, UpstreamUpdate};
use super::*;
use handoff::Handoff;
pub(super) use handoff::OfferBudget;
use moq_formats::{
    primitives::{GroupId, ObjectId, SubgroupId},
    transport::messages::{PublishRequest, RequestUpdateMessage, SubscribeRequest},
};
use moq_proto::moqt_engine::{DeliveryTimeouts, ForwardingDeadlines, ObjectDelivery};
use streams::{Close, Forward, Inputs, Origin, Outputs, Subgroup};

pub(super) struct Publication {
    pub(super) namespace: TrackNamespace,
    pub(super) grant: Grant,
}

pub(super) struct Source {
    pub(super) track: FullTrackName,
    pub(super) owner: Option<Key>,
    grant: Grant,
    phase: SourcePhase,
}

#[derive(Clone, Copy)]
pub(super) enum SourceScope {
    External(PeerId),
    Subscriber(Key),
}

impl SourceScope {
    fn peer(self) -> PeerId {
        match self {
            Self::External(peer) => peer,
            Self::Subscriber(reader) => reader.peer,
        }
    }

    fn includes(self, source: Key) -> bool {
        // §3.1 permits explicit SUBSCRIBE to the peer's own direct PUBLISH.
        // Both request IDs are peer-initiated. A namespace-derived upstream
        // or discovery offer remains server-initiated for its entire lifetime.
        source.peer != self.peer()
            || matches!(self, Self::Subscriber(reader)
                if reader.id.is_client_initiated() && source.id.is_client_initiated())
    }
}

enum SourcePhase {
    Subscribing(Deadline, GroupRequests),
    Confirming(Snapshot, Deadline),
    Established(Snapshot),
}

/// §9.19.19. Coalesce demand per publisher. An accepted control update and
/// a group being produced are independent events, possibly in either order.
#[derive(Default)]
pub(super) struct GroupRequests {
    outstanding: Option<u64>,
    queued: Option<u64>,
}

impl GroupRequests {
    fn queue(&mut self, request: Option<u64>) {
        if request > self.outstanding {
            self.queued = self.queued.max(request);
        }
    }

    fn sent(&mut self, request: u64) {
        self.outstanding = Some(request);
        if self.queued <= self.outstanding {
            self.queued = None;
        }
    }
}

struct PendingUpdate {
    change: UpstreamUpdate,
    // Assigned by the session only after send_request_update commits.
    id: Option<RequestId>,
    deadline: Deadline,
}

struct Snapshot {
    largest: Option<Location>,
    properties: Properties,
    summary: TrackPropertySummary,
    settings: SubscriptionSettings,
    groups: GroupRequests,
    updating: Option<PendingUpdate>,
}

impl Snapshot {
    fn new(
        largest: Option<Location>,
        properties: Properties,
        settings: SubscriptionSettings,
    ) -> Result<Self, Code> {
        let summary = TrackPropertySummary::parse(&properties).map_err(|_| Code::MalformedTrack)?;
        if summary.malformed {
            return Err(Code::MalformedTrack);
        }
        if !summary.mandatory_types.is_empty() {
            return Err(Code::UnsupportedExtension);
        }
        Ok(Self {
            largest,
            properties,
            summary,
            settings,
            groups: GroupRequests::default(),
            updating: None,
        })
    }

    fn unrestricted(&self) -> bool {
        !self.settings.paused && self.settings.filter == LocationFilter::None
    }

    fn observe_largest(&mut self, at: Location) {
        if self.largest.is_none_or(|old| at.group > old.group) {
            self.groups.outstanding = None;
            // A now-stale upgrade must not mask a fresh zero while the
            // response to our previous REQUEST_UPDATE is still in flight.
            self.groups.queued = self.groups.queued.filter(|&n| n == 0 || n > at.group.0);
        }
        self.largest = self.largest.max(Some(at));
    }

    fn next_update(&mut self) -> Option<UpstreamUpdate> {
        if self.updating.is_some() {
            return None;
        }
        let group = self.groups.queued.take().filter(|&n| {
            self.summary.dynamic_groups && (n == 0 || self.largest.is_none_or(|at| n > at.group.0))
        });
        let change = if self.unrestricted() {
            UpstreamUpdate::NewGroup(group?)
        } else {
            UpstreamUpdate::Resume(group)
        };
        self.updating = Some(PendingUpdate {
            change,
            id: None,
            deadline: Deadline::now() + TIMEOUT,
        });
        Some(change)
    }
}

impl Source {
    pub(super) fn established(&self) -> bool {
        matches!(self.phase, SourcePhase::Established(_))
    }

    fn usable(&self) -> Option<&Snapshot> {
        match &self.phase {
            SourcePhase::Established(snapshot) if snapshot.unrestricted() => Some(snapshot),
            _ => None,
        }
    }
}

pub(super) struct Reader {
    pub(super) track: FullTrackName,
    pub(super) watch: Option<Key>,
    pub(super) settings: SubscriptionSettings,
    pub(super) grant: Grant,
    priority: SubscriberPriority,
    include_properties: bool,
    explicit_order: bool,
    fill: Option<Fill>,
    phase: ReaderPhase,
    streams: Outputs,
    delivery: DeliveryTimeouts,
}

enum ReaderPhase {
    Waiting {
        deadline: Deadline,
        rendezvous: bool,
        new_group: Option<u64>,
    },
    Offered {
        deadline: Deadline,
        largest: Option<Location>,
        handoff: Handoff,
    },
    Active(SubscriptionRange),
}

#[derive(Clone, Copy)]
struct Fill {
    settings: FillSettings,
    priority: SubscriberPriority,
    timeout: Option<Duration>,
}

fn priority(params: &[Param]) -> Option<SubscriberPriority> {
    params.iter().find_map(|param| match param {
        Param::SubscriberPriority(value) => Some(*value),
        _ => None,
    })
}

fn new_group(params: &[Param]) -> Option<u64> {
    params.iter().find_map(|param| match param {
        Param::NewGroupRequest(value) => Some(*value),
        _ => None,
    })
}

fn fill(
    settings: SubscriptionSettings,
    priority_default: SubscriberPriority,
    params: &[Param],
) -> Option<Fill> {
    let nested = params.iter().find_map(|p| match p {
        Param::FillParameters(nested) => Some(nested.as_slice()),
        _ => None,
    })?;
    Some(Fill {
        settings: settings.fill(Some(nested))?,
        priority: priority(nested).unwrap_or(priority_default),
        timeout: nested.iter().find_map(|p| match p {
            Param::FillTimeout(d) => Some(*d),
            _ => None,
        }),
    })
}

impl Reader {
    fn new(track: FullTrackName, grant: Grant, params: &[Param], phase: ReaderPhase) -> Self {
        let settings = SubscriptionSettings::from_parameters(params);
        let priority = priority(params).unwrap_or_default();
        Self {
            track,
            watch: None,
            grant,
            priority,
            settings,
            phase,
            streams: Outputs::default(),
            delivery: DeliveryTimeouts::default().updated(params),
            include_properties: !params
                .iter()
                .any(|p| matches!(p, Param::IncludeProperties(false))),
            explicit_order: params.iter().any(|p| matches!(p, Param::GroupOrder(_))),
            fill: fill(settings, priority, params),
        }
    }

    pub(super) fn offer(watch: Key, track: FullTrackName, grant: Grant, params: &[Param]) -> Self {
        let largest = params.iter().find_map(|p| match p {
            Param::LargestObject(at) => Some(*at),
            _ => None,
        });
        let mut reader = Self::new(
            track,
            grant,
            params,
            ReaderPhase::Offered {
                deadline: Deadline::now() + TIMEOUT,
                largest,
                handoff: Handoff::default(),
            },
        );
        reader.watch = Some(watch);
        reader
    }

    pub(super) fn waiting(&self) -> bool {
        matches!(self.phase, ReaderPhase::Waiting { .. })
    }

    pub(super) fn established(&self) -> bool {
        matches!(self.phase, ReaderPhase::Active(_))
    }
}

pub(super) struct Track {
    pub(super) generation: Uuid,
    pub(super) cache: Cache,
    streams: Inputs,
    // A filtered downstream may miss the original first object. Retain
    // its overrides independently of cache eviction until the last input.
    delivery: HashMap<Subgroup, DeliveryTimeouts>,
}

impl Default for Track {
    fn default() -> Self {
        Self {
            generation: Uuid::new_v4(),
            cache: Cache::default(),
            streams: Inputs::default(),
            delivery: HashMap::new(),
        }
    }
}

impl Router {
    pub(super) fn snapshot(
        &self,
        peer: PeerId,
        track: &FullTrackName,
    ) -> Option<(Option<Location>, Properties)> {
        self.snapshot_for(SourceScope::External(peer), track)
    }

    pub(super) fn snapshot_for(
        &self,
        scope: SourceScope,
        track: &FullTrackName,
    ) -> Option<(Option<Location>, Properties)> {
        let mut sources = self.sources.iter().filter_map(|(key, source)| {
            if !scope.includes(*key) || source.track != *track || source.grant.is_expired() {
                return None;
            }
            source.usable().map(|state| (key.peer, key.id.0, state))
        });
        let first = sources.next()?;
        let (largest, best) = sources.fold((first.2.largest, first), |(largest, best), next| {
            let largest = largest.max(next.2.largest);
            let best = if (next.0, next.1) < (best.0, best.1) {
                next
            } else {
                best
            };
            (largest, best)
        });
        // Historical proofs can outlive a source, and can include a
        // publication from this very peer. Only eligible upstreams count.
        Some((largest, best.2.properties.clone()))
    }

    pub(super) fn publisher_key(&self, scope: SourceScope, track: &FullTrackName) -> Option<Key> {
        let peer = scope.peer();
        let source = self
            .sources
            .iter()
            .filter(|(key, source)| {
                scope.includes(**key)
                    && source.track == *track
                    && source.established()
                    && !source.grant.is_expired()
            })
            .map(|(key, _)| *key)
            .min_by_key(|key| (key.peer == peer, key.peer, key.id));
        // Only a remote publisher can supply missing objects on a cache miss.
        if source.is_some_and(|key| key.peer != peer) {
            return source;
        }
        self.namespaces
            .iter()
            .filter(|(key, p)| {
                key.peer != peer
                    && track.namespace.starts_with_prefix(&p.namespace)
                    && !p.grant.is_expired()
                    && self.publisher_grant(**key, track).is_some()
            })
            .map(|(key, _)| *key)
            .min_by_key(|key| (key.peer, key.id))
            .or(source)
    }

    pub(super) fn subscribe(&mut self, key: Key, request: SubscribeRequest, grant: Grant) {
        if !self.reader_capacity(key.peer) {
            return self.reject(key, None, Code::ExcessiveLoad, "subscription limit reached");
        }
        let timeout = request
            .parameters
            .iter()
            .find_map(|p| match p {
                Param::RendezvousTimeout(value) => Some((*value).min(TIMEOUT)),
                _ => None,
            })
            .unwrap_or_default();
        let rendezvous = !timeout.is_zero();
        let scope = SourceScope::Subscriber(key);
        if !rendezvous
            && self.publisher_key(scope, &request.track).is_none()
            && !self
                .sources
                .iter()
                .any(|(k, s)| scope.includes(*k) && s.track == request.track)
        {
            return self.reject(key, None, Code::DoesNotExist, "no matching publisher");
        }
        let name = request.track;
        // A second publisher can be behind the largest group already known
        // for this track. Do not ask that publisher for a stale group either.
        let new_group = new_group(&request.parameters).filter(|&group| {
            group == 0
                || !self.sources.iter().any(|(key, source)| {
                    scope.includes(*key)
                        && source.track == name
                        && !source.grant.is_expired()
                        && source
                            .usable()
                            .and_then(|state| state.largest)
                            .is_some_and(|at| at.group.0 >= group)
                })
        });
        let phase = ReaderPhase::Waiting {
            deadline: Deadline::now() + if rendezvous { timeout } else { TIMEOUT },
            rendezvous,
            new_group,
        };
        self.readers.insert(
            key,
            Reader::new(name.clone(), grant, &request.parameters, phase),
        );
        self.connect(&name);
        self.accept_waiting(&name);
    }

    fn accept_waiting(&mut self, track: &FullTrackName) {
        let keys: Vec<_> = self
            .readers
            .iter()
            .filter_map(|(&key, reader)| {
                (reader.track == *track && matches!(reader.phase, ReaderPhase::Waiting { .. }))
                    .then_some(key)
            })
            .collect();
        for key in keys {
            let Some((largest, mut properties)) =
                self.snapshot_for(SourceScope::Subscriber(key), track)
            else {
                continue;
            };
            let reader = self.readers.get_mut(&key).expect("waiting reader");
            if !reader.explicit_order
                && let Ok(summary) = TrackPropertySummary::parse(&properties)
            {
                reader.settings.order = summary.default_group_order;
            }
            if !reader.include_properties {
                properties.clear();
            }
            reader.phase =
                ReaderPhase::Active(SubscriptionRange::new(reader.settings.filter, largest));
            let fill = reader.fill.take();
            let expiry = reader.grant.expires_at;
            self.send_until(
                key.peer,
                Action::Subscribe(key.id, track.clone(), largest, properties),
                expiry,
            );
            self.start_fill(key, key, fill, largest);
        }
    }

    pub(super) fn offer_accepted(&mut self, key: Key) {
        let Some(reader) = self.readers.get_mut(&key) else {
            return;
        };
        let ReaderPhase::Offered {
            largest,
            deadline,
            ref mut handoff,
        } = reader.phase
        else {
            return;
        };
        if reader.grant.is_expired() {
            return self.remove_reader(key, Done::ExpiredAuthToken);
        }
        if Deadline::now() >= deadline {
            return self.remove_reader(key, Done::Expired);
        }
        let pending = std::mem::take(handoff);
        reader.phase = ReaderPhase::Active(SubscriptionRange::new(reader.settings.filter, largest));
        let fill = reader.fill.take();
        let name = reader.track.clone();
        self.start_fill(key, key, fill, largest);
        if !self
            .peers
            .get(&key.peer)
            .is_some_and(|peer| pending.deliver(peer, key.id))
        {
            return self.remove_reader(key, Done::ExcessiveLoad);
        }
        self.connect(&name);
    }

    fn start_fill(&mut self, key: Key, parent: Key, fill: Option<Fill>, largest: Option<Location>) {
        if let Some(fill) = fill
            && let Some((start, end)) = SubscriptionRange::fill(fill.settings.filter, largest)
        {
            let frozen = FillSettings {
                filter: LocationFilter::AbsoluteRange { start, end },
                ..fill.settings
            };
            self.fill(key, parent, frozen, fill.priority, fill.timeout);
        }
    }

    pub(super) fn update(&mut self, parent: Key, update: RequestUpdateMessage, grant: Grant) {
        let Some(reader) = self.readers.get(&parent) else {
            return;
        };
        let key = Key {
            peer: parent.peer,
            id: update.request_id,
        };
        let Some((largest, _)) = self.snapshot_for(SourceScope::Subscriber(parent), &reader.track)
        else {
            self.reject(
                key,
                Some(parent),
                Code::Unavailable,
                "no established source",
            );
            return self.retire(parent, Done::UpdateFailed);
        };
        let reader = self.readers.get_mut(&parent).expect("current request");
        let ReaderPhase::Active(range) = &mut reader.phase else {
            return;
        };
        reader.grant = grant;
        reader.priority = priority(&update.parameters).unwrap_or(reader.priority);
        reader.settings = reader.settings.updated(&update);
        reader.delivery = reader.delivery.updated(&update.parameters);
        if update
            .parameters
            .iter()
            .any(|p| matches!(p, Param::LocationFilter(_)))
        {
            *range = SubscriptionRange::new(reader.settings.filter, largest);
        }
        let fill = fill(reader.settings, reader.priority, &update.parameters);
        let expiry = reader.grant.expires_at;
        let request_group = new_group(&update.parameters)
            .filter(|&n| n == 0 || largest.is_none_or(|at| n > at.group.0))
            .map(|group| (reader.track.clone(), group));
        self.send_until(
            parent.peer,
            Action::Update(parent.id, key.id, largest),
            expiry,
        );
        self.start_fill(key, parent, fill, largest);
        if let Some((track, group)) = request_group {
            self.connect_with_request(&track, Some((parent, group)));
        }
    }

    pub(super) fn receive(&mut self, key: Key, event: ObjectEvent) {
        let Some(source) = self.sources.get_mut(&key) else {
            return;
        };
        let SourcePhase::Established(state) = &mut source.phase else {
            return;
        };
        let name = source.track.clone();
        let Some(track) = self.tracks.get_mut(&name) else {
            return;
        };
        let limit = state.summary.max_cache_duration;
        let now = Instant::now();
        let (forward, properties) = match track.cache.inspect(&event, None, limit, now) {
            Ok(forward) => forward,
            Err(_) => return self.malformed(&name),
        };
        match event {
            ObjectEvent::Started { location } => state.observe_largest(location),
            ObjectEvent::Live {
                object,
                stream_id,
                header_received_at,
                received_at,
            } => {
                if object.status == moq_formats::transport::data_streams::ObjectStatus::Normal {
                    state.observe_largest(object.location);
                }
                // Even a duplicate advances its own upstream predecessor. It
                // never takes ownership of a reader's current output stream.
                let mut publisher = DeliveryTimeouts::from_track(&state.summary);
                let segment = match (object.delivery, stream_id) {
                    (
                        ObjectDelivery::Subgroup {
                            id,
                            end_of_group_on_fin,
                            first_object,
                        },
                        Some(sid),
                    ) => {
                        let Some(segment) = track.streams.observe(
                            (key, sid),
                            (object.location.group, id),
                            object.location.object,
                            end_of_group_on_fin,
                        ) else {
                            return self.stop_source(
                                key,
                                Reset::ExcessiveLoad,
                                Done::ExcessiveLoad,
                            );
                        };
                        let group = (object.location.group, id);
                        if first_object {
                            publisher = publisher.with_first_object(&properties);
                            track.delivery.insert(group, publisher);
                        } else {
                            publisher = *track.delivery.entry(group).or_insert(publisher);
                        }
                        Some(segment)
                    }
                    (ObjectDelivery::Datagram { .. }, None) => None,
                    _ => return self.stop_source(key, Reset::InternalError, Done::InternalError),
                };
                if !forward {
                    return;
                }
                // Cache duration starts at the first byte, independently of
                // header completion and the reader's delivery deadlines.
                let start_by = limit.and_then(|duration| received_at.checked_add(duration));
                let stale = start_by.is_some_and(|end| end <= now);
                self.distribute(&name, Some(key), |reader, range| {
                    let plan = match segment {
                        Some(segment) => {
                            reader
                                .streams
                                .route(segment, range, stale || reader.settings.paused)
                        }
                        None => (!stale
                            && !reader.settings.paused
                            && range.permits(object.location, object.location))
                        .then_some(Forward::Send),
                    };
                    let send = || {
                        Live::Object(
                            object.clone(),
                            reader.priority,
                            reader.settings.order,
                            reader.grant.expires_at,
                            ForwardingDeadlines {
                                start_by,
                                finish_by: publisher.limited_by(reader.delivery).object_deadline(
                                    header_received_at,
                                    matches!(object.delivery, ObjectDelivery::Datagram { .. }),
                                ),
                            },
                        )
                    };
                    let reset = |group| {
                        Live::Boundary(
                            group,
                            None,
                            Some(if stale {
                                Reset::DeliveryTimeout
                            } else {
                                Reset::Cancelled
                            }),
                        )
                    };
                    match plan {
                        Some(Forward::Send) => [Some(send()), None],
                        Some(Forward::Restart(group)) => [Some(reset(group)), Some(send())],
                        Some(Forward::Interrupt(group)) => [Some(reset(group)), None],
                        None => [None, None],
                    }
                });
                self.limit_cache(&name);
            }
            ObjectEvent::SubgroupEnded {
                stream_id,
                received_at,
                last,
                reset,
                ..
            } => self.end_stream(&name, (key, stream_id), Some(last), reset, received_at),
            ObjectEvent::Fetched { .. } | ObjectEvent::MalformedTrack => {}
        }
    }

    fn end_stream(
        &mut self,
        name: &FullTrackName,
        origin: Origin,
        reported_last: Option<ObjectId>,
        reset: Option<Reset>,
        received_at: Instant,
    ) {
        let Some((group, last, final_input)) = self
            .tracks
            .get_mut(name)
            .and_then(|track| track.streams.remove(origin))
        else {
            return;
        };
        // A source-side filter can exclude the final object before it ever
        // reaches the router. Only the wire boundary knows the actual tail.
        let last = reported_last.unwrap_or(last);
        let publisher = self.tracks.get_mut(name).and_then(|track| {
            if final_input {
                track.delivery.remove(&group)
            } else {
                track.delivery.get(&group).copied()
            }
        });
        self.distribute(name, None, |reader, _| {
            let close = reader.streams.end(origin, group, last, reset, final_input);
            let finish = || {
                let deadline = publisher.and_then(|timeouts| {
                    timeouts
                        .limited_by(reader.delivery)
                        .subgroup_deadline(received_at)
                });
                Live::Boundary(group, deadline, None)
            };
            match close {
                Some(Close::Finish) => [Some(finish()), None],
                Some(Close::Reset(code)) => [Some(Live::Boundary(group, None, Some(code))), None],
                // RESET retires the stream. The actual upstream FIN also
                // releases the STOP_SENDING marker for this group.
                Some(Close::ResetThenRelease) => [
                    Some(Live::Boundary(group, None, Some(Reset::Cancelled))),
                    Some(finish()),
                ],
                None => [None, None],
            }
        });
    }

    pub(super) fn limit_cache(&mut self, current: &FullTrackName) {
        const TOTAL: usize = 64 * 1024 * 1024;
        let mut retained = self
            .tracks
            .values()
            .map(|track| track.cache.retained_bytes())
            .sum::<usize>();
        if retained <= TOTAL {
            return;
        }
        for (name, track) in &mut self.tracks {
            if name == current {
                continue;
            }
            retained -= track.cache.retained_bytes();
            track.cache.evict_objects();
            retained += track.cache.retained_bytes();
            if retained <= TOTAL {
                break;
            }
        }
    }
}
