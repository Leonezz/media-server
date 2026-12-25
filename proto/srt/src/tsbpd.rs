//! TSBPD (Timestamp-Based Packet Delivery) receiver buffer with wrap handling, NAK, and TLPKTDROP.

use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};

use bytes::Bytes;
use srt_formats::{MAX_NAK_ENTRIES, NakEntry, SeqNumber};

#[derive(Debug, Clone)]
struct RecvEntry {
    delivery_at: Instant,
    payload: Bytes,
}

#[derive(Debug)]
struct MissingState {
    last_nak_at: Option<Instant>,
}

/// Ordered TSBPD receive jitter buffer.
///
/// Keyed by signed offset relative to `next_deliver_seq` so 31-bit sequence wraparound
/// preserves strict delivery order without special-casing wrap boundaries.
#[derive(Debug)]
pub struct TsbpdReceiver {
    capacity: usize,
    latency: Duration,
    tlpktdrop: bool,
    initialized: bool,
    next_deliver_seq: SeqNumber,
    highest_seq: SeqNumber,
    base_time: Option<(Instant, u64)>,
    last_raw_ts: u32,
    ts_wrap_count: u64,
    packets: BTreeMap<i32, RecvEntry>,
    missing: BTreeMap<i32, MissingState>,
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
        Self {
            capacity: capacity.max(32),
            latency,
            tlpktdrop,
            initialized: false,
            next_deliver_seq: initial_seq,
            highest_seq: initial_seq.prev(),
            base_time: None,
            last_raw_ts: 0,
            ts_wrap_count: 0,
            packets: BTreeMap::new(),
            missing: BTreeMap::new(),
            dropped_too_late: 0,
            received_packets: 0,
            duplicate_packets: 0,
        }
    }

    pub fn set_latency(&mut self, latency: Duration) {
        self.latency = latency;
    }

    pub fn latency(&self) -> Duration {
        self.latency
    }

    pub fn next_ack_seq(&self) -> SeqNumber {
        let mut cursor = self.next_deliver_seq;
        while self
            .packets
            .contains_key(&cursor.diff(self.next_deliver_seq))
        {
            cursor = cursor.next();
        }
        cursor
    }

    pub fn available_buffer_packets(&self) -> u32 {
        self.capacity.saturating_sub(self.packets.len()) as u32
    }

    fn unwrap_ts_us(&mut self, raw_ts: u32) -> u64 {
        if self.base_time.is_some() {
            // Detect 32-bit unsigned microsecond wrap (~71.5 min).
            let delta = raw_ts.wrapping_sub(self.last_raw_ts) as i32;
            if delta > 0 && raw_ts < self.last_raw_ts {
                self.ts_wrap_count += 1;
            } else if delta < 0 && raw_ts > self.last_raw_ts {
                // Slightly out-of-order packet from just before wrap.
                return (self.ts_wrap_count.saturating_sub(1) << 32) | u64::from(raw_ts);
            }
        }
        self.last_raw_ts = raw_ts;
        (self.ts_wrap_count << 32) | u64::from(raw_ts)
    }

    /// Rebase relative keys whenever `next_deliver_seq` moves forward by `advance`.
    fn advance_base(&mut self, advance: i32) {
        if advance <= 0 {
            return;
        }
        self.next_deliver_seq = self.next_deliver_seq.wrapping_add(advance as u32);
        let old_packets = std::mem::take(&mut self.packets);
        for (k, v) in old_packets {
            let nk = k - advance;
            if nk >= 0 {
                self.packets.insert(nk, v);
            }
        }
        let old_missing = std::mem::take(&mut self.missing);
        for (k, v) in old_missing {
            let nk = k - advance;
            if nk >= 0 {
                self.missing.insert(nk, v);
            }
        }
    }

    /// Insert one incoming data packet and return immediate NAK entries if a new gap opened.
    pub fn insert(
        &mut self,
        seq: SeqNumber,
        raw_ts_us: u32,
        payload: Bytes,
        now: Instant,
    ) -> Vec<NakEntry> {
        self.received_packets += 1;
        if !self.initialized {
            self.initialized = true;
            // Anchor on first received packet if caller's initial_seq differed (e.g. mid-stream).
            if seq.is_before(self.next_deliver_seq)
                || seq.diff(self.next_deliver_seq) > self.capacity as i32
            {
                self.next_deliver_seq = seq;
            }
            self.highest_seq = self.next_deliver_seq.prev();
        }

        let offset = seq.diff(self.next_deliver_seq);
        if offset < 0 {
            self.duplicate_packets += 1;
            return Vec::new();
        }
        if offset as usize >= self.capacity {
            // Avoid unbounded map growth under adversarial jumps.
            return Vec::new();
        }
        if self.packets.contains_key(&offset) {
            self.duplicate_packets += 1;
            return Vec::new();
        }

        let unwrapped = self.unwrap_ts_us(raw_ts_us);
        let (base_wall, base_ts) = *self.base_time.get_or_insert((now, unwrapped));
        let delivery_at = if unwrapped >= base_ts {
            base_wall + Duration::from_micros(unwrapped - base_ts) + self.latency
        } else {
            let delta = Duration::from_micros(base_ts - unwrapped);
            base_wall.checked_sub(delta).unwrap_or(base_wall) + self.latency
        };

        self.packets.insert(
            offset,
            RecvEntry {
                delivery_at,
                payload,
            },
        );
        self.missing.remove(&offset);

        let mut immediate_naks = Vec::new();
        if seq.is_after(self.highest_seq) {
            let mut gap_start = None;
            let mut gap_end = None;
            let mut cursor = self.highest_seq.next();
            while cursor != seq {
                let g_off = cursor.diff(self.next_deliver_seq);
                if g_off >= 0 && !self.packets.contains_key(&g_off) {
                    self.missing.entry(g_off).or_insert(MissingState {
                        last_nak_at: Some(now),
                    });
                    gap_start.get_or_insert(cursor);
                    gap_end = Some(cursor);
                }
                cursor = cursor.next();
            }
            if let (Some(s), Some(e)) = (gap_start, gap_end) {
                if s == e {
                    immediate_naks.push(NakEntry::Single(s));
                } else {
                    immediate_naks.push(NakEntry::Range { start: s, end: e });
                }
            }
            self.highest_seq = seq;
        }
        immediate_naks
    }

    /// Handle an incoming `DROPREQ` range `[first, last]` from the sender.
    pub fn apply_drop_req(&mut self, first: SeqNumber, last: SeqNumber) {
        if last.is_before(self.next_deliver_seq) {
            return;
        }
        let end_off = last.diff(self.next_deliver_seq);
        if end_off < 0 || end_off as usize > self.capacity {
            return;
        }
        let start_off = first.diff(self.next_deliver_seq).max(0);
        for off in start_off..=end_off {
            if self.missing.remove(&off).is_some() {
                self.dropped_too_late += 1;
            }
        }
        if start_off == 0 {
            self.advance_base(end_off + 1);
        }
    }

    /// Drain all in-order packets whose TSBPD deadline has passed at `now`.
    /// When `tlpktdrop` is enabled, skip missing gaps once the next received packet is due.
    pub fn poll_deliver(&mut self, now: Instant) -> VecDeque<Bytes> {
        let mut out = VecDeque::new();
        loop {
            if let Some(entry) = self.packets.get(&0) {
                if now >= entry.delivery_at {
                    let entry = self.packets.remove(&0).expect("present");
                    out.push_back(entry.payload);
                    self.advance_base(1);
                    continue;
                }
                break;
            }
            if self.tlpktdrop
                && let Some((&next_off, next_entry)) = self.packets.first_key_value()
                && now >= next_entry.delivery_at
            {
                self.dropped_too_late += next_off as u64;
                self.advance_base(next_off);
                continue;
            }
            break;
        }
        out
    }

    /// Collect missing sequences eligible for periodic NAK re-report.
    pub fn poll_periodic_naks(&mut self, now: Instant, min_interval: Duration) -> Vec<NakEntry> {
        let mut due = Vec::new();
        for (&off, state) in &mut self.missing {
            let ready = state
                .last_nak_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= min_interval);
            if ready {
                state.last_nak_at = Some(now);
                due.push(self.next_deliver_seq.wrapping_add(off as u32));
            }
        }
        compact_nak_entries(&due)
    }

    /// Earliest instant when the next buffered packet becomes due for delivery.
    pub fn next_delivery_deadline(&self) -> Option<Instant> {
        self.packets
            .first_key_value()
            .map(|(_, entry)| entry.delivery_at)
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
