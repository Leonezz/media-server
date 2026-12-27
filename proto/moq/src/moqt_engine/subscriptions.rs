//! Ownership shared by subscriptions established with SUBSCRIBE or PUBLISH.
//! An update uses the original stream and a new ID. A fill keeps that ID for
//! its entire lifetime, even after the update response releases its credit.
mod aliases;
mod delivery;
mod inbound;
mod updates;

use std::{
    collections::{HashSet, VecDeque},
    time::{Duration, Instant},
};

use moq_adapter::egress::{SubscriptionRange, SubscriptionSettings};
use moq_formats::{
    primitives::{FullTrackName, Location, PublisherPriority, RequestId, TrackAlias},
    transport::{
        error_codes::{PublishDoneCode, RequestErrorCode},
        messages::{PublishStateNotifyMessage, RequestUpdateMessage},
        params::{LocationFilter, MessageParameter, TrackPropertySummary},
    },
};
use moq_quinn_proto::StreamId;

use super::{MAX_PENDING_STREAMS, MoqtSessionEngine};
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
    // Resolve relative filters against the acceptance snapshot once. A
    // later status notification or a fill must not move the live boundary.
    live: SubscriptionRange,
    dynamic_groups: bool,
    default_priority: PublisherPriority,
    largest: Option<Location>,
    initial_fill: Option<LocationFilter>,
    sent: VecDeque<SentUpdate>,
    received: VecDeque<(RequestUpdateMessage, Option<RequestErrorCode>)>,
    // Stream IDs are retained only while their owner is still processing them.
    seen: u64,
    open: HashSet<StreamId>,
    drain_timeout: Duration,
}

#[derive(Debug)]
struct SentUpdate {
    id: RequestId,
    fill: Option<LocationFilter>,
    location: Option<LocationFilter>,
}

impl Subscription {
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
        let fill = settings.fill(params.iter().find_map(|p| match p {
            MessageParameter::FillParameters(inner) => Some(inner.as_slice()),
            _ => None,
        }));
        let initial_fill = fill.map(|fill| fill.filter);
        if let Some(fill) = fill
            && role == Role::Subscriber
        {
            self.register_fetch(id, track.clone(), Some(id), fill.order)?;
        }
        let drain_timeout = params
            .iter()
            .filter_map(|p| match p {
                MessageParameter::ObjectDeliveryTimeout(d)
                | MessageParameter::SubgroupDeliveryTimeout(d) => Some(*d),
                _ => None,
            })
            .max()
            .unwrap_or(self.cfg.setup_timeout);
        self.subscriptions.insert(
            id,
            Subscription {
                track,
                role,
                phase: Phase::Pending,
                settings,
                live: SubscriptionRange::new(settings.filter, None),
                dynamic_groups: false,
                default_priority: PublisherPriority::default(),
                largest: None,
                initial_fill,
                sent: VecDeque::new(),
                received: VecDeque::new(),
                seen: 0,
                open: HashSet::new(),
                drain_timeout,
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
        sub.dynamic_groups = properties.dynamic_groups;
        sub.default_priority = properties.default_publisher_priority;
        sub.drain_timeout = sub
            .drain_timeout
            .max(properties.subgroup_delivery_timeout.unwrap_or_default())
            .max(properties.object_delivery_timeout.unwrap_or_default());
        if let Some(filter) = sub.initial_fill.take() {
            if SubscriptionRange::fill(filter, largest).is_none() {
                self.cancel_fill(id);
            } else if sub.role == Role::Publisher {
                self.expect_outbound_fill(id, id);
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
            .is_some_and(|filter| SubscriptionRange::fill(filter, sub.largest).is_none())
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
        if sub
            .initial_fill
            .take()
            .is_some_and(|f| SubscriptionRange::fill(f, sub.largest).is_some())
        {
            self.expect_outbound_fill(id, id);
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
            sub.dynamic_groups = properties.dynamic_groups;
            sub.default_priority = properties.default_publisher_priority;
            sub.drain_timeout = sub
                .drain_timeout
                .max(properties.subgroup_delivery_timeout.unwrap_or_default())
                .max(properties.object_delivery_timeout.unwrap_or_default());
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

    /// The retained alias indicates a late stream. Do not rebind it to a
    /// different request or consume that request's bounded pre-alias budget.
    pub(super) fn retire_request(&mut self, id: RequestId) {
        self.close_discovery(id);
        if let Some(sub) = self.subscriptions.remove(&id) {
            match (sub.role, sub.phase.alias()) {
                (Role::Subscriber, Some(alias)) => self.retire_inbound_alias(id, alias),
                (Role::Publisher, Some(alias)) => self.cancel_outbound_subgroups(alias),
                // A queued PUBLISH reserved its alias before the peer replied.
                (Role::Publisher, None) => self.forget_pending_alias(id, &sub.track),
                (Role::Subscriber, None) => {}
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
