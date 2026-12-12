//! RTP and RTCP processing for negotiated recording and playback tracks.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use rtp_adapter::engine::{RtpEgressTrackEngine, RtpIngestTrackEngine};
use rtp_formats::{
    packet::RtpTrivialPacket,
    rtcp::{RtcpPacket, feedback::RtcpFeedbackPacket},
};
use rtp_session::{clock::ClockAnchor, mux::RtpFeedbackEvent, track_engine::RtpTrackEngine};
use rtsp_formats::{
    RtspMessage, header::transport::TransportHeader, interleaved::RtspInterleavedPacket,
};
use sdp_formats::session::{SDPBandwidthType, SDPMediaDescription, SDPMediaType};
use stream_center::gop::MediaFrame;
use tokio_util::{bytes::Bytes, codec::Encoder};
use wire_codec::WireEncode;

use super::{RtspEngineEvent, RtspEngineMode, RtspServerEngine, RtspSetupPlan, RtspUdpDatagram};
use crate::{SERVER_AGENT, errors::RtspServerResult, obs::RtspTrackObs};

const DEFAULT_RTSP_RTP_MTU: usize = 1400;
const DEFAULT_INGEST_REORDER_CAP: usize = 200;
const DEFAULT_INGEST_MAX_GAP_WAIT: Duration = Duration::from_millis(120);
const OBS_SNAPSHOT_SYNC_INTERVAL: Duration = Duration::from_millis(200);

enum TrackCodecPipeline {
    Record(Box<RtpIngestTrackEngine>),
    Play(RtpEgressTrackEngine),
}

pub(super) struct RtspTrackState {
    control_uri: String,
    media_type: SDPMediaType,
    interleaved: Option<(u8, u8)>,
    rtp_engine: RtpTrackEngine,
    pipeline: TrackCodecPipeline,
    remote_ssrc: Option<u32>,
    track_obs: Arc<RtspTrackObs>,
    first_obs_synced: bool,
    last_obs_sync: Instant,
}

impl RtspTrackState {
    pub(super) fn new(
        plan: &RtspSetupPlan<'_>,
        server_transport: &TransportHeader,
        anchor: ClockAnchor,
        local_ssrc: u32,
        initial_rtcp_jitter: f64,
    ) -> RtspServerResult<Self> {
        let now = anchor.mono;
        let fmtp = plan.media_sdp.get_fmtp();
        let pipeline = if plan.is_record {
            TrackCodecPipeline::Record(Box::new(RtpIngestTrackEngine::from_sdp(
                plan.media_sdp.media_line.media_type.clone(),
                &plan.rtpmap,
                fmtp.as_ref(),
                DEFAULT_INGEST_REORDER_CAP,
                DEFAULT_INGEST_MAX_GAP_WAIT,
            )?))
        } else {
            TrackCodecPipeline::Play(RtpEgressTrackEngine::from_sdp(
                local_ssrc,
                &plan.rtpmap,
                fmtp.as_ref(),
                DEFAULT_RTSP_RTP_MTU,
            )?)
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
            Some(SERVER_AGENT.to_owned()),
            history_cap,
            anchor,
            initial_rtcp_jitter,
        )
        .with_codec(plan.rtpmap.payload_type, plan.rtpmap.encoding_name.clone());
        let track_obs = Arc::new(RtspTrackObs::new(
            plan.control_uri.clone(),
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
            rtp_engine,
            pipeline,
            remote_ssrc: None,
            track_obs,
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

    pub(super) fn is_record(&self) -> bool {
        matches!(self.pipeline, TrackCodecPipeline::Record(_))
    }

    fn sync_obs(&mut self, now: Instant, force: bool) {
        if !force
            && self.first_obs_synced
            && now.saturating_duration_since(self.last_obs_sync) < OBS_SNAPSHOT_SYNC_INTERVAL
        {
            return;
        }
        self.first_obs_synced = true;
        self.last_obs_sync = now;
        if self.is_record() {
            let snap = self.rtp_engine.inspect_inbound(self.remote_ssrc, now);
            self.track_obs.set_inbound_snapshot(snap);
        } else {
            let snap = self.rtp_engine.inspect_outbound(now);
            self.track_obs.set_outbound_snapshot(snap);
        }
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

    /// Return the earliest monotonic deadline across all tracks' periodic RTCP timers
    /// and any `Record` track's RTP sequence-gap watchdog.
    pub fn poll_timeout(&self) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        let mut consider = |deadline: Instant| {
            earliest = Some(match earliest {
                Some(cur) => cur.min(deadline),
                None => deadline,
            });
        };

        for track in &self.tracks {
            consider(track.rtp_engine.poll_timeout());
            if let TrackCodecPipeline::Record(ref ingest) = track.pipeline
                && let Some(wd) = ingest.poll_timeout()
            {
                consider(wd);
            }
        }
        earliest
    }

    /// Advance all periodic RTCP `SR`/`RR` timers and `Record` gap watchdogs due at `now`.
    pub fn handle_timeout(
        &mut self,
        now: Instant,
        rtcp_jitter_factor: f64,
    ) -> RtspServerResult<()> {
        let mut flushed_frames = Vec::new();

        for idx in 0..self.tracks.len() {
            if let Some(compound) = self.tracks[idx]
                .rtp_engine
                .poll_rtcp(now, rtcp_jitter_factor)?
            {
                let raw = compound.encode_to_bytes()?;
                self.enqueue_track_packet(idx, true, raw)?;
                self.tracks[idx].sync_obs(now, true);
            }

            let (inband_updated, mut frames) = match self.tracks[idx].pipeline {
                TrackCodecPipeline::Record(ref mut ingest) => {
                    let out = ingest.poll_watchdog(now)?;
                    (out.inband_config_updated, out.frames)
                }
                TrackCodecPipeline::Play(_) => (false, Vec::new()),
            };
            if inband_updated {
                self.tracks[idx].track_obs.on_inband_config_updated();
            }
            flushed_frames.append(&mut frames);
        }

        if !flushed_frames.is_empty() {
            self.events
                .push_back(RtspEngineEvent::IngressMediaFrames(flushed_frames));
        }
        Ok(())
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
            let Some(remote_ssrc) = self.tracks[idx].remote_ssrc else {
                continue;
            };
            if !self.tracks[idx].is_record()
                || !matches!(self.tracks[idx].media_type, SDPMediaType::Video)
            {
                continue;
            }
            let pli = self.tracks[idx].rtp_engine.build_pli(remote_ssrc);
            let compound = self.tracks[idx].rtp_engine.build_rtcp_report(
                now,
                rtcp_jitter_factor,
                vec![RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli))],
            )?;
            let raw = compound.encode_to_bytes()?;
            self.enqueue_track_packet(idx, true, raw)?;
            self.tracks[idx].sync_obs(now, true);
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

        let is_video = frame.is_video();
        let is_audio = frame.is_audio();
        let ingested_at = frame.ingested_at();
        let is_coded_video = matches!(&frame, MediaFrame::Video { .. });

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
            let packets = match self.tracks[idx].pipeline {
                TrackCodecPipeline::Play(ref mut egress) => egress.packetize_frame(track_frame)?,
                TrackCodecPipeline::Record(_) => continue,
            };
            if packets.is_empty() {
                continue;
            }
            for pkt in &packets {
                self.tracks[idx].rtp_engine.on_outbound_rtp(now, pkt);
                let raw = pkt.encode_to_bytes()?;
                self.enqueue_track_packet(idx, false, raw)?;
            }
            self.tracks[idx]
                .track_obs
                .on_egress_frame_sent(now, ingested_at, is_coded_video);
            self.tracks[idx].sync_obs(now, false);
        }

        Ok(())
    }

    pub(super) fn handle_interleaved_packet(
        &mut self,
        now: Instant,
        interleaved: RtspInterleavedPacket,
    ) -> RtspServerResult<()> {
        let Some((track_index, is_rtcp)) = self.interleaved_channels.lookup(interleaved.channel_id)
        else {
            tracing::warn!(
                "received interleaved packet for unknown channel_id={}",
                interleaved.channel_id
            );
            return Ok(());
        };
        self.process_track_bytes(now, track_index, is_rtcp, &interleaved.payload)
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

        if is_rtcp {
            match track.rtp_engine.on_inbound_rtcp_bytes(now, data) {
                Ok((_, feedback_events)) => {
                    let mut retransmit: Vec<RtpTrivialPacket> = Vec::new();
                    let mut request_keyframe = false;
                    for fb in feedback_events {
                        match fb {
                            RtpFeedbackEvent::Nack {
                                retransmit_packets, ..
                            } => {
                                retransmit.extend(retransmit_packets);
                            }
                            RtpFeedbackEvent::Pli { .. } | RtpFeedbackEvent::Fir { .. } => {
                                request_keyframe = true;
                            }
                        }
                    }
                    track.sync_obs(now, true);
                    for pkt in retransmit {
                        let raw = pkt.encode_to_bytes()?;
                        self.enqueue_track_packet(track_index, false, raw)?;
                    }
                    if request_keyframe {
                        self.events.push_back(RtspEngineEvent::KeyFrameRequested);
                    }
                }
                Err(err) => {
                    tracing::debug!(
                        "ignoring malformed RTCP packet on RTSP track {}: {}",
                        track.control_uri,
                        err
                    );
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
                tracing::debug!(
                    "ignoring malformed RTP packet on RTSP track {}: {}",
                    track.control_uri,
                    err
                );
                return Ok(());
            }
        };
        track.remote_ssrc = Some(pkt.header.ssrc);

        let out = match track.pipeline {
            TrackCodecPipeline::Record(ref mut ingest) => Some(ingest.push_rtp(now, pkt)?),
            TrackCodecPipeline::Play(_) => None,
        };
        if let Some(out) = out {
            if out.inband_config_updated {
                track.track_obs.on_inband_config_updated();
            }
            if !out.frames.is_empty() {
                self.events
                    .push_back(RtspEngineEvent::IngressMediaFrames(out.frames));
            }
        }
        track.sync_obs(now, false);
        Ok(())
    }

    fn enqueue_track_packet(
        &mut self,
        track_index: usize,
        is_rtcp: bool,
        payload: Bytes,
    ) -> RtspServerResult<()> {
        let Some(track) = self.tracks.get(track_index) else {
            return Ok(());
        };
        if let Some((rtp_ch, rtcp_ch)) = track.interleaved {
            let channel_id = if is_rtcp { rtcp_ch } else { rtp_ch };
            self.codec.encode(
                RtspMessage::Interleaved(RtspInterleavedPacket {
                    channel_id,
                    payload,
                }),
                &mut self.out_buf,
            )?;
        } else {
            self.udp_out.push_back(RtspUdpDatagram {
                track_index,
                is_rtcp,
                payload,
            });
        }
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
