//! One transport cursor owns the commit point of every outbound packet.
//! WireTap sees the plaintext at packetization. Only a completed interleaved
//! record or a successful whole datagram can update RTCP or NACK history.
use std::{collections::VecDeque, net::SocketAddr, time::Instant};

use client_utils::tap::{TapDir, TapEvent, TapTransportKind, TapUnitId, WireTap};
use rtp_adapter::engine::{RtpClockSample, RtpEgressTrackEngine};
use rtp_formats::packet::RtpTrivialPacket;
use rtp_session::rtcp_context::PreparedReport;
use rtsp_formats::{RtspMessage, interleaved::RtspInterleavedPacket};
use tokio_util::{
    bytes::{Buf, Bytes},
    codec::Encoder,
};

use super::{RtspClientEngine, RtspNegotiatedTransport, RtspUdpOutbound, millis_since};
use crate::errors::{RtspClientError, RtspClientResult};

// Normal publication stops after a single batch. These limits also cover
// repairs requested by the peer while a previous write is still blocked.
const MAX_QUEUED_BYTES: usize = 8 * 1024 * 1024;
const CONTROL_RESERVE: usize = 128 * 1024;
pub(super) const MAX_PACKETS: usize = 4096;
// RFC 2326 §10.12: "$", channel ID and the 16-bit payload length.
const INTERLEAVED_HEADER_LEN: usize = 4;

pub(super) enum Completion {
    Media {
        packet: RtpTrivialPacket,
        // The input timeline is sampled at packetization, independently of
        // transport delay. Install this mapping only with its first packet.
        clock: Option<(Instant, RtpClockSample)>,
        frame_end: bool,
    },
    Repair(RtpTrivialPacket),
    Report(Box<PreparedReport>),
}

#[derive(Default)]
pub(super) struct PacketQueue {
    tcp_written: u64,
    tcp: VecDeque<(u64, usize, Completion)>,
    udp: VecDeque<(RtspUdpOutbound, Completion)>,
    udp_bytes: usize,
}

impl RtspClientEngine {
    pub(super) fn check_output_budget(&self, extra: usize, control: bool) -> RtspClientResult<()> {
        let limit = if control {
            MAX_QUEUED_BYTES
        } else {
            MAX_QUEUED_BYTES - CONTROL_RESERVE
        };
        if self
            .out_buf
            .len()
            .saturating_add(self.packets.udp_bytes)
            .saturating_add(extra)
            > limit
        {
            return Err(RtspClientError::OutputLimit);
        }
        Ok(())
    }

    pub(super) fn enqueue_track_packet<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        completion: Completion,
        payload: Bytes,
        tap: &mut T,
    ) -> RtspClientResult<Option<TapUnitId>> {
        let is_rtcp = matches!(completion, Completion::Report(_));
        let track = &self.tracks[track_index];
        let wire_len = track.srtp.as_ref().map_or(payload.len(), |s| {
            s.outbound.protected_len(payload.len(), is_rtcp)
        });
        let interleaved = matches!(
            track.transport,
            RtspNegotiatedTransport::TcpInterleaved { .. }
        );
        if interleaved && wire_len > usize::from(u16::MAX) {
            return Err(
                rtsp_formats::errors::RtspMessageError::InvalidInterleavedDataLength(wire_len)
                    .into(),
            );
        }
        let reserved = if is_rtcp {
            0
        } else {
            RtpEgressTrackEngine::TRANSPORT_BATCH_PACKETS
        };
        if self.packets.tcp.len() + self.packets.udp.len() >= MAX_PACKETS - reserved {
            return Err(RtspClientError::OutputLimit);
        }
        self.check_output_budget(
            wire_len
                + if interleaved {
                    INTERLEAVED_HEADER_LEN
                } else {
                    0
                },
            is_rtcp,
        )?;
        let unit_id = if T::ENABLED {
            let id = self.tap_seq.next_unit_id();
            let transport = track.wire_transport(is_rtcp);
            let kind = match &completion {
                Completion::Media { packet, .. } | Completion::Repair(packet) => {
                    let hdr = &packet.header;
                    TapTransportKind::Rtp {
                        transport,
                        ssrc: hdr.ssrc,
                        payload_type: hdr.payload_type(),
                        seq: hdr.sequence_number,
                        timestamp: hdr.timestamp,
                        marker: hdr.marker,
                        is_rtx: false,
                    }
                }
                Completion::Report(_) => TapTransportKind::Rtcp { transport },
            };
            tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Tx,
                    kind,
                    payload: payload.clone(),
                },
            );
            Some(id)
        } else {
            None
        };
        let track = &mut self.tracks[track_index];
        let payload = if let Some(srtp) = &mut track.srtp {
            let protected = if is_rtcp {
                srtp.outbound.protect_rtcp(&payload)?
            } else {
                srtp.outbound.protect_rtp(&payload)?
            };
            Bytes::from(protected)
        } else {
            payload
        };
        let remote_addr = match track.transport {
            RtspNegotiatedTransport::TcpInterleaved {
                rtp_channel,
                rtcp_channel,
            } => {
                let channel_id = if is_rtcp { rtcp_channel } else { rtp_channel };
                let was_empty = self.out_buf.is_empty();
                self.codec.encode(
                    RtspMessage::Interleaved(RtspInterleavedPacket::try_new(channel_id, payload)?),
                    &mut self.out_buf,
                )?;
                if was_empty {
                    self.pending_write_since = Some(now);
                }
                // out_buf includes preceding control bytes and the full
                // interleaved header. Only crossing this end offset commits.
                let end = self.packets.tcp_written + self.out_buf.len() as u64;
                self.packets.tcp.push_back((end, track_index, completion));
                return Ok(unit_id);
            }
            RtspNegotiatedTransport::UdpUnicast {
                remote_rtp,
                remote_rtcp,
                ..
            } => {
                if is_rtcp {
                    remote_rtcp
                } else {
                    remote_rtp
                }
            }
            RtspNegotiatedTransport::UdpMulticast {
                group_ip,
                rtp_port,
                rtcp_port,
                ..
            } => SocketAddr::new(group_ip, if is_rtcp { rtcp_port } else { rtp_port }),
        };
        self.packets.udp_bytes += payload.len();
        self.packets.udp.push_back((
            RtspUdpOutbound {
                track_index,
                is_rtcp,
                remote_addr,
                payload,
            },
            completion,
        ));
        Ok(unit_id)
    }

    /// A zero-length acknowledgement must not extend the write deadline.
    pub fn on_outbound_written(&mut self, now: Instant, n: usize) {
        let consumed = n.min(self.out_buf.len());
        if consumed == 0 {
            return;
        }
        self.out_buf.advance(consumed);
        self.total_tx_bytes = self.total_tx_bytes.saturating_add(consumed as u64);
        self.packets.tcp_written += consumed as u64;
        while self
            .packets
            .tcp
            .front()
            .is_some_and(|(end, _, _)| *end <= self.packets.tcp_written)
        {
            let (_, index, completion) = self
                .packets
                .tcp
                .pop_front()
                .expect("checked packet boundary");
            self.commit_packet(index, now, completion);
        }
        if self.out_buf.is_empty() {
            self.packets.tcp_written = 0;
            self.pending_write_since = None;
        } else {
            self.pending_write_since = Some(now);
        }
    }

    pub fn pending_udp(&self) -> Option<&RtspUdpOutbound> {
        self.packets.udp.front().map(|(packet, _)| packet)
    }

    /// Commit only after the transport accepted the entire datagram.
    pub fn pop_outbound_udp(&mut self, now: Instant) -> Option<RtspUdpOutbound> {
        let (pkt, completion) = self.packets.udp.pop_front()?;
        self.packets.udp_bytes -= pkt.payload.len();
        if pkt.is_rtcp && !self.is_closing() {
            let progress = &mut self.tracks[pkt.track_index].progress;
            progress.udp_rtcp_sent = progress.udp_rtcp_sent.saturating_add(1);
            progress
                .first_udp_rtcp_sent_ms
                .get_or_insert_with(|| millis_since(self.anchor.mono, now));
        }
        self.total_tx_bytes = self.total_tx_bytes.saturating_add(pkt.payload.len() as u64);
        self.commit_packet(pkt.track_index, now, completion);
        Some(pkt)
    }

    pub fn has_pending_udp(&self) -> bool {
        !self.packets.udp.is_empty()
    }

    // There is no partial datagram to finish. A stop must not replay a
    // cancelled burst while draining the final RTCP BYE and TEARDOWN.
    pub(super) fn discard_udp(&mut self, now: Instant) {
        for (pkt, completion) in self.packets.udp.drain(..) {
            if let Completion::Report(report) = completion {
                let track = &mut self.tracks[pkt.track_index];
                track.report_pending = false;
                track.rtp_engine.finish_report(*report, now, false);
            }
        }
        self.packets.udp_bytes = 0;
    }

    fn commit_packet(&mut self, index: usize, now: Instant, completion: Completion) {
        let track = &mut self.tracks[index];
        match completion {
            Completion::Media {
                packet,
                clock,
                frame_end,
            } => {
                if let Some((sampled_at, anchor)) = clock {
                    debug_assert_eq!(anchor.ssrc, packet.header.ssrc);
                    let clock = self.sender_timeline.sample(
                        sampled_at,
                        anchor.pts_ns,
                        anchor.rtp_timestamp,
                    );
                    track.rtp_engine.set_sender_clock(clock);
                }
                track.rtp_engine.on_outbound_unicast_rtp(now, &packet);
                if frame_end {
                    self.frames_published = self.frames_published.saturating_add(1);
                }
            }
            Completion::Repair(packet) => track.rtp_engine.confirm_retransmission(now, &packet),
            Completion::Report(report) => {
                track.report_pending = false;
                track.rtp_engine.finish_report(*report, now, true);
                return;
            }
        }
        self.rtp_packets_sent = self.rtp_packets_sent.saturating_add(1);
    }
}
