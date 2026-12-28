//! Session half of the relay. Only this owner sees a mutable protocol engine.
//! Commands are FIFO even when a response and its first objects arrive together.
use super::*;
use moq_proto::moqt_engine::{ForwardedObject, ForwardingDeadlines};

pub(super) enum Start {
    Subscribe(FullTrackName, SubscriberPriority, Option<u64>),
    Fetch(
        FullTrackName,
        LocationFilter,
        SubscriberPriority,
        GroupOrder,
        Deadline,
    ),
    Status(FullTrackName, Deadline),
    Offer(FullTrackName, Vec<Param>, Properties),
}

impl Start {
    fn issue(self, engine: &mut Engine) -> Option<RequestId> {
        match self {
            Self::Subscribe(track, priority, new_group) => engine.send_subscribe(
                track,
                priority,
                Some(GroupOrder::Ascending),
                LocationFilter::None,
                new_group.into_iter().map(Param::NewGroupRequest).collect(),
            ),
            Self::Status(track, deadline) => {
                if deadline <= Deadline::now() {
                    return None;
                }
                engine.send_track_status(track, vec![])
            }
            Self::Fetch(track, filter, priority, order, deadline) => {
                // Time queued behind other actions consumes the same budget.
                let remaining = deadline.saturating_duration_since(Deadline::now());
                if remaining.is_zero() {
                    return None;
                }
                engine.send_fetch(
                    track,
                    filter,
                    priority,
                    order,
                    vec![Param::FillTimeout(remaining)],
                )
            }
            Self::Offer(track, params, props) => {
                engine.send_publish(track, params, props).map(|(id, _)| id)
            }
        }
        .ok()
    }
}

/// A publication offer fixes the live selection before the transport
/// assigns its Request ID. Attach that ID only when dispatching to the peer.
pub(super) enum Live {
    Object(
        ForwardedObject,
        SubscriberPriority,
        GroupOrder,
        Option<Deadline>,
        ForwardingDeadlines,
    ),
    Boundary(
        (
            moq_formats::primitives::GroupId,
            moq_formats::primitives::SubgroupId,
        ),
        Option<Instant>,
        Option<Reset>,
    ),
}

impl Live {
    pub(super) fn bytes(&self) -> usize {
        match self {
            Self::Object(object, ..) => object.payload.len() + object.raw_properties.len(),
            Self::Boundary(..) => size_of::<Action>(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UpstreamUpdate {
    Resume(Option<u64>),
    NewGroup(u64),
}

impl UpstreamUpdate {
    pub(super) fn new_group(self) -> Option<u64> {
        match self {
            Self::Resume(group) => group,
            Self::NewGroup(group) => Some(group),
        }
    }

    pub(super) fn parameters(self) -> Vec<Param> {
        let mut params = match self {
            Self::Resume(_) => vec![
                Param::Paused(false),
                Param::LocationFilter(LocationFilter::None),
            ],
            Self::NewGroup(_) => Vec::new(),
        };
        params.extend(self.new_group().map(Param::NewGroupRequest));
        params
    }
}

pub(super) enum Action {
    Start(Ticket, Start),
    Reject(RequestId, Option<RequestId>, Code, &'static str),
    Namespace(RequestId),
    Publish(RequestId, FullTrackName, TrackAlias),
    Subscribe(RequestId, FullTrackName, Option<Location>, Properties),
    Update(RequestId, RequestId, Option<Location>),
    UpstreamUpdate(RequestId, UpstreamUpdate),
    Status(RequestId, Option<Location>, Properties, Option<Deadline>),
    Discovery(RequestId, Option<RequestId>),
    Announce(RequestId, TrackNamespace, bool),
    Skipped(RequestId, FullTrackName),
    EndDiscovery(RequestId),
    Live(RequestId, Live),
    History(Box<fetch::Reply>),
    AbortFill(RequestId),
    MalformedFetches(Box<[RequestId]>),
    Done(RequestId, Done),
    Cancel(RequestId, Reset),
}

impl Action {
    pub(super) fn bytes(&self) -> usize {
        match self {
            Self::Live(_, delivery) => delivery.bytes(),
            Self::History(reply) => reply.bytes(),
            Self::MalformedFetches(ids) => size_of::<Self>() + std::mem::size_of_val(ids.as_ref()),
            // Every control message has a 16-bit payload length. Bound the
            // queue even for large properties, names and nested parameters.
            Self::Subscribe(..) | Self::Publish(..) | Self::Status(..) | Self::Start(..) => {
                u16::MAX as usize
            }
            _ => size_of::<Self>(),
        }
    }
}

impl Session {
    pub(in crate::session) fn counts(&self) -> (usize, usize) {
        (self.readers.len(), self.publishers.len())
    }

    pub(super) fn submit(&self, command: Command, charge: usize) {
        if let Ok(slot) = self.slots.clone().try_acquire_owned()
            && let Ok(charge) = u32::try_from(charge)
            && let Ok(bytes) = self.budget.clone().try_acquire_many_owned(charge)
            && self
                .tx
                .try_send(Input::Command(
                    self.id,
                    Envelope {
                        value: command,
                        expiry: None,
                        _bytes: bytes,
                    },
                    slot,
                ))
                .is_ok()
        {
            return;
        }
        self.stop.cancel();
    }

    pub(in crate::session) fn dispatch(&mut self, _: &mut Engine, now: Instant, event: Event) {
        if self.stop.is_cancelled() {
            return;
        }
        let charge = match &event {
            Event::SetupCompleted { version } => {
                if let Some(obs) = &mut self.obs {
                    obs.on_setup_completed(now, version.to_string());
                }
                return;
            }
            Event::RequestCancelled { request_id }
            | Event::Object {
                request_id,
                event: ObjectEvent::MalformedTrack,
            }
            | Event::PublishDone { request_id, .. }
            | Event::RequestRejected { request_id, .. } => {
                self.readers.remove(request_id);
                self.publishers.remove(request_id);
                size_of::<Event>()
            }
            Event::PublishAccepted {
                request_id,
                track_alias,
                ..
            } => {
                self.readers.insert(*request_id, *track_alias);
                size_of::<Event>()
            }
            Event::ServerSubscribeAccepted { request_id, .. } => {
                self.publishers.insert(*request_id);
                u16::MAX as usize
            }
            Event::Object {
                event: ObjectEvent::Started { .. },
                ..
            } => size_of::<Event>(),
            Event::Object {
                event: ObjectEvent::Live { object, .. },
                ..
            } => object.raw_properties.len() + object.payload.len(),
            Event::Object {
                event:
                    ObjectEvent::Fetched {
                        record,
                        raw_properties,
                        ..
                    },
                ..
            } => size_of::<Event>().saturating_add(history::record_bytes(record, raw_properties)),
            _ => u16::MAX as usize,
        };
        self.submit(Command::Event(Box::new(event)), charge);
    }

    pub(in crate::session) async fn progress(
        &mut self,
        engine: Option<&mut Engine>,
    ) -> ControlFlow<&'static str> {
        let envelope = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return ControlFlow::Break("object_relay_congested"),
            value = self.actions.recv(), if engine.is_some() => value,
        };
        let (Some(envelope), Some(engine)) = (envelope, engine) else {
            return ControlFlow::Break("object_relay_closed");
        };
        if envelope.expiry.is_some_and(|at| at <= Deadline::now()) {
            self.expired(engine, envelope.value);
        } else {
            self.apply(engine, envelope.value);
        }
        ControlFlow::Continue(())
    }

    fn retired(&mut self, id: RequestId, code: Done) {
        self.readers.remove(&id);
        self.publishers.remove(&id);
        self.submit(Command::Retired(id, code), size_of::<Command>());
    }

    // No grant may outlive a blocked connection's queue. End a discovery
    // whose announcement could not be delivered, rather than sending a
    // later NAMESPACE_DONE for a name this peer never received.
    fn expired(&mut self, engine: &mut Engine, action: Action) {
        match action {
            Action::Start(ticket, _) => {
                self.submit(Command::Started { ticket, id: None }, size_of::<Command>())
            }
            Action::Skipped(..) => {}
            Action::Announce(id, ..) => {
                engine.finish_discovery(id);
                self.retired(id, Done::ExpiredAuthToken);
            }
            Action::Discovery(id, Some(update)) => {
                engine.reject_discovery_update(id, update, Code::ExpiredAuthToken);
                self.retired(id, Done::ExpiredAuthToken);
            }
            Action::UpstreamUpdate(id, _) => {
                engine.cancel_upstream(id, Reset::Cancelled);
                self.retired(id, Done::ExpiredAuthToken);
            }
            Action::Update(id, update, _) => {
                engine.reject_update(id, update, Code::ExpiredAuthToken);
                self.retired(id, Done::ExpiredAuthToken);
            }
            Action::Subscribe(id, ..)
            | Action::Namespace(id)
            | Action::Publish(id, ..)
            | Action::Discovery(id, None) => {
                engine.reject_request(id, Code::ExpiredAuthToken, "grant expired");
                self.retired(id, Done::ExpiredAuthToken);
            }
            _ => self.stop.cancel(),
        }
    }

    fn apply(&mut self, engine: &mut Engine, action: Action) {
        match action {
            Action::Start(ticket, start) => {
                let id = start.issue(engine);
                self.submit(Command::Started { ticket, id }, size_of::<Command>());
            }
            Action::Reject(id, None, code, reason) => engine.reject_request(id, code, reason),
            Action::Reject(update, Some(id), code, _) => {
                if engine.discovery_update_active(id, update) {
                    engine.reject_discovery_update(id, update, code);
                } else {
                    engine.reject_update(id, update, code);
                }
            }
            Action::Namespace(id) => engine.accept_publish_namespace(id),
            Action::Publish(id, name, alias) => {
                if engine.peer_request_active(id) {
                    engine.accept_publish(id, name, alias);
                    if engine.peer_request_active(id) {
                        self.publishers.insert(id);
                        self.submit(Command::Confirmed(id), size_of::<Command>());
                    } else {
                        self.retired(id, Done::InternalError);
                    }
                } else {
                    self.retired(id, Done::InternalError);
                }
            }
            Action::Subscribe(id, name, largest, properties) => {
                if let Some(alias) = engine.accept_subscribe(id, &name, largest, properties) {
                    self.readers.insert(id, alias);
                } else {
                    self.retired(id, Done::InternalError);
                }
            }
            Action::UpstreamUpdate(id, change) => {
                if let Ok(Some(update_id)) = engine.send_request_update(id, change.parameters()) {
                    self.submit(
                        Command::UpdateStarted {
                            request_id: id,
                            update_id,
                        },
                        size_of::<Command>(),
                    );
                } else {
                    engine.cancel_upstream(id, Reset::Cancelled);
                    self.retired(id, Done::InternalError);
                }
            }
            Action::Update(id, update, largest) => engine.accept_update(id, update, largest),
            Action::Status(id, largest, properties, expiry) => {
                if expiry.is_some_and(|end| end <= Deadline::now()) {
                    engine.reject_request(id, Code::ExpiredAuthToken, "grant expired");
                } else {
                    engine.accept_track_status(id, largest, properties);
                }
            }
            Action::Discovery(id, update) => {
                let accepted = match update {
                    Some(update) => engine.accept_discovery_update(id, update),
                    None => engine.accept_discovery(id),
                };
                if !accepted {
                    self.retired(id, Done::InternalError);
                }
            }
            Action::Announce(id, namespace, present) => {
                let sent = if present {
                    engine.send_namespace(id, &namespace, vec![])
                } else {
                    engine.send_namespace_done(id, &namespace)
                };
                if !sent {
                    engine.finish_discovery(id);
                    self.retired(id, Done::InternalError);
                }
            }
            Action::Skipped(id, track) => {
                engine.send_publish_skipped(id, &track);
            }
            Action::EndDiscovery(id) => engine.finish_discovery(id),
            Action::Live(id, Live::Object(object, priority, order, expiry, deadline)) => {
                let Some(&alias) = self.readers.get(&id) else {
                    return;
                };
                let failure = if expiry.is_some_and(|end| end <= Deadline::now()) {
                    Some(Done::ExpiredAuthToken)
                } else {
                    engine
                        .forward_object(alias, &object, priority, order, deadline)
                        .err()
                        .map(|_| Done::MalformedTrack)
                };
                if let Some(code) = failure {
                    engine.finish_subscription(id, code);
                    self.retired(id, code);
                }
            }
            Action::Live(id, Live::Boundary((group_id, subgroup_id), deadline, reset)) => {
                let Some(&track_alias) = self.readers.get(&id) else {
                    return;
                };
                let key = OutboundSubgroupKey {
                    track_alias,
                    group_id,
                    subgroup_id,
                };
                if let Some(code) = reset {
                    engine.reset_subgroup_stream(key, code);
                } else {
                    engine.finish_subgroup_stream(key, deadline);
                }
            }
            Action::History(reply) => {
                // The driver owns completed sends until FIN ACK or reset.
                // Bound the index by those still live at the next insertion.
                self.history_flights
                    .retain(|&id, _| engine.has_outbound_fetch(id));
                if let Some((id, flight)) = reply.deliver(engine) {
                    self.history_flights.insert(id, flight);
                }
            }
            Action::MalformedFetches(ids) => {
                for id in ids {
                    self.history_flights.remove(&id);
                    engine.fail_malformed_fetch(id);
                }
            }
            Action::AbortFill(id) => engine.abort_fill(id),
            Action::Done(id, code) => {
                engine.finish_subscription(id, code);
                self.readers.remove(&id);
            }
            Action::Cancel(id, code) => {
                engine.cancel_upstream(id, code);
                self.publishers.remove(&id);
                self.readers.remove(&id);
            }
        }
    }
}
