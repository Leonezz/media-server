use std::collections::BTreeSet;

use rtp_formats::rtcp::feedback::NackEntry;

/// Tracks missing RTP sequence numbers on a receive stream and builds RFC 4585 NACK entries.
#[derive(Debug)]
pub struct LossDetector {
    initialized: bool,
    highest_seq: u16,
    max_window: u16,
    missing: BTreeSet<u16>,
}

impl LossDetector {
    pub fn new(max_window: u16) -> Self {
        Self {
            initialized: false,
            highest_seq: 0,
            max_window: max_window.max(16),
            missing: BTreeSet::new(),
        }
    }

    /// Record an incoming RTP sequence number and update the missing set.
    pub fn on_packet_received(&mut self, seq: u16) {
        if !self.initialized {
            self.initialized = true;
            self.highest_seq = seq;
            return;
        }

        let diff = seq.wrapping_sub(self.highest_seq) as i16;
        if diff == 0 {
            return;
        }

        if diff > 0 {
            // Packet is newer than highest_seq.
            let gap = diff as u16;
            if gap > self.max_window {
                // Large jump (e.g. stream reset); reset window cleanly.
                self.missing.clear();
            } else {
                for offset in 1..gap {
                    self.missing.insert(self.highest_seq.wrapping_add(offset));
                }
            }
            self.highest_seq = seq;
            self.prune_old();
        } else {
            // Out-of-order / retransmitted packet arrived.
            self.missing.remove(&seq);
        }
    }

    fn prune_old(&mut self) {
        let highest = self.highest_seq;
        let max_window = self.max_window;
        self.missing
            .retain(|&s| highest.wrapping_sub(s) <= max_window);
    }

    pub fn missing_count(&self) -> usize {
        self.missing.len()
    }

    /// Build compact RFC 4585 NACK entries for all currently missing sequence numbers.
    pub fn pending_nacks(&self) -> Vec<NackEntry> {
        if self.missing.is_empty() {
            return Vec::new();
        }
        // Order missing sequence numbers chronologically relative to highest_seq
        let highest = self.highest_seq;
        let mut ordered: Vec<u16> = self.missing.iter().copied().collect();
        ordered.sort_by_key(|&s| std::cmp::Reverse(highest.wrapping_sub(s)));
        NackEntry::from_sequence_numbers(&ordered)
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
        detector.on_packet_received(100);
        detector.on_packet_received(101);
        // 102 and 103 dropped
        detector.on_packet_received(104);
        assert_eq!(detector.missing_count(), 2);

        let nacks = detector.pending_nacks();
        let lost: Vec<u16> = nacks
            .iter()
            .flat_map(|e| e.lost_sequence_numbers())
            .collect();
        assert_eq!(lost, vec![102, 103]);

        // Retransmission for 102 arrives
        detector.on_packet_received(102);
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
}
