//! Resolve, authorize and pin the first successful stream for this connection.
//! A session may publish and subscribe to the same stream, with independent tracks.

use std::{net::SocketAddr, time::Instant};

use moq_adapter::egress::MoqStandardTrackKind;
use moq_formats::{
    primitives::{FullTrackName, TrackNamespace},
    transport::{
        error_codes::RequestErrorCode,
        messages::{FetchMode, FetchRequest},
        params::MessageParameter,
    },
};
use moq_proto::moqt_engine::{MoqtSessionEngine, MoqtSessionEvent, TokenScope};
use server_utils::auth::{
    Action, AuthCredential, AuthProtocol, AuthorizedRequest, Grant, Intent, PlayIntent,
    PublishIntent, RequestMeta, SharedAuthMiddleware, authorize,
};
use stream_center::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{PublicationKey, PublishRequest, SubscribeRequest},
    gop::MediaFrame,
    stream_center::StreamCenterHandle,
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::{EndpointInfo, PlaybackOptions, StreamIdentifier};
use uuid::Uuid;

use super::{egress::Egress, ingest::Ingest};
use crate::obs::{MoqSessionObs, MoqSessionRole};

type RequestResult<T> = Result<T, (RequestErrorCode, String)>;

struct BoundStream {
    publication: PublicationKey,
    ingest: Option<Ingest>,
    egress: Option<Egress>,
}

impl BoundStream {
    fn new(publication: PublicationKey) -> Self {
        Self {
            publication,
            ingest: None,
            egress: None,
        }
    }
}

pub(super) struct SessionBindings {
    pub(super) session_id: String,
    pub(super) peer_addr: SocketAddr,
    pub(super) obs: Option<MoqSessionObs>,
    center: StreamCenterHandle,
    auth: SharedAuthMiddleware,
    bound: Option<BoundStream>,
}

impl SessionBindings {
    pub(super) fn new(
        peer_addr: SocketAddr,
        center: StreamCenterHandle,
        auth: SharedAuthMiddleware,
    ) -> Self {
        Self {
            session_id: format!("moq-{}", Uuid::new_v4()),
            peer_addr,
            center,
            auth,
            obs: None,
            bound: None,
        }
    }

    pub(super) fn ingest(&self) -> Option<&Ingest> {
        self.bound.as_ref()?.ingest.as_ref()
    }

    pub(super) fn egress(&self) -> Option<&Egress> {
        self.bound.as_ref()?.egress.as_ref()
    }

    pub(super) fn receivers(&mut self) -> (Option<&mut Ingest>, Option<&mut Egress>) {
        match self.bound.as_mut() {
            Some(bound) => (bound.ingest.as_mut(), bound.egress.as_mut()),
            None => (None, None),
        }
    }

    pub(super) fn dispatch_batch(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        frame: MediaFrame,
    ) -> StreamCenterResult<()> {
        if let Some(egress) = self.bound.as_mut().and_then(|b| b.egress.as_mut()) {
            egress.dispatch_batch(moqt, self.obs.as_ref(), frame)?;
        }
        Ok(())
    }

    pub(super) async fn handle_event(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        event: MoqtSessionEvent,
    ) {
        match event {
            MoqtSessionEvent::SetupCompleted { version } => {
                if let Some(obs) = &mut self.obs {
                    obs.on_setup_completed(now, version.to_string());
                }
            }
            MoqtSessionEvent::PublishNamespaceRequested { request, .. } => {
                match self
                    .publisher(moqt, &request.namespace, &request.parameters)
                    .await
                {
                    Ok(ingest) => {
                        moqt.accept_publish_namespace(request.request_id);
                        ingest.subscribe_catalog(moqt);
                    }
                    Err((code, reason)) => moqt.reject_request(request.request_id, code, reason),
                }
            }
            MoqtSessionEvent::PublishRequested { request, .. } => {
                match self
                    .publisher(moqt, &request.track.namespace, &request.parameters)
                    .await
                {
                    Ok(ingest) => ingest.accept_track(moqt, request),
                    Err((code, reason)) => moqt.reject_request(request.request_id, code, reason),
                }
            }
            MoqtSessionEvent::SubscribeRequested { request, .. } => {
                match self
                    .subscriber(moqt, &request.track, &request.parameters)
                    .await
                {
                    Ok((egress, kind)) => {
                        let wants_keyframe = request
                            .parameters
                            .iter()
                            .any(|p| matches!(p, MessageParameter::NewGroupRequest(_)));
                        egress.subscribe(moqt, request, kind);
                        if wants_keyframe {
                            egress.request_keyframe();
                        }
                    }
                    Err((code, reason)) => moqt.reject_request(request.request_id, code, reason),
                }
            }
            MoqtSessionEvent::FetchRequested { request, .. } => {
                if let Err((code, reason)) = self.fetch(moqt, &request).await {
                    moqt.reject_request(request.request_id, code, reason);
                }
            }
            MoqtSessionEvent::ServerSubscribeAccepted { .. } => {
                tracing::debug!(session = %self.session_id, "upstream MoQ publisher accepted server SUBSCRIBE");
            }
            MoqtSessionEvent::InboundObject {
                track,
                track_alias,
                group_id,
                object_id,
                properties,
                payload,
                ..
            } => {
                if let Some(ingest) = self.bound.as_mut().and_then(|b| b.ingest.as_mut()) {
                    if let Some(obs) = &self.obs {
                        obs.on_media_bytes(now, payload.len(), None);
                    }
                    ingest
                        .push_object(
                            moqt,
                            track,
                            track_alias,
                            group_id,
                            object_id,
                            &properties,
                            payload,
                        )
                        .await;
                }
            }
            MoqtSessionEvent::SubscriberRequestedNewGroup { request_id } => {
                // An initial new-group parameter is also emitted before authorization.
                // Only forward updates for requests that have already been accepted.
                if let Some(egress) = self.egress()
                    && egress.is_subscribed(request_id)
                {
                    egress.request_keyframe();
                }
            }
            MoqtSessionEvent::RequestCancelled { request_id } => {
                if let Some(egress) = self.bound.as_mut().and_then(|b| b.egress.as_mut()) {
                    egress.cancel(request_id);
                }
            }
            MoqtSessionEvent::FetchAccepted { .. }
            | MoqtSessionEvent::PublishNamespaceAccepted { .. }
            | MoqtSessionEvent::PublishAccepted { .. }
            | MoqtSessionEvent::RequestRejected { .. }
            | MoqtSessionEvent::InboundFetchObject { .. }
            | MoqtSessionEvent::FetchStreamFinished { .. }
            | MoqtSessionEvent::GoawayReceived { .. } => {}
        }
    }

    async fn fetch(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        request: &FetchRequest,
    ) -> RequestResult<()> {
        let (egress, kind, start, end) = match &request.mode {
            FetchMode::Standalone { track, start, end } => {
                let (egress, kind) = self.subscriber(moqt, track, &request.parameters).await?;
                (&*egress, kind, *start, *end)
            }
            mode => {
                let invalid_join = || {
                    (
                        RequestErrorCode::InvalidJoiningRequestId,
                        "unknown joining_request_id".to_owned(),
                    )
                };
                let egress = self.egress().ok_or_else(invalid_join)?;
                let (kind, start, end) = egress.joining_range(mode).ok_or_else(invalid_join)?;
                // The joining request has no track of its own. Resolve the live
                // parent first, then re-authorize its exact playback target.
                self.authorize(
                    moqt,
                    play_intent(egress.subscription.publication().stream_id.clone()),
                    &request.parameters,
                    Some(&egress.grant),
                )
                .await?;
                (egress, kind, start, end)
            }
        };
        egress.fetch(moqt, request, kind, start, end);
        Ok(())
    }

    async fn publisher(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        namespace: &TrackNamespace,
        params: &[MessageParameter],
    ) -> RequestResult<&mut Ingest> {
        let stream = self.resolve_stream(namespace, RequestErrorCode::NotSupported)?;
        let (meta, intent, grant) = self
            .authorize(
                moqt,
                PublishIntent { stream },
                params,
                self.ingest().map(|i| &i.grant),
            )
            .await?
            .into_parts();
        let slot = match &mut self.bound {
            // A subscriber can keep draining a retired generation. A fresh publication
            // would give its old aliases and cache a second, unrelated owner.
            Some(bound) => {
                return match &mut bound.ingest {
                    Some(ingest) if !ingest.publication.is_closed() => Ok(ingest),
                    _ => Err((
                        RequestErrorCode::NotSupported,
                        "session already bound to another publication".to_owned(),
                    )),
                };
            }
            slot => slot,
        };
        let publication = self
            .center
            .publish(PublishRequest {
                endpoint: EndpointInfo::new(meta.session_id, meta.peer_addr),
                attributes: grant.attributes.clone(),
                ..PublishRequest::new(PublishProtocol::MoQ, intent.stream)
            })
            .await
            .map_err(|e| (RequestErrorCode::InternalError, e.to_string()))?;
        if let Some(obs) = &mut self.obs {
            obs.on_stream_bound(
                MoqSessionRole::Publish,
                &publication.key().stream_id.to_string(),
            );
        }
        let stream = slot.insert(BoundStream::new(publication.key().clone()));
        Ok(stream
            .ingest
            .insert(Ingest::new(namespace.clone(), publication, grant)))
    }

    async fn subscriber(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        track: &FullTrackName,
        params: &[MessageParameter],
    ) -> RequestResult<(&mut Egress, MoqStandardTrackKind)> {
        let kind = MoqStandardTrackKind::from_track_name(&track.name).ok_or_else(|| {
            (
                RequestErrorCode::TrackDoesNotExist,
                "unknown track".to_owned(),
            )
        })?;
        let stream = self.resolve_stream(&track.namespace, RequestErrorCode::TrackDoesNotExist)?;
        let (meta, intent, grant) = self
            .authorize(
                moqt,
                play_intent(stream),
                params,
                self.egress().map(|e| &e.grant),
            )
            .await?
            .into_parts();
        let slot = match &mut self.bound {
            Some(BoundStream {
                egress: Some(egress),
                ..
            }) => {
                egress
                    .dispatch_pending(moqt, self.obs.as_ref())
                    .map_err(|err| (RequestErrorCode::InternalError, err.to_string()))?;
                return Ok((egress, kind));
            }
            slot => slot,
        };
        let mut request = match slot.as_ref() {
            Some(stream) => SubscribeRequest::same_publication(
                PlayProtocol::MoQ,
                stream.publication.clone(),
                intent.options,
            ),
            None => SubscribeRequest::current(PlayProtocol::MoQ, intent.stream, intent.options),
        };
        request.endpoint = EndpointInfo::new(meta.session_id, meta.peer_addr);
        request.attributes = grant.attributes.clone();
        let subscription = self.center.subscribe(request).await.map_err(|error| {
            let code = match error {
                StreamCenterError::StreamNotFound(_)
                | StreamCenterError::PublicationChanged
                | StreamCenterError::TrackUnavailable => RequestErrorCode::TrackDoesNotExist,
                StreamCenterError::Closed => RequestErrorCode::GoingAway,
                _ => RequestErrorCode::InternalError,
            };
            (code, error.to_string())
        })?;
        let egress = Egress::new(subscription, moqt, grant)
            .await
            .map_err(|err| (RequestErrorCode::InternalError, err.to_string()))?;
        let stream =
            slot.get_or_insert_with(|| BoundStream::new(egress.subscription.publication().clone()));
        if let Some(obs) = &mut self.obs {
            obs.on_stream_bound(
                MoqSessionRole::Play,
                &stream.publication.stream_id.to_string(),
            );
        }
        Ok((stream.egress.insert(egress), kind))
    }

    fn resolve_stream(
        &self,
        namespace: &TrackNamespace,
        error: RequestErrorCode,
    ) -> RequestResult<StreamIdentifier> {
        let invalid = || (error, "invalid namespace".to_owned());
        let [prefix, app, name] = namespace.0.as_slice() else {
            return Err(invalid());
        };
        if prefix != TrackNamespace::YAMS_PREFIX {
            return Err(invalid());
        }
        let id = StreamIdentifier::new(app.clone(), name.clone()).map_err(|_| invalid())?;
        if self
            .bound
            .as_ref()
            .is_some_and(|bound| bound.publication.stream_id != id)
        {
            return Err((
                RequestErrorCode::NotSupported,
                "only one stream per MoQ session is supported".to_owned(),
            ));
        }
        Ok(id)
    }

    pub(super) async fn close(self) {
        if let Some(bound) = self.bound {
            if let Some(egress) = bound.egress
                && let Err(error) = egress.subscription.close().await
            {
                tracing::debug!(%error, "MoQ subscription close was not confirmed");
            }
            if let Some(ingest) = bound.ingest
                && let Err(error) = ingest.publication.close().await
            {
                tracing::warn!(%error, "MoQ publication close was not confirmed");
            }
        }
    }

    async fn authorize<T: Intent>(
        &self,
        moqt: &mut MoqtSessionEngine,
        intent: T,
        params: &[MessageParameter],
        existing: Option<&Grant>,
    ) -> RequestResult<AuthorizedRequest<T>> {
        let denied = || (RequestErrorCode::Unauthorized, "unauthorized".to_owned());
        let namespace =
            |id: &StreamIdentifier| TrackNamespace::from_yams_stream(id.app(), id.stream_name());
        let scope = match intent.action() {
            Action::Play(play) => TokenScope::Play(namespace(&play.stream)),
            Action::Publish(publish) => TokenScope::Publish(namespace(&publish.stream)),
            _ => return Err(denied()),
        };
        let credential = match moqt
            .resolve_authorization(scope, params)
            .map_err(|code| (code, "invalid authorization token".to_owned()))?
        {
            Some((token_type, value)) => AuthCredential::Moq {
                token_type,
                value: value.to_vec(),
            },
            None => AuthCredential::None,
        };
        let meta = RequestMeta::new(
            AuthProtocol::Moq,
            Some(self.peer_addr),
            Some(self.session_id.clone()),
        );
        let request = authorize(&self.auth, meta, intent, &credential)
            .await
            .map_err(|_| denied())?;
        // Reusing a publication or its shared cache cannot switch the principal
        // or the approved attributes exposed by the center.
        if existing.is_some_and(|old| {
            old.subject != request.grant().subject || old.attributes != request.grant().attributes
        }) {
            return Err(denied());
        }
        Ok(request)
    }
}

fn play_intent(stream: StreamIdentifier) -> PlayIntent {
    // All tracks share a subscription seeded with the latest GOP. Per-track
    // filters and FETCH ranges are applied to the session's object cache.
    PlayIntent {
        stream,
        options: PlaybackOptions::default(),
    }
}
