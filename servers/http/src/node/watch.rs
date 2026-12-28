//! Subscribe first, then reconcile only the changes not already in the
//! sampled owner views. No global cursor or per-connection producer task.
use std::{collections::HashMap, convert::Infallible, sync::Arc, time::Duration};

use axum::{
    body::Body,
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
};
use futures::{StreamExt, stream};
use media_events::{MediaEvent, ServerState, StateRevision};
use stream_types::PublicationKey;
use tokio::{
    sync::broadcast::{Receiver, error::RecvError},
    time::{Instant, Interval, MissedTickBehavior, interval_at, timeout},
};
use uuid::Uuid;

use super::{
    NodeEndpoint, NodeError, NodeSnapshot, READ_TIMEOUT, WATCH_CAPACITY, json, snapshot::Format,
};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);

impl NodeEndpoint {
    pub(crate) async fn watch(self) -> Result<Response, NodeError> {
        let buffer = self.snapshots.reserve()?;
        let inbox = self
            .events
            .upgrade()
            .ok_or(NodeError::Unavailable)?
            .subscribe();
        let snapshot = self.snapshot().await?;
        let first = buffer.encode(&snapshot, Format::Event)?;
        let watch = Watch::start(self, inbox, &snapshot)?;
        let changes = stream::unfold(watch, |mut watch| async move {
            match watch.next().await {
                Ok(Some(change)) => Some((Ok::<_, Infallible>(change), watch)),
                Ok(None) => None,
                Err(error) => {
                    // Headers are committed. EOF invalidates the entire view,
                    // including any partial snapshot before the synced marker.
                    error.report();
                    None
                }
            }
        });
        let live = Sse::new(changes).keep_alive(KeepAlive::new().interval(Duration::from_secs(2)));
        Ok(live.into_response().map(|body| {
            Body::from_stream(stream::iter([Ok(first)]).chain(body.into_data_stream()))
        }))
    }
}

enum Phase {
    CatchingUp(usize),
    Live(Interval),
    Ended,
}

struct Watch {
    endpoint: NodeEndpoint,
    inbox: Receiver<Arc<MediaEvent>>,
    versions: Versions,
    phase: Phase,
}

// Receiver::len includes overwritten entries. Check at boundaries where
// we might emit a non-inbox event without first observing RecvError::Lagged.
fn pending(inbox: &Receiver<Arc<MediaEvent>>) -> Result<usize, NodeError> {
    let count = inbox.len();
    // Tokio rounds the requested capacity up to the next power of two.
    let lost = count.saturating_sub(WATCH_CAPACITY.next_power_of_two());
    if lost != 0 {
        return Err(NodeError::Gap(lost as u64));
    }
    if inbox.is_closed() {
        return Err(NodeError::Unavailable);
    }
    Ok(count)
}

impl Watch {
    fn start(
        endpoint: NodeEndpoint,
        inbox: Receiver<Arc<MediaEvent>>,
        snapshot: &NodeSnapshot,
    ) -> Result<Self, NodeError> {
        // Freeze a finite prefix. Waiting for an empty queue can starve
        // initial synchronization under continuous publishes.
        let pending = pending(&inbox)?;
        Ok(Self {
            endpoint,
            inbox,
            versions: Versions::from(snapshot),
            phase: Phase::CatchingUp(pending),
        })
    }

    async fn next(&mut self) -> Result<Option<Event>, NodeError> {
        loop {
            let received = match &mut self.phase {
                Phase::Ended => return Ok(None),
                Phase::CatchingUp(0) => {
                    // The peer may have stalled while reading the snapshot.
                    pending(&self.inbox)?;
                    let mut timer = interval_at(Instant::now() + SAMPLE_INTERVAL, SAMPLE_INTERVAL);
                    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
                    self.phase = Phase::Live(timer);
                    return Ok(Some(
                        Event::default()
                            .event(cluster_types::node::Event::SYNCED)
                            .data("{}"),
                    ));
                }
                Phase::CatchingUp(left) => {
                    *left -= 1;
                    self.inbox.recv().await
                }
                Phase::Live(timer) => tokio::select! {
                    change = self.inbox.recv() => change,
                    _ = timer.tick() => {
                        // A simultaneous sample must not turn a committed
                        // drain into EOF before the event can be delivered.
                        let state = self.endpoint.reader.server().ok_or(NodeError::Unavailable)?.state;
                        if state.value == ServerState::Ready {
                            let sample = timeout(READ_TIMEOUT, self.endpoint.reader.streams().capacity()).await??;
                            pending(&self.inbox)?;
                            return Ok(Some(Event::default().event("capacity").json_data(json::capacity(&sample))?));
                        }
                        pending(&self.inbox)?;
                        Ok(Arc::new(MediaEvent::Server(state)))
                    }
                },
            };
            let change = received.map_err(|error| match error {
                RecvError::Closed => NodeError::Unavailable,
                RecvError::Lagged(lost) => NodeError::Gap(lost),
            })?;
            if self.versions.accept(&change)? {
                if matches!(&*change, MediaEvent::Server(state) if state.value != ServerState::Ready)
                {
                    // No synced marker, capacity samples or media deltas can
                    // make this view schedulable after the host withdraws it.
                    self.phase = Phase::Ended;
                }
                let (name, data) = json::event(&change);
                return Ok(Some(Event::default().event(name).json_data(data)?));
            }
        }
    }
}

// Retain only the revision of each live identity. Updates can be visible in
// an owner snapshot just before the corresponding event reaches the inbox.
struct Versions {
    server: StateRevision,
    publications: StateRevision,
    sources: HashMap<PublicationKey, StateRevision>,
    relays: StateRevision,
    jobs: HashMap<String, (Uuid, StateRevision)>,
}

impl From<&NodeSnapshot> for Versions {
    fn from(snapshot: &NodeSnapshot) -> Self {
        let mut versions = Self {
            server: snapshot.server.state.revision,
            publications: snapshot.publications.revision,
            sources: snapshot
                .publications
                .value
                .iter()
                .map(|p| (p.key.clone(), p.source.revision))
                .collect(),
            relays: StateRevision::default(),
            jobs: HashMap::new(),
        };
        if let Some(relays) = &snapshot.relays {
            versions.relays = relays.revision;
            versions.jobs.extend(
                relays
                    .value
                    .iter()
                    .map(|j| (j.job.id.clone(), (j.job.revision, j.state.revision))),
            );
        }
        versions
    }
}

fn advance(current: &mut StateRevision, revision: StateRevision) -> Result<bool, NodeError> {
    if revision.0 == u64::MAX {
        return Err(NodeError::Saturated);
    }
    if revision <= *current {
        return Ok(false);
    }
    *current = revision;
    Ok(true)
}

impl Versions {
    fn accept(&mut self, event: &MediaEvent) -> Result<bool, NodeError> {
        use MediaEvent::*;
        match event {
            Published {
                catalog_revision,
                key,
                ..
            } => {
                if !advance(&mut self.publications, *catalog_revision)? {
                    return Ok(false);
                }
                self.sources.insert(key.clone(), StateRevision::default());
                Ok(true)
            }
            Closing {
                catalog_revision, ..
            } => advance(&mut self.publications, *catalog_revision),
            Unpublished {
                catalog_revision,
                key,
                ..
            } => {
                if !advance(&mut self.publications, *catalog_revision)? {
                    return Ok(false);
                }
                self.sources.remove(key);
                Ok(true)
            }
            TracksChanged {
                state_revision,
                key,
                ..
            }
            | Subscribed {
                state_revision,
                key,
                ..
            }
            | Unsubscribed {
                state_revision,
                key,
                ..
            } => match self.sources.get_mut(key) {
                Some(revision) => advance(revision, *state_revision),
                None => Ok(false),
            },
            RelayChanged {
                state_revision,
                job,
                ..
            } => {
                if let Some((incarnation, revision)) = self.jobs.get_mut(&job.id)
                    && *incarnation == job.revision
                {
                    return advance(revision, *state_revision);
                }
                // A delayed change from a removed or replaced job cannot
                // re-create the old generation, regardless of its revision.
                if !advance(&mut self.relays, job.admitted_at)? {
                    return Ok(false);
                }
                self.jobs
                    .insert(job.id.clone(), (job.revision, *state_revision));
                Ok(true)
            }
            RelayRemoved {
                catalog_revision,
                id,
                revision,
            } => {
                if !advance(&mut self.relays, *catalog_revision)? {
                    return Ok(false);
                }
                if self
                    .jobs
                    .get(id)
                    .is_some_and(|(current, _)| current == revision)
                {
                    self.jobs.remove(id);
                }
                Ok(true)
            }
            Server(state) => advance(&mut self.server, state.revision),
        }
    }
}

#[cfg(test)]
mod tests;
