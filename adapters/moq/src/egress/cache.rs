//! One contiguous, bounded tail per published track. Losing the start of
//! a GOP invalidates full-group bootstrap but leaves its tail fetchable.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use moq_formats::{
    codec_id::WebCodecsCodec,
    loc::LocProperty,
    primitives::{GroupId, Location, ObjectId, SubgroupId},
    transport::kvp::RawParamValue,
};

use super::{MoqStandardTrackKind, PackagedMoqObject};

/// Each media object remains eligible for replay for at most this much
/// monotonic time. Media timestamps and subsequent reads never refresh it.
pub const MAX_CACHED_MEDIA_AGE: Duration = Duration::from_secs(30);
const MAX_CACHED_OBJECTS: usize = 4096;
const MAX_CACHED_BYTES: usize = 64 * 1024 * 1024;

/// One immutable view of the publisher's available history. Positions before
/// the retained tail may be Gone. Hiding those positions by returning just a
/// list of objects would incorrectly signal that they never existed (§3.2.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchWindow {
    objects: Vec<PackagedMoqObject>,
    gone: Option<(Location, Location)>,
    // An evicted group may end before the requested upper bound, with no
    // retained object to delimit its missing suffix in descending order.
    absent_tail: Option<Location>,
    subgroup: Option<SubgroupId>,
    closed_through: Option<GroupId>,
    track_end: Option<Location>,
}

impl FetchWindow {
    /// A complete contiguous selection, with no prior eviction or known end.
    pub fn from_objects(objects: Vec<PackagedMoqObject>) -> Self {
        Self {
            objects,
            gone: None,
            absent_tail: None,
            subgroup: Some(SubgroupId(0)),
            closed_through: None,
            track_end: None,
        }
    }

    pub fn objects(&self) -> &[PackagedMoqObject] {
        &self.objects
    }

    /// The inclusive, request-clipped prefix the original publisher cannot
    /// reconstruct. Its wire position depends on the requested group order.
    pub fn gone(&self) -> Option<(Location, Location)> {
        self.gone
    }

    /// Last requested position of the known absent suffix of the Gone group.
    pub fn absent_tail(&self) -> Option<Location> {
        self.absent_tail
    }

    pub fn with_datagram_delivery(mut self) -> Self {
        self.subgroup = None;
        self
    }

    pub fn subgroup_id(&self) -> Option<SubgroupId> {
        self.subgroup
    }

    pub fn with_track_end(mut self, last: Location) -> Self {
        if self.objects.last().is_some_and(|o| o.location() == last) {
            self.track_end = Some(last);
        }
        self
    }

    pub fn track_end(&self) -> Option<Location> {
        self.track_end
    }

    pub fn ends_group(&self, group: GroupId) -> bool {
        self.closed_through.is_some_and(|last| group <= last)
    }
}

impl PackagedMoqObject {
    pub const fn location(&self) -> Location {
        Location {
            group: self.group_id,
            object: self.object_id,
        }
    }

    /// Charge each retained object, including the property vector and
    /// initialization bytes. Shared Bytes are deliberately charged in full.
    pub fn retained_bytes(&self) -> usize {
        let mut total = size_of::<Self>()
            .saturating_add(self.payload.len())
            .saturating_add(
                self.properties
                    .capacity()
                    .saturating_mul(size_of::<LocProperty>()),
            );
        for p in &self.properties {
            let extra = match p {
                LocProperty::VideoConfig(data) | LocProperty::AudioConfig(data) => data.len(),
                LocProperty::CodecString(WebCodecsCodec::Custom(value)) => value.capacity(),
                LocProperty::Unknown(pair) => match &pair.value {
                    RawParamValue::Bytes(data) => data.len(),
                    _ => 0,
                },
                _ => 0,
            };
            total = total.saturating_add(extra);
        }
        total
    }
}

/// Only the history queue owns expiration metadata. Neither the live object
/// nor an already frozen FETCH response carries a reference to this queue.
#[derive(Debug)]
struct CachedObject {
    object: PackagedMoqObject,
    expires_at: Option<Instant>,
}

impl CachedObject {
    fn retained_bytes(&self) -> usize {
        self.object
            .retained_bytes()
            .saturating_add(size_of::<Self>() - size_of::<PackagedMoqObject>())
    }
}

#[derive(Debug)]
pub(super) struct TrackCache {
    objects: VecDeque<CachedObject>,
    groups: usize,
    bytes: usize,
    max_groups: usize,
    largest: Option<Location>,
    evicted: Option<Location>,
}

impl TrackCache {
    pub(super) fn new(max_groups: usize) -> Self {
        Self {
            objects: VecDeque::new(),
            groups: 0,
            bytes: 0,
            max_groups: max_groups.max(1),
            largest: None,
            evicted: None,
        }
    }

    pub(super) fn last(&self) -> Option<&PackagedMoqObject> {
        self.objects.back().map(|entry| &entry.object)
    }

    pub(super) fn largest(&self) -> Option<Location> {
        self.largest
    }

    pub(super) fn retained(&self) -> Option<(Location, Location)> {
        Some((
            self.objects.front()?.object.location(),
            self.last()?.location(),
        ))
    }

    pub(super) fn evicted_through(&self) -> Option<Location> {
        self.evicted
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.objects.front()?.expires_at
    }

    pub(super) fn expire(&mut self, now: Instant) {
        while self.deadline().is_some_and(|deadline| now >= deadline) {
            self.evict_front();
        }
    }

    pub(super) fn push_catalog(&mut self, object: &PackagedMoqObject) {
        debug_assert_eq!(object.track, MoqStandardTrackKind::Catalog);
        self.push_bounded(object, None, 1, MAX_CACHED_BYTES);
    }

    pub(super) fn push_media(&mut self, now: Instant, object: &PackagedMoqObject) {
        debug_assert_ne!(object.track, MoqStandardTrackKind::Catalog);
        let Some(deadline) = now.checked_add(MAX_CACHED_MEDIA_AGE) else {
            // An unschedulable object may still go live. Its entire prefix
            // must be Gone to avoid a hole in the contiguous retained tail.
            self.withdraw();
            self.largest = Some(object.location());
            self.evicted = self.largest;
            return;
        };
        // A regressing driver clock must not move an older object's deadline
        // or put the new object ahead of the queue head in expiration order.
        let last = self.objects.back().and_then(|entry| entry.expires_at);
        let deadline = last.map_or(deadline, |last| last.max(deadline));
        self.push_bounded(object, Some(deadline), MAX_CACHED_OBJECTS, MAX_CACHED_BYTES);
    }

    fn push_bounded(
        &mut self,
        object: &PackagedMoqObject,
        expires_at: Option<Instant>,
        max_objects: usize,
        max_bytes: usize,
    ) {
        debug_assert!(self.largest.is_none_or(|last| object.location() > last));
        self.largest = Some(object.location());
        if self
            .last()
            .is_none_or(|prev| prev.group_id != object.group_id)
        {
            self.groups += 1;
        }
        let entry = CachedObject {
            object: object.clone(),
            expires_at,
        };
        self.bytes = self.bytes.saturating_add(entry.retained_bytes());
        self.objects.push_back(entry);
        while self.groups > self.max_groups
            || self.objects.len() > max_objects
            || self.bytes > max_bytes
        {
            self.evict_front();
        }
    }

    fn evict_front(&mut self) {
        let old = self
            .objects
            .pop_front()
            .expect("nonempty cache for eviction");
        if self
            .objects
            .front()
            .is_none_or(|next| next.object.group_id != old.object.group_id)
        {
            self.groups -= 1;
        }
        self.bytes = self.bytes.saturating_sub(old.retained_bytes());
        self.evicted = Some(old.object.location());
    }

    pub(super) fn withdraw(&mut self) {
        if let Some(last) = self.largest.take() {
            self.evicted = Some(last);
        }
        self.objects.clear();
        self.groups = 0;
        self.bytes = 0;
    }

    pub(super) fn window(
        &self,
        start: Location,
        end: Location,
        initial_group: GroupId,
        open_group: Option<GroupId>,
    ) -> FetchWindow {
        let mut window = FetchWindow::from_objects(self.range(start, end));
        if start > end {
            return window;
        }
        // Group IDs allocated to previous publication generations must never
        // be reinterpreted as gaps within this generation (§2.1.2).
        let before_generation = initial_group.0.checked_sub(1).map(|g| Location {
            group: GroupId(g),
            object: ObjectId(u64::MAX),
        });
        window.gone = self
            .evicted
            .or(before_generation)
            .filter(|past| start <= *past)
            .map(|past| (start, past.min(end)));
        if let Some((_, past)) = window.gone
            && window
                .objects
                .first()
                .is_none_or(|obj| obj.group_id != past.group)
        {
            let limit = if past.group == end.group {
                end.object
            } else {
                ObjectId(u64::MAX)
            };
            if past.object < limit {
                window.absent_tail = Some(Location {
                    group: past.group,
                    object: limit,
                });
            }
        }
        if let Some(last) = window.objects.last() {
            let after = self
                .objects
                .partition_point(|entry| entry.object.location() <= end);
            let closed = match self.objects.get(after) {
                Some(next) => next.object.group_id != last.group_id,
                None => {
                    last.track == MoqStandardTrackKind::Catalog || open_group != Some(last.group_id)
                }
            };
            window.closed_through = if closed {
                Some(last.group_id)
            } else {
                last.group_id.0.checked_sub(1).map(GroupId)
            };
        }
        window
    }

    fn range(&self, start: Location, end: Location) -> Vec<PackagedMoqObject> {
        if end < start {
            return Vec::new();
        }
        let from = self
            .objects
            .partition_point(|entry| entry.object.location() < start);
        let to = self
            .objects
            .partition_point(|entry| entry.object.location() <= end);
        self.objects
            .range(from..to)
            .map(|entry| entry.object.clone())
            .collect()
    }

    pub(super) fn complete_last_group(&self) -> Vec<PackagedMoqObject> {
        let Some(last) = self.last() else {
            return Vec::new();
        };
        let from = self
            .objects
            .partition_point(|entry| entry.object.group_id < last.group_id);
        if self.objects[from].object.object_id != ObjectId(0) {
            return Vec::new();
        }
        self.objects
            .range(from..)
            .map(|entry| entry.object.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::egress::MoqStandardTrackKind;
    use moq_formats::primitives::{GroupId, PublisherPriority};
    use tokio_util::bytes::Bytes;

    fn sample(group: u64, object: u64) -> PackagedMoqObject {
        PackagedMoqObject {
            track: MoqStandardTrackKind::Video,
            group_id: GroupId(group),
            object_id: ObjectId(object),
            publisher_priority: PublisherPriority::default(),
            properties: vec![LocProperty::VideoConfig(Bytes::from_static(
                b"configuration",
            ))],
            payload: Bytes::from_static(b"frame"),
            is_keyframe: object == 0,
        }
    }

    #[test]
    fn clock_regression_neither_extends_a_deadline_nor_hides_older_entries() {
        let now = Instant::now();
        let later = now + Duration::from_secs(2);
        let [a, b, c] = [sample(1, 0), sample(1, 1), sample(2, 0)];
        let mut cache = TrackCache::new(2);
        cache.push_media(now, &a);
        cache.push_media(later, &b);
        cache.push_media(now, &c);
        assert_eq!(cache.deadline(), Some(now + MAX_CACHED_MEDIA_AGE));
        cache.expire(now + MAX_CACHED_MEDIA_AGE);
        assert_eq!(cache.retained(), Some((b.location(), c.location())));
        assert_eq!(cache.deadline(), Some(later + MAX_CACHED_MEDIA_AGE));
        cache.expire(now);
        assert_eq!(cache.deadline(), Some(later + MAX_CACHED_MEDIA_AGE));
        cache.expire(later + MAX_CACHED_MEDIA_AGE);
        assert_eq!((cache.groups, cache.bytes), (0, 0));
        assert_eq!(cache.deadline(), None);
        assert_eq!(cache.evicted_through(), Some(c.location()));
    }

    #[test]
    fn bounded_tail_reports_eviction_without_replaying_a_partial_group() {
        let now = Instant::now();
        let deadline = Some(now + MAX_CACHED_MEDIA_AGE);
        let mut cache = TrackCache::new(2);
        let a = sample(1, 0);
        let b = sample(1, 1);
        let c = sample(1, 2);
        let bytes = a.retained_bytes() + size_of::<Option<Instant>>();
        let limit = bytes * 2;
        for item in [&a, &b, &c] {
            cache.push_bounded(item, deadline, 100, limit);
        }
        assert_eq!(cache.evicted_through(), Some(a.location()));
        assert_eq!(cache.retained(), Some((b.location(), c.location())));
        assert_eq!(
            cache.range(a.location(), c.location()),
            [b.clone(), c.clone()]
        );
        assert!(cache.complete_last_group().is_empty());
        assert!(cache.range(c.location(), a.location()).is_empty());
        let d = sample(2, 0);
        cache.push_bounded(&d, deadline, 2, usize::MAX);
        assert_eq!(cache.evicted_through(), Some(b.location()));
        assert_eq!(
            cache.complete_last_group().as_slice(),
            std::slice::from_ref(&d)
        );
        let e = sample(3, 0);
        cache.push_media(now, &e);
        assert_eq!(cache.evicted_through(), Some(c.location()));
        assert_eq!(cache.retained(), Some((d.location(), e.location())));
        let f = sample(3, 1);
        // The payload and properties alone fit, the queued deadline does not.
        cache.push_bounded(&f, deadline, 10, f.retained_bytes());
        assert_eq!(cache.retained(), None);
        assert_eq!(cache.largest(), Some(f.location()));
        assert_eq!(cache.evicted_through(), Some(f.location()));
        cache.withdraw();
        assert_eq!(cache.largest(), None);
        assert_eq!(cache.evicted_through(), Some(f.location()));
    }

    #[test]
    fn window_freezes_clipped_evictions_and_proven_group_boundaries() {
        let mut cache = TrackCache::new(3);
        let deadline = Some(Instant::now() + MAX_CACHED_MEDIA_AGE);
        let [a, b, c, d] = [sample(5, 0), sample(5, 1), sample(6, 0), sample(6, 1)];
        for obj in [&a, &b, &c, &d] {
            cache.push_bounded(obj, deadline, 3, usize::MAX);
        }
        let snapshot = |start, end| cache.window(start, end, GroupId(5), Some(GroupId(6)));
        let old = snapshot(Location::ZERO, a.location());
        assert_eq!(old.gone(), Some((Location::ZERO, a.location())));
        assert!(old.objects().is_empty());
        assert_eq!(old.absent_tail(), None);
        let partial = snapshot(a.location(), c.location());
        assert_eq!(partial.gone(), Some((a.location(), a.location())));
        assert_eq!(partial.objects(), &[b.clone(), c.clone()]);
        assert_eq!(partial.absent_tail(), None);
        assert!(partial.ends_group(GroupId(5)));
        assert!(!partial.ends_group(GroupId(6)));
        assert_eq!(partial.with_track_end(d.location()).track_end(), None);
        let live = snapshot(b.location(), d.location()).with_datagram_delivery();
        assert_eq!(live.gone(), None);
        assert_eq!(live.subgroup_id(), None);
        assert!(!live.ends_group(GroupId(6)));
        let frozen = live.with_track_end(d.location());
        cache.withdraw();
        assert_eq!(frozen.track_end(), Some(d.location()));
        assert_eq!(frozen.objects(), &[b, c, d]);
        let later = sample(6, 9).location();
        let tail = cache.window(Location::ZERO, later, GroupId(5), None);
        assert_eq!(tail.absent_tail(), Some(later));
    }

    #[test]
    fn prior_generation_is_gone_even_before_the_first_new_eviction() {
        let mut cache = TrackCache::new(1);
        let a = sample(3, 0);
        cache.push_media(Instant::now(), &a);
        let window = cache.window(Location::ZERO, a.location(), GroupId(3), None);
        assert_eq!(
            window.gone(),
            Some((
                Location::ZERO,
                Location {
                    group: GroupId(2),
                    object: ObjectId(u64::MAX)
                }
            ))
        );
        assert!(window.ends_group(GroupId(3)));
        assert_eq!(window.objects(), &[a]);
        assert_eq!(window.subgroup_id(), Some(SubgroupId(0)));
    }
}
