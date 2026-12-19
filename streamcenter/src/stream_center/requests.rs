//! One FIFO per owner. Ordinary permits are held only while that owner has
//! work. A cleanup's quota outlives both the resource and its last queued command.
use std::{
    sync::{Arc, Weak},
    time::Duration,
};
use stream_types::StreamIdentifier;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::AbortHandle,
};

use super::{StreamCenterEvent, handle::Dispatch};
use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{
        IngressSender, LayerSelectionResult, PublicationId, PublicationKey, StreamDescription,
        SubscribeRequest, Subscription, SubscriptionId,
    },
};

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
    /// Descriptions include the complete selected decoder configuration.
    pub reply_bytes: usize,
    pub shutdown_timeout: Duration,
    pub request_timeout: Duration,
    pub gop_max_duration_ms: u64,
    pub gop_max_frames: usize,
    pub simulcast_gop_max_frames: usize,
    pub mix_queue_capacity: usize,
    pub mix_queue_pure_av_max_frames: usize,
    pub mix_queue_drain_timeout: Duration,
    pub mix_queue_av_sync_tolerance: Duration,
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
            request_timeout: Duration::from_secs(5),
            gop_max_duration_ms: 60_000,
            gop_max_frames: 8_000,
            simulcast_gop_max_frames: 4_000,
            mix_queue_capacity: 600,
            mix_queue_pure_av_max_frames: 50,
            mix_queue_drain_timeout: Duration::from_millis(500),
            mix_queue_av_sync_tolerance: Duration::from_millis(80),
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
            self.gop_max_frames,
            self.simulcast_gop_max_frames,
            self.mix_queue_capacity,
            self.mix_queue_pure_av_max_frames,
        ];
        let valid_duration =
            |d: Duration| !d.is_zero() && std::time::Instant::now().checked_add(d).is_some();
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
            || self.gop_max_duration_ms == 0
            || !valid_duration(self.shutdown_timeout)
            || !valid_duration(self.request_timeout)
            || !valid_duration(self.mix_queue_drain_timeout)
            || !valid_duration(self.mix_queue_av_sync_tolerance)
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
    pub(super) _global: OwnedSemaphorePermit,
    pub(super) _local: Option<OwnedSemaphorePermit>,
    pub(super) abort: AbortHandle,
}
impl CleanupTicket {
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
    Describe {
        preferred_layer: Option<String>,
        responder: oneshot::Sender<StreamCenterResult<(StreamDescription, OwnedSemaphorePermit)>>,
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
        if self.closing {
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
    pub(super) fn stop(&mut self, writer: Option<IngressSender>) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.lifetime.begin_close();
        self.cleanup(SourceCommand::Stop {
            writer,
            _ticket: self.ticket.clone(),
        });
    }
}
