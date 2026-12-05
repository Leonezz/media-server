//! RFC 5761 `rtcp-mux` demultiplexing and Sans-IO multi-SSRC `RtpMuxedEngine`
//! for WebRTC BUNDLE / bidirectional AVPF feedback sessions.

use std::{collections::HashMap, io::Cursor, time::SystemTime};

use rtp_formats::{
    packet::RtpTrivialPacket,
    rtcp::{
        RtcpPacket,
        compound_packet::RtcpCompoundPacket,
        feedback::{RtcpFeedbackPacket, RtcpNackPacket, RtcpPliPacket, RtcpRembPacket},
    },
};
use utils::traits::reader::TryReadFrom;

use crate::{
    errors::RtpSessionResult, loss_detector::LossDetector, packet_history::PacketHistory,
    rtcp_context::RtcpContext, rtcp_observer::RtcpObserver, rtp_observer::RtpObserver,
};

/// RFC 5761 §4: distinguish RTCP from RTP on a muxed port.
///
/// For RTP/RTCP packets (first byte in `128..=191`), the second byte has value
/// in `192..=223` (payload types `64..=95` with marker bit set, covering RTCP
/// PT 200..=211) for RTCP packets.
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
            },
        );
    }

    pub fn remove_track(&mut self, ssrc: u32) -> bool {
        self.tracks.remove(&ssrc).is_some()
    }

    /// Record an outgoing RTP packet into the corresponding track's RTCP context and NACK history.
    pub fn on_outgoing_rtp(&mut self, packet: &RtpTrivialPacket, now: SystemTime) {
        if let Some(track) = self.tracks.get_mut(&packet.header.ssrc) {
            track.rtcp_context.on_rtp_packet_sent(packet, now);
            track.history.record(packet.clone());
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
                        let retransmit_packets = self
                            .tracks
                            .get(&nack.media_ssrc)
                            .map(|t| t.history.get_many(&lost_seqs))
                            .unwrap_or_default();
                        feedback_events.push(RtpFeedbackEvent::Nack {
                            sender_ssrc: nack.sender_ssrc,
                            media_ssrc: nack.media_ssrc,
                            lost_seqs,
                            retransmit_packets,
                        });
                    }
                    RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli)) => {
                        feedback_events.push(RtpFeedbackEvent::Pli {
                            sender_ssrc: pli.sender_ssrc,
                            media_ssrc: pli.media_ssrc,
                        });
                    }
                    RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Fir(fir)) => {
                        for entry in &fir.entries {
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
            }
            Ok(MuxedPacketOutput::Rtp(packet))
        }
    }

    /// Build a NACK packet for any currently missing sequence numbers on `media_ssrc`.
    pub fn build_nack(&self, sender_ssrc: u32, media_ssrc: u32) -> Option<RtcpNackPacket> {
        let track = self.tracks.get(&media_ssrc)?;
        let entries = track.loss_detector.pending_nacks();
        if entries.is_empty() {
            return None;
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtp_formats::{
        header::RtpHeaderBuilder,
        rtcp::{
            feedback::NackEntry, receiver_report::RtcpReceiverReport,
            sdes::RtcpSourceDescriptionPacket,
        },
    };
    use tokio_util::bytes::Bytes;
    use utils::traits::writer::WriteTo;

    #[test]
    fn test_rfc5761_demux() {
        // RTP packet with PT=96 (video)
        assert!(!is_rtcp_packet(&[0x80, 96]));
        // RTP packet with PT=111 (opus) + marker bit
        assert!(!is_rtcp_packet(&[0x80, 0x80 | 111]));
        // RTCP SR (200), RR (201), RTPFB (205), PSFB (206)
        assert!(is_rtcp_packet(&[0x80, 200]));
        assert!(is_rtcp_packet(&[0x80, 201]));
        assert!(is_rtcp_packet(&[0x81, 205]));
        assert!(is_rtcp_packet(&[0x81, 206]));
    }

    #[test]
    fn test_muxed_engine_nack_retransmit_and_pli() {
        let mut engine = RtpMuxedEngine::new();
        let video_ssrc = 0x1122_3344;
        let peer_ssrc = 0x5566_7788;
        engine.add_track(video_ssrc, 90_000, 1_000_000, Some("yams".into()), 64);

        let now = SystemTime::now();
        for seq in 10..=12u16 {
            let hdr = RtpHeaderBuilder::new()
                .payload_type(96)
                .sequence_number(seq)
                .ssrc(video_ssrc)
                .build();
            let pkt = RtpTrivialPacket::new(hdr, Bytes::from_static(&[0xAA, 0xBB]));
            engine.on_outgoing_rtp(&pkt, now);
        }

        // Build compound RTCP containing RR + SDES(CNAME) + NACK(10, 12) + PLI
        let mut rr_pkt = RtcpReceiverReport::builder().build().unwrap();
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

        let out = engine.on_incoming_packet(&bytes, now).unwrap();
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
                        assert_eq!(retransmit_packets[0].header.sequence_number, 10);
                        assert_eq!(retransmit_packets[1].header.sequence_number, 12);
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
    }
}
