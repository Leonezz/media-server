//! Pure deterministic Sans-I/O Media over QUIC client engine (`MoqClientEngine<T>`).
//!
//! Couples `quinn_proto::Endpoint` + [`QuicMoqConnectionDriver`] + [`MoqIngestEngine`] +
//! [`MoqEgressEngine`] + monomorphized [`WireTap`] without touching sockets, async runtimes, or wall clocks.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use client_utils::{
    auth::ClientAuth,
    sink::SequencedMediaFrame,
    tap::{
        NoopTap, TapDir, TapEvent, TapHandshakeEvent, TapQosEvent, TapSequencer, TapSignalingEvent,
        TapTransportKind, TapUnitId, WireTap,
    },
};
use codec_common::video::VideoCodecCommon;
use moq_adapter::{
    codec_bridge::{decode_audio_config_from_track, decode_video_config_from_track},
    egress::{MoqEgressEngine, MoqEgressEvent, MoqStandardTrackKind, PackagedMoqObject},
    ingest::MoqIngestEngine,
};
use moq_formats::{
    codec_id::WebCodecsCodec,
    loc::LocProperty,
    msf::{MsfTrack, MsfTrackRole},
    primitives::{
        FullTrackName, GroupId, Location, MoqtVersion, ObjectId, PublisherPriority, RequestId,
        SubgroupId, SubscriberPriority, TrackAlias, TrackNamespace,
    },
    transport::{
        data_streams::ObjectStatus,
        error_codes::RequestErrorCode,
        messages::{FetchMode, FetchRequest, PublishRequest, SubscribeRequest},
        params::{AuthToken, GroupOrder, MessageParameter, SubscriptionFilter},
    },
};
use moq_proto::{
    connection_driver::QuicMoqConnectionDriver,
    moqt_engine::{MoqtEngineConfig, MoqtSessionEvent},
    underlay_engine::MoqUnderlayKind,
};
use quinn_proto::{
    ClientConfig as QuinnClientConfig, ConnectionHandle, DatagramEvent, Endpoint, EndpointConfig,
    Transmit,
};
use smallvec::smallvec;
use stream_center::{gop::MediaFrame, metadata::StreamMetadata};
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::ByteWriter;

use crate::errors::{MoqClientError, MoqClientResult};

/// Client MOQT publishing announcement strategy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MoqPublishMode {
    /// Open one client-initiated `PUBLISH` request stream per active track (`"catalog"`, `"video"`, `"audio"`).
    #[default]
    PublishTracks,
    /// Send `PUBLISH_NAMESPACE` for the stream namespace and serve server-initiated `SUBSCRIBE` / `FETCH` requests.
    PublishNamespace,
}

/// Operating mode of a [`MoqClientEngine`] session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoqSessionMode {
    PullSubscribe {
        want_video: bool,
        want_audio: bool,
        filter: SubscriptionFilter,
        group_order: GroupOrder,
    },
    PullFetch {
        track_name: String,
        start: Location,
        end: Location,
        group_order: GroupOrder,
    },
    Push {
        publish_mode: MoqPublishMode,
        audio_over_datagram: bool,
    },
}

/// Raw object record retrieved via MOQT `FETCH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedMoqObject {
    pub track_name: String,
    pub group_id: GroupId,
    pub subgroup_id: SubgroupId,
    pub object_id: ObjectId,
    pub publisher_priority: PublisherPriority,
    pub status: ObjectStatus,
    pub properties: Vec<LocProperty>,
    pub payload: Bytes,
}

/// Complete batch returned when a standalone MOQT `FETCH` finishes.
#[derive(Debug, Clone)]
pub struct MoqFetchBatch {
    pub objects: Vec<FetchedMoqObject>,
    pub frames: Vec<SequencedMediaFrame>,
}

/// High-level events emitted by [`MoqClientEngine`].
#[derive(Debug, Clone)]
pub enum MoqClientEngineEvent {
    SetupCompleted {
        underlay: MoqUnderlayKind,
        version: MoqtVersion,
        peer_implementation: Option<String>,
    },
    Frame(SequencedMediaFrame),
    FetchCompleted(MoqFetchBatch),
    PublishReady,
    KeyframeRequested,
    Goaway {
        new_session_uri: String,
        timeout: Option<Duration>,
    },
    RequestRejected {
        request_id: RequestId,
        code: RequestErrorCode,
        reason: String,
    },
    Closed {
        reason: String,
    },
}

#[derive(Debug)]
enum PublishTrackState {
    PendingAccept {
        queue: VecDeque<MoqEgressEvent>,
    },
    Accepted {
        alias: TrackAlias,
        forward: bool,
        group_order: GroupOrder,
    },
}

#[derive(Debug, Clone)]
struct PeerTrackSubscription {
    request_id: RequestId,
    track_kind: MoqStandardTrackKind,
    track_alias: TrackAlias,
    group_order: GroupOrder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VideoTrackConfigKey {
    track_name: String,
    codec: Option<String>,
    init_data: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AudioTrackConfigKey {
    codec: Option<String>,
    init_data: Option<String>,
    samplerate: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct MoqClientEngineParams {
    pub local_addr: SocketAddr,
    pub remote_addr: SocketAddr,
    pub server_name: String,
    pub authority: String,
    pub path_and_query: String,
    pub namespace: TrackNamespace,
    pub mode: MoqSessionMode,
    pub auth: Option<ClientAuth>,
    pub moqt_cfg: MoqtEngineConfig,
}

/// Convert [`ClientAuth`] into an MOQT [`AuthToken`] (`token_type = 0`).
pub fn auth_token_from_client_auth(auth: &ClientAuth) -> AuthToken {
    match auth {
        ClientAuth::Bearer { token } => AuthToken::UseValue {
            token_type: 0,
            token_value: Bytes::copy_from_slice(token.as_bytes()),
        },
        ClientAuth::Basic { username, password }
        | ClientAuth::UsernamePassword { username, password } => AuthToken::UseValue {
            token_type: 0,
            token_value: Bytes::from(format!("{username}:{password}")),
        },
    }
}

/// Pure deterministic Sans-I/O Media over QUIC client session engine.
pub struct MoqClientEngine<T: WireTap = NoopTap> {
    ep: Endpoint,
    ch: ConnectionHandle,
    driver: QuicMoqConnectionDriver,
    local_addr: SocketAddr,
    remote_addr: SocketAddr,
    namespace: TrackNamespace,
    mode: MoqSessionMode,
    auth_token: Option<AuthToken>,

    ingest: MoqIngestEngine,
    egress: MoqEgressEngine,

    tap: T,
    tap_seq: TapSequencer,
    quic_handshake_emitted: bool,
    setup_completed: bool,
    closed_event_emitted: bool,

    // Pull & Fetch state
    catalog_req_id: Option<RequestId>,
    catalog_received: bool,
    selected_video_track_override: Option<String>,
    subscribed_media_tracks: HashMap<String, (RequestId, bool)>,
    last_emitted_video_cfg_key: Option<VideoTrackConfigKey>,
    last_emitted_audio_cfg_keys: HashMap<String, AudioTrackConfigKey>,
    active_fetch_req_id: Option<RequestId>,
    pending_fetch_objects: VecDeque<FetchedMoqObject>,
    collected_fetch_objects: Vec<FetchedMoqObject>,
    collected_fetch_frames: Vec<SequencedMediaFrame>,
    fetch_stream_finished: bool,
    fetch_completed_emitted: bool,

    // Push state
    pre_setup_egress_queue: VecDeque<MoqEgressEvent>,
    produced_tracks: HashSet<MoqStandardTrackKind>,
    publish_tracks: HashMap<MoqStandardTrackKind, PublishTrackState>,
    next_publish_alias: u64,
    publish_ns_accepted: bool,
    peer_subscribers: Vec<PeerTrackSubscription>,
    push_drain_requested: bool,
    push_subgroups_finished: bool,

    ep_transmits: VecDeque<(SocketAddr, Vec<u8>)>,
    resp_buf: Vec<u8>,
    pending_events: Vec<MoqClientEngineEvent>,
}

impl<T: WireTap> MoqClientEngine<T> {
    pub fn connect(
        now: Instant,
        quic_client_cfg: QuinnClientConfig,
        params: MoqClientEngineParams,
        tap: T,
    ) -> MoqClientResult<Self> {
        let mut ep = Endpoint::new(Arc::new(EndpointConfig::default()), None, true, None);
        let (ch, conn) = ep
            .connect(
                now,
                quic_client_cfg,
                params.remote_addr,
                &params.server_name,
            )
            .map_err(|e| {
                MoqClientError::Proto(moq_proto::errors::MoqProtoError::QuicConfig(format!(
                    "QUIC connect failed: {e}"
                )))
            })?;

        let auth_token = params.auth.as_ref().map(auth_token_from_client_auth);
        let driver = QuicMoqConnectionDriver::new_client(
            conn,
            params.authority,
            params.path_and_query,
            auth_token.clone(),
            T::ENABLED,
            params.moqt_cfg,
        );

        let mut engine = Self {
            ep,
            ch,
            driver,
            local_addr: params.local_addr,
            remote_addr: params.remote_addr,
            namespace: params.namespace,
            mode: params.mode,
            auth_token,
            ingest: MoqIngestEngine::new(),
            egress: MoqEgressEngine::new(4),
            tap,
            tap_seq: TapSequencer::new(),
            quic_handshake_emitted: false,
            setup_completed: false,
            closed_event_emitted: false,
            catalog_req_id: None,
            catalog_received: false,
            selected_video_track_override: None,
            subscribed_media_tracks: HashMap::new(),
            last_emitted_video_cfg_key: None,
            last_emitted_audio_cfg_keys: HashMap::new(),
            active_fetch_req_id: None,
            pending_fetch_objects: VecDeque::new(),
            collected_fetch_objects: Vec::new(),
            collected_fetch_frames: Vec::new(),
            fetch_stream_finished: false,
            fetch_completed_emitted: false,
            pre_setup_egress_queue: VecDeque::new(),
            produced_tracks: HashSet::new(),
            publish_tracks: HashMap::new(),
            next_publish_alias: 1,
            publish_ns_accepted: false,
            peer_subscribers: Vec::new(),
            push_drain_requested: false,
            push_subgroups_finished: false,
            ep_transmits: VecDeque::new(),
            resp_buf: Vec::with_capacity(4096),
            pending_events: Vec::new(),
        };

        engine.drive(now);
        Ok(engine)
    }

    pub fn tap(&self) -> &T {
        &self.tap
    }

    pub fn into_tap(self) -> T {
        self.tap
    }

    pub const fn is_setup_completed(&self) -> bool {
        self.setup_completed
    }

    pub fn underlay_kind(&self) -> Option<MoqUnderlayKind> {
        self.driver.underlay_kind()
    }

    pub fn negotiated_version(&self) -> Option<MoqtVersion> {
        self.driver.negotiated_version()
    }

    pub fn video_subscribe_request_id(&self) -> Option<RequestId> {
        self.subscribed_media_tracks
            .values()
            .find_map(|&(req_id, is_video)| is_video.then_some(req_id))
    }

    /// Feed an inbound UDP datagram received on `local_addr` from `remote`.
    pub fn handle_datagram(&mut self, now: Instant, remote: SocketAddr, data: BytesMut) {
        self.resp_buf.clear();
        match self.ep.handle(
            now,
            remote,
            Some(self.local_addr.ip()),
            None,
            data,
            &mut self.resp_buf,
        ) {
            Some(DatagramEvent::ConnectionEvent(ch, cev)) => {
                if ch == self.ch {
                    self.driver.handle_connection_event(cev);
                }
            }
            Some(DatagramEvent::Response(transmit)) => {
                self.ep_transmits.push_back((
                    transmit.destination,
                    self.resp_buf[..transmit.size].to_vec(),
                ));
            }
            Some(DatagramEvent::NewConnection(_)) | None => {}
        }
        self.drive(now);
    }

    /// Advance QUIC and MOQT timers at `now`.
    pub fn handle_timeout(&mut self, now: Instant) {
        self.driver.handle_timeout(now);
        self.drive(now);
    }

    /// Poll next outbound UDP datagram payload into `buf`, returning `(destination, size)`.
    pub fn poll_transmit(
        &mut self,
        now: Instant,
        buf: &mut Vec<u8>,
    ) -> Option<(SocketAddr, usize)> {
        if let Some((dst, raw)) = self.ep_transmits.pop_front() {
            buf.clear();
            buf.extend_from_slice(&raw);
            return Some((dst, raw.len()));
        }
        let Transmit {
            destination, size, ..
        } = self.driver.poll_transmit(now, 1, buf)?;
        Some((destination, size))
    }

    /// Drain all queued high-level client events.
    pub fn poll_events(&mut self) -> Vec<MoqClientEngineEvent> {
        std::mem::take(&mut self.pending_events)
    }

    /// Push a [`MediaFrame`] for outbound packaging and transmission (in `MoqSessionMode::Push`).
    pub fn push_frame(&mut self, now: Instant, frame: &MediaFrame) -> MoqClientResult<()> {
        let events = self.egress.push_frame(frame)?;
        for ev in &events {
            if let MoqEgressEvent::Object(obj) = ev {
                self.produced_tracks.insert(obj.track);
            }
        }
        if !self.setup_completed {
            self.pre_setup_egress_queue.extend(events);
            return Ok(());
        }
        for ev in events {
            self.dispatch_egress_event(now, ev);
        }
        self.drive(now);
        Ok(())
    }

    /// Request graceful push drain after the caller finishes feeding all [`MediaFrame`]s.
    pub fn begin_graceful_push_drain(&mut self, now: Instant) {
        self.push_drain_requested = true;
        self.drive(now);
    }

    /// Returns `true` once all pushed media tracks have been bound, closed with `FIN`, and ACKed by the server.
    pub fn is_push_drain_complete(&self) -> bool {
        if !self.push_drain_requested {
            return false;
        }
        if self.produced_tracks.is_empty() {
            return self.setup_completed && !self.driver.has_pending_outbound_data();
        }
        self.push_subgroups_finished && !self.driver.has_pending_outbound_data()
    }

    /// Request an immediate video keyframe (`REQUEST_UPDATE` with `NewGroupRequest(1)`) on active video subscriptions.
    pub fn request_keyframe(&mut self, now: Instant) -> bool {
        let video_reqs: Vec<RequestId> = self
            .subscribed_media_tracks
            .values()
            .filter_map(|&(req_id, is_video)| is_video.then_some(req_id))
            .collect();
        if video_reqs.is_empty() {
            return false;
        }
        let mut sent = false;
        if let Some(moqt) = self.driver.moqt_mut() {
            for req_id in video_reqs {
                if moqt.send_request_update(req_id, vec![MessageParameter::NewGroupRequest(1)]) {
                    sent = true;
                }
            }
        }
        if sent {
            self.drive(now);
        }
        sent
    }

    /// Switch active video track subscription to `target_track_name` (when multiple video renditions are declared in MSF catalog).
    pub fn select_video_track(&mut self, now: Instant, target_track_name: impl Into<String>) {
        let target = target_track_name.into();
        self.selected_video_track_override = Some(target.clone());
        if !self.setup_completed || !self.catalog_received {
            return;
        }
        let to_cancel: Vec<(String, RequestId)> = self
            .subscribed_media_tracks
            .iter()
            .filter(|&(name, &(_, is_video))| is_video && name != &target)
            .map(|(name, &(req_id, _))| (name.clone(), req_id))
            .collect();
        if let Some(moqt) = self.driver.moqt_mut() {
            for (name, req_id) in to_cancel {
                moqt.cancel_request(req_id);
                self.subscribed_media_tracks.remove(&name);
            }
        }
        self.reconcile_catalog_subscriptions();
        self.emit_selected_catalog_configs(now, None, false);
        self.drive(now);
    }

    /// Issue an in-session `FETCH` (`Standalone`, `RelativeJoining`, or `AbsoluteJoining`) during an active pull session.
    pub fn send_fetch(
        &mut self,
        now: Instant,
        mode: FetchMode,
        group_order: GroupOrder,
    ) -> Option<RequestId> {
        let params = self.auth_params();
        let req_id = self.driver.moqt_mut()?.send_fetch(
            mode,
            SubscriberPriority(128),
            group_order,
            params,
        )?;
        self.drive(now);
        Some(req_id)
    }

    /// Gracefully close the MOQT session and underlying QUIC connection.
    pub fn close(&mut self, now: Instant, reason: &str) {
        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.close_session(reason);
        } else {
            self.driver.close(now, 0, reason);
        }
        self.drive(now);
    }

    /// Advance all internal Sans-I/O state machines until quiescent and return the earliest timer deadline.
    pub fn drive(&mut self, now: Instant) -> Option<Instant> {
        let mut next_timeout;
        loop {
            let poll = self.driver.drive(now);
            next_timeout = poll.next_timeout;

            if T::ENABLED
                && !self.quic_handshake_emitted
                && let Some(kind) = self.driver.underlay_kind()
            {
                self.quic_handshake_emitted = true;
                self.tap.on_event(
                    now,
                    TapEvent::Handshake(TapHandshakeEvent::QuicEstablished {
                        underlay: kind.as_str(),
                        alpn: self.driver.alpn().to_owned(),
                        local_addr: self.local_addr,
                        remote_addr: self.remote_addr,
                    }),
                );
            }

            if T::ENABLED {
                for trace in poll.control_traces {
                    self.tap.on_event(
                        now,
                        TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                            direction: if trace.is_tx { TapDir::Tx } else { TapDir::Rx },
                            stream_id: trace.stream_id,
                            msg_kind: trace.msg_kind,
                            raw_bytes: trace.raw_bytes,
                        }),
                    );
                }
            }

            let mut needs_redrive = false;
            for ep_ev in poll.endpoint_events {
                if let Some(rev) = self.ep.handle_event(self.ch, ep_ev) {
                    self.driver.handle_connection_event(rev);
                    needs_redrive = true;
                }
            }

            if !poll.moqt_events.is_empty() {
                needs_redrive = true;
                for ev in poll.moqt_events {
                    self.process_moqt_event(now, ev);
                }
            }

            if self.check_and_advance_push_drain() {
                needs_redrive = true;
            }

            if poll.is_closed && !self.closed_event_emitted {
                self.closed_event_emitted = true;
                self.pending_events.push(MoqClientEngineEvent::Closed {
                    reason: poll
                        .close_reason
                        .unwrap_or_else(|| "connection closed".to_owned()),
                });
            }

            if !needs_redrive {
                break;
            }
        }
        next_timeout
    }

    fn auth_params(&self) -> Vec<MessageParameter> {
        match &self.auth_token {
            Some(tok) => vec![MessageParameter::AuthorizationToken(tok.clone())],
            None => Vec::new(),
        }
    }

    fn process_moqt_event(&mut self, now: Instant, ev: MoqtSessionEvent) {
        match ev {
            MoqtSessionEvent::SetupCompleted {
                version,
                peer_implementation,
                ..
            } => {
                self.setup_completed = true;
                let underlay = self
                    .driver
                    .underlay_kind()
                    .unwrap_or(MoqUnderlayKind::RawQuic);
                self.pending_events
                    .push(MoqClientEngineEvent::SetupCompleted {
                        underlay,
                        version,
                        peer_implementation,
                    });
                self.on_setup_completed(now);
            }
            MoqtSessionEvent::PublishNamespaceAccepted { .. } => {
                self.publish_ns_accepted = true;
                self.pending_events.push(MoqClientEngineEvent::PublishReady);
            }
            MoqtSessionEvent::PublishAccepted {
                track,
                track_alias,
                forward,
                group_order,
                ..
            } => {
                if let Some(kind) = MoqStandardTrackKind::from_track_name(&track.name) {
                    let queued = match self.publish_tracks.remove(&kind) {
                        Some(PublishTrackState::PendingAccept { queue }) => queue,
                        _ => VecDeque::new(),
                    };
                    self.publish_tracks.insert(
                        kind,
                        PublishTrackState::Accepted {
                            alias: track_alias,
                            forward,
                            group_order,
                        },
                    );
                    if forward {
                        for item in queued {
                            self.transmit_egress_event_to_alias(
                                now,
                                track_alias,
                                group_order,
                                &item,
                            );
                        }
                    }
                }
            }
            MoqtSessionEvent::SubscribeRequested { request, .. } => {
                self.on_peer_subscribe_requested(now, request);
            }
            MoqtSessionEvent::FetchRequested { request, .. } => {
                self.on_peer_fetch_requested(request);
            }
            MoqtSessionEvent::InboundObject {
                track,
                track_alias,
                group_id,
                subgroup_id,
                object_id,
                status,
                properties,
                payload,
                from_datagram,
            } => {
                self.on_inbound_object(
                    now,
                    track,
                    track_alias,
                    group_id,
                    subgroup_id,
                    object_id,
                    status,
                    properties,
                    payload,
                    from_datagram,
                );
            }
            MoqtSessionEvent::InboundFetchObject {
                request_id,
                track,
                group_id,
                subgroup_id,
                object_id,
                publisher_priority,
                status,
                properties,
                payload,
            } => {
                self.on_inbound_fetch_object(
                    now,
                    request_id,
                    track,
                    group_id,
                    subgroup_id,
                    object_id,
                    publisher_priority,
                    status,
                    properties,
                    payload,
                );
            }
            MoqtSessionEvent::FetchStreamFinished { request_id } => {
                if Some(request_id) == self.active_fetch_req_id {
                    self.fetch_stream_finished = true;
                    self.try_finalize_standalone_fetch(now);
                }
            }
            MoqtSessionEvent::SubscriberRequestedNewGroup { .. } => {
                self.pending_events
                    .push(MoqClientEngineEvent::KeyframeRequested);
            }
            MoqtSessionEvent::RequestCancelled { request_id } => {
                self.peer_subscribers.retain(|s| s.request_id != request_id);
            }
            MoqtSessionEvent::RequestRejected {
                request_id,
                error_code,
                reason,
            } => {
                self.pending_events
                    .push(MoqClientEngineEvent::RequestRejected {
                        request_id,
                        code: error_code,
                        reason,
                    });
            }
            MoqtSessionEvent::GoawayReceived {
                new_session_uri,
                timeout,
            } => {
                self.pending_events.push(MoqClientEngineEvent::Goaway {
                    new_session_uri,
                    timeout,
                });
            }
            MoqtSessionEvent::ServerSubscribeAccepted { .. }
            | MoqtSessionEvent::FetchAccepted { .. }
            | MoqtSessionEvent::PublishNamespaceRequested { .. }
            | MoqtSessionEvent::PublishRequested { .. } => {}
        }
    }

    fn on_setup_completed(&mut self, now: Instant) {
        let auth_params = self.auth_params();
        match self.mode.clone() {
            MoqSessionMode::PullSubscribe { .. } => {
                let cat_track =
                    FullTrackName::new(self.namespace.clone(), FullTrackName::CATALOG_TRACK_NAME);
                if let Some(moqt) = self.driver.moqt_mut() {
                    self.catalog_req_id = moqt.send_subscribe(
                        cat_track,
                        SubscriberPriority(0),
                        GroupOrder::Ascending,
                        SubscriptionFilter::LatestObject,
                        auth_params,
                    );
                }
            }
            MoqSessionMode::PullFetch {
                track_name,
                start,
                end,
                group_order,
            } => {
                let need_catalog = track_name != FullTrackName::CATALOG_TRACK_NAME;
                if need_catalog {
                    let cat_track = FullTrackName::new(
                        self.namespace.clone(),
                        FullTrackName::CATALOG_TRACK_NAME,
                    );
                    let cat_auth = auth_params.clone();
                    if let Some(moqt) = self.driver.moqt_mut() {
                        self.catalog_req_id = moqt.send_subscribe(
                            cat_track,
                            SubscriberPriority(0),
                            GroupOrder::Ascending,
                            SubscriptionFilter::LatestObject,
                            cat_auth,
                        );
                    }
                } else {
                    self.catalog_received = true;
                }

                let target_track = FullTrackName::new(self.namespace.clone(), track_name);
                if let Some(moqt) = self.driver.moqt_mut() {
                    self.active_fetch_req_id = moqt.send_fetch(
                        FetchMode::Standalone {
                            track: target_track,
                            start,
                            end,
                        },
                        SubscriberPriority(128),
                        group_order,
                        auth_params,
                    );
                }
            }
            MoqSessionMode::Push { publish_mode, .. } => {
                if publish_mode == MoqPublishMode::PublishNamespace {
                    let ns = self.namespace.clone();
                    if let Some(moqt) = self.driver.moqt_mut() {
                        let _ = moqt.send_publish_namespace(ns, auth_params);
                    }
                } else {
                    self.pending_events.push(MoqClientEngineEvent::PublishReady);
                }
                let pending: Vec<MoqEgressEvent> = self.pre_setup_egress_queue.drain(..).collect();
                for ev in pending {
                    self.dispatch_egress_event(now, ev);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_inbound_object(
        &mut self,
        now: Instant,
        track: FullTrackName,
        track_alias: TrackAlias,
        group_id: GroupId,
        subgroup_id: SubgroupId,
        object_id: ObjectId,
        status: ObjectStatus,
        properties: Vec<LocProperty>,
        payload: Bytes,
        from_datagram: bool,
    ) {
        let is_catalog = track.name == FullTrackName::CATALOG_TRACK_NAME;
        let unit_id = if T::ENABLED {
            if is_catalog && !payload.is_empty() {
                self.tap.on_event(
                    now,
                    TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                        namespace: self.namespace.to_string(),
                        raw_json: payload.clone(),
                    }),
                );
            }
            let id = self.tap_seq.next_unit_id();
            self.tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Rx,
                    kind: TapTransportKind::MoqObject {
                        track_alias: track_alias.0,
                        group_id: group_id.0,
                        subgroup_id: (!from_datagram).then_some(subgroup_id.0),
                        object_id: object_id.0,
                        status: status.to_wire() as u8,
                        loc_header: encode_loc_header_bytes(&properties),
                    },
                    payload: payload.clone(),
                },
            );
            Some(id)
        } else {
            None
        };

        match self
            .ingest
            .on_media_object(&track.name, group_id, object_id, &properties, payload)
        {
            Ok(frames) => {
                if is_catalog {
                    self.catalog_received = true;
                    let replayed_media = frames.into_iter().filter(|f| {
                        matches!(f, MediaFrame::Video { .. } | MediaFrame::Audio { .. })
                    });

                    if matches!(self.mode, MoqSessionMode::PullFetch { .. }) {
                        self.emit_selected_catalog_configs(now, unit_id, true);
                        for frame in replayed_media {
                            let seq = self.emit_sequenced_frame_item(now, frame, unit_id);
                            self.collected_fetch_frames.push(seq);
                        }
                        self.drain_buffered_fetch_objects(now);
                        self.try_finalize_standalone_fetch(now);
                    } else {
                        self.reconcile_catalog_subscriptions();
                        self.emit_selected_catalog_configs(now, unit_id, false);
                        for frame in replayed_media {
                            let seq = self.emit_sequenced_frame_item(now, frame, unit_id);
                            self.pending_events.push(MoqClientEngineEvent::Frame(seq));
                        }
                    }
                } else if matches!(self.mode, MoqSessionMode::PullFetch { .. }) {
                    for frame in frames {
                        let seq = self.emit_sequenced_frame_item(now, frame, unit_id);
                        self.collected_fetch_frames.push(seq);
                    }
                } else {
                    for frame in frames {
                        let seq = self.emit_sequenced_frame_item(now, frame, unit_id);
                        self.pending_events.push(MoqClientEngineEvent::Frame(seq));
                    }
                }
            }
            Err(e) => {
                tracing::warn!(%track, "failed to depackage inbound MoQ object: {e}");
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_inbound_fetch_object(
        &mut self,
        now: Instant,
        request_id: RequestId,
        track: Option<FullTrackName>,
        group_id: GroupId,
        subgroup_id: SubgroupId,
        object_id: ObjectId,
        publisher_priority: PublisherPriority,
        status: ObjectStatus,
        properties: Vec<LocProperty>,
        payload: Bytes,
    ) {
        let track_name = track
            .map(|t| t.name)
            .or_else(|| match &self.mode {
                MoqSessionMode::PullFetch { track_name, .. } => Some(track_name.clone()),
                _ => None,
            })
            .unwrap_or_else(|| FullTrackName::VIDEO_TRACK_NAME.to_owned());

        let fetched = FetchedMoqObject {
            track_name,
            group_id,
            subgroup_id,
            object_id,
            publisher_priority,
            status,
            properties,
            payload,
        };

        if Some(request_id) == self.active_fetch_req_id
            && matches!(self.mode, MoqSessionMode::PullFetch { .. })
        {
            self.pending_fetch_objects.push_back(fetched);
            if self.catalog_received {
                self.drain_buffered_fetch_objects(now);
            }
        } else {
            // In-session joining or standalone FETCH during PullSubscribe
            let unit_id = if T::ENABLED {
                let id = self.tap_seq.next_unit_id();
                self.tap.on_event(
                    now,
                    TapEvent::TransportUnit {
                        id,
                        direction: TapDir::Rx,
                        kind: TapTransportKind::MoqObject {
                            track_alias: request_id.0,
                            group_id: fetched.group_id.0,
                            subgroup_id: Some(fetched.subgroup_id.0),
                            object_id: fetched.object_id.0,
                            status: fetched.status.to_wire() as u8,
                            loc_header: encode_loc_header_bytes(&fetched.properties),
                        },
                        payload: fetched.payload.clone(),
                    },
                );
                Some(id)
            } else {
                None
            };
            if let Ok(frames) = self.ingest.on_media_object(
                &fetched.track_name,
                fetched.group_id,
                fetched.object_id,
                &fetched.properties,
                fetched.payload,
            ) {
                for frame in frames {
                    let seq = self.emit_sequenced_frame_item(now, frame, unit_id);
                    self.pending_events.push(MoqClientEngineEvent::Frame(seq));
                }
            }
        }
    }

    fn drain_buffered_fetch_objects(&mut self, now: Instant) {
        while let Some(fetched) = self.pending_fetch_objects.pop_front() {
            let unit_id = if T::ENABLED {
                if fetched.track_name == FullTrackName::CATALOG_TRACK_NAME
                    && !fetched.payload.is_empty()
                {
                    self.tap.on_event(
                        now,
                        TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                            namespace: self.namespace.to_string(),
                            raw_json: fetched.payload.clone(),
                        }),
                    );
                }
                let id = self.tap_seq.next_unit_id();
                self.tap.on_event(
                    now,
                    TapEvent::TransportUnit {
                        id,
                        direction: TapDir::Rx,
                        kind: TapTransportKind::MoqObject {
                            track_alias: 0,
                            group_id: fetched.group_id.0,
                            subgroup_id: Some(fetched.subgroup_id.0),
                            object_id: fetched.object_id.0,
                            status: fetched.status.to_wire() as u8,
                            loc_header: encode_loc_header_bytes(&fetched.properties),
                        },
                        payload: fetched.payload.clone(),
                    },
                );
                Some(id)
            } else {
                None
            };

            if let Ok(frames) = self.ingest.on_media_object(
                &fetched.track_name,
                fetched.group_id,
                fetched.object_id,
                &fetched.properties,
                fetched.payload.clone(),
            ) {
                for frame in frames {
                    let seq = self.emit_sequenced_frame_item(now, frame, unit_id);
                    self.collected_fetch_frames.push(seq);
                }
            }
            self.collected_fetch_objects.push(fetched);
        }
    }

    fn try_finalize_standalone_fetch(&mut self, now: Instant) {
        if self.fetch_completed_emitted || !self.fetch_stream_finished || !self.catalog_received {
            return;
        }
        self.drain_buffered_fetch_objects(now);
        self.fetch_completed_emitted = true;
        if let Some(cat_req) = self.catalog_req_id.take()
            && let Some(moqt) = self.driver.moqt_mut()
        {
            moqt.cancel_request(cat_req);
        }
        let batch = MoqFetchBatch {
            objects: std::mem::take(&mut self.collected_fetch_objects),
            frames: std::mem::take(&mut self.collected_fetch_frames),
        };
        self.pending_events
            .push(MoqClientEngineEvent::FetchCompleted(batch));
    }

    fn emit_selected_catalog_configs(
        &mut self,
        now: Instant,
        unit_id: Option<TapUnitId>,
        into_fetch_buf: bool,
    ) {
        let Some(cat) = self.ingest.catalog().cloned() else {
            return;
        };

        let selected_names: HashSet<String> = match &self.mode {
            MoqSessionMode::PullFetch { track_name, .. } => HashSet::from([track_name.clone()]),
            MoqSessionMode::PullSubscribe { .. } => {
                self.subscribed_media_tracks.keys().cloned().collect()
            }
            MoqSessionMode::Push { .. } => return,
        };
        if selected_names.is_empty() {
            return;
        }

        let mut meta = StreamMetadata::default();
        let mut has_meta = false;
        let mut cfg_frames = Vec::new();

        for track in &cat.tracks {
            if !selected_names.contains(&track.name) {
                continue;
            }
            let role = classify_msf_track_role(track);
            let codec_str = track.codec.as_ref().map(ToString::to_string);
            match role {
                MsfTrackRole::Video => {
                    let key = VideoTrackConfigKey {
                        track_name: track.name.clone(),
                        codec: codec_str,
                        init_data: track.init_data.clone(),
                        width: track.width,
                        height: track.height,
                    };
                    if self.last_emitted_video_cfg_key.as_ref() != Some(&key)
                        && let Ok(Some(vcfg)) = decode_video_config_from_track(track)
                    {
                        self.last_emitted_video_cfg_key = Some(key);
                        meta.video_codec = Some(VideoCodecCommon::from(&vcfg));
                        meta.width = track.width;
                        meta.height = track.height;
                        meta.frame_rate = track.framerate;
                        meta.video_data_rate = track.bitrate.map(|b| (b as f64) / 1000.0);
                        has_meta = true;
                        cfg_frames.push(MediaFrame::VideoConfig {
                            timestamp_nano: 0,
                            config: Box::new(vcfg),
                            layer_id: None,
                        });
                    }
                }
                MsfTrackRole::Audio => {
                    let key = AudioTrackConfigKey {
                        codec: codec_str,
                        init_data: track.init_data.clone(),
                        samplerate: track.samplerate,
                    };
                    if self.last_emitted_audio_cfg_keys.get(&track.name) != Some(&key)
                        && let Ok(Some((afmt, acfg))) = decode_audio_config_from_track(track)
                    {
                        self.last_emitted_audio_cfg_keys
                            .insert(track.name.clone(), key);
                        meta.audio_codec = Some((&acfg).into());
                        meta.audio_sample_rate = Some(afmt.sample_rate.as_hz());
                        meta.audio_sample_size = Some(afmt.sample_format.bit_depth());
                        meta.audio_channels = Some(afmt.channels.count());
                        meta.audio_data_rate = track.bitrate.map(|b| (b as f64) / 1000.0);
                        has_meta = true;
                        cfg_frames.push(MediaFrame::AudioConfig {
                            timestamp_nano: 0,
                            audio_format: afmt,
                            config: Box::new(acfg),
                        });
                    }
                }
                _ => {}
            }
        }

        if cfg_frames.is_empty() {
            return;
        }
        if has_meta {
            cfg_frames.insert(
                0,
                MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Box::new(meta),
                },
            );
        }

        for frame in cfg_frames {
            let seq = self.emit_sequenced_frame_item(now, frame, unit_id);
            if into_fetch_buf {
                self.collected_fetch_frames.push(seq);
            } else {
                self.pending_events.push(MoqClientEngineEvent::Frame(seq));
            }
        }
    }

    fn reconcile_catalog_subscriptions(&mut self) {
        let MoqSessionMode::PullSubscribe {
            want_video,
            want_audio,
            filter,
            group_order,
        } = self.mode.clone()
        else {
            return;
        };
        let Some(cat) = self.ingest.catalog().cloned() else {
            return;
        };

        let declared_names: HashSet<&str> = cat.tracks.iter().map(|t| t.name.as_str()).collect();
        let removed: Vec<(String, RequestId)> = self
            .subscribed_media_tracks
            .iter()
            .filter(|&(name, _)| !declared_names.contains(name.as_str()))
            .map(|(name, &(req_id, _))| (name.clone(), req_id))
            .collect();
        if let Some(moqt) = self.driver.moqt_mut() {
            for (name, req_id) in removed {
                moqt.cancel_request(req_id);
                self.subscribed_media_tracks.remove(&name);
            }
        }

        let auth_params = self.auth_params();
        let mut video_subscribed = self.subscribed_media_tracks.values().any(|&(_, is_v)| is_v);

        for track in &cat.tracks {
            if self.subscribed_media_tracks.contains_key(&track.name) {
                continue;
            }
            let role = classify_msf_track_role(track);
            match role {
                MsfTrackRole::Video => {
                    if !want_video {
                        continue;
                    }
                    if let Some(override_name) = &self.selected_video_track_override {
                        if &track.name != override_name {
                            continue;
                        }
                    } else if video_subscribed {
                        continue;
                    }
                    let full = FullTrackName::new(self.namespace.clone(), track.name.clone());
                    if let Some(moqt) = self.driver.moqt_mut()
                        && let Some(req_id) = moqt.send_subscribe(
                            full,
                            SubscriberPriority(128),
                            group_order,
                            filter,
                            auth_params.clone(),
                        )
                    {
                        self.subscribed_media_tracks
                            .insert(track.name.clone(), (req_id, true));
                        video_subscribed = true;
                    }
                }
                MsfTrackRole::Audio => {
                    if !want_audio {
                        continue;
                    }
                    let full = FullTrackName::new(self.namespace.clone(), track.name.clone());
                    if let Some(moqt) = self.driver.moqt_mut()
                        && let Some(req_id) = moqt.send_subscribe(
                            full,
                            SubscriberPriority(32),
                            group_order,
                            filter,
                            auth_params.clone(),
                        )
                    {
                        self.subscribed_media_tracks
                            .insert(track.name.clone(), (req_id, false));
                    }
                }
                _ => {}
            }
        }
    }

    fn dispatch_egress_event(&mut self, now: Instant, ev: MoqEgressEvent) {
        let MoqSessionMode::Push { publish_mode, .. } = self.mode else {
            return;
        };

        match publish_mode {
            MoqPublishMode::PublishTracks => {
                let track_kind = match &ev {
                    MoqEgressEvent::GroupEnded { track, .. } => *track,
                    MoqEgressEvent::Object(obj) => obj.track,
                };

                if let Some(state) = self.publish_tracks.get_mut(&track_kind) {
                    match state {
                        PublishTrackState::PendingAccept { queue } => {
                            queue.push_back(ev);
                        }
                        PublishTrackState::Accepted {
                            alias,
                            forward,
                            group_order,
                        } => {
                            if *forward {
                                let alias_val = *alias;
                                let order_val = *group_order;
                                self.transmit_egress_event_to_alias(now, alias_val, order_val, &ev);
                            }
                        }
                    }
                    return;
                }

                let alias = TrackAlias(self.next_publish_alias);
                self.next_publish_alias += 1;
                let full_track =
                    FullTrackName::new(self.namespace.clone(), track_kind.track_name());
                let largest = self.egress.largest_location(track_kind);
                let auth_params = self.auth_params();

                if let Some(moqt) = self.driver.moqt_mut() {
                    let _ = moqt.send_publish(
                        full_track,
                        alias,
                        GroupOrder::Ascending,
                        largest,
                        true,
                        auth_params,
                    );
                }

                let mut queue = VecDeque::with_capacity(8);
                queue.push_back(ev);
                self.publish_tracks
                    .insert(track_kind, PublishTrackState::PendingAccept { queue });
            }
            MoqPublishMode::PublishNamespace => {
                let subs: Vec<PeerTrackSubscription> = self.peer_subscribers.clone();
                for sub in subs {
                    let matches_track = match &ev {
                        MoqEgressEvent::GroupEnded { track, .. } => *track == sub.track_kind,
                        MoqEgressEvent::Object(obj) => obj.track == sub.track_kind,
                    };
                    if matches_track {
                        self.transmit_egress_event_to_alias(
                            now,
                            sub.track_alias,
                            sub.group_order,
                            &ev,
                        );
                    }
                }
            }
        }
    }

    fn on_peer_subscribe_requested(&mut self, now: Instant, req: SubscribeRequest) {
        let MoqSessionMode::Push {
            publish_mode: MoqPublishMode::PublishNamespace,
            ..
        } = self.mode
        else {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::NotSupported,
                    "endpoint is not publishing namespace",
                );
            }
            return;
        };

        if req.track.namespace != self.namespace {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::TrackDoesNotExist,
                    "namespace mismatch",
                );
            }
            return;
        }

        let Some(track_kind) = MoqStandardTrackKind::from_track_name(&req.track.name) else {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::TrackDoesNotExist,
                    "unknown track",
                );
            }
            return;
        };

        let group_order = req.group_order();
        let filter = req.filter();
        let Some(alias) = self.driver.moqt_mut().map(|moqt| {
            moqt.accept_subscribe(
                req.request_id,
                &req.track,
                track_kind.default_publisher_priority(),
            )
        }) else {
            return;
        };

        self.peer_subscribers.push(PeerTrackSubscription {
            request_id: req.request_id,
            track_kind,
            track_alias: alias,
            group_order,
        });

        match track_kind {
            MoqStandardTrackKind::Catalog => {
                if let Some(cat_obj) = self.egress.latest_catalog_object().cloned() {
                    self.transmit_packaged_object(now, alias, group_order, &cat_obj);
                }
            }
            MoqStandardTrackKind::Video | MoqStandardTrackKind::Audio => {
                if filter != SubscriptionFilter::NextGroupStart {
                    let bootstrap = self.egress.latest_cached_group(track_kind);
                    for obj in &bootstrap {
                        self.transmit_packaged_object(now, alias, group_order, obj);
                    }
                }
            }
        }
    }

    fn on_peer_fetch_requested(&mut self, req: FetchRequest) {
        let (track_kind, start, end) = match &req.mode {
            FetchMode::Standalone { track, start, end } => {
                let Some(kind) = MoqStandardTrackKind::from_track_name(&track.name) else {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_request(
                            req.request_id,
                            RequestErrorCode::TrackDoesNotExist,
                            "unknown track",
                        );
                    }
                    return;
                };
                (kind, *start, *end)
            }
            FetchMode::RelativeJoining {
                joining_request_id,
                joining_start_offset,
            } => {
                let Some(sub) = self
                    .peer_subscribers
                    .iter()
                    .find(|s| s.request_id == *joining_request_id)
                else {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_request(
                            req.request_id,
                            RequestErrorCode::InvalidJoiningRequestId,
                            "unknown joining_request_id",
                        );
                    }
                    return;
                };
                let largest = self
                    .egress
                    .largest_location(sub.track_kind)
                    .unwrap_or(Location::ZERO);
                let start_g = GroupId(largest.group.0.saturating_sub(*joining_start_offset));
                (
                    sub.track_kind,
                    Location {
                        group: start_g,
                        object: ObjectId(0),
                    },
                    largest,
                )
            }
            FetchMode::AbsoluteJoining {
                joining_request_id,
                joining_start_group,
            } => {
                let Some(sub) = self
                    .peer_subscribers
                    .iter()
                    .find(|s| s.request_id == *joining_request_id)
                else {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_request(
                            req.request_id,
                            RequestErrorCode::InvalidJoiningRequestId,
                            "unknown joining_request_id",
                        );
                    }
                    return;
                };
                let largest = self
                    .egress
                    .largest_location(sub.track_kind)
                    .unwrap_or(Location::ZERO);
                (
                    sub.track_kind,
                    Location {
                        group: *joining_start_group,
                        object: ObjectId(0),
                    },
                    largest,
                )
            }
        };

        let objs = self.egress.fetch_range(track_kind, start, end);
        let end_loc = objs.last().map_or(end, |o| Location {
            group: o.group_id,
            object: o.object_id,
        });
        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.fulfill_fetch(req.request_id, req.group_order, end_loc, &objs);
        }
    }

    fn transmit_egress_event_to_alias(
        &mut self,
        now: Instant,
        alias: TrackAlias,
        group_order: GroupOrder,
        ev: &MoqEgressEvent,
    ) {
        match ev {
            MoqEgressEvent::GroupEnded { group_id, .. } => {
                if let Some(moqt) = self.driver.moqt_mut() {
                    moqt.finish_subgroup(alias, *group_id);
                }
            }
            MoqEgressEvent::Object(obj) => {
                self.transmit_packaged_object(now, alias, group_order, obj);
            }
        }
    }

    fn transmit_packaged_object(
        &mut self,
        now: Instant,
        alias: TrackAlias,
        group_order: GroupOrder,
        obj: &PackagedMoqObject,
    ) {
        let use_datagram = matches!(
            self.mode,
            MoqSessionMode::Push {
                audio_over_datagram: true,
                ..
            }
        ) && obj.track == MoqStandardTrackKind::Audio;

        if T::ENABLED {
            if obj.track == MoqStandardTrackKind::Catalog {
                self.tap.on_event(
                    now,
                    TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                        namespace: self.namespace.to_string(),
                        raw_json: obj.payload.clone(),
                    }),
                );
            }
            let unit_id = self.tap_seq.next_unit_id();
            self.tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id: unit_id,
                    direction: TapDir::Tx,
                    kind: TapTransportKind::MoqObject {
                        track_alias: alias.0,
                        group_id: obj.group_id.0,
                        subgroup_id: (!use_datagram).then_some(0),
                        object_id: obj.object_id.0,
                        status: ObjectStatus::Normal.to_wire() as u8,
                        loc_header: encode_loc_header_bytes(&obj.properties),
                    },
                    payload: obj.payload.clone(),
                },
            );
            let frame_seq = self.tap_seq.next_frame_seq();
            self.tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq,
                    units: smallvec![unit_id],
                    missing_fragments: 0,
                    is_keyframe: obj.is_keyframe,
                }),
            );
        }

        if let Some(moqt) = self.driver.moqt_mut() {
            if use_datagram {
                moqt.send_datagram_object(alias, obj);
            } else {
                moqt.send_subgroup_object(alias, obj, group_order);
            }
        }
        // Reset finished flag if a new object opened a subgroup after drain started
        self.push_subgroups_finished = false;
    }

    fn check_and_advance_push_drain(&mut self) -> bool {
        if !self.push_drain_requested || !self.setup_completed || self.push_subgroups_finished {
            return false;
        }
        if !self.pre_setup_egress_queue.is_empty() {
            return false;
        }

        let MoqSessionMode::Push { publish_mode, .. } = self.mode else {
            return false;
        };

        let all_bound = match publish_mode {
            MoqPublishMode::PublishTracks => self.produced_tracks.iter().all(|tk| {
                matches!(
                    self.publish_tracks.get(tk),
                    Some(PublishTrackState::Accepted { .. })
                )
            }),
            MoqPublishMode::PublishNamespace => {
                self.publish_ns_accepted
                    && self
                        .produced_tracks
                        .iter()
                        .all(|tk| self.peer_subscribers.iter().any(|s| s.track_kind == *tk))
            }
        };

        if !all_bound {
            return false;
        }

        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.finish_all_subgroups();
        }
        self.push_subgroups_finished = true;
        true
    }

    fn emit_sequenced_frame_item(
        &mut self,
        now: Instant,
        frame: MediaFrame,
        unit_id: Option<client_utils::tap::TapUnitId>,
    ) -> SequencedMediaFrame {
        let frame_seq = self.tap_seq.next_frame_seq();
        if T::ENABLED
            && let Some(uid) = unit_id
        {
            let is_keyframe = frame.is_video_key_frame() || frame.is_sequence_header();
            self.tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq,
                    units: smallvec![uid],
                    missing_fragments: 0,
                    is_keyframe,
                }),
            );
        }
        SequencedMediaFrame {
            frame_seq,
            received_at: now,
            frame,
        }
    }
}

fn encode_loc_header_bytes(props: &[LocProperty]) -> Bytes {
    if props.is_empty() {
        return Bytes::new();
    }
    let mut buf = BytesMut::with_capacity(32);
    if LocProperty::encode_object_properties(props, &mut ByteWriter::new(&mut buf)).is_ok() {
        buf.freeze()
    } else {
        Bytes::new()
    }
}

fn classify_msf_track_role(track: &MsfTrack) -> MsfTrackRole {
    if let Some(role) = &track.role {
        return role.clone();
    }
    if let Some(codec) = &track.codec {
        if codec.is_video() {
            return MsfTrackRole::Video;
        }
        if matches!(
            codec,
            WebCodecsCodec::Opus
                | WebCodecsCodec::Mp4a { .. }
                | WebCodecsCodec::Flac
                | WebCodecsCodec::Pcm
        ) {
            return MsfTrackRole::Audio;
        }
    }
    if track.name.contains("video") {
        MsfTrackRole::Video
    } else if track.name.contains("audio") {
        MsfTrackRole::Audio
    } else {
        MsfTrackRole::Metadata
    }
}

/// Prevent unused import warning when `PublishRequest` is only matched via `MoqtSessionEvent`.
const _: fn(Option<PublishRequest>) = |_| {};

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use client_utils::tap::MemoryTap;
    use codec_common::{
        FrameType,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
            SampleFormat, SampleRate,
        },
        video::VideoConfig,
    };
    use codec_vp8::frame::Vp8FrameHeader;
    use moq_formats::primitives::{ALPN_H3, ALPN_MOQT};
    use moq_proto::tls::{MoqCertVerification, build_quic_client_config};
    use moq_server::{cert::build_quic_server_config, config::MoqServerConfig};

    use super::*;

    fn make_synthetic_vp8_keyframe() -> Bytes {
        // RFC 6386 3-byte uncompressed tag (keyframe=0, version=0, show_frame=1, part0_len=4)
        // + start code 0x9d 0x01 0x2a + width=64 (0x0040) + height=64 (0x0040) + dummy partition
        let raw = vec![
            0x90, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x00, 0x40, 0x00, 0x00, 0x11, 0x22, 0x33,
        ];
        assert!(Vp8FrameHeader::inspect(&raw).unwrap().is_keyframe());
        Bytes::from(raw)
    }

    #[test]
    fn test_sans_io_moq_client_engine_in_memory_dual_underlay_and_wire_tap() {
        for alpn in [ALPN_MOQT, ALPN_H3] {
            let srv_cfg_raw = MoqServerConfig::default();
            let (quic_server_cfg, cert_resolver) = build_quic_server_config(&srv_cfg_raw).unwrap();
            let pinned_hashes = cert_resolver.hashes_handle().current_sha256_hashes();

            let quic_client_cfg = build_quic_client_config(
                &[alpn.to_vec()],
                MoqCertVerification::PinnedSha256Hex(pinned_hashes),
                Duration::from_secs(10),
                None,
            )
            .unwrap();

            let mut srv_ep = Endpoint::new(
                Arc::new(EndpointConfig::default()),
                Some(Arc::new(quic_server_cfg)),
                true,
                None,
            );
            let mut srv_conn_slot: Option<(ConnectionHandle, QuicMoqConnectionDriver)> = None;

            let cli_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51000);
            let srv_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4443);
            let ns = TrackNamespace::from_yams_stream("live", "sans_io");
            let now = Instant::now();

            let tap = MemoryTap::new();
            let mut cli = MoqClientEngine::connect(
                now,
                quic_client_cfg,
                MoqClientEngineParams {
                    local_addr: cli_addr,
                    remote_addr: srv_addr,
                    server_name: "localhost".to_owned(),
                    authority: "localhost:4443".to_owned(),
                    path_and_query: "/moq/live/sans_io".to_owned(),
                    namespace: ns.clone(),
                    mode: MoqSessionMode::PullSubscribe {
                        want_video: true,
                        want_audio: true,
                        filter: SubscriptionFilter::LatestObject,
                        group_order: GroupOrder::Ascending,
                    },
                    auth: None,
                    moqt_cfg: MoqtEngineConfig::default(),
                },
                tap.clone(),
            )
            .unwrap();

            let mut srv_egress = MoqEgressEngine::new(2);
            let _ = srv_egress
                .push_frame(&MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(VideoConfig::Vp8(Default::default())),
                    layer_id: None,
                })
                .unwrap();
            let _ = srv_egress
                .push_frame(&MediaFrame::AudioConfig {
                    timestamp_nano: 0,
                    audio_format: AudioFormat {
                        sample_rate: SampleRate::Hz48000,
                        sample_format: SampleFormat::S16,
                        channels: ChannelLayout::Stereo,
                    },
                    config: Box::new(AudioConfig::Opus(OpusConfig::default())),
                })
                .unwrap();
            let _ = srv_egress
                .push_frame(&MediaFrame::Video {
                    frame_info: codec_common::video::VideoFrameInfo::new(
                        codec_common::video::VideoCodecCommon::VP8,
                        FrameType::KeyFrame,
                        codec_common::MediaFrameTimestamp::with_timestamp_nano(0),
                    ),
                    payload: codec_common::video::VideoFrameUnit::Vp8 {
                        frame: make_synthetic_vp8_keyframe(),
                    },
                })
                .unwrap();
            let _ = srv_egress
                .push_frame(&MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        20_000_000,
                    ),
                    payload: Bytes::from_static(b"opus-sans-io"),
                })
                .unwrap();

            let mut tx_buf = Vec::with_capacity(65536);
            let mut srv_resp_buf = Vec::with_capacity(4096);
            let mut received_frames = Vec::new();

            for _ in 0..40 {
                let mut progressed = false;

                while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
                    progressed = true;
                    let pkt = BytesMut::from(&tx_buf[..size]);
                    srv_resp_buf.clear();
                    match srv_ep.handle(
                        now,
                        cli_addr,
                        Some(srv_addr.ip()),
                        None,
                        pkt,
                        &mut srv_resp_buf,
                    ) {
                        Some(DatagramEvent::NewConnection(incoming)) => {
                            let (ch, conn) = srv_ep
                                .accept(incoming, now, &mut srv_resp_buf, None)
                                .unwrap();
                            srv_conn_slot = Some((
                                ch,
                                QuicMoqConnectionDriver::new(
                                    conn,
                                    "/moq",
                                    MoqtEngineConfig::default(),
                                ),
                            ));
                        }
                        Some(DatagramEvent::ConnectionEvent(_, cev)) => {
                            if let Some((_, drv)) = &mut srv_conn_slot {
                                drv.handle_connection_event(cev);
                            }
                        }
                        _ => {}
                    }
                }

                if let Some((srv_ch, srv_drv)) = &mut srv_conn_slot {
                    let poll = srv_drv.drive(now);
                    for ep_ev in poll.endpoint_events {
                        if let Some(rev) = srv_ep.handle_event(*srv_ch, ep_ev) {
                            srv_drv.handle_connection_event(rev);
                        }
                    }
                    for ev in poll.moqt_events {
                        if let MoqtSessionEvent::SubscribeRequested { request, .. } = ev
                            && let Some(kind) =
                                MoqStandardTrackKind::from_track_name(&request.track.name)
                            && let Some(moqt) = srv_drv.moqt_mut()
                        {
                            let alias = moqt.accept_subscribe(
                                request.request_id,
                                &request.track,
                                kind.default_publisher_priority(),
                            );
                            for obj in srv_egress.latest_cached_group(kind) {
                                moqt.send_subgroup_object(alias, &obj, GroupOrder::Ascending);
                            }
                        }
                    }
                    let _ = srv_drv.drive(now);

                    while let Some(tx) = srv_drv.poll_transmit(now, 1, &mut tx_buf) {
                        progressed = true;
                        cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
                    }
                }

                for ev in cli.poll_events() {
                    if let MoqClientEngineEvent::Frame(f) = ev {
                        received_frames.push(f);
                    }
                }

                if !progressed {
                    break;
                }
            }

            assert!(
                received_frames
                    .iter()
                    .any(|f| matches!(f.frame, MediaFrame::Video { .. })),
                "missing VP8 video frame over ALPN {:?}",
                std::str::from_utf8(alpn)
            );
            assert!(
                received_frames
                    .iter()
                    .any(|f| matches!(f.frame, MediaFrame::Audio { .. })),
                "missing Opus audio frame over ALPN {:?}",
                std::str::from_utf8(alpn)
            );

            let tap_events = tap.snapshot();
            assert!(tap_events.iter().any(|(_, e)| matches!(
                e,
                TapEvent::Handshake(TapHandshakeEvent::QuicEstablished { .. })
            )));
            assert!(tap_events.iter().any(|(_, e)| matches!(
                e,
                TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                    msg_kind: "SETUP",
                    ..
                })
            )));
            assert!(tap_events.iter().any(|(_, e)| matches!(
                e,
                TapEvent::Signaling(TapSignalingEvent::MsfCatalog { .. })
            )));
            assert!(tap_events.iter().any(|(_, e)| matches!(
                e,
                TapEvent::TransportUnit {
                    kind: TapTransportKind::MoqObject { .. },
                    ..
                }
            )));
            assert!(
                tap_events
                    .iter()
                    .any(|(_, e)| matches!(e, TapEvent::Qos(TapQosEvent::FrameLineage { .. })))
            );
        }
    }

    #[test]
    fn test_multirate_catalog_emits_selected_video_config_and_reemits_on_switch() {
        use codec_h264::{
            avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
            nalu::NalUnit,
            pps::Pps,
            sps::{Sps, chroma_format_idc::ChromaFormatIdc},
        };
        use moq_formats::msf::{MSF_CATALOG_VERSION, MsfCatalog, MsfCatalogDocument, MsfPackaging};
        use wire_codec::{WireDecode as _, WireEncode as _};

        // Baseline 320x192 H.264 SPS & PPS
        let sps = NalUnit::decode_from_bytes(Bytes::from_static(&[
            0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x41, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
            0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
        ]))
        .unwrap();
        let pps = NalUnit::decode_from_bytes(Bytes::from_static(&[0x68, 0xCB, 0x83, 0xCB, 0x20]))
            .unwrap();
        let parsed_sps = Sps::try_from(&sps).unwrap();
        let parsed_pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
        let avcc = AvcDecoderConfigurationRecord::from((&parsed_sps, &parsed_pps));
        let avcc_bytes = avcc.encode_to_bytes().unwrap();

        let catalog = MsfCatalog {
            version: MSF_CATALOG_VERSION,
            generated_at: None,
            is_complete: Some(true),
            tracks: vec![
                MsfTrack {
                    namespace: None,
                    name: "video_low".to_owned(),
                    packaging: MsfPackaging::Loc,
                    role: Some(MsfTrackRole::Video),
                    is_live: true,
                    stream_mapping: None,
                    codec: Some(WebCodecsCodec::Avc1 {
                        profile_idc: 0x42,
                        constraint_flags: 0xC0,
                        level_idc: 0x1E,
                    }),
                    width: Some(320),
                    height: Some(192),
                    framerate: Some(30.0),
                    bitrate: Some(400_000),
                    timescale: Some(1_000_000),
                    samplerate: None,
                    channel_config: None,
                    init_data: None,
                    render_group: Some(1),
                    alt_group: None,
                    depends: Vec::new(),
                }
                .with_init_data_bytes(&avcc_bytes),
                MsfTrack {
                    namespace: None,
                    name: "video_high".to_owned(),
                    packaging: MsfPackaging::Loc,
                    role: Some(MsfTrackRole::Video),
                    is_live: true,
                    stream_mapping: None,
                    codec: Some("vp09.00.31.08".parse().unwrap()),
                    width: Some(1280),
                    height: Some(720),
                    framerate: Some(60.0),
                    bitrate: Some(2_500_000),
                    timescale: Some(1_000_000),
                    samplerate: None,
                    channel_config: None,
                    init_data: None,
                    render_group: Some(1),
                    alt_group: None,
                    depends: Vec::new(),
                },
            ],
        };
        let cat_json = Bytes::from(MsfCatalogDocument::Snapshot(catalog).to_json_vec().unwrap());

        let srv_cfg_raw = MoqServerConfig::default();
        let (quic_server_cfg, cert_resolver) = build_quic_server_config(&srv_cfg_raw).unwrap();
        let pinned_hashes = cert_resolver.hashes_handle().current_sha256_hashes();
        let quic_client_cfg = build_quic_client_config(
            &[ALPN_MOQT.to_vec()],
            MoqCertVerification::PinnedSha256Hex(pinned_hashes),
            Duration::from_secs(10),
            None,
        )
        .unwrap();

        let mut srv_ep = Endpoint::new(
            Arc::new(EndpointConfig::default()),
            Some(Arc::new(quic_server_cfg)),
            true,
            None,
        );
        let mut srv_conn_slot: Option<(ConnectionHandle, QuicMoqConnectionDriver)> = None;

        let cli_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51010);
        let srv_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4443);
        let ns = TrackNamespace::from_yams_stream("live", "multirate");
        let now = Instant::now();

        let mut cli = MoqClientEngine::connect(
            now,
            quic_client_cfg,
            MoqClientEngineParams {
                local_addr: cli_addr,
                remote_addr: srv_addr,
                server_name: "localhost".to_owned(),
                authority: "localhost:4443".to_owned(),
                path_and_query: "/moq/live/multirate".to_owned(),
                namespace: ns,
                mode: MoqSessionMode::PullSubscribe {
                    want_video: true,
                    want_audio: false,
                    filter: SubscriptionFilter::LatestObject,
                    group_order: GroupOrder::Ascending,
                },
                auth: None,
                moqt_cfg: MoqtEngineConfig::default(),
            },
            NoopTap,
        )
        .unwrap();

        // AVCC length-prefixed IDR NALU WITHOUT inline LocProperty::VideoConfig
        let idr_nal = [0x65u8, 0x88, 0x84, 0x00, 0x10];
        let mut avcc_idr = Vec::with_capacity(4 + idr_nal.len());
        avcc_idr.extend_from_slice(&(idr_nal.len() as u32).to_be_bytes());
        avcc_idr.extend_from_slice(&idr_nal);

        let cat_obj = PackagedMoqObject {
            track: MoqStandardTrackKind::Catalog,
            group_id: GroupId(0),
            object_id: ObjectId(0),
            publisher_priority: PublisherPriority(0),
            properties: Vec::new(),
            payload: cat_json,
            is_keyframe: true,
        };
        let low_idr_obj = PackagedMoqObject {
            track: MoqStandardTrackKind::Video,
            group_id: GroupId(0),
            object_id: ObjectId(0),
            publisher_priority: PublisherPriority(96),
            properties: vec![
                LocProperty::Timestamp(0),
                LocProperty::VideoFrameMarking(moq_formats::loc::VideoFrameMarking::keyframe()),
            ],
            payload: Bytes::from(avcc_idr),
            is_keyframe: true,
        };

        let mut tx_buf = Vec::with_capacity(65536);
        let mut srv_resp_buf = Vec::with_capacity(4096);
        let mut initial_frames = Vec::new();
        let mut pump = |cli: &mut MoqClientEngine<NoopTap>,
                        srv_conn_slot: &mut Option<(ConnectionHandle, QuicMoqConnectionDriver)>,
                        out_frames: &mut Vec<MediaFrame>| {
            for _ in 0..25 {
                let mut progressed = false;
                while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
                    progressed = true;
                    let pkt = BytesMut::from(&tx_buf[..size]);
                    srv_resp_buf.clear();
                    match srv_ep.handle(
                        now,
                        cli_addr,
                        Some(srv_addr.ip()),
                        None,
                        pkt,
                        &mut srv_resp_buf,
                    ) {
                        Some(DatagramEvent::NewConnection(incoming)) => {
                            let (ch, conn) = srv_ep
                                .accept(incoming, now, &mut srv_resp_buf, None)
                                .unwrap();
                            *srv_conn_slot = Some((
                                ch,
                                QuicMoqConnectionDriver::new(
                                    conn,
                                    "/moq",
                                    MoqtEngineConfig::default(),
                                ),
                            ));
                        }
                        Some(DatagramEvent::ConnectionEvent(_, cev)) => {
                            if let Some((_, drv)) = srv_conn_slot {
                                drv.handle_connection_event(cev);
                            }
                        }
                        _ => {}
                    }
                }
                if let Some((srv_ch, srv_drv)) = srv_conn_slot {
                    let poll = srv_drv.drive(now);
                    for ep_ev in poll.endpoint_events {
                        if let Some(rev) = srv_ep.handle_event(*srv_ch, ep_ev) {
                            srv_drv.handle_connection_event(rev);
                        }
                    }
                    for ev in poll.moqt_events {
                        if let MoqtSessionEvent::SubscribeRequested { request, .. } = ev
                            && let Some(moqt) = srv_drv.moqt_mut()
                        {
                            let alias = moqt.accept_subscribe(
                                request.request_id,
                                &request.track,
                                PublisherPriority(0),
                            );
                            if request.track.name == FullTrackName::CATALOG_TRACK_NAME {
                                moqt.send_subgroup_object(alias, &cat_obj, GroupOrder::Ascending);
                            } else if request.track.name == "video_low" {
                                moqt.send_subgroup_object(
                                    alias,
                                    &low_idr_obj,
                                    GroupOrder::Ascending,
                                );
                            }
                        }
                    }
                    let _ = srv_drv.drive(now);
                    while let Some(tx) = srv_drv.poll_transmit(now, 1, &mut tx_buf) {
                        progressed = true;
                        cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
                    }
                }
                for ev in cli.poll_events() {
                    if let MoqClientEngineEvent::Frame(sf) = ev {
                        out_frames.push(sf.frame);
                    }
                }
                if !progressed {
                    break;
                }
            }
        };

        pump(&mut cli, &mut srv_conn_slot, &mut initial_frames);

        // Must emit ONLY `video_low`'s H264 config (NEVER `video_high`'s VP9 config!)
        let vcfgs: Vec<&VideoConfig> = initial_frames
            .iter()
            .filter_map(|f| match f {
                MediaFrame::VideoConfig { config, .. } => Some(config.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(
            vcfgs.len(),
            1,
            "expected exactly 1 VideoConfig for selected rendition"
        );
        assert!(matches!(vcfgs[0], VideoConfig::H264(_)));
        assert!(!initial_frames.iter().any(|f| matches!(
            f,
            MediaFrame::VideoConfig { config, .. } if matches!(config.as_ref(), VideoConfig::Vp9(_))
        )));
        assert!(initial_frames.iter().any(|f| matches!(
            f,
            MediaFrame::Video { frame_info, .. } if frame_info.codec_id == VideoCodecCommon::AVC
        )));

        // Switching to `video_high` must cancel `video_low`, subscribe `video_high`, and immediately emit VP9 config!
        let mut switch_frames = Vec::new();
        cli.select_video_track(now, "video_high");
        for ev in cli.poll_events() {
            if let MoqClientEngineEvent::Frame(sf) = ev {
                switch_frames.push(sf.frame);
            }
        }
        assert!(switch_frames.iter().any(|f| matches!(
            f,
            MediaFrame::VideoConfig { config, .. }
                if matches!(config.as_ref(), VideoConfig::Vp9(c) if c.width == Some(1280) && c.height == Some(720))
        )));
    }
}
