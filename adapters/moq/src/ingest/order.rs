//! MSF-02 §4.1.1. Independent object streams can arrive out of order.
//! Keep transport metadata (including WireTap identity) with the original
//! object until it can be decoded, never with the object that unblocks it.

use std::{
    collections::{BTreeMap, HashMap},
    time::Instant,
};

use moq_formats::primitives::{GroupId, Location, ObjectId, RequestId};

use super::{DEFAULT_MAX_PENDING_BYTES, DEFAULT_MAX_PENDING_OBJECTS, DEFAULT_PENDING_TRACK_EXPIRY};
use crate::{
    egress::SubscriptionRange,
    errors::{MoqAdapterError, MoqAdapterResult},
};

struct Pending<T> {
    object: T,
    bytes: usize,
    expires: Instant,
}

/// Contiguous objects in decoding order. A new group can make a hole in
/// an older group permanent. Report that hole before delivering the new prefix.
#[derive(Debug)]
pub struct OrderedObjects<T> {
    pub skipped: Option<Location>,
    pub ready: Vec<T>,
}

/// One bounded window per session. Only live, object-mapped subgroups and
/// overlapping Fill data enter this window. Independent historical reads
/// and datagrams retain their own delivery semantics. Positions are scoped to the admitted subscription.
pub struct ObjectStreamOrder<T> {
    delivered: HashMap<RequestId, Location>,
    pending: BTreeMap<(RequestId, Location), Pending<T>>,
    bytes: usize,
}

impl<T> Default for ObjectStreamOrder<T> {
    fn default() -> Self {
        Self {
            delivered: HashMap::new(),
            pending: BTreeMap::new(),
            bytes: 0,
        }
    }
}

impl<T> ObjectStreamOrder<T> {
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().map(|item| item.expires).min()
    }

    pub fn pending_objects(&self) -> usize {
        self.pending.len()
    }

    pub fn pending_bytes(&self) -> usize {
        self.bytes
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    fn discard(&mut self, remove: impl Fn(RequestId, Location) -> bool) -> Option<Location> {
        let mut earliest = None;
        self.pending.retain(|&(id, location), item| {
            if remove(id, location) {
                earliest.get_or_insert(location);
                self.bytes -= item.bytes;
                false
            } else {
                true
            }
        });
        earliest
    }

    /// Expire the whole incomplete group if its oldest pending object times out.
    pub fn expire(&mut self, now: Instant) -> Vec<(RequestId, Location)> {
        let mut expired: Vec<(RequestId, Location)> = Vec::new();
        for (&(id, position), item) in &self.pending {
            if now >= item.expires
                && !expired
                    .last()
                    .is_some_and(|&(req, loc)| id == req && position.group == loc.group)
            {
                expired.push((id, position));
            }
        }
        if !expired.is_empty() {
            self.discard(|id, pos| {
                expired
                    .binary_search_by_key(&(id, pos.group), |&(req, loc)| (req, loc.group))
                    .is_ok()
            });
        }
        expired
    }

    /// Cancellation, track retirement and a change of mapping discard only
    /// the affected subscription. Returns the first abandoned object, if any.
    pub fn retire(&mut self, id: RequestId) -> Option<Location> {
        self.delivered.remove(&id);
        self.discard(|request, _| request == id)
    }

    /// A track announced ahead of its catalog turned out to use one
    /// stream per group. QUIC already ordered that stream, so its first
    /// object may be delivered even if numbering did not start at zero.
    pub fn release_group_mapping(&mut self, id: RequestId) -> Vec<T> {
        self.delivered.remove(&id);
        self.pending
            .extract_if(.., |&(request, _), _| request == id)
            .map(|(_, item)| {
                self.bytes -= item.bytes;
                item.object
            })
            .collect()
    }

    pub fn interrupt(&mut self, id: RequestId, group: GroupId) {
        self.discard(|request, pos| request == id && pos.group == group);
    }

    pub fn has_pending(&self, id: RequestId) -> bool {
        self.pending.keys().any(|(request, _)| *request == id)
    }

    /// The caller already checked the alias and active range. A new group's
    /// first deliverable object supersedes old gaps. Later objects in another
    /// group do not, as the prior group's prefix can still arrive.
    pub fn push(
        &mut self,
        now: Instant,
        id: RequestId,
        live: SubscriptionRange,
        location: Location,
        object: T,
        retained_bytes: usize,
    ) -> MoqAdapterResult<OrderedObjects<T>> {
        let mut batch = self.push_fill(now, id, live, location, object, retained_bytes)?;
        if !batch.ready.is_empty() {
            self.drain(id, &mut batch.ready);
        }
        Ok(batch)
    }

    /// Admit an overlapping Fill object into the live ordering window.
    /// Only actual contiguous deliveries advance its position. A narrow
    /// Fill can leave an older hole, and queued live successors wait for FIN.
    pub fn push_fill(
        &mut self,
        now: Instant,
        id: RequestId,
        live: SubscriptionRange,
        location: Location,
        object: T,
        retained_bytes: usize,
    ) -> MoqAdapterResult<OrderedObjects<T>> {
        let mut batch = OrderedObjects {
            skipped: None,
            ready: Vec::new(),
        };
        let Some(first) = live.first_object(location.group) else {
            return Ok(batch);
        };
        let previous = self.delivered.get(&id).copied();
        if previous.is_some_and(|last| location <= last)
            || self.pending.contains_key(&(id, location))
        {
            return Ok(batch);
        }
        let expected = previous
            .filter(|last| last.group == location.group)
            .map_or(first.0, |last| first.0.max(last.object.0.saturating_add(1)));
        if location.object.0 < expected {
            return Ok(batch);
        }
        if location.object.0 != expected {
            let bytes = self.bytes.saturating_add(retained_bytes);
            if self.pending.len() >= DEFAULT_MAX_PENDING_OBJECTS
                || bytes > DEFAULT_MAX_PENDING_BYTES
            {
                return Err(MoqAdapterError::ObjectOrderLimit);
            }
            let expires = now
                .checked_add(DEFAULT_PENDING_TRACK_EXPIRY)
                .ok_or(MoqAdapterError::ObjectOrderLimit)?;
            self.pending.insert(
                (id, location),
                Pending {
                    object,
                    bytes: retained_bytes,
                    expires,
                },
            );
            self.bytes = bytes;
            return Ok(batch);
        }
        if previous.is_none_or(|last| last.group != location.group) {
            batch.skipped =
                self.discard(|request, pos| request == id && pos.group < location.group);
        }
        batch.ready.push(object);
        self.delivered.insert(id, location);
        Ok(batch)
    }

    /// A later Fill can close a hole after live objects have already queued.
    /// Wait for its FIN before releasing any contiguous suffix.
    pub fn after_fill(&mut self, id: RequestId) -> Vec<T> {
        let mut ready = Vec::new();
        self.drain(id, &mut ready);
        ready
    }

    fn drain(&mut self, id: RequestId, ready: &mut Vec<T>) {
        let Some(last) = self.delivered.get_mut(&id) else {
            return;
        };
        while let Some(next) = last.object.0.checked_add(1) {
            let position = Location {
                group: last.group,
                object: ObjectId(next),
            };
            let Some(queued) = self.pending.remove(&(id, position)) else {
                break;
            };
            self.bytes -= queued.bytes;
            ready.push(queued.object);
            *last = position;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use moq_formats::transport::params::LocationFilter;

    use super::*;

    const VIDEO: RequestId = RequestId(2);
    const AUDIO: RequestId = RequestId(4);

    fn at(group: u64, object: u64) -> Location {
        Location {
            group: GroupId(group),
            object: ObjectId(object),
        }
    }

    fn live() -> SubscriptionRange {
        SubscriptionRange::new(LocationFilter::None, None)
    }

    impl ObjectStreamOrder<u64> {
        fn feed(&mut self, id: RequestId, position: Location, source: u64) -> OrderedObjects<u64> {
            self.push(Instant::now(), id, live(), position, source, 4)
                .unwrap()
        }
    }

    #[test]
    fn restores_independent_prefixes_without_relabeling_duplicates_or_crossing_requests() {
        let mut order = ObjectStreamOrder::default();
        assert!(order.feed(VIDEO, at(7, 1), 41).ready.is_empty());
        assert!(order.feed(VIDEO, at(7, 1), 42).ready.is_empty());
        assert!(order.feed(AUDIO, at(7, 1), 43).ready.is_empty());
        assert_eq!(order.bytes, 8);
        assert_eq!(order.feed(AUDIO, at(7, 0), 44).ready, [44, 43]);
        assert_eq!(order.feed(VIDEO, at(7, 0), 45).ready, [45, 41]);
        assert!(order.feed(VIDEO, at(7, 0), 46).ready.is_empty());
        assert!(order.is_empty());
        assert_eq!(order.bytes, 0);
        assert_eq!(order.next_deadline(), None);
    }

    #[test]
    fn next_object_uses_the_accepted_boundary_and_fill_waits_for_fin() {
        let mut order = ObjectStreamOrder::default();
        let range = SubscriptionRange::new(LocationFilter::NextObject, Some(at(9, 6)));
        let now = Instant::now();
        assert!(
            order
                .push(now, VIDEO, range, at(9, 8), 8, 4)
                .unwrap()
                .ready
                .is_empty()
        );
        assert_eq!(
            order.push(now, VIDEO, range, at(9, 7), 7, 4).unwrap().ready,
            [7, 8]
        );
        order.feed(VIDEO, at(9, 11), 11);
        order.feed(VIDEO, at(9, 10), 10);
        assert_eq!(
            order
                .push_fill(now, VIDEO, range, at(9, 9), 9, 4)
                .unwrap()
                .ready,
            [9]
        );
        assert_eq!(order.bytes, 8);
        assert!(
            order
                .push_fill(now, VIDEO, range, at(9, 10), 20, 4)
                .unwrap()
                .ready
                .is_empty()
        );
        assert_eq!(order.after_fill(VIDEO), [10, 11]);
        assert!(order.after_fill(VIDEO).is_empty());
        assert_eq!(order.bytes, 0);
    }

    #[test]
    fn a_sparse_fill_does_not_cover_earlier_objects() {
        let mut order = ObjectStreamOrder::default();
        order.feed(VIDEO, at(1, 1), 1);
        let batch = order
            .push_fill(Instant::now(), VIDEO, live(), at(1, 2), 2, 4)
            .unwrap();
        assert!(batch.ready.is_empty());
        assert!(order.after_fill(VIDEO).is_empty());
        assert!(order.has_pending(VIDEO));
        assert_eq!(order.feed(VIDEO, at(1, 0), 0).ready, [0, 1, 2]);
    }

    #[test]
    fn only_a_deliverable_new_group_can_supersede_an_older_gap() {
        let mut order = ObjectStreamOrder::default();
        order.feed(VIDEO, at(3, 2), 1);
        order.feed(VIDEO, at(4, 1), 2);
        assert_eq!(order.feed(VIDEO, at(3, 0), 3).ready, [3]);
        let batch = order.feed(VIDEO, at(4, 0), 4);
        assert_eq!(batch.skipped, Some(at(3, 2)));
        assert_eq!(batch.ready, [4, 2]);
        assert!(order.feed(VIDEO, at(3, 1), 5).ready.is_empty());
        assert!(order.is_empty());
    }

    #[test]
    fn deadline_retires_the_entire_incomplete_group_only() {
        let mut order = ObjectStreamOrder::default();
        let now = Instant::now();
        let later = now + Duration::from_millis(1);
        order.push(now, VIDEO, live(), at(1, 2), 1, 4).unwrap();
        order.push(later, VIDEO, live(), at(1, 1), 2, 4).unwrap();
        order.push(later, VIDEO, live(), at(2, 1), 3, 4).unwrap();
        order.push(later, AUDIO, live(), at(1, 1), 4, 4).unwrap();
        let end = now + DEFAULT_PENDING_TRACK_EXPIRY;
        assert_eq!(order.next_deadline(), Some(end));
        assert_eq!(order.expire(end), [(VIDEO, at(1, 2))]);
        assert_eq!(order.bytes, 8);
        order.interrupt(VIDEO, GroupId(2));
        assert!(!order.has_pending(VIDEO));
        assert_eq!(order.retire(AUDIO), Some(at(1, 1)));
        assert!(order.is_empty());
        assert_eq!(order.bytes, 0);
    }

    #[test]
    fn a_full_window_allows_the_missing_prefix_and_cancellation_reclaims_capacity() {
        let now = Instant::now();
        let mut order = ObjectStreamOrder::default();
        order
            .push(now, VIDEO, live(), at(1, 1), 1, DEFAULT_MAX_PENDING_BYTES)
            .unwrap();
        assert!(matches!(
            order.push(now, AUDIO, live(), at(1, 1), 2, 1),
            Err(MoqAdapterError::ObjectOrderLimit)
        ));
        assert_eq!(order.feed(VIDEO, at(1, 0), 3).ready, [3, 1]);
        for object in 1..=DEFAULT_MAX_PENDING_OBJECTS as u64 {
            order.feed(AUDIO, at(2, object), object);
        }
        assert!(matches!(
            order.push(now, VIDEO, live(), at(2, 1), 4, 0),
            Err(MoqAdapterError::ObjectOrderLimit)
        ));
        order.retire(AUDIO);
        assert_eq!(order.bytes, 0);
        assert!(order.feed(VIDEO, at(2, 1), 5).ready.is_empty());
        assert_eq!(order.retire(VIDEO), Some(at(2, 1)));
        assert_eq!(order.feed(VIDEO, at(1, 0), 6).ready, [6]);
    }
}
