//! Translation between engine events, authorization and StreamCenter roles.
use std::time::Instant;

use server_utils::auth::{
    AuthCredential, AuthError, AuthProtocol, Grant, PlayIntent, PublishIntent, RequestMeta,
    authorize,
};
use server_utils::playback::{FLV_COMPANION_WAIT, LiveSubscription};
use stream_center::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{Publication, PublishError, PublishRequest},
    gop::MediaFrame,
    stream_source::{PlayProtocol, PublishProtocol},
};

use stream_types::EndpointInfo;
use yams_diagnostics::log_failure;

use super::{EGRESS_BATCH_CAP, RtmpSession};
use crate::{
    engine::{
        PlayRejection, PublishRejection, RtmpEngineEvent, RtmpPublishReply, RtmpSessionEngine,
    },
    errors::{RtmpServerError, RtmpServerResult},
};

#[derive(Debug)]
pub(super) enum ActiveStreamRole {
    Idle,
    Publishing(Publication),
    Playing(LiveSubscription),
}

impl ActiveStreamRole {
    pub(super) async fn recv_play_batch(
        &mut self,
        dst: &mut Vec<MediaFrame>,
    ) -> StreamCenterResult<usize> {
        match self {
            ActiveStreamRole::Playing(subscription) => {
                dst.clear();
                subscription.recv_many(dst, EGRESS_BATCH_CAP).await
            }
            _ => std::future::pending().await,
        }
    }
}

pub(super) fn reject_subscription(
    engine: &mut RtmpSessionEngine,
    error: StreamCenterError,
) -> RtmpServerResult<()> {
    let now = Instant::now();
    let reason = match error {
        StreamCenterError::StreamNotFound(_) => return engine.reject_play_not_found(now),
        StreamCenterError::Busy
        | StreamCenterError::Closed
        | StreamCenterError::Source(_)
        | StreamCenterError::SourceFailed
        | StreamCenterError::PublicationChanged
        | StreamCenterError::NegotiationStale => PlayRejection::Busy,
        _ => PlayRejection::Rejected,
    };
    engine.reject_play(now, reason)
}

// FMLE reauthorizes the same publication on several successive commands.
// A relative TTL can move on each lookup. Compare all other grant fields and
// intersect the deadlines, so confirmation never renews an active publisher.
pub(super) fn confirm_publish_grant(active: &mut Grant, next: &Grant) -> bool {
    if !active.subject.same_owner(&next.subject) || active.is_expired() || next.is_expired() {
        return false;
    }
    let mut comparable = next.clone();
    comparable.expires_at = active.expires_at;
    if active != &comparable {
        return false;
    }
    if let Some(limit) = next.expires_at {
        active.expires_at = Some(active.expires_at.map_or(limit, |old| old.min(limit)));
    }
    true
}

impl<IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> RtmpSession<IO> {
    pub(super) async fn handle_engine_event(
        &mut self,
        event: RtmpEngineEvent,
    ) -> RtmpServerResult<()> {
        match event {
            RtmpEngineEvent::HandshakeCompleted { mode } => {
                tracing::debug!("rtmp handshake completed ({:?})", mode);
                self.obs.on_handshake_done();
            }
            RtmpEngineEvent::Connected(info, credential) => {
                if credential != AuthCredential::None {
                    match self
                        .auth
                        .rtmp_connection(self.request_meta(), &credential)
                        .await
                    {
                        Ok(connection) => self.connection = Some(connection),
                        Err(error) => {
                            // The engine staged Connect.Success before emitting Connected.
                            self.engine.discard_outbound();
                            return Err(error.into());
                        }
                    }
                }
                self.obs.on_connected(&info);
            }
            RtmpEngineEvent::PublishRequested {
                intent,
                credential,
                reply,
            } => {
                self.handle_publish_requested(intent, credential, reply)
                    .await?;
            }
            RtmpEngineEvent::UnpublishRequested => {
                self.teardown_active_role().await?;
            }
            RtmpEngineEvent::PlayRequested {
                intent, credential, ..
            } => {
                self.handle_play_requested(intent, credential).await?;
            }
            RtmpEngineEvent::StreamDeleted => {
                self.teardown_active_role().await?;
                self.obs.on_stream_deleted();
            }
            RtmpEngineEvent::IngressMediaFrames(frames) => {
                let ActiveStreamRole::Publishing(publication) = &self.role else {
                    return Ok(());
                };
                for frame in frames {
                    self.obs
                        .on_ingress_frame(&frame, self.engine.enhanced_audio_seen());
                    match publication.try_send(frame) {
                        Ok(()) => {}
                        Err(PublishError::Full(frame)) => {
                            // Keep the same send future and its frame through I/O wakeups.
                            Self::drive_external(
                                &mut self.reader,
                                &mut self.writer,
                                &mut self.engine,
                                &mut self.obs,
                                self.grant.as_ref().and_then(|grant| grant.expires_at),
                                "send_media",
                                publication.send(*frame),
                            )
                            .await??;
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
        Ok(())
    }

    fn request_meta(&self) -> RequestMeta {
        RequestMeta::new(
            AuthProtocol::Rtmp,
            self.peer_addr,
            Some(self.obs.session_id().to_owned()),
        )
    }

    async fn admit<T: server_utils::auth::Intent + Send>(
        &mut self,
        intent: T,
        credential: AuthCredential,
    ) -> RtmpServerResult<
        Result<server_utils::auth::AuthorizedRequest<T>, server_utils::auth::AuthError>,
    > {
        if credential == AuthCredential::None
            && let Some(connection) = &self.connection
        {
            return Ok(connection.authorize(intent));
        }
        let auth = self.auth.clone();
        let meta = self.request_meta();
        self.external("authorize", authorize(&auth, meta, intent, &credential))
            .await
    }

    // These requests end here. Terminal session failures go to the server.
    fn record_rejection(&mut self, stage: &'static str, error: &StreamCenterError) {
        match error {
            StreamCenterError::StreamNotFound(_) | StreamCenterError::DuplicateStream(_) => {
                let Some(count) = self.rejected_requests.record() else {
                    return;
                };
                log_failure!(
                    DEBUG,
                    "rtmp.request",
                    error,
                    error.reason(),
                    "RTMP request rejected",
                    session_id = self.session_id(),
                    stage = stage,
                    count = count
                );
            }
            _ => {
                let Some(count) = self.failed_requests.record() else {
                    return;
                };
                log_failure!(
                    WARN,
                    "rtmp.request",
                    error,
                    error.reason(),
                    "RTMP request failed",
                    session_id = self.session_id(),
                    stage = stage,
                    count = count
                );
            }
        }
    }

    async fn handle_publish_requested(
        &mut self,
        intent: PublishIntent,
        credential: AuthCredential,
        reply: RtmpPublishReply,
    ) -> RtmpServerResult<()> {
        let authorized = match self.admit(intent, credential).await? {
            Ok(request) => request,
            Err(error) => {
                let rejection = match error {
                    AuthError::Unavailable { .. } => PublishRejection::Busy,
                    _ => PublishRejection::Rejected,
                };
                self.engine
                    .reject_publish(Instant::now(), &reply, rejection)?;
                return Err(error.into());
            }
        };
        let (meta, intent, grant) = authorized.into_parts();
        if let ActiveStreamRole::Publishing(publication) = &self.role
            && publication.key().stream_id == intent.stream
            && publication.lifetime().is_active()
            && let Some(active) = self.grant.as_mut()
            && confirm_publish_grant(active, &grant)
        {
            return self.engine.confirm_publish(Instant::now(), &reply);
        }
        self.teardown_active_role().await?;
        let mut request = PublishRequest::new(PublishProtocol::RTMP, intent.stream);
        request.endpoint = EndpointInfo::new(meta.session_id, meta.peer_addr);
        request.attributes = grant.attributes.clone();
        let center = self.center.clone();
        match self.external("publish", center.publish(request)).await? {
            Ok(mut publication) => {
                if grant.is_expired() {
                    return Err(server_utils::auth::AuthError::forbidden("expired grant").into());
                }
                self.grant = Some(grant);
                publication.ignore_control();
                self.obs
                    .on_publish_started(&publication.key().stream_id.to_string());
                self.role = ActiveStreamRole::Publishing(publication);
                self.engine.accept_publish(Instant::now(), &reply)
            }
            Err(err) => {
                let reason = match err {
                    StreamCenterError::DuplicateStream(_) => PublishRejection::NameInUse,
                    StreamCenterError::Busy | StreamCenterError::Closed => PublishRejection::Busy,
                    _ => PublishRejection::Rejected,
                };
                self.engine.reject_publish(Instant::now(), &reply, reason)?;
                if matches!(reply, RtmpPublishReply::Call { .. }) {
                    self.record_rejection("publish", &err);
                    // Preserve legacy `releaseStream` / `FCPublish` behavior where call errors
                    // return `_error` without tearing down the TCP connection immediately.
                    Ok(())
                } else {
                    Err(err.into())
                }
            }
        }
    }

    async fn handle_play_requested(
        &mut self,
        intent: PlayIntent,
        credential: AuthCredential,
    ) -> RtmpServerResult<()> {
        let authorized = match self.admit(intent, credential).await? {
            Ok(request) => request,
            Err(error) => {
                let rejection = match error {
                    AuthError::Unavailable { .. } => PlayRejection::Busy,
                    _ => PlayRejection::Rejected,
                };
                self.engine.reject_play(Instant::now(), rejection)?;
                return Err(error.into());
            }
        };
        let (meta, intent, grant) = authorized.into_parts();
        self.teardown_active_role().await?;
        if grant.is_expired() {
            return Err(AuthError::forbidden("expired grant").into());
        }
        let options = intent.options.clone();
        let subscribe = self.playback.subscribe(
            &self.center,
            PlayProtocol::RTMP,
            intent,
            EndpointInfo::new(meta.session_id, meta.peer_addr),
            grant.attributes.clone(),
        );
        match Self::drive_external(
            &mut self.reader,
            &mut self.writer,
            &mut self.engine,
            &mut self.obs,
            grant.expires_at,
            "subscribe",
            subscribe,
        )
        .await?
        {
            Ok(mut subscription) => {
                if grant.is_expired() {
                    return Err(server_utils::auth::AuthError::forbidden("expired grant").into());
                }
                // Use the snapshot bound to this registration. A separate
                // describe could belong to a previous publication or RID.
                let mux = self.engine.mux_options();
                let snapshot = subscription.snapshot();
                let audio = options.tracks().audio() && subscription.has_audio();
                let video = options.tracks().video() && subscription.has_video();
                let unsupported = snapshot
                    .video
                    .codec()
                    .filter(|&codec| video && !mux.supports_video(codec));
                let mut audio_codec = snapshot.audio.codec();
                if unsupported.is_some()
                    && options.preferred_layer().is_none()
                    && audio
                    && audio_codec.is_none()
                {
                    // Watch only this publication. Keep all queued media for
                    // normal delivery and keep driving the peer and grant.
                    let confirm = subscription.wait_for_codecs(|codecs| codecs.audio.is_some());
                    audio_codec = Self::drive_external(
                        &mut self.reader,
                        &mut self.writer,
                        &mut self.engine,
                        &mut self.obs,
                        grant.expires_at,
                        "confirm_audio",
                        tokio::time::timeout(FLV_COMPANION_WAIT, confirm),
                    )
                    .await?
                    .ok()
                    .flatten()
                    .and_then(|codecs| codecs.audio);
                }
                let known_audio =
                    audio && audio_codec.is_some_and(|codec| mux.supports_audio(codec));
                if let Some(codec) = unsupported
                    && (options.preferred_layer().is_some() || !known_audio)
                {
                    self.engine
                        .reject_play(Instant::now(), PlayRejection::UnsupportedVideo)?;
                    return Err(RtmpServerError::UnsupportedPlaybackVideo(codec));
                }
                let video = video && unsupported.is_none();
                let Ok(selected) = options.negotiate(audio, video) else {
                    return self
                        .engine
                        .reject_play(Instant::now(), PlayRejection::Rejected);
                };
                subscription.restrict_tracks(audio, video);
                self.grant = Some(grant);
                self.obs.on_play_started(
                    &subscription.publication().stream_id.to_string(),
                    subscription.id(),
                );
                self.role = ActiveStreamRole::Playing(subscription);
                self.engine
                    .accept_play(Instant::now(), selected.options(), known_audio)
            }
            Err(err) => {
                self.record_rejection("subscribe", &err);
                reject_subscription(&mut self.engine, err)
            }
        }
    }

    pub(super) async fn teardown_active_role(&mut self) -> RtmpServerResult<()> {
        self.grant = None;
        let role = std::mem::replace(&mut self.role, ActiveStreamRole::Idle);
        match role {
            ActiveStreamRole::Publishing(publication) => publication.close().await?,
            ActiveStreamRole::Playing(subscription) => subscription.close().await?,
            ActiveStreamRole::Idle => {}
        }
        Ok(())
    }
}
