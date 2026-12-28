//! Incoming requests are keyed by stream. Only the initiator and each
//! REQUEST_UPDATE carry an ID. A peer FIN never serves as a cancellation.
use std::collections::BTreeMap;

/// Minimum backoff for peer requests rejected by transient local pressure.
const TRANSIENT_RETRY_MS: u64 = 1_000;

use bytes::{Bytes, BytesMut};
use moq_formats::{
    primitives::{
        FullTrackName, Location, RequestId, SubscriberPriority, TrackAlias, TrackNamespace,
    },
    transport::{
        error_codes::{RequestErrorCode, SessionErrorCode, StreamResetErrorCode},
        kvp::RawKeyValuePair,
        messages::{
            MSG_FETCH, MSG_PUBLISH, MSG_PUBLISH_NAMESPACE, MSG_SUBSCRIBE, MSG_SUBSCRIBE_NAMESPACE,
            MSG_SUBSCRIBE_TRACKS, MSG_TRACK_STATUS, RequestErrorMessage, RequestOkMessage,
            RequestStreamMessage, SubscribeOkMessage,
        },
        params::{MessageParameter, TrackPropertySummary},
    },
};
use moq_quinn_proto::StreamId;
use wire_codec::WireEncode;

use super::{
    DiscoveryEvent, MAX_PENDING_STREAMS, MoqtSessionEngine, MoqtSessionEvent, MoqtTransportAction,
    TokenScope, decode_request_messages, subscriptions::Role,
};
use crate::{errors::MoqProtoError, underlay_engine::MoqEndpointRole};

/// Disjoint inclusive ranges in the peer's ID space (divided by two).
/// Gaps are legal: requests on other streams may arrive later or be reset
/// before their first byte. Sequential requests occupy one entry forever.
#[derive(Debug)]
pub(super) struct PeerRequestIds {
    expect_client: bool,
    ranges: BTreeMap<u64, u64>,
}

impl PeerRequestIds {
    pub(super) fn new(role: MoqEndpointRole) -> Self {
        Self {
            expect_client: role == MoqEndpointRole::Server,
            ranges: BTreeMap::new(),
        }
    }

    fn insert(&mut self, id: RequestId) -> Result<(), SessionErrorCode> {
        if id.is_client_initiated() != self.expect_client {
            return Err(SessionErrorCode::InvalidRequestId);
        }
        let n = id.0 / 2;
        let mut start = n;
        if let Some((&first, &last)) = self.ranges.range(..=n).next_back() {
            if last >= n {
                return Err(SessionErrorCode::InvalidRequestId);
            }
            if last + 1 == n {
                start = first;
            }
        }
        let end = self.ranges.remove(&(n + 1)).unwrap_or(n);
        if start == n && self.ranges.len() >= MAX_PENDING_STREAMS {
            return Err(SessionErrorCode::InternalError);
        }
        self.ranges.insert(start, end);
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(super) struct PeerStream {
    buf: BytesMut,
    binding: Option<(RequestId, u64)>,
    update_scope: Option<TokenScope>,
    pub(super) fetch_priority: SubscriberPriority,
    stage: PeerStage,
    peer_fin: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum PeerStage {
    #[default]
    Pending,
    Established,
    Done,
}

pub(super) fn namespace(msg: &RequestStreamMessage) -> Option<&TrackNamespace> {
    match msg {
        RequestStreamMessage::Subscribe(m) => Some(&m.track.namespace),
        RequestStreamMessage::Publish(m) => Some(&m.track.namespace),
        RequestStreamMessage::PublishNamespace(m) => Some(&m.namespace),
        RequestStreamMessage::SubscribeNamespace(m) => Some(&m.namespace_prefix),
        RequestStreamMessage::SubscribeTracks(m) => Some(&m.namespace_prefix),
        RequestStreamMessage::Fetch(m) => Some(&m.track.namespace),
        RequestStreamMessage::TrackStatus(m) => Some(&m.track.namespace),
        _ => None,
    }
}

impl MoqtSessionEngine {
    pub(super) fn register_peer_id(&mut self, id: RequestId) -> bool {
        if let Err(code) = self.seen_peer_request_ids.insert(id) {
            self.fail_session(code, "invalid or duplicate peer request ID");
            return false;
        }
        self.requests_rx += 1;
        true
    }

    pub(super) fn pending_peer_stream(&self, id: RequestId, kind: u64) -> Option<StreamId> {
        let &sid = self.peer_req_id_to_stream.get(&id)?;
        let state = self.peer_req_streams.get(&sid)?;
        (state.binding == Some((id, kind)) && state.stage == PeerStage::Pending).then_some(sid)
    }

    pub(super) fn write_response(
        &mut self,
        stream_id: StreamId,
        msg: RequestStreamMessage,
        fin: bool,
    ) -> bool {
        if self.closed {
            return false;
        }
        let bytes = match msg.encode_to_bytes() {
            Ok(bytes) => bytes,
            Err(error) => {
                self.failure = Some(MoqProtoError::Format(error));
                self.fail_session(SessionErrorCode::InternalError, "cannot encode response");
                return false;
            }
        };
        self.write_encoded_response(stream_id, msg.message_name(), bytes, fin)
    }

    /// Used for both locally constructed responses and transactional replies
    /// that must be encoded in full before a separate data stream is committed.
    pub(super) fn write_encoded_response(
        &mut self,
        stream_id: StreamId,
        msg_kind: &'static str,
        bytes: Bytes,
        fin: bool,
    ) -> bool {
        if self.closed {
            return false;
        }
        self.record_tx_trace(stream_id, msg_kind, &bytes);
        self.pending_actions.push(MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin,
        });
        true
    }

    pub(super) fn accept_peer_stream(&mut self, sid: StreamId, msg: RequestStreamMessage) -> bool {
        if !self.write_response(sid, msg, false) {
            return false;
        }
        self.establish_peer_stream(sid);
        true
    }

    pub(super) fn establish_peer_stream(&mut self, sid: StreamId) {
        self.peer_req_streams
            .get_mut(&sid)
            .expect("pending peer stream")
            .stage = PeerStage::Established;
    }

    pub(super) fn finish_peer_request(&mut self, id: RequestId) {
        self.close_discovery(id);
        let Some(sid) = self.peer_req_id_to_stream.remove(&id) else {
            return;
        };
        if let Some(state) = self.peer_req_streams.get_mut(&sid) {
            state.stage = PeerStage::Done;
            if state.peer_fin {
                self.peer_req_streams.remove(&sid);
            }
        }
    }

    pub fn accept_publish_namespace(&mut self, id: RequestId) {
        if let Some(sid) = self.pending_peer_stream(id, MSG_PUBLISH_NAMESPACE) {
            self.accept_peer_stream(
                sid,
                RequestStreamMessage::RequestOk(RequestOkMessage::default()),
            );
        }
    }

    pub fn accept_track_status(
        &mut self,
        id: RequestId,
        largest: Option<Location>,
        track_properties: Vec<RawKeyValuePair>,
    ) {
        let Some(sid) = self.pending_peer_stream(id, MSG_TRACK_STATUS) else {
            return;
        };
        if self.write_response(
            sid,
            RequestStreamMessage::RequestOk(RequestOkMessage {
                parameters: largest
                    .map(MessageParameter::LargestObject)
                    .into_iter()
                    .collect(),
                track_properties,
            }),
            true,
        ) {
            self.finish_peer_request(id);
        }
    }

    pub fn accept_publish(&mut self, id: RequestId, track: FullTrackName, alias: TrackAlias) {
        let Some(sid) = self.pending_peer_stream(id, MSG_PUBLISH) else {
            return;
        };
        if self
            .inbound_alias_to_track
            .get(&alias)
            .is_some_and(|p| p.track != track && p.active())
        {
            return self.fail_session(
                SessionErrorCode::DuplicateTrackAlias,
                "duplicate inbound track alias",
            );
        }
        if !self.accept_peer_stream(
            sid,
            RequestStreamMessage::RequestOk(RequestOkMessage::default()),
        ) {
            return;
        }
        self.bind_inbound_alias(id, alias, &track);
        self.establish_inbound_publish(id, alias);
        self.replay_pending_uni_streams_for_alias(alias);
    }

    /// The admission response must still match the pending track. Every
    /// accepted subscription gets a fresh alias, even on the same track.
    pub fn accept_subscribe(
        &mut self,
        id: RequestId,
        track: &FullTrackName,
        largest: Option<Location>,
        track_properties: Vec<RawKeyValuePair>,
    ) -> Option<TrackAlias> {
        let sid = self.pending_peer_stream(id, MSG_SUBSCRIBE)?;
        if !self.pending_egress_track(id, track) {
            return None;
        }
        let Ok(alias) = self.plan_egress_alias() else {
            self.reject_request(
                id,
                RequestErrorCode::Unavailable,
                "subscription capacity reached",
            );
            return None;
        };
        let summary = match TrackPropertySummary::parse(&track_properties) {
            Ok(p) if !p.malformed => p,
            _ => {
                self.reject_request(
                    id,
                    RequestErrorCode::InternalError,
                    "invalid track properties",
                );
                return None;
            }
        };
        let msg = RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
            track_alias: alias,
            parameters: largest
                .map(MessageParameter::LargestObject)
                .into_iter()
                .collect(),
            track_properties,
        });
        // Make the binding schedulable before the first cached object.
        self.pending_actions
            .push(MoqtTransportAction::SetStreamPriority {
                stream_id: sid,
                priority: super::SUBSCRIBE_REPLY_PRIORITY,
            });
        if !self.accept_peer_stream(sid, msg) {
            return None;
        }
        self.commit_egress_alias(alias);
        self.establish_subscription(id, alias, largest, &summary);
        Some(alias)
    }

    pub fn reject_request(
        &mut self,
        id: RequestId,
        error_code: RequestErrorCode,
        reason: impl Into<String>,
    ) {
        let Some(&sid) = self.peer_req_id_to_stream.get(&id) else {
            return;
        };
        if self
            .peer_req_streams
            .get(&sid)
            .is_none_or(|s| s.stage != PeerStage::Pending)
        {
            return;
        }
        let msg = RequestStreamMessage::RequestError(RequestErrorMessage {
            error_code,
            retry_interval_ms: match error_code {
                RequestErrorCode::ExcessiveLoad
                | RequestErrorCode::Unavailable
                | RequestErrorCode::Timeout => Some(TRANSIENT_RETRY_MS),
                _ => None,
            },
            reason_phrase: reason.into(),
            details: Vec::new(),
        });
        if self.write_response(sid, msg, true) {
            self.finish_peer_request(id);
            self.retire_request(id);
        }
    }

    pub(super) fn process_peer_initiated_req_stream(
        &mut self,
        sid: StreamId,
        data: &[u8],
        fin: bool,
    ) {
        if self.peer_req_streams.len() >= MAX_PENDING_STREAMS
            && !self.peer_req_streams.contains_key(&sid)
        {
            return self.fail_session(SessionErrorCode::InternalError, "too many request streams");
        }
        let stream = self.peer_req_streams.entry(sid).or_default();
        let messages = match decode_request_messages(
            &mut stream.buf,
            data,
            fin,
            sid,
            self.record_wire_traces.then_some(&mut self.wire_traces),
        ) {
            Ok(messages) => messages,
            Err(error) => return self.fail_decode(error, "moq.request"),
        };
        for msg in messages {
            if self.closed {
                return;
            }
            let Some(stream) = self.peer_req_streams.get_mut(&sid) else {
                return;
            };
            let Some((id, kind)) = stream.binding else {
                self.initiate_peer_request(sid, msg);
                continue;
            };
            let stage = stream.stage;
            if matches!(msg, RequestStreamMessage::Goaway(_)) {
                return self.fail_session(
                    SessionErrorCode::ProtocolViolation,
                    "GOAWAY from request initiator",
                );
            }
            if matches!(kind, MSG_SUBSCRIBE_NAMESPACE | MSG_SUBSCRIBE_TRACKS)
                && let RequestStreamMessage::RequestUpdate(update) = &msg
                && let Some(prefix) = update.parameters.iter().find_map(|p| match p {
                    MessageParameter::TrackNamespacePrefix(prefix) => Some(prefix),
                    _ => None,
                })
            {
                // Preserve the last prefix in wire order for token aliases
                // on updates racing a rejected or retired discovery.
                stream.update_scope = Some(TokenScope::Play(prefix.clone()));
            }
            if stage == PeerStage::Done {
                // The peer may have sent updates before seeing our rejection.
                // Ignore their application effects, but process compression in
                // wire order so a REGISTER can still be used on another stream.
                let (RequestStreamMessage::RequestUpdate(mut update), Some(scope)) =
                    (msg, stream.update_scope.clone())
                else {
                    return self.fail_session(
                        SessionErrorCode::UnexpectedMessage,
                        "message after request completion",
                    );
                };
                if !self.register_peer_id(update.request_id) {
                    return;
                }
                if let Err(error) = update.validate_for(kind) {
                    return self.fail_decode(error, "moq.request_update");
                }
                let _ = self.receive_update_tokens(scope, &mut update);
                continue;
            }
            match msg {
                RequestStreamMessage::RequestUpdate(update)
                    if matches!(kind, MSG_SUBSCRIBE_NAMESPACE | MSG_SUBSCRIBE_TRACKS) =>
                {
                    self.receive_discovery_update(id, update);
                }
                RequestStreamMessage::RequestUpdate(update)
                    if matches!(kind, MSG_SUBSCRIBE | MSG_PUBLISH) =>
                {
                    self.receive_update(id, update);
                }
                RequestStreamMessage::RequestUpdate(mut update)
                    if matches!(kind, MSG_FETCH | MSG_PUBLISH_NAMESPACE) =>
                {
                    let scope = stream.update_scope.clone().expect("updatable resource");
                    if !self.register_peer_id(update.request_id) {
                        return;
                    }
                    if let Err(error) = update.validate_for(kind) {
                        return self.fail_decode(error, "moq.request_update");
                    }
                    let error_code = match self.receive_update_tokens(scope, &mut update) {
                        Ok(()) => RequestErrorCode::NotSupported,
                        Err(_) if self.closed => return,
                        Err(code) => code,
                    };
                    if stage == PeerStage::Pending {
                        self.reject_request(
                            id,
                            error_code,
                            "request cannot be changed during admission",
                        );
                    } else {
                        let err = RequestErrorMessage {
                            error_code,
                            retry_interval_ms: None,
                            reason_phrase: String::new(),
                            details: vec![],
                        };
                        if self.write_response(sid, RequestStreamMessage::RequestError(err), true) {
                            self.finish_peer_request(id);
                            self.retire_request(id);
                            self.pending_events
                                .push(MoqtSessionEvent::RequestCancelled { request_id: id });
                        }
                    }
                }
                RequestStreamMessage::PublishDone(done)
                    if kind == MSG_PUBLISH && stage == PeerStage::Established =>
                {
                    self.receive_publish_done(id, done);
                    self.send_fin(sid);
                    self.finish_peer_request(id);
                }
                RequestStreamMessage::PublishStateNotify(_) if kind == MSG_SUBSCRIBE => {
                    return self.fail_session(
                        SessionErrorCode::RoleViolation,
                        "subscriber sent PUBLISH_STATE_NOTIFY",
                    );
                }
                RequestStreamMessage::PublishStateNotify(msg)
                    if kind == MSG_PUBLISH && stage == PeerStage::Established =>
                {
                    self.receive_publish_state(id, msg);
                }
                msg @ (RequestStreamMessage::RequestOk(_)
                | RequestStreamMessage::RequestError(_))
                    if kind == MSG_PUBLISH && stage == PeerStage::Established =>
                {
                    self.update_response(id, msg)
                }
                _ => {
                    return self.fail_session(
                        SessionErrorCode::UnexpectedMessage,
                        "message not valid on this request stream",
                    );
                }
            }
        }
        if fin
            && !self.closed
            && let Some(stream) = self.peer_req_streams.get_mut(&sid)
        {
            stream.peer_fin = true;
            if stream.stage == PeerStage::Done || stream.binding.is_none() {
                self.peer_req_streams.remove(&sid);
            } else if matches!(stream.binding, Some((_, MSG_PUBLISH))) {
                // PUBLISH is the sole initiating message whose sender owes
                // a later PUBLISH_DONE even when there will be no updates.
                self.cancel_peer_stream(sid);
            }
        }
    }

    fn initiate_peer_request(&mut self, sid: StreamId, mut msg: RequestStreamMessage) {
        let Some(id) = msg.request_id().filter(|_| msg.is_request_initiator()) else {
            return self.fail_session(
                SessionErrorCode::UnexpectedMessage,
                "request initiator required",
            );
        };
        if !self.register_peer_id(id) {
            return;
        }
        let stream = self.peer_req_streams.get_mut(&sid).expect("request stream");
        stream.binding = Some((id, msg.message_type()));
        stream.update_scope = match &msg {
            RequestStreamMessage::Subscribe(request) => {
                Some(TokenScope::Play(request.track.namespace.clone()))
            }
            RequestStreamMessage::SubscribeNamespace(request) => {
                Some(TokenScope::Play(request.namespace_prefix.clone()))
            }
            RequestStreamMessage::SubscribeTracks(request) => {
                Some(TokenScope::Play(request.namespace_prefix.clone()))
            }
            RequestStreamMessage::Publish(request) => {
                Some(TokenScope::Publish(request.track.namespace.clone()))
            }
            RequestStreamMessage::Fetch(request) => {
                stream.fetch_priority = request.subscriber_priority();
                Some(TokenScope::Play(request.track.namespace.clone()))
            }
            RequestStreamMessage::PublishNamespace(request) => {
                Some(TokenScope::Publish(request.namespace.clone()))
            }
            _ => None,
        };
        self.peer_req_id_to_stream.insert(id, sid);
        if let Err(code) = self.receive_request_tokens(&mut msg) {
            if !self.closed {
                self.reject_request(id, code, "invalid authorization token");
            }
            return;
        }
        if !self.control.accepting() {
            return self.reject_request(id, RequestErrorCode::GoingAway, "session draining");
        }
        if namespace(&msg).is_some_and(TrackNamespace::is_unavailable_to_application) {
            return self.reject_request(
                id,
                RequestErrorCode::DoesNotExist,
                "unavailable namespace",
            );
        }
        if let Err(code) = msg.validate_filter_ranges(0) {
            return self.reject_request(id, code, "unsupported filter");
        }
        let event = match msg {
            RequestStreamMessage::PublishNamespace(request) => {
                MoqtSessionEvent::PublishNamespaceRequested {
                    stream_id: sid,
                    request,
                }
            }
            RequestStreamMessage::Publish(request) => {
                if !self.validate_publish_parent(&request) {
                    return;
                }
                if self
                    .inbound_alias_to_track
                    .get(&request.track_alias)
                    .is_some_and(|a| a.track != request.track && a.active())
                {
                    return self.fail_session(
                        SessionErrorCode::DuplicateTrackAlias,
                        "duplicate PUBLISH track alias",
                    );
                }
                let summary = match TrackPropertySummary::parse(&request.track_properties) {
                    Ok(p) if p.malformed => {
                        self.cancel_malformed_track(&request.track);
                        return self.reject_request(
                            id,
                            RequestErrorCode::MalformedTrack,
                            "malformed track",
                        );
                    }
                    Ok(p) if !p.mandatory_types.is_empty() => {
                        return self.reject_request(
                            id,
                            RequestErrorCode::UnsupportedExtension,
                            "unsupported track properties",
                        );
                    }
                    Ok(p) => p,
                    Err(error) => return self.fail_decode(error, "moq.publish.properties"),
                };
                if self
                    .begin_subscription(
                        id,
                        request.track.clone(),
                        &request.parameters,
                        Role::Subscriber,
                    )
                    .is_err()
                {
                    return self.reject_request(
                        id,
                        RequestErrorCode::ExcessiveLoad,
                        "subscription capacity reached",
                    );
                }
                self.set_publish_properties(id, request.largest_object(), &summary);
                MoqtSessionEvent::PublishRequested {
                    stream_id: sid,
                    request,
                }
            }
            RequestStreamMessage::Subscribe(request) => {
                if self
                    .begin_subscription(
                        id,
                        request.track.clone(),
                        &request.parameters,
                        Role::Publisher,
                    )
                    .is_err()
                {
                    return self.reject_request(
                        id,
                        RequestErrorCode::ExcessiveLoad,
                        "subscription capacity reached",
                    );
                }
                MoqtSessionEvent::SubscribeRequested {
                    stream_id: sid,
                    request,
                }
            }
            RequestStreamMessage::Fetch(request) => {
                if request.filter().is_relative() {
                    return self.reject_request(
                        id,
                        RequestErrorCode::InvalidRange,
                        "invalid FETCH location filter",
                    );
                }
                MoqtSessionEvent::FetchRequested {
                    stream_id: sid,
                    request,
                }
            }
            RequestStreamMessage::TrackStatus(request) => MoqtSessionEvent::TrackStatusRequested {
                stream_id: sid,
                request,
            },
            RequestStreamMessage::SubscribeNamespace(request) => {
                self.begin_peer_discovery(id, MSG_SUBSCRIBE_NAMESPACE, &request.namespace_prefix);
                MoqtSessionEvent::Discovery(DiscoveryEvent::SubscribeNamespaceRequested {
                    stream_id: sid,
                    request,
                })
            }
            RequestStreamMessage::SubscribeTracks(request) => {
                self.begin_peer_discovery(id, MSG_SUBSCRIBE_TRACKS, &request.namespace_prefix);
                MoqtSessionEvent::Discovery(DiscoveryEvent::SubscribeTracksRequested {
                    stream_id: sid,
                    request,
                })
            }
            _ => {
                return self
                    .fail_session(SessionErrorCode::UnexpectedMessage, "invalid request type");
            }
        };
        self.pending_events.push(event);
    }

    pub(super) fn cancel_peer_stream(&mut self, sid: StreamId) {
        let Some(stream) = self.peer_req_streams.remove(&sid) else {
            return;
        };
        let Some((id, _)) = stream.binding else {
            return;
        };
        if self.peer_req_id_to_stream.remove(&id).is_some() {
            self.retire_request(id);
            self.abort_request_stream(sid, StreamResetErrorCode::Cancelled);
            self.pending_events
                .push(MoqtSessionEvent::RequestCancelled { request_id: id });
        }
    }
}
