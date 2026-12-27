//! Standalone FETCHes, subscription fills, and one-shot TRACK_STATUS queries.
//! All maps use downstream request IDs. An upstream ID is meaningful only
//! after the publishing session acknowledges the corresponding open ticket.
use super::*;
use history::{FetchResult, PendingFetch};
use moq_formats::{
    primitives::{GroupId, ObjectId},
    transport::messages::{FetchRequest, TrackStatusRequest},
};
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

struct Window {
    start: Location,
    end: Location,
    largest: Option<Location>,
    properties: Properties,
    generation: Option<Uuid>,
}

pub(super) struct History {
    pub(super) track: FullTrackName,
    pub(super) parent: Option<Key>,
    route: Route,
    window: Option<Window>,
    order: GroupOrder,
    include: bool,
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
                    && window.generation.is_some()
                {
                    if largest_object.is_some_and(|last| last < window.end) {
                        return Err(Code::Unavailable);
                    }
                    largest_object = window.largest.or(largest_object);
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

struct CachedUntil {
    at: Instant,
    suffix: Suffix,
}

#[derive(Clone, Copy)]
struct Suffix {
    prefix: usize,
    start: Location,
    end: Location,
    missing: FetchRangeKind,
}

impl Suffix {
    // The partial group is visited first, then all earlier groups. Even the
    // entire vi64 location space needs at most two cache selections.
    fn ranges(
        self,
        order: GroupOrder,
        previous: Option<Location>,
    ) -> [Option<(Location, Location)>; 2] {
        let Some(last) = previous else {
            return [Some((self.start, self.end)), None];
        };
        if order == GroupOrder::Ascending || self.start.group == self.end.group {
            let tail = (last < self.end).then(|| {
                let next = match last.object.0.checked_add(1) {
                    Some(id) => Location {
                        group: last.group,
                        object: ObjectId(id),
                    },
                    None => Location {
                        group: last.group.next(),
                        object: ObjectId(0),
                    },
                };
                (next, self.end)
            });
            return [tail, None];
        }
        let upper = Location {
            group: last.group,
            object: ObjectId(u64::MAX),
        }
        .min(self.end);
        let tail = (last < upper).then(|| {
            (
                Location {
                    group: last.group,
                    object: last.object.next(),
                },
                upper,
            )
        });
        let earlier = (last.group > self.start.group).then(|| {
            (
                self.start,
                Location {
                    group: GroupId(last.group.0 - 1),
                    object: ObjectId(u64::MAX),
                },
            )
        });
        [tail, earlier]
    }

    fn restore(self, data: &mut FetchResult, order: GroupOrder) -> Result<(), Code> {
        data.records.truncate(self.prefix);
        if !cache::append_missing(&mut data.records, self.start, self.end, order, self.missing)
            || data.retained_bytes() > cache::MAX_BYTES
        {
            return Err(Code::ExcessiveLoad);
        }
        Ok(())
    }

    fn select(
        self,
        data: &mut FetchResult,
        order: GroupOrder,
        cache: &mut Cache,
        now: Instant,
    ) -> Result<Option<CachedUntil>, Code> {
        // append_missing has already established whether the prefix ends the
        // response (including an ascending EndOfTrack).
        if data.records.len() == self.prefix {
            return Ok(None);
        }
        data.records.truncate(self.prefix);
        let previous = cache::previous_location(&data.records);
        let mut deadline = None;
        for (start, end) in self.ranges(order, previous).into_iter().flatten() {
            let suffix = cache.fetch_with_gaps(start, end, order, now, self.missing);
            if suffix.len() > cache::MAX_ITEMS.saturating_sub(data.records.len()) {
                return Err(Code::ExcessiveLoad);
            }
            data.records.reserve_exact(suffix.len());
            data.records.extend(suffix);
            if data.retained_bytes() > cache::MAX_BYTES {
                return Err(Code::ExcessiveLoad);
            }
            deadline = deadline.into_iter().chain(cache.earliest_expiry()).min();
        }
        Ok(deadline.map(|at| CachedUntil { at, suffix: self }))
    }
}

type Batch = Result<(FetchResult, Option<CachedUntil>), Code>;

pub(super) struct Reply {
    id: RequestId,
    fill: bool,
    order: GroupOrder,
    expiry: Option<Deadline>,
    cache: Option<CachedUntil>,
    data: FetchResult,
}

impl Reply {
    pub(super) fn bytes(&self) -> usize {
        size_of::<Self>() - size_of::<FetchResult>() + self.data.retained_bytes()
    }

    pub(super) fn deliver(mut self, engine: &mut Engine) {
        let now = Instant::now();
        let result = if self.expiry.is_some_and(|end| end <= Deadline::now()) {
            Err(Code::ExpiredAuthToken)
        } else if let Some(cache) = self.cache.filter(|cache| cache.at <= now) {
            // The snapshot included implicit gaps or markers that have since
            // expired. Do not turn them into permanent negative assertions.
            cache
                .suffix
                .restore(&mut self.data, self.order)
                .and_then(|()| self.data.into_fresh(now))
        } else {
            self.data.into_fresh(now)
        };
        match result {
            Ok(data) if self.fill => {
                engine.fulfill_object_fill(self.id, self.order, &data.records);
            }
            Ok(data) => {
                engine.accept_object_fetch(
                    self.id,
                    self.order,
                    data.largest,
                    data.track_properties,
                    &data.records,
                );
            }
            Err(_) if self.fill => engine.abort_fill(self.id),
            Err(code) => engine.reject_request(self.id, code, "historical delivery unavailable"),
        }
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
        priority: SubscriberPriority,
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
            priority,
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
        let window = if let Some((latest, properties)) = frozen {
            let Some((start, end)) = SubscriptionRange::fetch(filter, latest) else {
                return self.history_error(key, parent, Code::InvalidRange);
            };
            Some(Window {
                start,
                end,
                largest: latest.filter(|at| *at <= end),
                properties,
                generation: self.tracks.get(&track).map(|track| track.generation),
            })
        } else {
            // A namespace announcement has no live snapshot. Only a finite
            // request can describe an unavailable range without an upstream OK.
            SubscriptionRange::fetch(filter, SubscriptionRange::new(filter, None).end()).map(
                |(start, end)| Window {
                    start,
                    end,
                    largest: None,
                    properties: Vec::new(),
                    generation: None,
                },
            )
        };
        let filter = window
            .as_ref()
            .map_or(filter, |w| LocationFilter::AbsoluteRange {
                start: w.start,
                end: w.end,
            });
        let history = History {
            track,
            parent,
            route,
            window,
            order,
            include,
            pending: PendingFetch::new(filter, order),
        };
        // Only a remote publisher can supply a cache miss. A self-only fill
        // preserves available records and marks gaps without reflecting FETCH.
        let cache_only = history.route.publisher.peer == key.peer;
        let missing = cache_only.then_some(FetchRangeKind::Unknown);
        if let Some(hit) = self.cached_history(&history, missing) {
            return self.send_history(key, &history, hit);
        }
        if cache_only {
            return self.history_error(key, parent, Code::Unavailable);
        }
        if history.deadline() <= Deadline::now() {
            return self.interrupt_history(key, history, Code::Timeout);
        }
        if self.history.len() >= MAX_HISTORY {
            return self.history_error(key, parent, Code::ExcessiveLoad);
        }
        let start = Start::Fetch(
            history.track.clone(),
            filter,
            priority,
            order,
            history.deadline(),
        );
        if self.start(history.route.publisher.peer, Purpose::Fetch(key), start) {
            self.history.insert(key, history);
        } else {
            self.interrupt_history(key, history, Code::Unavailable);
        }
    }

    fn cached_history(
        &mut self,
        history: &History,
        missing: Option<FetchRangeKind>,
    ) -> Option<Batch> {
        let window = history.window.as_ref()?;
        let generation = window.generation?;
        let track = self
            .tracks
            .get_mut(&history.track)
            .filter(|track| track.generation == generation)?;
        let now = Instant::now();
        let records = match missing {
            None => track
                .cache
                .fetch(window.start, window.end, history.order, now)?,
            Some(kind) => {
                track
                    .cache
                    .fetch_with_gaps(window.start, window.end, history.order, now, kind)
            }
        };
        let limit = track.cache.earliest_expiry().map(|at| CachedUntil {
            at,
            suffix: Suffix {
                prefix: 0,
                start: window.start,
                end: window.end,
                missing: missing.unwrap_or(FetchRangeKind::Unknown),
            },
        });
        Some(
            FetchResult::cached(window.largest, window.properties.clone(), records)
                .map(|result| (result, limit)),
        )
    }

    fn history_error(&self, key: Key, parent: Option<Key>, code: Code) {
        if parent.is_some() {
            self.send(key.peer, Action::AbortFill(key.id));
        } else {
            self.reject(key, None, code, "historical delivery unavailable");
        }
    }

    fn send_history(&self, key: Key, history: &History, result: Batch) {
        let (mut data, cache) = match result {
            Ok(data) => data,
            Err(error) => return self.history_error(key, history.parent, error),
        };
        if !history.include {
            data.track_properties = Vec::new();
        }
        self.send(
            key.peer,
            Action::History(Box::new(Reply {
                id: key.id,
                fill: history.parent.is_some(),
                order: history.order,
                expiry: history.route.expiry,
                data,
                cache,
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
            Ok(Some(result)) => self.complete_history(key, &history, result, None),
            Err(code)
                if matches!(code, Code::Unavailable | Code::Timeout | Code::GoingAway)
                    || (rejected && matches!(code, Code::InternalError | Code::ExcessiveLoad)) =>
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
            self.malformed(track);
        }
    }

    fn same_origin(&self, history: &History) -> bool {
        self.publisher_grant(history.route.publisher, &history.track)
            .is_some()
            && history
                .window
                .as_ref()
                .and_then(|window| window.generation)
                .is_none_or(|generation| {
                    self.tracks
                        .get(&history.track)
                        .is_some_and(|track| track.generation == generation)
                })
    }

    fn complete_history(
        &mut self,
        key: Key,
        history: &History,
        mut result: FetchResult,
        suffix: Option<Suffix>,
    ) {
        if history.route.expired(Deadline::now()) {
            return self.history_error(key, history.parent, Code::ExpiredAuthToken);
        }
        if !self.same_origin(history) {
            return self.history_error(key, history.parent, Code::Unavailable);
        }
        // Do not populate a newly established live track from a FETCH that
        // started from a namespace announcement alone.
        let mut expiry = Ok(None);
        if history
            .window
            .as_ref()
            .is_some_and(|window| window.generation.is_some())
            && let Some(track) = self.tracks.get_mut(&history.track)
        {
            let now = Instant::now();
            if result.remember(&mut track.cache, now).is_err() {
                self.history_error(key, history.parent, Code::MalformedTrack);
                return self.malformed(&history.track);
            }
            if let Some(suffix) = suffix {
                expiry = suffix.select(&mut result, history.order, &mut track.cache, now);
            }
            self.limit_cache(&history.track);
        }
        self.send_history(key, history, expiry.map(|limit| (result, limit)));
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
        let current = self.same_origin(&history);
        if current {
            let prefix = history.pending.buffered_records();
            let partial = if timed_out {
                history.pending.timed_out()
            } else {
                history.pending.failed()
            };
            match partial {
                Ok(result) => {
                    let suffix = history.window.as_ref().map(|window| Suffix {
                        prefix,
                        start: window.start,
                        end: window.end,
                        missing: kind,
                    });
                    return self.complete_history(key, &history, result, suffix);
                }
                Err(Code::Unavailable | Code::Timeout) => {}
                Err(error) => return self.history_error(key, history.parent, error),
            }
            if let Some(batch) = self.cached_history(&history, Some(kind)) {
                return self.send_history(key, &history, batch);
            }
        }
        let Some(window) = &history.window else {
            return self.history_error(key, history.parent, code);
        };
        let result = FetchResult::unavailable(
            window.start,
            window.end,
            history.order,
            window.largest,
            window.properties.clone(),
            kind,
        );
        self.send_history(key, &history, result.map(|result| (result, None)));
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

    pub(super) fn malformed_history(&mut self, track: &FullTrackName) {
        for key in self.history_keys(|_, name, _| name == track) {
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
        primitives::PublisherPriority,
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
            route: Route::new(source, expiry, None),
            window: Some(Window {
                start,
                end,
                largest: None,
                properties: vec![],
                generation: None,
            }),
            order: Ascending,
            include: false,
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
        assert!(matches!(
            remote.actions.try_recv().unwrap().value,
            Action::Start(_, Start::Fetch(..))
        ));
        router.retire(key(&local, 2), Done::GoingAway);
        assert!(router.history.is_empty());
    }

    async fn start_fetch(router: &mut Router, reader: &Session, owner: &mut Session) {
        let event = Event::FetchRequested {
            stream_id: StreamId::new(Side::Client, Dir::Bi, 0),
            request: FetchRequest {
                request_id: RequestId(0),
                track: track_name(),
                parameters: vec![Param::LocationFilter(LocationFilter::AbsoluteRange {
                    start: at(1, 0),
                    end: at(1, 1),
                })],
            },
        };
        admit(router, reader, event).await;
        let Action::Start(ticket, Start::Fetch(..)) = owner.actions.try_recv().unwrap().value
        else {
            panic!("expected upstream FETCH")
        };
        router.started(owner.id, ticket, Some(RequestId(1)));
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
        let event = Event::TrackStatusRequested {
            stream_id: StreamId::new(Side::Client, Dir::Bi, 0),
            request: TrackStatusRequest {
                request_id: RequestId(0),
                track: track_name(),
                parameters: vec![],
            },
        };
        admit(&mut router, &reader, event).await;
        let Action::Start(ticket, Start::Status(..)) = owner.actions.try_recv().unwrap().value
        else {
            panic!("expected upstream TRACK_STATUS")
        };
        router.started(owner.id, ticket, Some(RequestId(1)));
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
        suffix: Suffix,
        order: GroupOrder,
        prefix: Vec<FetchObjectRecord>,
        now: Instant,
    ) -> FetchResult {
        let mut pending = PendingFetch::new(
            LocationFilter::AbsoluteRange {
                start: suffix.start,
                end: suffix.end,
            },
            order,
        );
        assert!(
            pending
                .accepted(Some(suffix.end), vec![])
                .unwrap()
                .is_none()
        );
        for record in prefix {
            assert!(
                pending
                    .received(record, Bytes::new(), now)
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(pending.buffered_records(), suffix.prefix);
        match suffix.missing {
            TimedOut => pending.timed_out().unwrap(),
            Unknown => pending.failed().unwrap(),
            _ => unreachable!(),
        }
    }

    #[test]
    fn timeout_keeps_upstream_gone_and_only_ages_the_cached_suffix() {
        let now = Instant::now();
        let duration = Duration::from_millis(10);
        let mut cache = Cache::default();
        let plan = Suffix {
            start: at(1, 0),
            end: at(1, 3),
            prefix: 2,
            missing: TimedOut,
        };
        let mut result = interrupted(
            plan,
            Ascending,
            vec![gap(Gone, at(1, 0)), object(at(1, 1))],
            now,
        );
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
        result.remember(&mut cache, now).unwrap();
        let deadline = plan
            .select(&mut result, Ascending, &mut cache, now)
            .unwrap()
            .unwrap();
        assert_eq!(deadline.at, now + duration);
        assert_eq!(result.records.len(), 4);
        assert_eq!(result.records[0].0, gap(Gone, at(1, 0)));
        assert_eq!(result.records[1].0, object(at(1, 1)));
        assert_eq!(result.records[2].0, gap(TimedOut, at(1, 2)));
        assert_eq!(result.records[3].0, object(at(1, 3)));
        deadline.suffix.restore(&mut result, Ascending).unwrap();
        assert_eq!(result.records.len(), 3);
        assert_eq!(result.records[0].0, gap(Gone, at(1, 0)));
        assert_eq!(result.records[1].0, object(at(1, 1)));
        assert_eq!(result.records[2].0, gap(TimedOut, at(1, 3)));
    }

    #[test]
    fn descending_failure_resumes_mid_group_then_visits_earlier_groups() {
        let now = Instant::now();
        let mut cache = Cache::default();
        let plan = Suffix {
            start: at(1, 3),
            end: at(3, 2),
            prefix: 1,
            missing: Unknown,
        };
        let mut result = interrupted(plan, Descending, vec![object(at(3, 0))], now);
        for pos in [at(3, 2), at(2, 4)] {
            cache
                .observe_fetch(&object(pos), &Bytes::new(), now, None, None, now)
                .unwrap();
        }
        assert!(
            plan.select(&mut result, Descending, &mut cache, now)
                .unwrap()
                .is_none()
        );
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
        let plan = Suffix {
            start: at(0, 0),
            end,
            prefix: cache::MAX_ITEMS - 1,
            missing: Unknown,
        };
        let prefix = (0..plan.prefix as u64)
            .map(|id| gap(Gone, at(0, id)))
            .collect();
        let mut result = interrupted(plan, Ascending, prefix, now);
        cache
            .observe_fetch(&object(end), &Bytes::new(), now, None, None, now)
            .unwrap();
        assert_eq!(
            plan.select(&mut result, Ascending, &mut cache, now).err(),
            Some(Code::ExcessiveLoad)
        );

        let plan = Suffix {
            start: at(0, 0),
            end: at(0, 1),
            prefix: 1,
            missing: TimedOut,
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
        let mut result = interrupted(plan, Ascending, vec![left], now);
        assert_eq!(
            plan.select(&mut result, Ascending, &mut cache, now).err(),
            Some(Code::ExcessiveLoad)
        );
    }
}
