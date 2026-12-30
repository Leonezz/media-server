//! Stream admission to Quinn's send queue (MOQT §5.1). The first
//! schedulable object sets a FETCH stream's initial transport priority.
//! A submitted FIN continues to compete for bandwidth until its ACK.

use std::{
    cmp::Ordering,
    collections::{HashMap, VecDeque},
};

use moq_formats::{
    primitives::{GroupId, SubgroupId, TrackAlias},
    transport::params::GroupOrder,
};
use moq_quinn_proto::StreamId;

use super::PendingUniOpen;
use crate::moqt_engine::{MAX_PENDING_STREAMS, OutboundUniContext, StreamPriority};

// Quinn favors larger signed values. Center the default pair on zero so
// that control and request responses remain above the highest data band.
const BAND: i32 = 1 << 13;
const _: () = assert!(BAND as usize > 2 * MAX_PENDING_STREAMS);

fn band_center(priority: StreamPriority) -> i32 {
    let class = |p: StreamPriority| i32::from(u16::from_be_bytes([p.subscriber.0, p.publisher.0]));
    (class(StreamPriority::default()) - class(priority)) * BAND
}

#[derive(Clone, Copy)]
struct Position {
    alias: TrackAlias,
    group: GroupId,
    // A Fill wins a tie within its group, even over Subgroup 0.
    subgroup: Option<SubgroupId>,
    order: GroupOrder,
}

impl Position {
    /// Greater means more urgent. Compare only within a subscription
    /// at equal subscriber and publisher priority.
    fn compare(self, other: Self) -> Ordering {
        if self.group == other.group {
            return other.subgroup.cmp(&self.subgroup);
        }
        if self.order != other.order {
            // A Fill with its own group order yields to live delivery.
            // Independent Fills with different orders have no mutual preference.
            return self.subgroup.is_some().cmp(&other.subgroup.is_some());
        }
        match self.order {
            GroupOrder::Ascending => other.group.cmp(&self.group),
            GroupOrder::Descending => self.group.cmp(&other.group),
        }
    }
}

/// Use the same comparison when competing for stream credit and when
/// handing the stream's first bytes to Quinn. A tie keeps arrival order.
fn preferred_over(candidate: &OutboundUniContext, other: &OutboundUniContext) -> bool {
    let (a, left) = placement(candidate);
    let (b, right) = placement(other);
    match (a.cmp(&b), left, right) {
        (Ordering::Equal, Some(left), Some(right)) if left.alias == right.alias => {
            left.compare(right).is_gt()
        }
        (order, _, _) => order.is_gt(),
    }
}

fn same_band_fill(a: &OutboundUniContext, b: &OutboundUniContext) -> bool {
    matches!(
        (placement(a), placement(b)),
        ((left, Some(x)), (right, Some(y)))
            if left == right && x.alias == y.alias && (x.subgroup.is_none() || y.subgroup.is_none())
    )
}

fn placement(context: &OutboundUniContext) -> (i32, Option<Position>) {
    match *context {
        OutboundUniContext::Control => (i32::MAX, None),
        OutboundUniContext::Fetch { fill, priority, .. } => (
            band_center(priority),
            fill.map(|fill| Position {
                alias: fill.track_alias,
                group: fill.group_id,
                subgroup: None,
                order: priority.order,
            }),
        ),
        OutboundUniContext::Subgroup { key, priority, .. } => (
            band_center(priority),
            Some(Position {
                alias: key.track_alias,
                group: key.group_id,
                subgroup: Some(key.subgroup_id),
                order: priority.order,
            }),
        ),
    }
}

/// Pick before spending the peer's last stream credit. Fills with opposite
/// orders can tie each other but sit on different sides of a live stream.
/// Resolve the live candidate first, then compare those fills against it.
pub(super) fn next_uni_open(queue: &VecDeque<PendingUniOpen>) -> usize {
    use OutboundUniContext::{Fetch, Subgroup};

    let mut selected = 0;
    let mut competing_fill = None;
    for (index, pending) in queue.iter().enumerate().skip(1) {
        let current = &queue[selected].context;
        let candidate = &pending.context;
        match (candidate, current) {
            (Subgroup { .. }, Fetch { .. }) if same_band_fill(candidate, current) => {
                competing_fill = Some(current);
                selected = index;
            }
            (Fetch { .. }, Subgroup { .. }) if same_band_fill(candidate, current) => {
                competing_fill = Some(candidate);
            }
            _ if preferred_over(candidate, current) => selected = index,
            _ => {}
        }
    }
    let live = &queue[selected].context;
    if competing_fill.is_some_and(|fill| same_band_fill(fill, live)) {
        for (index, pending) in queue.iter().enumerate() {
            let candidate = &pending.context;
            if same_band_fill(candidate, live)
                && preferred_over(candidate, live)
                && preferred_over(candidate, &queue[selected].context)
            {
                selected = index;
            }
        }
    }
    selected
}

struct Scheduled {
    position: Position,
    band: i32,
    rank: i32,
}

#[derive(Default)]
pub(super) struct StreamSchedule {
    active: HashMap<StreamId, Scheduled>,
}

impl StreamSchedule {
    pub(super) fn retire(&mut self, id: StreamId) {
        self.active.remove(&id);
    }

    pub(super) fn open(
        &mut self,
        id: StreamId,
        context: &OutboundUniContext,
    ) -> (i32, Vec<(StreamId, i32)>) {
        let (band, position) = placement(context);
        let Some(position) = position else {
            return (band, Vec::new());
        };
        let (rank, adjusted) = self.place(position, band);
        self.active.insert(
            id,
            Scheduled {
                position,
                band,
                rank,
            },
        );
        (band + rank, adjusted)
    }

    /// Allocate stable relative ranks. A Unix-microsecond Group ID and a
    /// sparse jump across reservations must not consume the priority space.
    /// Quinn snapshots the initial priority when the first bytes are queued.
    fn place(&mut self, position: Position, band: i32) -> (i32, Vec<(StreamId, i32)>) {
        let competes = |s: &Scheduled| s.position.alias == position.alias && s.band == band;
        let mut lower = -BAND / 2;
        let mut upper = BAND / 2;
        for stream in self.active.values().filter(|s| competes(s)) {
            match stream.position.compare(position) {
                Ordering::Less => lower = lower.max(stream.rank),
                Ordering::Greater => upper = upper.min(stream.rank),
                Ordering::Equal if stream.position.order == position.order => {
                    return (stream.rank, Vec::new());
                }
                // Independent Fills may request opposite orders. Neither
                // can stand in for the other when compared with live data.
                Ordering::Equal => {}
            }
        }
        if upper - lower > 1 {
            let rank = match (lower == -BAND / 2, upper == BAND / 2) {
                (true, false) => upper - 1,
                (false, true) => lower + 1,
                _ => lower.midpoint(upper),
            };
            return (rank, Vec::new());
        }

        // A late insert between adjacent ranks or a continuously busy
        // track reached the band edge. Only re-space this competing set.
        let mut peers: Vec<_> = self
            .active
            .iter_mut()
            .filter(|(_, s)| competes(s))
            .collect();
        // Two Fills with independent orders can share a rank until a
        // live stream arrives between them. Partition around this stream
        // before spacing the two sides, preserving their relative ranks.
        let precedes = |s: &Scheduled| s.position.compare(position).is_gt();
        peers.sort_unstable_by_key(|(id, s)| (precedes(s), s.rank, **id));
        let mut next = -(peers.len() as i32);
        let mut adjusted = Vec::with_capacity(peers.len());
        let mut rank = None;
        for (&id, stream) in peers {
            if rank.is_none() && precedes(stream) {
                rank = Some(next);
                next += 2;
            }
            stream.rank = next;
            adjusted.push((id, band + next));
            next += 2;
        }
        (rank.unwrap_or(next), adjusted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moqt_engine::{FillPosition, OutboundSubgroupKey, SubgroupSource};
    use moq_adapter::egress::MoqStandardTrackKind;
    use moq_formats::primitives::{PublisherPriority, RequestId, SubscriberPriority};
    use moq_quinn_proto::{Dir, Side};

    impl StreamSchedule {
        fn open_live(
            &mut self,
            id: StreamId,
            key: OutboundSubgroupKey,
            priority: StreamPriority,
        ) -> (i32, Vec<(StreamId, i32)>) {
            self.open(
                id,
                &OutboundUniContext::Subgroup {
                    key,
                    source: SubgroupSource::Media(MoqStandardTrackKind::Video),
                    priority,
                },
            )
        }
    }

    fn stream(index: u64) -> StreamId {
        StreamId::new(Side::Server, Dir::Uni, index)
    }

    fn key(group: u64, subgroup: u64) -> OutboundSubgroupKey {
        OutboundSubgroupKey {
            track_alias: TrackAlias(1),
            group_id: GroupId(group),
            subgroup_id: SubgroupId(subgroup),
        }
    }

    #[test]
    fn group_priority_keeps_ascending_audio_in_order_above_video_and_below_catalog() {
        use MoqStandardTrackKind::{Audio, Catalog, Video};
        let mut schedule = StreamSchedule::default();
        // Track precedence comes from the accepted priorities, not a fixed
        // transport class for the codec or the track name.
        let mut open = |track, alias, group, index, subscriber| {
            schedule
                .open(
                    stream(index),
                    &OutboundUniContext::Subgroup {
                        key: OutboundSubgroupKey {
                            track_alias: TrackAlias(alias),
                            ..key(group, 0)
                        },
                        source: SubgroupSource::Media(track),
                        priority: StreamPriority {
                            subscriber: SubscriberPriority(subscriber),
                            order: GroupOrder::Ascending,
                            ..Default::default()
                        },
                    },
                )
                .0
        };
        let catalog = open(Catalog, 1, 0, 0, 0);
        let early = open(Audio, 2, 1, 1, 1);
        let late = open(Audio, 2, 2, 2, 1);
        let video = open(Video, 3, 0, 3, 3);
        let (fetch, _) = schedule.open(
            stream(4),
            &OutboundUniContext::Fetch {
                request_id: RequestId(0),
                priority: StreamPriority {
                    subscriber: SubscriberPriority(2),
                    ..Default::default()
                },
                fill: None,
            },
        );
        assert!(placement(&OutboundUniContext::Control).0 > catalog);
        assert!(catalog > early && early > late && late > fetch && fetch > video);
    }

    #[test]
    fn live_group_priority_rolls_over_a_long_stream_using_only_the_active_window() {
        let mut schedule = StreamSchedule::default();
        let mut rebalances = 0;
        for group in 0..4 * BAND as u64 {
            let (_, adjusted) =
                schedule.open_live(stream(group), key(group, 0), Default::default());
            rebalances += usize::from(!adjusted.is_empty());
            let first = group.saturating_sub(7);
            let ranks = (first..=group).map(|n| schedule.active[&stream(n)].rank);
            assert!(ranks.clone().all(|n| n.abs() < BAND / 2));
            assert!(ranks.is_sorted_by(|a, b| a > b));
            if group >= 7 {
                schedule.retire(stream(first));
            }
        }
        assert!(rebalances > 1);
        assert_eq!(schedule.active.len(), 7);
    }

    #[test]
    fn fill_competes_with_live_in_either_open_order() {
        for (live_group, live_order, fill_order, fill_first) in [
            (9, GroupOrder::Ascending, GroupOrder::Ascending, true),
            (9, GroupOrder::Ascending, GroupOrder::Descending, false),
            (9, GroupOrder::Descending, GroupOrder::Descending, false),
            (8, GroupOrder::Descending, GroupOrder::Descending, true),
            (8, GroupOrder::Ascending, GroupOrder::Descending, true),
        ] {
            for subscriber in [SubscriberPriority(32), SubscriberPriority(64)] {
                let priority = StreamPriority {
                    subscriber,
                    publisher: PublisherPriority(96),
                    order: live_order,
                };
                let fill = OutboundUniContext::Fetch {
                    request_id: RequestId(2),
                    priority: StreamPriority {
                        order: fill_order,
                        ..priority
                    },
                    fill: Some(FillPosition {
                        track_alias: TrackAlias(1),
                        group_id: GroupId(8),
                    }),
                };
                for early_fill in [true, false] {
                    let mut writes = StreamSchedule::default();
                    let (live_rank, fill_rank) = if early_fill {
                        let fill_rank = writes.open(stream(1), &fill).0;
                        (
                            writes.open_live(stream(2), key(live_group, 0), priority).0,
                            fill_rank,
                        )
                    } else {
                        let live_rank = writes.open_live(stream(1), key(live_group, 0), priority).0;
                        (live_rank, writes.open(stream(2), &fill).0)
                    };
                    assert_ne!(live_rank, fill_rank);
                    assert_eq!(fill_rank > live_rank, fill_first);
                }
            }
        }
    }

    #[test]
    fn concurrent_fills_with_opposite_orders_keep_their_own_position_against_live() {
        let fill = |request_id, order| OutboundUniContext::Fetch {
            request_id: RequestId(request_id),
            priority: StreamPriority {
                order,
                ..Default::default()
            },
            fill: Some(FillPosition {
                track_alias: TrackAlias(1),
                group_id: GroupId(8),
            }),
        };
        let contexts = [
            fill(2, GroupOrder::Ascending),
            OutboundUniContext::Subgroup {
                key: key(9, 0),
                source: SubgroupSource::Media(MoqStandardTrackKind::Video),
                priority: StreamPriority {
                    order: GroupOrder::Ascending,
                    ..Default::default()
                },
            },
            fill(4, GroupOrder::Descending),
        ];
        assert!(preferred_over(&contexts[0], &contexts[1]));
        assert!(preferred_over(&contexts[1], &contexts[2]));
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            // Exercise the same ordering before and after QUIC stream admission.
            let mut queue = VecDeque::from(order.map(|index| PendingUniOpen {
                context: contexts[index].clone(),
                initial_bytes: bytes::Bytes::new(),
                fin: true,
            }));
            for expected in &contexts {
                let selected = next_uni_open(&queue);
                assert_eq!(&queue.remove(selected).unwrap().context, expected);
            }
            let mut schedule = StreamSchedule::default();
            let mut ranks = [0; 3];
            for index in order {
                let (rank, adjusted) = schedule.open(stream(index as u64), &contexts[index]);
                ranks[index] = rank;
                for (id, adjusted_rank) in adjusted {
                    ranks[id.index() as usize] = adjusted_rank;
                }
            }
            assert!(
                ranks[0] > ranks[1] && ranks[1] > ranks[2],
                "{order:?}: {ranks:?}"
            );
        }
    }

    #[test]
    fn large_and_sparse_groups_keep_their_order_across_ack_and_alias_boundaries() {
        for order in [GroupOrder::Ascending, GroupOrder::Descending] {
            let priority = StreamPriority {
                order,
                ..Default::default()
            };
            let mut writes = StreamSchedule::default();
            let epoch = 1_800_000_000_000_000;
            let (first, _) = writes.open_live(stream(0), key(epoch, 0), priority);
            let (next, _) = writes.open_live(stream(1), key(epoch + 1, 0), priority);
            writes.retire(stream(0));
            let (last, adjusted) = writes.open_live(stream(2), key(u64::MAX, 0), priority);
            assert!(adjusted.is_empty());
            match order {
                GroupOrder::Ascending => assert!(first > next && next > last),
                GroupOrder::Descending => assert!(first < next && next < last),
            }
            let mut other = key(1, 0);
            other.track_alias = TrackAlias(2);
            assert_eq!(writes.open_live(stream(3), other, priority).0, first);
            writes.retire(stream(1));
            writes.retire(stream(2));
            assert_eq!(writes.open_live(stream(4), key(0, 0), priority).0, first);
        }
    }

    #[test]
    fn late_subgroups_rebalance_only_their_priority_band() {
        let mut writes = StreamSchedule::default();
        let priority = StreamPriority {
            order: GroupOrder::Descending,
            ..Default::default()
        };
        let urgent = StreamPriority {
            subscriber: SubscriberPriority(0),
            publisher: PublisherPriority(255),
            ..priority
        };
        let background = StreamPriority {
            publisher: PublisherPriority(129),
            ..priority
        };
        let (high, _) = writes.open_live(stream(0), key(0, 0), urgent);
        let (low, _) = writes.open_live(stream(1), key(u64::MAX, 0), background);
        writes.open_live(stream(2), key(5, 0), priority);
        writes.open_live(stream(3), key(9, 0), priority);
        let (middle, adjusted) = writes.open_live(stream(4), key(9, 8), priority);
        assert_eq!(adjusted.len(), 2);
        let [(old, lesser), (new, greater)] = adjusted.as_slice() else {
            panic!()
        };
        assert_eq!((*old, *new), (stream(2), stream(3)));
        assert!(low < *lesser && *lesser < middle && middle < *greater && *greater < high);
    }

    #[test]
    fn a_continuously_busy_track_does_not_exhaust_priority_ranks() {
        let mut writes = StreamSchedule::default();
        let mut previous = writes.open_live(stream(0), key(0, 0), Default::default()).0;
        let mut rebalanced = false;
        for n in 1..=BAND as u64 {
            let (current, adjusted) = writes.open_live(stream(n), key(n, 0), Default::default());
            if !adjusted.is_empty() {
                assert_eq!(adjusted.len(), 1);
                assert_eq!(adjusted[0].0, stream(n - 1));
                previous = adjusted[0].1;
                rebalanced = true;
            }
            assert!(previous > current);
            writes.retire(stream(n - 1));
            previous = current;
        }
        assert!(rebalanced);
    }
}
