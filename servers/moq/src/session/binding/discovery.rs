//! Exact, independently authorized namespace interests. A center notification
//! is only a wakeup. The session always commits a fresh generation snapshot.
mod offers;

use std::collections::HashMap;

use offers::{Offers, Progress, TrackInterest};

use moq_formats::{
    primitives::{RequestId, TrackNamespace},
    transport::error_codes::RequestErrorCode,
};
use moq_proto::moqt_engine::{DiscoveryEvent, MoqtSessionEngine, MoqtSessionEvent, TokenScope};
use server_utils::auth::{AdmissionService, Grant, MoqOperation, RequestMeta};
use stream_center::{
    errors::StreamCenterResult,
    events::{PrimaryCodecs, PublicationObservation},
    stream_center::{PublicationListener, StreamCenterHandle},
};
use stream_types::{PublicationKey, StreamIdentifier};
use tokio::task::{AbortHandle, Id, JoinError, JoinSet};
use yams_diagnostics::log_task_exit;

use super::{
    Admission, Prepared, Rejection, RequestResult, SessionBindings, admission::play_intent,
    restrict_expiry,
};
use crate::session::MAX_NAMESPACE_REQUESTS;

type Observation = Option<PublicationObservation>;
type Watched = (RequestId, StreamCenterResult<Observation>);

enum InterestKind {
    Namespaces(Observation),
    Tracks(Box<TrackInterest>),
}

enum Watch {
    Namespace,
    Tracks(Option<PrimaryCodecs>),
}

pub(super) struct AuthorizedInterest {
    pub(super) namespace: TrackNamespace,
    pub(super) grant: Grant,
    stream: StreamIdentifier,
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
        let Ok(fresh) =
            auth.reauthorize_moq_play(&self.meta, &play_intent(self.stream.clone()), &self.grant)
        else {
            return false;
        };
        if fresh.subject != self.grant.subject
            || fresh.attributes != self.grant.attributes
            || fresh.is_expired()
        {
            return false;
        }
        restrict_expiry(&mut self.grant, &fresh);
        true
    }
}

struct Interest {
    scope: AuthorizedInterest,
    kind: InterestKind,
    listener: PublicationListener,
    // No waiter during an authorized move to a new name. A result from the
    // old task may already be queued when the application handles the update.
    waiter: Option<AbortHandle>,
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

// The owner has armed the listener before this future is scheduled. Recheck
// the registry to cover an arrival between admission and this handoff.
async fn changed(
    center: StreamCenterHandle,
    stream: StreamIdentifier,
    previous: Option<PublicationKey>,
    watch: Watch,
    arrival: impl Future<Output = StreamCenterResult<()>>,
) -> StreamCenterResult<Observation> {
    let current = center
        .observe_publication(&stream)
        .await?
        .filter(|p| p.lifetime.is_active());
    if current.as_ref().map(|p| &p.key) != previous.as_ref() {
        return Ok(current);
    }
    if let Some(source) = current {
        // PublicationTracks::wait_for takes a fresh snapshot before it
        // sleeps. A closed channel cannot subscribe to the replacement.
        let changed_tracks = async {
            if let Watch::Tracks(Some(codecs)) = &watch {
                source
                    .tracks
                    .wait_for(|state| state.codecs != *codecs)
                    .await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = source.lifetime.released() => {}
            result = arrival => result?,
            () = changed_tracks => return Ok(Some(source)),
        }
    } else {
        arrival.await?;
    }
    center.observe_publication(&stream).await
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
        stream: &StreamIdentifier,
    ) -> StreamCenterResult<Option<PublicationListener>> {
        let DiscoveryEvent::DiscoveryUpdated { request_id, .. } = event else {
            return center.publication_listener(stream).map(Some);
        };
        let interest = self
            .interests
            .get_mut(request_id)
            .expect("validated update");
        // A failed update ends this request. After retargeting, nothing may
        // commit an old wakeup while the replacement snapshot is pending.
        interest.listener.retarget(stream)?;
        if let Some(waiter) = interest.waiter.take() {
            waiter.abort();
        }
        Ok(None)
    }

    // Policy-only changes reuse the committed state. A second asynchronous
    // lookup could otherwise overwrite a more recent observation.
    pub(super) fn refresh(&self, id: RequestId, stream: &StreamIdentifier) -> Option<Prepared> {
        let interest = self.interests.get(&id)?;
        if &interest.scope.stream != stream {
            return None;
        }
        Some(Prepared::Observed(match &interest.kind {
            InterestKind::Namespaces(announced) => announced.clone(),
            InterestKind::Tracks(tracks) => tracks.current.clone(),
        }))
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
            .filter_map(|i| i.scope.grant.expires_at)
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
        current: Observation,
        mut listener: Option<PublicationListener>,
    ) -> RequestResult<()> {
        let (MoqtSessionEvent::Discovery(event), TokenScope::Play(_)) = (work.event, work.scope)
        else {
            unreachable!("authorized observation")
        };
        // Decoded fields may share storage with a token-bearing frame.
        let namespace =
            TrackNamespace::from_yams_stream(work.stream.app(), work.stream.stream_name());
        let id = event.request_id();
        let accepted = match &event {
            DiscoveryEvent::SubscribeNamespaceRequested { .. }
            | DiscoveryEvent::SubscribeTracksRequested { .. } => moqt.accept_discovery(id),
            DiscoveryEvent::DiscoveryUpdated { update, .. } => {
                moqt.accept_discovery_update(id, update.request_id)
            }
            _ => unreachable!("not an inbound discovery request"),
        };
        if !accepted || !moqt.peer_request_active(id) {
            self.discovery.cancel(moqt, id);
            return Ok(());
        }
        let scope = AuthorizedInterest {
            namespace,
            stream: work.stream,
            meta: work.meta,
            grant,
        };
        let kind = match event {
            DiscoveryEvent::SubscribeNamespaceRequested { .. } => InterestKind::Namespaces(None),
            DiscoveryEvent::SubscribeTracksRequested { request, .. } => {
                InterestKind::Tracks(Box::new(TrackInterest::new(request, &scope)))
            }
            DiscoveryEvent::DiscoveryUpdated { update, .. } => {
                let old = self
                    .discovery
                    .interests
                    .remove(&id)
                    .expect("validated discovery update");
                if let Some(waiter) = old.waiter {
                    waiter.abort();
                }
                listener = Some(old.listener);
                match old.kind {
                    // §9.5.2: OK implicitly withdraws names outside the new prefix.
                    InterestKind::Namespaces(announced) => InterestKind::Namespaces(
                        (old.scope.namespace == scope.namespace)
                            .then_some(announced)
                            .flatten(),
                    ),
                    InterestKind::Tracks(mut tracks) => {
                        tracks.update(&scope, &update);
                        InterestKind::Tracks(tracks)
                    }
                }
            }
            _ => unreachable!(),
        };
        self.watch_interest(
            moqt,
            id,
            scope,
            kind,
            current,
            listener.expect("reserved before registry lookup"),
        );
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
                let expired: Vec<_> = self
                    .discovery
                    .interests
                    .iter()
                    .filter_map(|(id, state)| state.scope.grant.is_expired().then_some(*id))
                    .collect();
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
            || (current.is_some() && !state.scope.renew(&self.auth))
        {
            self.discovery.finish(moqt, id);
            return;
        }
        self.watch_interest(moqt, id, state.scope, state.kind, current, state.listener);
    }

    fn watch_interest(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        id: RequestId,
        scope: AuthorizedInterest,
        mut kind: InterestKind,
        current: Observation,
        listener: PublicationListener,
    ) {
        let current = current.filter(|p| p.lifetime.is_active());
        let key = current.as_ref().map(|p| p.key.clone());
        let watch = match &mut kind {
            InterestKind::Namespaces(previous) => {
                if previous.as_ref().map(|p| &p.key) != key.as_ref() {
                    if (previous.is_some() && !moqt.send_namespace_done(id, &scope.namespace))
                        || (key.is_some() && !moqt.send_namespace(id, &scope.namespace, vec![]))
                    {
                        self.discovery.finish(moqt, id);
                        return;
                    }
                    *previous = current;
                }
                Watch::Namespace
            }
            InterestKind::Tracks(tracks) => {
                let codecs = current
                    .as_ref()
                    .and_then(|p| p.tracks.current())
                    .map(|s| s.codecs);
                if !self.watch_tracks(moqt, &scope, tracks, current) {
                    self.discovery.finish(moqt, id);
                    return;
                }
                Watch::Tracks(codecs)
            }
        };
        let next = changed(
            self.center.clone(),
            scope.stream.clone(),
            key,
            watch,
            listener.notified(),
        );
        let waiter = self
            .discovery
            .waiters
            .spawn(async move { (id, next.await) });
        self.discovery.interests.insert(
            id,
            Interest {
                scope,
                kind,
                listener,
                waiter: Some(waiter),
            },
        );
    }
}
