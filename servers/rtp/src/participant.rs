use std::time::Instant;

use rtp_formats::{
    rtcp::{
        RtcpPacket, compound_packet::RtcpCompoundPacket, report_block::ReportBlock,
        simple_ntp::SimpleNtp,
    },
    sequence_number::SequenceNumber,
};

use crate::{rtcp_observer::RtcpObserver, rtp_observer::RtpObserver};

#[derive(Debug, Clone)]
pub struct RtpParticipant {
    ssrc: u32,
    cname: Option<String>,
    joined_at: Instant,
    rtp_clockrate: u64,

    max_rtp_sequence_number: SequenceNumber,
    rtp_first_sequence_number: SequenceNumber,
    rtp_bad_sequence_number: u64,
    rtp_packets_sent: u64,
    rtp_bytes_sent: u64,
    rtp_packets_probation: u16,
    rtp_packets_sent_prior: u64,
    rtp_packets_expected_prior: u64,
    last_reported_fraction_lost: f64,

    last_sr_timestamp_ntp: Option<SimpleNtp>,
    last_sr_at: Option<Instant>,

    first_rtp_sent_at: Option<Instant>,
    first_rtp_sent_timestamp_rtp: Option<u32>,
    last_rtp_sent_at: Option<Instant>,
    last_rtp_sent_timestamp_rtp: Option<u32>,
    last_rtp_interarrival_jitter: u64,
    last_rtp_sent_rtcp_report_round: u64,
    last_rtcp_sent_at: Option<Instant>,
    rtcp_report_round: u64,

    is_sender: bool,
    bye_sent_at: Option<Instant>,
}

const MAX_DROPOUT: u16 = 3000;
const MAX_MISORDER: u16 = 100;
const MIN_SEQUENTIAL: u16 = 2;

impl RtcpObserver for RtpParticipant {
    fn on_rtcp_compound_packet_sent(&mut self, packet: &RtcpCompoundPacket, now: Instant) {
        self.last_rtcp_sent_at = Some(now);
        self.rtcp_report_round = self.rtcp_report_round.saturating_add(1);
        if self
            .rtcp_report_round
            .saturating_sub(self.last_rtp_sent_rtcp_report_round)
            > 1
        {
            self.is_sender = false;
        }

        for item in packet.packets() {
            match item {
                RtcpPacket::SenderReport(sender_report) => {
                    self.last_sr_timestamp_ntp = Some(sender_report.sender_info.ntp_timestamp);
                    self.last_sr_at = Some(now);
                    self.is_sender = true;
                }
                RtcpPacket::Bye(_) => {
                    self.bye_sent_at = Some(now);
                }
                RtcpPacket::SourceDescription(sdes) => {
                    if let Some(cname) = sdes.get_cname_of(self.ssrc) {
                        self.cname = Some(cname);
                    }
                }
                _ => {}
            }
        }
    }

    fn on_rtcp_compound_packet_received(&mut self, _packet: &RtcpCompoundPacket, _now: Instant) {
        let expected_rtp_packets = self.max_rtp_sequence_number - self.rtp_first_sequence_number;
        self.rtp_packets_expected_prior = expected_rtp_packets.value();
        self.rtp_packets_sent_prior = self.rtp_packets_sent;
    }
}

impl RtpObserver for RtpParticipant {
    fn on_rtp_packet_received(
        &mut self,
        _packet: &rtp_formats::packet::RtpTrivialPacket,
        _now: Instant,
    ) {
    }

    fn on_rtp_packet_sent(&mut self, packet: &rtp_formats::packet::RtpTrivialPacket, now: Instant) {
        self.is_sender = true;
        self.last_rtp_sent_rtcp_report_round = self.rtcp_report_round;

        self.update_sequence_number(packet.header.sequence_number);
        if self.rtp_packets_probation == 0 {
            self.rtp_bytes_sent = self
                .rtp_bytes_sent
                .saturating_add(packet.encoded_len() as u64);

            // RFC 3550 Appendix A.8 interarrival jitter in RTP clockrate units using monotonic `Instant`.
            if let (Some(prev_at), Some(prev_rtp_ts)) =
                (self.last_rtp_sent_at, self.last_rtp_sent_timestamp_rtp)
            {
                let arrival_delta_ns = if now >= prev_at {
                    (now - prev_at).as_nanos() as i128
                } else {
                    -((prev_at - now).as_nanos() as i128)
                };
                let arrival_delta_ticks =
                    (arrival_delta_ns * i128::from(self.rtp_clockrate)) / 1_000_000_000;
                let rtp_delta_ticks =
                    i128::from(packet.header.timestamp.wrapping_sub(prev_rtp_ts) as i32);
                let transit_diff = (arrival_delta_ticks - rtp_delta_ticks).unsigned_abs() as u64;

                let jitter_i128 = i128::from(self.last_rtp_interarrival_jitter);
                let delta_j = (i128::from(transit_diff) - jitter_i128) / 16;
                self.last_rtp_interarrival_jitter =
                    (jitter_i128 + delta_j).clamp(0, i128::from(u32::MAX)) as u64;
            }
        }
        self.last_rtp_sent_timestamp_rtp = Some(packet.header.timestamp);
        self.last_rtp_sent_at = Some(now);
        if self.first_rtp_sent_at.is_none() {
            self.first_rtp_sent_at = Some(now);
        }
        if self.first_rtp_sent_timestamp_rtp.is_none() {
            self.first_rtp_sent_timestamp_rtp = Some(packet.header.timestamp);
        }
    }
}

impl RtpParticipant {
    /// Local packets have already been accepted by the transport. Receiver
    /// sequence probation must never discard the first successful send.
    pub(crate) fn commit_local_send(
        &mut self,
        packet: &rtp_formats::packet::RtpTrivialPacket,
        now: Instant,
    ) {
        self.is_sender = true;
        self.last_rtp_sent_rtcp_report_round = self.rtcp_report_round;
        self.rtp_packets_sent = self.rtp_packets_sent.saturating_add(1);
        self.rtp_bytes_sent = self
            .rtp_bytes_sent
            .saturating_add(packet.payload.len() as u64);
        self.first_rtp_sent_at.get_or_insert(now);
        self.first_rtp_sent_timestamp_rtp
            .get_or_insert(packet.header.timestamp);
        self.last_rtp_sent_at = Some(now);
        self.last_rtp_sent_timestamp_rtp = Some(packet.header.timestamp);
    }

    pub fn new_at(ssrc: u32, cname: Option<String>, rtp_clockrate: u64, now: Instant) -> Self {
        Self {
            ssrc,
            cname,
            joined_at: now,
            rtp_clockrate,
            is_sender: false,
            max_rtp_sequence_number: Default::default(),
            rtp_first_sequence_number: Default::default(),
            rtp_bad_sequence_number: u16::MAX as u64 + 2,
            rtp_packets_sent: 0,
            rtp_packets_expected_prior: 0,
            rtp_packets_sent_prior: 0,
            last_reported_fraction_lost: 0.0,
            rtp_bytes_sent: 0,
            rtp_packets_probation: MIN_SEQUENTIAL,

            last_sr_timestamp_ntp: None,
            last_sr_at: None,

            first_rtp_sent_at: None,
            first_rtp_sent_timestamp_rtp: None,
            last_rtp_sent_at: None,
            last_rtp_sent_timestamp_rtp: None,
            last_rtp_interarrival_jitter: 0,
            last_rtp_sent_rtcp_report_round: 0,
            last_rtcp_sent_at: None,
            rtcp_report_round: 0,
            bye_sent_at: None,
        }
    }

    pub fn generate_report_block(&self, now: Instant) -> ReportBlock {
        let cumulative_lost = self
            .rtp_cumulative_packets_lost_report()
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let jitter = self.last_rtp_interarrival_jitter.min(u64::from(u32::MAX)) as u32;
        let dlsr = self
            .last_sr_at
            .map(|sr_at| {
                let elapsed_ns = now.saturating_duration_since(sr_at).as_nanos();
                ((elapsed_ns * 65_536) / 1_000_000_000).min(u128::from(u32::MAX)) as u32
            })
            .unwrap_or(0);

        ReportBlock::builder()
            .ssrc(self.ssrc)
            .fraction_lost(self.rtp_fraction_lost_report())
            .cumulative_packet_lost(cumulative_lost)
            .highest_sequence_number_received(self.max_rtp_sequence_number.number())
            .highest_sequence_number_cycles(self.max_rtp_sequence_number.round())
            .interarrival_jitter(jitter)
            .last_sr(self.last_sr_timestamp_ntp.unwrap_or_default())
            .delay_since_last_sr(dlsr)
            .build()
    }

    pub fn reset_sequence_number(&mut self, sequence_number: u16) {
        self.rtp_first_sequence_number = sequence_number.into();
        self.max_rtp_sequence_number = self.rtp_first_sequence_number;
        self.rtp_packets_sent = 0;
        self.rtp_bad_sequence_number = u16::MAX as u64 + 2;
    }

    pub fn reset(&mut self, ssrc: u32, cname: Option<String>, rtp_clockrate: u64, now: Instant) {
        *self = Self::new_at(ssrc, cname, rtp_clockrate, now);
    }

    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    pub fn cname(&self) -> Option<&String> {
        self.cname.as_ref()
    }

    pub fn is_sender(&self) -> bool {
        self.is_sender
    }

    pub fn bye_sent(&self) -> bool {
        self.bye_sent_at.is_some()
    }

    fn update_sequence_number(&mut self, sequence_number: u16) -> bool {
        let delta = sequence_number.wrapping_sub(self.max_rtp_sequence_number.number());
        if self.rtp_packets_probation > 0 {
            if sequence_number == self.max_rtp_sequence_number.next() {
                self.rtp_packets_probation -= 1;
                self.max_rtp_sequence_number.add_number(1);
                if self.rtp_packets_probation == 0 {
                    self.reset_sequence_number(sequence_number);
                    self.rtp_packets_sent = self.rtp_packets_sent.saturating_add(1);
                    return true;
                }
            } else {
                self.rtp_packets_probation = MIN_SEQUENTIAL - 1;
                self.max_rtp_sequence_number.set_number(sequence_number);
            }
            return false;
        } else if delta < MAX_DROPOUT {
            if sequence_number < self.max_rtp_sequence_number.number() {
                self.max_rtp_sequence_number.add_round(1);
            }
            self.max_rtp_sequence_number.set_number(sequence_number);
        } else if delta <= u16::MAX - MAX_MISORDER + 1 {
            if u64::from(sequence_number) == self.rtp_bad_sequence_number {
                self.reset_sequence_number(sequence_number);
            } else {
                self.rtp_bad_sequence_number =
                    (u64::from(sequence_number) + 1) & u64::from(u16::MAX);
                return false;
            }
        }
        self.rtp_packets_sent = self.rtp_packets_sent.saturating_add(1);
        true
    }

    fn expected_packets(&self) -> u64 {
        if self.rtp_packets_sent == 0 {
            return 0;
        }
        (self.max_rtp_sequence_number - self.rtp_first_sequence_number)
            .value()
            .saturating_add(1)
    }

    /// Snapshot current expected/received counters at the end of an RTCP RR interval (RFC 3550 Appendix A.3).
    pub(crate) fn report_interval(&self) -> ReportInterval {
        ReportInterval {
            lost: self.rtp_fraction_lost_report(),
            expected: self.expected_packets(),
            received: self.rtp_packets_sent,
        }
    }
    pub(crate) fn commit_interval(&mut self, interval: ReportInterval) {
        self.last_reported_fraction_lost = interval.lost;
        self.rtp_packets_expected_prior = interval.expected;
        self.rtp_packets_sent_prior = interval.received;
    }
    pub fn commit_report_interval(&mut self) {
        self.commit_interval(self.report_interval());
    }

    pub fn observable_fraction_lost(&self) -> f64 {
        let expected = self.expected_packets();
        if expected.saturating_sub(self.rtp_packets_expected_prior) == 0 {
            self.last_reported_fraction_lost
        } else {
            self.rtp_fraction_lost_report()
        }
    }

    pub fn extended_max_seq(&self) -> u64 {
        self.max_rtp_sequence_number.value()
    }

    pub fn interarrival_jitter_ms(&self) -> f64 {
        (self.last_rtp_interarrival_jitter as f64) * 1000.0 / (self.rtp_clockrate.max(1) as f64)
    }

    pub fn rtp_clockrate(&self) -> u64 {
        self.rtp_clockrate
    }

    /// RFC 3550 Appendix A.3 interval packet loss fraction in `0.0..=1.0`.
    pub fn rtp_fraction_lost_report(&self) -> f64 {
        let expected = self.expected_packets();
        let expected_interval = expected.saturating_sub(self.rtp_packets_expected_prior);
        let received_interval = self
            .rtp_packets_sent
            .saturating_sub(self.rtp_packets_sent_prior);
        let lost_interval = expected_interval as i64 - received_interval as i64;
        if expected_interval == 0 || lost_interval <= 0 {
            0.0
        } else {
            (lost_interval as f64 / expected_interval as f64).clamp(0.0, 1.0)
        }
    }

    /// RFC 3550 §6.4.1 cumulative packets lost (24-bit signed clamped).
    pub fn rtp_cumulative_packets_lost_report(&self) -> i64 {
        let expected = self.expected_packets();
        (expected as i64 - self.rtp_packets_sent as i64).clamp(-(1 << 23), (1 << 23) - 1)
    }

    pub fn latest_activity_at(&self) -> Instant {
        match (self.last_rtp_sent_at, self.last_rtcp_sent_at) {
            (Some(a), Some(b)) => a.max(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => self.joined_at,
        }
    }

    pub fn joined_at(&self) -> Instant {
        self.joined_at
    }

    pub fn first_rtp_sent_at(&self) -> Option<Instant> {
        self.first_rtp_sent_at
    }

    pub fn first_rtp_sent_timestamp_rtp(&self) -> Option<u32> {
        self.first_rtp_sent_timestamp_rtp
    }

    pub fn rtp_packets_sent(&self) -> u64 {
        self.rtp_packets_sent
    }

    pub fn rtp_bytes_sent(&self) -> u64 {
        self.rtp_bytes_sent
    }
}

#[derive(Debug)]
pub(crate) struct ReportInterval {
    lost: f64,
    expected: u64,
    received: u64,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};
    use tokio_util::bytes::Bytes;

    use super::*;

    #[test]
    fn test_participant_packet_and_byte_counters() {
        let t0 = Instant::now();
        let mut p = RtpParticipant::new_at(0x1122_3344, Some("test".into()), 90_000, t0);
        for seq in 1..=5u16 {
            let hdr = RtpHeaderBuilder::new(96u8.try_into().unwrap())
                .sequence_number(seq)
                .timestamp(u32::from(seq) * 3000)
                .ssrc(0x1122_3344)
                .build();
            let pkt = RtpTrivialPacket::new(hdr, Bytes::from_static(&[1, 2, 3, 4]));
            p.on_rtp_packet_sent(&pkt, t0 + Duration::from_millis(u64::from(seq) * 33));
        }
        assert!(p.rtp_packets_sent() > 0);
        assert!(p.rtp_bytes_sent() > 0);
        assert_eq!(p.rtp_fraction_lost_report(), 0.0);
        assert_eq!(p.rtp_cumulative_packets_lost_report(), 0);

        p.commit_report_interval();
        for seq in [6u16, 7, 8, 9, 12, 13, 14, 15] {
            let hdr = RtpHeaderBuilder::new(96u8.try_into().unwrap())
                .sequence_number(seq)
                .timestamp(u32::from(seq) * 3000)
                .ssrc(0x1122_3344)
                .build();
            let pkt = RtpTrivialPacket::new(hdr, Bytes::from_static(&[1, 2, 3, 4]));
            p.on_rtp_packet_sent(&pkt, t0 + Duration::from_millis(u64::from(seq) * 33));
        }
        assert!((p.rtp_fraction_lost_report() - 0.2).abs() < 1e-6);
        assert_eq!(p.rtp_cumulative_packets_lost_report(), 2);

        p.commit_report_interval();
        for seq in 16..=20u16 {
            let hdr = RtpHeaderBuilder::new(96u8.try_into().unwrap())
                .sequence_number(seq)
                .timestamp(u32::from(seq) * 3000)
                .ssrc(0x1122_3344)
                .build();
            let pkt = RtpTrivialPacket::new(hdr, Bytes::from_static(&[1, 2, 3, 4]));
            p.on_rtp_packet_sent(&pkt, t0 + Duration::from_millis(u64::from(seq) * 33));
        }
        assert_eq!(p.rtp_fraction_lost_report(), 0.0);
        assert_eq!(p.rtp_cumulative_packets_lost_report(), 2);
    }
}
