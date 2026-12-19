//! Control requests that need authentication, StreamCenter or socket access.
use std::{io, time::Duration};

use chrono::TimeDelta;
use iana_formats::media_types::{MIME_APPLICATION_SDP, mime_matches};
use rtsp_formats::{
    consts::{methods::RtspMethod, status::RtspStatus},
    header::RtspHeader,
    request::RtspRequest,
    response::RtspResponse,
};
use sdp_formats::session::{SDPMediaType, Sdp};
use server_utils::{
    auth::{
        AuthCredential, AuthError, AuthProtocol, AuthorizedRequest, DescribeIntent, Intent,
        PlayIntent, PublishIntent, RequestMeta, RtspRequestLine, authorize_rtsp,
    },
    params::{self, ParamError},
};
use stream_center::{
    errors::StreamCenterError,
    events::{NegotiationSnapshot, PublishRequest, RevisionPolicy, SubscribeRequest},
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::EndpointInfo;
use tokio::io::{AsyncRead, AsyncWrite};
use tracing::Instrument;
use utils::random::{random_u32, uniform_random_f64};
use uuid::Uuid;
use yams_diagnostics::{ContextError, frame, log_failure};

use super::{ActiveRtspRole, RtspSession, udp::UdpPair};
use crate::{
    engine::{RtspDirection, RtspEngineMode, build_describe_sdp},
    errors::{RtspServerError, RtspServerResult},
    rtsp_server_simple_response,
};

impl<IO: AsyncRead + AsyncWrite + Unpin + Send> RtspSession<IO> {
    pub(super) async fn respond(&mut self, request: RtspRequest) -> RtspServerResult<()> {
        let span = tracing::debug_span!(target:"yams.span",
            "handle_rtsp_request",
            method = %request.method(),
            session_id = %self.obs.session_id(),
            cseq = ?request.headers().cseq(),
        );
        let timeout = tokio::time::Instant::now() + Duration::from_secs(10);
        let result = tokio::time::timeout_at(
            self.expires_at.map_or(timeout, |d| d.min(timeout)),
            self.dispatch_control_request(&request).instrument(span),
        )
        .await;
        // A DESCRIBE deadline can interrupt an in-flight PLAY. Release the
        // expired setup before queuing 403 so the session timer cannot drop it.
        let res = if request.method() == RtspMethod::Play
            && matches!(&self.role, ActiveRtspRole::Described { description, .. } if description.grant().is_expired())
        {
            self.cleanup_stream_role().await?;
            Err(AuthError::forbidden("expired grant").into())
        } else {
            result.map_err(|elapsed| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    ContextError::with_frame(
                        elapsed,
                        frame!(
                            "rtsp.control",
                            method = <&'static str>::from(&request.method())
                        ),
                    ),
                )
            })?
        };
        let response = match res {
            Ok(resp) => resp,
            Err(RtspServerError::Authorization(AuthError::Unauthorized { challenge, .. })) => {
                let mut builder = RtspResponse::builder(RtspStatus::Unauthorized);
                {
                    builder = builder.header(RtspHeader::WWWAuthenticate, challenge.to_string())?;
                }
                builder.build()?
            }
            Err(RtspServerError::Authorization(AuthError::Unavailable)) => {
                rtsp_server_simple_response(RtspStatus::ServiceUnavailable)
            }
            Err(RtspServerError::Authorization(AuthError::Forbidden { .. })) => {
                rtsp_server_simple_response(RtspStatus::Forbidden)
            }
            Err(RtspServerError::Parameters(_)) => {
                rtsp_server_simple_response(RtspStatus::BadRequest)
            }
            Err(RtspServerError::StreamCenterError(StreamCenterError::StreamNotFound(_))) => {
                rtsp_server_simple_response(RtspStatus::NotFound)
            }
            Err(RtspServerError::StreamCenterError(StreamCenterError::DuplicateStream(_))) => {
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
            Err(error) => {
                log_failure!(
                    ERROR,
                    "rtsp.control",
                    &error,
                    error.reason(),
                    "RTSP control request failed",
                    session_id = self.session_id(),
                    method = tracing::field::display(request.method()),
                    cseq = request.headers().cseq(),
                    status = 500
                );
                rtsp_server_simple_response(RtspStatus::InternalServerError)
            }
        };
        let starting_play =
            request.method() == RtspMethod::Play && response.status() == RtspStatus::OK;
        self.engine.send_response(&request, response)?;
        if starting_play {
            // Do not poll the subscription (including cached GOPs) until the
            // PLAY response has crossed the TCP flush boundary.
            tokio::time::timeout_at(
                self.expires_at.map_or(timeout, |d| d.min(timeout)),
                self.flush_tcp(),
            )
            .await
            .map_err(|elapsed| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    ContextError::with_frame(elapsed, frame!("rtsp.flush_play")),
                )
            })??;
        }
        Ok(())
    }

    fn endpoint(&self) -> EndpointInfo {
        EndpointInfo::new(Some(self.obs.session_id().to_owned()), Some(self.peer_addr))
    }

    async fn dispatch_control_request(
        &mut self,
        request: &RtspRequest,
    ) -> RtspServerResult<RtspResponse> {
        let uri = request.uri()?;
        if request.headers().get(RtspHeader::Authorization).len() > 1
            || uri.password().is_some()
            || !uri.username().is_empty()
        {
            return Ok(rtsp_server_simple_response(RtspStatus::BadRequest));
        }
        if matches!(request.method(), RtspMethod::Setup | RtspMethod::Record) {
            let provided = request
                .headers()
                .get_unique(RtspHeader::Authorization)
                .is_some();
            match &self.role {
                ActiveRtspRole::Announced(publisher) | ActiveRtspRole::Publishing(_, publisher) => {
                    self.verify_bound_grant(request, publisher, provided)
                        .await?
                }
                ActiveRtspRole::Described { description, .. } => {
                    self.verify_bound_grant(request, description, provided)
                        .await?
                }
                _ => {}
            }
        }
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
            RtspMethod::Record => {
                if !matches!(&self.role, ActiveRtspRole::Publishing(publication, _) if !publication.is_closed() && publication.lifetime().is_active())
                {
                    return Ok(rtsp_server_simple_response(
                        RtspStatus::MethodNotValidInThisState,
                    ));
                }
                let mut response = RtspResponse::builder(RtspStatus::OK);
                if let Some(range) = request.headers().get_unique(RtspHeader::Range) {
                    response = response.header(RtspHeader::Range, range)?;
                }
                Ok(response.build()?)
            }
            RtspMethod::TearDown => {
                self.cleanup_stream_role().await?;
                Ok(rtsp_server_simple_response(RtspStatus::OK))
            }
            _ => Ok(rtsp_server_simple_response(RtspStatus::OK)),
        }
    }

    async fn handle_describe(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        let description = self
            .check_auth(
                request,
                DescribeIntent {
                    stream: params::stream_from_url(request.uri()?)?,
                    options: params::parse_playback(request.uri()?.query())?,
                },
            )
            .await?;
        let stream_id = &description.payload().stream;
        let options = &description.payload().options;
        let mut media_description = match self
            .center
            .describe_layer(stream_id, options.preferred_layer())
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
        let layer_required = options.preferred_layer().is_some();
        media_description.has_audio &=
            options.tracks().audio() && media_description.audio_config.is_some();
        media_description.has_video &=
            options.tracks().video() && media_description.video_config.is_some();
        if !media_description.has_video && (layer_required || !media_description.has_audio) {
            return Ok(rtsp_server_simple_response(RtspStatus::NotAcceptable));
        }
        let sdp = build_describe_sdp(&media_description)?;
        let mut content_base = request.uri()?.clone();
        content_base.set_query(None);
        let response = RtspResponse::builder(RtspStatus::OK)
            .header(RtspHeader::ContentBase, content_base.as_str())?
            .header(
                RtspHeader::Expires,
                chrono::Utc::now()
                    .checked_add_signed(TimeDelta::minutes(1))
                    .unwrap()
                    .to_rfc2822(),
            )?
            .body(rtsp_formats::header::ContentType::Sdp, sdp.to_string())
            .build()?;
        if let Err(resp) = self
            .engine
            .set_presentation(sdp, content_base, RtspDirection::Play)
        {
            return Ok(resp);
        }
        self.expires_at = description.grant().expires_at;
        self.role = ActiveRtspRole::Described {
            negotiation: Box::new(NegotiationSnapshot::from_description(
                &media_description,
                RevisionPolicy::Exact,
            )),
            selected_layer: media_description.selected_layer,
            description,
        };
        Ok(response)
    }

    async fn handle_announce(&mut self, request: &RtspRequest) -> RtspServerResult<RtspResponse> {
        if request.uri()?.query().is_some() {
            return Err(ParamError::Unexpected.into());
        }
        let publisher = self
            .check_auth(
                request,
                PublishIntent {
                    stream: params::stream_from_url(request.uri()?)?,
                },
            )
            .await?;
        let content_type = request.headers().get_unique(RtspHeader::ContentType);
        if !content_type.is_some_and(|ct| mime_matches(ct, MIME_APPLICATION_SDP)) {
            return Ok(rtsp_server_simple_response(
                RtspStatus::UnsupportedMediaType,
            ));
        }

        let Ok(Some(sdp)) = request
            .body_text()
            .map(|body| body.and_then(|v| v.parse::<Sdp>().ok()))
        else {
            return Ok(rtsp_server_simple_response(RtspStatus::BadRequest));
        };
        if let Err(resp) =
            self.engine
                .set_presentation(sdp, request.uri()?.clone(), RtspDirection::Record)
        {
            return Ok(resp);
        }
        self.expires_at = publisher.grant().expires_at;
        self.role = ActiveRtspRole::Announced(publisher);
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
            super::engine_now(),
            random_u32(),
            Uuid::now_v7().to_string(),
            pair.as_ref().map(UdpPair::ports),
            uniform_random_f64(0.5, 1.5),
        )?;

        // Only the first recording track needs to acquire the authorized target.
        // Failure drops the UDP pair and staged track without disturbing earlier SETUPs.
        if let ActiveRtspRole::Announced(publisher) = &self.role {
            if publisher.grant().is_expired() {
                return Err(AuthError::forbidden("expired grant").into());
            }
            let id = &publisher.payload().stream;
            let mut publish = PublishRequest::new(PublishProtocol::RTSP, id.clone());
            publish.attributes = publisher.grant().attributes.clone();
            publish.endpoint =
                EndpointInfo::new(Some(self.obs.session_id().to_owned()), Some(self.peer_addr));
            let publication = self.center.publish(publish).await?;
            if publisher.grant().is_expired() {
                publication.close().await?;
                return Err(AuthError::forbidden("expired grant").into());
            }
            self.obs.on_stream_bound(id);
            self.role = ActiveRtspRole::Publishing(publication, publisher.clone());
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
            description,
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
        let stream = params::stream_from_url(request.uri()?)?;
        let described = description.payload();
        if description.grant().is_expired() {
            return Err(AuthError::forbidden("expired grant").into());
        }
        if stream != described.stream {
            return Ok(rtsp_server_simple_response(
                RtspStatus::MethodNotValidInThisState,
            ));
        }
        let options = params::parse_playback_update(request.uri()?.query(), &described.options)?;
        let audio = self.engine.has_track(SDPMediaType::Audio);
        let video = self.engine.has_track(SDPMediaType::Video);
        let Ok(effective) = options.negotiate(audio, video) else {
            return Ok(rtsp_server_simple_response(
                RtspStatus::MethodNotValidInThisState,
            ));
        };
        if options.preferred_layer().is_some()
            && options.preferred_layer() != selected_layer.as_deref()
        {
            return Ok(rtsp_server_simple_response(
                RtspStatus::MethodNotValidInThisState,
            ));
        }
        let play = self
            .check_auth(
                request,
                PlayIntent {
                    stream,
                    options: effective.options(),
                },
            )
            .await?;
        let (_, intent, grant) = play.into_parts();
        // Authentication can suspend while the original DESCRIBE grant expires.
        if description.grant().is_expired() || grant.subject != description.grant().subject {
            return Err(AuthError::forbidden("invalid RTSP grant").into());
        }
        let video = intent.options.tracks().video();
        let mut request = SubscribeRequest::negotiated(
            PlayProtocol::RTSP,
            negotiation.as_ref().clone(),
            intent.options,
            audio,
            video,
        )?;
        request.endpoint = self.endpoint();
        request.attributes = grant.attributes.clone();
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
        if grant.is_expired() || description.grant().is_expired() {
            subscription.close().await?;
            return Err(AuthError::forbidden("expired grant").into());
        }
        self.expires_at = grant.expires_at;
        self.obs
            .on_stream_bound(&subscription.publication().stream_id);
        self.role = ActiveRtspRole::Playing(subscription);
        self.engine.mark_playing(video);
        Ok(rtsp_server_simple_response(RtspStatus::OK))
    }

    fn verify_bound_grant<'a, T: Intent + Send + Clone + 'a>(
        &self,
        request: &'a RtspRequest,
        bound: &AuthorizedRequest<T>,
        provided: bool,
    ) -> impl Future<Output = RtspServerResult<()>> + Send + 'a {
        let grant = bound.grant().clone();
        let check = provided.then(|| self.check_auth(request, bound.payload().clone()));
        async move {
            if let Some(check) = check {
                let current = check.await?;
                if current.grant().subject != grant.subject || current.grant().is_expired() {
                    return Err(AuthError::forbidden("conflicting RTSP grant").into());
                }
            }
            if grant.is_expired() {
                return Err(AuthError::forbidden("expired RTSP grant").into());
            }
            Ok(())
        }
    }

    fn check_auth<'a, T: Intent + Send + 'a>(
        &self,
        request: &'a RtspRequest,
        intent: T,
    ) -> impl Future<Output = RtspServerResult<AuthorizedRequest<T>>> + Send + 'a {
        let auth = self.auth.clone();
        let meta = RequestMeta::new(
            AuthProtocol::Rtsp,
            Some(self.peer_addr),
            Some(self.obs.session_id().to_owned()),
        );
        let line = RtspRequestLine {
            method: (&request.method()).into(),
            target: request.request_target(),
        };
        let credential = request
            .headers()
            .get_unique(RtspHeader::Authorization)
            .map(|v| AuthCredential::from_authorization_header(v))
            .transpose();
        async move {
            let credential = credential
                .map_err(|_| ParamError::Invalid("authorization"))?
                .unwrap_or_default();
            Ok(authorize_rtsp(&auth, meta, intent, &credential, line).await?)
        }
    }
}
