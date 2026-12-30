//! Pure Sans-I/O RTSP 1.0/2.0 server state machine (`RtspServerEngine`).
//!
//! The engine owns framing, response construction, negotiated transport and RTP tracks.
//! The session driver supplies socket I/O and StreamCenter operations.

use std::{collections::VecDeque, time::Instant};

use rtp_session::clock::{ClockAnchor, SenderTimeline, local_cname};
use rtsp_formats::{
    RtspMessage, RtspMessageFramed,
    consts::{
        methods::{RTSP_METHODS, RtspMethod},
        status::RtspStatus,
    },
    header::RtspHeader,
    request::RtspRequest,
    response::RtspResponse,
};
use sdp_formats::session::Sdp;
use stream_center::gop::MediaFrame;
use tokio_util::{
    bytes::{Bytes, BytesMut},
    codec::{Decoder, Encoder},
};
use url::Url;

use crate::{errors::RtspServerResult, rtsp_server_simple_response};

mod egress;
mod media;
mod record;
mod setup;

use media::RtspTrackState;
use setup::InterleavedChannels;
pub use setup::{
    MulticastSetupParams, RtspSetupCommit, RtspSetupPlan, StagedSetup, build_describe_sdp,
    build_describe_sdp_with_options, build_describe_sdp_with_vvc_mode,
};

pub(crate) const SESSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtspEngineMode {
    Idle,
    PlaySetup,
    Playing,
    PublishSetup,
    Recording,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtspDirection {
    Play,
    Record,
}

struct Presentation {
    sdp: Sdp,
    aggregate: Url,
    direction: RtspDirection,
}

impl Presentation {
    fn same_authority(&self, uri: &Url) -> bool {
        // The url crate has no built-in default ports for RTSP or RTSPS.
        fn port(uri: &Url) -> Option<u16> {
            uri.port().or(match uri.scheme() {
                "rtsp" => Some(554),
                "rtsps" => Some(322),
                _ => None,
            })
        }
        self.aggregate.scheme() == uri.scheme()
            && self.aggregate.host() == uri.host()
            && port(&self.aggregate) == port(uri)
    }
}

#[derive(Debug)]
pub enum RtspUdpSendOutcome {
    Sent(usize),
    QueueExpired,
    SendTimedOut,
    Io(std::io::Error),
}

#[derive(Debug)]
#[must_use = "confirm UDP delivery through finish_udp"]
pub struct RtspUdpDatagram {
    pub deadline: Instant,
    enqueued_at: Instant,
    enqueued_depth: usize,
    generation: u64,
    completion: egress::Completion,
    pub track_index: usize,
    pub is_rtcp: bool,
    pub payload: Bytes,
}

#[cfg(test)]
impl RtspUdpDatagram {
    pub(crate) fn test_dummy(
        track_index: usize,
        is_rtcp: bool,
        deadline: Instant,
        payload: &'static [u8],
    ) -> Self {
        Self {
            deadline,
            enqueued_at: deadline,
            enqueued_depth: 1,
            generation: 0,
            completion: egress::Completion::Retransmit(rtp_formats::packet::RtpTrivialPacket::new(
                rtp_formats::header::RtpHeaderBuilder::new(96u8.try_into().unwrap()).build(),
                Bytes::from_static(payload),
            )),
            track_index,
            is_rtcp,
            payload: Bytes::from_static(payload),
        }
    }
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

pub struct RtspServerEngine {
    pub(crate) response_observer: Option<crate::obs::RtspResponseObserver>,
    pub(crate) obs_session_id: Option<String>,
    anchor: ClockAnchor,
    sender_timeline: SenderTimeline,
    cname: String,
    codec: RtspMessageFramed,
    in_buf: BytesMut,
    input_generation: u64,
    resume_input: bool,
    pending_samples: VecDeque<media::PendingSample>,
    out_buf: BytesMut,
    udp_out: VecDeque<RtspUdpDatagram>,
    udp_bytes: usize,
    generation: u64,
    tcp_accepted: u64,
    tcp_completions: VecDeque<(u64, usize, egress::Completion)>,
    events: VecDeque<RtspEngineEvent>,
    presentation: Option<Presentation>,
    session_id: Option<String>,
    idle_deadline: Option<Instant>,
    mode: RtspEngineMode,
    tls_control: bool,
    waiting_for_video_keyframe: bool,
    pending_request_at: Option<Instant>,
    tracks: Vec<RtspTrackState>,
    interleave: rtp_adapter::engine::RtpAvInterleave<()>,
    record_sync: record::RecordSync,
    interleaved_channels: InterleavedChannels,
    unknown_channels: yams_diagnostics::FailureCount,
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
            response_observer: None,
            obs_session_id: None,
            anchor,
            sender_timeline: SenderTimeline::default(),
            cname: local_cname(),
            codec: RtspMessageFramed::default(),
            in_buf: BytesMut::with_capacity(16 * 1024),
            input_generation: 0,
            resume_input: false,
            pending_samples: VecDeque::new(),
            out_buf: BytesMut::with_capacity(32 * 1024),
            udp_out: VecDeque::new(),
            udp_bytes: 0,
            generation: 0,
            tcp_accepted: 0,
            tcp_completions: VecDeque::new(),
            events: VecDeque::new(),
            presentation: None,
            session_id: None,
            idle_deadline: None,
            mode: RtspEngineMode::Idle,
            tls_control: false,
            waiting_for_video_keyframe: false,
            pending_request_at: None,
            tracks: Vec::new(),
            interleave: Default::default(),
            record_sync: record::RecordSync::default(),
            interleaved_channels: InterleavedChannels::default(),
            unknown_channels: Default::default(),
        }
    }

    #[inline]
    pub fn mode(&self) -> RtspEngineMode {
        self.mode
    }

    #[inline]
    pub fn set_tls_control(&mut self, enabled: bool) {
        self.tls_control = enabled;
    }

    #[inline]
    pub fn is_tls_control(&self) -> bool {
        self.tls_control
    }

    #[inline]
    pub fn is_playing(&self) -> bool {
        self.mode == RtspEngineMode::Playing
    }

    #[inline]
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Bind SDP, aggregate resource and direction together. A successful SETUP
    /// freezes this presentation until teardown or failed PLAY invalidates it.
    pub fn set_presentation(
        &mut self,
        sdp: Sdp,
        mut aggregate: Url,
        direction: RtspDirection,
    ) -> Result<(), RtspResponse> {
        if self.mode != RtspEngineMode::Idle {
            return Err(rtsp_server_simple_response(
                RtspStatus::MethodNotValidInThisState,
            ));
        }
        if !self.tls_control
            && (sdp
                .attributes
                .iter()
                .any(|a| matches!(a, sdp_formats::attributes::SDPAttribute::Crypto(_)))
                || sdp.media_description.iter().any(|m| {
                    m.media_line.protocol.is_savp()
                        || m.attributes
                            .iter()
                            .any(|a| matches!(a, sdp_formats::attributes::SDPAttribute::Crypto(_)))
                }))
        {
            return Err(rtsp_server_simple_response(
                RtspStatus::UnsupportedTransport,
            ));
        }
        aggregate.set_query(None);
        aggregate.set_fragment(None);
        let _ = aggregate.set_username("");
        let _ = aggregate.set_password(None);
        self.presentation = Some(Presentation {
            sdp,
            aggregate,
            direction,
        });
        Ok(())
    }

    fn matches_aggregate(&self, uri: &Url) -> bool {
        self.presentation.as_ref().is_some_and(|p| {
            p.same_authority(uri)
                && p.aggregate.path().trim_end_matches('/') == uri.path().trim_end_matches('/')
        })
    }

    /// PLAY can exclude video even when SETUP installed a video transport.
    pub fn mark_playing(&mut self, video_enabled: bool) {
        self.waiting_for_video_keyframe = video_enabled;
        self.mode = RtspEngineMode::Playing;
    }

    // Only accepted peer traffic extends an established session. Setup has
    // a separate absolute deadline and the grant can always expire sooner.
    fn peer_activity(&mut self, now: Instant) {
        if matches!(
            self.mode,
            RtspEngineMode::Playing | RtspEngineMode::Recording
        ) && self.idle_deadline.is_none_or(|due| now < due)
        {
            self.idle_deadline = Some(now + SESSION_TIMEOUT);
        }
    }

    /// Tear down all active RTP/RTCP tracks and reset session state.
    pub fn reset_presentation(&mut self) {
        self.sender_timeline = SenderTimeline::default();
        self.cname = local_cname();
        self.pending_samples.clear();
        self.tracks.clear();
        self.interleave = Default::default();
        self.record_sync = record::RecordSync::default();
        self.interleaved_channels = InterleavedChannels::default();
        self.session_id = None;
        self.idle_deadline = None;
        self.presentation = None;
        self.udp_out.clear();
        self.generation = self.generation.wrapping_add(1);
        self.tcp_completions.clear();
        self.udp_bytes = 0;
        self.events.clear();
        self.waiting_for_video_keyframe = false;
        self.mode = RtspEngineMode::Idle;
    }

    #[inline]
    pub fn feed_inbound(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.in_buf.extend_from_slice(bytes);
        }
    }

    pub(crate) fn buffered_input_len(&self) -> usize {
        self.in_buf.len()
    }

    #[inline]
    pub(crate) fn partial_input(&self) -> Option<u64> {
        (!self.in_buf.is_empty()).then_some(self.input_generation)
    }

    pub fn out_buf(&self) -> &[u8] {
        &self.out_buf
    }

    #[inline]
    pub fn has_pending_outbound(&self) -> bool {
        !self.out_buf.is_empty()
    }

    #[inline]
    pub fn pending_outbound_len(&self) -> usize {
        self.out_buf.len() + self.udp_bytes
    }

    #[inline]
    pub fn has_pending_udp(&self) -> bool {
        !self.udp_out.is_empty()
    }

    pub fn needs_step(&self) -> bool {
        self.resume_input
    }

    /// Process at most 32 messages, including ones handled entirely inside
    /// the engine. Check needs_step before parking the transport.
    pub fn step(&mut self, now: Instant) -> RtspServerResult<Option<RtspEngineEvent>> {
        self.resume_input = false;
        for _ in 0..32 {
            if let Some(ev) = self.events.pop_front() {
                return Ok(Some(ev));
            }
            if self.pending_request_at.is_some() {
                return Ok(None);
            }
            let Some(msg) = self.codec.decode(&mut self.in_buf)? else {
                return Ok(None);
            };
            self.input_generation = self.input_generation.wrapping_add(1);

            match msg {
                RtspMessage::Interleaved(interleaved) => {
                    self.handle_interleaved_packet(now, interleaved)?;
                }
                RtspMessage::Response(response) => {
                    tracing::debug!(status = ?response.status(), "received rtsp response from peer");
                }
                RtspMessage::Request(request) => {
                    if !self.validate_request_session(&request) {
                        self.encode_response_for_request(
                            &request,
                            rtsp_server_simple_response(RtspStatus::SessionNotFound),
                        )?;
                        continue;
                    }

                    if matches!(
                        request.method(),
                        RtspMethod::Record | RtspMethod::Play | RtspMethod::TearDown
                    ) && self.presentation.is_some()
                        && !self.matches_aggregate(request.uri()?)
                    {
                        self.encode_response_for_request(
                            &request,
                            rtsp_server_simple_response(RtspStatus::SessionNotFound),
                        )?;
                        continue;
                    }
                    match request.method() {
                        RtspMethod::Options => {
                            let resp = RtspResponse::builder(RtspStatus::OK)
                                .header(RtspHeader::Public, RTSP_METHODS.join(","))?
                                .build()?;
                            self.encode_response_for_request(&request, resp)?;
                            self.peer_activity(now);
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
                            self.peer_activity(now);
                        }
                        RtspMethod::Record if self.mode != RtspEngineMode::PublishSetup => {
                            self.encode_response_for_request(
                                &request,
                                rtsp_server_simple_response(RtspStatus::MethodNotValidInThisState),
                            )?;
                        }
                        RtspMethod::Record
                        | RtspMethod::Describe
                        | RtspMethod::Announce
                        | RtspMethod::Setup
                        | RtspMethod::Play
                        | RtspMethod::TearDown => {
                            self.pending_request_at = Some(now);
                            return Ok(Some(RtspEngineEvent::ControlRequest(request)));
                        }
                    }
                }
            }
        }
        self.resume_input = true;
        Ok(None)
    }

    /// Encode and queue an RTSP response to an outstanding [`RtspEngineEvent::ControlRequest`].
    pub fn send_response(
        &mut self,
        request: &RtspRequest,
        response: RtspResponse,
    ) -> RtspServerResult<()> {
        let received_at = self.pending_request_at.take();
        let accepted = response.status() == RtspStatus::OK;
        self.encode_response_for_request(request, response)?;
        if accepted && let Some(now) = received_at {
            self.peer_activity(now);
        }
        Ok(())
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

    fn encode_response_for_request(
        &mut self,
        request: &RtspRequest,
        response: RtspResponse,
    ) -> RtspServerResult<()> {
        let mut response = response;
        response.set_header(
            RtspHeader::CSeq,
            request.headers().cseq().unwrap_or(0).to_string(),
        )?;
        response.set_header(RtspHeader::Server, crate::SERVER_AGENT)?;
        response.set_header(RtspHeader::Date, chrono::Utc::now().to_rfc2822())?;
        response.set_version(request.version().clone())?;
        if let Some(ref session_id) = self.session_id
            && !request.headers().contains(RtspHeader::Session)
            && !response.headers().contains(RtspHeader::Session)
        {
            response.set_header(RtspHeader::Session, session_id)?;
        }
        let recording =
            request.method() == RtspMethod::Record && response.status() == RtspStatus::OK;
        let status = response.status().into();
        let mut reply = BytesMut::new();
        self.codec
            .encode(RtspMessage::Response(response), &mut reply)?;
        self.reserve_output(reply.len(), true)?;
        self.out_buf.extend_from_slice(&reply);
        if recording {
            self.record_sync.start();
            self.mode = RtspEngineMode::Recording;
        }
        if let Some(obs) = &self.response_observer {
            obs.on_response(
                request,
                status,
                self.mode,
                self.session_id.as_deref(),
                !self.tracks.is_empty(),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
