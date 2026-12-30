//! Pure lock-free Sans-I/O single-track RTP/RTCP engine (`RtpTrackEngine`) supporting both
//! separate RTP + RTCP transports (RTSP UDP / TCP Interleaved) and RFC 5761 `rtcp-mux`.

use std::time::{Duration, Instant};

use rate_meter::RateWindow;
use rtp_formats::{
    packet::RtpTrivialPacket,
    rtcp::{
        RtcpPacket,
        compound_packet::{RtcpCompoundPacket, RtcpValidationMode},
        feedback::{RtcpFeedbackPacket, RtcpNackPacket, RtcpPliPacket},
    },
};
use wire_codec::WireDecode;

use crate::{
    clock::ClockAnchor,
    errors::{RtpSessionError, RtpSessionResult},
    loss_detector::LossDetector,
    mux::{MuxedPacketOutput, RtpFeedbackEvent},
    packet_history::PacketHistory,
    rtcp_context::RtcpContext,
    rtp_observer::RtpObserver,
    snapshot::{RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot},
};

mod inbound;
pub(crate) use inbound::Tracks;

const DEFAULT_NACK_COOLDOWN: Duration = Duration::from_millis(60);
const MIN_NACK_COOLDOWN: Duration = Duration::from_millis(40);
const MAX_NACK_COOLDOWN: Duration = Duration::from_millis(250);

#[derive(Debug, Clone)]
struct OutboundRtxConfig {
    rtx_ssrc: u32,
    rtx_payload_type: rtp_formats::header::PayloadType,
    red_payload_type: Option<u8>,
    next_seq: u16,
    packets_tx: u64,
    bytes_tx: u64,
}

impl OutboundRtxConfig {
    fn record(&mut self, bytes: u64) {
        self.packets_tx = self.packets_tx.saturating_add(1);
        self.bytes_tx = self.bytes_tx.saturating_add(bytes);
    }
}

#[derive(Debug, Default)]
struct InboundRtxState {
    rtx_payload_type: u8,
    remote_rtx_ssrc: Option<u32>,
    packets_rx: u64,
    bytes_rx: u64,
    repaired_pkts: u64,
    padding_pkts: u64,
}

pub struct RtpTrackEngine {
    rtcp_context: RtcpContext,
    history: PacketHistory,
    loss_detector: LossDetector,
    payload_type: Option<u8>,
    codec: Option<String>,
    rx_bytes: RateWindow,
    tx_bytes: RateWindow,
    nack_tx_count: u64,
    pli_tx_count: u64,
    remb_tx_bps: Option<u64>,
    nack_rx_count: u64,
    retransmitted_pkts: u64,
    pli_rx_count: u64,
    fir_rx_count: u64,
    outbound_rtx: Option<OutboundRtxConfig>,
    inbound_rtx: Option<InboundRtxState>,
    fec_packets_rx: u64,
    fec_bytes_rx: u64,
    fec_repaired_pkts: u64,
    fec_packets_tx: u64,
    fec_bytes_tx: u64,
    rtcp_rsize: bool,
}

impl RtpTrackEngine {
    pub fn new(
        local_ssrc: u32,
        clock_rate: u64,
        session_bandwidth: u64,
        cname: Option<String>,
        history_capacity: usize,
        anchor: ClockAnchor,
    ) -> Self {
        Self::new_with_jitter(
            local_ssrc,
            clock_rate,
            session_bandwidth,
            cname,
            history_capacity,
            anchor,
            1.0,
        )
    }

    pub fn new_with_jitter(
        local_ssrc: u32,
        clock_rate: u64,
        session_bandwidth: u64,
        cname: Option<String>,
        history_capacity: usize,
        anchor: ClockAnchor,
        initial_jitter_factor: f64,
    ) -> Self {
        Self {
            rtcp_context: RtcpContext::new_with_anchor(
                session_bandwidth,
                clock_rate,
                cname,
                local_ssrc,
                anchor,
                initial_jitter_factor,
            ),
            history: PacketHistory::new(history_capacity),
            loss_detector: LossDetector::new(256),
            payload_type: None,
            codec: None,
            rx_bytes: RateWindow::new(),
            tx_bytes: RateWindow::new(),
            nack_tx_count: 0,
            pli_tx_count: 0,
            remb_tx_bps: None,
            nack_rx_count: 0,
            retransmitted_pkts: 0,
            pli_rx_count: 0,
            fir_rx_count: 0,
            outbound_rtx: None,
            inbound_rtx: None,
            fec_packets_rx: 0,
            fec_bytes_rx: 0,
            fec_repaired_pkts: 0,
            fec_packets_tx: 0,
            fec_bytes_tx: 0,
            rtcp_rsize: false,
        }
    }

    pub fn set_nack_holdoff(&mut self, holdoff: Duration) {
        self.loss_detector.set_nack_holdoff(holdoff);
    }

    pub(crate) fn repair_loss_fec(&mut self, seq: u16) -> bool {
        self.loss_detector.on_fec_repaired(seq)
    }

    pub(crate) fn record_fec_packet_rx(&mut self, packets: u64, bytes: u64) {
        self.fec_packets_rx = self.fec_packets_rx.saturating_add(packets);
        self.fec_bytes_rx = self.fec_bytes_rx.saturating_add(bytes);
    }

    pub(crate) fn record_fec_repaired(&mut self, repaired: u64) {
        self.fec_repaired_pkts = self.fec_repaired_pkts.saturating_add(repaired);
    }

    pub(crate) fn record_fec_tx(&mut self, bytes: u64) {
        self.fec_packets_tx = self.fec_packets_tx.saturating_add(1);
        self.fec_bytes_tx = self.fec_bytes_tx.saturating_add(bytes);
    }

    pub fn set_rtcp_rsize(&mut self, enabled: bool) {
        self.rtcp_rsize = enabled;
    }

    #[inline]
    pub fn rtcp_rsize(&self) -> bool {
        self.rtcp_rsize
    }

    #[inline]
    fn rtcp_validation_mode(&self) -> RtcpValidationMode {
        if self.rtcp_rsize {
            RtcpValidationMode::ReducedSize
        } else {
            RtcpValidationMode::Compound
        }
    }

    pub fn with_codec(mut self, payload_type: u8, codec: impl Into<String>) -> Self {
        self.set_codec(payload_type, codec);
        self
    }

    pub fn set_codec(&mut self, payload_type: u8, codec: impl Into<String>) {
        self.payload_type = Some(payload_type);
        self.codec = Some(codec.into());
    }

    pub fn configure_outbound_rtx(
        &mut self,
        rtx_ssrc: u32,
        rtx_payload_type: rtp_formats::header::PayloadType,
    ) {
        self.outbound_rtx = Some(OutboundRtxConfig {
            rtx_ssrc,
            rtx_payload_type,
            red_payload_type: None,
            next_seq: 1,
            packets_tx: 0,
            bytes_tx: 0,
        });
    }

    pub(crate) fn set_outbound_rtx_red(&mut self, red_pt: u8) {
        if let Some(rtx) = &mut self.outbound_rtx {
            rtx.red_payload_type = Some(red_pt);
        }
    }

    pub(crate) fn clear_outbound_rtx(&mut self) -> Option<u32> {
        self.outbound_rtx.take().map(|state| state.rtx_ssrc)
    }

    /// Bind the packetizer's timestamp to the shared media clock. The
    /// returned RTX SSRC, if any, needs the same mapping.
    pub fn set_sender_clock(&mut self, clock: crate::clock::SenderClock) -> Option<u32> {
        if self
            .rtcp_context
            .sender_clock
            .is_none_or(|active| !active.projects(clock, self.clock_rate()))
        {
            self.rtcp_context.sender_clock = Some(clock);
        }
        self.outbound_rtx.as_ref().map(|rtx| rtx.rtx_ssrc)
    }

    pub fn confirm_retransmission(&mut self, now: Instant, packet: &RtpTrivialPacket) {
        self.record_retransmitted(1);
        if self
            .outbound_rtx
            .as_ref()
            .is_some_and(|rtx| rtx.rtx_ssrc == packet.header.ssrc)
        {
            self.record_outbound_rtx(packet.encoded_len() as u64, now);
        } else {
            self.record_sent_packet(packet, now);
        }
    }

    pub(crate) fn record_retransmitted(&mut self, count: u64) {
        self.retransmitted_pkts = self.retransmitted_pkts.saturating_add(count);
    }

    pub(crate) fn record_sent_packet(&mut self, packet: &RtpTrivialPacket, now: Instant) {
        self.rtcp_context.on_rtp_packet_sent(packet, now);
        self.tx_bytes.add_at(packet.encoded_len() as u64, now);
    }

    pub(crate) fn record_outbound_rtx(&mut self, bytes: u64, now: Instant) {
        self.tx_bytes.add_at(bytes, now);
        if let Some(rtx) = &mut self.outbound_rtx {
            rtx.record(bytes);
        }
    }

    pub(crate) fn configure_inbound_rtx(
        &mut self,
        rtx_payload_type: u8,
        remote_rtx_ssrc: Option<u32>,
    ) {
        self.inbound_rtx = Some(InboundRtxState {
            rtx_payload_type,
            remote_rtx_ssrc,
            ..Default::default()
        });
    }

    pub(crate) fn repair_loss(&mut self, seq: u16) -> bool {
        self.loss_detector.on_rtx_repaired(seq)
    }

    pub(crate) fn expire_missing(&mut self, sequence: u16) {
        self.loss_detector.expire_missing(sequence);
    }

    pub(crate) fn record_inbound_rtx(
        &mut self,
        packet: &RtpTrivialPacket,
        now: Instant,
        outcome: &crate::mux::InboundRtxResult,
    ) {
        use crate::mux::InboundRtxResult;
        let bytes = packet.encoded_len() as u64;
        self.rx_bytes.add_at(bytes, now);
        let state = self.inbound_rtx.get_or_insert_with(|| InboundRtxState {
            rtx_payload_type: packet.header.payload_type(),
            ..Default::default()
        });
        state.remote_rtx_ssrc = Some(packet.header.ssrc);
        state.packets_rx = state.packets_rx.saturating_add(1);
        state.bytes_rx = state.bytes_rx.saturating_add(bytes);
        match outcome {
            InboundRtxResult::PaddingProbe => {
                state.padding_pkts = state.padding_pkts.saturating_add(1)
            }
            InboundRtxResult::Recovered {
                repaired_gap: true, ..
            } => state.repaired_pkts = state.repaired_pkts.saturating_add(1),
            _ => {}
        }
    }

    #[inline]
    pub fn local_ssrc(&self) -> u32 {
        self.rtcp_context.ssrc()
    }

    #[inline]
    pub fn clock_rate(&self) -> u64 {
        self.rtcp_context.clockrate()
    }

    #[inline]
    pub fn clock_anchor(&self) -> ClockAnchor {
        self.rtcp_context.clock_anchor()
    }

    /// Return the next monotonic deadline when a periodic RTCP `SR`/`RR` compound packet is due.
    #[inline]
    pub fn poll_timeout(&self) -> Instant {
        self.rtcp_context.poll_timeout()
    }

    pub fn prepare_report(
        &mut self,
        now: Instant,
        jitter: f64,
        extra: Vec<RtcpPacket>,
    ) -> RtpSessionResult<crate::rtcp_context::PreparedReport> {
        self.rtcp_context.prepare_report(now, jitter, extra)
    }
    /// Prepare the final compound report without counting a teardown
    /// that might be cancelled before the socket accepts it.
    pub fn prepare_bye(
        &self,
        now: Instant,
        reason: Option<String>,
    ) -> RtpSessionResult<crate::rtcp_context::PreparedReport> {
        self.rtcp_context.prepare_bye(now, reason)
    }

    pub fn finish_report(
        &mut self,
        report: crate::rtcp_context::PreparedReport,
        now: Instant,
        sent: bool,
    ) {
        if sent
            && report
                .packet
                .packets()
                .iter()
                .any(|p| matches!(p, RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(_))))
        {
            self.record_pli();
        }
        self.rtcp_context.finish_report(report, now, sent);
    }

    /// Poll for a due periodic RTCP compound packet (`SR` if this track has sent RTP, otherwise `RR`).
    ///
    /// Note that this fires deterministically based on [`Self::poll_timeout`] even if the remote
    /// peer sends zero RTCP packets (fixing RTCP `RR` starvation on silent publishers).
    pub fn poll_rtcp(
        &mut self,
        now: Instant,
        jitter_factor: f64,
    ) -> RtpSessionResult<Option<RtcpCompoundPacket>> {
        self.rtcp_context.poll_rtcp(now, jitter_factor, Vec::new())
    }

    /// Decode and record an inbound RTP datagram/interleaved frame on a dedicated RTP channel.
    pub fn on_inbound_rtp_bytes(
        &mut self,
        now: Instant,
        data: &[u8],
    ) -> RtpSessionResult<RtpTrivialPacket> {
        let packet = RtpTrivialPacket::decode_exact(data)?;
        self.on_inbound_rtp_packet(now, &packet);
        Ok(packet)
    }

    /// Record an already-decoded inbound RTP packet into the RTCP receiver context and loss detector.
    pub fn on_inbound_rtp_packet(&mut self, now: Instant, packet: &RtpTrivialPacket) {
        self.receive_primary(now, packet, packet.encoded_len());
    }

    /// Decode using this track's negotiated RTCP validation mode. A driver
    /// with separate sockets can order an authenticated BYE after media
    /// already in the receive queue before committing the compound packet.
    pub fn decode_inbound_rtcp(&self, data: &[u8]) -> RtpSessionResult<RtcpCompoundPacket> {
        Ok(RtcpCompoundPacket::decode_exact_with_mode(
            data,
            self.rtcp_validation_mode(),
        )?)
    }

    /// Decode and process an inbound RTCP compound packet on a dedicated RTCP channel.
    pub fn on_inbound_rtcp_bytes(
        &mut self,
        now: Instant,
        data: &[u8],
    ) -> RtpSessionResult<(RtcpCompoundPacket, Vec<RtpFeedbackEvent>)> {
        let compound = self.decode_inbound_rtcp(data)?;
        let events = self.on_inbound_rtcp_compound(now, &compound);
        Ok((compound, events))
    }

    /// Process an already-decoded inbound RTCP compound packet and extract any AVPF feedback events.
    pub fn on_inbound_rtcp_compound(
        &mut self,
        now: Instant,
        compound: &RtcpCompoundPacket,
    ) -> Vec<RtpFeedbackEvent> {
        Tracks::Single(self).receive_rtcp(now, compound)
    }

    /// Demultiplex and process an RFC 5761 `rtcp-mux` datagram.
    pub fn on_inbound_muxed_bytes(
        &mut self,
        now: Instant,
        data: &[u8],
    ) -> RtpSessionResult<MuxedPacketOutput> {
        let mode = self.rtcp_validation_mode();
        Tracks::Single(self).receive(now, data, mode)
    }

    /// Record an outgoing primary RTP packet into the RTCP sender context and NACK history.
    pub fn on_outbound_rtp(&mut self, now: Instant, packet: &RtpTrivialPacket) {
        self.record_sent_packet(packet, now);
        self.history.record(packet.clone());
    }

    /// RFC 6051 §2.1: send an initial SR + SDES after the first accepted
    /// unicast write. Multicast retains its regular randomized interval.
    pub fn on_outbound_unicast_rtp(&mut self, now: Instant, packet: &RtpTrivialPacket) {
        if self.rtcp_context.sender_clock.is_some() && !self.has_sent_rtp() {
            self.rtcp_context.request_initial_sr(now);
        }
        self.on_outbound_rtp(now, packet);
    }

    /// Poll due RFC 4585 NACK entries and any newly abandoned sequence numbers on this track.
    pub fn poll_nack_at(
        &mut self,
        remote_media_ssrc: u32,
        now: Instant,
    ) -> (Option<RtcpNackPacket>, Vec<u16>) {
        let outcome = self.poll_loss(now, None);
        if outcome.nacks.is_empty() {
            return (None, outcome.abandoned);
        }
        self.record_nack();
        (
            Some(RtcpNackPacket::new(
                self.local_ssrc(),
                remote_media_ssrc,
                outcome.nacks,
            )),
            outcome.abandoned,
        )
    }

    pub(crate) fn last_rtt_ms(&self) -> Option<f64> {
        self.rtcp_context.last_rtt_ms
    }

    pub(crate) fn poll_loss(
        &mut self,
        now: Instant,
        sender_rtt: Option<f64>,
    ) -> crate::loss_detector::NackPollOutcome {
        let cooldown =
            sender_rtt
                .or_else(|| self.last_rtt_ms())
                .map_or(DEFAULT_NACK_COOLDOWN, |ms| {
                    Duration::from_secs_f64((ms / 1000.0).max(0.0))
                        .clamp(MIN_NACK_COOLDOWN, MAX_NACK_COOLDOWN)
                });
        self.loss_detector.poll_nacks_with_abandoned(now, cooldown)
    }

    pub(crate) fn record_nack(&mut self) {
        self.nack_tx_count = self.nack_tx_count.saturating_add(1);
    }

    pub(crate) fn record_pli(&mut self) {
        self.pli_tx_count = self.pli_tx_count.saturating_add(1);
    }

    pub(crate) fn record_remb(&mut self, bps: u64) {
        self.remb_tx_bps = Some(bps);
    }

    pub(crate) fn has_sent_rtp(&self) -> bool {
        self.rtcp_context
            .self_participant()
            .is_some_and(|p| p.rtp_packets_sent() > 0)
    }

    pub(crate) fn has_pending_loss(&self) -> bool {
        self.loss_detector.missing_count() > 0
    }

    pub fn build_pli(&mut self, remote_media_ssrc: u32) -> RtcpPliPacket {
        self.record_pli();
        RtcpPliPacket::new(self.local_ssrc(), remote_media_ssrc)
    }

    /// Wrap an outbound feedback packet as reduced-size RTCP when `a=rtcp-rsize` was negotiated,
    /// or as a minimal RFC 4585 compound (`RR(rc=0) + SDES(CNAME) + feedback`) without perturbing
    /// periodic report intervals.
    pub fn build_feedback_packet(
        &self,
        feedback: RtcpPacket,
    ) -> RtpSessionResult<RtcpCompoundPacket> {
        if self.rtcp_rsize {
            return RtcpCompoundPacket::builder()
                .packet(feedback)
                .build_reduced()
                .map_err(RtpSessionError::RtpFormatError);
        }
        self.rtcp_context
            .generate_minimal_feedback_compound(feedback)
    }

    pub fn build_rtcp_report(
        &mut self,
        now: Instant,
        jitter_factor: f64,
        extra_packets: Vec<RtcpPacket>,
    ) -> RtpSessionResult<RtcpCompoundPacket> {
        for pkt in &extra_packets {
            if let RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Remb(remb)) = pkt {
                self.record_remb(remb.bitrate_bps);
            }
        }
        let compound =
            self.rtcp_context
                .generate_rtcp_compound_packet(now, false, None, extra_packets)?;
        self.rtcp_context
            .on_rtcp_compound_packet_sent_with_jitter(&compound, now, jitter_factor);
        Ok(compound)
    }

    pub fn build_bye(
        &mut self,
        now: Instant,
        reason: Option<String>,
    ) -> RtpSessionResult<RtcpCompoundPacket> {
        let compound =
            self.rtcp_context
                .generate_rtcp_compound_packet(now, true, reason, Vec::new())?;
        self.rtcp_context
            .on_rtcp_compound_packet_sent_with_jitter(&compound, now, 1.0);
        Ok(compound)
    }

    pub fn inspect_inbound(
        &self,
        remote_ssrc: Option<u32>,
        now: Instant,
    ) -> RtpInboundTrackSnapshot {
        let remote = self.rtcp_context.remote_participant(remote_ssrc);
        let rate = self.rx_bytes.snapshot(now);
        let rtx = self.inbound_rtx.as_ref();

        RtpInboundTrackSnapshot {
            ssrc: remote.map_or(remote_ssrc.unwrap_or(self.local_ssrc()), |p| p.ssrc()),
            payload_type: self.payload_type,
            codec: self.codec.clone(),
            clock_rate: self.rtcp_context.clockrate(),
            packets_rx: remote.map_or(0, |p| p.rtp_packets_sent()),
            bytes_rx: remote.map_or(rate.total, |p| p.rtp_bytes_sent()),
            bitrate_kbps: rate.kbps(),
            fraction_lost: remote.map_or(0.0, |p| p.observable_fraction_lost()),
            cumulative_lost: remote.map_or(0, |p| p.rtp_cumulative_packets_lost_report()),
            extended_max_seq: remote.map_or(0, |p| p.extended_max_seq()),
            jitter_ms: remote.map_or(0.0, |p| p.interarrival_jitter_ms()),
            rr_tx_count: self.rtcp_context.rr_tx_count,
            sr_rx_count: self.rtcp_context.sr_rx_count,
            nack_tx_count: self.nack_tx_count,
            pli_tx_count: self.pli_tx_count,
            remb_tx_bps: self.remb_tx_bps,
            rtx_ssrc: rtx.and_then(|r| r.remote_rtx_ssrc),
            rtx_payload_type: rtx.map(|r| r.rtx_payload_type),
            rtx_packets_rx: rtx.map_or(0, |r| r.packets_rx),
            rtx_bytes_rx: rtx.map_or(0, |r| r.bytes_rx),
            rtx_repaired_pkts: rtx.map_or(0, |r| r.repaired_pkts),
            rtx_padding_pkts: rtx.map_or(0, |r| r.padding_pkts),
            fec_packets_rx: self.fec_packets_rx,
            fec_bytes_rx: self.fec_bytes_rx,
            fec_repaired_pkts: self.fec_repaired_pkts,
            nack_suppressed_by_fec: self.loss_detector.nacks_suppressed(),
        }
    }

    pub fn inspect_outbound(&self, now: Instant) -> RtpOutboundTrackSnapshot {
        let self_p = self.rtcp_context.self_participant();
        let rate = self.tx_bytes.snapshot(now);
        let rtx = self.outbound_rtx.as_ref();

        RtpOutboundTrackSnapshot {
            ssrc: self.local_ssrc(),
            payload_type: self.payload_type,
            codec: self.codec.clone(),
            clock_rate: self.rtcp_context.clockrate(),
            packets_tx: self_p.map_or(0, |p| p.rtp_packets_sent()),
            bytes_tx: rate.total,
            bitrate_kbps: rate.kbps(),
            history_buffered_pkts: self.history.buffered_count(),
            sr_tx_count: self.rtcp_context.sr_tx_count,
            rr_rx_count: self.rtcp_context.rr_rx_count,
            peer_reported_fraction_lost: self.rtcp_context.peer_reported_fraction_lost,
            peer_reported_cumulative_lost: self.rtcp_context.peer_reported_cumulative_lost,
            rtt_ms: self.rtcp_context.last_rtt_ms,
            nack_rx_count: self.nack_rx_count,
            retransmitted_pkts: self.retransmitted_pkts,
            pli_rx_count: self.pli_rx_count,
            fir_rx_count: self.fir_rx_count,
            rtx_ssrc: rtx.map(|r| r.rtx_ssrc),
            rtx_payload_type: rtx.map(|r| r.rtx_payload_type.into()),
            rtx_packets_tx: rtx.map_or(0, |r| r.packets_tx),
            rtx_bytes_tx: rtx.map_or(0, |r| r.bytes_tx),
            fec_packets_tx: self.fec_packets_tx,
            fec_bytes_tx: self.fec_bytes_tx,
        }
    }
}

#[cfg(test)]
mod tests;
