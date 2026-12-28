//! One RTP/RTCP decoder for dedicated tracks and BUNDLE. Only the choice
//! of the target SSRC and the point of retransmission accounting differ.
use std::{collections::HashMap, time::Instant};

use rtp_formats::{
    codec::{red::unwrap_red_packet, rtx::wrap_rtx_packet},
    header::RtpHeader,
    packet::RtpTrivialPacket,
    rtcp::{
        RtcpPacket,
        compound_packet::{RtcpCompoundPacket, RtcpValidationMode},
        feedback::RtcpFeedbackPacket,
    },
};
use wire_codec::WireDecode;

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
        self,
        now: Instant,
        data: &[u8],
        rtcp_mode: RtcpValidationMode,
    ) -> RtpSessionResult<MuxedPacketOutput> {
        if is_rtcp_packet(data) {
            let (compound, feedback_events) = self.receive_rtcp_bytes(now, data, rtcp_mode)?;
            return Ok(MuxedPacketOutput::Rtcp {
                compound,
                feedback_events,
            });
        }
        Ok(match self.receive_rtp_bytes(now, data)? {
            Some(packet) => MuxedPacketOutput::Rtp(packet),
            None => MuxedPacketOutput::Incomplete,
        })
    }

    pub(crate) fn receive_rtcp_bytes(
        self,
        now: Instant,
        data: &[u8],
        rtcp_mode: RtcpValidationMode,
    ) -> RtpSessionResult<(RtcpCompoundPacket, Vec<RtpFeedbackEvent>)> {
        let compound = RtcpCompoundPacket::decode_exact_with_mode(data, rtcp_mode)?;
        let feedback_events = self.receive_rtcp(now, &compound);
        Ok((compound, feedback_events))
    }

    pub(crate) fn parse_rtp_bytes(data: &[u8]) -> RtpSessionResult<Option<RtpTrivialPacket>> {
        if RtpHeader::peek_header_len(data).is_none_or(|len| data.len() < len) {
            return Ok(None);
        }
        Ok(Some(RtpTrivialPacket::decode_exact(data)?))
    }

    pub(crate) fn receive_rtp_bytes(
        mut self,
        now: Instant,
        data: &[u8],
    ) -> RtpSessionResult<Option<RtpTrivialPacket>> {
        let Some(packet) = Self::parse_rtp_bytes(data)? else {
            return Ok(None);
        };
        match &mut self {
            Self::Single(track) => track.on_inbound_rtp_packet(now, &packet),
            Self::Muxed(tracks) => {
                if let Some(track) = tracks.get_mut(&packet.header.ssrc) {
                    track.receive_primary(now, &packet, data.len());
                }
            }
        }
        Ok(Some(packet))
    }

    pub(crate) fn receive_rtcp(
        mut self,
        now: Instant,
        compound: &RtcpCompoundPacket,
    ) -> Vec<RtpFeedbackEvent> {
        let mut feedback_events = Vec::new();
        for pkt in compound.packets() {
            match pkt {
                RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(nack)) => {
                    let lost_seqs = nack.lost_sequence_numbers();
                    let (retransmit_packets, is_rtx) = self
                        .sender(nack.media_ssrc)
                        .map(|track| track.retransmit(&lost_seqs))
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
    fn retransmit(&mut self, lost: &[u16]) -> (Vec<RtpTrivialPacket>, bool) {
        self.nack_rx_count = self.nack_rx_count.saturating_add(1);
        let packets = self.history.get_many(lost);
        let Some(rtx) = &mut self.outbound_rtx else {
            return (packets, false);
        };
        // Preserve the wire packet in history for RTCP and plain NACKs.
        // RFC 4588 RTX carries only the payload identified by its apt.
        let media_pt = self.payload_type;
        let wrapped = packets
            .into_iter()
            .filter_map(|packet| {
                let orig = if rtx.red_payload_type == Some(packet.header.payload_type()) {
                    let (primary, _) = unwrap_red_packet(&packet).ok()?;
                    if primary.header.payload_type() != media_pt? {
                        return None;
                    }
                    primary
                } else if media_pt.is_none_or(|pt| pt == packet.header.payload_type()) {
                    packet
                } else {
                    return None;
                };
                if orig.payload.is_empty() {
                    return None;
                }
                let seq = rtx.next_seq;
                rtx.next_seq = seq.wrapping_add(1);
                Some(wrap_rtx_packet(
                    &orig,
                    rtx.rtx_payload_type,
                    rtx.rtx_ssrc,
                    seq,
                ))
            })
            .collect();
        (wrapped, true)
    }

    pub(crate) fn receive_primary(
        &mut self,
        now: Instant,
        packet: &RtpTrivialPacket,
        bytes: usize,
    ) {
        self.rtcp_context.on_rtp_packet_received(packet, now);
        self.observe_primary_sequence(packet.header.sequence_number, now);
        self.rx_bytes.add_at(bytes as u64, now);
    }

    pub(crate) fn observe_primary_sequence(&mut self, sequence: u16, now: Instant) {
        self.loss_detector.on_packet_received_at(sequence, now);
    }

    /// The remote SSRC already accounts for loss. A local receiver only
    /// needs the report block and rate, without a second NACK stream.
    pub(crate) fn record_remote(&mut self, packet: &RtpTrivialPacket, now: Instant) {
        self.rtcp_context.on_rtp_packet_received(packet, now);
        self.rx_bytes.add_at(packet.encoded_len() as u64, now);
    }
}
