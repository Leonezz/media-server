//! Resolve, authorize and pin the first successful stream for this connection.
//! A session may publish and subscribe to the same stream, with independent tracks.

use std::{collections::HashMap, net::SocketAddr, time::Instant};

use moq_adapter::egress::MoqStandardTrackKind;
use moq_formats::{
    primitives::{FullTrackName, TrackNamespace},
    transport::{
        error_codes::RequestErrorCode,
        messages::{FetchMode, FetchRequest},
        params::MessageParameter,
    },
};
use moq_proto::moqt_engine::{MoqtSessionEngine, MoqtSessionEvent};
use server_utils::auth::{
    AuthAction, AuthCredential, AuthProtocol, AuthRequest, SharedAuthMiddleware,
};
use stream_center::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{EndpointInfo, PublicationKey, PublishRequest, SubscribeCondition, SubscribeRequest},
    gop::MediaFrame,
    stream_center::StreamCenterHandle,
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier},
};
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
    session_path: Option<String>,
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
            session_path: None,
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
            MoqtSessionEvent::SetupCompleted {
                version,
                path,
                peer_implementation,
            } => {
                self.session_path = path.clone();
                if let Some(obs) = &mut self.obs {
                    obs.on_setup_completed(now, version.to_string(), path, peer_implementation);
                }
            }
            MoqtSessionEvent::PublishNamespaceRequested { request, .. } => {
                match self
                    .publisher(&request.namespace, &request.parameters)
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
                    .publisher(&request.track.namespace, &request.parameters)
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
            MoqtSessionEvent::ServerSubscribeAccepted { track, .. } => {
                tracing::debug!(session = %self.session_id, %track, "upstream MoQ publisher accepted server SUBSCRIBE");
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
                (egress, kind, start, end)
            }
        };
        egress.fetch(moqt, request, kind, start, end);
        Ok(())
    }

    async fn publisher(
        &mut self,
        namespace: &TrackNamespace,
        params: &[MessageParameter],
    ) -> RequestResult<&mut Ingest> {
        let id = self
            .authorized_stream(AuthAction::Publish, namespace, params)
            .await?;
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
                endpoint: EndpointInfo::new(Some(self.session_id.clone()), Some(self.peer_addr)),
                ..PublishRequest::new(PublishProtocol::MoQ, id)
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
            .insert(Ingest::new(namespace.clone(), publication)))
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
                format!("unknown track '{}'", track.name),
            )
        })?;
        let id = self
            .authorized_stream(AuthAction::Play, &track.namespace, params)
            .await?;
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
        let condition = match slot.as_ref() {
            Some(stream) => SubscribeCondition::SamePublication(stream.publication.clone()),
            None => SubscribeCondition::Current,
        };
        let subscription = self
            .center
            .subscribe(SubscribeRequest {
                endpoint: EndpointInfo::new(Some(self.session_id.clone()), Some(self.peer_addr)),
                context: HashMap::from([("backtraceGopCnt".to_owned(), "1".to_owned())]),
                condition,
                ..SubscribeRequest::new(PlayProtocol::MoQ, id)
            })
            .await
            .map_err(|error| {
                let code = match error {
                    StreamCenterError::StreamNotFound(_)
                    | StreamCenterError::PublicationChanged
                    | StreamCenterError::TrackUnavailable => RequestErrorCode::TrackDoesNotExist,
                    StreamCenterError::Closed => RequestErrorCode::GoingAway,
                    _ => RequestErrorCode::InternalError,
                };
                (code, error.to_string())
            })?;
        let egress = Egress::new(subscription, moqt)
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

    async fn authorized_stream(
        &self,
        action: AuthAction,
        namespace: &TrackNamespace,
        params: &[MessageParameter],
    ) -> RequestResult<StreamIdentifier> {
        let id = self.resolve_stream_id(namespace).ok_or_else(|| {
            (
                if action == AuthAction::Publish {
                    RequestErrorCode::NotSupported
                } else {
                    RequestErrorCode::TrackDoesNotExist
                },
                "invalid namespace".to_owned(),
            )
        })?;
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
        if !self.authorize_action(action, &id, params).await {
            return Err((RequestErrorCode::Unauthorized, "unauthorized".to_owned()));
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

    fn resolve_stream_id(&self, namespace: &TrackNamespace) -> Option<StreamIdentifier> {
        if let Some((app, stream_name)) = namespace.to_yams_stream()
            && !app.is_empty()
            && !stream_name.is_empty()
        {
            return Some(StreamIdentifier {
                app: app.to_owned(),
                stream_name: stream_name.to_owned(),
            });
        }
        // Fallback: parse WebTransport / SETUP path `/moq/<app>/<stream>`
        let path = self.session_path.as_deref()?;
        let clean = path.split('?').next().unwrap_or(path).trim_matches('/');
        let parts: Vec<&str> = clean.split('/').collect();
        match parts.as_slice() {
            [_, app, stream] => Some(StreamIdentifier {
                app: (*app).to_owned(),
                stream_name: (*stream).to_owned(),
            }),
            [app, stream] => Some(StreamIdentifier {
                app: (*app).to_owned(),
                stream_name: (*stream).to_owned(),
            }),
            _ => None,
        }
    }

    async fn authorize_action(
        &self,
        action: AuthAction,
        stream_id: &StreamIdentifier,
        params: &[MessageParameter],
    ) -> bool {
        let mut cred = AuthCredential::None;
        for p in params {
            if let MessageParameter::AuthorizationToken(
                moq_formats::transport::params::AuthToken::UseValue { token_value, .. }
                | moq_formats::transport::params::AuthToken::Register { token_value, .. },
            ) = p
                && let Ok(s) = std::str::from_utf8(token_value)
            {
                cred = AuthCredential::Bearer(s.to_owned());
                break;
            }
        }
        if cred == AuthCredential::None
            && let Some(path) = &self.session_path
            && let Some((_, q)) = path.split_once('?')
        {
            let qmap: HashMap<String, String> = q
                .split('&')
                .filter_map(|kv| kv.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
            cred = AuthCredential::from_query_params(&qmap);
        }

        let req = AuthRequest::new(AuthProtocol::Moq, action)
            .with_stream(&stream_id.app, &stream_id.stream_name)
            .with_peer_addr(Some(self.peer_addr))
            .with_credential(cred);

        self.auth.authenticate(&req).await.is_allowed()
    }
}
