use media_event_dispatch::{Reporter, StateReader};
use media_events::{PublicationEnd, PublicationPhase, Publisher, SourceState, StateRevision};
use observability::ObservabilityHub;
use std::{
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
};
use stream_types::{LayerId, PublicationId, PublicationKey, StreamIdentifier};
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    task::{Id, JoinError, JoinSet},
};

use yams_diagnostics::{ContextError, ResultExt, frame, log_failure, reason};

mod arrivals;
pub(crate) mod handle;
mod requests;
mod state;

use arrivals::MembershipChange;
pub use arrivals::PublicationSelector;
pub use state::StreamCenterReader;

pub(crate) use handle::{Dispatch, StreamCenterEvent, request};
pub use handle::{PublicationListener, StreamCenterHandle};
pub use requests::CenterLimits;
use requests::{CenterCommand, CommandQuota, acquire};
pub(crate) use requests::{
    Charged, Cleanup, CleanupTicket, NewSubscription, SourceCommand, charge_reply, charge_rows,
};

use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{IngressSender, Publication, PublicationTracks, PublishRequest, PublisherSession},
    obs::StreamCenterObs,
    stream_source::StreamSource,
};

// Separate history and delivery pools preserve admission for publishers.
const MEDIA_POOL_BYTES: usize = 1024 * 1024 * 1024;

#[derive(Debug)]
struct StreamSourceHandles {
    signal_sender: mpsc::Sender<SourceCommand>,
    ordinary: Arc<Semaphore>,
    subscriptions: Arc<Semaphore>,
    task_id: Id,
    phase: PublicationPhase,
    publisher: Publisher,
    publisher_session: Option<PublisherSession>,
    started_at: std::time::SystemTime,
    state: StateReader<SourceState>,
    publication_id: PublicationId,
    tracks: PublicationTracks,
    ticket: Arc<CleanupTicket>,
    obs: StreamCenterObs,
}

#[derive(Debug)]
pub struct StreamCenter {
    streams: HashMap<StreamIdentifier, StreamSourceHandles>,
    catalog_revision: StateRevision,
    event_receiver: mpsc::Receiver<CenterCommand>,
    event_sender: Arc<Dispatch>,
    limits: CenterLimits,
    subscriptions: Arc<Semaphore>,
    publications: Arc<Semaphore>,
    media: crate::delivery::MediaPools,
    reply_bytes: Arc<Semaphore>,
    obs_hub: ObservabilityHub,
    events: Reporter,
    sources: JoinSet<StreamCenterResult<()>>,
    /// A panic or abort must be attributable even when the task returns nothing.
    source_keys: HashMap<Id, PublicationKey>,
}

// The owner of shutdown reports the first failure. Only report additional
// failures here, and keep joining until every publication has been released.
fn record_drain_failure(outcome: &mut StreamCenterResult<()>, error: StreamCenterError) {
    if outcome.is_ok() {
        *outcome = Err(error);
    } else {
        log_failure!(
            WARN,
            "stream.drain",
            &error,
            error.reason(),
            "Additional source drain failure"
        );
    }
}

impl StreamCenter {
    pub fn new() -> Self {
        Self::with_observability(ObservabilityHub::noop())
    }
    pub fn with_observability(obs_hub: ObservabilityHub) -> Self {
        Self::with_limits(obs_hub, CenterLimits::default()).expect("valid default limits")
    }
    pub fn with_limits(
        obs_hub: ObservabilityHub,
        limits: CenterLimits,
    ) -> StreamCenterResult<Self> {
        limits.validate()?;
        let (tx, event_receiver) =
            mpsc::channel(limits.center_requests + limits.subscriptions + limits.publications);
        let reply_bytes = Arc::new(Semaphore::new(limits.reply_bytes));
        Ok(Self {
            streams: HashMap::new(),
            catalog_revision: StateRevision::default(),
            event_receiver,
            event_sender: Arc::new(Dispatch::Registry {
                tx,
                arrivals: Arc::new(arrivals::Arrivals::new(limits)),
                ordinary: Arc::new(Semaphore::new(limits.center_requests)),
                replies: Arc::new(Semaphore::new(limits.outstanding_replies)),
                command_bytes: Arc::new(Semaphore::new(limits.command_bytes)),
                reply_bytes: reply_bytes.clone(),
            }),
            limits,
            reply_bytes,
            subscriptions: Arc::new(Semaphore::new(limits.subscriptions)),
            publications: Arc::new(Semaphore::new(limits.publications)),
            media: crate::delivery::MediaPools::new(MEDIA_POOL_BYTES),
            obs_hub,
            events: Reporter::default(),
            sources: JoinSet::new(),
            source_keys: HashMap::new(),
        })
    }
    /// Install the host's event routes before starting the registry.
    #[must_use]
    pub fn with_media_events(mut self, events: Reporter) -> Self {
        self.events = events;
        self
    }

    pub fn handle(&self) -> StreamCenterHandle {
        StreamCenterHandle(self.event_sender.clone())
    }
    pub async fn run(&mut self) -> StreamCenterResult<()> {
        self.run_until(std::future::pending()).await
    }
    pub async fn run_until(&mut self, stop: impl Future<Output = ()>) -> StreamCenterResult<()> {
        tokio::pin!(stop);
        loop {
            tokio::select! {
                biased;
                _=&mut stop=>break,
                Some(result) = self.sources.join_next_with_id(), if !self.sources.is_empty() => {
                    let id = result.as_ref().map(|(id, _)| *id).unwrap_or_else(|e| e.id());
                    if let Err(error) = self.finish_source(result, false) {
                        log_failure!(
                            ERROR, "stream.source", &error, error.reason(), "Stream source failed",
                            task_id = tracing::field::display(id)
                        );
                    }
                }
                event=self.event_receiver.recv()=>match event{
                    None=>break,
                    Some(event)=>self.process_event(event),
                },
            }
        }
        self.shutdown().await
    }

    /// Close admission before draining accepted cleanups. All sources share one
    /// absolute deadline, even when an outstanding ingress permit stalls a drain.
    pub async fn shutdown(&mut self) -> StreamCenterResult<()> {
        let deadline = tokio::time::Instant::now() + self.limits.shutdown_timeout;
        self.event_receiver.close();
        while let Some(command) = self.event_receiver.recv().await {
            match command {
                CenterCommand::Request(command, _) => command.reject(StreamCenterError::Closed),
                cleanup => self.process_event(cleanup),
            }
        }
        for stream in self.streams.values_mut() {
            stream.stop(
                None,
                &self.events,
                &mut self.catalog_revision,
                &self.source_keys[&stream.task_id],
            );
        }
        let mut outcome = Ok(());
        while !self.sources.is_empty() {
            match tokio::time::timeout_at(deadline, self.sources.join_next_with_id()).await {
                Ok(Some(result)) => {
                    if let Err(error) = self.finish_source(result, true) {
                        record_drain_failure(&mut outcome, error);
                    }
                }
                Ok(None) => break,
                Err(elapsed) => {
                    let frame = frame!("stream.drain", remaining = self.sources.len())
                        .with_reason(reason!("stream.drain_timeout"));
                    record_drain_failure(
                        &mut outcome,
                        ContextError::with_frame(elapsed, frame)
                            .into_variant(StreamCenterError::DrainTimeout),
                    );
                    self.sources.abort_all();
                    while let Some(result) = self.sources.join_next_with_id().await {
                        // A source can finish independently just before the abort lands.
                        let aborted = matches!(&result, Err(e) if e.is_cancelled());
                        if let Err(error) = self.finish_source(result, true)
                            && !aborted
                        {
                            record_drain_failure(&mut outcome, error);
                        }
                    }
                }
            }
        }
        outcome
    }

    fn finish_source(
        &mut self,
        result: Result<(Id, StreamCenterResult<()>), JoinError>,
        shutdown: bool,
    ) -> StreamCenterResult<()> {
        let (id, outcome) = match result {
            Ok((id, result)) => (
                id,
                result.ctx(StreamCenterError::Source, |error| {
                    frame!("stream.source", shutdown).with_reason(error.reason())
                }),
            ),
            Err(error) => {
                let id = error.id();
                let reason = if error.is_cancelled() {
                    reason!("task.cancelled")
                } else {
                    reason!("task.panicked")
                };
                let frame = frame!("stream.join", shutdown).with_reason(reason);
                (
                    id,
                    Err(ContextError::with_frame(error, frame)
                        .into_variant(StreamCenterError::SourceTask)),
                )
            }
        };
        let Some(key) = self.source_keys.remove(&id) else {
            return outcome;
        };
        let Entry::Occupied(entry) = self.streams.entry(key.stream_id) else {
            return outcome;
        };
        if entry.get().publication_id != key.id || entry.get().task_id != id {
            return outcome;
        }
        let (stream_id, handles) = entry.remove_entry();
        let key = PublicationKey {
            stream_id,
            id: key.id,
        };
        let reason = if outcome.is_err() {
            PublicationEnd::SourceFailed
        } else if shutdown {
            PublicationEnd::Shutdown
        } else if handles.phase == PublicationPhase::Closing {
            PublicationEnd::Unpublished
        } else {
            PublicationEnd::SourceEnded
        };
        self.events
            .commit(&mut self.catalog_revision)
            .unpublished(&key, reason);
        handles.obs.close(match reason {
            PublicationEnd::SourceFailed => "source_failed",
            PublicationEnd::Shutdown => "shutdown",
            PublicationEnd::Unpublished => "unpublished",
            PublicationEnd::SourceEnded => "source_ended",
        });
        handles.ticket.lifetime.finish(outcome.is_ok());
        // Explicit Stop already withdrew this generation before draining.
        // EOF and abnormal exits can finish directly from Active.
        if handles.phase == PublicationPhase::Active {
            self.event_sender
                .publication_changed(&key.stream_id, MembershipChange::Withdrawn);
        }
        outcome
    }

    fn process_event(&mut self, command: CenterCommand) {
        match command {
            CenterCommand::Cleanup(cleanup, ticket) => {
                let key = match &cleanup {
                    Cleanup::Stop(key, _) | Cleanup::Unsubscribe(key, _) => key,
                };
                let Some(stream) = self
                    .streams
                    .get_mut(&key.stream_id)
                    .filter(|s| s.publication_id == key.id && s.phase == PublicationPhase::Active)
                else {
                    return;
                };
                match cleanup {
                    Cleanup::Stop(key, writer) => {
                        stream.stop(Some(writer), &self.events, &mut self.catalog_revision, &key);
                        self.event_sender
                            .publication_changed(&key.stream_id, MembershipChange::Withdrawn);
                    }
                    Cleanup::Unsubscribe(_, id) => stream.cleanup(SourceCommand::Unsubscribe {
                        id,
                        _ticket: ticket,
                    }),
                }
            }
            CenterCommand::Request(event, quota) => self.route(*event, quota.bytes),
        }
    }

    fn route(&mut self, event: StreamCenterEvent, bytes: tokio::sync::OwnedSemaphorePermit) {
        let (id, expected) = match event {
            StreamCenterEvent::Publish {
                trace,
                request,
                result_sender,
            } => {
                self.process_publish_event(request, trace, result_sender);
                return;
            }
            StreamCenterEvent::Publications { result_sender } => {
                if !result_sender.is_closed() {
                    let _ = result_sender.send(self.publications());
                }
                return;
            }
            StreamCenterEvent::Publication { key, result_sender } => {
                if !result_sender.is_closed() {
                    let _ = result_sender.send(self.publication(&key));
                }
                return;
            }
            StreamCenterEvent::Capacity { result_sender } => {
                let _ = result_sender.send(Ok(self.capacity()));
                return;
            }
            StreamCenterEvent::ObservePublication {
                stream_id,
                result_sender,
            } => {
                if !result_sender.is_closed() {
                    let _ = result_sender.send(Ok(self.current_publication(stream_id)));
                }
                return;
            }
            StreamCenterEvent::ObservePublications {
                selector,
                limit,
                result_sender,
            } => {
                if !result_sender.is_closed() {
                    let _ = result_sender.send(self.current_publications(&selector, limit));
                }
                return;
            }
            StreamCenterEvent::Describe { ref stream_id, .. } => (stream_id, None),
            StreamCenterEvent::Subscribe { ref request, .. } => (request.stream_id(), None),
            StreamCenterEvent::Subscriptions { ref key, .. }
            | StreamCenterEvent::SelectLayer { ref key, .. }
            | StreamCenterEvent::Validate { ref key, .. } => (&key.stream_id, Some(key.id)),
        };
        let Some(stream) = self.streams.get(id) else {
            let error = StreamCenterError::StreamNotFound(id.clone());
            event.reject(error);
            return;
        };
        if expected.is_some_and(|id| id != stream.publication_id) {
            event.reject(StreamCenterError::PublicationChanged);
            return;
        }
        let (slot, _slot) = match stream.reserve(id) {
            Ok(slot) => slot,
            Err(error) => {
                event.reject(error);
                return;
            }
        };
        let _permit = CommandQuota { _slot, bytes };
        let command = match event {
            StreamCenterEvent::Subscribe {
                request,
                result_sender,
            } => {
                if result_sender.is_closed() {
                    return;
                }
                let ticket = (|| {
                    Ok(CleanupTicket::new(
                        acquire(&self.subscriptions)?,
                        Some(acquire(&stream.subscriptions)?),
                        stream.ticket.abort.clone(),
                    ))
                })();
                let ticket = match ticket {
                    Ok(ticket) => Arc::new(ticket),
                    Err(error) => {
                        let _ = result_sender.send(Err(error));
                        return;
                    }
                };
                SourceCommand::Subscribe {
                    pending: Box::new(NewSubscription {
                        request,
                        center: Arc::downgrade(&self.event_sender),
                        ticket,
                        responder: result_sender,
                    }),
                    _permit,
                }
            }
            StreamCenterEvent::Describe {
                preferred_layer,
                result_sender,
                ..
            } => SourceCommand::Describe {
                preferred_layer,
                responder: result_sender,
                _permit,
            },
            StreamCenterEvent::SelectLayer {
                subscribe_id,
                target_layer,
                result_sender,
                ..
            } => SourceCommand::SelectLayer {
                subscribe_id,
                target_layer,
                responder: result_sender,
                _permit,
            },
            StreamCenterEvent::Validate {
                subscribe_id,
                audio,
                video,
                result_sender,
                ..
            } => SourceCommand::Validate {
                subscribe_id,
                audio,
                video,
                responder: result_sender,
                _permit,
            },
            StreamCenterEvent::Subscriptions { result_sender, .. } => {
                SourceCommand::Subscriptions {
                    responder: result_sender,
                    _permit,
                }
            }
            StreamCenterEvent::Publish { .. }
            | StreamCenterEvent::Publications { .. }
            | StreamCenterEvent::Publication { .. }
            | StreamCenterEvent::ObservePublication { .. }
            | StreamCenterEvent::ObservePublications { .. }
            | StreamCenterEvent::Capacity { .. } => unreachable!(),
        };
        slot.send(command);
    }

    fn process_publish_event(
        &mut self,
        request: PublishRequest,
        trace: observability::PublicationTrace,
        result_sender: oneshot::Sender<StreamCenterResult<Publication>>,
    ) {
        if result_sender.is_closed() {
            return;
        }
        let stream_id = request.stream_id.clone();
        if self.streams.contains_key(&stream_id) {
            let _ = result_sender.send(Err(StreamCenterError::DuplicateStream(stream_id)));
            return;
        }
        let mut declared = Vec::with_capacity(request.track_ids.simulcast_rids.len());
        for rid in &request.track_ids.simulcast_rids {
            let Ok(id) = rid.parse::<LayerId>() else {
                let _ = result_sender.send(Err(StreamCenterError::InvalidLayer(rid.clone())));
                return;
            };
            declared.push(id);
        }
        let Ok(quota) = acquire(&self.publications) else {
            let _ = result_sender.send(Err(StreamCenterError::Busy));
            return;
        };
        let (frames, frame_receiver) = IngressSender::channel();
        let data_hub = crate::events::DataChannelHub::new();
        let (signal_sender, signal_receiver) =
            mpsc::channel(self.limits.source_requests + self.limits.subscriptions_per_source + 1);
        let (publisher_control_sender, control) = mpsc::channel(64);
        let (obs, mut source_obs) = StreamCenterObs::register(
            &self.obs_hub,
            &stream_id,
            &request.protocol,
            &request.endpoint,
        );
        source_obs.publication_trace = trace;
        let publisher = (&request.protocol).into();
        let publisher_session = request
            .endpoint
            .session_id
            .as_deref()
            .map(|id| PublisherSession(id.into()));
        let mut source = StreamSource::new(
            request,
            declared,
            frame_receiver,
            data_hub.clone(),
            signal_receiver,
            publisher_control_sender,
            source_obs,
            self.events.clone(),
            self.media.clone(),
            self.reply_bytes.clone(),
        );
        let key = source.key().clone();
        let tracks = source.observe_tracks();
        let started_at = source.publish_start_time;
        let state = source.state_reader();
        let initial = state.snapshot();
        let abort = self.sources.spawn(async move { source.run().await });
        let task_id = abort.id();
        let ticket = Arc::new(CleanupTicket::new(quota, None, abort));
        self.source_keys.insert(task_id, key.clone());
        self.streams.insert(
            stream_id,
            StreamSourceHandles {
                signal_sender,
                subscriptions: Arc::new(Semaphore::new(self.limits.subscriptions_per_source)),
                ordinary: Arc::new(Semaphore::new(self.limits.source_requests)),
                task_id,
                phase: PublicationPhase::Active,
                publisher,
                publisher_session,
                started_at,
                state,
                publication_id: key.id,
                tracks: tracks.clone(),
                ticket: ticket.clone(),
                obs,
            },
        );
        self.events.commit(&mut self.catalog_revision).published(
            &key,
            publisher,
            started_at,
            &initial.value,
        );
        self.streams[&key.stream_id].obs.on_published(key.id);
        self.event_sender
            .publication_changed(&key.stream_id, MembershipChange::Published);
        let _ = result_sender.send(Ok(Publication {
            key,
            tracks,
            center: Arc::downgrade(&self.event_sender),
            frames,
            data_hub,
            control,
            lifetime: ticket.lifetime.clone(),
            ticket: Arc::downgrade(&ticket),
        }));
    }
}
impl Default for StreamCenter {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for StreamCenter {
    fn drop(&mut self) {
        for stream in self.streams.values() {
            stream.ticket.lifetime.disconnected();
        }
    }
}

#[cfg(test)]
mod tests;
