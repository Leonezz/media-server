use std::{
    collections::{HashMap, HashSet, VecDeque},
    num::NonZeroUsize,
    time::{Duration, Instant},
};

use moq_adapter::egress::MoqStandardTrackKind;
use moq_formats::{
    errors::MoqFormatError,
    loc::LocProperty,
    primitives::{
        FullTrackName, GroupId, Location, MoqtVersion, ObjectId, PublisherPriority, RequestId,
        SubgroupId, SubscriberPriority, TrackAlias, TrackNamespace,
    },
    transport::{
        data_streams::{ObjectStatus, UniStreamHeader},
        error_codes::{RequestErrorCode, SessionErrorCode, StreamResetErrorCode},
        messages::{
            ControlStreamMessage, FetchRequest, PublishNamespaceRequest, PublishRequest,
            RequestStreamMessage, SetupMessage, SubscribeRequest,
        },
        params::{AuthToken, GroupOrder, SetupOption, SubscriptionFilter},
    },
};
use quinn_proto::StreamId;
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::WireEncode;

use crate::errors::MoqProtoError;
use crate::underlay_engine::{MoqEndpointRole, MoqUnderlayKind};

mod auth;
pub use auth::TokenScope;
mod data_streams;
mod local_requests;
mod peer_requests;

use local_requests::LocalRequests;

/// Default initial `MAX_REQUEST_ID` credit granted to peers (`128` requests: IDs `< 256`).
const INITIAL_MAX_PEER_REQUEST_ID: u64 = 256;

/// A subscriber needs the alias in SUBSCRIBE_OK before it can consume
/// any subgroup, including the catalog.
const SUBSCRIBE_REPLY_PRIORITY: i32 = i32::MAX;

/// Raw control/request message trace captured only when `record_wire_traces` is enabled.
#[derive(Debug, Clone, PartialEq, Eq)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundUniContext {
    Subgroup {
        key: OutboundSubgroupKey,
        track_kind: MoqStandardTrackKind,
        priority: i32,
    },
    Fetch {
        request_id: RequestId,
        priority: i32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoqtTransportAction {
    /// Request caller to open the primary client-initiated MOQT Session Control bidirectional stream.
    OpenControlBiStream { initial_bytes: Bytes },
    /// Request caller to allocate a new QUIC bidirectional stream and associate it with `request_id`.
    OpenBiRequestStream {
        request_id: RequestId,
        initial_bytes: Bytes,
    },
    /// Request caller to allocate a new QUIC unidirectional stream and write `initial_bytes`.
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
    SetStreamPriority { stream_id: StreamId, priority: i32 },
    /// Abruptly reset an outbound stream (e.g. dropping stale video GOP under congestion).
    ResetStream {
        stream_id: StreamId,
        code: StreamResetErrorCode,
    },
    /// Cancel a queued subgroup stream open that has not yet been assigned a QUIC `StreamId`.
    CancelPendingSubgroup { key: OutboundSubgroupKey },
    /// Send STOP_SENDING on an inbound stream.
    StopSending {
        stream_id: StreamId,
        code: StreamResetErrorCode,
    },
    /// Send an unreliable MOQT datagram.
    SendDatagram {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoqtSessionEvent {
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
    /// Emitted when a locally initiated `SUBSCRIBE` is accepted with `SUBSCRIBE_OK`.
    ServerSubscribeAccepted {
        request_id: RequestId,
        track: FullTrackName,
        track_alias: TrackAlias,
    },
    /// Emitted when a locally initiated `FETCH` is accepted with `FETCH_OK`.
    FetchAccepted {
        request_id: RequestId,
        group_order: GroupOrder,
        end_of_track: bool,
        end_location: Location,
    },
    /// Emitted when a locally initiated `PUBLISH_NAMESPACE` is accepted with `REQUEST_OK`.
    PublishNamespaceAccepted {
        request_id: RequestId,
        namespace: TrackNamespace,
    },
    /// Emitted when a locally initiated `PUBLISH` is accepted with `PUBLISH_OK`.
    PublishAccepted {
        request_id: RequestId,
        track: FullTrackName,
        track_alias: TrackAlias,
        forward: bool,
        subscriber_priority: SubscriberPriority,
        group_order: GroupOrder,
        filter: SubscriptionFilter,
    },
    /// Emitted when any locally initiated bidirectional request is rejected with `REQUEST_ERROR`.
    RequestRejected {
        request_id: RequestId,
        error_code: RequestErrorCode,
        reason_bytes: usize,
    },
    /// QUIC can discard all stream bytes on reset, including the header.
    /// A known FETCH reset is reported as RequestRejected instead.
    InboundDataReset {
        subgroup: Option<(FullTrackName, TrackAlias, GroupId, RequestId)>,
        code: StreamResetErrorCode,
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
        payload: Bytes,
        from_datagram: bool,
    },
    InboundFetchObject {
        request_id: RequestId,
        track: Option<FullTrackName>,
        group_id: GroupId,
        subgroup_id: SubgroupId,
        object_id: ObjectId,
        publisher_priority: PublisherPriority,
        status: ObjectStatus,
        properties: Vec<LocProperty>,
        payload: Bytes,
    },
    FetchStreamFinished {
        request_id: RequestId,
    },
    SubscriberRequestedNewGroup {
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
    // The alias names a track for the whole connection. Its current grant
    // lasts only until the owning SUBSCRIBE or PUBLISH is withdrawn.
    request_id: Option<RequestId>,
}

impl InboundTrack {
    fn active(&self) -> Option<(RequestId, &FullTrackName)> {
        self.request_id.map(|id| (id, &self.track))
    }
}

#[derive(Debug)]
struct InboundUniState {
    // A split stream header must not attach to a request issued after its
    // first bytes were received. Local request IDs increase monotonically.
    local_request_end: RequestId,
    buf: BytesMut,
    header: Option<UniStreamHeader>,
    previous_object: Option<ObjectId>,
    resolved_subgroup: Option<SubgroupId>,
    fin_seen: bool,
}

#[derive(Debug)]
struct ActiveOutboundSubgroup {
    track_kind: MoqStandardTrackKind,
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
    pub server_implementation: String,
}

impl Default for MoqtEngineConfig {
    fn default() -> Self {
        Self {
            setup_timeout: Duration::from_secs(5),
            max_auth_token_cache_size: 0,
            max_pending_video_groups: DEFAULT_PENDING_VIDEO_GROUPS,
            server_implementation: format!("yams/{}", env!("CARGO_PKG_VERSION")),
        }
    }
}

/// Pure synchronous deterministic Sans-I/O MOQT session state machine (`draft-ietf-moq-transport` main branch),
/// operating symmetrically in either [`MoqEndpointRole::Server`] or [`MoqEndpointRole::Client`] mode.
#[derive(Debug)]
pub struct MoqtSessionEngine {
    role: MoqEndpointRole,
    cfg: MoqtEngineConfig,
    version: MoqtVersion,
    setup_deadline: Option<Instant>,
    setup_completed: bool,
    tokens: auth::TokenCache,

    control_stream: Option<StreamId>,
    control_rx_buf: BytesMut,
    pending_tx_setup_trace: Option<Bytes>,

    // Peer-initiated request tracking (even IDs when local=Server, odd IDs when local=Client)
    max_peer_request_id: u64,
    seen_peer_request_ids: HashSet<RequestId>,
    peer_req_streams: HashMap<StreamId, (Option<RequestId>, BytesMut)>,
    peer_req_id_to_stream: HashMap<RequestId, StreamId>,

    local: LocalRequests,
    // The unidirectional data stream may outlive its FETCH request stream.
    inbound_fetches: HashMap<RequestId, Option<FullTrackName>>,

    // Track alias registries
    next_egress_alias: u64,
    // A track can have concurrent SUBSCRIBEs with independent replay cursors.
    // Retain each alias until the request and its outbound streams have retired.
    egress_track_aliases: HashMap<FullTrackName, Vec<(RequestId, TrackAlias)>>,
    inbound_alias_to_track: HashMap<TrackAlias, InboundTrack>,

    // Data plane streams
    inbound_uni: HashMap<StreamId, InboundUniState>,
    ignored_inbound_uni: HashSet<StreamId>,
    outbound_subgroups: HashMap<OutboundSubgroupKey, ActiveOutboundSubgroup>,
    stopped_subgroups: HashSet<OutboundSubgroupKey>,
    uni_stream_to_subgroup: HashMap<StreamId, OutboundSubgroupKey>,
    active_video_group_order: VecDeque<OutboundSubgroupKey>,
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
    /// Construct a server-role MOQT session engine waiting for the client's `SETUP` message.
    pub fn try_new(
        now: Instant,
        version: MoqtVersion,
        cfg: MoqtEngineConfig,
    ) -> crate::errors::MoqProtoResult<Self> {
        Self::new_with_role(
            MoqEndpointRole::Server,
            now,
            MoqUnderlayKind::RawQuic,
            version,
            None,
            None,
            None,
            false,
            cfg,
        )
    }

    /// Construct a client-role MOQT session engine that immediately opens the Session Control
    /// bidirectional stream and transmits `SETUP`.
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
            setup_deadline: Some(
                now.checked_add(cfg.setup_timeout)
                    .ok_or(crate::errors::MoqProtoError::TimeoutOverflow("setup"))?,
            ),
            cfg,
            version,
            setup_completed: false,
            tokens: auth::TokenCache::default(),
            control_stream: None,
            control_rx_buf: BytesMut::new(),
            pending_tx_setup_trace: None,
            max_peer_request_id: INITIAL_MAX_PEER_REQUEST_ID,
            seen_peer_request_ids: HashSet::new(),
            peer_req_streams: HashMap::new(),
            peer_req_id_to_stream: HashMap::new(),
            local: LocalRequests::new(role),
            inbound_fetches: HashMap::new(),
            next_egress_alias: 1,
            egress_track_aliases: HashMap::new(),
            inbound_alias_to_track: HashMap::new(),
            inbound_uni: HashMap::new(),
            ignored_inbound_uni: HashSet::new(),
            outbound_subgroups: HashMap::new(),
            stopped_subgroups: HashSet::new(),
            uni_stream_to_subgroup: HashMap::new(),
            active_video_group_order: VecDeque::new(),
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

        if role == MoqEndpointRole::Client {
            let mut options = Vec::with_capacity(5);
            if underlay_kind == MoqUnderlayKind::RawQuic {
                if let Some(p) = underlay_path.filter(|s| !s.is_empty()) {
                    options.push(SetupOption::Path(p));
                }
                if let Some(auth) = authority.filter(|s| !s.is_empty()) {
                    options.push(SetupOption::Authority(auth));
                }
            }
            options.push(SetupOption::MaxRequestId(RequestId(
                engine.max_peer_request_id,
            )));
            if let Some(tok) = setup_auth_token {
                options.push(SetupOption::AuthorizationToken(tok));
            }
            options.push(SetupOption::MoqtImplementation(
                engine.cfg.server_implementation.clone(),
            ));

            if let Ok(initial_bytes) =
                ControlStreamMessage::Setup(SetupMessage { options }).encode_to_bytes()
            {
                if record_wire_traces {
                    engine.pending_tx_setup_trace = Some(initial_bytes.clone());
                }
                engine
                    .pending_actions
                    .push(MoqtTransportAction::OpenControlBiStream { initial_bytes });
            }
        }

        Ok(engine)
    }

    pub const fn role(&self) -> MoqEndpointRole {
        self.role
    }

    pub const fn is_setup_completed(&self) -> bool {
        self.setup_completed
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
        self.active_video_group_order.len() >= self.cfg.max_pending_video_groups.get()
            && self.active_video_group_order.iter().any(|k| {
                self.outbound_subgroups
                    .get(k)
                    .is_some_and(|s| s.finished || s.pending_fin)
            })
    }

    pub(crate) fn has_queued_subgroup_actions(&self) -> bool {
        self.pending_actions.iter().any(|a| {
            matches!(
                a,
                MoqtTransportAction::OpenUniDataStream {
                    context: OutboundUniContext::Subgroup { .. },
                    ..
                }
            )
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

    pub const fn next_timeout(&self) -> Option<Instant> {
        if self.closed {
            None
        } else {
            self.setup_deadline
        }
    }

    pub fn drain_wire_traces(&mut self) -> Vec<MoqtControlTrace> {
        std::mem::take(&mut self.wire_traces)
    }

    /// Bind the QUIC bidirectional stream allocated for [`MoqtTransportAction::OpenControlBiStream`].
    pub fn register_opened_control_stream(&mut self, stream_id: StreamId) {
        self.control_stream = Some(stream_id);
        if let Some(raw_bytes) = self.pending_tx_setup_trace.take() {
            self.wire_traces.push(MoqtControlTrace {
                is_tx: true,
                stream_id: u64::from(stream_id),
                msg_kind: "SETUP",
                raw_bytes,
            });
        }
    }

    /// Advance timers (e.g. `ControlMessageTimeout` if peer fails to complete `SETUP` in time).
    pub fn handle_timeout(&mut self, now: Instant) {
        if self.closed {
            return;
        }
        if let Some(deadline) = self.setup_deadline
            && now >= deadline
            && !self.setup_completed
        {
            self.fail_session(
                SessionErrorCode::ControlMessageTimeout,
                "MOQT SETUP handshake timed out",
            );
        }
    }

    /// Feed incoming application bidirectional stream bytes.
    pub fn handle_bi_stream_data(&mut self, stream_id: StreamId, data: &[u8], fin: bool) {
        if self.closed {
            return;
        }

        // A late FIN or response after cancellation still belongs to a local
        // stream. Never register it as a new peer request.
        let local = matches!(
            (self.role, stream_id.initiator()),
            (MoqEndpointRole::Client, quinn_proto::Side::Client)
                | (MoqEndpointRole::Server, quinn_proto::Side::Server)
        );
        // On Server role, the first client-opened bidirectional stream is ALWAYS the MOQT Session Control Stream.
        if self.role == MoqEndpointRole::Server && self.control_stream.is_none() && !local {
            self.control_stream = Some(stream_id);
        }

        if Some(stream_id) == self.control_stream {
            if fin {
                self.fail_session(
                    SessionErrorCode::ProtocolViolation,
                    "MOQT control stream must not be closed with FIN",
                );
                return;
            }
            self.control_rx_buf.extend_from_slice(data);
            self.process_control_stream(stream_id);
            return;
        }

        if !self.setup_completed {
            self.fail_session(
                SessionErrorCode::ProtocolViolation,
                "received request stream data before SETUP completed",
            );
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
        std::mem::take(&mut self.pending_actions)
    }

    pub fn peer_request_active(&self, id: RequestId) -> bool {
        !self.closed && self.peer_req_id_to_stream.contains_key(&id)
    }

    pub(crate) fn drain_events(&mut self) -> Vec<MoqtSessionEvent> {
        // A peer can send an entire request and its FIN before the application
        // sees either. Keep the cancellation, but never start work for a retired
        // request. Local FETCH data has a separate lifetime from its request.
        self.pending_events.retain(|event| {
            let id = match event {
                MoqtSessionEvent::PublishNamespaceRequested { request, .. } => request.request_id,
                MoqtSessionEvent::PublishRequested { request, .. } => request.request_id,
                MoqtSessionEvent::SubscribeRequested { request, .. } => request.request_id,
                MoqtSessionEvent::FetchRequested { request, .. } => request.request_id,
                MoqtSessionEvent::SubscriberRequestedNewGroup { request_id } => *request_id,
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

    fn process_control_stream(&mut self, ctrl_stream_id: StreamId) {
        loop {
            let snapshot = if self.record_wire_traces {
                Some(self.control_rx_buf.clone())
            } else {
                None
            };
            let before_len = self.control_rx_buf.len();

            match ControlStreamMessage::try_decode(&mut self.control_rx_buf) {
                Ok(Some(msg)) => {
                    if let Some(mut snap) = snapshot {
                        let consumed = before_len - self.control_rx_buf.len();
                        let raw_bytes = snap.split_to(consumed).freeze();
                        self.wire_traces.push(MoqtControlTrace {
                            is_tx: false,
                            stream_id: u64::from(ctrl_stream_id),
                            msg_kind: control_msg_kind(&msg),
                            raw_bytes,
                        });
                    }

                    match msg {
                        ControlStreamMessage::Setup(peer_setup) => {
                            if self.setup_completed {
                                self.fail_session(
                                    SessionErrorCode::ProtocolViolation,
                                    "duplicate SETUP message on control stream",
                                );
                                return;
                            }
                            if let Err(code) = self
                                .tokens
                                .setup(&peer_setup.options, self.cfg.max_auth_token_cache_size)
                            {
                                self.fail_session(code, "invalid SETUP authorization token");
                                return;
                            }
                            if let Some(max_id) = peer_setup.max_request_id() {
                                self.local.limit = max_id;
                            }
                            self.setup_completed = true;
                            self.setup_deadline = None;

                            if self.role == MoqEndpointRole::Server {
                                let server_setup = ControlStreamMessage::Setup(SetupMessage {
                                    options: vec![
                                        SetupOption::MaxRequestId(RequestId(
                                            self.max_peer_request_id,
                                        )),
                                        SetupOption::MoqtImplementation(
                                            self.cfg.server_implementation.clone(),
                                        ),
                                        SetupOption::MaxAuthTokenCacheSize(
                                            self.cfg.max_auth_token_cache_size,
                                        ),
                                    ],
                                });
                                if let Ok(bytes) = server_setup.encode_to_bytes()
                                    && let Some(ctrl_sid) = self.control_stream
                                {
                                    self.record_tx_trace(ctrl_sid, "SETUP", &bytes);
                                    self.pending_actions.push(MoqtTransportAction::WriteStream {
                                        stream_id: ctrl_sid,
                                        bytes,
                                        fin: false,
                                    });
                                }
                            }

                            self.pending_events.push(MoqtSessionEvent::SetupCompleted {
                                version: self.version,
                            });
                        }
                        ControlStreamMessage::MaxRequestId(max_id) => {
                            if !self.setup_completed {
                                self.fail_session(
                                    SessionErrorCode::ProtocolViolation,
                                    "MAX_REQUEST_ID received before SETUP",
                                );
                                return;
                            }
                            if max_id < self.local.limit {
                                self.fail_session(
                                    SessionErrorCode::ProtocolViolation,
                                    "MAX_REQUEST_ID cannot decrease",
                                );
                                return;
                            }
                            self.local.limit = max_id;
                        }
                        ControlStreamMessage::Goaway(goaway) => {
                            self.pending_events.push(MoqtSessionEvent::GoawayReceived {
                                new_session_uri: goaway.new_session_uri,
                                timeout: goaway.timeout,
                            });
                        }
                        ControlStreamMessage::RequestsBlocked(_) => {}
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    self.fail_decode(e, "moq.control");
                    return;
                }
            }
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
        self.local.clear();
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

fn control_msg_kind(msg: &ControlStreamMessage) -> &'static str {
    match msg {
        ControlStreamMessage::Setup(_) => "SETUP",
        ControlStreamMessage::Goaway(_) => "GOAWAY",
        ControlStreamMessage::MaxRequestId(_) => "MAX_REQUEST_ID",
        ControlStreamMessage::RequestsBlocked(_) => "REQUESTS_BLOCKED",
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
    loop {
        let snapshot = traces.as_ref().map(|_| buf.clone());
        let Some(msg) = RequestStreamMessage::try_decode(buf)? else {
            break;
        };
        if let (Some(traces), Some(mut raw)) = (&mut traces, snapshot) {
            traces.push(MoqtControlTrace {
                is_tx: false,
                stream_id: u64::from(stream_id),
                msg_kind: request_msg_kind(&msg),
                raw_bytes: raw.split_to(raw.len() - buf.len()).freeze(),
            });
        }
        messages.push(msg);
    }
    if fin && !buf.is_empty() {
        return Err(MoqFormatError::ProtocolViolation(
            "truncated request stream".into(),
        ));
    }
    Ok(messages)
}

fn request_msg_kind(msg: &RequestStreamMessage) -> &'static str {
    match msg {
        RequestStreamMessage::Subscribe(_) => "SUBSCRIBE",
        RequestStreamMessage::SubscribeOk(_) => "SUBSCRIBE_OK",
        RequestStreamMessage::RequestUpdate(_) => "REQUEST_UPDATE",
        RequestStreamMessage::PublishNamespace(_) => "PUBLISH_NAMESPACE",
        RequestStreamMessage::SubscribeNamespace(_) => "SUBSCRIBE_NAMESPACE",
        RequestStreamMessage::Publish(_) => "PUBLISH",
        RequestStreamMessage::PublishOk(_) => "PUBLISH_OK",
        RequestStreamMessage::PublishDone(_) => "PUBLISH_DONE",
        RequestStreamMessage::Fetch(_) => "FETCH",
        RequestStreamMessage::FetchOk(_) => "FETCH_OK",
        RequestStreamMessage::TrackStatus(_) => "TRACK_STATUS",
        RequestStreamMessage::RequestOk(_) => "REQUEST_OK",
        RequestStreamMessage::RequestError(_) => "REQUEST_ERROR",
    }
}

#[cfg(test)]
mod tests;
