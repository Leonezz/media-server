//! MOQT §5.2. A write deadline ends at QUIC acceptance, while a
//! subgroup deadline survives local FIN until the FIN is acknowledged.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use moq_formats::transport::{
    error_codes::StreamResetErrorCode,
    kvp::ObjectPropertySummary,
    params::{MessageParameter, TrackPropertySummary},
};
use moq_quinn_proto::StreamId;

use super::{MAX_PENDING_STREAMS, MoqtSessionEngine, OutboundSubgroupKey};

/// Zero is an explicit choice of unlimited duration, not an absent override.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeliveryTimeouts {
    pub object: Duration,
    pub subgroup: Duration,
}

impl DeliveryTimeouts {
    pub fn from_track(properties: &TrackPropertySummary) -> Self {
        Self {
            object: properties.object_delivery_timeout.unwrap_or_default(),
            subgroup: properties.subgroup_delivery_timeout.unwrap_or_default(),
        }
    }

    pub fn with_first_object(self, properties: &ObjectPropertySummary) -> Self {
        Self {
            object: properties.object_delivery_timeout.unwrap_or(self.object),
            subgroup: properties
                .subgroup_delivery_timeout
                .unwrap_or(self.subgroup),
        }
    }

    pub fn updated(mut self, params: &[MessageParameter]) -> Self {
        for param in params {
            match param {
                MessageParameter::ObjectDeliveryTimeout(value) => self.object = *value,
                MessageParameter::SubgroupDeliveryTimeout(value) => self.subgroup = *value,
                _ => {}
            }
        }
        self
    }

    pub fn limited_by(self, other: Self) -> Self {
        Self {
            object: smaller(self.object, other.object),
            subgroup: smaller(self.subgroup, other.subgroup),
        }
    }

    pub fn object_deadline(self, header: Instant, datagram: bool) -> Option<Instant> {
        let limit = if datagram {
            smaller(self.object, self.subgroup)
        } else {
            self.object
        };
        deadline(header, limit)
    }

    pub fn subgroup_deadline(self, fin: Instant) -> Option<Instant> {
        deadline(fin, self.subgroup)
    }
}

fn smaller(a: Duration, b: Duration) -> Duration {
    if a.is_zero() || b.is_zero() {
        a.max(b)
    } else {
        a.min(b)
    }
}

fn deadline(start: Instant, limit: Duration) -> Option<Instant> {
    if limit.is_zero() {
        None
    } else {
        start.checked_add(limit)
    }
}

/// Independent cutoffs for the same downstream object. Cache freshness
/// constrains the first accepted record byte (§10.3). Delivery timeout
/// constrains the last (§5.2). Datagram submission is atomic.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ForwardingDeadlines {
    pub start_by: Option<Instant>,
    pub finish_by: Option<Instant>,
}

impl ForwardingDeadlines {
    pub(super) fn earliest(self) -> Option<Instant> {
        self.start_by.into_iter().chain(self.finish_by).min()
    }
}

/// Offsets are MOQT bytes, excluding the WebTransport stream prefix. QUIC
/// only accepts a contiguous prefix, even when the driver batches records.
#[derive(Debug, Default)]
pub(super) struct StreamDeadlines {
    queued: u64,
    accepted: u64,
    prefix: usize,
    writes: VecDeque<(u64, Instant)>,
    pub(super) fin: Option<Instant>,
}

impl StreamDeadlines {
    pub(super) fn queue(
        &mut self,
        header: usize,
        bytes: usize,
        deadlines: ForwardingDeadlines,
    ) -> bool {
        debug_assert!(header < bytes);
        let first = self.queued.saturating_add(header as u64).saturating_add(1);
        self.queued = self.queued.saturating_add(bytes as u64);
        self.until(first, deadlines.start_by) && self.until(self.queued, deadlines.finish_by)
    }

    pub(super) fn start_record(&mut self, offset: usize, expires: Option<Instant>) -> bool {
        self.until(offset as u64 + 1, expires)
    }

    fn until(&mut self, end: u64, expires: Option<Instant>) -> bool {
        if let Some(at) = expires {
            // A later object with a shorter deadline subsumes all earlier,
            // less restrictive entries. Expiry always resets the whole stream.
            while self.writes.back().is_some_and(|&(_, prior)| prior >= at) {
                self.writes.pop_back();
            }
            if self.writes.len() >= MAX_PENDING_STREAMS {
                return false;
            }
            self.writes.push_back((end, at));
        }
        true
    }

    pub(super) fn set_prefix(&mut self, bytes: usize) {
        self.prefix = bytes;
    }

    pub(super) fn written(&mut self, bytes: usize) {
        let skip = bytes.min(self.prefix);
        self.prefix -= skip;
        self.accepted = self.accepted.saturating_add((bytes - skip) as u64);
        while self
            .writes
            .front()
            .is_some_and(|&(end, _)| end <= self.accepted)
        {
            self.writes.pop_front();
        }
    }

    pub(super) fn next(&self) -> Option<Instant> {
        self.writes
            .front()
            .map(|&(_, at)| at)
            .into_iter()
            .chain(self.fin)
            .min()
    }
}

impl MoqtSessionEngine {
    fn clocks(&mut self, id: StreamId) -> Option<&mut StreamDeadlines> {
        let key = self.uni_stream_to_subgroup.get(&id)?;
        Some(&mut self.outbound_subgroups.get_mut(key)?.deadlines)
    }

    pub(crate) fn set_subgroup_prefix(&mut self, id: StreamId, bytes: usize) {
        if let Some(clocks) = self.clocks(id) {
            clocks.set_prefix(bytes);
        }
    }

    pub(crate) fn accepted_subgroup_bytes(&mut self, id: StreamId, bytes: usize) {
        if let Some(clocks) = self.clocks(id) {
            clocks.written(bytes);
        }
    }

    pub(crate) fn subgroup_fin_deadline(&mut self, id: StreamId) -> Option<Instant> {
        self.clocks(id)?.fin
    }

    /// Called before a blocked stream is retried. A cancellation or RESET
    /// may also have retired this ID before the next action pump.
    pub(crate) fn writable_subgroup(&mut self, id: StreamId, now: Instant) -> bool {
        self.clocks(id)
            .is_some_and(|clocks| clocks.next().is_none_or(|at| at > now))
    }

    pub(super) fn expire_forwarding(&mut self) {
        self.expire_fetches();
        let expired: Vec<_> = self
            .outbound_subgroups
            .iter()
            .filter_map(|(&key, stream)| {
                stream
                    .deadlines
                    .next()
                    .is_some_and(|deadline| deadline <= self.now)
                    .then_some(key)
            })
            .collect();
        for key in expired {
            self.interrupt_forwarding(key, StreamResetErrorCode::DeliveryTimeout);
        }
    }

    pub(super) fn interrupt_forwarding(
        &mut self,
        key: OutboundSubgroupKey,
        code: StreamResetErrorCode,
    ) {
        let ended = self
            .outbound_subgroups
            .get(&key)
            .is_some_and(|s| s.finished);
        self.reset_subgroup_stream(key, code);
        if !ended {
            self.suppress_subgroup(key);
        }
    }
}
