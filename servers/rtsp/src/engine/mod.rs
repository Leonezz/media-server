//! Pure Sans-I/O RTSP 1.0/2.0 server state machine (`RtspServerEngine`).
//!
//! The engine owns framing, middleware, negotiated transport and RTP tracks.
//! The session driver supplies socket I/O and StreamCenter operations.

use std::{collections::VecDeque, time::Instant};

use rtp_session::clock::ClockAnchor;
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
    bytes::{Buf, Bytes, BytesMut},
    codec::{Decoder, Encoder},
};
use url::Url;

use crate::{errors::RtspServerResult, middleware::RtspMiddleware, rtsp_server_simple_response};

mod media;
mod setup;

use media::RtspTrackState;
use setup::InterleavedChannels;
pub use setup::{RtspSetupCommit, RtspSetupPlan, StagedSetup, build_describe_sdp};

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

pub struct RtspServerEngine {
    anchor: ClockAnchor,
    codec: RtspMessageFramed,
    in_buf: BytesMut,
    out_buf: BytesMut,
    udp_out: VecDeque<RtspUdpDatagram>,
    events: VecDeque<RtspEngineEvent>,
    middlewares: Vec<Box<dyn RtspMiddleware + Send>>,
    presentation: Option<Presentation>,
    range: Option<String>,
    session_id: Option<String>,
    timeout_ms: u64,
    mode: RtspEngineMode,
    waiting_for_video_keyframe: bool,
    awaiting_control_response: bool,
    tracks: Vec<RtspTrackState>,
    interleaved_channels: InterleavedChannels,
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
            presentation: None,
            range: None,
            session_id: None,
            timeout_ms: 60_000,
            mode: RtspEngineMode::Idle,
            waiting_for_video_keyframe: false,
            awaiting_control_response: false,
            tracks: Vec::new(),
            interleaved_channels: InterleavedChannels::default(),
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

    /// Tear down all active RTP/RTCP tracks and reset session state.
    pub fn reset_presentation(&mut self) {
        self.tracks.clear();
        self.interleaved_channels = InterleavedChannels::default();
        self.session_id = None;
        self.presentation = None;
        self.udp_out.clear();
        self.events.clear();
        self.range = None;
        self.waiting_for_video_keyframe = false;
        self.mode = RtspEngineMode::Idle;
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
                    tracing::debug!(status = ?response.status(), "received rtsp response from peer");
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

                    if matches!(
                        request.method(),
                        RtspMethod::Record | RtspMethod::Play | RtspMethod::TearDown
                    ) && self.presentation.is_some()
                        && !self.matches_aggregate(request.uri())
                    {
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
                        RtspMethod::Record if self.mode != RtspEngineMode::PublishSetup => {
                            self.encode_response_for_request(
                                &request,
                                rtsp_server_simple_response(RtspStatus::MethodNotValidInThisState),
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
}

#[cfg(test)]
mod tests;
