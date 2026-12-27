//! Both kinds of outgoing subscription draw from the same alias space.
//! Selection is read-only. Encoding must succeed before the alias is reserved.
use std::collections::HashSet;

use moq_formats::primitives::{FullTrackName, PublisherPriority, RequestId, TrackAlias};

use super::{MAX_PENDING_STREAMS, MoqProtoError, MoqProtoResult, MoqtSessionEngine};

impl MoqtSessionEngine {
    pub(in crate::moqt_engine) fn plan_egress_alias(
        &self,
        id: RequestId,
        track: &FullTrackName,
    ) -> MoqProtoResult<TrackAlias> {
        // Reuse only for the same track and direction, after cancellation
        // and any in-flight subgroup or STOP_SENDING marker have retired.
        if let Some(&(_, alias)) = self.egress_track_aliases.get(track).and_then(|aliases| {
            aliases.iter().find(|&&(owner, alias)| {
                owner.is_client_initiated() == id.is_client_initiated()
                    && !self.subscriptions.contains_key(&owner)
                    && !self
                        .outbound_subgroups
                        .keys()
                        .any(|key| key.track_alias == alias)
                    && !self
                        .stopped_subgroups
                        .iter()
                        .any(|key| key.track_alias == alias)
            })
        }) {
            return Ok(alias);
        }
        if self.next_egress_alias == u64::MAX {
            return Err(MoqProtoError::RequestUnavailable);
        }
        Ok(TrackAlias(self.next_egress_alias))
    }

    pub(in crate::moqt_engine) fn bind_egress_alias(
        &mut self,
        id: RequestId,
        track: &FullTrackName,
        alias: TrackAlias,
    ) {
        if alias.0 == self.next_egress_alias {
            self.next_egress_alias += 1;
            // Amortize the sweep over a full window of new aliases.
            if alias.0.is_multiple_of(MAX_PENDING_STREAMS as u64) {
                self.compact_egress_aliases();
            }
        }
        let aliases = self.egress_track_aliases.entry(track.clone()).or_default();
        if let Some((owner, _)) = aliases.iter_mut().find(|(_, a)| *a == alias) {
            *owner = id;
        } else {
            aliases.push((id, alias));
        }
    }

    /// A retired reader may have no cursor left to report the end of a
    /// stopped group. Forget its markers only together with the alias, so
    /// a new subscription can never reopen that group under the old number.
    pub(in crate::moqt_engine) fn compact_egress_aliases(&mut self) {
        let mut retained: HashSet<_> = self
            .outbound_subgroups
            .keys()
            .map(|key| key.track_alias)
            .collect();
        self.egress_track_aliases.retain(|_, aliases| {
            aliases.retain(|&(owner, alias)| {
                if self.subscriptions.contains_key(&owner) {
                    retained.insert(alias);
                }
                retained.contains(&alias)
            });
            !aliases.is_empty()
        });
        self.stopped_subgroups
            .retain(|key| retained.contains(&key.track_alias));
    }

    pub(in crate::moqt_engine) fn active_egress_priority(
        &self,
        alias: TrackAlias,
    ) -> Option<PublisherPriority> {
        self.subscriptions.values().find_map(|sub| {
            (sub.role == super::Role::Publisher && sub.phase == super::Phase::Active(alias))
                .then_some(sub.default_priority)
        })
    }

    pub(in crate::moqt_engine) fn egress_owner(&self, alias: TrackAlias) -> Option<RequestId> {
        self.subscriptions.iter().find_map(|(&id, sub)| {
            (sub.role == super::Role::Publisher && sub.phase.alias() == Some(alias)).then_some(id)
        })
    }

    pub(super) fn forget_pending_alias(&mut self, id: RequestId, track: &FullTrackName) {
        if let Some(aliases) = self.egress_track_aliases.get_mut(track) {
            aliases.retain(|(owner, _)| *owner != id);
            if aliases.is_empty() {
                self.egress_track_aliases.remove(track);
            }
        }
    }
}
