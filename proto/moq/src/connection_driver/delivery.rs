//! Ownership of outbound MOQT data through QUIC's FIN acknowledgement.
//! The engine accounts for stream creation and local completion. The driver
//! retains delivery state until acknowledgement, STOP_SENDING or local reset.

use std::collections::{HashMap, HashSet};

use crate::underlay_engine::MoqEndpointRole;
use moq_formats::{primitives::RequestId, transport::error_codes::StreamResetErrorCode};
use moq_quinn_proto::StreamId;

use super::{OutboundUniContext, subgroups::SubgroupWrites};

#[derive(Default)]
pub(super) struct DeliveryWrites {
    control: Option<StreamId>,
    // Only subgroup bytes can extend the publication's idle budget.
    pub(super) subgroups: SubgroupWrites,
    fetches: HashMap<StreamId, RequestId>,
    terminal_replies: HashSet<StreamId>,
    // Include even lazy request acknowledgements in the hard send budget.
    awaiting_ack: HashSet<StreamId>,
}

impl DeliveryWrites {
    pub(super) fn open(
        &mut self,
        id: StreamId,
        context: &OutboundUniContext,
    ) -> (i32, Vec<(StreamId, i32)>) {
        match context {
            OutboundUniContext::Control => {
                self.control = Some(id);
                (i32::MAX, Vec::new())
            }
            OutboundUniContext::Subgroup { key, priority, .. } => {
                self.subgroups.open(id, *key, *priority)
            }
            OutboundUniContext::Fetch {
                request_id,
                priority,
            } => {
                self.fetches.insert(id, *request_id);
                (*priority, Vec::new())
            }
        }
    }

    /// Wait for terminal replies such as PUBLISH_DONE or a FETCH request's
    /// REQUEST_OK. A long-lived request or a bare cancellation FIN can be idle.
    pub(super) fn track_write(
        &mut self,
        role: MoqEndpointRole,
        id: StreamId,
        bytes: &[u8],
        fin: bool,
    ) {
        if crate::moqt_engine::terminal_reply(role, id, bytes, fin) {
            self.terminal_replies.insert(id);
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.subgroups.pending() || !self.fetches.is_empty() || !self.terminal_replies.is_empty()
    }

    pub(super) fn fin_sent(&mut self, id: StreamId) {
        self.awaiting_ack.insert(id);
    }

    pub(super) fn unacknowledged_fins(&self) -> usize {
        self.awaiting_ack.len()
    }

    pub(super) fn acknowledged(&mut self, id: StreamId) -> Option<RequestId> {
        if !self.awaiting_ack.remove(&id) {
            return None;
        }
        self.terminal_replies.remove(&id);
        self.control.take_if(|control| *control == id);
        self.subgroups.finished(id);
        self.fetches.remove(&id)
    }

    pub(super) fn fetch_request(&self, id: StreamId) -> Option<RequestId> {
        self.fetches.get(&id).copied()
    }

    pub(super) fn fetch_streams(&self, request_id: RequestId) -> Vec<StreamId> {
        self.fetches
            .iter()
            .filter_map(|(&id, &request)| (request == request_id).then_some(id))
            .collect()
    }

    /// A peer STOP and a local eviction both retire the delivery immediately.
    /// Only peer stops surface in the publisher's stopped-subgroup report.
    pub(super) fn abort(
        &mut self,
        id: StreamId,
        stopped: Option<StreamResetErrorCode>,
    ) -> Interrupted {
        let fin_sent = self.awaiting_ack.remove(&id);
        self.terminal_replies.remove(&id);
        let fetch = self.fetches.remove(&id);
        let control = self.control.take_if(|control| *control == id).is_some();
        let subgroup = if let Some(code) = stopped {
            self.subgroups.stopped(id, code)
        } else {
            self.subgroups.evicted(id)
        };
        Interrupted {
            end_stream: !fin_sent && (control || subgroup || fetch.is_some()),
            fetch,
        }
    }
}

#[must_use]
pub(super) struct Interrupted {
    /// A previously submitted FIN already ended the stream for MOQT accounting.
    pub(super) end_stream: bool,
    pub(super) fetch: Option<RequestId>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moqt_engine::OutboundSubgroupKey;
    use moq_adapter::egress::MoqStandardTrackKind;
    use moq_formats::primitives::{GroupId, SubgroupId, TrackAlias};
    use moq_quinn_proto::{Dir, Side};

    fn uni(index: u64) -> StreamId {
        StreamId::new(Side::Server, Dir::Uni, index)
    }

    fn bi(index: u64) -> StreamId {
        StreamId::new(Side::Client, Dir::Bi, index)
    }

    fn fetch(id: u64) -> OutboundUniContext {
        OutboundUniContext::Fetch {
            request_id: RequestId(id),
            priority: 1,
        }
    }

    #[test]
    fn a_deferred_response_fin_remains_a_delivery_until_acknowledged() {
        let mut writes = DeliveryWrites::default();
        writes.track_write(MoqEndpointRole::Server, bi(0), b"request-ok", false);
        writes.track_write(MoqEndpointRole::Server, bi(0), &[], true);
        writes.fin_sent(bi(0));
        assert!(writes.pending());
        writes.acknowledged(bi(0));
        assert!(!writes.pending());
    }

    #[test]
    fn delivery_spans_credit_blocking_fin_submission_and_the_last_ack() {
        let mut writes = DeliveryWrites::default();
        writes.open(uni(0), &OutboundUniContext::Control);
        writes.track_write(MoqEndpointRole::Client, bi(0), b"request", false);
        writes.track_write(MoqEndpointRole::Client, bi(1), &[], true);
        writes.fin_sent(bi(1));
        assert!(!writes.pending());
        assert_eq!(writes.unacknowledged_fins(), 1);

        let key = OutboundSubgroupKey {
            track_alias: TrackAlias(1),
            group_id: GroupId(3),
            subgroup_id: SubgroupId(2),
        };
        writes.open(
            uni(1),
            &OutboundUniContext::Subgroup {
                key,
                source: crate::moqt_engine::SubgroupSource::Media(MoqStandardTrackKind::Video),
                priority: Default::default(),
            },
        );
        writes.open(uni(2), &fetch(8));
        writes.open(uni(3), &fetch(12));
        writes.track_write(MoqEndpointRole::Client, bi(2), b"publish-done", true);
        assert!(writes.pending());
        assert_eq!(writes.acknowledged(uni(2)), None); // no FIN submitted
        for id in [uni(1), uni(2), uni(3), bi(2)] {
            writes.fin_sent(id);
        }
        assert_eq!(writes.unacknowledged_fins(), 5);
        assert!(writes.pending());
        assert_eq!(writes.acknowledged(uni(1)), None);
        assert_eq!(writes.acknowledged(uni(3)), Some(RequestId(12)));
        assert_eq!(writes.acknowledged(uni(3)), None);
        assert_eq!(writes.acknowledged(uni(2)), Some(RequestId(8)));
        assert!(writes.pending());
        assert_eq!(writes.acknowledged(bi(2)), None);
        assert!(!writes.pending());
        assert_eq!(writes.unacknowledged_fins(), 1);
        assert_eq!(writes.subgroups.progress().finished_streams, 1);
    }

    #[test]
    fn cancelled_fetch_and_stopped_fill_retire_only_their_own_delivery() {
        let mut writes = DeliveryWrites::default();
        writes.open(uni(3), &fetch(8));
        writes.open(uni(4), &fetch(12));
        writes.fin_sent(uni(4));
        assert_eq!(writes.fetch_streams(RequestId(8)), [uni(3)]);
        let cancelled = writes.abort(uni(3), None);
        assert!(cancelled.end_stream);
        assert_eq!(cancelled.fetch, Some(RequestId(8)));
        assert!(writes.fetch_streams(RequestId(8)).is_empty());
        assert!(
            !writes
                .abort(uni(3), Some(StreamResetErrorCode::Cancelled))
                .end_stream
        );
        assert!(writes.pending());
        let stopped = writes.abort(uni(4), Some(StreamResetErrorCode::Cancelled));
        assert!(!stopped.end_stream);
        assert_eq!(stopped.fetch, Some(RequestId(12)));
        assert_eq!(writes.acknowledged(uni(4)), None);
        assert!(!writes.pending());
        assert!(writes.subgroups.take_stopped().is_empty());
        assert_eq!(writes.unacknowledged_fins(), 0);
    }

    #[test]
    fn control_ends_once_without_keeping_a_delivery_pending() {
        let mut writes = DeliveryWrites::default();
        writes.open(uni(0), &OutboundUniContext::Control);
        assert!(!writes.pending());
        assert!(writes.abort(uni(0), None).end_stream);
        assert!(!writes.abort(uni(0), None).end_stream);
        assert!(!writes.abort(uni(1), None).end_stream);
    }
}
