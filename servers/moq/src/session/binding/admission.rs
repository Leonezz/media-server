//! Bound authentication and center preparation independently of transport I/O.
use super::{Rejection, RequestResult, SessionBindings, SourceNeed};
use moq_adapter::egress::MoqStandardTrackKind;
use moq_formats::{
    primitives::{FullTrackName, Location, RequestId, TrackNamespace},
    transport::{
        error_codes::RequestErrorCode,
        messages::FetchMode,
        params::{AuthToken, MessageParameter, SubscriptionFilter},
    },
};
use moq_proto::moqt_engine::{MoqtSessionEngine, MoqtSessionEvent, TokenScope};
use server_utils::auth::{
    AdmissionService, AuthCredential, AuthError, AuthProtocol, Grant, MoqOperation, MoqTarget,
    PlayIntent, PublishIntent, RequestMeta, authorize,
};
use server_utils::playback::{Playback, SourceLease};
use std::{
    sync::{Arc, Weak},
    time::Instant,
};
use stream_center::{
    events::{
        Publication, PublicationKey, PublicationTracks, PublishRequest, SubscribeRequest,
        Subscription,
    },
    stream_center::StreamCenterHandle,
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::{EndpointInfo, PlaybackOptions, StreamIdentifier, TrackSelection};
use yams_diagnostics::{frame, log_task_exit, reason};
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
        let denied = |error: AuthError| {
            let reason = error.reason();
            Rejection::new(RequestErrorCode::Unauthorized, "unauthorized")
                .caused_by(error, frame!("moq.authorize").with_reason(reason))
        };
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

// Only source selection and center registration are exclusive. After the
// generation is known each alias waits independently under its own grant.
pub(in crate::session) enum Prepared {
    Existing(Option<Arc<SourceLease>>),
    Published(Box<Publication>),
    Subscribed(Box<Subscription>, Option<Arc<SourceLease>>),
}

pub(in crate::session) enum Phase {
    Authorized,
    Selected(Option<Arc<SourceLease>>),
    Bound(RequestResult<Prepared>),
}

enum Next {
    Commit(Prepared),
    Run(Binding),
}

enum Binding {
    Select,
    Wait {
        source: Arc<SourceLease>,
        observer: PublicationTracks,
        required: TrackSelection,
    },
    Register(Option<Arc<SourceLease>>),
}

pub(in crate::session) type Completed = (RequestId, Admission, RequestResult<Grant>, Phase);

// Preserve arrival order only across dependent requests. Independent tracks
// can authorize concurrently while a parent or token registration is pending.
struct AdmissionSlot {
    id: RequestId,
    alias: Option<u64>,
    writes_cache: bool,
    parent: Option<RequestId>,
    event: Option<MoqtSessionEvent>,
}

impl AdmissionSlot {
    fn new(id: RequestId, event: MoqtSessionEvent) -> Self {
        let (alias, writes_cache) = request(&event)
            .unwrap()
            .1
            .iter()
            .find_map(|p| match p {
                MessageParameter::AuthorizationToken(AuthToken::UseAlias { alias }) => {
                    Some((Some(*alias), false))
                }
                MessageParameter::AuthorizationToken(
                    AuthToken::Delete { alias } | AuthToken::Register { alias, .. },
                ) => Some((Some(*alias), true)),
                _ => None,
            })
            .unwrap_or_default();
        let parent = match &event {
            MoqtSessionEvent::FetchRequested { request, .. } => match &request.mode {
                FetchMode::AbsoluteJoining {
                    joining_request_id, ..
                }
                | FetchMode::RelativeJoining {
                    joining_request_id, ..
                } => Some(*joining_request_id),
                _ => None,
            },
            _ => None,
        };
        Self {
            id,
            alias,
            writes_cache,
            parent,
            event: Some(event),
        }
    }
}

// A pending alias can outlive the last acknowledged alias. Neither the
// coordinator nor a completed request should keep its generation alive.
#[derive(Default)]
struct SharedSource {
    lease: Weak<SourceLease>,
    provisional: bool,
}

#[derive(Default)]
pub(in crate::session) struct Admissions {
    pub(in crate::session) tasks: tokio::task::JoinSet<Completed>,
    live: std::collections::HashMap<RequestId, tokio::task::AbortHandle>,
    preparing: Option<RequestId>,
    selected: SharedSource,
    order: std::collections::VecDeque<AdmissionSlot>,
    waiting: std::collections::VecDeque<Completed>,
}

impl Admissions {
    pub(in crate::session) fn is_idle(&self) -> bool {
        self.tasks.is_empty()
            && self.live.is_empty()
            && self.waiting.is_empty()
            && self.order.is_empty()
    }

    // All aliases draw on the same byte budget. Authentication may run
    // concurrently, but DELETE and REGISTER commit in receipt order even
    // when an earlier mutation is still waiting for its center binding.
    fn can_finish(&self, id: RequestId, work: &Admission) -> bool {
        if self.preparing.is_some() {
            return false;
        }
        if self.selected.provisional
            && let Some(source) = self.selected.lease.upgrade()
            && (work.stream != source.key().stream_id || !work.is_live())
        {
            return false;
        }
        let mut earlier_write = false;
        for slot in &self.order {
            if slot.id == id {
                return !slot.writes_cache || !earlier_write;
            }
            earlier_write |= slot.writes_cache;
        }
        true
    }

    pub(in crate::session) async fn next(&mut self) -> Result<Completed, tokio::task::JoinError> {
        if let Some(i) = self
            .waiting
            .iter()
            .position(|(id, work, ..)| self.can_finish(*id, work))
        {
            return Ok(self.waiting.remove(i).unwrap());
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
            let cancelled = matches!(event, MoqtSessionEvent::RequestCancelled { .. });
            bindings.notification(moqt, now, event);
            if cancelled {
                self.start_ready(bindings, moqt);
            }
            return;
        };
        if self.order.len() >= MAX_ADMISSIONS
            || self.tasks.len() + self.waiting.len() >= MAX_ADMISSIONS
        {
            bindings.reject(
                moqt,
                id,
                Rejection::new(
                    RequestErrorCode::InternalError,
                    "admission capacity exhausted",
                ),
            );
            return;
        }
        self.order.push_back(AdmissionSlot::new(id, event));
        self.start_ready(bindings, moqt);
    }

    fn start_ready(&mut self, bindings: &mut SessionBindings, moqt: &mut MoqtSessionEngine) {
        for mut slot in std::mem::take(&mut self.order) {
            let id = slot.id;
            if !moqt.peer_request_active(id) {
                continue;
            }
            if slot.event.is_none() {
                if self.live.contains_key(&id) {
                    self.order.push_back(slot);
                }
                continue;
            }
            if self.order.iter().any(|old| {
                slot.parent == Some(old.id) || (slot.alias.is_some() && old.alias == slot.alias)
            }) {
                self.order.push_back(slot);
                continue;
            }
            let event = slot.event.take().unwrap();
            let work = match bindings.prepare(moqt, event) {
                Ok(work) => work,
                Err(error) => {
                    bindings.reject(moqt, id, error);
                    continue;
                }
            };
            let auth = bindings.auth.clone();
            let task = self.tasks.spawn(async move {
                let result =
                    tokio::time::timeout(std::time::Duration::from_secs(5), work.evaluate(&auth))
                        .await
                        .unwrap_or_else(|error| {
                            Err(Rejection::new(
                                RequestErrorCode::InternalError,
                                "admission timeout",
                            )
                            .caused_by(
                                error,
                                frame!("moq.admission")
                                    .with_reason(reason!("moq.admission_timeout")),
                            ))
                        });
                (id, work, result, Phase::Authorized)
            });
            self.live.insert(id, task);

            self.order.push_back(slot);
        }
    }

    pub(in crate::session) fn complete(
        &mut self,
        bindings: &mut SessionBindings,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        result: Result<Completed, tokio::task::JoinError>,
    ) {
        self.finish(bindings, moqt, now, result);
        self.start_ready(bindings, moqt);
    }

    fn finish(
        &mut self,
        bindings: &mut SessionBindings,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        result: Result<Completed, tokio::task::JoinError>,
    ) {
        let (id, work, result, prepared) = match result {
            Ok(item) => item,
            Err(error) => {
                if !error.is_cancelled() {
                    log_task_exit!("moq.admission", &error);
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
        if !self.can_finish(id, &work) {
            self.waiting.push_back((id, work, result, prepared));
            return;
        }
        self.live.remove(&id);
        let grant =
            match bindings.validate(moqt, &work, result, matches!(prepared, Phase::Authorized)) {
                Ok(grant) => grant,
                Err(error) => {
                    bindings.reject(moqt, id, error);
                    return;
                }
            };
        let resource = match self.advance(bindings, &work, prepared) {
            Ok(Next::Run(binding)) => {
                if let Binding::Wait { source, .. } = &binding {
                    self.selected = SharedSource {
                        lease: Arc::downgrade(source),
                        provisional: bindings.bound.is_none(),
                    };
                } else {
                    self.preparing = Some(id);
                }
                let center = bindings.center.clone();
                let playback = bindings.playback.clone();
                let current = bindings.bound.as_ref().map(|b| b.publication.clone());
                let handle = self.tasks.spawn(async move {
                    let step = work
                        .run_binding(binding, center, current, &grant, playback)
                        .await;
                    (id, work, Ok(grant), step)
                });
                self.live.insert(id, handle);
                return;
            }
            Ok(Next::Commit(resource)) => Ok(resource),
            Err(error) => Err(error),
        };

        // A completed authorization may outlive a missing publication.
        // Install REGISTER exactly once, never while a track is waiting.
        let result = work
            .install_token(moqt)
            .and(resource)
            .and_then(|resource| bindings.commit(moqt, now, work, grant, resource));
        if bindings.bound.is_some() {
            self.selected.provisional = false;
        }
        if let Err(error) = result {
            bindings.reject(moqt, id, error);
        }
    }

    fn advance(
        &self,
        bindings: &SessionBindings,
        work: &Admission,
        phase: Phase,
    ) -> RequestResult<Next> {
        let source = match phase {
            Phase::Bound(result) => {
                let resource = result?;
                // The configuration may have changed during center registration.
                if let Prepared::Subscribed(_, Some(lease)) = &resource
                    && let Some(observer) = lease.tracks()
                {
                    let required = work.required_tracks()?;
                    if !observer
                        .current()
                        .is_some_and(|state| state.ready_for(required))
                    {
                        return Err(source_changed());
                    }
                }
                return Ok(Next::Commit(resource));
            }
            Phase::Selected(source) => source,
            Phase::Authorized if work.is_live() => {
                if bindings.is_egress_draining() {
                    None
                } else if let Some(source) = self.selected.lease.upgrade() {
                    Some(source)
                } else if let Some(egress) = bindings.egress() {
                    egress
                        .live_source(&bindings.playback)
                        .map_err(|err| Rejection::subscription(err, "moq.retain_source"))?
                } else if bindings.bound.is_none() && bindings.playback.is_mapped(&work.stream) {
                    return Ok(Next::Run(Binding::Select));
                } else {
                    None
                }
            }
            Phase::Authorized => None,
        };
        if let Some(lease) = &source {
            if bindings
                .bound
                .as_ref()
                .is_some_and(|b| b.publication != *lease.key())
            {
                return Err(source_changed());
            }
            if let Some(observer) = lease.tracks() {
                let required = work.required_tracks()?;
                let current = observer.current().ok_or_else(source_changed)?;
                if !current.ready_for(required) {
                    return Ok(Next::Run(Binding::Wait {
                        source: lease.clone(),
                        observer: observer.clone(),
                        required,
                    }));
                }
            }
        }
        if bindings.needs_binding(work) {
            Ok(Next::Run(Binding::Register(source)))
        } else {
            Ok(Next::Commit(Prepared::Existing(source)))
        }
    }
}

fn source_changed() -> Rejection {
    Rejection::subscription(
        stream_center::errors::StreamCenterError::PublicationChanged,
        "moq.wait_track",
    )
}

impl Admission {
    fn is_live(&self) -> bool {
        matches!(&self.event, MoqtSessionEvent::SubscribeRequested { request, .. }
            if SourceNeed::for_subscribe(request) == SourceNeed::Live)
    }

    fn required_tracks(&self) -> RequestResult<TrackSelection> {
        let MoqtSessionEvent::SubscribeRequested { request, .. } = &self.event else {
            unreachable!("only open-ended subscriptions wait for source tracks");
        };
        Ok(match standard_track(&request.track)? {
            MoqStandardTrackKind::Audio => TrackSelection::AudioOnly,
            MoqStandardTrackKind::Video => TrackSelection::VideoOnly,
            MoqStandardTrackKind::Catalog => TrackSelection::Auto,
        })
    }

    async fn run_binding(
        &self,
        binding: Binding,
        center: StreamCenterHandle,
        current: Option<PublicationKey>,
        grant: &Grant,
        playback: Playback,
    ) -> Phase {
        let deadline = self.meta.received_at + std::time::Duration::from_secs(5);
        let deadline = grant.expires_at.map_or(deadline, |t| t.min(deadline));
        let bind = async {
            // timeout_at polls the inner future once even if queued past its deadline.
            if tokio::time::Instant::now() >= deadline {
                return Err(Rejection::new(
                    RequestErrorCode::InternalError,
                    "binding timeout",
                ));
            }
            match binding {
                Binding::Select => {
                    let source = playback
                        .acquire(&self.stream, TrackSelection::Auto)
                        .await
                        .map_err(|err| Rejection::subscription(err, "moq.acquire_source"))?;
                    Ok(Phase::Selected(source.map(Arc::new)))
                }
                Binding::Wait {
                    source,
                    observer,
                    required,
                } => {
                    observer
                        .wait_for(|state| state.ready_for(required))
                        .await
                        .ok_or_else(source_changed)?;
                    Ok(Phase::Selected(Some(source)))
                }
                Binding::Register(source) => Ok(Phase::Bound(
                    self.bind(center, current, grant, source, &playback).await,
                )),
            }
        };
        match tokio::time::timeout_at(deadline, bind).await {
            Ok(Ok(phase)) => phase,
            Ok(Err(error)) => Phase::Bound(Err(error)),
            Err(error) => Phase::Bound(Err(Rejection::new(
                RequestErrorCode::InternalError,
                "binding timeout",
            )
            .caused_by(
                error,
                frame!("moq.binding").with_reason(reason!("moq.binding_timeout")),
            ))),
        }
    }

    async fn bind(
        &self,
        center: StreamCenterHandle,
        current: Option<PublicationKey>,
        grant: &Grant,
        source: Option<Arc<SourceLease>>,
        playback: &Playback,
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
                .map_err(|error| {
                    Rejection::new(RequestErrorCode::InternalError, "publication failed")
                        .center(error, "moq.publish")
                })?;
            return Ok(Prepared::Published(Box::new(publication)));
        }
        let intent = play_intent(self.stream.clone());
        let pinned = current.or_else(|| source.as_ref().map(|lease| lease.key().clone()));
        let mut request = match pinned {
            Some(key) => SubscribeRequest::same_publication(PlayProtocol::MoQ, key, intent.options),
            None => SubscribeRequest::current(PlayProtocol::MoQ, intent.stream, intent.options),
        };
        request.endpoint = endpoint;
        request.attributes = grant.attributes.clone();
        let subscription = playback
            .register(&center, request)
            .await
            .map_err(|err| Rejection::subscription(err, "moq.subscribe"))?;
        Ok(Prepared::Subscribed(Box::new(subscription), source))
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
                    track: profile_name(&request.track)?.to_owned(),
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
                    return Err(Rejection::new(
                        RequestErrorCode::InvalidRange,
                        "inverted subscription",
                    ));
                }
                (
                    TokenScope::Play(request.track.namespace.clone()),
                    MoqOperation::Subscribe {
                        track: profile_name(&request.track)?.to_owned(),
                        start,
                        end_group,
                        next_group: filter == SubscriptionFilter::NextGroupStart,
                    },
                )
            }
            MoqtSessionEvent::FetchRequested { request, .. } => {
                let (namespace, kind, start, end, parent) = match &request.mode {
                    FetchMode::Standalone { track, start, end } => {
                        let kind = standard_track(track)?;
                        (track.namespace.clone(), kind, *start, *end, None)
                    }
                    mode @ (FetchMode::RelativeJoining {
                        joining_request_id, ..
                    }
                    | FetchMode::AbsoluteJoining {
                        joining_request_id, ..
                    }) => {
                        let invalid = || {
                            Rejection::new(
                                RequestErrorCode::InvalidJoiningRequestId,
                                "unknown joining_request_id",
                            )
                        };
                        let egress = self.egress().ok_or_else(invalid)?;
                        let (kind, start, end) = egress.joining_range(mode).ok_or_else(invalid)?;
                        if !egress.permits_join(*joining_request_id, start, end) {
                            return Err(Rejection::new(
                                RequestErrorCode::InvalidRange,
                                "FETCH outside parent range",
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
                    return Err(Rejection::new(
                        RequestErrorCode::InvalidRange,
                        "inverted FETCH range",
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
        if self.is_egress_draining() && matches!(scope, TokenScope::Publish(_)) {
            return Err(Rejection::new(
                RequestErrorCode::GoingAway,
                "session is draining",
            ));
        }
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
            namespace: vec![
                TrackNamespace::YAMS_PREFIX.to_owned(),
                stream.app().to_owned(),
                stream.stream_name().to_owned(),
            ],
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
        if self.is_egress_draining()
            && (matches!(scope, TokenScope::Publish(_)) || self.needs_binding(work))
        {
            return Err(Rejection::new(
                RequestErrorCode::GoingAway,
                "session is draining",
            ));
        }
        let denied = || Rejection::new(RequestErrorCode::Unauthorized, "unauthorized");
        if first
            && &credential(
                moqt.preview_authorization(scope.clone(), params)
                    .map_err(invalid_token)?,
            ) != original
        {
            return Err(denied());
        }
        // DELETE retires the alias even when the resulting anonymous request is denied.
        if first && deletes_token(params) {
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
            return Err(Rejection::new(
                RequestErrorCode::InvalidJoiningRequestId,
                "parent no longer active",
            ));
        }
        if let MoqtSessionEvent::SubscribeRequested { request, .. } = event {
            standard_track(&request.track)?;
        }
        Ok(grant)
    }
}

impl Admission {
    fn install_token(&self, moqt: &mut MoqtSessionEngine) -> RequestResult<()> {
        let (_, params) = request(&self.event).unwrap();
        if !deletes_token(params) {
            moqt.resolve_authorization(self.scope.clone(), params)
                .map_err(invalid_token)?;
        }
        Ok(())
    }
}

fn deletes_token(params: &[MessageParameter]) -> bool {
    params.iter().any(|p| {
        matches!(
            p,
            MessageParameter::AuthorizationToken(AuthToken::Delete { .. })
        )
    })
}

fn invalid_token(code: RequestErrorCode) -> Rejection {
    Rejection::new(code, "invalid authorization token")
}

fn profile_name(track: &FullTrackName) -> RequestResult<&str> {
    track
        .name_str()
        .ok_or_else(|| Rejection::new(RequestErrorCode::TrackDoesNotExist, "non-text track name"))
}

pub(super) fn standard_track(track: &FullTrackName) -> RequestResult<MoqStandardTrackKind> {
    MoqStandardTrackKind::from_track_name(profile_name(track)?)
        .ok_or_else(|| Rejection::new(RequestErrorCode::TrackDoesNotExist, "unknown track"))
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
