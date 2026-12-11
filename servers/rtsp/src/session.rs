use std::{
    collections::HashMap,
    io,
    net::{IpAddr, SocketAddr},
    task::Poll,
    time::Instant,
};

use chrono::TimeDelta;
use iana_formats::media_types::{MIME_APPLICATION_SDP, mime_matches};
use rtp_session::clock::ClockAnchor;
use rtsp_formats::{
    consts::{methods::RtspMethod, status::RtspStatus},
    header::RtspHeader,
    request::RtspRequest,
    response::{RtspResponse, builder::RtspResponseBuilder},
};
use sdp_formats::session::Sdp;
use server_utils::{
    auth::{
        AuthAction, AuthCredential, AuthDecision, AuthProtocol, AuthRequest, SharedAuthMiddleware,
        noop_auth_middleware,
    },
    stream_properities::StreamProperties,
};
use stream_center::{
    control::StreamControl,
    errors::StreamCenterError,
    events::{EndpointInfo, StreamCenterEvent},
    gop::MediaFrame,
    stream_center::StreamCenter,
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, WriteHalf},
    net::{TcpStream, UdpSocket},
    sync::mpsc::{self, UnboundedSender},
};
use tracing::Instrument;
use utils::random::{random_u16, random_u32, uniform_random_f64};
use uuid::Uuid;

use crate::{
    engine::{RtspEngineEvent, RtspEngineMode, RtspServerEngine, build_describe_sdp},
    errors::{RtspServerError, RtspServerResult},
    middleware::RtspMiddleware,
    obs::RtspSessionObs,
    rtsp_server_simple_response,
};

const TCP_READ_SCRATCH_LEN: usize = 16 * 1024;
const UDP_READ_SCRATCH_LEN: usize = 2048;
const OUT_BUF_HIGH_WATERMARK: usize = 512 * 1024;
const EGRESS_BATCH_CAP: usize = 64;

#[derive(Debug)]
struct UdpTrackIo {
    track_index: usize,
    rtp_sock: UdpSocket,
    rtcp_sock: UdpSocket,
}

#[derive(Debug)]
enum ActiveRtspRole {
    Idle,
    Publishing {
        stream_id: StreamIdentifier,
        frame_sender: mpsc::Sender<MediaFrame>,
        control_receiver: mpsc::Receiver<StreamControl>,
    },
    Playing {
        stream_id: StreamIdentifier,
        play_id: Uuid,
        frame_receiver: mpsc::Receiver<MediaFrame>,
        control_sender: mpsc::Sender<StreamControl>,
    },
}

/// Single-loop async Tokio TCP/UDP & `StreamCenter` driver around [`RtspServerEngine`].
pub struct RtspSession<IO = TcpStream> {
    stream_center_event_sender: UnboundedSender<StreamCenterEvent>,
    reader: ReadHalf<IO>,
    writer: WriteHalf<IO>,
    peer_addr: SocketAddr,
    engine: RtspServerEngine,
    role: ActiveRtspRole,
    udp_tracks: Vec<UdpTrackIo>,
    obs: RtspSessionObs,
    auth: SharedAuthMiddleware,
}

impl<IO> RtspSession<IO>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send,
{
    pub fn new(
        stream_center_event_sender: UnboundedSender<StreamCenterEvent>,
        io: IO,
        peer_addr: SocketAddr,
    ) -> Self {
        let (reader, writer) = tokio::io::split(io);
        Self {
            stream_center_event_sender,
            reader,
            writer,
            peer_addr,
            engine: RtspServerEngine::new(ClockAnchor::now()),
            role: ActiveRtspRole::Idle,
            udp_tracks: Vec::new(),
            obs: RtspSessionObs::noop(),
            auth: noop_auth_middleware(),
        }
    }

    pub fn with_auth(mut self, auth: SharedAuthMiddleware) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_observability(mut self, obs: RtspSessionObs) -> Self {
        if let Some(mid) = obs.make_middleware() {
            self.engine.add_middleware(mid);
        }
        self.obs = obs;
        self
    }

    pub fn finish_observability(&mut self, reason: &str) {
        self.obs.close(reason);
    }

    pub fn with_middleware(mut self, middleware: Box<dyn RtspMiddleware + Send>) -> Self {
        self.engine.add_middleware(middleware);
        self
    }

    pub async fn run(&mut self) -> RtspServerResult<()> {
        tracing::info!("rtsp session is running, peer={}", self.peer_addr);
        let mut tcp_scratch = vec![0u8; TCP_READ_SCRATCH_LEN];
        let mut udp_scratch = vec![0u8; UDP_READ_SCRATCH_LEN];
        let mut egress_batch = Vec::with_capacity(EGRESS_BATCH_CAP);

        let run_res = self
            .event_loop(&mut tcp_scratch, &mut udp_scratch, &mut egress_batch)
            .await;
        self.cleanup_stream_role().await;
        run_res
    }

    async fn event_loop(
        &mut self,
        tcp_scratch: &mut [u8],
        udp_scratch: &mut [u8],
        egress_batch: &mut Vec<MediaFrame>,
    ) -> RtspServerResult<()> {
        loop {
            while let Some(event) = self.engine.step(Instant::now())? {
                self.handle_engine_event(event).await?;
            }
            self.flush_outbound_udp().await;

            self.engine
                .handle_timeout(Instant::now(), uniform_random_f64(0.5, 1.5))?;
            while let Some(event) = self.engine.step(Instant::now())? {
                self.handle_engine_event(event).await?;
            }
            self.flush_outbound_udp().await;

            let has_tcp_outbound = self.engine.has_pending_outbound();
            let has_udp_tracks = !self.udp_tracks.is_empty();
            let can_pull_play = self.engine.is_playing()
                && self.engine.pending_outbound_len() < OUT_BUF_HIGH_WATERMARK;
            let next_deadline = self.engine.poll_timeout();

            enum LoopAction {
                TcpRead(usize),
                TcpClosed,
                TcpWritten(usize),
                UdpDatagram {
                    track_index: usize,
                    is_rtcp: bool,
                    len: usize,
                },
                Role(RolePollOutcome),
                TimerFired,
            }

            let action = tokio::select! {
                res = self.reader.read(tcp_scratch) => {
                    match res {
                        Ok(0) => LoopAction::TcpClosed,
                        Ok(n) => LoopAction::TcpRead(n),
                        Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {
                            tracing::info!("rtsp connection reset by peer: {}", self.peer_addr);
                            LoopAction::TcpClosed
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
                res = self.writer.write(self.engine.out_buf()), if has_tcp_outbound => {
                    let n = res?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "rtsp tcp write returned 0 bytes",
                        )
                        .into());
                    }
                    LoopAction::TcpWritten(n)
                }
                res = recv_any_udp(&self.udp_tracks, udp_scratch), if has_udp_tracks => {
                    let (track_index, is_rtcp, len) = res?;
                    LoopAction::UdpDatagram {
                        track_index,
                        is_rtcp,
                        len,
                    }
                }
                outcome = poll_role_channel(&mut self.role, can_pull_play, egress_batch) => {
                    LoopAction::Role(outcome)
                }
                _ = sleep_until_opt(next_deadline) => LoopAction::TimerFired,
            };

            match action {
                LoopAction::TcpRead(n) => {
                    self.engine.feed_inbound(&tcp_scratch[..n]);
                }
                LoopAction::TcpClosed => {
                    let _ = self.flush_all_tcp_outbound().await;
                    return Ok(());
                }
                LoopAction::TcpWritten(n) => {
                    self.engine.on_outbound_written(n);
                }
                LoopAction::UdpDatagram {
                    track_index,
                    is_rtcp,
                    len,
                } => {
                    if let Some(ev) = self.engine.handle_udp_datagram(
                        Instant::now(),
                        track_index,
                        is_rtcp,
                        &udp_scratch[..len],
                    )? {
                        self.handle_engine_event(ev).await?;
                    }
                }
                LoopAction::Role(RolePollOutcome::PlayBatch(0)) => {
                    tracing::info!("upstream stream closed for rtsp player {}", self.peer_addr);
                    let _ = self.flush_all_tcp_outbound().await;
                    return Ok(());
                }
                LoopAction::Role(RolePollOutcome::PlayBatch(_)) => {
                    let now = Instant::now();
                    for frame in egress_batch.drain(..) {
                        self.engine.push_egress_frame(now, frame)?;
                    }
                }
                LoopAction::Role(RolePollOutcome::PublisherControl(Some(
                    StreamControl::RequestKeyFrame | StreamControl::RequestLayerKeyFrame { .. },
                ))) => {
                    self.engine
                        .request_publisher_keyframe(Instant::now(), uniform_random_f64(0.5, 1.5))?;
                }
                LoopAction::Role(RolePollOutcome::PublisherControl(_)) | LoopAction::TimerFired => {
                }
            }
        }
    }

    async fn handle_engine_event(&mut self, event: RtspEngineEvent) -> RtspServerResult<()> {
        match event {
            RtspEngineEvent::IngressMediaFrames(frames) => {
                if let ActiveRtspRole::Publishing {
                    ref frame_sender, ..
                } = self.role
                {
                    for frame in frames {
                        if frame_sender.send(frame).await.is_err() {
                            return Err(io::Error::new(
                                io::ErrorKind::BrokenPipe,
                                "stream center frame receiver closed",
                            )
                            .into());
                        }
                    }
                }
            }
            RtspEngineEvent::KeyFrameRequested => {
                if let ActiveRtspRole::Playing {
                    ref control_sender, ..
                } = self.role
                {
                    let _ = control_sender.try_send(StreamControl::RequestKeyFrame);
                }
            }
            RtspEngineEvent::ControlRequest(request) => {
                let span = tracing::debug_span!(
                    "handle_rtsp_request",
                    method = %request.method(),
                    uri = %request.uri(),
                    session_id = ?request.headers().get_unique(RtspHeader::Session),
                    cseq = ?request.headers().cseq(),
                );
                let res = self
                    .dispatch_control_request(&request)
                    .instrument(span)
                    .await;
                let response = match res {
                    Ok(resp) => resp,
                    Err(RtspServerError::ParseStreamProperitiesFailed(err)) => {
                        tracing::error!("invalid stream url in rtsp request: {}", err);
                        rtsp_server_simple_response(RtspStatus::BadRequest)
                    }
                    Err(RtspServerError::StreamCenterError(StreamCenterError::StreamNotFound(
                        s,
                    ))) => {
                        tracing::error!("rtsp stream not found: {:?}", s);
                        rtsp_server_simple_response(RtspStatus::NotFound)
                    }
                    Err(RtspServerError::StreamCenterError(
                        StreamCenterError::DuplicateStream(err),
                    )) => {
                        tracing::error!("rtsp stream already published: {:?}", err);
                        rtsp_server_simple_response(RtspStatus::BadRequest)
                    }
                    Err(err) => {
                        tracing::error!("error processing rtsp control request: {}", err);
                        rtsp_server_simple_response(RtspStatus::InternalServerError)
                    }
                };
                self.engine.send_response(&request, response)?;
            }
        }
        Ok(())
    }

    async fn dispatch_control_request(
        &mut self,
        request: &RtspRequest,
    ) -> RtspServerResult<RtspResponse> {
        match request.method() {
            RtspMethod::Describe => self.handle_describe(request).await,
            RtspMethod::Announce => self.handle_announce(request).await,
            RtspMethod::Setup => self.handle_setup(request).await,
            RtspMethod::Play => self.handle_play(request).await,
            RtspMethod::TearDown => self.handle_teardown(request).await,
            _ => Ok(rtsp_server_simple_response(RtspStatus::OK)),
        }
    }

    async fn handle_describe(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        let stream_props: StreamProperties = request.uri().try_into()?;
        if let Some(resp) = self
            .check_auth(request, AuthAction::Describe, Some(&stream_props))
            .await?
        {
            return Ok(resp);
        }
        let stream_id = StreamIdentifier {
            stream_name: stream_props.stream_name,
            app: stream_props.app,
        };
        let media_description =
            StreamCenter::describe(&self.stream_center_event_sender, &stream_id).await?;
        let sdp = build_describe_sdp(&media_description)?;
        let sdp_str = sdp.to_string();
        self.engine.set_sdp(sdp);

        Ok(RtspResponseBuilder::new()
            .header(RtspHeader::ContentType, MIME_APPLICATION_SDP)
            .header(RtspHeader::ContentBase, request.uri().as_str())
            .header(
                RtspHeader::Expires,
                chrono::Utc::now()
                    .checked_add_signed(TimeDelta::minutes(1))
                    .unwrap()
                    .to_rfc2822(),
            )
            .body(sdp_str)
            .status(RtspStatus::OK)
            .build()?)
    }

    async fn handle_announce(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        let stream_props: Option<StreamProperties> = request.uri().try_into().ok();
        if let Some(resp) = self
            .check_auth(request, AuthAction::Publish, stream_props.as_ref())
            .await?
        {
            return Ok(resp);
        }
        let content_type = request.headers().get_unique(RtspHeader::ContentType);
        if !content_type.is_some_and(|ct| mime_matches(ct, MIME_APPLICATION_SDP)) {
            return Ok(rtsp_server_simple_response(
                RtspStatus::UnsupportedMediaType,
            ));
        }

        if let Some(Ok(sdp)) = request.body().as_ref().map(|v| v.parse::<Sdp>()) {
            self.engine.set_sdp(sdp);
        } else {
            return Ok(rtsp_server_simple_response(RtspStatus::BadRequest));
        }

        Ok(rtsp_server_simple_response(RtspStatus::OK))
    }

    async fn handle_setup(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        let is_record = request.headers().transport().is_some_and(|t| {
            matches!(
                t.mode.first(),
                Some(rtsp_formats::header::transport::TransportMode::Record)
            )
        });
        let auth_action = if is_record {
            AuthAction::Publish
        } else {
            AuthAction::Play
        };
        let parsed_props: Option<StreamProperties> = request.uri().try_into().ok();
        let stream_props = self.engine.stream_properties().or(parsed_props.as_ref());
        if let Some(resp) = self.check_auth(request, auth_action, stream_props).await? {
            return Ok(resp);
        }

        let plan = match self.engine.prepare_setup(request) {
            Ok(p) => p,
            Err(resp) => return Ok(resp),
        };

        if plan.is_record && matches!(self.role, ActiveRtspRole::Idle) {
            let stream_props: StreamProperties = request.uri().try_into()?;
            if let Err(resp) = self.engine.bind_stream_properties(stream_props) {
                return Ok(resp);
            }
            let props = self.engine.stream_properties().unwrap();
            let stream_id = StreamIdentifier {
                stream_name: props.stream_name.clone(),
                app: props.app.clone(),
            };
            let publish_resp = StreamCenter::publish_with_endpoint(
                &self.stream_center_event_sender,
                PublishProtocol::RTSP,
                &stream_id,
                EndpointInfo::new(Some(self.obs.session_id().to_owned()), Some(self.peer_addr)),
                &props.stream_context,
            )
            .await?;
            self.obs.on_stream_bound(&stream_id);
            self.role = ActiveRtspRole::Publishing {
                stream_id,
                frame_sender: publish_resp.frame_sender,
                control_receiver: publish_resp.control_receiver,
            };
        }

        let (udp_ports, bound_sockets) = if plan.is_tcp {
            (None, None)
        } else {
            let (client_rtp, client_rtcp) = plan.client_ports.unwrap();
            let (rtp_sock, rtcp_sock, rtp_port, rtcp_port) =
                bind_udp_rtp_rtcp_pair(self.peer_addr.ip(), client_rtp, client_rtcp).await?;
            (Some((rtp_port, rtcp_port)), Some((rtp_sock, rtcp_sock)))
        };

        let commit = self.engine.commit_setup(
            Instant::now(),
            plan,
            random_u32(),
            Uuid::now_v7().to_string(),
            udp_ports,
            uniform_random_f64(0.5, 1.5),
        )?;

        if let Some((rtp_sock, rtcp_sock)) = bound_sockets {
            self.udp_tracks.push(UdpTrackIo {
                track_index: commit.track_index,
                rtp_sock,
                rtcp_sock,
            });
        }
        self.obs
            .attach_track(commit.track_obs, &commit.server_transport);

        Ok(commit.response)
    }

    async fn handle_play(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        if !matches!(self.role, ActiveRtspRole::Idle)
            || self.engine.mode() != RtspEngineMode::PlaySetup
        {
            return Ok(rtsp_server_simple_response(
                RtspStatus::MethodNotValidInThisState,
            ));
        }
        let stream_props: StreamProperties = request.uri().try_into()?;
        if let Some(resp) = self
            .check_auth(request, AuthAction::Play, Some(&stream_props))
            .await?
        {
            return Ok(resp);
        }
        if let Err(resp) = self.engine.bind_stream_properties(stream_props) {
            return Ok(resp);
        }
        let props = self.engine.stream_properties().unwrap();
        let stream_id = StreamIdentifier {
            stream_name: props.stream_name.clone(),
            app: props.app.clone(),
        };
        let sub = StreamCenter::subscribe_with_endpoint(
            &self.stream_center_event_sender,
            PlayProtocol::RTSP,
            &stream_id,
            EndpointInfo::new(Some(self.obs.session_id().to_owned()), Some(self.peer_addr)),
            &props.stream_context,
        )
        .await?;
        self.obs.on_stream_bound(&stream_id);
        self.role = ActiveRtspRole::Playing {
            stream_id,
            play_id: sub.subscribe_id,
            frame_receiver: sub.media_receiver,
            control_sender: sub.control_sender,
        };
        self.engine.mark_playing();

        Ok(rtsp_server_simple_response(RtspStatus::OK))
    }

    async fn handle_teardown(&mut self, _request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        self.cleanup_stream_role().await;
        self.udp_tracks.clear();
        self.engine.reset_on_teardown();
        Ok(rtsp_server_simple_response(RtspStatus::OK))
    }

    async fn cleanup_stream_role(&mut self) {
        let prev_role = std::mem::replace(&mut self.role, ActiveRtspRole::Idle);
        match prev_role {
            ActiveRtspRole::Idle => {}
            ActiveRtspRole::Publishing { stream_id, .. } => {
                if let Err(err) =
                    StreamCenter::unpublish(&self.stream_center_event_sender, &stream_id).await
                {
                    tracing::debug!("rtsp unpublish cleanup notice: {}", err);
                }
            }
            ActiveRtspRole::Playing {
                stream_id, play_id, ..
            } => {
                if let Err(err) =
                    StreamCenter::unsubscribe(&self.stream_center_event_sender, play_id, &stream_id)
                        .await
                {
                    tracing::debug!("rtsp unsubscribe cleanup notice: {}", err);
                }
            }
        }
    }

    async fn flush_outbound_udp(&mut self) {
        while let Some(dgram) = self.engine.pop_outbound_udp() {
            if let Some(track_io) = self
                .udp_tracks
                .iter()
                .find(|t| t.track_index == dgram.track_index)
            {
                let sock = if dgram.is_rtcp {
                    &track_io.rtcp_sock
                } else {
                    &track_io.rtp_sock
                };
                let _ = sock.send(&dgram.payload).await;
            }
        }
    }

    async fn flush_all_tcp_outbound(&mut self) -> io::Result<()> {
        while self.engine.has_pending_outbound() {
            let n = self.writer.write(self.engine.out_buf()).await?;
            if n == 0 {
                break;
            }
            self.engine.on_outbound_written(n);
        }
        self.writer.flush().await
    }

    fn check_auth(
        &self,
        request: &RtspRequest,
        action: AuthAction,
        stream_props: Option<&StreamProperties>,
    ) -> impl std::future::Future<Output = RtspServerResult<Option<RtspResponse>>> + Send + 'static
    {
        let auth = self.auth.clone();
        let auth_header = request
            .headers()
            .get_unique(RtspHeader::Authorization)
            .map(|s| s.as_str());
        let empty_params = HashMap::new();
        let query_params = stream_props
            .map(|p| &p.stream_context)
            .unwrap_or(&empty_params);
        let mut auth_req = AuthRequest::new(AuthProtocol::Rtsp, action)
            .with_peer_addr(Some(self.peer_addr))
            .with_credential(AuthCredential::from_header_or_query(
                auth_header,
                query_params,
            ))
            .with_query_params(query_params.clone());
        if let Some(props) = stream_props {
            auth_req = auth_req.with_stream(props.app.clone(), props.stream_name.clone());
        }
        async move {
            match auth.authenticate(&auth_req).await {
                AuthDecision::Allow => Ok(None),
                AuthDecision::Unauthorized { challenge, .. } => {
                    let mut builder = RtspResponse::builder().status(RtspStatus::Unauthorized);
                    if let Some(ch) = challenge {
                        builder = builder.header(RtspHeader::WWWAuthenticate, ch);
                    }
                    Ok(Some(builder.build()?))
                }
                AuthDecision::Forbidden { .. } => {
                    Ok(Some(rtsp_server_simple_response(RtspStatus::Forbidden)))
                }
            }
        }
    }
}

async fn bind_udp_rtp_rtcp_pair(
    peer_ip: IpAddr,
    peer_rtp_port: u16,
    peer_rtcp_port: u16,
) -> RtspServerResult<(UdpSocket, UdpSocket, u16, u16)> {
    let bind_ip = if peer_ip.is_ipv6() {
        IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
    } else {
        IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
    };

    for _ in 0..32 {
        let candidate_even = (random_u16() & !1).clamp(10_000, 65_000);
        let Ok(rtp_sock) = UdpSocket::bind(SocketAddr::new(bind_ip, candidate_even)).await else {
            continue;
        };
        let Ok(rtcp_sock) = UdpSocket::bind(SocketAddr::new(bind_ip, candidate_even + 1)).await
        else {
            continue;
        };
        rtp_sock
            .connect(SocketAddr::new(peer_ip, peer_rtp_port))
            .await?;
        rtcp_sock
            .connect(SocketAddr::new(peer_ip, peer_rtcp_port))
            .await?;
        return Ok((rtp_sock, rtcp_sock, candidate_even, candidate_even + 1));
    }

    Err(RtspServerError::IoError(io::Error::other(
        "failed to bind consecutive even/odd UDP RTP/RTCP port pair",
    )))
}

async fn recv_any_udp(
    udp_tracks: &[UdpTrackIo],
    buf: &mut [u8],
) -> io::Result<(usize, bool, usize)> {
    std::future::poll_fn(|cx| {
        if udp_tracks.is_empty() {
            return Poll::Pending;
        }
        for item in udp_tracks {
            let mut rb = ReadBuf::new(buf);
            if let Poll::Ready(res) = item.rtp_sock.poll_recv(cx, &mut rb) {
                res?;
                return Poll::Ready(Ok((item.track_index, false, rb.filled().len())));
            }
            let mut rb = ReadBuf::new(buf);
            if let Poll::Ready(res) = item.rtcp_sock.poll_recv(cx, &mut rb) {
                res?;
                return Poll::Ready(Ok((item.track_index, true, rb.filled().len())));
            }
        }
        Poll::Pending
    })
    .await
}

enum RolePollOutcome {
    PlayBatch(usize),
    PublisherControl(Option<StreamControl>),
}

async fn poll_role_channel(
    role: &mut ActiveRtspRole,
    can_pull_play: bool,
    dst: &mut Vec<MediaFrame>,
) -> RolePollOutcome {
    match role {
        ActiveRtspRole::Playing { frame_receiver, .. } if can_pull_play => {
            RolePollOutcome::PlayBatch(frame_receiver.recv_many(dst, EGRESS_BATCH_CAP).await)
        }
        ActiveRtspRole::Publishing {
            control_receiver, ..
        } => match control_receiver.recv().await {
            Some(ctrl) => RolePollOutcome::PublisherControl(Some(ctrl)),
            None => std::future::pending().await,
        },
        _ => std::future::pending().await,
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::{SinkExt, StreamExt};
    use rtp_formats::{header::RtpHeader, packet::RtpTrivialPacket};
    use rtsp_formats::{
        RtspMessage, RtspMessageFramed, consts::version::RtspVersion,
        interleaved::RtspInterleavedPacket,
    };
    use tokio::io::DuplexStream;
    use tokio_util::{bytes::Bytes, codec::Framed};
    use wire_codec::{WireDecode, WireEncode};

    use super::*;
    use crate::middleware::response_header_appender::ResponseHeaderAppender;

    const TEST_SPS: &[u8] = &[
        0x67, 0x42, 0x00, 0x29, 0xe3, 0x50, 0x14, 0x07, 0xb6, 0x02, 0xdc, 0x04, 0x04, 0x06, 0x90,
        0x78, 0x91, 0x15,
    ];
    const TEST_PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
    const TEST_SDP: &str = "v=0\r\n\
o=- 0 0 IN IP4 127.0.0.1\r\n\
s=No Name\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 packetization-mode=1; sprop-parameter-sets=Z0IAKeNQFAe2AtwEBAaQeJEV,aM48gA==\r\n\
a=control:streamid=0\r\n";

    fn spawn_stream_center() -> UnboundedSender<StreamCenterEvent> {
        let mut center = StreamCenter::new();
        let tx = center.get_event_sender();
        tokio::spawn(async move {
            let _ = center.run().await;
        });
        tx
    }

    fn spawn_rtsp_session(
        stream_center_tx: UnboundedSender<StreamCenterEvent>,
    ) -> Framed<DuplexStream, RtspMessageFramed> {
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let mut session = RtspSession::new(
            stream_center_tx,
            server_io,
            "127.0.0.1:50000".parse().unwrap(),
        )
        .with_middleware(Box::new(ResponseHeaderAppender));

        tokio::spawn(async move {
            let _ = session.run().await;
        });

        Framed::new(client_io, RtspMessageFramed)
    }

    async fn send_and_recv_response(
        client: &mut Framed<DuplexStream, RtspMessageFramed>,
        req: RtspRequest,
    ) -> RtspResponse {
        client.send(RtspMessage::Request(req)).await.unwrap();
        loop {
            match tokio::time::timeout(Duration::from_secs(3), client.next())
                .await
                .expect("timed out waiting for RTSP response")
                .expect("RTSP stream closed unexpectedly")
                .expect("RTSP decode error")
            {
                RtspMessage::Response(res) => return res,
                RtspMessage::Interleaved(_) => continue,
                other => panic!("unexpected RTSP message: {:?}", other),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn tcp_interleaved_publish_and_play_end_to_end() {
        let stream_center_tx = spawn_stream_center();

        // 1. Publisher connects and publishes via ANNOUNCE + SETUP (RTP/AVP/TCP) + RECORD
        let mut pub_client = spawn_rtsp_session(stream_center_tx.clone());

        let announce = RtspRequest::builder()
            .method(RtspMethod::Announce)
            .uri("rtsp://127.0.0.1:8554/live/tcp_test".parse().unwrap())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "1")
            .header(RtspHeader::ContentType, MIME_APPLICATION_SDP)
            .body(TEST_SDP.to_owned())
            .build()
            .unwrap();
        let res = send_and_recv_response(&mut pub_client, announce).await;
        assert_eq!(res.status(), RtspStatus::OK);

        let pub_setup = RtspRequest::builder()
            .method(RtspMethod::Setup)
            .uri(
                "rtsp://127.0.0.1:8554/live/tcp_test/streamid=0"
                    .parse()
                    .unwrap(),
            )
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "2")
            .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;mode=record")
            .build()
            .unwrap();
        let res = send_and_recv_response(&mut pub_client, pub_setup).await;
        assert_eq!(res.status(), RtspStatus::OK);
        let pub_transport = res.headers().transport().expect("missing Transport header");
        assert!(pub_transport.profile.unwrap().is_tcp());
        assert_eq!(pub_transport.interleaved, Some((0, 1)));
        assert!(pub_transport.server_port.is_none());

        let pub_session_id = res
            .headers()
            .get_unique(RtspHeader::Session)
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();

        let record = RtspRequest::builder()
            .method(RtspMethod::Record)
            .uri("rtsp://127.0.0.1:8554/live/tcp_test".parse().unwrap())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "3")
            .header(RtspHeader::Session, &pub_session_id)
            .build()
            .unwrap();
        let res = send_and_recv_response(&mut pub_client, record).await;
        assert_eq!(res.status(), RtspStatus::OK);

        let idr_nalu = vec![0x65, 0x88, 0x84, 0x00, 0x33, 0xff];
        for seq in 1u16..=55 {
            let pkt = RtpTrivialPacket {
                header: RtpHeader {
                    version: 2,
                    padding: false,
                    extension: false,
                    csrc_count: 0,
                    marker: true,
                    payload_type: 96,
                    sequence_number: seq,
                    timestamp: 90000 + (seq as u32) * 9000,
                    ssrc: 0x11223344,
                    csrc_list: vec![],
                    header_extension: None,
                },
                payload: Bytes::from(if seq == 1 {
                    TEST_SPS.to_vec()
                } else if seq == 2 {
                    TEST_PPS.to_vec()
                } else {
                    idr_nalu.clone()
                }),
            };
            let rtp_bytes = pkt.encode_to_bytes().unwrap();
            pub_client
                .send(RtspMessage::Interleaved(RtspInterleavedPacket {
                    channel_id: 0,
                    payload: rtp_bytes,
                }))
                .await
                .unwrap();
        }

        tokio::time::sleep(Duration::from_millis(150)).await;

        // 2. Player connects and plays via DESCRIBE + SETUP (RTP/AVP/TCP;unicast;interleaved=0-1) + PLAY
        let mut play_client = spawn_rtsp_session(stream_center_tx);

        let describe = RtspRequest::builder()
            .method(RtspMethod::Describe)
            .uri("rtsp://127.0.0.1:8554/live/tcp_test".parse().unwrap())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "1")
            .header(RtspHeader::Accept, MIME_APPLICATION_SDP)
            .build()
            .unwrap();
        let res = send_and_recv_response(&mut play_client, describe).await;
        assert_eq!(res.status(), RtspStatus::OK);
        assert!(res.body().as_ref().unwrap().contains("control=video"));

        let play_setup = RtspRequest::builder()
            .method(RtspMethod::Setup)
            .uri(
                "rtsp://127.0.0.1:8554/live/tcp_test/control=video"
                    .parse()
                    .unwrap(),
            )
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "2")
            .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;interleaved=0-1")
            .build()
            .unwrap();
        let res = send_and_recv_response(&mut play_client, play_setup).await;
        assert_eq!(res.status(), RtspStatus::OK);
        let play_transport = res.headers().transport().expect("missing Transport header");
        assert!(play_transport.profile.unwrap().is_tcp());
        assert_eq!(play_transport.interleaved, Some((0, 1)));
        assert!(play_transport.server_port.is_none());

        let play_session_id = res
            .headers()
            .get_unique(RtspHeader::Session)
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();

        let play = RtspRequest::builder()
            .method(RtspMethod::Play)
            .uri("rtsp://127.0.0.1:8554/live/tcp_test".parse().unwrap())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "3")
            .header(RtspHeader::Session, &play_session_id)
            .build()
            .unwrap();
        let res = send_and_recv_response(&mut play_client, play).await;
        assert_eq!(res.status(), RtspStatus::OK);

        for seq in 56u16..=58 {
            let rtp_bytes = RtpTrivialPacket {
                header: RtpHeader {
                    version: 2,
                    padding: false,
                    extension: false,
                    csrc_count: 0,
                    marker: true,
                    payload_type: 96,
                    sequence_number: seq,
                    timestamp: 90000 + (seq as u32) * 9000,
                    ssrc: 0x11223344,
                    csrc_list: vec![],
                    header_extension: None,
                },
                payload: Bytes::from(idr_nalu.clone()),
            }
            .encode_to_bytes()
            .unwrap();
            pub_client
                .send(RtspMessage::Interleaved(RtspInterleavedPacket {
                    channel_id: 0,
                    payload: rtp_bytes,
                }))
                .await
                .unwrap();
        }

        let interleaved = loop {
            match tokio::time::timeout(Duration::from_secs(3), play_client.next())
                .await
                .expect("timed out waiting for interleaved RTP packet")
                .expect("play stream closed")
                .expect("play decode error")
            {
                RtspMessage::Interleaved(pkt) if pkt.channel_id == 0 => break pkt,
                RtspMessage::Interleaved(_) => continue,
                other => panic!("unexpected message on play client: {:?}", other),
            }
        };

        let rtp_pkt = RtpTrivialPacket::decode_from_bytes(interleaved.payload)
            .expect("interleaved payload should be a valid RTP packet");
        assert_eq!(rtp_pkt.header.version, 2);
        assert_eq!(rtp_pkt.header.payload_type, 96);

        let teardown = RtspRequest::builder()
            .method(RtspMethod::TearDown)
            .uri("rtsp://127.0.0.1:8554/live/tcp_test".parse().unwrap())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "4")
            .header(RtspHeader::Session, &play_session_id)
            .build()
            .unwrap();
        let res = send_and_recv_response(&mut play_client, teardown).await;
        assert_eq!(res.status(), RtspStatus::OK);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rtsp_observability_introspection_and_topology() {
        let (obs_hub, _layer) = observability::ObservabilityHub::with_defaults();
        let mut center = StreamCenter::with_observability(obs_hub.clone());
        let stream_center_tx = center.get_event_sender();
        tokio::spawn(async move {
            let _ = center.run().await;
        });

        let spawn_obs_session = |obs_id: &str| {
            let (server_io, client_io) = tokio::io::duplex(64 * 1024);
            let session_obs = RtspSessionObs::register_with_id(
                &obs_hub,
                obs_id.to_owned(),
                "127.0.0.1:50001".parse().unwrap(),
            );
            let mut session = RtspSession::new(
                stream_center_tx.clone(),
                server_io,
                "127.0.0.1:50001".parse().unwrap(),
            )
            .with_observability(session_obs)
            .with_middleware(Box::new(ResponseHeaderAppender));

            tokio::spawn(async move {
                let _ = session.run().await;
                session.finish_observability("closed");
            });
            Framed::new(client_io, RtspMessageFramed)
        };

        let mut pub_client = spawn_obs_session("rtsp-pub-1");
        let announce = RtspRequest::builder()
            .method(RtspMethod::Announce)
            .uri("rtsp://127.0.0.1:8554/live/obs_rtsp".parse().unwrap())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "1")
            .header(RtspHeader::ContentType, MIME_APPLICATION_SDP)
            .body(TEST_SDP.to_owned())
            .build()
            .unwrap();
        assert_eq!(
            send_and_recv_response(&mut pub_client, announce)
                .await
                .status(),
            RtspStatus::OK
        );

        let pub_setup = RtspRequest::builder()
            .method(RtspMethod::Setup)
            .uri(
                "rtsp://127.0.0.1:8554/live/obs_rtsp/streamid=0"
                    .parse()
                    .unwrap(),
            )
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "2")
            .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;mode=record")
            .build()
            .unwrap();
        let res = send_and_recv_response(&mut pub_client, pub_setup).await;
        assert_eq!(res.status(), RtspStatus::OK);
        let pub_sid = res
            .headers()
            .get_unique(RtspHeader::Session)
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();

        let record = RtspRequest::builder()
            .method(RtspMethod::Record)
            .uri("rtsp://127.0.0.1:8554/live/obs_rtsp".parse().unwrap())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "3")
            .header(RtspHeader::Session, &pub_sid)
            .build()
            .unwrap();
        assert_eq!(
            send_and_recv_response(&mut pub_client, record)
                .await
                .status(),
            RtspStatus::OK
        );

        let pub_report = obs_hub
            .get_node(Some("rtsp_session"), "rtsp-pub-1", false)
            .expect("publisher rtsp_session node registered");
        assert_eq!(pub_report.snapshot["state"], "recording");
        assert_eq!(pub_report.snapshot["stream_id"], "live/obs_rtsp");
        assert_eq!(pub_report.snapshot["methods"]["announce"], 1);
        assert_eq!(pub_report.snapshot["methods"]["setup"], 1);
        assert_eq!(pub_report.snapshot["methods"]["record"], 1);
        assert_eq!(
            pub_report.snapshot["tracks"][0]["transport"]["transport"],
            "tcp_interleaved"
        );

        let stream_report = obs_hub
            .get_node(Some("stream"), "live/obs_rtsp", false)
            .expect("stream node registered");
        assert_eq!(
            stream_report.snapshot["topology"]["publisher"]["protocol"],
            "rtsp"
        );
        assert_eq!(
            stream_report.snapshot["topology"]["publisher"]["session_id"],
            "rtsp-pub-1"
        );
    }

    #[tokio::test]
    async fn rtsp_setup_requires_auth_without_prior_describe_or_announce() {
        let stream_center_tx = spawn_stream_center();
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let mut session = RtspSession::new(
            stream_center_tx,
            server_io,
            "127.0.0.1:50001".parse().unwrap(),
        )
        .with_auth(server_utils::auth::BearerTokenAuthMiddleware::shared([
            "rtsp-secret".to_owned(),
        ]))
        .with_middleware(Box::new(ResponseHeaderAppender));

        tokio::spawn(async move {
            let _ = session.run().await;
        });

        let mut client = Framed::new(client_io, RtspMessageFramed);
        let setup_no_auth = RtspRequest::builder()
            .method(RtspMethod::Setup)
            .uri(
                "rtsp://127.0.0.1/live/direct_setup/trackID=0"
                    .parse()
                    .unwrap(),
            )
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "1")
            .header(RtspHeader::Transport, "RTP/AVP/TCP;unicast;interleaved=0-1")
            .build()
            .unwrap();
        let res = send_and_recv_response(&mut client, setup_no_auth).await;
        assert_eq!(res.status(), RtspStatus::Unauthorized);
    }
}
