//! One contiguous, bounded tail per published track. Losing the start of
//! a GOP invalidates full-group bootstrap but leaves its tail fetchable.
use std::collections::VecDeque;

use moq_formats::{
    codec_id::WebCodecsCodec,
    loc::LocProperty,
    primitives::{GroupId, Location, ObjectId, SubgroupId},
    transport::kvp::RawParamValue,
};

use super::{MoqStandardTrackKind, PackagedMoqObject};

const MAX_CACHED_OBJECTS: usize = 4096;
const MAX_CACHED_BYTES: usize = 64 * 1024 * 1024;

/// One immutable view of the publisher's available history. Positions before
/// the retained tail may be Gone. Hiding those positions by returning just a
/// list of objects would incorrectly signal that they never existed (§3.2.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchWindow {
    objects: Vec<PackagedMoqObject>,
    gone: Option<(Location, Location)>,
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

#[derive(Debug)]
pub(super) struct TrackCache {
    objects: VecDeque<PackagedMoqObject>,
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
        self.objects.back()
    }

    pub(super) fn largest(&self) -> Option<Location> {
        self.largest
    }

    pub(super) fn retained(&self) -> Option<(Location, Location)> {
        Some((self.objects.front()?.location(), self.last()?.location()))
    }

    pub(super) fn evicted_through(&self) -> Option<Location> {
        self.evicted
    }

    pub(super) fn push(&mut self, object: &PackagedMoqObject) {
        self.push_bounded(object, MAX_CACHED_OBJECTS, MAX_CACHED_BYTES);
    }

    fn push_bounded(&mut self, object: &PackagedMoqObject, max_objects: usize, max_bytes: usize) {
        debug_assert!(self.largest.is_none_or(|last| object.location() > last));
        self.largest = Some(object.location());
        let object = object.clone();
        self.bytes = self.bytes.saturating_add(object.retained_bytes());
        if self
            .last()
            .is_none_or(|prev| prev.group_id != object.group_id)
        {
            self.groups += 1;
        }
        self.objects.push_back(object);
        while self.groups > self.max_groups
            || self.objects.len() > max_objects
            || self.bytes > max_bytes
        {
            let old = self
                .objects
                .pop_front()
                .expect("a nonempty cache exceeded a limit");
            if self
                .objects
                .front()
                .is_none_or(|next| next.group_id != old.group_id)
            {
                self.groups -= 1;
            }
            self.bytes = self.bytes.saturating_sub(old.retained_bytes());
            self.evicted = Some(old.location());
        }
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
        if let Some(last) = window.objects.last() {
            let after = self.objects.partition_point(|o| o.location() <= end);
            let closed = match self.objects.get(after) {
                Some(next) => next.group_id != last.group_id,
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
            .partition_point(|object| object.location() < start);
        let to = self
            .objects
            .partition_point(|object| object.location() <= end);
        self.objects.range(from..to).cloned().collect()
    }

    pub(super) fn complete_last_group(&self) -> Vec<PackagedMoqObject> {
        let Some(last) = self.last() else {
            return Vec::new();
        };
        let from = self
            .objects
            .partition_point(|object| object.group_id < last.group_id);
        if self.objects[from].object_id != ObjectId(0) {
            return Vec::new();
        }
        self.objects.range(from..).cloned().collect()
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
    fn bounded_tail_reports_eviction_without_replaying_a_partial_group() {
        let mut cache = TrackCache::new(2);
        let a = sample(1, 0);
        let b = sample(1, 1);
        let c = sample(1, 2);
        let limit = a.retained_bytes() * 2;
        for item in [&a, &b, &c] {
            cache.push_bounded(item, 100, limit);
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
        cache.push_bounded(&d, 2, usize::MAX);
        assert_eq!(cache.evicted_through(), Some(b.location()));
        assert_eq!(
            cache.complete_last_group().as_slice(),
            std::slice::from_ref(&d)
        );
        let e = sample(3, 0);
        cache.push(&e);
        assert_eq!(cache.evicted_through(), Some(c.location()));
        assert_eq!(cache.retained(), Some((d.location(), e.location())));
        let f = sample(3, 1);
        cache.push_bounded(&f, 10, f.retained_bytes() - 1);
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
        let [a, b, c, d] = [sample(5, 0), sample(5, 1), sample(6, 0), sample(6, 1)];
        for obj in [&a, &b, &c, &d] {
            cache.push_bounded(obj, 3, usize::MAX);
        }
        let snapshot = |start, end| cache.window(start, end, GroupId(5), Some(GroupId(6)));
        let old = snapshot(Location::ZERO, a.location());
        assert_eq!(old.gone(), Some((Location::ZERO, a.location())));
        assert!(old.objects().is_empty());
        let partial = snapshot(a.location(), c.location());
        assert_eq!(partial.gone(), Some((a.location(), a.location())));
        assert_eq!(partial.objects(), &[b.clone(), c.clone()]);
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
    }

    #[test]
    fn prior_generation_is_gone_even_before_the_first_new_eviction() {
        let mut cache = TrackCache::new(1);
        let a = sample(3, 0);
        cache.push(&a);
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
