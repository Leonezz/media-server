//! One FIFO per owner. Ordinary permits are held only while that owner has
//! work. A cleanup's quota outlives both the resource and its last queued command.
use media_events::{PublicationPhase, StateRevision, SubscriptionInfo};
use std::{
    sync::{Arc, Weak},
    time::Duration,
};
use stream_types::{PublicationId, PublicationKey, StreamIdentifier, SubscriptionId};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::AbortHandle,
};

use super::{
    StreamCenterEvent,
    handle::{Dispatch, StateReply},
};
use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{
        IngressSender, LayerSelectionResult, ResourceLifetime, StreamDescription, SubscribeRequest,
        Subscription,
    },
};

// A negotiated subscription or directory row can retain two 1 KiB
// name segments, 32 RIDs of up to 256 bytes and their track state.
pub(super) const TRACK_SNAPSHOT_BYTES: u32 = 24 * 1024;

pub(crate) type Charged<T> = (T, OwnedSemaphorePermit);

/// Charge variable replies before allocation. The permit travels inside the
/// oneshot, so an unread reply and a cancelled request release it identically.
pub(crate) fn charge_rows(
    pool: &Arc<Semaphore>,
    count: usize,
    width: usize,
) -> StreamCenterResult<OwnedSemaphorePermit> {
    let bytes = count
        .checked_mul(width)
        .ok_or(StreamCenterError::RequestTooLarge)?;
    charge_reply(pool, bytes)
}

pub(crate) fn charge_reply(
    pool: &Arc<Semaphore>,
    bytes: usize,
) -> StreamCenterResult<OwnedSemaphorePermit> {
    let bytes = u32::try_from(bytes).map_err(|_| StreamCenterError::RequestTooLarge)?;
    pool.clone()
        .try_acquire_many_owned(bytes)
        .map_err(|_| StreamCenterError::Busy)
}

#[derive(Clone, Copy, Debug)]
pub struct CenterLimits {
    pub center_requests: usize,
    pub source_requests: usize,
    pub subscriptions: usize,
    pub subscriptions_per_source: usize,
    pub publications: usize,
    pub outstanding_replies: usize,
    /// Variable payloads retained by commands across both FIFO levels.
    pub command_bytes: usize,
    /// Outstanding replies, including decoder configurations in descriptions
    /// and variable-length publication or subscription lists.
    pub reply_bytes: usize,
    pub shutdown_timeout: Duration,
}
impl Default for CenterLimits {
    fn default() -> Self {
        Self {
            center_requests: 256,
            source_requests: 64,
            subscriptions: 4096,
            subscriptions_per_source: 256,
            publications: 256,
            outstanding_replies: 4096,
            command_bytes: 64 * 1024 * 1024,
            reply_bytes: 128 * 1024 * 1024,
            shutdown_timeout: Duration::from_secs(10),
        }
    }
}
impl CenterLimits {
    pub(super) fn validate(self) -> StreamCenterResult<()> {
        let counts = [
            self.center_requests,
            self.source_requests,
            self.subscriptions,
            self.subscriptions_per_source,
            self.publications,
            self.outstanding_replies,
            self.command_bytes,
            self.reply_bytes,
        ];
        let total = self
            .publications
            .checked_mul(
                self.source_requests
                    .checked_add(self.subscriptions_per_source)
                    .and_then(|v| v.checked_add(1))
                    .ok_or(StreamCenterError::InvalidLimits)?,
            )
            .and_then(|total| total.checked_add(self.center_requests))
            .and_then(|total| total.checked_add(self.subscriptions))
            .and_then(|total| total.checked_add(self.publications));
        if counts.contains(&0)
            || self.shutdown_timeout.is_zero()
            || std::time::Instant::now()
                .checked_add(self.shutdown_timeout)
                .is_none()
            || counts.iter().any(|n| *n > Semaphore::MAX_PERMITS)
            || self.command_bytes.checked_add(self.reply_bytes).is_none()
            || total.is_none_or(|n| {
                n > Semaphore::MAX_PERMITS
                    || n.checked_mul(size_of::<CenterCommand>().max(size_of::<SourceCommand>()))
                        .is_none()
            })
        {
            return Err(StreamCenterError::InvalidLimits);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct CleanupTicket {
    _global: OwnedSemaphorePermit,
    _local: Option<OwnedSemaphorePermit>,
    pub(super) abort: AbortHandle,
    pub(crate) lifetime: ResourceLifetime,
    // Fields drop in declaration order. Wake close() only after both permits.
    _released: tokio_util::sync::DropGuard,
}
impl CleanupTicket {
    pub(super) fn new(
        global: OwnedSemaphorePermit,
        local: Option<OwnedSemaphorePermit>,
        abort: AbortHandle,
    ) -> Self {
        let (lifetime, released) = ResourceLifetime::pending();
        Self {
            _global: global,
            _local: local,
            abort,
            lifetime,
            _released: released,
        }
    }

    pub(super) fn invariant_failed(
        &self,
        queue: &'static str,
        publication_id: PublicationId,
        subscribe_id: Option<SubscriptionId>,
    ) {
        tracing::error!(
            operation = "stream.cleanup",
            code = "stream.cleanup_queue_full",
            queue,
            cleanup = if subscribe_id.is_some() { "unsubscribe" } else { "stop" },
            publication_id = %publication_id,
            subscribe_id = subscribe_id.map(tracing::field::display),
            task_id = %self.abort.id(),
            "Reserved cleanup slot unavailable, aborting source"
        );
        self.abort.abort();
    }
}

#[derive(Debug)]
pub(crate) enum Cleanup {
    Stop(PublicationKey, IngressSender),
    Unsubscribe(PublicationKey, SubscriptionId),
}
#[derive(Debug)]
pub(crate) struct CommandQuota {
    pub(super) _slot: OwnedSemaphorePermit,
    pub(super) bytes: OwnedSemaphorePermit,
}

#[derive(Debug)]
pub(crate) enum CenterCommand {
    Request(Box<StreamCenterEvent>, CommandQuota),
    Cleanup(Cleanup, Arc<CleanupTicket>),
}
#[derive(Debug)]
pub(crate) struct NewSubscription {
    pub request: SubscribeRequest,
    pub center: Weak<Dispatch>,
    pub ticket: Arc<CleanupTicket>,
    pub responder: oneshot::Sender<StreamCenterResult<Subscription>>,
}
#[derive(Debug)]
pub(crate) enum SourceCommand {
    Stop {
        writer: Option<IngressSender>,
        _ticket: Arc<CleanupTicket>,
    },
    Unsubscribe {
        id: SubscriptionId,
        _ticket: Arc<CleanupTicket>,
    },
    Subscriptions {
        responder: StateReply<Vec<SubscriptionInfo>>,
        _permit: CommandQuota,
    },
    Describe {
        preferred_layer: Option<String>,
        responder: oneshot::Sender<StreamCenterResult<Charged<StreamDescription>>>,
        _permit: CommandQuota,
    },
    Subscribe {
        pending: Box<NewSubscription>,
        _permit: CommandQuota,
    },
    Validate {
        subscribe_id: SubscriptionId,
        audio: bool,
        video: bool,
        responder: oneshot::Sender<StreamCenterResult<()>>,
        _permit: CommandQuota,
    },
    SelectLayer {
        subscribe_id: SubscriptionId,
        target_layer: Option<String>,
        responder: oneshot::Sender<StreamCenterResult<LayerSelectionResult>>,
        _permit: CommandQuota,
    },
}

pub(super) fn acquire(pool: &Arc<Semaphore>) -> StreamCenterResult<OwnedSemaphorePermit> {
    pool.clone()
        .try_acquire_owned()
        .map_err(|_| StreamCenterError::Busy)
}

impl super::StreamSourceHandles {
    pub(super) fn reserve(
        &self,
        id: &StreamIdentifier,
    ) -> StreamCenterResult<(mpsc::Permit<'_, SourceCommand>, OwnedSemaphorePermit)> {
        if self.phase == PublicationPhase::Closing {
            return Err(StreamCenterError::StreamNotFound(id.clone()));
        }
        let quota = acquire(&self.ordinary)?;
        let slot = self.signal_sender.try_reserve().map_err(|e| match e {
            mpsc::error::TrySendError::Closed(_) => StreamCenterError::StreamNotFound(id.clone()),
            mpsc::error::TrySendError::Full(_) => StreamCenterError::Busy,
        })?;
        Ok((slot, quota))
    }
    pub(super) fn cleanup(&self, command: SourceCommand) {
        if let Err(mpsc::error::TrySendError::Full(command)) = self.signal_sender.try_send(command)
        {
            // Only Stop and Unsubscribe use reserved slots. Ordinary commands use reserve().
            let subscribe_id = match &command {
                SourceCommand::Unsubscribe { id, .. } => Some(*id),
                _ => None,
            };
            self.ticket
                .invariant_failed("source", self.publication_id, subscribe_id);
        }
    }
    pub(super) fn stop(
        &mut self,
        writer: Option<IngressSender>,
        events: &media_event_dispatch::Reporter,
        catalog_revision: &mut StateRevision,
        key: &PublicationKey,
    ) {
        if self.phase == PublicationPhase::Closing {
            return;
        }
        self.phase = PublicationPhase::Closing;
        self.ticket.lifetime.begin_close();
        events.commit(catalog_revision).closing(key);
        self.cleanup(SourceCommand::Stop {
            writer,
            _ticket: self.ticket.clone(),
        });
    }
}
