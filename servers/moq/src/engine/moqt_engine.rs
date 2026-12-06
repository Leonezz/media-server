use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

use moq_adapter::egress::{MoqStandardTrackKind, PackagedMoqObject};
use moq_formats::{
    loc::LocProperty,
    primitives::{
        FullTrackName, GroupId, Location, MoqtVersion, ObjectId, PublisherPriority, RequestId,
        SubgroupId, SubscriberPriority, TrackAlias,
    },
    transport::{
        data_streams::{
            FetchHeader, FetchObjectRecord, ObjectDatagram, ObjectStatus, SubgroupHeader,
            SubgroupIdMode, SubgroupObjectRecord, UniStreamHeader,
        },
        error_codes::{RequestErrorCode, SessionErrorCode, StreamResetErrorCode},
        messages::{
            ControlStreamMessage, FetchRequest, PublishNamespaceRequest, PublishRequest,
            RequestErrorMessage, RequestOkMessage, RequestStreamMessage, SetupMessage,
            SubscribeOkMessage, SubscribeRequest,
        },
        params::{GroupOrder, MessageParameter, SetupOption, SubscriptionFilter},
    },
};
use quinn_proto::StreamId;
use tokio_util::bytes::{Bytes, BytesMut};

/// Default initial `MAX_REQUEST_ID` credit granted to peers (`128` client requests: even IDs `0..=254`).
const INITIAL_MAX_CLIENT_REQUEST_ID: u64 = 256;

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
    ServerSubscribeAccepted {
        request_id: RequestId,
        track: FullTrackName,
        track_alias: TrackAlias,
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
    },
    SubscriberRequestedNewGroup {
        request_id: RequestId,
    },
    RequestCancelled {
        request_id: RequestId,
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

/// Pure synchronous deterministic Sans-I/O MOQT server session state machine (`draft-ietf-moq-transport` main branch).
#[derive(Debug)]
pub struct MoqtSessionEngine {
    cfg: MoqtEngineConfig,
    version: MoqtVersion,
    underlay_path: Option<String>,
    setup_deadline: Option<Instant>,
    setup_completed: bool,

    control_stream: Option<StreamId>,
    control_rx_buf: BytesMut,

    // Client-initiated request tracking (even RequestIds)
    max_client_request_id: u64,
    seen_client_request_ids: HashSet<RequestId>,
    client_req_streams: HashMap<StreamId, (Option<RequestId>, BytesMut)>,
    req_id_to_stream: HashMap<RequestId, StreamId>,

    // Server-initiated request tracking (odd RequestIds, e.g. subscribing to publisher tracks)
    next_server_request_id: RequestId,
    peer_max_request_id: RequestId,
    server_req_streams: HashMap<StreamId, (RequestId, BytesMut)>,
    pending_server_subscribes: HashMap<RequestId, FullTrackName>,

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

    // Telemetry counters
    groups_reset_dropped: u64,
    requests_rx: u64,
    requests_tx: u64,

    pending_actions: Vec<MoqtTransportAction>,
    pending_events: Vec<MoqtSessionEvent>,
    closed: bool,
}

impl MoqtSessionEngine {
    pub fn new(
        now: Instant,
        version: MoqtVersion,
        underlay_path: Option<String>,
        cfg: MoqtEngineConfig,
    ) -> Self {
        Self {
            setup_deadline: Some(now + cfg.setup_timeout),
            cfg,
            version,
            underlay_path,
            setup_completed: false,
            control_stream: None,
            control_rx_buf: BytesMut::new(),
            max_client_request_id: INITIAL_MAX_CLIENT_REQUEST_ID,
            seen_client_request_ids: HashSet::new(),
            client_req_streams: HashMap::new(),
            req_id_to_stream: HashMap::new(),
            next_server_request_id: RequestId::SERVER_INITIAL,
            peer_max_request_id: RequestId(64),
            server_req_streams: HashMap::new(),
            pending_server_subscribes: HashMap::new(),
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
            pending_actions: Vec::new(),
            pending_events: Vec::new(),
            closed: false,
        }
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

    /// Bind a newly allocated QUIC bidirectional stream requested via `OpenBiRequestStream`.
    pub fn register_opened_bi_stream(&mut self, request_id: RequestId, stream_id: StreamId) {
        self.req_id_to_stream.insert(request_id, stream_id);
        self.server_req_streams
            .insert(stream_id, (request_id, BytesMut::new()));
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

        // First client-opened bidirectional stream is ALWAYS the MOQT Session Control Stream.
        if self.control_stream.is_none() && !self.server_req_streams.contains_key(&stream_id) {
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
            self.process_control_stream();
            return;
        }

        if !self.setup_completed {
            self.fail_session(
                SessionErrorCode::ProtocolViolation,
                "received request stream data before SETUP completed",
            );
            return;
        }

        if self.server_req_streams.contains_key(&stream_id) {
            self.process_server_initiated_req_stream(stream_id, data);
        } else {
            self.process_client_initiated_req_stream(stream_id, data, fin);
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
            });
        state.buf.extend_from_slice(data);

        let mut protocol_err = None;
        let mut emitted = Vec::new();

        if state.header.is_none() {
            match UniStreamHeader::try_decode(&mut state.buf) {
                Ok(Some(hdr)) => state.header = Some(hdr),
                Ok(None) => {}
                Err(e) => protocol_err = Some((e.session_error_code(), e.to_string())),
            }
        }

        if protocol_err.is_none()
            && let Some(hdr) = state.header
        {
            match hdr {
                UniStreamHeader::Subgroup(sub_hdr) => loop {
                    match SubgroupObjectRecord::try_decode(sub_hdr.has_properties, &mut state.buf) {
                        Ok(Some(rec)) => {
                            let obj_id = ObjectId(
                                state
                                    .next_expected_obj_id
                                    .0
                                    .saturating_add(rec.object_id_delta),
                            );
                            state.next_expected_obj_id = obj_id.next();
                            let subgroup_id = *state
                                .resolved_subgroup
                                .get_or_insert_with(|| sub_hdr.resolved_subgroup_id(Some(obj_id)));
                            if let Some(track) = self
                                .inbound_alias_to_track
                                .get(&sub_hdr.track_alias)
                                .cloned()
                            {
                                emitted.push(MoqtSessionEvent::InboundObject {
                                    track,
                                    track_alias: sub_hdr.track_alias,
                                    group_id: sub_hdr.group_id,
                                    subgroup_id,
                                    object_id: obj_id,
                                    status: rec.status,
                                    properties: rec.properties,
                                    payload: rec.payload,
                                });
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            protocol_err = Some((e.session_error_code(), e.to_string()));
                            break;
                        }
                    }
                },
                UniStreamHeader::Fetch(_) => loop {
                    match FetchObjectRecord::try_decode(&mut state.buf) {
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(e) => {
                            protocol_err = Some((e.session_error_code(), e.to_string()));
                            break;
                        }
                    }
                },
            }
        }

        if fin {
            self.inbound_uni.remove(&stream_id);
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
        match ObjectDatagram::decode(data) {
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
                    });
                }
            }
            Err(e) => self.fail_session(e.session_error_code(), e.to_string()),
        }
    }

    // ========================================================================
    // Application / Business Commands into Engine
    // ========================================================================

    /// Accept a client `PUBLISH_NAMESPACE` request with `REQUEST_OK`.
    pub fn accept_publish_namespace(&mut self, request_id: RequestId) {
        let Some(&stream_id) = self.req_id_to_stream.get(&request_id) else {
            return;
        };
        let mut buf = BytesMut::with_capacity(16);
        let msg = RequestStreamMessage::RequestOk(RequestOkMessage {
            request_id,
            parameters: Vec::new(),
        });
        if msg.encode(&mut buf).is_ok() {
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id,
                bytes: buf.freeze(),
                fin: false,
            });
        }
    }

    /// Accept a client `PUBLISH` request and register its inbound `TrackAlias`.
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
        let Some(&stream_id) = self.req_id_to_stream.get(&request_id) else {
            return;
        };
        let mut buf = BytesMut::with_capacity(32);
        let msg =
            RequestStreamMessage::PublishOk(moq_formats::transport::messages::PublishOkMessage {
                request_id,
                forward: true,
                subscriber_priority: SubscriberPriority(32),
                group_order: GroupOrder::Ascending,
                filter: SubscriptionFilter::LatestObject,
                parameters: Vec::new(),
            });
        if msg.encode(&mut buf).is_ok() {
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id,
                bytes: buf.freeze(),
                fin: false,
            });
        }
    }

    /// Initiate a server-side `SUBSCRIBE` toward an upstream MoQ publisher (e.g. after `PUBLISH_NAMESPACE`).
    pub fn send_server_subscribe(
        &mut self,
        track: FullTrackName,
        priority: SubscriberPriority,
    ) -> Option<RequestId> {
        let req_id = self.next_server_request_id;
        if req_id > self.peer_max_request_id {
            return None;
        }
        self.next_server_request_id = req_id.next_id()?;
        self.requests_tx += 1;
        self.pending_server_subscribes.insert(req_id, track.clone());

        let req = RequestStreamMessage::Subscribe(SubscribeRequest {
            request_id: req_id,
            track,
            parameters: vec![
                MessageParameter::SubscriberPriority(priority),
                MessageParameter::SubscriptionFilter(SubscriptionFilter::LatestObject),
            ],
        });
        let mut buf = BytesMut::with_capacity(64);
        req.encode(&mut buf).ok()?;
        self.pending_actions
            .push(MoqtTransportAction::OpenBiRequestStream {
                request_id: req_id,
                initial_bytes: buf.freeze(),
            });
        Some(req_id)
    }

    /// Accept a client `SUBSCRIBE` request, allocating or reusing a canonical [`TrackAlias`].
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

        if let Some(&stream_id) = self.req_id_to_stream.get(&request_id) {
            let mut buf = BytesMut::with_capacity(32);
            let ok = RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
                request_id,
                track_alias: alias,
                parameters: vec![MessageParameter::PublisherPriority(default_priority)],
            });
            if ok.encode(&mut buf).is_ok() {
                self.pending_actions.push(MoqtTransportAction::WriteStream {
                    stream_id,
                    bytes: buf.freeze(),
                    fin: false,
                });
            }
        }
        alias
    }

    /// Reject any bidirectional request with `REQUEST_ERROR` and close the request stream.
    pub fn reject_request(
        &mut self,
        request_id: RequestId,
        error_code: RequestErrorCode,
        reason: impl Into<String>,
    ) {
        let Some(stream_id) = self.req_id_to_stream.remove(&request_id) else {
            return;
        };
        let mut buf = BytesMut::with_capacity(64);
        let err = RequestStreamMessage::RequestError(RequestErrorMessage {
            request_id,
            error_code,
            retry_interval_ms: None,
            reason_phrase: reason.into(),
        });
        if err.encode(&mut buf).is_ok() {
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id,
                bytes: buf.freeze(),
                fin: true,
            });
        }
    }

    /// Serve a client `FETCH` request with a slice of cached objects over a dedicated `FETCH_HEADER` stream.
    pub fn fulfill_fetch(
        &mut self,
        request_id: RequestId,
        group_order: GroupOrder,
        end_location: Location,
        objects: &[PackagedMoqObject],
    ) {
        if let Some(&req_stream) = self.req_id_to_stream.get(&request_id) {
            let mut ok_buf = BytesMut::with_capacity(32);
            let ok =
                RequestStreamMessage::FetchOk(moq_formats::transport::messages::FetchOkMessage {
                    request_id,
                    group_order,
                    end_of_track: false,
                    end_location,
                    parameters: Vec::new(),
                });
            if ok.encode(&mut ok_buf).is_ok() {
                self.pending_actions.push(MoqtTransportAction::WriteStream {
                    stream_id: req_stream,
                    bytes: ok_buf.freeze(),
                    fin: true,
                });
            }
        }

        let mut data_buf = BytesMut::with_capacity(256);
        let _ = FetchHeader { request_id }.encode(&mut data_buf);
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
            let _ = rec.encode(&mut data_buf);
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
            let _ = hdr.encode(&mut init_buf);
            let rec = SubgroupObjectRecord {
                object_id_delta: obj.object_id.0,
                properties: obj.properties.clone(),
                status: ObjectStatus::Normal,
                payload: obj.payload.clone(),
            };
            let _ = rec.encode(true, &mut init_buf);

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
        let _ = rec.encode(true, &mut obj_buf);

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
    ///
    /// Video groups remain tracked in `active_video_group_order` until [`Self::notify_uni_stream_flushed`]
    /// confirms all buffered bytes + `FIN` were accepted by QUIC flow control, ensuring slow consumers
    /// whose `send_buffers` back up across GOP boundaries still trigger `RESET_STREAM` eviction.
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

    fn process_control_stream(&mut self) {
        loop {
            match ControlStreamMessage::try_decode(&mut self.control_rx_buf) {
                Ok(Some(msg)) => match msg {
                    ControlStreamMessage::Setup(peer_setup) => {
                        if self.setup_completed {
                            self.fail_session(
                                SessionErrorCode::ProtocolViolation,
                                "duplicate SETUP message on control stream",
                            );
                            return;
                        }
                        if let Some(max_id) = peer_setup.max_request_id() {
                            self.peer_max_request_id = max_id;
                        }
                        let eff_path = self
                            .underlay_path
                            .clone()
                            .or_else(|| peer_setup.path().map(str::to_owned));
                        let peer_impl = peer_setup.implementation().map(str::to_owned);

                        self.setup_completed = true;
                        self.setup_deadline = None;

                        // Reply with server SETUP on the same bidirectional control stream
                        let server_setup = ControlStreamMessage::Setup(SetupMessage {
                            options: vec![
                                SetupOption::MaxRequestId(RequestId(self.max_client_request_id)),
                                SetupOption::MoqtImplementation(
                                    self.cfg.server_implementation.clone(),
                                ),
                            ],
                        });
                        let mut reply = BytesMut::with_capacity(64);
                        if server_setup.encode(&mut reply).is_ok()
                            && let Some(ctrl_sid) = self.control_stream
                        {
                            self.pending_actions.push(MoqtTransportAction::WriteStream {
                                stream_id: ctrl_sid,
                                bytes: reply.freeze(),
                                fin: false,
                            });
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
                        if max_id < self.peer_max_request_id {
                            self.fail_session(
                                SessionErrorCode::ProtocolViolation,
                                "MAX_REQUEST_ID cannot decrease",
                            );
                            return;
                        }
                        self.peer_max_request_id = max_id;
                    }
                    ControlStreamMessage::Goaway(_) | ControlStreamMessage::RequestsBlocked(_) => {}
                },
                Ok(None) => break,
                Err(e) => {
                    self.fail_session(e.session_error_code(), e.to_string());
                    return;
                }
            }
        }
    }

    fn process_client_initiated_req_stream(&mut self, stream_id: StreamId, data: &[u8], fin: bool) {
        let entry = self
            .client_req_streams
            .entry(stream_id)
            .or_insert_with(|| (None, BytesMut::new()));
        entry.1.extend_from_slice(data);

        let mut decoded = Vec::new();
        let mut decode_err = None;
        loop {
            match RequestStreamMessage::try_decode(&mut entry.1) {
                Ok(Some(m)) => decoded.push(m),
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

        for msg in decoded {
            let req_id = msg.request_id();
            let bound_id = self.client_req_streams.get(&stream_id).and_then(|e| e.0);

            if bound_id.is_none() {
                // First message on a client request stream MUST be an initiator with a fresh even RequestId
                if !msg.is_request_initiator() {
                    self.fail_session(
                        SessionErrorCode::ProtocolViolation,
                        "non-initiator message at start of client request stream",
                    );
                    return;
                }
                if !req_id.is_client_initiated() {
                    self.fail_session(
                        SessionErrorCode::InvalidRequestId,
                        format!("client sent odd RequestId {}", req_id.0),
                    );
                    return;
                }
                if req_id.0 >= self.max_client_request_id {
                    self.fail_session(
                        SessionErrorCode::TooManyRequests,
                        format!(
                            "RequestId {} >= max_client_request_id {}",
                            req_id.0, self.max_client_request_id
                        ),
                    );
                    return;
                }
                if !self.seen_client_request_ids.insert(req_id) {
                    self.fail_session(
                        SessionErrorCode::InvalidRequestId,
                        format!("duplicate client RequestId {}", req_id.0),
                    );
                    return;
                }

                self.requests_rx += 1;
                if let Some(slot) = self.client_req_streams.get_mut(&stream_id) {
                    slot.0 = Some(req_id);
                }
                self.req_id_to_stream.insert(req_id, stream_id);

                // Replenish MAX_REQUEST_ID credit proactively
                if self.requests_rx.is_multiple_of(32) {
                    self.max_client_request_id = self.max_client_request_id.saturating_add(64);
                    let mut mbuf = BytesMut::with_capacity(16);
                    if ControlStreamMessage::MaxRequestId(RequestId(self.max_client_request_id))
                        .encode(&mut mbuf)
                        .is_ok()
                        && let Some(ctrl) = self.control_stream
                    {
                        self.pending_actions.push(MoqtTransportAction::WriteStream {
                            stream_id: ctrl,
                            bytes: mbuf.freeze(),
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

        if fin && let Some((Some(req_id), _)) = self.client_req_streams.remove(&stream_id) {
            self.req_id_to_stream.remove(&req_id);
            self.pending_events
                .push(MoqtSessionEvent::RequestCancelled { request_id: req_id });
        }
    }

    fn process_server_initiated_req_stream(&mut self, stream_id: StreamId, data: &[u8]) {
        let Some((expected_req_id, buf)) = self.server_req_streams.get_mut(&stream_id) else {
            return;
        };
        let expected_req_id = *expected_req_id;
        buf.extend_from_slice(data);

        let mut msgs = Vec::new();
        let mut err = None;
        loop {
            match RequestStreamMessage::try_decode(buf) {
                Ok(Some(m)) => msgs.push(m),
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

        for msg in msgs {
            if msg.request_id() != expected_req_id {
                self.fail_session(
                    SessionErrorCode::InvalidRequestId,
                    "publisher replied with mismatched RequestId",
                );
                return;
            }
            if let RequestStreamMessage::SubscribeOk(ok) = msg
                && let Some(track) = self.pending_server_subscribes.remove(&expected_req_id)
            {
                if let Some(prev) = self.inbound_alias_to_track.get(&ok.track_alias)
                    && prev != &track
                {
                    self.fail_session(
                        SessionErrorCode::DuplicateTrackAlias,
                        format!("duplicate track_alias {} from publisher", ok.track_alias.0),
                    );
                    return;
                }
                self.inbound_alias_to_track
                    .insert(ok.track_alias, track.clone());
                self.pending_events
                    .push(MoqtSessionEvent::ServerSubscribeAccepted {
                        request_id: expected_req_id,
                        track,
                        track_alias: ok.track_alias,
                    });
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
