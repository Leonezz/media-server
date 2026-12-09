use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

use moq_adapter::egress::{MoqStandardTrackKind, PackagedMoqObject};
use moq_formats::{
    loc::LocProperty,
    primitives::{
        FullTrackName, GroupId, Location, MoqtVersion, ObjectId, PublisherPriority, RequestId,
        SubgroupId, SubscriberPriority, TrackAlias, TrackNamespace,
    },
    transport::{
        data_streams::{
            FetchHeader, FetchObjectRecord, ObjectDatagram, ObjectStatus, SubgroupHeader,
            SubgroupIdMode, SubgroupObjectRecord, UniStreamHeader,
        },
        error_codes::{RequestErrorCode, SessionErrorCode, StreamResetErrorCode},
        messages::{
            ControlStreamMessage, FetchMode, FetchRequest, PublishNamespaceRequest, PublishRequest,
            RequestErrorMessage, RequestOkMessage, RequestStreamMessage, RequestUpdateMessage,
            SetupMessage, SubscribeOkMessage, SubscribeRequest,
        },
        params::{AuthToken, GroupOrder, MessageParameter, SetupOption, SubscriptionFilter},
    },
};
use quinn_proto::StreamId;
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{ByteWriter, WireDecode, WireEncode, WireEncodeWith};

use crate::underlay_engine::{MoqEndpointRole, MoqUnderlayKind};

/// Default initial `MAX_REQUEST_ID` credit granted to peers (`128` requests: IDs `< 256`).
const INITIAL_MAX_PEER_REQUEST_ID: u64 = 256;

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
    SendDatagram { bytes: Bytes },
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
        path: Option<String>,
        peer_implementation: Option<String>,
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
        reason: String,
    },
    InboundObject {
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
    pub actions: Vec<MoqtTransportAction>,
    pub events: Vec<MoqtSessionEvent>,
    pub next_timeout: Option<Instant>,
}

#[derive(Debug)]
struct InboundUniState {
    buf: BytesMut,
    header: Option<UniStreamHeader>,
    next_expected_obj_id: ObjectId,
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
    next_expected_obj_id: ObjectId,
}

#[derive(Debug, Clone)]
pub struct MoqtEngineConfig {
    pub setup_timeout: Duration,
    pub max_pending_video_groups: usize,
    pub server_implementation: String,
}

impl Default for MoqtEngineConfig {
    fn default() -> Self {
        Self {
            setup_timeout: Duration::from_secs(5),
            max_pending_video_groups: 2,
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
    underlay_path: Option<String>,
    setup_deadline: Option<Instant>,
    setup_completed: bool,

    control_stream: Option<StreamId>,
    control_rx_buf: BytesMut,
    pending_tx_setup_trace: Option<Bytes>,

    // Peer-initiated request tracking (even IDs when local=Server, odd IDs when local=Client)
    max_peer_request_id: u64,
    seen_peer_request_ids: HashSet<RequestId>,
    peer_req_streams: HashMap<StreamId, (Option<RequestId>, BytesMut)>,
    peer_req_id_to_stream: HashMap<RequestId, StreamId>,

    // Locally initiated request tracking (odd IDs when local=Server, even IDs when local=Client)
    next_local_request_id: RequestId,
    peer_granted_max_request_id: RequestId,
    local_req_streams: HashMap<StreamId, (RequestId, BytesMut)>,
    local_req_id_to_stream: HashMap<RequestId, StreamId>,
    pending_local_req_traces: HashMap<RequestId, (&'static str, Bytes)>,
    pending_local_subscribes: HashMap<RequestId, FullTrackName>,
    subscribed_local_tracks: HashMap<RequestId, FullTrackName>,
    outbound_fetch_tracks: HashMap<RequestId, Option<FullTrackName>>,
    pending_local_publish_ns: HashMap<RequestId, TrackNamespace>,
    pending_local_publishes: HashMap<RequestId, (FullTrackName, TrackAlias)>,

    // Track alias registries
    next_egress_alias: u64,
    egress_track_aliases: HashMap<FullTrackName, TrackAlias>,
    inbound_alias_to_track: HashMap<TrackAlias, FullTrackName>,

    // Data plane streams
    inbound_uni: HashMap<StreamId, InboundUniState>,
    outbound_subgroups: HashMap<OutboundSubgroupKey, ActiveOutboundSubgroup>,
    uni_stream_to_subgroup: HashMap<StreamId, OutboundSubgroupKey>,
    active_video_group_order: VecDeque<OutboundSubgroupKey>,
    pending_fetches: HashMap<RequestId, BytesMut>,

    // Telemetry & optional zero-cost WireTap raw control recording
    groups_reset_dropped: u64,
    requests_rx: u64,
    requests_tx: u64,
    record_wire_traces: bool,
    wire_traces: Vec<MoqtControlTrace>,

    pending_actions: Vec<MoqtTransportAction>,
    pending_events: Vec<MoqtSessionEvent>,
    closed: bool,
}

impl MoqtSessionEngine {
    /// Construct a server-role MOQT session engine waiting for the client's `SETUP` message.
    pub fn new(
        now: Instant,
        version: MoqtVersion,
        underlay_path: Option<String>,
        cfg: MoqtEngineConfig,
    ) -> Self {
        Self::new_with_role(
            MoqEndpointRole::Server,
            now,
            MoqUnderlayKind::RawQuic,
            version,
            None,
            underlay_path,
            None,
            false,
            cfg,
        )
    }

    /// Construct a client-role MOQT session engine that immediately opens the Session Control
    /// bidirectional stream and transmits `SETUP`.
    #[allow(clippy::too_many_arguments)]
    pub fn new_client(
        now: Instant,
        underlay_kind: MoqUnderlayKind,
        version: MoqtVersion,
        authority: Option<String>,
        path: Option<String>,
        setup_auth_token: Option<AuthToken>,
        record_wire_traces: bool,
        cfg: MoqtEngineConfig,
    ) -> Self {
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
    ) -> Self {
        let next_local_request_id = match role {
            MoqEndpointRole::Server => RequestId::SERVER_INITIAL,
            MoqEndpointRole::Client => RequestId::CLIENT_INITIAL,
        };

        let mut engine = Self {
            role,
            setup_deadline: Some(now + cfg.setup_timeout),
            cfg,
            version,
            underlay_path: underlay_path.clone(),
            setup_completed: false,
            control_stream: None,
            control_rx_buf: BytesMut::new(),
            pending_tx_setup_trace: None,
            max_peer_request_id: INITIAL_MAX_PEER_REQUEST_ID,
            seen_peer_request_ids: HashSet::new(),
            peer_req_streams: HashMap::new(),
            peer_req_id_to_stream: HashMap::new(),
            next_local_request_id,
            peer_granted_max_request_id: RequestId(INITIAL_MAX_PEER_REQUEST_ID),
            local_req_streams: HashMap::new(),
            local_req_id_to_stream: HashMap::new(),
            pending_local_req_traces: HashMap::new(),
            pending_local_subscribes: HashMap::new(),
            subscribed_local_tracks: HashMap::new(),
            outbound_fetch_tracks: HashMap::new(),
            pending_local_publish_ns: HashMap::new(),
            pending_local_publishes: HashMap::new(),
            next_egress_alias: 1,
            egress_track_aliases: HashMap::new(),
            inbound_alias_to_track: HashMap::new(),
            inbound_uni: HashMap::new(),
            outbound_subgroups: HashMap::new(),
            uni_stream_to_subgroup: HashMap::new(),
            active_video_group_order: VecDeque::new(),
            pending_fetches: HashMap::new(),
            groups_reset_dropped: 0,
            requests_rx: 0,
            requests_tx: 0,
            record_wire_traces,
            wire_traces: Vec::new(),
            pending_actions: Vec::new(),
            pending_events: Vec::new(),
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

        engine
    }

    pub const fn role(&self) -> MoqEndpointRole {
        self.role
    }

    pub const fn is_setup_completed(&self) -> bool {
        self.setup_completed
    }

    pub const fn groups_reset_dropped(&self) -> u64 {
        self.groups_reset_dropped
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

    /// Bind a newly allocated QUIC bidirectional stream requested via `OpenBiRequestStream`.
    pub fn register_opened_bi_stream(&mut self, request_id: RequestId, stream_id: StreamId) {
        self.local_req_id_to_stream.insert(request_id, stream_id);
        self.local_req_streams
            .insert(stream_id, (request_id, BytesMut::new()));
        if let Some((msg_kind, raw_bytes)) = self.pending_local_req_traces.remove(&request_id) {
            self.wire_traces.push(MoqtControlTrace {
                is_tx: true,
                stream_id: u64::from(stream_id),
                msg_kind,
                raw_bytes,
            });
        }
    }

    /// Bind a newly allocated QUIC unidirectional stream requested via `OpenUniDataStream`.
    pub fn register_opened_uni_stream(
        &mut self,
        context: &OutboundUniContext,
        stream_id: StreamId,
    ) {
        match context {
            OutboundUniContext::Subgroup { key, .. } => {
                if let Some(sub) = self.outbound_subgroups.get_mut(key) {
                    sub.stream_id = Some(stream_id);
                    self.uni_stream_to_subgroup.insert(stream_id, *key);
                    let track_kind = sub.track_kind;
                    if !sub.pending_buf.is_empty() || sub.pending_fin {
                        let bytes = sub.pending_buf.split().freeze();
                        let fin = sub.pending_fin;
                        self.pending_actions.push(MoqtTransportAction::WriteStream {
                            stream_id,
                            bytes,
                            fin,
                        });
                        if fin && track_kind != MoqStandardTrackKind::Video {
                            self.remove_outbound_subgroup(key);
                        }
                    }
                }
            }
            OutboundUniContext::Fetch { request_id, .. } => {
                if let Some(buf) = self.pending_fetches.remove(request_id) {
                    self.pending_actions.push(MoqtTransportAction::WriteStream {
                        stream_id,
                        bytes: buf.freeze(),
                        fin: true,
                    });
                }
            }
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

        // On Server role, the first client-opened bidirectional stream is ALWAYS the MOQT Session Control Stream.
        if self.role == MoqEndpointRole::Server
            && self.control_stream.is_none()
            && !self.local_req_streams.contains_key(&stream_id)
        {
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

        if self.local_req_streams.contains_key(&stream_id) {
            self.process_local_initiated_req_stream(stream_id, data);
        } else {
            self.process_peer_initiated_req_stream(stream_id, data, fin);
        }
    }

    /// Feed incoming application unidirectional stream bytes (`SUBGROUP_HEADER` or `FETCH_HEADER`).
    pub fn handle_uni_stream_data(&mut self, stream_id: StreamId, data: &[u8], fin: bool) {
        if self.closed {
            return;
        }
        if !self.setup_completed {
            self.fail_session(
                SessionErrorCode::ProtocolViolation,
                "received unidirectional data stream before SETUP completed",
            );
            return;
        }

        let state = self
            .inbound_uni
            .entry(stream_id)
            .or_insert_with(|| InboundUniState {
                buf: BytesMut::new(),
                header: None,
                next_expected_obj_id: ObjectId(0),
                resolved_subgroup: None,
                fin_seen: false,
            });
        state.buf.extend_from_slice(data);
        state.fin_seen |= fin;
        let effective_fin = state.fin_seen;

        let mut protocol_err = None;
        let mut emitted = Vec::new();
        let mut waiting_for_alias = false;

        if state.header.is_none() {
            match UniStreamHeader::try_decode(&mut state.buf) {
                Ok(Some(hdr)) => state.header = Some(hdr),
                Ok(None) => {}
                Err(e) => protocol_err = Some((e.session_error_code(), e.to_string())),
            }
        }

        let decoded_header = state.header;
        if protocol_err.is_none()
            && let Some(hdr) = decoded_header
        {
            match hdr {
                UniStreamHeader::Subgroup(sub_hdr) => {
                    if let Some(track) = self
                        .inbound_alias_to_track
                        .get(&sub_hdr.track_alias)
                        .cloned()
                    {
                        loop {
                            match SubgroupObjectRecord::try_decode(
                                sub_hdr.has_properties,
                                &mut state.buf,
                            ) {
                                Ok(Some(rec)) => {
                                    let obj_id = ObjectId(
                                        state
                                            .next_expected_obj_id
                                            .0
                                            .saturating_add(rec.object_id_delta),
                                    );
                                    state.next_expected_obj_id = obj_id.next();
                                    let subgroup_id =
                                        *state.resolved_subgroup.get_or_insert_with(|| {
                                            sub_hdr.resolved_subgroup_id(Some(obj_id))
                                        });
                                    emitted.push(MoqtSessionEvent::InboundObject {
                                        track: track.clone(),
                                        track_alias: sub_hdr.track_alias,
                                        group_id: sub_hdr.group_id,
                                        subgroup_id,
                                        object_id: obj_id,
                                        status: rec.status,
                                        properties: rec.properties,
                                        payload: rec.payload,
                                        from_datagram: false,
                                    });
                                }
                                Ok(None) => break,
                                Err(e) => {
                                    protocol_err = Some((e.session_error_code(), e.to_string()));
                                    break;
                                }
                            }
                        }
                    } else if state.buf.len() <= 256 * 1024 {
                        // Hold out-of-order subgroup data until SUBSCRIBE_OK / PUBLISH registers `track_alias`.
                        waiting_for_alias = true;
                    }
                }
                UniStreamHeader::Fetch(fetch_hdr) => loop {
                    match FetchObjectRecord::try_decode(&mut state.buf) {
                        Ok(Some(rec)) => {
                            let track = self
                                .outbound_fetch_tracks
                                .get(&fetch_hdr.request_id)
                                .cloned()
                                .flatten();
                            emitted.push(MoqtSessionEvent::InboundFetchObject {
                                request_id: fetch_hdr.request_id,
                                track,
                                group_id: rec.group_id,
                                subgroup_id: rec.subgroup_id,
                                object_id: rec.object_id,
                                publisher_priority: rec.publisher_priority,
                                status: rec.status,
                                properties: rec.properties,
                                payload: rec.payload,
                            });
                        }
                        Ok(None) => break,
                        Err(e) => {
                            protocol_err = Some((e.session_error_code(), e.to_string()));
                            break;
                        }
                    }
                },
            }
        }

        if effective_fin && !waiting_for_alias {
            self.inbound_uni.remove(&stream_id);
            if protocol_err.is_none()
                && let Some(UniStreamHeader::Fetch(fetch_hdr)) = decoded_header
            {
                self.outbound_fetch_tracks.remove(&fetch_hdr.request_id);
                emitted.push(MoqtSessionEvent::FetchStreamFinished {
                    request_id: fetch_hdr.request_id,
                });
            }
        }

        if let Some((code, reason)) = protocol_err {
            self.fail_session(code, reason);
            return;
        }
        self.pending_events.extend(emitted);
    }

    pub fn handle_datagram(&mut self, data: Bytes) {
        if self.closed || !self.setup_completed {
            return;
        }
        match ObjectDatagram::decode_from_bytes(data) {
            Ok(dgram) => {
                if let Some(track) = self.inbound_alias_to_track.get(&dgram.track_alias).cloned() {
                    self.pending_events.push(MoqtSessionEvent::InboundObject {
                        track,
                        track_alias: dgram.track_alias,
                        group_id: dgram.group_id,
                        subgroup_id: SubgroupId(0),
                        object_id: dgram.object_id.unwrap_or(ObjectId(0)),
                        status: dgram.status,
                        properties: dgram.properties,
                        payload: dgram.payload,
                        from_datagram: true,
                    });
                }
            }
            Err(e) => self.fail_session(e.session_error_code(), e.to_string()),
        }
    }

    // ========================================================================
    // Application / Business Commands into Engine (Server & Client Symmetric)
    // ========================================================================

    fn alloc_local_request_id(&mut self) -> Option<RequestId> {
        let req_id = self.next_local_request_id;
        if req_id >= self.peer_granted_max_request_id {
            return None;
        }
        self.next_local_request_id = req_id.next_id()?;
        self.requests_tx += 1;
        Some(req_id)
    }

    fn queue_local_bi_request(
        &mut self,
        req_id: RequestId,
        msg_kind: &'static str,
        msg: RequestStreamMessage,
    ) -> Option<RequestId> {
        let initial_bytes = msg.encode_to_bytes().ok()?;
        if self.record_wire_traces {
            self.pending_local_req_traces
                .insert(req_id, (msg_kind, initial_bytes.clone()));
        }
        self.pending_actions
            .push(MoqtTransportAction::OpenBiRequestStream {
                request_id: req_id,
                initial_bytes,
            });
        Some(req_id)
    }

    /// Initiate a `SUBSCRIBE` request using the local endpoint's parity (`even` on Client, `odd` on Server).
    pub fn send_subscribe(
        &mut self,
        track: FullTrackName,
        priority: SubscriberPriority,
        group_order: GroupOrder,
        filter: SubscriptionFilter,
        mut extra_params: Vec<MessageParameter>,
    ) -> Option<RequestId> {
        let req_id = self.alloc_local_request_id()?;
        self.pending_local_subscribes.insert(req_id, track.clone());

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
        self.queue_local_bi_request(req_id, "SUBSCRIBE", req)
    }

    /// Initiate a server-side `SUBSCRIBE` toward an upstream MoQ publisher (e.g. after `PUBLISH_NAMESPACE`).
    pub fn send_server_subscribe(
        &mut self,
        track: FullTrackName,
        priority: SubscriberPriority,
    ) -> Option<RequestId> {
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
    ) -> bool {
        let Some(&stream_id) = self.local_req_id_to_stream.get(&request_id) else {
            return false;
        };
        let msg = RequestStreamMessage::RequestUpdate(RequestUpdateMessage {
            request_id,
            parameters,
        });
        let Ok(bytes) = msg.encode_to_bytes() else {
            return false;
        };
        self.record_tx_trace(stream_id, "REQUEST_UPDATE", &bytes);
        self.pending_actions.push(MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: false,
        });
        true
    }

    /// Cancel an active locally initiated request stream by closing its send side with `FIN`.
    pub fn cancel_request(&mut self, request_id: RequestId) {
        self.pending_local_subscribes.remove(&request_id);
        self.subscribed_local_tracks.remove(&request_id);
        self.outbound_fetch_tracks.remove(&request_id);
        if let Some(stream_id) = self.local_req_id_to_stream.remove(&request_id) {
            self.local_req_streams.remove(&stream_id);
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id,
                bytes: Bytes::new(),
                fin: true,
            });
        }
    }

    /// Initiate a `FETCH` request (`Standalone`, `RelativeJoining`, or `AbsoluteJoining`).
    pub fn send_fetch(
        &mut self,
        mode: FetchMode,
        priority: SubscriberPriority,
        group_order: GroupOrder,
        parameters: Vec<MessageParameter>,
    ) -> Option<RequestId> {
        let req_id = self.alloc_local_request_id()?;
        let resolved_track = match &mode {
            FetchMode::Standalone { track, .. } => Some(track.clone()),
            FetchMode::RelativeJoining {
                joining_request_id, ..
            }
            | FetchMode::AbsoluteJoining {
                joining_request_id, ..
            } => self
                .subscribed_local_tracks
                .get(joining_request_id)
                .or_else(|| self.pending_local_subscribes.get(joining_request_id))
                .cloned(),
        };
        self.outbound_fetch_tracks.insert(req_id, resolved_track);

        let req = RequestStreamMessage::Fetch(FetchRequest {
            request_id: req_id,
            subscriber_priority: priority,
            group_order,
            mode,
            parameters,
        });
        self.queue_local_bi_request(req_id, "FETCH", req)
    }

    /// Initiate a client `PUBLISH_NAMESPACE` announcement.
    pub fn send_publish_namespace(
        &mut self,
        namespace: TrackNamespace,
        parameters: Vec<MessageParameter>,
    ) -> Option<RequestId> {
        let req_id = self.alloc_local_request_id()?;
        self.pending_local_publish_ns
            .insert(req_id, namespace.clone());
        let req = RequestStreamMessage::PublishNamespace(PublishNamespaceRequest {
            request_id: req_id,
            namespace,
            parameters,
        });
        self.queue_local_bi_request(req_id, "PUBLISH_NAMESPACE", req)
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
    ) -> Option<RequestId> {
        let req_id = self.alloc_local_request_id()?;
        self.egress_track_aliases.insert(track.clone(), track_alias);
        self.pending_local_publishes
            .insert(req_id, (track.clone(), track_alias));
        let req = RequestStreamMessage::Publish(PublishRequest {
            request_id: req_id,
            track,
            track_alias,
            group_order,
            largest_location,
            forward,
            parameters,
        });
        self.queue_local_bi_request(req_id, "PUBLISH", req)
    }

    /// Accept a peer `PUBLISH_NAMESPACE` request with `REQUEST_OK`.
    pub fn accept_publish_namespace(&mut self, request_id: RequestId) {
        let Some(&stream_id) = self.peer_req_id_to_stream.get(&request_id) else {
            return;
        };
        let msg = RequestStreamMessage::RequestOk(RequestOkMessage {
            request_id,
            parameters: Vec::new(),
        });
        if let Ok(bytes) = msg.encode_to_bytes() {
            self.record_tx_trace(stream_id, "REQUEST_OK", &bytes);
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id,
                bytes,
                fin: false,
            });
        }
    }

    /// Accept a peer `PUBLISH` request and register its inbound `TrackAlias`.
    pub fn accept_publish(
        &mut self,
        request_id: RequestId,
        track: FullTrackName,
        alias: TrackAlias,
    ) {
        if self.inbound_alias_to_track.contains_key(&alias) {
            self.fail_session(
                SessionErrorCode::DuplicateTrackAlias,
                format!("duplicate inbound track_alias {}", alias.0),
            );
            return;
        }
        self.inbound_alias_to_track.insert(alias, track);
        self.replay_pending_uni_streams_for_alias(alias);
        let Some(&stream_id) = self.peer_req_id_to_stream.get(&request_id) else {
            return;
        };
        let msg =
            RequestStreamMessage::PublishOk(moq_formats::transport::messages::PublishOkMessage {
                request_id,
                forward: true,
                subscriber_priority: SubscriberPriority(32),
                group_order: GroupOrder::Ascending,
                filter: SubscriptionFilter::LatestObject,
                parameters: Vec::new(),
            });
        if let Ok(bytes) = msg.encode_to_bytes() {
            self.record_tx_trace(stream_id, "PUBLISH_OK", &bytes);
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id,
                bytes,
                fin: false,
            });
        }
    }

    /// Accept a peer `SUBSCRIBE` request, allocating or reusing a canonical [`TrackAlias`].
    pub fn accept_subscribe(
        &mut self,
        request_id: RequestId,
        track: &FullTrackName,
        default_priority: PublisherPriority,
    ) -> TrackAlias {
        let alias = *self
            .egress_track_aliases
            .entry(track.clone())
            .or_insert_with(|| {
                let a = TrackAlias(self.next_egress_alias);
                self.next_egress_alias += 1;
                a
            });

        if let Some(&stream_id) = self.peer_req_id_to_stream.get(&request_id) {
            let ok = RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
                request_id,
                track_alias: alias,
                parameters: vec![MessageParameter::PublisherPriority(default_priority)],
            });
            if let Ok(bytes) = ok.encode_to_bytes() {
                self.record_tx_trace(stream_id, "SUBSCRIBE_OK", &bytes);
                self.pending_actions.push(MoqtTransportAction::WriteStream {
                    stream_id,
                    bytes,
                    fin: false,
                });
            }
        }
        alias
    }

    /// Reject any peer-initiated bidirectional request with `REQUEST_ERROR` and close the request stream.
    pub fn reject_request(
        &mut self,
        request_id: RequestId,
        error_code: RequestErrorCode,
        reason: impl Into<String>,
    ) {
        let Some(stream_id) = self.peer_req_id_to_stream.remove(&request_id) else {
            return;
        };
        let err = RequestStreamMessage::RequestError(RequestErrorMessage {
            request_id,
            error_code,
            retry_interval_ms: None,
            reason_phrase: reason.into(),
        });
        if let Ok(bytes) = err.encode_to_bytes() {
            self.record_tx_trace(stream_id, "REQUEST_ERROR", &bytes);
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id,
                bytes,
                fin: true,
            });
        }
    }

    /// Serve a peer `FETCH` request with a slice of cached objects over a dedicated `FETCH_HEADER` stream.
    pub fn fulfill_fetch(
        &mut self,
        request_id: RequestId,
        group_order: GroupOrder,
        end_location: Location,
        objects: &[PackagedMoqObject],
    ) {
        if let Some(&req_stream) = self.peer_req_id_to_stream.get(&request_id) {
            let ok =
                RequestStreamMessage::FetchOk(moq_formats::transport::messages::FetchOkMessage {
                    request_id,
                    group_order,
                    end_of_track: false,
                    end_location,
                    parameters: Vec::new(),
                });
            if let Ok(bytes) = ok.encode_to_bytes() {
                self.record_tx_trace(req_stream, "FETCH_OK", &bytes);
                self.pending_actions.push(MoqtTransportAction::WriteStream {
                    stream_id: req_stream,
                    bytes,
                    fin: true,
                });
            }
        }

        let mut data_buf = BytesMut::with_capacity(256);
        {
            let mut writer = ByteWriter::new(&mut data_buf);
            let _ = FetchHeader { request_id }.encode(&mut writer);
            for obj in objects {
                let rec = FetchObjectRecord {
                    group_id: obj.group_id,
                    subgroup_id: SubgroupId(0),
                    object_id: obj.object_id,
                    publisher_priority: obj.publisher_priority,
                    properties: obj.properties.clone(),
                    status: ObjectStatus::Normal,
                    payload: obj.payload.clone(),
                };
                let _ = rec.encode(&mut writer);
            }
        }

        self.pending_actions
            .push(MoqtTransportAction::OpenUniDataStream {
                context: OutboundUniContext::Fetch {
                    request_id,
                    priority: 500_000,
                },
                initial_bytes: data_buf.freeze(),
                fin: true,
            });
    }

    /// Transmit a single object as an unreliable MOQT `OBJECT_DATAGRAM`.
    pub fn send_datagram_object(&mut self, track_alias: TrackAlias, obj: &PackagedMoqObject) {
        if self.closed {
            return;
        }
        let dgram = ObjectDatagram {
            track_alias,
            group_id: obj.group_id,
            object_id: Some(obj.object_id),
            publisher_priority: Some(obj.publisher_priority),
            end_of_group: false,
            properties: obj.properties.clone(),
            status: ObjectStatus::Normal,
            payload: obj.payload.clone(),
        };
        if let Ok(bytes) = dgram.encode_to_bytes() {
            self.pending_actions
                .push(MoqtTransportAction::SendDatagram { bytes });
        }
    }

    /// Enqueue a media or catalog object on its `(TrackAlias, GroupId, SubgroupId(0))` subgroup stream,
    /// automatically resetting stale unfinished video GOPs when `max_pending_video_groups` is exceeded.
    pub fn send_subgroup_object(
        &mut self,
        track_alias: TrackAlias,
        obj: &PackagedMoqObject,
        group_order: GroupOrder,
    ) {
        if self.closed {
            return;
        }
        let key = OutboundSubgroupKey {
            track_alias,
            group_id: obj.group_id,
            subgroup_id: SubgroupId(0),
        };

        if !self.outbound_subgroups.contains_key(&key) {
            // Congestion protection: drop oldest unfinished video group before opening a new one
            if obj.track == MoqStandardTrackKind::Video {
                while self.active_video_group_order.len() >= self.cfg.max_pending_video_groups {
                    if let Some(oldest_key) = self.active_video_group_order.pop_front()
                        && let Some(stale) = self.outbound_subgroups.remove(&oldest_key)
                    {
                        self.groups_reset_dropped += 1;
                        if let Some(sid) = stale.stream_id {
                            self.uni_stream_to_subgroup.remove(&sid);
                            self.pending_actions.push(MoqtTransportAction::ResetStream {
                                stream_id: sid,
                                code: StreamResetErrorCode::DeliveryTimeout,
                            });
                        } else {
                            self.pending_actions
                                .push(MoqtTransportAction::CancelPendingSubgroup {
                                    key: oldest_key,
                                });
                        }
                    }
                }
                self.active_video_group_order.push_back(key);
            }

            let prio = compute_quic_stream_priority(obj.track, obj.group_id, group_order);
            let hdr = SubgroupHeader {
                track_alias,
                group_id: obj.group_id,
                subgroup_id_mode: SubgroupIdMode::Zero,
                publisher_priority: Some(obj.publisher_priority),
                has_properties: true,
                end_of_group_on_fin: true,
            };

            let mut init_buf = BytesMut::with_capacity(32 + obj.payload.len());
            {
                let mut writer = ByteWriter::new(&mut init_buf);
                let _ = hdr.encode(&mut writer);
                let rec = SubgroupObjectRecord {
                    object_id_delta: obj.object_id.0,
                    properties: obj.properties.clone(),
                    status: ObjectStatus::Normal,
                    payload: obj.payload.clone(),
                };
                let _ = rec.encode_with(&mut writer, true);
            }

            // Catalog groups contain a single independent snapshot -> close stream immediately with FIN
            let fin_immediately = obj.track == MoqStandardTrackKind::Catalog;
            if !fin_immediately {
                self.outbound_subgroups.insert(
                    key,
                    ActiveOutboundSubgroup {
                        track_kind: obj.track,
                        stream_id: None,
                        pending_buf: BytesMut::new(),
                        pending_fin: false,
                        finished: false,
                        next_expected_obj_id: obj.object_id.next(),
                    },
                );
            }

            self.pending_actions
                .push(MoqtTransportAction::OpenUniDataStream {
                    context: OutboundUniContext::Subgroup {
                        key,
                        track_kind: obj.track,
                        priority: prio,
                    },
                    initial_bytes: init_buf.freeze(),
                    fin: fin_immediately,
                });
            return;
        }

        let Some(sub) = self.outbound_subgroups.get_mut(&key) else {
            return;
        };
        let delta = obj.object_id.0.saturating_sub(sub.next_expected_obj_id.0);
        sub.next_expected_obj_id = obj.object_id.next();

        let rec = SubgroupObjectRecord {
            object_id_delta: delta,
            properties: obj.properties.clone(),
            status: ObjectStatus::Normal,
            payload: obj.payload.clone(),
        };
        let mut obj_buf = BytesMut::with_capacity(24 + obj.payload.len());
        let _ = rec.encode_with(&mut ByteWriter::new(&mut obj_buf), true);

        if let Some(sid) = sub.stream_id {
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id: sid,
                bytes: obj_buf.freeze(),
                fin: false,
            });
        } else {
            sub.pending_buf.extend_from_slice(&obj_buf);
        }
    }

    /// Gracefully finish an open subgroup stream (`FIN` with `END_OF_GROUP` flag set).
    pub fn finish_subgroup(&mut self, track_alias: TrackAlias, group_id: GroupId) {
        let key = OutboundSubgroupKey {
            track_alias,
            group_id,
            subgroup_id: SubgroupId(0),
        };
        let Some(sub) = self.outbound_subgroups.get_mut(&key) else {
            return;
        };
        if sub.finished {
            return;
        }
        sub.finished = true;

        if sub.track_kind == MoqStandardTrackKind::Video {
            if let Some(sid) = sub.stream_id {
                self.pending_actions.push(MoqtTransportAction::WriteStream {
                    stream_id: sid,
                    bytes: Bytes::new(),
                    fin: true,
                });
            } else {
                sub.pending_fin = true;
            }
        } else if let Some(sid) = sub.stream_id {
            self.uni_stream_to_subgroup.remove(&sid);
            self.outbound_subgroups.remove(&key);
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id: sid,
                bytes: Bytes::new(),
                fin: true,
            });
        } else {
            sub.pending_fin = true;
        }
    }

    /// Gracefully finish all open subgroup streams (`FIN` with `END_OF_GROUP` flag set).
    pub fn finish_all_subgroups(&mut self) {
        let keys: Vec<(TrackAlias, GroupId)> = self
            .outbound_subgroups
            .keys()
            .map(|k| (k.track_alias, k.group_id))
            .collect();
        for (alias, group_id) in keys {
            self.finish_subgroup(alias, group_id);
        }
    }

    /// Called by the QUIC transport driver once all queued bytes + `FIN` for `stream_id` have been
    /// flushed into `quinn_proto::SendStream` (or the stream was closed/stopped by peer).
    pub fn notify_uni_stream_flushed(&mut self, stream_id: StreamId) {
        if let Some(&key) = self.uni_stream_to_subgroup.get(&stream_id)
            && self
                .outbound_subgroups
                .get(&key)
                .is_some_and(|sub| sub.finished || sub.pending_fin)
        {
            self.remove_outbound_subgroup(&key);
        }
    }

    /// Gracefully close the MOQT session with `NoError`.
    pub fn close_session(&mut self, reason: impl Into<String>) {
        self.fail_session(SessionErrorCode::NoError, reason);
    }

    /// Drain all queued transport actions, session events, and next timer deadline.
    pub fn poll(&mut self) -> MoqtEnginePoll {
        MoqtEnginePoll {
            actions: std::mem::take(&mut self.pending_actions),
            events: std::mem::take(&mut self.pending_events),
            next_timeout: if self.closed {
                None
            } else {
                self.setup_deadline
            },
        }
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

    fn replay_pending_uni_streams_for_alias(&mut self, alias: TrackAlias) {
        let waiting: Vec<(StreamId, bool)> = self
            .inbound_uni
            .iter()
            .filter_map(|(&sid, st)| match st.header {
                Some(UniStreamHeader::Subgroup(sh)) if sh.track_alias == alias => {
                    Some((sid, st.fin_seen))
                }
                _ => None,
            })
            .collect();
        for (sid, fin_seen) in waiting {
            self.handle_uni_stream_data(sid, &[], fin_seen);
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
                            if let Some(max_id) = peer_setup.max_request_id() {
                                self.peer_granted_max_request_id = max_id;
                            }
                            let eff_path = self
                                .underlay_path
                                .clone()
                                .or_else(|| peer_setup.path().map(str::to_owned));
                            let peer_impl = peer_setup.implementation().map(str::to_owned);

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
                                path: eff_path,
                                peer_implementation: peer_impl,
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
                            if max_id < self.peer_granted_max_request_id {
                                self.fail_session(
                                    SessionErrorCode::ProtocolViolation,
                                    "MAX_REQUEST_ID cannot decrease",
                                );
                                return;
                            }
                            self.peer_granted_max_request_id = max_id;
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
                    self.fail_session(e.session_error_code(), e.to_string());
                    return;
                }
            }
        }
    }

    fn process_peer_initiated_req_stream(&mut self, stream_id: StreamId, data: &[u8], fin: bool) {
        let entry = self
            .peer_req_streams
            .entry(stream_id)
            .or_insert_with(|| (None, BytesMut::new()));
        entry.1.extend_from_slice(data);

        let mut decoded = Vec::new();
        let mut decode_err = None;
        loop {
            let snapshot = if self.record_wire_traces {
                Some(entry.1.clone())
            } else {
                None
            };
            let before_len = entry.1.len();

            match RequestStreamMessage::try_decode(&mut entry.1) {
                Ok(Some(m)) => {
                    let raw = snapshot.map(|mut s| {
                        let consumed = before_len - entry.1.len();
                        s.split_to(consumed).freeze()
                    });
                    decoded.push((m, raw));
                }
                Ok(None) => break,
                Err(e) => {
                    decode_err = Some((e.session_error_code(), e.to_string()));
                    break;
                }
            }
        }

        if let Some((code, reason)) = decode_err {
            self.fail_session(code, reason);
            return;
        }

        for (msg, raw_opt) in decoded {
            if let Some(raw_bytes) = raw_opt {
                self.wire_traces.push(MoqtControlTrace {
                    is_tx: false,
                    stream_id: u64::from(stream_id),
                    msg_kind: request_msg_kind(&msg),
                    raw_bytes,
                });
            }

            let req_id = msg.request_id();
            let bound_id = self.peer_req_streams.get(&stream_id).and_then(|e| e.0);

            if bound_id.is_none() {
                if !msg.is_request_initiator() {
                    self.fail_session(
                        SessionErrorCode::ProtocolViolation,
                        "non-initiator message at start of peer request stream",
                    );
                    return;
                }
                let valid_parity = match self.role {
                    MoqEndpointRole::Server => req_id.is_client_initiated(),
                    MoqEndpointRole::Client => req_id.is_server_initiated(),
                };
                if !valid_parity {
                    self.fail_session(
                        SessionErrorCode::InvalidRequestId,
                        format!("peer sent invalid-parity RequestId {}", req_id.0),
                    );
                    return;
                }
                if req_id.0 >= self.max_peer_request_id {
                    self.fail_session(
                        SessionErrorCode::TooManyRequests,
                        format!(
                            "RequestId {} >= max_peer_request_id {}",
                            req_id.0, self.max_peer_request_id
                        ),
                    );
                    return;
                }
                if !self.seen_peer_request_ids.insert(req_id) {
                    self.fail_session(
                        SessionErrorCode::InvalidRequestId,
                        format!("duplicate peer RequestId {}", req_id.0),
                    );
                    return;
                }

                self.requests_rx += 1;
                if let Some(slot) = self.peer_req_streams.get_mut(&stream_id) {
                    slot.0 = Some(req_id);
                }
                self.peer_req_id_to_stream.insert(req_id, stream_id);

                // Replenish MAX_REQUEST_ID credit proactively
                if self.requests_rx.is_multiple_of(32) {
                    self.max_peer_request_id = self.max_peer_request_id.saturating_add(64);
                    if let Ok(bytes) =
                        ControlStreamMessage::MaxRequestId(RequestId(self.max_peer_request_id))
                            .encode_to_bytes()
                        && let Some(ctrl) = self.control_stream
                    {
                        self.record_tx_trace(ctrl, "MAX_REQUEST_ID", &bytes);
                        self.pending_actions.push(MoqtTransportAction::WriteStream {
                            stream_id: ctrl,
                            bytes,
                            fin: false,
                        });
                    }
                }

                match msg {
                    RequestStreamMessage::PublishNamespace(request) => {
                        self.pending_events
                            .push(MoqtSessionEvent::PublishNamespaceRequested {
                                stream_id,
                                request,
                            });
                    }
                    RequestStreamMessage::Publish(request) => {
                        self.pending_events
                            .push(MoqtSessionEvent::PublishRequested { stream_id, request });
                    }
                    RequestStreamMessage::Subscribe(request) => {
                        if request
                            .parameters
                            .iter()
                            .any(|p| matches!(p, MessageParameter::NewGroupRequest(_)))
                        {
                            self.pending_events.push(
                                MoqtSessionEvent::SubscriberRequestedNewGroup {
                                    request_id: req_id,
                                },
                            );
                        }
                        self.pending_events
                            .push(MoqtSessionEvent::SubscribeRequested { stream_id, request });
                    }
                    RequestStreamMessage::Fetch(request) => {
                        self.pending_events
                            .push(MoqtSessionEvent::FetchRequested { stream_id, request });
                    }
                    RequestStreamMessage::SubscribeNamespace(_)
                    | RequestStreamMessage::TrackStatus(_) => {
                        self.accept_publish_namespace(req_id);
                    }
                    _ => {}
                }
            } else {
                if bound_id != Some(req_id) {
                    self.fail_session(
                        SessionErrorCode::InvalidRequestId,
                        "mismatched RequestId on follow-up message",
                    );
                    return;
                }
                if let RequestStreamMessage::RequestUpdate(upd) = msg {
                    if upd
                        .parameters
                        .iter()
                        .any(|p| matches!(p, MessageParameter::NewGroupRequest(_)))
                    {
                        self.pending_events
                            .push(MoqtSessionEvent::SubscriberRequestedNewGroup {
                                request_id: req_id,
                            });
                    }
                    self.accept_publish_namespace(req_id);
                }
            }
        }

        if fin && let Some((Some(req_id), _)) = self.peer_req_streams.remove(&stream_id) {
            self.peer_req_id_to_stream.remove(&req_id);
            self.pending_events
                .push(MoqtSessionEvent::RequestCancelled { request_id: req_id });
        }
    }

    fn process_local_initiated_req_stream(&mut self, stream_id: StreamId, data: &[u8]) {
        let Some((expected_req_id, buf)) = self.local_req_streams.get_mut(&stream_id) else {
            return;
        };
        let expected_req_id = *expected_req_id;
        buf.extend_from_slice(data);

        let mut msgs = Vec::new();
        let mut err = None;
        loop {
            let snapshot = if self.record_wire_traces {
                Some(buf.clone())
            } else {
                None
            };
            let before_len = buf.len();

            match RequestStreamMessage::try_decode(buf) {
                Ok(Some(m)) => {
                    let raw = snapshot.map(|mut s| {
                        let consumed = before_len - buf.len();
                        s.split_to(consumed).freeze()
                    });
                    msgs.push((m, raw));
                }
                Ok(None) => break,
                Err(e) => {
                    err = Some((e.session_error_code(), e.to_string()));
                    break;
                }
            }
        }
        if let Some((code, reason)) = err {
            self.fail_session(code, reason);
            return;
        }

        for (msg, raw_opt) in msgs {
            if let Some(raw_bytes) = raw_opt {
                self.wire_traces.push(MoqtControlTrace {
                    is_tx: false,
                    stream_id: u64::from(stream_id),
                    msg_kind: request_msg_kind(&msg),
                    raw_bytes,
                });
            }

            if msg.request_id() != expected_req_id {
                self.fail_session(
                    SessionErrorCode::InvalidRequestId,
                    "peer replied with mismatched RequestId",
                );
                return;
            }

            match msg {
                RequestStreamMessage::SubscribeOk(ok) => {
                    if let Some(track) = self.pending_local_subscribes.remove(&expected_req_id) {
                        if let Some(prev) = self.inbound_alias_to_track.get(&ok.track_alias)
                            && prev != &track
                        {
                            self.fail_session(
                                SessionErrorCode::DuplicateTrackAlias,
                                format!("duplicate track_alias {} from peer", ok.track_alias.0),
                            );
                            return;
                        }
                        self.inbound_alias_to_track
                            .insert(ok.track_alias, track.clone());
                        self.subscribed_local_tracks
                            .insert(expected_req_id, track.clone());
                        self.pending_events
                            .push(MoqtSessionEvent::ServerSubscribeAccepted {
                                request_id: expected_req_id,
                                track,
                                track_alias: ok.track_alias,
                            });
                        self.replay_pending_uni_streams_for_alias(ok.track_alias);
                    }
                }
                RequestStreamMessage::FetchOk(ok) => {
                    self.pending_events.push(MoqtSessionEvent::FetchAccepted {
                        request_id: expected_req_id,
                        group_order: ok.group_order,
                        end_of_track: ok.end_of_track,
                        end_location: ok.end_location,
                    });
                }
                RequestStreamMessage::PublishOk(ok) => {
                    if let Some((track, track_alias)) =
                        self.pending_local_publishes.remove(&expected_req_id)
                    {
                        self.pending_events.push(MoqtSessionEvent::PublishAccepted {
                            request_id: expected_req_id,
                            track,
                            track_alias,
                            forward: ok.forward,
                            subscriber_priority: ok.subscriber_priority,
                            group_order: ok.group_order,
                            filter: ok.filter,
                        });
                    }
                }
                RequestStreamMessage::RequestOk(_) => {
                    if let Some(namespace) = self.pending_local_publish_ns.remove(&expected_req_id)
                    {
                        self.pending_events
                            .push(MoqtSessionEvent::PublishNamespaceAccepted {
                                request_id: expected_req_id,
                                namespace,
                            });
                    }
                }
                RequestStreamMessage::RequestError(err) => {
                    self.pending_local_subscribes.remove(&expected_req_id);
                    self.outbound_fetch_tracks.remove(&expected_req_id);
                    self.pending_local_publish_ns.remove(&expected_req_id);
                    self.pending_local_publishes.remove(&expected_req_id);
                    self.pending_events.push(MoqtSessionEvent::RequestRejected {
                        request_id: expected_req_id,
                        error_code: err.error_code,
                        reason: err.reason_phrase,
                    });
                }
                _ => {}
            }
        }
    }

    fn remove_outbound_subgroup(&mut self, key: &OutboundSubgroupKey) {
        if let Some(sub) = self.outbound_subgroups.remove(key)
            && let Some(sid) = sub.stream_id
        {
            self.uni_stream_to_subgroup.remove(&sid);
        }
        self.active_video_group_order.retain(|k| k != key);
    }

    fn fail_session(&mut self, code: SessionErrorCode, reason: impl Into<String>) {
        if self.closed {
            return;
        }
        self.closed = true;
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

fn compute_quic_stream_priority(
    track: MoqStandardTrackKind,
    group_id: GroupId,
    group_order: GroupOrder,
) -> i32 {
    match track {
        MoqStandardTrackKind::Catalog => i32::MAX,
        MoqStandardTrackKind::Audio => 1_000_000,
        MoqStandardTrackKind::Video => {
            let capped = group_id.0.min(500_000) as i32;
            match group_order {
                GroupOrder::Ascending => 500_000 - capped,
                GroupOrder::Default | GroupOrder::Descending => capped,
            }
        }
    }
}
