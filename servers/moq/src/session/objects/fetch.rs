//! Standalone FETCHes, subscription fills, and one-shot TRACK_STATUS queries.
//! All maps use downstream request IDs. An upstream ID is meaningful only
//! after the publishing session acknowledges the corresponding open ticket.
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use history::{Coverage, Extent, FetchResult, PendingFetch};
use moq_formats::transport::messages::{FetchRequest, TrackStatusRequest};
use moq_proto::moqt_engine::FetchDeadlines;
use routes::SourceScope;

const MAX_HISTORY: usize = 16;
const MAX_LOOKUPS: usize = 128;

struct Route {
    publisher: Key,
    upstream: Option<Key>,
    expiry: Option<Deadline>,
    deadline: Deadline,
}

impl Route {
    fn new(publisher: Key, expiry: Option<Deadline>, timeout: Option<Duration>) -> Self {
        let budget = timeout.unwrap_or(TIMEOUT).min(TIMEOUT);
        let until = Deadline::now() + budget;
        Self {
            publisher,
            upstream: None,
            expiry,
            deadline: expiry.map_or(until, |end| end.min(until)),
        }
    }

    fn expired(&self, now: Deadline) -> bool {
        self.expiry.is_some_and(|end| end <= now)
    }
}

pub(super) struct Lookup {
    track: FullTrackName,
    route: Route,
    include: bool,
}

impl Lookup {
    pub(super) fn deadline(&self) -> Deadline {
        self.route.deadline
    }
    pub(super) fn upstream(&self) -> Option<Key> {
        self.route.upstream
    }
}

struct Merge {
    current: Extent,
    coverage: Coverage,
}

struct Window {
    extent: Extent,
    // Retain the publication's actual bound even when this request stops
    // earlier, so an upstream terminal marker cannot contradict it.
    largest: Option<Location>,
    properties: Properties,
    merge: Option<Merge>,
}

impl Window {
    fn response_largest(&self) -> Option<Location> {
        self.largest.filter(|at| *at <= self.extent.end)
    }
}

pub(super) struct History {
    pub(super) track: FullTrackName,
    pub(super) parent: Option<Key>,
    // Frozen before opening any upstream request. A new live publication
    // cannot claim an older generation or a namespace-only response.
    generation: Option<Uuid>,
    route: Route,
    window: Option<Window>,
    order: GroupOrder,
    include: bool,
    priority: SubscriberPriority,
    pending: PendingFetch,
}

impl History {
    pub(super) fn deadline(&self) -> Deadline {
        self.route.deadline
    }
    pub(super) fn upstream(&self) -> Option<Key> {
        self.route.upstream
    }

    fn receive(&mut self, event: Event) -> Result<Option<FetchResult>, Code> {
        match event {
            Event::FetchAccepted {
                group_order,
                mut largest_object,
                track_properties,
                ..
            } if group_order == self.order => {
                // A live publisher may have advanced past the frozen end.
                // Another source may also lag behind it. Never label such
                // an uncovered suffix as implicitly non-existent.
                if let Some(window) = &self.window
                    && let Some(merge) = &window.merge
                {
                    if largest_object.is_some_and(|last| last < merge.current.start) {
                        return Err(Code::Unavailable);
                    }
                    if let Some(bound) = window.largest.filter(|at| *at <= merge.current.end) {
                        largest_object = Some(largest_object.map_or(bound, |last| bound.min(last)));
                    }
                }
                self.pending.accepted(largest_object, track_properties)
            }
            Event::Object {
                event:
                    ObjectEvent::Fetched {
                        record,
                        raw_properties,
                        received_at,
                    },
                ..
            } => self.pending.received(record, raw_properties, received_at),
            Event::FetchStreamFinished { .. } => self.pending.finished(Instant::now()),
            Event::RequestRejected { error_code, .. } => Err(error_code),
            _ => Err(Code::MalformedTrack),
        }
    }
}

struct Selection {
    track: FullTrackName,
    filter: LocationFilter,
    order: GroupOrder,
    priority: SubscriberPriority,
    timeout: Option<Duration>,
    include: bool,
}

type Batch = Result<FetchResult, Code>;

/// Namespace-only replies have no cache generation. Tie those replies to
/// the exact publishing request and full name, never to a future publisher.
#[derive(PartialEq, Eq)]
enum Origin {
    Generation(Uuid),
    Namespace(Key, FullTrackName),
}

/// The router holds only a weak reference while the queue or session owns
/// the request. Invalidation also reaches a reply not yet taken from the FIFO.
pub(super) struct Flight {
    origin: Origin,
    malformed: AtomicBool,
}

pub(super) struct Reply {
    id: RequestId,
    flight: Arc<Flight>,
    fill: bool,
    order: GroupOrder,
    expiry: Option<Deadline>,
    data: FetchResult,
}

impl Reply {
    pub(super) fn bytes(&self) -> usize {
        let name = match &self.flight.origin {
            Origin::Generation(_) => 0,
            Origin::Namespace(_, track) => track.encoded_len(),
        };
        size_of::<Self>() + size_of::<Flight>() - size_of::<FetchResult>()
            + name
            + self.data.retained_bytes()
    }

    pub(super) fn deliver(self, engine: &mut Engine) -> Option<(RequestId, Arc<Flight>)> {
        if self.flight.malformed.load(Ordering::Acquire) {
            if self.fill {
                engine.fail_malformed_fetch(self.id);
            } else {
                engine.reject_request(self.id, Code::MalformedTrack, "malformed track");
            }
            return None;
        }
        let now = Instant::now();
        let result = if self.expiry.is_some_and(|end| end <= Deadline::now()) {
            Err(Code::ExpiredAuthToken)
        } else {
            self.data.into_fresh(now).map(|mut data| {
                data.compact();
                data
            })
        };
        let sent = match result {
            Ok(data) => {
                let deadlines = FetchDeadlines {
                    start_by: data.start_deadlines(),
                    fin_by: data.fin_deadline(),
                };
                if self.fill {
                    engine.fulfill_object_fill(self.id, self.order, &data.records, deadlines)
                } else {
                    engine.accept_object_fetch(
                        self.id,
                        self.order,
                        data.largest,
                        data.track_properties,
                        &data.records,
                        deadlines,
                    )
                }
            }
            Err(_) if self.fill => {
                engine.abort_fill(self.id);
                false
            }
            Err(code) => {
                engine.reject_request(self.id, code, "historical delivery unavailable");
                false
            }
        };
        sent.then_some((self.id, self.flight))
    }
}

impl Router {
    fn history_route(
        &self,
        scope: SourceScope,
        track: &FullTrackName,
        grant: &Grant,
        timeout: Option<Duration>,
    ) -> Result<Route, Code> {
        let publisher = self.publisher_key(scope, track).ok_or(Code::DoesNotExist)?;
        let origin = self
            .publisher_grant(publisher, track)
            .ok_or(Code::Unavailable)?;
        let expiry = grant.expires_at.into_iter().chain(origin.expires_at).min();
        let route = Route::new(publisher, expiry, timeout);
        if route.expired(Deadline::now()) {
            return Err(Code::ExpiredAuthToken);
        }
        Ok(route)
    }

    pub(super) fn status(&mut self, key: Key, request: TrackStatusRequest, grant: Grant) {
        let route = match self.history_route(
            SourceScope::External(key.peer),
            &request.track,
            &grant,
            None,
        ) {
            Ok(route) => route,
            Err(code) => return self.reject(key, None, code, "track status unavailable"),
        };
        let include = request.include_properties();
        let track = request.track;
        if let Some((largest, properties)) = self.snapshot(key.peer, &track) {
            self.send_status(key, largest, properties, include, route.expiry);
        } else if self.lookups.len() >= MAX_LOOKUPS
            || !self.start(
                route.publisher.peer,
                Purpose::Status(key),
                Start::Status(track.clone(), route.deadline),
            )
        {
            self.reject(key, None, Code::ExcessiveLoad, "track status busy");
        } else {
            self.lookups.insert(
                key,
                Lookup {
                    track,
                    route,
                    include,
                },
            );
        }
    }

    fn send_status(
        &self,
        key: Key,
        largest: Option<Location>,
        properties: Properties,
        include: bool,
        expiry: Option<Deadline>,
    ) {
        let properties = if include { properties } else { Vec::new() };
        self.send(
            key.peer,
            Action::Status(key.id, largest, properties, expiry),
        );
    }

    pub(super) fn fetch(&mut self, key: Key, request: FetchRequest, grant: Grant) {
        let selection = Selection {
            filter: request.filter(),
            order: request.group_order(),
            priority: request.subscriber_priority(),
            include: request.include_properties(),
            timeout: request
                .parameters
                .iter()
                .find_map(|parameter| match parameter {
                    Param::FillTimeout(timeout) => Some(*timeout),
                    _ => None,
                }),
            track: request.track,
        };
        self.begin_history(key, None, selection, &grant);
    }

    pub(super) fn fill(
        &mut self,
        key: Key,
        parent: Key,
        settings: FillSettings,
        timeout: Option<Duration>,
    ) {
        let Some(reader) = self.readers.get(&parent) else {
            return;
        };
        let grant = reader.grant.clone();
        let selection = Selection {
            track: reader.track.clone(),
            filter: settings.filter,
            order: settings.order,
            priority: settings.priority,
            timeout,
            include: false,
        };
        self.begin_history(key, Some(parent), selection, &grant);
    }

    fn begin_history(
        &mut self,
        key: Key,
        parent: Option<Key>,
        selection: Selection,
        grant: &Grant,
    ) {
        let Selection {
            track,
            filter,
            order,
            priority,
            timeout,
            include,
        } = selection;
        let scope = parent.map_or(SourceScope::External(key.peer), SourceScope::Subscriber);
        let route = match self.history_route(scope, &track, grant, timeout) {
            Ok(route) => route,
            Err(code) => return self.history_error(key, parent, code),
        };
        let frozen = self.snapshot_for(scope, &track);
        let generation = frozen
            .as_ref()
            .and_then(|_| self.tracks.get(&track))
            .map(|t| t.generation);
        let window = if let Some((latest, properties)) = frozen {
            let Some((start, end)) = SubscriptionRange::fetch(filter, latest) else {
                return self.history_error(key, parent, Code::InvalidRange);
            };
            let extent = Extent { start, end };
            Some(Window {
                extent,
                largest: latest,
                properties,
                merge: generation.map(|_| Merge {
                    current: extent,
                    coverage: Coverage::new(extent),
                }),
            })
        } else {
            // A namespace announcement has no live snapshot. Only a finite
            // request can describe an unavailable range without an upstream OK.
            SubscriptionRange::fetch(filter, SubscriptionRange::new(filter, None).end()).map(
                |(start, end)| Window {
                    extent: Extent { start, end },
                    largest: None,
                    properties: Vec::new(),
                    merge: None,
                },
            )
        };
        let filter = window
            .as_ref()
            .map_or(filter, |w| LocationFilter::AbsoluteRange {
                start: w.extent.start,
                end: w.extent.end,
            });
        let history = History {
            track,
            parent,
            generation,
            route,
            window,
            order,
            include,
            priority,
            pending: PendingFetch::new(filter, order),
        };
        if history.generation.is_some() {
            self.complete_history(key, history, None, None);
        } else if history.route.publisher.peer == key.peer {
            self.history_error(key, parent, Code::Unavailable);
        } else {
            self.issue_history(key, history, filter);
        }
    }

    fn issue_history(&mut self, key: Key, history: History, filter: LocationFilter) {
        if history.deadline() <= Deadline::now() {
            return self.interrupt_history(key, history, Code::Timeout);
        }
        if self.history.len() >= MAX_HISTORY {
            return self.history_error(key, history.parent, Code::ExcessiveLoad);
        }
        let start = Start::Fetch(
            history.track.clone(),
            filter,
            history.priority,
            history.order,
            history.deadline(),
        );
        if self.start(history.route.publisher.peer, Purpose::Fetch(key), start) {
            self.history.insert(key, history);
        } else {
            self.interrupt_history(key, history, Code::Unavailable);
        }
    }

    fn history_error(&self, key: Key, parent: Option<Key>, code: Code) {
        if parent.is_some() {
            let action = if code == Code::MalformedTrack {
                Action::MalformedFetches(Box::new([key.id]))
            } else {
                Action::AbortFill(key.id)
            };
            self.send(key.peer, action);
        } else {
            self.reject(key, None, code, "historical delivery unavailable");
        }
    }

    fn send_history(&mut self, key: Key, history: &History, result: Batch) {
        let mut data = match result {
            Ok(data) => data,
            Err(error) => return self.history_error(key, history.parent, error),
        };
        if !history.include {
            data.track_properties = Vec::new();
        }
        let Some(peer) = self.peers.get_mut(&key.peer) else {
            return;
        };
        let origin = if let Some(generation) = history.generation {
            Origin::Generation(generation)
        } else {
            Origin::Namespace(history.route.publisher, history.track.clone())
        };
        let flight = Arc::new(Flight {
            origin,
            malformed: AtomicBool::new(false),
        });
        peer.history_flights.retain(|_, f| f.strong_count() != 0);
        peer.history_flights.insert(key.id, Arc::downgrade(&flight));
        self.send(
            key.peer,
            Action::History(Box::new(Reply {
                id: key.id,
                flight,
                fill: history.parent.is_some(),
                order: history.order,
                expiry: history.route.expiry,
                data,
            })),
        );
    }

    pub(super) fn history_started(&mut self, key: Key, upstream: Option<Key>) {
        let route = self
            .history
            .get_mut(&key)
            .map(|item| &mut item.route)
            .or_else(|| self.lookups.get_mut(&key).map(|item| &mut item.route));
        match (route, upstream) {
            (Some(route), Some(opened))
                if opened.peer == route.publisher.peer && route.upstream.is_none() =>
            {
                route.upstream = Some(opened);
                if route.deadline <= Deadline::now() {
                    self.fail_history(key, Code::Timeout);
                }
            }
            (_, Some(stale)) => self.cancel_origin(Some(stale)),
            (Some(route), None) if route.deadline <= Deadline::now() => {
                self.fail_history(key, Code::Timeout)
            }
            (_, None) => self.fail_history(key, Code::Unavailable),
        }
    }

    fn cancel_origin(&self, upstream: Option<Key>) {
        if let Some(key) = upstream {
            self.send(key.peer, Action::Cancel(key.id, Reset::Cancelled));
        }
    }

    pub(super) fn history_goaway(&mut self, upstream: Key) {
        let Some((&caller, route)) = self
            .history
            .iter_mut()
            .map(|(key, item)| (key, &mut item.route))
            .chain(
                self.lookups
                    .iter_mut()
                    .map(|(key, item)| (key, &mut item.route)),
            )
            .find(|(_, route)| route.upstream == Some(upstream))
        else {
            // Cancellation or expiry has already closed this request.
            return;
        };
        // The engine emits no rejection after a local cancellation. Detach
        // first so settling the downstream request never resets it twice.
        route.upstream = None;
        let code = if route.deadline <= Deadline::now() {
            Code::Timeout
        } else {
            Code::GoingAway
        };
        self.send(upstream.peer, Action::Cancel(upstream.id, Reset::GoingAway));
        self.fail_history(caller, code);
    }

    pub(super) fn history_event(&mut self, upstream: Key, event: Event) {
        if let Some(key) = self
            .lookups
            .iter()
            .find_map(|(&key, lookup)| (lookup.upstream() == Some(upstream)).then_some(key))
        {
            let lookup = self.lookups.remove(&key).expect("matched lookup");
            return self.complete_status(key, lookup, event);
        }
        let Some(key) = self
            .history
            .iter()
            .find_map(|(&key, history)| (history.upstream() == Some(upstream)).then_some(key))
        else {
            // Cancellation and expiry can overtake either QUIC stream.
            return;
        };
        let mut history = self.history.remove(&key).expect("matched FETCH");
        if history.deadline() <= Deadline::now() {
            return self.interrupt_history(key, history, Code::Timeout);
        }
        let rejected = matches!(event, Event::RequestRejected { .. });
        match history.receive(event) {
            Ok(None) => {
                self.history.insert(key, history);
            }
            Ok(Some(result)) => self.complete_history(key, history, Some(result), None),
            // A rejected gap is an upstream failure, not a rejection of
            // the authorized downstream request. Only a malformed track
            // invalidates the other objects in its snapshot (§3.2.3).
            Err(code)
                if matches!(code, Code::Unavailable | Code::Timeout | Code::GoingAway)
                    || (rejected
                        && code != Code::MalformedTrack
                        && (history.generation.is_some()
                            || matches!(code, Code::InternalError | Code::ExcessiveLoad))) =>
            {
                self.interrupt_history(key, history, code);
            }
            Err(code) => {
                self.cancel_origin(history.upstream());
                self.history_error(key, history.parent, code);
                if code == Code::MalformedTrack && self.same_origin(&history) {
                    self.malformed_query_source(&history.route, &history.track);
                }
            }
        }
    }

    fn complete_status(&mut self, key: Key, lookup: Lookup, event: Event) {
        let now = Deadline::now();
        let code = if lookup.route.expired(now) {
            Code::ExpiredAuthToken
        } else if lookup.deadline() <= now {
            Code::Timeout
        } else if self
            .publisher_grant(lookup.route.publisher, &lookup.track)
            .is_none()
        {
            Code::Unavailable
        } else {
            match event {
                Event::TrackStatusReceived {
                    largest_object,
                    track_properties,
                    ..
                } => match history::checked_properties(&track_properties) {
                    Ok(_) => {
                        return self.send_status(
                            key,
                            largest_object,
                            track_properties,
                            lookup.include,
                            lookup.route.expiry,
                        );
                    }
                    Err(code) => code,
                },
                Event::RequestRejected { error_code, .. } => error_code,
                _ => Code::MalformedTrack,
            }
        };
        self.reject(key, None, code, "track status unavailable");
        if code == Code::MalformedTrack {
            self.malformed_query_source(&lookup.route, &lookup.track);
        }
    }

    fn malformed_query_source(&mut self, route: &Route, track: &FullTrackName) {
        // A source request belongs to exactly one generation. A namespace
        // announcement can outlive several publications of the same name.
        if self.sources.contains_key(&route.publisher) {
            self.invalidate_track(track, Some(route.publisher.peer));
        } else {
            self.abort_flights(Origin::Namespace(route.publisher, track.clone()));
        }
    }

    fn same_origin(&self, history: &History) -> bool {
        self.publisher_grant(history.route.publisher, &history.track)
            .is_some()
            && history.generation.is_none_or(|generation| {
                self.tracks
                    .get(&history.track)
                    .is_some_and(|track| track.generation == generation)
            })
    }

    // A finite live snapshot has its own coverage, including any local
    // objects racing the upstream request. A namespace-only route has no
    // generation to cache against and forwards its single response as-is.
    fn complete_history(
        &mut self,
        key: Key,
        mut history: History,
        result: Option<FetchResult>,
        interrupted: Option<FetchRangeKind>,
    ) {
        if history.route.expired(Deadline::now()) {
            return self.history_error(key, history.parent, Code::ExpiredAuthToken);
        }
        if !self.same_origin(&history) {
            return self.history_error(key, history.parent, Code::Unavailable);
        }
        let Some(window) = history.window.as_mut().filter(|w| w.merge.is_some()) else {
            return self.send_history(key, &history, result.ok_or(Code::Unavailable));
        };
        let merge = window
            .merge
            .as_mut()
            .expect("live history has a generation");
        let track = self
            .tracks
            .get_mut(&history.track)
            .expect("checked generation");
        let now = Instant::now();
        if let Some(data) = result
            && let Err(code) =
                merge
                    .coverage
                    .include(&mut track.cache, merge.current, history.order, data, now)
        {
            self.history_error(key, history.parent, code);
            if code == Code::MalformedTrack {
                self.malformed(&history.track);
            }
            return;
        }
        let local = track.cache.coverage(window.extent, now);
        self.limit_cache(&history.track);
        if let Err(code) = merge.coverage.refresh(local, now) {
            return self.history_error(key, history.parent, code);
        }
        if window
            .largest
            .is_some_and(|last| merge.coverage.contradicts(last))
        {
            self.history_error(key, history.parent, Code::MalformedTrack);
            return self.malformed(&history.track);
        }
        if interrupted.is_none()
            && history.route.publisher.peer != key.peer
            && let Some(hole) = merge.coverage.missing(history.order)
        {
            merge.current = hole;
            let filter = LocationFilter::AbsoluteRange {
                start: hole.start,
                end: hole.end,
            };
            history.pending = PendingFetch::new(filter, history.order);
            history.route.upstream = None;
            return self.issue_history(key, history, filter);
        }
        let merge = window.merge.take().expect("take completed selection");
        let batch = merge.coverage.finish(
            history.order,
            window.response_largest(),
            std::mem::take(&mut window.properties),
            interrupted.unwrap_or(FetchRangeKind::Unknown),
        );
        self.send_history(key, &history, batch);
    }

    fn interrupt_history(&mut self, key: Key, mut history: History, code: Code) {
        self.cancel_origin(history.upstream());
        if history.route.expired(Deadline::now()) {
            return self.history_error(key, history.parent, Code::ExpiredAuthToken);
        }
        let timed_out = code == Code::Timeout;
        let kind = if timed_out {
            FetchRangeKind::TimedOut
        } else {
            FetchRangeKind::Unknown
        };
        if self.same_origin(&history) {
            let partial = if timed_out {
                history.pending.timed_out()
            } else {
                history.pending.failed()
            };
            match partial {
                Ok(result) => return self.complete_history(key, history, Some(result), Some(kind)),
                Err(Code::Unavailable | Code::Timeout) if history.generation.is_some() => {
                    return self.complete_history(key, history, None, Some(kind));
                }
                Err(Code::Unavailable | Code::Timeout) => {}
                Err(error) => return self.history_error(key, history.parent, error),
            }
        }
        let Some(window) = &history.window else {
            return self.history_error(key, history.parent, code);
        };
        let result = FetchResult::unavailable(
            window.extent.start,
            window.extent.end,
            history.order,
            window.response_largest(),
            window.properties.clone(),
            kind,
        );
        self.send_history(key, &history, result);
    }

    fn fail_history(&mut self, key: Key, code: Code) {
        if let Some(history) = self.history.remove(&key) {
            if code == Code::MalformedTrack {
                self.cancel_origin(history.upstream());
                self.history_error(key, history.parent, code);
            } else {
                self.interrupt_history(key, history, code);
            }
        }
        if let Some(lookup) = self.lookups.remove(&key) {
            self.cancel_origin(lookup.upstream());
            let code = if lookup.route.expired(Deadline::now()) {
                Code::ExpiredAuthToken
            } else {
                code
            };
            self.reject(key, None, code, "track status unavailable");
        }
    }

    pub(super) fn cancel_history(&mut self, key: Key) {
        let keys: Vec<_> = self
            .history
            .iter()
            .filter_map(|(&id, history)| (id == key || history.parent == Some(key)).then_some(id))
            .collect();
        for key in keys {
            if let Some(history) = self.history.remove(&key) {
                self.cancel_origin(history.upstream());
            }
        }
        if let Some(lookup) = self.lookups.remove(&key) {
            self.cancel_origin(lookup.upstream());
        }
    }

    fn history_keys(&self, matches: impl Fn(Key, &FullTrackName, &Route) -> bool) -> Vec<Key> {
        self.history
            .iter()
            .filter_map(|(&key, item)| matches(key, &item.track, &item.route).then_some(key))
            .chain(
                self.lookups.iter().filter_map(|(&key, item)| {
                    matches(key, &item.track, &item.route).then_some(key)
                }),
            )
            .collect()
    }

    pub(super) fn expire_history(&mut self, now: Deadline) {
        for key in self.history_keys(|_, _, route| route.deadline <= now) {
            self.fail_history(key, Code::Timeout);
        }
    }

    fn abort_flights(&mut self, origin: Origin) {
        for peer in self.peers.values_mut() {
            let mut ids = Vec::new();
            peer.history_flights.retain(|&id, weak| {
                let Some(flight) = weak.upgrade() else {
                    return false;
                };
                if flight.origin != origin {
                    return true;
                }
                flight.malformed.store(true, Ordering::Release);
                ids.push(id);
                false
            });
            if !ids.is_empty() {
                // A single slot also covers a stream burst larger than OUTBOX.
                peer.send_until(Action::MalformedFetches(ids.into_boxed_slice()), None);
            }
        }
    }

    pub(super) fn malformed_history(&mut self, track: &FullTrackName) {
        let Some(generation) = self.tracks.get(track).map(|current| current.generation) else {
            return;
        };
        self.abort_flights(Origin::Generation(generation));
        // A forwarded TRACK_STATUS or a namespace-only FETCH can predate
        // this publication. Neither reads from this generation's cache.
        let pending: Vec<_> = self
            .history
            .iter()
            .filter_map(|(&key, history)| (history.generation == Some(generation)).then_some(key))
            .collect();
        for key in pending {
            self.fail_history(key, Code::MalformedTrack);
        }
    }

    pub(super) fn disconnect_history(&mut self, peer: PeerId) {
        for key in
            self.history_keys(|key, _, route| key.peer == peer || route.publisher.peer == peer)
        {
            if key.peer == peer {
                self.cancel_history(key);
            } else {
                self.fail_history(key, Code::Unavailable);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moq_formats::{
        primitives::{GroupId, ObjectId, PublisherPriority},
        transport::{
            data_streams::{FetchObjectRecord, FetchRangeKind::*, FetchStreamState},
            messages::{PublishNamespaceRequest, PublishRequest},
            params::GroupOrder::*,
        },
    };
    use moq_quinn_proto::{Dir, Side, StreamId};
    use tokio_util::bytes::Bytes;

    fn at(group: u64, object: u64) -> Location {
        Location {
            group: GroupId(group),
            object: ObjectId(object),
        }
    }

    fn object(point: Location) -> FetchObjectRecord {
        FetchObjectRecord::Object {
            group_id: point.group,
            object_id: point.object,
            subgroup_id: None,
            publisher_priority: PublisherPriority(14),
            properties: vec![],
            payload: Bytes::from_static(b"sample"),
        }
    }

    fn gap(kind: FetchRangeKind, end: Location) -> FetchObjectRecord {
        FetchObjectRecord::EndOfRange { kind, end }
    }

    fn peers() -> (Router, Session, Session) {
        let mut router = Router::new(
            AdmissionService::local_development(),
            NonZeroUsize::new(3).unwrap(),
        );
        let reader = router.register(([127, 0, 0, 1], 1000).into());
        let publisher = router.register(([127, 0, 0, 1], 1001).into());
        (router, reader, publisher)
    }

    fn key(peer: &Session, id: u64) -> Key {
        Key {
            peer: peer.id,
            id: RequestId(id),
        }
    }

    fn track_name() -> FullTrackName {
        FullTrackName::new(TrackNamespace(vec![Bytes::from_static(b"ns")]), b"name")
    }

    fn opening(source: Key, parent: Option<Key>, expiry: Option<Deadline>) -> History {
        let start = at(1, 0);
        let end = at(1, 1);
        History {
            track: track_name(),
            parent,
            generation: None,
            route: Route::new(source, expiry, None),
            window: Some(Window {
                extent: Extent { start, end },
                largest: None,
                properties: vec![],
                merge: None,
            }),
            order: Ascending,
            include: false,
            priority: SubscriberPriority(32),
            pending: PendingFetch::new(LocationFilter::AbsoluteRange { start, end }, Ascending),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_a_subscription_stops_open_and_late_fill_streams_once() {
        let (mut router, mut reader, mut publisher) = peers();
        let parent = key(&reader, 0);
        let first = key(&reader, 2);
        let late = key(&reader, 4);
        for id in [first, late] {
            router
                .history
                .insert(id, opening(key(&publisher, 0), Some(parent), None));
        }
        router.history_started(first, Some(key(&publisher, 1)));
        router.cancel_history(parent);
        router.history_started(late, Some(key(&publisher, 3)));
        router.cancel_history(parent);
        assert!(router.history.is_empty());
        for expected in [1, 3] {
            assert!(matches!(
                publisher.actions.try_recv().unwrap().value,
                Action::Cancel(RequestId(id), Reset::Cancelled) if id == expected
            ));
        }
        assert!(publisher.actions.try_recv().is_err());
        assert!(reader.actions.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn grant_expiry_wins_over_fetch_timeout_even_during_open() {
        let (mut router, mut reader, mut publisher) = peers();
        let fetch = key(&reader, 2);
        let fill = key(&reader, 4);
        let source = key(&publisher, 0);
        let delay = Duration::from_millis(10);
        let expiry = Some(Deadline::now() + delay);
        router.history.insert(fetch, opening(source, None, expiry));
        router
            .history
            .insert(fill, opening(source, Some(key(&reader, 0)), expiry));
        time::advance(delay).await;
        router.history_started(fetch, Some(key(&publisher, 1)));
        router.expire_history(Deadline::now());
        assert!(router.history.is_empty());
        assert!(matches!(
            publisher.actions.try_recv().unwrap().value,
            Action::Cancel(RequestId(1), Reset::Cancelled)
        ));
        assert!(matches!(
            reader.actions.try_recv().unwrap().value,
            Action::Reject(RequestId(2), None, Code::ExpiredAuthToken, _)
        ));
        assert!(matches!(
            reader.actions.try_recv().unwrap().value,
            Action::AbortFill(RequestId(4))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn late_status_response_cannot_overtake_the_deadline() {
        let (mut router, mut reader, publisher) = peers();
        let request = key(&reader, 0);
        let upstream = key(&publisher, 1);
        let item = opening(key(&publisher, 0), None, None);
        router.lookups.insert(
            request,
            Lookup {
                track: item.track,
                route: item.route,
                include: true,
            },
        );
        router.history_started(request, Some(upstream));
        time::advance(TIMEOUT).await;
        router.history_event(
            upstream,
            Event::TrackStatusReceived {
                request_id: upstream.id,
                largest_object: Some(at(1, 1)),
                track_properties: vec![],
            },
        );
        assert!(router.lookups.is_empty());
        assert!(matches!(
            reader.actions.try_recv().unwrap().value,
            Action::Reject(RequestId(0), None, Code::Timeout, _)
        ));
    }

    async fn admit(router: &mut Router, peer: &Session, event: Event) {
        router.event(peer.id, Box::new(event));
        router.advance().await;
    }

    async fn announced() -> (Router, Session, Session) {
        let (mut router, reader, mut owner) = peers();
        let event = Event::PublishNamespaceRequested {
            stream_id: StreamId::new(Side::Client, Dir::Bi, 0),
            request: PublishNamespaceRequest {
                request_id: RequestId(0),
                namespace: track_name().namespace,
                parameters: vec![],
            },
        };
        admit(&mut router, &owner, event).await;
        assert!(matches!(
            owner.actions.try_recv().unwrap().value,
            Action::Namespace(RequestId(0))
        ));
        (router, reader, owner)
    }

    async fn publish(router: &mut Router, publisher: &mut Session) {
        let event = Event::PublishRequested {
            stream_id: StreamId::new(Side::Client, Dir::Bi, 0),
            request: PublishRequest {
                request_id: RequestId(0),
                track: track_name(),
                track_alias: TrackAlias(8),
                parameters: vec![Param::LargestObject(at(1, 1))],
                track_properties: vec![],
            },
        };
        admit(router, publisher, event).await;
        assert!(matches!(
            publisher.actions.try_recv().unwrap().value,
            Action::Publish(RequestId(0), ..)
        ));
        router.confirmed(key(publisher, 0));
    }

    #[tokio::test]
    async fn self_subscription_fills_from_cache_and_only_fetches_gaps_from_other_peers() {
        use moq_formats::transport::{
            data_streams::ObjectStatus,
            messages::{RequestUpdateMessage, SubscribeRequest},
        };
        use moq_proto::moqt_engine::{ForwardedObject, ObjectDelivery};

        let (mut router, mut local, mut remote) = peers();
        publish(&mut router, &mut local).await;
        let now = Instant::now();
        router.receive(
            key(&local, 0),
            ObjectEvent::Live {
                object: ForwardedObject {
                    location: at(1, 1),
                    delivery: ObjectDelivery::Datagram {
                        end_of_group: false,
                    },
                    publisher_priority: PublisherPriority(14),
                    status: ObjectStatus::Normal,
                    raw_properties: Bytes::new(),
                    payload: Bytes::from_static(b"sample"),
                },
                stream_id: None,
                received_at: now,
                header_received_at: now,
            },
        );
        let fill =
            Param::FillParameters(vec![Param::LocationFilter(LocationFilter::AbsoluteStart {
                start: at(1, 0),
            })]);
        let subscribe = Event::SubscribeRequested {
            stream_id: StreamId::new(Side::Client, Dir::Bi, 1),
            request: SubscribeRequest {
                request_id: RequestId(2),
                track: track_name(),
                parameters: vec![
                    Param::LocationFilter(LocationFilter::NextObject),
                    fill.clone(),
                ],
            },
        };
        admit(&mut router, &local, subscribe).await;
        assert!(matches!(local.actions.try_recv().unwrap().value,
            Action::Subscribe(RequestId(2), _, Some(last), _) if last == at(1, 1)));
        let Action::History(reply) = local.actions.try_recv().unwrap().value else {
            panic!("self-subscription did not receive cached fill");
        };
        assert!(reply.fill && reply.id == RequestId(2));
        assert_eq!(reply.data.largest, Some(at(1, 1)));
        assert_eq!(
            reply.data.records,
            vec![
                (gap(Unknown, at(1, 0)), Bytes::new()),
                (object(at(1, 1)), Bytes::new()),
            ]
        );
        assert!(router.opening.is_empty() && router.history.is_empty());

        publish(&mut router, &mut remote).await;
        let update = Event::SubscriptionUpdated {
            request_id: RequestId(2),
            update: RequestUpdateMessage {
                request_id: RequestId(4),
                parameters: vec![fill],
            },
        };
        admit(&mut router, &local, update).await;
        assert!(matches!(local.actions.try_recv().unwrap().value,
            Action::Update(RequestId(2), RequestId(4), Some(last)) if last == at(1, 1)));
        assert!(local.actions.try_recv().is_err());
        let Action::Start(ticket, Start::Fetch(_, filter, ..)) =
            remote.actions.try_recv().unwrap().value
        else {
            panic!("expected a fill cache miss");
        };
        assert_eq!(
            filter,
            LocationFilter::AbsoluteRange {
                start: at(1, 0),
                end: at(1, 0)
            }
        );
        router.started(remote.id, ticket, Some(RequestId(1)));
        answer_fetch(
            &mut router,
            key(&remote, 1),
            vec![gap(Gone, at(1, 0))],
            None,
        );
        let Action::History(reply) = local.actions.try_recv().unwrap().value else {
            panic!("expected a merged fill");
        };
        assert!(reply.fill && reply.id == RequestId(4));
        assert_eq!(
            reply.data.records,
            [
                (gap(Gone, at(1, 0)), Bytes::new()),
                (object(at(1, 1)), Bytes::new()),
            ]
        );
        router.retire(key(&local, 2), Done::GoingAway);
        assert!(router.history.is_empty());
    }

    async fn start_fetch(router: &mut Router, reader: &Session, owner: &mut Session) {
        request_range(router, reader, 0, at(1, 0), at(1, 1)).await;
        let Action::Start(ticket, Start::Fetch(..)) = owner.actions.try_recv().unwrap().value
        else {
            panic!("expected upstream FETCH")
        };
        router.started(owner.id, ticket, Some(RequestId(1)));
    }

    async fn request_range(
        router: &mut Router,
        reader: &Session,
        id: u64,
        start: Location,
        end: Location,
    ) {
        let event = Event::FetchRequested {
            stream_id: StreamId::new(Side::Client, Dir::Bi, id / 2),
            request: FetchRequest {
                request_id: RequestId(id),
                track: track_name(),
                parameters: vec![Param::LocationFilter(LocationFilter::AbsoluteRange {
                    start,
                    end,
                })],
            },
        };
        admit(router, reader, event).await;
    }

    fn cache_object(router: &mut Router, point: Location) {
        let now = Instant::now();
        router
            .tracks
            .get_mut(&track_name())
            .unwrap()
            .cache
            .observe_fetch(&object(point), &Bytes::new(), now, None, None, now)
            .unwrap();
    }

    fn answer_fetch(
        router: &mut Router,
        upstream: Key,
        records: Vec<FetchObjectRecord>,
        largest: Option<Location>,
    ) {
        let request_id = upstream.id;
        router.history_event(
            upstream,
            Event::FetchAccepted {
                request_id,
                group_order: Ascending,
                largest_object: largest,
                track_properties: vec![],
            },
        );
        for record in records {
            router.history_event(
                upstream,
                Event::Object {
                    request_id,
                    event: ObjectEvent::Fetched {
                        record,
                        raw_properties: Bytes::new(),
                        received_at: Instant::now(),
                    },
                },
            );
        }
        router.history_event(upstream, Event::FetchStreamFinished { request_id });
    }

    #[tokio::test]
    async fn upstream_end_markers_cannot_hide_the_known_largest_object() {
        for marker in [FetchObjectRecord::EndOfGroup, FetchObjectRecord::EndOfTrack] {
            let (mut router, mut reader, mut owner) = peers();
            publish(&mut router, &mut owner).await;
            start_fetch(&mut router, &reader, &mut owner).await;
            answer_fetch(
                &mut router,
                key(&owner, 1),
                vec![object(at(1, 0)), marker],
                Some(at(1, 0)),
            );
            assert!(matches!(
                reader.actions.try_recv().unwrap().value,
                Action::Reject(RequestId(0), None, Code::MalformedTrack, _)
            ));
            assert!(router.tracks.is_empty());
        }
    }

    #[tokio::test]
    async fn a_lagging_source_can_still_supply_the_prefix_before_the_frozen_end() {
        let (mut router, mut reader, mut owner) = peers();
        publish(&mut router, &mut owner).await;
        start_fetch(&mut router, &reader, &mut owner).await;
        answer_fetch(
            &mut router,
            key(&owner, 1),
            vec![object(at(1, 0))],
            Some(at(1, 0)),
        );
        let Action::History(reply) = reader.actions.try_recv().unwrap().value else {
            panic!("expected the upstream prefix and an unknown suffix");
        };
        assert_eq!(reply.data.largest, Some(at(1, 1)));
        assert_eq!(
            reply.data.records,
            [
                (object(at(1, 0)), Bytes::new()),
                (gap(Unknown, at(1, 1)), Bytes::new()),
            ]
        );
        assert!(owner.actions.try_recv().is_err());
    }

    #[tokio::test]
    async fn upstream_gone_never_hides_a_live_cache_hit() {
        for already_cached in [false, true] {
            let (mut router, mut reader, mut owner) = peers();
            publish(&mut router, &mut owner).await;
            if already_cached {
                cache_object(&mut router, at(1, 1));
            }
            start_fetch(&mut router, &reader, &mut owner).await;
            if !already_cached {
                cache_object(&mut router, at(1, 1));
            }
            let end = at(1, u64::from(!already_cached));
            answer_fetch(
                &mut router,
                key(&owner, 1),
                vec![gap(Gone, end)],
                (!already_cached).then_some(end),
            );
            let Action::History(reply) = reader.actions.try_recv().unwrap().value else {
                panic!("expected merged history");
            };
            assert_eq!(reply.data.largest, Some(at(1, 1)));
            assert_eq!(
                reply.data.records,
                vec![
                    (gap(Gone, at(1, 0)), Bytes::new()),
                    (object(at(1, 1)), Bytes::new()),
                ]
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn sparse_fetch_only_opens_unknown_ranges_and_shares_a_single_deadline() {
        for interruption in [None, Some(TimedOut), Some(Unknown)] {
            let (mut router, mut reader, mut owner) = peers();
            publish(&mut router, &mut owner).await;
            for point in [at(0, 1), at(1, 1)] {
                cache_object(&mut router, point);
            }
            let start = at(0, 0);
            let end = at(1, 1);
            request_range(&mut router, &reader, 0, start, end).await;
            let Action::Start(first, Start::Fetch(_, first_hole, _, _, deadline)) =
                owner.actions.try_recv().unwrap().value
            else {
                panic!("first hole not requested")
            };
            assert_eq!(
                first_hole,
                LocationFilter::AbsoluteRange { start, end: start }
            );
            router.started(owner.id, first, Some(RequestId(1)));
            time::advance(TIMEOUT / 2).await;
            answer_fetch(&mut router, key(&owner, 1), vec![gap(Gone, start)], None);
            let Action::Start(second, Start::Fetch(_, second_hole, _, _, same_deadline)) =
                owner.actions.try_recv().unwrap().value
            else {
                panic!("second hole not requested")
            };
            assert_eq!(
                second_hole,
                LocationFilter::AbsoluteRange {
                    start: at(0, 2),
                    end: at(1, 0)
                }
            );
            assert_eq!(same_deadline, deadline);
            assert!(reader.actions.try_recv().is_err());
            router.started(owner.id, second, Some(RequestId(3)));
            if let Some(kind) = interruption {
                let reset = if kind == TimedOut {
                    time::advance(TIMEOUT / 2).await;
                    router.expire_history(Deadline::now());
                    Reset::Cancelled
                } else {
                    // REQUEST_GOAWAY interrupts only this hole. It cannot
                    // invalidate the earlier Gone or either cached object.
                    goaway(&mut router, &owner, 3);
                    Reset::GoingAway
                };
                assert!(matches!(
                    owner.actions.try_recv().unwrap().value,
                    Action::Cancel(RequestId(3), code) if code == reset
                ));
            } else {
                // FIN on a header-only response is authoritative absence.
                answer_fetch(&mut router, key(&owner, 3), vec![], None);
            }
            let Action::History(reply) = reader.actions.try_recv().unwrap().value else {
                panic!("expected one complete downstream response")
            };
            let mut expected = vec![
                (gap(Gone, start), Bytes::new()),
                (object(at(0, 1)), Bytes::new()),
            ];
            if let Some(kind) = interruption {
                expected.push((gap(kind, at(1, 0)), Bytes::new()));
            }
            expected.push((object(end), Bytes::new()));
            assert_eq!(reply.data.records, expected);
            assert!(router.history.is_empty());
            request_range(&mut router, &reader, 2, start, end).await;
            if interruption.is_some() {
                assert!(
                    matches!(owner.actions.try_recv().unwrap().value, Action::Start(_, Start::Fetch(_, retry, ..)) if retry == second_hole)
                );
            } else {
                assert!(
                    owner.actions.try_recv().is_err(),
                    "no upstream fetch for Gone or NonExistent"
                );
                let Action::History(cached) = reader.actions.try_recv().unwrap().value else {
                    panic!("expected cached response")
                };
                assert_eq!(cached.data.records, expected);
            }
        }
    }

    #[tokio::test]
    async fn rejected_upstream_hole_does_not_discard_authorized_local_objects() {
        let (mut router, mut reader, mut owner) = peers();
        publish(&mut router, &mut owner).await;
        cache_object(&mut router, at(1, 1));
        start_fetch(&mut router, &reader, &mut owner).await;
        router.history_event(
            key(&owner, 1),
            Event::RequestRejected {
                request_id: RequestId(1),
                error_code: Code::NotSupported,
                retry_after: None,
                reason_bytes: 0,
            },
        );
        let Action::History(reply) = reader.actions.try_recv().unwrap().value else {
            panic!("expected a partial FETCH response");
        };
        assert_eq!(
            reply.data.records,
            [
                (gap(Unknown, at(1, 0)), Bytes::new()),
                (object(at(1, 1)), Bytes::new()),
            ]
        );
    }

    async fn start_status(
        router: &mut Router,
        reader: &Session,
        owner: &mut Session,
        downstream: u64,
        upstream: u64,
    ) {
        let event = Event::TrackStatusRequested {
            stream_id: StreamId::new(Side::Client, Dir::Bi, downstream / 2),
            request: TrackStatusRequest {
                request_id: RequestId(downstream),
                track: track_name(),
                parameters: vec![],
            },
        };
        admit(router, reader, event).await;
        let Action::Start(ticket, Start::Status(..)) = owner.actions.try_recv().unwrap().value
        else {
            panic!("expected upstream TRACK_STATUS")
        };
        router.started(owner.id, ticket, Some(RequestId(upstream)));
    }

    fn goaway(router: &mut Router, owner: &Session, id: u64) {
        router.event(
            owner.id,
            Box::new(Event::RequestGoaway {
                request_id: RequestId(id),
                new_session_uri: String::new(),
                timeout: None,
            }),
        );
    }

    #[tokio::test(start_paused = true)]
    async fn query_goaway_preserves_the_fetch_prefix_and_isolates_status() {
        let (mut router, mut reader, mut owner) = announced().await;
        start_fetch(&mut router, &reader, &mut owner).await;
        start_status(&mut router, &reader, &mut owner, 2, 3).await;
        let order = router.history[&key(&reader, 0)].order;
        for event in [
            Event::FetchAccepted {
                request_id: RequestId(1),
                group_order: order,
                largest_object: Some(at(1, 1)),
                track_properties: vec![],
            },
            Event::Object {
                request_id: RequestId(1),
                event: ObjectEvent::Fetched {
                    record: object(at(1, 0)),
                    raw_properties: Bytes::new(),
                    received_at: Instant::now(),
                },
            },
        ] {
            router.event(owner.id, Box::new(event));
        }
        goaway(&mut router, &owner, 1);
        assert!(router.history.is_empty());
        assert_eq!(
            router.lookups[&key(&reader, 2)].upstream(),
            Some(key(&owner, 3))
        );
        let Action::History(reply) = reader.actions.try_recv().unwrap().value else {
            panic!("expected partial FETCH")
        };
        assert_eq!(reply.id, RequestId(0));
        assert_eq!(reply.data.records.len(), 2);
        assert_eq!(reply.data.records[0].0, object(at(1, 0)));
        assert_eq!(reply.data.records[1].0, gap(Unknown, at(1, 1)));
        goaway(&mut router, &owner, 1);
        goaway(&mut router, &owner, 3);
        assert!(router.lookups.is_empty());
        assert!(matches!(
            reader.actions.try_recv().unwrap().value,
            Action::Reject(RequestId(2), None, Code::GoingAway, _)
        ));
        for expected in [1, 3] {
            assert!(matches!(owner.actions.try_recv().unwrap().value,
                Action::Cancel(RequestId(id), Reset::GoingAway) if id == expected));
        }
        time::advance(TIMEOUT).await;
        router.expire_history(Deadline::now());
        assert!(router.namespaces.contains_key(&key(&owner, 0)));
        assert!(owner.actions.try_recv().is_err());
        assert!(reader.actions.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn query_goaway_correlates_fill_by_peer_and_preserves_expiry() {
        let (mut router, mut reader, mut owner) = announced().await;
        let id = key(&reader, 2);
        let parent = key(&reader, 0);
        let until = Duration::from_millis(10);
        let expiry = Some(Deadline::now() + until);
        router
            .history
            .insert(id, opening(key(&owner, 0), Some(parent), expiry));
        router.history_started(id, Some(key(&owner, 1)));
        goaway(&mut router, &reader, 1);
        assert!(router.history.contains_key(&id));
        assert!(reader.actions.try_recv().is_err());
        time::advance(until).await;
        goaway(&mut router, &owner, 1);
        assert!(router.history.is_empty());
        assert!(matches!(
            reader.actions.try_recv().unwrap().value,
            Action::AbortFill(RequestId(2))
        ));
        assert!(matches!(
            owner.actions.try_recv().unwrap().value,
            Action::Cancel(RequestId(1), Reset::GoingAway)
        ));
        assert!(owner.actions.try_recv().is_err());
        assert!(reader.actions.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn query_goaway_completes_live_fill_but_cannot_overtake_status_timeout() {
        let (mut router, mut reader, mut owner) = announced().await;
        start_status(&mut router, &reader, &mut owner, 0, 1).await;
        let fill = key(&reader, 4);
        router
            .history
            .insert(fill, opening(key(&owner, 0), Some(key(&reader, 2)), None));
        router.history_started(fill, Some(key(&owner, 3)));
        goaway(&mut router, &owner, 3);
        let Action::History(reply) = reader.actions.try_recv().unwrap().value else {
            panic!("expected fill reply")
        };
        assert!(reply.fill);
        assert_eq!(reply.id, fill.id);
        assert_eq!(reply.data.records.len(), 1);
        assert_eq!(reply.data.records[0].0, gap(Unknown, at(1, 1)));
        time::advance(TIMEOUT).await;
        goaway(&mut router, &owner, 1);
        assert!(matches!(
            reader.actions.try_recv().unwrap().value,
            Action::Reject(RequestId(0), None, Code::Timeout, _)
        ));
        assert!(router.lookups.is_empty() && router.history.is_empty());
        for expected in [3, 1] {
            assert!(matches!(owner.actions.try_recv().unwrap().value,
                Action::Cancel(RequestId(id), Reset::GoingAway) if id == expected));
        }
        assert!(reader.actions.try_recv().is_err());
        assert!(owner.actions.try_recv().is_err());
    }

    fn reject_query(router: &mut Router, reader: &mut Session, owner: &Session) {
        router.event(
            owner.id,
            Box::new(Event::RequestRejected {
                request_id: RequestId(1),
                error_code: Code::MalformedTrack,
                retry_after: None,
                reason_bytes: 0,
            }),
        );
        assert!(matches!(
            reader.actions.try_recv().unwrap().value,
            Action::Reject(RequestId(0), None, Code::MalformedTrack, _)
        ));
        assert!(router.lookups.is_empty() && router.history.is_empty());
    }

    async fn reject_after_publish(router: &mut Router, reader: &mut Session, owner: &Session) {
        let mut publisher = router.register(([127, 0, 0, 1], 1002).into());
        publish(router, &mut publisher).await;
        let generation = router.tracks[&track_name()].generation;
        reject_query(router, reader, owner);
        assert_eq!(router.tracks[&track_name()].generation, generation);
        assert_eq!(
            router.snapshot(reader.id, &track_name()).unwrap().0,
            Some(at(1, 1))
        );
        assert!(publisher.actions.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn malformed_namespace_status_spares_a_later_publication() {
        let (mut router, mut reader, mut owner) = announced().await;
        start_status(&mut router, &reader, &mut owner, 0, 1).await;
        reject_after_publish(&mut router, &mut reader, &owner).await;
    }

    #[tokio::test(start_paused = true)]
    async fn malformed_namespace_fetch_spares_a_later_publication() {
        let (mut router, mut reader, mut owner) = announced().await;
        start_fetch(&mut router, &reader, &mut owner).await;
        reject_after_publish(&mut router, &mut reader, &owner).await;
    }

    #[tokio::test(start_paused = true)]
    async fn malformed_fetch_from_the_current_source_ends_the_publication() {
        let (mut router, mut reader, mut publisher) = peers();
        publish(&mut router, &mut publisher).await;
        start_fetch(&mut router, &reader, &mut publisher).await;
        reject_query(&mut router, &mut reader, &publisher);
        assert!(router.tracks.is_empty() && router.sources.is_empty());
        assert!(matches!(
            publisher.actions.try_recv().unwrap().value,
            Action::Cancel(RequestId(1), Reset::Cancelled)
        ));
        assert!(matches!(
            publisher.actions.try_recv().unwrap().value,
            Action::Cancel(RequestId(0), Reset::MalformedTrack)
        ));
    }

    fn interrupted(
        extent: Extent,
        order: GroupOrder,
        prefix: Vec<FetchObjectRecord>,
        kind: FetchRangeKind,
        cache: &mut Cache,
        now: Instant,
    ) -> Result<FetchResult, Code> {
        let Extent { start, end } = extent;
        let mut pending = PendingFetch::new(LocationFilter::AbsoluteRange { start, end }, order);
        pending.accepted(Some(end), vec![])?;
        for record in prefix {
            pending.received(record, Bytes::new(), now)?;
        }
        let data = match kind {
            TimedOut => pending.timed_out()?,
            Unknown => pending.failed()?,
            _ => unreachable!(),
        };
        let mut merge = Coverage::new(extent);
        // begin_history freezes the local selection before the upstream
        // prefix can evict any of those objects from the shared cache.
        merge.refresh(cache.coverage(extent, now), now)?;
        merge.include(cache, extent, order, data, now)?;
        merge.refresh(cache.coverage(extent, now), now)?;
        merge.finish(order, Some(end), vec![], kind)
    }

    #[test]
    fn timeout_keeps_upstream_gone_and_only_ages_the_cached_suffix() {
        let now = Instant::now();
        let duration = Duration::from_millis(10);
        let mut cache = Cache::default();
        let plan = Extent {
            start: at(1, 0),
            end: at(1, 3),
        };
        cache
            .observe_fetch(
                &object(at(1, 3)),
                &Bytes::new(),
                now,
                None,
                Some(duration),
                now,
            )
            .unwrap();
        let result = interrupted(
            plan,
            Ascending,
            vec![gap(Gone, at(1, 0)), object(at(1, 1))],
            TimedOut,
            &mut cache,
            now,
        )
        .unwrap();
        assert_eq!(result.records.len(), 4);
        assert_eq!(result.records[0].0, gap(Gone, at(1, 0)));
        assert_eq!(result.records[1].0, object(at(1, 1)));
        assert_eq!(result.records[2].0, gap(TimedOut, at(1, 2)));
        assert_eq!(result.records[3].0, object(at(1, 3)));
        let result = result.into_fresh(now + duration).unwrap();
        assert_eq!(result.records.len(), 4);
        assert_eq!(result.records[0].0, gap(Gone, at(1, 0)));
        assert_eq!(result.records[1].0, object(at(1, 1)));
        assert_eq!(result.records[2].0, gap(TimedOut, at(1, 2)));
        assert_eq!(result.records[3].0, gap(Unknown, at(1, 3)));
    }

    #[test]
    fn descending_failure_resumes_mid_group_then_visits_earlier_groups() {
        let now = Instant::now();
        let mut cache = Cache::default();
        let plan = Extent {
            start: at(1, 3),
            end: at(3, 2),
        };
        for pos in [at(3, 2), at(2, 4)] {
            cache
                .observe_fetch(&object(pos), &Bytes::new(), now, None, None, now)
                .unwrap();
        }
        let result = interrupted(
            plan,
            Descending,
            vec![object(at(3, 0))],
            Unknown,
            &mut cache,
            now,
        )
        .unwrap();
        assert_eq!(result.records[0].0, object(at(3, 0)));
        assert_eq!(result.records[1].0, gap(Unknown, at(3, 1)));
        assert_eq!(result.records[2].0, object(at(3, 2)));
        assert!(result.records.iter().any(|(r, _)| *r == object(at(2, 4))));
        assert_eq!(
            result.records.last().unwrap().0,
            gap(Unknown, at(1, u64::MAX))
        );
        let mut stream = FetchStreamState::new(Descending);
        for (record, raw) in result.records {
            stream.validate_opaque(&record, &raw).unwrap();
        }
    }

    #[test]
    fn cache_selection_and_upstream_prefix_share_both_limits() {
        let now = Instant::now();
        let mut cache = Cache::default();
        let end = at(0, cache::MAX_ITEMS as u64);
        let plan = Extent {
            start: at(0, 0),
            end,
        };
        let prefix = (0..(cache::MAX_ITEMS - 1) as u64)
            .map(|id| gap(Gone, at(0, id)))
            .collect();
        cache
            .observe_fetch(&object(end), &Bytes::new(), now, None, None, now)
            .unwrap();
        assert_eq!(
            interrupted(plan, Ascending, prefix, Unknown, &mut cache, now).err(),
            Some(Code::ExcessiveLoad)
        );

        let plan = Extent {
            start: at(0, 0),
            end: at(0, 1),
        };
        let large = Bytes::from(vec![0; cache::MAX_BYTES / 2]);
        let mut left = object(plan.start);
        let mut right = object(plan.end);
        for record in [&mut left, &mut right] {
            let FetchObjectRecord::Object { payload, .. } = record else {
                unreachable!()
            };
            *payload = large.clone();
        }
        cache
            .observe_fetch(&right, &Bytes::new(), now, None, None, now)
            .unwrap();
        assert_eq!(
            interrupted(plan, Ascending, vec![left], TimedOut, &mut cache, now).err(),
            Some(Code::ExcessiveLoad)
        );
    }

    #[tokio::test]
    async fn malformed_history_resets_active_fetch_rejects_queued_and_spares_old_generation() {
        use moq_formats::{
            primitives::MoqtVersion,
            transport::{
                messages::{ControlStreamMessage, RequestStreamMessage, SetupMessage},
                params::SetupOption,
            },
        };
        use moq_proto::{
            moqt_engine::MoqtTransportAction as Transport, underlay_engine::MoqUnderlayKind,
        };
        use wire_codec::{WireDecode, WireEncode};

        let (mut router, mut reader, owner) = peers();
        let mut engine = Engine::try_new(
            Instant::now(),
            MoqUnderlayKind::RawQuic,
            MoqtVersion::Draft23,
            Default::default(),
        )
        .unwrap();
        crate::tests::open_control(&mut engine);
        let setup = ControlStreamMessage::Setup(SetupMessage {
            options: vec![
                SetupOption::Path("/moq".into()),
                SetupOption::Authority("localhost".into()),
            ],
        });
        engine.handle_uni_stream_data(
            StreamId::new(Side::Client, Dir::Uni, 0),
            &setup.encode_to_bytes().unwrap(),
            false,
        );
        assert!(engine.is_setup_completed());
        engine.poll();
        for id in [0, 2, 4] {
            // The first request still owns its old snapshot after republish.
            if id <= 2 {
                router.tracks.insert(track_name(), Track::default());
            }
            let request = RequestStreamMessage::Fetch(FetchRequest {
                request_id: RequestId(id),
                track: track_name(),
                parameters: vec![Param::LocationFilter(LocationFilter::None)],
            });
            engine.handle_bi_stream_data(
                StreamId::new(Side::Client, Dir::Bi, id / 2),
                &request.encode_to_bytes().unwrap(),
                false,
            );
            assert!(matches!(
                engine.poll().events.as_slice(),
                [Event::FetchRequested { .. }]
            ));
            let data = FetchResult::cached(
                Some(at(1, 0)),
                vec![],
                vec![(object(at(1, 0)), Bytes::new())],
            );
            let mut history = opening(key(&owner, id), None, None);
            history.generation = Some(router.tracks[&track_name()].generation);
            router.send_history(key(&reader, id), &history, data);
            if id != 4 {
                assert!(reader.progress(Some(&mut engine)).await.is_continue());
                assert!(engine.has_outbound_fetch(RequestId(id)));
                assert!(engine.poll().actions.iter().any(|action| matches!(
                    action,
                    Transport::OpenUniDataStream { fin: true, .. }
                )));
            }
        }
        router.malformed_history(&track_name());
        assert!(reader.progress(Some(&mut engine)).await.is_continue());
        let rejected = engine.poll();
        assert!(
            matches!(rejected.actions.as_slice(),
                [Transport::WriteStream { bytes, fin: true, .. }]
                    if matches!(RequestStreamMessage::decode_exact(bytes.clone()).unwrap(),
                        RequestStreamMessage::RequestError(error) if error.error_code == Code::MalformedTrack)
            ),
            "{rejected:?}"
        );
        assert!(reader.progress(Some(&mut engine)).await.is_continue());
        assert_eq!(
            engine.poll().actions,
            [Transport::FailFetch {
                request_id: RequestId(2)
            }]
        );
        assert!(engine.has_outbound_fetch(RequestId(0)));
        assert!(!engine.has_outbound_fetch(RequestId(4)));
        assert_eq!(
            reader.history_flights.keys().copied().collect::<Vec<_>>(),
            [RequestId(0)]
        );
        router.malformed_history(&track_name());
        assert!(reader.actions.try_recv().is_err());
    }

    #[tokio::test]
    async fn malformed_history_from_a_namespace_only_affects_that_publisher_and_name() {
        let (mut router, mut reader, owner) = peers();
        let mut replies = Vec::new();
        for id in [0, 2, 4] {
            let mut history = opening(key(&owner, if id == 2 { 2 } else { 0 }), None, None);
            if id == 4 {
                history.track.name = Bytes::from_static(b"another");
            }
            router.send_history(
                key(&reader, id),
                &history,
                FetchResult::cached(None, vec![], vec![]),
            );
            let Action::History(reply) = reader.actions.try_recv().unwrap().value else {
                panic!("history")
            };
            replies.push(reply);
        }
        router.malformed_query_source(&Route::new(key(&owner, 0), None, None), &track_name());
        let Action::MalformedFetches(ids) = reader.actions.try_recv().unwrap().value else {
            panic!("missing reset")
        };
        assert_eq!(&*ids, &[RequestId(0)]);
        assert!(replies[0].flight.malformed.load(Ordering::Acquire));
        assert!(!replies[1].flight.malformed.load(Ordering::Acquire));
        assert!(!replies[2].flight.malformed.load(Ordering::Acquire));
        drop(replies);
        router.malformed_query_source(&Route::new(key(&owner, 2), None, None), &track_name());
        assert!(reader.actions.try_recv().is_err());
        assert!(router.peers[&reader.id].history_flights.is_empty());
    }

    #[tokio::test]
    async fn malformed_history_aborts_promised_fill_but_spares_unrelated_pending_fetches() {
        let (mut router, mut reader, owner) = peers();
        let current = Track::default();
        let mut fill = opening(key(&owner, 0), Some(key(&reader, 0)), None);
        fill.generation = Some(current.generation);
        router.tracks.insert(track_name(), current);
        router.history.insert(key(&reader, 2), fill);
        let prior = key(&reader, 4);
        router
            .history
            .insert(prior, opening(key(&owner, 1), None, None));
        let status = key(&reader, 6);
        router.lookups.insert(
            status,
            Lookup {
                track: track_name(),
                route: Route::new(key(&owner, 1), None, None),
                include: false,
            },
        );
        router.malformed_history(&track_name());
        assert!(router.lookups.contains_key(&status));
        let Action::MalformedFetches(ids) = reader.actions.try_recv().unwrap().value else {
            panic!("missing Fill failure")
        };
        assert_eq!(&*ids, &[RequestId(2)]);
        assert!(router.history.contains_key(&prior));
        assert!(reader.actions.try_recv().is_err());
    }
}
