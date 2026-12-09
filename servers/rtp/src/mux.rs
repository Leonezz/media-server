//! RFC 5761 `rtcp-mux` demultiplexing and Sans-IO multi-SSRC `RtpMuxedEngine`
//! for WebRTC BUNDLE / bidirectional AVPF feedback & RFC 4588 RTX sessions.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use iana_formats::{media_types::SUBTYPE_RTX, rtp_parameters::is_rfc5761_rtcp_packet_type};
use observability::RateWindow;
use rtp_formats::{
    codec::rtx::{RtxUnwrapOutcome, unwrap_rtx_packet, wrap_rtx_packet},
    header::RtpHeader,
    packet::RtpTrivialPacket,
    rtcp::{
        RtcpPacket,
        compound_packet::RtcpCompoundPacket,
        feedback::{RtcpFeedbackPacket, RtcpNackPacket, RtcpPliPacket, RtcpRembPacket},
    },
};
use utils::random::uniform_random_f64;
use wire_codec::{WireDecode, WireFrame};

use crate::{
    clock::ClockAnchor,
    errors::RtpSessionResult,
    loss_detector::LossDetector,
    packet_history::PacketHistory,
    rtcp_context::RtcpContext,
    rtcp_observer::RtcpObserver,
    rtp_observer::RtpObserver,
    snapshot::{RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot},
};

const DEFAULT_NACK_COOLDOWN: Duration = Duration::from_millis(60);
const MIN_NACK_COOLDOWN: Duration = Duration::from_millis(40);
const MAX_NACK_COOLDOWN: Duration = Duration::from_millis(250);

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
    PaddingProbe,
    Malformed,
}

#[derive(Debug, Clone)]
struct OutboundRtxState {
    rtx_ssrc: u32,
    rtx_payload_type: u8,
    next_seq: u16,
    packets_tx: u64,
    bytes_tx: u64,
}

#[derive(Debug, Clone)]
struct InboundRtxState {
    rtx_payload_type: u8,
    remote_rtx_ssrc: Option<u32>,
    packets_rx: u64,
    bytes_rx: u64,
    repaired_pkts: u64,
    padding_pkts: u64,
}

struct RtpTrackState {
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
    outbound_rtx: Option<OutboundRtxState>,
    inbound_rtx: Option<InboundRtxState>,
}

/// Sans-IO multi-SSRC RTP/RTCP engine supporting RFC 5761 `rtcp-mux`,
/// NACK retransmission history, RFC 4588 RTX encapsulation/decapsulation,
/// receive loss detection, and AVPF feedback events over monotonic [`Instant`] clocks.
pub struct RtpMuxedEngine {
    anchor: ClockAnchor,
    tracks: HashMap<u32, RtpTrackState>,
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
        self.tracks.insert(
            ssrc,
            RtpTrackState {
                rtcp_context: RtcpContext::new_with_anchor(
                    session_bandwidth,
                    clock_rate,
                    cname,
                    ssrc,
                    self.anchor,
                    uniform_random_f64(0.5, 1.5),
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
            },
        );
    }

    pub fn has_track(&self, ssrc: u32) -> bool {
        self.tracks.contains_key(&ssrc)
    }

    pub fn poll_track_rtcp_timeout(&self, ssrc: u32) -> Option<Instant> {
        self.tracks
            .get(&ssrc)
            .map(|t| t.rtcp_context.poll_timeout())
    }

    pub fn set_track_codec(&mut self, ssrc: u32, payload_type: u8, codec: impl Into<String>) {
        if let Some(track) = self.tracks.get_mut(&ssrc) {
            track.payload_type = Some(payload_type);
            track.codec = Some(codec.into());
        }
    }

    /// Bind an outbound RFC 4588 RTX stream (`rtx_ssrc`, `rtx_payload_type`) to `media_ssrc`
    /// and register an auxiliary RTCP sender context for `rtx_ssrc` (RFC 4588 §6).
    pub fn configure_outbound_rtx(
        &mut self,
        media_ssrc: u32,
        rtx_ssrc: u32,
        rtx_payload_type: u8,
        clock_rate: u64,
        cname: Option<String>,
    ) {
        if let Some(track) = self.tracks.get_mut(&media_ssrc) {
            track.outbound_rtx = Some(OutboundRtxState {
                rtx_ssrc,
                rtx_payload_type,
                next_seq: 1,
                packets_tx: 0,
                bytes_tx: 0,
            });
        }
        self.add_track(rtx_ssrc, clock_rate, 512_000, cname, 1);
        self.set_track_codec(rtx_ssrc, rtx_payload_type, SUBTYPE_RTX);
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
            track.inbound_rtx = Some(InboundRtxState {
                rtx_payload_type,
                remote_rtx_ssrc,
                packets_rx: 0,
                bytes_rx: 0,
                repaired_pkts: 0,
                padding_pkts: 0,
            });
        }
    }

    pub fn remove_track(&mut self, ssrc: u32) -> bool {
        self.tracks.remove(&ssrc).is_some()
    }

    pub fn clear_outbound_rtx(&mut self, media_ssrc: u32) {
        let old_rtx_ssrc = self
            .tracks
            .get_mut(&media_ssrc)
            .and_then(|t| t.outbound_rtx.take())
            .map(|r| r.rtx_ssrc);
        if let Some(rtx_ssrc) = old_rtx_ssrc {
            self.tracks.remove(&rtx_ssrc);
        }
    }

    /// Record an outgoing primary RTP packet into the track's RTCP context and NACK history.
    pub fn on_outgoing_rtp(&mut self, packet: &RtpTrivialPacket, now: Instant) {
        if let Some(track) = self.tracks.get_mut(&packet.header.ssrc) {
            track.rtcp_context.on_rtp_packet_sent(packet, now);
            track.history.record(packet.clone());
            track.tx_bytes.add_at(packet.encoded_len() as u64, now);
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
        let pkt_bytes = rtx_packet.encoded_len() as u64;
        if let Some(rtx_track) = self.tracks.get_mut(&rtx_packet.header.ssrc) {
            rtx_track.rtcp_context.on_rtp_packet_sent(rtx_packet, now);
            rtx_track.tx_bytes.add_at(pkt_bytes, now);
        }
        if let Some(media_track) = self.tracks.get_mut(&media_ssrc) {
            media_track.tx_bytes.add_at(pkt_bytes, now);
            if let Some(ref mut rtx) = media_track.outbound_rtx {
                rtx.packets_tx = rtx.packets_tx.saturating_add(1);
                rtx.bytes_tx = rtx.bytes_tx.saturating_add(pkt_bytes);
            }
        }
    }

    /// Decapsulate an incoming RFC 4588 RTX packet, update RTX telemetry on `local_media_ssrc`,
    /// and mark the recovered `OSN` repaired in `remote_media_ssrc`'s [`LossDetector`].
    pub fn process_inbound_rtx(
        &mut self,
        local_media_ssrc: u32,
        remote_media_ssrc: Option<u32>,
        media_payload_type: u8,
        rtx_packet: &RtpTrivialPacket,
        now: Instant,
    ) -> InboundRtxResult {
        let pkt_bytes = rtx_packet.encoded_len() as u64;
        let rtx_ssrc = rtx_packet.header.ssrc;

        if let Some(rtx_track) = self.tracks.get_mut(&rtx_ssrc) {
            rtx_track
                .rtcp_context
                .on_rtp_packet_received(rtx_packet, now);
            rtx_track.rx_bytes.add_at(pkt_bytes, now);
        }

        if let Some(local_track) = self.tracks.get_mut(&local_media_ssrc) {
            local_track.rx_bytes.add_at(pkt_bytes, now);
            let st = local_track.inbound_rtx.get_or_insert(InboundRtxState {
                rtx_payload_type: rtx_packet.header.payload_type,
                remote_rtx_ssrc: Some(rtx_ssrc),
                packets_rx: 0,
                bytes_rx: 0,
                repaired_pkts: 0,
                padding_pkts: 0,
            });
            st.remote_rtx_ssrc = Some(rtx_ssrc);
            st.packets_rx = st.packets_rx.saturating_add(1);
            st.bytes_rx = st.bytes_rx.saturating_add(pkt_bytes);
        }

        if rtx_packet.payload.is_empty() {
            if let Some(local_track) = self.tracks.get_mut(&local_media_ssrc)
                && let Some(ref mut st) = local_track.inbound_rtx
            {
                st.padding_pkts = st.padding_pkts.saturating_add(1);
            }
            return InboundRtxResult::PaddingProbe;
        }

        let Some(primary_ssrc) = remote_media_ssrc else {
            return InboundRtxResult::Malformed;
        };

        match unwrap_rtx_packet(rtx_packet, media_payload_type, primary_ssrc) {
            RtxUnwrapOutcome::PaddingProbe => {
                if let Some(local_track) = self.tracks.get_mut(&local_media_ssrc)
                    && let Some(ref mut st) = local_track.inbound_rtx
                {
                    st.padding_pkts = st.padding_pkts.saturating_add(1);
                }
                InboundRtxResult::PaddingProbe
            }
            RtxUnwrapOutcome::Malformed => InboundRtxResult::Malformed,
            RtxUnwrapOutcome::Recovered {
                original_seq,
                packet,
            } => {
                let repaired_gap = self
                    .tracks
                    .get_mut(&primary_ssrc)
                    .is_some_and(|t| t.loss_detector.on_rtx_repaired(original_seq));
                if repaired_gap
                    && let Some(local_track) = self.tracks.get_mut(&local_media_ssrc)
                    && let Some(ref mut st) = local_track.inbound_rtx
                {
                    st.repaired_pkts = st.repaired_pkts.saturating_add(1);
                }
                InboundRtxResult::Recovered {
                    original_seq,
                    packet,
                    repaired_gap,
                }
            }
        }
    }

    pub fn has_pending_loss(&self, media_ssrc: u32) -> bool {
        self.tracks
            .get(&media_ssrc)
            .is_some_and(|t| t.loss_detector.missing_count() > 0)
    }

    pub fn record_retransmitted(&mut self, ssrc: u32, count: u64) {
        if let Some(track) = self.tracks.get_mut(&ssrc) {
            track.retransmitted_pkts = track.retransmitted_pkts.saturating_add(count);
        }
    }

    pub fn record_pli_sent(&mut self, ssrc: u32) {
        if let Some(track) = self.tracks.get_mut(&ssrc) {
            track.pli_tx_count = track.pli_tx_count.saturating_add(1);
        }
    }

    pub fn record_remb_sent(&mut self, ssrc: u32, bitrate_bps: u64) {
        if let Some(track) = self.tracks.get_mut(&ssrc) {
            track.remb_tx_bps = Some(bitrate_bps);
        }
    }

    /// Process an incoming muxed RTP or RTCP packet (decrypted payload in WebRTC SRTP).
    pub fn on_incoming_packet(
        &mut self,
        data: &[u8],
        now: Instant,
    ) -> RtpSessionResult<MuxedPacketOutput> {
        if is_rtcp_packet(data) {
            let Some(frame_len) = RtcpCompoundPacket::peek_frame_len(data)? else {
                return Ok(MuxedPacketOutput::Incomplete);
            };
            if data.len() < frame_len {
                return Ok(MuxedPacketOutput::Incomplete);
            }
            let compound = RtcpCompoundPacket::decode_from_slice(&data[..frame_len])?;
            let mut feedback_events = Vec::new();
            for pkt in compound.packets() {
                match pkt {
                    RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(nack)) => {
                        let lost_seqs = nack.lost_sequence_numbers();
                        let (retransmit_packets, is_rtx) =
                            if let Some(t) = self.tracks.get_mut(&nack.media_ssrc) {
                                t.nack_rx_count = t.nack_rx_count.saturating_add(1);
                                let orig_pkts = t.history.get_many(&lost_seqs);
                                if let Some(ref mut rtx) = t.outbound_rtx {
                                    let wrapped = orig_pkts
                                        .iter()
                                        .map(|orig| {
                                            let seq = rtx.next_seq;
                                            rtx.next_seq = seq.wrapping_add(1);
                                            wrap_rtx_packet(
                                                orig,
                                                rtx.rtx_payload_type,
                                                rtx.rtx_ssrc,
                                                seq,
                                            )
                                        })
                                        .collect();
                                    (wrapped, true)
                                } else {
                                    (orig_pkts, false)
                                }
                            } else {
                                (Vec::new(), false)
                            };
                        feedback_events.push(RtpFeedbackEvent::Nack {
                            sender_ssrc: nack.sender_ssrc,
                            media_ssrc: nack.media_ssrc,
                            lost_seqs,
                            retransmit_packets,
                            is_rtx,
                        });
                    }
                    RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli)) => {
                        if let Some(t) = self.tracks.get_mut(&pli.media_ssrc) {
                            t.pli_rx_count = t.pli_rx_count.saturating_add(1);
                        }
                        feedback_events.push(RtpFeedbackEvent::Pli {
                            sender_ssrc: pli.sender_ssrc,
                            media_ssrc: pli.media_ssrc,
                        });
                    }
                    RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Fir(fir)) => {
                        for entry in &fir.entries {
                            if let Some(t) = self.tracks.get_mut(&entry.ssrc) {
                                t.fir_rx_count = t.fir_rx_count.saturating_add(1);
                            }
                            feedback_events.push(RtpFeedbackEvent::Fir {
                                sender_ssrc: fir.sender_ssrc,
                                media_ssrc: entry.ssrc,
                                seq_nr: entry.seq_nr,
                            });
                        }
                    }
                    _ => {}
                }
            }
            for track in self.tracks.values_mut() {
                track
                    .rtcp_context
                    .on_rtcp_compound_packet_received(&compound, now);
            }
            Ok(MuxedPacketOutput::Rtcp {
                compound,
                feedback_events,
            })
        } else {
            let Some(hdr_len) = RtpHeader::peek_header_len(data) else {
                return Ok(MuxedPacketOutput::Incomplete);
            };
            if data.len() < hdr_len {
                return Ok(MuxedPacketOutput::Incomplete);
            }
            let packet = RtpTrivialPacket::decode_from_slice(data)?;
            if let Some(track) = self.tracks.get_mut(&packet.header.ssrc) {
                track.rtcp_context.on_rtp_packet_received(&packet, now);
                let _ = track
                    .loss_detector
                    .on_packet_received(packet.header.sequence_number);
                track.rx_bytes.add_at(data.len() as u64, now);
            }
            Ok(MuxedPacketOutput::Rtp(packet))
        }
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
            .and_then(|t| t.rtcp_context.last_rtt_ms)
            .or_else(|| {
                self.tracks
                    .get(&media_ssrc)
                    .and_then(|t| t.rtcp_context.last_rtt_ms)
            });
        let cooldown = rtt_ms.map_or(DEFAULT_NACK_COOLDOWN, |ms| {
            Duration::from_secs_f64((ms / 1000.0).max(0.0))
                .clamp(MIN_NACK_COOLDOWN, MAX_NACK_COOLDOWN)
        });

        let Some(media_track) = self.tracks.get_mut(&media_ssrc) else {
            return (None, Vec::new());
        };
        let outcome = media_track
            .loss_detector
            .poll_nacks_with_abandoned(now, cooldown);
        if outcome.nacks.is_empty() {
            return (None, outcome.abandoned);
        }
        if let Some(sender_track) = self.tracks.get_mut(&sender_ssrc) {
            sender_track.nack_tx_count = sender_track.nack_tx_count.saturating_add(1);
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
        let Some(track) = self.tracks.get_mut(&ssrc) else {
            return Ok(None);
        };
        for pkt in &extra_packets {
            if let RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Remb(remb)) = pkt {
                track.remb_tx_bps = Some(remb.bitrate_bps);
            }
        }
        let compound =
            track
                .rtcp_context
                .generate_rtcp_compound_packet(now, false, None, extra_packets)?;
        track
            .rtcp_context
            .on_rtcp_compound_packet_sent(&compound, now);
        Ok(Some(compound))
    }

    /// Return `true` if `ssrc` has sent at least one RTP packet (useful for conditional RTX SR reporting).
    pub fn has_sent_rtp(&self, ssrc: u32) -> bool {
        self.tracks
            .get(&ssrc)
            .and_then(|t| t.rtcp_context.self_participant())
            .is_some_and(|p| p.rtp_packets_sent() > 0)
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
            track.rtcp_context.on_rtp_packet_received(packet, now);
            track.rx_bytes.add_at(packet.encoded_len() as u64, now);
        }
    }

    /// Inspect an inbound receiver track (`local_ssrc` holding remote participant stats).
    pub fn inspect_inbound_track(
        &self,
        local_ssrc: u32,
        remote_ssrc: Option<u32>,
        now: Instant,
    ) -> Option<RtpInboundTrackSnapshot> {
        let track = self.tracks.get(&local_ssrc)?;
        let remote = track.rtcp_context.remote_participant(remote_ssrc);
        let rate = track.rx_bytes.snapshot(now);
        let rtx = track.inbound_rtx.as_ref();

        Some(RtpInboundTrackSnapshot {
            ssrc: remote.map_or(remote_ssrc.unwrap_or(local_ssrc), |p| p.ssrc()),
            payload_type: track.payload_type,
            codec: track.codec.clone(),
            clock_rate: track.rtcp_context.clockrate(),
            packets_rx: remote.map_or(0, |p| p.rtp_packets_sent()),
            bytes_rx: remote.map_or(rate.total, |p| p.rtp_bytes_sent()),
            bitrate_kbps: rate.kbps(),
            fraction_lost: remote.map_or(0.0, |p| p.observable_fraction_lost()),
            cumulative_lost: remote.map_or(0, |p| p.rtp_cumulative_packets_lost_report()),
            extended_max_seq: remote.map_or(0, |p| p.extended_max_seq()),
            jitter_ms: remote.map_or(0.0, |p| p.interarrival_jitter_ms()),
            rr_tx_count: track.rtcp_context.rr_tx_count,
            sr_rx_count: track.rtcp_context.sr_rx_count,
            nack_tx_count: track.nack_tx_count,
            pli_tx_count: track.pli_tx_count,
            remb_tx_bps: track.remb_tx_bps,
            rtx_ssrc: rtx.and_then(|r| r.remote_rtx_ssrc),
            rtx_payload_type: rtx.map(|r| r.rtx_payload_type),
            rtx_packets_rx: rtx.map_or(0, |r| r.packets_rx),
            rtx_bytes_rx: rtx.map_or(0, |r| r.bytes_rx),
            rtx_repaired_pkts: rtx.map_or(0, |r| r.repaired_pkts),
            rtx_padding_pkts: rtx.map_or(0, |r| r.padding_pkts),
        })
    }

    /// Inspect an outbound sender track (`local_ssrc`).
    pub fn inspect_outbound_track(
        &self,
        local_ssrc: u32,
        now: Instant,
    ) -> Option<RtpOutboundTrackSnapshot> {
        let track = self.tracks.get(&local_ssrc)?;
        let self_p = track.rtcp_context.self_participant();
        let rate = track.tx_bytes.snapshot(now);
        let rtx = track.outbound_rtx.as_ref();

        Some(RtpOutboundTrackSnapshot {
            ssrc: local_ssrc,
            payload_type: track.payload_type,
            codec: track.codec.clone(),
            clock_rate: track.rtcp_context.clockrate(),
            packets_tx: self_p.map_or(0, |p| p.rtp_packets_sent()),
            bytes_tx: self_p.map_or(rate.total, |p| p.rtp_bytes_sent()),
            bitrate_kbps: rate.kbps(),
            history_buffered_pkts: track.history.buffered_count(),
            sr_tx_count: track.rtcp_context.sr_tx_count,
            rr_rx_count: track.rtcp_context.rr_rx_count,
            peer_reported_fraction_lost: track.rtcp_context.peer_reported_fraction_lost,
            peer_reported_cumulative_lost: track.rtcp_context.peer_reported_cumulative_lost,
            rtt_ms: track.rtcp_context.last_rtt_ms,
            nack_rx_count: track.nack_rx_count,
            retransmitted_pkts: track.retransmitted_pkts,
            pli_rx_count: track.pli_rx_count,
            fir_rx_count: track.fir_rx_count,
            rtx_ssrc: rtx.map(|r| r.rtx_ssrc),
            rtx_payload_type: rtx.map(|r| r.rtx_payload_type),
            rtx_packets_tx: rtx.map_or(0, |r| r.packets_tx),
            rtx_bytes_tx: rtx.map_or(0, |r| r.bytes_tx),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use rtp_formats::{
        header::RtpHeaderBuilder,
        rtcp::{
            feedback::NackEntry, receiver_report::RtcpReceiverReport, report_block::ReportBlock,
            sdes::RtcpSourceDescriptionPacket, simple_ntp::SimpleShortNtp,
        },
    };
    use tokio_util::bytes::Bytes;
    use wire_codec::WireEncode;

    use super::*;

    #[test]
    fn test_rfc5761_demux() {
        assert!(!is_rtcp_packet(&[0x80, 96]));
        assert!(!is_rtcp_packet(&[0x80, 0x80 | 111]));
        assert!(is_rtcp_packet(&[0x80, 200]));
        assert!(is_rtcp_packet(&[0x80, 201]));
        assert!(is_rtcp_packet(&[0x81, 205]));
        assert!(is_rtcp_packet(&[0x81, 206]));
    }

    #[test]
    fn test_muxed_engine_nack_retransmit_pli_and_rtt() {
        let t0 = Instant::now();
        let anchor = ClockAnchor::new(t0, SystemTime::now());
        let mut engine = RtpMuxedEngine::with_clock_anchor(anchor);
        let video_ssrc = 0x1122_3344;
        let rtx_ssrc = 0x9988_7766;
        let peer_ssrc = 0x5566_7788;
        engine.add_track(video_ssrc, 90_000, 1_000_000, Some("yams".into()), 64);
        engine.set_track_codec(video_ssrc, 96, iana_formats::media_types::SUBTYPE_H264);
        engine.configure_outbound_rtx(video_ssrc, rtx_ssrc, 97, 90_000, Some("yams".into()));

        let sr_send_time = t0 + Duration::from_millis(100);
        for seq in 10..=14u16 {
            let hdr = RtpHeaderBuilder::new()
                .payload_type(96)
                .sequence_number(seq)
                .timestamp(u32::from(seq) * 3000)
                .ssrc(video_ssrc)
                .build();
            let pkt = RtpTrivialPacket::new(hdr, Bytes::from_static(&[0xAA, 0xBB, 0xCC, 0xDD]));
            engine.on_outgoing_rtp(&pkt, sr_send_time);
        }

        let _sr = engine
            .build_rtcp_report(video_ssrc, sr_send_time, Vec::new())
            .unwrap()
            .expect("SR generated");

        let lsr = SimpleShortNtp::from(anchor.wall_at(sr_send_time));
        let dlsr = 16_384; // 250ms in 1/65536s units
        let rr_recv_time = sr_send_time + Duration::from_millis(280);

        let rb = ReportBlock::builder()
            .ssrc(video_ssrc)
            .fraction_lost(0.0)
            .cumulative_packet_lost(0)
            .highest_sequence_number_received(14)
            .last_sr(lsr)
            .delay_since_last_sr(dlsr)
            .build();
        let mut rr_pkt = RtcpReceiverReport::builder()
            .report_blocks(vec![rb])
            .build()
            .unwrap();
        rr_pkt.sender_ssrc = peer_ssrc;
        let rr = RtcpPacket::ReceiverReport(rr_pkt);
        let sdes = RtcpPacket::SourceDescription(
            RtcpSourceDescriptionPacket::builder()
                .cname(peer_ssrc, "peer".to_string())
                .unwrap()
                .build()
                .unwrap(),
        );
        let nack = RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(RtcpNackPacket::new(
            peer_ssrc,
            video_ssrc,
            NackEntry::from_sequence_numbers(&[10, 12]),
        )));
        let pli = RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(RtcpPliPacket::new(
            peer_ssrc, video_ssrc,
        )));

        let compound = RtcpCompoundPacket::builder()
            .packet(rr)
            .packet(sdes)
            .packet(nack)
            .packet(pli)
            .build()
            .unwrap();
        let bytes = compound.encode_to_bytes().unwrap();

        let out = engine.on_incoming_packet(&bytes, rr_recv_time).unwrap();
        match out {
            MuxedPacketOutput::Rtcp {
                feedback_events, ..
            } => {
                assert_eq!(feedback_events.len(), 2);
                match &feedback_events[0] {
                    RtpFeedbackEvent::Nack {
                        lost_seqs,
                        retransmit_packets,
                        is_rtx,
                        ..
                    } => {
                        assert!(is_rtx);
                        assert_eq!(lost_seqs, &[10, 12]);
                        assert_eq!(retransmit_packets.len(), 2);
                        assert_eq!(retransmit_packets[0].header.ssrc, rtx_ssrc);
                        assert_eq!(retransmit_packets[0].header.payload_type, 97);
                        assert_eq!(retransmit_packets[0].header.sequence_number, 1);
                        assert_eq!(&retransmit_packets[0].payload[..2], &[0, 10]);
                        assert_eq!(retransmit_packets[1].header.sequence_number, 2);
                        assert_eq!(&retransmit_packets[1].payload[..2], &[0, 12]);
                        engine.record_retransmitted(video_ssrc, retransmit_packets.len() as u64);
                        for rtx_pkt in retransmit_packets {
                            engine.on_outgoing_rtx(video_ssrc, rtx_pkt, rr_recv_time);
                        }
                    }
                    other => panic!("expected Nack event, got {:?}", other),
                }
                assert!(matches!(
                    feedback_events[1],
                    RtpFeedbackEvent::Pli {
                        sender_ssrc: 0x5566_7788,
                        media_ssrc: 0x1122_3344,
                    }
                ));
            }
            other => panic!("expected Rtcp output, got {:?}", other),
        }

        let snap = engine
            .inspect_outbound_track(video_ssrc, rr_recv_time)
            .unwrap();
        assert_eq!(snap.packets_tx, 4);
        assert_eq!(snap.sr_tx_count, 1);
        assert_eq!(snap.rr_rx_count, 1);
        assert_eq!(snap.nack_rx_count, 1);
        assert_eq!(snap.retransmitted_pkts, 2);
        assert_eq!(snap.rtx_ssrc, Some(rtx_ssrc));
        assert_eq!(snap.rtx_payload_type, Some(97));
        assert_eq!(snap.rtx_packets_tx, 2);
        assert!(snap.rtx_bytes_tx > 0);
        assert_eq!(snap.pli_rx_count, 1);
        let rtt = snap.rtt_ms.expect("RFC 3550 RTT computed from LSR/DLSR");
        assert!(
            (rtt - 30.0).abs() < 1.0,
            "expected ~30ms RTT, got {rtt:.3}ms"
        );
    }
}
