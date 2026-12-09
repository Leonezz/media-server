//! Pure lock-free Sans-I/O single-track RTP/RTCP engine (`RtpTrackEngine`) supporting both
//! separate RTP + RTCP transports (RTSP UDP / TCP Interleaved) and RFC 5761 `rtcp-mux`.

use std::time::{Duration, Instant};

use observability::RateWindow;
use rtp_formats::{
    codec::rtx::wrap_rtx_packet,
    header::RtpHeader,
    packet::RtpTrivialPacket,
    rtcp::{
        RtcpPacket,
        compound_packet::RtcpCompoundPacket,
        feedback::{RtcpFeedbackPacket, RtcpNackPacket, RtcpPliPacket},
    },
};
use wire_codec::{WireDecode, WireFrame};

use crate::{
    clock::ClockAnchor,
    errors::RtpSessionResult,
    loss_detector::LossDetector,
    mux::{MuxedPacketOutput, RtpFeedbackEvent, is_rtcp_packet},
    packet_history::PacketHistory,
    rtcp_context::RtcpContext,
    rtcp_observer::RtcpObserver,
    rtp_observer::RtpObserver,
    snapshot::{RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot},
};

const DEFAULT_NACK_COOLDOWN: Duration = Duration::from_millis(60);
const MIN_NACK_COOLDOWN: Duration = Duration::from_millis(40);
const MAX_NACK_COOLDOWN: Duration = Duration::from_millis(250);

#[derive(Debug, Clone)]
struct OutboundRtxConfig {
    rtx_ssrc: u32,
    rtx_payload_type: u8,
    next_seq: u16,
    packets_tx: u64,
    bytes_tx: u64,
}

pub struct RtpTrackEngine {
    local_ssrc: u32,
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
            local_ssrc,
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

    pub fn configure_outbound_rtx(&mut self, rtx_ssrc: u32, rtx_payload_type: u8) {
        self.outbound_rtx = Some(OutboundRtxConfig {
            rtx_ssrc,
            rtx_payload_type,
            next_seq: 1,
            packets_tx: 0,
            bytes_tx: 0,
        });
    }

    #[inline]
    pub fn local_ssrc(&self) -> u32 {
        self.local_ssrc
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
        let packet = RtpTrivialPacket::decode_from_slice(data)?;
        self.on_inbound_rtp_packet(now, &packet);
        Ok(packet)
    }

    /// Record an already-decoded inbound RTP packet into the RTCP receiver context and loss detector.
    pub fn on_inbound_rtp_packet(&mut self, now: Instant, packet: &RtpTrivialPacket) {
        self.rtcp_context.on_rtp_packet_received(packet, now);
        let _ = self
            .loss_detector
            .on_packet_received(packet.header.sequence_number);
        self.rx_bytes.add(packet.encoded_len() as u64);
    }

    /// Decode and process an inbound RTCP compound packet on a dedicated RTCP channel.
    pub fn on_inbound_rtcp_bytes(
        &mut self,
        now: Instant,
        data: &[u8],
    ) -> RtpSessionResult<(RtcpCompoundPacket, Vec<RtpFeedbackEvent>)> {
        let compound = RtcpCompoundPacket::decode_from_slice(data)?;
        let events = self.on_inbound_rtcp_compound(now, &compound);
        Ok((compound, events))
    }

    /// Process an already-decoded inbound RTCP compound packet and extract any AVPF feedback events.
    pub fn on_inbound_rtcp_compound(
        &mut self,
        now: Instant,
        compound: &RtcpCompoundPacket,
    ) -> Vec<RtpFeedbackEvent> {
        let mut feedback_events = Vec::new();
        for pkt in compound.packets() {
            match pkt {
                RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(nack)) => {
                    let lost_seqs = nack.lost_sequence_numbers();
                    let (retransmit_packets, is_rtx) = if nack.media_ssrc == self.local_ssrc {
                        self.nack_rx_count = self.nack_rx_count.saturating_add(1);
                        let orig_pkts = self.history.get_many(&lost_seqs);
                        let count = orig_pkts.len() as u64;
                        self.retransmitted_pkts = self.retransmitted_pkts.saturating_add(count);
                        if let Some(ref mut rtx) = self.outbound_rtx {
                            let wrapped: Vec<RtpTrivialPacket> = orig_pkts
                                .iter()
                                .map(|orig| {
                                    let seq = rtx.next_seq;
                                    rtx.next_seq = seq.wrapping_add(1);
                                    let pkt = wrap_rtx_packet(
                                        orig,
                                        rtx.rtx_payload_type,
                                        rtx.rtx_ssrc,
                                        seq,
                                    );
                                    rtx.packets_tx = rtx.packets_tx.saturating_add(1);
                                    rtx.bytes_tx =
                                        rtx.bytes_tx.saturating_add(pkt.encoded_len() as u64);
                                    pkt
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
                    if pli.media_ssrc == self.local_ssrc {
                        self.pli_rx_count = self.pli_rx_count.saturating_add(1);
                    }
                    feedback_events.push(RtpFeedbackEvent::Pli {
                        sender_ssrc: pli.sender_ssrc,
                        media_ssrc: pli.media_ssrc,
                    });
                }
                RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Fir(fir)) => {
                    for entry in &fir.entries {
                        if entry.ssrc == self.local_ssrc {
                            self.fir_rx_count = self.fir_rx_count.saturating_add(1);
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
        self.rtcp_context
            .on_rtcp_compound_packet_received(compound, now);
        feedback_events
    }

    /// Demultiplex and process an RFC 5761 `rtcp-mux` datagram.
    pub fn on_inbound_muxed_bytes(
        &mut self,
        now: Instant,
        data: &[u8],
    ) -> RtpSessionResult<MuxedPacketOutput> {
        if is_rtcp_packet(data) {
            let Some(frame_len) = RtcpCompoundPacket::peek_frame_len(data)? else {
                return Ok(MuxedPacketOutput::Incomplete);
            };
            if data.len() < frame_len {
                return Ok(MuxedPacketOutput::Incomplete);
            }
            let (compound, feedback_events) =
                self.on_inbound_rtcp_bytes(now, &data[..frame_len])?;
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
            let pkt = self.on_inbound_rtp_bytes(now, data)?;
            Ok(MuxedPacketOutput::Rtp(pkt))
        }
    }

    /// Record an outgoing primary RTP packet into the RTCP sender context and NACK history.
    pub fn on_outbound_rtp(&mut self, now: Instant, packet: &RtpTrivialPacket) {
        self.rtcp_context.on_rtp_packet_sent(packet, now);
        self.history.record(packet.clone());
        self.tx_bytes.add(packet.encoded_len() as u64);
    }

    /// Poll due RFC 4585 NACK entries and any newly abandoned sequence numbers on this track.
    pub fn poll_nack_at(
        &mut self,
        remote_media_ssrc: u32,
        now: Instant,
    ) -> (Option<RtcpNackPacket>, Vec<u16>) {
        let cooldown = self
            .rtcp_context
            .last_rtt_ms
            .map_or(DEFAULT_NACK_COOLDOWN, |ms| {
                Duration::from_secs_f64((ms / 1000.0).max(0.0))
                    .clamp(MIN_NACK_COOLDOWN, MAX_NACK_COOLDOWN)
            });
        let outcome = self.loss_detector.poll_nacks_with_abandoned(now, cooldown);
        if outcome.nacks.is_empty() {
            return (None, outcome.abandoned);
        }
        self.nack_tx_count = self.nack_tx_count.saturating_add(1);
        (
            Some(RtcpNackPacket::new(
                self.local_ssrc,
                remote_media_ssrc,
                outcome.nacks,
            )),
            outcome.abandoned,
        )
    }

    pub fn build_pli(&mut self, remote_media_ssrc: u32) -> RtcpPliPacket {
        self.pli_tx_count = self.pli_tx_count.saturating_add(1);
        RtcpPliPacket::new(self.local_ssrc, remote_media_ssrc)
    }

    pub fn build_rtcp_report(
        &mut self,
        now: Instant,
        jitter_factor: f64,
        extra_packets: Vec<RtcpPacket>,
    ) -> RtpSessionResult<RtcpCompoundPacket> {
        for pkt in &extra_packets {
            if let RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Remb(remb)) = pkt {
                self.remb_tx_bps = Some(remb.bitrate_bps);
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

        RtpInboundTrackSnapshot {
            ssrc: remote.map_or(remote_ssrc.unwrap_or(self.local_ssrc), |p| p.ssrc()),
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
            ..Default::default()
        }
    }

    pub fn inspect_outbound(&self, now: Instant) -> RtpOutboundTrackSnapshot {
        let self_p = self.rtcp_context.self_participant();
        let rate = self.tx_bytes.snapshot(now);
        let rtx = self.outbound_rtx.as_ref();

        RtpOutboundTrackSnapshot {
            ssrc: self.local_ssrc,
            payload_type: self.payload_type,
            codec: self.codec.clone(),
            clock_rate: self.rtcp_context.clockrate(),
            packets_tx: self_p.map_or(0, |p| p.rtp_packets_sent()),
            bytes_tx: self_p.map_or(rate.total, |p| p.rtp_bytes_sent()),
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
            rtx_payload_type: rtx.map(|r| r.rtx_payload_type),
            rtx_packets_tx: rtx.map_or(0, |r| r.packets_tx),
            rtx_bytes_tx: rtx.map_or(0, |r| r.bytes_tx),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use rtp_formats::{
        header::RtpHeaderBuilder,
        rtcp::{
            receiver_report::RtcpReceiverReport, report_block::ReportBlock,
            sdes::RtcpSourceDescriptionPacket, simple_ntp::SimpleShortNtp,
        },
    };
    use tokio_util::bytes::Bytes;
    use wire_codec::WireEncode;

    use super::*;

    #[test]
    fn receiver_track_emits_periodic_rtcp_rr_even_when_publisher_sends_zero_rtcp() {
        let t0 = Instant::now();
        let wall0 = UNIX_EPOCH + Duration::from_secs(1_750_000_000);
        let anchor = ClockAnchor::new(t0, wall0);

        let mut track = RtpTrackEngine::new_with_jitter(
            0xAAAA_0001,
            90_000,
            16, // Low SDP b=AS:16 kbps audio/video must never panic on rtcp_bw=0!
            Some("yams-rtsp".into()),
            0,
            anchor,
            1.0,
        )
        .with_codec(96, "H264");

        // Feed 10 RTP packets (drop seq=5 to verify loss accounting in Receiver Report!)
        for seq in [1u16, 2, 3, 4, 6, 7, 8, 9, 10] {
            let hdr = RtpHeaderBuilder::new()
                .payload_type(96)
                .sequence_number(seq)
                .timestamp(u32::from(seq) * 3000)
                .ssrc(0xBBBB_0002)
                .build();
            let pkt = RtpTrivialPacket::new(hdr, Bytes::from_static(&[0x65, 0x88, 0x84]));
            track.on_inbound_rtp_packet(t0 + Duration::from_millis(u64::from(seq) * 33), &pkt);
        }

        // Before initial RTCP deadline (2500ms at jitter=1.0), poll_rtcp returns None
        let first_deadline = track.poll_timeout();
        assert_eq!(first_deadline, t0 + Duration::from_millis(2500));
        assert!(
            track
                .poll_rtcp(t0 + Duration::from_millis(2499), 1.0)
                .unwrap()
                .is_none()
        );

        // At deadline, periodic RR fires deterministically without any inbound RTCP!
        let compound = track
            .poll_rtcp(first_deadline, 1.0)
            .unwrap()
            .expect("periodic RR must fire");
        let rr = compound
            .packets()
            .iter()
            .find_map(|p| match p {
                RtcpPacket::ReceiverReport(rr) => Some(rr),
                _ => None,
            })
            .expect("compound must contain ReceiverReport");
        assert_eq!(rr.sender_ssrc, 0xAAAA_0001);
        assert_eq!(rr.report_blocks.len(), 1);
        assert_eq!(rr.report_blocks[0].ssrc, 0xBBBB_0002);
        assert_eq!(rr.report_blocks[0].cumulative_packet_lost, 1);

        // Subsequent non-initial RTCP deadline advances by 5000ms (at jitter=1.0)
        assert!(track.poll_timeout() >= first_deadline + Duration::from_millis(5000));
        let snap = track.inspect_inbound(None, first_deadline);
        assert_eq!(snap.rr_tx_count, 1);
        assert_eq!(snap.cumulative_lost, 1);
    }

    #[test]
    fn sender_track_emits_sr_with_anchored_ntp_and_computes_rtt_from_rr() {
        let t0 = Instant::now();
        let wall0 = SystemTime::now();
        let anchor = ClockAnchor::new(t0, wall0);

        let mut track = RtpTrackEngine::new_with_jitter(
            0x1111_2222,
            90_000,
            2_000_000,
            Some("yams-sender".into()),
            64,
            anchor,
            1.0,
        )
        .with_codec(96, "VP9");

        for seq in 1..=5u16 {
            let hdr = RtpHeaderBuilder::new()
                .payload_type(96)
                .sequence_number(seq)
                .timestamp(u32::from(seq) * 3000)
                .ssrc(0x1111_2222)
                .build();
            let pkt = RtpTrivialPacket::new(hdr, Bytes::from_static(&[1, 2, 3, 4]));
            track.on_outbound_rtp(t0 + Duration::from_millis(u64::from(seq) * 33), &pkt);
        }

        let sr_time = t0 + Duration::from_millis(2500);
        let sr_compound = track
            .poll_rtcp(sr_time, 1.0)
            .unwrap()
            .expect("SR must fire");
        assert!(
            sr_compound
                .packets()
                .iter()
                .any(|p| matches!(p, RtcpPacket::SenderReport(_)))
        );

        let lsr = SimpleShortNtp::from(anchor.wall_at(sr_time));
        let dlsr = 6554; // ~100ms in 1/65536s units
        let rr_time = sr_time + Duration::from_millis(145); // ~45ms RTT

        let rb = ReportBlock::builder()
            .ssrc(0x1111_2222)
            .fraction_lost(0.0)
            .cumulative_packet_lost(0)
            .highest_sequence_number_received(5)
            .last_sr(lsr)
            .delay_since_last_sr(dlsr)
            .build();
        let mut rr = RtcpReceiverReport::builder()
            .report_blocks(vec![rb])
            .build()
            .unwrap();
        rr.sender_ssrc = 0x3333_4444;
        let sdes = RtcpSourceDescriptionPacket::builder()
            .cname(0x3333_4444, "viewer".to_owned())
            .unwrap()
            .build()
            .unwrap();
        let peer_compound = RtcpCompoundPacket::builder()
            .packet(RtcpPacket::ReceiverReport(rr))
            .packet(RtcpPacket::SourceDescription(sdes))
            .build()
            .unwrap();
        let raw_rtcp = peer_compound.encode_to_bytes().unwrap();

        let (_, events) = track.on_inbound_rtcp_bytes(rr_time, &raw_rtcp).unwrap();
        assert!(events.is_empty());

        let snap = track.inspect_outbound(rr_time);
        assert_eq!(snap.sr_tx_count, 1);
        assert_eq!(snap.rr_rx_count, 1);
        let rtt = snap.rtt_ms.expect("RTT computed");
        assert!(
            (35.0..55.0).contains(&rtt),
            "expected ~45ms RTT, got {rtt}ms"
        );
    }
}
