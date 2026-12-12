//! Control requests that need authentication, StreamCenter or socket access.
use std::{collections::HashMap, time::Instant};

use chrono::TimeDelta;
use iana_formats::media_types::{MIME_APPLICATION_SDP, mime_matches};
use rtsp_formats::{
    consts::{methods::RtspMethod, status::RtspStatus},
    header::RtspHeader,
    request::RtspRequest,
    response::{RtspResponse, builder::RtspResponseBuilder},
};
use sdp_formats::session::Sdp;
use server_utils::{
    auth::{AuthAction, AuthCredential, AuthDecision, AuthProtocol, AuthRequest},
    stream_properities::StreamProperties,
};
use stream_center::{
    errors::StreamCenterError,
    events::EndpointInfo,
    stream_center::StreamCenter,
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier},
};
use tokio::io::{AsyncRead, AsyncWrite};
use tracing::Instrument;
use utils::random::{random_u32, uniform_random_f64};
use uuid::Uuid;

use super::{ActiveRtspRole, RtspSession, udp::UdpPair};
use crate::{
    engine::{RtspEngineMode, build_describe_sdp},
    errors::{RtspServerError, RtspServerResult},
    rtsp_server_simple_response,
};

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
                self.endpoint(),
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

        let pair = match plan.client_ports {
            Some(ports) => Some(UdpPair::bind(self.peer_addr.ip(), ports).await?),
            None => None,
        };
        let udp_ports = pair.as_ref().map(UdpPair::ports);
        let commit = self.engine.commit_setup(
            Instant::now(),
            plan,
            random_u32(),
            Uuid::now_v7().to_string(),
            udp_ports,
            uniform_random_f64(0.5, 1.5),
        )?;

        if let Some(pair) = pair {
            self.udp_tracks.add(commit.track_index, pair);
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
            self.endpoint(),
            &props.stream_context,
        )
        .await?;
        self.obs.on_stream_bound(&stream_id);
        self.role = ActiveRtspRole::Playing {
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
