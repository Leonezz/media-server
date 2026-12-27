//! One independent upstream FETCH, shared by historical requests and fills.
//! Its response and data streams can finish in either order (§3.2).
use std::time::{Duration, Instant};

use moq_adapter::egress::SubscriptionRange;
use moq_formats::{
    loc::LocProperty,
    primitives::{Location, ObjectId},
    transport::{
        data_streams::{FetchObjectRecord, FetchRangeKind, FetchStreamState},
        error_codes::RequestErrorCode,
        kvp::{RawKeyValuePair, RawParamValue},
        params::{GroupOrder, LocationFilter, TrackPropertySummary},
    },
};
use tokio_util::bytes::Bytes;

use super::cache::{Cache, MAX_BYTES, MAX_ITEMS as MAX_RECORDS, MalformedTrack, append_missing};

type Entry = (FetchObjectRecord, Bytes);
type Progress = Result<Option<FetchResult>, RequestErrorCode>;

// Reserve the two bounded vectors, including spare slots and replacement
// indicators, before retaining variable-length data.
const MAX_DATA_BYTES: usize = MAX_BYTES
    - size_of::<FetchResult>()
    - MAX_RECORDS * (size_of::<Entry>() + size_of::<Instant>());

pub(super) struct PendingFetch(Option<Collecting>);

struct Collecting {
    filter: LocationFilter,
    order: GroupOrder,
    stream: FetchStreamState,
    waiting: Waiting,
    records: Vec<Entry>,
    received_at: Vec<Instant>,
    remaining: usize,
}

enum Waiting {
    Both,
    Response { finished_at: Instant },
    Fin(Snapshot),
}

struct Snapshot {
    start: Location,
    end: Location,
    largest: Option<Location>,
    largest_pending: bool,
    track_properties: Vec<RawKeyValuePair>,
    max_cache_duration: Option<Duration>,
}

pub(super) struct FetchResult {
    pub(super) largest: Option<Location>,
    pub(super) track_properties: Vec<RawKeyValuePair>,
    pub(super) records: Vec<Entry>,
    expiry: Option<Expiry>,
}

struct Expiry {
    start: Location,
    end: Location,
    order: GroupOrder,
    duration: Duration,
    received_at: Vec<Instant>,
    finished_at: Option<Instant>,
}

pub(super) fn location(record: &FetchObjectRecord) -> Option<Location> {
    match record {
        FetchObjectRecord::Object {
            group_id,
            object_id,
            ..
        } => Some(Location {
            group: *group_id,
            object: *object_id,
        }),
        FetchObjectRecord::EndOfRange { end, .. } => Some(*end),
        FetchObjectRecord::EndOfGroup | FetchObjectRecord::EndOfTrack => None,
    }
}

fn property_bytes(pair: &RawKeyValuePair) -> usize {
    match &pair.value {
        RawParamValue::Bytes(value) => value.len(),
        RawParamValue::VarInt(_) => 0,
    }
}

pub(super) fn record_bytes(record: &FetchObjectRecord, raw: &Bytes) -> usize {
    let FetchObjectRecord::Object {
        properties,
        payload,
        ..
    } = record
    else {
        return raw.len();
    };
    // Opaque property values are slices of the same original KVP body.
    raw.len()
        .saturating_add(payload.len())
        .saturating_add(properties.capacity() * size_of::<LocProperty>())
}

fn charge(remaining: &mut usize, bytes: usize) -> Result<(), RequestErrorCode> {
    *remaining = remaining
        .checked_sub(bytes)
        .ok_or(RequestErrorCode::ExcessiveLoad)?;
    Ok(())
}

pub(super) fn checked_properties(
    properties: &[RawKeyValuePair],
) -> Result<TrackPropertySummary, RequestErrorCode> {
    let summary =
        TrackPropertySummary::parse(properties).map_err(|_| RequestErrorCode::MalformedTrack)?;
    if summary.malformed {
        return Err(RequestErrorCode::MalformedTrack);
    }
    if !summary.mandatory_types.is_empty() {
        return Err(RequestErrorCode::UnsupportedExtension);
    }
    Ok(summary)
}

impl Snapshot {
    fn new(
        filter: LocationFilter,
        largest: Option<Location>,
        track_properties: Vec<RawKeyValuePair>,
        remaining: &mut usize,
    ) -> Result<Self, RequestErrorCode> {
        // Absence of LARGEST_OBJECT only gives a bound for finite requests.
        let bound = largest.or(SubscriptionRange::new(filter, None).end());
        let (start, end) =
            SubscriptionRange::fetch(filter, bound).ok_or(RequestErrorCode::InvalidRange)?;
        charge(
            remaining,
            track_properties.capacity() * size_of::<RawKeyValuePair>(),
        )?;
        for pair in &track_properties {
            charge(remaining, property_bytes(pair))?;
        }
        let summary = checked_properties(&track_properties)?;
        Ok(Self {
            start,
            end,
            largest,
            largest_pending: largest == Some(end),
            track_properties,
            max_cache_duration: summary.max_cache_duration,
        })
    }

    fn observe(
        &mut self,
        order: GroupOrder,
        previous: Option<&Entry>,
        record: &FetchObjectRecord,
    ) -> Result<(), RequestErrorCode> {
        if let Some(at) = location(record) {
            if !(self.start..=self.end).contains(&at) {
                return Err(RequestErrorCode::MalformedTrack);
            }
            // Crossing into a lower group implicitly closes the first one
            // (§3.2.2). An unmarked gap cannot include a known published ID.
            if self.largest_pending
                && (at == self.end
                    || (order == GroupOrder::Descending && at.group < self.end.group))
            {
                match record {
                    FetchObjectRecord::Object { .. } if at == self.end => {}
                    FetchObjectRecord::EndOfRange { kind, .. }
                        if *kind != FetchRangeKind::NonExistent => {}
                    _ => return Err(RequestErrorCode::MalformedTrack),
                }
                self.largest_pending = false;
            }
        } else {
            // The wire state already required an immediately preceding Object.
            let at = previous
                .and_then(|(r, _)| location(r))
                .ok_or(RequestErrorCode::MalformedTrack)?;
            if (matches!(record, FetchObjectRecord::EndOfTrack) && self.largest != Some(at))
                || self
                    .largest
                    .is_some_and(|last| last.group == at.group && last > at)
            {
                return Err(RequestErrorCode::MalformedTrack);
            }
        }
        Ok(())
    }
}

impl PendingFetch {
    pub(super) fn new(filter: LocationFilter, order: GroupOrder) -> Self {
        Self(Some(Collecting {
            filter,
            order,
            stream: FetchStreamState::new(order),
            waiting: Waiting::Both,
            records: Vec::new(),
            received_at: Vec::new(),
            remaining: MAX_DATA_BYTES,
        }))
    }

    // Take the only owner on every transition. Errors, a terminal result and
    // late events can never publish the same prefix a second time.
    fn take(&mut self) -> Result<Collecting, RequestErrorCode> {
        self.0.take().ok_or(RequestErrorCode::MalformedTrack)
    }

    pub(super) fn received(
        &mut self,
        record: FetchObjectRecord,
        raw_properties: Bytes,
        received_at: Instant,
    ) -> Progress {
        let mut pending = self.take()?;
        if matches!(pending.waiting, Waiting::Response { .. }) {
            return Err(RequestErrorCode::MalformedTrack);
        }
        if pending.records.len() == MAX_RECORDS {
            return Err(RequestErrorCode::ExcessiveLoad);
        }
        charge(
            &mut pending.remaining,
            record_bytes(&record, &raw_properties),
        )?;
        pending
            .stream
            .validate_opaque(&record, &raw_properties)
            .map_err(|_| RequestErrorCode::MalformedTrack)?;
        if let Waiting::Fin(snapshot) = &mut pending.waiting {
            snapshot.observe(pending.order, pending.records.last(), &record)?;
        } else if let Some(at) = location(&record)
            && !SubscriptionRange::new(pending.filter, None).permits(at, at)
        {
            return Err(RequestErrorCode::MalformedTrack);
        }
        pending.records.push((record, raw_properties));
        pending.received_at.push(received_at);
        self.0 = Some(pending);
        Ok(None)
    }

    pub(super) fn accepted(
        &mut self,
        largest: Option<Location>,
        track_properties: Vec<RawKeyValuePair>,
    ) -> Progress {
        let mut pending = self.take()?;
        if matches!(pending.waiting, Waiting::Fin(_)) {
            return Err(RequestErrorCode::MalformedTrack);
        }
        let mut snapshot = Snapshot::new(
            pending.filter,
            largest,
            track_properties,
            &mut pending.remaining,
        )?;
        let mut previous = None;
        for entry in &pending.records {
            snapshot.observe(pending.order, previous, &entry.0)?;
            previous = Some(entry);
        }
        if let Waiting::Response { finished_at } = pending.waiting {
            return pending.complete(snapshot, Ok(finished_at)).map(Some);
        }
        pending.waiting = Waiting::Fin(snapshot);
        self.0 = Some(pending);
        Ok(None)
    }

    pub(super) fn finished(&mut self, now: Instant) -> Progress {
        let mut pending = self.take()?;
        match std::mem::replace(&mut pending.waiting, Waiting::Response { finished_at: now }) {
            Waiting::Fin(snapshot) => pending.complete(snapshot, Ok(now)).map(Some),
            Waiting::Response { .. } => Err(RequestErrorCode::MalformedTrack),
            Waiting::Both => {
                self.0 = Some(pending);
                Ok(None)
            }
        }
    }

    pub(super) fn buffered_records(&self) -> usize {
        self.0.as_ref().map_or(0, |pending| pending.records.len())
    }

    pub(super) fn timed_out(&mut self) -> Result<FetchResult, RequestErrorCode> {
        self.interrupted(FetchRangeKind::TimedOut, RequestErrorCode::Timeout)
    }

    pub(super) fn failed(&mut self) -> Result<FetchResult, RequestErrorCode> {
        self.interrupted(FetchRangeKind::Unknown, RequestErrorCode::Unavailable)
    }

    fn interrupted(
        &mut self,
        kind: FetchRangeKind,
        no_snapshot: RequestErrorCode,
    ) -> Result<FetchResult, RequestErrorCode> {
        let mut pending = self.take()?;
        let Waiting::Fin(snapshot) = std::mem::replace(&mut pending.waiting, Waiting::Both) else {
            return Err(no_snapshot);
        };
        pending.complete(snapshot, Err(kind))
    }
}

impl Collecting {
    fn complete(
        mut self,
        snapshot: Snapshot,
        termination: Result<Instant, FetchRangeKind>,
    ) -> Result<FetchResult, RequestErrorCode> {
        match termination {
            Ok(_) if snapshot.largest_pending => return Err(RequestErrorCode::MalformedTrack),
            Ok(_) => {}
            Err(kind) => {
                if !append_missing(
                    &mut self.records,
                    snapshot.start,
                    snapshot.end,
                    self.order,
                    kind,
                ) {
                    return Err(RequestErrorCode::ExcessiveLoad);
                }
            }
        }
        Ok(FetchResult {
            largest: snapshot.largest.filter(|last| *last <= snapshot.end),
            track_properties: snapshot.track_properties,
            records: self.records,
            expiry: snapshot.max_cache_duration.map(|duration| Expiry {
                start: snapshot.start,
                end: snapshot.end,
                order: self.order,
                duration,
                received_at: self.received_at,
                finished_at: termination.ok(),
            }),
        })
    }
}

impl FetchResult {
    pub(super) fn cached(
        largest: Option<Location>,
        track_properties: Vec<RawKeyValuePair>,
        records: Vec<Entry>,
    ) -> Result<Self, RequestErrorCode> {
        let data = Self {
            largest,
            track_properties,
            records,
            expiry: None,
        };
        if data.records.len() > MAX_RECORDS || data.retained_bytes() > MAX_BYTES {
            return Err(RequestErrorCode::ExcessiveLoad);
        }
        Ok(data)
    }

    /// Publish evidence only after the FETCH response confirmed its extent
    /// and property lifetime, even when the data stream finished first.
    pub(super) fn remember(&self, cache: &mut Cache, now: Instant) -> Result<(), MalformedTrack> {
        let mut previous = None;
        for (index, (record, raw)) in self.records.iter().enumerate() {
            let received = self
                .expiry
                .as_ref()
                .and_then(|expiry| expiry.received_at.get(index))
                .copied()
                .unwrap_or(now);
            cache.observe_fetch(
                record,
                raw,
                received,
                previous,
                self.expiry.as_ref().map(|expiry| expiry.duration),
                now,
            )?;
            previous = location(record);
        }
        Ok(())
    }

    /// Include spare slots because the result may wait in a bounded outbox.
    pub(super) fn retained_bytes(&self) -> usize {
        size_of::<Self>()
            + self.track_properties.capacity() * size_of::<RawKeyValuePair>()
            + self
                .track_properties
                .iter()
                .map(property_bytes)
                .sum::<usize>()
            + self.records.capacity() * size_of::<Entry>()
            + self
                .records
                .iter()
                .map(|(record, raw)| record_bytes(record, raw))
                .sum::<usize>()
            + self.expiry.as_ref().map_or(0, |expiry| {
                expiry.received_at.capacity() * size_of::<Instant>()
            })
    }

    pub(super) fn unavailable(
        start: Location,
        end: Location,
        order: GroupOrder,
        largest: Option<Location>,
        track_properties: Vec<RawKeyValuePair>,
        kind: FetchRangeKind,
    ) -> Result<Self, RequestErrorCode> {
        if !matches!(kind, FetchRangeKind::Unknown | FetchRangeKind::TimedOut) {
            return Err(RequestErrorCode::MalformedTrack);
        }
        let mut pending = PendingFetch::new(LocationFilter::AbsoluteRange { start, end }, order);
        pending.accepted(largest, track_properties)?;
        pending.interrupted(kind, RequestErrorCode::Unavailable)
    }

    /// Check each Object's first byte at downstream dispatch (§10.3).
    /// Unknown and Timed-Out are not cached assertions and never become Gone.
    pub(super) fn into_fresh(mut self, now: Instant) -> Result<Self, RequestErrorCode> {
        let Some(expiry) = &mut self.expiry else {
            return Ok(self);
        };
        let stale = |at| now.saturating_duration_since(at) >= expiry.duration;
        let mut previous = None;
        let mut seen = 0;
        let mut kept = 0;
        self.records.retain_mut(|(record, raw)| {
            // Locally synthesized suffixes have no upstream arrival time.
            let Some(&at) = expiry.received_at.get(seen) else {
                return true;
            };
            seen += 1;
            let expired = stale(at);
            if let Some(end) = location(record) {
                previous = Some((end, expired));
                if expired
                    && !matches!(
                        record,
                        FetchObjectRecord::EndOfRange {
                            kind: FetchRangeKind::Unknown | FetchRangeKind::TimedOut,
                            ..
                        }
                    )
                {
                    *record = FetchObjectRecord::EndOfRange {
                        kind: FetchRangeKind::Unknown,
                        end,
                    };
                    *raw = Bytes::new();
                }
            } else if let Some((object, object_expired)) = previous.take()
                && (object_expired || expired)
            {
                // An end indicator can only follow an Object. Retain the
                // independently witnessed group tail while its proof is fresh.
                let end = Location {
                    group: object.group,
                    object: ObjectId(u64::MAX),
                }
                .min(expiry.end);
                if end <= object {
                    return false;
                }
                let kind = if expired {
                    FetchRangeKind::Unknown
                } else {
                    FetchRangeKind::NonExistent
                };
                *record = FetchObjectRecord::EndOfRange { kind, end };
            }
            expiry.received_at[kept] = at;
            kept += 1;
            true
        });
        expiry.received_at.truncate(kept);
        // Only FIN proves an unmarked trailing gap, even on a header-only stream.
        if expiry.finished_at.is_some_and(stale) {
            if !append_missing(
                &mut self.records,
                expiry.start,
                expiry.end,
                expiry.order,
                FetchRangeKind::Unknown,
            ) {
                return Err(RequestErrorCode::ExcessiveLoad);
            }
            expiry.finished_at = None;
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moq_formats::{
        primitives::{GroupId, PublisherPriority},
        transport::{
            data_streams::{FetchObjectRecord::*, FetchRangeKind::*},
            params::GroupOrder::*,
        },
    };

    fn at(group: u64, object: u64) -> Location {
        Location {
            group: GroupId(group),
            object: ObjectId(object),
        }
    }

    fn range(start: Location, end: Location) -> LocationFilter {
        LocationFilter::AbsoluteRange { start, end }
    }

    fn object(point: Location) -> Entry {
        (
            Object {
                group_id: point.group,
                subgroup_id: None,
                object_id: point.object,
                publisher_priority: PublisherPriority(23),
                properties: Vec::new(),
                payload: Bytes::from_static(b"body"),
            },
            Bytes::from_static(&[0x80, 0x60, 0x80, 6]),
        )
    }

    fn gap(kind: FetchRangeKind, end: Location) -> Entry {
        (EndOfRange { kind, end }, Bytes::new())
    }

    fn ttl(ms: u64) -> Vec<RawKeyValuePair> {
        vec![RawKeyValuePair::even(TrackPropertySummary::MAX_CACHE_DURATION, ms).unwrap()]
    }

    fn receive(pending: &mut PendingFetch, (record, raw): Entry, at: Instant) {
        assert!(pending.received(record, raw, at).unwrap().is_none());
    }

    fn check_order(order: GroupOrder, result: &FetchResult) {
        let mut state = FetchStreamState::new(order);
        for (record, raw) in &result.records {
            state.validate_opaque(record, raw).unwrap();
        }
    }

    #[test]
    fn descending_stream_can_finish_before_ok_and_age_while_queued() {
        let mut pending = PendingFetch::new(LocationFilter::None, Descending);
        let first = Instant::now();
        let second = first + Duration::from_millis(5);
        let latest = at(3, 1);
        let lower = at(1, 2);
        receive(&mut pending, object(latest), first);
        receive(&mut pending, (EndOfTrack, Bytes::new()), first);
        receive(&mut pending, object(lower), second);
        receive(&mut pending, (EndOfGroup, Bytes::new()), second);
        assert!(pending.finished(second).unwrap().is_none());
        let result = pending.accepted(Some(latest), ttl(10)).unwrap().unwrap();
        assert_eq!(result.largest, Some(latest));
        assert_eq!(result.track_properties, ttl(10));
        assert_eq!(result.records[0], object(latest));
        assert_eq!(result.records[1].0, EndOfTrack);
        let retained = result.retained_bytes();
        assert!(retained <= MAX_BYTES);
        assert_eq!(
            pending.finished(second).err(),
            Some(RequestErrorCode::MalformedTrack)
        );

        let result = result
            .into_fresh(first + Duration::from_millis(10))
            .unwrap();
        assert_eq!(
            retained - result.retained_bytes(),
            b"body".len() + object(latest).1.len()
        );
        assert_eq!(
            result.records,
            [
                gap(Unknown, latest),
                object(lower),
                (EndOfGroup, Bytes::new())
            ]
        );
        check_order(Descending, &result);
        let result = result
            .into_fresh(second + Duration::from_millis(10))
            .unwrap();
        assert_eq!(
            result.records,
            [
                gap(Unknown, latest),
                gap(Unknown, lower),
                gap(Unknown, at(1, u64::MAX)),
                gap(Unknown, at(0, u64::MAX)),
            ]
        );
        check_order(Descending, &result);
    }

    #[test]
    fn only_fin_closes_an_empty_finite_response_and_starts_its_age() {
        let end = at(7, 8);
        let mut pending = PendingFetch::new(range(at(7, 5), end), Ascending);
        let now = Instant::now();
        assert!(pending.finished(now).unwrap().is_none());
        let result = pending
            .accepted(None, ttl(2))
            .unwrap()
            .unwrap()
            .into_fresh(now)
            .unwrap();
        assert!(result.records.is_empty());
        assert_eq!(result.largest, None);
        let aged = result.into_fresh(now + Duration::from_millis(2)).unwrap();
        assert_eq!(aged.records, [gap(Unknown, end)]);
    }

    #[test]
    fn preserved_explicit_statuses_and_implicit_holes_age_independently() {
        let end = at(5, 9);
        let mut pending = PendingFetch::new(range(at(5, 0), end), Ascending);
        assert!(pending.accepted(Some(at(7, 0)), ttl(0)).unwrap().is_none());
        let now = Instant::now();
        let supplied = [
            gap(Gone, at(5, 0)),
            gap(NonExistent, at(5, 2)),
            gap(Unknown, at(5, 3)),
            gap(TimedOut, at(5, 4)),
            object(at(5, 6)),
        ];
        for entry in supplied.clone() {
            receive(&mut pending, entry, now);
        }
        let result = pending.finished(now).unwrap().unwrap();
        assert_eq!(result.largest, None);
        assert_eq!(result.records, supplied);
        let aged = result.into_fresh(now).unwrap();
        assert_eq!(
            aged.records,
            [
                gap(Unknown, at(5, 0)),
                gap(Unknown, at(5, 2)),
                gap(Unknown, at(5, 3)),
                gap(TimedOut, at(5, 4)),
                gap(Unknown, at(5, 6)),
                gap(Unknown, end),
            ]
        );
        check_order(Ascending, &aged);
    }

    #[test]
    fn failed_and_timed_out_streams_only_fill_the_unconfirmed_suffix() {
        let now = Instant::now();
        let latest = at(9, 2);
        for (kind, missing) in [
            (Unknown, RequestErrorCode::Unavailable),
            (TimedOut, RequestErrorCode::Timeout),
        ] {
            let interrupt = |pending: &mut PendingFetch| {
                if kind == Unknown {
                    pending.failed()
                } else {
                    pending.timed_out()
                }
            };
            let mut pending = PendingFetch::new(LocationFilter::None, Descending);
            receive(&mut pending, object(at(9, 0)), now);
            assert_eq!(interrupt(&mut pending).err(), Some(missing));
            assert_eq!(
                pending.accepted(Some(latest), vec![]).err(),
                Some(RequestErrorCode::MalformedTrack)
            );

            let mut pending = PendingFetch::new(LocationFilter::None, Descending);
            assert!(pending.accepted(Some(latest), vec![]).unwrap().is_none());
            receive(&mut pending, object(at(9, 0)), now);
            let result = interrupt(&mut pending).unwrap().into_fresh(now).unwrap();
            assert_eq!(
                result.records,
                [
                    object(at(9, 0)),
                    gap(kind, latest),
                    gap(kind, at(0, u64::MAX)),
                ]
            );
            check_order(Descending, &result);
            assert_eq!(
                interrupt(&mut pending).err(),
                Some(RequestErrorCode::MalformedTrack)
            );
        }
    }

    #[test]
    fn unavailable_without_a_prefix_never_invents_publisher_evidence() {
        let end = at(u64::MAX, u64::MAX);
        for kind in [Gone, NonExistent] {
            assert_eq!(
                FetchResult::unavailable(at(0, 9), end, Descending, None, vec![], kind).err(),
                Some(RequestErrorCode::MalformedTrack)
            );
        }
        let result =
            FetchResult::unavailable(at(0, 9), end, Descending, None, vec![], TimedOut).unwrap();
        assert_eq!(
            result.records,
            [gap(TimedOut, end), gap(TimedOut, at(0, u64::MAX))]
        );
        check_order(Descending, &result);
    }

    #[test]
    fn rejects_out_of_order_out_of_range_and_conflicting_snapshots() {
        let now = Instant::now();
        let filter = range(at(1, 4), at(3, 0));
        let malformed = Some(RequestErrorCode::MalformedTrack);
        for point in [at(1, 3), at(3, 1)] {
            let mut pending = PendingFetch::new(filter, Ascending);
            let (record, raw) = gap(Unknown, point);
            assert_eq!(pending.received(record, raw, now).err(), malformed);
        }
        let mut pending = PendingFetch::new(filter, Ascending);
        receive(&mut pending, object(at(2, 0)), now);
        let (record, raw) = object(at(1, 6));
        assert_eq!(pending.received(record, raw, now).err(), malformed);
        assert_eq!(pending.failed().err(), malformed);

        let mut pending = PendingFetch::new(filter, Ascending);
        receive(&mut pending, object(at(2, 0)), now);
        assert_eq!(pending.accepted(Some(at(1, 8)), vec![]).err(), malformed);

        let mut pending = PendingFetch::new(filter, Ascending);
        receive(&mut pending, object(at(1, 4)), now);
        receive(&mut pending, (EndOfTrack, Bytes::new()), now);
        assert_eq!(pending.accepted(Some(at(2, 0)), vec![]).err(), malformed);

        let mut pending = PendingFetch::new(filter, Ascending);
        assert!(pending.accepted(Some(at(2, 3)), vec![]).unwrap().is_none());
        assert_eq!(pending.finished(now).err(), malformed);

        let mut pending = PendingFetch::new(filter, Descending);
        assert!(pending.accepted(Some(at(2, 3)), vec![]).unwrap().is_none());
        let (record, raw) = gap(NonExistent, at(1, 5));
        assert_eq!(pending.received(record, raw, now).err(), malformed);
    }

    #[test]
    fn malformed_responses_and_duplicate_signals_are_terminal() {
        let now = Instant::now();
        let malformed = Some(RequestErrorCode::MalformedTrack);
        for (properties, error) in [
            ([ttl(1), ttl(1)].concat(), RequestErrorCode::MalformedTrack),
            (
                vec![RawKeyValuePair::even(0x4000, 1).unwrap()],
                RequestErrorCode::UnsupportedExtension,
            ),
        ] {
            let mut pending = PendingFetch::new(LocationFilter::None, Ascending);
            assert_eq!(
                pending.accepted(Some(at(0, 5)), properties).err(),
                Some(error)
            );
        }
        for filter in [
            LocationFilter::None,
            LocationFilter::NextObject,
            range(at(2, 0), at(1, 0)),
        ] {
            let mut pending = PendingFetch::new(filter, Ascending);
            assert_eq!(
                pending.accepted(None, vec![]).err(),
                Some(RequestErrorCode::InvalidRange)
            );
        }
        let mut pending = PendingFetch::new(LocationFilter::None, Ascending);
        assert!(pending.finished(now).unwrap().is_none());
        let (record, raw) = object(at(0, 0));
        assert_eq!(pending.received(record, raw, now).err(), malformed);
        let mut pending = PendingFetch::new(LocationFilter::None, Ascending);
        assert!(pending.accepted(Some(at(0, 4)), vec![]).unwrap().is_none());
        assert_eq!(pending.accepted(Some(at(0, 4)), vec![]).err(), malformed);
    }

    #[test]
    fn aggregate_caps_include_metadata_and_synthesized_gaps() {
        let now = Instant::now();
        let excessive = Some(RequestErrorCode::ExcessiveLoad);
        let mut pending = PendingFetch::new(LocationFilter::None, Ascending);
        let (mut record, _) = object(at(0, 0));
        let Object { payload, .. } = &mut record else {
            unreachable!()
        };
        *payload = Bytes::from(vec![0; MAX_DATA_BYTES]);
        assert_eq!(
            pending
                .received(record, Bytes::from_static(&[0, 0]), now)
                .err(),
            excessive
        );
        for interrupt in [false, true] {
            let mut pending = PendingFetch::new(LocationFilter::None, Ascending);
            let end = at(0, MAX_RECORDS as u64);
            assert!(pending.accepted(Some(end), vec![]).unwrap().is_none());
            for n in 0..MAX_RECORDS {
                receive(&mut pending, gap(Unknown, at(0, n as u64)), now);
            }
            if interrupt {
                assert_eq!(pending.timed_out().err(), excessive);
            } else {
                let (record, raw) = object(end);
                assert_eq!(pending.received(record, raw, now).err(), excessive);
            }
        }
    }
}
