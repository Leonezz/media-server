//! TSBPD (Timestamp-Based Packet Delivery) receiver buffer with monotonic `u64` extended
//! sequence numbers, coalesced `DROPREQ` tombstones, byte budgets, SRT §4.6 drift tracing,
//! and hard future delivery caps.

use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    time::{Duration, Instant},
};

use bytes::Bytes;
use srt_formats::{MAX_NAK_ENTRIES, NakEntry, SEQ_HALF, SEQ_MASK, SeqNumber};

use crate::errors::{SrtProtoError, SrtProtoResult};

const MAX_REORDER_DELAY: Duration = Duration::from_millis(500);
const MAX_DRIFT_OFFSET_US: i64 = 250_000;
const DRIFT_SAMPLE_CLAMP_US: i64 = 50_000;
const DRIFT_STEP_CLAMP_US: i64 = 5_000;
const DRIFT_MIN_SAMPLES: u32 = 1000;
const DRIFT_MIN_WINDOW: Duration = Duration::from_secs(1);
const DEFAULT_MAX_BYTES_MIN: usize = 64 * 1024;
const DEFAULT_MAX_BYTES_MAX: usize = 32 * 1024 * 1024;
const DEFAULT_BYTES_PER_PKT: usize = 1500;

#[derive(Debug, Clone)]
struct RecvEntry {
    delivery_at: Instant,
    payload: Bytes,
}

/// A released payload and the number of packet positions skipped immediately
/// before it. Keep the boundary attached even when a single poll releases
/// several disjoint runs of packets.
#[derive(Clone, PartialEq, Eq)]
pub struct SrtDelivery {
    pub payload: Bytes,
    pub skipped_before: u64,
}

impl fmt::Debug for SrtDelivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtDelivery")
            .field("bytes", &self.payload.len())
            .field("skipped_before", &self.skipped_before)
            .finish()
    }
}

#[derive(Debug)]
struct MissingState {
    last_nak_at: Option<Instant>,
}

#[derive(Debug)]
struct TsAnchor {
    base_wall: Instant,
    last_raw_ts: u32,
    last_rel_us: i64,
    drift_offset_us: i64,
    drift_window_start: Instant,
    drift_sum_us: i64,
    drift_count: u32,
}

/// Ordered TSBPD receive jitter buffer.
///
/// Keyed by monotonic `u64` extended sequence number so advancing `next_deliver_ext`
/// never requires an `O(W)` rebuild of `packets` or `missing`.
#[derive(Debug)]
pub struct TsbpdReceiver {
    capacity: usize,
    max_buffered_bytes: usize,
    buffered_bytes: usize,
    latency: Duration,
    tlpktdrop: bool,
    initialized: bool,
    next_deliver_ext: u64,
    /// The end of the last actual delivery. Skipping a gap moves the receive
    /// window but cannot advance this cursor.
    delivered_end_ext: u64,
    next_deliver_seq: SeqNumber,
    highest_ext: Option<u64>,
    ts_anchor: Option<TsAnchor>,
    packets: BTreeMap<u64, RecvEntry>,
    missing: BTreeMap<u64, MissingState>,
    /// Disjoint coalesced inclusive `[start_ext, end_ext]` ranges skipped by `DROPREQ`.
    dropped_ranges: BTreeMap<u64, u64>,
    pub dropped_too_late: u64,
    pub received_packets: u64,
    pub duplicate_packets: u64,
}

impl TsbpdReceiver {
    pub fn new(
        capacity: usize,
        latency: Duration,
        tlpktdrop: bool,
        initial_seq: SeqNumber,
    ) -> Self {
        let cap = capacity.max(32);
        let max_buffered_bytes = cap
            .saturating_mul(DEFAULT_BYTES_PER_PKT)
            .clamp(DEFAULT_MAX_BYTES_MIN, DEFAULT_MAX_BYTES_MAX);
        Self {
            capacity: cap,
            max_buffered_bytes,
            buffered_bytes: 0,
            latency,
            tlpktdrop,
            initialized: false,
            next_deliver_ext: 0,
            delivered_end_ext: 0,
            next_deliver_seq: initial_seq,
            highest_ext: None,
            ts_anchor: None,
            packets: BTreeMap::new(),
            missing: BTreeMap::new(),
            dropped_ranges: BTreeMap::new(),
            dropped_too_late: 0,
            received_packets: 0,
            duplicate_packets: 0,
        }
    }

    pub fn with_max_buffered_bytes(mut self, max_bytes: usize) -> Self {
        self.max_buffered_bytes = max_bytes.max(1);
        self
    }

    pub fn set_latency(&mut self, latency: Duration) {
        self.latency = latency;
    }

    pub fn latency(&self) -> Duration {
        self.latency
    }

    pub fn buffered_bytes(&self) -> usize {
        self.buffered_bytes
    }

    pub fn buffered_packets(&self) -> usize {
        self.packets.len()
    }

    pub fn dropped_ranges_len(&self) -> usize {
        self.dropped_ranges.len()
    }

    fn max_dropped_ranges(&self) -> usize {
        self.capacity.max(256)
    }

    pub fn next_deliver_seq(&self) -> SeqNumber {
        self.next_deliver_seq
    }

    #[inline]
    fn ext_to_seq(&self, ext: u64) -> SeqNumber {
        let delta = ext.wrapping_sub(self.next_deliver_ext);
        self.next_deliver_seq
            .wrapping_add((delta & u64::from(SEQ_MASK)) as u32)
    }

    fn tombstone_end_covering(&self, ext: u64) -> Option<u64> {
        self.dropped_ranges
            .range(..=ext)
            .next_back()
            .and_then(|(_, &end)| (ext <= end).then_some(end))
    }

    fn is_dropped(&self, ext: u64) -> bool {
        self.tombstone_end_covering(ext).is_some()
    }

    fn can_insert_tombstone(&self, start: u64, end: u64) -> bool {
        if self.dropped_ranges.len() < self.max_dropped_ranges() {
            return true;
        }
        let merges_prev = self
            .dropped_ranges
            .range(..=start)
            .next_back()
            .is_some_and(|(_, &prev_e)| prev_e.saturating_add(1) >= start);
        let merges_next = self
            .dropped_ranges
            .range(start..=end.saturating_add(1))
            .next()
            .is_some();
        merges_prev || merges_next
    }

    fn insert_tombstone(&mut self, mut start: u64, mut end: u64) -> bool {
        if start > end || !self.can_insert_tombstone(start, end) {
            return false;
        }
        // Merge with an interval starting at or before `start` that overlaps or touches `start`.
        if let Some((&prev_s, &prev_e)) = self.dropped_ranges.range(..=start).next_back()
            && prev_e.saturating_add(1) >= start
        {
            start = prev_s;
            end = end.max(prev_e);
            self.dropped_ranges.remove(&prev_s);
        }
        // Absorb any subsequent intervals overlapping or touching `end`.
        let mut to_remove = Vec::new();
        for (&ns, &ne) in self.dropped_ranges.range(start..=end.saturating_add(1)) {
            end = end.max(ne);
            to_remove.push(ns);
        }
        for k in to_remove {
            self.dropped_ranges.remove(&k);
        }
        self.dropped_ranges.insert(start, end);
        true
    }

    fn count_tombstoned_in(&self, start: u64, end_exclusive: u64) -> u64 {
        if start >= end_exclusive {
            return 0;
        }
        let mut total = 0u64;
        if let Some((&_ps, &pe)) = self.dropped_ranges.range(..start).next_back()
            && pe >= start
        {
            let hi = pe.min(end_exclusive - 1);
            total = total.saturating_add(hi - start + 1);
        }
        for (&s, &e) in self.dropped_ranges.range(start..end_exclusive) {
            let hi = e.min(end_exclusive - 1);
            total = total.saturating_add(hi - s + 1);
        }
        total
    }

    fn prune_below(&mut self, new_next: u64) {
        if new_next <= self.next_deliver_ext {
            return;
        }
        let delta = new_next - self.next_deliver_ext;
        self.next_deliver_seq = self
            .next_deliver_seq
            .wrapping_add((delta & u64::from(SEQ_MASK)) as u32);
        self.next_deliver_ext = new_next;

        // Evict buffered packets strictly below `new_next`.
        while let Some((&k, _)) = self.packets.first_key_value() {
            if k < new_next {
                let (_, entry) = self.packets.pop_first().expect("checked first");
                self.buffered_bytes = self.buffered_bytes.saturating_sub(entry.payload.len());
            } else {
                break;
            }
        }
        // Evict missing entries strictly below `new_next`.
        while let Some((&k, _)) = self.missing.first_key_value() {
            if k < new_next {
                self.missing.pop_first();
            } else {
                break;
            }
        }
        // Trim or drop tombstone intervals strictly below `new_next`.
        while let Some((&s, &e)) = self.dropped_ranges.first_key_value() {
            if e < new_next {
                self.dropped_ranges.pop_first();
            } else if s < new_next {
                self.dropped_ranges.pop_first();
                self.dropped_ranges.insert(new_next, e);
                break;
            } else {
                break;
            }
        }
    }

    fn skip_leading_tombstones(&mut self) {
        while let Some(end) = self.tombstone_end_covering(self.next_deliver_ext) {
            self.prune_below(end.saturating_add(1));
        }
    }

    pub fn next_ack_seq(&self) -> SeqNumber {
        let mut cursor = self.next_deliver_ext;
        loop {
            if let Some(end) = self.tombstone_end_covering(cursor) {
                cursor = end.saturating_add(1);
                continue;
            }
            if self.packets.contains_key(&cursor) {
                cursor = cursor.saturating_add(1);
                continue;
            }
            break;
        }
        self.ext_to_seq(cursor)
    }

    pub fn available_buffer_packets(&self) -> u32 {
        self.capacity.saturating_sub(self.packets.len()) as u32
    }

    fn compute_delivery_at(&mut self, raw_ts_us: u32, now: Instant) -> Instant {
        let anchor = self.ts_anchor.get_or_insert(TsAnchor {
            base_wall: now,
            last_raw_ts: raw_ts_us,
            last_rel_us: 0,
            drift_offset_us: 0,
            drift_window_start: now,
            drift_sum_us: 0,
            drift_count: 0,
        });
        let step = raw_ts_us.wrapping_sub(anchor.last_raw_ts) as i32 as i64;
        let rel_us = anchor.last_rel_us.saturating_add(step);
        if step >= 0 {
            anchor.last_raw_ts = raw_ts_us;
            anchor.last_rel_us = rel_us;
            let actual_elapsed_us = now
                .saturating_duration_since(anchor.base_wall)
                .as_micros()
                .min(i64::MAX as u128) as i64;
            let drift_sample = actual_elapsed_us
                .saturating_sub(rel_us)
                .saturating_sub(anchor.drift_offset_us);
            anchor.drift_sum_us = anchor
                .drift_sum_us
                .saturating_add(drift_sample.clamp(-DRIFT_SAMPLE_CLAMP_US, DRIFT_SAMPLE_CLAMP_US));
            anchor.drift_count = anchor.drift_count.saturating_add(1);
            if anchor.drift_count >= DRIFT_MIN_SAMPLES
                && now.saturating_duration_since(anchor.drift_window_start) >= DRIFT_MIN_WINDOW
            {
                let avg = anchor.drift_sum_us / i64::from(anchor.drift_count);
                let step_adj = avg.clamp(-DRIFT_STEP_CLAMP_US, DRIFT_STEP_CLAMP_US);
                anchor.drift_offset_us = anchor
                    .drift_offset_us
                    .saturating_add(step_adj)
                    .clamp(-MAX_DRIFT_OFFSET_US, MAX_DRIFT_OFFSET_US);
                anchor.drift_sum_us = 0;
                anchor.drift_count = 0;
                anchor.drift_window_start = now;
            }
        }
        let target_rel_us = rel_us.saturating_add(anchor.drift_offset_us);
        let raw_delivery = if target_rel_us >= 0 {
            anchor.base_wall + Duration::from_micros(target_rel_us as u64) + self.latency
        } else {
            let back = Duration::from_micros(target_rel_us.unsigned_abs());
            anchor
                .base_wall
                .checked_sub(back)
                .unwrap_or(anchor.base_wall)
                + self.latency
        };
        let max_delivery = now
            + self
                .latency
                .saturating_mul(2)
                .saturating_add(MAX_REORDER_DELAY);
        raw_delivery.min(max_delivery)
    }

    fn count_evicted_unacked(&self, start: u64, end_exclusive: u64) -> u64 {
        let total = end_exclusive.saturating_sub(start);
        let tombstoned = self.count_tombstoned_in(start, end_exclusive);
        total.saturating_sub(tombstoned)
    }

    /// Insert one incoming data packet and return immediate NAK entries if a new gap opened.
    pub fn insert(
        &mut self,
        seq: SeqNumber,
        raw_ts_us: u32,
        payload: Bytes,
        now: Instant,
    ) -> SrtProtoResult<Vec<NakEntry>> {
        self.received_packets += 1;
        if !self.initialized {
            self.initialized = true;
            if seq.is_before(self.next_deliver_seq)
                || seq.diff(self.next_deliver_seq) > self.capacity as i32
            {
                self.next_deliver_seq = seq;
                self.next_deliver_ext = 0;
            }
            self.highest_ext = None;
        }

        let offset = seq.diff(self.next_deliver_seq);
        if offset < 0 {
            self.duplicate_packets += 1;
            return Ok(Vec::new());
        }
        if offset > SEQ_HALF / 2 {
            // Ignore implausible wraparound jump.
            self.duplicate_packets += 1;
            return Ok(Vec::new());
        }
        let ext = self.next_deliver_ext + offset as u64;
        if self.is_dropped(ext) || self.packets.contains_key(&ext) {
            self.duplicate_packets += 1;
            return Ok(Vec::new());
        }

        if payload.len() > self.max_buffered_bytes {
            return Err(SrtProtoError::BufferFull {
                capacity: self.capacity,
            });
        }

        if offset as usize >= self.capacity {
            if !self.tlpktdrop {
                return Err(SrtProtoError::BufferFull {
                    capacity: self.capacity,
                });
            }
            let target_next = ext - (self.capacity as u64 - 1);
            let dropped = self.count_evicted_unacked(self.next_deliver_ext, target_next);
            self.dropped_too_late = self.dropped_too_late.saturating_add(dropped);
            self.prune_below(target_next);
        }

        while self.buffered_bytes.saturating_add(payload.len()) > self.max_buffered_bytes {
            if !self.tlpktdrop {
                return Err(SrtProtoError::BufferFull {
                    capacity: self.capacity,
                });
            }
            let Some((&oldest_ext, _)) = self.packets.first_key_value() else {
                break;
            };
            let new_next = oldest_ext.saturating_add(1);
            let dropped = self.count_evicted_unacked(self.next_deliver_ext, new_next);
            self.dropped_too_late = self.dropped_too_late.saturating_add(dropped);
            self.prune_below(new_next);
        }

        let delivery_at = self.compute_delivery_at(raw_ts_us, now);
        self.buffered_bytes = self.buffered_bytes.saturating_add(payload.len());
        self.packets.insert(
            ext,
            RecvEntry {
                delivery_at,
                payload,
            },
        );
        self.missing.remove(&ext);

        let mut immediate_naks = Vec::new();
        if self.highest_ext.is_none_or(|h| ext > h) {
            let start_gap = self
                .highest_ext
                .map_or(self.next_deliver_ext, |h| h.saturating_add(1))
                .max(self.next_deliver_ext);
            let mut gap_start = None;
            let mut gap_end = None;
            for g in (start_gap..ext).take(self.capacity) {
                if self.packets.contains_key(&g) || self.is_dropped(g) {
                    continue;
                }
                let seq_g = self.ext_to_seq(g);
                if self.missing.len() < self.capacity {
                    self.missing.entry(g).or_insert(MissingState {
                        last_nak_at: Some(now),
                    });
                }
                gap_start.get_or_insert(seq_g);
                gap_end = Some(seq_g);
            }
            if let (Some(s), Some(e)) = (gap_start, gap_end) {
                if s == e {
                    immediate_naks.push(NakEntry::Single(s));
                } else {
                    immediate_naks.push(NakEntry::Range { start: s, end: e });
                }
            }
            self.highest_ext = Some(ext);
        }
        Ok(immediate_naks)
    }

    /// Handle an incoming `DROPREQ` range `[first, last]` from the sender.
    /// Clips ranges starting below `next_deliver_seq`, rejects non-head ranges outside the
    /// receive window (`capacity`), and enforces a strict cap on `dropped_ranges.len()`.
    pub fn apply_drop_req(&mut self, first: SeqNumber, last: SeqNumber) {
        if last.is_before(self.next_deliver_seq) {
            return;
        }
        let end_off = last.diff(self.next_deliver_seq);
        if !(0..=SEQ_HALF / 2).contains(&end_off) {
            return;
        }
        let raw_start_off = first.diff(self.next_deliver_seq);
        if raw_start_off < -(SEQ_HALF / 2) {
            return;
        }
        let start_off = raw_start_off.max(0);
        if start_off > end_off {
            return;
        }
        if start_off > 0 && end_off >= self.capacity as i32 {
            return;
        }
        let start_ext = self.next_deliver_ext + start_off as u64;
        let end_ext = self.next_deliver_ext + end_off as u64;
        if start_ext > self.next_deliver_ext && !self.can_insert_tombstone(start_ext, end_ext) {
            return;
        }
        // A late first data packet must not rewind a committed drop.
        self.initialized = true;

        let mut removed_missing = Vec::new();
        for (&k, _) in self.missing.range(start_ext..=end_ext) {
            removed_missing.push(k);
        }
        for k in removed_missing {
            self.missing.remove(&k);
            self.dropped_too_late = self.dropped_too_late.saturating_add(1);
        }

        let mut removed_packets = Vec::new();
        for (&k, _) in self.packets.range(start_ext..=end_ext) {
            removed_packets.push(k);
        }
        for k in removed_packets {
            if let Some(entry) = self.packets.remove(&k) {
                self.buffered_bytes = self.buffered_bytes.saturating_sub(entry.payload.len());
                self.dropped_too_late = self.dropped_too_late.saturating_add(1);
            }
        }

        if start_ext == self.next_deliver_ext {
            self.prune_below(end_ext.saturating_add(1));
            self.skip_leading_tombstones();
            if self.highest_ext.is_none_or(|h| h < end_ext) {
                self.highest_ext = Some(end_ext);
            }
        } else {
            let _ = self.insert_tombstone(start_ext, end_ext);
        }
    }

    /// Drain all in-order packets whose TSBPD deadline has passed at `now`.
    /// Skips `DROPREQ` tombstones and, when `tlpktdrop` is enabled, missing gaps once due.
    pub fn poll_deliver(&mut self, now: Instant) -> VecDeque<SrtDelivery> {
        self.drain_ready(Some(now))
    }

    /// SHUTDOWN ends the playout clock. Honor explicit skips with a loss
    /// boundary but never expire an outstanding gap to manufacture an EOF.
    pub(crate) fn finish(&mut self) -> VecDeque<SrtDelivery> {
        self.drain_ready(None)
    }

    pub(crate) fn has_incomplete_tail(&self) -> bool {
        self.delivered_end_ext != self.next_deliver_ext
            || !self.dropped_ranges.is_empty()
            || !self.packets.is_empty()
    }

    fn drain_ready(&mut self, now: Option<Instant>) -> VecDeque<SrtDelivery> {
        let mut out = VecDeque::new();
        loop {
            self.skip_leading_tombstones();
            if let Some(entry) = self.packets.get(&self.next_deliver_ext) {
                if now.is_none_or(|at| at >= entry.delivery_at) {
                    let (_, entry) = self.packets.pop_first().expect("present");
                    self.buffered_bytes = self.buffered_bytes.saturating_sub(entry.payload.len());
                    out.push_back(SrtDelivery {
                        payload: entry.payload,
                        skipped_before: self.next_deliver_ext - self.delivered_end_ext,
                    });
                    self.prune_below(self.next_deliver_ext.saturating_add(1));
                    self.delivered_end_ext = self.next_deliver_ext;
                    continue;
                }
                break;
            }
            if self.tlpktdrop
                && let Some((&next_ext, next_entry)) = self.packets.first_key_value()
                && now.is_some_and(|at| at >= next_entry.delivery_at)
            {
                let dropped = self.count_evicted_unacked(self.next_deliver_ext, next_ext);
                self.dropped_too_late = self.dropped_too_late.saturating_add(dropped);
                self.prune_below(next_ext);
                continue;
            }
            break;
        }
        out
    }

    /// Collect missing sequences eligible for periodic NAK re-report.
    pub fn poll_periodic_naks(&mut self, now: Instant, min_interval: Duration) -> Vec<NakEntry> {
        let mut due = Vec::new();
        let next_ext = self.next_deliver_ext;
        let next_seq = self.next_deliver_seq;
        for (&ext, state) in &mut self.missing {
            if ext < next_ext {
                continue;
            }
            let ready = state
                .last_nak_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= min_interval);
            if ready {
                state.last_nak_at = Some(now);
                let delta = ext - next_ext;
                due.push(next_seq.wrapping_add((delta & u64::from(SEQ_MASK)) as u32));
            }
        }
        compact_nak_entries(&due)
    }

    /// Earliest instant when the next deliverable packet becomes due for delivery.
    /// When `tlpktdrop` is disabled and the head-of-line sequence is missing, returns `None`
    /// so callers wait for retransmission or `DROPREQ` instead of busy-spinning on later packets.
    pub fn next_delivery_deadline(&self) -> Option<Instant> {
        if self.tlpktdrop {
            return self
                .packets
                .first_key_value()
                .map(|(_, entry)| entry.delivery_at);
        }
        let mut head = self.next_deliver_ext;
        while let Some(end) = self.tombstone_end_covering(head) {
            head = end.saturating_add(1);
        }
        self.packets.get(&head).map(|entry| entry.delivery_at)
    }

    pub fn has_missing(&self) -> bool {
        !self.missing.is_empty()
    }
}

pub fn compact_nak_entries(seqs: &[SeqNumber]) -> Vec<NakEntry> {
    let mut entries = Vec::new();
    let mut i = 0usize;
    while i < seqs.len() && entries.len() < MAX_NAK_ENTRIES {
        let start = seqs[i];
        let mut end = start;
        while i + 1 < seqs.len() && seqs[i + 1] == end.next() {
            end = seqs[i + 1];
            i += 1;
        }
        if start == end {
            entries.push(NakEntry::Single(start));
        } else {
            entries.push(NakEntry::Range { start, end });
        }
        i += 1;
    }
    entries
}
