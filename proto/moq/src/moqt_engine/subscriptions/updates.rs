//! The bidi stream determines the owner. Only its FIFO head can be granted,
//! rejected or acknowledged. No application task can reorder a later update
//! ahead of a pending access check for the same subscription.
use moq_adapter::egress::SubscriptionRange;
use moq_formats::{
    primitives::{Location, RequestId},
    transport::{
        error_codes::{PublishDoneCode, RequestErrorCode, SessionErrorCode},
        messages::{
            MSG_PUBLISH, MSG_REQUEST_UPDATE, MSG_SUBSCRIBE, RequestErrorMessage, RequestOkMessage,
            RequestStreamMessage, RequestUpdateMessage,
        },
        params::MessageParameter,
    },
};
use moq_quinn_proto::StreamId;

use super::{MAX_PENDING_STREAMS, MoqtSessionEngine, Phase, Role, SentUpdate};
use crate::{
    errors::{MoqProtoError, MoqProtoResult},
    moqt_engine::{MoqtSessionEvent, MoqtTransportAction, TokenScope},
};

impl MoqtSessionEngine {
    pub(in crate::moqt_engine) fn request_stream(&self, id: RequestId) -> Option<StreamId> {
        self.local
            .stream(id)
            .or_else(|| self.peer_req_id_to_stream.get(&id).copied())
    }

    pub(in crate::moqt_engine) fn update_target(&self, id: RequestId) -> Option<(StreamId, u64)> {
        let sub = self.subscriptions.get(&id)?;
        if !matches!(sub.phase, Phase::Active(_)) {
            return None;
        }
        let kind = if (sub.role == Role::Subscriber) == self.local.contains(id) {
            MSG_SUBSCRIBE
        } else {
            MSG_PUBLISH
        };
        Some((self.request_stream(id)?, kind))
    }

    pub(in crate::moqt_engine) fn update_credit(&self, id: RequestId) -> bool {
        self.subscriptions
            .get(&id)
            .is_some_and(|s| s.sent.len() < self.control.update_limit())
    }

    pub(in crate::moqt_engine) fn has_outgoing_updates(&self, id: RequestId) -> bool {
        self.subscriptions
            .get(&id)
            .is_some_and(|s| !s.sent.is_empty())
    }

    pub(in crate::moqt_engine) fn commit_update(
        &mut self,
        id: RequestId,
        update: &RequestUpdateMessage,
    ) -> MoqProtoResult<()> {
        let sub = self
            .subscriptions
            .get(&id)
            .ok_or(MoqProtoError::RequestUnavailable)?;
        if sub.role == Role::Publisher {
            // Only the publisher that initiated PUBLISH can update its
            // credentials. A SUBSCRIBE responder cannot initiate an update.
            if !self.local.contains(id)
                || !update
                    .parameters
                    .iter()
                    .all(|p| matches!(p, MessageParameter::AuthorizationToken(_)))
            {
                return Err(MoqProtoError::Protocol("invalid publisher update"));
            }
            self.subscriptions
                .get_mut(&id)
                .expect("checked publisher")
                .sent
                .push_back(SentUpdate {
                    id: update.request_id,
                    fill: None,
                    location: None,
                });
            return Ok(());
        }
        if !sub.dynamic_groups
            && update
                .parameters
                .iter()
                .any(|p| matches!(p, MessageParameter::NewGroupRequest(_)))
        {
            return Err(MoqProtoError::Protocol(
                "track does not support dynamic groups",
            ));
        }
        let settings = sub.settings.updated(update);
        let fill = settings.fill(update.fill_parameters());
        if let Some(fill) = fill {
            self.register_fetch(
                update.request_id,
                sub.track.clone(),
                Some(id),
                Some(fill.order),
            )?;
        }
        let sub = self
            .subscriptions
            .get_mut(&id)
            .expect("checked subscription");
        sub.settings = settings;
        sub.sent.push_back(SentUpdate {
            id: update.request_id,
            fill: fill.map(|f| f.filter),
            location: update.parameters.iter().find_map(|p| match p {
                MessageParameter::LocationFilter(f) => Some(*f),
                _ => None,
            }),
        });
        Ok(())
    }

    pub(in crate::moqt_engine) fn receive_update(
        &mut self,
        id: RequestId,
        mut update: RequestUpdateMessage,
    ) {
        if !self.register_peer_id(update.request_id) {
            return;
        }
        let Some(sub) = self.subscriptions.get(&id) else {
            return self.fail_session(
                SessionErrorCode::UnexpectedMessage,
                "update without subscription",
            );
        };
        let kind = if (sub.role == Role::Subscriber) == self.local.contains(id) {
            MSG_SUBSCRIBE
        } else {
            MSG_PUBLISH
        };
        if let Err(error) = update.validate_for(kind) {
            return self.fail_decode(error, "moq.request_update");
        }
        let scope = match sub.role {
            Role::Publisher => TokenScope::Play(sub.track.namespace.clone()),
            Role::Subscriber => TokenScope::Publish(sub.track.namespace.clone()),
        };
        let auth_error = match self.receive_update_tokens(scope, &mut update) {
            Ok(()) => None,
            Err(_) if self.closed => return,
            Err(code) => Some(code),
        };
        let sub = self.subscriptions.get_mut(&id).expect("known subscription");
        if !matches!(sub.phase, Phase::Pending | Phase::Active(_)) {
            return;
        }
        if sub.received.len() >= MAX_PENDING_STREAMS {
            return self.fail_session(
                SessionErrorCode::InternalError,
                "pending update budget exhausted",
            );
        }
        let dispatch = sub.received.is_empty() && matches!(sub.phase, Phase::Active(_));
        sub.received.push_back((update, auth_error));
        if dispatch {
            self.dispatch_update(id);
        }
    }

    pub(super) fn dispatch_update(&mut self, id: RequestId) {
        let Some(sub) = self.subscriptions.get(&id) else {
            return;
        };
        let Some((update, error)) = sub.received.front() else {
            return;
        };
        if let Some(code) = error {
            return self.reject_update(id, update.request_id, *code);
        }
        if let Err(code) = MessageParameter::validate_filter_ranges(&update.parameters, 0) {
            return self.reject_update(id, update.request_id, code);
        }
        if sub.role == Role::Subscriber {
            // A publisher may refresh its grant, but must not use this stream
            // to override the subscriber's selection or to change identities.
            return self.reject_update(id, update.request_id, RequestErrorCode::NotSupported);
        }
        self.pending_events
            .push(MoqtSessionEvent::SubscriptionUpdated {
                request_id: id,
                update: update.clone(),
            });
    }

    /// A publisher ending its track must first resolve updates received
    /// before shutdown, including one still awaiting authorization (§9.5).
    pub fn has_pending_update(&self, id: RequestId) -> bool {
        self.subscriptions
            .get(&id)
            .is_some_and(|sub| matches!(sub.phase, Phase::Active(_)) && !sub.received.is_empty())
    }

    pub fn update_active(&self, id: RequestId, update_id: RequestId) -> bool {
        self.subscriptions.get(&id).is_some_and(|s| {
            matches!(s.phase, Phase::Active(_))
                && s.received
                    .front()
                    .is_some_and(|(u, _)| u.request_id == update_id)
        })
    }

    pub fn accept_update(
        &mut self,
        id: RequestId,
        update_id: RequestId,
        largest: Option<Location>,
    ) {
        if !self.update_active(id, update_id) {
            return;
        }
        let Some(sid) = self.request_stream(id) else {
            return;
        };
        let sub = self
            .subscriptions
            .get_mut(&id)
            .expect("active subscription");
        let (update, _) = sub.received.pop_front().expect("head update");
        let previous_priority = sub.settings.priority;
        sub.settings = sub.settings.updated(&update);
        sub.largest = sub.largest.max(largest);
        // §5.1.1. Only the driver knows when the first bytes have entered
        // Quinn. A queued open still has no transport stream ID.
        if sub.settings.priority != previous_priority
            && let Phase::Active(track_alias) = sub.phase
            && self
                .outbound_subgroups
                .iter()
                .any(|(key, stream)| key.track_alias == track_alias && stream.stream_id.is_none())
        {
            self.pending_actions
                .push(MoqtTransportAction::SetPendingSubgroupPriority {
                    track_alias,
                    subscriber: sub.settings.priority,
                });
        }
        if let Some(fill) = sub.settings.fill(update.fill_parameters())
            && SubscriptionRange::fill(fill.filter, largest).is_some()
        {
            self.expect_outbound_fill(id, update_id, fill.priority);
        }
        let ok = RequestStreamMessage::RequestOk(RequestOkMessage {
            parameters: largest
                .map(MessageParameter::LargestObject)
                .into_iter()
                .collect(),
            track_properties: vec![],
        });
        if self.write_response(sid, ok, false) {
            self.dispatch_update(id);
        }
    }

    pub fn reject_update(&mut self, id: RequestId, update_id: RequestId, code: RequestErrorCode) {
        if !self.update_active(id, update_id) {
            return;
        }
        let Some(sid) = self.request_stream(id) else {
            return;
        };
        let publisher = self.subscriptions[&id].role == Role::Publisher;
        let err = RequestStreamMessage::RequestError(RequestErrorMessage {
            error_code: code,
            retry_interval_ms: None,
            reason_phrase: String::new(),
            details: vec![],
        });
        // Keep the subscriber's receiving half alive for the publisher's
        // mandatory final message, even when the original request was PUBLISH.
        if self.write_response(sid, err, false) {
            self.terminate_failed_update(id, publisher);
        }
    }

    fn terminate_failed_update(&mut self, id: RequestId, publisher: bool) {
        let Some(sub) = self.subscriptions.get_mut(&id) else {
            return;
        };
        let Phase::Active(alias) = sub.phase else {
            return;
        };
        sub.received.clear();
        if publisher {
            // Stop the application producer as well as pending QUIC opens.
            // The publisher owes PUBLISH_DONE for either direction of PUBLISH.
            self.cancel_outbound_subgroups(alias);
            let fills: Vec<_> = self
                .outbound_fetches
                .iter()
                .filter_map(|(&key, f)| (f.subscription == Some(id)).then_some(key))
                .collect();
            for key in fills {
                self.cancel_outbound_fetch(key);
            }
            self.finish_subscription(id, PublishDoneCode::UpdateFailed);
            self.pending_events
                .push(MoqtSessionEvent::RequestCancelled { request_id: id });
        } else {
            // PUBLISH is bidirectional. Rejecting an update on the peer's
            // queue does not reject our own requests. Their responses may
            // already follow that update on the very same byte stream.
            sub.phase = Phase::AwaitingDone(alias);
        }
    }

    /// Only updates that never received an OK lose their provisional fill.
    /// Previously accepted fills still count toward PUBLISH_DONE (§9.9).
    pub(super) fn discard_unanswered_updates(&mut self, id: RequestId) {
        let Some(sub) = self.subscriptions.get_mut(&id) else {
            return;
        };
        for update in std::mem::take(&mut sub.sent) {
            if update.fill.is_some() {
                self.cancel_fill(update.id);
            }
        }
    }

    pub(in crate::moqt_engine) fn update_response(
        &mut self,
        id: RequestId,
        msg: RequestStreamMessage,
    ) {
        let Some(SentUpdate {
            id: update_id,
            fill,
            location,
        }) = self
            .subscriptions
            .get_mut(&id)
            .and_then(|s| s.sent.pop_front())
        else {
            return self.fail_session(
                SessionErrorCode::UnexpectedMessage,
                "response without a pending update",
            );
        };
        match msg {
            RequestStreamMessage::RequestOk(ok) => {
                if let Err(error) = ok.validate_for(MSG_REQUEST_UPDATE) {
                    return self.fail_decode(error, "moq.update_ok");
                }
                let largest_object = ok.largest_object();
                if let Some(filter) = location {
                    let sub = self.subscriptions.get_mut(&id).expect("pending update");
                    sub.live = SubscriptionRange::new(filter, largest_object);
                    sub.largest = sub.largest.max(largest_object);
                }
                if fill.is_some_and(|f| SubscriptionRange::fill(f, largest_object).is_none()) {
                    self.cancel_fill(update_id);
                }
                self.pending_events.push(MoqtSessionEvent::RequestUpdated {
                    request_id: id,
                    update_id,
                    largest_object,
                });
            }
            RequestStreamMessage::RequestError(error) => {
                if let Err(error) = error.validate_for(MSG_REQUEST_UPDATE) {
                    return self.fail_decode(error, "moq.update_error");
                }
                let publisher = self.subscriptions[&id].role == Role::Publisher;
                self.cancel_fill(update_id);
                // A single ERROR can cover several coalesced updates in
                // this direction (§9.5). None of their fills can start.
                self.discard_unanswered_updates(id);
                self.terminate_failed_update(id, publisher);
                self.pending_events.push(MoqtSessionEvent::RequestRejected {
                    request_id: update_id,
                    error_code: error.error_code.effective(),
                    retry_after: error
                        .retry_interval_ms
                        .map(std::time::Duration::from_millis),
                    reason_bytes: error.reason_phrase.len(),
                });
            }
            _ => self.fail_session(
                SessionErrorCode::UnexpectedMessage,
                "invalid update response",
            ),
        }
    }
}
