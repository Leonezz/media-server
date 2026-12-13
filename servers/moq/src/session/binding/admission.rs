//! Bound authentication and center preparation independently of transport I/O.
use super::{RequestResult, SessionBindings};
use moq_adapter::egress::MoqStandardTrackKind;
use moq_formats::{
    primitives::{Location, RequestId, TrackNamespace},
    transport::{
        error_codes::RequestErrorCode,
        messages::FetchMode,
        params::{MessageParameter, SubscriptionFilter},
    },
};
use moq_proto::moqt_engine::{MoqtSessionEngine, MoqtSessionEvent, TokenScope};
use server_utils::auth::{
    AdmissionService, AuthCredential, AuthProtocol, Grant, MoqOperation, MoqTarget, PlayIntent,
    PublishIntent, RequestMeta, authorize,
};
use std::time::Instant;
use stream_center::{
    errors::StreamCenterError,
    events::{Publication, PublicationKey, PublishRequest, SubscribeRequest, Subscription},
    stream_center::StreamCenterHandle,
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::{EndpointInfo, PlaybackOptions, StreamIdentifier};
const MAX_ADMISSIONS: usize = 32;

pub(in crate::session) struct Admission {
    pub(super) event: MoqtSessionEvent,
    pub(super) stream: StreamIdentifier,
    pub(super) meta: RequestMeta,
    pub(super) credential: AuthCredential,
    pub(super) scope: TokenScope,
    pub(super) fetch: Option<(MoqStandardTrackKind, Location, Location)>,
}

impl Admission {
    async fn evaluate(&self, auth: &AdmissionService) -> RequestResult<Grant> {
        let denied = |_| (RequestErrorCode::Unauthorized, "unauthorized".to_owned());
        let stream = self.stream.clone();
        match self.scope {
            TokenScope::Publish(_) => Ok(authorize(
                auth,
                self.meta.clone(),
                PublishIntent { stream },
                &self.credential,
            )
            .await
            .map_err(denied)?
            .into_parts()
            .2),
            TokenScope::Play(_) => Ok(authorize(
                auth,
                self.meta.clone(),
                play_intent(stream),
                &self.credential,
            )
            .await
            .map_err(denied)?
            .into_parts()
            .2),
        }
    }
}

pub(super) fn request(event: &MoqtSessionEvent) -> Option<(RequestId, &[MessageParameter])> {
    match event {
        MoqtSessionEvent::PublishRequested { request: r, .. } => {
            Some((r.request_id, &r.parameters))
        }
        MoqtSessionEvent::PublishNamespaceRequested { request: r, .. } => {
            Some((r.request_id, &r.parameters))
        }
        MoqtSessionEvent::SubscribeRequested { request: r, .. } => {
            Some((r.request_id, &r.parameters))
        }
        MoqtSessionEvent::FetchRequested { request: r, .. } => Some((r.request_id, &r.parameters)),
        _ => None,
    }
}

// Only one unresolved center binding may choose the publication generation.
// Other authorizations continue concurrently, without blocking QUIC or FINs.
pub(in crate::session) enum Prepared {
    Existing,
    Published(Box<Publication>),
    Subscribed(Box<Subscription>),
}

pub(in crate::session) type Completed = (
    RequestId,
    Admission,
    RequestResult<Grant>,
    Option<RequestResult<Prepared>>,
);

#[derive(Default)]
pub(in crate::session) struct Admissions {
    pub(in crate::session) tasks: tokio::task::JoinSet<Completed>,
    live: std::collections::HashMap<RequestId, tokio::task::AbortHandle>,
    preparing: Option<RequestId>,
    pub(super) waiting: std::collections::VecDeque<Completed>,
}

impl Admissions {
    pub(in crate::session) async fn next(&mut self) -> Result<Completed, tokio::task::JoinError> {
        if self.preparing.is_none()
            && let Some(item) = self.waiting.pop_front()
        {
            return Ok(item);
        }
        match self.tasks.join_next().await {
            Some(item) => item,
            None => std::future::pending().await,
        }
    }

    pub(in crate::session) fn dispatch(
        &mut self,
        bindings: &mut SessionBindings,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        event: MoqtSessionEvent,
    ) {
        let Some((id, _)) = request(&event) else {
            if let MoqtSessionEvent::RequestCancelled { request_id } = &event
                && let Some(task) = self.live.remove(request_id)
            {
                task.abort();
                self.waiting.retain(|(id, ..)| id != request_id);
                if self.preparing == Some(*request_id) {
                    self.preparing = None;
                }
            }
            bindings.notification(moqt, now, event);
            return;
        };
        if self.tasks.len() + self.waiting.len() >= MAX_ADMISSIONS {
            moqt.reject_request(
                id,
                RequestErrorCode::InternalError,
                "admission capacity exhausted",
            );
            return;
        }
        let work = match bindings.prepare(moqt, event) {
            Ok(work) => work,
            Err((code, reason)) => {
                moqt.reject_request(id, code, reason);
                return;
            }
        };
        let auth = bindings.auth.clone();
        let task = self.tasks.spawn(async move {
            let result =
                tokio::time::timeout(std::time::Duration::from_secs(5), work.evaluate(&auth))
                    .await
                    .unwrap_or_else(|_| {
                        Err((RequestErrorCode::InternalError, "admission timeout".into()))
                    });
            (id, work, result, None)
        });
        self.live.insert(id, task);
    }

    pub(in crate::session) fn complete(
        &mut self,
        bindings: &mut SessionBindings,
        moqt: &mut MoqtSessionEngine,
        result: Result<Completed, tokio::task::JoinError>,
    ) {
        let (id, work, result, prepared) = match result {
            Ok(item) => item,
            Err(error) => {
                if !error.is_cancelled() {
                    moqt.close_session("admission task failed");
                }
                return;
            }
        };
        if self.preparing == Some(id) {
            self.preparing = None;
        }
        if !self.live.contains_key(&id) || !moqt.peer_request_active(id) {
            self.live.remove(&id);
            return;
        }
        if self.preparing.is_some() {
            self.waiting.push_back((id, work, result, prepared));
            return;
        }
        self.live.remove(&id);
        let grant = match bindings.validate(moqt, &work, result, prepared.is_none()) {
            Ok(grant) => grant,
            Err((code, reason)) => {
                moqt.reject_request(id, code, reason);
                return;
            }
        };
        if prepared.is_none() && bindings.needs_binding(&work) {
            let center = bindings.center.clone();
            let current = bindings.bound.as_ref().map(|b| b.publication.clone());
            self.preparing = Some(id);
            let handle = self.tasks.spawn(async move {
                let deadline = work.meta.received_at + std::time::Duration::from_secs(5);
                let deadline = grant.expires_at.map_or(deadline, |t| t.min(deadline));
                let result = tokio::time::timeout_at(deadline, work.bind(center, current, &grant))
                    .await
                    .unwrap_or_else(|_| {
                        Err((RequestErrorCode::InternalError, "binding timeout".into()))
                    });
                (id, work, Ok(grant), Some(result))
            });
            self.live.insert(id, handle);
            return;
        }
        if let Err((code, reason)) = prepared
            .unwrap_or(Ok(Prepared::Existing))
            .and_then(|resource| bindings.commit(moqt, work, grant, resource))
        {
            moqt.reject_request(id, code, reason);
        }
    }
}

impl Admission {
    async fn bind(
        &self,
        center: StreamCenterHandle,
        current: Option<PublicationKey>,
        grant: &Grant,
    ) -> RequestResult<Prepared> {
        let endpoint = EndpointInfo::new(self.meta.session_id.clone(), self.meta.peer_addr);
        if matches!(self.scope, TokenScope::Publish(_)) {
            let publication = center
                .publish(PublishRequest {
                    endpoint,
                    attributes: grant.attributes.clone(),
                    ..PublishRequest::new(PublishProtocol::MoQ, self.stream.clone())
                })
                .await
                .map_err(|e| (RequestErrorCode::InternalError, e.to_string()))?;
            return Ok(Prepared::Published(Box::new(publication)));
        }
        let intent = play_intent(self.stream.clone());
        let mut request = match current {
            Some(key) => SubscribeRequest::same_publication(PlayProtocol::MoQ, key, intent.options),
            None => SubscribeRequest::current(PlayProtocol::MoQ, intent.stream, intent.options),
        };
        request.endpoint = endpoint;
        request.attributes = grant.attributes.clone();
        let subscription = center.subscribe(request).await.map_err(|error| {
            let code = match error {
                StreamCenterError::StreamNotFound(_)
                | StreamCenterError::PublicationChanged
                | StreamCenterError::TrackUnavailable => RequestErrorCode::TrackDoesNotExist,
                StreamCenterError::Closed => RequestErrorCode::GoingAway,
                _ => RequestErrorCode::InternalError,
            };
            (code, error.to_string())
        })?;
        Ok(Prepared::Subscribed(Box::new(subscription)))
    }
}

impl SessionBindings {
    fn prepare(
        &self,
        moqt: &mut MoqtSessionEngine,
        event: MoqtSessionEvent,
    ) -> RequestResult<Admission> {
        let mut fetch = None;
        let (scope, operation) = match &event {
            MoqtSessionEvent::PublishNamespaceRequested { request, .. } => (
                TokenScope::Publish(request.namespace.clone()),
                MoqOperation::PublishNamespace,
            ),
            MoqtSessionEvent::PublishRequested { request, .. } => (
                TokenScope::Publish(request.track.namespace.clone()),
                MoqOperation::Publish {
                    track: request.track.name.clone(),
                },
            ),
            MoqtSessionEvent::SubscribeRequested { request, .. } => {
                let filter = request.filter();
                let (start, end_group) = match filter {
                    SubscriptionFilter::AbsoluteStart { start } => {
                        (Some((start.group.0, start.object.0)), None)
                    }
                    SubscriptionFilter::AbsoluteRange { start, end_group } => {
                        (Some((start.group.0, start.object.0)), Some(end_group.0))
                    }
                    _ => (None, None),
                };
                if matches!((start,end_group),(Some((g,_)),Some(end)) if g>end) {
                    return Err((
                        RequestErrorCode::InvalidRange,
                        "inverted subscription".into(),
                    ));
                }
                (
                    TokenScope::Play(request.track.namespace.clone()),
                    MoqOperation::Subscribe {
                        track: request.track.name.clone(),
                        start,
                        end_group,
                        next_group: filter == SubscriptionFilter::NextGroupStart,
                    },
                )
            }
            MoqtSessionEvent::FetchRequested { request, .. } => {
                let (namespace, kind, start, end, parent) = match &request.mode {
                    FetchMode::Standalone { track, start, end } => {
                        let kind = standard_track(&track.name)?;
                        (track.namespace.clone(), kind, *start, *end, None)
                    }
                    mode @ (FetchMode::RelativeJoining {
                        joining_request_id, ..
                    }
                    | FetchMode::AbsoluteJoining {
                        joining_request_id, ..
                    }) => {
                        let invalid = || {
                            (
                                RequestErrorCode::InvalidJoiningRequestId,
                                "unknown joining_request_id".to_owned(),
                            )
                        };
                        let egress = self.egress().ok_or_else(invalid)?;
                        let (kind, start, end) = egress.joining_range(mode).ok_or_else(invalid)?;
                        if !egress.permits_join(*joining_request_id, start, end) {
                            return Err((
                                RequestErrorCode::InvalidRange,
                                "FETCH outside parent range".into(),
                            ));
                        }
                        let stream = &egress.subscription.publication().stream_id;
                        (
                            TrackNamespace::from_yams_stream(stream.app(), stream.stream_name()),
                            kind,
                            start,
                            end,
                            Some(joining_request_id.0),
                        )
                    }
                };
                if start > end {
                    return Err((
                        RequestErrorCode::InvalidRange,
                        "inverted FETCH range".into(),
                    ));
                }
                fetch = Some((kind, start, end));
                (
                    TokenScope::Play(namespace),
                    MoqOperation::Fetch {
                        track: kind.track_name().to_owned(),
                        start: (start.group.0, start.object.0),
                        end: (end.group.0, end.object.0),
                        parent,
                    },
                )
            }
            _ => unreachable!(),
        };
        let (namespace, code) = match &scope {
            TokenScope::Play(ns) => (ns, RequestErrorCode::TrackDoesNotExist),
            TokenScope::Publish(ns) => (ns, RequestErrorCode::NotSupported),
        };
        let stream = self.resolve_stream(namespace, code)?;
        let (_, params) = request(&event).unwrap();
        let credential = credential(
            moqt.preview_authorization(scope.clone(), params)
                .map_err(invalid_token)?,
        );
        let mut meta = RequestMeta::new(
            AuthProtocol::Moq,
            Some(self.peer_addr),
            Some(self.session_id.clone()),
        );
        meta.moq = Some(MoqTarget {
            namespace: namespace.0.clone(),
            operation,
        });
        Ok(Admission {
            event,
            stream,
            meta,
            credential,
            scope,
            fetch,
        })
    }

    fn needs_binding(&self, work: &Admission) -> bool {
        match work.scope {
            TokenScope::Publish(_) => self.bound.is_none(),
            TokenScope::Play(_) => self.egress().is_none(),
        }
    }

    fn validate(
        &self,
        moqt: &mut MoqtSessionEngine,
        work: &Admission,
        result: RequestResult<Grant>,
        first: bool,
    ) -> RequestResult<Grant> {
        let Admission {
            event,
            scope,
            credential: original,
            ..
        } = work;
        let (_, params) = request(event).unwrap();
        let (namespace, existing) = match scope {
            TokenScope::Publish(ns) => (ns, self.ingest().map(|i| &i.grant)),
            TokenScope::Play(ns) => (ns, self.egress().map(|e| &e.grant)),
        };
        self.resolve_stream(namespace, RequestErrorCode::NotSupported)?;
        let denied = || (RequestErrorCode::Unauthorized, "unauthorized".to_owned());
        if first
            && &credential(
                moqt.preview_authorization(scope.clone(), params)
                    .map_err(invalid_token)?,
            ) != original
        {
            return Err(denied());
        }
        // DELETE retires the alias even when the resulting anonymous request is denied.
        let delete = params.iter().any(|p| {
            matches!(
                p,
                MessageParameter::AuthorizationToken(
                    moq_formats::transport::params::AuthToken::Delete { .. }
                )
            )
        });
        if delete && first {
            moqt.resolve_authorization(scope.clone(), params)
                .map_err(invalid_token)?;
        }
        let grant = result?;
        if grant.is_expired()
            || existing.is_some_and(|old| {
                old.is_expired()
                    || old.subject != grant.subject
                    || old.attributes != grant.attributes
            })
        {
            return Err(denied());
        }
        if let MoqtSessionEvent::FetchRequested { request, .. } = event
            && let FetchMode::RelativeJoining {
                joining_request_id, ..
            }
            | FetchMode::AbsoluteJoining {
                joining_request_id, ..
            } = request.mode
            && (!moqt.peer_request_active(joining_request_id)
                || !self
                    .egress()
                    .is_some_and(|e| e.is_subscribed(joining_request_id)))
        {
            return Err((
                RequestErrorCode::InvalidJoiningRequestId,
                "parent no longer active".into(),
            ));
        }
        if let MoqtSessionEvent::SubscribeRequested { request, .. } = event {
            standard_track(&request.track.name)?;
        }
        // A token alias belongs to the authenticated scope. It remains valid
        // even if the requested publication does not yet exist.
        if first && !delete {
            moqt.resolve_authorization(scope.clone(), params)
                .map_err(invalid_token)?;
        }
        Ok(grant)
    }
}
fn invalid_token(code: RequestErrorCode) -> (RequestErrorCode, String) {
    (code, "invalid authorization token".to_owned())
}

pub(super) fn standard_track(name: &str) -> RequestResult<MoqStandardTrackKind> {
    MoqStandardTrackKind::from_track_name(name).ok_or_else(|| {
        (
            RequestErrorCode::TrackDoesNotExist,
            "unknown track".to_owned(),
        )
    })
}

fn credential(value: Option<(u64, tokio_util::bytes::Bytes)>) -> AuthCredential {
    match value {
        Some((token_type, value)) => AuthCredential::Moq {
            token_type,
            value: value.to_vec(),
        },
        None => AuthCredential::None,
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
