//! Transport-Wide Congestion Control (TWCC) receiver tracker
//! (`draft-holmer-rmcat-transport-wide-cc-extensions-01`).

use std::{collections::BTreeMap, time::Instant};

use rtp_formats::rtcp::feedback::{RtcpTwccPacket, TwccPacketStatus};

const MAX_TWCC_STATUSES: usize = 512;
const MAX_BUFFERED_ARRIVALS: usize = 2048;

/// Tracks incoming transport-wide sequence numbers and arrival timestamps
/// to generate periodic RTCP Transport-Wide Congestion Control feedback packets.
#[derive(Debug)]
pub struct TwccReceiver {
    epoch: Instant,
    feedback_packet_count: u8,
    highest_seq: Option<i64>,
    next_base_seq: Option<i64>,
    arrivals: BTreeMap<i64, Instant>,
}

impl Default for TwccReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl TwccReceiver {
    pub fn new() -> Self {
        Self::with_epoch(Instant::now())
    }

    pub fn with_epoch(epoch: Instant) -> Self {
        Self {
            epoch,
            feedback_packet_count: 0,
            highest_seq: None,
            next_base_seq: None,
            arrivals: BTreeMap::new(),
        }
    }

    /// Record arrival of an RTP packet carrying transport-wide sequence number `seq`.
    pub fn on_packet(&mut self, seq: u16, arrival: Instant) {
        let unwrapped = match self.highest_seq {
            None => seq as i64,
            Some(highest) => {
                let highest_u16 = (highest & 0xFFFF) as u16;
                let diff = seq.wrapping_sub(highest_u16) as i16 as i64;
                highest + diff
            }
        };

        // Ignore packets already reported in a previous feedback batch.
        if let Some(next_base) = self.next_base_seq
            && unwrapped < next_base
        {
            return;
        }

        self.arrivals.entry(unwrapped).or_insert(arrival);
        if self.highest_seq.is_none_or(|h| unwrapped > h) {
            self.highest_seq = Some(unwrapped);
        }

        // Prevent unbounded growth if feedback isn't drained.
        while self.arrivals.len() > MAX_BUFFERED_ARRIVALS {
            self.arrivals.pop_first();
        }
    }

    /// Build the next RTCP TWCC feedback packet covering all newly received packets since
    /// the last report, returning `None` if no new packets have arrived.
    pub fn build_feedback(&mut self, sender_ssrc: u32, media_ssrc: u32) -> Option<RtcpTwccPacket> {
        let (&first_unreported, &first_arrival) = self.arrivals.iter().next()?;
        let (&last_unreported, _) = self.arrivals.iter().next_back()?;

        let start_seq = self
            .next_base_seq
            .map_or(first_unreported, |next| next.min(first_unreported));
        if last_unreported < start_seq {
            self.arrivals.clear();
            return None;
        }

        let max_end = start_seq + (MAX_TWCC_STATUSES as i64) - 1;
        let batch_end = last_unreported.min(max_end);

        // Reference time is the floor of the first received packet's timestamp in 64ms units.
        let first_us = first_arrival
            .saturating_duration_since(self.epoch)
            .as_micros() as i64;
        let ref_time_units = (first_us / 64_000) & 0x00FF_FFFF;
        let mut last_time_us = (first_us / 64_000) * 64_000;

        let count = (batch_end - start_seq + 1) as usize;
        let mut statuses = Vec::with_capacity(count);

        for seq in start_seq..=batch_end {
            if let Some(&arrival) = self.arrivals.get(&seq) {
                let arrival_us = arrival.saturating_duration_since(self.epoch).as_micros() as i64;
                let delta_ticks = (arrival_us - last_time_us) / 250;
                if (0..=255).contains(&delta_ticks) {
                    statuses.push(TwccPacketStatus::ReceivedSmallDelta(delta_ticks as u8));
                    last_time_us += delta_ticks * 250;
                } else {
                    let clamped = delta_ticks.clamp(i16::MIN as i64, i16::MAX as i64) as i16;
                    statuses.push(TwccPacketStatus::ReceivedLargeOrNegativeDelta(clamped));
                    last_time_us += (clamped as i64) * 250;
                }
            } else {
                statuses.push(TwccPacketStatus::NotReceived);
            }
        }

        // Advance cursor and drop reported arrivals.
        self.next_base_seq = Some(batch_end + 1);
        self.arrivals.retain(|&seq, _| seq > batch_end);

        let fb_count = self.feedback_packet_count;
        self.feedback_packet_count = self.feedback_packet_count.wrapping_add(1);

        Some(RtcpTwccPacket::new(
            sender_ssrc,
            media_ssrc,
            (start_seq & 0xFFFF) as u16,
            ref_time_units as i32,
            fb_count,
            statuses,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_twcc_receiver_loss_out_of_order_and_wrap() {
        let epoch = Instant::now();
        let mut rx = TwccReceiver::with_epoch(epoch);

        // Packets 65534, 65535 (lost), 0 (arrives after 1 -> negative delta), 1
        rx.on_packet(65534, epoch + Duration::from_millis(100));
        rx.on_packet(1, epoch + Duration::from_millis(120));
        rx.on_packet(0, epoch + Duration::from_millis(115)); // arrived 5ms before pkt 1

        let fb = rx
            .build_feedback(0x1111_2222, 0x3333_4444)
            .expect("twcc feedback generated");
        assert_eq!(fb.base_sequence_number, 65534);
        assert_eq!(fb.feedback_packet_count, 0);
        assert_eq!(fb.statuses.len(), 4);
        assert!(matches!(
            fb.statuses[0],
            TwccPacketStatus::ReceivedSmallDelta(_)
        ));
        assert_eq!(fb.statuses[1], TwccPacketStatus::NotReceived);
        assert!(matches!(
            fb.statuses[2],
            TwccPacketStatus::ReceivedSmallDelta(60)
        )); // +15ms = 60 * 250us
        assert!(matches!(
            fb.statuses[3],
            TwccPacketStatus::ReceivedSmallDelta(20)
        )); // +5ms = 20 * 250us

        // Second call with no new packets returns None
        assert!(rx.build_feedback(0x1111_2222, 0x3333_4444).is_none());

        // Next batch starts at seq 2 with feedback_packet_count == 1
        rx.on_packet(3, epoch + Duration::from_millis(150));
        rx.on_packet(2, epoch + Duration::from_millis(160)); // negative delta relative to 3? No, seq 2 is reported BEFORE seq 3 -> seq 3 has negative delta!
        let fb2 = rx
            .build_feedback(0x1111_2222, 0x3333_4444)
            .expect("second twcc feedback");
        assert_eq!(fb2.base_sequence_number, 2);
        assert_eq!(fb2.feedback_packet_count, 1);
        assert_eq!(fb2.statuses.len(), 2);
        assert!(matches!(
            fb2.statuses[1],
            TwccPacketStatus::ReceivedLargeOrNegativeDelta(-40) // -10ms = -40 * 250us
        ));
    }
}
