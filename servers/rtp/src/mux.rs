//! RFC 5761 `rtcp-mux` demultiplexing and Sans-IO multi-SSRC `RtpMuxedEngine`
//! for WebRTC BUNDLE / bidirectional AVPF feedback sessions.

use std::{
    collections::HashMap,
    io::Cursor,
    time::{Instant, SystemTime},
};

use observability::RateWindow;
use rtp_formats::{
    packet::RtpTrivialPacket,
    rtcp::{
        RtcpPacket,
        compound_packet::RtcpCompoundPacket,
        feedback::{RtcpFeedbackPacket, RtcpNackPacket, RtcpPliPacket, RtcpRembPacket},
    },
};
use utils::traits::{dynamic_sized_packet::DynamicSizedPacket, reader::TryReadFrom};

use crate::{
    errors::RtpSessionResult,
    loss_detector::LossDetector,
    packet_history::PacketHistory,
    rtcp_context::RtcpContext,
    rtcp_observer::RtcpObserver,
    rtp_observer::RtpObserver,
    snapshot::{RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot},
};

/// RFC 5761 §4: distinguish RTCP from RTP on a muxed port.
#[inline]
pub fn is_rtcp_packet(buf: &[u8]) -> bool {
    buf.len() >= 2 && (192..=223).contains(&buf[1])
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
}

/// Sans-IO multi-SSRC RTP/RTCP engine supporting RFC 5761 `rtcp-mux`,
/// NACK retransmission history, receive loss detection, and AVPF feedback events.
pub struct RtpMuxedEngine {
    tracks: HashMap<u32, RtpTrackState>,
}

impl Default for RtpMuxedEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl RtpMuxedEngine {
    pub fn new() -> Self {
        Self {
            tracks: HashMap::new(),
        }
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
                rtcp_context: RtcpContext::new(session_bandwidth, clock_rate, cname, ssrc),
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
            },
        );
    }

    pub fn set_track_codec(&mut self, ssrc: u32, payload_type: u8, codec: impl Into<String>) {
        if let Some(track) = self.tracks.get_mut(&ssrc) {
            track.payload_type = Some(payload_type);
            track.codec = Some(codec.into());
        }
    }

    pub fn remove_track(&mut self, ssrc: u32) -> bool {
        self.tracks.remove(&ssrc).is_some()
    }

    /// Record an outgoing RTP packet into the corresponding track's RTCP context and NACK history.
    pub fn on_outgoing_rtp(&mut self, packet: &RtpTrivialPacket, now: SystemTime) {
        if let Some(track) = self.tracks.get_mut(&packet.header.ssrc) {
            track.rtcp_context.on_rtp_packet_sent(packet, now);
            track.history.record(packet.clone());
            track.tx_bytes.add(packet.get_packet_bytes_count() as u64);
        }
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
        now: SystemTime,
    ) -> RtpSessionResult<MuxedPacketOutput> {
        let mut cursor = Cursor::new(data);
        if is_rtcp_packet(data) {
            let Some(compound) = RtcpCompoundPacket::try_read_from(&mut cursor)? else {
                return Ok(MuxedPacketOutput::Incomplete);
            };
            let mut feedback_events = Vec::new();
            for pkt in compound.packets() {
                match pkt {
                    RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(nack)) => {
                        let lost_seqs = nack.lost_sequence_numbers();
                        let retransmit_packets =
                            if let Some(t) = self.tracks.get_mut(&nack.media_ssrc) {
                                t.nack_rx_count = t.nack_rx_count.saturating_add(1);
                                t.history.get_many(&lost_seqs)
                            } else {
                                Vec::new()
                            };
                        feedback_events.push(RtpFeedbackEvent::Nack {
                            sender_ssrc: nack.sender_ssrc,
                            media_ssrc: nack.media_ssrc,
                            lost_seqs,
                            retransmit_packets,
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
            let Some(packet) = RtpTrivialPacket::try_read_from(&mut cursor)? else {
                return Ok(MuxedPacketOutput::Incomplete);
            };
            if let Some(track) = self.tracks.get_mut(&packet.header.ssrc) {
                track.rtcp_context.on_rtp_packet_received(&packet, now);
                track
                    .loss_detector
                    .on_packet_received(packet.header.sequence_number);
                track.rx_bytes.add(data.len() as u64);
            }
            Ok(MuxedPacketOutput::Rtp(packet))
        }
    }

    /// Build a NACK packet for any currently missing sequence numbers on `media_ssrc`.
    pub fn build_nack(&mut self, sender_ssrc: u32, media_ssrc: u32) -> Option<RtcpNackPacket> {
        let entries = self.tracks.get(&media_ssrc)?.loss_detector.pending_nacks();
        if entries.is_empty() {
            return None;
        }
        if let Some(sender_track) = self.tracks.get_mut(&sender_ssrc) {
            sender_track.nack_tx_count = sender_track.nack_tx_count.saturating_add(1);
        }
        Some(RtcpNackPacket::new(sender_ssrc, media_ssrc, entries))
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
        now: SystemTime,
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

    /// Record an incoming RTP packet against an explicit local receiver track `local_ssrc`
    /// so that `build_rtcp_report(local_ssrc, ...)` includes a Receiver Report block for the remote sender.
    pub fn record_remote_rtp_for_receiver(
        &mut self,
        local_ssrc: u32,
        packet: &RtpTrivialPacket,
        now: SystemTime,
    ) {
        if let Some(track) = self.tracks.get_mut(&local_ssrc) {
            track.rtcp_context.on_rtp_packet_received(packet, now);
            track.rx_bytes.add(packet.get_packet_bytes_count() as u64);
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
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use rtp_formats::{
        header::RtpHeaderBuilder,
        rtcp::{
            feedback::NackEntry, receiver_report::RtcpReceiverReport, report_block::ReportBlock,
            sdes::RtcpSourceDescriptionPacket, simple_ntp::SimpleShortNtp,
        },
    };
    use tokio_util::bytes::Bytes;
    use utils::traits::writer::WriteTo;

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
        let mut engine = RtpMuxedEngine::new();
        let video_ssrc = 0x1122_3344;
        let peer_ssrc = 0x5566_7788;
        engine.add_track(video_ssrc, 90_000, 1_000_000, Some("yams".into()), 64);
        engine.set_track_codec(video_ssrc, 96, "H264");

        let sr_send_time = SystemTime::now();
        for seq in 10..=14u16 {
            let hdr = RtpHeaderBuilder::new()
                .payload_type(96)
                .sequence_number(seq)
                .timestamp(seq as u32 * 3000)
                .ssrc(video_ssrc)
                .build();
            let pkt = RtpTrivialPacket::new(hdr, Bytes::from_static(&[0xAA, 0xBB, 0xCC, 0xDD]));
            engine.on_outgoing_rtp(&pkt, sr_send_time);
        }

        // Emit SR at `sr_send_time`
        let _sr = engine
            .build_rtcp_report(video_ssrc, sr_send_time, Vec::new())
            .unwrap()
            .expect("SR generated");

        // Simulate client receiving SR, holding 250ms (DLSR = 16384), and RR arriving at +280ms (30ms RTT!)
        let lsr = SimpleShortNtp::from(sr_send_time);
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
        let mut bytes = Vec::new();
        compound.write_to(&mut bytes).unwrap();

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
                        ..
                    } => {
                        assert_eq!(lost_seqs, &[10, 12]);
                        assert_eq!(retransmit_packets.len(), 2);
                        engine.record_retransmitted(video_ssrc, retransmit_packets.len() as u64);
                    }
                    other => panic!("expected Nack event, got {:?}", other),
                }
                assert!(matches!(
                    feedback_events[1],
                    RtpFeedbackEvent::Pli {
                        sender_ssrc: 0x5566_7788,
                        media_ssrc: 0x1122_3344
                    }
                ));
            }
            other => panic!("expected Rtcp output, got {:?}", other),
        }

        let snap = engine
            .inspect_outbound_track(video_ssrc, Instant::now())
            .expect("outbound snapshot exists");
        assert_eq!(snap.sr_tx_count, 1);
        assert_eq!(snap.rr_rx_count, 1);
        assert_eq!(snap.nack_rx_count, 1);
        assert_eq!(snap.retransmitted_pkts, 2);
        assert_eq!(snap.pli_rx_count, 1);
        let rtt = snap.rtt_ms.expect("RFC 3550 RTT computed from LSR/DLSR");
        assert!(
            (rtt - 30.0).abs() < 1.0,
            "expected ~30ms RTT, got {rtt:.3}ms"
        );
    }
}
