//! PUBLISH_DONE crosses independent QUIC streams. Count opens, not objects
//! or enqueued writes. Inbound state survives the response stream's FIN.
use std::{
    collections::{HashMap, VecDeque, hash_map::Entry},
    time::Duration,
};

use moq_formats::{
    primitives::RequestId,
    transport::{
        error_codes::{PublishDoneCode, SessionErrorCode},
        messages::{PublishDoneMessage, RequestStreamMessage},
    },
};
use moq_quinn_proto::StreamId;

use super::{MAX_PENDING_STREAMS, MoqtSessionEngine, Phase, Role};
use crate::moqt_engine::{
    MoqtSessionEvent, MoqtTransportAction, OutboundSubgroupKey, OutboundUniContext,
};

// §9.9 bounds how long we retain a completed request for unobserved streams.
// §5.2 object/subgroup delivery limits govern the sender, never this wait.
const MISSING_STREAM_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum StreamKey {
    Subgroup(OutboundSubgroupKey),
    Fill(RequestId),
}

impl StreamKey {
    fn from_context(context: &OutboundUniContext) -> Option<Self> {
        match *context {
            OutboundUniContext::Control => None,
            OutboundUniContext::Subgroup { key, .. } => Some(Self::Subgroup(key)),
            OutboundUniContext::Fetch { request_id, .. } => Some(Self::Fill(request_id)),
        }
    }
}

/// The driver can still own a cancelled open when a replacement with the
/// same key is handed off. Its callbacks consume those opens in FIFO order.
/// The usual single-open case needs no separate heap allocation.
#[derive(Debug)]
struct PendingOpens {
    first: RequestId,
    replacements: VecDeque<RequestId>,
}

/// A pending QUIC open can be withdrawn without ever contributing to Stream Count.
#[derive(Debug, Default)]
pub(in crate::moqt_engine) struct OutboundDelivery {
    opening: HashMap<StreamKey, PendingOpens>,
    active: HashMap<StreamId, RequestId>,
}

impl OutboundDelivery {
    fn take_open(&mut self, context: &OutboundUniContext) -> Option<RequestId> {
        let Entry::Occupied(mut entry) = self.opening.entry(StreamKey::from_context(context)?)
        else {
            return None;
        };
        let pending = entry.get_mut();
        let owner = pending.first;
        if let Some(next) = pending.replacements.pop_front() {
            pending.first = next;
        } else {
            entry.remove();
        }
        Some(owner)
    }
}

impl MoqtSessionEngine {
    fn stream_owner(&self, key: StreamKey) -> Option<RequestId> {
        match key {
            StreamKey::Fill(id) => self.outbound_fetches.get(&id)?.subscription,
            StreamKey::Subgroup(key) => self.egress_owner(key.track_alias),
        }
    }

    pub(in crate::moqt_engine) fn account_stream_opens(&mut self) {
        for action in &self.pending_actions {
            if let MoqtTransportAction::OpenUniDataStream { context, .. } = action
                && let Some(key) = StreamKey::from_context(context)
                && let Some(id) = self.stream_owner(key)
            {
                match self.delivery.opening.entry(key) {
                    Entry::Vacant(entry) => {
                        entry.insert(PendingOpens {
                            first: id,
                            replacements: VecDeque::new(),
                        });
                    }
                    Entry::Occupied(mut entry) => {
                        let queue = &mut entry.get_mut().replacements;
                        if queue.len() >= MAX_PENDING_STREAMS - 1 {
                            return self.fail_session(
                                SessionErrorCode::InternalError,
                                "pending stream replacement capacity exhausted",
                            );
                        }
                        queue.push_back(id);
                    }
                }
            }
        }
    }

    pub(crate) fn abandon_pending_stream(&mut self, context: &OutboundUniContext) {
        if let Some(id) = self.delivery.take_open(context) {
            self.send_done_if_drained(id);
        }
    }

    pub(crate) fn note_outbound_stream(&mut self, context: &OutboundUniContext, sid: StreamId) {
        if let Some(id) = self.delivery.take_open(context)
            && let Some(sub) = self.subscriptions.get_mut(&id)
        {
            self.delivery.active.insert(sid, id);
            sub.seen = sub.seen.saturating_add(1);
        }
    }

    pub(crate) fn end_outbound_stream(&mut self, sid: StreamId) {
        if let Some(id) = self.delivery.active.remove(&sid) {
            self.send_done_if_drained(id);
        }
    }

    /// Close this publisher's subgroups before sending the required terminal
    /// message. Other tracks, even in the same group, keep their own lifetime.
    pub fn finish_subscription(&mut self, id: RequestId, code: PublishDoneCode) {
        let Some(sub) = self.subscriptions.get_mut(&id) else {
            return;
        };
        let Phase::Active(alias) = sub.phase else {
            return;
        };
        if sub.role != Role::Publisher {
            return;
        }
        sub.phase = Phase::Finishing(alias, code);
        self.stopped_subgroups.retain(|k| k.track_alias != alias);
        // An asynchronous upstream FETCH can still be outstanding when
        // the publisher ends. Account for its abort before PUBLISH_DONE.
        self.abort_pending_fills(id);
        let groups: Vec<_> = self
            .outbound_subgroups
            .keys()
            .filter(|key| key.track_alias == alias)
            .copied()
            .collect();
        for key in groups {
            self.finish_subgroup_stream(key, None);
        }
        self.send_done_if_drained(id);
    }

    pub(in crate::moqt_engine) fn send_done_if_drained(&mut self, id: RequestId) {
        let Some(sub) = self.subscriptions.get(&id) else {
            return;
        };
        let Phase::Finishing(_, status_code) = sub.phase else {
            return;
        };
        if self
            .delivery
            .opening
            .values()
            .any(|owners| owners.first == id || owners.replacements.contains(&id))
            || self.delivery.active.values().any(|&owner| owner == id)
            || self.pending_actions.iter().any(|action| match action {
                MoqtTransportAction::OpenUniDataStream { context, .. } => {
                    StreamKey::from_context(context).and_then(|key| self.stream_owner(key))
                        == Some(id)
                }
                _ => false,
            })
        {
            return;
        }
        let Some(sid) = self.request_stream(id) else {
            return;
        };
        let done = RequestStreamMessage::PublishDone(PublishDoneMessage {
            status_code,
            stream_count: sub.seen,
            reason_phrase: String::new(),
        });
        if self.write_response(sid, done, true) {
            self.subscriptions.remove(&id);
            self.finish_local_publish(id);
            self.finish_peer_request(id);
        }
    }

    pub(in crate::moqt_engine) fn note_inbound_stream(&mut self, id: RequestId, sid: StreamId) {
        if let Some(sub) = self.subscriptions.get_mut(&id)
            && sub.open.insert(sid)
        {
            sub.seen = sub.seen.saturating_add(1);
        }
    }

    pub(in crate::moqt_engine) fn end_inbound_stream(&mut self, id: RequestId, sid: StreamId) {
        if let Some(sub) = self.subscriptions.get_mut(&id)
            && sub.open.remove(&sid)
        {
            self.complete_inbound(id);
        }
    }

    // The request stream may have closed before a counted subgroup opens.
    // Only complete_inbound settles this wait, including its deadline.
    pub(in crate::moqt_engine) fn has_draining_subscriptions(&self) -> bool {
        self.subscriptions
            .values()
            .any(|sub| matches!(sub.phase, Phase::Draining(..)))
    }

    pub(in crate::moqt_engine) fn receive_publish_done(
        &mut self,
        id: RequestId,
        done: PublishDoneMessage,
    ) {
        let Some(sub) = self.subscriptions.get_mut(&id) else {
            return;
        };
        let (Phase::Active(alias) | Phase::AwaitingDone(alias)) = sub.phase else {
            return;
        };
        let deadline = self
            .now
            .checked_add(MISSING_STREAM_TIMEOUT)
            .unwrap_or(self.now);
        sub.phase = Phase::Draining(
            alias,
            done.status_code.effective(),
            done.stream_count,
            deadline,
        );
        // PUBLISH_DONE is the last publisher message. Updates sent
        // concurrently may never have reached the publisher before it
        // discarded the subscription. Their missing OKs are not a failed
        // request FIN (§§6.4.2.2, 9.9). Keep the counted data streams alive.
        self.discard_unanswered_updates(id);
        self.complete_inbound(id);
    }

    pub(super) fn complete_inbound(&mut self, id: RequestId) {
        let Some(sub) = self.subscriptions.get(&id) else {
            return;
        };
        let Phase::Draining(alias, status_code, stream_count, deadline) = sub.phase else {
            return;
        };
        // §12.1 invalidates the remaining data immediately. Retire this
        // subscription before cancelling siblings so its own request still
        // follows the normal PUBLISH_DONE half-close in both directions.
        let malformed = (status_code == PublishDoneCode::MalformedTrack).then(|| sub.track.clone());
        if malformed.is_none()
            && (!sub.open.is_empty() || (sub.seen < stream_count && self.now < deadline))
        {
            return;
        }
        self.subscriptions.remove(&id);
        self.retire_inbound_alias(id, alias);
        self.retire_request(id);
        self.pending_events.push(MoqtSessionEvent::PublishDone {
            request_id: id,
            status_code,
            stream_count,
        });
        if let Some(track) = malformed {
            self.cancel_malformed_track(&track);
        }
    }

    pub(in crate::moqt_engine) fn expire_subscriptions(&mut self) {
        let expired: Vec<_> = self
            .subscriptions
            .iter()
            .filter_map(|(&id, sub)| {
                sub.deadline()
                    .filter(|&deadline| self.now >= deadline)
                    .map(|_| id)
            })
            .collect();
        for id in expired {
            self.complete_inbound(id);
        }
    }
}
