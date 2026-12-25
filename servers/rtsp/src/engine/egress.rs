//! Outbound packet ownership and completion. A queued packet is not a send receipt.
use super::{RtspServerEngine, RtspUdpDatagram, RtspUdpSendOutcome};
use crate::{
    errors::{RtspServerError, RtspServerResult},
    obs::{RtspUdpDropReason, RtspUdpDropSample},
};
use rtp_formats::{packet::RtpTrivialPacket, rtcp::RtcpPacket};
use rtp_session::rtcp_context::PreparedReport;
use rtsp_formats::{RtspMessage, interleaved::RtspInterleavedPacket};
use sdp_formats::session::SDPMediaType;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use stream_center::gop::CodedVideoTiming;
use tokio_util::{
    bytes::{Buf, Bytes},
    codec::Encoder,
};
use wire_codec::WireEncode;
use yams_diagnostics::{Diagnostic, log_failure};

const MAX_QUEUED_BYTES: usize = 8 * 1024 * 1024;
const CONTROL_RESERVE: usize = 128 * 1024;
const MAX_PACKETS: usize = 4096;

#[derive(Debug)]
pub(super) enum Completion {
    Rtp {
        packet: RtpTrivialPacket,
        frame_end: Option<(Option<Instant>, Option<CodedVideoTiming>)>,
        failed: Arc<AtomicBool>,
    },
    Rtcp(PreparedReport),
    Retransmit(RtpTrivialPacket),
}

impl RtspServerEngine {
    pub(crate) fn can_buffer_batch(&self) -> bool {
        self.pending_outbound_len() < 512 * 1024
            && self.tcp_completions.len() + self.udp_out.len() <= MAX_PACKETS - 64
    }

    pub(super) fn available_rtp_packet_slots(&self) -> usize {
        (MAX_PACKETS - 32).saturating_sub(self.tcp_completions.len() + self.udp_out.len())
    }

    pub(super) fn can_buffer_rtp_packets(&self, packet_count: usize, bytes: usize) -> bool {
        self.can_buffer_batch()
            && self.available_rtp_packet_slots() >= packet_count
            && self.reserve_output(bytes, false).is_ok()
    }

    pub(super) fn reserve_output(&self, bytes: usize, control: bool) -> RtspServerResult<()> {
        let limit = if control {
            MAX_QUEUED_BYTES
        } else {
            MAX_QUEUED_BYTES - CONTROL_RESERVE
        };
        if self
            .out_buf
            .len()
            .saturating_add(self.udp_bytes)
            .saturating_add(bytes)
            > limit
        {
            return Err(RtspServerError::OutputLimit);
        }
        Ok(())
    }

    pub(super) fn enqueue_report(
        &mut self,
        index: usize,
        now: Instant,
        jitter: f64,
        extra: Vec<RtcpPacket>,
    ) -> RtspServerResult<()> {
        let report = self.tracks[index]
            .rtp_engine
            .prepare_report(now, jitter, extra)?;
        let bytes = report.packet.encode_to_bytes()?;
        self.enqueue_track_packet(index, now, bytes, Completion::Rtcp(report))?;
        self.tracks[index].report_pending = true;
        Ok(())
    }

    pub(super) fn enqueue_track_packet(
        &mut self,
        track_index: usize,
        now: Instant,
        payload: Bytes,
        completion: Completion,
    ) -> RtspServerResult<()> {
        let is_rtcp = matches!(completion, Completion::Rtcp(_));
        let wire_len = self.tracks[track_index]
            .srtp
            .as_ref()
            .map_or(payload.len(), |s| {
                s.outbound.protected_len(payload.len(), is_rtcp)
            });
        // Check queue byte and packet budgets using exact encrypted wire size before mutating SRTP state.
        self.reserve_output(wire_len + 4, is_rtcp)?;
        if self.tcp_completions.len() + self.udp_out.len()
            >= MAX_PACKETS - if is_rtcp { 0 } else { 32 }
        {
            return Err(RtspServerError::OutputLimit);
        }
        let payload = if let Some(ref mut srtp) = self.tracks[track_index].srtp {
            let protected = if is_rtcp {
                srtp.outbound.protect_rtcp(&payload)?
            } else {
                srtp.outbound.protect_rtp(&payload)?
            };
            Bytes::from(protected)
        } else {
            payload
        };
        if let Some((rtp, rtcp)) = self.tracks[track_index].interleaved {
            let id = if is_rtcp { rtcp } else { rtp };
            self.codec.encode(
                RtspMessage::Interleaved(RtspInterleavedPacket::try_new(id, payload)?),
                &mut self.out_buf,
            )?;
            let end = self.tcp_accepted + self.out_buf.len() as u64;
            self.tcp_completions
                .push_back((end, track_index, completion));
        } else {
            self.udp_bytes += payload.len();
            let enqueued_depth = if is_rtcp { 1 } else { self.udp_out.len() + 1 };
            let packet = RtspUdpDatagram {
                generation: self.generation,
                track_index,
                is_rtcp,
                payload,
                completion,
                deadline: now + Duration::from_millis(250),
                enqueued_at: now,
                enqueued_depth,
            };
            if is_rtcp {
                self.udp_out.push_front(packet)
            } else {
                self.udp_out.push_back(packet)
            }
        }
        Ok(())
    }

    pub fn on_outbound_written(&mut self, now: Instant, n: usize) {
        let n = n.min(self.out_buf.len());
        self.out_buf.advance(n);
        self.tcp_accepted += n as u64;
        while self
            .tcp_completions
            .front()
            .is_some_and(|(end, _, _)| *end <= self.tcp_accepted)
        {
            if let Some((_, index, completion)) = self.tcp_completions.pop_front() {
                self.finish(index, now, completion, true)
            }
        }
    }

    pub fn next_udp(&self) -> Option<&RtspUdpDatagram> {
        self.udp_out.front()
    }
    pub fn pop_outbound_udp(&mut self) -> Option<RtspUdpDatagram> {
        let packet = self.udp_out.pop_front()?;
        self.udp_bytes -= packet.payload.len();
        Some(packet)
    }
    pub fn finish_udp(
        &mut self,
        now: Instant,
        packet: RtspUdpDatagram,
        outcome: RtspUdpSendOutcome,
    ) {
        if self.generation != packet.generation {
            return;
        }
        let sent = matches!(outcome, RtspUdpSendOutcome::Sent(n) if n == packet.payload.len());
        if !sent {
            let reason = match &outcome {
                RtspUdpSendOutcome::Sent(_) => RtspUdpDropReason::Short,
                RtspUdpSendOutcome::QueueExpired => RtspUdpDropReason::QueueExpired,
                RtspUdpSendOutcome::SendTimedOut => RtspUdpDropReason::SendTimeout,
                RtspUdpSendOutcome::Io(_) => RtspUdpDropReason::Failed,
            };
            let reason_label = reason.as_str();
            let media_label = match self.tracks[packet.track_index].media_type {
                SDPMediaType::Video => "video",
                SDPMediaType::Audio => "audio",
                _ => "other",
            };
            let kind_label = if packet.is_rtcp { "rtcp" } else { "rtp" };
            observability::counter!(
                "yams_rtsp_udp_dropped_total",
                "reason" => reason_label,
                "media" => media_label,
                "kind" => kind_label
            )
            .increment(1);
            let (ssrc, sequence_number, rtp_timestamp) = match &packet.completion {
                Completion::Rtp { packet, .. } | Completion::Retransmit(packet) => (
                    Some(packet.header.ssrc),
                    Some(packet.header.sequence_number),
                    Some(packet.header.timestamp),
                ),
                Completion::Rtcp(_) => (None, None, None),
            };
            let queue_age_ms = now
                .saturating_duration_since(packet.enqueued_at)
                .as_millis() as u64;
            let queue_depth = self.udp_out.len() + 1;
            let enqueued_depth = packet.enqueued_depth;
            let sample = RtspUdpDropSample {
                reason,
                track_index: packet.track_index,
                is_rtcp: packet.is_rtcp,
                ssrc,
                sequence_number,
                rtp_timestamp,
                queue_age_ms,
                queue_depth,
                enqueued_depth,
            };
            let effective_session_id = self
                .obs_session_id
                .as_deref()
                .or(self.session_id.as_deref());
            let rtsp_session_id = self.session_id.as_deref();
            let sampled = self.tracks[packet.track_index]
                .udp_drop_samplers
                .record(packet.is_rtcp, reason);
            self.tracks[packet.track_index].track_obs.on_udp_drop(
                effective_session_id,
                rtsp_session_id,
                media_label,
                sample,
                sampled,
            );
            if let Some(count) = sampled {
                let session_id = effective_session_id.unwrap_or("-");
                let rtsp_session_id = rtsp_session_id.unwrap_or("-");
                let track_index = packet.track_index;
                let bytes = packet.payload.len();
                let rtcp = packet.is_rtcp;
                match outcome {
                    RtspUdpSendOutcome::Io(error) => log_failure!(
                        WARN,
                        "rtsp.udp_send",
                        &error,
                        error.diagnostic_or("rtsp.udp_io"),
                        "RTSP UDP packet dropped",
                        session_id = session_id,
                        rtsp_session_id = rtsp_session_id,
                        track_index = track_index,
                        media_type = media_label,
                        rtcp = rtcp,
                        reason = reason_label,
                        ssrc = ssrc,
                        seq = sequence_number,
                        rtp_ts = rtp_timestamp,
                        queue_age_ms = queue_age_ms,
                        queue_depth = queue_depth,
                        enqueued_depth = enqueued_depth,
                        bytes = bytes,
                        count = count
                    ),
                    RtspUdpSendOutcome::Sent(written) => tracing::warn!(
                        operation = "rtsp.udp_send",
                        code = "rtsp.udp_short",
                        session_id,
                        rtsp_session_id,
                        track_index,
                        media_type = media_label,
                        rtcp,
                        reason = reason_label,
                        ssrc,
                        seq = sequence_number,
                        rtp_ts = rtp_timestamp,
                        queue_age_ms,
                        queue_depth,
                        enqueued_depth,
                        bytes,
                        written,
                        count,
                        "Incomplete RTSP UDP send"
                    ),
                    RtspUdpSendOutcome::QueueExpired | RtspUdpSendOutcome::SendTimedOut => {
                        let code = if matches!(outcome, RtspUdpSendOutcome::QueueExpired) {
                            "rtsp.udp_queue_expired"
                        } else {
                            "rtsp.udp_send_timeout"
                        };
                        tracing::warn!(
                            operation = "rtsp.udp_send",
                            code,
                            session_id,
                            rtsp_session_id,
                            track_index,
                            media_type = media_label,
                            rtcp,
                            reason = reason_label,
                            ssrc,
                            seq = sequence_number,
                            rtp_ts = rtp_timestamp,
                            queue_age_ms,
                            queue_depth,
                            enqueued_depth,
                            bytes,
                            count,
                            "RTSP UDP packet expired"
                        );
                    }
                }
            }
        }
        self.finish(packet.track_index, now, packet.completion, sent);
    }

    fn finish(&mut self, index: usize, now: Instant, completion: Completion, sent: bool) {
        let track = &mut self.tracks[index];
        match completion {
            Completion::Rtp {
                packet,
                failed,
                frame_end,
            } => {
                if !sent {
                    failed.store(true, Ordering::Relaxed);
                    return;
                }
                track.rtp_engine.on_outbound_rtp(now, &packet);
                if let Some((ingested, video)) = frame_end
                    && !failed.load(Ordering::Relaxed)
                {
                    track.track_obs.on_egress_frame_sent(
                        now,
                        ingested,
                        video,
                        &mut track.video_progress,
                    );
                }
                track.sync_obs(now, false);
            }
            Completion::Rtcp(report) => {
                track.report_pending = false;
                track.rtp_engine.finish_report(report, now, sent);
                track.sync_obs(now, true);
            }
            Completion::Retransmit(packet) => {
                if sent {
                    track.rtp_engine.confirm_retransmission(now, &packet);
                }
            }
        }
    }
}
