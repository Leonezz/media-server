//! Bounded, cancellable WHIP and WHEP setup. These futures borrow the server
//! configuration but never own or mutate packet routing tables.
use ice_formats::IceMode;
use std::{
    collections::HashSet,
    net::IpAddr,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use webrtc_signaling::{OpenHandoff, server::Call};
use webrtc_signaling::{
    WebRtcSignalingError, WhepPlayRequest, WhepPlayResponse, WhipPublishRequest,
    WhipPublishResponse,
};

use futures::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use rand::Rng;
use sdp_formats::session::Sdp;
use server_utils::{auth::AuthProtocol, playback::LiveSubscription};
use stream_center::{
    events::{
        NegotiationSnapshot, PublishRequest, RevisionPolicy, StreamTrackIds, SubscribeRequest,
    },
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::{EndpointInfo, StreamIdentifier, TrackSelection, TrackState};
use tokio::{sync::mpsc, time};
use uuid::Uuid;
use webrtc_formats::sdp_extension::rfc8830::Msid;
use webrtc_proto::errors::WebRtcProtoError;
use yams_diagnostics::{ContextError, Diagnostic, frame};

use super::{WebRtcServer, routes::SessionRoutes};
use crate::{
    errors::{WebRtcServerError, WebRtcServerResult, check_whep_audio, signaling_error},
    ice::{IceAgent, IceAgentConfig, IceRole},
    negotiate::{
        NegotiatedSession, PreparedClientOffer, ServerDescriptionParams, SessionRole,
        WhepMsidConfig, generate_whep_offer,
    },
    obs::WebRtcSessionObs,
    session::{SessionCommand, SessionNotify, StreamHandle, WebRtcSession},
};
use webrtc_transport::BoundUdpSockets;

const MAX_PENDING_OPENS: usize = 64;
const SESSION_QUEUE_CAPACITY: usize = 512;

pub(super) struct ReadySession {
    pub session_id: String,
    pub grant: server_utils::auth::Grant,
    pub local_ufrag: String,
    pub cmd_tx: mpsc::Sender<SessionCommand>,
    pub session: WebRtcSession,
}

type Completion = (u32, Option<Box<ReadySession>>);

#[derive(Default)]
pub(super) struct PendingOpens<'a> {
    pending: FuturesUnordered<BoxFuture<'a, Completion>>,
    tags: HashSet<u32>,
}

impl<'a> PendingOpens<'a> {
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn start<R, T, F>(
        &mut self,
        routes: &SessionRoutes,
        call: Call<R, OpenHandoff<T>>,
        prepare: impl FnOnce(R, u32) -> F,
        size: fn(&T) -> usize,
        shutdown: CancellationToken,
    ) where
        T: Send + 'static,
        F: Future<Output = WebRtcServerResult<(Box<ReadySession>, T)>> + Send + 'a,
    {
        let (request, mut responder) = (call.request, call.responder);
        if responder.is_closed() {
            return;
        }
        if self.pending.len() >= MAX_PENDING_OPENS {
            let _ = responder.send(Err(WebRtcSignalingError::Unavailable));
            return;
        }
        // STUN transaction tags must be unique among both live and opening peers.
        let tag = loop {
            let tag = rand::rng().random::<u32>();
            if tag != 0 && !routes.has_tag(tag) && self.tags.insert(tag) {
                break tag;
            }
        };
        let opening =
            tracing::Instrument::instrument(prepare(request, tag), responder.request_span());
        self.pending.push(Box::pin(async move {
            let deadline = responder.deadline();
            let result = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return (tag, None),
                _ = responder.closed() => return (tag, None),
                result = time::timeout_at(deadline,opening) => result,
            };
            let err = match result {
                Ok(Ok((ready, reply))) => {
                    let lifetime = ready.session.lifetime();
                    let grant = ready.grant.clone();
                    let n = size(&reply);
                    let stop = shutdown.clone();
                    let resource = lifetime.clone();
                    let expiry = grant.clone();
                    let revoked = async move {
                        tokio::select! {
                            _ = stop.cancelled() => {}
                            _ = resource.released() => {}
                            _ = expiry.expired() => {}
                        }
                    };
                    let accepted = responder
                        .offer(
                            reply,
                            n,
                            move || {
                                !shutdown.is_cancelled()
                                    && lifetime.is_active()
                                    && !grant.is_expired()
                            },
                            revoked,
                        )
                        .await;
                    return (tag, accepted.then_some(ready));
                }
                Ok(Err(err)) => map_server_error_to_signaling(err),
                Err(_) => WebRtcSignalingError::Unavailable,
            };
            let _ = responder.send(Err(err));
            (tag, None)
        }));
    }

    pub async fn settle(&mut self) -> Option<(u32, Box<ReadySession>)> {
        while let Some((tag, ready)) = self.pending.next().await {
            self.tags.remove(&tag);
            if let Some(session) = ready {
                return Some((tag, session));
            }
        }
        None
    }

    pub async fn next(&mut self) -> (u32, Box<ReadySession>) {
        match self.settle().await {
            Some(ready) => ready,
            None => std::future::pending().await,
        }
    }
}

pub(super) struct SessionFactory<'a> {
    pub server: &'a WebRtcServer,
    pub cert: &'a super::ServerCertificate,
    pub resolved_ice_servers: &'a [super::ResolvedIceServer],
    pub candidate_ips: &'a [IpAddr],
    pub udp_sockets: &'a BoundUdpSockets,
    pub tcp_port: Option<crate::transport::TcpPorts>,
    pub notify_tx: mpsc::Sender<SessionNotify>,
}

impl SessionFactory<'_> {
    fn new_session_ice(
        &self,
        offer: Option<&PreparedClientOffer<'_>>,
        session_tag: u32,
    ) -> IceAgent {
        // Full ICE controls when offering or answering an ICE-Lite peer.
        let initial_role = if self.server.config.ice_mode == IceMode::Full
            && offer.is_none_or(PreparedClientOffer::ice_lite)
        {
            IceRole::Controlling
        } else {
            IceRole::Controlled
        };
        let consent_timeout = Duration::from_millis(self.server.config.ice_timeout_ms);
        let mut ice = IceAgent::new(
            Instant::now(),
            IceAgentConfig {
                mode: self.server.config.ice_mode,
                initial_role,
                session_tag,
                establish_timeout: consent_timeout.min(Duration::from_secs(15)),
                consent_timeout,
                ice_servers: self.resolved_ice_servers.to_vec(),
            },
        );
        ice.add_local_host_candidates(self.candidate_ips, self.udp_sockets.port, self.tcp_port);
        ice
    }

    fn build(
        &self,
        session_id: String,
        stream_id: StreamIdentifier,
        grant: server_utils::auth::Grant,
        mut ice: IceAgent,
        negotiated: NegotiatedSession,
        handle: StreamHandle,
    ) -> WebRtcServerResult<Box<ReadySession>> {
        ice.set_remote_credentials(
            negotiated.remote_ufrag.clone(),
            negotiated.remote_pwd.clone(),
        );
        let local_ufrag = ice.local_ufrag().to_owned();
        let session_obs = WebRtcSessionObs::register(
            &self.server.obs_hub,
            session_id.clone(),
            stream_id.to_string(),
            self.server.config.ice_mode,
            ice.role(),
            &negotiated,
            self.candidate_ips,
            self.udp_sockets.port,
        );
        let (cmd_tx, cmd_rx) = mpsc::channel(SESSION_QUEUE_CAPACITY);
        let session = WebRtcSession::new(
            session_id.clone(),
            ice,
            self.cert.dtls_cert.clone(),
            negotiated,
            self.udp_sockets.clone(),
            self.notify_tx.clone(),
            cmd_rx,
            handle,
            session_obs,
        )?
        .with_ice_tls(self.server.config.ice_tls.clone());
        Ok(Box::new(ReadySession {
            session_id,
            grant,
            local_ufrag,
            cmd_tx,
            session,
        }))
    }

    #[tracing::instrument(target = "yams.span", name = "whip.negotiate", skip_all)]
    pub async fn publish(
        &self,
        req: WhipPublishRequest,
        tag: u32,
    ) -> WebRtcServerResult<(Box<ReadySession>, WhipPublishResponse)> {
        let (meta, intent, grant) = req.authorization.into_parts();
        if meta.protocol != AuthProtocol::Whip || grant.is_expired() {
            return Err(WebRtcServerError::Forbidden);
        }
        let stream_id = intent.stream;

        let sdp = Sdp::parse(&req.offer_sdp)?;
        let offer = PreparedClientOffer::prepare(&sdp, SessionRole::WhipPublish)?;
        let ice = self.new_session_ice(Some(&offer), tag);
        let negotiated = offer.answer(ServerDescriptionParams {
            local_ufrag: ice.local_ufrag(),
            local_pwd: ice.local_pwd(),
            cert_fingerprint: &self.cert.sha256_fingerprint,
            candidate_ips: self.candidate_ips,
            udp_port: self.udp_sockets.port,
            tcp_port: self.tcp_port,
            ice_mode: self.server.config.ice_mode,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })?;

        crate::engine::validate_media(&negotiated)?;
        let session_id = Uuid::new_v4().to_string();
        let track_ids = StreamTrackIds {
            complete: true,
            announced_audio_codec: negotiated
                .audio
                .as_ref()
                .map(|a| codec_common::audio::AudioCodecCommon::from(a.codec)),
            video_msids: negotiated
                .video
                .as_ref()
                .map(|t| {
                    t.msids
                        .iter()
                        .map(|m| (m.id.clone(), m.appdata.clone()))
                        .collect()
                })
                .unwrap_or_default(),
            audio_msids: negotiated
                .audio
                .as_ref()
                .map(|t| {
                    t.msids
                        .iter()
                        .map(|m| (m.id.clone(), m.appdata.clone()))
                        .collect()
                })
                .unwrap_or_default(),
            simulcast_rids: negotiated
                .video
                .as_ref()
                .map(|t| t.simulcast_layers.iter().map(|l| l.rid.clone()).collect())
                .unwrap_or_default(),
            announced_video_codec: negotiated
                .video
                .as_ref()
                .map(|t| codec_common::video::VideoCodecCommon::from(t.codec)),
        };

        if grant.is_expired() {
            return Err(WebRtcServerError::Forbidden);
        }
        let publication = self
            .server
            .center
            .publish(PublishRequest {
                protocol: PublishProtocol::WebRTC,
                stream_id: stream_id.clone(),
                endpoint: EndpointInfo::new(Some(session_id.clone()), meta.peer_addr),
                attributes: grant.attributes.clone(),
                track_ids,
            })
            .await?;

        let reply = WhipPublishResponse {
            session_id: session_id.clone(),
            answer_sdp: negotiated.answer_sdp.clone(),
            etag: ice.local_ufrag().to_owned(),
        };
        let ready = self.build(
            session_id,
            stream_id,
            grant,
            ice,
            negotiated,
            StreamHandle::Publish(publication),
        )?;
        Ok((ready, reply))
    }

    #[tracing::instrument(target = "yams.span", name = "whep.negotiate", skip_all)]
    pub async fn play(
        &self,
        req: WhepPlayRequest,
        tag: u32,
    ) -> WebRtcServerResult<(Box<ReadySession>, WhepPlayResponse)> {
        let (meta, intent, grant) = req.authorization.into_parts();
        // Completing a server offer requires an owner-authorized PATCH.
        // Anonymous playback has no proof of ownership for a later request.
        if meta.protocol != AuthProtocol::Whep
            || grant.is_expired()
            || (req.offer_sdp.is_none()
                && matches!(grant.subject, server_utils::auth::Subject::Anonymous))
        {
            return Err(WebRtcServerError::Forbidden);
        }
        let stream_id = intent.stream;

        let sdp = req.offer_sdp.as_deref().map(Sdp::parse).transpose()?;
        let offer = sdp
            .as_ref()
            .map(|sdp| PreparedClientOffer::prepare(sdp, SessionRole::WhepPlay))
            .transpose()?;
        let options = if let Some(offer) = &offer {
            let caps = offer.playback_capabilities()?;
            intent
                .options
                .negotiate(caps.audio, caps.video)
                .map_err(|_| WebRtcProtoError::NoCompatibleWhepTracks {
                    video: caps.video,
                    audio: caps.audio,
                })?
                .options()
        } else {
            intent.options
        };
        let (desc, source) = tokio::select! {
            biased;
            _ = grant.expired() => return Err(WebRtcServerError::Forbidden),
            result = self.server.playback.describe(&self.server.center,&stream_id, &options) => result?,
        };

        let session_id = Uuid::new_v4().to_string();

        let ice = self.new_session_ice(offer.as_ref(), tag);

        let video = desc.snapshot.video;
        let audio = desc.snapshot.audio;
        // WHEP cannot change the advertised codecs after the offer. Restrict the
        // plan to observed or signaled tracks and let an early caller retry.
        let has_video = options.tracks().video()
            && video
                .codec()
                .is_some_and(|codec| webrtc_proto::negotiate::webrtc_video_codec(codec).is_ok());
        if options.tracks().audio()
            && let Some(codec) = audio.codec()
        {
            check_whep_audio(codec)?;
        }
        let is_aac = audio.codec() == Some(codec_common::audio::AudioCodecCommon::AAC);
        let aac = if is_aac && options.tracks().audio() {
            desc.audio_config.as_ref().and_then(|config| {
                webrtc_proto::negotiate::AacHbrParameters::from_config(config)
                    .ok()
                    .map(Box::new)
            })
        } else {
            None
        };
        let has_audio = options.tracks().audio()
            && (!is_aac || aac.is_some())
            && audio
                .codec()
                .is_some_and(webrtc_proto::negotiate::is_webrtc_audio_codec);
        let unknown_video = options.tracks().video() && video == TrackState::Unknown;
        let unknown_audio = options.tracks().audio() && audio == TrackState::Unknown;
        let needs_video = options.preferred_layer().is_some();
        let has_audio = has_audio && (!needs_video || has_video);
        if !has_video && !has_audio && req.offer_sdp.is_none() {
            if unknown_video || (unknown_audio && !needs_video) {
                return Err(WebRtcServerError::TracksPending);
            }
            return Err(WebRtcServerError::Negotiation(
                "no compatible source tracks available".into(),
            ));
        }

        let plan =
            NegotiationSnapshot::from_description(&desc, RevisionPolicy::ConfirmAnnouncedCodec)
                .with_preferred_layer(options.preferred_layer().map(str::to_owned));
        let whep_msid = WhepMsidConfig {
            default_stream_id: Some(format!("{}-{}", stream_id.app(), stream_id.stream_name())),
            video_msids: desc
                .track_ids
                .video_msids
                .into_iter()
                .map(|(id, appdata)| Msid::new(id, appdata))
                .collect(),
            audio_msids: desc
                .track_ids
                .audio_msids
                .into_iter()
                .map(|(id, appdata)| Msid::new(id, appdata))
                .collect(),
            preferred_video_codec: video.codec(),
            preferred_audio_codec: audio.codec(),
            aac,
        };

        let params = ServerDescriptionParams {
            local_ufrag: ice.local_ufrag(),
            local_pwd: ice.local_pwd(),
            cert_fingerprint: &self.cert.sha256_fingerprint,
            candidate_ips: self.candidate_ips,
            udp_port: self.udp_sockets.port,
            tcp_port: self.tcp_port,
            ice_mode: self.server.config.ice_mode,
            has_video,
            has_audio,
            whep_msid,
        };
        let negotiated = match offer {
            Some(offer) => match offer.answer(params) {
                Err(WebRtcProtoError::NoCompatibleWhepTracks { video, audio })
                    if (unknown_video && video) || (unknown_audio && audio && !needs_video) =>
                {
                    return Err(WebRtcServerError::TracksPending);
                }
                result => result?,
            },
            None => generate_whep_offer(params)?,
        };

        crate::engine::validate_media(&negotiated)?;
        // The source checks this condition against the selected layer before replay
        // and registration, so a rejected offer cannot trigger a keyframe request.
        if options.preferred_layer().is_some() && negotiated.video.is_none() {
            return Err(WebRtcServerError::Negotiation(
                "requested layer needs a video track".into(),
            ));
        }
        let follow = req.follow_tracks
            && options.tracks() == TrackSelection::Auto
            && (unknown_audio || unknown_video);
        let mut request = SubscribeRequest::negotiated(
            PlayProtocol::WebRTC,
            plan,
            options,
            negotiated.audio.is_some(),
            negotiated.video.is_some(),
        )?;
        request.endpoint = EndpointInfo::new(Some(session_id.clone()), meta.peer_addr);
        request.attributes = grant.attributes.clone();
        if grant.is_expired() {
            return Err(WebRtcServerError::Forbidden);
        }
        let subscription = tokio::select! {
            biased;
            _ = grant.expired() => return Err(WebRtcServerError::Forbidden),
            result = self.server.playback.register(&self.server.center, request) => result?,
        };
        let subscription = LiveSubscription::try_new(subscription, source)?;

        let reply = WhepPlayResponse {
            session_id: session_id.clone(),
            sdp: negotiated.answer_sdp.clone(),
            etag: ice.local_ufrag().to_owned(),
            has_simulcast: negotiated.video.is_some()
                && !subscription.available_layers().is_empty(),
        };
        let change = follow.then(|| {
            subscription.wait_for_codecs(move |codecs| {
                (unknown_audio
                    && codecs
                        .audio
                        .is_some_and(webrtc_proto::negotiate::is_webrtc_audio_codec))
                    || (unknown_video
                        && codecs.video.is_some_and(|codec| {
                            webrtc_proto::negotiate::webrtc_video_codec(codec).is_ok()
                        }))
            })
        });
        let mut ready = self.build(
            session_id,
            stream_id,
            grant,
            ice,
            negotiated,
            StreamHandle::Subscribe(Box::new(subscription)),
        )?;
        if let Some(change) = change {
            ready.session.follow_tracks(change);
        }
        Ok((ready, reply))
    }
}

fn map_server_error_to_signaling(err: WebRtcServerError) -> WebRtcSignalingError {
    match err {
        WebRtcServerError::Forbidden => WebRtcSignalingError::Forbidden,
        WebRtcServerError::TracksPending => WebRtcSignalingError::Unavailable,
        WebRtcServerError::StreamCenter(err) => signaling_error(err),
        WebRtcServerError::SessionNotFound(id) => {
            WebRtcSignalingError::NotFound(format!("session not found: {id}"))
        }
        WebRtcServerError::Negotiation(_)
        | WebRtcServerError::Proto(WebRtcProtoError::NoCompatibleWhepTracks { .. }) => {
            WebRtcSignalingError::BadRequest("invalid or incompatible SDP".into())
        }
        WebRtcServerError::UnsupportedWhepAudio(_)
        | WebRtcServerError::Sdp(_)
        | WebRtcServerError::MediaParameters(_)
        | WebRtcServerError::Proto(
            webrtc_proto::errors::WebRtcProtoError::Negotiation(_)
            | webrtc_proto::errors::WebRtcProtoError::UnsupportedWhipAudio(_)
            | webrtc_proto::errors::WebRtcProtoError::Sdp(_)
            | webrtc_proto::errors::WebRtcProtoError::Payloads(_),
        ) => {
            let frame = frame!("webrtc.negotiate").with_reason(err.diagnostic());
            ContextError::with_frame(err, frame)
                .into_variant(WebRtcSignalingError::InvalidDescription)
        }
        _ => {
            let frame = frame!("webrtc.open").with_reason(err.diagnostic());
            ContextError::with_frame(err, frame).into_variant(WebRtcSignalingError::Internal)
        }
    }
}
