//! Ownership shared by subscriptions established with SUBSCRIBE or PUBLISH.
//! An update uses the original stream and a new ID. A fill keeps that ID for
//! its entire lifetime, even after the update response releases its credit.
mod aliases;
mod delivery;
mod inbound;
mod updates;

use std::{
    collections::{HashSet, VecDeque},
    time::Instant,
};

use moq_adapter::egress::{FillSettings, SubscriptionRange, SubscriptionSettings};
use moq_formats::{
    primitives::{FullTrackName, Location, PublisherPriority, RequestId, TrackAlias},
    transport::{
        error_codes::{PublishDoneCode, RequestErrorCode, StreamResetErrorCode},
        messages::{PublishStateNotifyMessage, RequestUpdateMessage},
        params::{GroupOrder, LocationFilter, MessageParameter, TrackPropertySummary},
    },
};
use moq_quinn_proto::StreamId;

use super::{MAX_PENDING_STREAMS, MoqtSessionEngine, MoqtSessionEvent, ObjectEvent, ObjectMode};
use crate::errors::{MoqProtoError, MoqProtoResult};
pub(super) use delivery::OutboundDelivery;
pub(super) use inbound::{LiveObject, SubgroupRecipients};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Publisher,
    Subscriber,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Pending,
    Active(TrackAlias),
    /// An UPDATE_ERROR ends further updates even when PUBLISH_DONE
    /// arrives in a later packet. The alias still owns in-flight media.
    AwaitingDone(TrackAlias),
    Finishing(TrackAlias, PublishDoneCode),
    Draining(TrackAlias, PublishDoneCode, u64, Instant),
}

impl Phase {
    fn alias(self) -> Option<TrackAlias> {
        match self {
            Self::Pending => None,
            Self::Active(a)
            | Self::AwaitingDone(a)
            | Self::Finishing(a, _)
            | Self::Draining(a, ..) => Some(a),
        }
    }
}

#[derive(Debug)]
pub(super) struct Subscription {
    track: FullTrackName,
    role: Role,
    phase: Phase,
    settings: SubscriptionSettings,
    // An explicit Ascending must still win over a Descending track default.
    uses_publisher_order: bool,
    // Resolve relative filters against the acceptance snapshot once. A
    // later status notification or a fill must not move the live boundary.
    live: SubscriptionRange,
    dynamic_groups: bool,
    default_priority: PublisherPriority,
    largest: Option<Location>,
    initial_fill: Option<FillSettings>,
    sent: VecDeque<SentUpdate>,
    received: VecDeque<(RequestUpdateMessage, Option<RequestErrorCode>)>,
    // Stream IDs are retained only while their owner is still processing them.
    seen: u64,
    open: HashSet<StreamId>,
}

#[derive(Debug)]
struct SentUpdate {
    id: RequestId,
    fill: Option<LocationFilter>,
    location: Option<LocationFilter>,
}

impl Subscription {
    fn apply_track_properties(&mut self, properties: &TrackPropertySummary) {
        if self.uses_publisher_order {
            self.settings.order = properties.default_group_order;
        }
        self.dynamic_groups = properties.dynamic_groups;
        self.default_priority = properties.default_publisher_priority;
    }

    pub(super) fn alias(&self) -> Option<TrackAlias> {
        self.phase.alias()
    }

    pub(super) fn group_order(&self) -> GroupOrder {
        self.settings.order
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Draining(_, _, _, deadline) if self.open.is_empty() => Some(deadline),
            _ => None,
        }
    }
}

impl MoqtSessionEngine {
    pub(super) fn begin_subscription(
        &mut self,
        id: RequestId,
        track: FullTrackName,
        params: &[MessageParameter],
        role: Role,
    ) -> MoqProtoResult<()> {
        if self.subscriptions.len() >= MAX_PENDING_STREAMS {
            return Err(MoqProtoError::RequestUnavailable);
        }
        let settings = SubscriptionSettings::from_parameters(params);
        let explicit_order = |scope: &[MessageParameter]| {
            scope
                .iter()
                .any(|p| matches!(p, MessageParameter::GroupOrder(_)))
        };
        let uses_publisher_order = !explicit_order(params);
        let nested = params.iter().find_map(|p| match p {
            MessageParameter::FillParameters(inner) => Some(inner.as_slice()),
            _ => None,
        });
        let fill = settings.fill(nested);
        if let Some(fill) = fill
            && role == Role::Subscriber
        {
            // §9.19.15: an explicit Fill order applies only to this request.
            let known = !uses_publisher_order || nested.is_some_and(explicit_order);
            self.register_fetch(id, track.clone(), Some(id), known.then_some(fill.order))?;
        }
        self.subscriptions.insert(
            id,
            Subscription {
                track,
                role,
                phase: Phase::Pending,
                settings,
                uses_publisher_order,
                live: SubscriptionRange::new(settings.filter, None),
                dynamic_groups: false,
                default_priority: PublisherPriority::default(),
                largest: None,
                initial_fill: fill,
                sent: VecDeque::new(),
                received: VecDeque::new(),
                seen: 0,
                open: HashSet::new(),
            },
        );
        Ok(())
    }

    pub(super) fn establish_subscription(
        &mut self,
        id: RequestId,
        alias: TrackAlias,
        largest: Option<Location>,
        properties: &TrackPropertySummary,
    ) {
        let Some(sub) = self.subscriptions.get_mut(&id) else {
            return;
        };
        sub.phase = Phase::Active(alias);
        sub.largest = largest;
        sub.live = SubscriptionRange::new(sub.settings.filter, largest);
        sub.apply_track_properties(properties);
        if let Some(fill) = sub.initial_fill.take() {
            if SubscriptionRange::fill(fill.filter, largest).is_none() {
                self.cancel_fill(id);
            } else if sub.role == Role::Publisher {
                self.expect_outbound_fill(id, id, fill.priority);
            }
        }
        self.dispatch_update(id);
    }

    pub(super) fn establish_inbound_publish(&mut self, id: RequestId, alias: TrackAlias) {
        let Some(sub) = self.subscriptions.get_mut(&id) else {
            return;
        };
        sub.phase = Phase::Active(alias);
        sub.live = SubscriptionRange::new(sub.settings.filter, sub.largest);
        if sub
            .initial_fill
            .take()
            .is_some_and(|fill| SubscriptionRange::fill(fill.filter, sub.largest).is_none())
        {
            self.cancel_fill(id);
        }
        self.dispatch_update(id);
    }

    pub(super) fn establish_publisher(&mut self, id: RequestId, alias: TrackAlias) {
        let Some(sub) = self.subscriptions.get_mut(&id) else {
            return;
        };
        sub.phase = Phase::Active(alias);
        sub.live = SubscriptionRange::new(sub.settings.filter, sub.largest);
        if let Some(fill) = sub.initial_fill.take()
            && SubscriptionRange::fill(fill.filter, sub.largest).is_some()
        {
            self.expect_outbound_fill(id, id, fill.priority);
        }
        self.dispatch_update(id);
    }

    pub(super) fn set_publish_properties(
        &mut self,
        id: RequestId,
        largest: Option<Location>,
        properties: &TrackPropertySummary,
    ) {
        if let Some(sub) = self.subscriptions.get_mut(&id) {
            sub.largest = largest;
            sub.apply_track_properties(properties);
            // A PUBLISH carries its own properties, unlike a SUBSCRIBE.
            self.resolve_inbound_fill_order(id, properties.default_group_order);
        }
    }

    pub(super) fn receive_publish_state(&mut self, id: RequestId, msg: PublishStateNotifyMessage) {
        if let Some(sub) = self.subscriptions.get_mut(&id) {
            for p in &msg.parameters {
                match p {
                    MessageParameter::Paused(p) => sub.settings.paused = *p,
                    MessageParameter::LocationFilter(f) => {
                        sub.settings.filter = *f;
                        sub.live = SubscriptionRange::new(*f, msg.largest_object().or(sub.largest));
                    }
                    _ => {}
                }
            }
            sub.largest = sub.largest.max(msg.largest_object());
            self.pending_events
                .push(super::MoqtSessionEvent::PublishStateNotified {
                    request_id: id,
                    state: msg,
                });
        }
    }

    /// §12.1 scopes the failure to the sending publisher and full track
    /// name. Include pending subscriptions, all aliases and standalone
    /// FETCHes. Retiring a parent already stops its associated Fills.
    pub(super) fn cancel_malformed_track(&mut self, track: &FullTrackName) {
        let affected: Vec<_> = self
            .subscriptions
            .iter()
            .filter_map(|(&id, sub)| {
                (sub.role == Role::Subscriber && sub.track == *track)
                    .then_some((id, sub.phase.alias().is_some()))
            })
            .chain(self.inbound_fetches.iter().filter_map(|(&id, fetch)| {
                (fetch.subscription.is_none() && fetch.track == *track).then_some((id, false))
            }))
            .collect();
        for (request_id, established) in affected {
            let peer = self.peer_req_id_to_stream.contains_key(&request_id);
            self.cancel_upstream(request_id, StreamResetErrorCode::MalformedTrack);
            let event = if established && self.cfg.object_mode == ObjectMode::Opaque {
                // The relay also has to withdraw the cache and terminate
                // downstream readers. Preserve the offending source ID.
                MoqtSessionEvent::Object {
                    request_id,
                    event: ObjectEvent::MalformedTrack,
                }
            } else if peer {
                MoqtSessionEvent::RequestCancelled { request_id }
            } else {
                MoqtSessionEvent::RequestRejected {
                    request_id,
                    error_code: RequestErrorCode::MalformedTrack,
                    retry_after: None,
                    reason_bytes: 0,
                }
            };
            self.pending_events.push(event);
        }
    }

    /// The retained alias indicates a late stream. Do not rebind it to a
    /// different request or consume that request's bounded pre-alias budget.
    pub(super) fn retire_request(&mut self, id: RequestId) {
        self.close_discovery(id);
        if let Some(sub) = self.subscriptions.remove(&id) {
            match (sub.role, sub.phase.alias()) {
                (Role::Subscriber, Some(alias)) => self.retire_inbound_alias(id, alias),
                (Role::Publisher, Some(alias)) => self.cancel_outbound_subgroups(alias),
                (_, None) => {}
            }
        }
        let fetches: Vec<_> = self
            .inbound_fetches
            .iter()
            .filter_map(|(&key, f)| (key == id || f.subscription == Some(id)).then_some(key))
            .collect();
        for key in fetches {
            self.inbound_fetches.remove(&key);
            self.evict_inbound_fetch_streams(key);
        }
        let sends: Vec<_> = self
            .outbound_fetches
            .iter()
            .filter_map(|(&key, f)| (key == id || f.subscription == Some(id)).then_some(key))
            .collect();
        for key in sends {
            self.cancel_outbound_fetch(key);
        }
    }

    /// STOP_SENDING for one fill does not cancel the live subscription.
    pub fn cancel_fill(&mut self, id: RequestId) -> bool {
        let Some(fetch) = self.inbound_fetches.get(&id) else {
            return false;
        };
        let Some(subscription) = fetch.subscription else {
            return false;
        };
        let stream = fetch.stream_id;
        self.inbound_fetches.remove(&id);
        self.evict_inbound_fetch_streams(id);
        if let Some(stream_id) = stream {
            self.end_inbound_stream(subscription, stream_id);
        }
        true
    }
}
