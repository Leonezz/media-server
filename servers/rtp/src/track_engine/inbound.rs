//! One RTP/RTCP decoder for dedicated tracks and BUNDLE. Only the choice
//! of the target SSRC and the point of retransmission accounting differ.
use std::{collections::HashMap, time::Instant};

use rtp_formats::{
    codec::rtx::wrap_rtx_packet,
    header::RtpHeader,
    packet::RtpTrivialPacket,
    rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket, feedback::RtcpFeedbackPacket},
};
use wire_codec::{WireDecode, WireFrame};

use super::RtpTrackEngine;
use crate::{
    errors::RtpSessionResult,
    mux::{MuxedPacketOutput, RtpFeedbackEvent, is_rtcp_packet},
    rtcp_observer::RtcpObserver,
    rtp_observer::RtpObserver,
};

pub(crate) enum Tracks<'a> {
    Single(&'a mut RtpTrackEngine),
    Muxed(&'a mut HashMap<u32, RtpTrackEngine>),
}

impl Tracks<'_> {
    fn sender(&mut self, ssrc: u32) -> Option<&mut RtpTrackEngine> {
        match self {
            Self::Single(track) if track.local_ssrc() == ssrc => Some(track),
            Self::Single(_) => None,
            Self::Muxed(tracks) => tracks.get_mut(&ssrc),
        }
    }

    pub(crate) fn receive(
        mut self,
        now: Instant,
        data: &[u8],
    ) -> RtpSessionResult<MuxedPacketOutput> {
        if is_rtcp_packet(data) {
            let Some(len) = RtcpCompoundPacket::peek_frame_len(data)? else {
                return Ok(MuxedPacketOutput::Incomplete);
            };
            let Some(bytes) = data.get(..len) else {
                return Ok(MuxedPacketOutput::Incomplete);
            };
            let compound = RtcpCompoundPacket::decode_from_slice(bytes)?;
            let feedback_events = self.receive_rtcp(now, &compound);
            return Ok(MuxedPacketOutput::Rtcp {
                compound,
                feedback_events,
            });
        }
        if RtpHeader::peek_header_len(data).is_none_or(|len| data.len() < len) {
            return Ok(MuxedPacketOutput::Incomplete);
        }
        let packet = RtpTrivialPacket::decode_from_slice(data)?;
        match &mut self {
            Self::Single(track) => track.on_inbound_rtp_packet(now, &packet),
            Self::Muxed(tracks) => {
                if let Some(track) = tracks.get_mut(&packet.header.ssrc) {
                    track.receive_primary(now, &packet, data.len());
                }
            }
        }
        Ok(MuxedPacketOutput::Rtp(packet))
    }

    pub(crate) fn receive_rtcp(
        mut self,
        now: Instant,
        compound: &RtcpCompoundPacket,
    ) -> Vec<RtpFeedbackEvent> {
        let mut feedback_events = Vec::new();
        // Dedicated RTSP callers receive prepared retransmissions. WebRTC
        // confirms each send later via record_retransmitted/on_outgoing_rtx.
        let count_prepared = matches!(self, Self::Single(_));
        for pkt in compound.packets() {
            match pkt {
                RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(nack)) => {
                    let lost_seqs = nack.lost_sequence_numbers();
                    let (retransmit_packets, is_rtx) = self
                        .sender(nack.media_ssrc)
                        .map(|track| track.retransmit(&lost_seqs, count_prepared))
                        .unwrap_or_default();
                    feedback_events.push(RtpFeedbackEvent::Nack {
                        sender_ssrc: nack.sender_ssrc,
                        media_ssrc: nack.media_ssrc,
                        lost_seqs,
                        retransmit_packets,
                        is_rtx,
                    });
                }
                RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli)) => {
                    if let Some(track) = self.sender(pli.media_ssrc) {
                        track.pli_rx_count = track.pli_rx_count.saturating_add(1);
                    }
                    feedback_events.push(RtpFeedbackEvent::Pli {
                        sender_ssrc: pli.sender_ssrc,
                        media_ssrc: pli.media_ssrc,
                    });
                }
                RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Fir(fir)) => {
                    for entry in &fir.entries {
                        if let Some(track) = self.sender(entry.ssrc) {
                            track.fir_rx_count = track.fir_rx_count.saturating_add(1);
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

        match self {
            Self::Single(track) => track
                .rtcp_context
                .on_rtcp_compound_packet_received(compound, now),
            Self::Muxed(tracks) => {
                for track in tracks.values_mut() {
                    track
                        .rtcp_context
                        .on_rtcp_compound_packet_received(compound, now);
                }
            }
        }
        feedback_events
    }
}

impl RtpTrackEngine {
    fn retransmit(&mut self, lost: &[u16], count_prepared: bool) -> (Vec<RtpTrivialPacket>, bool) {
        self.nack_rx_count = self.nack_rx_count.saturating_add(1);
        let packets = self.history.get_many(lost);
        if count_prepared {
            self.record_retransmitted(packets.len() as u64);
        }
        let Some(rtx) = &mut self.outbound_rtx else {
            return (packets, false);
        };
        let wrapped = packets
            .iter()
            .map(|orig| {
                let seq = rtx.next_seq;
                rtx.next_seq = seq.wrapping_add(1);
                let packet = wrap_rtx_packet(orig, rtx.rtx_payload_type, rtx.rtx_ssrc, seq);
                if count_prepared {
                    rtx.record(packet.encoded_len() as u64);
                }
                packet
            })
            .collect();
        (wrapped, true)
    }

    pub(super) fn receive_primary(
        &mut self,
        now: Instant,
        packet: &RtpTrivialPacket,
        bytes: usize,
    ) {
        self.rtcp_context.on_rtp_packet_received(packet, now);
        self.loss_detector
            .on_packet_received(packet.header.sequence_number);
        self.rx_bytes.add_at(bytes as u64, now);
    }

    /// The remote SSRC already accounts for loss. A local receiver only
    /// needs the report block and rate, without a second NACK stream.
    pub(crate) fn record_remote(&mut self, packet: &RtpTrivialPacket, now: Instant) {
        self.rtcp_context.on_rtp_packet_received(packet, now);
        self.rx_bytes.add_at(packet.encoded_len() as u64, now);
    }
}
