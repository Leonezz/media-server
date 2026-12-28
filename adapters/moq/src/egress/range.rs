//! Resolve live subscriptions and historical ranges against the same
//! publisher snapshot. This module owns no media, cache, or session state.
use moq_formats::{
    primitives::{GroupId, Location, ObjectId, SubscriberPriority},
    transport::{
        messages::{RequestUpdateMessage, SubscribeRequest},
        params::{GroupOrder, LocationFilter, MessageParameter},
    },
};

use super::PackagedMoqObject;

/// Publisher-side delivery options shared by subscriber- and
/// publisher-initiated subscriptions. Do not persist fill parameters:
/// each fill is a separate request tied to its own snapshot (§3.4.1).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SubscriptionSettings {
    pub filter: LocationFilter,
    pub order: GroupOrder,
    pub priority: SubscriberPriority,
    pub paused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FillSettings {
    pub filter: LocationFilter,
    pub order: GroupOrder,
    pub priority: SubscriberPriority,
}

impl SubscriptionSettings {
    pub fn new(request: &SubscribeRequest) -> Self {
        Self::from_parameters(&request.parameters)
    }

    /// Both local publishers prefer ascending group order (§9.19.8).
    pub fn from_parameters(parameters: &[MessageParameter]) -> Self {
        Self::default().apply(parameters)
    }

    pub fn updated(self, update: &RequestUpdateMessage) -> Self {
        self.apply(&update.parameters)
    }

    /// The request grammar already checked allowed parameters and duplicates.
    /// Omitted values retain their effective settings, including an explicit
    /// `None` location filter overriding any prior selection.
    fn apply(mut self, parameters: &[MessageParameter]) -> Self {
        for parameter in parameters {
            match parameter {
                MessageParameter::LocationFilter(filter) => self.filter = *filter,
                MessageParameter::GroupOrder(order) => self.order = *order,
                MessageParameter::SubscriberPriority(priority) => self.priority = *priority,
                MessageParameter::Paused(paused) => self.paused = *paused,
                _ => {}
            }
        }
        self
    }

    /// An empty FILL_PARAMETERS inherits the current live selection, while
    /// omission or a paused subscription opens no fill stream (§§3.4, 9.19.15).
    pub fn fill(self, parameters: Option<&[MessageParameter]>) -> Option<FillSettings> {
        if self.paused {
            return None;
        }
        let effective = self.apply(parameters?);
        Some(FillSettings {
            filter: effective.filter,
            order: effective.order,
            priority: effective.priority,
        })
    }
}

/// A subscription filter resolved once against the publisher's snapshot (§3.3.1).
/// Keep the exclusive Next Object boundary even at the end of the ID space.
#[derive(Debug, Clone, Copy)]
pub struct SubscriptionRange {
    start: std::ops::Bound<Location>,
    end: Option<Location>,
}

impl SubscriptionRange {
    /// Inclusive final location, if the resolved interval has a finite end.
    pub const fn end(&self) -> Option<Location> {
        self.end
    }

    pub fn new(filter: LocationFilter, latest: Option<Location>) -> Self {
        use std::ops::Bound::{Excluded, Included};
        let (start, end) = match filter {
            LocationFilter::None => (Included(Location::ZERO), None),
            LocationFilter::NextObject => (latest.map_or(Included(Location::ZERO), Excluded), None),
            LocationFilter::RelativeStart { groups } => {
                // §9.19.9 clamps AFTER computing Largest.Group + 1 - StartGroup.
                let group = latest.map_or(0, |last| {
                    (u128::from(last.group.0) + 1)
                        .saturating_sub(u128::from(groups))
                        .min(u128::from(u64::MAX)) as u64
                });
                (
                    Included(Location {
                        group: GroupId(group),
                        object: ObjectId(0),
                    }),
                    None,
                )
            }
            LocationFilter::AbsoluteStart { start } => (Included(start), None),
            LocationFilter::AbsoluteGroupRange { start, end_group } => (
                Included(start),
                Some(Location {
                    group: end_group,
                    object: ObjectId(u64::MAX),
                }),
            ),
            LocationFilter::AbsoluteRange { start, end } => (Included(start), Some(end)),
        };
        Self { start, end }
    }

    /// A standalone FETCH may only select absolute locations (§3.2). A missing
    /// range is INVALID_RANGE, distinct from a valid range with no cached data.
    pub fn fetch(
        filter: LocationFilter,
        largest: Option<Location>,
    ) -> Option<(Location, Location)> {
        match filter {
            LocationFilter::RelativeStart { .. } | LocationFilter::NextObject => None,
            _ => Self::fill(filter, largest),
        }
    }

    /// Resolve the effective nested LOCATION_FILTER (or the subscription's
    /// filter when omitted). Empty ranges open no fill stream (§3.4).
    pub fn fill(filter: LocationFilter, largest: Option<Location>) -> Option<(Location, Location)> {
        let latest = largest?;
        let range = Self::new(filter, largest);
        let std::ops::Bound::Included(start) = range.start else {
            return None;
        };
        let end = range.end.map_or(latest, |end| end.min(latest));
        (start <= end).then_some((start, end))
    }

    /// First permitted Object ID within a group. Never rewind a Next Object
    /// subscription to zero when its frozen boundary is inside this group.
    pub(crate) fn first_object(self, group: GroupId) -> Option<ObjectId> {
        use std::ops::Bound;
        let object = match self.start {
            Bound::Included(start) if start.group == group => start.object,
            Bound::Excluded(start) if start.group == group => {
                ObjectId(start.object.0.checked_add(1)?)
            }
            _ => ObjectId(0),
        };
        let first = Location { group, object };
        self.permits(first, first).then_some(object)
    }

    /// A subgroup header identifies a group before any object IDs are known.
    pub fn intersects_group(&self, group: GroupId) -> bool {
        use std::ops::Bound;
        let last = Location {
            group,
            object: ObjectId(u64::MAX),
        };
        let starts_in_time = match self.start {
            Bound::Included(start) => start <= last,
            Bound::Excluded(start) => start < last,
            Bound::Unbounded => true,
        };
        starts_in_time && self.end.is_none_or(|end| group <= end.group)
    }

    pub fn permits(&self, first: Location, last: Location) -> bool {
        use std::ops::{Bound, RangeBounds};
        let bounds = (
            self.start,
            self.end.map_or(Bound::Unbounded, Bound::Included),
        );
        first <= last && bounds.contains(&first) && bounds.contains(&last)
    }

    /// Test a REQUEST_UPDATE against the originally authorized range.
    /// Coordinates are discrete: (g, MAX] has its successor at (g+1, 0).
    /// The exclusive uppermost location has no successor and selects nothing.
    pub fn is_subset_of(&self, parent: &SubscriptionRange) -> bool {
        use std::ops::Bound::{Excluded, Included, Unbounded};
        const LAST: Location = Location {
            group: GroupId(u64::MAX),
            object: ObjectId(u64::MAX),
        };
        let first = match self.start {
            Included(location) => location,
            Unbounded => Location::ZERO,
            Excluded(location) => {
                if let Some(next) = location.object.0.checked_add(1) {
                    Location {
                        group: location.group,
                        object: ObjectId(next),
                    }
                } else if let Some(group) = location.group.0.checked_add(1) {
                    Location {
                        group: GroupId(group),
                        object: ObjectId(0),
                    }
                } else {
                    return true;
                }
            }
        };
        let last = self.end.unwrap_or(LAST);
        first > last || parent.permits(first, last)
    }

    pub fn includes(&self, object: &PackagedMoqObject) -> bool {
        let location = object.location();
        self.permits(location, location)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_inherits_live_settings_without_overwriting_them_or_surviving_pause() {
        use moq_formats::primitives::{FullTrackName, RequestId, TrackNamespace};

        let mut request = SubscribeRequest {
            request_id: RequestId(0),
            track: FullTrackName::new(TrackNamespace::from_yams_stream("live", "test"), "video"),
            parameters: vec![],
        };
        let defaults = SubscriptionSettings::new(&request);
        assert_eq!(defaults.filter, LocationFilter::None);
        assert_eq!(defaults.order, GroupOrder::Ascending);
        assert_eq!(defaults.priority, SubscriberPriority::default());
        assert!(!defaults.paused);
        assert_eq!(defaults.fill(request.fill_parameters()), None);

        let nested = vec![
            MessageParameter::LocationFilter(LocationFilter::RelativeStart { groups: 1 }),
            MessageParameter::GroupOrder(GroupOrder::Ascending),
            MessageParameter::SubscriberPriority(SubscriberPriority(0)),
        ];
        request.parameters = vec![
            MessageParameter::LocationFilter(LocationFilter::NextObject),
            MessageParameter::GroupOrder(GroupOrder::Descending),
            MessageParameter::SubscriberPriority(SubscriberPriority(5)),
            MessageParameter::FillParameters(nested.clone()),
        ];
        let live = SubscriptionSettings::new(&request);
        assert_eq!(live.priority, SubscriberPriority(5));
        assert_eq!(
            live,
            SubscriptionSettings::from_parameters(&request.parameters)
        );
        assert_eq!(
            live.fill(request.fill_parameters()),
            Some(FillSettings {
                filter: LocationFilter::RelativeStart { groups: 1 },
                order: GroupOrder::Ascending,
                priority: SubscriberPriority(0),
            })
        );
        assert_eq!(
            live.fill(Some(&[])),
            Some(FillSettings {
                filter: LocationFilter::NextObject,
                order: GroupOrder::Descending,
                priority: SubscriberPriority(5),
            })
        );

        let mut update = RequestUpdateMessage {
            request_id: RequestId(2),
            parameters: vec![
                MessageParameter::Paused(true),
                MessageParameter::FillParameters(nested),
            ],
        };
        let paused = live.updated(&update);
        assert_eq!(paused.fill(update.fill_parameters()), None);
        update.parameters = vec![MessageParameter::Paused(false)];
        let resumed = paused.updated(&update);
        assert_eq!(resumed, live);
        assert_eq!(resumed.fill(update.fill_parameters()), None);
        update.parameters = vec![
            MessageParameter::LocationFilter(LocationFilter::None),
            MessageParameter::SubscriberPriority(SubscriberPriority(9)),
            MessageParameter::FillParameters(vec![]),
        ];
        let reset = resumed.updated(&update);
        assert_eq!(
            reset.fill(update.fill_parameters()),
            Some(FillSettings {
                filter: LocationFilter::None,
                order: GroupOrder::Descending,
                priority: SubscriberPriority(9),
            })
        );
        update.parameters = vec![MessageParameter::FillParameters(vec![
            MessageParameter::SubscriberPriority(SubscriberPriority(255)),
        ])];
        let updated = reset.updated(&update);
        assert_eq!(updated.priority, SubscriberPriority(9));
        assert_eq!(
            updated.fill(update.fill_parameters()).unwrap().priority,
            SubscriberPriority(255)
        );
        assert_eq!(
            updated.fill(Some(&[])).unwrap().priority,
            SubscriberPriority(9)
        );
    }

    #[test]
    fn advertised_track_defaults_match_packaging_and_opt_out() {
        use super::super::MoqStandardTrackKind::{Audio, Catalog, Video};
        use moq_formats::transport::params::TrackPropertySummary;

        for kind in [Catalog, Video, Audio] {
            assert!(kind.track_properties(false).is_empty());
            let summary = TrackPropertySummary::parse(&kind.track_properties(true)).unwrap();
            assert!(!summary.malformed);
            assert_eq!(summary.default_group_order, GroupOrder::Ascending);
            assert_eq!(
                summary.default_publisher_priority,
                kind.default_publisher_priority()
            );
            assert_eq!(summary.dynamic_groups, kind == Video);
        }
    }

    #[test]
    fn updates_may_narrow_but_never_extend_the_authorized_locations() {
        let at = |g, o| Location {
            group: GroupId(g),
            object: ObjectId(o),
        };
        let range =
            |start, end| SubscriptionRange::new(LocationFilter::AbsoluteRange { start, end }, None);
        let after = |last| SubscriptionRange::new(LocationFilter::NextObject, Some(last));
        let max = at(u64::MAX, u64::MAX);
        let finite = range(at(3, 5), at(7, 1));
        assert!(finite.is_subset_of(&finite));
        assert!(range(at(3, 5), at(4, 0)).is_subset_of(&finite));
        assert!(range(at(6, 0), at(7, 1)).is_subset_of(&finite));
        assert!(!range(at(3, 4), at(4, 0)).is_subset_of(&finite));
        assert!(!range(at(6, 0), at(7, 2)).is_subset_of(&finite));
        assert!(!after(at(3, 5)).is_subset_of(&finite));
        assert!(after(max).is_subset_of(&finite));
        assert!(after(max).is_subset_of(&after(max)));
        assert!(!range(max, max).is_subset_of(&after(max)));
        assert!(!range(at(3, 5), at(3, 5)).is_subset_of(&after(at(3, 5))));
        assert!(range(at(3, 6), max).is_subset_of(&after(at(3, 5))));
        assert!(after(at(3, 5)).is_subset_of(&range(at(3, 6), max)));
        assert!(after(at(4, u64::MAX)).is_subset_of(&range(at(5, 0), max)));
        assert!(range(at(5, 0), max).is_subset_of(&after(at(4, u64::MAX))));
        assert!(range(at(3, 2), at(3, 1)).is_subset_of(&after(max)));
    }

    #[test]
    fn subgroup_headers_respect_exclusive_starts_and_inclusive_group_ends() {
        let next = |group, object| {
            SubscriptionRange::new(
                LocationFilter::NextObject,
                Some(Location {
                    group: GroupId(group),
                    object: ObjectId(object),
                }),
            )
        };
        assert!(next(2, u64::MAX - 1).intersects_group(GroupId(2)));
        assert!(!next(2, u64::MAX).intersects_group(GroupId(2)));
        assert!(next(2, u64::MAX).intersects_group(GroupId(3)));
        assert!(!next(u64::MAX, u64::MAX).intersects_group(GroupId(u64::MAX)));
        let range = SubscriptionRange::new(
            LocationFilter::AbsoluteGroupRange {
                start: Location {
                    group: GroupId(2),
                    object: ObjectId(u64::MAX),
                },
                end_group: GroupId(3),
            },
            None,
        );
        assert!(!range.intersects_group(GroupId(1)));
        assert!(range.intersects_group(GroupId(2)));
        assert!(range.intersects_group(GroupId(3)));
        assert!(!range.intersects_group(GroupId(4)));
    }

    #[test]
    fn historical_ranges_use_the_exact_snapshot_and_keep_live_separate() {
        let at = |g, o| Location {
            group: GroupId(g),
            object: ObjectId(o),
        };
        let l = at(42, 7);
        let latest = Some(l);
        let relative = |groups| LocationFilter::RelativeStart { groups };
        let live = SubscriptionRange::new(LocationFilter::NextObject, latest);
        assert!(!live.permits(l, l));
        assert!(live.permits(at(42, 8), at(43, 0)));
        assert!(
            SubscriptionRange::new(LocationFilter::NextObject, None)
                .permits(Location::ZERO, Location::ZERO)
        );
        for (filter, expected) in [
            (LocationFilter::None, Some((Location::ZERO, l))),
            (LocationFilter::NextObject, None),
            (relative(0), None),
            (relative(1), Some((at(42, 0), l))),
            (relative(2), Some((at(41, 0), l))),
            (relative(u64::MAX), Some((Location::ZERO, l))),
            (
                LocationFilter::AbsoluteStart { start: at(42, 4) },
                Some((at(42, 4), l)),
            ),
            (LocationFilter::AbsoluteStart { start: at(43, 0) }, None),
            (
                LocationFilter::AbsoluteGroupRange {
                    start: at(41, 7),
                    end_group: GroupId(41),
                },
                Some((at(41, 7), at(41, u64::MAX))),
            ),
            (
                LocationFilter::AbsoluteRange {
                    start: l,
                    end: at(43, 1),
                },
                Some((l, l)),
            ),
            (
                LocationFilter::AbsoluteRange {
                    start: at(40, 6),
                    end: at(41, 9),
                },
                Some((at(40, 6), at(41, 9))),
            ),
            (
                LocationFilter::AbsoluteRange {
                    start: l,
                    end: at(42, 6),
                },
                None,
            ),
        ] {
            assert_eq!(
                SubscriptionRange::fill(filter, latest),
                expected,
                "{filter:?}"
            );
            let standalone = match filter {
                LocationFilter::RelativeStart { .. } => None,
                _ => expected,
            };
            assert_eq!(
                SubscriptionRange::fetch(filter, latest),
                standalone,
                "{filter:?}"
            );
            assert_eq!(SubscriptionRange::fetch(filter, None), None);
            assert_eq!(SubscriptionRange::fill(filter, None), None);
        }
        let hi = at(u64::MAX, u64::MAX);
        assert!(!SubscriptionRange::new(LocationFilter::NextObject, Some(hi)).permits(hi, hi));
        assert_eq!(
            SubscriptionRange::fill(relative(1), Some(hi)),
            Some((at(u64::MAX, 0), hi))
        );
        let next_group = SubscriptionRange::new(relative(0), latest);
        assert!(!next_group.permits(at(42, 8), at(42, 8)));
        assert!(next_group.permits(at(43, 0), at(43, 0)));
        let range = SubscriptionRange::new(
            LocationFilter::AbsoluteRange {
                start: at(42, 1),
                end: l,
            },
            latest,
        );
        assert!(range.permits(at(42, 1), l));
        assert!(!range.permits(at(42, 1), at(42, 8)));
    }
}
