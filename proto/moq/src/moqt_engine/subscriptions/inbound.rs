//! A track alias names a track, not a subscription (§§3.1, 3.1.3).
//! Live objects use the receiving subscriptions' resolved filters. A fill
//! already identifies its unique request and never uses this dispatch path.
use bytes::Bytes;
use moq_formats::{
    loc::LocProperty,
    primitives::{
        FullTrackName, GroupId, Location, PublisherPriority, RequestId, SubgroupId, TrackAlias,
    },
    transport::data_streams::ObjectStatus,
};
use moq_quinn_proto::StreamId;
use std::time::Instant;

use super::{MAX_PENDING_STREAMS, MoqtSessionEngine};
use crate::moqt_engine::{
    ForwardedObject, InboundTrack, MoqtSessionEvent, ObjectDelivery, ObjectEvent, ObjectMode,
};

/// Freeze membership when the subgroup header resolves. A subsequent OK
/// must not move an existing stream to a newly established subscription.
/// The common single-subscription path needs no per-stream allocation.
#[derive(Debug, Default)]
pub(in crate::moqt_engine) enum SubgroupRecipients {
    #[default]
    Unresolved,
    Single(RequestId),
    Shared {
        requests: Vec<RequestId>,
        owner: Option<RequestId>,
    },
}

impl SubgroupRecipients {
    pub(in crate::moqt_engine) fn unresolved(&self) -> bool {
        matches!(self, Self::Unresolved)
    }

    /// An object is delivered to every matching subscription (§3.1).
    fn requests(&self) -> &[RequestId] {
        match self {
            Self::Unresolved => &[],
            Self::Single(id) => std::slice::from_ref(id),
            Self::Shared { requests, .. } => requests,
        }
    }

    fn owner(&self) -> Option<&RequestId> {
        match self {
            Self::Unresolved => None,
            Self::Single(id) => Some(id),
            Self::Shared { owner, .. } => owner.as_ref(),
        }
    }

    /// FIN and RESET belong to only one subscription once disambiguated.
    pub(in crate::moqt_engine) fn affected(&self) -> &[RequestId] {
        self.owner()
            .map_or_else(|| self.requests(), std::slice::from_ref)
    }
}

pub(in crate::moqt_engine) struct LiveObject {
    pub alias: TrackAlias,
    pub location: Location,
    pub delivery: ObjectDelivery,
    pub priority: Option<PublisherPriority>,
    pub received_at: Instant,
    pub header_received_at: Instant,
    pub status: ObjectStatus,
    pub properties: Vec<LocProperty>,
    pub raw_properties: Bytes,
    pub payload: Bytes,
}

impl super::Subscription {
    fn receives(&self, at: Location) -> bool {
        !self.settings.paused && self.live.permits(at, at)
    }
}

impl MoqtSessionEngine {
    pub(in crate::moqt_engine) fn bind_inbound_alias(
        &mut self,
        id: RequestId,
        alias: TrackAlias,
        track: &FullTrackName,
    ) {
        if let Some(binding) = self.inbound_alias_to_track.get_mut(&alias) {
            if binding.active() {
                // The request decoder has already rejected cross-track collisions.
                debug_assert_eq!(binding.track, *track);
                binding.requests.push(id);
                return;
            }
            self.retired_inbound_aliases.retain(|&old| old != alias);
        }
        self.inbound_alias_to_track.insert(
            alias,
            InboundTrack {
                track: track.clone(),
                requests: vec![id],
            },
        );
    }

    /// The peer can allocate a fresh alias for every short-lived request.
    /// Retain only a bounded history of late streams. An older alias follows
    /// the normal unknown-alias budgets and request cutoff.
    fn remember_retired_alias(&mut self, alias: TrackAlias) {
        if self.retired_inbound_aliases.len() == MAX_PENDING_STREAMS {
            let oldest = self.retired_inbound_aliases.pop_front().unwrap();
            let retired = self.inbound_alias_to_track.remove(&oldest);
            debug_assert!(retired.is_some_and(|binding| !binding.active()));
        }
        self.retired_inbound_aliases.push_back(alias);
    }

    pub(in crate::moqt_engine) fn cancelled_subscribe_ok(
        &mut self,
        alias: TrackAlias,
        track: FullTrackName,
    ) {
        if let Some(binding) = self.inbound_alias_to_track.get_mut(&alias) {
            if binding.active() {
                return;
            }
            binding.track = track;
        } else {
            self.inbound_alias_to_track.insert(
                alias,
                InboundTrack {
                    track,
                    requests: Vec::new(),
                },
            );
            self.remember_retired_alias(alias);
        }
        // The cancelled OK identifies the track. A replacement request
        // issued before a buffered stream started can still own that stream.
        self.evict_subgroups(None);
    }

    pub(super) fn retire_inbound_alias(&mut self, id: RequestId, alias: TrackAlias) {
        let Some(binding) = self.inbound_alias_to_track.get_mut(&alias) else {
            return;
        };
        if !binding.active() {
            return;
        }
        binding.requests.retain(|&owner| owner != id);
        let retired = !binding.active();
        if retired {
            binding.requests = Vec::new();
            self.remember_retired_alias(alias);
        }
        // Streams snapshot their membership. A later subscription cannot
        // inherit any stream whose last original reader has gone away.
        self.evict_subgroups(retired.then_some(alias));
    }

    pub(in crate::moqt_engine) fn begin_inbound_subgroup(
        &mut self,
        sid: StreamId,
        alias: TrackAlias,
        group: GroupId,
        cutoff: RequestId,
    ) -> SubgroupRecipients {
        let binding = &self.inbound_alias_to_track[&alias];
        let mut eligible = binding.requests.iter().copied().filter(|&id| {
            !crate::moqt_engine::data_streams::predates_request(id, cutoff)
                && self
                    .subscriptions
                    .get(&id)
                    .is_some_and(|sub| !sub.settings.paused && sub.live.intersects_group(group))
        });
        let Some(first) = eligible.next() else {
            return SubgroupRecipients::Unresolved;
        };
        let Some(second) = eligible.next() else {
            self.note_inbound_stream(first, sid);
            return SubgroupRecipients::Single(first);
        };
        // A tentative match must not hold every drain open. If no object
        // disambiguates this stream, §9.9's missing-count timeout applies.
        SubgroupRecipients::Shared {
            requests: [first, second].into_iter().chain(eligible).collect(),
            owner: None,
        }
    }

    pub(in crate::moqt_engine) fn end_inbound_subgroup(
        &mut self,
        sid: StreamId,
        recipients: SubgroupRecipients,
    ) {
        if let Some(&owner) = recipients.owner() {
            self.end_inbound_stream(owner, sid);
        }
    }

    pub(in crate::moqt_engine) fn note_live_start(
        &mut self,
        recipients: &SubgroupRecipients,
        location: Location,
    ) {
        for &request_id in recipients.requests() {
            if self
                .subscriptions
                .get(&request_id)
                .is_some_and(|sub| sub.receives(location))
            {
                self.pending_events.push(MoqtSessionEvent::Object {
                    request_id,
                    event: ObjectEvent::Started { location },
                });
            }
        }
    }

    pub(in crate::moqt_engine) fn deliver_live_object(
        &mut self,
        mut object: LiveObject,
        stream: Option<(StreamId, &mut SubgroupRecipients)>,
    ) {
        let Some(binding) = self.inbound_alias_to_track.get(&object.alias) else {
            return;
        };
        let recipients = stream
            .as_ref()
            .map_or(binding.requests.as_slice(), |(_, snapshot)| {
                snapshot.requests()
            });
        let mut matches = recipients
            .iter()
            .copied()
            .filter(|id| {
                self.subscriptions
                    .get(id)
                    .is_some_and(|sub| sub.receives(object.location))
            })
            .peekable();
        let Some(&first) = matches.peek() else {
            return;
        };
        let mut unique = true;
        while let Some(request_id) = matches.next() {
            let properties = if matches.peek().is_some() {
                unique = false;
                object.properties.clone()
            } else {
                std::mem::take(&mut object.properties)
            };
            if self.cfg.object_mode == ObjectMode::Opaque {
                let publisher_priority = object
                    .priority
                    .unwrap_or(self.subscriptions[&request_id].default_priority);
                self.pending_events.push(MoqtSessionEvent::Object {
                    request_id,
                    event: ObjectEvent::Live {
                        object: ForwardedObject {
                            location: object.location,
                            delivery: object.delivery,
                            publisher_priority,
                            status: object.status,
                            raw_properties: object.raw_properties.clone(),
                            payload: object.payload.clone(),
                        },
                        stream_id: stream.as_ref().map(|(id, _)| *id),
                        received_at: object.received_at,
                        header_received_at: object.header_received_at,
                    },
                });
                continue;
            }
            self.pending_events.push(MoqtSessionEvent::InboundObject {
                request_id,
                track: binding.track.clone(),
                track_alias: object.alias,
                group_id: object.location.group,
                subgroup_id: match object.delivery {
                    ObjectDelivery::Subgroup { id, .. } => id,
                    ObjectDelivery::Datagram { .. } => SubgroupId(0),
                },
                object_id: object.location.object,
                status: object.status,
                properties,
                raw_properties: object.raw_properties.clone(),
                payload: object.payload.clone(),
                from_datagram: matches!(object.delivery, ObjectDelivery::Datagram { .. }),
            });
        }
        if unique
            && let Some((sid, SubgroupRecipients::Shared { owner, .. })) = stream
            && owner.is_none()
        {
            *owner = Some(first);
            self.note_inbound_stream(first, sid);
        }
    }
}
