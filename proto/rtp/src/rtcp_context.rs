use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use rtp_formats::rtcp::{
    RtcpPacket, RtcpPacketTrait, bye::RtcpByePacket, compound_packet::RtcpCompoundPacket,
    receiver_report::RtcpReceiverReport, report_block::ReportBlock,
    sdes::RtcpSourceDescriptionPacket, sender_report::RtcpSenderReport, simple_ntp::SimpleShortNtp,
};
use utils::random::{random_u32, uniform_random_f64};

use crate::{
    clock::{ClockAnchor, SenderClock},
    errors::{RtpSessionError, RtpSessionResult},
    participant::RtpParticipant,
    rtcp_observer::RtcpObserver,
    rtp_observer::RtpObserver,
};

/// Snapshot of the participants and sequence intervals actually represented in one report.
#[derive(Debug)]
pub struct PreparedReport {
    pub packet: RtcpCompoundPacket,
    intervals: Vec<(u32, crate::participant::ReportInterval)>,
    jitter: f64,
}

pub struct RtcpContext {
    ssrc: u32,
    anchor: ClockAnchor,
    pub(crate) sender_clock: Option<SenderClock>,
    tp: Instant,
    tn: Instant,
    pmembers: u64,
    participants: HashMap<u32, RtpParticipant>,
    rtcp_bw: u64,
    avg_rtcp_size: u64,
    initial: bool,
    rtp_clockrate: u64,
    pub(crate) sr_tx_count: u64,
    pub(crate) rr_tx_count: u64,
    pub(crate) sr_rx_count: u64,
    pub(crate) rr_rx_count: u64,
    pub(crate) peer_reported_fraction_lost: Option<f64>,
    pub(crate) peer_reported_cumulative_lost: Option<i32>,
    pub(crate) last_rtt_ms: Option<f64>,
}

impl RtcpObserver for RtcpContext {
    fn on_rtcp_compound_packet_received(
        &mut self,
        packet: &rtp_formats::rtcp::compound_packet::RtcpCompoundPacket,
        now: Instant,
    ) {
        for item in packet.packets() {
            if let Some(ssrc) = item.sender_ssrc() {
                self.add_participant(ssrc, None, now);
                self.participants
                    .entry(ssrc)
                    .and_modify(|p| p.on_rtcp_compound_packet_sent(packet, now));
            }

            for csrc in item.csrc_list() {
                self.add_participant(csrc, None, now);
                self.participants
                    .entry(csrc)
                    .and_modify(|p| p.on_rtcp_compound_packet_sent(packet, now));
            }

            if let RtcpPacket::Bye(bye) = item {
                for v in &bye.ssrc_list {
                    self.on_bye_packet_received(*v, bye.leave_reason.clone(), now);
                }
            }
            match item {
                RtcpPacket::SenderReport(sr) => {
                    self.sr_rx_count = self.sr_rx_count.saturating_add(1);
                    self.observe_incoming_report_blocks(sr.report_blocks(), now);
                }
                RtcpPacket::ReceiverReport(rr) => {
                    self.rr_rx_count = self.rr_rx_count.saturating_add(1);
                    self.observe_incoming_report_blocks(rr.report_blocks(), now);
                }
                _ => {}
            }
        }
        self.update_avg_rtcp_size(packet.encoded_len() as u64);
    }

    fn on_rtcp_compound_packet_sent(
        &mut self,
        packet: &rtp_formats::rtcp::compound_packet::RtcpCompoundPacket,
        now: Instant,
    ) {
        let jitter = uniform_random_f64(0.5, 1.5);
        self.on_rtcp_compound_packet_sent_with_jitter(packet, now, jitter);
    }
}

impl RtpObserver for RtcpContext {
    fn on_rtp_packet_received(
        &mut self,
        packet: &rtp_formats::packet::RtpTrivialPacket,
        now: Instant,
    ) {
        self.add_participant(packet.header.ssrc, None, now);
        for csrc in packet.header.csrcs() {
            self.add_participant(*csrc, None, now);
        }
        self.participants.entry(packet.header.ssrc).and_modify(|p| {
            p.on_rtp_packet_sent(packet, now);
        });
        for csrc in packet.header.csrcs() {
            self.participants
                .entry(*csrc)
                .and_modify(|p| p.on_rtp_packet_sent(packet, now));
        }
    }

    fn on_rtp_packet_sent(&mut self, packet: &rtp_formats::packet::RtpTrivialPacket, now: Instant) {
        self.participants
            .entry(self.ssrc)
            .and_modify(|p| p.commit_local_send(packet, now));
    }
}

impl RtcpContext {
    pub fn new(
        session_bandwidth: u64,
        rtp_clockrate: u64,
        cname: Option<String>,
        ssrc: u32,
    ) -> Self {
        Self::new_with_anchor(
            session_bandwidth,
            rtp_clockrate,
            cname,
            ssrc,
            ClockAnchor::now(),
            uniform_random_f64(0.5, 1.5),
        )
    }

    pub fn new_with_anchor(
        session_bandwidth: u64,
        rtp_clockrate: u64,
        cname: Option<String>,
        ssrc: u32,
        anchor: ClockAnchor,
        initial_jitter_factor: f64,
    ) -> Self {
        let mut ctx = RtcpContext {
            ssrc,
            anchor,
            sender_clock: None,
            tp: anchor.mono,
            tn: anchor.mono,
            pmembers: 0,
            participants: HashMap::new(),
            rtcp_bw: 1,
            avg_rtcp_size: 0,
            initial: true,
            rtp_clockrate: rtp_clockrate.max(1),
            sr_tx_count: 0,
            rr_tx_count: 0,
            sr_rx_count: 0,
            rr_rx_count: 0,
            peer_reported_fraction_lost: None,
            peer_reported_cumulative_lost: None,
            last_rtt_ms: None,
        };

        ctx.reset_at(
            Some(ssrc),
            cname,
            session_bandwidth,
            rtp_clockrate,
            anchor,
            initial_jitter_factor,
        );
        ctx
    }

    #[inline]
    pub fn clock_anchor(&self) -> ClockAnchor {
        self.anchor
    }

    pub fn reset_at(
        &mut self,
        ssrc: Option<u32>,
        cname: Option<String>,
        session_bandwidth: u64,
        rtp_clockrate: u64,
        anchor: ClockAnchor,
        jitter_factor: f64,
    ) {
        self.ssrc = ssrc.unwrap_or_else(random_u32);
        self.anchor = anchor;
        self.sender_clock = None;
        self.tp = anchor.mono;
        self.pmembers = 1;
        // Clamp `rtcp_bw >= 1` so low SDP `b=AS:` values never divide by zero.
        self.rtcp_bw = (session_bandwidth.saturating_mul(5) / 100).max(1);
        self.avg_rtcp_size = 0;
        self.initial = true;
        self.rtp_clockrate = rtp_clockrate.max(1);
        self.sr_tx_count = 0;
        self.rr_tx_count = 0;
        self.sr_rx_count = 0;
        self.rr_rx_count = 0;
        self.peer_reported_fraction_lost = None;
        self.peer_reported_cumulative_lost = None;
        self.last_rtt_ms = None;
        self.participants.clear();
        self.participants.insert(
            self.ssrc,
            RtpParticipant::new_at(self.ssrc, cname, self.rtp_clockrate, anchor.mono),
        );

        let t_d = self.compute_deterministic_interval_ms();
        let interval_ms = Self::apply_jitter_ms(t_d, jitter_factor);
        self.tn = anchor.mono + Duration::from_millis(interval_ms);
    }

    pub fn on_rtcp_compound_packet_sent_with_jitter(
        &mut self,
        packet: &RtcpCompoundPacket,
        now: Instant,
        jitter_factor: f64,
    ) {
        self.commit_sent(packet, now, jitter_factor);
        for (ssrc, p) in &mut self.participants {
            if *ssrc != self.ssrc {
                p.commit_report_interval();
            }
        }
    }

    pub(crate) fn prepare_report(
        &mut self,
        now: Instant,
        jitter: f64,
        extra: Vec<RtcpPacket>,
    ) -> RtpSessionResult<PreparedReport> {
        self.prune_timed_out_participants(now, jitter);
        let packet = self.generate_rtcp_compound_packet(now, false, None, extra)?;
        Ok(self.snapshot_report(packet, jitter))
    }

    pub(crate) fn prepare_bye(
        &self,
        now: Instant,
        reason: Option<String>,
    ) -> RtpSessionResult<PreparedReport> {
        let packet = self.generate_rtcp_compound_packet(now, true, reason, Vec::new())?;
        Ok(self.snapshot_report(packet, 1.0))
    }

    fn snapshot_report(&self, packet: RtcpCompoundPacket, jitter: f64) -> PreparedReport {
        let intervals = self
            .participants
            .iter()
            .filter(|(ssrc, _)| **ssrc != self.ssrc)
            .take(31)
            .map(|(&ssrc, p)| (ssrc, p.report_interval()))
            .collect();
        PreparedReport {
            packet,
            intervals,
            jitter,
        }
    }

    pub(crate) fn finish_report(&mut self, report: PreparedReport, now: Instant, sent: bool) {
        if !sent {
            self.tn = now + Duration::from_millis(100);
            return;
        }
        self.commit_sent(&report.packet, now, report.jitter);
        // A previously prepared RR can complete after the first RTP write.
        // It cannot satisfy a pending synchronization report.
        if self.sr_tx_count == 0
            && self.sender_clock.is_some()
            && self.self_participant().is_some_and(|p| p.is_sender())
        {
            self.request_initial_sr(now);
        }
        for (ssrc, interval) in report.intervals {
            if let Some(p) = self.participants.get_mut(&ssrc) {
                p.commit_interval(interval);
            }
        }
    }

    fn commit_sent(&mut self, packet: &RtcpCompoundPacket, now: Instant, jitter_factor: f64) {
        self.initial = false;
        let t_d = self.compute_deterministic_interval_ms();
        let t = Self::apply_jitter_ms(t_d, jitter_factor);
        if self.tn <= now {
            self.tp = now;
            self.tn = now + Duration::from_millis(t);
        } else {
            self.tn = self.tp + Duration::from_millis(t);
        }
        self.update_avg_rtcp_size(packet.encoded_len() as u64);
        for item in packet.packets() {
            match item {
                RtcpPacket::SenderReport(_) => {
                    self.sr_tx_count = self.sr_tx_count.saturating_add(1)
                }
                RtcpPacket::ReceiverReport(_) => {
                    self.rr_tx_count = self.rr_tx_count.saturating_add(1);
                }
                _ => {}
            }
        }
        self.participants
            .entry(self.ssrc)
            .and_modify(|p| p.on_rtcp_compound_packet_received(packet, now));
    }

    #[inline]
    pub fn poll_timeout(&self) -> Instant {
        self.tn
    }

    pub(crate) fn request_initial_sr(&mut self, now: Instant) {
        self.tn = self.tn.min(now);
    }

    #[inline]
    pub fn timed_out(&self, now: Instant) -> bool {
        now >= self.tn
    }

    /// Poll for a due periodic RTCP compound report (`SR` if local track has sent RTP, else `RR`) + `SDES`.
    pub fn poll_rtcp(
        &mut self,
        now: Instant,
        jitter_factor: f64,
        extra_packets: Vec<RtcpPacket>,
    ) -> RtpSessionResult<Option<RtcpCompoundPacket>> {
        if now < self.tn {
            return Ok(None);
        }
        self.prune_timed_out_participants(now, jitter_factor);
        let compound = self.generate_rtcp_compound_packet(now, false, None, extra_packets)?;
        self.on_rtcp_compound_packet_sent_with_jitter(&compound, now, jitter_factor);
        Ok(Some(compound))
    }

    pub fn prune_timed_out_participants(&mut self, now: Instant, jitter_factor: f64) {
        let t_d = self.compute_deterministic_interval_ms();
        let t_ms = Self::apply_jitter_ms(t_d, jitter_factor);
        let is_sender = self
            .participants
            .get(&self.ssrc)
            .is_some_and(RtpParticipant::is_sender);
        let self_ssrc = self.ssrc;

        self.participants.retain(|ssrc, p| {
            if *ssrc == self_ssrc {
                return true;
            }
            let inactive_ms = now
                .saturating_duration_since(p.latest_activity_at())
                .as_millis();
            if p.is_sender() && inactive_ms > u128::from(t_ms).saturating_mul(2) {
                return false;
            }
            const M: u128 = 5;
            !(is_sender && inactive_ms > u128::from(t_ms).saturating_mul(M))
        });
        self.pmembers = self.members_count();
    }

    fn senders_count(&self) -> u64 {
        self.participants
            .values()
            .filter(|p| p.is_sender() && !p.bye_sent())
            .count() as u64
    }

    fn members_count(&self) -> u64 {
        self.participants
            .values()
            .filter(|p| !p.bye_sent())
            .count()
            .max(1) as u64
    }

    fn add_participant(&mut self, ssrc: u32, cname: Option<String>, now: Instant) {
        let clockrate = self.rtp_clockrate;
        self.participants
            .entry(ssrc)
            .or_insert_with(|| RtpParticipant::new_at(ssrc, cname, clockrate, now));
        self.pmembers = self.members_count();
    }

    fn observe_incoming_report_blocks(&mut self, blocks: &[ReportBlock], now: Instant) {
        let wall_now = self.anchor.wall_at(now);
        for rb in blocks {
            if rb.ssrc == self.ssrc {
                self.peer_reported_fraction_lost = Some(rb.fraction_lost);
                self.peer_reported_cumulative_lost = Some(rb.cumulative_packet_lost);
                let lsr: u32 = rb.last_sender_report_timestamp.into();
                if lsr != 0 {
                    let now_compact: u32 = SimpleShortNtp::from(wall_now).into();
                    let rtt_compact = now_compact
                        .wrapping_sub(lsr)
                        .wrapping_sub(rb.delay_since_last_sender_report);
                    if rtt_compact < 0x8000_0000 {
                        self.last_rtt_ms = Some((rtt_compact as f64) * 1000.0 / 65_536.0);
                    }
                }
            }
        }
    }

    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    pub fn clockrate(&self) -> u64 {
        self.rtp_clockrate
    }

    pub(crate) fn self_participant(&self) -> Option<&RtpParticipant> {
        self.participants.get(&self.ssrc)
    }

    pub(crate) fn remote_participant(&self, remote_ssrc: Option<u32>) -> Option<&RtpParticipant> {
        if let Some(ssrc) = remote_ssrc {
            return self.participants.get(&ssrc);
        }
        self.participants
            .iter()
            .find(|(ssrc, _)| **ssrc != self.ssrc)
            .map(|(_, p)| p)
    }

    fn compute_deterministic_interval_ms(&self) -> f64 {
        let senders = self.senders_count() as f64;
        let members = self.members_count() as f64;
        let rtcp_bw = (self.rtcp_bw.max(1)) as f64;
        let avg_size = self.avg_rtcp_size as f64;
        let self_is_sender = self
            .participants
            .get(&self.ssrc)
            .is_some_and(RtpParticipant::is_sender);

        let (c, n) = if senders / members > 0.25 {
            if self_is_sender {
                (avg_size * 4.0 / rtcp_bw, senders)
            } else {
                (
                    avg_size * 4.0 / (rtcp_bw * 3.0),
                    (members - senders).max(1.0),
                )
            }
        } else {
            (avg_size / rtcp_bw, members)
        };

        let t_min: f64 = if self.initial { 2500.0 } else { 5000.0 };
        t_min.max(c * n)
    }

    #[inline]
    fn apply_jitter_ms(t_d: f64, jitter_factor: f64) -> u64 {
        let factor = jitter_factor.clamp(0.5, 1.5);
        (t_d * factor).max(1.0) as u64
    }

    fn update_avg_rtcp_size(&mut self, packet_size: u64) {
        self.avg_rtcp_size =
            ((packet_size as f64) / 16.0 + (15.0 * (self.avg_rtcp_size as f64)) / 16.0) as u64;
    }

    fn on_bye_packet_received(&mut self, _ssrc: u32, _reason: Option<String>, now: Instant) {
        let prev_pmembers = self.pmembers.max(1) as f64;
        let members_count = self.members_count();
        let ratio = (members_count as f64) / prev_pmembers;
        self.pmembers = members_count;

        // RFC 3550 §6.3.4 reverse reconsideration over monotonic `Instant`
        let remaining_ms = self.tn.saturating_duration_since(now).as_millis() as f64;
        let elapsed_ms = now.saturating_duration_since(self.tp).as_millis() as f64;
        self.tn = now + Duration::from_millis((remaining_ms * ratio) as u64);
        self.tp = now
            .checked_sub(Duration::from_millis((elapsed_ms * ratio) as u64))
            .unwrap_or(self.anchor.mono);
    }

    fn generate_report_blocks(&self, now: Instant) -> Vec<ReportBlock> {
        self.participants
            .iter()
            .filter(|(ssrc, _)| **ssrc != self.ssrc)
            .take(31)
            .map(|(_, v)| v.generate_report_block(now))
            .collect()
    }

    fn generate_sender_report(
        &self,
        rtp_timestamp: u32,
        now: Instant,
    ) -> RtpSessionResult<RtcpSenderReport> {
        let (pkt_count, byte_count) = self
            .participants
            .get(&self.ssrc)
            .map(|p| (p.rtp_packets_sent() as u32, p.rtp_bytes_sent() as u32))
            .unwrap_or((0, 0));
        let wall_now = self.anchor.wall_at(now);
        RtcpSenderReport::builder()
            .ssrc(self.ssrc)
            .ntp(wall_now.into())
            .rtp_timestamp(rtp_timestamp)
            .sender_packet_count(pkt_count)
            .sender_octet_count(byte_count)
            .report_blocks(self.generate_report_blocks(now))
            .map(|builder| builder.build())
            .map_err(RtpSessionError::RtpFormatError)
    }

    fn generate_receiver_report(&self, now: Instant) -> RtpSessionResult<RtcpReceiverReport> {
        RtcpReceiverReport::builder()
            .ssrc(self.ssrc)
            .report_blocks(self.generate_report_blocks(now))
            .map(|builder| builder.build())
            .map_err(RtpSessionError::RtpFormatError)
    }

    fn generate_sdes(&self) -> RtpSessionResult<RtcpSourceDescriptionPacket> {
        let cname = self
            .participants
            .get(&self.ssrc)
            .and_then(|p| p.cname())
            .filter(|name| !name.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("yams-{:08x}", self.ssrc));
        RtcpSourceDescriptionPacket::builder()
            .cname(self.ssrc, cname)
            .and_then(|builder| builder.build())
            .map_err(RtpSessionError::RtpFormatError)
    }

    pub fn generate_rtcp_compound_packet(
        &self,
        now: Instant,
        bye: bool,
        bye_reason: Option<String>,
        with_packets: Vec<RtcpPacket>,
    ) -> RtpSessionResult<RtcpCompoundPacket> {
        let mut builder = RtcpCompoundPacket::builder();
        let participant_self = self.participants.get(&self.ssrc);
        if let Some(p_self) = participant_self
            && p_self.is_sender()
            && let (Some(first_at), Some(first_rtp)) = (
                p_self.first_rtp_sent_at(),
                p_self.first_rtp_sent_timestamp_rtp(),
            )
        {
            let rtp_timestamp = match self.sender_clock {
                Some(clock) => clock.timestamp_at(now, self.rtp_clockrate),
                None => rtp_formats::packet::packetizer::rtp_timestamp_from_pts_ns(
                    now.saturating_duration_since(first_at).as_nanos() as u64,
                    0,
                    u64::from(first_rtp),
                    self.rtp_clockrate,
                ),
            };
            builder = builder.packet(RtcpPacket::SenderReport(
                self.generate_sender_report(rtp_timestamp, now)?,
            ));
        } else {
            builder = builder.packet(RtcpPacket::ReceiverReport(
                self.generate_receiver_report(now)?,
            ));
        }

        builder = builder.packet(RtcpPacket::SourceDescription(self.generate_sdes()?));
        builder = builder.packets(with_packets);
        if bye {
            let mut bye_packet_builder = RtcpByePacket::builder().ssrc(self.ssrc);
            if let Some(r) = bye_reason {
                bye_packet_builder = bye_packet_builder.reason(r);
            }
            builder = builder.packet(RtcpPacket::Bye(bye_packet_builder.build()?));
        }
        builder.build().map_err(RtpSessionError::RtpFormatError)
    }

    /// Build a minimal RFC 4585 §3.1 compound feedback packet (`RR(rc=0) + SDES(CNAME) + feedback`)
    /// without disturbing periodic report timers, counters, or remote loss intervals.
    pub fn generate_minimal_feedback_compound(
        &self,
        feedback: RtcpPacket,
    ) -> RtpSessionResult<RtcpCompoundPacket> {
        RtcpCompoundPacket::builder()
            .packet(RtcpPacket::ReceiverReport(
                RtcpReceiverReport::builder().ssrc(self.ssrc).build(),
            ))
            .packet(RtcpPacket::SourceDescription(self.generate_sdes()?))
            .packet(feedback)
            .build()
            .map_err(RtpSessionError::RtpFormatError)
    }
}
