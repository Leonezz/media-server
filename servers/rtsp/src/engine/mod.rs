//! Pure Sans-I/O RTSP 1.0/2.0 server state machine (`RtspServerEngine`).
//!
//! Owns RTSP text + `$` interleaved framing (`RtspMessageFramed`), control middleware chain,
//! negotiated SDP & `Transport` state, and per-track lock-free [`RtpTrackEngine`] +
//! [`RtpIngestTrackEngine`] / [`RtpEgressTrackEngine`] pipelines for both TCP Interleaved
//! and UDP unicast transports.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use codec_common::{audio::AudioConfig, video::VideoConfig};
use rtp_adapter::engine::{RtpEgressTrackEngine, RtpIngestTrackEngine};
use rtp_formats::{
    codec::{
        av1::RtpAv1Fmtp,
        h264::paramters::{
            builder::RtpH264FmtpBuilder, packetization_mode::PacketizationMode,
            rfc6184::RtpH264Fmtp,
        },
        hevc::RtpHevcFmtp,
        mpeg4_generic::parameters::rfc3640::RtpMpeg4Fmtp,
        opus::RtpOpusFmtp,
    },
    packet::RtpTrivialPacket,
    payload_types::rtp_payload_type::{
        audio_get_rtp_clockrate, audio_get_rtp_encoding_name, get_audio_rtp_payload_type,
        get_video_rtp_payload_type, video_get_rtp_clockrate, video_get_rtp_encoding_name,
    },
    rtcp::{RtcpPacket, feedback::RtcpFeedbackPacket},
};
use rtp_session::{
    clock::ClockAnchor, mux::RtpFeedbackEvent, simple_statistics::RtpSessionSimpleStatistics,
    track_engine::RtpTrackEngine,
};
use rtsp_formats::{
    RtspMessage, RtspMessageFramed,
    consts::{
        methods::{RTSP_METHODS, RtspMethod},
        status::RtspStatus,
    },
    header::{
        RtspHeader,
        transport::{TransportCast, TransportHeader, TransportMode},
    },
    interleaved::RtspInterleavedPacket,
    request::RtspRequest,
    response::RtspResponse,
    sdp_extension::control::RtspSDPControl,
};
use sdp_formats::{
    attributes::{SDPAttribute, fmtp::FormatParameters, rtpmap::RtpMap},
    builder::{SdpBuilder, SdpMediaBuilder},
    session::{
        SDPAddrType, SDPAttrManager, SDPBandwidthType, SDPMediaDescription, SDPMediaProtocol,
        SDPMediaType, SDPNetType, Sdp,
    },
};
use server_utils::stream_properities::StreamProperties;
use stream_center::{events::StreamDescription, gop::MediaFrame};
use tokio_util::{
    bytes::{Buf, Bytes, BytesMut},
    codec::{Decoder, Encoder},
};
use url::Url;
use wire_codec::WireEncode;

use crate::{
    SERVER_AGENT,
    errors::{RtspServerError, RtspServerResult},
    middleware::RtspMiddleware,
    obs::RtspTrackObs,
    rtsp_server_simple_response,
};

const DEFAULT_RTSP_RTP_MTU: usize = 1400;
const DEFAULT_INGEST_REORDER_CAP: usize = 200;
const DEFAULT_INGEST_MAX_GAP_WAIT: Duration = Duration::from_millis(120);
const OBS_SNAPSHOT_SYNC_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtspEngineMode {
    Idle,
    PlaySetup,
    Playing,
    PublishSetup,
    Recording,
    Closed,
}

#[derive(Debug, Clone)]
pub struct RtspUdpDatagram {
    pub track_index: usize,
    pub is_rtcp: bool,
    pub payload: Bytes,
}

#[derive(Debug)]
pub enum RtspEngineEvent {
    /// Control request requiring async orchestration (`DESCRIBE`, `ANNOUNCE`, `SETUP`, `PLAY`, `TEARDOWN`).
    /// Once handled, the caller must invoke [`RtspServerEngine::send_response`].
    ControlRequest(RtspRequest),
    /// Depacketized media frames ready for `StreamCenter` ingestion.
    IngressMediaFrames(Vec<MediaFrame>),
    /// Downstream receiver sent RTCP `PLI` or `FIR` on a `Play` track.
    KeyFrameRequested,
}

#[derive(Debug, Clone)]
pub struct RtspSetupPlan {
    pub is_record: bool,
    pub is_tcp: bool,
    pub client_ports: Option<(u16, u16)>,
    pub requested_interleaved: Option<(u8, u8)>,
    pub control_uri: String,
    pub media_sdp: SDPMediaDescription,
    pub rtpmap: RtpMap,
    pub transport: TransportHeader,
}

pub struct RtspSetupCommit {
    pub track_index: usize,
    pub is_tcp: bool,
    pub server_transport: TransportHeader,
    pub track_obs: Arc<RtspTrackObs>,
    pub response: RtspResponse,
}

enum TrackCodecPipeline {
    Record(Box<RtpIngestTrackEngine>),
    Play(RtpEgressTrackEngine),
}

struct RtspTrackState {
    control_uri: String,
    media_type: SDPMediaType,
    is_tcp: bool,
    interleaved: Option<(u8, u8)>,
    rtp_engine: RtpTrackEngine,
    pipeline: TrackCodecPipeline,
    remote_ssrc: Option<u32>,
    track_obs: Arc<RtspTrackObs>,
    first_obs_synced: bool,
    last_obs_sync: Instant,
}

impl RtspTrackState {
    fn is_record(&self) -> bool {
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

pub struct RtspServerEngine {
    anchor: ClockAnchor,
    codec: RtspMessageFramed,
    in_buf: BytesMut,
    out_buf: BytesMut,
    udp_out: VecDeque<RtspUdpDatagram>,
    events: VecDeque<RtspEngineEvent>,
    middlewares: Vec<Box<dyn RtspMiddleware + Send>>,
    sdp: Option<Sdp>,
    range: Option<String>,
    session_id: Option<String>,
    timeout_ms: u64,
    stream_properties: Option<StreamProperties>,
    mode: RtspEngineMode,
    first_video_keyframe_sent: bool,
    awaiting_control_response: bool,
    tracks: Vec<RtspTrackState>,
    interleaved_channels: HashMap<u8, (usize, bool)>,
    next_interleaved_channel: u8,
}

impl std::fmt::Debug for RtspServerEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtspServerEngine")
            .field("session_id", &self.session_id)
            .field("mode", &self.mode)
            .field("tracks", &self.tracks.len())
            .field("in_buf_len", &self.in_buf.len())
            .field("out_buf_len", &self.out_buf.len())
            .finish()
    }
}

impl RtspServerEngine {
    pub fn new(anchor: ClockAnchor) -> Self {
        Self {
            anchor,
            codec: RtspMessageFramed,
            in_buf: BytesMut::with_capacity(16 * 1024),
            out_buf: BytesMut::with_capacity(32 * 1024),
            udp_out: VecDeque::new(),
            events: VecDeque::new(),
            middlewares: Vec::new(),
            sdp: None,
            range: None,
            session_id: None,
            timeout_ms: 60_000,
            stream_properties: None,
            mode: RtspEngineMode::Idle,
            first_video_keyframe_sent: false,
            awaiting_control_response: false,
            tracks: Vec::new(),
            interleaved_channels: HashMap::new(),
            next_interleaved_channel: 0,
        }
    }

    pub fn add_middleware(&mut self, middleware: Box<dyn RtspMiddleware + Send>) {
        self.middlewares.push(middleware);
    }

    #[inline]
    pub fn mode(&self) -> RtspEngineMode {
        self.mode
    }

    #[inline]
    pub fn is_playing(&self) -> bool {
        self.mode == RtspEngineMode::Playing
    }

    #[inline]
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    #[inline]
    pub fn sdp(&self) -> Option<&Sdp> {
        self.sdp.as_ref()
    }

    pub fn set_sdp(&mut self, sdp: Sdp) {
        self.sdp = Some(sdp);
    }

    #[inline]
    pub fn stream_properties(&self) -> Option<&StreamProperties> {
        self.stream_properties.as_ref()
    }

    /// Validate that `props` matches any previously bound stream on this RTSP connection,
    /// storing it if not yet bound. Returns `Err(RtspResponse)` on conflict.
    pub fn bind_stream_properties(&mut self, props: StreamProperties) -> Result<(), RtspResponse> {
        if let Some(existing) = self.stream_properties.as_ref()
            && (existing.app != props.app || existing.stream_name != props.stream_name)
        {
            return Err(rtsp_server_simple_response(RtspStatus::SessionNotFound));
        }
        self.stream_properties = Some(props);
        Ok(())
    }

    pub fn mark_playing(&mut self) {
        self.mode = RtspEngineMode::Playing;
    }

    /// Tear down all active RTP/RTCP tracks and reset session state.
    pub fn reset_on_teardown(&mut self) {
        self.tracks.clear();
        self.interleaved_channels.clear();
        self.next_interleaved_channel = 0;
        self.session_id = None;
        self.sdp = None;
        self.range = None;
        self.stream_properties = None;
        self.first_video_keyframe_sent = false;
        self.mode = RtspEngineMode::Closed;
    }

    #[inline]
    pub fn feed_inbound(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.in_buf.extend_from_slice(bytes);
        }
    }

    #[inline]
    pub fn out_buf(&self) -> &[u8] {
        &self.out_buf
    }

    #[inline]
    pub fn has_pending_outbound(&self) -> bool {
        !self.out_buf.is_empty()
    }

    #[inline]
    pub fn pending_outbound_len(&self) -> usize {
        self.out_buf.len()
    }

    #[inline]
    pub fn on_outbound_written(&mut self, n: usize) {
        self.out_buf.advance(n.min(self.out_buf.len()));
    }

    #[inline]
    pub fn pop_outbound_udp(&mut self) -> Option<RtspUdpDatagram> {
        self.udp_out.pop_front()
    }

    #[inline]
    pub fn has_pending_udp(&self) -> bool {
        !self.udp_out.is_empty()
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

    /// Step the RTSP framing & protocol state machine, returning the next ready event if any.
    pub fn step(&mut self, now: Instant) -> RtspServerResult<Option<RtspEngineEvent>> {
        loop {
            if let Some(ev) = self.events.pop_front() {
                return Ok(Some(ev));
            }
            if self.awaiting_control_response {
                return Ok(None);
            }
            let Some(msg) = self.codec.decode(&mut self.in_buf)? else {
                return Ok(None);
            };

            match msg {
                RtspMessage::Interleaved(interleaved) => {
                    self.handle_interleaved_packet(now, interleaved)?;
                }
                RtspMessage::Response(response) => {
                    tracing::debug!("received rtsp response from peer: {:?}", response);
                }
                RtspMessage::Request(request) => {
                    let request = self.run_pre_request(request)?;
                    if !self.validate_request_session(&request) {
                        self.encode_response_for_request(
                            &request,
                            rtsp_server_simple_response(RtspStatus::SessionNotFound),
                        )?;
                        continue;
                    }

                    match request.method() {
                        RtspMethod::Options => {
                            let resp = RtspResponse::builder()
                                .status(RtspStatus::OK)
                                .header(RtspHeader::Public, RTSP_METHODS.join(","))
                                .build()?;
                            self.encode_response_for_request(&request, resp)?;
                        }
                        RtspMethod::Pause
                        | RtspMethod::GetParameter
                        | RtspMethod::SetParameter
                        | RtspMethod::PlayNotify
                        | RtspMethod::Redirect => {
                            self.encode_response_for_request(
                                &request,
                                rtsp_server_simple_response(RtspStatus::OK),
                            )?;
                        }
                        RtspMethod::Record => {
                            if let Some(range) = request.headers().get_unique(RtspHeader::Range) {
                                self.range = Some(range.to_owned());
                            }
                            self.mode = RtspEngineMode::Recording;
                            let mut builder = RtspResponse::builder().status(RtspStatus::OK);
                            if let Some(ref range) = self.range {
                                builder = builder.header(RtspHeader::Range, range);
                            }
                            self.encode_response_for_request(&request, builder.build()?)?;
                        }
                        RtspMethod::Describe
                        | RtspMethod::Announce
                        | RtspMethod::Setup
                        | RtspMethod::Play
                        | RtspMethod::TearDown => {
                            self.awaiting_control_response = true;
                            return Ok(Some(RtspEngineEvent::ControlRequest(request)));
                        }
                    }
                }
            }
        }
    }

    /// Encode and queue an RTSP response to an outstanding [`RtspEngineEvent::ControlRequest`].
    pub fn send_response(
        &mut self,
        request: &RtspRequest,
        response: RtspResponse,
    ) -> RtspServerResult<()> {
        self.awaiting_control_response = false;
        self.encode_response_for_request(request, response)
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
        let has_video_track = self
            .tracks
            .iter()
            .any(|t| !t.is_record() && matches!(t.media_type, SDPMediaType::Video));
        if has_video_track
            && !self.first_video_keyframe_sent
            && !frame.is_sequence_header()
            && !frame.is_video_key_frame()
        {
            return Ok(());
        }
        if !self.first_video_keyframe_sent && frame.is_video_key_frame() {
            self.first_video_keyframe_sent = true;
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

    /// Validate a `SETUP` request against the current session SDP and transport profile.
    pub fn prepare_setup(&self, request: &RtspRequest) -> Result<RtspSetupPlan, RtspResponse> {
        let Some(transport) = request.headers().transport() else {
            return Err(rtsp_server_simple_response(
                RtspStatus::UnsupportedTransport,
            ));
        };
        let Some(profile) = transport.profile else {
            return Err(rtsp_server_simple_response(
                RtspStatus::UnsupportedTransport,
            ));
        };
        if !profile.is_tcp() && !profile.is_udp() {
            return Err(rtsp_server_simple_response(
                RtspStatus::UnsupportedTransport,
            ));
        }

        let is_record = match transport.mode.first() {
            None | Some(TransportMode::Play) => false,
            Some(TransportMode::Record) => true,
            Some(TransportMode::Other(_)) => {
                return Err(rtsp_server_simple_response(
                    RtspStatus::UnsupportedTransport,
                ));
            }
        };

        match (is_record, self.mode) {
            (true, RtspEngineMode::PlaySetup | RtspEngineMode::Playing)
            | (false, RtspEngineMode::PublishSetup | RtspEngineMode::Recording) => {
                return Err(rtsp_server_simple_response(
                    RtspStatus::MethodNotValidInThisState,
                ));
            }
            _ => {}
        }

        let Some(ref sdp) = self.sdp else {
            return Err(rtsp_server_simple_response(RtspStatus::NotAcceptable));
        };

        let is_tcp = profile.is_tcp();
        let client_ports = if !is_tcp {
            let Some(ports) = transport.client_port else {
                return Err(rtsp_server_simple_response(
                    RtspStatus::UnsupportedTransport,
                ));
            };
            Some(ports)
        } else {
            None
        };

        let mut matched: Option<(String, SDPMediaDescription, RtpMap)> = None;
        for media in &sdp.media_description {
            let Some(control) = extract_media_control(media) else {
                continue;
            };
            if !control_matches_uri(&control, request.uri()) {
                continue;
            }
            let Some(rtpmap) = media.get_rtp_map() else {
                continue;
            };
            matched = Some((control.to_string(), media.clone(), rtpmap));
            break;
        }

        let Some((control_uri, media_sdp, rtpmap)) = matched else {
            return Err(rtsp_server_simple_response(RtspStatus::NotFound));
        };

        if !matches!(
            media_sdp.media_line.media_type,
            SDPMediaType::Audio | SDPMediaType::Video
        ) {
            return Err(rtsp_server_simple_response(RtspStatus::BadRequest));
        }

        Ok(RtspSetupPlan {
            is_record,
            is_tcp,
            client_ports,
            requested_interleaved: transport.interleaved,
            control_uri,
            media_sdp,
            rtpmap,
            transport,
        })
    }

    /// Commit a validated [`RtspSetupPlan`], instantiating its Sans-I/O [`RtpTrackEngine`] and
    /// codec depacketizer/packetizer, registering interleaved channels (or UDP server ports),
    /// and building the `200 OK` `SETUP` response.
    pub fn commit_setup(
        &mut self,
        now: Instant,
        plan: RtspSetupPlan,
        local_ssrc: u32,
        new_session_id: String,
        udp_server_ports: Option<(u16, u16)>,
        initial_rtcp_jitter: f64,
    ) -> RtspServerResult<RtspSetupCommit> {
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

        let mut rtp_engine = RtpTrackEngine::new_with_jitter(
            local_ssrc,
            clock_rate,
            session_bw_bytes_per_sec,
            Some(SERVER_AGENT.to_owned()),
            history_cap,
            self.anchor.reanchor_at(now),
            initial_rtcp_jitter,
        )
        .with_codec(plan.rtpmap.payload_type, plan.rtpmap.encoding_name.clone());

        // Retain `RtpSessionSimpleStatistics` observer parity when trace metrics are inspected.
        let _ = RtpSessionSimpleStatistics::new;

        let mut server_transport = plan.transport.clone();
        server_transport.cast.get_or_insert(TransportCast::Unicast);

        let interleaved = if plan.is_tcp {
            let (rtp_ch, rtcp_ch) = self.allocate_interleaved_channels(plan.requested_interleaved);
            server_transport.interleaved = Some((rtp_ch, rtcp_ch));
            server_transport.server_port = None;
            Some((rtp_ch, rtcp_ch))
        } else {
            let Some(ports) = udp_server_ports else {
                return Err(RtspServerError::InvalidTransport(
                    "UDP SETUP commit requires bound server_port pair".to_owned(),
                ));
            };
            server_transport.server_port = Some(ports);
            None
        };

        let track_obs = Arc::new(RtspTrackObs::new(
            plan.control_uri.clone(),
            format!("{:?}", plan.media_sdp.media_line.media_type),
            plan.rtpmap.encoding_name.clone(),
            plan.rtpmap.payload_type,
            plan.is_record,
            &server_transport,
        ));

        // Seed initial RTP snapshot so control-plane introspection immediately reflects SSRC & codec.
        if plan.is_record {
            track_obs.set_inbound_snapshot(rtp_engine.inspect_inbound(None, now));
        } else {
            track_obs.set_outbound_snapshot(rtp_engine.inspect_outbound(now));
        }
        let _ = &mut rtp_engine;

        let track_index = self.tracks.len();
        if let Some((rtp_ch, rtcp_ch)) = interleaved {
            self.interleaved_channels
                .insert(rtp_ch, (track_index, false));
            if rtcp_ch != rtp_ch {
                self.interleaved_channels
                    .insert(rtcp_ch, (track_index, true));
            }
        }

        self.tracks.push(RtspTrackState {
            control_uri: plan.control_uri,
            media_type: plan.media_sdp.media_line.media_type,
            is_tcp: plan.is_tcp,
            interleaved,
            rtp_engine,
            pipeline,
            remote_ssrc: None,
            track_obs: Arc::clone(&track_obs),
            first_obs_synced: false,
            last_obs_sync: now,
        });

        if self.session_id.is_none() {
            self.session_id = Some(new_session_id);
        }
        if plan.is_record {
            if self.mode == RtspEngineMode::Idle {
                self.mode = RtspEngineMode::PublishSetup;
            }
        } else if self.mode == RtspEngineMode::Idle {
            self.mode = RtspEngineMode::PlaySetup;
        }

        let sid = self.session_id.as_deref().unwrap_or_default();
        let timeout_secs = self.timeout_ms / 1000;
        let response = RtspResponse::builder()
            .header(RtspHeader::Transport, format!("{}", server_transport))
            .header(RtspHeader::Session, format!("{};timeout={}", sid, timeout_secs))
            .header(RtspHeader::AcceptRanges, "npt")
            .header(
                RtspHeader::MediaProperties,
                "Random Access: No-Seeking, Content Modifications: TimeProgressing, Retention: Time-Duration=0.0",
            )
            .ok()
            .build()?;

        Ok(RtspSetupCommit {
            track_index,
            is_tcp: plan.is_tcp,
            server_transport,
            track_obs,
            response,
        })
    }

    fn validate_request_session(&self, request: &RtspRequest) -> bool {
        let req_session = request
            .headers()
            .get_unique(RtspHeader::Session)
            .map(|s| s.split(';').next().unwrap_or(s.as_str()).trim());

        match (&self.session_id, req_session) {
            (None, None) => true,
            (None, Some(_)) => false,
            (Some(active_sid), Some(req_sid)) => active_sid == req_sid,
            (Some(_), None) => {
                matches!(request.method(), RtspMethod::Options | RtspMethod::Describe)
            }
        }
    }

    fn run_pre_request(&mut self, request: RtspRequest) -> RtspServerResult<RtspRequest> {
        self.middlewares
            .iter_mut()
            .try_fold(request, |req, mid| mid.pre_request(req))
    }

    fn run_pre_response(
        &mut self,
        request: &RtspRequest,
        response: RtspResponse,
    ) -> RtspServerResult<RtspResponse> {
        self.middlewares
            .iter_mut()
            .try_fold(response, |res, mid| mid.pre_response(request, res))
    }

    fn encode_response_for_request(
        &mut self,
        request: &RtspRequest,
        response: RtspResponse,
    ) -> RtspServerResult<()> {
        let mut response = self.run_pre_response(request, response)?;
        if let Some(ref session_id) = self.session_id
            && !request.headers().contains(RtspHeader::Session)
            && !response.headers().contains(RtspHeader::Session)
        {
            response.headers_mut().push(RtspHeader::Session, session_id);
        }
        self.codec
            .encode(RtspMessage::Response(response), &mut self.out_buf)?;
        Ok(())
    }

    fn allocate_interleaved_channels(&mut self, requested: Option<(u8, u8)>) -> (u8, u8) {
        if let Some((rtp_ch, rtcp_ch)) = requested
            && !self.interleaved_channels.contains_key(&rtp_ch)
            && (rtp_ch == rtcp_ch || !self.interleaved_channels.contains_key(&rtcp_ch))
        {
            let max_ch = rtp_ch.max(rtcp_ch);
            if max_ch >= self.next_interleaved_channel {
                self.next_interleaved_channel = max_ch.saturating_add(1);
            }
            return (rtp_ch, rtcp_ch);
        }

        while self
            .interleaved_channels
            .contains_key(&self.next_interleaved_channel)
            || self
                .interleaved_channels
                .contains_key(&self.next_interleaved_channel.saturating_add(1))
        {
            self.next_interleaved_channel = self.next_interleaved_channel.saturating_add(2);
        }
        let rtp_ch = self.next_interleaved_channel;
        let rtcp_ch = rtp_ch.saturating_add(1);
        self.next_interleaved_channel = rtp_ch.saturating_add(2);
        (rtp_ch, rtcp_ch)
    }

    fn handle_interleaved_packet(
        &mut self,
        now: Instant,
        interleaved: RtspInterleavedPacket,
    ) -> RtspServerResult<()> {
        let Some(&(track_index, is_rtcp)) = self.interleaved_channels.get(&interleaved.channel_id)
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
        if track.is_tcp {
            let (rtp_ch, rtcp_ch) = track.interleaved.unwrap_or((0, 1));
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

/// Pure function building an RFC 8866 / RFC 2326 `DESCRIBE` SDP across all 7 supported codecs
/// (`H.264`, `HEVC`, `VP8`, `VP9`, `AV1`, `AAC`, `Opus`).
pub fn build_describe_sdp(media_description: &StreamDescription) -> RtspServerResult<Sdp> {
    let mut sdp_builder = SdpBuilder::new()
        .version(0)
        .origin_user_name("-".to_owned())
        .origin_session_id(0)
        .origin_session_version(0)
        .origin_net_type(SDPNetType::IN)
        .origin_addr_type(SDPAddrType::IP4)
        .origin_unicast_address("0.0.0.0".to_owned())
        .session_name(format!("{}", media_description.stream_id))
        .attribute_extension(RtspSDPControl::Asterisk)
        .time_info(0, 0, vec![]);

    if media_description.has_audio
        && let Some(ref audio_config) = media_description.audio_conifg
    {
        let codec_id = audio_config.into();
        let payload_type = get_audio_rtp_payload_type(codec_id).ok_or_else(|| {
            RtspServerError::CodecParametersError(format!("unsupported audio codec: {codec_id:?}"))
        })?;
        let encoding_name = audio_get_rtp_encoding_name(codec_id).ok_or_else(|| {
            RtspServerError::CodecParametersError(format!("missing audio encoding: {codec_id:?}"))
        })?;
        let clock_rate = audio_get_rtp_clockrate(codec_id).ok_or_else(|| {
            RtspServerError::CodecParametersError(format!("missing audio clockrate: {codec_id:?}"))
        })?;
        let encoding_params =
            (codec_id == codec_common::audio::AudioCodecCommon::OPUS).then_some(2);

        let mut audio_sdp = SdpMediaBuilder::new()
            .media_type(SDPMediaType::Audio)
            .port(0.into())
            .protocol(SDPMediaProtocol::RtpAvp)
            .media_format(payload_type.to_string())
            .attribute_extension(RtspSDPControl::Relative("control=audio".to_owned()))
            .rtpmap(RtpMap {
                payload_type,
                encoding_name: encoding_name.to_owned(),
                clock_rate,
                encoding_params,
            });

        match audio_config {
            AudioConfig::AAC(aac_config) => {
                let audio_fmtp: RtpMpeg4Fmtp = aac_config.as_ref().try_into()?;
                audio_sdp = audio_sdp.fmtp(FormatParameters {
                    fmt: payload_type,
                    params: format!("{}", audio_fmtp),
                });
            }
            AudioConfig::Opus(opus_config) => {
                let audio_fmtp = RtpOpusFmtp::from(opus_config);
                audio_sdp = audio_sdp.fmtp(FormatParameters {
                    fmt: payload_type,
                    params: audio_fmtp.to_string(),
                });
            }
        }
        sdp_builder = sdp_builder.media_description(audio_sdp.build());
    }

    if media_description.has_video
        && let Some(ref video_config) = media_description.video_config
    {
        let codec_id = video_config.into();
        let payload_type = get_video_rtp_payload_type(codec_id).ok_or_else(|| {
            RtspServerError::CodecParametersError(format!("unsupported video codec: {codec_id:?}"))
        })?;
        let encoding_name = video_get_rtp_encoding_name(codec_id).ok_or_else(|| {
            RtspServerError::CodecParametersError(format!("missing video encoding: {codec_id:?}"))
        })?;
        let clock_rate = video_get_rtp_clockrate(codec_id).ok_or_else(|| {
            RtspServerError::CodecParametersError(format!("missing video clockrate: {codec_id:?}"))
        })?;

        let mut video_sdp = SdpMediaBuilder::new()
            .media_type(SDPMediaType::Video)
            .port(0.into())
            .protocol(SDPMediaProtocol::RtpAvp)
            .media_format(payload_type.to_string())
            .attribute_extension(RtspSDPControl::Relative("control=video".to_owned()))
            .rtpmap(RtpMap {
                payload_type,
                encoding_name: encoding_name.to_owned(),
                clock_rate,
                encoding_params: None,
            });

        match video_config {
            VideoConfig::H264(h264_config) => {
                let mut video_fmtp: RtpH264Fmtp = RtpH264FmtpBuilder::from(h264_config.as_ref())
                    .packetization_mode(PacketizationMode::NonInterleaved)
                    .build();
                video_fmtp.fmt = payload_type;
                video_sdp = video_sdp.fmtp(FormatParameters::from(video_fmtp));
            }
            VideoConfig::Hevc(hevc_config) => {
                let params = RtpHevcFmtp::from(hevc_config.as_ref()).to_string();
                if !params.is_empty() {
                    video_sdp = video_sdp.fmtp(FormatParameters {
                        fmt: payload_type,
                        params,
                    });
                }
            }
            VideoConfig::Av1(av1_config) => {
                let params = RtpAv1Fmtp::from(&av1_config.av1c).to_string();
                if !params.is_empty() {
                    video_sdp = video_sdp.fmtp(FormatParameters {
                        fmt: payload_type,
                        params,
                    });
                }
            }
            VideoConfig::Vp8(_) => {}
            VideoConfig::Vp9(vp9_config) => {
                video_sdp = video_sdp.fmtp(FormatParameters {
                    fmt: payload_type,
                    params: format!("profile-id={}", vp9_config.vpcc.profile.as_u8()),
                });
            }
        }
        sdp_builder = sdp_builder.media_description(video_sdp.build());
    }

    Ok(sdp_builder.build())
}

fn extract_media_control(media: &SDPMediaDescription) -> Option<RtspSDPControl> {
    if let Some(ctrl) = media.get_extension_attr::<RtspSDPControl>() {
        return Some(ctrl);
    }
    media.attributes.iter().find_map(|attr| {
        if let SDPAttribute::Trivial(trivial) = attr
            && trivial.name == "control"
        {
            RtspSDPControl::try_from(trivial).ok()
        } else {
            None
        }
    })
}

fn control_matches_uri(control: &RtspSDPControl, uri: &Url) -> bool {
    match control {
        RtspSDPControl::Absolute(ctrl_url) => {
            ctrl_url.path() == uri.path() || ctrl_url.as_str() == uri.as_str()
        }
        RtspSDPControl::Relative(rel) => {
            uri.path().contains(rel.as_str()) || uri.as_str().ends_with(rel.as_str())
        }
        RtspSDPControl::Asterisk => true,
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

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
    };
    use rtp_formats::{
        header::RtpHeaderBuilder,
        rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket},
    };
    use rtsp_formats::consts::version::RtspVersion;
    use wire_codec::WireDecode;

    use super::*;
    use crate::middleware::response_header_appender::ResponseHeaderAppender;

    const VP8_ANNOUNCE_SDP: &str = "v=0\r\n\
o=- 0 0 IN IP4 127.0.0.1\r\n\
s=SansIoTest\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
m=video 0 RTP/AVP 96\r\n\
b=AS:16\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=control:streamid=0\r\n";

    fn take_all_outbound_messages(engine: &mut RtspServerEngine) -> Vec<RtspMessage> {
        let mut buf = BytesMut::from(engine.out_buf());
        engine.on_outbound_written(buf.len());
        let mut codec = RtspMessageFramed;
        let mut msgs = Vec::new();
        while let Some(m) = codec.decode(&mut buf).unwrap() {
            msgs.push(m);
        }
        assert!(buf.is_empty());
        msgs
    }

    fn encode_client_msg(msg: RtspMessage) -> BytesMut {
        let mut buf = BytesMut::new();
        RtspMessageFramed.encode(msg, &mut buf).unwrap();
        buf
    }

    #[test]
    fn tcp_interleaved_publish_emits_frames_and_periodic_rtcp_rr_without_publisher_rtcp() {
        let t0 = Instant::now();
        let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
        let mut engine = RtspServerEngine::new(anchor);
        engine.add_middleware(Box::new(ResponseHeaderAppender));

        // 1. OPTIONS handled synchronously inside engine
        let options_req = RtspRequest::builder()
            .method(RtspMethod::Options)
            .uri("rtsp://127.0.0.1:8554/live/vp8".parse().unwrap())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "1")
            .build()
            .unwrap();
        engine.feed_inbound(&encode_client_msg(RtspMessage::Request(options_req)));
        assert!(engine.step(t0).unwrap().is_none());
        let msgs = take_all_outbound_messages(&mut engine);
        assert_eq!(msgs.len(), 1);
        match &msgs[0] {
            RtspMessage::Response(res) => assert_eq!(res.status(), RtspStatus::OK),
            other => panic!("expected OPTIONS 200 OK, got {other:?}"),
        }

        // 2. ANNOUNCE -> ControlRequest -> set_sdp + send_response
        let announce_req = RtspRequest::builder()
            .method(RtspMethod::Announce)
            .uri("rtsp://127.0.0.1:8554/live/vp8".parse().unwrap())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "2")
            .header(
                RtspHeader::ContentType,
                iana_formats::media_types::MIME_APPLICATION_SDP,
            )
            .body(VP8_ANNOUNCE_SDP.to_owned())
            .build()
            .unwrap();
        engine.feed_inbound(&encode_client_msg(RtspMessage::Request(announce_req)));
        let Some(RtspEngineEvent::ControlRequest(req)) = engine.step(t0).unwrap() else {
            panic!("expected ControlRequest(ANNOUNCE)");
        };
        let parsed_sdp: Sdp = req.body().as_ref().unwrap().parse().unwrap();
        engine.set_sdp(parsed_sdp);
        engine
            .send_response(&req, rtsp_server_simple_response(RtspStatus::OK))
            .unwrap();
        let _ = take_all_outbound_messages(&mut engine);

        // 3. SETUP (TCP Interleaved, mode=record)
        let setup_req = RtspRequest::builder()
            .method(RtspMethod::Setup)
            .uri("rtsp://127.0.0.1:8554/live/vp8/streamid=0".parse().unwrap())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "3")
            .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;mode=record")
            .build()
            .unwrap();
        engine.feed_inbound(&encode_client_msg(RtspMessage::Request(setup_req)));
        let Some(RtspEngineEvent::ControlRequest(req)) = engine.step(t0).unwrap() else {
            panic!("expected ControlRequest(SETUP)");
        };
        let plan = engine.prepare_setup(&req).expect("valid SETUP plan");
        assert!(plan.is_record && plan.is_tcp);
        let commit = engine
            .commit_setup(t0, plan, 0x7777_0001, "sess-1".to_owned(), None, 1.0)
            .unwrap();
        assert_eq!(commit.server_transport.interleaved, Some((0, 1)));
        engine.send_response(&req, commit.response).unwrap();
        let _ = take_all_outbound_messages(&mut engine);

        // 4. RECORD handled synchronously inside engine
        let record_req = RtspRequest::builder()
            .method(RtspMethod::Record)
            .uri("rtsp://127.0.0.1:8554/live/vp8".parse().unwrap())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "4")
            .header(RtspHeader::Session, "sess-1")
            .build()
            .unwrap();
        engine.feed_inbound(&encode_client_msg(RtspMessage::Request(record_req)));
        assert!(engine.step(t0).unwrap().is_none());
        assert_eq!(engine.mode(), RtspEngineMode::Recording);
        let _ = take_all_outbound_messages(&mut engine);

        // 5. Feed an interleaved VP8 RTP keyframe (320x240) on channel 0
        //    [0x10 (S=1, PartID=0), 3B VP8 frame tag 0x10 0x00 0x00, 0x9D 0x01 0x2A, 320x240 LE]
        let vp8_rtp_payload = Bytes::from_static(&[
            0x10, 0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00, 0xAA,
        ]);
        let rtp_pkt = RtpTrivialPacket::new(
            RtpHeaderBuilder::new()
                .payload_type(96)
                .marker(true)
                .sequence_number(1)
                .timestamp(90_000)
                .ssrc(0x9999_8888)
                .build(),
            vp8_rtp_payload,
        );
        let interleaved = RtspMessage::Interleaved(RtspInterleavedPacket {
            channel_id: 0,
            payload: rtp_pkt.encode_to_bytes().unwrap(),
        });
        engine.feed_inbound(&encode_client_msg(interleaved));
        let Some(RtspEngineEvent::IngressMediaFrames(frames)) =
            engine.step(t0 + Duration::from_millis(33)).unwrap()
        else {
            panic!("expected IngressMediaFrames");
        };
        assert_eq!(frames.len(), 2);
        assert!(matches!(frames[0], MediaFrame::VideoConfig { .. }));
        assert!(matches!(frames[1], MediaFrame::Video { .. }));

        // 6. Advance virtual monotonic clock to `poll_timeout()` (t0 + 2500ms) ->
        //    engine MUST emit an interleaved RTCP Receiver Report (RR) on channel 1
        //    even though publisher sent ZERO RTCP packets!
        let deadline = engine.poll_timeout().expect("RTCP timer armed");
        assert_eq!(deadline, t0 + Duration::from_millis(2500));
        engine.handle_timeout(deadline, 1.0).unwrap();

        let rtcp_msgs = take_all_outbound_messages(&mut engine);
        assert_eq!(rtcp_msgs.len(), 1);
        match &rtcp_msgs[0] {
            RtspMessage::Interleaved(pkt) => {
                assert_eq!(pkt.channel_id, 1);
                let compound = RtcpCompoundPacket::decode_from_slice(&pkt.payload).unwrap();
                let rr = compound
                    .packets()
                    .iter()
                    .find_map(|p| match p {
                        RtcpPacket::ReceiverReport(rr) => Some(rr),
                        _ => None,
                    })
                    .expect("expected RTCP ReceiverReport on channel 1");
                assert_eq!(rr.sender_ssrc, 0x7777_0001);
                assert_eq!(rr.report_blocks.len(), 1);
                assert_eq!(rr.report_blocks[0].ssrc, 0x9999_8888);
            }
            other => panic!("expected Interleaved RTCP RR, got {other:?}"),
        }
    }

    #[test]
    fn udp_play_egress_emits_rtp_and_periodic_rtcp_sr_datagrams() {
        let t0 = Instant::now();
        let anchor = ClockAnchor::new(t0, SystemTime::now());
        let mut engine = RtspServerEngine::new(anchor);

        let sdp: Sdp = "v=0\r\n\
o=- 0 0 IN IP4 0.0.0.0\r\n\
s=live/play\r\n\
t=0 0\r\n\
a=control:*\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=control:control=video\r\n"
            .parse()
            .unwrap();
        engine.set_sdp(sdp);

        let setup_req = RtspRequest::builder()
            .method(RtspMethod::Setup)
            .uri(
                "rtsp://127.0.0.1:8554/live/play/control=video"
                    .parse()
                    .unwrap(),
            )
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "2")
            .header(
                RtspHeader::Transport,
                "RTP/AVP;unicast;client_port=50000-50001",
            )
            .build()
            .unwrap();
        let plan = engine.prepare_setup(&setup_req).unwrap();
        assert!(!plan.is_record && !plan.is_tcp);
        assert_eq!(plan.client_ports, Some((50000, 50001)));

        let commit = engine
            .commit_setup(
                t0,
                plan,
                0x1234_5678,
                "play-sess".to_owned(),
                Some((60000, 60001)),
                1.0,
            )
            .unwrap();
        assert_eq!(commit.server_transport.server_port, Some((60000, 60001)));
        engine.mark_playing();

        // Non-keyframe before first keyframe must be gated
        let inter = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_ms(0),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[0x11, 0x00, 0x00, 0xAA]),
            },
        };
        engine.push_egress_frame(t0, inter).unwrap();
        assert!(engine.pop_outbound_udp().is_none());

        // First keyframe is packetized and queued on UDP RTP channel
        let kf = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(33),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[
                    0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00,
                ]),
            },
        };
        engine
            .push_egress_frame(t0 + Duration::from_millis(33), kf)
            .unwrap();
        let dgram = engine.pop_outbound_udp().expect("UDP RTP datagram emitted");
        assert_eq!(dgram.track_index, 0);
        assert!(!dgram.is_rtcp);

        // At t0 + 2500ms, periodic RTCP Sender Report (SR) is queued on UDP RTCP channel!
        engine
            .handle_timeout(t0 + Duration::from_millis(2500), 1.0)
            .unwrap();
        let rtcp_dgram = engine
            .pop_outbound_udp()
            .expect("UDP RTCP SR datagram emitted");
        assert_eq!(rtcp_dgram.track_index, 0);
        assert!(rtcp_dgram.is_rtcp);
        let compound = RtcpCompoundPacket::decode_from_slice(&rtcp_dgram.payload).unwrap();
        assert!(
            compound
                .packets()
                .iter()
                .any(|p| matches!(p, RtcpPacket::SenderReport(_)))
        );
    }
}
