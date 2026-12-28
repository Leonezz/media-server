use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use rtp_formats::rtcp::feedback::NackEntry;

const DEFAULT_MAX_NACK_RETRIES: u8 = 10;
const DEFAULT_MAX_NACK_AGE: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, Default)]
struct MissingSeqState {
    detected_at: Option<Instant>,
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
    nack_holdoff: Duration,
    nacks_suppressed: u64,
    missing: BTreeMap<u16, MissingSeqState>,
    // An RTX or FEC repair can beat the primary packet that reveals the gap.
    // Remember only the next window, without advancing the primary cursor.
    early_repairs: BTreeSet<u16>,
}

impl LossDetector {
    pub fn new(max_window: u16) -> Self {
        Self {
            initialized: false,
            highest_seq: 0,
            max_window: max_window.max(16),
            max_retries: DEFAULT_MAX_NACK_RETRIES,
            max_age: DEFAULT_MAX_NACK_AGE,
            nack_holdoff: Duration::ZERO,
            nacks_suppressed: 0,
            missing: BTreeMap::new(),
            early_repairs: BTreeSet::new(),
        }
    }

    pub fn with_max_age(mut self, max_age: Duration) -> Self {
        self.max_age = max_age;
        self
    }

    /// Delay the initial NACK for a freshly opened gap to give FEC a chance to recover it first.
    pub fn with_nack_holdoff(mut self, holdoff: Duration) -> Self {
        self.nack_holdoff = holdoff;
        self
    }

    #[inline]
    pub fn set_nack_holdoff(&mut self, holdoff: Duration) {
        self.nack_holdoff = holdoff;
    }

    #[inline]
    pub fn nacks_suppressed(&self) -> u64 {
        self.nacks_suppressed
    }

    /// Record an incoming primary RTP sequence number and return `true` if a new sequence gap opened.
    pub fn on_packet_received(&mut self, seq: u16) -> bool {
        self.on_packet_received_impl(seq, None)
    }

    /// Record an incoming primary RTP sequence number together with arrival time `now`.
    pub fn on_packet_received_at(&mut self, seq: u16, now: Instant) -> bool {
        self.on_packet_received_impl(seq, Some(now))
    }

    fn anchor_if_empty(&mut self, seq: u16) {
        if !self.initialized {
            self.initialized = true;
            self.highest_seq = seq;
        }
    }

    fn on_packet_received_impl(&mut self, seq: u16, now: Option<Instant>) -> bool {
        self.anchor_if_empty(seq);
        let diff = seq.wrapping_sub(self.highest_seq) as i16;
        if diff == 0 {
            return false;
        }

        if diff > 0 {
            let gap = diff as u16;
            let mut opened_gap = false;
            if gap > self.max_window {
                // Large jump (e.g. stream reset); reset window cleanly.
                self.clear();
            } else {
                self.early_repairs.remove(&seq);
                for offset in 1..gap {
                    let missing = self.highest_seq.wrapping_add(offset);
                    if self.early_repairs.remove(&missing) {
                        continue;
                    }
                    self.missing.entry(missing).or_insert(MissingSeqState {
                        detected_at: now,
                        ..Default::default()
                    });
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

    fn record_repair(&mut self, seq: u16) -> Option<MissingSeqState> {
        // The reorder window can start with a repair on a known source.
        // Align feedback with its first media sequence, without inventing
        // a wire receipt, a loss or a successful NACK. Subsequent early
        // repairs must not advance the primary cursor.
        self.anchor_if_empty(seq);
        let missing = self.missing.remove(&seq);
        let ahead = seq.wrapping_sub(self.highest_seq);
        if missing.is_none() && (ahead as i16) > 0 && ahead <= self.max_window {
            self.early_repairs.insert(seq);
        }
        missing
    }

    /// Mark `original_seq` as recovered by an RFC 4588 RTX packet.
    /// Returns `true` if `original_seq` was actively missing in the loss window.
    pub fn on_rtx_repaired(&mut self, original_seq: u16) -> bool {
        self.record_repair(original_seq).is_some()
    }

    /// The reorder window already advanced past this packet. Stop requesting
    /// it without adding a repair to the next primary sequence interval.
    pub(crate) fn expire_missing(&mut self, sequence: u16) {
        self.missing.remove(&sequence);
    }

    /// Mark `seq` as recovered by FEC (RED / ULPFEC / FlexFEC).
    /// Increments `nacks_suppressed` if recovery arrived before any NACK was emitted.
    pub fn on_fec_repaired(&mut self, seq: u16) -> bool {
        if let Some(state) = self.record_repair(seq) {
            if state.first_nack_at.is_none() {
                self.nacks_suppressed = self.nacks_suppressed.saturating_add(1);
            }
            true
        } else {
            false
        }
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
    /// on this poll so an upstream `RtpTrivialSequencer` can advance past unrecoverable gaps.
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
                None => {
                    if self.nack_holdoff.is_zero() {
                        true
                    } else {
                        let detected = *state.detected_at.get_or_insert(now);
                        now.saturating_duration_since(detected) >= self.nack_holdoff
                    }
                }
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
        self.early_repairs.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use rtp_formats::{
        header::RtpHeaderBuilder,
        packet::{
            RtpTrivialPacket,
            sequencer::{RtpTrivialSequencer, SequencerGapWatchdog},
        },
    };

    fn pkt(seq: u16) -> RtpTrivialPacket {
        let hdr = RtpHeaderBuilder::new(Default::default())
            .sequence_number(seq)
            .build();
        RtpTrivialPacket::new(hdr, Bytes::from_static(&[0xAA]))
    }

    #[test]
    fn repair_startup_anchors_once_and_only_nacks_real_holes_across_wrap() {
        for first_rtx in [false, true] {
            let mut detector = LossDetector::new(16);
            if first_rtx {
                assert!(!detector.on_rtx_repaired(u16::MAX - 1));
                assert!(!detector.on_fec_repaired(0));
            } else {
                assert!(!detector.on_fec_repaired(u16::MAX - 1));
                assert!(!detector.on_rtx_repaired(0));
            }
            assert!(detector.pending_nacks().is_empty());
            assert_eq!(detector.nacks_suppressed(), 0);
            assert!(detector.on_packet_received(1));
            let nacks = detector.pending_nacks();
            assert_eq!(nacks.len(), 1);
            assert_eq!(nacks[0].lost_sequence_numbers(), [u16::MAX]);
            assert!(detector.on_rtx_repaired(u16::MAX));
            assert!(detector.pending_nacks().is_empty());
        }
    }

    #[test]
    fn early_repair_prevents_only_the_corresponding_hole_across_wrap() {
        let mut detector = LossDetector::new(16);
        assert!(!detector.on_packet_received(65533));
        assert!(!detector.on_rtx_repaired(65535));
        assert!(!detector.on_rtx_repaired(65535));
        assert!(!detector.on_fec_repaired(1));
        assert!(!detector.on_fec_repaired(1));
        assert_eq!(detector.nacks_suppressed(), 0);
        assert!(detector.on_packet_received(2));
        let missing: Vec<_> = detector
            .pending_nacks()
            .iter()
            .flat_map(|entry| entry.lost_sequence_numbers())
            .collect();
        assert_eq!(missing, [65534, 0]);
        assert!(detector.on_rtx_repaired(65534));
        assert!(detector.on_fec_repaired(0));
        assert_eq!(detector.nacks_suppressed(), 1);
        assert_eq!(detector.missing_count(), 0);
        assert!(!detector.on_rtx_repaired(3));
        assert!(!detector.on_packet_received(4));
        assert!(!detector.on_rtx_repaired(5));
        detector.clear();
        assert!(detector.on_packet_received(6));
        assert!(detector.on_rtx_repaired(5));
        assert!(!detector.on_rtx_repaired(30)); // outside the window
        assert!(!detector.on_packet_received(29)); // reset
        assert!(detector.on_packet_received(31));
        assert!(detector.on_rtx_repaired(30));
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

    #[test]
    fn test_nack_holdoff_suppresses_nack_when_fec_recovers_in_time() {
        let t0 = Instant::now();
        let holdoff = Duration::from_millis(20);
        let cooldown = Duration::from_millis(50);
        let mut detector = LossDetector::new(128).with_nack_holdoff(holdoff);

        detector.on_packet_received_at(10, t0);
        // 11 lost, 12 arrives at t0.
        assert!(detector.on_packet_received_at(12, t0));
        // Inside holdoff window: no NACK emitted yet.
        assert!(
            detector
                .poll_nacks_with_abandoned(t0 + Duration::from_millis(10), cooldown)
                .nacks
                .is_empty()
        );
        // FEC repairs 11 before holdoff expires -> NACK suppressed!
        assert!(detector.on_fec_repaired(11));
        assert_eq!(detector.nacks_suppressed(), 1);
        assert_eq!(detector.missing_count(), 0);

        // 13 lost, 14 arrives at t0 + 30ms; no FEC arrives -> NACK fires after holdoff.
        let t1 = t0 + Duration::from_millis(30);
        assert!(detector.on_packet_received_at(14, t1));
        assert!(
            detector
                .poll_nacks_with_abandoned(t1 + Duration::from_millis(10), cooldown)
                .nacks
                .is_empty()
        );
        let out = detector.poll_nacks_with_abandoned(t1 + holdoff, cooldown);
        assert_eq!(out.nacks.len(), 1);
        assert_eq!(detector.nacks_suppressed(), 1);
    }
}
