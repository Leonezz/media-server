//! Independently authorized namespace prefix interests. A center notification
//! is only a wakeup. The session always commits a fresh generation snapshot.
mod offers;

use std::collections::{HashMap, HashSet};

use offers::{Offers, Progress, TrackInterest};

use moq_formats::{
    primitives::{RequestId, TrackNamespace},
    transport::error_codes::RequestErrorCode,
};
use moq_proto::moqt_engine::{DiscoveryEvent, MoqtSessionEngine, MoqtSessionEvent, TokenScope};
use server_utils::auth::{AdmissionService, Grant, MoqOperation, RequestMeta};
use stream_center::{
    errors::StreamCenterResult,
    events::{PrimaryCodecs, PublicationObservation, PublicationTracks},
    stream_center::{PublicationListener, PublicationSelector, StreamCenterHandle},
};
use stream_types::{PublicationKey, StreamIdentifier};
use tokio::task::{AbortHandle, Id, JoinError, JoinSet};
use yams_diagnostics::log_task_exit;

use super::{
    Admission, Rejection, RequestResult, SessionBindings,
    admission::{Target, play_intent},
    restrict_expiry,
};
use crate::session::MAX_NAMESPACE_REQUESTS;

// The wire engine caps outstanding announcements at 1024 per session. Limit
// both namespace and track discovery before copying or authorizing candidates.
pub(super) const MAX_DISCOVERY_CANDIDATES: usize = 32;
type Snapshot = Vec<PublicationObservation>;
type Watched = (RequestId, StreamCenterResult<Snapshot>);
type Candidates = HashMap<PublicationKey, Candidate>;

enum InterestKind {
    Namespaces,
    Tracks(Box<TrackInterest>),
}

pub(super) struct AuthorizedInterest {
    pub(super) namespace: TrackNamespace,
    pub(super) grant: Grant,
    target: Target,
    meta: RequestMeta,
}

impl AuthorizedInterest {
    pub(super) fn operation(&self) -> MoqOperation {
        self.meta
            .moq
            .as_ref()
            .expect("authorized discovery")
            .operation
            .clone()
    }

    fn renew(&mut self, auth: &AdmissionService) -> bool {
        if self.grant.is_expired() {
            return false;
        }
        let fresh = match &self.target {
            Target::Stream(id) => {
                auth.reauthorize_moq_play(&self.meta, &play_intent(id.clone()), &self.grant)
            }
            Target::Prefix(prefix) => {
                auth.reauthorize_moq_discovery(&self.meta, prefix, &self.grant)
            }
        };
        let Ok(fresh) = fresh else { return false };
        restrict_expiry(&mut self.grant, &fresh);
        !self.grant.is_expired()
    }

    fn candidate_grant(&self, auth: &AdmissionService, id: &StreamIdentifier) -> Option<Grant> {
        let grant = match &self.target {
            Target::Stream(stream) if stream == id => self.grant.clone(),
            Target::Stream(_) => return None,
            Target::Prefix(_) => auth
                .authorize_moq_candidate(&self.meta, &play_intent(id.clone()), &self.grant)
                .ok()?,
        };
        (!grant.is_expired()).then_some(grant)
    }
}

// Never use a parent's prefix as an exact PUBLISH target, or its grant to
// authorize a child. This is also the only set of names visible to the peer.
struct Candidate {
    source: PublicationObservation,
    namespace: TrackNamespace,
    meta: RequestMeta,
    grant: Grant,
}

impl Candidate {
    fn new(
        source: PublicationObservation,
        scope: &AuthorizedInterest,
        auth: &AdmissionService,
    ) -> Option<Self> {
        let id = &source.key.stream_id;
        let grant = scope.candidate_grant(auth, id)?;
        let namespace = TrackNamespace::from_yams_stream(id.app(), id.stream_name());
        let mut meta = scope.meta.clone();
        meta.moq.as_mut()?.namespace = Target::Stream(id.clone()).namespace();
        Some(Self {
            source,
            namespace,
            meta,
            grant,
        })
    }

    fn renew(&mut self, scope: &AuthorizedInterest, auth: &AdmissionService) -> bool {
        if self.grant.is_expired() || !self.source.lifetime.is_active() {
            return false;
        }
        let Some(fresh) = scope.candidate_grant(auth, &self.source.key.stream_id) else {
            return false;
        };
        restrict_expiry(&mut self.grant, &fresh);
        !self.grant.is_expired()
    }
}

struct Interest {
    scope: AuthorizedInterest,
    kind: InterestKind,
    candidates: Candidates,
    // A sibling's arrival must not renew an expired grant for the same source.
    revoked: HashSet<PublicationKey>,
    listener: PublicationListener,
    // No waiter during an authorized move. A result from the previous
    // task may already be queued when an update is accepted.
    waiter: Option<AbortHandle>,
}

impl Interest {
    fn history_fits(&self, current: &[PublicationObservation]) -> bool {
        match &self.kind {
            InterestKind::Namespaces => true,
            InterestKind::Tracks(tracks) => tracks.history_fits(current),
        }
    }

    fn deadline(&self) -> Option<tokio::time::Instant> {
        self.candidates
            .values()
            .filter_map(|s| s.grant.expires_at)
            .chain(self.scope.grant.expires_at)
            .min()
    }

    fn expire_candidates(
        &mut self,
        id: RequestId,
        moqt: &mut MoqtSessionEngine,
        offers: &mut Offers,
    ) -> bool {
        let mut ok = true;
        self.candidates.retain(|key, c| {
            if !c.grant.is_expired() {
                return true;
            }
            self.revoked.insert(key.clone());
            if matches!(self.kind, InterestKind::Namespaces) {
                ok &= moqt.send_namespace_done(id, &c.namespace);
            }
            false
        });
        if let InterestKind::Tracks(tracks) = &mut self.kind {
            tracks.retain_preparing(&self.candidates);
            offers.withdraw(moqt, id, Some(&self.candidates));
        }
        ok
    }
}

#[derive(Default)]
pub(in crate::session) struct Discovery {
    interests: HashMap<RequestId, Interest>,
    waiters: JoinSet<Watched>,
    offers: Offers,
}

pub(in crate::session) enum Change {
    Observed(Result<(Id, Watched), JoinError>),
    Offers(Progress),
    Expired,
}

// One supervised task per parent. Watch the whole selected set for membership
// changes, but never observe codec changes on streams the policy hid.
#[derive(Default)]
struct Watch {
    keys: HashSet<PublicationKey>,
    codecs: Vec<(PublicationTracks, PrimaryCodecs)>,
}

impl Watch {
    async fn tracks_changed(&self) {
        let mut changes: Vec<_> = self
            .codecs
            .iter()
            .map(|(tracks, codecs)| Box::pin(tracks.wait_for(|state| state.codecs != *codecs)))
            .collect();
        std::future::poll_fn(|cx| {
            if changes
                .iter_mut()
                .any(|change| change.as_mut().poll(cx).is_ready())
            {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await
    }

    async fn changed(
        self,
        center: StreamCenterHandle,
        selector: PublicationSelector,
        membership: impl Future<Output = StreamCenterResult<()>>,
    ) -> StreamCenterResult<Snapshot> {
        // Arm before reading the registry. Equality uses generation keys,
        // not the iteration order of the center's map.
        let current = center
            .observe_publications(&selector, MAX_DISCOVERY_CANDIDATES)
            .await?;
        if current.len() != self.keys.len() || current.iter().any(|p| !self.keys.contains(&p.key)) {
            return Ok(current);
        }
        tokio::select! {
            result = membership => result?,
            () = self.tracks_changed() => return Ok(current),
        }
        center
            .observe_publications(&selector, MAX_DISCOVERY_CANDIDATES)
            .await
    }
}

impl Discovery {
    pub(super) fn is_empty(&self) -> bool {
        self.interests.is_empty() && self.offers.is_empty()
    }

    pub(super) fn get(&self, id: RequestId) -> RequestResult<&AuthorizedInterest> {
        self.interests.get(&id).map(|i| &i.scope).ok_or_else(|| {
            Rejection::new(RequestErrorCode::DoesNotExist, "discovery no longer active")
        })
    }

    pub(super) fn reserve(
        &mut self,
        center: &StreamCenterHandle,
        event: &DiscoveryEvent,
        selector: &PublicationSelector,
    ) -> StreamCenterResult<Option<PublicationListener>> {
        let DiscoveryEvent::DiscoveryUpdated { request_id, .. } = event else {
            return center.publication_changes(selector).map(Some);
        };
        let interest = self
            .interests
            .get_mut(request_id)
            .expect("validated update");
        // A failed update ends this request. After retargeting, nothing may
        // commit an old wakeup while the replacement snapshot is pending.
        interest.listener.retarget_selector(selector)?;
        if let Some(waiter) = interest.waiter.take() {
            waiter.abort();
        }
        Ok(None)
    }

    pub(super) fn validate(
        &self,
        event: &DiscoveryEvent,
        mut grant: Grant,
    ) -> RequestResult<Grant> {
        if let DiscoveryEvent::DiscoveryUpdated { request_id, .. } = event {
            let old = &self.get(*request_id)?.grant;
            if old.subject != grant.subject || old.attributes != grant.attributes {
                return Err(Rejection::new(
                    RequestErrorCode::Unauthorized,
                    "discovery identity changed",
                ));
            }
            restrict_expiry(&mut grant, old);
        } else if self.interests.len() >= MAX_NAMESPACE_REQUESTS {
            return Err(Rejection::new(
                RequestErrorCode::ExcessiveLoad,
                "discovery capacity exhausted",
            ));
        }
        // Include aborted tasks whose completion has not yet been collected.
        if self.waiters.len() >= 2 * MAX_NAMESPACE_REQUESTS {
            return Err(Rejection::new(
                RequestErrorCode::ExcessiveLoad,
                "discovery waiters exhausted",
            ));
        }
        if grant.is_expired() {
            return Err(Rejection::new(
                RequestErrorCode::ExpiredAuthToken,
                "discovery authorization expired",
            ));
        }
        Ok(grant)
    }

    fn finish(&mut self, moqt: &mut MoqtSessionEngine, id: RequestId) {
        self.cancel(moqt, id);
        moqt.finish_discovery(id);
    }

    pub(super) fn cancel(&mut self, moqt: &mut MoqtSessionEngine, id: RequestId) {
        self.offers.withdraw(moqt, id, None);
        self.offers.cancel(id);
        if let Some(old) = self.interests.remove(&id)
            && let Some(waiter) = old.waiter
        {
            waiter.abort();
        }
    }

    pub(in crate::session) async fn next(&mut self) -> Change {
        let expiry = self
            .interests
            .values()
            .filter_map(Interest::deadline)
            .chain(self.offers.deadline())
            .min();
        tokio::select! {
            biased;
            _ = async { tokio::time::sleep_until(expiry.unwrap()).await }, if expiry.is_some() => Change::Expired,
            Some(result) = self.waiters.join_next_with_id(), if !self.waiters.is_empty() => Change::Observed(result),
            change = self.offers.next() => Change::Offers(change),
        }
    }

    pub(super) async fn shutdown(&mut self, session: &str) {
        self.interests.clear();
        self.offers.shutdown(session).await;
        self.waiters.abort_all();
        while let Some(result) = self.waiters.join_next().await {
            if let Err(error) = result
                && !error.is_cancelled()
            {
                log_task_exit!("moq.discovery", &error);
            }
        }
    }
}

impl SessionBindings {
    pub(super) fn commit_discovery(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        work: Admission,
        grant: Grant,
        current: Snapshot,
        listener: Option<PublicationListener>,
    ) -> RequestResult<()> {
        let (MoqtSessionEvent::Discovery(event), TokenScope::Play(_)) = (work.event, work.scope)
        else {
            unreachable!("authorized observation")
        };
        let id = event.request_id();
        let accepted = match &event {
            DiscoveryEvent::SubscribeNamespaceRequested { .. }
            | DiscoveryEvent::SubscribeTracksRequested { .. } => moqt.accept_discovery(id),
            DiscoveryEvent::DiscoveryUpdated { update, .. } => {
                // REQUEST_OK commits the new prefix and withdraws old names.
                // Check the retained history before committing that response.
                if !self.discovery.interests[&id].history_fits(&current) {
                    return Err(Rejection::new(
                        RequestErrorCode::ExcessiveLoad,
                        "track discovery history exhausted",
                    ));
                }
                moqt.accept_discovery_update(id, update.request_id)
            }
            _ => unreachable!("not an inbound discovery request"),
        };
        if !accepted || !moqt.peer_request_active(id) {
            self.discovery.cancel(moqt, id);
            return Ok(());
        }
        // Rebuild the canonical prefix. The input fields can share storage
        // with credentials on the original request stream.
        let namespace = TrackNamespace(
            work.target
                .namespace()
                .into_iter()
                .map(Into::into)
                .collect(),
        );
        let scope = AuthorizedInterest {
            namespace,
            target: work.target,
            meta: work.meta,
            grant,
        };
        let state = match event {
            DiscoveryEvent::DiscoveryUpdated { update, .. } => {
                let mut old = self
                    .discovery
                    .interests
                    .remove(&id)
                    .expect("validated discovery update");
                // §9.5.2: the OK itself withdrew only those names that no
                // longer match. The intersection still uses its earlier grant.
                old.candidates
                    .retain(|_, c| c.namespace.starts_with_prefix(&scope.namespace));
                if let InterestKind::Tracks(tracks) = &mut old.kind {
                    tracks.update(&scope, &update);
                }
                old.scope = scope;
                old
            }
            initial => {
                let kind = match initial {
                    DiscoveryEvent::SubscribeNamespaceRequested { .. } => InterestKind::Namespaces,
                    DiscoveryEvent::SubscribeTracksRequested { request, .. } => {
                        InterestKind::Tracks(Box::new(TrackInterest::new(request, &scope)))
                    }
                    _ => unreachable!("not an inbound discovery request"),
                };
                Interest {
                    scope,
                    kind,
                    candidates: Candidates::new(),
                    revoked: HashSet::new(),
                    listener: listener.expect("reserved before registry lookup"),
                    waiter: None,
                }
            }
        };
        self.watch_interest(moqt, id, state, current);
        Ok(())
    }

    pub(in crate::session) fn on_discovery(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        change: Change,
    ) {
        let (task, (id, result)) = match change {
            Change::Offers(progress) => return self.on_progress(moqt, progress),
            Change::Expired => {
                let mut expired = Vec::new();
                for (&id, state) in &mut self.discovery.interests {
                    if state.scope.grant.is_expired()
                        || !state.expire_candidates(id, moqt, &mut self.discovery.offers)
                    {
                        expired.push(id);
                    }
                }
                for id in expired {
                    self.discovery.finish(moqt, id);
                }
                self.discovery.offers.expire(moqt);
                return;
            }
            Change::Observed(Err(error)) => {
                if !error.is_cancelled() {
                    log_task_exit!("moq.discovery", &error);
                    moqt.close_session("discovery task failed");
                }
                return;
            }
            Change::Observed(Ok(item)) => item,
        };
        if !self
            .discovery
            .interests
            .get(&id)
            .and_then(|i| i.waiter.as_ref())
            .is_some_and(|waiter| waiter.id() == task)
        {
            return; // A cancellation or a freshly authorized update won.
        }
        let mut state = self.discovery.interests.remove(&id).unwrap();
        let Ok(current) = result else {
            self.discovery.finish(moqt, id);
            return;
        };
        if !moqt.peer_request_active(id)
            || state.scope.grant.is_expired()
            || !state.history_fits(&current)
            || (!current.is_empty() && !state.scope.renew(&self.auth))
        {
            self.discovery.finish(moqt, id);
            return;
        }
        self.watch_interest(moqt, id, state, current);
    }

    fn watch_interest(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        id: RequestId,
        mut state: Interest,
        current: Snapshot,
    ) {
        let mut watch = Watch::default();
        let mut candidates = Candidates::new();
        for source in current
            .into_iter()
            .filter(|source| source.lifetime.is_active())
        {
            let key = &source.key;
            watch.keys.insert(key.clone());
            if state.revoked.contains(key) {
                continue;
            }
            let Some(mut member) = Candidate::new(source, &state.scope, &self.auth) else {
                continue;
            };
            let key = &member.source.key;
            if let Some(old) = state.candidates.get(key) {
                restrict_expiry(&mut member.grant, &old.grant);
                if member.grant.is_expired() {
                    state.revoked.insert(key.clone());
                    continue;
                }
            }
            if matches!(state.kind, InterestKind::Tracks(_))
                && !member.source.is_published_by(&self.session_id)
                && let Some(info) = member.source.tracks.current()
            {
                watch
                    .codecs
                    .push((member.source.tracks.clone(), info.codecs));
            }
            candidates.insert(key.clone(), member);
        }
        state.revoked.retain(|key| watch.keys.contains(key));
        let committed = match &mut state.kind {
            InterestKind::Namespaces => {
                let old = &state.candidates;
                // On a same-name restart, always withdraw the old generation
                // before announcing the replacement on this request stream.
                old.iter().all(|(key, item)| {
                    candidates.contains_key(key) || moqt.send_namespace_done(id, &item.namespace)
                }) && candidates.iter().all(|(key, item)| {
                    old.contains_key(key) || moqt.send_namespace(id, &item.namespace, vec![])
                })
            }
            InterestKind::Tracks(tracks) => self.watch_tracks(moqt, tracks, &candidates),
        };
        if !committed {
            self.discovery.finish(moqt, id);
            return;
        }
        state.candidates = candidates;
        let next = watch.changed(
            self.center.clone(),
            state.scope.target.selector(),
            state.listener.notified(),
        );
        state.waiter = Some(
            self.discovery
                .waiters
                .spawn(async move { (id, next.await) }),
        );
        self.discovery.interests.insert(id, state);
    }
}
