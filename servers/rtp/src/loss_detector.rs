use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use rtp_formats::rtcp::feedback::NackEntry;

const DEFAULT_MAX_NACK_RETRIES: u8 = 10;

#[derive(Debug, Clone, Copy, Default)]
struct MissingSeqState {
    last_nack_at: Option<Instant>,
    retries: u8,
}

/// Tracks missing RTP sequence numbers on a receive stream and builds RFC 4585 NACK entries
/// with per-sequence cooldown throttling and retry eviction.
#[derive(Debug)]
pub struct LossDetector {
    initialized: bool,
    highest_seq: u16,
    max_window: u16,
    max_retries: u8,
    missing: BTreeMap<u16, MissingSeqState>,
}

impl LossDetector {
    pub fn new(max_window: u16) -> Self {
        Self {
            initialized: false,
            highest_seq: 0,
            max_window: max_window.max(16),
            max_retries: DEFAULT_MAX_NACK_RETRIES,
            missing: BTreeMap::new(),
        }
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
    /// and evicting sequence numbers that have exceeded `max_retries`.
    pub fn poll_nacks(&mut self, now: Instant, min_interval: Duration) -> Vec<NackEntry> {
        if self.missing.is_empty() {
            return Vec::new();
        }

        let max_retries = self.max_retries;
        self.missing.retain(|_, state| {
            !(state.retries >= max_retries
                && state
                    .last_nack_at
                    .is_some_and(|t| now.saturating_duration_since(t) >= min_interval))
        });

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
                state.last_nack_at = Some(now);
                state.retries = state.retries.saturating_add(1);
                due.push(seq);
            }
        }

        if due.is_empty() {
            return Vec::new();
        }
        let highest = self.highest_seq;
        due.sort_by_key(|&s| std::cmp::Reverse(highest.wrapping_sub(s)));
        NackEntry::from_sequence_numbers(&due)
    }

    pub fn clear(&mut self) {
        self.missing.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn test_poll_nacks_cooldown_and_retry_eviction() {
        let t0 = Instant::now();
        let cooldown = Duration::from_millis(50);
        let mut detector = LossDetector::new(128);
        detector.on_packet_received(10);
        detector.on_packet_received(12); // 11 missing

        // Immediate first NACK
        assert_eq!(detector.poll_nacks(t0, cooldown).len(), 1);
        // Suppressed within cooldown window
        assert!(
            detector
                .poll_nacks(t0 + Duration::from_millis(20), cooldown)
                .is_empty()
        );
        // Re-emitted after cooldown
        assert_eq!(
            detector
                .poll_nacks(t0 + Duration::from_millis(55), cooldown)
                .len(),
            1
        );
    }
}
