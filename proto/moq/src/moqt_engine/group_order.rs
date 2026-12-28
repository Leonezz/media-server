//! Receive-side ordering for an ascending, one-subgroup-per-group stream.
//! MOQT draft-23 §§2.3.1, 10.8, 11.3.1: a gap in group IDs is not evidence
//! of loss. Only a header we actually received can block another stream.
//! Keep bytes in the existing stream parser; never duplicate a decoded queue.
use std::time::{Duration, Instant};

use moq_formats::primitives::{FullTrackName, SubgroupId, TrackAlias};
use moq_formats::transport::data_streams::{
    SubgroupHeader, SubgroupIdMode, SubgroupObjectRecord, UniStreamHeader,
};
use moq_formats::transport::params::GroupOrder;

use super::{InboundUniState, MoqtSessionEngine, ObjectMode};

// A local scheduling policy, not a transport delivery guarantee. One stalled
// stream cannot hold a later keyframe indefinitely. The cap applies across
// all tracks, in addition to the normal inbound-stream and record bounds.
const MAX_WAIT: Duration = Duration::from_millis(40);
pub(super) const MAX_WAITING_STREAMS: usize = 16;
pub(super) const MAX_WAITING_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(super) enum Release {
    Progress,
    Deadline,
    Pressure(TrackAlias),
}

#[derive(Debug, Default, Clone, Copy)]
pub(super) enum ReadOrder {
    #[default]
    Receiving,
    Waiting {
        until: Instant,
    },
    // We already released a newer group under pressure. Parse any later
    // bytes normally, but this stream must never stall its successor again.
    Overtaken,
}

impl InboundUniState {
    fn ordered_header(&self) -> Option<SubgroupHeader> {
        if let Some(UniStreamHeader::Subgroup(h)) = self.header
            && h.end_of_group_on_fin
            && matches!(
                h.subgroup_id_mode,
                SubgroupIdMode::Zero | SubgroupIdMode::Explicit(SubgroupId(0))
            )
            && !matches!(self.read_order, ReadOrder::Overtaken)
        {
            return Some(h);
        }
        None
    }

    fn blocks(&self, incoming: SubgroupHeader, owner: moq_formats::primitives::RequestId) -> bool {
        self.recipients.affected() == [owner]
            && self.ordered_header().is_some_and(|older| {
                older.track_alias == incoming.track_alias && older.group_id < incoming.group_id
            })
    }
}

impl MoqtSessionEngine {
    pub(super) fn order_deadline(&self) -> Option<Instant> {
        self.inbound_uni
            .values()
            .filter_map(|st| match st.read_order {
                ReadOrder::Waiting { until } => Some(until),
                _ => None,
            })
            .min()
    }

    /// A shared alias can carry requests with different filters or orders.
    /// Only an unambiguous recipient can block another stream for that same
    /// request. Opaque relay streams preserve their original read times.
    pub(super) fn hold_newer_group(&self, stream: &mut InboundUniState) -> bool {
        if matches!(stream.read_order, ReadOrder::Waiting { .. }) {
            return true;
        }
        if self.cfg.object_mode != ObjectMode::Media || stream.previous_object.is_some() {
            return false;
        }
        let Some(header) = stream.ordered_header() else {
            return false;
        };
        let &[owner] = stream.recipients.affected() else {
            return false;
        };
        let Some(binding) = self.inbound_alias_to_track.get(&header.track_alias) else {
            return false;
        };
        if binding.track.name == FullTrackName::CATALOG_TRACK_NAME
            || !self
                .subscriptions
                .get(&owner)
                .is_some_and(|sub| sub.group_order() == GroupOrder::Ascending)
            || !self
                .inbound_uni
                .values()
                .any(|older| older.blocks(header, owner))
        {
            return false;
        }
        // A partial record does not start a timer. A RESET can itself
        // interrupt the ordered consumer even if it ends just after the header.
        if stream.end.is_none_or(|end| end.reset.is_none())
            && !matches!(
                SubgroupObjectRecord::peek_frame_len_with(header.has_properties, &stream.buf),
                Ok(Some(len)) if len <= stream.buf.len()
            )
        {
            return false;
        }
        let Some(until) = self.now.checked_add(MAX_WAIT) else {
            return false;
        };
        stream.read_order = ReadOrder::Waiting { until };
        true
    }

    pub(super) fn check_group_budget(&mut self, alias: TrackAlias) {
        let mut count = 0;
        let mut bytes = 0usize;
        for st in self.inbound_uni.values() {
            if matches!(st.read_order, ReadOrder::Waiting { .. }) {
                count += 1;
                bytes = bytes.saturating_add(st.buf.capacity());
            }
        }
        if count > MAX_WAITING_STREAMS || bytes > MAX_WAITING_BYTES {
            self.release_groups(Release::Pressure(alias));
        }
    }

    /// A FIN or RESET unblocks only streams which no longer have an earlier
    /// predecessor. Under time or byte pressure release in ascending order.
    pub(super) fn release_groups(&mut self, reason: Release) {
        let mut waiting: Vec<_> = self
            .inbound_uni
            .iter()
            .filter_map(|(&sid, st)| {
                if let ReadOrder::Waiting { until } = st.read_order {
                    let &[owner] = st.recipients.affected() else {
                        return None;
                    };
                    Some((st.ordered_header()?, sid, until, owner))
                } else {
                    None
                }
            })
            .collect();
        waiting.sort_unstable_by_key(|(h, sid, _, owner)| (owner.0, h.group_id.0, sid.index()));
        for entries in waiting.chunk_by(|a, b| a.3 == b.3) {
            // A younger group may have been waiting for only one turn.
            // Force just the prefix needed to reach the last expired group.
            let through = match reason {
                Release::Deadline => entries
                    .iter()
                    .rev()
                    .find(|(_, _, until, _)| *until <= self.now)
                    .map(|(h, _, _, _)| h.group_id),
                Release::Pressure(alias) if alias == entries[0].0.track_alias => {
                    entries.last().map(|(h, _, _, _)| h.group_id)
                }
                _ => None,
            };
            for &(header, sid, _, owner) in entries {
                if through.is_some_and(|last| header.group_id <= last) {
                    for earlier in self
                        .inbound_uni
                        .values_mut()
                        .filter(|s| s.blocks(header, owner))
                    {
                        earlier.read_order = ReadOrder::Overtaken;
                    }
                } else if self.inbound_uni.values().any(|st| st.blocks(header, owner)) {
                    break;
                }
                let Some(stream) = self.inbound_uni.get_mut(&sid) else {
                    continue;
                };
                if !matches!(stream.read_order, ReadOrder::Waiting { .. }) {
                    continue;
                }
                stream.read_order = ReadOrder::Receiving;
                self.parse_object_stream(sid, &[], false, self.local.next, self.now);
                if self.closed {
                    return;
                }
            }
        }
    }
}
