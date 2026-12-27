//! Draft-23 §§3.6, 4 and 9.5.2. Discovery owns the prefix and advertised
//! namespace set on one request stream. Child PUBLISH requests have their
//! own lifetimes. The application owns publication generations and grants.
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    fmt,
    time::Duration,
};

use moq_formats::{
    errors::MoqFormatResult,
    primitives::{FullTrackName, RequestId, TrackNamespace},
    transport::{
        error_codes::{RequestErrorCode, SessionErrorCode},
        messages::{
            MSG_REQUEST_UPDATE, MSG_SUBSCRIBE_NAMESPACE, MSG_SUBSCRIBE_TRACKS,
            NamespaceDoneMessage, NamespaceMessage, PublishRequest, PublishSkippedMessage,
            RequestErrorMessage, RequestOkMessage, RequestStreamMessage as Message,
            RequestUpdateMessage, SubscribeNamespaceRequest, SubscribeTracksRequest,
        },
        params::MessageParameter,
    },
};
use moq_quinn_proto::StreamId;

use super::{MAX_PENDING_STREAMS, MoqtSessionEngine, MoqtSessionEvent, TokenScope};
use crate::errors::{MoqProtoError, MoqProtoResult};

/// Notifications contain the reconstructed, validated full name. The receiver
/// must still authorize each request, including every prefix change.
#[derive(Clone, PartialEq, Eq)]
pub enum DiscoveryEvent {
    SubscribeNamespaceRequested {
        stream_id: StreamId,
        request: SubscribeNamespaceRequest,
    },
    SubscribeTracksRequested {
        stream_id: StreamId,
        request: SubscribeTracksRequest,
    },
    /// An inbound REQUEST_UPDATE waiting for an application grant. The
    /// acknowledged prefix remains active until accept_discovery_update.
    DiscoveryUpdated {
        request_id: RequestId,
        update: RequestUpdateMessage,
    },
    DiscoveryAccepted {
        request_id: RequestId,
    },
    NamespaceReceived {
        request_id: RequestId,
        namespace: TrackNamespace,
        parameters: Vec<MessageParameter>,
    },
    NamespaceDone {
        request_id: RequestId,
        namespace: TrackNamespace,
    },
    PublishSkipped {
        request_id: RequestId,
        track: FullTrackName,
    },
    /// The response stream ended. All implied NamespaceDone events precede it.
    DiscoveryFinished {
        request_id: RequestId,
    },
}

impl DiscoveryEvent {
    /// The original request ID, even when an update has its own ID.
    pub const fn request_id(&self) -> RequestId {
        match self {
            Self::SubscribeNamespaceRequested { request, .. } => request.request_id,
            Self::SubscribeTracksRequested { request, .. } => request.request_id,
            Self::DiscoveryUpdated { request_id, .. }
            | Self::DiscoveryAccepted { request_id }
            | Self::NamespaceReceived { request_id, .. }
            | Self::NamespaceDone { request_id, .. }
            | Self::PublishSkipped { request_id, .. }
            | Self::DiscoveryFinished { request_id } => *request_id,
        }
    }

    pub(super) const fn requires_peer_request(&self) -> bool {
        matches!(
            self,
            Self::SubscribeNamespaceRequested { .. }
                | Self::SubscribeTracksRequested { .. }
                | Self::DiscoveryUpdated { .. }
        )
    }
}

impl fmt::Debug for DiscoveryEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::SubscribeNamespaceRequested { .. } => "SubscribeNamespaceRequested",
            Self::SubscribeTracksRequested { .. } => "SubscribeTracksRequested",
            Self::DiscoveryUpdated { .. } => "DiscoveryUpdated",
            Self::DiscoveryAccepted { .. } => "DiscoveryAccepted",
            Self::NamespaceReceived { .. } => "NamespaceReceived",
            Self::NamespaceDone { .. } => "NamespaceDone",
            Self::PublishSkipped { .. } => "PublishSkipped",
            Self::DiscoveryFinished { .. } => "DiscoveryFinished",
        };
        let mut event = f.debug_struct(name);
        event.field("request_id", &self.request_id());
        if let Self::DiscoveryUpdated { update, .. } = self {
            event.field("update_id", &update.request_id);
        }
        event.finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Interest {
    Namespaces,
    Tracks,
}

impl Interest {
    fn message_type(self) -> u64 {
        match self {
            Self::Namespaces => MSG_SUBSCRIBE_NAMESPACE,
            Self::Tracks => MSG_SUBSCRIBE_TRACKS,
        }
    }
}

// A decoded field can be a slice of a frame containing a token. Retain
// just the name once it outlives the admission request.
fn retained_prefix(prefix: &TrackNamespace) -> TrackNamespace {
    TrackNamespace(
        prefix
            .0
            .iter()
            .map(|field| super::Bytes::copy_from_slice(field))
            .collect(),
    )
}

/// Sent updates retain only what their eventual OK changes on this stream.
/// Never retain credentials while waiting for an acknowledgement.
struct Change {
    id: RequestId,
    prefix: Option<TrackNamespace>,
}

impl Change {
    fn new(update: &RequestUpdateMessage) -> Self {
        let prefix = update
            .parameters
            .iter()
            .find_map(|parameter| match parameter {
                MessageParameter::TrackNamespacePrefix(prefix) => Some(retained_prefix(prefix)),
                _ => None,
            });
        Self {
            id: update.request_id,
            prefix,
        }
    }
}

struct Incoming {
    change: Change,
    // Taken exactly once on dispatch. A queued error cannot jump ahead of
    // an earlier request that is still being authorized.
    work: Option<Result<RequestUpdateMessage, RequestErrorCode>>,
}

struct Request<U> {
    interest: Interest,
    prefix: TrackNamespace,
    accepted: bool,
    updates: VecDeque<U>,
}

impl<U> Request<U> {
    fn new(interest: Interest, prefix: TrackNamespace) -> Self {
        Self {
            interest,
            prefix,
            accepted: false,
            updates: VecDeque::new(),
        }
    }

    fn matches(&self, interest: Interest, namespace: &TrackNamespace) -> bool {
        self.accepted && self.interest == interest && namespace.starts_with_prefix(&self.prefix)
    }

    fn join(&self, suffix: TrackNamespace) -> MoqFormatResult<TrackNamespace> {
        // Prefix and suffix may each be well formed yet violate the tuple
        // count or byte limit when combined.
        TrackNamespace::new(self.prefix.0.iter().cloned().chain(suffix.0).collect())
    }
}

#[derive(Default)]
pub(super) struct Discovery {
    local: HashMap<RequestId, Request<Change>>,
    peer: HashMap<RequestId, Request<Incoming>>,
    // One session-wide bound, even when there are many matching prefixes.
    // The original request ID distinguishes overlapping subscriptions.
    namespaces: BTreeSet<(RequestId, TrackNamespace)>,
}

impl fmt::Debug for Discovery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Discovery")
            .field("local", &self.local.len())
            .field("peer", &self.peer.len())
            .field("namespaces", &self.namespaces.len())
            .finish()
    }
}

impl Discovery {
    pub(super) fn is_local(&self, id: RequestId) -> bool {
        self.local.contains_key(&id)
    }

    pub(super) fn has_outgoing_updates(&self, id: RequestId) -> bool {
        self.local.get(&id).is_some_and(|r| !r.updates.is_empty())
    }

    fn update_capacity<U>(requests: &HashMap<RequestId, Request<U>>) -> bool {
        requests.values().map(|r| r.updates.len()).sum::<usize>() < MAX_PENDING_STREAMS
    }

    fn may_announce(&self, key: &(RequestId, TrackNamespace)) -> bool {
        self.namespaces.len() < MAX_PENDING_STREAMS || self.namespaces.contains(key)
    }

    fn suffix(
        &self,
        id: RequestId,
        interest: Interest,
        name: &TrackNamespace,
    ) -> Option<TrackNamespace> {
        let peer = self.peer.get(&id)?;
        if !peer.matches(interest, name) || name.is_unavailable_to_application() {
            return None;
        }
        TrackNamespace::new(name.0.clone()).ok()?;
        Some(TrackNamespace(name.0[peer.prefix.0.len()..].to_vec()))
    }
}

impl MoqtSessionEngine {
    pub fn send_subscribe_namespace(
        &mut self,
        namespace_prefix: TrackNamespace,
        parameters: Vec<MessageParameter>,
    ) -> MoqProtoResult<RequestId> {
        let id =
            self.queue_local_bi_request(Message::SubscribeNamespace(SubscribeNamespaceRequest {
                request_id: self.local.next_id()?,
                namespace_prefix: namespace_prefix.clone(),
                parameters,
            }))?;
        self.discovery
            .local
            .insert(id, Request::new(Interest::Namespaces, namespace_prefix));
        Ok(id)
    }

    pub fn send_subscribe_tracks(
        &mut self,
        namespace_prefix: TrackNamespace,
        parameters: Vec<MessageParameter>,
    ) -> MoqProtoResult<RequestId> {
        let id = self.queue_local_bi_request(Message::SubscribeTracks(SubscribeTracksRequest {
            request_id: self.local.next_id()?,
            namespace_prefix: namespace_prefix.clone(),
            parameters,
        }))?;
        self.discovery
            .local
            .insert(id, Request::new(Interest::Tracks, namespace_prefix));
        Ok(id)
    }

    pub(super) fn begin_peer_discovery(
        &mut self,
        id: RequestId,
        kind: u64,
        prefix: &TrackNamespace,
    ) {
        let interest = match kind {
            MSG_SUBSCRIBE_NAMESPACE => Interest::Namespaces,
            MSG_SUBSCRIBE_TRACKS => Interest::Tracks,
            _ => unreachable!("expected a discovery request"),
        };
        self.discovery
            .peer
            .insert(id, Request::new(interest, retained_prefix(prefix)));
    }

    pub(super) fn accept_local_discovery(&mut self, id: RequestId) {
        self.discovery
            .local
            .get_mut(&id)
            .expect("pending discovery")
            .accepted = true;
        self.pending_events.push(MoqtSessionEvent::Discovery(
            DiscoveryEvent::DiscoveryAccepted { request_id: id },
        ));
    }

    /// Queue the initial OK before releasing any pipelined update for admission.
    pub fn accept_discovery(&mut self, id: RequestId) -> bool {
        let Some(request) = self.discovery.peer.get(&id) else {
            return false;
        };
        let Some(sid) = self.pending_peer_stream(id, request.interest.message_type()) else {
            return false;
        };
        if !self.accept_peer_stream(sid, Message::RequestOk(RequestOkMessage::default())) {
            return false;
        }
        self.discovery
            .peer
            .get_mut(&id)
            .expect("accepted discovery")
            .accepted = true;
        self.dispatch_discovery_update(id);
        self.peer_request_active(id)
    }

    /// Advertise the full namespace. Only its suffix is serialized. A repeat
    /// refreshes the entry, so it still requires just one NAMESPACE_DONE.
    pub fn send_namespace(
        &mut self,
        id: RequestId,
        namespace: &TrackNamespace,
        parameters: Vec<MessageParameter>,
    ) -> bool {
        let Some(namespace_suffix) = self.discovery.suffix(id, Interest::Namespaces, namespace)
        else {
            return false;
        };
        let key = (id, namespace.clone());
        // No base -23 parameter is defined on NAMESPACE (§9.15).
        if !parameters.is_empty() || !self.discovery.may_announce(&key) {
            return false;
        }
        let msg = Message::Namespace(NamespaceMessage {
            namespace_suffix,
            parameters,
        });
        if !self.write_response(self.peer_req_id_to_stream[&id], msg, false) {
            return false;
        }
        self.discovery.namespaces.insert(key);
        true
    }

    pub fn send_namespace_done(&mut self, id: RequestId, namespace: &TrackNamespace) -> bool {
        let Some(namespace_suffix) = self.discovery.suffix(id, Interest::Namespaces, namespace)
        else {
            return false;
        };
        let key = (id, namespace.clone());
        if !self.discovery.namespaces.contains(&key) {
            return false;
        }
        let msg = Message::NamespaceDone(NamespaceDoneMessage { namespace_suffix });
        if !self.write_response(self.peer_req_id_to_stream[&id], msg, false) {
            return false;
        }
        self.discovery.namespaces.remove(&key);
        true
    }

    /// §3.6.3 scopes a skip to one publication, not the whole name. The
    /// publisher must suppress retries for that generation in its own view.
    pub fn send_publish_skipped(&mut self, id: RequestId, track: &FullTrackName) -> bool {
        let Some(namespace) = self
            .discovery
            .suffix(id, Interest::Tracks, &track.namespace)
        else {
            return false;
        };
        if track.namespace.validate_track_name(&track.name).is_err() {
            return false;
        }
        let msg = Message::PublishSkipped(PublishSkippedMessage {
            track_suffix: FullTrackName {
                namespace,
                name: track.name.clone(),
            },
        });
        self.write_response(self.peer_req_id_to_stream[&id], msg, false)
    }

    /// The responder's FIN withdraws the current set. An unanswered update
    /// requires an explicit response before the stream can be finished.
    pub fn finish_discovery(&mut self, id: RequestId) {
        let Some(peer) = self.discovery.peer.get(&id).filter(|p| p.accepted) else {
            return;
        };
        if let Some(next) = peer.updates.front() {
            return self.reject_discovery_update(id, next.change.id, RequestErrorCode::GoingAway);
        }
        self.send_fin(self.peer_req_id_to_stream[&id]);
        self.finish_peer_request(id);
    }

    /// §4.2.2 and §9.5.2. An accepted prefix change implicitly withdraws
    /// exactly the old entries that do not also match the new prefix.
    fn withdraw_names(&mut self, id: RequestId, keep: Option<&TrackNamespace>, notify: bool) {
        self.discovery.namespaces.retain(|(owner, namespace)| {
            if *owner != id || keep.is_some_and(|prefix| namespace.starts_with_prefix(prefix)) {
                return true;
            }
            if notify {
                self.pending_events.push(MoqtSessionEvent::Discovery(
                    DiscoveryEvent::NamespaceDone {
                        request_id: id,
                        namespace: namespace.clone(),
                    },
                ));
            }
            false
        });
    }

    pub(super) fn close_discovery(&mut self, id: RequestId) {
        if let Some(local) = self.discovery.local.remove(&id) {
            if local.accepted {
                self.withdraw_names(id, None, true);
                self.pending_events.push(MoqtSessionEvent::Discovery(
                    DiscoveryEvent::DiscoveryFinished { request_id: id },
                ));
            }
        } else if self.discovery.peer.remove(&id).is_some() {
            self.withdraw_names(id, None, false);
        }
    }

    pub(super) fn discovery_update_target(&self, id: RequestId) -> Option<(StreamId, u64)> {
        let request = self.discovery.local.get(&id)?;
        if !request.accepted
            || request.updates.len() >= self.control.update_limit()
            || !Discovery::update_capacity(&self.discovery.local)
        {
            return None;
        }
        Some((self.local.stream(id)?, request.interest.message_type()))
    }

    pub(super) fn commit_discovery_update(
        &mut self,
        id: RequestId,
        update: &RequestUpdateMessage,
    ) -> MoqProtoResult<()> {
        let local = self
            .discovery
            .local
            .get_mut(&id)
            .ok_or(MoqProtoError::RequestUnavailable)?;
        local.updates.push_back(Change::new(update));
        Ok(())
    }

    /// Process token compression in wire order, even while an earlier
    /// request awaits authorization. Prefix mutations are not coalescible.
    pub(super) fn receive_discovery_update(
        &mut self,
        id: RequestId,
        mut update: RequestUpdateMessage,
    ) {
        if !self.register_peer_id(update.request_id) {
            return;
        }
        let Some(peer) = self.discovery.peer.get(&id) else {
            return self.fail_session(
                SessionErrorCode::UnexpectedMessage,
                "update without discovery request",
            );
        };
        if let Err(error) = update.validate_for(peer.interest.message_type()) {
            return self.fail_decode(error, "moq.discovery_update");
        }
        if !Discovery::update_capacity(&self.discovery.peer) {
            return self.fail_session(
                SessionErrorCode::InternalError,
                "discovery update capacity reached",
            );
        }
        let change = Change::new(&update);
        let prefix = change
            .prefix
            .as_ref()
            .or_else(|| {
                peer.updates
                    .iter()
                    .rev()
                    .find_map(|queued| queued.change.prefix.as_ref())
            })
            .unwrap_or(&peer.prefix);
        let reserved = prefix.is_unavailable_to_application();
        let result = self.receive_update_tokens(TokenScope::Play(prefix.clone()), &mut update);
        if self.closed {
            return;
        }
        let work = result.and_then(|()| {
            if reserved {
                return Err(RequestErrorCode::DoesNotExist);
            }
            // The endpoint does not advertise MAX_FILTER_RANGES.
            MessageParameter::validate_filter_ranges(&update.parameters, 0)?;
            Ok(update)
        });
        let peer = self.discovery.peer.get_mut(&id).expect("open discovery");
        peer.updates.push_back(Incoming {
            change,
            work: Some(work),
        });
        self.dispatch_discovery_update(id);
    }

    fn dispatch_discovery_update(&mut self, id: RequestId) {
        let Some(peer) = self.discovery.peer.get_mut(&id).filter(|p| p.accepted) else {
            return;
        };
        let Some(next) = peer.updates.front_mut() else {
            return;
        };
        match next.work.take() {
            None => {}
            Some(Err(code)) => {
                let update_id = next.change.id;
                self.reject_discovery_update(id, update_id, code);
            }
            Some(Ok(update)) => {
                self.pending_events.push(MoqtSessionEvent::Discovery(
                    DiscoveryEvent::DiscoveryUpdated {
                        request_id: id,
                        update,
                    },
                ));
            }
        }
    }

    pub fn discovery_update_active(&self, id: RequestId, update_id: RequestId) -> bool {
        self.discovery.peer.get(&id).is_some_and(|peer| {
            peer.accepted
                && peer
                    .updates
                    .front()
                    .is_some_and(|u| u.work.is_none() && u.change.id == update_id)
        })
    }

    pub fn accept_discovery_update(&mut self, id: RequestId, update_id: RequestId) -> bool {
        if !self.discovery_update_active(id, update_id) {
            return false;
        }
        let sid = self.peer_req_id_to_stream[&id];
        if !self.write_response(sid, Message::RequestOk(RequestOkMessage::default()), false) {
            return false;
        }
        let peer = self.discovery.peer.get_mut(&id).expect("open discovery");
        let update = peer.updates.pop_front().expect("pending update");
        if let Some(prefix) = update.change.prefix {
            peer.prefix = prefix.clone();
            self.withdraw_names(id, Some(&prefix), false);
        }
        self.dispatch_discovery_update(id);
        true
    }

    pub fn reject_discovery_update(
        &mut self,
        id: RequestId,
        update_id: RequestId,
        code: RequestErrorCode,
    ) {
        if !self.discovery_update_active(id, update_id) {
            return;
        }
        let msg = Message::RequestError(RequestErrorMessage {
            error_code: code,
            retry_interval_ms: None,
            reason_phrase: String::new(),
            details: vec![],
        });
        if self.write_response(self.peer_req_id_to_stream[&id], msg, true) {
            self.finish_peer_request(id);
            self.pending_events
                .push(MoqtSessionEvent::RequestCancelled { request_id: id });
        }
    }

    /// The first response and request GOAWAY use the common stream parser.
    /// Everything else must match the accepted discovery kind or the head
    /// of the ordered REQUEST_UPDATE queue.
    pub(super) fn discovery_response(&mut self, id: RequestId, message: Message) {
        let local = self.discovery.local.get_mut(&id).expect("local discovery");
        let event = match message {
            Message::Namespace(msg) if local.interest == Interest::Namespaces => {
                let namespace = match local.join(msg.namespace_suffix) {
                    Ok(name) => name,
                    Err(error) => return self.fail_decode(error, "moq.namespace"),
                };
                let key = (id, namespace.clone());
                if !self.discovery.may_announce(&key) {
                    return self.fail_request(id, RequestErrorCode::ExcessiveLoad, 0, None, true);
                }
                self.discovery.namespaces.insert(key);
                DiscoveryEvent::NamespaceReceived {
                    request_id: id,
                    namespace,
                    parameters: msg.parameters,
                }
            }
            Message::NamespaceDone(msg) if local.interest == Interest::Namespaces => {
                let namespace = match local.join(msg.namespace_suffix) {
                    Ok(name) => name,
                    Err(error) => return self.fail_decode(error, "moq.namespace_done"),
                };
                if !self.discovery.namespaces.remove(&(id, namespace.clone())) {
                    return self.fail_session(
                        SessionErrorCode::UnexpectedMessage,
                        "NAMESPACE_DONE without NAMESPACE",
                    );
                }
                DiscoveryEvent::NamespaceDone {
                    request_id: id,
                    namespace,
                }
            }
            Message::PublishSkipped(msg) if local.interest == Interest::Tracks => {
                let mut track = msg.track_suffix;
                track.namespace = match local.join(track.namespace) {
                    Ok(name) => name,
                    Err(error) => return self.fail_decode(error, "moq.publish_skipped"),
                };
                if let Err(error) = track.namespace.validate_track_name(&track.name) {
                    return self.fail_decode(error, "moq.publish_skipped");
                }
                DiscoveryEvent::PublishSkipped {
                    request_id: id,
                    track,
                }
            }
            Message::RequestOk(ok) if !local.updates.is_empty() => {
                if let Err(error) = ok.validate_for(MSG_REQUEST_UPDATE) {
                    return self.fail_decode(error, "moq.discovery_update_ok");
                }
                let change = local.updates.pop_front().expect("pending discovery update");
                self.pending_events.push(MoqtSessionEvent::RequestUpdated {
                    request_id: id,
                    update_id: change.id,
                    largest_object: ok.largest_object(),
                });
                if let Some(prefix) = change.prefix {
                    local.prefix = prefix.clone();
                    self.withdraw_names(id, Some(&prefix), true);
                }
                return;
            }
            Message::RequestError(error) if !local.updates.is_empty() => {
                if let Err(error) = error.validate_for(MSG_REQUEST_UPDATE) {
                    return self.fail_decode(error, "moq.discovery_update_error");
                }
                return self.fail_request(
                    id,
                    error.error_code,
                    error.reason_phrase.len(),
                    error.retry_interval_ms.map(Duration::from_millis),
                    false,
                );
            }
            _ => {
                return self.fail_session(
                    SessionErrorCode::UnexpectedMessage,
                    "unexpected discovery response",
                );
            }
        };
        self.pending_events.push(MoqtSessionEvent::Discovery(event));
    }

    /// Bind a derived PUBLISH to an accepted SUBSCRIBE_TRACKS. The responder
    /// cannot initiate a child after completing its parent request.
    pub(super) fn validate_outbound_publish_parent(&self, message: &Message) -> MoqProtoResult<()> {
        let Message::Publish(request) = message else {
            return Ok(());
        };
        if let Some(id) = publish_parent(request)
            && (request.track.namespace.is_unavailable_to_application()
                || !self
                    .discovery
                    .peer
                    .get(&id)
                    .is_some_and(|peer| peer.matches(Interest::Tracks, &request.track.namespace)))
        {
            return Err(MoqProtoError::Protocol("invalid PUBLISH discovery parent"));
        }
        Ok(())
    }

    /// PUBLISH travels on a different stream. It can arrive before the OK
    /// of the original discovery or a prefix change, or after cancellation.
    /// A retired local ID is only a correlation hint. Every PUBLISH still
    /// goes through the ordinary independent admission path.
    pub(super) fn validate_publish_parent(&mut self, request: &PublishRequest) -> bool {
        let Some(id) = publish_parent(request) else {
            return true;
        };
        let namespace = &request.track.namespace;
        let valid = match self.discovery.local.get(&id) {
            Some(local) => {
                local.interest == Interest::Tracks
                    && self.local.stream(id).is_some()
                    && (namespace.starts_with_prefix(&local.prefix)
                        || local
                            .updates
                            .iter()
                            .filter_map(|u| u.prefix.as_ref())
                            .any(|prefix| namespace.starts_with_prefix(prefix)))
            }
            None => {
                id.is_client_initiated() == self.local.next.is_client_initiated()
                    && id < self.local.next
                    && !self.local.contains(id)
                    && !self
                        .discovery
                        .local
                        .values()
                        .any(|r| r.updates.iter().any(|u| u.id == id))
            }
        };
        if !valid {
            self.reject_request(
                request.request_id,
                RequestErrorCode::Uninterested,
                "unmatched discovery request",
            );
        }
        valid
    }
}

pub(super) fn publish_parent(request: &PublishRequest) -> Option<RequestId> {
    request
        .parameters
        .iter()
        .find_map(|parameter| match parameter {
            MessageParameter::SubscribeTracksId(id) => Some(*id),
            _ => None,
        })
}
