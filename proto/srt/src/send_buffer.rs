//! Bounded SRT sender ARQ buffer with ACK eviction, NAK lookup, and too-late `DROPREQ`.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use bytes::Bytes;
use srt_formats::{KeySpec, MsgNumber, SeqNumber};

use crate::errors::{SrtProtoError, SrtProtoResult};

#[derive(Debug, Clone)]
pub struct BufferedPacket {
    pub seq: SeqNumber,
    pub msg: MsgNumber,
    pub timestamp_us: u32,
    pub sent_at: Instant,
    pub last_rexmit_at: Option<Instant>,
    pub encryption: KeySpec,
    /// Wire-ready payload bytes (already encrypted when HaiCrypt is active).
    pub payload: Bytes,
}

#[derive(Debug)]
pub struct SendBuffer {
    capacity: usize,
    queue: VecDeque<BufferedPacket>,
}

impl SendBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(16),
            queue: VecDeque::with_capacity(capacity.clamp(16, 1024)),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn push(&mut self, pkt: BufferedPacket) -> SrtProtoResult<()> {
        if self.queue.len() >= self.capacity {
            return Err(SrtProtoError::BufferFull {
                capacity: self.capacity,
            });
        }
        self.queue.push_back(pkt);
        Ok(())
    }

    /// Evict all packets strictly before `ack_seq` (cumulative ACK).
    pub fn acknowledge(&mut self, ack_seq: SeqNumber) -> usize {
        let mut evicted = 0usize;
        while let Some(front) = self.queue.front() {
            if front.seq.is_before(ack_seq) {
                self.queue.pop_front();
                evicted += 1;
            } else {
                break;
            }
        }
        evicted
    }

    pub fn lookup(&self, seq: SeqNumber) -> Option<&BufferedPacket> {
        let first = self.queue.front()?.seq;
        let offset = seq.diff(first);
        if offset < 0 {
            return None;
        }
        let idx = offset as usize;
        self.queue.get(idx).filter(|p| p.seq == seq)
    }

    pub fn lookup_mut(&mut self, seq: SeqNumber) -> Option<&mut BufferedPacket> {
        let first = self.queue.front()?.seq;
        let offset = seq.diff(first);
        if offset < 0 {
            return None;
        }
        let idx = offset as usize;
        self.queue.get_mut(idx).filter(|p| p.seq == seq)
    }

    pub fn oldest_sent_at(&self) -> Option<Instant> {
        self.queue.front().map(|p| p.sent_at)
    }

    /// Drop packets older than `max_age` (too-late packet drop) and return `(first_seq, last_seq)`.
    pub fn expire_too_late(
        &mut self,
        now: Instant,
        max_age: Duration,
    ) -> Option<(SeqNumber, SeqNumber)> {
        let mut first = None;
        let mut last = None;
        while let Some(front) = self.queue.front() {
            if now.saturating_duration_since(front.sent_at) >= max_age {
                let pkt = self.queue.pop_front().expect("checked front");
                first.get_or_insert(pkt.seq);
                last = Some(pkt.seq);
            } else {
                break;
            }
        }
        first.zip(last)
    }
}
