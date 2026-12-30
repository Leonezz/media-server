use std::{
    collections::{HashMap, HashSet, VecDeque},
    num::NonZeroUsize,
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use moq_formats::{
    errors::MoqFormatError,
    loc::LocProperty,
    primitives::{
        FullTrackName, GroupId, Location, MoqtVersion, ObjectId, PublisherPriority, RequestId,
        SubgroupId, SubscriberPriority, TrackAlias, TrackNamespace,
    },
    transport::{
        data_streams::{FetchObjectRecord, FetchStreamState, ObjectStatus, UniStreamHeader},
        error_codes::{PublishDoneCode, RequestErrorCode, SessionErrorCode, StreamResetErrorCode},
        kvp::RawKeyValuePair,
        messages::{
            FetchRequest, PublishNamespaceRequest, PublishRequest, PublishStateNotifyMessage,
            RequestStreamMessage, RequestUpdateMessage, SubscribeRequest, TrackStatusRequest,
        },
        params::{AuthToken, GroupOrder, SetupOption},
    },
};
use moq_quinn_proto::StreamId;
use wire_codec::{WireDecode, WireFrame};

use crate::errors::MoqProtoError;
use crate::underlay_engine::{MoqEndpointRole, MoqUnderlayKind};

mod auth;
mod control;
pub use auth::TokenScope;
use control::SessionControl;
mod data_streams;
mod deadlines;
pub use deadlines::{DeliveryTimeouts, ForwardingDeadlines};
mod debug;
mod discovery;
pub use discovery::DiscoveryEvent;
mod fetch;
pub use fetch::{FetchDeadlines, FetchResponseState, fetch_record_location};
mod forwarding;
mod group_order;
pub use forwarding::{
    DatagramSource, ForwardedObject, ObjectDelivery, ObjectEvent, ObjectMode, SubgroupSource,
};
mod local_requests;
mod peer_requests;
mod subscriptions;
use fetch::OutboundFetch;
use subscriptions::{OutboundDelivery, SubgroupRecipients, Subscription};

use local_requests::LocalRequests;
use peer_requests::{PeerRequestIds, PeerStream};

/// A subscriber needs the alias in SUBSCRIBE_OK before it can consume
/// any subgroup, including the catalog.
const SUBSCRIBE_REPLY_PRIORITY: i32 = i32::MAX;

/// Raw control/request message trace captured only when `record_wire_traces` is enabled.
#[derive(Clone, PartialEq, Eq)]
pub struct MoqtControlTrace {
    pub is_tx: bool,
    pub stream_id: u64,
    pub msg_kind: &'static str,
    pub raw_bytes: Bytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OutboundSubgroupKey {
    pub track_alias: TrackAlias,
    pub group_id: GroupId,
    pub subgroup_id: SubgroupId,
}

/// Scheduling inputs from MOQT §5.1.2. Only the transport knows which
/// previously opened streams still compete with this one for transmission.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StreamPriority {
    pub subscriber: SubscriberPriority,
    pub publisher: PublisherPriority,
    pub order: GroupOrder,
}

/// The leading object of an accepted Fill competes with live streams
/// belonging to the same subscription. Standalone FETCHes have no alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FillPosition {
    pub track_alias: TrackAlias,
    pub group_id: GroupId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundUniContext {
    Control,
    Subgroup {
        key: OutboundSubgroupKey,
        source: SubgroupSource,
        priority: StreamPriority,
    },
    Fetch {
        request_id: RequestId,
        priority: StreamPriority,
        fill: Option<FillPosition>,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub enum MoqtTransportAction {
    /// Request caller to allocate a new QUIC bidirectional stream and associate it with `request_id`.
    OpenBiRequestStream {
        request_id: RequestId,
        initial_bytes: Bytes,
    },
    /// A unidirectional control, subgroup or fetch stream. Its type is the first vi64.
    OpenUniDataStream {
        context: OutboundUniContext,
        initial_bytes: Bytes,
        fin: bool,
    },
    /// Write bytes to an already open stream.
    WriteStream {
        stream_id: StreamId,
        bytes: Bytes,
        fin: bool,
    },
    /// Update QUIC stream send priority (`higher` = sent earlier).
    SetStreamPriority {
        stream_id: StreamId,
        priority: i32,
    },
    /// Apply an accepted update to live subgroups still waiting for a QUIC
    /// stream. Previously accepted Fills keep their own request priority.
    SetPendingSubgroupPriority {
        track_alias: TrackAlias,
        subscriber: SubscriberPriority,
    },
    /// Abruptly reset an outbound stream (e.g. dropping stale video GOP under congestion).
    ResetStream {
        stream_id: StreamId,
        code: StreamResetErrorCode,
    },
    /// Cancel a queued subgroup stream open that has not yet been assigned a QUIC `StreamId`.
    CancelPendingSubgroup {
        key: OutboundSubgroupKey,
    },
    CancelFetch {
        request_id: RequestId,
    },
    /// A relay must abort a malformed track's FETCH or Fill even if stream
    /// credit has not yet been granted. Preserve its identifying header.
    FailFetch {
        request_id: RequestId,
    },
    /// Send STOP_SENDING on an inbound stream.
    StopSending {
        stream_id: StreamId,
        code: StreamResetErrorCode,
    },
    /// Send an unreliable MOQT datagram.
    SendDatagram {
        source: DatagramSource,
        track_alias: TrackAlias,
        location: Location,
        bytes: Bytes,
    },
    /// Terminate the entire MOQT session with a normative [`SessionErrorCode`].
    CloseSession {
        code: SessionErrorCode,
        reason: String,
    },
}

fn initiated_locally(role: MoqEndpointRole, id: StreamId) -> bool {
    matches!(
        (role, id.initiator()),
        (MoqEndpointRole::Client, moq_quinn_proto::Side::Client)
            | (MoqEndpointRole::Server, moq_quinn_proto::Side::Server)
    )
}

/// A responder's FIN can follow the reply in a separate write (FETCH).
/// A bare FIN acknowledging the peer's completed response can drain lazily.
pub(crate) fn terminal_reply(role: MoqEndpointRole, id: StreamId, bytes: &[u8], fin: bool) -> bool {
    fin && id.dir() == moq_quinn_proto::Dir::Bi
        && (!bytes.is_empty() || !initiated_locally(role, id))
}

#[derive(Clone, PartialEq, Eq)]
pub enum MoqtSessionEvent {
    Discovery(DiscoveryEvent),
    SetupCompleted {
        version: MoqtVersion,
    },
    PublishNamespaceRequested {
        stream_id: StreamId,
        request: PublishNamespaceRequest,
    },
    PublishRequested {
        stream_id: StreamId,
        request: PublishRequest,
    },
    SubscribeRequested {
        stream_id: StreamId,
        request: SubscribeRequest,
    },
    FetchRequested {
        stream_id: StreamId,
        request: FetchRequest,
    },
    TrackStatusRequested {
        stream_id: StreamId,
        request: TrackStatusRequest,
    },
    TrackStatusReceived {
        request_id: RequestId,
        largest_object: Option<Location>,
        track_properties: Vec<RawKeyValuePair>,
    },
    ServerSubscribeAccepted {
        request_id: RequestId,
        track: FullTrackName,
        track_alias: TrackAlias,
        largest_object: Option<Location>,
        track_properties: Vec<RawKeyValuePair>,
    },
    FetchAccepted {
        request_id: RequestId,
        group_order: GroupOrder,
        largest_object: Option<Location>,
        track_properties: Vec<RawKeyValuePair>,
    },
    /// Emitted when a locally initiated `PUBLISH_NAMESPACE` is accepted with `REQUEST_OK`.
    PublishNamespaceAccepted {
        request_id: RequestId,
        namespace: TrackNamespace,
    },
    PublishAccepted {
        request_id: RequestId,
        track: FullTrackName,
        track_alias: TrackAlias,
    },
    PublishDone {
        request_id: RequestId,
        status_code: PublishDoneCode,
        stream_count: u64,
    },
    /// §9.10. The peer reports a change at the publisher. This event
    /// carries no request credit and never expands the subscriber's grant.
    PublishStateNotified {
        request_id: RequestId,
        state: PublishStateNotifyMessage,
    },
    SubscriptionUpdated {
        request_id: RequestId,
        update: RequestUpdateMessage,
    },
    RequestUpdated {
        request_id: RequestId,
        update_id: RequestId,
        largest_object: Option<Location>,
    },
    RequestGoaway {
        request_id: RequestId,
        new_session_uri: String,
        timeout: Option<Duration>,
    },
    /// Emitted when any locally initiated bidirectional request is rejected with `REQUEST_ERROR`.
    RequestRejected {
        request_id: RequestId,
        error_code: RequestErrorCode,
        /// §9.4.1. None means do not retry, zero permits an immediate retry.
        retry_after: Option<Duration>,
        reason_bytes: usize,
    },
    /// QUIC can discard all stream bytes on reset, including the header.
    /// A known FETCH reset is reported as RequestRejected instead.
    InboundDataReset {
        subgroup: Option<(FullTrackName, TrackAlias, GroupId, RequestId)>,
        code: StreamResetErrorCode,
    },
    /// An object or boundary for an endpoint operating on opaque MOQT tracks.
    Object {
        request_id: RequestId,
        event: ObjectEvent,
    },
    InboundObject {
        request_id: RequestId,
        track: FullTrackName,
        track_alias: TrackAlias,
        group_id: GroupId,
        subgroup_id: SubgroupId,
        object_id: ObjectId,
        status: ObjectStatus,
        properties: Vec<LocProperty>,
        raw_properties: Bytes,
        payload: Bytes,
        from_datagram: bool,
    },
    InboundFetchObject {
        request_id: RequestId,
        track: FullTrackName,
        record: FetchObjectRecord,
        raw_properties: Bytes,
    },
    FillAborted {
        request_id: RequestId,
        subscription: RequestId,
    },
    FetchStreamFinished {
        request_id: RequestId,
    },
    RequestCancelled {
        request_id: RequestId,
    },
    GoawayReceived {
        new_session_uri: String,
        timeout: Option<Duration>,
    },
}

#[derive(Debug, Default)]
pub struct MoqtEnginePoll {
    /// Local cause of a terminal action, consumed once and never sent to the peer.
    pub failure: Option<MoqProtoError>,
    pub actions: Vec<MoqtTransportAction>,
    pub events: Vec<MoqtSessionEvent>,
    pub next_timeout: Option<Instant>,
}

#[derive(Debug)]
struct InboundTrack {
    track: FullTrackName,
    // Several subscriptions can share an alias, but only for this track.
    // An empty list is a tombstone for late media (§3.1.3).
    requests: Vec<RequestId>,
}

impl InboundTrack {
    fn active(&self) -> bool {
        !self.requests.is_empty()
    }
}

/// A fill borrows a subscription's authorization but owns a separate stream.
/// The decoder can see data before the request stream carries its response.
#[derive(Debug)]
struct InboundFetch {
    track: FullTrackName,
    subscription: Option<RequestId>,
    // Only an initial Fill can depend on properties still in flight.
    state: Option<FetchStreamState>,
    // End offsets of reads before SUBSCRIBE_OK, for opaque relay timestamps.
    deferred_reads: Vec<(usize, Instant)>,
    stream_id: Option<StreamId>,
}

#[derive(Debug)]
struct InboundUniState {
    read_order: group_order::ReadOrder,
    // A split stream header must not attach to a request issued after its
    // first bytes were received. Local request IDs increase monotonically.
    local_request_end: RequestId,
    buf: BytesMut,
    header: Option<UniStreamHeader>,
    /// First byte of a partial FETCH record or incomplete subgroup header.
    record_start: Option<Instant>,
    subgroup_times: data_streams::SubgroupTimes,
    previous_object: Option<ObjectId>,
    resolved_subgroup: Option<SubgroupId>,
    subgroup_ended: bool,
    recipients: SubgroupRecipients,
    end: Option<InboundUniEnd>,
}

/// A subgroup can finish before its track alias is bound. Keep the first
/// terminal indication with the received bytes until delivery or eviction.
#[derive(Debug, Clone, Copy)]
struct InboundUniEnd {
    received_at: Instant,
    reset: Option<StreamResetErrorCode>,
}

#[derive(Debug)]
struct ActiveOutboundSubgroup {
    deadlines: deadlines::StreamDeadlines,
    source: SubgroupSource,
    stream_id: Option<StreamId>,
    pending_buf: BytesMut,
    pending_fin: bool,
    finished: bool,
    previous_object: ObjectId,
}

pub(crate) const MAX_QUEUED_STREAM_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_PENDING_STREAMS: usize = 1024;
pub(crate) const MAX_UNRESOLVED_ALIAS_STREAMS: usize = 16;
pub(crate) const MAX_UNRESOLVED_ALIAS_STREAM_BYTES: usize = 256 * 1024;
pub(crate) const MAX_UNRESOLVED_ALIAS_TOTAL_BYTES: usize = 1024 * 1024;
pub const DEFAULT_PENDING_VIDEO_GROUPS: NonZeroUsize = NonZeroUsize::new(2).unwrap();

#[derive(Debug, Clone)]
pub struct MoqtEngineConfig {
    pub setup_timeout: Duration,
    /// Maximum inbound token cache in bytes. Zero disables alias registration.
    pub max_auth_token_cache_size: u64,
    pub max_pending_video_groups: NonZeroUsize,
    /// Media endpoints interpret LOC. Relays forward the original MOQT property body.
    pub object_mode: ObjectMode,
    pub server_implementation: String,
}

impl Default for MoqtEngineConfig {
    fn default() -> Self {
        Self {
            setup_timeout: Duration::from_secs(5),
            max_auth_token_cache_size: 0,
            max_pending_video_groups: DEFAULT_PENDING_VIDEO_GROUPS,
            object_mode: ObjectMode::Media,
            server_implementation: format!("yams/{}", env!("CARGO_PKG_VERSION")),
        }
    }
}

/// Pure synchronous deterministic MOQT draft-23 session state machine,
/// operating symmetrically in either [`MoqEndpointRole::Server`] or [`MoqEndpointRole::Client`] mode.
pub struct MoqtSessionEngine {
    role: MoqEndpointRole,
    cfg: MoqtEngineConfig,
    version: MoqtVersion,
    control: SessionControl,
    tokens: auth::TokenCache,

    // Peer IDs span request streams and updates, including out-of-order arrivals.
    seen_peer_request_ids: PeerRequestIds,
    peer_req_streams: HashMap<StreamId, PeerStream>,
    peer_req_id_to_stream: HashMap<RequestId, StreamId>,

    local: LocalRequests,
    // The unidirectional data stream may outlive its FETCH request stream.
    inbound_fetches: HashMap<RequestId, InboundFetch>,

    subscriptions: HashMap<RequestId, Subscription>,
    discovery: discovery::Discovery,
    outbound_fetches: HashMap<RequestId, OutboundFetch>,
    delivery: OutboundDelivery,
    now: Instant,

    // Track alias registries
    next_egress_alias: u64,
    inbound_alias_to_track: HashMap<TrackAlias, InboundTrack>,
    // Only inactive aliases are evictable. Never evict a live request to
    // make room for late-stream suppression.
    retired_inbound_aliases: VecDeque<TrackAlias>,

    // Data plane streams
    inbound_uni: HashMap<StreamId, InboundUniState>,
    ignored_inbound_uni: HashSet<StreamId>,
    outbound_subgroups: HashMap<OutboundSubgroupKey, ActiveOutboundSubgroup>,
    stopped_subgroups: HashSet<OutboundSubgroupKey>,
    uni_stream_to_subgroup: HashMap<StreamId, OutboundSubgroupKey>,
    active_video_groups: HashMap<TrackAlias, VecDeque<OutboundSubgroupKey>>,
    evict_stale_video_groups: bool,

    // Telemetry & optional zero-cost WireTap raw control recording
    groups_reset_dropped: u64,
    requests_rx: u64,
    requests_tx: u64,
    record_wire_traces: bool,
    wire_traces: Vec<MoqtControlTrace>,

    pending_actions: Vec<MoqtTransportAction>,
    pending_events: Vec<MoqtSessionEvent>,
    failure: Option<MoqProtoError>,
    closed: bool,
}

impl MoqtSessionEngine {
    /// Construct the server endpoint and initiate its own unidirectional control stream.
    pub fn try_new(
        now: Instant,
        underlay_kind: MoqUnderlayKind,
        version: MoqtVersion,
        cfg: MoqtEngineConfig,
    ) -> crate::errors::MoqProtoResult<Self> {
        Self::new_with_role(
            MoqEndpointRole::Server,
            now,
            underlay_kind,
            version,
            None,
            None,
            None,
            false,
            cfg,
        )
    }

    /// Construct a client-role MOQT session engine that immediately opens the Session Control
    /// unidirectional stream and transmits `SETUP`.
    #[allow(clippy::too_many_arguments)]
    pub fn try_new_client(
        now: Instant,
        underlay_kind: MoqUnderlayKind,
        version: MoqtVersion,
        authority: Option<String>,
        path: Option<String>,
        setup_auth_token: Option<AuthToken>,
        record_wire_traces: bool,
        cfg: MoqtEngineConfig,
    ) -> crate::errors::MoqProtoResult<Self> {
        Self::new_with_role(
            MoqEndpointRole::Client,
            now,
            underlay_kind,
            version,
            authority,
            path,
            setup_auth_token,
            record_wire_traces,
            cfg,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_role(
        role: MoqEndpointRole,
        now: Instant,
        underlay_kind: MoqUnderlayKind,
        version: MoqtVersion,
        authority: Option<String>,
        underlay_path: Option<String>,
        setup_auth_token: Option<AuthToken>,
        record_wire_traces: bool,
        cfg: MoqtEngineConfig,
    ) -> crate::errors::MoqProtoResult<Self> {
        let mut engine = Self {
            role,
            control: SessionControl::new(underlay_kind, now, cfg.setup_timeout)?,
            cfg,
            version,
            tokens: auth::TokenCache::default(),
            seen_peer_request_ids: PeerRequestIds::new(role),
            peer_req_streams: HashMap::new(),
            peer_req_id_to_stream: HashMap::new(),
            local: LocalRequests::new(role),
            inbound_fetches: HashMap::new(),
            subscriptions: HashMap::new(),
            discovery: discovery::Discovery::default(),
            outbound_fetches: HashMap::new(),
            delivery: OutboundDelivery::default(),
            now,
            next_egress_alias: 1,
            inbound_alias_to_track: HashMap::new(),
            retired_inbound_aliases: VecDeque::new(),
            inbound_uni: HashMap::new(),
            ignored_inbound_uni: HashSet::new(),
            outbound_subgroups: HashMap::new(),
            stopped_subgroups: HashSet::new(),
            uni_stream_to_subgroup: HashMap::new(),
            active_video_groups: HashMap::new(),
            evict_stale_video_groups: true,
            groups_reset_dropped: 0,
            requests_rx: 0,
            requests_tx: 0,
            record_wire_traces,
            wire_traces: Vec::new(),
            pending_actions: Vec::new(),
            pending_events: Vec::new(),
            failure: None,
            closed: false,
        };

        engine.open_control(underlay_path, authority, setup_auth_token)?;
        Ok(engine)
    }

    pub const fn role(&self) -> MoqEndpointRole {
        self.role
    }

    pub const fn is_setup_completed(&self) -> bool {
        self.control.established()
    }

    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    pub const fn groups_reset_dropped(&self) -> u64 {
        self.groups_reset_dropped
    }

    pub fn set_evict_stale_video_groups(&mut self, enabled: bool) {
        self.evict_stale_video_groups = enabled;
    }

    pub fn has_unfinished_subgroups(&self) -> bool {
        self.outbound_subgroups.values().any(|s| !s.finished)
    }

    pub fn is_video_group_window_full(&self) -> bool {
        self.active_video_groups.values().any(|groups| {
            groups.len() >= self.cfg.max_pending_video_groups.get()
                && groups.iter().any(|key| {
                    self.outbound_subgroups
                        .get(key)
                        .is_some_and(|s| s.finished || s.pending_fin)
                })
        })
    }

    pub(crate) fn has_queued_delivery_actions(&self) -> bool {
        self.pending_actions.iter().any(|a| match a {
            MoqtTransportAction::OpenUniDataStream {
                context: OutboundUniContext::Subgroup { .. } | OutboundUniContext::Fetch { .. },
                ..
            } => true,
            MoqtTransportAction::WriteStream {
                stream_id,
                bytes,
                fin,
            } => terminal_reply(self.role, *stream_id, bytes, *fin),
            _ => false,
        }) || self
            .outbound_subgroups
            .values()
            .any(|s| s.finished || s.pending_fin)
    }

    pub const fn requests_rx(&self) -> u64 {
        self.requests_rx
    }

    pub const fn requests_tx(&self) -> u64 {
        self.requests_tx
    }

    pub fn next_timeout(&self) -> Option<Instant> {
        if self.closed {
            return None;
        }
        self.control
            .deadline()
            .into_iter()
            .chain(self.order_deadline())
            .chain(
                self.subscriptions
                    .values()
                    .filter_map(Subscription::deadline),
            )
            .chain(
                self.outbound_subgroups
                    .values()
                    .filter_map(|s| s.deadlines.next()),
            )
            .chain(
                self.outbound_fetches
                    .values()
                    .filter_map(|f| f.deadlines.next()),
            )
            .min()
    }

    /// The driver supplies its monotonic timestamp once per turn.
    pub fn set_now(&mut self, now: Instant) {
        self.now = self.now.max(now);
    }

    pub fn drain_wire_traces(&mut self) -> Vec<MoqtControlTrace> {
        std::mem::take(&mut self.wire_traces)
    }

    /// Advance timers (e.g. `ControlMessageTimeout` if peer fails to complete `SETUP` in time).
    pub fn handle_timeout(&mut self, now: Instant) {
        self.begin_turn(now);
        self.finish_turn();
    }

    // Absolute control and delivery deadlines run before new reads. A group
    // tail already readable in this turn may still satisfy a media hold.
    pub(crate) fn begin_turn(&mut self, now: Instant) {
        if self.closed {
            return;
        }
        self.set_now(now);
        self.expire_forwarding();
        self.expire_subscriptions();
        if let Some(deadline) = self.control.deadline()
            && now >= deadline
        {
            self.fail_session(
                SessionErrorCode::ControlMessageTimeout,
                "MOQT SETUP handshake timed out",
            );
        }
    }

    pub(crate) fn finish_turn(&mut self) {
        if !self.closed && self.order_deadline().is_some_and(|t| t <= self.now) {
            self.release_groups(group_order::Release::Deadline);
        }
    }

    /// Feed incoming application bidirectional stream bytes.
    pub fn handle_bi_stream_data(&mut self, stream_id: StreamId, data: &[u8], fin: bool) {
        if self.closed {
            return;
        }

        // A late FIN or response after cancellation still belongs to a local
        // stream. Never register it as a new peer request.
        let local = initiated_locally(self.role, stream_id);
        if !self.control.established() {
            self.defer_stream(stream_id, data, fin);
            return;
        }
        if local {
            self.process_local_initiated_req_stream(stream_id, data, fin);
        } else {
            self.process_peer_initiated_req_stream(stream_id, data, fin);
        }
    }

    /// Gracefully close the MOQT session with `NoError`.
    pub fn close_session(&mut self, reason: impl Into<String>) {
        self.fail_session(SessionErrorCode::NoError, reason);
    }

    /// Drain all queued transport actions, session events, and next timer deadline.
    pub fn poll(&mut self) -> MoqtEnginePoll {
        MoqtEnginePoll {
            failure: self.take_failure(),
            actions: self.drain_actions(),
            events: self.drain_events(),
            next_timeout: self.next_timeout(),
        }
    }

    pub(crate) fn take_failure(&mut self) -> Option<MoqProtoError> {
        self.failure.take()
    }

    pub(crate) fn drain_actions(&mut self) -> Vec<MoqtTransportAction> {
        // Credit and timer wakeups can race. Expired opens must disappear
        // before we account them or yield any writes to the transport.
        self.expire_forwarding();
        self.pending_actions.retain(|a| {
            !matches!(a,
                MoqtTransportAction::SendDatagram {
                    source: DatagramSource::Forwarded { expires_at: Some(end) }, ..
                } if *end <= self.now
            )
        });
        self.account_stream_opens();
        std::mem::take(&mut self.pending_actions)
    }

    pub fn peer_request_active(&self, id: RequestId) -> bool {
        !self.closed && self.peer_req_id_to_stream.contains_key(&id)
    }

    pub(crate) fn drain_events(&mut self) -> Vec<MoqtSessionEvent> {
        // A peer can cancel a complete request before the application
        // sees either. Keep the cancellation, but never start work for a retired
        // request. Local FETCH data has a separate lifetime from its request.
        self.pending_events.retain(|event| {
            let id = match event {
                MoqtSessionEvent::PublishNamespaceRequested { request, .. } => request.request_id,
                MoqtSessionEvent::PublishRequested { request, .. } => request.request_id,
                MoqtSessionEvent::SubscribeRequested { request, .. } => request.request_id,
                MoqtSessionEvent::FetchRequested { request, .. } => request.request_id,
                MoqtSessionEvent::Discovery(d) if d.requires_peer_request() => d.request_id(),
                MoqtSessionEvent::TrackStatusRequested { request, .. } => request.request_id,
                MoqtSessionEvent::SubscriptionUpdated { request_id, .. } => {
                    return !self.closed
                        && (self.peer_req_id_to_stream.contains_key(request_id)
                            || self.local.contains(*request_id));
                }
                _ => return true,
            };
            !self.closed && self.peer_req_id_to_stream.contains_key(&id)
        });
        std::mem::take(&mut self.pending_events)
    }

    // ========================================================================
    // Internal Protocol Processing
    // ========================================================================

    #[inline]
    fn record_tx_trace(&mut self, stream_id: StreamId, msg_kind: &'static str, bytes: &Bytes) {
        if self.record_wire_traces {
            self.wire_traces.push(MoqtControlTrace {
                is_tx: true,
                stream_id: u64::from(stream_id),
                msg_kind,
                raw_bytes: bytes.clone(),
            });
        }
    }

    #[track_caller]
    fn fail_decode(&mut self, error: MoqFormatError, operation: &'static str) {
        if !self.closed {
            let code = error.session_error_code();
            self.failure = Some(MoqProtoError::decode(error, operation));
            self.fail_session(code, "malformed MOQT message");
        }
    }

    fn fail_session(&mut self, code: SessionErrorCode, reason: impl Into<String>) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.control.close();
        self.local.clear();
        self.subscriptions.clear();
        self.discovery = discovery::Discovery::default();
        self.outbound_fetches.clear();
        self.peer_req_streams.clear();
        self.peer_req_id_to_stream.clear();
        self.inbound_fetches.clear();
        self.inbound_uni.clear();
        self.ignored_inbound_uni.clear();
        self.pending_actions
            .retain(|action| !matches!(action, MoqtTransportAction::OpenBiRequestStream { .. }));
        self.pending_actions
            .push(MoqtTransportAction::CloseSession {
                code,
                reason: reason.into(),
            });
    }
}

/// Both directions use the same framing, fragmentation and optional tracing.
fn decode_request_messages(
    buf: &mut BytesMut,
    data: &[u8],
    fin: bool,
    stream_id: StreamId,
    mut traces: Option<&mut Vec<MoqtControlTrace>>,
) -> Result<Vec<RequestStreamMessage>, MoqFormatError> {
    buf.extend_from_slice(data);
    let mut messages = Vec::new();
    while let Some(len) = RequestStreamMessage::peek_frame_len(buf)? {
        if buf.len() < len {
            break;
        }
        let raw = buf.split_to(len).freeze();
        let msg = RequestStreamMessage::decode_exact(raw.clone())?;
        if let Some(traces) = &mut traces {
            traces.push(MoqtControlTrace {
                is_tx: false,
                stream_id: u64::from(stream_id),
                msg_kind: msg.message_name(),
                raw_bytes: raw,
            });
        }
        messages.push(msg);
    }
    if fin && !buf.is_empty() {
        return Err(MoqFormatError::MalformedMessage("truncated request stream"));
    }
    Ok(messages)
}

#[cfg(test)]
mod tests;
