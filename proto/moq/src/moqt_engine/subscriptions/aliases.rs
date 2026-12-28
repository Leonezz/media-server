//! Both publisher roles draw from a single connection-local alias space.
//! QUIC accepting a FIN does not mean that a peer has seen the stream.
//! Never assign a previously announced alias to another subscription.
use moq_formats::primitives::{
    FullTrackName, GroupId, PublisherPriority, RequestId, SubscriberPriority, TrackAlias,
};

use super::{MoqProtoError, MoqProtoResult, MoqtSessionEngine, Phase, Role};

impl MoqtSessionEngine {
    pub(in crate::moqt_engine) fn plan_egress_alias(&self) -> MoqProtoResult<TrackAlias> {
        if self.next_egress_alias == u64::MAX {
            return Err(MoqProtoError::RequestUnavailable);
        }
        Ok(TrackAlias(self.next_egress_alias))
    }

    /// Commit only after the PUBLISH or SUBSCRIBE_OK was encoded and queued.
    pub(in crate::moqt_engine) fn commit_egress_alias(&mut self, alias: TrackAlias) {
        debug_assert_eq!(alias.0, self.next_egress_alias);
        self.next_egress_alias += 1;
    }

    pub(in crate::moqt_engine) fn pending_egress_track(
        &self,
        id: RequestId,
        track: &FullTrackName,
    ) -> bool {
        self.subscriptions.get(&id).is_some_and(|sub| {
            sub.role == Role::Publisher && sub.phase == Phase::Pending && sub.track == *track
        })
    }

    /// Only active readers can still open a new stream for this group.
    pub fn finish_track_group(&mut self, track: &FullTrackName, group_id: GroupId) {
        let aliases: Vec<_> = self
            .subscriptions
            .values()
            .filter_map(|sub| match sub.phase {
                Phase::Active(alias) if sub.role == Role::Publisher && sub.track == *track => {
                    Some(alias)
                }
                _ => None,
            })
            .collect();
        for alias in aliases {
            self.finish_subgroup(alias, group_id);
        }
    }

    pub(in crate::moqt_engine) fn active_egress_priorities(
        &self,
        alias: TrackAlias,
    ) -> Option<(SubscriberPriority, PublisherPriority)> {
        self.subscriptions.values().find_map(|sub| {
            (sub.role == Role::Publisher && sub.phase == Phase::Active(alias))
                .then_some((sub.settings.priority, sub.default_priority))
        })
    }

    pub(in crate::moqt_engine) fn egress_owner(&self, alias: TrackAlias) -> Option<RequestId> {
        self.subscriptions.iter().find_map(|(&id, sub)| {
            (sub.role == Role::Publisher && sub.phase.alias() == Some(alias)).then_some(id)
        })
    }
}
