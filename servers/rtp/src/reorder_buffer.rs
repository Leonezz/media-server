//! Zero-latency in-order pass-through & NACK/RTX gap-holding RTP reorder buffer.
//!
//! When RTP packets arrive in sequence order, [`RtpReorderBuffer::push`] yields them
//! immediately with zero buffering delay. When a sequence gap occurs, subsequent packets
//! are held in modular `u16` order until either the missing sequence number arrives
//! (via network reorder or RFC 4588 RTX) or `max_wait` / `max_capacity` is exceeded.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use rtp_formats::packet::RtpTrivialPacket;

#[derive(Debug)]
struct BufferedEntry {
    arrived_at: Instant,
    packet: RtpTrivialPacket,
}

#[derive(Debug)]
pub struct RtpReorderBuffer {
    initialized: bool,
    expected_seq: u16,
    max_capacity: usize,
    max_wait: Duration,
    /// Keyed by modular offset `seq.wrapping_sub(expected_seq)` in `1..32768`.
    pending: BTreeMap<u16, BufferedEntry>,
    gap_started_at: Option<Instant>,
}

impl RtpReorderBuffer {
    pub fn new(max_capacity: usize, max_wait: Duration) -> Self {
        Self {
            initialized: false,
            expected_seq: 0,
            max_capacity: max_capacity.max(8),
            max_wait,
            pending: BTreeMap::new(),
            gap_started_at: None,
        }
    }

    /// Feed a primary or RTX-unwrapped RTP packet and drain all newly contiguous packets.
    pub fn push(&mut self, now: Instant, packet: RtpTrivialPacket) -> Vec<RtpTrivialPacket> {
        let seq = packet.header.sequence_number;
        if !self.initialized {
            self.initialized = true;
            self.expected_seq = seq.wrapping_add(1);
            return vec![packet];
        }

        let delta = seq.wrapping_sub(self.expected_seq) as i16;
        if delta < 0 {
            // Duplicate or already-flushed late packet; ignore so FU-A state isn't corrupted.
            return Vec::new();
        }
        if delta == 0 {
            let mut out = vec![packet];
            self.advance_expected_and_drain(&mut out);
            self.refresh_gap_timer();
            return out;
        }

        let offset = delta as u16;
        if offset as usize > self.max_capacity * 4 {
            // Stream reset / massive jump: flush everything and resync.
            let mut out = self.force_flush_all();
            self.expected_seq = seq.wrapping_add(1);
            out.push(packet);
            return out;
        }

        self.pending.entry(offset).or_insert(BufferedEntry {
            arrived_at: now,
            packet,
        });
        if self.gap_started_at.is_none() {
            self.gap_started_at = Some(now);
        }

        let mut out = Vec::new();
        if self.pending.len() >= self.max_capacity || self.is_gap_expired(now) {
            self.skip_to_first_pending(&mut out);
            self.refresh_gap_timer();
        }
        out
    }

    /// Advance timer on `tick` to release packets waiting behind an unrecoverable loss gap.
    pub fn poll_timeout(&mut self, now: Instant) -> Vec<RtpTrivialPacket> {
        let mut out = Vec::new();
        while self.is_gap_expired(now) {
            self.skip_to_first_pending(&mut out);
            self.refresh_gap_timer();
        }
        out
    }

    fn is_gap_expired(&self, now: Instant) -> bool {
        self.gap_started_at
            .is_some_and(|t0| now.saturating_duration_since(t0) >= self.max_wait)
    }

    fn advance_expected_and_drain(&mut self, out: &mut Vec<RtpTrivialPacket>) {
        // Shift all keys down by 1 as `expected_seq` advances, draining contiguous prefix.
        let mut step = 1u16;
        while let Some(entry) = self.pending.remove(&step) {
            out.push(entry.packet);
            step = step.saturating_add(1);
        }
        self.expected_seq = self.expected_seq.wrapping_add(step);
        if !self.pending.is_empty() {
            let old = std::mem::take(&mut self.pending);
            for (k, v) in old {
                self.pending.insert(k - step, v);
            }
        }
    }

    fn skip_to_first_pending(&mut self, out: &mut Vec<RtpTrivialPacket>) {
        let Some((&first_offset, _)) = self.pending.iter().next() else {
            self.gap_started_at = None;
            return;
        };
        // Jump `expected_seq` across the unrecovered gap to `expected_seq + first_offset`
        let old = std::mem::take(&mut self.pending);
        self.expected_seq = self.expected_seq.wrapping_add(first_offset);
        for (k, v) in old {
            let shifted = k - first_offset;
            if shifted == 0 {
                out.push(v.packet);
            } else {
                self.pending.insert(shifted, v);
            }
        }
        self.advance_expected_and_drain(out);
    }

    fn force_flush_all(&mut self) -> Vec<RtpTrivialPacket> {
        self.gap_started_at = None;
        let old = std::mem::take(&mut self.pending);
        old.into_values().map(|e| e.packet).collect()
    }

    fn refresh_gap_timer(&mut self) {
        self.gap_started_at = self.pending.values().map(|e| e.arrived_at).min();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtp_formats::header::RtpHeaderBuilder;
    use tokio_util::bytes::Bytes;

    fn pkt(seq: u16) -> RtpTrivialPacket {
        let hdr = RtpHeaderBuilder::new().sequence_number(seq).build();
        RtpTrivialPacket::new(hdr, Bytes::from_static(&[0xAA]))
    }

    #[test]
    fn test_reorder_buffer_zero_latency_and_rtx_gap_fill_across_wraparound() {
        let t0 = Instant::now();
        let mut buf = RtpReorderBuffer::new(64, Duration::from_millis(200));

        // 1. In-order pass-through with zero delay
        let out = buf.push(t0, pkt(65534));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].header.sequence_number, 65534);

        // 2. Drop 65535 and 0; receive 1 and 2 -> held in buffer
        assert!(buf.push(t0, pkt(1)).is_empty());
        assert!(buf.push(t0, pkt(2)).is_empty());

        // 3. RTX recovers 65535 -> flushes 65535, still waiting on 0
        let out = buf.push(t0 + Duration::from_millis(10), pkt(65535));
        assert_eq!(
            out.iter()
                .map(|p| p.header.sequence_number)
                .collect::<Vec<_>>(),
            vec![65535]
        );

        // 4. RTX recovers 0 -> immediately flushes [0, 1, 2] in order!
        let out = buf.push(t0 + Duration::from_millis(15), pkt(0));
        assert_eq!(
            out.iter()
                .map(|p| p.header.sequence_number)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn test_reorder_buffer_timeout_skips_unrecoverable_gap() {
        let t0 = Instant::now();
        let mut buf = RtpReorderBuffer::new(64, Duration::from_millis(150));
        assert_eq!(buf.push(t0, pkt(10)).len(), 1);
        assert!(buf.push(t0 + Duration::from_millis(5), pkt(12)).is_empty());
        assert!(buf.poll_timeout(t0 + Duration::from_millis(100)).is_empty());

        let flushed = buf.poll_timeout(t0 + Duration::from_millis(160));
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].header.sequence_number, 12);
    }
}
