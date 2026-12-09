use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use rtp_formats::{
    packet::{RtpTrivialPacket, sequencer::RtpTrivialSequencer},
    rtcp::feedback::NackEntry,
};

const DEFAULT_MAX_NACK_RETRIES: u8 = 10;
const DEFAULT_MAX_NACK_AGE: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, Default)]
struct MissingSeqState {
    first_nack_at: Option<Instant>,
    last_nack_at: Option<Instant>,
    retries: u8,
}

#[derive(Debug, Default)]
pub struct NackPollOutcome {
    pub nacks: Vec<NackEntry>,
    /// Sequence numbers permanently evicted on this poll (retries or `max_age` exhausted).
    pub abandoned: Vec<u16>,
}

/// Tracks missing RTP sequence numbers on a receive stream and builds RFC 4585 NACK entries
/// with per-sequence cooldown throttling and retry/age eviction.
#[derive(Debug)]
pub struct LossDetector {
    initialized: bool,
    highest_seq: u16,
    max_window: u16,
    max_retries: u8,
    max_age: Duration,
    missing: BTreeMap<u16, MissingSeqState>,
}

impl LossDetector {
    pub fn new(max_window: u16) -> Self {
        Self {
            initialized: false,
            highest_seq: 0,
            max_window: max_window.max(16),
            max_retries: DEFAULT_MAX_NACK_RETRIES,
            max_age: DEFAULT_MAX_NACK_AGE,
            missing: BTreeMap::new(),
        }
    }

    pub fn with_max_age(mut self, max_age: Duration) -> Self {
        self.max_age = max_age;
        self
    }

    /// Record an incoming primary RTP sequence number and return `true` if a new sequence gap opened.
    pub fn on_packet_received(&mut self, seq: u16) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.highest_seq = seq;
            return false;
        }

        let diff = seq.wrapping_sub(self.highest_seq) as i16;
        if diff == 0 {
            return false;
        }

        if diff > 0 {
            let gap = diff as u16;
            let mut opened_gap = false;
            if gap > self.max_window {
                // Large jump (e.g. stream reset); reset window cleanly.
                self.missing.clear();
            } else {
                for offset in 1..gap {
                    self.missing
                        .entry(self.highest_seq.wrapping_add(offset))
                        .or_default();
                    opened_gap = true;
                }
            }
            self.highest_seq = seq;
            self.prune_old();
            opened_gap
        } else {
            // Out-of-order / bare-retransmitted packet arrived.
            self.missing.remove(&seq);
            false
        }
    }

    /// Mark `original_seq` as recovered by an RFC 4588 RTX packet.
    /// Returns `true` if `original_seq` was actively missing in the loss window.
    pub fn on_rtx_repaired(&mut self, original_seq: u16) -> bool {
        self.missing.remove(&original_seq).is_some()
    }

    fn prune_old(&mut self) {
        let highest = self.highest_seq;
        let max_window = self.max_window;
        self.missing
            .retain(|&s, _| highest.wrapping_sub(s) <= max_window);
    }

    pub fn missing_count(&self) -> usize {
        self.missing.len()
    }

    /// Pure read-only snapshot of all currently missing sequence numbers.
    pub fn pending_nacks(&self) -> Vec<NackEntry> {
        if self.missing.is_empty() {
            return Vec::new();
        }
        let highest = self.highest_seq;
        let mut ordered: Vec<u16> = self.missing.keys().copied().collect();
        ordered.sort_by_key(|&s| std::cmp::Reverse(highest.wrapping_sub(s)));
        NackEntry::from_sequence_numbers(&ordered)
    }

    /// Poll due RFC 4585 NACK entries at `now`, respecting `min_interval` per sequence number
    /// and evicting sequence numbers that have exceeded `max_retries` or `max_age`.
    pub fn poll_nacks(&mut self, now: Instant, min_interval: Duration) -> Vec<NackEntry> {
        self.poll_nacks_with_abandoned(now, min_interval).nacks
    }

    /// Poll due RFC 4585 NACK entries together with any sequence numbers permanently abandoned
    /// on this poll so an upstream [`RtpTrivialSequencer`] can advance past unrecoverable gaps.
    pub fn poll_nacks_with_abandoned(
        &mut self,
        now: Instant,
        min_interval: Duration,
    ) -> NackPollOutcome {
        if self.missing.is_empty() {
            return NackPollOutcome::default();
        }

        let max_retries = self.max_retries;
        let max_age = self.max_age;
        let highest = self.highest_seq;
        let mut abandoned = Vec::new();
        self.missing.retain(|&seq, state| {
            let age_expired = state
                .first_nack_at
                .is_some_and(|t0| now.saturating_duration_since(t0) >= max_age);
            let retries_expired = state.retries >= max_retries
                && state
                    .last_nack_at
                    .is_some_and(|t| now.saturating_duration_since(t) >= min_interval);
            if age_expired || retries_expired {
                abandoned.push(seq);
                false
            } else {
                true
            }
        });
        abandoned.sort_by_key(|&s| std::cmp::Reverse(highest.wrapping_sub(s)));

        let mut due = Vec::new();
        for (&seq, state) in &mut self.missing {
            let ready = match state.last_nack_at {
                None => true,
                Some(prev) => {
                    state.retries < max_retries
                        && now.saturating_duration_since(prev) >= min_interval
                }
            };
            if ready {
                let _ = state.first_nack_at.get_or_insert(now);
                state.last_nack_at = Some(now);
                state.retries = state.retries.saturating_add(1);
                due.push(seq);
            }
        }

        let nacks = if due.is_empty() {
            Vec::new()
        } else {
            due.sort_by_key(|&s| std::cmp::Reverse(highest.wrapping_sub(s)));
            NackEntry::from_sequence_numbers(&due)
        };

        NackPollOutcome { nacks, abandoned }
    }

    pub fn clear(&mut self) {
        self.missing.clear();
    }
}

/// Thin wall-clock watchdog that observes [`RtpTrivialSequencer::pending_gap`] and skips any
/// head-of-line gap remaining unrecovered past `max_wait`, keeping [`RtpTrivialSequencer`]
/// itself pure RFC 3550 sequence-space logic without wall-clock dependencies.
#[derive(Debug, Clone, Copy)]
pub struct SequencerGapWatchdog {
    max_wait: Duration,
    watching: Option<(u16, Instant)>,
}

impl SequencerGapWatchdog {
    pub fn new(max_wait: Duration) -> Self {
        Self {
            max_wait,
            watching: None,
        }
    }

    #[inline]
    pub fn next_timeout(&self) -> Option<Instant> {
        self.watching.map(|(_, since)| since + self.max_wait)
    }

    pub fn observe_and_poll(
        &mut self,
        now: Instant,
        sequencer: &mut RtpTrivialSequencer,
    ) -> Vec<RtpTrivialPacket> {
        let mut out = Vec::new();
        loop {
            match sequencer.pending_gap() {
                None => {
                    self.watching = None;
                    break;
                }
                Some(gap_seq) => match self.watching {
                    Some((watched_seq, since)) if watched_seq == gap_seq => {
                        if now.saturating_duration_since(since) >= self.max_wait {
                            out.extend(sequencer.skip_next_gap());
                            self.watching = sequencer.pending_gap().map(|next| (next, now));
                        } else {
                            break;
                        }
                    }
                    _ => {
                        self.watching = Some((gap_seq, now));
                        break;
                    }
                },
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtp_formats::header::RtpHeaderBuilder;
    use tokio_util::bytes::Bytes;
    use utils::traits::buffer::GenericSequencer;

    fn pkt(seq: u16) -> RtpTrivialPacket {
        let hdr = RtpHeaderBuilder::new().sequence_number(seq).build();
        RtpTrivialPacket::new(hdr, Bytes::from_static(&[0xAA]))
    }

    #[test]
    fn test_loss_detector_gap_and_recovery() {
        let mut detector = LossDetector::new(128);
        assert!(!detector.on_packet_received(100));
        assert!(!detector.on_packet_received(101));
        // 102 and 103 dropped
        assert!(detector.on_packet_received(104));
        assert_eq!(detector.missing_count(), 2);

        let nacks = detector.pending_nacks();
        let lost: Vec<u16> = nacks
            .iter()
            .flat_map(|e| e.lost_sequence_numbers())
            .collect();
        assert_eq!(lost, vec![102, 103]);

        // RTX repairs 102
        assert!(detector.on_rtx_repaired(102));
        assert!(!detector.on_rtx_repaired(102)); // duplicate RTX returns false
        assert_eq!(detector.missing_count(), 1);
        let nacks = detector.pending_nacks();
        let lost: Vec<u16> = nacks
            .iter()
            .flat_map(|e| e.lost_sequence_numbers())
            .collect();
        assert_eq!(lost, vec![103]);
    }

    #[test]
    fn test_loss_detector_sequence_wraparound() {
        let mut detector = LossDetector::new(128);
        detector.on_packet_received(65534);
        // 65535 and 0 dropped
        detector.on_packet_received(1);
        let lost: Vec<u16> = detector
            .pending_nacks()
            .iter()
            .flat_map(|e| e.lost_sequence_numbers())
            .collect();
        assert_eq!(lost, vec![65535, 0]);
    }

    #[test]
    fn test_poll_nacks_abandonment_drives_trivial_sequencer_skip() {
        let t0 = Instant::now();
        let cooldown = Duration::from_millis(50);
        let mut detector = LossDetector::new(128).with_max_age(Duration::from_millis(120));
        let mut sequencer = RtpTrivialSequencer::new_realtime(64);

        detector.on_packet_received(10);
        sequencer.enqueue(pkt(10)).unwrap();
        assert_eq!(sequencer.try_dump().len(), 1);

        // 11 dropped, 12 arrives
        detector.on_packet_received(12);
        sequencer.enqueue(pkt(12)).unwrap();
        assert!(sequencer.try_dump().is_empty());

        // Immediate first NACK at t0
        let poll0 = detector.poll_nacks_with_abandoned(t0, cooldown);
        assert_eq!(poll0.nacks.len(), 1);
        assert!(poll0.abandoned.is_empty());

        // Suppressed within cooldown window
        assert!(
            detector
                .poll_nacks_with_abandoned(t0 + Duration::from_millis(20), cooldown)
                .nacks
                .is_empty()
        );

        // Re-emitted after cooldown
        assert_eq!(
            detector
                .poll_nacks_with_abandoned(t0 + Duration::from_millis(55), cooldown)
                .nacks
                .len(),
            1
        );

        // Past max_age (120ms): 11 is abandoned by LossDetector and unblocks 12 in RtpTrivialSequencer
        let poll_expired =
            detector.poll_nacks_with_abandoned(t0 + Duration::from_millis(130), cooldown);
        assert!(poll_expired.nacks.is_empty());
        assert_eq!(poll_expired.abandoned, vec![11]);
        let released = sequencer.mark_abandoned(&poll_expired.abandoned);
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].header.sequence_number, 12);
    }

    #[test]
    fn test_sequencer_gap_watchdog_fallback() {
        let t0 = Instant::now();
        let mut sequencer = RtpTrivialSequencer::new_realtime(64);
        let mut watchdog = SequencerGapWatchdog::new(Duration::from_millis(150));

        sequencer.enqueue(pkt(20)).unwrap();
        assert_eq!(sequencer.try_dump().len(), 1);
        assert!(watchdog.observe_and_poll(t0, &mut sequencer).is_empty());

        sequencer.enqueue(pkt(22)).unwrap();
        assert!(sequencer.try_dump().is_empty());
        assert!(
            watchdog
                .observe_and_poll(t0 + Duration::from_millis(10), &mut sequencer)
                .is_empty()
        );
        assert!(
            watchdog
                .observe_and_poll(t0 + Duration::from_millis(100), &mut sequencer)
                .is_empty()
        );

        let flushed = watchdog.observe_and_poll(t0 + Duration::from_millis(165), &mut sequencer);
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].header.sequence_number, 22);
    }
}
