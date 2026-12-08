use crate::{
    errors::{RtspServerError, RtspServerResult},
    media_session::{MediaTransportIo, RtspMediaSession, RtspSessionCommand},
    middleware::RtspMiddleware,
    obs::RtspSessionObs,
    rtsp_server_simple_response,
};
use chrono::TimeDelta;
use codec_common::audio::AudioConfig;
use futures::{SinkExt, StreamExt};
use num::ToPrimitive;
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
    payload_types::rtp_payload_type::{
        audio_get_rtp_clockrate, audio_get_rtp_encoding_name, get_audio_rtp_payload_type,
        get_video_rtp_payload_type, video_get_rtp_clockrate, video_get_rtp_encoding_name,
    },
};
use rtsp_formats::{
    RtspMessage, RtspMessageFramed,
    consts::{
        methods::{RTSP_METHODS, RtspMethod},
        status::RtspStatus,
    },
    errors::RtspMessageError,
    header::{
        RtspHeader,
        transport::{TransportCast, TransportHeader, TransportMode},
    },
    interleaved::RtspInterleavedPacket,
    request::RtspRequest,
    response::{RtspResponse, builder::RtspResponseBuilder},
    sdp_extension::control::RtspSDPControl,
};
use scopeguard::defer;
use sdp_formats::{
    attributes::{SDPAttribute, fmtp::FormatParameters, rtpmap::RtpMap},
    builder::{SdpBuilder, SdpMediaBuilder},
    session::{SDPAddrType, SDPAttrManager, SDPMediaDescription, SDPMediaType, SDPNetType, Sdp},
};
use server_utils::{
    auth::{
        AuthAction, AuthCredential, AuthDecision, AuthProtocol, AuthRequest, SharedAuthMiddleware,
        noop_auth_middleware,
    },
    runtime_handle::{PlayHandle, PublishHandle, SessionRuntime},
    stream_properities::StreamProperties,
};
use std::{collections::HashMap, net::SocketAddr, pin::Pin, sync::Arc};
use stream_center::{
    errors::StreamCenterError,
    events::EndpointInfo,
    gop::MediaFrame,
    stream_center::StreamCenter,
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier},
};
use tokio::sync::{RwLock, mpsc::UnboundedSender};
use tokio_util::bytes::Bytes;
use tracing::Instrument;
use unified_io::{UnifiedIO, UnifiyStreamed, channel::ChannelIo};
use url::Url;
use uuid::Uuid;

#[derive(Debug)]
pub struct RtspMediaSessionHandler {
    #[allow(dead_code)]
    pub(crate) peer_addr: SocketAddr,
    #[allow(dead_code)]
    pub(crate) uri: Url,
    #[allow(dead_code)]
    pub(crate) session_id: String,
    pub(crate) media_sdp: SDPMediaDescription,
    #[allow(dead_code)]
    pub(crate) transport: TransportHeader,
    pub(crate) media_frame_sender: Option<tokio::sync::mpsc::Sender<MediaFrame>>,
}

struct InterleavedInboundSender {
    tx: tokio::sync::mpsc::Sender<Bytes>,
    drop_if_full: bool,
}

pub struct RtspSession {
    stream_center_event_sender: UnboundedSender<stream_center::events::StreamCenterEvent>,
    io: UnifiyStreamed<RtspMessageFramed>,
    peer_addr: SocketAddr,
    sdp: Option<Sdp>,
    range: Option<String>,
    session_id: Option<String>,
    timeout_ms: u64,
    media_sessions: Arc<RwLock<HashMap<String, RtspMediaSessionHandler>>>,
    stream_properities: Option<StreamProperties>,
    runtime_handle: SessionRuntime,
    rtsp_command_tx: tokio::sync::broadcast::Sender<RtspSessionCommand>,
    interleaved_outbound_tx: tokio::sync::mpsc::Sender<RtspInterleavedPacket>,
    interleaved_outbound_rx: tokio::sync::mpsc::Receiver<RtspInterleavedPacket>,
    interleaved_inbound_senders: HashMap<u8, InterleavedInboundSender>,
    next_interleaved_channel: u8,
    middlewares: Vec<Box<dyn RtspMiddleware + Send>>,
    obs: RtspSessionObs,
    auth: SharedAuthMiddleware,
}

impl RtspMiddleware for RtspSession {
    fn pre_request(&mut self, request: RtspRequest) -> RtspServerResult<RtspRequest> {
        self.middlewares
            .iter_mut()
            .try_fold(request, |req, mid| mid.pre_request(req))
    }

    fn pre_response(
        &mut self,
        request: &RtspRequest,
        response: RtspResponse,
    ) -> RtspServerResult<RtspResponse> {
        self.middlewares
            .iter_mut()
            .try_fold(response, |res, mid| mid.pre_response(request, res))
    }
}

impl RtspSession {
    pub fn new(
        stream_center_event_sender: UnboundedSender<stream_center::events::StreamCenterEvent>,
        io: Pin<Box<dyn UnifiedIO + Send>>,
        peer_addr: SocketAddr,
    ) -> Self {
        let (rtsp_command_tx, _) = tokio::sync::broadcast::channel(1000);
        let (interleaved_outbound_tx, interleaved_outbound_rx) = tokio::sync::mpsc::channel(2048);
        Self {
            stream_center_event_sender,
            io: UnifiyStreamed::new(io, RtspMessageFramed),
            peer_addr,
            sdp: None,
            range: None,
            session_id: Default::default(),
            timeout_ms: 60_000,
            media_sessions: Arc::new(RwLock::new(HashMap::new())),
            stream_properities: Default::default(),
            runtime_handle: SessionRuntime::Unknown,
            rtsp_command_tx,
            interleaved_outbound_tx,
            interleaved_outbound_rx,
            interleaved_inbound_senders: HashMap::new(),
            next_interleaved_channel: 0,
            middlewares: vec![],
            obs: RtspSessionObs::noop(),
            auth: noop_auth_middleware(),
        }
    }

    pub fn with_auth(mut self, auth: SharedAuthMiddleware) -> Self {
        self.auth = auth;
        self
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

    pub fn with_observability(mut self, obs: RtspSessionObs) -> Self {
        if let Some(mid) = obs.make_middleware() {
            self.middlewares.push(mid);
        }
        self.obs = obs;
        self
    }

    pub fn finish_observability(&mut self, reason: &str) {
        self.obs.close(reason);
    }

    pub fn with_middleware(mut self, middleware: Box<dyn RtspMiddleware + Send>) -> Self {
        self.middlewares.push(middleware);
        self
    }

    pub async fn send_response(
        &mut self,
        request: &RtspRequest,
        response: RtspResponse,
    ) -> RtspServerResult<()> {
        let mut response = self.pre_response(request, response)?;
        if let Some(session_id) = self.session_id.as_ref()
            && !request.headers().contains(RtspHeader::Session)
        {
            response.headers_mut().push(RtspHeader::Session, session_id);
        }
        tracing::debug!("sending rtsp response: {:?}", response);
        self.io.send(RtspMessage::Response(response)).await?;
        Ok(())
    }

    async fn on_session_pre_exit(&mut self) {
        match self.rtsp_command_tx.send(RtspSessionCommand::Stop) {
            Ok(cnt) => {
                tracing::info!(
                    "send stop command to all media sessions succeed, {} receivers notified",
                    cnt
                );
            }
            Err(err) => {
                tracing::error!(
                    "got error when sending stop command to all media sessions: {}",
                    err
                );
            }
        }
        match &self.runtime_handle {
            SessionRuntime::Play(_) => {
                tracing::info!(
                    "play session is about to exit, session_id={:?}",
                    self.session_id,
                );
                self.unsubscribe_stream().await.unwrap_or_else(|err| {
                    tracing::error!("error while unsubscribe stream: {}", err);
                });
            }
            SessionRuntime::Publish(_) => {
                tracing::info!(
                    "publish session is about to exit, session_id={:?}",
                    self.session_id
                );
                self.unpublish_stream().await.unwrap_or_else(|err| {
                    tracing::error!("error while unpublish stream: {}", err);
                });
            }
            SessionRuntime::Unknown => {
                tracing::info!(
                    "unknown session is about to exit, session_id={:?}",
                    self.session_id
                );
            }
        }
    }

    pub async fn run(&mut self) -> RtspServerResult<()> {
        tracing::info!("rtsp session is running");
        loop {
            let result = tokio::select! {
                msg = self.io.next() => self.handle_incoming_message(msg).await,
                Some(packet) = self.interleaved_outbound_rx.recv() => {
                    self.io
                        .send(RtspMessage::Interleaved(packet))
                        .await
                        .map_err(RtspServerError::from)
                }
            };
            if let Err(err) = result {
                tracing::error!("error while running rtsp session: {}", err);
                self.on_session_pre_exit().await;
                return Err(err);
            }
        }
    }

    pub async fn read_rtsp_message(&mut self) -> RtspServerResult<()> {
        let msg = self.io.next().await;
        self.handle_incoming_message(msg).await
    }

    async fn handle_incoming_message(
        &mut self,
        msg: Option<Result<RtspMessage, RtspMessageError>>,
    ) -> RtspServerResult<()> {
        match msg {
            Some(Ok(message)) => {
                tracing::debug!("received rtsp message: {:?}", message);
                match message {
                    RtspMessage::Request(request) => {
                        tracing::debug!("handle rtsp request: {}", request);
                        let request_span = tracing::debug_span!(
                            "handle_request",
                            method = request.method().to_string(),
                            uri = request.uri().to_string(),
                            session_id = request.headers().get_unique(RtspHeader::Session),
                            cseq = request.headers().cseq(),
                        );
                        let request = request_span.in_scope(|| self.pre_request(request))?;

                        let response = if self.session_id.as_ref()
                            != request.headers().get_unique(RtspHeader::Session)
                        {
                            Ok(rtsp_server_simple_response(RtspStatus::SessionNotFound))
                        } else {
                            self.handle_request(&request).instrument(request_span).await
                        };
                        match response {
                            Ok(response) => {
                                tracing::info!("response: {}", response);
                                self.send_response(&request, response).await?
                            }
                            Err(RtspServerError::ParseStreamProperitiesFailed(err)) => {
                                tracing::error!(
                                    "error while parsing request url to stream properities: {}",
                                    err
                                );
                                self.send_response(
                                    &request,
                                    rtsp_server_simple_response(RtspStatus::BadRequest),
                                )
                                .await?
                            }
                            Err(RtspServerError::StreamCenterError(
                                StreamCenterError::StreamNotFound(s),
                            )) => {
                                tracing::error!("stream requested not found: {:?}", s);
                                self.send_response(
                                    &request,
                                    rtsp_server_simple_response(RtspStatus::NotFound),
                                )
                                .await?
                            }
                            Err(RtspServerError::StreamCenterError(
                                StreamCenterError::DuplicateStream(err),
                            )) => {
                                tracing::error!("stream already published: {:?}", err);
                                self.send_response(
                                    &request,
                                    rtsp_server_simple_response(RtspStatus::BadRequest),
                                )
                                .await?
                            }
                            Err(err) => {
                                tracing::error!("error while processing request: {}", err);
                                self.send_response(
                                    &request,
                                    rtsp_server_simple_response(RtspStatus::InternalServerError),
                                )
                                .await?
                            }
                        }
                    }
                    RtspMessage::Response(response) => {
                        self.on_rtsp_response(response).await?;
                    }
                    RtspMessage::Interleaved(interleaved) => {
                        self.on_rtsp_interleaved(interleaved).await?;
                    }
                }
            }
            Some(Err(RtspMessageError::Io(err)))
                if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Some(Err(RtspMessageError::Io(err)))
                if err.kind() == std::io::ErrorKind::ConnectionReset =>
            {
                tracing::info!("connection reset by peer");
                return Ok(());
            }
            Some(Err(e)) => {
                tracing::error!("error receiving rtsp message: {:?}", e);
                return Err(RtspServerError::RtspMessageError(e));
            }
            None => {
                tracing::info!("connection reset");
                return Err(RtspServerError::GracefulExit);
            }
        }
        Ok(())
    }

    pub async fn on_rtsp_response(&mut self, response: RtspResponse) -> RtspServerResult<()> {
        tracing::debug!("received rtsp response: {:?}", response);

        Ok(())
    }

    pub async fn on_rtsp_interleaved(
        &mut self,
        interleaved: RtspInterleavedPacket,
    ) -> RtspServerResult<()> {
        tracing::trace!(
            "received rtsp interleaved packet: channel={}, len={}",
            interleaved.channel_id,
            interleaved.payload.len()
        );
        if let Some(sender) = self
            .interleaved_inbound_senders
            .get(&interleaved.channel_id)
        {
            if sender.drop_if_full {
                match sender.tx.try_send(interleaved.payload) {
                    Ok(()) => {}
                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                        tracing::debug!(
                            "interleaved channel {} buffer full, dropping packet",
                            interleaved.channel_id
                        );
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                        tracing::debug!(
                            "interleaved channel {} receiver closed",
                            interleaved.channel_id
                        );
                    }
                }
            } else if sender.tx.send(interleaved.payload).await.is_err() {
                tracing::debug!(
                    "interleaved channel {} receiver closed",
                    interleaved.channel_id
                );
            }
        } else {
            tracing::warn!(
                "received interleaved packet for unknown channel_id={}",
                interleaved.channel_id
            );
        }

        Ok(())
    }

    fn allocate_interleaved_channels(&mut self, requested: Option<(u8, u8)>) -> (u8, u8) {
        if let Some((rtp_ch, rtcp_ch)) = requested
            && !self.interleaved_inbound_senders.contains_key(&rtp_ch)
            && (rtp_ch == rtcp_ch || !self.interleaved_inbound_senders.contains_key(&rtcp_ch))
        {
            let max_ch = rtp_ch.max(rtcp_ch);
            if max_ch >= self.next_interleaved_channel {
                self.next_interleaved_channel = max_ch.saturating_add(1);
            }
            return (rtp_ch, rtcp_ch);
        }

        while self
            .interleaved_inbound_senders
            .contains_key(&self.next_interleaved_channel)
            || self
                .interleaved_inbound_senders
                .contains_key(&self.next_interleaved_channel.saturating_add(1))
        {
            self.next_interleaved_channel = self.next_interleaved_channel.saturating_add(2);
        }
        let rtp_ch = self.next_interleaved_channel;
        let rtcp_ch = rtp_ch.saturating_add(1);
        self.next_interleaved_channel = rtp_ch.saturating_add(2);
        (rtp_ch, rtcp_ch)
    }

    fn create_interleaved_transport(
        &mut self,
        rtp_ch: u8,
        rtcp_ch: u8,
        is_publish: bool,
    ) -> MediaTransportIo {
        let (rtp_in_tx, rtp_in_rx) = tokio::sync::mpsc::channel::<Bytes>(1024);
        let (rtp_out_tx, mut rtp_out_rx) = tokio::sync::mpsc::channel::<Bytes>(1024);
        let (rtcp_in_tx, rtcp_in_rx) = tokio::sync::mpsc::channel::<Bytes>(256);
        let (rtcp_out_tx, mut rtcp_out_rx) = tokio::sync::mpsc::channel::<Bytes>(256);

        self.interleaved_inbound_senders.insert(
            rtp_ch,
            InterleavedInboundSender {
                tx: rtp_in_tx,
                drop_if_full: !is_publish,
            },
        );
        if rtcp_ch != rtp_ch {
            self.interleaved_inbound_senders.insert(
                rtcp_ch,
                InterleavedInboundSender {
                    tx: rtcp_in_tx,
                    drop_if_full: true,
                },
            );
        }

        let outbound_tx = self.interleaved_outbound_tx.clone();
        tokio::spawn(async move {
            let mut rtp_open = true;
            let mut rtcp_open = true;
            while rtp_open || rtcp_open {
                tokio::select! {
                    packet = rtp_out_rx.recv(), if rtp_open => {
                        match packet {
                            Some(payload) => {
                                if outbound_tx
                                    .send(RtspInterleavedPacket {
                                        channel_id: rtp_ch,
                                        payload,
                                    })
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            None => rtp_open = false,
                        }
                    }
                    packet = rtcp_out_rx.recv(), if rtcp_open => {
                        match packet {
                            Some(payload) => {
                                if outbound_tx
                                    .send(RtspInterleavedPacket {
                                        channel_id: rtcp_ch,
                                        payload,
                                    })
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            None => rtcp_open = false,
                        }
                    }
                }
            }
        });

        MediaTransportIo::TcpInterleaved {
            rtp_io: Box::pin(ChannelIo::new(rtp_in_rx, rtp_out_tx)),
            rtcp_io: Box::pin(ChannelIo::new(rtcp_in_rx, rtcp_out_tx)),
        }
    }

    fn session_pre_setup(
        &mut self,
        stream_properities: StreamProperties,
        is_publish: bool,
    ) -> Option<RtspResponse> {
        // TODO - maybe unpublish and re-publish
        if !matches!(self.runtime_handle, SessionRuntime::Unknown) {
            tracing::error!(
                "trying to {} to session that is already established for {}",
                if is_publish { "publish" } else { "play" },
                if self.runtime_handle.is_play() {
                    "play"
                } else {
                    "publish"
                }
            );
            return Some(rtsp_server_simple_response(
                RtspStatus::MethodNotValidInThisState,
            ));
        }

        if let Some(stream_prop) = self.stream_properities.as_ref()
            && (stream_prop.stream_name != stream_properities.stream_name
                || stream_prop.app != stream_properities.app)
        {
            tracing::error!(
                "trying to {} a different stream in {} session, old stream={:?}, new stream={:?}",
                if is_publish { "publish" } else { "play" },
                if self.runtime_handle.is_play() {
                    "play"
                } else {
                    "publish"
                },
                self.stream_properities,
                stream_properities
            );
            return Some(rtsp_server_simple_response(RtspStatus::SessionNotFound));
        }
        self.stream_properities = Some(stream_properities);
        None
    }

    fn require_headers(
        &self,
        request: &RtspRequest,
        headers: &[RtspHeader],
    ) -> Option<RtspResponse> {
        for header in headers {
            if request.headers().contains(*header) {
                continue;
            }
            return Some(
                RtspResponse::builder()
                    .status(RtspStatus::NotAcceptable)
                    .body(format!(
                        "no {} header found, not allowed in {} request",
                        header,
                        request.method()
                    ))
                    .content_type("text/plain".to_string())
                    .build()
                    .unwrap(),
            );
        }
        None
    }

    async fn publish_stream(
        &mut self,
        request: &RtspRequest,
    ) -> RtspServerResult<Option<RtspResponse>> {
        let stream_prop: StreamProperties = request.uri().try_into()?;
        if let Some(res) = self.session_pre_setup(stream_prop, true) {
            return Ok(Some(res));
        }
        let stream_id = StreamIdentifier {
            stream_name: self
                .stream_properities
                .as_ref()
                .unwrap()
                .stream_name
                .clone(),
            app: self.stream_properities.as_ref().unwrap().app.clone(),
        };
        let publish_response = StreamCenter::publish_with_endpoint(
            &self.stream_center_event_sender,
            PublishProtocol::RTSP,
            &stream_id,
            EndpointInfo::new(Some(self.obs.session_id().to_owned()), Some(self.peer_addr)),
            &self.stream_properities.as_ref().unwrap().stream_context,
        )
        .await;
        if let Err(err) = publish_response {
            tracing::error!("rtsp stream publish to stream center failed: {}", err);
            return Err(err.into());
        }
        self.obs.on_stream_bound(&stream_id);
        self.runtime_handle = SessionRuntime::Publish(Arc::new(RwLock::new(PublishHandle {
            stream_data_producer: publish_response.unwrap().frame_sender,
            no_data_since: None,
        })));
        tracing::info!("rtsp stream publish to stream center succeed");
        Ok(None)
    }

    async fn unpublish_stream(&mut self) -> RtspServerResult<()> {
        if let Some(stream_prop) = self.stream_properities.as_ref() {
            let unpublish_response = StreamCenter::unpublish(
                &self.stream_center_event_sender,
                &StreamIdentifier {
                    stream_name: stream_prop.stream_name.clone(),
                    app: stream_prop.app.clone(),
                },
            )
            .await;
            if let Err(err) = unpublish_response {
                tracing::error!("rtsp stream unpublish from stream center failed: {}", err);
                return Err(err.into());
            }
            tracing::info!("rtsp stream unpublish from stream center succeed");
        }
        Ok(())
    }

    async fn unsubscribe_stream(&mut self) -> RtspServerResult<()> {
        let play_handle = self.runtime_handle.get_play_handle();
        if play_handle.is_none() {
            return Ok(());
        }
        let play_id = play_handle.unwrap().read().await.play_id;
        if let Some(stream_prop) = self.stream_properities.as_ref() {
            let unsubscribe_response = StreamCenter::unsubscribe(
                &self.stream_center_event_sender,
                play_id,
                &StreamIdentifier {
                    stream_name: stream_prop.stream_name.clone(),
                    app: stream_prop.app.clone(),
                },
            )
            .await;
            if let Err(err) = unsubscribe_response {
                tracing::error!("rtsp unsubscribe from stream center failed: {}", err);
                return Err(err.into());
            }
            tracing::info!("rtsp unsubscribe from stream center succeed");
        }
        Ok(())
    }

    async fn subscribe_stream(
        &mut self,
        stream_prop: StreamProperties,
    ) -> RtspServerResult<Option<RtspResponse>> {
        if let Some(res) = self.session_pre_setup(stream_prop, false) {
            return Ok(Some(res));
        }

        let stream_id = StreamIdentifier {
            stream_name: self
                .stream_properities
                .as_ref()
                .unwrap()
                .stream_name
                .clone(),
            app: self.stream_properities.as_ref().unwrap().app.clone(),
        };
        let subscribe_response = StreamCenter::subscribe_with_endpoint(
            &self.stream_center_event_sender,
            PlayProtocol::RTSP,
            &stream_id,
            EndpointInfo::new(Some(self.obs.session_id().to_owned()), Some(self.peer_addr)),
            &self.stream_properities.as_ref().unwrap().stream_context,
        )
        .await;

        if let Err(err) = subscribe_response {
            tracing::error!("rtsp subscribe from stream center failed: {}", err);
            return Err(err.into());
        }
        self.obs.on_stream_bound(&stream_id);

        let subscribe_response = subscribe_response.unwrap();
        self.runtime_handle = SessionRuntime::Play(Arc::new(RwLock::new(PlayHandle {
            stream_data_consumer: subscribe_response.media_receiver,
            play_id: subscribe_response.subscribe_id,
            receive_audio: true,
            receive_video: true,
            buffer_length: None,
        })));

        Ok(None)
    }

    async fn new_play_session(
        &mut self,
        request: &RtspRequest,
        transport: &TransportHeader,
    ) -> RtspServerResult<RtspResponse> {
        tracing::debug!(
            "creating new rtsp play session with request: {}, transport: {}",
            request,
            transport
        );

        let Some(protocol) = transport.profile else {
            tracing::error!("transport profile is none: {:?}", transport);
            return Ok(rtsp_server_simple_response(
                RtspStatus::UnsupportedTransport,
            ));
        };
        if !protocol.is_udp() && !protocol.is_tcp() {
            tracing::error!("unsupported transport protocol: {:?}", protocol);
            return Ok(rtsp_server_simple_response(
                RtspStatus::UnsupportedTransport,
            ));
        }

        let sdp = self.sdp.clone().unwrap();
        let generated_session_id = Uuid::now_v7().to_string();
        let this_session_id = self
            .session_id
            .as_ref()
            .unwrap_or(&generated_session_id)
            .clone();
        let mut response_builder = RtspResponse::builder();

        for media in &sdp.media_description {
            let control = media.get_extension_attr::<RtspSDPControl>();
            if control.is_none() {
                tracing::warn!("media control attribute not found");
                continue;
            }
            let rtpmap = media.get_rtp_map();
            if rtpmap.is_none() {
                tracing::warn!("rtpmap attribute not found");
                continue;
            }
            let control = control.unwrap();
            let control_str = control.url_to_str();
            if !request.uri().path().contains(control_str) {
                continue;
            }

            if let Some(session) = self.media_sessions.read().await.get(control_str) {
                tracing::warn!("media session already exists: {:?}", session);
            }

            let (media_transport_io, assigned_interleaved) = if protocol.is_tcp() {
                let (rtp_ch, rtcp_ch) = self.allocate_interleaved_channels(transport.interleaved);
                let io = self.create_interleaved_transport(rtp_ch, rtcp_ch, false);
                (io, Some((rtp_ch, rtcp_ch)))
            } else {
                (MediaTransportIo::Udp, None)
            };

            let mut track_transport = transport.clone();
            if let Some((rtp_ch, rtcp_ch)) = assigned_interleaved {
                track_transport.interleaved = Some((rtp_ch, rtcp_ch));
                track_transport.cast.get_or_insert(TransportCast::Unicast);
                track_transport.server_port = None;
            }

            tracing::info!(
                "new rtsp media play session, session id: {}, uri: {}, control: {}, media_description: {:?}, transport: {}",
                this_session_id,
                request.uri(),
                control,
                media,
                track_transport,
            );
            let (media_frame_distributor_tx, media_frame_distributor_rx) =
                tokio::sync::mpsc::channel::<MediaFrame>(1000);
            self.media_sessions.write().await.insert(
                control_str.to_owned(),
                RtspMediaSessionHandler {
                    peer_addr: self.peer_addr,
                    uri: request.uri().clone(),
                    session_id: this_session_id.clone(),
                    media_sdp: media.clone(),
                    transport: track_transport.clone(),
                    media_frame_sender: Some(media_frame_distributor_tx),
                },
            );
            let media_session = RtspMediaSession::new_play_session(
                self.peer_addr,
                request.uri().clone(),
                &control,
                media,
                &rtpmap.unwrap(),
                this_session_id.clone(),
                track_transport.clone(),
                media_transport_io,
                self.rtsp_command_tx.subscribe(),
                media_frame_distributor_rx,
            )
            .await;
            if let Err(err) = media_session {
                if let Some((rtp_ch, rtcp_ch)) = assigned_interleaved {
                    self.interleaved_inbound_senders.remove(&rtp_ch);
                    self.interleaved_inbound_senders.remove(&rtcp_ch);
                }
                if let RtspServerError::InvalidTransport(err) = err {
                    tracing::error!("transport: {} is invalid", err);
                    return Ok(rtsp_server_simple_response(
                        RtspStatus::UnsupportedTransport,
                    ));
                } else {
                    tracing::error!("error while create new media session: {}", err);
                    return Err(err);
                }
            }
            let mut media_session = media_session.unwrap();
            tracing::info!(
                "media session created for session id: {}, control: {}",
                this_session_id,
                control_str
            );

            let mut server_transport = track_transport;
            if assigned_interleaved.is_none() {
                server_transport
                    .server_port
                    .replace((media_session.local_rtp_port, media_session.local_rtcp_port));
            }
            response_builder =
                response_builder.header(RtspHeader::Transport, format!("{}", server_transport));
            media_session.transport = server_transport.clone();
            self.obs
                .attach_track(media_session.track_obs(), &server_transport);
            tokio::task::spawn(async move {
                if let Err(err) = media_session.run().await {
                    tracing::error!("media session error: {:?}", err);
                } else {
                    tracing::info!("media session exited gracefully");
                }
            });
            match media.media_line.media_type {
                SDPMediaType::Video => {}
                SDPMediaType::Audio => {}
                _ => {
                    tracing::warn!("unsupported media type: {:?}", media.media_line.media_type);
                    return Ok(rtsp_server_simple_response(RtspStatus::BadRequest));
                }
            }
        }

        if self.session_id.is_none() {
            tracing::trace!("new publish session, session_id={}", this_session_id);
            self.session_id = Some(this_session_id);
        }
        let response = response_builder
            .header(RtspHeader::Session, format!(
                "{};timeout={}",
                self.session_id.as_ref().unwrap(),
                self.timeout_ms.checked_div(1000).unwrap())
            )
            .header(RtspHeader::AcceptRanges, "npt")
            .header(RtspHeader::MediaProperties, "Random Access: No-Seeking, Content Modifications: TimeProgressing, Retention: Time-Duration=0.0")
            .ok()
            .build()?;
        Ok(response)
    }
    async fn new_publish_session(
        &mut self,
        request: &RtspRequest,
        transport: &TransportHeader,
    ) -> RtspServerResult<RtspResponse> {
        let Some(protocol) = transport.profile else {
            tracing::error!("transport profile is none: {:?}", transport);
            return Ok(rtsp_server_simple_response(
                RtspStatus::UnsupportedTransport,
            ));
        };
        if !protocol.is_udp() && !protocol.is_tcp() {
            tracing::error!("unsupported transport protocol: {:?}", protocol);
            return Ok(rtsp_server_simple_response(
                RtspStatus::UnsupportedTransport,
            ));
        }

        if self.session_id.is_none()
            && let Some(response) = self.publish_stream(request).await?
        {
            return Ok(response);
        }
        let sdp = self.sdp.clone().unwrap();

        let generated_session_id = Uuid::now_v7().to_string();
        let this_session_id = self
            .session_id
            .as_ref()
            .unwrap_or(&generated_session_id)
            .clone();
        let mut response_builder = RtspResponse::builder();
        for media in &sdp.media_description {
            let control = media.attributes.iter().find_map(|attr| {
                if let SDPAttribute::Trivial(attr) = attr
                    && attr.name == "control"
                {
                    RtspSDPControl::try_from(attr).ok()
                } else {
                    None
                }
            });
            if control.is_none() {
                tracing::warn!("media control attribute not found");
                continue;
            }
            let control = control.unwrap();
            let control_str = control.url_to_str();
            if !request.uri().path().contains(control_str) {
                continue;
            }

            if let Some(session) = self.media_sessions.read().await.get(control_str) {
                tracing::warn!("media session already exists: {:?}", session);
            }

            let (media_transport_io, assigned_interleaved) = if protocol.is_tcp() {
                let (rtp_ch, rtcp_ch) = self.allocate_interleaved_channels(transport.interleaved);
                let io = self.create_interleaved_transport(rtp_ch, rtcp_ch, true);
                (io, Some((rtp_ch, rtcp_ch)))
            } else {
                (MediaTransportIo::Udp, None)
            };

            let mut track_transport = transport.clone();
            if let Some((rtp_ch, rtcp_ch)) = assigned_interleaved {
                track_transport.interleaved = Some((rtp_ch, rtcp_ch));
                track_transport.cast.get_or_insert(TransportCast::Unicast);
                track_transport.server_port = None;
            }

            tracing::info!(
                "new rtsp media publish session, session id: {}, uri: {}, control: {}, media_description: {:?}, transport: {}",
                this_session_id,
                request.uri(),
                control,
                media,
                track_transport,
            );

            self.media_sessions.write().await.insert(
                control_str.to_owned(),
                RtspMediaSessionHandler {
                    peer_addr: self.peer_addr,
                    uri: request.uri().clone(),
                    session_id: this_session_id.clone(),
                    media_sdp: media.clone(),
                    transport: track_transport.clone(),
                    media_frame_sender: None,
                },
            );

            let media_session = RtspMediaSession::new_publish_session(
                self.peer_addr,
                request.uri().clone(),
                this_session_id.clone(),
                media.clone(),
                track_transport.clone(),
                media_transport_io,
                self.rtsp_command_tx.subscribe(),
                self.runtime_handle
                    .get_publish_handle()
                    .unwrap()
                    .clone()
                    .read()
                    .await
                    .stream_data_producer
                    .clone(),
            )
            .await;
            if let Err(err) = media_session {
                if let Some((rtp_ch, rtcp_ch)) = assigned_interleaved {
                    self.interleaved_inbound_senders.remove(&rtp_ch);
                    self.interleaved_inbound_senders.remove(&rtcp_ch);
                }
                if let RtspServerError::InvalidTransport(err) = err {
                    tracing::error!("transport: {} is invalid", err);
                    return Ok(rtsp_server_simple_response(
                        RtspStatus::UnsupportedTransport,
                    ));
                } else {
                    tracing::error!("error while create new media session: {}", err);
                    return Err(err);
                }
            }
            let mut media_session = media_session.unwrap();
            tracing::info!(
                "media session created for session id: {}, control: {}",
                this_session_id,
                control_str
            );

            let mut server_transport = track_transport;
            if assigned_interleaved.is_none() {
                server_transport
                    .server_port
                    .replace((media_session.local_rtp_port, media_session.local_rtcp_port));
            }
            response_builder =
                response_builder.header(RtspHeader::Transport, format!("{}", server_transport));

            media_session.transport = server_transport.clone();
            self.obs
                .attach_track(media_session.track_obs(), &server_transport);
            tokio::task::spawn(async move {
                if let Err(err) = media_session.run().await {
                    tracing::error!("media session error: {:?}", err);
                } else {
                    tracing::info!("media session exited gracefully");
                }
            });

            match media.media_line.media_type {
                SDPMediaType::Video => {}
                SDPMediaType::Audio => {}
                _ => {
                    tracing::warn!("unsupported media type: {:?}", media.media_line.media_type);
                    return Ok(rtsp_server_simple_response(RtspStatus::BadRequest));
                }
            }
        }

        if self.session_id.is_none() {
            tracing::trace!("new publish session, session_id={}", this_session_id);
            self.session_id = Some(this_session_id.clone());
        }
        let response = response_builder
            .header(RtspHeader::Session, format!(
                "{};timeout={}",
                self.session_id.as_ref().unwrap(),
                self.timeout_ms.checked_div(1000).unwrap())
            )
            .header(RtspHeader::AcceptRanges, "npt")
            .header(RtspHeader::MediaProperties, "Random Access: No-Seeking, Content Modifications: TimeProgressing, Retention: Time-Duration=0.0")
            .ok()
            .build()?;

        Ok(response)
    }
}

trait RtspRequestHandler {
    async fn handle_request(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        // Handle the request here
        match request.method() {
            RtspMethod::Options => self.handle_options(request).await,
            RtspMethod::Describe => self.handle_describe(request).await,
            RtspMethod::Setup => self.handle_setup(request).await,
            RtspMethod::Play => self.handle_play(request).await,
            RtspMethod::Pause => self.handle_pause(request).await,
            RtspMethod::TearDown => self.handle_teardown(request).await,
            RtspMethod::GetParameter => self.handle_get_parameter(request).await,
            RtspMethod::PlayNotify => self.handle_play_notify(request).await,
            RtspMethod::SetParameter => self.handle_set_parameter(request).await,
            RtspMethod::Redirect => self.handle_redirect(request).await,
            RtspMethod::Announce => self.handle_announce(request).await,
            RtspMethod::Record => self.handle_record(request).await,
        }
    }
    async fn handle_options(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse>;
    async fn handle_describe(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse>;
    async fn handle_setup(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse>;
    async fn handle_play(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse>;
    async fn handle_pause(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse>;
    async fn handle_teardown(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse>;
    async fn handle_get_parameter(
        &mut self,
        request: &RtspRequest,
    ) -> RtspServerResult<RtspResponse>;
    async fn handle_set_parameter(
        &mut self,
        request: &RtspRequest,
    ) -> RtspServerResult<RtspResponse>;
    async fn handle_play_notify(&mut self, request: &RtspRequest)
    -> RtspServerResult<RtspResponse>;
    async fn handle_redirect(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse>;
    async fn handle_announce(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse>;
    async fn handle_record(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse>;
}

impl RtspRequestHandler for RtspSession {
    async fn handle_options(&mut self, _request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        let response = RtspResponse::builder()
            .status(RtspStatus::OK)
            .header(RtspHeader::Public, RTSP_METHODS.join(","))
            .build()?;
        Ok(response)
    }

    async fn handle_describe(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        // Handle DESCRIBE request
        let stream_properities: StreamProperties = request.uri().try_into()?;
        if let Some(resp) = self
            .check_auth(request, AuthAction::Describe, Some(&stream_properities))
            .await?
        {
            return Ok(resp);
        }
        let stream_id = StreamIdentifier {
            stream_name: stream_properities.stream_name,
            app: stream_properities.app,
        };
        let media_description =
            StreamCenter::describe(&self.stream_center_event_sender, &stream_id).await?;

        tracing::info!("media description: {:#?}", media_description);
        let mut sdp_builder = SdpBuilder::new()
            .version(0)
            .origin_user_name("-".to_string())
            .origin_session_id(0)
            .origin_session_version(0)
            .origin_net_type(SDPNetType::IN)
            .origin_addr_type(SDPAddrType::IP4)
            .origin_unicast_address("0.0.0.0".to_string())
            .session_name(format!("{}", media_description.stream_id))
            .attribute_extension(RtspSDPControl::Asterisk)
            .time_info(0, 0, vec![]);

        if media_description.has_audio
            && let Some(audio_config) = media_description.audio_conifg
        {
            let codec_id = (&audio_config).into();
            let payload_type = get_audio_rtp_payload_type(codec_id).unwrap();
            let encoding_params =
                (codec_id == codec_common::audio::AudioCodecCommon::OPUS).then_some(2);
            let mut audio_sdp = SdpMediaBuilder::new()
                .media_type(SDPMediaType::Audio)
                .port(0.into())
                .protocol(sdp_formats::session::SDPMediaProtocol::RtpAvp)
                .media_format(payload_type.to_string())
                .attribute_extension(RtspSDPControl::Relative("control=audio".to_owned()))
                .rtpmap(RtpMap {
                    payload_type,
                    encoding_name: audio_get_rtp_encoding_name(codec_id).unwrap().to_string(),
                    clock_rate: audio_get_rtp_clockrate(codec_id).unwrap().to_u64().unwrap(),
                    encoding_params,
                });
            match audio_config {
                AudioConfig::AAC(aac_config) => {
                    let audio_fmtp: RtpMpeg4Fmtp = aac_config.as_ref().try_into()?;
                    let fmtp = FormatParameters {
                        fmt: payload_type,
                        params: format!("{}", audio_fmtp),
                    };
                    audio_sdp = audio_sdp.fmtp(fmtp);
                }
                AudioConfig::Opus(opus_config) => {
                    let audio_fmtp = RtpOpusFmtp::from(&opus_config);
                    let fmtp = FormatParameters {
                        fmt: payload_type,
                        params: audio_fmtp.to_string(),
                    };
                    audio_sdp = audio_sdp.fmtp(fmtp);
                }
            }
            sdp_builder = sdp_builder.media_description(audio_sdp.build());
        }
        if media_description.has_video
            && let Some(video_config) = media_description.video_config
        {
            let codec_id = (&video_config).into();
            let payload_type = get_video_rtp_payload_type(codec_id).unwrap();
            let mut video_sdp = SdpMediaBuilder::new()
                .media_type(SDPMediaType::Video)
                .port(0.into())
                .protocol(sdp_formats::session::SDPMediaProtocol::RtpAvp)
                .media_format(payload_type.to_string())
                .attribute_extension(RtspSDPControl::Relative("control=video".to_owned()))
                .rtpmap(RtpMap {
                    payload_type,
                    encoding_name: video_get_rtp_encoding_name(codec_id).unwrap().to_string(),
                    clock_rate: video_get_rtp_clockrate(codec_id).unwrap().to_u64().unwrap(),
                    encoding_params: None,
                });
            match video_config {
                codec_common::video::VideoConfig::H264(h264_config) => {
                    let mut video_fmtp: RtpH264Fmtp =
                        RtpH264FmtpBuilder::from(h264_config.as_ref())
                            .packetization_mode(PacketizationMode::NonInterleaved)
                            .build();
                    video_fmtp.fmt = payload_type;
                    let fmtp = FormatParameters::from(video_fmtp);
                    video_sdp = video_sdp.fmtp(fmtp);
                }
                codec_common::video::VideoConfig::Hevc(hevc_config) => {
                    let hevc_fmtp = RtpHevcFmtp::from(hevc_config.as_ref());
                    let params = hevc_fmtp.to_string();
                    if !params.is_empty() {
                        video_sdp = video_sdp.fmtp(FormatParameters {
                            fmt: payload_type,
                            params,
                        });
                    }
                }
                codec_common::video::VideoConfig::Av1(av1_config) => {
                    let av1_fmtp = RtpAv1Fmtp::from(&av1_config.av1c);
                    let params = av1_fmtp.to_string();
                    if !params.is_empty() {
                        video_sdp = video_sdp.fmtp(FormatParameters {
                            fmt: payload_type,
                            params,
                        });
                    }
                }
                codec_common::video::VideoConfig::Vp8(_) => {
                    // RFC 7741 §6.1: `max-fr` and `max-fs` are optional receiver capability hints.
                }
                codec_common::video::VideoConfig::Vp9(vp9_config) => {
                    let fmtp = FormatParameters {
                        fmt: payload_type,
                        params: format!("profile-id={}", vp9_config.vpcc.profile.as_u8()),
                    };
                    video_sdp = video_sdp.fmtp(fmtp);
                }
            }
            sdp_builder = sdp_builder.media_description(video_sdp.build());
        }

        let sdp = sdp_builder.build();
        let sdp_str = sdp.to_string();
        self.sdp = Some(sdp);
        let response = RtspResponseBuilder::new()
            .header(RtspHeader::ContentType, "application/sdp")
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
            .build()?;

        Ok(response)
    }

    async fn handle_setup(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        let transport = request.headers().transport();
        if transport.is_none() {
            tracing::error!("transport header not found");
            return Ok(rtsp_server_simple_response(
                RtspStatus::UnsupportedTransport,
            ));
        }
        let transport = transport.unwrap();
        tracing::debug!(
            "creating new rtsp publish session with request: {}, transport: {}",
            request,
            transport
        );
        if self.sdp.is_none() {
            tracing::error!("sdp is not set by now, unable to handle SETUP request");
            return Ok(rtsp_server_simple_response(RtspStatus::NotAcceptable));
        }

        let transport_mode = if transport.mode.is_empty() {
            &TransportMode::Play
        } else {
            &transport.mode[0]
        };

        match transport_mode {
            TransportMode::Play => self.new_play_session(request, &transport).await,
            TransportMode::Record => self.new_publish_session(request, &transport).await,
            TransportMode::Other(mode) => {
                tracing::error!("unknow transport mode in SETUP method: {}", mode);
                Ok(rtsp_server_simple_response(
                    RtspStatus::UnsupportedTransport,
                ))
            }
        }
    }

    async fn handle_play(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        if let Some(res) = self.require_headers(request, &[RtspHeader::Session]) {
            return Ok(res);
        }
        if self.session_id.as_ref() != request.headers().get_unique(RtspHeader::Session) {
            return Ok(rtsp_server_simple_response(RtspStatus::SessionNotFound));
        }

        if self.runtime_handle.is_play() || self.runtime_handle.is_publish() {
            return Ok(rtsp_server_simple_response(
                RtspStatus::MethodNotValidInThisState,
            ));
        }
        let stream_prop: StreamProperties = request.uri().try_into()?;
        if let Some(resp) = self
            .check_auth(request, AuthAction::Play, Some(&stream_prop))
            .await?
        {
            return Ok(resp);
        }
        if let Some(response) = self.subscribe_stream(stream_prop).await? {
            return Ok(response);
        }
        let play_handle = self.runtime_handle.get_play_handle().unwrap().clone();
        let mut rtsp_command_receiver = self.rtsp_command_tx.subscribe();
        let rtsp_command_sender = self.rtsp_command_tx.clone();

        let frame_distributors: Vec<_> = {
            let sessions = self.media_sessions.read().await;
            sessions
                .values()
                .map(|value| {
                    value.media_frame_sender.as_ref()?;
                    Some((
                        matches!(value.media_sdp.media_line.media_type, SDPMediaType::Video),
                        value.media_frame_sender.clone().unwrap(),
                    ))
                })
                .collect()
        };
        if frame_distributors.iter().any(|v| v.is_none()) {
            tracing::error!(
                "no frame sender is set for media session: {:?}",
                self.session_id,
            );
            return Ok(rtsp_server_simple_response(RtspStatus::InternalServerError));
        }
        let frame_distributors: Vec<_> =
            frame_distributors.into_iter().map(|v| v.unwrap()).collect();
        tokio::spawn(async move {
            defer!(let _ = rtsp_command_sender.send(RtspSessionCommand::Stop););
            let mut first_frame_sent = false;
            loop {
                let frame = {
                    let mut play_handle = play_handle.write().await;
                    tokio::select! {
                        frame = play_handle.stream_data_consumer.recv() => frame,
                        cmd = rtsp_command_receiver.recv() => {
                            match cmd {
                                Ok(RtspSessionCommand::Stop)
                                | Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                    tracing::info!("play session received teardown command, exiting");
                                    return;
                                }
                                Ok(_) => continue,
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                    tracing::warn!(
                                        "play session command channel lagged, skipped {} messages",
                                        skipped
                                    );
                                    continue;
                                }
                            }
                        }
                    }
                };
                match frame {
                    Some(frame) => {
                        if !first_frame_sent
                            && !frame.is_sequence_header()
                            && !frame.is_video_key_frame()
                        {
                            continue;
                        }

                        if !first_frame_sent && frame.is_video_key_frame() {
                            first_frame_sent = true;
                        }
                        for (is_video, distributor) in &frame_distributors {
                            if (*is_video && frame.is_video() || !*is_video && frame.is_audio())
                                && let Err(err) = distributor.send(frame.clone()).await
                            {
                                tracing::error!("failed to distribute media frame: {}", err);
                                return;
                            }
                        }
                    }
                    None => {
                        tracing::info!("no more media frames, exiting");
                        return;
                    }
                }
            }
        });

        Ok(rtsp_server_simple_response(RtspStatus::OK))
    }

    async fn handle_pause(&mut self, _request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        Ok(rtsp_server_simple_response(RtspStatus::OK))
    }

    async fn handle_teardown(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        let session_id = request.headers().get_unique(RtspHeader::Session);
        if session_id.is_none() {
            return Ok(rtsp_server_simple_response(RtspStatus::BadRequest));
        }
        let session_id = session_id.unwrap();
        if self.session_id.is_none() || self.session_id.as_ref().unwrap().ne(session_id) {
            return Ok(rtsp_server_simple_response(RtspStatus::NotFound));
        }

        {
            tracing::info!("got teardown request, about to close session");
            self.on_session_pre_exit().await;
        }
        self.media_sessions.write().await.clear();
        self.interleaved_inbound_senders.clear();
        self.next_interleaved_channel = 0;
        self.session_id = None;
        self.sdp = None;
        self.range = None;

        Ok(rtsp_server_simple_response(RtspStatus::OK))
    }

    async fn handle_get_parameter(
        &mut self,
        request: &RtspRequest,
    ) -> RtspServerResult<RtspResponse> {
        tracing::debug!("get prarameter request: {}", request);
        Ok(rtsp_server_simple_response(RtspStatus::OK))
    }

    async fn handle_set_parameter(
        &mut self,
        _request: &RtspRequest,
    ) -> RtspServerResult<RtspResponse> {
        Ok(rtsp_server_simple_response(RtspStatus::OK))
    }

    async fn handle_play_notify(
        &mut self,
        _request: &RtspRequest,
    ) -> RtspServerResult<RtspResponse> {
        Ok(rtsp_server_simple_response(RtspStatus::OK))
    }

    async fn handle_redirect(&mut self, _request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        Ok(rtsp_server_simple_response(RtspStatus::OK))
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
        if content_type.is_none() || content_type.unwrap() != "application/sdp" {
            tracing::warn!(
                "announce content type is not application/sdp, got: {}",
                content_type.unwrap_or(&"None".to_owned())
            );
            return Ok(rtsp_server_simple_response(
                RtspStatus::UnsupportedMediaType,
            ));
        }

        let body = request.body().map(|v| v.parse::<Sdp>());

        if let Some(Ok(sdp)) = body {
            tracing::debug!("received SDP: {:?}", &sdp);
            self.sdp.replace(sdp);
        }

        Ok(rtsp_server_simple_response(RtspStatus::OK))
    }

    async fn handle_record(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        if let Some(range) = request.headers().get_unique(RtspHeader::Range) {
            self.range.replace(range.to_owned());
        }

        let mut response = RtspResponse::builder().status(RtspStatus::OK);
        if let Some(range) = &self.range {
            response = response.header(RtspHeader::Range, range);
        }
        Ok(response.build()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::response_header_appender::ResponseHeaderAppender;
    use futures::{SinkExt, StreamExt};
    use rtp_formats::{header::RtpHeader, packet::RtpTrivialPacket};
    use rtsp_formats::consts::version::RtspVersion;
    use std::time::Duration;
    use wire_codec::{WireDecode, WireEncode};

    // Valid Baseline H.264 16x16 SPS & PPS (base64: Z0IAKeNQFAe2AtwEBAaQeJEV, aM48gA==)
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

    fn spawn_stream_center() -> UnboundedSender<stream_center::events::StreamCenterEvent> {
        let mut center = StreamCenter::new();
        let tx = center.get_event_sender();
        tokio::spawn(async move {
            let _ = center.run().await;
        });
        tx
    }

    fn spawn_rtsp_session(
        stream_center_tx: UnboundedSender<stream_center::events::StreamCenterEvent>,
    ) -> UnifiyStreamed<RtspMessageFramed> {
        let (c2s_tx, c2s_rx) = tokio::sync::mpsc::channel::<Bytes>(1024);
        let (s2c_tx, s2c_rx) = tokio::sync::mpsc::channel::<Bytes>(1024);

        let server_io = ChannelIo::new(c2s_rx, s2c_tx);
        let client_io = ChannelIo::new(s2c_rx, c2s_tx);

        let mut session = RtspSession::new(
            stream_center_tx,
            Box::pin(server_io),
            "127.0.0.1:50000".parse().unwrap(),
        )
        .with_middleware(Box::new(ResponseHeaderAppender));

        tokio::spawn(async move {
            let _ = session.run().await;
        });

        UnifiyStreamed::new(Box::pin(client_io), RtspMessageFramed)
    }

    async fn send_and_recv_response(
        client: &mut UnifiyStreamed<RtspMessageFramed>,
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
            .header(RtspHeader::ContentType, "application/sdp")
            .body(TEST_SDP.to_owned())
            .build()
            .unwrap();
        let res = send_and_recv_response(&mut pub_client, announce).await;
        assert_eq!(res.status(), RtspStatus::OK);

        // Request TCP interleaved without specifying channel ids -> server allocates 0-1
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

        // Send interleaved H.264 RTP packets (seq 1..=55 to exceed MixQueue's initial buffer of 50)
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

        // Wait briefly for StreamCenter to receive VideoConfig + IDR frame
        tokio::time::sleep(Duration::from_millis(150)).await;

        // 2. Player connects and plays via DESCRIBE + SETUP (RTP/AVP/TCP;unicast;interleaved=0-1) + PLAY
        let mut play_client = spawn_rtsp_session(stream_center_tx.clone());

        let describe = RtspRequest::builder()
            .method(RtspMethod::Describe)
            .uri("rtsp://127.0.0.1:8554/live/tcp_test".parse().unwrap())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "1")
            .header(RtspHeader::Accept, "application/sdp")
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

        // Send more IDR frames from publisher so player receives interleaved RTP packet(s)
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

        // Player should receive at least one interleaved RTP packet on channel 0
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

        // Clean TEARDOWN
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
            let (c2s_tx, c2s_rx) = tokio::sync::mpsc::channel::<Bytes>(1024);
            let (s2c_tx, s2c_rx) = tokio::sync::mpsc::channel::<Bytes>(1024);
            let server_io = ChannelIo::new(c2s_rx, s2c_tx);
            let client_io = ChannelIo::new(s2c_rx, c2s_tx);
            let session_obs = RtspSessionObs::register_with_id(
                &obs_hub,
                obs_id.to_owned(),
                "127.0.0.1:50001".parse().unwrap(),
            );
            let mut session = RtspSession::new(
                stream_center_tx.clone(),
                Box::pin(server_io),
                "127.0.0.1:50001".parse().unwrap(),
            )
            .with_observability(session_obs)
            .with_middleware(Box::new(ResponseHeaderAppender));

            tokio::spawn(async move {
                let _ = session.run().await;
                session.finish_observability("closed");
            });
            UnifiyStreamed::new(Box::pin(client_io), RtspMessageFramed)
        };

        let mut pub_client = spawn_obs_session("rtsp-pub-1");
        let announce = RtspRequest::builder()
            .method(RtspMethod::Announce)
            .uri("rtsp://127.0.0.1:8554/live/obs_rtsp".parse().unwrap())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, "1")
            .header(RtspHeader::ContentType, "application/sdp")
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
}
