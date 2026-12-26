//! One contiguous, bounded tail per published track. Losing the start of
//! a GOP invalidates full-group bootstrap but leaves its tail fetchable.
use std::collections::VecDeque;

use moq_formats::{
    codec_id::WebCodecsCodec,
    loc::LocProperty,
    primitives::{Location, ObjectId},
    transport::kvp::RawParamValue,
};

use super::PackagedMoqObject;

const MAX_CACHED_OBJECTS: usize = 4096;
const MAX_CACHED_BYTES: usize = 64 * 1024 * 1024;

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

    pub(super) fn range(&self, start: Location, end: Location) -> Vec<PackagedMoqObject> {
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
}
