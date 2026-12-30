//! Control requests that need authentication, StreamCenter or socket access.
use std::time::Duration;

use chrono::TimeDelta;
use iana_formats::media_types::{MIME_APPLICATION_SDP, mime_matches};
use rtp_formats::errors::RtpError;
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
        PlayIntent, PlayMulticastIntent, PublishIntent, RequestMeta, RtspRequestLine,
        authorize_rtsp,
    },
    params::{self, ParamError},
    playback::LiveSubscription,
};
use stream_center::{
    errors::StreamCenterError,
    events::{NegotiationSnapshot, PublishRequest, RevisionPolicy, SubscribeRequest},
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::EndpointInfo;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tracing::Instrument;
use utils::random::{random_u32, uniform_random_f64};
use uuid::Uuid;
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure};

use super::{ActiveRtspRole, RtspSession, udp::UdpPair};
use crate::{
    engine::{RtspDirection, RtspEngineMode, build_describe_sdp_with_vvc_mode},
    errors::{RtspServerError, RtspServerResult},
    rtsp_server_simple_response,
};

#[derive(Default)]
pub(super) struct ControlFailures {
    rejected: FailureCount,
    unavailable: FailureCount,
    internal: FailureCount,
}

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
                RtspServerError::timeout(
                    elapsed,
                    frame!(
                        "rtsp.control",
                        method = <&'static str>::from(&request.method())
                    ),
                )
            })?
        };
        let response = match res {
            Ok(resp) => resp,
            Err(error @ (RtspServerError::PipelineLimit { .. } | RtspServerError::IoError(_)))
                if request.method() == RtspMethod::Describe =>
            {
                return Err(error);
            }
            Err(error) => self.reject_control(&request, &error)?,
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
            .map_err(|elapsed| RtspServerError::timeout(elapsed, frame!("rtsp.flush_play")))??;
        }
        Ok(())
    }

    fn reject_control(
        &mut self,
        request: &RtspRequest,
        error: &RtspServerError,
    ) -> RtspServerResult<RtspResponse> {
        use RtspServerError as E;
        let status = match error {
            E::Authorization(AuthError::Unauthorized { .. }) => RtspStatus::Unauthorized,
            E::Authorization(AuthError::Forbidden { .. }) => RtspStatus::Forbidden,
            E::Authorization(AuthError::Unavailable { .. })
            | E::StreamCenterError(
                StreamCenterError::Busy
                | StreamCenterError::Source(_)
                | StreamCenterError::DuplicateStream(_)
                | StreamCenterError::PublicationChanged
                | StreamCenterError::NegotiationStale,
            ) => RtspStatus::ServiceUnavailable,
            E::SetupRejected(status) => *status,
            E::SelectTrack(_) => RtspStatus::UnsupportedMediaType,
            E::BuildDescription(_)
                if matches!(
                    yams_diagnostics::find_source::<RtpError>(error),
                    Some(RtpError::UnsupportedVideoCodec(_) | RtpError::VvcConfiguration(_))
                ) =>
            {
                RtspStatus::NotAcceptable
            }
            E::ConflictingPayloads(_) | E::Parameters(_) | E::InvalidAnnouncement(_) => {
                RtspStatus::BadRequest
            }
            E::StreamCenterError(StreamCenterError::StreamNotFound(_)) => RtspStatus::NotFound,
            E::StreamCenterError(
                StreamCenterError::TrackUnavailable | StreamCenterError::InvalidLayer(_),
            ) => RtspStatus::MethodNotValidInThisState,
            E::RtpAdapter(_) if request.method() == RtspMethod::Setup => {
                RtspStatus::UnsupportedMediaType
            }
            _ => RtspStatus::InternalServerError,
        };

        // A flood of client errors must not hide the first operational failure.
        let failures = &mut self.control_failures;
        let counter = match status {
            RtspStatus::InternalServerError => &mut failures.internal,
            RtspStatus::ServiceUnavailable => &mut failures.unavailable,
            _ => &mut failures.rejected,
        };
        if let Some(count) = counter.record() {
            macro_rules! report {
                ($level:ident) => {
                    log_failure!(
                        $level,
                        "rtsp.control",
                        error,
                        error.reason(),
                        "RTSP control request failed",
                        session_id = self.session_id(),
                        method = tracing::field::display(request.method()),
                        cseq = request.headers().cseq(),
                        status = u16::from(status),
                        count = count
                    )
                };
            }
            match status {
                RtspStatus::InternalServerError => report!(ERROR),
                RtspStatus::ServiceUnavailable => report!(WARN),
                _ => report!(DEBUG),
            }
        }

        if let E::Authorization(AuthError::Unauthorized { challenge, .. }) = error {
            return Ok(RtspResponse::builder(status)
                .header(RtspHeader::WWWAuthenticate, challenge.to_string())?
                .build()?);
        }
        Ok(rtsp_server_simple_response(status))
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
                if let Err(error) = self.finish_recording().await {
                    // The codec has already relinquished the tail. Do not
                    // leave a half-closed publication on a reusable session.
                    self.cleanup_after_exit().await;
                    return Err(error);
                }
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
        if description.grant().is_expired() {
            return Err(AuthError::forbidden("expired grant").into());
        }
        let resolved = {
            let lookup = self.playback.describe(&self.center, stream_id, options);
            tokio::pin!(lookup);
            // A cold source can take seconds. Observe disconnects during the
            // wait, preserving pipelined bytes for the normal ordered driver.
            let mut scratch = [0u8; 1024];
            loop {
                let available = super::TCP_READ_SCRATCH_LEN
                    .saturating_sub(self.engine.buffered_input_len())
                    .min(scratch.len());
                tokio::select! {
                    biased;
                    _ = description.grant().expired() => return Err(AuthError::forbidden("expired grant").into()),
                    _ = super::sleep_until_opt(self.read_eof_deadline) => {
                        return Ok(rtsp_server_simple_response(RtspStatus::ServiceUnavailable));
                    }
                    result = &mut lookup => break result,
                    // At capacity a one-byte probe distinguishes FIN from overflow.
                    // Never resume parsing after consuming an over-budget byte.
                    read = self.reader.read(&mut scratch[..available.max(1)]), if self.read_eof_deadline.is_none() => {
                        match read? {
                            0 => self.read_eof_deadline = Some(super::engine_now() + super::HALF_CLOSE_GRACE),
                            _ if available == 0 => return Err(RtspServerError::PipelineLimit {
                                limit_bytes: super::TCP_READ_SCRATCH_LEN,
                            }),
                            n => self.engine.feed_inbound(&scratch[..n]),
                        }
                    }
                    written = self.writer.commit_prefix(self.engine.out_buf()), if self.engine.has_pending_outbound() => {
                        super::advance_tcp_write(&mut self.engine, written?)?;
                    }
                }
            }
        };
        let (mut media_description, source) = match resolved {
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
        let sdp = build_describe_sdp_with_vvc_mode(
            &media_description,
            self.engine.is_tls_control(),
            self.vvc_send_mode,
        )?;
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
            source,
            multicast: Vec::new(),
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

        let Some(body) = request
            .body_text()
            .ctx(RtspServerError::InvalidAnnouncement, |e| {
                frame!(
                    "rtsp.announce_body",
                    bytes = request.body().map_or(0, <[u8]>::len)
                )
                .with_reason(e.diagnostic())
            })?
        else {
            return Ok(rtsp_server_simple_response(RtspStatus::BadRequest));
        };
        let sdp = body
            .parse::<Sdp>()
            .ctx(RtspServerError::InvalidAnnouncement, |e| {
                frame!("rtsp.parse_announce", bytes = body.len()).with_reason(e.diagnostic())
            })?;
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
        let plan = self.engine.prepare_setup(request)?;
        if plan.is_multicast() {
            let Some(registry) = self.multicast_registry.clone() else {
                return Err(RtspServerError::SetupRejected(
                    RtspStatus::UnsupportedTransport,
                ));
            };
            let ActiveRtspRole::Described {
                negotiation,
                selected_layer,
                description,
                multicast,
                ..
            } = &mut self.role
            else {
                return Err(RtspServerError::SetupRejected(
                    RtspStatus::UnsupportedTransport,
                ));
            };
            if description.grant().is_expired() {
                return Err(AuthError::forbidden("expired grant").into());
            }
            let auth_mcast = description.authorize_multicast_play(
                description.payload().stream.clone(),
                description.payload().options.clone(),
            )?;
            let spec = plan.multicast_track_spec();
            let has_audio = matches!(spec.media_type, SDPMediaType::Audio);
            let has_video = matches!(spec.media_type, SDPMediaType::Video);
            let effective = description
                .payload()
                .options
                .negotiate(has_audio, has_video)
                .map_err(|_| RtspServerError::SetupRejected(RtspStatus::NotAcceptable))?;
            let key = crate::multicast::MulticastKey {
                publication: negotiation.publication_key().clone(),
                selected_layer: selected_layer.clone(),
                tracks: effective.tracks(),
            };
            let (lease_idx, mut newly_acquired) =
                if let Some(idx) = multicast.iter().position(|l| l.matches(&key)) {
                    (Some(idx), None)
                } else {
                    let acquired = registry.join_or_create(
                        key,
                        &[spec],
                        negotiation.as_ref().clone(),
                        effective.options(),
                    )?;
                    (None, Some(acquired))
                };
            let lease = match lease_idx {
                Some(idx) => &multicast[idx],
                None => newly_acquired.as_ref().expect("newly acquired lease"),
            };
            let Some(assign) = lease.assignment(plan.control_uri()) else {
                return Err(RtspServerError::SetupRejected(RtspStatus::NotFound));
            };
            let staged = plan.stage_multicast(
                super::engine_now(),
                Uuid::now_v7().to_string(),
                crate::engine::MulticastSetupParams {
                    group_ip: lease.group_ip(),
                    ports: (assign.rtp_port, assign.rtcp_port),
                    ssrc: assign.ssrc,
                    ttl: lease.ttl(),
                },
                uniform_random_f64(0.5, 1.5),
            )?;
            if let Some(acquired) = newly_acquired.take() {
                multicast.push(acquired);
            }
            self.expires_at = match (self.expires_at, auth_mcast.grant().expires_at) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            let commit = staged.commit();
            self.obs
                .attach_track(commit.track_obs, &commit.server_transport);
            return Ok(commit.response);
        }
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
                self.release
                    .close(publication.lifetime(), publication.close())
                    .await?;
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
            multicast,
            ..
        } = &mut self.role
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
        if !multicast.is_empty() {
            let negotiation = negotiation.clone();
            let description = description.clone();
            let play = self
                .check_auth(
                    request,
                    PlayMulticastIntent {
                        stream,
                        options: effective.options(),
                    },
                )
                .await?;
            let (_, _, grant) = play.into_parts();
            if grant.is_expired()
                || description.grant().is_expired()
                || grant.subject != description.grant().subject
            {
                return Err(AuthError::forbidden("invalid RTSP multicast grant").into());
            }
            if self.engine.mode() != RtspEngineMode::PlaySetup {
                return Ok(rtsp_server_simple_response(
                    RtspStatus::MethodNotValidInThisState,
                ));
            }
            let ActiveRtspRole::Described {
                multicast, source, ..
            } = &mut self.role
            else {
                return Ok(rtsp_server_simple_response(
                    RtspStatus::MethodNotValidInThisState,
                ));
            };
            let mut leases = std::mem::take(multicast);
            self.expires_at = match (self.expires_at, grant.expires_at) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            self.obs
                .on_stream_bound(&negotiation.publication_key().stream_id);
            for lease in &mut leases {
                lease.activate();
            }
            self.role = ActiveRtspRole::PlayingMulticast {
                leases,
                _source: source.take(),
            };
            self.engine
                .mark_playing(effective.options().tracks().video());
            return Ok(rtsp_server_simple_response(RtspStatus::OK));
        }
        let negotiation = negotiation.clone();
        let description = description.clone();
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
        let result = tokio::select! {
            biased;
            _ = description.grant().expired() => return Err(AuthError::forbidden("expired grant").into()),
            _ = grant.expired() => return Err(AuthError::forbidden("expired grant").into()),
            result = self.playback.register(&self.center, request) => result,
        };
        let subscription = match result {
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
            self.release
                .close(subscription.lifetime(), subscription.close())
                .await?;
            return Err(AuthError::forbidden("expired grant").into());
        }
        self.expires_at = description
            .grant()
            .expires_at
            .into_iter()
            .chain(grant.expires_at)
            .min();
        let ActiveRtspRole::Described { source, .. } = &mut self.role else {
            unreachable!()
        };
        let subscription = LiveSubscription::try_new(subscription, source.take())?;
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
