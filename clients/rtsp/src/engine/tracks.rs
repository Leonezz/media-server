use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
    time::Instant,
};

use client_utils::{
    rtp::{RtpReceiveTap, frame_lineage},
    sink::{RtpPlayout, RtpPlayoutMedia, RtpPlayoutTrack, SequencedMediaFrame},
    tap::{
        RtpWireTransport, TapDir, TapEvent, TapQosEvent, TapSequencer, TapTransportKind, TapUnitId,
        WireTap,
    },
};
use media_core::MediaFrame;
use rtp_adapter::engine::{RtpEgressTrackEngine, RtpIngestOutput, RtpIngestTrackEngine};
use rtp_formats::{
    packet::{RtpTrivialPacket, sequencer::PacketOrigins},
    rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket, feedback::RtcpFeedbackPacket},
};
use rtp_session::{
    mux::RtpFeedbackEvent,
    srtp::{SrtpContextPair, SrtpProfile},
    track_engine::RtpTrackEngine,
};
use rtsp_formats::{header::transport::TransportHeader, response::RtspResponse};
use sdp_formats::session::SDPMediaType;
use smallvec::SmallVec;
use tokio_util::bytes::Bytes;
use wire_codec::WireEncode;
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure, reason};

use super::{
    DialogRole, RtspClientEngine, RtspClientEvent, RtspClientPhase, RtspNegotiatedTransport,
    RtspSrtpPolicy, RtspTrackProgress, RtspTrackReport, egress::Completion, millis_since,
};
use crate::{
    errors::{RtspClientError, RtspClientResult},
    sdp::RtspTrackDescriptor,
};

// RtpPlayout translates clocks and releases a FIFO prefix. A paired
// VVC session then interleaves by translated DTS. Keep the wire origins
// attached to the AU. The FIFO's private arrival index never consumes
// a public sequence number. Explicit cancellation drops pending entries.
#[derive(Default)]
pub(super) struct PairedPlayout {
    waiting: VecDeque<(u64, Option<PacketOrigins>)>,
    arrival: u64,
    queued: [usize; 2],
}

impl PairedPlayout {
    fn has_queued(&self, video: bool) -> bool {
        self.queued[usize::from(video)] != 0
    }

    fn enqueue(&mut self, origins: Option<PacketOrigins>) -> u64 {
        let ordinal = self.arrival;
        self.arrival += 1;
        self.waiting.push_back((ordinal, origins));
        ordinal
    }

    fn emit<'a, T: WireTap>(
        &'a mut self,
        now: Instant,
        tap: &'a mut T,
        sequence: &'a mut TapSequencer,
        received: &'a mut u64,
        events: &'a mut VecDeque<RtspClientEvent>,
    ) -> impl FnMut(Instant, MediaFrame, Option<PacketOrigins>) + 'a {
        move |received_at, frame, origins| {
            self.queued[usize::from(frame.is_video())] -= 1;
            let frame_seq = sequence.next_frame_seq();
            if T::ENABLED
                && let Some(origins) = origins
            {
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        frame_seq,
                        source: None,
                        units: origins.units().iter().copied().map(TapUnitId).collect(),
                        missing_fragments: 0,
                        is_keyframe: frame.is_video_key_frame(),
                    }),
                );
            }
            *received = received.saturating_add(1);
            events.push_back(RtspClientEvent::MediaFrame(SequencedMediaFrame {
                frame_seq,
                received_at,
                frame,
            }));
        }
    }
}

enum ClientTrackPipeline {
    Ingest(Box<RtpIngestTrackEngine>),
    Egress(RtpEgressTrackEngine),
}

/// The packetizer owns the remaining payload. Keep just the frame metadata
/// here so a multi-batch sample produces a single lineage event.
pub(super) struct PendingSample {
    track: usize,
    is_keyframe: bool,
    units: SmallVec<[TapUnitId; 4]>,
}

pub(super) struct ClientTrackState {
    descriptor: RtspTrackDescriptor,
    pub(super) transport: RtspNegotiatedTransport,
    pub(super) rtp_engine: RtpTrackEngine,
    pub(super) srtp: Option<SrtpContextPair>,
    pub(super) srtp_profile: Option<SrtpProfile>,
    drops: rtp_session::errors::PacketDrops,
    pub(super) progress: RtspTrackProgress,
    pub(super) report_pending: bool,
    pli_requested_at: Option<Instant>,
    pipeline: ClientTrackPipeline,
    remote_ssrc: Option<u32>,
    lineage: RtpReceiveTap,
    // Bind feedback on admission, change decoder references only once the
    // preceding source has delivered every ordered picture.
    video_source_changed: bool,
}

impl ClientTrackState {
    fn malformed(
        &mut self,
        track_index: usize,
        rtcp: bool,
        bytes: usize,
        error: &rtp_session::errors::RtpSessionError,
    ) {
        if let Some(count) = self.drops.record(rtcp) {
            yams_diagnostics::log_failure!(
                DEBUG,
                "rtp.decode",
                error,
                yams_diagnostics::Diagnostic::diagnostic_or(error, "rtp.malformed"),
                "Discarding malformed RTSP client track packet",
                track_index = track_index,
                rtcp = rtcp,
                bytes = bytes,
                count = count
            );
        }
    }

    // SETUP may omit the sender SSRC. Retain one request without arming
    // a timer until an accepted packet supplies its target.
    fn pli_due(&self) -> Option<Instant> {
        self.remote_ssrc.and(self.pli_requested_at)
    }

    pub(super) fn deadline(&self, poll_ingest: bool) -> Option<Instant> {
        let report = (!self.report_pending).then(|| {
            self.pli_due()
                .unwrap_or_else(|| self.rtp_engine.poll_timeout())
        });
        let ingest = match &self.pipeline {
            ClientTrackPipeline::Ingest(ingest) if poll_ingest => ingest.poll_timeout(),
            _ => None,
        };
        report.into_iter().chain(ingest).min()
    }

    pub(super) fn wire_transport(&self, is_rtcp: bool) -> RtpWireTransport {
        match self.transport {
            RtspNegotiatedTransport::TcpInterleaved {
                rtp_channel,
                rtcp_channel,
            } => RtpWireTransport::TcpInterleaved {
                channel: if is_rtcp { rtcp_channel } else { rtp_channel },
            },
            RtspNegotiatedTransport::UdpUnicast {
                local_rtp,
                local_rtcp,
                remote_rtp,
                remote_rtcp,
            } => {
                if is_rtcp {
                    RtpWireTransport::Udp {
                        local: local_rtcp,
                        remote: remote_rtcp,
                    }
                } else {
                    RtpWireTransport::Udp {
                        local: local_rtp,
                        remote: remote_rtp,
                    }
                }
            }
            RtspNegotiatedTransport::UdpMulticast {
                group_ip,
                rtp_port,
                rtcp_port,
                ..
            } => {
                let port = if is_rtcp { rtcp_port } else { rtp_port };
                let addr = SocketAddr::new(group_ip, port);
                RtpWireTransport::Udp {
                    local: addr,
                    remote: addr,
                }
            }
        }
    }
}

/// Already unprotected and decoded. Commit feedback and source departure
/// together, after the media which preceded this compound packet.
pub(crate) struct ReceivedControl {
    track_index: usize,
    compound: RtcpCompoundPacket,
}

impl ReceivedControl {
    pub(crate) fn has_bye(&self) -> bool {
        self.compound
            .packets()
            .iter()
            .any(|p| matches!(p, RtcpPacket::Bye(_)))
    }
}

impl RtspClientEngine {
    pub fn track_reports(&self) -> Vec<RtspTrackReport> {
        self.tracks
            .iter()
            .map(|track| RtspTrackReport {
                udp_receive_buffer_bytes: None,
                transport: track.transport.clone(),
                media_type: track.descriptor.media_type.clone(),
                payload_type: track.descriptor.rtpmap.payload_type,
                progress: track.progress,
            })
            .collect()
    }

    pub(crate) fn has_accepted_rtp(&self) -> bool {
        self.tracks
            .iter()
            .any(|track| track.progress.rtp_packets_accepted != 0)
    }

    /// RFC 3550 §6.2 permits zero initial RTCP delay for unicast. Only
    /// after explicit RTCP-mux confirmation, send a real RR + SDES on the
    /// media socket before PLAY so the first GOP and SR use the same tuple.
    pub(super) fn queue_initial_receiver_report<T: WireTap>(
        &mut self,
        now: Instant,
        index: usize,
        tap: &mut T,
    ) -> RtspClientResult<bool> {
        if !self.tracks[index].transport.rtcp_mux() {
            return Ok(false);
        }
        self.queue_report(now, index, 1.0, Vec::new(), tap)?;
        Ok(true)
    }

    fn queue_report<T: WireTap>(
        &mut self,
        now: Instant,
        index: usize,
        jitter: f64,
        extra: Vec<RtcpPacket>,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let report = self.tracks[index]
            .rtp_engine
            .prepare_report(now, jitter, extra)?;
        let raw = report.packet.encode_to_bytes()?;
        self.enqueue_track_packet(now, index, Completion::Report(Box::new(report)), raw, tap)?;
        self.tracks[index].report_pending = true;
        Ok(())
    }

    pub(super) fn start_playout(&mut self) {
        // RFC 6051 §2.1 permits immediate SRs on unicast. Do not hold older
        // senders for a regular RFC 3550 reporting interval (several seconds).
        const SYNC_WAIT: std::time::Duration = std::time::Duration::from_millis(250);
        let [first, second] = self.tracks.as_slice() else {
            return;
        };
        let (audio, video) = match (&first.descriptor.media_type, &second.descriptor.media_type) {
            (SDPMediaType::Audio, SDPMediaType::Video) => (first, second),
            (SDPMediaType::Video, SDPMediaType::Audio) => (second, first),
            _ => return,
        };
        let clock = |track: &ClientTrackState| {
            RtpPlayoutTrack::new(track.remote_ssrc, track.descriptor.rtpmap.clock_rate)
        };
        self.playout = RtpPlayout::across_sessions(clock(audio), clock(video), SYNC_WAIT);
    }

    pub(super) fn poll_tracks<T: WireTap>(
        &mut self,
        now: Instant,
        rtcp_jitter_factor: f64,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        for idx in 0..self.tracks.len() {
            // A ready AU can satisfy deferred feedback before we seal the report.
            self.poll_ingest_track(now, idx, tap)?;
            if !self.tracks[idx].report_pending {
                if self.tracks[idx].pli_due().is_some() {
                    self.queue_pli(now, idx, rtcp_jitter_factor, tap)?;
                } else if now >= self.tracks[idx].rtp_engine.poll_timeout() {
                    self.queue_report(now, idx, rtcp_jitter_factor, Vec::new(), tap)?;
                }
            }
        }

        if self.read_idle_since.is_some() {
            self.interleave.expire(
                now,
                self.paired.emit(
                    now,
                    tap,
                    &mut self.tap_seq,
                    &mut self.frames_received,
                    &mut self.events,
                ),
            );
        }
        Ok(())
    }

    /// An already ordered suffix belongs to its current source. Do not
    /// dequeue another source before resuming it, or wait for an open gap.
    pub(crate) fn pending_ingest(&self) -> Option<usize> {
        if self.is_closing() {
            return None;
        }
        self.tracks.iter().position(|track| {
            matches!(&track.pipeline, ClientTrackPipeline::Ingest(ingest) if ingest.has_pending_batch())
        })
    }

    // Sink capacity releases already ordered batches. A gap watchdog must
    // still yield to that track's buffered input until step consumes it,
    // even if another track's batch is what prevented the read.
    pub(super) fn can_poll_ingest(&self, idx: usize) -> bool {
        let ClientTrackPipeline::Ingest(ingest) = &self.tracks[idx].pipeline else {
            return false;
        };
        if ingest.has_pending_batch() {
            return self.read_idle_since.is_some();
        }
        self.buffered_rtp_tails
            .get(idx)
            .copied()
            .flatten()
            .is_none_or(|tail| self.in_buf.len() <= tail)
    }

    pub(crate) fn poll_ingest_track<T: WireTap>(
        &mut self,
        now: Instant,
        idx: usize,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        if self.can_poll_ingest(idx)
            && let ClientTrackPipeline::Ingest(ingest) = &mut self.tracks[idx].pipeline
        {
            let out = match ingest.resume_batch(now) {
                Some(batch) => batch,
                None => ingest.poll_watchdog(now)?,
            };
            self.handle_ingest_output(now, idx, out, tap);
        }
        Ok(())
    }

    /// Drain one batch after the last datagram at a clean EOF. Return true
    /// once all tracks have finished so delivery can close after their events.
    pub(crate) fn finish_ingest<T: WireTap>(&mut self, now: Instant, tap: &mut T) -> bool {
        let mut finished = true;
        for idx in 0..self.tracks.len() {
            if let ClientTrackPipeline::Ingest(ingest) = &mut self.tracks[idx].pipeline {
                let out = ingest.finish();
                finished &= !out.more;
                self.handle_ingest_output(now, idx, out, tap);
            }
        }
        if finished {
            self.finish_playout(now, tap);
        }
        finished
    }

    pub(super) fn send_bye<T: WireTap>(&mut self, now: Instant, tap: &mut T) {
        for idx in 0..self.tracks.len() {
            if let Err(error) = self.enqueue_bye(now, idx, tap) {
                log_failure!(
                    WARN,
                    "rtsp.bye",
                    &error,
                    reason!("rtsp.bye_failed"),
                    "Could not queue RTCP BYE during teardown",
                    track_index = idx
                );
            }
        }
    }

    fn enqueue_bye<T: WireTap>(
        &mut self,
        now: Instant,
        idx: usize,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let bye = self.tracks[idx]
            .rtp_engine
            .prepare_bye(now, Some("client teardown".to_owned()))
            .ctx(RtspClientError::Bye, |e| {
                frame!("rtcp.build_bye").with_reason(e.diagnostic())
            })?;
        let raw = bye
            .packet
            .encode_to_bytes()
            .ctx(RtspClientError::Bye, |e| {
                frame!("rtcp.encode_bye").with_reason(e.diagnostic())
            })?;
        self.enqueue_track_packet(now, idx, Completion::Report(Box::new(bye)), raw, tap)
            .at(RtspClientError::Bye)?;
        self.tracks[idx].report_pending = true;
        Ok(())
    }

    /// Process an inbound UDP RTP or RTCP datagram received on `track_index`.
    pub fn handle_udp_datagram<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        is_rtcp: bool,
        data: &[u8],
        tap: &mut T,
    ) -> RtspClientResult<()> {
        if let Some(packet) = self.receive_udp_datagram(now, track_index, is_rtcp, data, tap)? {
            self.commit_control(now, packet, tap)?;
        }
        Ok(())
    }

    pub(crate) fn receive_udp_datagram<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        is_rtcp: bool,
        data: &[u8],
        tap: &mut T,
    ) -> RtspClientResult<Option<ReceivedControl>> {
        if self.is_closing() {
            return Ok(None);
        }
        let Some(track) = self.tracks.get_mut(track_index) else {
            return Ok(None);
        };
        // RFC 5761 §4 classification precedes SRTP/SRTCP unprotection.
        let is_rtcp = if track.transport.rtcp_mux() {
            rtp_session::mux::is_rtcp_packet(data)
        } else {
            is_rtcp
        };
        let progress = &mut track.progress;
        progress
            .first_datagram_ms
            .get_or_insert_with(|| millis_since(self.anchor.mono, now));
        let count = if is_rtcp {
            &mut progress.udp_rtcp_datagrams
        } else {
            &mut progress.udp_rtp_datagrams
        };
        *count = count.saturating_add(1);
        if data.is_empty() {
            return Ok(None);
        }
        self.resume_read_idle(now);
        self.total_rx_bytes = self.total_rx_bytes.saturating_add(data.len() as u64);
        let payload = Bytes::copy_from_slice(data);
        self.receive_track_packet(now, track_index, is_rtcp, payload, tap)
    }

    /// Live recovery can lag behind reception while the first audio/video
    /// pair waits for clock synchronization. Explicit requests are independent.
    pub(crate) fn request_recovery_keyframe<T: WireTap>(
        &mut self,
        now: Instant,
        rtcp_jitter_factor: f64,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        if self.playout.has_pending_video_keyframe() {
            return Ok(());
        }
        self.request_keyframe(now, rtcp_jitter_factor, tap)
    }

    /// Request one RTCP `PLI` on each active inbound `Play` video track.
    /// Defer until the target SSRC is known and any prior report has completed.
    pub fn request_keyframe<T: WireTap>(
        &mut self,
        now: Instant,
        rtcp_jitter_factor: f64,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        if self.is_closing() {
            return Ok(());
        }
        for idx in 0..self.tracks.len() {
            if !matches!(self.tracks[idx].pipeline, ClientTrackPipeline::Ingest(_))
                || !matches!(self.tracks[idx].descriptor.media_type, SDPMediaType::Video)
            {
                continue;
            }
            self.queue_pli(now, idx, rtcp_jitter_factor, tap)?;
        }
        Ok(())
    }

    fn queue_pli<T: WireTap>(
        &mut self,
        now: Instant,
        idx: usize,
        jitter: f64,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let track = &mut self.tracks[idx];
        let Some(remote_ssrc) = track.remote_ssrc.filter(|_| !track.report_pending) else {
            track.pli_requested_at.get_or_insert(now);
            return Ok(());
        };
        let pli = rtp_formats::rtcp::feedback::RtcpPliPacket::new(
            track.rtp_engine.local_ssrc(),
            remote_ssrc,
        );
        self.queue_report(
            now,
            idx,
            jitter,
            vec![RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli))],
            tap,
        )?;
        self.tracks[idx].pli_requested_at = None;
        if T::ENABLED {
            tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::Feedback {
                    kind: "PLI",
                    direction: TapDir::Tx,
                    detail: format!("media_ssrc={remote_ssrc:#010x}"),
                }),
            );
        }
        Ok(())
    }

    /// Accept one frame and hand off at most one RTP batch. While
    /// [`Self::has_pending_sample`] is true, drain the transport and call
    /// [`Self::resume_egress`] before submitting the next frame.
    pub fn push_media_frame<T: WireTap>(
        &mut self,
        now: Instant,
        frame: MediaFrame,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        if self.phase != RtspClientPhase::Recording {
            return Err(RtspClientError::Protocol(format!(
                "cannot push media frame while in phase {:?}",
                self.phase
            )));
        }

        if self.has_pending_sample() {
            return Err(rtp_adapter::errors::RtpAdapterError::PendingSample.into());
        }
        let is_video = frame.is_video();
        let is_audio = frame.is_audio();
        if !is_video && !is_audio {
            return Ok(());
        }

        let Some(track_idx) = self.tracks.iter().position(|t| {
            matches!(t.pipeline, ClientTrackPipeline::Egress(_))
                && ((is_video && matches!(t.descriptor.media_type, SDPMediaType::Video))
                    || (is_audio && matches!(t.descriptor.media_type, SDPMediaType::Audio)))
        }) else {
            return Err(RtspClientError::UnannouncedTrack {
                codec: frame.get_codec_name(),
                configuration: frame.is_sequence_header(),
            });
        };

        let is_keyframe = frame.is_video_key_frame();
        let ClientTrackPipeline::Egress(egress) = &mut self.tracks[track_idx].pipeline else {
            unreachable!("only egress tracks match a publication");
        };
        egress.begin_frame(frame)?;
        if egress.has_pending() {
            self.pending_sample = Some(PendingSample {
                track: track_idx,
                is_keyframe,
                units: SmallVec::new(),
            });
            self.resume_egress(now, tap)?;
        }
        Ok(())
    }

    /// A configuration-only frame leaves no RTP packet or continuation.
    pub fn has_pending_sample(&self) -> bool {
        self.pending_sample.is_some()
    }

    /// Do not append another burst behind a partial TCP write or an unsent
    /// datagram. RTSP control messages and RTCP can still be queued.
    pub fn can_resume_egress(&self) -> bool {
        self.is_recording()
            && self.has_pending_sample()
            && !self.has_pending_outbound()
            && !self.has_pending_udp()
    }

    pub(super) fn cancel_pending_sample(&mut self) {
        if let Some(sample) = self.pending_sample.take()
            && let ClientTrackPipeline::Egress(egress) = &mut self.tracks[sample.track].pipeline
        {
            egress.cancel_pending();
        }
    }

    /// Continue a partially submitted access unit without re-packetizing it.
    pub fn resume_egress<T: WireTap>(&mut self, now: Instant, tap: &mut T) -> RtspClientResult<()> {
        if !self.can_resume_egress() {
            return Ok(());
        }
        let mut sample = self.pending_sample.take().expect("pending publication");
        let track_idx = sample.track;
        let ClientTrackPipeline::Egress(egress) = &mut self.tracks[track_idx].pipeline else {
            unreachable!("only egress tracks own a pending sample");
        };
        let batch = egress.take_transport_batch()?;
        let more = egress.has_pending();
        let count = batch.packets.len();
        let mut clock = batch.clock.map(|sample| (now, sample));
        for (i, packet) in batch.packets.into_iter().enumerate() {
            let raw = packet.encode_to_bytes()?;
            let completion = Completion::Media {
                packet,
                clock: clock.take(),
                frame_end: !more && i + 1 == count,
            };
            let unit_id = self.enqueue_track_packet(now, track_idx, completion, raw, tap)?;
            if T::ENABLED
                && let Some(id) = unit_id
            {
                sample.units.push(id);
            }
        }
        if more {
            self.pending_sample = Some(sample);
            return Ok(());
        }
        // WireTap records plaintext packetization and frame lineage, not
        // the receipt for an eventual sent frame.
        if T::ENABLED && !sample.units.is_empty() {
            let frame_seq = self.tap_seq.next_frame_seq();
            tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    source: None,
                    frame_seq,
                    units: sample.units,
                    missing_fragments: 0,
                    is_keyframe: sample.is_keyframe,
                }),
            );
        }
        Ok(())
    }

    pub(super) fn commit_track_setup<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        response: &RtspResponse,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let presentation = self
            .presentation
            .as_ref()
            .ok_or(RtspClientError::NoSupportedMediaTracks)?;
        let descriptor = presentation
            .tracks
            .get(track_index)
            .cloned()
            .ok_or_else(|| {
                RtspClientError::Protocol(format!("missing track descriptor {track_index}"))
            })?;

        let server_th = response.headers().transport().ok_or_else(|| {
            RtspClientError::Protocol("SETUP 200 OK missing valid Transport header".to_owned())
        })?;

        let negotiated_tcp = match server_th.profile {
            Some(p) => p.is_tcp(),
            None => !self.offer_udp,
        };

        let multicast = matches!(
            server_th.cast,
            Some(rtsp_formats::header::transport::TransportCast::Multicast)
        );
        if negotiated_tcp == self.offer_udp
            || multicast != (self.config.transport == super::RtspTransportPreference::UdpMulticast)
            || (server_th.rtcp_mux && (negotiated_tcp || multicast))
        {
            return Err(RtspClientError::UnsupportedTransport {
                method: "SETUP",
                detail: "response selected a transport that was not offered".to_owned(),
            });
        }

        let negotiated_transport = if negotiated_tcp {
            let default_rtp = (track_index as u8).saturating_mul(2);
            let (rtp_ch, rtcp_ch) = server_th
                .interleaved
                .unwrap_or((default_rtp, default_rtp.saturating_add(1)));
            self.interleaved_channels
                .insert(rtp_ch, (self.tracks.len(), false));
            if rtcp_ch != rtp_ch {
                self.interleaved_channels
                    .insert(rtcp_ch, (self.tracks.len(), true));
            }
            RtspNegotiatedTransport::TcpInterleaved {
                rtp_channel: rtp_ch,
                rtcp_channel: rtcp_ch,
            }
        } else if multicast {
            let group_ip = server_th.multicast_destination_ip()?.ok_or_else(|| {
                RtspClientError::Protocol(
                    "multicast SETUP 200 OK missing destination address".to_owned(),
                )
            })?;
            let (rtp_port, rtcp_port) = server_th.validate_multicast_ports()?;
            RtspNegotiatedTransport::UdpMulticast {
                group_ip,
                rtp_port,
                rtcp_port,
                ttl: server_th.ttl,
            }
        } else {
            let offer = self
                .staged_udp_ports
                .get(&track_index)
                .copied()
                .ok_or_else(|| {
                    RtspClientError::Protocol("SETUP response has no bound UDP ports".to_owned())
                })?;
            let mux = server_th.rtcp_mux;
            let resolve = |ports| server_th.unicast_ports(ports, response.version());
            let client_ports = server_th.client_port.map(resolve).transpose()?;
            if (mux
                && (!offer.rtcp_mux
                    || !server_th.src_addr.is_empty()
                    || !server_th.dest_addr.is_empty()))
                || client_ports.is_some_and(|(rtp, rtcp)| {
                    rtp != offer.rtp.port() || (rtcp != offer.rtcp.port() && !(mux && rtcp == rtp))
                })
            {
                return Err(RtspClientError::Protocol(
                    "SETUP response does not match the offered UDP ports or RTCP-mux".to_owned(),
                ));
            }
            let (srv_rtp_port, srv_rtcp_port) = server_th
                .server_port
                .map(resolve)
                .transpose()?
                .ok_or_else(|| {
                    RtspClientError::Protocol(
                        "UDP SETUP 200 OK missing server_port parameter in Transport header"
                            .to_owned(),
                    )
                })?;
            if srv_rtp_port == 0 || srv_rtcp_port == 0 || mux != (srv_rtp_port == srv_rtcp_port) {
                return Err(RtspClientError::Protocol(
                    "SETUP server_port does not match the RTCP-mux agreement".to_owned(),
                ));
            }
            let remote_ip = resolve_server_media_ip(&server_th, self.peer_ip);
            RtspNegotiatedTransport::UdpUnicast {
                local_rtp: offer.rtp,
                local_rtcp: if mux { offer.rtp } else { offer.rtcp },
                remote_rtp: SocketAddr::new(remote_ip, srv_rtp_port),
                remote_rtcp: SocketAddr::new(remote_ip, srv_rtcp_port),
            }
        };

        let remote_ssrc = server_th.ssrc_list.first().copied();
        let mut local_ssrc = self.config.base_local_ssrc.wrapping_add(track_index as u32);
        // Avoid colliding with SSRCs advertised by the remote SDP (`a=ssrc:`),
        // the `SETUP` `Transport` header, or another local track in this session.
        while descriptor.remote_ssrcs.contains(&local_ssrc)
            || server_th.ssrc_list.contains(&local_ssrc)
            || self
                .tracks
                .iter()
                .any(|t| t.rtp_engine.local_ssrc() == local_ssrc)
        {
            local_ssrc = local_ssrc.wrapping_add(1);
        }

        let requested_srtp = self
            .staged_srtp_requests
            .remove(&track_index)
            .unwrap_or(false);
        let negotiated_savp = server_th.profile.is_some_and(|p| p.is_savp());
        let (srtp, srtp_profile) = if requested_srtp && negotiated_savp {
            let crypto = descriptor.crypto.as_ref().ok_or_else(|| {
                RtspClientError::UnsupportedTransport {
                    method: "SETUP",
                    detail: "missing SDES key material for negotiated SAVP track".to_owned(),
                }
            })?;
            let profile = SrtpProfile::from_sdes_suite(&crypto.suite).ok_or_else(|| {
                RtspClientError::UnsupportedTransport {
                    method: "SETUP",
                    detail: "unsupported SDES SRTP suite".to_owned(),
                }
            })?;
            let pair = SrtpContextPair::from_sdes_master_with_local_ssrc(
                profile,
                &crypto.key_salt,
                local_ssrc,
            )?;
            (Some(pair), Some(profile))
        } else if requested_srtp && self.config.srtp == RtspSrtpPolicy::Required {
            return Err(RtspClientError::UnsupportedTransport {
                method: "SETUP",
                detail: "server downgraded required SRTP track to plaintext transport".to_owned(),
            });
        } else {
            (None, None)
        };

        let mtu = self.config.media_mtu(srtp_profile);
        let pipeline = match self.role {
            DialogRole::Play => {
                let mut ingest = RtpIngestTrackEngine::from_sdp(
                    descriptor.media_type.clone(),
                    &descriptor.rtpmap,
                    descriptor.fmtp.as_ref(),
                    self.config.reorder_capacity,
                    self.config.max_gap_wait,
                )?
                .with_layer_id(presentation.video_layer_id(track_index));
                if matches!(descriptor.media_type, SDPMediaType::Audio)
                    && let Some((te_pt, te_rate)) = descriptor.telephone_event
                {
                    ingest = ingest.with_telephone_event_pt(te_pt, te_rate);
                }
                ClientTrackPipeline::Ingest(Box::new(ingest))
            }
            DialogRole::Publish => ClientTrackPipeline::Egress(RtpEgressTrackEngine::from_sdp(
                local_ssrc,
                &descriptor.rtpmap,
                descriptor.fmtp.as_ref(),
                mtu,
            )?),
        };

        let clock_rate = match &pipeline {
            ClientTrackPipeline::Ingest(i) => i.clock_rate(),
            ClientTrackPipeline::Egress(e) => e.clock_rate(),
        };
        let session_bw_bytes_per_sec = descriptor
            .bandwidth_kbps
            .map(|kbps| kbps.saturating_mul(125).max(1_000))
            .unwrap_or(10_000);
        let history_cap = match self.role {
            DialogRole::Play => 0,
            DialogRole::Publish => 512,
        };
        let rtp_engine = RtpTrackEngine::new_with_jitter(
            local_ssrc,
            clock_rate,
            session_bw_bytes_per_sec,
            Some(self.cname.clone()),
            history_cap,
            self.anchor.reanchor_at(now),
            1.0,
        )
        .with_codec(
            descriptor.rtpmap.payload_type,
            descriptor.rtpmap.encoding_name.clone(),
        );

        self.staged_udp_ports.remove(&track_index);
        let committed_idx = self.tracks.len();
        self.events.push_back(RtspClientEvent::TrackSetupCompleted {
            track_index: committed_idx,
            media_type: descriptor.media_type.clone(),
            encoding_name: descriptor.rtpmap.encoding_name.clone(),
            transport: negotiated_transport.clone(),
        });

        if let ClientTrackPipeline::Ingest(ingest) = &pipeline {
            self.interleave.add_track(ingest);
        }
        self.tracks.push(ClientTrackState {
            descriptor,
            transport: negotiated_transport,
            rtp_engine,
            srtp,
            srtp_profile,
            drops: Default::default(),
            report_pending: false,
            pli_requested_at: None,
            progress: RtspTrackProgress {
                setup_ms: millis_since(self.anchor.mono, now),
                ..Default::default()
            },
            pipeline,
            remote_ssrc,
            lineage: RtpReceiveTap::new(committed_idx as u64),
            video_source_changed: false,
        });
        if T::ENABLED
            && let Some(negotiation) = self.rtp_negotiation
            && let ClientTrackState {
                descriptor,
                pipeline: ClientTrackPipeline::Ingest(ingest),
                lineage,
                ..
            } = &mut self.tracks[committed_idx]
        {
            tap.on_event(
                now,
                lineage.configured(
                    negotiation,
                    descriptor.media_index,
                    descriptor.source,
                    None,
                    ingest,
                ),
            );
        }
        Ok(())
    }

    pub(super) fn process_inbound_track_packet<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        is_rtcp: bool,
        payload: Bytes,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        if let Some(packet) = self.receive_track_packet(now, track_index, is_rtcp, payload, tap)? {
            self.commit_control(now, packet, tap)?;
        }
        Ok(())
    }

    fn receive_track_packet<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        is_rtcp: bool,
        payload: Bytes,
        tap: &mut T,
    ) -> RtspClientResult<Option<ReceivedControl>> {
        if self.is_closing() {
            return Ok(None);
        }
        let Some(track) = self.tracks.get_mut(track_index) else {
            return Ok(None);
        };
        let wire_transport = track.wire_transport(is_rtcp);
        let payload = if let Some(ref mut srtp) = track.srtp {
            let res = if is_rtcp {
                srtp.inbound.unprotect_rtcp(&payload)
            } else {
                srtp.inbound.unprotect_rtp(&payload)
            };
            match res {
                Ok(plain) => Bytes::from(plain),
                Err(error) => {
                    let error = rtp_session::errors::RtpSessionError::from(error);
                    track.malformed(track_index, is_rtcp, payload.len(), &error);
                    return Ok(None);
                }
            }
        } else {
            payload
        };

        if is_rtcp {
            if T::ENABLED {
                let unit_id = self.tap_seq.next_unit_id();
                tap.on_event(
                    now,
                    TapEvent::TransportUnit {
                        id: unit_id,
                        direction: TapDir::Rx,
                        kind: TapTransportKind::Rtcp {
                            transport: wire_transport,
                        },
                        payload: payload.clone(),
                    },
                );
            }

            let compound = match track.rtp_engine.decode_inbound_rtcp(&payload) {
                Ok(packet) => packet,
                Err(error) => {
                    track.malformed(track_index, is_rtcp, payload.len(), &error);
                    return Ok(None);
                }
            };
            return Ok(Some(ReceivedControl {
                track_index,
                compound,
            }));
        }

        // Dedicated RTP channel
        let pkt = match track.rtp_engine.on_inbound_rtp_bytes(now, &payload) {
            Ok(packet) => packet,
            Err(error) => {
                track.malformed(track_index, is_rtcp, payload.len(), &error);
                return Ok(None);
            }
        };
        self.rtp_packets_received = self.rtp_packets_received.saturating_add(1);
        let progress = &mut track.progress;
        progress.rtp_packets_received = progress.rtp_packets_received.saturating_add(1);
        progress
            .first_rtp_ms
            .get_or_insert_with(|| millis_since(self.anchor.mono, now));
        let seq = pkt.header.sequence_number;
        // Report every received unit, including packets the transport
        // discards. Only accepted packets can contribute to a frame.
        let unit_id = T::ENABLED.then(|| {
            let unit_id = self.tap_seq.next_unit_id();
            tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id: unit_id,
                    direction: TapDir::Rx,
                    kind: TapTransportKind::Rtp {
                        transport: wire_transport,
                        ssrc: pkt.header.ssrc,
                        payload_type: pkt.header.payload_type(),
                        seq,
                        timestamp: pkt.header.timestamp,
                        marker: pkt.header.marker,
                        is_rtx: false,
                    },
                    payload,
                },
            );
            unit_id
        });

        let ClientTrackPipeline::Ingest(ingest) = &mut track.pipeline else {
            return Ok(None);
        };
        if T::ENABLED {
            ingest.enable_packet_lineage();
        }
        let out = track.lineage.push_rtp(now, unit_id, pkt, ingest, tap)?;
        for (_, rejection) in &out.rejected_packets {
            if matches!(
                rejection,
                rtp_formats::errors::RtpError::UnexpectedPayloadType { .. }
            ) {
                progress.unexpected_payload_type =
                    progress.unexpected_payload_type.saturating_add(1);
            }
        }
        if let Some(ssrc) = out.accepted_ssrc() {
            progress.rtp_packets_accepted = progress.rtp_packets_accepted.saturating_add(1);
            if track
                .remote_ssrc
                .replace(ssrc)
                .is_some_and(|old| old != ssrc)
            {
                // SETUP can bind a feedback target before the first accepted
                // RTP packet. Only an unbound request follows the first sender.
                track.pli_requested_at = None;
                if track.descriptor.media_type == SDPMediaType::Video {
                    track.video_source_changed = true;
                }
            }
        }
        self.handle_ingest_output(now, track_index, out, tap);
        Ok(None)
    }

    pub(crate) fn commit_control<T: WireTap>(
        &mut self,
        now: Instant,
        packet: ReceivedControl,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let ReceivedControl {
            track_index,
            compound,
        } = packet;
        let Some(track) = self.tracks.get_mut(track_index) else {
            return Ok(());
        };
        let feedback_events = track.rtp_engine.on_inbound_rtcp_compound(now, &compound);
        let progress = &mut track.progress;
        progress.rtcp_packets_received = progress.rtcp_packets_received.saturating_add(1);
        progress
            .first_rtcp_ms
            .get_or_insert_with(|| millis_since(self.anchor.mono, now));
        let media = match track.descriptor.media_type {
            SDPMediaType::Audio => Some(RtpPlayoutMedia::Audio),
            SDPMediaType::Video => Some(RtpPlayoutMedia::Video),
            _ => None,
        };
        let bye = match &mut track.pipeline {
            ClientTrackPipeline::Ingest(ingest) => {
                self.interleave.on_rtcp_bye(ingest, now, &compound)
            }
            ClientTrackPipeline::Egress(_) => None,
        };
        let mut retransmit: Vec<RtpTrivialPacket> = Vec::new();
        // Observe every feedback entry, but request an encoder refresh
        // only for this track's published video source.
        let local_video_ssrc = match (&track.pipeline, media) {
            (ClientTrackPipeline::Egress(_), Some(RtpPlayoutMedia::Video)) => {
                Some(track.rtp_engine.local_ssrc())
            }
            _ => None,
        };
        let mut keyframe_requested = false;
        for fb in feedback_events {
            match fb {
                RtpFeedbackEvent::Nack {
                    lost_seqs,
                    retransmit_packets,
                    ..
                } => {
                    if T::ENABLED {
                        tap.on_event(
                            now,
                            TapEvent::Qos(TapQosEvent::Feedback {
                                kind: "NACK",
                                direction: TapDir::Rx,
                                detail: format!(
                                    "lost={lost_seqs:?}, available={}",
                                    retransmit_packets.len()
                                ),
                            }),
                        );
                    }
                    retransmit.extend(retransmit_packets);
                }
                RtpFeedbackEvent::Pli { media_ssrc, .. } => {
                    if T::ENABLED {
                        tap.on_event(
                            now,
                            TapEvent::Qos(TapQosEvent::Feedback {
                                kind: "PLI",
                                direction: TapDir::Rx,
                                detail: format!("media_ssrc={media_ssrc:#010x}"),
                            }),
                        );
                    }
                    keyframe_requested |= local_video_ssrc == Some(media_ssrc);
                }
                RtpFeedbackEvent::Fir {
                    media_ssrc, seq_nr, ..
                } => {
                    if T::ENABLED {
                        tap.on_event(
                            now,
                            TapEvent::Qos(TapQosEvent::Feedback {
                                kind: "FIR",
                                direction: TapDir::Rx,
                                detail: format!("media_ssrc={media_ssrc:#010x}, seq={seq_nr}"),
                            }),
                        );
                    }
                    keyframe_requested |= local_video_ssrc == Some(media_ssrc);
                }
            }
        }
        if let Some(media) = media {
            self.release_playout(now, tap, |playout, events| {
                playout.on_track_report(now, media, &compound, events);
            });
        }
        if let Some(out) = bye {
            self.handle_ingest_output(now, track_index, out, tap);
        }
        for pkt in retransmit {
            let raw = pkt.encode_to_bytes()?;
            self.enqueue_track_packet(now, track_index, Completion::Repair(pkt), raw, tap)?;
        }
        if keyframe_requested {
            self.events.push_back(RtspClientEvent::KeyFrameRequested);
        }
        Ok(())
    }

    /// Observe every clock release, including those from RTCP, a timeout,
    /// a source change or EOF. Ordinary sessions retain the direct path.
    pub(super) fn release_playout<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
        release: impl FnOnce(&mut RtpPlayout, &mut VecDeque<RtspClientEvent>),
    ) {
        if !self.interleave.is_paired() {
            return release(&mut self.playout, &mut self.events);
        }
        let mut ready = VecDeque::new();
        release(&mut self.playout, &mut ready);
        for event in ready {
            let RtspClientEvent::MediaFrame(item) = event else {
                unreachable!("only media passes through RTP playout")
            };
            let (arrival, origins) = self.paired.waiting.pop_front().expect("queued RTP input");
            debug_assert_eq!(arrival, item.frame_seq);
            self.paired.queued[usize::from(item.frame.is_video())] += 1;
            let heap = origins.as_ref().map_or(0, PacketOrigins::retained_bytes);
            self.interleave.push(
                item.received_at,
                item.frame,
                origins,
                heap,
                self.paired.emit(
                    now,
                    tap,
                    &mut self.tap_seq,
                    &mut self.frames_received,
                    &mut self.events,
                ),
            );
        }
    }

    fn drain_interleave<T: WireTap>(&mut self, now: Instant, tap: &mut T) {
        self.interleave.finish(self.paired.emit(
            now,
            tap,
            &mut self.tap_seq,
            &mut self.frames_received,
            &mut self.events,
        ));
    }

    pub(super) fn finish_playout<T: WireTap>(&mut self, now: Instant, tap: &mut T) {
        self.release_playout(now, tap, |playout, events| playout.finish(events));
        self.drain_interleave(now, tap);
    }

    // A rejected packet can produce a diagnostic without any media or DTMF.
    fn handle_ingest_output<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        out: RtpIngestOutput,
        tap: &mut T,
    ) {
        yams_diagnostics::log_samples!(out.diagnostics);
        let track = &mut self.tracks[track_index];
        let ClientTrackPipeline::Ingest(ingest) = &track.pipeline else {
            unreachable!("media output belongs to an ingest track")
        };
        self.interleave.begin_batch(ingest, &out);
        let source = out.draining_ssrc.or(track.remote_ssrc);
        if out.draining_ssrc.is_none() && std::mem::take(&mut track.video_source_changed) {
            let ssrc = source.expect("admitted video source");
            self.release_playout(now, tap, |playout, events| {
                playout.on_track_source(now, RtpPlayoutMedia::Video, ssrc, events);
            });
            if self.paired.has_queued(true) {
                self.drain_interleave(now, tap);
            }
            self.events
                .push_back(RtspClientEvent::VideoSourceChanged { track_index });
        }
        if let Some(cause) = out.discontinuity {
            let track = &mut self.tracks[track_index];
            let video = track.descriptor.media_type == SDPMediaType::Video;
            track.progress.rtp_sequence_gaps = track.progress.rtp_sequence_gaps.saturating_add(1);
            self.release_playout(now, tap, |playout, events| playout.before_gap(events));
            // The queue contains at most one lane. Flushing a later
            // peer sample here would put it ahead of the repaired prefix.
            if self.paired.has_queued(video) {
                self.drain_interleave(now, tap);
            }
            self.events.push_back(RtspClientEvent::RtpDiscontinuity {
                track_index,
                video,
                cause,
            });
        }
        for item in out.frames {
            let frame_seq = if self.interleave.is_paired() {
                // The paired layout accepts H.266 and audio only. AVC/HEVC
                // always use the parameter-binding path below.
                debug_assert!(item.parameters.is_none());
                self.paired.enqueue(T::ENABLED.then_some(item.origins))
            } else {
                let frame_seq = self.tap_seq.next_frame_seq();
                frame_lineage(now, frame_seq, &item, tap);
                self.frames_received = self.frames_received.saturating_add(1);
                frame_seq
            };
            let frame = item.frame;
            if matches!(frame, MediaFrame::Audio { .. } | MediaFrame::Video { .. }) {
                let track = &mut self.tracks[track_index];
                let keyframe = frame.is_video_key_frame();
                if keyframe {
                    // Clear only the unassembled intent. An enqueued RTCP
                    // compound retains its wire bytes and completion cursor.
                    track.pli_requested_at = None;
                }
                let progress = &mut track.progress;
                progress.media_samples = progress.media_samples.saturating_add(1);
                progress
                    .first_sample_ms
                    .get_or_insert_with(|| millis_since(self.anchor.mono, now));
                if frame.is_audio() || keyframe {
                    progress
                        .first_random_access_ms
                        .get_or_insert_with(|| millis_since(self.anchor.mono, now));
                }
            }
            self.release_playout(now, tap, |playout, events| {
                playout.push(
                    SequencedMediaFrame {
                        frame_seq,
                        received_at: now,
                        frame,
                    },
                    source,
                    item.rtp_timestamp,
                    events,
                );
            });
        }
        for ev in out.dtmf_events {
            let frame_seq = if self.interleave.is_paired() {
                self.paired.enqueue(None)
            } else {
                self.frames_received = self.frames_received.saturating_add(1);
                self.tap_seq.next_frame_seq()
            };
            self.release_playout(now, tap, |playout, events| {
                playout.push(
                    SequencedMediaFrame {
                        frame_seq,
                        received_at: now,
                        frame: RtpIngestTrackEngine::dtmf_event_to_frame(
                            ev.event,
                            ev.timestamp_nano,
                        ),
                    },
                    source,
                    None,
                    events,
                );
            });
        }
        if let ClientTrackPipeline::Ingest(ingest) = &self.tracks[track_index].pipeline {
            self.interleave.end_batch(
                ingest,
                out.more,
                self.paired.emit(
                    now,
                    tap,
                    &mut self.tap_seq,
                    &mut self.frames_received,
                    &mut self.events,
                ),
            );
        }
    }
}

fn resolve_server_media_ip(th: &TransportHeader, fallback_peer_ip: IpAddr) -> IpAddr {
    for src in &th.src_addr {
        match src {
            rtsp_formats::header::transport::Addr::Host(h)
            | rtsp_formats::header::transport::Addr::HostPort((h, _)) => {
                if let Ok(ip) = h.parse::<IpAddr>()
                    && !ip.is_unspecified()
                {
                    return ip;
                }
            }
            rtsp_formats::header::transport::Addr::Port(_) => {}
        }
    }
    fallback_peer_ip
}
