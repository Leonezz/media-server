//! Control requests that need authentication, StreamCenter or socket access.
use std::time::Instant;

use chrono::TimeDelta;
use iana_formats::media_types::{MIME_APPLICATION_SDP, mime_matches};
use rtsp_formats::{
    consts::{methods::RtspMethod, status::RtspStatus},
    header::RtspHeader,
    request::RtspRequest,
    response::{RtspResponse, builder::RtspResponseBuilder},
};
use sdp_formats::session::{SDPMediaType, Sdp};
use server_utils::{
    auth::{AuthAction, AuthCredential, AuthDecision, AuthProtocol, AuthRequest},
    stream_properities::StreamProperties,
};
use stream_center::{
    errors::StreamCenterError,
    events::{
        EndpointInfo, NegotiationSnapshot, PublishRequest, RevisionPolicy, SubscribeCondition,
        SubscribeRequest,
    },
    stream_source::{ParsedContext, PlayProtocol, PublishProtocol, StreamIdentifier},
};
use tokio::io::{AsyncRead, AsyncWrite};
use tracing::Instrument;
use utils::random::{random_u32, uniform_random_f64};
use uuid::Uuid;

use super::{ActiveRtspRole, RtspSession, udp::UdpPair};
use crate::{
    engine::{RtspDirection, RtspEngineMode, build_describe_sdp},
    errors::{RtspServerError, RtspServerResult},
    rtsp_server_simple_response,
};

fn playback_options(props: &StreamProperties) -> Option<ParsedContext> {
    let options = ParsedContext::from(&props.stream_context);
    if options.audio_only && (options.video_only || options.preferred_layer.is_some()) {
        return None;
    }
    Some(options)
}

impl<IO: AsyncRead + AsyncWrite + Unpin + Send> RtspSession<IO> {
    pub(super) async fn respond(&mut self, request: RtspRequest) -> RtspServerResult<()> {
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
            Err(RtspServerError::StreamCenterError(StreamCenterError::StreamNotFound(s))) => {
                tracing::error!("rtsp stream not found: {:?}", s);
                rtsp_server_simple_response(RtspStatus::NotFound)
            }
            Err(RtspServerError::StreamCenterError(StreamCenterError::DuplicateStream(err))) => {
                tracing::error!("rtsp stream already published: {:?}", err);
                rtsp_server_simple_response(RtspStatus::BadRequest)
            }
            Err(RtspServerError::StreamCenterError(StreamCenterError::Busy)) => {
                rtsp_server_simple_response(RtspStatus::ServiceUnavailable)
            }
            Err(RtspServerError::StreamCenterError(
                StreamCenterError::PublicationChanged
                | StreamCenterError::NegotiationStale
                | StreamCenterError::TrackUnavailable
                | StreamCenterError::InvalidLayer(_),
            )) => rtsp_server_simple_response(RtspStatus::MethodNotValidInThisState),
            Err(RtspServerError::RtpAdapter(_)) if request.method() == RtspMethod::Setup => {
                rtsp_server_simple_response(RtspStatus::UnsupportedMediaType)
            }
            Err(err) => {
                tracing::error!("error processing rtsp control request: {}", err);
                rtsp_server_simple_response(RtspStatus::InternalServerError)
            }
        };
        self.engine.send_response(&request, response)
    }

    fn endpoint(&self) -> EndpointInfo {
        EndpointInfo::new(Some(self.obs.session_id().to_owned()), Some(self.peer_addr))
    }

    async fn dispatch_control_request(
        &mut self,
        request: &RtspRequest,
    ) -> RtspServerResult<RtspResponse> {
        match request.method() {
            RtspMethod::Describe | RtspMethod::Announce
                if self.engine.mode() != RtspEngineMode::Idle =>
            {
                Ok(rtsp_server_simple_response(
                    RtspStatus::MethodNotValidInThisState,
                ))
            }
            RtspMethod::Describe => self.handle_describe(request).await,
            RtspMethod::Announce => self.handle_announce(request).await,
            RtspMethod::Setup => self.handle_setup(request).await,
            RtspMethod::Play => self.handle_play(request).await,
            RtspMethod::TearDown => {
                self.cleanup_stream_role().await?;
                Ok(rtsp_server_simple_response(RtspStatus::OK))
            }
            _ => Ok(rtsp_server_simple_response(RtspStatus::OK)),
        }
    }

    async fn handle_describe(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        let stream_props: StreamProperties = request.uri().try_into()?;
        if let Some(resp) = self
            .check_auth(request, AuthAction::Describe, &stream_props)
            .await?
        {
            return Ok(resp);
        }
        let Some(options) = playback_options(&stream_props) else {
            return Ok(rtsp_server_simple_response(RtspStatus::BadRequest));
        };
        let stream_id = StreamIdentifier {
            stream_name: stream_props.stream_name,
            app: stream_props.app,
        };
        let mut media_description = match self
            .center
            .describe_layer(&stream_id, options.preferred_layer.as_deref())
            .await
        {
            Ok(description) => description,
            Err(StreamCenterError::InvalidLayer(_)) => {
                return Ok(rtsp_server_simple_response(RtspStatus::NotAcceptable));
            }
            Err(error) => return Err(error.into()),
        };
        // SDP and the later PLAY condition must refer to the same decoder
        // configuration. A named layer cannot fall back to audio alone.
        let layer_required = options.preferred_layer.is_some();
        media_description.has_audio &=
            !options.video_only && media_description.audio_config.is_some();
        media_description.has_video &=
            !options.audio_only && media_description.video_config.is_some();
        if !media_description.has_video && (layer_required || !media_description.has_audio) {
            return Ok(rtsp_server_simple_response(RtspStatus::NotAcceptable));
        }
        let sdp = build_describe_sdp(&media_description)?;
        let response = RtspResponseBuilder::new()
            .header(RtspHeader::ContentType, MIME_APPLICATION_SDP)
            .header(RtspHeader::ContentBase, request.uri().as_str())
            .header(
                RtspHeader::Expires,
                chrono::Utc::now()
                    .checked_add_signed(TimeDelta::minutes(1))
                    .unwrap()
                    .to_rfc2822(),
            )
            .body(sdp.to_string())
            .status(RtspStatus::OK)
            .build()?;
        if let Err(resp) =
            self.engine
                .set_presentation(sdp, request.uri().clone(), RtspDirection::Play)
        {
            return Ok(resp);
        }
        self.role = ActiveRtspRole::Described {
            negotiation: NegotiationSnapshot::from_description(
                &media_description,
                RevisionPolicy::Exact,
            )
            .restrict(media_description.has_audio, media_description.has_video),
            selected_layer: media_description.selected_layer,
            layer_required,
        };
        Ok(response)
    }

    async fn handle_announce(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        let stream_props: StreamProperties = request.uri().try_into()?;
        if let Some(resp) = self
            .check_auth(request, AuthAction::Publish, &stream_props)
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

        let Some(Ok(sdp)) = request.body().map(|v| v.parse::<Sdp>()) else {
            return Ok(rtsp_server_simple_response(RtspStatus::BadRequest));
        };
        if let Err(resp) =
            self.engine
                .set_presentation(sdp, request.uri().clone(), RtspDirection::Record)
        {
            return Ok(resp);
        }
        self.role = ActiveRtspRole::Announced(StreamIdentifier {
            app: stream_props.app,
            stream_name: stream_props.stream_name,
        });
        Ok(rtsp_server_simple_response(RtspStatus::OK))
    }

    async fn handle_setup(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        let plan = match self.engine.prepare_setup(request) {
            Ok(p) => p,
            Err(resp) => return Ok(resp),
        };
        let pair = match plan.client_ports() {
            Some(ports) => Some(UdpPair::bind(self.peer_addr.ip(), ports).await?),
            None => None,
        };
        let staged = plan.stage(
            Instant::now(),
            random_u32(),
            Uuid::now_v7().to_string(),
            pair.as_ref().map(UdpPair::ports),
            uniform_random_f64(0.5, 1.5),
        )?;

        // Only the first recording track needs to acquire the authorized target.
        // Failure drops the UDP pair and staged track without disturbing earlier SETUPs.
        if let ActiveRtspRole::Announced(id) = &self.role {
            let mut publish = PublishRequest::new(PublishProtocol::RTSP, id.clone());
            publish.endpoint =
                EndpointInfo::new(Some(self.obs.session_id().to_owned()), Some(self.peer_addr));
            let publication = self.center.publish(publish).await?;
            self.obs.on_stream_bound(id);
            self.role = ActiveRtspRole::Publishing(publication);
        }
        let commit = staged.commit();
        if let Some(pair) = pair {
            self.udp_tracks.add(commit.track_index, pair);
        }
        self.obs
            .attach_track(commit.track_obs, &commit.server_transport);
        Ok(commit.response)
    }

    async fn handle_play(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        let ActiveRtspRole::Described {
            negotiation,
            selected_layer,
            layer_required,
        } = &self.role
        else {
            return Ok(rtsp_server_simple_response(
                RtspStatus::MethodNotValidInThisState,
            ));
        };
        if self.engine.mode() != RtspEngineMode::PlaySetup {
            return Ok(rtsp_server_simple_response(
                RtspStatus::MethodNotValidInThisState,
            ));
        }
        let stream_props: StreamProperties = request.uri().try_into()?;
        if let Some(resp) = self
            .check_auth(request, AuthAction::Play, &stream_props)
            .await?
        {
            return Ok(resp);
        }

        let Some(options) = playback_options(&stream_props) else {
            return Ok(rtsp_server_simple_response(RtspStatus::BadRequest));
        };
        // PLAY can narrow the tracks installed by SETUP, but cannot switch
        // the RID described by SDP or discard an explicitly requested layer.
        let audio = self.engine.has_track(SDPMediaType::Audio) && !options.video_only;
        let video = self.engine.has_track(SDPMediaType::Video) && !options.audio_only;
        if (!video && (!audio || *layer_required || options.preferred_layer.is_some()))
            || (options.preferred_layer.is_some() && options.preferred_layer != *selected_layer)
        {
            return Ok(rtsp_server_simple_response(
                RtspStatus::MethodNotValidInThisState,
            ));
        }
        let negotiated = negotiation.clone().restrict(audio, video);
        let request = SubscribeRequest {
            protocol: PlayProtocol::RTSP,
            stream_id: StreamIdentifier {
                app: stream_props.app,
                stream_name: stream_props.stream_name,
            },
            endpoint: self.endpoint(),
            context: stream_props.stream_context,
            condition: SubscribeCondition::Negotiated(negotiated),
        };
        let subscription = match self.center.subscribe(request).await {
            Ok(subscription) => subscription,
            Err(err) => {
                // Busy is retryable with the existing Session ID and SETUP transports.
                if !matches!(err, StreamCenterError::Busy) {
                    self.cleanup_stream_role().await?;
                }
                return Err(err.into());
            }
        };
        self.obs
            .on_stream_bound(&subscription.publication().stream_id);
        self.role = ActiveRtspRole::Playing(subscription);
        self.engine.mark_playing(video);
        Ok(rtsp_server_simple_response(RtspStatus::OK))
    }

    fn check_auth(
        &self,
        request: &RtspRequest,
        action: AuthAction,
        stream_props: &StreamProperties,
    ) -> impl std::future::Future<Output = RtspServerResult<Option<RtspResponse>>> + Send + 'static
    {
        let auth = self.auth.clone();
        let auth_header = request
            .headers()
            .get_unique(RtspHeader::Authorization)
            .map(|s| s.as_str());
        let query_params = &stream_props.stream_context;
        let auth_req = AuthRequest::new(AuthProtocol::Rtsp, action)
            .with_stream(stream_props.app.clone(), stream_props.stream_name.clone())
            .with_peer_addr(Some(self.peer_addr))
            .with_credential(AuthCredential::from_header_or_query(
                auth_header,
                query_params,
            ))
            .with_query_params(query_params.clone());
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
