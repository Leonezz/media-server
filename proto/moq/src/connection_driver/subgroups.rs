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

use moq_formats::transport::error_codes::StreamResetErrorCode;
use moq_quinn_proto::{Side, StreamId};
use tokio_util::bytes::Bytes;

use crate::moqt_engine::OutboundSubgroupKey;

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
    pub(super) fn open(&mut self, id: StreamId, key: OutboundSubgroupKey) {
        self.active.insert(
            id,
            Subgroup {
                key,
                commit_by: None,
                released: (id.initiator() == Side::Client).then(Arc::default),
            },
        );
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
    use moq_formats::primitives::{GroupId, SubgroupId, TrackAlias};
    use moq_quinn_proto::Dir;

    #[test]
    fn reset_discards_the_unacknowledged_suffix_without_renewing_the_idle_timer() {
        let key = OutboundSubgroupKey {
            track_alias: TrackAlias(1),
            group_id: GroupId(2),
            subgroup_id: SubgroupId(0),
        };
        let id = StreamId::new(Side::Client, Dir::Uni, 0);
        let mut writes = SubgroupWrites::default();
        writes.open(id, key);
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
        writes.open(id, key);
        assert!(writes.pending());
        writes.evicted(id);
        assert!(!writes.pending());
        assert!(writes.take_stopped().is_empty());
    }
}
