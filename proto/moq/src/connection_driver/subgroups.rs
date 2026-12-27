//! Progress of locally published subgroup streams. Control, CONNECT and FETCH
//! streams can share a QUIC packet with media but never extend its idle budget.
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use bytes::Bytes;
use moq_formats::transport::{error_codes::StreamResetErrorCode, params::GroupOrder};
use moq_quinn_proto::{Side, StreamId};

use crate::moqt_engine::{MAX_PENDING_STREAMS, OutboundSubgroupKey, SubgroupPriority};

// Quinn favors larger signed priorities. Keep the default priority pair
// centered on zero, leaving space above media for control and replies.
// The low bits order competing streams, never the absolute 64-bit Group ID.
const BAND: i32 = 1 << 13;
const _: () = assert!(BAND as usize > 2 * MAX_PENDING_STREAMS);

fn band_center(priority: SubgroupPriority) -> i32 {
    let class =
        |p: SubgroupPriority| i32::from(u16::from_be_bytes([p.subscriber.0, p.publisher.0]));
    (class(SubgroupPriority::default()) - class(priority)) * BAND
}

fn precedence(key: OutboundSubgroupKey, order: GroupOrder) -> (u64, u64) {
    let group = match order {
        GroupOrder::Ascending => !key.group_id.0,
        GroupOrder::Descending => key.group_id.0,
    };
    (group, !key.subgroup_id.0)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamProgress {
    pub stream_bytes_written: u64,
    pub released_bytes: u64,
    pub finished_streams: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoppedSubgroup {
    pub key: OutboundSubgroupKey,
    pub code: StreamResetErrorCode,
}

// Quinn retains write_chunks owners while it may have to retransmit their
// contents. Observe release of the contiguous prefix at sub-datagram
// granularity even for a large single object on a slow link. This only
// renews the idle timer. Only StreamEvent::Finished proves delivery.
const PROGRESS_CHUNK: usize = 1024;

struct RetainedBytes {
    bytes: Bytes,
    released: Arc<AtomicU64>,
}

impl AsRef<[u8]> for RetainedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for RetainedBytes {
    fn drop(&mut self) {
        self.released
            .fetch_add(self.bytes.len() as u64, Ordering::Relaxed);
    }
}

struct Subgroup {
    key: OutboundSubgroupKey,
    priority: SubgroupPriority,
    rank: i32,
    // Handed off by the engine only once QUIC accepted our FIN.
    commit_by: Option<Instant>,
    // Servers wait for final delivery but do not use the client's idle timer.
    released: Option<Arc<AtomicU64>>,
}

impl Subgroup {
    fn released_bytes(&self) -> u64 {
        self.released
            .as_ref()
            .map_or(0, |bytes| bytes.load(Ordering::Relaxed))
    }
}

#[derive(Default)]
pub(super) struct SubgroupWrites {
    active: HashMap<StreamId, Subgroup>,
    totals: StreamProgress,
    stopped: Vec<StoppedSubgroup>,
}

impl SubgroupWrites {
    pub(super) fn open(
        &mut self,
        id: StreamId,
        key: OutboundSubgroupKey,
        priority: SubgroupPriority,
    ) -> (i32, Vec<(StreamId, i32)>) {
        let (rank, adjusted) = self.place(key, priority);
        self.active.insert(
            id,
            Subgroup {
                key,
                priority,
                rank,
                commit_by: None,
                released: (id.initiator() == Side::Client).then(Arc::default),
            },
        );
        (band_center(priority) + rank, adjusted)
    }

    /// The stream still competes for bandwidth after local FIN. Keep its
    /// position until ACK, STOP or eviction. Assign stable ranks because
    /// Quinn snapshots priority when the first write enters its send queue.
    fn place(
        &mut self,
        key: OutboundSubgroupKey,
        priority: SubgroupPriority,
    ) -> (i32, Vec<(StreamId, i32)>) {
        let competes =
            |s: &Subgroup| s.key.track_alias == key.track_alias && s.priority == priority;
        let position = precedence(key, priority.order);
        let mut lower = -BAND / 2;
        let mut upper = BAND / 2;
        for stream in self.active.values().filter(|s| competes(s)) {
            match precedence(stream.key, priority.order).cmp(&position) {
                std::cmp::Ordering::Less => lower = lower.max(stream.rank),
                std::cmp::Ordering::Greater => upper = upper.min(stream.rank),
                std::cmp::Ordering::Equal => return (stream.rank, Vec::new()),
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

        // Rare insert between consecutive ranks or a continuously busy
        // track reaching the band edge. Re-space only this competing set.
        let mut peers: Vec<_> = self
            .active
            .iter_mut()
            .filter(|(_, s)| competes(s))
            .collect();
        peers.sort_unstable_by_key(|(_, s)| precedence(s.key, priority.order));
        let mut next = -(peers.len() as i32);
        let mut adjusted = Vec::with_capacity(peers.len());
        let mut rank = None;
        for (&id, stream) in peers {
            if rank.is_none() && precedence(stream.key, priority.order) > position {
                rank = Some(next);
                next += 2;
            }
            stream.rank = next;
            adjusted.push((id, band_center(priority) + next));
            next += 2;
        }
        (rank.unwrap_or(next), adjusted)
    }

    pub(super) fn contains(&self, id: StreamId) -> bool {
        self.active.contains_key(&id)
    }

    pub(super) fn commit_by(&mut self, id: StreamId, deadline: Instant) {
        if let Some(stream) = self.active.get_mut(&id) {
            stream.commit_by = Some(deadline);
        }
    }

    pub(super) fn next_timeout(&self) -> Option<Instant> {
        self.active.values().filter_map(|s| s.commit_by).min()
    }

    pub(super) fn expired(&self, now: Instant) -> Vec<StreamId> {
        self.active
            .iter()
            .filter_map(|(&id, s)| s.commit_by.is_some_and(|at| at <= now).then_some(id))
            .collect()
    }

    pub(super) fn pending(&self) -> bool {
        !self.active.is_empty()
    }

    pub(super) fn progress(&self) -> StreamProgress {
        let mut progress = self.totals;
        for stream in self.active.values() {
            progress.released_bytes = progress
                .released_bytes
                .saturating_add(stream.released_bytes());
        }
        progress
    }

    pub(super) fn take_chunk(&self, id: StreamId, bytes: &mut Bytes) -> Bytes {
        match self.active.get(&id).and_then(|s| s.released.as_ref()) {
            Some(released) => Bytes::from_owner(RetainedBytes {
                bytes: bytes.split_to(bytes.len().min(PROGRESS_CHUNK)),
                released: released.clone(),
            }),
            None => std::mem::take(bytes),
        }
    }

    pub(super) fn written(&mut self, id: StreamId, count: usize) {
        if self.active.contains_key(&id) {
            self.totals.stream_bytes_written = self
                .totals
                .stream_bytes_written
                .saturating_add(count as u64);
        }
    }

    fn retire(&mut self, id: StreamId) -> Option<OutboundSubgroupKey> {
        let stream = self.active.remove(&id)?;
        // Detach before a reset can dispose of any pending buffers.
        self.totals.released_bytes = self
            .totals
            .released_bytes
            .saturating_add(stream.released_bytes());
        Some(stream.key)
    }

    pub(super) fn finished(&mut self, id: StreamId) {
        if self.retire(id).is_some() {
            self.totals.finished_streams = self.totals.finished_streams.saturating_add(1);
        }
    }

    pub(super) fn evicted(&mut self, id: StreamId) -> bool {
        self.retire(id).is_some()
    }

    pub(super) fn stopped(&mut self, id: StreamId, code: StreamResetErrorCode) -> bool {
        if let Some(key) = self.retire(id) {
            self.stopped.push(StoppedSubgroup { key, code });
            return true;
        }
        false
    }

    pub(super) fn take_stopped(&mut self) -> Vec<StoppedSubgroup> {
        std::mem::take(&mut self.stopped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moq_formats::primitives::{
        GroupId, PublisherPriority, SubgroupId, SubscriberPriority, TrackAlias,
    };
    use moq_quinn_proto::Dir;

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
    fn large_and_sparse_groups_keep_their_order_across_ack_and_alias_boundaries() {
        for order in [GroupOrder::Ascending, GroupOrder::Descending] {
            let priority = SubgroupPriority {
                order,
                ..Default::default()
            };
            let mut writes = SubgroupWrites::default();
            let epoch = 1_800_000_000_000_000;
            let (first, _) = writes.open(stream(0), key(epoch, 0), priority);
            let (next, _) = writes.open(stream(1), key(epoch + 1, 0), priority);
            writes.finished(stream(0));
            let (last, adjusted) = writes.open(stream(2), key(u64::MAX, 0), priority);
            assert!(adjusted.is_empty());
            match order {
                GroupOrder::Ascending => assert!(first > next && next > last),
                GroupOrder::Descending => assert!(first < next && next < last),
            }
            let mut other = key(1, 0);
            other.track_alias = TrackAlias(2);
            assert_eq!(writes.open(stream(3), other, priority).0, first);
            assert!(writes.evicted(stream(1)));
            assert!(writes.stopped(stream(2), StreamResetErrorCode::Cancelled));
            assert_eq!(writes.open(stream(4), key(0, 0), priority).0, first);
        }
    }

    #[test]
    fn late_subgroups_rebalance_only_their_priority_band() {
        let mut writes = SubgroupWrites::default();
        let priority = SubgroupPriority {
            order: GroupOrder::Descending,
            ..Default::default()
        };
        let urgent = SubgroupPriority {
            subscriber: SubscriberPriority(0),
            publisher: PublisherPriority(255),
            ..priority
        };
        let background = SubgroupPriority {
            publisher: PublisherPriority(129),
            ..priority
        };
        let (high, _) = writes.open(stream(0), key(0, 0), urgent);
        let (low, _) = writes.open(stream(1), key(u64::MAX, 0), background);
        writes.open(stream(2), key(5, 0), priority);
        writes.open(stream(3), key(9, 0), priority);
        let (middle, adjusted) = writes.open(stream(4), key(9, 8), priority);
        assert_eq!(adjusted.len(), 2);
        let [(old, lesser), (new, greater)] = adjusted.as_slice() else {
            panic!()
        };
        assert_eq!((*old, *new), (stream(2), stream(3)));
        assert!(low < *lesser && *lesser < middle && middle < *greater && *greater < high);
    }

    #[test]
    fn a_continuously_busy_track_does_not_exhaust_priority_ranks() {
        let mut writes = SubgroupWrites::default();
        let mut previous = writes.open(stream(0), key(0, 0), Default::default()).0;
        let mut rebalanced = false;
        for n in 1..=BAND as u64 {
            let (current, adjusted) = writes.open(stream(n), key(n, 0), Default::default());
            if !adjusted.is_empty() {
                assert_eq!(adjusted.len(), 1);
                assert_eq!(adjusted[0].0, stream(n - 1));
                previous = adjusted[0].1;
                rebalanced = true;
            }
            assert!(previous > current);
            writes.finished(stream(n - 1));
            previous = current;
        }
        assert!(rebalanced);
    }

    #[test]
    fn reset_discards_the_unacknowledged_suffix_without_renewing_the_idle_timer() {
        let key = OutboundSubgroupKey {
            track_alias: TrackAlias(1),
            group_id: GroupId(2),
            subgroup_id: SubgroupId(0),
        };
        let id = StreamId::new(Side::Client, Dir::Uni, 0);
        let mut writes = SubgroupWrites::default();
        writes.open(id, key, Default::default());
        let mut bytes = Bytes::from(vec![1; PROGRESS_CHUNK + 13]);
        let prefix = writes.take_chunk(id, &mut bytes);
        let suffix = writes.take_chunk(id, &mut bytes);
        let retained = prefix.clone();
        drop(prefix);
        assert_eq!(writes.progress().released_bytes, 0);
        drop(retained);
        let before = writes.progress();
        assert_eq!(before.released_bytes, PROGRESS_CHUNK as u64);
        writes.stopped(id, StreamResetErrorCode::Cancelled);
        drop(suffix);
        writes.finished(id);
        assert_eq!(writes.progress(), before);
        assert_eq!(
            writes.take_stopped(),
            vec![StoppedSubgroup {
                key,
                code: StreamResetErrorCode::Cancelled
            }]
        );
        assert!(!writes.pending());
    }

    #[test]
    fn local_eviction_retires_active_stream_without_reporting_peer_stop_sending() {
        let key = OutboundSubgroupKey {
            track_alias: TrackAlias(3),
            group_id: GroupId(0),
            subgroup_id: SubgroupId(0),
        };
        let id = StreamId::new(Side::Client, Dir::Uni, 4);
        let mut writes = SubgroupWrites::default();
        writes.open(id, key, Default::default());
        assert!(writes.pending());
        writes.evicted(id);
        assert!(!writes.pending());
        assert!(writes.take_stopped().is_empty());
    }
}
