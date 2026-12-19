//! Outbound packet ownership and completion. A queued packet is not a send receipt.
use super::{RtspServerEngine, RtspUdpDatagram};
use crate::errors::{RtspServerError, RtspServerResult};
use rtp_formats::{packet::RtpTrivialPacket, rtcp::RtcpPacket};
use rtp_session::rtcp_context::PreparedReport;
use rtsp_formats::{RtspMessage, interleaved::RtspInterleavedPacket};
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
        self.reserve_output(payload.len() + 4, is_rtcp)?;
        if self.tcp_completions.len() + self.udp_out.len()
            >= MAX_PACKETS - if is_rtcp { 0 } else { 32 }
        {
            return Err(RtspServerError::OutputLimit);
        }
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
            let packet = RtspUdpDatagram {
                generation: self.generation,
                track_index,
                is_rtcp,
                payload,
                completion,
                deadline: now + Duration::from_millis(250),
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
        result: std::io::Result<usize>,
    ) {
        if self.generation != packet.generation {
            return;
        }
        let sent = matches!(result,Ok(n) if n==packet.payload.len());
        if !sent {
            let reason = match &result {
                Ok(_) => "short",
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => "expired",
                Err(_) => "failed",
            };
            observability::counter!("yams_rtsp_udp_dropped_total","reason"=>reason).increment(1);
            if let Some(count) = self.udp_drops.record() {
                let track_index = packet.track_index;
                let bytes = packet.payload.len();
                let rtcp = packet.is_rtcp;
                match result {
                    Err(error) => log_failure!(
                        WARN,
                        "rtsp.udp_send",
                        &error,
                        error.diagnostic_or("rtsp.udp_io"),
                        "RTSP UDP packet dropped",
                        track_index = track_index,
                        rtcp = rtcp,
                        bytes = bytes,
                        count = count
                    ),
                    Ok(written) => tracing::warn!(
                        operation = "rtsp.udp_send",
                        code = "rtsp.udp_short",
                        track_index,
                        rtcp,
                        bytes,
                        written,
                        count,
                        "Incomplete RTSP UDP send"
                    ),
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
