//! Bound authentication and center preparation independently of transport I/O.
use super::{
    Rejection, RequestResult, SessionBindings, discovery::MAX_DISCOVERY_CANDIDATES, restrict_expiry,
};
use crate::session::{Timelines, egress::needs_source, timeline::Timeline};
use moq_adapter::egress::{MoqStandardTrackKind, SubscriptionSettings};
use moq_formats::{
    primitives::{FullTrackName, Location, RequestId, TrackNamespace},
    transport::{
        error_codes::RequestErrorCode,
        params::{AuthToken, LocationFilter, MessageParameter},
    },
};
use moq_proto::moqt_engine::{DiscoveryEvent, MoqtSessionEngine, MoqtSessionEvent, TokenScope};
use server_utils::auth::{
    AdmissionService, AuthCredential, AuthError, AuthProtocol, Grant, MoqDiscoveryIntent,
    MoqLocationFilter, MoqOperation, MoqTarget, PlayIntent, PublishIntent, RequestMeta, authorize,
};
use server_utils::playback::{Playback, SourceLease};
use std::{
    sync::{Arc, Weak},
    time::Instant,
};
use stream_center::{
    errors::StreamCenterError,
    events::{Publication, PublicationTracks, PublishRequest, SubscribeRequest},
    stream_center::{PublicationListener, PublicationSelector, StreamCenterHandle},
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::{
    EndpointInfo, PlaybackOptions, PublicationKey, StreamIdentifier, TrackSelection,
};
use yams_diagnostics::{frame, log_task_exit, reason};
const MAX_ADMISSIONS: usize = 32;

pub(in crate::session) struct Admission {
    pub(super) event: MoqtSessionEvent,
    pub(super) target: Target,
    pub(super) meta: RequestMeta,
    pub(super) credential: AuthCredential,
    pub(super) scope: TokenScope,
    // The update is tied to a full name and generation, even while policy runs.
    previous: Option<UpdateParent>,
    fill: Option<MoqOperation>,
}

// A prefix may observe the registry only. It cannot be passed to publication,
// source acquisition, description or a media subscription.
pub(super) enum Target {
    Stream(StreamIdentifier),
    Prefix(MoqDiscoveryIntent),
}

impl Target {
    fn stream(&self) -> RequestResult<&StreamIdentifier> {
        match self {
            Self::Stream(id) => Ok(id),
            Self::Prefix(_) => Err(Rejection::new(
                RequestErrorCode::NotSupported,
                "expected an exact stream",
            )),
        }
    }

    pub(super) fn selector(&self) -> PublicationSelector {
        match self {
            Self::Stream(id) => PublicationSelector::Exact(id.clone()),
            Self::Prefix(prefix) => prefix.app().map_or(PublicationSelector::All, |app| {
                PublicationSelector::App(app.to_owned())
            }),
        }
    }

    pub(super) fn namespace(&self) -> Vec<String> {
        match self {
            Self::Stream(id) => vec![
                TrackNamespace::YAMS_PREFIX.to_owned(),
                id.app().to_owned(),
                id.stream_name().to_owned(),
            ],
            Self::Prefix(prefix) => prefix.namespace().to_vec(),
        }
    }
}

enum UpdateParent {
    Subscription {
        track: FullTrackName,
        publication: PublicationKey,
        grant: Grant,
    },
    Discovery(Grant),
}

impl UpdateParent {
    fn grant(&self) -> &Grant {
        match self {
            Self::Subscription { grant, .. } | Self::Discovery(grant) => grant,
        }
    }
}

impl Admission {
    async fn evaluate(&self, auth: &AdmissionService) -> RequestResult<Grant> {
        let denied = |error: AuthError| {
            let reason = error.reason();
            Rejection::new(RequestErrorCode::Unauthorized, "unauthorized")
                .caused_by(error, frame!("moq.authorize").with_reason(reason))
        };
        let previous = self.previous.as_ref().filter(|_| {
            let (_, params) = request(&self.event).expect("admitted request");
            !params
                .iter()
                .any(|p| matches!(p, MessageParameter::AuthorizationToken(_)))
        });
        if let Target::Prefix(prefix) = &self.target {
            return match previous {
                Some(parent) => auth
                    .reauthorize_moq_discovery(&self.meta, prefix, parent.grant())
                    .map_err(denied),
                None => authorize(auth, self.meta.clone(), prefix.clone(), &self.credential)
                    .await
                    .map(|request| request.into_parts().2)
                    .map_err(denied),
            };
        }
        let stream = self.target.stream()?.clone();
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
            TokenScope::Play(_) => {
                let play = play_intent(stream);
                let mut grant = if let Some(parent) = previous {
                    auth.reauthorize_moq_play(&self.meta, &play, parent.grant())
                        .map_err(denied)?
                } else {
                    authorize(auth, self.meta.clone(), play.clone(), &self.credential)
                        .await
                        .map_err(denied)?
                        .into_parts()
                        .2
                };
                if let Some(operation) = &self.fill {
                    let mut meta = self.meta.clone();
                    meta.moq.as_mut().unwrap().operation = operation.clone();
                    let fill = auth
                        .reauthorize_moq_play(&meta, &play, &grant)
                        .map_err(denied)?;
                    if grant.subject != fill.subject || grant.attributes != fill.attributes {
                        return Err(Rejection::new(
                            RequestErrorCode::Unauthorized,
                            "inconsistent fill grant",
                        ));
                    }
                    restrict_expiry(&mut grant, &fill);
                }
                Ok(grant)
            }
        }
    }
}

pub(in crate::session) fn request(
    event: &MoqtSessionEvent,
) -> Option<(RequestId, &[MessageParameter])> {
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
        MoqtSessionEvent::TrackStatusRequested { request: r, .. } => {
            Some((r.request_id, &r.parameters))
        }
        MoqtSessionEvent::Discovery(DiscoveryEvent::SubscribeNamespaceRequested {
            request: r,
            ..
        }) => Some((r.request_id, &r.parameters)),
        MoqtSessionEvent::Discovery(DiscoveryEvent::SubscribeTracksRequested {
            request: r,
            ..
        }) => Some((r.request_id, &r.parameters)),
        MoqtSessionEvent::SubscriptionUpdated { update, .. }
        | MoqtSessionEvent::Discovery(DiscoveryEvent::DiscoveryUpdated { update, .. }) => {
            Some((update.request_id, &update.parameters))
        }
        _ => None,
    }
}

// Only source selection and center registration are exclusive. After the
// generation is known each alias waits independently under its own grant.
pub(in crate::session) enum Prepared {
    Existing(Option<Arc<SourceLease>>),
    Published(Box<Publication>),
    Status(Box<stream_center::events::StreamDescription>),
    Observed(Vec<stream_center::events::PublicationObservation>),
    Subscribed(Timeline, Option<Arc<SourceLease>>),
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

// The engine has already resolved wire aliases. Only an update waiting
// for its parent depends on a prior authorization on this stream.
struct AdmissionSlot {
    id: RequestId,
    parent: Option<RequestId>,
    event: Option<MoqtSessionEvent>,
}

impl AdmissionSlot {
    fn new(id: RequestId, event: MoqtSessionEvent) -> Self {
        let parent = update_parent(&event);
        Self {
            id,
            parent,
            event: Some(event),
        }
    }
}

fn update_parent(event: &MoqtSessionEvent) -> Option<RequestId> {
    match event {
        MoqtSessionEvent::SubscriptionUpdated { request_id, .. }
        | MoqtSessionEvent::Discovery(DiscoveryEvent::DiscoveryUpdated { request_id, .. }) => {
            Some(*request_id)
        }
        _ => None,
    }
}

fn active(moqt: &MoqtSessionEngine, id: RequestId, parent: Option<RequestId>) -> bool {
    match parent {
        Some(parent) => moqt.update_active(parent, id) || moqt.discovery_update_active(parent, id),
        None => moqt.peer_request_active(id),
    }
}

// A pending alias can outlive the last acknowledged alias. Neither the
// coordinator nor a completed request should keep its generation alive.
#[derive(Default)]
struct SharedSource {
    lease: Weak<SourceLease>,
    provisional: bool,
}

// The session owns the name reservation, even while the center read runs.
// A reset must return its permit immediately, including when an uncollected
// completion has already won the race with AbortHandle::abort.
struct InFlight {
    handle: tokio::task::AbortHandle,
    listener: Option<PublicationListener>,
}

#[derive(Default)]
pub(in crate::session) struct Admissions {
    pub(in crate::session) tasks: tokio::task::JoinSet<Completed>,
    live: std::collections::HashMap<RequestId, InFlight>,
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

    // Only the exclusive center preparation and provisional generation
    // constrain completion. Token cache operations ran at message receipt.
    fn can_finish(&self, work: &Admission) -> bool {
        // These requests use an observation or an existing alias. Neither
        // competes for the direct stream's provisional generation.
        if matches!(
            work.event,
            MoqtSessionEvent::Discovery(_) | MoqtSessionEvent::SubscriptionUpdated { .. }
        ) {
            return true;
        }
        if self.preparing.is_some() {
            return false;
        }
        if self.selected.provisional
            && let Some(source) = self.selected.lease.upgrade()
            && (!matches!(&work.target, Target::Stream(id) if id == &source.key().stream_id)
                || !work.is_live())
        {
            return false;
        }
        true
    }

    pub(in crate::session) async fn next(&mut self) -> Result<Completed, tokio::task::JoinError> {
        if let Some(i) = self
            .waiting
            .iter()
            .position(|(_, work, ..)| self.can_finish(work))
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
            if let MoqtSessionEvent::RequestCancelled { request_id } = &event {
                for slot in &self.order {
                    if slot.id == *request_id || slot.parent == Some(*request_id) {
                        if let Some(task) = self.live.remove(&slot.id) {
                            task.handle.abort();
                        }
                        self.waiting.retain(|(id, ..)| *id != slot.id);
                        if self.preparing == Some(slot.id) {
                            self.preparing = None;
                        }
                    }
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
                update_parent(&event),
                Rejection::new(
                    RequestErrorCode::ExcessiveLoad,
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
            if !active(moqt, id, slot.parent) {
                if let Some(task) = self.live.remove(&id) {
                    task.handle.abort();
                }
                self.waiting.retain(|(other, ..)| *other != id);
                if self.preparing == Some(id) {
                    self.preparing = None;
                }
                continue;
            }
            if slot.event.is_none() {
                if self.live.contains_key(&id) {
                    self.order.push_back(slot);
                }
                continue;
            }
            if self.order.iter().any(|old| {
                slot.parent
                    .is_some_and(|parent| old.id == parent || old.parent == Some(parent))
            }) {
                self.order.push_back(slot);
                continue;
            }
            let event = slot.event.take().unwrap();
            let work = match bindings.prepare(event) {
                Ok(work) => work,
                Err(error) => {
                    bindings.reject(moqt, id, slot.parent, error);
                    continue;
                }
            };
            let auth = bindings.auth.clone();
            let task = self.tasks.spawn(async move {
                let result =
                    tokio::time::timeout(std::time::Duration::from_secs(5), work.evaluate(&auth))
                        .await
                        .unwrap_or_else(|error| {
                            Err(
                                Rejection::new(RequestErrorCode::Timeout, "admission timeout")
                                    .caused_by(
                                        error,
                                        frame!("moq.admission")
                                            .with_reason(reason!("moq.admission_timeout")),
                                    ),
                            )
                        });
                (id, work, result, Phase::Authorized)
            });
            self.live.insert(
                id,
                InFlight {
                    handle: task,
                    listener: None,
                },
            );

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
        let parent = update_parent(&work.event);
        if !self.live.contains_key(&id) || !active(moqt, id, parent) {
            self.live.remove(&id);
            return;
        }
        if !self.can_finish(&work) {
            self.waiting.push_back((id, work, result, prepared));
            return;
        }
        let pending = self.live.remove(&id).expect("active admission");
        let grant = match bindings.validate(&work, result) {
            Ok(grant) => grant,
            Err(error) => {
                bindings.reject(moqt, id, parent, error);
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
                } else if !matches!(work.event, MoqtSessionEvent::Discovery(_)) {
                    self.preparing = Some(id);
                }
                let center = bindings.center.clone();
                let listener = if let MoqtSessionEvent::Discovery(event) = &work.event {
                    match bindings
                        .discovery
                        .reserve(&center, event, &work.target.selector())
                    {
                        Ok(listener) => listener,
                        Err(error) => {
                            bindings.reject(
                                moqt,
                                id,
                                parent,
                                Rejection::subscription(error, "moq.observe"),
                            );
                            return;
                        }
                    }
                } else {
                    None
                };
                let playback = bindings.playback.clone();
                let timelines = bindings.timelines.clone();
                let current = bindings.bound.as_ref().map(|b| b.publication.clone());
                let handle = self.tasks.spawn(async move {
                    let step = work
                        .run_binding(binding, center, current, &grant, playback, timelines)
                        .await;
                    (id, work, Ok(grant), step)
                });
                self.live.insert(id, InFlight { handle, listener });
                return;
            }
            Ok(Next::Commit(resource)) => Ok(resource),
            Err(error) => Err(error),
        };

        let result = resource.and_then(|resource| match resource {
            Prepared::Observed(current) => {
                bindings.commit_discovery(moqt, work, grant, current, pending.listener)
            }
            other => bindings.commit(moqt, now, work, grant, other),
        });
        if bindings.bound.is_some() {
            self.selected.provisional = false;
        }
        if let Err(error) = result {
            bindings.reject(moqt, id, parent, error);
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
            Phase::Authorized if matches!(work.event, MoqtSessionEvent::Discovery(_)) => {
                // An update can change the visible set without changing its prefix.
                // Retarget before querying and invalidate the old waiter.
                return Ok(Next::Run(Binding::Register(None)));
            }
            Phase::Authorized if work.is_live() => {
                if bindings.is_egress_draining() {
                    None
                } else if let Some(source) = self.selected.lease.upgrade() {
                    Some(source)
                } else if let Some(held) = bindings
                    .bound
                    .as_ref()
                    .and_then(|b| bindings.retained_source(&b.publication))
                {
                    Some(held)
                } else if let Some(egress) = bindings.egress() {
                    egress
                        .live_source(&bindings.playback)
                        .map_err(|err| Rejection::subscription(err, "moq.retain_source"))?
                } else if bindings.bound.is_none()
                    && bindings.playback.is_mapped(work.target.stream()?)
                {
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
            if needs_source(request.filter()))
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
        timelines: Timelines,
    ) -> Phase {
        let deadline = self.meta.received_at + std::time::Duration::from_secs(5);
        let deadline = grant.expires_at.map_or(deadline, |t| t.min(deadline));
        let bind = async {
            // timeout_at polls the inner future once even if queued past its deadline.
            if tokio::time::Instant::now() >= deadline {
                return Err(Rejection::new(RequestErrorCode::Timeout, "binding timeout"));
            }
            match binding {
                Binding::Select => {
                    let source = playback
                        .acquire(self.target.stream()?, TrackSelection::Auto)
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
                    self.bind(center, current, grant, source, &playback, &timelines)
                        .await,
                )),
            }
        };
        match tokio::time::timeout_at(deadline, bind).await {
            Ok(Ok(phase)) => phase,
            Ok(Err(error)) => Phase::Bound(Err(error)),
            Err(error) => Phase::Bound(Err(Rejection::new(
                RequestErrorCode::Timeout,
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
        timelines: &Timelines,
    ) -> RequestResult<Prepared> {
        if matches!(self.event, MoqtSessionEvent::Discovery(_)) {
            return center
                .observe_publications(&self.target.selector(), MAX_DISCOVERY_CANDIDATES)
                .await
                .map(Prepared::Observed)
                .map_err(|error| {
                    if matches!(error, StreamCenterError::ObservationLimitExceeded) {
                        let code = if self.previous.is_some() {
                            // NAMESPACE_TOO_LARGE is illegal on REQUEST_UPDATE.
                            RequestErrorCode::ExcessiveLoad
                        } else {
                            RequestErrorCode::NamespaceTooLarge
                        };
                        Rejection::new(code, "too many discovery candidates")
                            .center(error, "moq.observe")
                    } else {
                        Rejection::subscription(error, "moq.observe")
                    }
                });
        }
        let stream = self.target.stream()?;
        let endpoint = EndpointInfo::new(self.meta.session_id.clone(), self.meta.peer_addr);
        if matches!(self.scope, TokenScope::Publish(_)) {
            let publication = center
                .publish(PublishRequest {
                    endpoint,
                    attributes: grant.attributes.clone(),
                    ..PublishRequest::new(PublishProtocol::MoQ, stream.clone())
                })
                .await
                .map_err(|error| {
                    // The incumbent may still be draining. Only this conflict
                    // gets the transient retry interval (§§9.4.1, 12.3).
                    let code = match error {
                        StreamCenterError::DuplicateStream(_) => RequestErrorCode::Unavailable,
                        _ => RequestErrorCode::InternalError,
                    };
                    Rejection::new(code, "publication failed").center(error, "moq.publish")
                })?;
            return Ok(Prepared::Published(Box::new(publication)));
        }
        if matches!(self.event, MoqtSessionEvent::TrackStatusRequested { .. }) {
            let description = center
                .describe(stream)
                .await
                .map_err(|error| Rejection::subscription(error, "moq.describe"))?;
            if current.is_some_and(|key| key != description.key()) {
                return Err(source_changed());
            }
            return Ok(Prepared::Status(Box::new(description)));
        }
        let intent = play_intent(stream.clone());
        let pinned = current.or_else(|| source.as_ref().map(|lease| lease.key().clone()));
        let mut request = match pinned {
            Some(key) => SubscribeRequest::same_publication(PlayProtocol::MoQ, key, intent.options),
            None => SubscribeRequest::current(PlayProtocol::MoQ, intent.stream, intent.options),
        };
        request.endpoint = endpoint;
        request.attributes = grant.attributes.clone();
        let TokenScope::Play(namespace) = &self.scope else {
            unreachable!("only a playback request can register a subscription")
        };
        let timeline = register_reader(playback, &center, request, timelines, namespace).await?;
        Ok(Prepared::Subscribed(timeline, source))
    }
}

pub(super) async fn register_reader(
    playback: &Playback,
    center: &StreamCenterHandle,
    request: SubscribeRequest,
    timelines: &Timelines,
    namespace: &TrackNamespace,
) -> RequestResult<Timeline> {
    let subscription = playback
        .register(center, request)
        .await
        .map_err(|err| Rejection::subscription(err, "moq.subscribe"))?;
    timelines
        .attach(subscription, namespace)
        .await
        .map_err(|err| Rejection::subscription(err, "moq.initial_snapshot"))
}

pub(super) fn subscription_target(
    track: &FullTrackName,
    settings: SubscriptionSettings,
    parameters: Option<&[MessageParameter]>,
) -> RequestResult<(TokenScope, MoqOperation, Option<MoqOperation>)> {
    let name = profile_name(track)?.to_owned();
    let filter = policy_filter(settings.filter)?;
    let fill = settings
        .fill(parameters)
        .map(|f| {
            Ok::<_, Rejection>(MoqOperation::Fill {
                track: name.clone(),
                filter: policy_filter(f.filter)?,
            })
        })
        .transpose()?;
    Ok::<_, Rejection>((
        TokenScope::Play(track.namespace.clone()),
        MoqOperation::Subscribe {
            track: name,
            filter,
        },
        fill,
    ))
}

impl SessionBindings {
    fn prepare(&self, event: MoqtSessionEvent) -> RequestResult<Admission> {
        let mut previous = None;
        let mut fill = None;
        let (scope, operation) = match &event {
            MoqtSessionEvent::Discovery(DiscoveryEvent::SubscribeNamespaceRequested {
                request,
                ..
            }) => (
                TokenScope::Play(request.namespace_prefix.clone()),
                MoqOperation::SubscribeNamespace,
            ),
            MoqtSessionEvent::Discovery(DiscoveryEvent::SubscribeTracksRequested {
                request,
                ..
            }) => (
                TokenScope::Play(request.namespace_prefix.clone()),
                MoqOperation::SubscribeTracks,
            ),
            MoqtSessionEvent::Discovery(DiscoveryEvent::DiscoveryUpdated {
                request_id,
                update,
            }) => {
                let parent = self.discovery.get(*request_id)?;
                previous = Some(UpdateParent::Discovery(parent.grant.clone()));
                let prefix = update
                    .parameters
                    .iter()
                    .find_map(|p| match p {
                        MessageParameter::TrackNamespacePrefix(prefix) => Some(prefix),
                        _ => None,
                    })
                    .unwrap_or(&parent.namespace);
                (TokenScope::Play(prefix.clone()), parent.operation())
            }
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
                let (scope, target, extra) = subscription_target(
                    &request.track,
                    SubscriptionSettings::new(request),
                    request.fill_parameters(),
                )?;
                fill = extra;
                (scope, target)
            }
            MoqtSessionEvent::SubscriptionUpdated { request_id, update } => {
                let missing = || {
                    Rejection::new(
                        RequestErrorCode::DoesNotExist,
                        "subscription no longer active",
                    )
                };
                let egress = self.egress_for(*request_id).ok_or_else(missing)?;
                let (track, settings) = egress.settings(*request_id).ok_or_else(missing)?;
                let (scope, target, extra) =
                    subscription_target(track, settings.updated(update), update.fill_parameters())?;
                previous = Some(UpdateParent::Subscription {
                    track: track.clone(),
                    publication: egress.timeline.publication().clone(),
                    grant: egress.grant.clone(),
                });
                fill = extra;
                (scope, target)
            }
            MoqtSessionEvent::FetchRequested { request, .. } => {
                if request.filter().is_relative() {
                    return Err(Rejection::new(
                        RequestErrorCode::InvalidRange,
                        "relative standalone FETCH",
                    ));
                }
                (
                    TokenScope::Play(request.track.namespace.clone()),
                    MoqOperation::Fetch {
                        track: profile_name(&request.track)?.to_owned(),
                        filter: policy_filter(request.filter())?,
                    },
                )
            }
            MoqtSessionEvent::TrackStatusRequested { request, .. } => (
                TokenScope::Play(request.track.namespace.clone()),
                MoqOperation::TrackStatus {
                    track: profile_name(&request.track)?.to_owned(),
                },
            ),
            _ => unreachable!(),
        };
        let (namespace, code) = match &scope {
            TokenScope::Play(ns) => (ns, RequestErrorCode::DoesNotExist),
            TokenScope::Publish(ns) => (ns, RequestErrorCode::NotSupported),
        };
        let target = if matches!(event, MoqtSessionEvent::Discovery(_)) && namespace.0.len() < 3 {
            let invalid = || {
                Rejection::new(
                    RequestErrorCode::NotSupported,
                    "unsupported discovery prefix",
                )
            };
            let parts = namespace
                .0
                .iter()
                .map(|s| {
                    std::str::from_utf8(s)
                        .map(str::to_owned)
                        .map_err(|_| invalid())
                })
                .collect::<RequestResult<Vec<_>>>()?;
            Target::Prefix(MoqDiscoveryIntent::try_new(parts).map_err(|_| invalid())?)
        } else if matches!(
            event,
            MoqtSessionEvent::Discovery(_) | MoqtSessionEvent::SubscriptionUpdated { .. }
        ) {
            Target::Stream(Self::exact_stream(
                namespace,
                RequestErrorCode::NotSupported,
            )?)
        } else {
            Target::Stream(self.resolve_stream(namespace, code)?)
        };
        if self.is_egress_draining() && matches!(scope, TokenScope::Publish(_)) {
            return Err(Rejection::new(
                RequestErrorCode::GoingAway,
                "session is draining",
            ));
        }
        let (_, params) = request(&event).unwrap();
        let credential = credential(params)?;
        let mut meta = RequestMeta::new(
            AuthProtocol::Moq,
            Some(self.peer_addr),
            Some(self.session_id.clone()),
        );
        meta.moq = Some(MoqTarget {
            namespace: target.namespace(),
            operation,
        });
        Ok(Admission {
            event,
            target,
            meta,
            credential,
            scope,
            previous,
            fill,
        })
    }

    fn needs_binding(&self, work: &Admission) -> bool {
        if matches!(work.event, MoqtSessionEvent::SubscriptionUpdated { .. }) {
            return false;
        }
        match work.scope {
            TokenScope::Publish(_) => self.bound.is_none(),
            TokenScope::Play(_) => self.egress().is_none(),
        }
    }

    fn validate(&self, work: &Admission, result: RequestResult<Grant>) -> RequestResult<Grant> {
        let Admission { event, scope, .. } = work;
        if let MoqtSessionEvent::Discovery(event) = event {
            return self.discovery.validate(event, result?);
        }
        let existing = if let MoqtSessionEvent::SubscriptionUpdated { request_id, .. } = event {
            self.egress_for(*request_id).map(|e| &e.grant)
        } else {
            let (namespace, existing) = match scope {
                TokenScope::Publish(ns) => (ns, self.ingest().map(|i| &i.grant)),
                TokenScope::Play(ns) => (ns, self.egress().map(|e| &e.grant)),
            };
            self.resolve_stream(namespace, RequestErrorCode::NotSupported)?;
            existing
        };
        if self.is_egress_draining()
            && (matches!(scope, TokenScope::Publish(_)) || self.needs_binding(work))
        {
            return Err(Rejection::new(
                RequestErrorCode::GoingAway,
                "session is draining",
            ));
        }
        let denied = || Rejection::new(RequestErrorCode::Unauthorized, "unauthorized");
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
        match event {
            MoqtSessionEvent::SubscriptionUpdated { request_id, .. } => {
                let Some(UpdateParent::Subscription {
                    track,
                    publication,
                    grant,
                }) = &work.previous
                else {
                    return Err(denied());
                };
                if grant.is_expired()
                    || !self.egress_for(*request_id).is_some_and(|egress| {
                        egress.timeline.publication() == publication
                            && egress
                                .settings(*request_id)
                                .is_some_and(|(name, _)| name == track)
                    })
                {
                    return Err(denied());
                }
            }
            MoqtSessionEvent::SubscribeRequested { request, .. } => {
                standard_track(&request.track)?;
            }
            MoqtSessionEvent::TrackStatusRequested { request, .. } => {
                standard_track(&request.track)?;
            }
            MoqtSessionEvent::FetchRequested { request, .. } => {
                standard_track(&request.track)?;
            }
            _ => {}
        }
        Ok(grant)
    }
}

pub(in crate::session) fn policy_filter(
    filter: LocationFilter,
) -> RequestResult<MoqLocationFilter> {
    let pair = |loc: Location| (loc.group.0, loc.object.0);
    Ok(match filter {
        LocationFilter::None => MoqLocationFilter::None,
        LocationFilter::NextObject => MoqLocationFilter::NextObject,
        LocationFilter::RelativeStart { groups } => MoqLocationFilter::RelativeStart { groups },
        LocationFilter::AbsoluteStart { start } => {
            MoqLocationFilter::AbsoluteStart { start: pair(start) }
        }
        LocationFilter::AbsoluteGroupRange { start, end_group } if start.group <= end_group => {
            MoqLocationFilter::AbsoluteGroupRange {
                start: pair(start),
                end_group: end_group.0,
            }
        }
        LocationFilter::AbsoluteRange { start, end } if start <= end => {
            MoqLocationFilter::AbsoluteRange {
                start: pair(start),
                end: pair(end),
            }
        }
        _ => {
            return Err(Rejection::new(
                RequestErrorCode::InvalidRange,
                "inverted location range",
            ));
        }
    })
}

fn profile_name(track: &FullTrackName) -> RequestResult<&str> {
    track
        .name_str()
        .ok_or_else(|| Rejection::new(RequestErrorCode::DoesNotExist, "non-text track name"))
}

pub(super) fn standard_track(track: &FullTrackName) -> RequestResult<MoqStandardTrackKind> {
    MoqStandardTrackKind::from_track_name(profile_name(track)?)
        .ok_or_else(|| Rejection::new(RequestErrorCode::DoesNotExist, "unknown track"))
}

/// The server's admission service accepts one credential. The engine has
/// already applied each cache operation and expanded every reference, so
/// neither a retry nor a late asynchronous completion can change its value.
pub(in crate::session) fn credential(params: &[MessageParameter]) -> RequestResult<AuthCredential> {
    let invalid = || {
        Rejection::new(
            RequestErrorCode::MalformedAuthToken,
            "invalid authorization token",
        )
    };
    let mut credential = AuthCredential::None;
    for parameter in params {
        let MessageParameter::AuthorizationToken(token) = parameter else {
            continue;
        };
        let (token_type, value) = match token {
            AuthToken::UseValue {
                token_type,
                token_value,
            }
            | AuthToken::Register {
                token_type,
                token_value,
                ..
            } => (*token_type, token_value),
            AuthToken::Delete { .. } => continue,
            AuthToken::UseAlias { .. } => return Err(invalid()),
        };
        if !matches!(credential, AuthCredential::None) || value.is_empty() {
            return Err(invalid());
        }
        credential = AuthCredential::Moq {
            token_type,
            value: value.to_vec(),
        };
    }
    Ok(credential)
}

pub(super) fn play_intent(stream: StreamIdentifier) -> PlayIntent {
    // All tracks share a subscription seeded with the latest GOP. Per-track
    // filters and FETCH ranges are applied to the publication's shared objects.
    PlayIntent {
        stream,
        options: PlaybackOptions::default(),
    }
}
