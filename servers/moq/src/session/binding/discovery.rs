//! Exact, independently authorized namespace interests. A center notification
//! is only a wakeup. The session always commits a fresh generation snapshot.
use std::collections::HashMap;

use moq_formats::{
    primitives::{RequestId, TrackNamespace},
    transport::error_codes::RequestErrorCode,
};
use moq_proto::moqt_engine::{DiscoveryEvent, MoqtSessionEngine, MoqtSessionEvent, TokenScope};
use server_utils::auth::{Grant, RequestMeta};
use stream_center::{
    errors::StreamCenterResult, events::PublicationObservation, stream_center::StreamCenterHandle,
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

pub(super) struct AuthorizedInterest {
    pub(super) namespace: TrackNamespace,
    pub(super) grant: Grant,
    stream: StreamIdentifier,
    meta: RequestMeta,
}

struct Interest {
    scope: AuthorizedInterest,
    announced: Option<PublicationKey>,
    waiter: AbortHandle,
}

#[derive(Default)]
pub(in crate::session) struct Discovery {
    interests: HashMap<RequestId, Interest>,
    waiters: JoinSet<(RequestId, StreamCenterResult<Observation>)>,
}

pub(in crate::session) enum Change {
    Observed(Result<(Id, (RequestId, StreamCenterResult<Observation>)), JoinError>),
    Expired,
}

// Check the listener quota before accepting the request. The long-lived
// waiter re-arms and checks again, covering any handoff to the session.
pub(super) async fn observe(
    center: &StreamCenterHandle,
    stream: &StreamIdentifier,
) -> StreamCenterResult<Observation> {
    let _arrival = center.publication_arrival(stream)?;
    center.observe_publication(stream).await
}

async fn changed(
    center: StreamCenterHandle,
    stream: StreamIdentifier,
    previous: Option<PublicationKey>,
) -> StreamCenterResult<Observation> {
    loop {
        let arrival = center.publication_arrival(&stream)?;
        let current = center
            .observe_publication(&stream)
            .await?
            .filter(|p| p.lifetime.is_active());
        if current.as_ref().map(|p| &p.key) != previous.as_ref() {
            return Ok(current);
        }
        if let Some(source) = current {
            tokio::select! {
                _ = source.lifetime.released() => {}
                result = arrival => result?,
            }
        } else {
            arrival.await?;
        }
    }
}

impl Discovery {
    pub(super) fn is_empty(&self) -> bool {
        self.interests.is_empty()
    }

    pub(super) fn get(&self, id: RequestId) -> RequestResult<&AuthorizedInterest> {
        self.interests.get(&id).map(|i| &i.scope).ok_or_else(|| {
            Rejection::new(RequestErrorCode::DoesNotExist, "discovery no longer active")
        })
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

    pub(super) fn cancel(&mut self, id: RequestId) {
        if let Some(old) = self.interests.remove(&id) {
            old.waiter.abort();
        }
    }

    pub(in crate::session) async fn next(&mut self) -> Change {
        let expiry = self
            .interests
            .values()
            .filter_map(|i| i.scope.grant.expires_at)
            .min();
        tokio::select! {
            biased;
            _ = async { tokio::time::sleep_until(expiry.unwrap()).await }, if expiry.is_some() => Change::Expired,
            Some(result) = self.waiters.join_next_with_id(), if !self.waiters.is_empty() => Change::Observed(result),
            else => std::future::pending().await,
        }
    }

    pub(super) async fn shutdown(&mut self) {
        self.interests.clear();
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
        resource: Prepared,
    ) -> RequestResult<()> {
        let (MoqtSessionEvent::Discovery(event), TokenScope::Play(_), Prepared::Observed(current)) =
            (work.event, work.scope, resource)
        else {
            unreachable!("authorized observation")
        };
        // Decoded fields may share storage with a token-bearing frame.
        let namespace =
            TrackNamespace::from_yams_stream(work.stream.app(), work.stream.stream_name());
        let id = event.request_id();
        let accepted = match &event {
            DiscoveryEvent::SubscribeNamespaceRequested { .. } => moqt.accept_discovery(id),
            DiscoveryEvent::DiscoveryUpdated { update, .. } => {
                moqt.accept_discovery_update(id, update.request_id)
            }
            _ => unreachable!("not an inbound discovery request"),
        };
        if !accepted || !moqt.peer_request_active(id) {
            self.discovery.cancel(id);
            return Ok(());
        }
        let previous = self.discovery.interests.remove(&id).and_then(|old| {
            old.waiter.abort();
            // §9.5.2: OK implicitly withdraws names outside the new prefix.
            (old.scope.namespace == namespace)
                .then_some(old.announced)
                .flatten()
        });
        let scope = AuthorizedInterest {
            namespace,
            stream: work.stream,
            meta: work.meta,
            grant,
        };
        self.watch_namespace(moqt, id, scope, previous, current);
        Ok(())
    }

    pub(in crate::session) fn on_discovery(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        change: Change,
    ) {
        let (task, (id, result)) = match change {
            Change::Expired => {
                self.discovery.interests.retain(|id, state| {
                    if !state.scope.grant.is_expired() {
                        return true;
                    }
                    state.waiter.abort();
                    moqt.finish_discovery(*id);
                    false
                });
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
            .is_some_and(|i| i.waiter.id() == task)
        {
            return; // A cancellation or a freshly authorized update won.
        }
        let state = self.discovery.interests.remove(&id).unwrap();
        if !moqt.peer_request_active(id) || state.scope.grant.is_expired() {
            moqt.finish_discovery(id);
            return;
        }
        let Ok(current) = result else {
            moqt.finish_discovery(id);
            return;
        };
        let mut scope = state.scope;
        if current.is_some() {
            let Ok(fresh) = self.auth.reauthorize_moq_play(
                &scope.meta,
                &play_intent(scope.stream.clone()),
                &scope.grant,
            ) else {
                moqt.finish_discovery(id);
                return;
            };
            if fresh.subject != scope.grant.subject
                || fresh.attributes != scope.grant.attributes
                || fresh.is_expired()
            {
                moqt.finish_discovery(id);
                return;
            }
            restrict_expiry(&mut scope.grant, &fresh);
        }
        self.watch_namespace(moqt, id, scope, state.announced, current);
    }

    fn watch_namespace(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        id: RequestId,
        scope: AuthorizedInterest,
        previous: Option<PublicationKey>,
        current: Observation,
    ) {
        let announced = current.filter(|p| p.lifetime.is_active()).map(|p| p.key);
        if previous != announced {
            if previous.is_some() && !moqt.send_namespace_done(id, &scope.namespace) {
                moqt.finish_discovery(id);
                return;
            }
            if announced.is_some() && !moqt.send_namespace(id, &scope.namespace, vec![]) {
                moqt.finish_discovery(id);
                return;
            }
        }
        let next = changed(self.center.clone(), scope.stream.clone(), announced.clone());
        let waiter = self
            .discovery
            .waiters
            .spawn(async move { (id, next.await) });
        self.discovery.interests.insert(
            id,
            Interest {
                scope,
                announced,
                waiter,
            },
        );
    }
}
