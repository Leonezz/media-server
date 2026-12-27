//! One bounded object history per full track name. An absent cache entry
//! means Unknown. Only explicit publisher evidence can close a gap (§3.2.3).
use std::{
    collections::{BTreeMap, VecDeque, hash_map::RandomState},
    hash::BuildHasher,
    time::{Duration, Instant},
};

use moq_formats::{
    primitives::{GroupId, Location, ObjectId, PublisherPriority, SubgroupId},
    transport::{
        data_streams::{FetchObjectRecord, FetchRangeKind, ObjectStatus},
        kvp::ObjectPropertySummary,
        params::GroupOrder,
    },
};
use moq_proto::moqt_engine::{ForwardedObject, ObjectDelivery, ObjectEvent};
use tokio_util::bytes::Bytes;

pub(super) const MAX_ITEMS: usize = 1024;
pub(super) const MAX_BYTES: usize = 8 * 1024 * 1024;
type Records = Vec<(FetchObjectRecord, Bytes)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MalformedTrack;

#[derive(Default)]
pub(super) struct Cache {
    entries: BTreeMap<Location, Entry>,
    arrival: VecDeque<Arrival>,
    body_bytes: usize,
    largest: Option<Location>,
    selection_expires: Option<Instant>,
    hashes: RandomState,
}

enum Arrival {
    Object(Location),
    Absent(Proof<(Location, Location)>),
}

#[derive(Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum End {
    #[default]
    Open,
    Group,
    Track,
}

struct Body {
    payload: Bytes,
    properties: Bytes,
    immutable: Option<Bytes>,
}

impl Body {
    fn len(&self) -> usize {
        // Immutable is a sub-slice of properties.
        self.properties.len() + self.payload.len()
    }
}

// A duplicate can omit a gap or end signal, notably when it arrived by
// FETCH. It cannot extend the original signal's cache lifetime (§10.3).
#[derive(Clone, Copy)]
struct Proof<T> {
    value: T,
    expires: Option<Instant>,
}

impl<T: Ord> Proof<T> {
    fn fresh(&self, now: Instant) -> bool {
        self.expires.is_none_or(|until| now < until)
    }

    // Callers reject conflicting gap widths before combining claims.
    fn include(&mut self, other: Self) {
        if other.value > self.value
            || other.value == self.value
                && self
                    .expires
                    .is_some_and(|a| other.expires.is_none_or(|b| b > a))
        {
            *self = other;
        }
    }
}

struct Entry {
    subgroup: Option<SubgroupId>,
    priority: PublisherPriority,
    status: ObjectStatus,
    // Keep a bounded duplicate history even when body caching is disabled.
    fingerprint: u64,
    live: bool,
    first: bool,
    fin: bool,
    end: Proof<End>,
    prior_groups: Proof<Option<u64>>,
    prior_objects: Proof<Option<u64>>,
    received_at: Instant,
    expires: Option<Instant>,
    body: Option<Body>,
}

impl Entry {
    fn fresh(&self, now: Instant) -> bool {
        self.expires.is_none_or(|deadline| now < deadline)
    }

    fn remove_body(&mut self) -> usize {
        self.body.take().map_or(0, |body| body.len())
    }

    fn same_object(&self, other: &Self) -> bool {
        self.subgroup == other.subgroup
            && self.priority == other.priority
            && self.status == other.status
            && self.fingerprint == other.fingerprint
            && match (&self.body, &other.body) {
                (Some(a), Some(b)) => a.payload == b.payload && a.immutable == b.immutable,
                _ => true,
            }
    }

    fn rules_out(&self, at: Location, other: Location, entry: &Self) -> bool {
        if self.end.value == End::Track && other > at && entry.status == ObjectStatus::Normal {
            return true;
        }
        if at.group != other.group {
            return other.group < at.group
                && self
                    .prior_groups
                    .value
                    .is_some_and(|gap| at.group.0 - other.group.0 <= gap);
        }
        if matches!((self.prior_groups.value, entry.prior_groups.value), (Some(a), Some(b)) if a != b)
        {
            return true;
        }
        if other.object < at.object
            && self
                .prior_objects
                .value
                .is_some_and(|gap| at.object.0 - other.object.0 <= gap)
        {
            return true;
        }
        if self.end.value != End::Open && entry.status == ObjectStatus::Normal && other > at {
            return true;
        }
        self.subgroup.is_some()
            && self.subgroup == entry.subgroup
            && (self.priority != entry.priority
                || self.first && other < at
                || self.fin && other > at)
    }
}

impl Cache {
    #[cfg(test)]
    fn largest(&self) -> Option<Location> {
        self.largest
    }

    /// Deadline of the last selection, including any implicit gaps and
    /// emitted end markers. Hand this to the sender alongside the batch.
    pub(super) fn earliest_expiry(&self) -> Option<Instant> {
        self.selection_expires
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.body_bytes
            + self.entries.len() * (size_of::<Entry>() + size_of::<Location>())
            + self.arrival.capacity() * size_of::<Arrival>()
    }

    pub(super) fn evict_objects(&mut self) {
        for entry in self.entries.values_mut() {
            entry.body = None;
        }
        self.body_bytes = 0;
    }

    /// The upstream request owns the previous FETCH location (object or
    /// range endpoint, cleared by EOG/EOT). No record may borrow another
    /// concurrent request's history.
    #[cfg(test)]
    fn observe(
        &mut self,
        event: &ObjectEvent,
        previous: Option<Location>,
        limit: Option<Duration>,
        now: Instant,
    ) -> Result<bool, MalformedTrack> {
        self.inspect(event, previous, limit, now)
            .map(|(forward, _)| forward)
    }

    /// Pass the verified first-object properties on to the route without
    /// decoding the raw KVP list a second time to compute deadlines.
    pub(super) fn inspect(
        &mut self,
        event: &ObjectEvent,
        previous_fetch_object: Option<Location>,
        max_cache_duration: Option<Duration>,
        now: Instant,
    ) -> Result<(bool, ObjectPropertySummary), MalformedTrack> {
        match event {
            ObjectEvent::MalformedTrack => Err(MalformedTrack),
            ObjectEvent::Live {
                object,
                received_at,
                ..
            } => self.object(object, true, *received_at, max_cache_duration, now),
            ObjectEvent::SubgroupEnded {
                group,
                subgroup,
                last,
                reset,
                end_of_group_on_fin,
                received_at,
                ..
            } => {
                // A reset carries no assertion about the group's or subgroup's last object.
                if reset.is_some() {
                    return Ok((true, ObjectPropertySummary::default()));
                }
                let at = Location {
                    group: *group,
                    object: *last,
                };
                self.finish(
                    at,
                    Some(*subgroup),
                    if *end_of_group_on_fin {
                        End::Group
                    } else {
                        End::Open
                    },
                    max_cache_duration.and_then(|limit| received_at.checked_add(limit)),
                )
                .map(|forward| (forward, ObjectPropertySummary::default()))
            }
            ObjectEvent::Fetched {
                record,
                raw_properties,
                received_at,
            } => {
                self.observe_fetch(
                    record,
                    raw_properties,
                    *received_at,
                    previous_fetch_object,
                    max_cache_duration,
                    now,
                )?;
                Ok((false, ObjectPropertySummary::default()))
            }
        }
    }

    /// Inspect a completed FETCH by reference. Retain only validated raw
    /// bytes and the object's identity, never a second typed property list.
    pub(super) fn observe_fetch(
        &mut self,
        record: &FetchObjectRecord,
        raw_properties: &Bytes,
        received_at: Instant,
        previous_fetch_object: Option<Location>,
        max_cache_duration: Option<Duration>,
        now: Instant,
    ) -> Result<(), MalformedTrack> {
        match record {
            FetchObjectRecord::Object {
                group_id,
                subgroup_id,
                object_id,
                publisher_priority,
                payload,
                ..
            } => {
                let object = ForwardedObject {
                    location: Location {
                        group: *group_id,
                        object: *object_id,
                    },
                    delivery: match subgroup_id {
                        Some(id) => ObjectDelivery::Subgroup {
                            id: *id,
                            first_object: false,
                            end_of_group_on_fin: false,
                        },
                        None => ObjectDelivery::Datagram {
                            end_of_group: false,
                        },
                    },
                    publisher_priority: *publisher_priority,
                    status: ObjectStatus::Normal,
                    raw_properties: raw_properties.clone(),
                    payload: payload.clone(),
                };
                self.object(&object, false, received_at, max_cache_duration, now)?;
            }
            FetchObjectRecord::EndOfGroup | FetchObjectRecord::EndOfTrack => {
                let at = previous_fetch_object.ok_or(MalformedTrack)?;
                let end = if matches!(record, FetchObjectRecord::EndOfTrack) {
                    End::Track
                } else {
                    End::Group
                };
                self.finish(
                    at,
                    None,
                    end,
                    max_cache_duration.and_then(|limit| received_at.checked_add(limit)),
                )?;
            }
            FetchObjectRecord::EndOfRange {
                kind: FetchRangeKind::NonExistent,
                end,
            } => self.absent(
                previous_fetch_object,
                *end,
                max_cache_duration.and_then(|limit| received_at.checked_add(limit)),
            )?,
            // An upstream Gone does not deny the existence of a live
            // copy. Preserve these other markers on that request.
            FetchObjectRecord::EndOfRange { .. } => {}
        }
        Ok(())
    }

    fn absent(
        &mut self,
        previous: Option<Location>,
        end: Location,
        expires: Option<Instant>,
    ) -> Result<(), MalformedTrack> {
        // Within a group, Object IDs increase regardless of the group order.
        // At a request or group boundary, only the endpoint is provable here
        // without the initiating request's filters and bounds.
        let start = match previous.filter(|prior| prior.group == end.group) {
            Some(prior) if prior < end => Location {
                group: end.group,
                object: ObjectId(prior.object.0 + 1),
            },
            Some(_) => return Err(MalformedTrack),
            None => end,
        };
        if self
            .entries
            .range(start..=end)
            .any(|(_, entry)| entry.status == ObjectStatus::Normal)
            || self.largest.is_some_and(|at| (start..=end).contains(&at))
        {
            return Err(MalformedTrack);
        }
        let proof = Proof {
            value: (start, end),
            expires,
        };
        for item in &mut self.arrival {
            if let Arrival::Absent(prior) = item
                && prior.value == proof.value
            {
                prior.include(proof);
                return Ok(());
            }
        }
        self.remember(Arrival::Absent(proof));
        self.trim_bodies();
        Ok(())
    }

    fn object(
        &mut self,
        object: &ForwardedObject,
        live: bool,
        received_at: Instant,
        limit: Option<Duration>,
        now: Instant,
    ) -> Result<(bool, ObjectPropertySummary), MalformedTrack> {
        let at = object.location;
        let summary =
            ObjectPropertySummary::parse(&object.raw_properties, at).map_err(|_| MalformedTrack)?;
        let (subgroup, first, group_end) = match object.delivery {
            ObjectDelivery::Datagram { end_of_group } => (None, false, end_of_group),
            ObjectDelivery::Subgroup {
                id, first_object, ..
            } => (Some(id), first_object, false),
        };
        let end = match object.status {
            ObjectStatus::EndOfTrack => End::Track,
            ObjectStatus::EndOfGroup => End::Group,
            ObjectStatus::Normal if group_end => End::Group,
            ObjectStatus::Normal => End::Open,
        };
        let expires = limit.and_then(|duration| received_at.checked_add(duration));
        let mut entry = Entry {
            subgroup,
            first,
            end: Proof {
                value: end,
                expires,
            },
            live,
            priority: object.publisher_priority,
            status: object.status,
            fingerprint: self.hashes.hash_one((&object.payload, &summary.immutable)),
            prior_groups: Proof {
                value: summary.prior_group_id_gap,
                expires,
            },
            prior_objects: Proof {
                value: summary.prior_object_id_gap,
                expires,
            },
            fin: false,
            received_at,
            expires,
            body: Some(Body {
                payload: object.payload.clone(),
                properties: object.raw_properties.clone(),
                immutable: summary.immutable.clone(),
            }),
        };
        let mut forward = live;
        if let Some(prior) = self.entries.get(&at) {
            if !prior.same_object(&entry)
                || matches!((prior.prior_objects.value, entry.prior_objects.value), (Some(a), Some(b)) if a != b)
                || matches!((prior.prior_groups.value, entry.prior_groups.value), (Some(a), Some(b)) if a != b)
            {
                return Err(MalformedTrack);
            }
            forward &= !prior.live;
            entry.live |= prior.live;
            entry.first |= prior.first;
            entry.fin = prior.fin;
            entry.end.include(prior.end);
            entry.prior_groups.include(prior.prior_groups);
            entry.prior_objects.include(prior.prior_objects);
        }
        // Validate every fact before changing the cache, including when a
        // duplicate adds newly learned end flags or prior-gap information.
        if entry.status == ObjectStatus::Normal && self.arrival.iter().any(|item|
            matches!(item, Arrival::Absent(proof) if (proof.value.0..=proof.value.1).contains(&at)))
        {
            return Err(MalformedTrack);
        }
        for (&location, other) in &self.entries {
            if entry.rules_out(at, location, other) || other.rules_out(location, at, &entry) {
                return Err(MalformedTrack);
            }
        }
        // Status records carry an exclusive bound, never an object that can
        // be advertised in LARGEST_OBJECT and then serialized on a FETCH.
        if live && entry.status == ObjectStatus::Normal {
            self.largest = Some(self.largest.map_or(at, |largest| largest.max(at)));
        }
        if !entry.fresh(now) || entry.body.as_ref().is_some_and(|b| b.len() > MAX_BYTES) {
            entry.body = None;
        }
        if let Some(prior) = self.entries.get_mut(&at) {
            // Clock skew between streams cannot replace newer mutable fields
            // with older ones. Never merge two sets of unknown properties.
            if prior.received_at > entry.received_at {
                prior.live = entry.live;
                prior.first = entry.first;
                prior.end = entry.end;
                prior.prior_groups = entry.prior_groups;
                prior.prior_objects = entry.prior_objects;
                return Ok((forward, summary));
            }
            self.body_bytes -= prior.remove_body();
        } else {
            self.remember(Arrival::Object(at));
        }
        self.body_bytes += entry.body.as_ref().map_or(0, Body::len);
        self.entries.insert(at, entry);
        self.trim_bodies();
        Ok((forward, summary))
    }

    fn remember(&mut self, item: Arrival) {
        if self.arrival.len() == MAX_ITEMS
            && let Some(Arrival::Object(oldest)) = self.arrival.pop_front()
        {
            let mut evicted = self.entries.remove(&oldest).expect("indexed arrival");
            self.body_bytes -= evicted.remove_body();
        }
        self.arrival.push_back(item);
    }

    fn trim_bodies(&mut self) {
        if self.retained_bytes() > MAX_BYTES {
            for item in &self.arrival {
                let Arrival::Object(location) = item else {
                    continue;
                };
                self.body_bytes -= self
                    .entries
                    .get_mut(location)
                    .expect("indexed arrival")
                    .remove_body();
                if self.retained_bytes() <= MAX_BYTES {
                    break;
                }
            }
        }
    }

    fn finish(
        &mut self,
        at: Location,
        subgroup: Option<SubgroupId>,
        end: End,
        expires: Option<Instant>,
    ) -> Result<bool, MalformedTrack> {
        if let Some(id) = subgroup {
            for (&other, entry) in &self.entries {
                if other.group == at.group
                    && entry.subgroup == Some(id)
                    && (other > at || entry.fin && other != at)
                {
                    return Err(MalformedTrack);
                }
            }
        }
        if end != End::Open
            && self.entries.iter().any(|(&other, entry)| {
                entry.status == ObjectStatus::Normal
                    && other > at
                    && (end == End::Track || other.group == at.group)
            })
        {
            return Err(MalformedTrack);
        }
        let Some(entry) = self.entries.get_mut(&at) else {
            // The object may have been evicted before its FIN arrived.
            return Ok(true);
        };
        if subgroup.is_some() && entry.subgroup != subgroup {
            return Err(MalformedTrack);
        }
        let changed = !entry.fin || end > entry.end.value;
        entry.fin |= subgroup.is_some();
        // An EOG bit on FIN belongs to the last object of that subgroup.
        // A FETCH end indicator has a first-byte timestamp of its own.
        let expires = if subgroup.is_some() {
            entry.expires.into_iter().chain(expires).min()
        } else {
            expires
        };
        entry.end.include(Proof {
            value: end,
            expires,
        });
        Ok(changed)
    }
}

// Lexicographic (group, object) order is the full unsigned 128-bit domain.
// Work on interval endpoints only, even for a range spanning 2^64 groups.
fn index(at: Location) -> u128 {
    (u128::from(at.group.0) << u64::BITS) | u128::from(at.object.0)
}

fn position(index: u128) -> Location {
    Location {
        group: GroupId((index >> u64::BITS) as u64),
        object: ObjectId(index as u64),
    }
}

fn last_in(group: GroupId) -> Location {
    Location {
        group,
        object: ObjectId(u64::MAX),
    }
}

#[derive(Clone, Copy)]
enum Evidence<'a> {
    Available(&'a Entry),
    Absent(Option<Instant>),
    Missing,
}

#[derive(Clone, Copy)]
struct Interval<'a> {
    start: u128,
    end: u128,
    evidence: Evidence<'a>,
}

impl<'a> Interval<'a> {
    fn absent(start: u128, end: u128, expires: Option<Instant>) -> Self {
        Self {
            start,
            end,
            evidence: Evidence::Absent(expires),
        }
    }

    /// Descending order reverses groups, never the objects in a group.
    /// A run through whole groups needs just one end-of-range indicator.
    fn ordered(self, order: GroupOrder, output: &mut Vec<Self>) {
        let lo = position(self.start).group;
        let hi = position(self.end).group;
        if order == GroupOrder::Ascending || lo == hi {
            output.push(self);
            return;
        }
        let left = index(last_in(lo));
        let right = index(Location {
            group: hi,
            object: ObjectId(0),
        });
        output.push(Self { end: left, ..self });
        if left + 1 < right {
            output.push(Self {
                start: left + 1,
                end: index(last_in(GroupId(lo.0 + 1))),
                ..self
            });
        }
        output.push(Self {
            start: right,
            ..self
        });
    }
}

impl Cache {
    /// A complete selection is safe to serialize with implicit absent gaps.
    /// Any unknown span must first be offered to the upstream fetch owner.
    pub(super) fn fetch(
        &mut self,
        start: Location,
        end: Location,
        order: GroupOrder,
        now: Instant,
    ) -> Option<Records> {
        self.select(start, end, order, now, None)
    }

    pub(super) fn fetch_with_gaps(
        &mut self,
        start: Location,
        end: Location,
        order: GroupOrder,
        now: Instant,
        missing: FetchRangeKind,
    ) -> Records {
        self.select(start, end, order, now, Some(missing))
            .unwrap_or_default()
    }

    fn select(
        &mut self,
        start: Location,
        end: Location,
        order: GroupOrder,
        now: Instant,
        missing: Option<FetchRangeKind>,
    ) -> Option<Records> {
        self.selection_expires = None;
        if start > end {
            return None;
        }
        let mut facts = Vec::new();
        let mut ends = BTreeMap::new();
        for item in &self.arrival {
            if let Arrival::Absent(proof) = item
                && proof.fresh(now)
            {
                let (first, last) = proof.value;
                facts.push(Interval::absent(index(first), index(last), proof.expires));
            }
        }
        for (&at, entry) in &mut self.entries {
            if !entry.fresh(now) {
                self.body_bytes -= entry.remove_body();
            }
            let id = index(at);
            if entry.prior_groups.fresh(now)
                && let Some(gap) = entry.prior_groups.value.filter(|n| *n != 0)
            {
                let base = id - u128::from(at.object.0);
                facts.push(Interval::absent(
                    base - (u128::from(gap) << u64::BITS),
                    base - 1,
                    entry.prior_groups.expires,
                ));
            }
            if entry.prior_objects.fresh(now)
                && let Some(gap) = entry.prior_objects.value.filter(|n| *n != 0)
            {
                facts.push(Interval::absent(
                    id - u128::from(gap),
                    id - 1,
                    entry.prior_objects.expires,
                ));
            }
            let normal = entry.status == ObjectStatus::Normal;
            if entry.end.value != End::Open && entry.end.fresh(now) {
                // A subscription status is an exclusive bound, whereas a
                // FETCH indicator or FIN names the last actual object.
                let bound = if entry.end.value == End::Track {
                    u128::MAX
                } else {
                    index(last_in(at.group))
                };
                if let Some(first) = id.checked_add(u128::from(normal)).filter(|n| *n <= bound) {
                    facts.push(Interval::absent(first, bound, entry.end.expires));
                }
                if let Some(last) = id.checked_sub(u128::from(!normal))
                    && (entry.end.value == End::Track || position(last).group == at.group)
                {
                    ends.entry(last)
                        .and_modify(|prior: &mut Proof<End>| prior.include(entry.end))
                        .or_insert(entry.end);
                }
            }
            if normal && entry.body.is_some() {
                facts.push(Interval {
                    start: id,
                    end: id,
                    evidence: Evidence::Available(entry),
                });
            }
        }
        facts.sort_unstable_by_key(|f| f.start);
        let mut ordered = Vec::new();
        let limit = index(end);
        let mut next = Some(index(start));
        for fact in facts {
            let Some(cursor) = next else { break };
            if fact.end < cursor || fact.start > limit {
                continue;
            }
            if fact.start > cursor {
                missing?;
                Interval {
                    start: cursor,
                    end: fact.start - 1,
                    evidence: Evidence::Missing,
                }
                .ordered(order, &mut ordered);
            }
            let stop = fact.end.min(limit);
            Interval {
                start: fact.start.max(cursor),
                end: stop,
                ..fact
            }
            .ordered(order, &mut ordered);
            next = stop.checked_add(1).filter(|n| *n <= limit);
        }
        if let Some(cursor) = next {
            missing?;
            Interval {
                start: cursor,
                end: limit,
                evidence: Evidence::Missing,
            }
            .ordered(order, &mut ordered);
        }
        if order == GroupOrder::Descending {
            ordered.sort_unstable_by_key(|part| {
                let at = position(part.start);
                (std::cmp::Reverse(at.group), at.object)
            });
        }
        let mut records = Vec::new();
        let mut absent = None;
        let mut expires: Option<Instant> = None;
        let mut include_expiry =
            |at: Option<Instant>| expires = expires.into_iter().chain(at).min();
        for part in ordered {
            let at = position(part.end);
            match part.evidence {
                Evidence::Absent(deadline) => {
                    include_expiry(deadline);
                    absent = Some(at);
                }
                Evidence::Missing => {
                    // Default gaps preceding real objects need no indicator.
                    // Before an unknown span, explicitly split a known absent prefix.
                    if let Some(through) = absent.take()
                        && !matches!(records.last(), Some((FetchObjectRecord::EndOfGroup | FetchObjectRecord::EndOfTrack, _))
                            if previous_location(&records).is_some_and(|prior| prior.group == through.group))
                    {
                        mark(&mut records, through, FetchRangeKind::NonExistent);
                    }
                    mark(&mut records, at, missing?);
                }
                Evidence::Available(entry) => {
                    absent = None;
                    include_expiry(entry.expires);
                    let body = entry.body.as_ref().expect("available object");
                    records.push((
                        FetchObjectRecord::Object {
                            group_id: at.group,
                            subgroup_id: entry.subgroup,
                            object_id: at.object,
                            publisher_priority: entry.priority,
                            properties: Vec::new(),
                            payload: body.payload.clone(),
                        },
                        body.properties.clone(),
                    ));
                    if let Some(end) = ends.get(&part.end) {
                        include_expiry(end.expires);
                        let marker = match end.value {
                            End::Track => FetchObjectRecord::EndOfTrack,
                            End::Group => FetchObjectRecord::EndOfGroup,
                            End::Open => unreachable!("only explicit ends are indexed"),
                        };
                        records.push((marker, Bytes::new()));
                    }
                }
            }
        }
        self.selection_expires = expires;
        Some(records)
    }
}

pub(super) fn previous_location(records: &[(FetchObjectRecord, Bytes)]) -> Option<Location> {
    match &records.last()?.0 {
        FetchObjectRecord::Object {
            group_id,
            object_id,
            ..
        } => Some(Location {
            group: *group_id,
            object: *object_id,
        }),
        FetchObjectRecord::EndOfRange { end, .. } => Some(*end),
        FetchObjectRecord::EndOfGroup | FetchObjectRecord::EndOfTrack => {
            let FetchObjectRecord::Object { group_id, .. } =
                &records[records.len().checked_sub(2)?].0
            else {
                return None;
            };
            Some(last_in(*group_id))
        }
    }
}

fn mark(records: &mut Records, end: Location, kind: FetchRangeKind) {
    records.push((FetchObjectRecord::EndOfRange { kind, end }, Bytes::new()));
}

/// Finish a verified upstream prefix after failure or timeout. Never infer
/// Gone from unavailable data. An end marker already covers its group tail.
/// If the suffix would exceed the record budget, leave the prefix untouched.
pub(super) fn append_missing(
    records: &mut Records,
    start: Location,
    end: Location,
    order: GroupOrder,
    kind: FetchRangeKind,
) -> bool {
    if start > end {
        return true;
    }
    let prior = previous_location(records);
    let (tail, earlier) = if order == GroupOrder::Ascending || start.group == end.group {
        let complete = matches!(records.last(), Some((FetchObjectRecord::EndOfTrack, _)));
        (
            (!complete && prior.is_none_or(|at| at < end)).then_some(end),
            None,
        )
    } else {
        let group = prior.map_or(end.group, |at| at.group);
        let limit = if group == end.group {
            end
        } else {
            last_in(group)
        };
        (
            prior.is_none_or(|at| at < limit).then_some(limit),
            (group > start.group).then_some(last_in(start.group)),
        )
    };
    let required = usize::from(tail.is_some()) + usize::from(earlier.is_some());
    if required > MAX_ITEMS.saturating_sub(records.len()) {
        return false;
    }
    records.reserve_exact(required);
    for at in [tail, earlier].into_iter().flatten() {
        mark(records, at, kind);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use moq_formats::transport::{
        data_streams::{FetchObjectRecord::*, FetchRangeKind::*, FetchStreamState},
        error_codes::StreamResetErrorCode,
        params::GroupOrder::*,
    };

    fn at(g: u64, o: u64) -> Location {
        Location {
            group: GroupId(g),
            object: ObjectId(o),
        }
    }

    fn sample(g: u64, o: u64) -> ForwardedObject {
        ForwardedObject {
            location: at(g, o),
            delivery: ObjectDelivery::Subgroup {
                id: SubgroupId(2),
                first_object: o == 0,
                end_of_group_on_fin: false,
            },
            publisher_priority: PublisherPriority(7),
            status: ObjectStatus::Normal,
            raw_properties: Bytes::from_static(&[0x80, 8, 0x80, 0, 0, 1]),
            payload: Bytes::from_static(b"payload"),
        }
    }

    fn live(object: ForwardedObject, now: Instant) -> ObjectEvent {
        ObjectEvent::Live {
            stream_id: matches!(object.delivery, ObjectDelivery::Subgroup { .. }).then(test_stream),
            object,
            received_at: now,
            header_received_at: now,
        }
    }

    fn test_stream() -> moq_quinn_proto::StreamId {
        use moq_quinn_proto::{Dir, Side, StreamId};
        StreamId::new(Side::Client, Dir::Uni, 0)
    }

    fn finish(group: u64, object: u64, end_of_group_on_fin: bool) -> ObjectEvent {
        ObjectEvent::SubgroupEnded {
            stream_id: test_stream(),
            received_at: Instant::now(),
            group: GroupId(group),
            subgroup: SubgroupId(2),
            last: ObjectId(object),
            end_of_group_on_fin,
            reset: None,
        }
    }

    fn valid(records: &Records, order: GroupOrder) {
        let mut state = FetchStreamState::new(order);
        for (record, properties) in records {
            state.validate_opaque(record, properties).unwrap();
        }
    }

    #[test]
    fn duplicate_identity_mutable_update_and_track_isolation() {
        let now = Instant::now();
        let mut cache = Cache::default();
        let mut a = sample(1, 0);
        a.raw_properties = Bytes::from_static(&[11, 2, 8, 0, 110, 1, b'A']);
        assert!(
            cache
                .observe(&live(a.clone(), now), None, None, now)
                .unwrap()
        );
        a.raw_properties = Bytes::from_static(&[11, 2, 8, 0, 110, 1, b'B']);
        assert!(
            !cache
                .observe(&live(a.clone(), now), None, None, now)
                .unwrap()
        );
        let mut bad = a.clone();
        bad.payload = Bytes::from_static(b"different");
        let mut other = Cache::default();
        assert!(
            other
                .observe(&live(bad.clone(), now), None, None, now)
                .unwrap()
        );
        let reject = |cache: &mut Cache, bad| {
            assert_eq!(
                cache.observe(&live(bad, now), None, None, now),
                Err(MalformedTrack)
            );
        };
        reject(&mut cache, bad);
        let mut bad = a.clone();
        bad.raw_properties = Bytes::from_static(&[11, 3, 0x80, 8, 0]);
        reject(&mut cache, bad);
        let mut bad = a.clone();
        bad.delivery = ObjectDelivery::Datagram {
            end_of_group: false,
        };
        reject(&mut cache, bad);
        let mut bad = sample(1, 1);
        bad.publisher_priority = PublisherPriority(8);
        reject(&mut cache, bad);
        assert_eq!(cache.largest(), Some(at(1, 0)));
        let source = cache.fetch(at(1, 0), at(1, 0), Ascending, now).unwrap();
        valid(&source, Ascending);
        assert_eq!(source[0].1, a.raw_properties);
        assert!(matches!(&source[0].0, Object { payload, .. } if payload == &a.payload));
    }

    #[test]
    fn conflicting_fins_and_confirmed_group_ends_are_distinct_from_resets() {
        let now = Instant::now();
        let mut cache = Cache::default();
        let mut observe = |event| cache.observe(&event, None, None, now);
        assert_eq!(observe(live(sample(1, 0), now)), Ok(true));
        let mut reset = finish(1, 0, true);
        if let ObjectEvent::SubgroupEnded { reset, .. } = &mut reset {
            *reset = Some(StreamResetErrorCode::Cancelled);
        }
        assert_eq!(observe(reset), Ok(true));
        assert_eq!(observe(live(sample(1, 1), now)), Ok(true));
        assert_eq!(observe(finish(1, 0, false)), Err(MalformedTrack));
        assert_eq!(observe(finish(1, 1, false)), Ok(true));
        assert_eq!(observe(finish(1, 1, false)), Ok(false));
        assert_eq!(observe(finish(1, 2, false)), Err(MalformedTrack));
        assert_eq!(observe(live(sample(1, 2), now)), Err(MalformedTrack));
        assert!(cache.fetch(at(1, 0), at(1, 2), Ascending, now).is_none());
        assert!(cache.observe(&finish(1, 1, true), None, None, now).unwrap());
        let records = cache
            .fetch(at(1, 0), at(1, u64::MAX), Ascending, now)
            .unwrap();
        assert!(matches!(
            records.as_slice(),
            [(Object { .. }, _), (Object { .. }, _), (EndOfGroup, _)]
        ));
        valid(&records, Ascending);
        let mut later = sample(1, 2);
        later.delivery = ObjectDelivery::Datagram {
            end_of_group: false,
        };
        assert_eq!(
            cache.observe(&live(later, now), None, None, now),
            Err(MalformedTrack)
        );
    }

    #[test]
    fn fetched_history_never_suppresses_the_first_live_copy_or_advances_live_largest() {
        let now = Instant::now();
        let mut cache = Cache::default();
        let original = sample(3, 0);
        let fetched = |record, raw_properties| ObjectEvent::Fetched {
            record,
            raw_properties,
            received_at: now,
        };
        let event = fetched(
            Object {
                group_id: GroupId(3),
                object_id: ObjectId(0),
                subgroup_id: Some(SubgroupId(2)),
                publisher_priority: original.publisher_priority,
                properties: vec![],
                payload: original.payload.clone(),
            },
            original.raw_properties.clone(),
        );
        assert!(!cache.observe(&event, None, None, now).unwrap());
        assert_eq!(cache.largest(), None);
        let end = fetched(EndOfTrack, Bytes::new());
        assert_eq!(cache.observe(&end, None, None, now), Err(MalformedTrack));
        assert!(!cache.observe(&end, Some(at(3, 0)), None, now).unwrap());
        assert!(
            cache
                .observe(&live(original, now), None, None, now)
                .unwrap()
        );
        assert_eq!(
            cache.observe(&live(sample(4, 0), now), None, None, now),
            Err(MalformedTrack)
        );
        let records = cache.fetch(at(3, 0), at(4, 1), Ascending, now).unwrap();
        assert!(matches!(
            records.as_slice(),
            [(Object { .. }, _), (EndOfTrack, _)]
        ));
        valid(&records, Ascending);
    }

    #[test]
    fn only_authoritative_gaps_are_complete_and_their_bounds_are_checked_both_ways() {
        let now = Instant::now();
        let mut cache = Cache::default();
        let mut first = sample(1, 0);
        first.delivery = ObjectDelivery::Datagram { end_of_group: true };
        cache.observe(&live(first, now), None, None, now).unwrap();
        let mut later = sample(4, 3);
        // Both gaps inside the immutable list, skipping groups 2 and 3
        // and the three initial objects in group 4.
        later.raw_properties = Bytes::from_static(&[11, 4, 0x3c, 2, 2, 3]);
        cache
            .observe(&live(later.clone(), now), None, None, now)
            .unwrap();
        for order in [Ascending, Descending] {
            let records = cache.fetch(at(1, 0), at(4, 3), order, now).unwrap();
            assert_eq!(records.len(), 3);
            valid(&records, order);
            let first = if order == Ascending { 0 } else { 1 };
            assert!(matches!(
                records[first].0,
                Object {
                    subgroup_id: None,
                    ..
                }
            ));
            assert_eq!(records[first + 1].0, EndOfGroup);
        }
        assert!(
            cache
                .fetch(at(2, 0), at(4, 2), Ascending, now)
                .unwrap()
                .is_empty()
        );
        for bad in [sample(2, 0), sample(4, 2)] {
            let bad = live(bad, now);
            assert_eq!(cache.observe(&bad, None, None, now), Err(MalformedTrack));
            let mut other = Cache::default();
            other.observe(&bad, None, None, now).unwrap();
            assert_eq!(
                other.observe(&live(later.clone(), now), None, None, now),
                Err(MalformedTrack)
            );
        }
    }

    #[test]
    fn sparse_ranges_keep_known_objects_split_absent_spans_and_never_invent_gone() {
        let now = Instant::now();
        let mut cache = Cache::default();
        cache
            .observe(&live(sample(2, 1), now), None, None, now)
            .unwrap();
        cache.observe(&finish(2, 1, true), None, None, now).unwrap();
        let mut object = sample(4, 3);
        object.raw_properties = Bytes::from_static(&[0x3e, 1]);
        cache.observe(&live(object, now), None, None, now).unwrap();
        for order in [Ascending, Descending] {
            assert!(cache.fetch(at(2, 0), at(4, 5), order, now).is_none());
            for kind in [Unknown, TimedOut] {
                let records = cache.fetch_with_gaps(at(2, 0), at(4, 5), order, now, kind);
                valid(&records, order);
                let ids: Vec<_> = records
                    .iter()
                    .filter_map(|(record, _)| match record {
                        Object {
                            group_id,
                            object_id,
                            ..
                        } => Some(at(group_id.0, object_id.0)),
                        EndOfRange { kind: k, .. } => {
                            assert!(*k == kind || *k == NonExistent);
                            None
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    ids,
                    if order == Ascending {
                        [at(2, 1), at(4, 3)]
                    } else {
                        [at(4, 3), at(2, 1)]
                    }
                );
                assert!(records.iter().any(|(record, _)| matches!(record, EndOfRange { kind: k, end } if *end == at(4, 5) && *k == kind)));
            }
        }
        // The complete 128-bit address space requires no per-ID expansion.
        let mut empty = Cache::default();
        for order in [Ascending, Descending] {
            let records =
                empty.fetch_with_gaps(Location::ZERO, at(u64::MAX, u64::MAX), order, now, Unknown);
            assert!(records.len() <= 3);
            valid(&records, order);
        }
    }

    #[test]
    fn upstream_timeout_resumes_after_the_actual_prefix_in_the_requested_order() {
        let start = at(1, 8);
        let end = at(5, 3);
        for order in [Ascending, Descending] {
            for prefix in [
                vec![],
                vec![(
                    EndOfRange {
                        kind: Gone,
                        end: at(4, 0),
                    },
                    Bytes::new(),
                )],
            ] {
                let mut records = prefix.clone();
                assert!(append_missing(&mut records, start, end, order, TimedOut));
                assert!(records.starts_with(&prefix));
                assert!(
                    matches!(&records.last().unwrap().0, EndOfRange { kind: TimedOut, end: until }
                    if *until == if order == Descending { at(1, u64::MAX) } else { end })
                );
                valid(&records, order);
                let len = records.len();
                assert!(append_missing(&mut records, start, end, order, Unknown));
                assert_eq!(records.len(), len);
            }
        }
        let mut prefix: Records = (0..MAX_ITEMS - 1)
            .map(|i| {
                (
                    EndOfRange {
                        kind: Unknown,
                        end: at(4, i as u64),
                    },
                    Bytes::new(),
                )
            })
            .collect();
        let capacity = prefix.capacity();
        assert!(!append_missing(
            &mut prefix,
            start,
            end,
            Descending,
            TimedOut
        ));
        assert_eq!(prefix.len(), MAX_ITEMS - 1);
        assert_eq!(prefix.capacity(), capacity);
    }

    #[test]
    fn descending_clipped_tail_does_not_repeat_an_end_marker() {
        let now = Instant::now();
        let mut cache = Cache::default();
        cache
            .observe(&live(sample(5, 0), now), None, None, now)
            .unwrap();
        cache.observe(&finish(5, 0, true), None, None, now).unwrap();
        let records = cache.fetch_with_gaps(at(1, 0), at(5, 4), Descending, now, Unknown);
        valid(&records, Descending);
        assert!(matches!(
            records.as_slice(),
            [
                (Object { .. }, _),
                (EndOfGroup, _),
                (EndOfRange { kind: Unknown, .. }, _),
                ..
            ]
        ));
    }

    #[test]
    fn explicit_fetch_absence_conflicts_with_live_in_both_directions() {
        let now = Instant::now();
        let ttl = Duration::from_millis(5);
        let prior = Some(at(3, 1));
        let gap = |kind, end| ObjectEvent::Fetched {
            record: EndOfRange { kind, end },
            raw_properties: Bytes::new(),
            received_at: now,
        };
        let mut cache = Cache::default();
        let live_copy = live(sample(3, 2), now);
        cache.observe(&live_copy, None, None, now).unwrap();
        let absent = gap(NonExistent, at(3, 4));
        assert_eq!(
            cache.observe(&absent, prior, None, now),
            Err(MalformedTrack)
        );
        for kind in [Gone, Unknown, TimedOut] {
            assert_eq!(
                cache.observe(&gap(kind, at(3, 4)), prior, None, now),
                Ok(false)
            );
        }
        assert_eq!(cache.arrival.len(), 1);
        let mut cache = Cache::default();
        for _ in 0..2 {
            assert_eq!(cache.observe(&absent, prior, Some(ttl), now), Ok(false));
        }
        assert_eq!(cache.arrival.len(), 1);
        assert_eq!(
            cache.observe(&live_copy, None, None, now),
            Err(MalformedTrack)
        );
        for order in [Ascending, Descending] {
            assert!(
                cache
                    .fetch(at(3, 2), at(3, 4), order, now)
                    .unwrap()
                    .is_empty()
            );
            assert!(cache.fetch(at(3, 1), at(3, 4), order, now).is_none());
            assert!(cache.fetch(at(3, 2), at(3, 4), order, now + ttl).is_none());
        }
        // A request boundary alone never proves the whole preceding group.
        cache
            .observe(&gap(NonExistent, at(4, 7)), None, None, now)
            .unwrap();
        cache
            .observe(&live(sample(4, 6), now), None, None, now)
            .unwrap();
        assert_eq!(
            cache.observe(&live(sample(4, 7), now), None, None, now),
            Err(MalformedTrack)
        );
    }

    #[test]
    fn subscription_status_is_exclusive_and_never_serialized_as_a_real_object() {
        let now = Instant::now();
        for (status, end) in [
            (ObjectStatus::EndOfGroup, EndOfGroup),
            (ObjectStatus::EndOfTrack, EndOfTrack),
        ] {
            let mut cache = Cache::default();
            let mut marker = sample(3, 1);
            marker.status = status;
            marker.payload = Bytes::new();
            marker.raw_properties = Bytes::new();
            cache.observe(&live(marker, now), None, None, now).unwrap();
            assert_eq!(cache.largest(), None);
            cache
                .observe(&live(sample(3, 0), now), None, None, now)
                .unwrap();
            assert_eq!(cache.largest(), Some(at(3, 0)));
            let records = cache.fetch(at(3, 0), at(3, 7), Ascending, now).unwrap();
            valid(&records, Ascending);
            assert_eq!(records.len(), 2);
            assert_eq!(records[1].0, end);
            assert!(
                cache
                    .fetch(at(3, 1), at(3, 7), Ascending, now)
                    .unwrap()
                    .is_empty()
            );
            for id in [1, 2] {
                assert_eq!(
                    cache.observe(&live(sample(3, id), now), None, None, now),
                    Err(MalformedTrack)
                );
            }
            assert_eq!(
                cache.observe(&live(sample(4, 0), now), None, None, now),
                if status == ObjectStatus::EndOfTrack {
                    Err(MalformedTrack)
                } else {
                    Ok(true)
                }
            );
        }
    }

    #[test]
    fn duplicate_without_gap_or_end_does_not_renew_prior_evidence() {
        let now = Instant::now();
        let ttl = Duration::from_millis(5);
        let mut cache = Cache::default();
        let mut original = sample(3, 1);
        original.raw_properties = Bytes::from_static(&[0x3c, 1, 2, 1]);
        original.delivery = ObjectDelivery::Datagram { end_of_group: true };
        cache
            .observe(&live(original.clone(), now), None, Some(ttl), now)
            .unwrap();
        let later = now + Duration::from_millis(2);
        let duplicate = ObjectEvent::Fetched {
            record: Object {
                group_id: original.location.group,
                object_id: original.location.object,
                subgroup_id: None,
                publisher_priority: original.publisher_priority,
                properties: vec![],
                payload: original.payload,
            },
            raw_properties: Bytes::new(),
            received_at: later,
        };
        cache.observe(&duplicate, None, None, later).unwrap();
        let records = cache.fetch(at(2, 0), at(3, 3), Ascending, later).unwrap();
        assert!(matches!(
            records.as_slice(),
            [(Object { .. }, _), (EndOfGroup, _)]
        ));
        let deadline = now + ttl;
        for missing in [at(2, 0), at(3, 0), at(3, 2)] {
            assert!(cache.fetch(missing, missing, Ascending, deadline).is_none());
        }
        let records = cache
            .fetch(at(3, 1), at(3, 1), Ascending, deadline)
            .unwrap();
        assert!(matches!(records.as_slice(), [(Object { .. }, raw)] if raw.is_empty()));
    }

    #[test]
    fn dispatch_deadline_includes_implicit_gaps_and_terminal_evidence_only_when_selected() {
        let now = Instant::now();
        let mut cache = Cache::default();
        let short = Duration::from_millis(3);
        let long = Duration::from_millis(8);
        for (id, ttl) in [(0, short), (1, long)] {
            cache
                .observe(&live(sample(1, id), now), None, Some(ttl), now)
                .unwrap();
        }
        cache.fetch(at(1, 0), at(1, 1), Ascending, now).unwrap();
        assert_eq!(cache.earliest_expiry(), Some(now + short));
        cache.fetch(at(1, 1), at(1, 1), Descending, now).unwrap();
        assert_eq!(cache.earliest_expiry(), Some(now + long));
        let end = ObjectEvent::Fetched {
            record: EndOfGroup,
            raw_properties: Bytes::new(),
            received_at: now,
        };
        cache
            .observe(&end, Some(at(1, 1)), Some(short), now)
            .unwrap();
        // The query excludes the tail, but the response still carries EOG.
        cache.fetch(at(1, 1), at(1, 1), Ascending, now).unwrap();
        assert_eq!(cache.earliest_expiry(), Some(now + short));
        // No records are serialized for a completely absent tail. FIN itself
        // asserts a known absence and must not survive the proof's expiry.
        assert!(
            cache
                .fetch(at(1, 2), at(1, 3), Ascending, now)
                .unwrap()
                .is_empty()
        );
        assert_eq!(cache.earliest_expiry(), Some(now + short));
        assert!(
            cache
                .fetch(at(1, 2), at(1, 3), Ascending, now + short)
                .is_none()
        );
        assert_eq!(cache.earliest_expiry(), None);
        let records = cache.fetch_with_gaps(at(1, 0), at(1, 3), Ascending, now + short, Unknown);
        valid(&records, Ascending);
        assert_eq!(cache.earliest_expiry(), Some(now + long));
        cache.fetch_with_gaps(at(1, 0), at(1, 3), Ascending, now + long, TimedOut);
        assert_eq!(cache.earliest_expiry(), None);
    }

    #[test]
    fn expiry_starts_at_first_byte_and_eviction_never_creates_gone() {
        let now = Instant::now();
        let ttl = Duration::from_millis(5);
        let mut cache = Cache::default();
        let event = live(sample(1, 0), now);
        cache.observe(&event, None, Some(ttl), now).unwrap();
        assert!(cache.fetch(at(1, 0), at(1, 0), Ascending, now).is_some());
        assert!(
            cache
                .fetch(at(1, 0), at(1, 0), Ascending, now + ttl)
                .is_none()
        );
        cache
            .observe(&live(sample(1, 1), now), None, Some(ttl), now + ttl)
            .unwrap();
        cache
            .observe(&live(sample(1, 2), now), None, Some(Duration::ZERO), now)
            .unwrap();
        assert!(
            cache
                .fetch(at(1, 1), at(1, 2), Ascending, now + ttl)
                .is_none()
        );
        for n in 3..=MAX_ITEMS as u64 {
            cache
                .observe(&live(sample(1, n), now), None, None, now)
                .unwrap();
        }
        assert_eq!(cache.entries.len(), MAX_ITEMS);
        assert!(!cache.entries.contains_key(&at(1, 0)));
        let mut large = sample(2, 0);
        large.payload = Bytes::from(vec![1; MAX_BYTES / 2]);
        cache
            .observe(&live(large.clone(), now), None, None, now)
            .unwrap();
        large.location = at(3, 0);
        cache.observe(&live(large, now), None, None, now).unwrap();
        assert!(cache.retained_bytes() <= MAX_BYTES);
        assert!(cache.fetch(at(2, 0), at(2, 0), Ascending, now).is_none());
        assert!(cache.fetch(at(3, 0), at(3, 0), Ascending, now).is_some());
        cache.evict_objects();
        assert_eq!(cache.body_bytes, 0);
        assert_eq!(cache.largest(), Some(at(3, 0)));
        let records = cache.fetch_with_gaps(at(1, 0), at(3, 0), Ascending, now, Unknown);
        assert!(
            matches!(records.as_slice(), [(EndOfRange { kind: Unknown, end }, _)] if *end == at(3, 0))
        );
    }
}
