//! RTP and RTCP processing for negotiated recording and playback tracks.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use observability::VideoProgress;
use rtp_adapter::engine::{
    RtpAvInterleave, RtpEgressTrackEngine, RtpIngestOutput, RtpIngestTrackEngine,
};
use rtp_formats::{
    packet::RtpTrivialPacket,
    rtcp::{RtcpPacket, feedback::RtcpFeedbackPacket},
};
use rtp_session::{
    clock::ClockAnchor, mux::RtpFeedbackEvent, srtp::SrtpContextPair, track_engine::RtpTrackEngine,
};
use rtsp_formats::{header::transport::TransportHeader, interleaved::RtspInterleavedPacket};
use sdp_formats::session::{SDPBandwidthType, SDPMediaDescription, SDPMediaType};
use stream_center::gop::{CodedVideoTiming, MediaFrame};

use wire_codec::WireEncode;

use super::{RtspEngineEvent, RtspEngineMode, RtspServerEngine, RtspSetupPlan, egress::Completion};
use crate::{
    errors::{Deadline, RtspServerError, RtspServerResult},
    obs::{RtspTrackObs, RtspUdpDropReason},
};

enum PendingPayload {
    Sample {
        ingested_at: Option<Instant>,
        video: Option<CodedVideoTiming>,
        failed: Arc<std::sync::atomic::AtomicBool>,
    },
    Dtmf {
        dtmf: stream_center::metadata::DtmfEventInfo,
        timestamp_nano: u64,
    },
    DtmfContinuation,
}

// A receipt spans every packet in the sample, including earlier turns.
pub(super) struct PendingSample {
    index: usize,
    payload: PendingPayload,
}

const DEFAULT_RTSP_RTP_MTU: usize = 1400;
const DEFAULT_INGEST_REORDER_CAP: usize = 200;
const DEFAULT_INGEST_MAX_GAP_WAIT: Duration = Duration::from_millis(120);
const OBS_SNAPSHOT_SYNC_INTERVAL: Duration = Duration::from_millis(200);

enum TrackCodecPipeline {
    Record(Box<RtpIngestTrackEngine>),
    Play(RtpEgressTrackEngine),
}

#[derive(Debug, Default)]
struct UdpReasonFailures {
    queue_expired: yams_diagnostics::FailureCount,
    send_timeout: yams_diagnostics::FailureCount,
    short: yams_diagnostics::FailureCount,
    failed: yams_diagnostics::FailureCount,
}

impl UdpReasonFailures {
    fn record(&mut self, reason: RtspUdpDropReason) -> Option<u64> {
        match reason {
            RtspUdpDropReason::QueueExpired => self.queue_expired.record(),
            RtspUdpDropReason::SendTimeout => self.send_timeout.record(),
            RtspUdpDropReason::Short => self.short.record(),
            RtspUdpDropReason::Failed => self.failed.record(),
        }
    }

    #[cfg(test)]
    fn total(&self) -> u64 {
        self.queue_expired.total()
            + self.send_timeout.total()
            + self.short.total()
            + self.failed.total()
    }
}

#[derive(Debug, Default)]
pub(super) struct TrackUdpDropSamplers {
    rtp: UdpReasonFailures,
    rtcp: UdpReasonFailures,
}

impl TrackUdpDropSamplers {
    pub(super) fn record(&mut self, is_rtcp: bool, reason: RtspUdpDropReason) -> Option<u64> {
        if is_rtcp {
            self.rtcp.record(reason)
        } else {
            self.rtp.record(reason)
        }
    }

    #[cfg(test)]
    pub(super) fn total(&self) -> u64 {
        self.rtp.total() + self.rtcp.total()
    }
}

pub(super) struct RtspTrackState {
    control_uri: String,
    pub(super) media_type: SDPMediaType,
    pub(super) interleaved: Option<(u8, u8)>,
    pub(super) shared_multicast: bool,
    pub(super) rtp_engine: RtpTrackEngine,
    pub(super) srtp: Option<SrtpContextPair>,
    drops: rtp_session::errors::PacketDrops,
    pub(super) udp_drop_samplers: TrackUdpDropSamplers,
    pub(super) report_pending: bool,
    pli_pending: bool,
    pipeline: TrackCodecPipeline,
    pub(super) track_obs: Arc<RtspTrackObs>,
    pub(super) video_progress: VideoProgress,
    first_obs_synced: bool,
    last_obs_sync: Instant,
}

impl RtspTrackState {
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
                "Discarding malformed RTSP server track packet",
                track_index = track_index,
                rtcp = rtcp,
                bytes = bytes,
                count = count
            );
        }
    }

    pub(super) fn new(
        plan: &RtspSetupPlan<'_>,
        server_transport: &TransportHeader,
        anchor: ClockAnchor,
        local_ssrc: u32,
        initial_rtcp_jitter: f64,
    ) -> RtspServerResult<Self> {
        Self::new_inner(
            plan,
            server_transport,
            anchor,
            local_ssrc,
            initial_rtcp_jitter,
            false,
        )
    }

    pub(super) fn new_multicast(
        plan: &RtspSetupPlan<'_>,
        server_transport: &TransportHeader,
        anchor: ClockAnchor,
        local_ssrc: u32,
        initial_rtcp_jitter: f64,
    ) -> RtspServerResult<Self> {
        Self::new_inner(
            plan,
            server_transport,
            anchor,
            local_ssrc,
            initial_rtcp_jitter,
            true,
        )
    }

    fn new_inner(
        plan: &RtspSetupPlan<'_>,
        server_transport: &TransportHeader,
        anchor: ClockAnchor,
        local_ssrc: u32,
        initial_rtcp_jitter: f64,
        shared_multicast: bool,
    ) -> RtspServerResult<Self> {
        let now = anchor.mono;
        let fmtp = &plan.fmtp;
        let (srtp, mtu) = match plan.srtp {
            Some((profile, ref key_salt)) => {
                let pair = SrtpContextPair::from_sdes_master_with_local_ssrc(
                    profile, key_salt, local_ssrc,
                )?;
                (
                    Some(pair),
                    DEFAULT_RTSP_RTP_MTU.saturating_sub(profile.rtp_tag_len()),
                )
            }
            None => (None, DEFAULT_RTSP_RTP_MTU),
        };
        let pipeline = if plan.is_record {
            let mut ingest = RtpIngestTrackEngine::from_sdp(
                plan.media_sdp.media_line.media_type.clone(),
                &plan.rtpmap,
                fmtp.as_ref(),
                DEFAULT_INGEST_REORDER_CAP,
                DEFAULT_INGEST_MAX_GAP_WAIT,
            )?;
            if let Some((te_pt, te_rate)) =
                rtp_adapter::sdp::RtpTrackSpec::find_telephone_event(&plan.media_sdp)
                && te_pt != plan.rtpmap.payload_type
            {
                ingest = ingest.with_telephone_event_pt(te_pt, te_rate);
            }
            TrackCodecPipeline::Record(Box::new(ingest))
        } else {
            let mut egress =
                RtpEgressTrackEngine::from_sdp(local_ssrc, &plan.rtpmap, fmtp.as_ref(), mtu)?;
            if matches!(plan.media_sdp.media_line.media_type, SDPMediaType::Audio)
                && let Some((te_pt, te_rate, te_fmtp)) =
                    rtp_adapter::sdp::RtpTrackSpec::find_telephone_event_with_fmtp(&plan.media_sdp)
                && te_pt != plan.rtpmap.payload_type
            {
                egress = egress.with_telephone_event_fmtp(te_pt, te_rate, te_fmtp)?;
            }
            TrackCodecPipeline::Play(egress)
        };

        let clock_rate = match &pipeline {
            TrackCodecPipeline::Record(ingest) => ingest.clock_rate(),
            TrackCodecPipeline::Play(egress) => egress.clock_rate(),
        };

        let session_bw_bytes_per_sec = extract_bandwidth_kbps(&plan.media_sdp)
            .map(|kbps| kbps.saturating_mul(125).max(1_000))
            .unwrap_or(10_000);
        let history_cap = if plan.is_record { 0 } else { 512 };

        let rtp_engine = RtpTrackEngine::new_with_jitter(
            local_ssrc,
            clock_rate,
            session_bw_bytes_per_sec,
            Some(plan.local_cname().to_owned()),
            history_cap,
            anchor,
            initial_rtcp_jitter,
        )
        .with_codec(plan.rtpmap.payload_type, plan.rtpmap.encoding_name.clone());
        let track_obs = Arc::new(RtspTrackObs::new(
            format!("{:?}", plan.media_sdp.media_line.media_type),
            plan.rtpmap.encoding_name.clone(),
            plan.rtpmap.payload_type,
            plan.is_record,
            server_transport,
        ));

        // Seed initial RTP snapshot so control-plane introspection immediately reflects SSRC & codec.
        if plan.is_record {
            track_obs.set_inbound_snapshot(rtp_engine.inspect_inbound(None, now));
        } else {
            track_obs.set_outbound_snapshot(rtp_engine.inspect_outbound(now));
        }

        Ok(Self {
            control_uri: plan.control_uri.clone(),
            media_type: plan.media_sdp.media_line.media_type.clone(),
            interleaved: if plan.is_tcp {
                server_transport.interleaved
            } else {
                None
            },
            shared_multicast,
            rtp_engine,
            srtp,
            drops: Default::default(),
            udp_drop_samplers: Default::default(),
            report_pending: false,
            pli_pending: false,
            pipeline,
            track_obs,
            video_progress: VideoProgress::default(),
            first_obs_synced: false,
            last_obs_sync: now,
        })
    }

    pub(super) fn observer(&self) -> &Arc<RtspTrackObs> {
        &self.track_obs
    }

    pub(super) fn control_uri(&self) -> &str {
        &self.control_uri
    }

    pub(super) fn record_ingest(&self) -> Option<&RtpIngestTrackEngine> {
        if let TrackCodecPipeline::Record(ingest) = &self.pipeline {
            Some(ingest)
        } else {
            None
        }
    }

    pub(super) fn is_record(&self) -> bool {
        self.record_ingest().is_some()
    }

    fn collect_ingress(
        &self,
        now: Instant,
        interleave: &mut RtpAvInterleave<()>,
        sync: &mut super::record::RecordSync,
        out: RtpIngestOutput,
        frames: &mut Vec<MediaFrame>,
    ) {
        if out.inband_config_updated {
            self.track_obs.on_inband_config_updated();
        }
        let ingest = self
            .record_ingest()
            .expect("ingress belongs to a recording");
        // A replacement can be admitted while the previous SSRC's last
        // pictures are still being emitted. Preserve their original clock.
        let source = out.draining_ssrc.or_else(|| ingest.primary_ssrc());
        let more = out.more;
        interleave.begin_batch(ingest, &out);
        collect_synced(now, interleave, frames, |aligned| {
            sync.ingest(now, source, out, aligned)
        });
        interleave.end_batch(ingest, more, |_, frame, ()| frames.push(frame));
    }

    fn ingress_event(
        &self,
        now: Instant,
        interleave: &mut RtpAvInterleave<()>,
        sync: &mut super::record::RecordSync,
        out: RtpIngestOutput,
    ) -> Option<RtspEngineEvent> {
        let mut frames = Vec::with_capacity(out.frames.len() + out.dtmf_events.len());
        self.collect_ingress(now, interleave, sync, out, &mut frames);
        (!frames.is_empty()).then_some(RtspEngineEvent::IngressMediaFrames(frames))
    }

    pub(super) fn sync_obs(&mut self, now: Instant, force: bool) {
        if !force
            && self.first_obs_synced
            && now.saturating_duration_since(self.last_obs_sync) < OBS_SNAPSHOT_SYNC_INTERVAL
        {
            return;
        }
        self.first_obs_synced = true;
        self.last_obs_sync = now;
        if let TrackCodecPipeline::Record(ingest) = &self.pipeline {
            let snap = self.rtp_engine.inspect_inbound(ingest.primary_ssrc(), now);
            self.track_obs.set_inbound_snapshot(snap);
        } else {
            let snap = self.rtp_engine.inspect_outbound(now);
            self.track_obs.set_outbound_snapshot(snap);
        }
    }
}

// RTCP can release a private prefix from both tracks. Compare the actual
// translated timestamps regardless of which packet or timer released it.
fn collect_synced(
    now: Instant,
    interleave: &mut RtpAvInterleave<()>,
    frames: &mut Vec<MediaFrame>,
    release: impl FnOnce(&mut Vec<MediaFrame>),
) {
    if !interleave.is_paired() {
        return release(frames);
    }
    let mut aligned = Vec::new();
    release(&mut aligned);
    for frame in aligned {
        interleave.push(now, frame, (), 0, |_, frame, ()| frames.push(frame));
    }
}

impl RtspServerEngine {
    pub(crate) fn has_track(&self, kind: SDPMediaType) -> bool {
        self.tracks.iter().any(|track| track.media_type == kind)
    }

    pub fn sync_all_obs(&mut self, now: Instant) {
        for track in &mut self.tracks {
            track.sync_obs(now, true);
        }
    }

    /// Return the earliest idle, RTCP, recording startup or RTP gap deadline.
    pub fn poll_timeout(&self) -> Option<Instant> {
        let mut earliest = self.idle_deadline;
        let mut consider = |deadline: Instant| {
            earliest = Some(match earliest {
                Some(cur) => cur.min(deadline),
                None => deadline,
            });
        };

        if let Some(deadline) = self.record_sync.deadline() {
            consider(deadline);
        }
        for track in &self.tracks {
            if !track.shared_multicast && !track.report_pending {
                consider(track.rtp_engine.poll_timeout());
            }
            if let TrackCodecPipeline::Record(ref ingest) = track.pipeline
                && let Some(wd) = ingest.poll_timeout()
            {
                consider(wd);
            }
        }
        if let Some(deadline) = self.interleave.poll_timeout() {
            consider(deadline);
        }
        earliest
    }

    /// Expire an idle session before running periodic reports and gap watchdogs.
    pub fn handle_timeout(
        &mut self,
        now: Instant,
        rtcp_jitter_factor: f64,
    ) -> RtspServerResult<()> {
        if self.idle_deadline.is_some_and(|due| now >= due) {
            return Err(RtspServerError::timeout(
                Deadline,
                yams_diagnostics::frame!("rtsp.idle"),
            ));
        }
        let mut flushed_frames = Vec::new();
        collect_synced(now, &mut self.interleave, &mut flushed_frames, |aligned| {
            self.record_sync.expire(now, aligned);
        });

        for idx in 0..self.tracks.len() {
            if !self.tracks[idx].shared_multicast {
                if !self.tracks[idx].report_pending && self.tracks[idx].pli_pending {
                    self.queue_pli(idx, now, rtcp_jitter_factor)?;
                } else if !self.tracks[idx].report_pending
                    && now >= self.tracks[idx].rtp_engine.poll_timeout()
                {
                    self.enqueue_report(idx, now, rtcp_jitter_factor, Vec::new())?;
                }
            }

            let track = &mut self.tracks[idx];
            if let TrackCodecPipeline::Record(ingest) = &mut track.pipeline {
                let out = ingest.poll_watchdog(now)?;
                track.collect_ingress(
                    now,
                    &mut self.interleave,
                    &mut self.record_sync,
                    out,
                    &mut flushed_frames,
                );
            }
        }

        self.interleave
            .expire(now, |_, frame, ()| flushed_frames.push(frame));
        if !flushed_frames.is_empty() {
            self.events
                .push_back(RtspEngineEvent::IngressMediaFrames(flushed_frames));
        }
        Ok(())
    }

    // A recording datagram may release multiple batches (for example an SR
    // followed by BYE). No further step() is guaranteed after TCP shutdown.
    pub(crate) fn record_udp(
        &mut self,
        now: Instant,
        track_index: usize,
        is_rtcp: bool,
        data: &[u8],
    ) -> RtspServerResult<Vec<MediaFrame>> {
        debug_assert_eq!(self.mode, RtspEngineMode::Recording);
        self.process_track_bytes(now, track_index, is_rtcp, data)?;
        let mut frames = Vec::new();
        while let Some(RtspEngineEvent::IngressMediaFrames(ready)) = self.events.front_mut() {
            if frames.is_empty() {
                frames = std::mem::take(ready);
            } else {
                frames.append(ready);
            }
            self.events.pop_front();
        }
        Ok(frames)
    }

    /// Drain one batch at a time so publication can make progress between
    /// batches. The second result is true once all tracks have finished.
    pub(crate) fn finish_recording(&mut self, now: Instant) -> (Vec<MediaFrame>, bool) {
        let mut frames = Vec::new();
        let mut finished = true;
        if self.mode == RtspEngineMode::Recording {
            for track in &mut self.tracks {
                if let TrackCodecPipeline::Record(ingest) = &mut track.pipeline {
                    let out = ingest.finish();
                    finished &= !out.more;
                    track.collect_ingress(
                        now,
                        &mut self.interleave,
                        &mut self.record_sync,
                        out,
                        &mut frames,
                    );
                }
            }
            if finished {
                collect_synced(now, &mut self.interleave, &mut frames, |aligned| {
                    self.record_sync.finish(aligned);
                });
                self.interleave.finish(|_, frame, ()| frames.push(frame));
            }
        }
        (frames, finished)
    }

    /// Process an inbound UDP RTP or RTCP datagram on `track_index`.
    pub fn handle_udp_datagram(
        &mut self,
        now: Instant,
        track_index: usize,
        is_rtcp: bool,
        data: &[u8],
    ) -> RtspServerResult<Option<RtspEngineEvent>> {
        self.process_track_bytes(now, track_index, is_rtcp, data)?;
        Ok(self.events.pop_front())
    }

    /// Emit an RTCP `PLI` compound report toward the upstream RTSP publisher on all video `Record` tracks.
    pub fn request_publisher_keyframe(
        &mut self,
        now: Instant,
        rtcp_jitter_factor: f64,
    ) -> RtspServerResult<()> {
        for idx in 0..self.tracks.len() {
            if !self.tracks[idx].is_record()
                || !matches!(self.tracks[idx].media_type, SDPMediaType::Video)
            {
                continue;
            }
            if self.tracks[idx].report_pending {
                self.tracks[idx].pli_pending = true;
            } else {
                self.queue_pli(idx, now, rtcp_jitter_factor)?;
            }
        }
        Ok(())
    }

    fn queue_pli(
        &mut self,
        idx: usize,
        now: Instant,
        rtcp_jitter_factor: f64,
    ) -> RtspServerResult<()> {
        self.tracks[idx].pli_pending = false;
        // The depacketizer owns the current source. An unexpected PT
        // or a late packet from a retired source must not redirect PLI.
        if let TrackCodecPipeline::Record(ingest) = &self.tracks[idx].pipeline
            && let Some(remote_ssrc) = ingest.primary_ssrc()
        {
            let pli = rtp_formats::rtcp::feedback::RtcpPliPacket::new(
                self.tracks[idx].rtp_engine.local_ssrc(),
                remote_ssrc,
            );
            self.enqueue_report(
                idx,
                now,
                rtcp_jitter_factor,
                vec![RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli))],
            )?;
        }
        Ok(())
    }

    /// Packetize and queue an outbound `MediaFrame` across all matching `Play` tracks.
    pub fn push_egress_frame(&mut self, now: Instant, frame: MediaFrame) -> RtspServerResult<()> {
        if self.mode != RtspEngineMode::Playing {
            return Ok(());
        }
        if self.waiting_for_video_keyframe && !frame.is_sequence_header() {
            if !frame.is_video_key_frame() {
                return Ok(());
            }
            self.waiting_for_video_keyframe = false;
        }

        self.reserve_output(frame.retained_bytes(), false)?;
        if let MediaFrame::Metadata {
            timestamp_nano,
            metadata,
        } = &frame
            && let Some(dtmf) = metadata.dtmf
        {
            for idx in 0..self.tracks.len() {
                if self.tracks[idx].is_record()
                    || !matches!(self.tracks[idx].media_type, SDPMediaType::Audio)
                {
                    continue;
                }
                if let TrackCodecPipeline::Play(egress) = &self.tracks[idx].pipeline
                    && egress.telephone_event_pt().is_some()
                {
                    self.pending_samples.push_back(PendingSample {
                        index: idx,
                        payload: PendingPayload::Dtmf {
                            dtmf,
                            timestamp_nano: *timestamp_nano,
                        },
                    });
                }
            }
            return self.resume_egress(now);
        }
        let is_video = frame.is_video();
        let is_audio = frame.is_audio();
        let ingested_at = frame.ingested_at();
        let video = frame.coded_video_timing();

        let matching_indices: Vec<usize> = self
            .tracks
            .iter()
            .enumerate()
            .filter_map(|(idx, track)| {
                if track.is_record() {
                    return None;
                }
                let matches_type = (matches!(track.media_type, SDPMediaType::Video) && is_video)
                    || (matches!(track.media_type, SDPMediaType::Audio) && is_audio);
                matches_type.then_some(idx)
            })
            .collect();

        let mut frame_opt = Some(frame);
        for (pos, idx) in matching_indices.iter().copied().enumerate() {
            let track_frame = if pos + 1 == matching_indices.len() {
                frame_opt.take().unwrap()
            } else {
                frame_opt.as_ref().unwrap().clone()
            };
            if let TrackCodecPipeline::Play(egress) = &mut self.tracks[idx].pipeline {
                egress.begin_frame(track_frame)?;
                if egress.has_pending() {
                    self.pending_samples.push_back(PendingSample {
                        index: idx,
                        payload: PendingPayload::Sample {
                            ingested_at,
                            video,
                            failed: Arc::default(),
                        },
                    });
                }
            }
        }
        self.resume_egress(now)
    }

    pub fn has_pending_sample(&self) -> bool {
        !self.pending_samples.is_empty()
    }

    pub(crate) fn can_resume_egress(&self) -> bool {
        self.has_pending_sample() && self.can_buffer_batch()
    }

    pub fn resume_egress(&mut self, now: Instant) -> RtspServerResult<()> {
        if !self.can_buffer_batch() {
            return Ok(());
        }
        let Some(sample) = self.pending_samples.pop_front() else {
            return Ok(());
        };
        let TrackCodecPipeline::Play(egress) = &mut self.tracks[sample.index].pipeline else {
            unreachable!("playing track owns the pending sample");
        };
        if let PendingPayload::Dtmf {
            dtmf,
            timestamp_nano,
        } = sample.payload
        {
            // Rely on the audio anchor after earlier batches have been handed off.
            egress.begin_dtmf(dtmf, timestamp_nano)?;
        }
        let batch = egress.take_transport_batch()?;
        let more = egress.has_pending();
        if let Some(mapping) = batch.clock {
            let clock = self
                .sender_timeline
                .sample(now, mapping.pts_ns, mapping.rtp_timestamp);
            self.tracks[sample.index].rtp_engine.set_sender_clock(clock);
        }
        let packets = batch.packets;
        match sample.payload {
            PendingPayload::Dtmf { .. } | PendingPayload::DtmfContinuation => {
                let failed = Arc::default();
                for packet in packets {
                    let raw = packet.encode_to_bytes()?;
                    self.enqueue_track_packet(
                        sample.index,
                        now,
                        raw,
                        Completion::Rtp {
                            packet,
                            frame_end: None,
                            failed: Arc::clone(&failed),
                        },
                    )?;
                }
                if more {
                    self.pending_samples.push_front(PendingSample {
                        index: sample.index,
                        payload: PendingPayload::DtmfContinuation,
                    });
                }
                Ok(())
            }
            PendingPayload::Sample {
                ingested_at,
                video,
                failed,
            } => {
                let count = packets.len();
                for (i, pkt) in packets.into_iter().enumerate() {
                    let raw = pkt.encode_to_bytes()?;
                    let completion = Completion::Rtp {
                        packet: pkt,
                        frame_end: (!more && i + 1 == count).then_some((ingested_at, video)),
                        failed: failed.clone(),
                    };
                    self.enqueue_track_packet(sample.index, now, raw, completion)?;
                }
                if more {
                    self.pending_samples.push_front(PendingSample {
                        index: sample.index,
                        payload: PendingPayload::Sample {
                            ingested_at,
                            video,
                            failed,
                        },
                    });
                }
                Ok(())
            }
        }
    }

    pub(super) fn handle_interleaved_packet(
        &mut self,
        now: Instant,
        interleaved: RtspInterleavedPacket,
    ) -> RtspServerResult<()> {
        let Some((track_index, is_rtcp)) = self.interleaved_channels.lookup(interleaved.channel_id)
        else {
            if let Some(count) = self.unknown_channels.record() {
                tracing::debug!(
                    operation = "rtsp.interleaved",
                    code = "rtsp.unknown_channel",
                    channel_id = interleaved.channel_id,
                    count,
                    "Discarding packet on an unmapped RTSP channel"
                );
            }
            return Ok(());
        };
        self.process_track_bytes(now, track_index, is_rtcp, interleaved.payload())
    }

    fn process_track_bytes(
        &mut self,
        now: Instant,
        track_index: usize,
        is_rtcp: bool,
        data: &[u8],
    ) -> RtspServerResult<()> {
        let Some(track) = self.tracks.get_mut(track_index) else {
            return Ok(());
        };
        let decrypted;
        let data = if let Some(ref mut srtp) = track.srtp {
            let res = if is_rtcp {
                srtp.inbound.unprotect_rtcp(data)
            } else {
                srtp.inbound.unprotect_rtp(data)
            };
            match res {
                Ok(plain) => {
                    decrypted = plain;
                    decrypted.as_slice()
                }
                Err(err) => {
                    let err = rtp_session::errors::RtpSessionError::from(err);
                    track.malformed(track_index, is_rtcp, data.len(), &err);
                    return Ok(());
                }
            }
        } else {
            data
        };

        if is_rtcp {
            match track.rtp_engine.on_inbound_rtcp_bytes(now, data) {
                Ok((compound, feedback_events)) => {
                    if track.is_record() {
                        let mut ready = Vec::new();
                        collect_synced(now, &mut self.interleave, &mut ready, |aligned| {
                            self.record_sync
                                .observe(now, &track.media_type, &compound, aligned);
                        });
                        if !ready.is_empty() {
                            self.events
                                .push_back(RtspEngineEvent::IngressMediaFrames(ready));
                        }
                    }
                    if self.mode == RtspEngineMode::Recording
                        && let TrackCodecPipeline::Record(ingest) = &mut track.pipeline
                        && let Some(out) = self.interleave.on_rtcp_bye(ingest, now, &compound)
                    {
                        self.events.extend(track.ingress_event(
                            now,
                            &mut self.interleave,
                            &mut self.record_sync,
                            out,
                        ));
                    }
                    let mut retransmit: Vec<RtpTrivialPacket> = Vec::new();
                    let mut request_keyframe = false;
                    for fb in feedback_events {
                        match fb {
                            RtpFeedbackEvent::Nack {
                                retransmit_packets, ..
                            } => {
                                retransmit.extend(retransmit_packets);
                            }
                            RtpFeedbackEvent::Pli { media_ssrc, .. }
                            | RtpFeedbackEvent::Fir { media_ssrc, .. } => {
                                // FIR may address several senders. A later entry
                                // for another sender must not undo a local match.
                                request_keyframe |= !track.is_record()
                                    && track.media_type == SDPMediaType::Video
                                    && media_ssrc == track.rtp_engine.local_ssrc();
                            }
                        }
                    }
                    track.sync_obs(now, true);
                    self.peer_activity(now);
                    for pkt in retransmit {
                        let raw = pkt.encode_to_bytes()?;
                        self.enqueue_track_packet(
                            track_index,
                            now,
                            raw,
                            Completion::Retransmit(pkt),
                        )?;
                    }
                    if request_keyframe {
                        self.events.push_back(RtspEngineEvent::KeyFrameRequested);
                    }
                }
                Err(err) => {
                    track.malformed(track_index, is_rtcp, data.len(), &err);
                }
            }
            return Ok(());
        }

        // SETUP has reserved the track, but RECORD authorizes media delivery.
        if self.mode != RtspEngineMode::Recording {
            return Ok(());
        }
        // Dedicated RTP channel
        let pkt = match track.rtp_engine.on_inbound_rtp_bytes(now, data) {
            Ok(p) => p,
            Err(err) => {
                track.malformed(track_index, is_rtcp, data.len(), &err);
                return Ok(());
            }
        };
        if let TrackCodecPipeline::Record(ingest) = &mut track.pipeline {
            let out = ingest.push_rtp(now, pkt)?;
            self.events.extend(track.ingress_event(
                now,
                &mut self.interleave,
                &mut self.record_sync,
                out,
            ));
        }
        track.sync_obs(now, false);
        self.peer_activity(now);
        Ok(())
    }
}

fn extract_bandwidth_kbps(media: &SDPMediaDescription) -> Option<u64> {
    media.bandwidth.iter().find_map(|bw| {
        if matches!(bw.bw_type, SDPBandwidthType::AS) {
            Some(bw.bandwidth)
        } else {
            None
        }
    })
}
