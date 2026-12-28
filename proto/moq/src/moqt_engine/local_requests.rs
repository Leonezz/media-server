use std::{collections::HashMap, time::Duration};

use bytes::{Bytes, BytesMut};
use moq_quinn_proto::StreamId;

use moq_formats::{
    primitives::{FullTrackName, RequestId, SubscriberPriority, TrackAlias, TrackNamespace},
    transport::{
        error_codes::{RequestErrorCode, SessionErrorCode, StreamResetErrorCode},
        kvp::RawKeyValuePair,
        messages::{
            FetchRequest, MSG_FETCH, MSG_PUBLISH, MSG_PUBLISH_NAMESPACE, MSG_SUBSCRIBE,
            MSG_SUBSCRIBE_NAMESPACE, MSG_SUBSCRIBE_TRACKS, MSG_TRACK_STATUS,
            PublishNamespaceRequest, PublishRequest, RequestStreamMessage, RequestUpdateMessage,
            SubscribeRequest, TrackStatusRequest,
        },
        params::{GroupOrder, LocationFilter, MessageParameter, TrackPropertySummary},
    },
};
use wire_codec::WireEncode;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::subscriptions::Role;
use super::{
    MAX_PENDING_STREAMS, MoqtControlTrace, MoqtSessionEngine, MoqtSessionEvent,
    MoqtTransportAction, decode_request_messages,
};
use crate::{
    errors::{MoqProtoError, MoqProtoResult},
    underlay_engine::MoqEndpointRole,
};

fn encode_request(msg: &RequestStreamMessage) -> MoqProtoResult<Bytes> {
    let id = msg
        .request_id()
        .ok_or(MoqProtoError::Protocol("missing local request ID"))?;
    msg.encode_to_bytes()
        .ctx(MoqProtoError::EncodeRequest, |error| {
            frame!(
                "moq.encode_request",
                method = msg.message_name(),
                request_id = id.0
            )
            .with_reason(error.diagnostic())
        })
}

/// The request ID is available immediately. QUIC assigns a stream only when
/// credit is available, so a pending open must itself be cancellable.
#[derive(Debug)]
pub(super) struct LocalRequests {
    pub(super) next: RequestId,
    by_id: HashMap<RequestId, LocalRequest>,
    by_stream: HashMap<StreamId, RequestId>,
}

#[derive(Debug)]
struct LocalRequest {
    stream_id: Option<StreamId>,
    buf: BytesMut,
    trace: Option<(&'static str, Bytes)>,
    state: RequestState,
    goaway: bool,
}

#[derive(Debug)]
enum RequestState {
    Subscribe {
        track: FullTrackName,
        accepted: bool,
    },
    // A racing SUBSCRIBE_OK may still name an alias whose objects must be discarded.
    CancelledSubscribe {
        track: FullTrackName,
    },
    Publishing {
        track: FullTrackName,
        alias: TrackAlias,
        parent: Option<RequestId>,
    },
    Announcing(TrackNamespace),
    // The FETCH data stream may have ended before REQUEST_OK arrives.
    Fetching {
        order: GroupOrder,
        track: FullTrackName,
    },
    AwaitingStatus(FullTrackName),
    Discovering(u64),
    Accepted,
    Published,
    Done,
}

impl RequestState {
    fn awaiting_response(&self) -> Option<u64> {
        match self {
            Self::Subscribe {
                accepted: false, ..
            } => Some(MSG_SUBSCRIBE),
            Self::Publishing { .. } => Some(MSG_PUBLISH),
            Self::Announcing(_) => Some(MSG_PUBLISH_NAMESPACE),
            Self::Fetching { .. } => Some(MSG_FETCH),
            Self::AwaitingStatus(_) => Some(MSG_TRACK_STATUS),
            Self::Discovering(kind) => Some(*kind),
            _ => None,
        }
    }
}

impl LocalRequests {
    pub(super) fn new(role: MoqEndpointRole) -> Self {
        Self {
            next: match role {
                MoqEndpointRole::Client => RequestId::CLIENT_INITIAL,
                MoqEndpointRole::Server => RequestId::SERVER_INITIAL,
            },
            by_id: HashMap::new(),
            by_stream: HashMap::new(),
        }
    }

    pub(super) fn next_id(&self) -> MoqProtoResult<RequestId> {
        self.next
            .next_id()
            .map(|_| self.next)
            .ok_or(MoqProtoError::RequestUnavailable)
    }

    pub(super) fn contains(&self, id: RequestId) -> bool {
        self.by_id.contains_key(&id)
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

    pub(super) fn stream(&self, id: RequestId) -> Option<StreamId> {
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
    pub(super) fn queue_local_bi_request(
        &mut self,
        msg: RequestStreamMessage,
    ) -> MoqProtoResult<RequestId> {
        if !self.control.accepting() {
            return Err(MoqProtoError::Protocol(
                "MOQT session not accepting requests",
            ));
        }
        if self.local.by_id.len() >= MAX_PENDING_STREAMS {
            return Err(MoqProtoError::RequestUnavailable);
        }
        if super::peer_requests::namespace(&msg)
            .is_some_and(|ns| ns.is_unavailable_to_application())
        {
            return Err(MoqProtoError::Protocol("unavailable namespace"));
        }
        // Nothing is registered before validation and encoding have succeeded.
        msg.validate_filter_ranges(self.control.peer_filter_ranges)
            .map_err(|_| MoqProtoError::Protocol("unsupported filter ranges"))?;
        let initial_bytes = encode_request(&msg)?;
        let id = self.local.next_id()?;
        let next = id.next_id().ok_or(MoqProtoError::RequestUnavailable)?;
        let trace = self
            .record_wire_traces
            .then(|| (msg.message_name(), initial_bytes.clone()));
        let state = match msg {
            RequestStreamMessage::Subscribe(req) => {
                self.begin_subscription(id, req.track.clone(), &req.parameters, Role::Subscriber)?;
                RequestState::Subscribe {
                    track: req.track,
                    accepted: false,
                }
            }
            RequestStreamMessage::PublishNamespace(req) => RequestState::Announcing(req.namespace),
            RequestStreamMessage::Publish(req) => {
                let summary = TrackPropertySummary::parse(&req.track_properties)?;
                self.begin_subscription(id, req.track.clone(), &req.parameters, Role::Publisher)?;
                self.set_publish_properties(id, req.largest_object(), &summary);
                self.commit_egress_alias(req.track_alias);
                RequestState::Publishing {
                    parent: super::discovery::publish_parent(&req),
                    track: req.track,
                    alias: req.track_alias,
                }
            }
            RequestStreamMessage::TrackStatus(req) => RequestState::AwaitingStatus(req.track),
            RequestStreamMessage::SubscribeNamespace(_) => {
                RequestState::Discovering(MSG_SUBSCRIBE_NAMESPACE)
            }
            RequestStreamMessage::SubscribeTracks(_) => {
                RequestState::Discovering(MSG_SUBSCRIBE_TRACKS)
            }
            RequestStreamMessage::Fetch(req) => {
                let order = req.group_order();
                self.register_fetch(id, req.track.clone(), None, Some(order))?;
                RequestState::Fetching {
                    order,
                    track: req.track,
                }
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
                goaway: false,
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

    /// Pulls are unsettled while awaiting admission, reading inbound data or
    /// waiting for streams counted by PUBLISH_DONE that have not arrived yet.
    pub fn has_unsettled_pull_streams(&self) -> bool {
        self.has_pending_subscribe_accept()
            || self
                .local
                .by_id
                .values()
                .any(|req| matches!(req.state, RequestState::Fetching { .. }))
            || !self.inbound_fetches.is_empty()
            || !self.inbound_uni.is_empty()
            || self.has_draining_subscriptions()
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
        group_order: Option<GroupOrder>,
        filter: LocationFilter,
        mut extra_params: Vec<MessageParameter>,
    ) -> MoqProtoResult<RequestId> {
        let req_id = self.local.next_id()?;

        let mut parameters = Vec::with_capacity(3 + extra_params.len());
        parameters.push(MessageParameter::SubscriberPriority(priority));
        if let Some(group_order) = group_order {
            parameters.push(MessageParameter::GroupOrder(group_order));
        }
        if filter != LocationFilter::None {
            parameters.push(MessageParameter::LocationFilter(filter));
        }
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
            Some(GroupOrder::Ascending),
            LocationFilter::NextObject,
            vec![MessageParameter::FillParameters(vec![
                MessageParameter::LocationFilter(LocationFilter::RelativeStart { groups: 1 }),
            ])],
        )
    }

    /// §9.5. Updates consume a fresh ID while using the original request stream.
    /// A returned None means that no update was committed.
    pub fn send_request_update(
        &mut self,
        request_id: RequestId,
        parameters: Vec<MessageParameter>,
    ) -> MoqProtoResult<Option<RequestId>> {
        let discovery = self.discovery.is_local(request_id);
        let Some((stream_id, request_type)) = self
            .update_target(request_id)
            .or_else(|| self.discovery_update_target(request_id))
        else {
            return Ok(None);
        };
        if !discovery && !self.update_credit(request_id) {
            return Ok(None);
        }
        let id = self.local.next_id()?;
        let update = RequestUpdateMessage {
            request_id: id,
            parameters,
        };
        update.validate_for(request_type)?;
        let msg = RequestStreamMessage::RequestUpdate(update);
        msg.validate_filter_ranges(self.control.peer_filter_ranges)
            .map_err(|_| MoqProtoError::Protocol("unsupported update filter ranges"))?;
        let bytes = encode_request(&msg)?;
        let RequestStreamMessage::RequestUpdate(update) = msg else {
            unreachable!()
        };
        let next = id.next_id().ok_or(MoqProtoError::RequestUnavailable)?;
        if discovery {
            self.commit_discovery_update(request_id, &update)?;
        } else {
            self.commit_update(request_id, &update)?;
        }
        self.local.next = next;
        self.requests_tx += 1;
        self.record_tx_trace(stream_id, "REQUEST_UPDATE", &bytes);
        self.pending_actions.push(MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: false,
        });
        Ok(Some(id))
    }

    pub fn send_fetch(
        &mut self,
        track: FullTrackName,
        filter: LocationFilter,
        priority: SubscriberPriority,
        group_order: GroupOrder,
        mut parameters: Vec<MessageParameter>,
    ) -> MoqProtoResult<RequestId> {
        if filter.is_relative() {
            return Err(MoqProtoError::Protocol("FETCH requires an absolute range"));
        }
        parameters.push(MessageParameter::SubscriberPriority(priority));
        parameters.push(MessageParameter::GroupOrder(group_order));
        if filter != LocationFilter::None {
            parameters.push(MessageParameter::LocationFilter(filter));
        }
        self.queue_local_bi_request(RequestStreamMessage::Fetch(FetchRequest {
            request_id: self.local.next_id()?,
            track,
            parameters,
        }))
    }

    pub fn send_track_status(
        &mut self,
        track: FullTrackName,
        parameters: Vec<MessageParameter>,
    ) -> MoqProtoResult<RequestId> {
        self.queue_local_bi_request(RequestStreamMessage::TrackStatus(TrackStatusRequest {
            request_id: self.local.next_id()?,
            track,
            parameters,
        }))
    }

    /// Initiate a `PUBLISH_NAMESPACE` announcement.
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

    /// Reserve the alias on the same session-wide timeline as SUBSCRIBE_OK.
    /// A PUBLISH can be in flight when the peer opens another subscription.
    pub fn send_publish(
        &mut self,
        track: FullTrackName,
        parameters: Vec<MessageParameter>,
        track_properties: Vec<RawKeyValuePair>,
    ) -> MoqProtoResult<(RequestId, TrackAlias)> {
        let request_id = self.local.next_id()?;
        let track_alias = self.plan_egress_alias()?;
        let req = RequestStreamMessage::Publish(PublishRequest {
            request_id,
            track,
            track_alias,
            parameters,
            track_properties,
        });
        self.validate_outbound_publish_parent(&req)?;
        let id = self.queue_local_bi_request(req)?;
        Ok((id, track_alias))
    }

    /// §3.6.3. A derived PUBLISH cannot wait in the normal request queue
    /// when the subscriber has supplied no bidirectional stream credit.
    pub(crate) fn skip_blocked_publish(&mut self, id: RequestId) -> bool {
        let Some(LocalRequest {
            stream_id: None,
            state:
                RequestState::Publishing {
                    track,
                    parent: Some(parent),
                    ..
                },
            ..
        }) = self.local.by_id.get(&id)
        else {
            return false;
        };
        let (parent, track) = (*parent, track.clone());
        self.send_publish_skipped(parent, &track);
        self.peer_cancelled_publish(id);
        true
    }

    fn peer_cancelled_publish(&mut self, id: RequestId) {
        self.cancel_request(id);
        self.pending_events
            .push(MoqtSessionEvent::RequestCancelled { request_id: id });
    }

    /// §6.4.2.3. A request queued for stream credit can be withdrawn locally.
    /// Once opened, stop both directions. A FIN alone would leave it running.
    pub fn cancel_request(&mut self, id: RequestId) {
        self.cancel_local_request(id, StreamResetErrorCode::Cancelled);
    }

    pub(super) fn cancel_local_request(&mut self, id: RequestId, code: StreamResetErrorCode) {
        self.retire_request(id);
        let Some(mut req) = self.local.remove(id) else {
            return;
        };
        if let Some(stream_id) = req.stream_id {
            if matches!(req.state, RequestState::CancelledSubscribe { .. }) {
                self.local.by_stream.insert(stream_id, id);
                self.local.by_id.insert(id, req);
                return;
            }
            self.abort_request_stream(stream_id, code);
            if let RequestState::Subscribe {
                track,
                accepted: false,
            } = req.state
            {
                req.state = RequestState::CancelledSubscribe { track };
                self.local.by_stream.insert(stream_id, id);
                self.local.by_id.insert(id, req);
            }
        } else {
            self.pending_actions.retain(|a| !matches!(a, MoqtTransportAction::OpenBiRequestStream { request_id, .. } if *request_id == id));
        }
        self.evict_subgroups(None);
    }

    pub(super) fn abort_request_stream(&mut self, stream_id: StreamId, code: StreamResetErrorCode) {
        self.pending_actions.retain(|a| !matches!(a, MoqtTransportAction::WriteStream {stream_id: sid,..} if *sid == stream_id));
        self.pending_actions
            .push(MoqtTransportAction::ResetStream { stream_id, code });
        self.pending_actions
            .push(MoqtTransportAction::StopSending { stream_id, code });
    }

    pub(super) fn reset_local_stream(&mut self, stream_id: StreamId) {
        if let Some(&id) = self.local.by_stream.get(&stream_id) {
            match self.local.by_id.get(&id).map(|req| &req.state) {
                Some(RequestState::CancelledSubscribe { .. } | RequestState::Done) => {
                    self.local.remove(id);
                }
                Some(RequestState::Published) => self.peer_cancelled_publish(id),
                Some(_) => self.reject_reset_request(id),
                None => {}
            }
        }
    }

    pub(super) fn reject_reset_request(&mut self, id: RequestId) {
        self.fail_request(id, RequestErrorCode::InternalError, 0, None, true);
    }

    pub(super) fn fail_request(
        &mut self,
        id: RequestId,
        code: RequestErrorCode,
        reason_bytes: usize,
        retry_after: Option<Duration>,
        reset: bool,
    ) {
        self.retire_request(id);
        if let Some(req) = self.local.remove(id)
            && let Some(stream_id) = req.stream_id
        {
            if reset {
                let reset_code = if code == RequestErrorCode::MalformedTrack {
                    StreamResetErrorCode::MalformedTrack
                } else {
                    StreamResetErrorCode::Cancelled
                };
                self.abort_request_stream(stream_id, reset_code);
            } else {
                self.send_fin(stream_id);
            }
        }
        self.evict_subgroups(None);
        self.pending_events.push(MoqtSessionEvent::RequestRejected {
            request_id: id,
            error_code: code.effective(),
            retry_after,
            reason_bytes,
        });
    }

    pub(super) fn send_fin(&mut self, stream_id: StreamId) {
        self.pending_actions.push(MoqtTransportAction::WriteStream {
            stream_id,
            bytes: Bytes::new(),
            fin: true,
        });
    }

    pub(super) fn finish_local_publish(&mut self, id: RequestId) {
        self.local.remove(id);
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
            if self.closed {
                return;
            }
            let Some(req) = self.local.by_id.get_mut(&id) else {
                return self.fail_session(
                    SessionErrorCode::UnexpectedMessage,
                    "message after terminal response",
                );
            };
            if let RequestState::CancelledSubscribe { track } = &req.state {
                // Bytes already sent before cancellation may still arrive.
                if let RequestStreamMessage::SubscribeOk(ok) = msg {
                    let track = track.clone();
                    self.cancelled_subscribe_ok(ok.track_alias, track);
                }
                continue;
            }
            if let RequestStreamMessage::Goaway(goaway) = msg {
                if matches!(req.state, RequestState::Discovering(_)) {
                    return self.fail_session(
                        SessionErrorCode::UnexpectedMessage,
                        "GOAWAY before discovery response",
                    );
                }
                if req.goaway {
                    return self.fail_session(
                        SessionErrorCode::UnexpectedMessage,
                        "duplicate request GOAWAY",
                    );
                }
                if self.role == MoqEndpointRole::Server && !goaway.new_session_uri.is_empty() {
                    return self
                        .fail_session(SessionErrorCode::RoleViolation, "client GOAWAY with URI");
                }
                req.goaway = true;
                self.pending_events.push(MoqtSessionEvent::RequestGoaway {
                    request_id: id,
                    new_session_uri: goaway.new_session_uri,
                    timeout: goaway.timeout,
                });
                continue;
            }
            let response_to = req.state.awaiting_response();
            if response_to.is_none() && self.discovery.is_local(id) {
                self.discovery_response(id, msg);
                continue;
            }
            match (msg, &mut req.state) {
                (RequestStreamMessage::RequestError(err), _)
                    if let Some(request_type) = response_to =>
                {
                    if self.role == MoqEndpointRole::Server
                        && err
                            .redirect()
                            .is_some_and(|redirect| !redirect.connect_uri.is_empty())
                    {
                        return self.fail_session(
                            SessionErrorCode::RoleViolation,
                            "client REDIRECT with URI",
                        );
                    }
                    if let Err(error) = err.validate_for(request_type) {
                        return self.fail_decode(error, "moq.request_error");
                    }
                    self.fail_request(
                        id,
                        err.error_code,
                        err.reason_phrase.len(),
                        err.retry_interval_ms.map(Duration::from_millis),
                        false,
                    );
                }
                (
                    RequestStreamMessage::SubscribeOk(ok),
                    RequestState::Subscribe { track, accepted },
                ) if !*accepted => {
                    let alias = ok.track_alias;
                    if self
                        .inbound_alias_to_track
                        .get(&alias)
                        .is_some_and(|prev| prev.track != *track && prev.active())
                    {
                        return self.fail_session(
                            SessionErrorCode::DuplicateTrackAlias,
                            "track alias already active",
                        );
                    }
                    let properties = match TrackPropertySummary::parse(&ok.track_properties) {
                        Ok(p) if !p.malformed && !p.mandatory_types.is_empty() => {
                            return self.fail_request(
                                id,
                                RequestErrorCode::UnsupportedExtension,
                                0,
                                None,
                                true,
                            );
                        }
                        Ok(properties) if !properties.malformed => properties,
                        Ok(_) => {
                            let track = track.clone();
                            self.fail_request(id, RequestErrorCode::MalformedTrack, 0, None, true);
                            return self.cancel_malformed_track(&track);
                        }
                        Err(error) => return self.fail_decode(error, "moq.subscribe.properties"),
                    };
                    *accepted = true;
                    let track = track.clone();
                    let largest = ok.largest_object();
                    self.establish_subscription(id, alias, largest, &properties);
                    self.bind_inbound_alias(id, alias, &track);
                    self.pending_events
                        .push(MoqtSessionEvent::ServerSubscribeAccepted {
                            request_id: id,
                            track,
                            track_alias: alias,
                            largest_object: largest,
                            track_properties: ok.track_properties,
                        });
                    // Keep the alias replay contiguous with acceptance. A
                    // deferred Fill FIN releases the ordered live backlog, so
                    // enqueue all already-buffered subgroups before that FIN.
                    self.replay_pending_uni_streams_for_alias(alias);
                    self.resolve_inbound_fill_order(id, properties.default_group_order);
                    self.evict_subgroups(None);
                }
                (RequestStreamMessage::RequestOk(ok), state)
                    if let Some(request_type) = response_to =>
                {
                    if let Err(error) = ok.validate_for(request_type) {
                        return self.fail_decode(error, "moq.request_ok");
                    }
                    if !ok.track_properties.is_empty() {
                        match TrackPropertySummary::parse(&ok.track_properties) {
                            Ok(p) if !p.malformed && !p.mandatory_types.is_empty() => {
                                return self.fail_request(
                                    id,
                                    RequestErrorCode::UnsupportedExtension,
                                    0,
                                    None,
                                    true,
                                );
                            }
                            Ok(properties) if !properties.malformed => {}
                            Ok(_) => {
                                let track = match state {
                                    RequestState::Fetching { track, .. }
                                    | RequestState::AwaitingStatus(track) => Some(track.clone()),
                                    _ => None,
                                };
                                self.fail_request(
                                    id,
                                    RequestErrorCode::MalformedTrack,
                                    0,
                                    None,
                                    true,
                                );
                                if let Some(track) = track {
                                    self.cancel_malformed_track(&track);
                                }
                                return;
                            }
                            Err(error) => {
                                return self.fail_decode(error, "moq.request_ok.properties");
                            }
                        }
                    }
                    let largest_object = ok.largest_object();
                    match state {
                        RequestState::Discovering(_) => {
                            *state = RequestState::Accepted;
                            self.accept_local_discovery(id);
                        }
                        RequestState::Fetching { order, .. } => {
                            self.pending_events.push(MoqtSessionEvent::FetchAccepted {
                                request_id: id,
                                group_order: *order,
                                largest_object,
                                track_properties: ok.track_properties,
                            });
                            *state = RequestState::Accepted;
                        }
                        RequestState::AwaitingStatus(_) => {
                            self.pending_events
                                .push(MoqtSessionEvent::TrackStatusReceived {
                                    request_id: id,
                                    largest_object,
                                    track_properties: ok.track_properties,
                                });
                            *state = RequestState::Accepted;
                        }
                        RequestState::Publishing { track, alias, .. } => {
                            let alias = *alias;
                            self.pending_events.push(MoqtSessionEvent::PublishAccepted {
                                request_id: id,
                                track: track.clone(),
                                track_alias: alias,
                            });
                            *state = RequestState::Published;
                            self.establish_publisher(id, alias);
                        }
                        RequestState::Announcing(namespace) => {
                            self.pending_events
                                .push(MoqtSessionEvent::PublishNamespaceAccepted {
                                    request_id: id,
                                    namespace: namespace.clone(),
                                });
                            *state = RequestState::Accepted;
                        }
                        _ => {
                            return self.fail_session(
                                SessionErrorCode::UnexpectedMessage,
                                "invalid success response",
                            );
                        }
                    }
                }
                (
                    RequestStreamMessage::PublishDone(done),
                    state @ RequestState::Subscribe { accepted: true, .. },
                ) => {
                    *state = RequestState::Done;
                    self.receive_publish_done(id, done);
                }
                (
                    RequestStreamMessage::PublishStateNotify(msg),
                    RequestState::Subscribe { accepted: true, .. },
                ) => {
                    self.receive_publish_state(id, msg);
                }
                (RequestStreamMessage::PublishStateNotify(_), RequestState::Published) => {
                    return self.fail_session(
                        SessionErrorCode::RoleViolation,
                        "subscriber sent PUBLISH_STATE_NOTIFY",
                    );
                }
                (RequestStreamMessage::RequestUpdate(update), RequestState::Published) => {
                    self.receive_update(id, update);
                }
                (
                    msg @ (RequestStreamMessage::RequestOk(_)
                    | RequestStreamMessage::RequestError(_)),
                    _,
                ) => {
                    self.update_response(id, msg);
                }
                _ => {
                    return self.fail_session(
                        SessionErrorCode::UnexpectedMessage,
                        "unexpected request stream response",
                    );
                }
            }
        }
        if !fin || self.closed {
            return;
        }
        let Some(req) = self.local.by_id.get(&id) else {
            return;
        };
        if req.state.awaiting_response().is_some()
            || matches!(req.state, RequestState::Subscribe { accepted: true, .. })
            || self.has_outgoing_updates(id)
            || self.discovery.has_outgoing_updates(id)
        {
            // §6.4.2.2. Failure to send a required response fails just this request.
            self.reject_reset_request(id);
            return;
        }
        if matches!(req.state, RequestState::Published) {
            // A subscriber can half-close once it will send no more updates.
            // The publisher still owes PUBLISH_DONE in the opposite direction.
            return;
        }
        self.close_discovery(id);
        let req = self.local.remove(id).expect("bound request");
        if !matches!(req.state, RequestState::CancelledSubscribe { .. }) {
            self.send_fin(stream_id);
        }
    }
}
