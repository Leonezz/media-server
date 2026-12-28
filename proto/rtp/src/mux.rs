//! RFC 5761 `rtcp-mux` demultiplexing and Sans-IO multi-SSRC `RtpMuxedEngine`
//! for WebRTC BUNDLE / bidirectional AVPF feedback & RFC 4588 RTX sessions.

use crate::{
    clock::{ClockAnchor, SenderClock},
    errors::RtpSessionResult,
    snapshot::{RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot},
    track_engine::{RtpTrackEngine, Tracks},
};
use iana_formats::{media_types::SUBTYPE_RTX, rtp_parameters::is_rfc5761_rtcp_packet_type};
use rtp_formats::{
    codec::rtx::{RtxUnwrapOutcome, unwrap_rtx_packet},
    packet::{
        RtpTrivialPacket,
        sequencer::{ReorderDecision, RepairSlot},
    },
    rtcp::{
        RtcpPacket,
        compound_packet::{RtcpCompoundPacket, RtcpValidationMode},
        feedback::{RtcpNackPacket, RtcpPliPacket, RtcpRembPacket},
    },
};
use std::{collections::HashMap, time::Instant};
use utils::random::uniform_random_f64;

/// RFC 5761 §4: distinguish RTCP from RTP on a muxed port.
#[inline]
pub fn is_rtcp_packet(buf: &[u8]) -> bool {
    buf.len() >= 2 && is_rfc5761_rtcp_packet_type(buf[1])
}

/// High-level AVPF feedback event extracted from incoming RTCP packets.
#[derive(Debug, Clone)]
pub enum RtpFeedbackEvent {
    Pli {
        sender_ssrc: u32,
        media_ssrc: u32,
    },
    Fir {
        sender_ssrc: u32,
        media_ssrc: u32,
        seq_nr: u8,
    },
    Nack {
        sender_ssrc: u32,
        media_ssrc: u32,
        lost_seqs: Vec<u16>,
        retransmit_packets: Vec<RtpTrivialPacket>,
        /// `true` when `retransmit_packets` have already been wrapped as RFC 4588 RTX packets
        /// on the track's associated `rtx_ssrc` and `rtx_payload_type`.
        is_rtx: bool,
    },
}

/// Result of feeding a raw muxed RTP/RTCP datagram into `RtpMuxedEngine`.
#[derive(Debug)]
pub enum MuxedPacketOutput {
    Rtp(RtpTrivialPacket),
    Rtcp {
        compound: RtcpCompoundPacket,
        feedback_events: Vec<RtpFeedbackEvent>,
    },
    Incomplete,
}

/// Outcome of processing an incoming RFC 4588 RTX packet in [`RtpMuxedEngine::process_inbound_rtx`].
#[derive(Debug, Clone)]
pub enum InboundRtxResult {
    Recovered {
        original_seq: u16,
        packet: RtpTrivialPacket,
        repaired_gap: bool,
    },
    /// A valid retransmission was received but has no available primary slot.
    Discarded,
    PaddingProbe,
    Malformed,
}

/// Sans-IO multi-SSRC RTP/RTCP engine supporting RFC 5761 `rtcp-mux`,
/// NACK retransmission history, RFC 4588 RTX encapsulation/decapsulation,
/// receive loss detection, and AVPF feedback events over monotonic [`Instant`] clocks.
pub struct RtpMuxedEngine {
    anchor: ClockAnchor,
    tracks: HashMap<u32, RtpTrackEngine>,
    rtcp_rsize: bool,
}

impl Default for RtpMuxedEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl RtpMuxedEngine {
    pub fn new() -> Self {
        Self::with_clock_anchor(ClockAnchor::now())
    }

    pub fn with_clock_anchor(anchor: ClockAnchor) -> Self {
        Self {
            anchor,
            tracks: HashMap::new(),
            rtcp_rsize: false,
        }
    }

    pub fn set_rtcp_rsize(&mut self, enabled: bool) {
        self.rtcp_rsize = enabled;
        for track in self.tracks.values_mut() {
            track.set_rtcp_rsize(enabled);
        }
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

    #[inline]
    pub fn clock_anchor(&self) -> ClockAnchor {
        self.anchor
    }

    pub fn add_track(
        &mut self,
        ssrc: u32,
        clock_rate: u64,
        session_bandwidth: u64,
        cname: Option<String>,
        history_capacity: usize,
    ) {
        let mut track = RtpTrackEngine::new_with_jitter(
            ssrc,
            clock_rate,
            session_bandwidth,
            cname,
            history_capacity,
            self.anchor,
            uniform_random_f64(0.5, 1.5),
        );
        track.set_rtcp_rsize(self.rtcp_rsize);
        self.tracks.insert(ssrc, track);
    }

    pub fn has_track(&self, ssrc: u32) -> bool {
        self.tracks.contains_key(&ssrc)
    }

    /// A retransmission uses its primary stream's timestamp, even if its
    /// own first send is much later. Only accepted writes update counters.
    pub fn set_sender_clock(&mut self, ssrc: u32, clock: SenderClock) {
        if let Some(track) = self.tracks.get_mut(&ssrc)
            && let Some(rtx) = track.set_sender_clock(clock)
            && let Some(repair) = self.tracks.get_mut(&rtx)
        {
            repair.set_sender_clock(clock);
        }
    }

    pub fn poll_track_rtcp_timeout(&self, ssrc: u32) -> Option<Instant> {
        self.tracks.get(&ssrc).map(RtpTrackEngine::poll_timeout)
    }

    pub fn set_track_codec(&mut self, ssrc: u32, payload_type: u8, codec: impl Into<String>) {
        if let Some(track) = self.tracks.get_mut(&ssrc) {
            track.set_codec(payload_type, codec);
        }
    }

    /// Bind an outbound RFC 4588 RTX stream (`rtx_ssrc`, `rtx_payload_type`) to `media_ssrc`
    /// and register an auxiliary RTCP sender context for `rtx_ssrc` (RFC 4588 §6).
    pub fn configure_outbound_rtx(
        &mut self,
        media_ssrc: u32,
        rtx_ssrc: u32,
        rtx_payload_type: rtp_formats::header::PayloadType,
        clock_rate: u64,
        cname: Option<String>,
    ) {
        if let Some(track) = self.tracks.get_mut(&media_ssrc) {
            track.configure_outbound_rtx(rtx_ssrc, rtx_payload_type);
        }
        self.add_track(rtx_ssrc, clock_rate, 512_000, cname, 1);
        self.set_track_codec(rtx_ssrc, rtx_payload_type.into(), SUBTYPE_RTX);
    }

    /// The negotiated RTX apt names the primary codec inside RFC 2198 RED.
    /// Set this after configuring RTX for each media SSRC. Replacing or
    /// clearing the RTX binding also drops its RED association.
    pub fn set_outbound_rtx_red(&mut self, media_ssrc: u32, red_pt: u8) {
        if let Some(track) = self.tracks.get_mut(&media_ssrc) {
            track.set_outbound_rtx_red(red_pt);
        }
    }

    /// Bind inbound RFC 4588 RTX metadata (`rtx_payload_type`, optional `FID` `remote_rtx_ssrc`)
    /// to `local_media_ssrc` for WHIP ingress telemetry and unwrapping.
    pub fn configure_inbound_rtx(
        &mut self,
        local_media_ssrc: u32,
        rtx_payload_type: u8,
        remote_rtx_ssrc: Option<u32>,
    ) {
        if let Some(track) = self.tracks.get_mut(&local_media_ssrc) {
            track.configure_inbound_rtx(rtx_payload_type, remote_rtx_ssrc);
        }
    }

    pub fn remove_track(&mut self, ssrc: u32) -> bool {
        self.tracks.remove(&ssrc).is_some()
    }

    pub fn clear_outbound_rtx(&mut self, media_ssrc: u32) {
        let old_rtx_ssrc = self
            .tracks
            .get_mut(&media_ssrc)
            .and_then(RtpTrackEngine::clear_outbound_rtx);
        if let Some(rtx_ssrc) = old_rtx_ssrc {
            self.tracks.remove(&rtx_ssrc);
        }
    }

    /// Record an outgoing primary RTP packet into the track's RTCP context and NACK history.
    pub fn on_outgoing_rtp(&mut self, packet: &RtpTrivialPacket, now: Instant) {
        if let Some(track) = self.tracks.get_mut(&packet.header.ssrc) {
            track.on_outbound_rtp(now, packet);
        }
    }

    /// Record an outgoing RFC 4588 RTX packet into both `rtx_ssrc`'s RTCP sender context
    /// and `media_ssrc`'s RTX egress counters.
    pub fn on_outgoing_rtx(
        &mut self,
        media_ssrc: u32,
        rtx_packet: &RtpTrivialPacket,
        now: Instant,
    ) {
        if let Some(track) = self.tracks.get_mut(&rtx_packet.header.ssrc) {
            track.record_sent_packet(rtx_packet, now);
        }
        if let Some(track) = self.tracks.get_mut(&media_ssrc) {
            track.record_outbound_rtx(rtx_packet.encoded_len() as u64, now);
        }
    }

    /// Count a bound RFC 4588 packet on its RTX stream. Consult the primary
    /// reorder window before updating loss or early-repair state for its OSN.
    pub fn process_inbound_rtx(
        &mut self,
        local_media_ssrc: u32,
        remote_media_ssrc: Option<u32>,
        media_payload_type: u8,
        rtx_packet: &RtpTrivialPacket,
        now: Instant,
        repair_slot: impl FnOnce(u16) -> RepairSlot,
    ) -> InboundRtxResult {
        if let Some(track) = self.tracks.get_mut(&rtx_packet.header.ssrc) {
            track.record_remote(rtx_packet, now);
        }
        let result = if rtx_packet.payload.is_empty() {
            InboundRtxResult::PaddingProbe
        } else if let Some(ssrc) = remote_media_ssrc {
            match unwrap_rtx_packet(rtx_packet, media_payload_type, ssrc) {
                RtxUnwrapOutcome::PaddingProbe => InboundRtxResult::PaddingProbe,
                RtxUnwrapOutcome::Malformed => InboundRtxResult::Malformed,
                RtxUnwrapOutcome::Recovered {
                    original_seq,
                    packet,
                } => {
                    if self.admit_repair(ssrc, original_seq, repair_slot(original_seq)) {
                        let repaired_gap = self
                            .tracks
                            .get_mut(&ssrc)
                            .is_some_and(|track| track.repair_loss(original_seq));
                        InboundRtxResult::Recovered {
                            original_seq,
                            packet,
                            repaired_gap,
                        }
                    } else {
                        InboundRtxResult::Discarded
                    }
                }
            }
        } else {
            InboundRtxResult::Malformed
        };
        if let Some(track) = self.tracks.get_mut(&local_media_ssrc) {
            track.record_inbound_rtx(rtx_packet, now, &result);
        }
        result
    }

    /// Only a committed or abandoned position proves that a pending NACK
    /// has expired. Neither a duplicate nor an ambiguous jump proves that.
    pub fn admit_repair(&mut self, media_ssrc: u32, seq: u16, slot: RepairSlot) -> bool {
        match slot {
            RepairSlot::Vacant => true,
            RepairSlot::Expired => {
                if let Some(track) = self.tracks.get_mut(&media_ssrc) {
                    track.expire_missing(seq);
                }
                false
            }
            RepairSlot::Occupied | RepairSlot::OutsideWindow => false,
        }
    }

    pub fn has_pending_loss(&self, media_ssrc: u32) -> bool {
        self.tracks
            .get(&media_ssrc)
            .is_some_and(RtpTrackEngine::has_pending_loss)
    }

    pub fn record_retransmitted(&mut self, ssrc: u32, count: u64) {
        if let Some(track) = self.tracks.get_mut(&ssrc) {
            track.record_retransmitted(count);
        }
    }

    pub fn record_nack_sent(&mut self, ssrc: u32) {
        if let Some(track) = self.tracks.get_mut(&ssrc) {
            track.record_nack();
        }
    }

    pub fn record_pli_sent(&mut self, ssrc: u32) {
        if let Some(track) = self.tracks.get_mut(&ssrc) {
            track.record_pli();
        }
    }

    pub fn record_remb_sent(&mut self, ssrc: u32, bitrate_bps: u64) {
        if let Some(track) = self.tracks.get_mut(&ssrc) {
            track.record_remb(bitrate_bps);
        }
    }

    /// Process an incoming muxed RTP or RTCP packet (decrypted payload in WebRTC SRTP).
    pub fn on_incoming_packet(
        &mut self,
        data: &[u8],
        now: Instant,
    ) -> RtpSessionResult<MuxedPacketOutput> {
        let mode = self.rtcp_validation_mode();
        Tracks::Muxed(&mut self.tracks).receive(now, data, mode)
    }

    /// Process an already-classified incoming RTCP payload (decrypted SRTCP).
    pub fn on_incoming_rtcp(
        &mut self,
        data: &[u8],
        now: Instant,
    ) -> RtpSessionResult<(RtcpCompoundPacket, Vec<RtpFeedbackEvent>)> {
        let mode = self.rtcp_validation_mode();
        Tracks::Muxed(&mut self.tracks).receive_rtcp_bytes(now, data, mode)
    }

    /// Parse once without updating any track. BUNDLE receivers must first
    /// distinguish primary media, shared-sequence repair and auxiliary SSRCs.
    pub fn parse_incoming_rtp(data: &[u8]) -> RtpSessionResult<Option<RtpTrivialPacket>> {
        Tracks::parse_rtp_bytes(data)
    }

    /// Account for one validated wire packet in the primary sequence space.
    pub fn record_incoming_primary(&mut self, packet: &RtpTrivialPacket, now: Instant) {
        if let Some(track) = self.tracks.get_mut(&packet.header.ssrc) {
            track.receive_primary(now, packet, packet.encoded_len());
        }
    }

    /// Account for a bound wire primary after the media window decided its
    /// position. RFC 3550 §6.4.1 includes late and duplicate receipts. They
    /// may settle their own NACK, never advance or reset the loss window.
    pub fn record_reordered_primary(
        &mut self,
        local_ssrc: u32,
        packet: &RtpTrivialPacket,
        decision: ReorderDecision,
        now: Instant,
    ) {
        if decision.accepted() {
            self.record_incoming_primary(packet, now);
        } else if let Some(track) = self.tracks.get_mut(&packet.header.ssrc) {
            track.record_remote(packet, now);
            track.expire_missing(packet.header.sequence_number);
        }
        self.record_remote_rtp_for_receiver(local_ssrc, packet, now);
    }

    /// Account for a primary-stream wire packet in both RTCP and receive rates.
    /// Use this with `observe_primary_sequence` when padding or RED parity
    /// requires different ordering for the reports and the loss window.
    pub fn record_primary_receipt(
        &mut self,
        local_ssrc: u32,
        packet: &RtpTrivialPacket,
        now: Instant,
    ) {
        if let Some(track) = self.tracks.get_mut(&packet.header.ssrc) {
            track.record_remote(packet, now);
        }
        self.record_remote_rtp_for_receiver(local_ssrc, packet, now);
    }

    /// Update only the loss window. The wire receipt is accounted separately.
    pub fn observe_primary_sequence(&mut self, media_ssrc: u32, sequence: u16, now: Instant) {
        if let Some(track) = self.tracks.get_mut(&media_ssrc) {
            track.observe_primary_sequence(sequence, now);
        }
    }

    /// Process an already-classified incoming RTP payload (decrypted SRTP).
    pub fn on_incoming_rtp(
        &mut self,
        data: &[u8],
        now: Instant,
    ) -> RtpSessionResult<Option<RtpTrivialPacket>> {
        Tracks::Muxed(&mut self.tracks).receive_rtp_bytes(now, data)
    }

    /// Build an outbound feedback packet honoring negotiated `a=rtcp-rsize`.
    /// When `rtcp-rsize` is disabled, emits a minimal RFC 4585 compound (`RR(rc=0) + SDES + FB`)
    /// without perturbing periodic RTCP report intervals or counters.
    pub fn build_feedback_packet(
        &self,
        sender_ssrc: u32,
        feedback: RtcpPacket,
    ) -> RtpSessionResult<Option<RtcpCompoundPacket>> {
        self.tracks
            .get(&sender_ssrc)
            .map(|track| track.build_feedback_packet(feedback))
            .transpose()
    }

    /// Build a rate-limited NACK packet at `now`, scaling per-sequence cooldown with measured RTT.
    pub fn build_nack_at(
        &mut self,
        sender_ssrc: u32,
        media_ssrc: u32,
        now: Instant,
    ) -> Option<RtcpNackPacket> {
        self.poll_nack_at(sender_ssrc, media_ssrc, now).0
    }

    /// Poll due rate-limited NACK entries and any newly abandoned sequence numbers on `media_ssrc`.
    pub fn poll_nack_at(
        &mut self,
        sender_ssrc: u32,
        media_ssrc: u32,
        now: Instant,
    ) -> (Option<RtcpNackPacket>, Vec<u16>) {
        let rtt_ms = self
            .tracks
            .get(&sender_ssrc)
            .and_then(RtpTrackEngine::last_rtt_ms);
        let Some(media_track) = self.tracks.get_mut(&media_ssrc) else {
            return (None, Vec::new());
        };
        let outcome = media_track.poll_loss(now, rtt_ms);
        if outcome.nacks.is_empty() {
            return (None, outcome.abandoned);
        }
        (
            Some(RtcpNackPacket::new(sender_ssrc, media_ssrc, outcome.nacks)),
            outcome.abandoned,
        )
    }

    /// Build a PLI packet requesting a keyframe for `media_ssrc`.
    pub fn build_pli(sender_ssrc: u32, media_ssrc: u32) -> RtcpPliPacket {
        RtcpPliPacket::new(sender_ssrc, media_ssrc)
    }

    /// Build a REMB packet advertising receiver estimated maximum bitrate (`bps`) for `media_ssrcs`.
    pub fn build_remb(sender_ssrc: u32, bitrate_bps: u64, media_ssrcs: Vec<u32>) -> RtcpRembPacket {
        RtcpRembPacket::new(sender_ssrc, bitrate_bps, media_ssrcs)
    }

    /// Build a periodic RTCP compound report (SR if `ssrc` has sent RTP, otherwise RR) + SDES + optional extra packets.
    pub fn build_rtcp_report(
        &mut self,
        ssrc: u32,
        now: Instant,
        extra_packets: Vec<RtcpPacket>,
    ) -> RtpSessionResult<Option<RtcpCompoundPacket>> {
        self.tracks
            .get_mut(&ssrc)
            .map(|track| track.build_rtcp_report(now, uniform_random_f64(0.5, 1.5), extra_packets))
            .transpose()
    }

    /// Return `true` if `ssrc` has sent at least one RTP packet (useful for conditional RTX SR reporting).
    pub fn has_sent_rtp(&self, ssrc: u32) -> bool {
        self.tracks
            .get(&ssrc)
            .is_some_and(RtpTrackEngine::has_sent_rtp)
    }

    pub fn set_nack_holdoff(&mut self, ssrc: u32, holdoff: std::time::Duration) {
        if let Some(track) = self.tracks.get_mut(&ssrc) {
            track.set_nack_holdoff(holdoff);
        }
    }

    pub fn mark_fec_repaired(&mut self, local_ssrc: u32, media_ssrc: u32, seq: u16) -> bool {
        let repaired = self
            .tracks
            .get_mut(&media_ssrc)
            .is_some_and(|track| track.repair_loss_fec(seq));
        if repaired && let Some(local) = self.tracks.get_mut(&local_ssrc) {
            local.record_fec_repaired(1);
        }
        repaired
    }

    pub fn record_fec_packet_rx(&mut self, local_ssrc: u32, packets: u64, bytes: u64) {
        if let Some(local) = self.tracks.get_mut(&local_ssrc) {
            local.record_fec_packet_rx(packets, bytes);
        }
    }

    pub fn record_fec_repaired(&mut self, local_ssrc: u32, repaired: u64) {
        if let Some(local) = self.tracks.get_mut(&local_ssrc) {
            local.record_fec_repaired(repaired);
        }
    }

    pub fn record_fec_tx(&mut self, media_ssrc: u32, bytes: u64) {
        if let Some(track) = self.tracks.get_mut(&media_ssrc) {
            track.record_fec_tx(bytes);
        }
    }

    /// Record an incoming RTP packet against an explicit local receiver track `local_ssrc`
    /// so that `build_rtcp_report(local_ssrc, ...)` includes a Receiver Report block for the remote sender.
    pub fn record_remote_rtp_for_receiver(
        &mut self,
        local_ssrc: u32,
        packet: &RtpTrivialPacket,
        now: Instant,
    ) {
        if let Some(track) = self.tracks.get_mut(&local_ssrc) {
            track.record_remote(packet, now);
        }
    }

    /// Inspect an inbound receiver track (`local_ssrc` holding remote participant stats).
    pub fn inspect_inbound_track(
        &self,
        local_ssrc: u32,
        remote_ssrc: Option<u32>,
        now: Instant,
    ) -> Option<RtpInboundTrackSnapshot> {
        self.tracks
            .get(&local_ssrc)
            .map(|track| track.inspect_inbound(remote_ssrc, now))
    }

    /// Inspect an outbound sender track (`local_ssrc`).
    pub fn inspect_outbound_track(
        &self,
        local_ssrc: u32,
        now: Instant,
    ) -> Option<RtpOutboundTrackSnapshot> {
        self.tracks
            .get(&local_ssrc)
            .map(|track| track.inspect_outbound(now))
    }
}

#[cfg(test)]
mod tests;
