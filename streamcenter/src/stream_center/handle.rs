use super::arrivals::{MembershipChange, PublicationSelector, Trigger};
use super::requests::{
    CenterCommand, Charged, Cleanup, CleanupTicket, CommandQuota, TRACK_SNAPSHOT_BYTES, acquire,
};
use media_events::{PublicationInfo, StreamCapacity, SubscriptionInfo, Versioned};
use std::sync::Arc;
use stream_types::{MAX_STREAM_SEGMENT_BYTES, PublicationKey, StreamIdentifier, SubscriptionId};
use tokio::sync::{Semaphore, mpsc, oneshot};

use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{
        LayerSelectionResult, Publication, PublicationObservation, PublishRequest,
        StreamDescription, SubscribeRequest, Subscription,
    },
};

type Reply<T> = oneshot::Sender<StreamCenterResult<T>>;
pub(super) type StateReply<T> = Reply<Charged<Versioned<T>>>;

#[derive(Debug)]
pub enum StreamCenterEvent {
    Publications {
        result_sender: StateReply<Vec<PublicationInfo>>,
    },
    Publication {
        key: PublicationKey,
        result_sender: StateReply<PublicationInfo>,
    },
    Subscriptions {
        key: PublicationKey,
        result_sender: StateReply<Vec<SubscriptionInfo>>,
    },
    Capacity {
        result_sender: Reply<StreamCapacity>,
    },
    Publish {
        trace: observability::PublicationTrace,
        request: PublishRequest,
        result_sender: Reply<Publication>,
    },
    Subscribe {
        request: SubscribeRequest,
        result_sender: Reply<Subscription>,
    },
    ObservePublication {
        stream_id: StreamIdentifier,
        result_sender: Reply<Option<PublicationObservation>>,
    },
    ObservePublications {
        selector: PublicationSelector,
        limit: usize,
        result_sender: Reply<Charged<Vec<PublicationObservation>>>,
    },
    Describe {
        stream_id: StreamIdentifier,
        preferred_layer: Option<String>,
        result_sender: Reply<Charged<StreamDescription>>,
    },
    SelectLayer {
        key: PublicationKey,
        subscribe_id: SubscriptionId,
        target_layer: Option<String>,
        result_sender: Reply<LayerSelectionResult>,
    },
    Validate {
        key: PublicationKey,
        subscribe_id: SubscriptionId,
        audio: bool,
        video: bool,
        result_sender: Reply<()>,
    },
}

impl StreamCenterEvent {
    pub(super) fn reject(self, error: StreamCenterError) {
        match self {
            Self::Publications { result_sender, .. } => {
                let _ = result_sender.send(Err(error));
            }
            Self::Publication { result_sender, .. } => {
                let _ = result_sender.send(Err(error));
            }
            Self::Subscriptions { result_sender, .. } => {
                let _ = result_sender.send(Err(error));
            }
            Self::Capacity { result_sender, .. } => {
                let _ = result_sender.send(Err(error));
            }
            Self::Publish { result_sender, .. } => {
                let _ = result_sender.send(Err(error));
            }
            Self::Subscribe { result_sender, .. } => {
                let _ = result_sender.send(Err(error));
            }
            Self::ObservePublication { result_sender, .. } => {
                let _ = result_sender.send(Err(error));
            }
            Self::ObservePublications { result_sender, .. } => {
                let _ = result_sender.send(Err(error));
            }
            Self::Describe { result_sender, .. } => {
                let _ = result_sender.send(Err(error));
            }
            Self::SelectLayer { result_sender, .. } => {
                let _ = result_sender.send(Err(error));
            }
            Self::Validate { result_sender, .. } => {
                let _ = result_sender.send(Err(error));
            }
        }
    }

    // Conservative size classes after the field bounds below. A Publish
    // carries up to 64 msid pairs and 32 RIDs. A negotiated Subscribe may
    // retain the snapshot of all 32 layers. Cleanup never takes this quota.
    fn command_bytes(&self) -> u32 {
        match self {
            Self::Publish { .. } => 64 * 1024,
            Self::Subscribe { request, .. }
                if matches!(
                    request.condition,
                    crate::events::SubscribeCondition::Negotiated(..)
                ) =>
            {
                TRACK_SNAPSHOT_BYTES
            }
            _ => 4 * 1024,
        }
    }

    fn reply_bytes(&self) -> u32 {
        match self {
            // Owners charge variable-size descriptions and lists before cloning.
            Self::Subscribe { .. } | Self::SelectLayer { .. } => TRACK_SNAPSHOT_BYTES,
            _ => 4 * 1024,
        }
    }

    fn bounded(&self) -> bool {
        let valid_id = StreamCenterHandle::accepts_identifier;
        let valid_text = |id: &Option<String>| id.as_ref().is_none_or(|s| s.len() <= 256);
        match self {
            Self::Publish { request, .. } => {
                let ids = &request.track_ids;
                valid_id(&request.stream_id)
                    && valid_text(&request.endpoint.session_id)
                    && !matches!(&request.protocol,crate::stream_source::PublishProtocol::Custom(name) if name.len()>256)
                    && ids.simulcast_rids.len() <= 32
                    && ids
                        .simulcast_rids
                        .iter()
                        .all(|s| !s.is_empty() && s.len() <= 256)
                    && ids.video_msids.len() <= 32
                    && ids.audio_msids.len() <= 32
                    && ids
                        .video_msids
                        .iter()
                        .chain(&ids.audio_msids)
                        .all(|(id, track)| id.len() <= 256 && valid_text(track))
            }
            Self::Subscribe { request, .. } => {
                valid_id(request.stream_id())
                    && match &request.condition {
                        crate::events::SubscribeCondition::Negotiated(plan, _) => plan.bounded(),
                        _ => true,
                    }
                    && valid_text(&request.endpoint.session_id)
                    && !matches!(&request.protocol,crate::stream_source::PlayProtocol::Custom(name) if name.len()>256)
            }
            Self::ObservePublication { stream_id, .. } => valid_id(stream_id),
            Self::ObservePublications { selector, .. } => selector.bounded(),
            Self::Describe {
                stream_id,
                preferred_layer,
                ..
            } => valid_id(stream_id) && valid_text(preferred_layer),
            Self::SelectLayer {
                key, target_layer, ..
            } => valid_id(&key.stream_id) && valid_text(target_layer),
            Self::Publications { .. } | Self::Capacity { .. } => true,
            Self::Publication { key, .. }
            | Self::Subscriptions { key, .. }
            | Self::Validate { key, .. } => valid_id(&key.stream_id),
        }
    }
}
#[derive(Debug)]
pub(crate) enum Dispatch {
    Registry {
        tx: mpsc::Sender<CenterCommand>,
        arrivals: Arc<super::arrivals::Arrivals>,
        ordinary: Arc<Semaphore>,
        replies: Arc<Semaphore>,
        command_bytes: Arc<Semaphore>,
        reply_bytes: Arc<Semaphore>,
    },
    #[cfg(feature = "test-support")]
    Proxy(mpsc::Sender<StreamCenterEvent>),
}

impl Dispatch {
    pub(super) fn publication_changed(&self, id: &StreamIdentifier, change: MembershipChange) {
        match self {
            Self::Registry { arrivals, .. } => arrivals.notify(id, change),
            #[cfg(feature = "test-support")]
            Self::Proxy(_) => {}
        }
    }

    fn submit(&self, event: StreamCenterEvent) -> StreamCenterResult<()> {
        if !event.bounded() {
            return Err(StreamCenterError::RequestTooLarge);
        }
        match self {
            Self::Registry {
                tx,
                ordinary,
                command_bytes,
                ..
            } => {
                let quota = CommandQuota {
                    _slot: acquire(ordinary)?,
                    bytes: command_bytes
                        .clone()
                        .try_acquire_many_owned(event.command_bytes())
                        .map_err(|_| StreamCenterError::Busy)?,
                };
                tx.try_send(CenterCommand::Request(Box::new(event), quota))
                    .map_err(|e| match e {
                        mpsc::error::TrySendError::Full(_) => StreamCenterError::Busy,
                        mpsc::error::TrySendError::Closed(_) => StreamCenterError::Closed,
                    })
            }
            #[cfg(feature = "test-support")]
            Self::Proxy(tx) => tx.try_send(event).map_err(|_| StreamCenterError::Closed),
        }
    }
    pub(crate) fn cleanup(&self, cleanup: Cleanup, ticket: Arc<CleanupTicket>) {
        match self {
            Self::Registry { tx, .. } => {
                if let Err(mpsc::error::TrySendError::Full(CenterCommand::Cleanup(
                    cleanup,
                    ticket,
                ))) = tx.try_send(CenterCommand::Cleanup(cleanup, ticket))
                {
                    let (publication_id, subscribe_id) = match &cleanup {
                        Cleanup::Stop(key, _) => (key.id, None),
                        Cleanup::Unsubscribe(key, id) => (key.id, Some(*id)),
                    };
                    ticket.invariant_failed("registry", publication_id, subscribe_id);
                }
            }
            #[cfg(feature = "test-support")]
            Self::Proxy(_) => unreachable!("test proxies only intercept ordinary requests"),
        }
    }
}

pub(crate) fn request<T: Send + 'static, F: FnOnce(Reply<T>) -> StreamCenterEvent>(
    tx: &Dispatch,
    command: F,
) -> StreamCenterResult<impl Future<Output = StreamCenterResult<T>> + Send + 'static + use<T, F>> {
    let (result_sender, rx) = oneshot::channel();
    let event = command(result_sender);
    let reply_quota = match tx {
        Dispatch::Registry {
            replies,
            reply_bytes,
            ..
        } => Some((
            acquire(replies)?,
            reply_bytes
                .clone()
                .try_acquire_many_owned(event.reply_bytes())
                .map_err(|_| StreamCenterError::Busy)?,
        )),
        #[cfg(feature = "test-support")]
        Dispatch::Proxy(_) => None,
    };
    tx.submit(event)?;
    Ok(async move {
        let _quota = reply_quota;
        rx.await.map_err(|_| StreamCenterError::Closed)?
    })
}

/// One local selector listener permit. A notification only signals that the
/// registry should be checked again. It never pins a source or a generation.
#[must_use = "dropping the listener releases its name and global quota"]
pub struct PublicationListener {
    interest: super::arrivals::Interest,
    tx: mpsc::Sender<CenterCommand>,
}

impl PublicationListener {
    /// Move to an arrival-only registration without reserving another global
    /// slot. Failure preserves the previous registration.
    pub fn retarget(&mut self, id: &StreamIdentifier) -> StreamCenterResult<()> {
        self.interest.retarget(Trigger::Arrival(id))
    }

    /// Watch arrivals and withdrawals under the new selector. Discard previous
    /// waiters after a successful move, then arm before reading the new set.
    /// Failure preserves the previous registration and its notification mode.
    pub fn retarget_selector(&mut self, selector: &PublicationSelector) -> StreamCenterResult<()> {
        self.interest.retarget(Trigger::Changes(selector))
    }

    /// Arm before reading the registry. A waiter owns no quota and may be
    /// replaced without a gap in registration. Keep the listener while waiting.
    pub fn notified(
        &self,
    ) -> impl Future<Output = StreamCenterResult<()>> + Send + 'static + use<> {
        let mut wake = self.interest.wake.clone();
        wake.mark_unchanged();
        let tx = self.tx.clone();
        async move {
            tokio::select! {
                _ = tx.closed() => Err(StreamCenterError::Closed),
                changed = wake.changed() => changed.map_err(|_| StreamCenterError::Closed),
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct StreamCenterHandle(pub(super) Arc<Dispatch>);

impl StreamCenterHandle {
    /// Validate the local command's identity budget before opening upstream I/O.
    pub fn accepts_identifier(id: &StreamIdentifier) -> bool {
        id.app().len() <= MAX_STREAM_SEGMENT_BYTES
            && id.stream_name().len() <= MAX_STREAM_SEGMENT_BYTES
    }

    #[tracing::instrument(
        target = "yams.span",
        name = "stream.publish",
        skip_all,
        fields(publication_id)
    )]
    pub async fn publish(&self, request_data: PublishRequest) -> StreamCenterResult<Publication> {
        let publication = request(&self.0, |result_sender| StreamCenterEvent::Publish {
            trace: observability::PublicationTrace::capture(),
            request: request_data,
            result_sender,
        })?
        .await?;
        tracing::Span::current()
            .record("publication_id", tracing::field::display(publication.id()));
        Ok(publication)
    }

    #[tracing::instrument(
        target = "yams.span",
        name = "stream.subscribe",
        skip_all,
        fields(publication_id)
    )]
    pub async fn subscribe(
        &self,
        request_data: SubscribeRequest,
    ) -> StreamCenterResult<Subscription> {
        let subscription = request(&self.0, |result_sender| StreamCenterEvent::Subscribe {
            request: request_data,
            result_sender,
        })?
        .await?;
        tracing::Span::current().record(
            "publication_id",
            tracing::field::display(subscription.publication().id),
        );
        subscription.publication_trace.link_current();
        Ok(subscription)
    }

    /// Wait without polling or retaining a command/reply permit while offline.
    /// Only a current-name subscription can follow a future publication.
    /// Cancellation interrupts idle waiting, never an already submitted claim.
    /// Return a committed subscription even if the caller must close it immediately.
    pub async fn subscribe_when_published(
        &self,
        request: SubscribeRequest,
        stop: &tokio_util::sync::CancellationToken,
    ) -> StreamCenterResult<Option<Subscription>> {
        if stop.is_cancelled() {
            return Ok(None);
        }
        let crate::events::SubscribeCondition::Current(id, _) = &request.condition else {
            return self.subscribe(request).await.map(Some);
        };
        if !Self::accepts_identifier(id) {
            return Err(StreamCenterError::RequestTooLarge);
        }
        let (tx, arrivals) = match self.0.as_ref() {
            Dispatch::Registry { tx, arrivals, .. } => (tx, arrivals),
            #[cfg(feature = "test-support")]
            Dispatch::Proxy(_) => return self.subscribe(request).await.map(Some),
        };
        let mut interest = arrivals.listen(Trigger::Arrival(id))?;
        loop {
            match self.subscribe(request.clone()).await {
                Err(StreamCenterError::StreamNotFound(_)) => {}
                // A terminating source may drop a queued Subscribe. Its reply
                // channel closed, but the registry can still publish a successor.
                Err(StreamCenterError::Closed) if !tx.is_closed() => {}
                result => return result.map(Some),
            }
            tokio::select! {
                biased;
                _ = stop.cancelled() => return Ok(None),
                _ = tx.closed() => return Err(StreamCenterError::Closed),
                changed = interest.wake.changed() => changed.map_err(|_| StreamCenterError::Closed)?,
            }
        }
    }

    /// Reserve a per-name wakeup across repeated observations and updates.
    /// Dropping the listener returns the slot even if a waiter is still queued.
    pub fn publication_listener(
        &self,
        id: &StreamIdentifier,
    ) -> StreamCenterResult<PublicationListener> {
        self.listen(Trigger::Arrival(id))
    }

    /// Reserve one bounded wakeup for both additions and withdrawals. Changes
    /// may coalesce. Arm [PublicationListener::notified] before reading the set.
    pub fn publication_changes(
        &self,
        selector: &PublicationSelector,
    ) -> StreamCenterResult<PublicationListener> {
        self.listen(Trigger::Changes(selector))
    }

    fn listen(&self, trigger: Trigger<'_>) -> StreamCenterResult<PublicationListener> {
        let (tx, arrivals) = match self.0.as_ref() {
            Dispatch::Registry { tx, arrivals, .. } => (tx, arrivals),
            #[cfg(feature = "test-support")]
            Dispatch::Proxy(_) => return Err(StreamCenterError::Closed),
        };
        Ok(PublicationListener {
            interest: arrivals.listen(trigger)?,
            tx: tx.clone(),
        })
    }

    /// Arm a one-shot, per-name wakeup synchronously, before checking the
    /// current publication. A wakeup is not a claim: recheck the identity.
    /// Dropping the future returns the listener slot, even before first poll.
    pub fn publication_arrival(
        &self,
        id: &StreamIdentifier,
    ) -> StreamCenterResult<impl Future<Output = StreamCenterResult<()>> + Send + 'static + use<>>
    {
        let listener = self.publication_listener(id)?;
        let arrival = listener.notified();
        Ok(async move {
            let _listener = listener;
            arrival.await
        })
    }

    /// Observe the active generation at the registry's FIFO position without
    /// subscribing, retaining media or opening a source. A missing or closing
    /// publication returns None. To wait for a successor without losing a
    /// racing publication, arm [Self::publication_arrival] before this lookup.
    pub async fn observe_publication(
        &self,
        stream_id: &StreamIdentifier,
    ) -> StreamCenterResult<Option<PublicationObservation>> {
        if !Self::accepts_identifier(stream_id) {
            return Err(StreamCenterError::RequestTooLarge);
        }
        request(&self.0, |result_sender| {
            StreamCenterEvent::ObservePublication {
                stream_id: stream_id.clone(),
                result_sender,
            }
        })?
        .await
    }

    /// Sample the active generations matching a selector at one registry FIFO
    /// position, in unspecified order. No partial result is returned when more
    /// than `limit` match. Arm [Self::publication_changes] before the read to
    /// observe subsequent membership changes, including same-name replacement.
    pub async fn observe_publications(
        &self,
        selector: &PublicationSelector,
        limit: usize,
    ) -> StreamCenterResult<Vec<PublicationObservation>> {
        if !selector.bounded() {
            return Err(StreamCenterError::RequestTooLarge);
        }
        request(&self.0, |result_sender| {
            StreamCenterEvent::ObservePublications {
                selector: selector.clone(),
                limit,
                result_sender,
            }
        })?
        .await
        .map(|(observations, _bytes)| observations)
    }

    pub async fn describe(
        &self,
        stream_id: &StreamIdentifier,
    ) -> StreamCenterResult<StreamDescription> {
        self.describe_layer(stream_id, None).await
    }

    /// Read the selected RID's configuration and revision from one source view.
    pub async fn describe_layer(
        &self,
        stream_id: &StreamIdentifier,
        preferred_layer: Option<&str>,
    ) -> StreamCenterResult<StreamDescription> {
        request(&self.0, |result_sender| StreamCenterEvent::Describe {
            stream_id: stream_id.clone(),
            preferred_layer: preferred_layer.map(str::to_owned),
            result_sender,
        })?
        .await
        .map(|(description, _bytes)| description)
    }
}

/// Controlled interleaving for protocol integration tests. Production callers
/// never need access to the registry's mailbox.
#[cfg(feature = "test-support")]
pub mod test_support {
    pub use super::StreamCenterEvent;
    use super::{StreamCenterHandle, StreamCenterResult, Subscription, mpsc};

    pub fn channel() -> (StreamCenterHandle, mpsc::Receiver<StreamCenterEvent>) {
        let (tx, rx) = mpsc::channel(128);
        (
            StreamCenterHandle(std::sync::Arc::new(super::Dispatch::Proxy(tx))),
            rx,
        )
    }

    pub fn forward(
        handle: &StreamCenterHandle,
        event: StreamCenterEvent,
    ) -> StreamCenterResult<()> {
        handle.0.submit(event)
    }

    pub fn override_center(sub: &mut Subscription, handle: &StreamCenterHandle) {
        sub.registration.center = std::sync::Arc::downgrade(&handle.0);
    }
}
