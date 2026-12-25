use std::collections::HashMap;

use quinn_proto::StreamId;
use tokio_util::bytes::{Bytes, BytesMut};

use moq_formats::{
    primitives::{
        FullTrackName, Location, RequestId, SubscriberPriority, TrackAlias, TrackNamespace,
    },
    transport::{
        error_codes::SessionErrorCode,
        messages::{
            FetchMode, FetchRequest, PublishNamespaceRequest, PublishRequest, RequestStreamMessage,
            RequestUpdateMessage, SubscribeRequest,
        },
        params::{GroupOrder, MessageParameter, SubscriptionFilter},
    },
};
use wire_codec::WireEncode;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{
    INITIAL_MAX_PEER_REQUEST_ID, MoqtControlTrace, MoqtSessionEngine, MoqtSessionEvent,
    MoqtTransportAction, decode_request_messages, request_msg_kind,
};
use crate::{
    errors::{MoqProtoError, MoqProtoResult},
    underlay_engine::MoqEndpointRole,
};

fn encode_request(msg: &RequestStreamMessage) -> MoqProtoResult<Bytes> {
    msg.encode_to_bytes()
        .ctx(MoqProtoError::EncodeRequest, |error| {
            frame!(
                "moq.encode_request",
                method = request_msg_kind(msg),
                request_id = msg.request_id().0
            )
            .with_reason(error.diagnostic())
        })
}

/// The request ID is available immediately. QUIC assigns a stream only when
/// credit is available, so a pending open must itself be cancellable.
#[derive(Debug)]
pub(super) struct LocalRequests {
    pub(super) next: RequestId,
    pub(super) limit: RequestId,
    by_id: HashMap<RequestId, LocalRequest>,
    by_stream: HashMap<StreamId, RequestId>,
}

#[derive(Debug)]
struct LocalRequest {
    stream_id: Option<StreamId>,
    buf: BytesMut,
    trace: Option<(&'static str, Bytes)>,
    state: RequestState,
}

#[derive(Debug)]
enum RequestState {
    Subscribe {
        track: FullTrackName,
        accepted: bool,
    },
    /// Retained until peer FIN/RESET so a racing `SUBSCRIBE_OK` can retire its `TrackAlias`.
    CancelledSubscribe {
        track: FullTrackName,
    },
    Publishing(FullTrackName, TrackAlias),
    Announcing(TrackNamespace),
    Fetching,
    FetchAccepted,
    Published,
}

impl RequestState {
    fn awaiting_response(&self) -> bool {
        matches!(
            self,
            Self::Subscribe {
                accepted: false,
                ..
            } | Self::Publishing(..)
                | Self::Announcing(_)
                | Self::Fetching
        )
    }
}

impl LocalRequests {
    pub(super) fn new(role: MoqEndpointRole) -> Self {
        Self {
            next: match role {
                MoqEndpointRole::Client => RequestId::CLIENT_INITIAL,
                MoqEndpointRole::Server => RequestId::SERVER_INITIAL,
            },
            limit: RequestId(INITIAL_MAX_PEER_REQUEST_ID),
            by_id: HashMap::new(),
            by_stream: HashMap::new(),
        }
    }

    fn next_id(&self) -> MoqProtoResult<RequestId> {
        (self.next < self.limit)
            .then_some(self.next)
            .ok_or(MoqProtoError::RequestUnavailable)
    }

    fn subscription(&self, id: RequestId) -> Option<&FullTrackName> {
        match &self.by_id.get(&id)?.state {
            RequestState::Subscribe { track, .. } => Some(track),
            _ => None,
        }
    }

    fn bind(&mut self, id: RequestId, sid: StreamId) -> Option<MoqtControlTrace> {
        let req = self.by_id.get_mut(&id)?;
        if req.stream_id.is_some() || self.by_stream.contains_key(&sid) {
            return None;
        }
        req.stream_id = Some(sid);
        self.by_stream.insert(sid, id);
        req.trace
            .take()
            .map(|(msg_kind, raw_bytes)| MoqtControlTrace {
                is_tx: true,
                stream_id: u64::from(sid),
                msg_kind,
                raw_bytes,
            })
    }

    fn stream(&self, id: RequestId) -> Option<StreamId> {
        let req = self.by_id.get(&id)?;
        if matches!(req.state, RequestState::CancelledSubscribe { .. }) {
            return None;
        }
        req.stream_id
    }

    fn remove(&mut self, id: RequestId) -> Option<LocalRequest> {
        let request = self.by_id.remove(&id)?;
        if let Some(sid) = request.stream_id {
            self.by_stream.remove(&sid);
        }
        Some(request)
    }

    pub(super) fn has_pending_subscribe_before(&self, end: RequestId) -> bool {
        self.by_id.iter().any(|(&id, req)| {
            id < end
                && matches!(
                    req.state,
                    RequestState::Subscribe {
                        accepted: false,
                        ..
                    }
                )
        })
    }

    pub(super) fn has_pending_subscribe_for_track_before(
        &self,
        track: &FullTrackName,
        end: RequestId,
    ) -> bool {
        self.by_id.iter().any(|(&id, req)| {
            id < end
                && matches!(
                    &req.state,
                    RequestState::Subscribe {
                        track: pending,
                        accepted: false,
                    } if pending == track
                )
        })
    }

    pub(super) fn clear(&mut self) {
        self.by_id.clear();
        self.by_stream.clear();
    }
}

impl MoqtSessionEngine {
    fn queue_local_bi_request(&mut self, msg: RequestStreamMessage) -> MoqProtoResult<RequestId> {
        if self.closed {
            return Err(MoqProtoError::Protocol("MOQT session closed"));
        }
        // Commit the ID, request state and trace only after successful encoding.
        let initial_bytes = encode_request(&msg)?;
        let id = msg.request_id();
        let next = id.next_id().ok_or(MoqProtoError::RequestUnavailable)?;
        let trace = self
            .record_wire_traces
            .then(|| (request_msg_kind(&msg), initial_bytes.clone()));
        let state = match msg {
            RequestStreamMessage::Subscribe(req) => RequestState::Subscribe {
                track: req.track,
                accepted: false,
            },
            RequestStreamMessage::PublishNamespace(req) => RequestState::Announcing(req.namespace),
            RequestStreamMessage::Publish(req) => {
                RequestState::Publishing(req.track, req.track_alias)
            }
            RequestStreamMessage::Fetch(req) => {
                let track = match req.mode {
                    FetchMode::Standalone { track, .. } => Some(track),
                    FetchMode::RelativeJoining {
                        joining_request_id, ..
                    }
                    | FetchMode::AbsoluteJoining {
                        joining_request_id, ..
                    } => self.local.subscription(joining_request_id).cloned(),
                };
                self.inbound_fetches.insert(id, track);
                RequestState::Fetching
            }
            _ => return Err(MoqProtoError::Protocol("invalid local request type")),
        };
        self.local.by_id.insert(
            id,
            LocalRequest {
                stream_id: None,
                buf: BytesMut::new(),
                trace,
                state,
            },
        );
        self.local.next = next;
        self.requests_tx += 1;
        self.pending_actions
            .push(MoqtTransportAction::OpenBiRequestStream {
                request_id: id,
                initial_bytes,
            });
        Ok(id)
    }

    /// Used by the driver to discard cancelled opens before consuming QUIC credit.
    pub(crate) fn awaiting_request_stream(&self, id: RequestId) -> bool {
        self.local
            .by_id
            .get(&id)
            .is_some_and(|req| req.stream_id.is_none())
    }

    /// Returns `true` while any locally initiated `SUBSCRIBE` has not yet received `SUBSCRIBE_OK`.
    pub fn has_pending_subscribe_accept(&self) -> bool {
        self.has_pending_subscribe_before(self.local.next)
    }

    pub(super) fn has_pending_subscribe_before(&self, end: RequestId) -> bool {
        self.local.has_pending_subscribe_before(end)
    }

    pub(super) fn alias_can_wait(&self, alias: TrackAlias, local_request_end: RequestId) -> bool {
        super::data_streams::alias_can_wait(
            self.role,
            &self.inbound_alias_to_track,
            &self.local,
            alias,
            local_request_end,
        )
    }

    /// Returns `true` while any locally initiated `SUBSCRIBE` or `FETCH` is still awaiting
    /// acceptance or any inbound `Subgroup` / `Fetch` data stream has not yet reached `FIN`.
    pub fn has_unsettled_pull_streams(&self) -> bool {
        self.has_pending_subscribe_accept()
            || self
                .local
                .by_id
                .values()
                .any(|req| matches!(req.state, RequestState::Fetching))
            || !self.inbound_fetches.is_empty()
            || !self.inbound_uni.is_empty()
    }

    /// Bind a newly allocated QUIC bidirectional stream requested via `OpenBiRequestStream`.
    pub fn register_opened_bi_stream(&mut self, request_id: RequestId, stream_id: StreamId) {
        if let Some(trace) = self.local.bind(request_id, stream_id) {
            self.wire_traces.push(trace);
        }
    }

    /// Initiate a `SUBSCRIBE` request using the local endpoint's parity (`even` on Client, `odd` on Server).
    pub fn send_subscribe(
        &mut self,
        track: FullTrackName,
        priority: SubscriberPriority,
        group_order: GroupOrder,
        filter: SubscriptionFilter,
        mut extra_params: Vec<MessageParameter>,
    ) -> MoqProtoResult<RequestId> {
        let req_id = self.local.next_id()?;

        let mut parameters = Vec::with_capacity(3 + extra_params.len());
        parameters.push(MessageParameter::SubscriberPriority(priority));
        if group_order != GroupOrder::Default {
            parameters.push(MessageParameter::GroupOrder(group_order));
        }
        parameters.push(MessageParameter::SubscriptionFilter(filter));
        parameters.append(&mut extra_params);

        let req = RequestStreamMessage::Subscribe(SubscribeRequest {
            request_id: req_id,
            track,
            parameters,
        });
        self.queue_local_bi_request(req)
    }

    /// Initiate a server-side `SUBSCRIBE` toward an upstream MoQ publisher (e.g. after `PUBLISH_NAMESPACE`).
    pub fn send_server_subscribe(
        &mut self,
        track: FullTrackName,
        priority: SubscriberPriority,
    ) -> MoqProtoResult<RequestId> {
        self.send_subscribe(
            track,
            priority,
            GroupOrder::Default,
            SubscriptionFilter::LatestObject,
            Vec::new(),
        )
    }

    /// Send a `REQUEST_UPDATE` (e.g. `MessageParameter::NewGroupRequest(1)`) on an active locally initiated request stream.
    pub fn send_request_update(
        &mut self,
        request_id: RequestId,
        parameters: Vec<MessageParameter>,
    ) -> MoqProtoResult<bool> {
        let Some(stream_id) = self.local.stream(request_id) else {
            return Ok(false);
        };
        let msg = RequestStreamMessage::RequestUpdate(RequestUpdateMessage {
            request_id,
            parameters,
        });
        let bytes = encode_request(&msg)?;
        self.record_tx_trace(stream_id, "REQUEST_UPDATE", &bytes);
        self.pending_actions.push(MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: false,
        });
        Ok(true)
    }

    /// Initiate a `FETCH` request (`Standalone`, `RelativeJoining`, or `AbsoluteJoining`).
    pub fn send_fetch(
        &mut self,
        mode: FetchMode,
        priority: SubscriberPriority,
        group_order: GroupOrder,
        parameters: Vec<MessageParameter>,
    ) -> MoqProtoResult<RequestId> {
        let req_id = self.local.next_id()?;
        let req = RequestStreamMessage::Fetch(FetchRequest {
            request_id: req_id,
            subscriber_priority: priority,
            group_order,
            mode,
            parameters,
        });
        self.queue_local_bi_request(req)
    }

    /// Initiate a client `PUBLISH_NAMESPACE` announcement.
    pub fn send_publish_namespace(
        &mut self,
        namespace: TrackNamespace,
        parameters: Vec<MessageParameter>,
    ) -> MoqProtoResult<RequestId> {
        let req_id = self.local.next_id()?;
        let req = RequestStreamMessage::PublishNamespace(PublishNamespaceRequest {
            request_id: req_id,
            namespace,
            parameters,
        });
        self.queue_local_bi_request(req)
    }

    /// Initiate a client `PUBLISH` request announcing a specific track and outbound `TrackAlias`.
    pub fn send_publish(
        &mut self,
        track: FullTrackName,
        track_alias: TrackAlias,
        group_order: GroupOrder,
        largest_location: Option<Location>,
        forward: bool,
        parameters: Vec<MessageParameter>,
    ) -> MoqProtoResult<RequestId> {
        let req_id = self.local.next_id()?;
        let req = RequestStreamMessage::Publish(PublishRequest {
            request_id: req_id,
            track,
            track_alias,
            group_order,
            largest_location,
            forward,
            parameters,
        });
        self.queue_local_bi_request(req)
    }

    /// Cancel a local request, including a request still waiting for QUIC stream credit.
    pub fn cancel_request(&mut self, request_id: RequestId) {
        if self.inbound_fetches.remove(&request_id).is_some() {
            self.evict_inbound_fetch_streams(request_id);
        }
        // A peer may FIN the successful response before the last data arrives.
        // Revoke the media binding even if the request stream is already gone.
        if let Some((&alias, binding)) = self
            .inbound_alias_to_track
            .iter_mut()
            .find(|(_, binding)| binding.request_id == Some(request_id))
        {
            binding.request_id = None;
            self.evict_subgroups(Some(alias));
        }
        self.finish_local_request(request_id, true);
    }

    fn finish_local_request(&mut self, id: RequestId, keep_tombstone: bool) {
        let Some(req) = self.local.remove(id) else {
            return;
        };
        let already_cancelled = matches!(req.state, RequestState::CancelledSubscribe { .. });
        let was_pending_subscribe = matches!(
            req.state,
            RequestState::Subscribe {
                accepted: false,
                ..
            }
        );
        // A successful FETCH may receive its response FIN well before the first
        // data object. Cancellation or rejection also invalidates that data.
        if matches!(req.state, RequestState::Fetching) {
            self.inbound_fetches.remove(&id);
        }
        if let Some(stream_id) = req.stream_id {
            if !already_cancelled {
                self.pending_actions.retain(|a| {
                    !matches!(a, MoqtTransportAction::WriteStream { stream_id: sid, .. } if *sid == stream_id)
                });
                self.pending_actions.push(MoqtTransportAction::WriteStream {
                    stream_id,
                    bytes: Bytes::new(),
                    fin: true,
                });
            }
            if keep_tombstone
                && let RequestState::Subscribe {
                    track,
                    accepted: false,
                } = req.state
            {
                self.local.by_stream.insert(stream_id, id);
                self.local.by_id.insert(
                    id,
                    LocalRequest {
                        stream_id: Some(stream_id),
                        buf: req.buf,
                        trace: None,
                        state: RequestState::CancelledSubscribe { track },
                    },
                );
            }
        } else {
            self.pending_actions.retain(|a| {
                !matches!(a, MoqtTransportAction::OpenBiRequestStream { request_id, .. } if *request_id == id)
            });
        }
        if was_pending_subscribe {
            self.evict_subgroups(None);
        }
    }

    pub(super) fn reset_local_stream(&mut self, stream_id: StreamId) {
        if let Some(&id) = self.local.by_stream.get(&stream_id) {
            if matches!(
                self.local.by_id.get(&id).map(|req| &req.state),
                Some(RequestState::CancelledSubscribe { .. })
            ) {
                self.local.remove(id);
            } else {
                self.reject_reset_request(id);
            }
        }
    }

    pub(super) fn reject_reset_request(&mut self, id: RequestId) {
        self.retire_request_binding(id);
        self.finish_local_request(id, false);
        self.pending_events.push(MoqtSessionEvent::RequestRejected {
            request_id: id,
            error_code: moq_formats::transport::error_codes::RequestErrorCode::InternalError,
            reason_bytes: 0,
        });
    }

    fn retire_request_binding(&mut self, request_id: RequestId) {
        if self.inbound_fetches.remove(&request_id).is_some() {
            self.evict_inbound_fetch_streams(request_id);
        }
        if let Some((&alias, binding)) = self
            .inbound_alias_to_track
            .iter_mut()
            .find(|(_, binding)| binding.request_id == Some(request_id))
        {
            binding.request_id = None;
            self.evict_subgroups(Some(alias));
        }
    }

    pub(super) fn process_local_initiated_req_stream(
        &mut self,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
    ) {
        let Some(&id) = self.local.by_stream.get(&stream_id) else {
            return;
        };
        let Some(req) = self.local.by_id.get_mut(&id) else {
            return;
        };
        let messages = match decode_request_messages(
            &mut req.buf,
            data,
            fin,
            stream_id,
            self.record_wire_traces.then_some(&mut self.wire_traces),
        ) {
            Ok(messages) => messages,
            Err(error) => return self.fail_decode(error, "moq.response"),
        };
        for msg in messages {
            if msg.request_id() != id {
                return self.fail_session(
                    SessionErrorCode::InvalidRequestId,
                    "peer replied with mismatched RequestId",
                );
            }
            let Some(req) = self.local.by_id.get_mut(&id) else {
                return;
            };
            match (msg, &mut req.state) {
                (
                    RequestStreamMessage::RequestError(_),
                    RequestState::CancelledSubscribe { .. },
                ) => {
                    self.local.remove(id);
                    return;
                }
                (
                    RequestStreamMessage::SubscribeOk(ok),
                    RequestState::CancelledSubscribe { track },
                ) => {
                    if let Some(prev) = self.inbound_alias_to_track.get(&ok.track_alias)
                        && prev.track != *track
                    {
                        return self.fail_session(
                            SessionErrorCode::DuplicateTrackAlias,
                            format!("duplicate track_alias {} from peer", ok.track_alias.0),
                        );
                    }
                    let should_retire = self
                        .inbound_alias_to_track
                        .get(&ok.track_alias)
                        .is_none_or(|prev| prev.active().is_none());
                    if should_retire {
                        self.inbound_alias_to_track.insert(
                            ok.track_alias,
                            super::InboundTrack {
                                track: track.clone(),
                                request_id: None,
                            },
                        );
                        self.evict_subgroups(Some(ok.track_alias));
                    }
                }
                (RequestStreamMessage::RequestError(err), _) => {
                    self.retire_request_binding(id);
                    self.finish_local_request(id, false);
                    self.pending_events.push(MoqtSessionEvent::RequestRejected {
                        request_id: id,
                        error_code: err.error_code,
                        reason_bytes: err.reason_phrase.len(),
                    });
                    return;
                }
                (
                    RequestStreamMessage::SubscribeOk(ok),
                    RequestState::Subscribe { track, accepted },
                ) if !*accepted => {
                    if let Some(prev) = self.inbound_alias_to_track.get(&ok.track_alias)
                        && prev.track != *track
                    {
                        return self.fail_session(
                            SessionErrorCode::DuplicateTrackAlias,
                            format!("duplicate track_alias {} from peer", ok.track_alias.0),
                        );
                    }
                    *accepted = true;
                    self.inbound_alias_to_track.insert(
                        ok.track_alias,
                        super::InboundTrack {
                            track: track.clone(),
                            request_id: Some(id),
                        },
                    );
                    self.pending_events
                        .push(MoqtSessionEvent::ServerSubscribeAccepted {
                            request_id: id,
                            track: track.clone(),
                            track_alias: ok.track_alias,
                        });
                    self.replay_pending_uni_streams_for_alias(ok.track_alias);
                    self.evict_subgroups(None);
                }
                (RequestStreamMessage::FetchOk(ok), state @ RequestState::Fetching) => {
                    *state = RequestState::FetchAccepted;
                    self.pending_events.push(MoqtSessionEvent::FetchAccepted {
                        request_id: id,
                        group_order: ok.group_order,
                        end_of_track: ok.end_of_track,
                        end_location: ok.end_location,
                    });
                }
                (RequestStreamMessage::PublishOk(ok), RequestState::Publishing(track, alias)) => {
                    self.egress_track_aliases
                        .entry(track.clone())
                        .or_default()
                        .push((id, *alias));
                    self.next_egress_alias = self.next_egress_alias.max(alias.0 + 1);
                    self.pending_events.push(MoqtSessionEvent::PublishAccepted {
                        request_id: id,
                        track: track.clone(),
                        track_alias: *alias,
                        forward: ok.forward,
                        subscriber_priority: ok.subscriber_priority,
                        group_order: ok.group_order,
                        filter: ok.filter,
                    });
                    req.state = RequestState::Published;
                }
                (RequestStreamMessage::RequestOk(_), RequestState::Announcing(namespace)) => {
                    self.pending_events
                        .push(MoqtSessionEvent::PublishNamespaceAccepted {
                            request_id: id,
                            namespace: namespace.clone(),
                        });
                    req.state = RequestState::Published;
                }
                _ => {}
            }
        }
        if fin {
            // A locally cancelled or rejected request has already been removed.
            // For a live request, FIN only closes an accepted response. In
            // particular it cannot authorize data that raced ahead of FETCH_OK.
            if self
                .local
                .by_id
                .get(&id)
                .is_some_and(|req| req.state.awaiting_response())
            {
                return self.fail_session(
                    SessionErrorCode::ProtocolViolation,
                    "request stream ended before its response",
                );
            }
            self.finish_local_request(id, false);
        }
    }
}
