//! Pure deterministic Sans-I/O Media over QUIC client engine (`MoqClientEngine<T>`).
//!
//! Couples `quinn_proto::Endpoint` + [`QuicMoqConnectionDriver`] + [`MoqIngestEngine`] +
//! [`moq_adapter::egress::MoqEgressEngine`] + monomorphized [`WireTap`] without touching sockets, async runtimes, or wall clocks.

mod catalog;
mod egress;
mod fetch;

use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{
        NoopTap, TapDir, TapEvent, TapHandshakeEvent, TapQosEvent, TapSequencer, TapSignalingEvent,
        TapTransportKind, TapUnitId, WireTap,
    },
};
use media_core::MediaFrame;
use moq_adapter::ingest::MoqIngestEngine;
use moq_formats::{
    loc::LocProperty,
    primitives::{
        FullTrackName, GroupId, Location, MoqtVersion, ObjectId, PublisherPriority, RequestId,
        SubgroupId, TrackAlias, TrackNamespace,
    },
    transport::{
        data_streams::ObjectStatus,
        error_codes::{RequestErrorCode, StreamResetErrorCode},
        params::{AuthToken, GroupOrder, MessageParameter, SubscriptionFilter},
    },
};
use moq_proto::{
    connection_driver::{ConnectionClose, QuicMoqConnectionDriver},
    errors::MoqProtoError,
    moqt_engine::{MoqtEngineConfig, MoqtSessionEvent},
    underlay_engine::MoqUnderlayKind,
};
use quinn_proto::{
    ClientConfig as QuinnClientConfig, ConnectionHandle, DatagramEvent, Endpoint, EndpointConfig,
    Transmit,
};
use smallvec::smallvec;
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::ByteWriter;
use yams_diagnostics::{ResultExt, frame, reason};

use self::{catalog::CatalogSelection, egress::Publisher, fetch::Fetches};
use crate::errors::{MoqClientError, MoqClientResult};
pub use crate::errors::{ObjectFailure, PublishFailure};
pub(crate) use egress::PublishDrain;

const MAX_PENDING_ACCEPT_EVENTS: usize = 1024;
const MAX_PENDING_ACCEPT_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_PENDING_FETCHES: usize = 32;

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

/// Initial history requested alongside a live subscription. The request ID
/// is bound only after the server acknowledges the selected media track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoiningFetch {
    Relative { start_offset: u64 },
    Absolute { start_group: GroupId },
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
    /// Contiguous prefix ending before the first undecodable object.
    pub frame_prefix: Vec<SequencedMediaFrame>,
    /// Inspect after consuming the prefix. All raw objects remain available.
    pub decode_result: Result<(), Arc<ObjectFailure>>,
    /// Measured UDP/QUIC wire datagram bytes received on the session socket during this fetch
    /// (includes QUIC/WebTransport handshake, MSF catalog/control streams, and fetched objects).
    pub bytes_received: u64,
    /// Measured UDP/QUIC wire datagram bytes transmitted on the session socket during this fetch
    /// (includes QUIC/WebTransport handshake, `FETCH` requests, ACKs, and `CONNECTION_CLOSE`).
    pub bytes_sent: u64,
}

/// High-level events emitted by [`MoqClientEngine`].
#[derive(Debug, Clone)]
pub enum MoqClientEngineEvent {
    SetupCompleted {
        underlay: MoqUnderlayKind,
        version: MoqtVersion,
    },
    /// The selected video subscription was accepted or withdrawn.
    VideoTrack {
        active: bool,
    },
    /// Ordered receivers must stop at the gap. Live receivers may recover.
    MediaInterrupted {
        code: StreamResetErrorCode,
        needs_video_keyframe: bool,
    },
    /// Ordered consumers stop after the accepted prefix. Live consumers
    /// can recover from a media gap at a new independent boundary.
    ObjectRejected {
        error: Arc<ObjectFailure>,
        needs_video_keyframe: bool,
    },
    Frame(SequencedMediaFrame),
    FetchCompleted(MoqFetchBatch),
    PublishReady,
    KeyframeRequested,
    Goaway {
        timeout: Option<Duration>,
    },
    RequestRejected {
        request_id: RequestId,
        code: RequestErrorCode,
    },
    ProtocolError(Arc<moq_proto::errors::MoqProtoError>),
    PublishFailed(PublishFailure),
    Closed(ConnectionClose),
}

#[derive(Clone)]
pub struct MoqClientEngineParams {
    pub local_addr: SocketAddr,
    pub remote_addr: SocketAddr,
    pub server_name: String,
    pub authority: String,
    pub transport_path: String,
    pub namespace: TrackNamespace,
    pub mode: MoqSessionMode,
    pub auth: Option<AuthToken>,
    pub moqt_cfg: MoqtEngineConfig,
}

impl std::fmt::Debug for MoqClientEngineParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mode = match self.mode {
            MoqSessionMode::PullSubscribe { .. } => "subscribe",
            MoqSessionMode::PullFetch { .. } => "fetch",
            MoqSessionMode::Push { .. } => "push",
        };
        f.debug_struct("MoqClientEngineParams")
            .field("remote_addr", &self.remote_addr)
            .field("mode", &mode)
            .field("namespace_segments", &self.namespace.0.len())
            .finish_non_exhaustive()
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
    catalog: CatalogSelection,
    fetches: Fetches,
    joining_fetch: Option<JoiningFetch>,
    publisher: Publisher,

    tap: T,
    tap_seq: TapSequencer,
    quic_handshake_emitted: bool,
    setup_completed: bool,
    subscribe_setup_completed: bool,
    publish_setup_completed: bool,
    fetch_setup_completed: bool,
    protocol_failure: Option<&'static str>,
    close_reason: Option<ConnectionClose>,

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
        if let Some(token) = &params.auth
            && !matches!(token, AuthToken::UseValue { token_type, token_value } if !token_value.is_empty() && *token_type <= wire_codec::QUIC_VARINT_MAX)
        {
            return Err(MoqClientError::InvalidCredential);
        }
        if params.transport_path.contains(['?', '#']) {
            return Err(MoqClientError::InvalidUrl("invalid transport route"));
        }
        let mut ep = Endpoint::new(Arc::new(EndpointConfig::default()), None, true, None);
        let (ch, conn) = ep
            .connect(
                now,
                quic_client_cfg,
                params.remote_addr,
                &params.server_name,
            )
            .ctx(moq_proto::errors::MoqProtoError::Connect, |_| {
                frame!(
                    "moq.quic.connect",
                    ipv6 = params.remote_addr.is_ipv6(),
                    port = params.remote_addr.port()
                )
                .with_reason(reason!("moq.connect"))
            })?;

        let setup_timeout = params.moqt_cfg.setup_timeout;
        let catalog = CatalogSelection::new(setup_timeout);
        let fetches = Fetches::new(setup_timeout);
        let driver = QuicMoqConnectionDriver::new_client(
            now,
            conn,
            params.authority,
            params.transport_path,
            None,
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
            auth_token: params.auth,
            ingest: MoqIngestEngine::new(),
            catalog,
            fetches,
            joining_fetch: None,
            publisher: Publisher::new(),
            tap,
            tap_seq: TapSequencer::new(),
            quic_handshake_emitted: false,
            setup_completed: false,
            subscribe_setup_completed: false,
            publish_setup_completed: false,
            fetch_setup_completed: false,
            protocol_failure: None,
            close_reason: None,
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

    pub const fn is_subscribe_setup_completed(&self) -> bool {
        self.subscribe_setup_completed
    }

    /// Each mode remains in setup until initial protocol admission completes.
    /// A terminal event already queued for the driver wins.
    pub(crate) fn pending_setup(&self) -> Option<&MoqSessionMode> {
        let ready = match self.mode {
            MoqSessionMode::PullSubscribe { .. } => self.is_subscribe_setup_completed(),
            MoqSessionMode::Push { .. } => self.publish_setup_completed,
            MoqSessionMode::PullFetch { .. } => self.fetch_setup_completed,
        };
        (!ready
            && self.close_reason.is_none()
            && self.protocol_failure.is_none()
            && !self.publisher.has_failure())
        .then_some(&self.mode)
    }

    pub const fn protocol_failure(&self) -> Option<&'static str> {
        self.protocol_failure
    }

    /// Returns `true` only when `ConnectionClose::UpstreamEnded` represents a clean, fully
    /// negotiated end-of-stream (`SETUP` completed, MSF catalog received, and no local
    /// `SUBSCRIBE`/`FETCH` request or inbound data stream is still unfinished).
    pub fn can_accept_clean_upstream_eof(&self) -> bool {
        self.subscribe_setup_completed
            && self
                .close_reason
                .is_none_or(|reason| reason == ConnectionClose::UpstreamEnded)
            && self.protocol_failure.is_none()
            && self.ingest.catalog().is_some()
            && !self.catalog.has_missing_selection()
            && !self.catalog.interrupted()
            && self.joining_fetch.is_none()
            && !self.fetches.pending()
            && self
                .driver
                .moqt()
                .is_some_and(|moqt| !moqt.is_closed() && !moqt.has_unsettled_pull_streams())
    }

    pub(super) fn fail_protocol(&mut self, reason: &'static str) {
        self.fail_protocol_error(MoqProtoError::Protocol(reason));
    }

    fn fail_protocol_error(&mut self, error: MoqProtoError) {
        if self.protocol_failure.is_none() {
            self.protocol_failure = Some(match &error {
                MoqProtoError::Protocol(reason) => *reason,
                MoqProtoError::RequestUnavailable => "request credit unavailable",
                MoqProtoError::EncodeRequest(_) => "request encoding failed",
                MoqProtoError::Decode(_) | MoqProtoError::ConnectRejected(_) => {
                    "transport framing failed"
                }
                _ => "MOQT protocol failure",
            });
            self.pending_events
                .push(MoqClientEngineEvent::ProtocolError(Arc::new(error)));
        }
    }

    fn pull_deadline(&self) -> Option<(Instant, &'static str)> {
        if self.close_reason.is_some() || self.protocol_failure.is_some() {
            return None;
        }
        self.catalog
            .deadline()
            .map(|at| (at, "SUBSCRIBE response timeout"))
            .into_iter()
            .chain(
                self.fetches
                    .deadline()
                    .map(|at| (at, "FETCH response timeout")),
            )
            .min_by_key(|&(at, _)| at)
    }

    fn next_deadline(&self, transport: Option<Instant>) -> Option<Instant> {
        transport
            .into_iter()
            .chain(self.publisher.handoff_deadline())
            .chain(self.pull_deadline().map(|(at, _)| at))
            .min()
    }

    /// Settle the earliest due operation before any packet or control can
    /// replace its request, refresh it with progress, or claim a clean EOF.
    fn check_pull_deadlines(&mut self, now: Instant) -> bool {
        if let Some((deadline, reason)) = self.pull_deadline()
            && now >= deadline
        {
            self.cancel_all_fetches();
            if let Some(moqt) = self.driver.moqt_mut() {
                self.catalog.cancel(moqt);
            }
            self.fail_protocol(reason);
        }
        self.close_reason.is_none() && self.protocol_failure.is_none()
    }

    pub fn underlay_kind(&self) -> Option<MoqUnderlayKind> {
        self.driver.underlay_kind()
    }

    pub fn negotiated_version(&self) -> Option<MoqtVersion> {
        self.driver.negotiated_version()
    }

    pub fn video_subscribe_request_id(&self) -> Option<RequestId> {
        self.catalog.video_requests().next()
    }

    /// Feed an inbound UDP datagram received on `local_addr` from `remote`.
    pub fn handle_datagram(&mut self, now: Instant, remote: SocketAddr, data: BytesMut) {
        if !self.check_pull_deadlines(now) {
            return;
        }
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
                    self.driver.handle_connection_event(now, cev);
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
        if self.check_pull_deadlines(now) {
            self.driver.handle_timeout(now);
        }
        self.drive(now);
    }

    /// Poll next outbound UDP datagram payload into `buf`, returning `(destination, size)`.
    pub fn poll_transmit(
        &mut self,
        now: Instant,
        buf: &mut Vec<u8>,
    ) -> Option<(SocketAddr, usize)> {
        if !self.check_pull_deadlines(now) && self.close_reason.is_none() {
            return None;
        }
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

    pub fn next_timeout(&mut self, now: Instant) -> Option<Instant> {
        if self.pending_events.is_empty() {
            let transport = self.driver.next_timeout();
            self.next_deadline(transport)
        } else {
            Some(now)
        }
    }

    /// Drain all queued high-level client events.
    pub fn poll_events(&mut self) -> Vec<MoqClientEngineEvent> {
        std::mem::take(&mut self.pending_events)
    }

    /// Gracefully close the MOQT session and underlying QUIC connection.
    pub fn close(&mut self, now: Instant, reason: &str) {
        if self.close_reason.is_some() {
            return;
        }
        self.check_pull_deadlines(now);
        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.close_session(reason);
        } else {
            self.driver.close(now, 0, reason);
        }
        self.drive(now);
    }

    /// Advance all internal Sans-I/O state machines until quiescent and return the earliest timer deadline.
    pub fn drive(&mut self, now: Instant) -> Option<Instant> {
        self.check_pull_deadlines(now);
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
                    self.driver.handle_connection_event(now, rev);
                    needs_redrive = true;
                }
            }

            if !poll.moqt_events.is_empty() {
                needs_redrive = true;
                for ev in poll.moqt_events {
                    if self.protocol_failure.is_some() {
                        break;
                    }
                    self.process_moqt_event(now, ev);
                }
            }

            for stopped in poll.stopped_subgroups {
                let should_fail = match self.mode {
                    MoqSessionMode::Push {
                        publish_mode: MoqPublishMode::PublishTracks,
                        ..
                    } => true,
                    MoqSessionMode::Push {
                        publish_mode: MoqPublishMode::PublishNamespace,
                        ..
                    } => self
                        .publisher
                        .is_submitted_media_alias(stopped.key.track_alias),
                    _ => false,
                };
                if should_fail {
                    self.fail_publish(PublishFailure::StreamStopped {
                        key: stopped.key,
                        code: stopped.code,
                    });
                }
            }
            if poll.close_reason.is_none() {
                if self.replay_accepted(now) {
                    needs_redrive = true;
                }
                if !needs_redrive && self.check_and_advance_push_drain(now) {
                    needs_redrive = true;
                }
            }

            if let Some(error) = poll.failure
                && self.protocol_failure.is_none()
            {
                match error {
                    MoqProtoError::WrapDatagram(_) | MoqProtoError::SendDatagram(_) => {
                        self.fail_publish(PublishFailure::Datagram(error.into()));
                    }
                    _ => self.fail_protocol_error(error),
                }
            }
            if !self.subscribe_setup_completed
                && matches!(self.mode, MoqSessionMode::PullSubscribe { .. })
                && self.setup_completed
                && self.protocol_failure.is_none()
                && self.ingest.catalog().is_some()
                && !self.catalog.has_missing_selection()
                && self
                    .driver
                    .moqt()
                    .is_some_and(|moqt| !moqt.is_closed() && !moqt.has_pending_subscribe_accept())
            {
                self.subscribe_setup_completed = true;
            }
            if !self.publish_setup_completed
                && let MoqSessionMode::Push { publish_mode, .. } = self.mode
                && self.setup_completed
                && self.protocol_failure.is_none()
                && !self.publisher.has_failure()
                && match publish_mode {
                    MoqPublishMode::PublishNamespace => self.publisher.is_namespace_accepted(),
                    MoqPublishMode::PublishTracks => {
                        !self.publisher.has_pending_accept()
                            && (self.publisher.has_accepted_any_track()
                                || self.publisher.is_draining_empty())
                    }
                }
            {
                self.publish_setup_completed = true;
            }
            if !self.fetch_setup_completed
                && matches!(self.mode, MoqSessionMode::PullFetch { .. })
                && self.setup_completed
                && self.protocol_failure.is_none()
                && !self.fetches.awaiting_response()
                && !self.catalog.awaiting_catalog_accept()
            {
                self.fetch_setup_completed = true;
            }

            if let Some(reason) = poll.close_reason
                && self.close_reason.is_none()
            {
                self.close_reason = Some(reason);
                self.pending_events
                    .push(MoqClientEngineEvent::Closed(reason));
            }

            if !needs_redrive {
                break;
            }
        }
        self.next_deadline(next_timeout)
    }

    fn auth_params(&self) -> Vec<MessageParameter> {
        match &self.auth_token {
            Some(tok) => vec![MessageParameter::AuthorizationToken(tok.clone())],
            None => Vec::new(),
        }
    }

    fn process_moqt_event(&mut self, now: Instant, ev: MoqtSessionEvent) {
        match ev {
            MoqtSessionEvent::SetupCompleted { version } => {
                self.setup_completed = true;
                let underlay = self
                    .driver
                    .underlay_kind()
                    .unwrap_or(MoqUnderlayKind::RawQuic);
                self.pending_events
                    .push(MoqClientEngineEvent::SetupCompleted { underlay, version });
                self.on_setup_completed(now);
            }
            MoqtSessionEvent::PublishNamespaceAccepted { .. } => {
                self.publisher.accept_namespace();
                self.pending_events.push(MoqClientEngineEvent::PublishReady);
            }
            MoqtSessionEvent::PublishAccepted {
                track,
                track_alias,
                forward,
                group_order,
                ..
            } => {
                self.accept_publish_track(track, track_alias, forward, group_order);
            }
            MoqtSessionEvent::SubscribeRequested { request, .. } => {
                self.on_peer_subscribe_requested(now, request);
            }
            MoqtSessionEvent::FetchRequested { request, .. } => {
                self.on_peer_fetch_requested(request);
            }
            MoqtSessionEvent::InboundDataReset { subgroup, code } => {
                if matches!(self.mode, MoqSessionMode::Push { .. }) {
                    return;
                }
                if self.fetches.batch.is_some()
                    || (subgroup.is_none() && self.fetches.pending())
                    || self.ingest.catalog().is_none()
                    || subgroup
                        .as_ref()
                        .is_some_and(|(track, ..)| track.name == FullTrackName::CATALOG_TRACK_NAME)
                {
                    self.cancel_all_fetches();
                    self.fail_protocol("catalog or FETCH data stream reset");
                } else if let Some(needs_video_keyframe) = self.catalog.interrupt(subgroup) {
                    self.pending_events
                        .push(MoqClientEngineEvent::MediaInterrupted {
                            code,
                            needs_video_keyframe,
                        });
                }
            }
            MoqtSessionEvent::InboundObject {
                request_id,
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
                // An earlier catalog event in the same transport batch may have
                // withdrawn this subscription, even when the name was reused.
                let Some(name) = track.name_str() else {
                    return;
                };
                if !self.catalog.accepts_object(name, request_id, track_alias) {
                    return;
                }
                let location = Location {
                    group: group_id,
                    object: object_id,
                };
                if self.catalog.covered_by_fetch(name, location) {
                    return;
                }
                if let Some(fetch) = self.fetches.joining_for(request_id) {
                    let live = fetch::LiveObject {
                        subgroup_id,
                        status,
                        properties,
                        payload,
                        from_datagram,
                    };
                    if let Err(reason) = self.fetches.hold_live(fetch, location, live) {
                        self.cancel_all_fetches();
                        self.fail_protocol(reason);
                    }
                    return;
                }
                self.on_inbound_object(
                    now,
                    name,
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
                self.finish_fetch(now, request_id);
            }
            MoqtSessionEvent::FetchAccepted {
                request_id,
                group_order,
                ..
            } => {
                self.accept_fetch(now, request_id, group_order);
            }
            MoqtSessionEvent::SubscriberRequestedNewGroup { .. } => {
                self.pending_events
                    .push(MoqClientEngineEvent::KeyframeRequested);
            }
            MoqtSessionEvent::RequestCancelled { request_id } => {
                self.publisher.cancel(request_id);
            }
            MoqtSessionEvent::RequestRejected {
                request_id,
                error_code,
                ..
            } => {
                let fetched = self.fetches.remove(request_id);
                let subscribed = self.catalog.rejected(request_id);
                if matches!(self.mode, MoqSessionMode::PullSubscribe { .. })
                    && !fetched
                    && !subscribed
                {
                    // The subscription and its join were retired earlier in this batch.
                    return;
                }
                self.protocol_failure.get_or_insert("request rejected");
                self.pending_events
                    .push(MoqClientEngineEvent::RequestRejected {
                        request_id,
                        code: error_code,
                    });
            }
            MoqtSessionEvent::GoawayReceived { timeout, .. } => {
                self.pending_events
                    .push(MoqClientEngineEvent::Goaway { timeout });
            }
            MoqtSessionEvent::ServerSubscribeAccepted {
                request_id,
                track,
                track_alias,
            } => {
                if track
                    .name_str()
                    .is_some_and(|name| self.catalog.accepted(name, request_id, track_alias))
                {
                    self.pending_events
                        .push(MoqClientEngineEvent::VideoTrack { active: true });
                }
                // The transport replays previously unknown aliases in this very
                // batch. Arm the splice before any of those objects can arrive.
                self.start_joining_fetch(now);
            }
            MoqtSessionEvent::PublishNamespaceRequested { .. }
            | MoqtSessionEvent::PublishRequested { .. } => {}
        }
    }

    fn on_setup_completed(&mut self, now: Instant) {
        match self.mode {
            MoqSessionMode::PullSubscribe { .. } => {
                if let Err(error) = self.subscribe_catalog(now) {
                    self.fail_protocol_error(error);
                }
            }
            MoqSessionMode::PullFetch { .. } => {
                if let Err(error) = self.start_fetch(now) {
                    self.fail_protocol_error(error);
                }
            }
            MoqSessionMode::Push { publish_mode, .. } => {
                if let Err(error) = self.start_push(now, publish_mode) {
                    self.fail_publish(error);
                }
            }
        }
    }

    fn reject_object(&mut self, error: ObjectFailure, name: &str, group: GroupId) {
        let needs_video_keyframe = self.catalog.interrupt_object(name, group);
        self.pending_events
            .push(MoqClientEngineEvent::ObjectRejected {
                error: Arc::new(error),
                needs_video_keyframe,
            });
    }

    fn emit_pull_frame(&mut self, now: Instant, frame: MediaFrame, unit_id: Option<TapUnitId>) {
        if self
            .fetches
            .batch
            .as_ref()
            .is_some_and(|b| b.decode_result.is_err())
        {
            return;
        }
        let item = self.emit_sequenced_frame_item(now, frame, unit_id);
        if let Some(batch) = &mut self.fetches.batch {
            batch.frame_prefix.push(item);
        } else if !matches!(self.mode, MoqSessionMode::PullFetch { .. }) {
            self.pending_events.push(MoqClientEngineEvent::Frame(item));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_inbound_object(
        &mut self,
        now: Instant,
        name: &str,
        track_alias: TrackAlias,
        group_id: GroupId,
        subgroup_id: SubgroupId,
        object_id: ObjectId,
        status: ObjectStatus,
        properties: Vec<LocProperty>,
        payload: Bytes,
        from_datagram: bool,
    ) -> bool {
        let is_catalog = name == FullTrackName::CATALOG_TRACK_NAME;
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

        if status != ObjectStatus::Normal {
            return false;
        }
        let mut emitted = false;
        let bytes = payload.len();
        let wrap = if is_catalog {
            ObjectFailure::Catalog
        } else {
            ObjectFailure::Subscription
        };
        let result = self
            .ingest
            .on_media_object_at(now, name, group_id, object_id, &properties, payload)
            .ctx(wrap, |e| {
                frame!(
                    "moq.receive",
                    alias = track_alias.0,
                    group = group_id.0,
                    subgroup = subgroup_id.0,
                    object = object_id.0,
                    bytes,
                    datagram = from_datagram
                )
                .with_reason(e.reason())
            });
        yams_diagnostics::log_samples!(self.ingest.take_diagnostics());
        match result {
            Ok(frames) => {
                if is_catalog {
                    self.catalog_updated(now, unit_id);
                }
                for item in frames {
                    if is_catalog
                        && !matches!(
                            item.frame,
                            MediaFrame::Video { .. } | MediaFrame::Audio { .. }
                        )
                    {
                        continue;
                    }
                    if let Some(name) = item.track_name.as_deref()
                        && self.ingest.catalog().is_some()
                        && !self.catalog.selected(&self.mode, name)
                    {
                        continue;
                    }
                    self.catalog
                        .observe_media(name, track_alias, group_id, &item.frame);
                    emitted = true;
                    self.emit_pull_frame(now, item.frame, unit_id);
                }
                if is_catalog {
                    self.fetch_catalog_ready(now);
                }
            }
            Err(error) => self.reject_object(error, name, group_id),
        }
        emitted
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
                    source: None,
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

#[cfg(test)]
mod tests;
