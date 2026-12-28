//! Sans-I/O Media over QUIC client engine (`MoqClientEngine<T>`).
//!
//! Couples `moq_quinn_proto::Endpoint` + [`QuicMoqConnectionDriver`] + [`MoqIngestEngine`] +
//! [`moq_adapter::egress::MoqEgressEngine`] + monomorphized [`WireTap`] without touching sockets, async runtimes, or wall clocks.

mod catalog;
mod egress;
mod fetch;

use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{
        NoopTap, TapDir, TapEvent, TapHandshakeEvent, TapMoqDelivery, TapQosEvent, TapSequencer,
        TapSignalingEvent, TapTransportKind, TapUnitId, WireTap,
    },
};
use media_core::MediaFrame;
use moq_adapter::{
    errors::MoqAdapterError,
    ingest::{MediaSelection, MoqIngestEngine, MoqIngestObject},
};
use moq_formats::{
    errors::MoqFormatError,
    loc::{LocProperty, decode_track_properties},
    primitives::{
        FullTrackName, GroupId, Location, MoqtVersion, RequestId, SubgroupId, TrackAlias,
        TrackNamespace,
    },
    transport::{
        data_streams::{FetchObjectRecord, ObjectStatus},
        error_codes::{PublishDoneCode, RequestErrorCode, StreamResetErrorCode},
        kvp::RawKeyValuePair,
        params::{AuthToken, GroupOrder, LocationFilter, MessageParameter, TrackPropertySummary},
    },
};
use moq_proto::{
    connection_driver::{ConnectionClose, QuicMoqConnectionDriver},
    errors::MoqProtoError,
    moqt_engine::{DiscoveryEvent, MoqtEngineConfig, MoqtSessionEvent},
    underlay_engine::MoqUnderlayKind,
};
use moq_quinn_proto::{
    ClientConfig as QuinnClientConfig, ConnectionHandle, DatagramEvent, Endpoint, EndpointConfig,
    Transmit,
};
use smallvec::smallvec;
use tokio_util::bytes::{Bytes, BytesMut};
use yams_diagnostics::{FailureCount, ResultExt, frame, log_failure, reason};

use self::{catalog::CatalogSelection, egress::Publisher, fetch::Fetches};
use crate::errors::{MoqClientError, MoqClientResult};
pub use crate::errors::{ObjectFailure, PublishFailure};
pub(crate) use egress::PublishDrain;
pub use moq_adapter::egress::MoqStandardTrackKind;

const MAX_PENDING_ACCEPT_EVENTS: usize = 1024;
const MAX_PENDING_ACCEPT_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_PENDING_FILLS: usize = 32;

/// Client MOQT publishing announcement strategy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MoqPublishMode {
    /// Open one client-initiated `PUBLISH` request stream per active track (`"catalog"`, `"video"`, `"audio"`).
    #[default]
    PublishTracks,
    /// Send `PUBLISH_NAMESPACE` for the stream namespace and serve server-initiated `SUBSCRIBE` / `FETCH` requests.
    PublishNamespace,
}

/// Last setup milestone observed before shutdown. None of these milestones
/// implies delivery of an audio or video sample.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MoqSetupProgress {
    /// Stop won the race with session construction.
    #[default]
    BeforeSession,
    Connecting,
    /// QUIC and ALPN succeeded. WebTransport may still be awaiting CONNECT.
    QuicConnected,
    /// Raw QUIC or WebTransport is ready for MOQT control messages.
    TransportReady,
    SetupComplete,
    CatalogReceived,
    /// The initial track selection has no outstanding SUBSCRIBE requests.
    Subscribed,
    PublishReady,
    FetchReady,
}

/// First late subscription object in a session. Only the media class and
/// numeric transport coordinates survive, never the peer's track name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MoqLateObject {
    pub track: Option<MoqStandardTrackKind>,
    pub alias: TrackAlias,
    pub location: Location,
    /// Datagrams have no subgroup.
    pub subgroup: Option<SubgroupId>,
    /// Group already committed by the same track's media adapter.
    pub newer_group: GroupId,
}

/// Selection for a standalone FETCH. Only absolute positions travel on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoqFetchRange {
    /// Read object zero through the largest object reported by TRACK_STATUS
    /// in that same group. An empty track has no such range.
    LatestGroup,
    /// Use the caller's absolute filter. [`LocationFilter::None`] requests all
    /// history, including any gaps before the first retained group.
    Absolute(LocationFilter),
}

/// Operating mode of a [`MoqClientEngine`] session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoqSessionMode {
    PullSubscribe {
        want_video: bool,
        want_audio: bool,
        filter: LocationFilter,
        fill: Option<LocationFilter>,
        group_order: Option<GroupOrder>,
    },
    PullFetch {
        track_name: String,
        range: MoqFetchRange,
        group_order: GroupOrder,
    },
    Push {
        publish_mode: MoqPublishMode,
        /// Wall-clock anchor for this publication's MSF group reservation.
        started_at: SystemTime,
    },
}

impl MoqSessionMode {
    /// A latest-group read of the catalog subscribes only to bind the timeline.
    fn pins_catalog(&self) -> bool {
        matches!(self, Self::PullFetch {
            track_name, range: MoqFetchRange::LatestGroup, ..
        } if track_name == FullTrackName::CATALOG_TRACK_NAME)
    }

    /// A standalone catalog FETCH owns its requested range, even if it
    /// starts at a delta. Only dependent media reads use the live catalog.
    fn uses_live_catalog(&self) -> bool {
        match self {
            Self::PullSubscribe { .. } => true,
            Self::PullFetch { track_name, .. } => track_name != FullTrackName::CATALOG_TRACK_NAME,
            Self::Push { .. } => false,
        }
    }

    /// The async dialer and Sans-I/O entry point enforce the same constraints.
    pub(crate) fn validate(
        &self,
        namespace: &TrackNamespace,
        auth: Option<&AuthToken>,
    ) -> MoqClientResult<()> {
        if auth.is_some_and(|token| !matches!(token, AuthToken::UseValue { token_value, .. } if !token_value.is_empty())) {
            return Err(MoqClientError::InvalidCredential);
        }
        let validate_range = |filter| {
            if matches!(filter, LocationFilter::AbsoluteRange { start, end } if start > end)
                || matches!(filter, LocationFilter::AbsoluteGroupRange { start, end_group } if start.group > end_group)
            {
                return Err(MoqFormatError::InvalidFilter);
            }
            Ok(())
        };
        match self {
            Self::PullSubscribe { filter, fill, .. } => {
                validate_range(*filter)?;
                if let Some(fill) = fill {
                    validate_range(*fill)?;
                }
            }
            Self::PullFetch {
                track_name, range, ..
            } => {
                if let MoqFetchRange::Absolute(filter) = range {
                    if filter.is_relative() {
                        return Err(MoqFormatError::InvalidFilter.into());
                    }
                    validate_range(*filter)?;
                }
                namespace.validate_track_name(track_name.as_bytes())?;
            }
            Self::Push { .. } => {}
        }
        Ok(())
    }
}

/// Preserve both the exact Track identity and all draft-23 FETCH indicators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedMoqObject {
    pub track_name: FullTrackName,
    pub record: FetchObjectRecord,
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
    /// A failed fill releases the held live tail without cancelling its subscription.
    FillAborted {
        request_id: RequestId,
        subscription: RequestId,
    },
    /// Emitted after the transport has accounted for late data streams.
    PublishDone {
        request_id: RequestId,
        status_code: PublishDoneCode,
        stream_count: u64,
    },
    PublishReady,
    KeyframeRequested,
    Goaway {
        timeout: Option<Duration>,
    },
    RequestRejected {
        request_id: RequestId,
        code: RequestErrorCode,
        retry_after: Option<Duration>,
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

/// A media object keeps its original transport identity through buffering.
struct ReceivedObject<'a> {
    request_id: RequestId,
    alias: Option<TrackAlias>,
    location: Location,
    subgroup: Option<SubgroupId>,
    properties: &'a [LocProperty],
    payload: Bytes,
    unit_id: Option<TapUnitId>,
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
    publisher: Publisher,

    tap: T,
    tap_seq: TapSequencer,
    inspection_failures: FailureCount,
    late_objects: u64,
    first_late_object: Option<MoqLateObject>,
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
        params
            .mode
            .validate(&params.namespace, params.auth.as_ref())?;
        if params.transport_path.contains(['?', '#']) {
            return Err(MoqClientError::InvalidUrl("invalid transport route"));
        }
        let publisher = Publisher::new(&params.mode)?;
        let mut ep = Endpoint::new(Arc::new(EndpointConfig::default()), None, true);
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
        let catalog = CatalogSelection::new(setup_timeout, params.namespace.clone());
        let ingest = MoqIngestEngine::new().with_catalog_namespace(params.namespace.clone());
        let ingest = match &params.mode {
            MoqSessionMode::PullSubscribe {
                want_video,
                want_audio,
                ..
            } => ingest.with_media_selection(MediaSelection::Roles {
                video: *want_video,
                audio: *want_audio,
            }),
            MoqSessionMode::PullFetch { track_name, .. } => ingest.with_media_selection(
                MediaSelection::Track(FullTrackName::new(params.namespace.clone(), track_name)),
            ),
            MoqSessionMode::Push { .. } => ingest,
        };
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
            ingest,
            catalog,
            fetches,
            publisher,
            tap,
            tap_seq: TapSequencer::new(),
            inspection_failures: FailureCount::default(),
            late_objects: 0,
            first_late_object: None,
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

    pub(crate) fn late_objects(&self) -> u64 {
        self.late_objects
    }

    pub(crate) fn first_late_object(&self) -> Option<MoqLateObject> {
        self.first_late_object
    }

    /// Read existing protocol state, independently of whether a wire tap is enabled.
    pub(crate) fn setup_progress(&self) -> MoqSetupProgress {
        if self.subscribe_setup_completed {
            MoqSetupProgress::Subscribed
        } else if self.publish_setup_completed {
            MoqSetupProgress::PublishReady
        } else if self.fetch_setup_completed {
            MoqSetupProgress::FetchReady
        } else if self.ingest.catalog().is_some() {
            MoqSetupProgress::CatalogReceived
        } else if self.setup_completed {
            MoqSetupProgress::SetupComplete
        } else if self.driver.moqt().is_some() {
            MoqSetupProgress::TransportReady
        } else if self.underlay_kind().is_some() {
            MoqSetupProgress::QuicConnected
        } else {
            MoqSetupProgress::Connecting
        }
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
            && self.driver.close_deadline().is_none()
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
            && !self.catalog_blocked()
            && self.catalog.deadline().is_none()
            && !self.catalog.interrupted()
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
                MoqProtoError::MissingQuicExtension(extension) => extension.missing_reason(),
                MoqProtoError::RequestUnavailable => "request capacity unavailable",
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
            .chain(self.fetches.required_deadline())
            .min_by_key(|&(at, _)| at)
    }

    fn next_deadline(&self, transport: Option<Instant>) -> Option<Instant> {
        if self.close_reason.is_some()
            || self.protocol_failure.is_some()
            || self.driver.close_deadline().is_some()
        {
            return transport;
        }
        transport
            .into_iter()
            .chain(self.publisher.deadline())
            .chain(self.catalog.deadline())
            .chain(self.fetches.deadline())
            .chain(self.fetches.order.next_deadline())
            .min()
    }

    /// Settle the earliest due operation before any packet or control can
    /// replace its request, refresh it with progress, or claim a clean EOF.
    fn check_pull_deadlines(&mut self, now: Instant) -> bool {
        if self.close_reason.is_some() || self.protocol_failure.is_some() {
            return false;
        }
        // Check mandatory admission and history deadlines before releasing
        // any held live data from a stalled, independently cancellable fill.
        if let Some((deadline, reason)) = self.pull_deadline()
            && now >= deadline
        {
            self.cancel_pull_requests();
            self.fail_protocol(reason);
        } else if self
            .fetches
            .deadline()
            .is_some_and(|deadline| now >= deadline)
        {
            self.expire_accepted_fills(now);
        }
        for (id, pos) in self.fetches.order.expire(now) {
            if let Some(name) = self.catalog.track_for(id).cloned() {
                self.reject_gap(&name, pos);
            }
        }
        self.close_reason.is_none() && self.protocol_failure.is_none()
    }

    pub fn underlay_kind(&self) -> Option<MoqUnderlayKind> {
        self.driver.underlay_kind()
    }

    pub fn negotiated_version(&self) -> Option<MoqtVersion> {
        self.driver.negotiated_version()
    }

    pub fn subscriptions_finished(&self) -> bool {
        matches!(self.mode, MoqSessionMode::PullSubscribe { .. })
            && self.subscribe_setup_completed
            && self.catalog.finished()
            && !self.catalog_blocked()
            && !self.fetches.pending()
            && !self.catalog.interrupted()
            && self.protocol_failure.is_none()
    }

    pub fn video_subscribe_request_id(&self) -> Option<RequestId> {
        self.catalog.video_requests().next()
    }

    /// Feed an inbound UDP datagram received on `local_addr` from `remote`.
    pub fn handle_datagram(&mut self, now: Instant, remote: SocketAddr, data: BytesMut) {
        if self.driver.close_deadline().is_none() && !self.check_pull_deadlines(now) {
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
        if self.driver.close_deadline().is_some() || self.check_pull_deadlines(now) {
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
        if self.driver.close_deadline().is_none()
            && !self.check_pull_deadlines(now)
            && self.close_reason.is_none()
        {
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

    pub(crate) fn close_deadline(&self) -> Option<Instant> {
        self.driver.close_deadline()
    }

    /// Gracefully close the MOQT session and underlying QUIC connection.
    pub fn close(&mut self, now: Instant, reason: &str) {
        if self.close_reason.is_some() {
            return;
        }
        self.check_pull_deadlines(now);
        if self.fetches.batch.is_some() {
            self.cancel_pull_requests();
        }
        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.close_session(reason);
        } else {
            self.driver.close(now, 0, reason);
        }
        self.drive(now);
    }

    /// Advance all internal Sans-I/O state machines until quiescent and return the earliest timer deadline.
    pub fn drive(&mut self, now: Instant) -> Option<Instant> {
        if self.driver.close_deadline().is_none() {
            self.check_pull_deadlines(now);
            // Expiry wins a tie with FETCH or Fill, even on a quiet publisher.
            self.publisher.expire_media(now);
        }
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

            if self.driver.close_deadline().is_some() && poll.close_reason.is_none() {
                // WT_SESSION_GONE can precede the actual reason on CONNECT.
                if needs_redrive {
                    continue;
                }
                break;
            }

            if !poll.moqt_events.is_empty() {
                needs_redrive = true;
                self.process_moqt_events(now, poll.moqt_events);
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
                self.fail_protocol_error(error);
            }
            // Drain already-received data first. A later snapshot in the same
            // batch, or the held live tail of a Fill, can close a catalog gap.
            if !needs_redrive
                && poll.close_reason.is_none()
                && self.protocol_failure.is_none()
                && self.settle_catalog_recovery(now)
            {
                needs_redrive = true;
            }
            if !self.subscribe_setup_completed
                && matches!(self.mode, MoqSessionMode::PullSubscribe { .. })
                && self.setup_completed
                && self.protocol_failure.is_none()
                && self.ingest.catalog().is_some()
                && !self.catalog.has_missing_selection()
                && !self.catalog.awaiting_accept()
                && !self.catalog_blocked()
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
                && !self.catalog_blocked()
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

    fn auth_params_for(&self, track: &FullTrackName) -> Vec<MessageParameter> {
        if track.namespace == self.namespace {
            self.auth_params()
        } else {
            // A catalog may name a different namespace. Its metadata never
            // extends the authority of the credential supplied by our caller.
            Vec::new()
        }
    }

    fn auth_params(&self) -> Vec<MessageParameter> {
        match &self.auth_token {
            Some(tok) => vec![MessageParameter::AuthorizationToken(tok.clone())],
            None => Vec::new(),
        }
    }

    fn process_moqt_events(&mut self, now: Instant, events: Vec<MoqtSessionEvent>) {
        let mut events = events.into_iter().peekable();
        while let Some(event) = events.next() {
            if self.protocol_failure.is_some() {
                break;
            }
            // Resolving an alias can replay several previously received
            // subgroups in arbitrary stream order, even after the fill FIN.
            // Capture each raw event in order, then release the replay batch
            // through the same bounded, ordered tail as an outstanding fill.
            let replay = match &event {
                MoqtSessionEvent::ServerSubscribeAccepted {
                    request_id, track, ..
                } if matches!(events.peek(), Some(MoqtSessionEvent::InboundObject {request_id: id, ..}) if id == request_id) => {
                    Some((*request_id, track.clone()))
                }
                _ => None,
            };
            self.process_moqt_event(now, event);
            if let Some((id, track)) = replay
                && self.protocol_failure.is_none()
                && self.catalog.contains(&track, id)
            {
                self.fetches.begin_replay(id);
                while self.protocol_failure.is_none()
                    && let Some(object) = events.next_if(|event| {
                        matches!(event,
                        MoqtSessionEvent::InboundObject {request_id, ..} if *request_id == id)
                    })
                {
                    self.process_moqt_event(now, object);
                }
                self.release_live(now, id, &track);
            }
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
                request_id,
                track,
                track_alias,
            } => {
                self.accept_publish_track(request_id, track, track_alias);
            }
            MoqtSessionEvent::SubscribeRequested { request, .. } => {
                self.on_peer_subscribe_requested(now, request);
            }
            MoqtSessionEvent::FetchRequested { request, .. } => {
                self.on_peer_fetch_requested(now, request)
            }
            MoqtSessionEvent::TrackStatusRequested { request, .. } => {
                self.on_peer_track_status(request)
            }
            MoqtSessionEvent::PublishStateNotified { request_id, state } => {
                // §9.10 is informational. The publisher's current head can
                // advance independently of the live and fill data in flight.
                if let Some(location) = state.largest_object() {
                    self.catalog.observe_publish_state(request_id, location);
                }
            }
            MoqtSessionEvent::SubscriptionUpdated { request_id, update } => {
                self.on_peer_update(now, request_id, update);
            }
            MoqtSessionEvent::RequestUpdated {
                request_id,
                update_id,
                largest_object,
            } => {
                self.accept_subscription_update(now, request_id, update_id, largest_object);
            }
            MoqtSessionEvent::InboundDataReset { subgroup, code } => {
                if matches!(self.mode, MoqSessionMode::Push { .. }) {
                    return;
                }
                if self.fetches.batch.is_some()
                    || self.ingest.catalog().is_none()
                    || subgroup
                        .as_ref()
                        .is_some_and(|(track, ..)| self.catalog.is_catalog(track))
                {
                    self.cancel_pull_requests();
                    self.fail_protocol("catalog or FETCH data stream reset");
                } else if let Some(needs_video_keyframe) = self.catalog.interrupt(subgroup.as_ref())
                {
                    if let Some((_, _, group, id)) = subgroup {
                        self.fetches.order.interrupt(id, group);
                    } else {
                        self.fetches.order = Default::default();
                    }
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
                raw_properties,
                payload,
                from_datagram,
            } => {
                if !self.catalog.contains(&track, request_id) {
                    return;
                }
                let location = Location {
                    group: group_id,
                    object: object_id,
                };
                let subgroup = (!from_datagram).then_some(subgroup_id);
                let delivery = if from_datagram {
                    TapMoqDelivery::Datagram {
                        track_alias: track_alias.0,
                    }
                } else {
                    TapMoqDelivery::Subgroup {
                        track_alias: track_alias.0,
                        subgroup_id: subgroup_id.0,
                    }
                };
                let property_bytes = raw_properties.len();
                let unit_id = self.tap_received(
                    now,
                    &track,
                    request_id,
                    delivery,
                    location,
                    status,
                    raw_properties,
                    &payload,
                );
                if status == ObjectStatus::Normal && !self.mode.pins_catalog() {
                    self.on_live_object(
                        now,
                        request_id,
                        &track,
                        fetch::SubscriptionObject {
                            fill: None,
                            alias: track_alias,
                            location,
                            subgroup,
                            properties,
                            payload,
                            unit_id,
                            property_bytes,
                        },
                    );
                }
            }
            MoqtSessionEvent::InboundFetchObject {
                request_id,
                track,
                record,
                raw_properties,
            } => {
                self.on_inbound_fetch_object(now, request_id, track, record, raw_properties);
            }
            MoqtSessionEvent::FetchStreamFinished { request_id } => {
                self.finish_fetch(now, request_id)
            }
            MoqtSessionEvent::FetchAccepted {
                request_id,
                largest_object,
                track_properties,
                ..
            } => {
                self.accept_fetch(now, request_id, largest_object, &track_properties);
            }
            MoqtSessionEvent::FillAborted {
                request_id,
                subscription,
            } => {
                self.abort_fill(now, request_id, subscription);
            }
            MoqtSessionEvent::PublishDone {
                request_id,
                status_code,
                stream_count,
            } => {
                self.on_publish_done(now, request_id, status_code, stream_count);
            }
            MoqtSessionEvent::RequestCancelled { request_id } => self.publisher.cancel(request_id),
            MoqtSessionEvent::RequestRejected {
                request_id,
                error_code,
                retry_after,
                ..
            } => {
                let pending = self.fetches.remove(request_id);
                let subscribed = self.catalog.rejected(request_id);
                if matches!(self.mode, MoqSessionMode::PullSubscribe { .. })
                    && !pending
                    && !subscribed
                {
                    // An earlier catalog or control retired this request in the same batch.
                    return;
                }
                if matches!(self.mode, MoqSessionMode::PullFetch { .. })
                    || self.fetches.catalog_recovery == Some(request_id)
                {
                    self.cancel_pull_requests();
                } else {
                    self.fetches.retire(request_id);
                }
                self.protocol_failure.get_or_insert("request rejected");
                self.pending_events
                    .push(MoqClientEngineEvent::RequestRejected {
                        request_id,
                        code: error_code,
                        retry_after,
                    });
            }
            MoqtSessionEvent::RequestGoaway { timeout, .. }
            | MoqtSessionEvent::GoawayReceived { timeout, .. } => {
                self.pending_events
                    .push(MoqClientEngineEvent::Goaway { timeout });
            }
            MoqtSessionEvent::ServerSubscribeAccepted {
                request_id,
                track,
                track_alias,
                largest_object,
                track_properties,
            } => {
                self.accept_subscription(
                    now,
                    track,
                    request_id,
                    track_alias,
                    largest_object,
                    &track_properties,
                );
            }
            MoqtSessionEvent::PublishNamespaceRequested { request, .. } => {
                self.reject_peer(
                    request.request_id,
                    RequestErrorCode::NotSupported,
                    "client cannot accept a namespace",
                );
            }
            MoqtSessionEvent::PublishRequested { request, .. } => {
                self.reject_peer(
                    request.request_id,
                    RequestErrorCode::Uninterested,
                    "unsolicited publication",
                );
            }
            MoqtSessionEvent::Object { .. } => {
                // A media client cannot feed opaque protocol objects to an MSF decoder.
                if let Some(moqt) = self.driver.moqt_mut() {
                    moqt.close_session("opaque object mode requires an object consumer");
                }
            }
            MoqtSessionEvent::Discovery(event) => match event {
                DiscoveryEvent::SubscribeNamespaceRequested { .. }
                | DiscoveryEvent::SubscribeTracksRequested { .. } => self.reject_peer(
                    event.request_id(),
                    RequestErrorCode::NotSupported,
                    "client does not provide discovery",
                ),
                DiscoveryEvent::DiscoveryUpdated { request_id, update } => {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_discovery_update(
                            request_id,
                            update.request_id,
                            RequestErrorCode::NotSupported,
                        );
                    }
                }
                // This client never initiates discovery requests.
                DiscoveryEvent::DiscoveryAccepted { .. }
                | DiscoveryEvent::NamespaceReceived { .. }
                | DiscoveryEvent::NamespaceDone { .. }
                | DiscoveryEvent::PublishSkipped { .. }
                | DiscoveryEvent::DiscoveryFinished { .. } => {}
            },
            MoqtSessionEvent::TrackStatusReceived {
                request_id,
                largest_object,
                ..
            } => self.accept_fetch_status(request_id, largest_object),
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

    fn reject_gap(&mut self, name: &FullTrackName, position: Location) {
        self.reject_object(
            ObjectFailure::ObjectGap {
                group: position.group.0,
                object: position.object.0,
            },
            name,
            position.group,
        );
    }

    fn reject_object(&mut self, error: ObjectFailure, name: &FullTrackName, group: GroupId) {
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
        if self.fetches.batch.is_some()
            && !self.fetches.charge_history(
                frame
                    .retained_bytes()
                    .saturating_add(size_of::<SequencedMediaFrame>()),
            )
        {
            self.fail_protocol("FETCH history limit exceeded");
            return;
        }
        let item = self.emit_sequenced_frame_item(now, frame, unit_id);
        if let Some(batch) = &mut self.fetches.batch {
            batch.frame_prefix.push(item);
        } else if !matches!(self.mode, MoqSessionMode::PullFetch { .. }) {
            self.pending_events.push(MoqClientEngineEvent::Frame(item));
        }
    }

    fn apply_track_properties(
        &mut self,
        now: Instant,
        track: &FullTrackName,
        id: RequestId,
        properties: &[RawKeyValuePair],
    ) -> Option<TrackPropertySummary> {
        let result = (|| {
            let summary = TrackPropertySummary::parse(properties)?;
            if summary.malformed {
                return Err(MoqFormatError::InvalidField("malformed track properties").into());
            }
            if !summary.mandatory_types.is_empty() {
                return Err(
                    MoqFormatError::InvalidField("unsupported mandatory track property").into(),
                );
            }
            let loc = decode_track_properties(properties)?;
            let configs = self.ingest.set_track_properties(track, &loc)?;
            Ok::<_, MoqAdapterError>((summary, configs))
        })()
        .ctx(ObjectFailure::TrackProperties, |e| {
            frame!(
                "moq.track_properties",
                request = id.0,
                count = properties.len()
            )
            .with_reason(e.reason())
        });
        yams_diagnostics::log_samples!(self.ingest.take_diagnostics());
        match result {
            Ok((summary, configs)) => {
                if !configs.is_empty() {
                    self.emit_config_changes(now, None);
                }
                Some(summary)
            }
            Err(error) => {
                self.protocol_failure
                    .get_or_insert("invalid track properties");
                self.reject_object(error, track, GroupId(0));
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn tap_received(
        &mut self,
        now: Instant,
        track: &FullTrackName,
        request_id: RequestId,
        delivery: TapMoqDelivery,
        location: Location,
        status: ObjectStatus,
        raw_properties: Bytes,
        payload: &Bytes,
    ) -> Option<TapUnitId> {
        if !T::ENABLED {
            return None;
        }
        let id = self.tap_seq.next_unit_id();
        self.tap.on_event(
            now,
            TapEvent::TransportUnit {
                id,
                direction: TapDir::Rx,
                kind: TapTransportKind::MoqObject {
                    request_id: request_id.0,
                    delivery,
                    group_id: location.group.0,
                    object_id: location.object.0,
                    status: status.to_wire() as u8,
                    loc_header: raw_properties,
                },
                // An MSF catalog can carry authorization metadata and encryption
                // keys. The allowlisted snapshot is emitted after ingest commits.
                payload: if self.catalog.is_catalog(track) {
                    Bytes::new()
                } else {
                    payload.clone()
                },
            },
        );
        Some(id)
    }

    fn emit_catalog_snapshot(
        &mut self,
        now: Instant,
        direction: TapDir,
        snapshot: Result<Option<Bytes>, MoqAdapterError>,
    ) {
        match snapshot {
            Ok(Some(raw_json)) => self.tap.on_event(
                now,
                TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                    direction,
                    namespace: self.namespace.to_string(),
                    raw_json,
                }),
            ),
            Ok(None) => {}
            Err(error) => {
                if let Some(count) = self.inspection_failures.record() {
                    log_failure!(
                        WARN,
                        "moq.catalog.inspect",
                        &error,
                        error.reason(),
                        "catalog inspection snapshot unavailable",
                        dropped = count
                    );
                }
            }
        }
    }

    /// Initial Fill joins the live decoder. Independently requested history
    /// must not rewind its clock or invalidate the active video boundary.
    fn deliver_object(
        &mut self,
        now: Instant,
        track: &FullTrackName,
        object: ReceivedObject<'_>,
        standalone: bool,
    ) {
        let ReceivedObject {
            request_id,
            alias,
            location,
            subgroup,
            properties,
            payload,
            unit_id,
        } = object;
        let is_catalog = self.catalog.is_catalog(track);
        if !standalone && self.catalog.seen(track, location) {
            // A successful live delivery also covers a later Fill record.
            // Preserve it after the short live duplicate window advances.
            if alias.is_none() {
                self.commit_fill_object(track, location);
            }
            return;
        }
        let bytes = payload.len();
        let wrap = if is_catalog {
            ObjectFailure::Catalog
        } else if alias.is_none() {
            ObjectFailure::Fetch
        } else {
            ObjectFailure::Subscription
        };
        let history = if !is_catalog && alias.is_none() && !standalone {
            self.fetches.independent_decoder(request_id, &self.ingest)
        } else {
            None
        };
        let independent = history.is_some();
        let decoder = history.unwrap_or(&mut self.ingest);
        let result = if is_catalog && subgroup != Some(SubgroupId(0)) {
            Err(MoqAdapterError::InvalidCatalogGroup(
                "catalog requires subgroup zero",
            ))
        } else if let Some(alias) = alias {
            let Some((current_id, current_alias, order)) = self.catalog.active(track) else {
                return;
            };
            if request_id != current_id || alias != current_alias {
                return;
            }
            decoder.on_transport_object_at(
                now,
                track,
                order,
                MoqIngestObject {
                    location,
                    subgroup,
                    properties,
                    payload,
                },
            )
        } else {
            decoder.on_media_object_at(
                now,
                track,
                location.group,
                location.object,
                properties,
                payload,
            )
        };
        yams_diagnostics::log_samples!(decoder.take_diagnostics());
        if let (Some(alias), Err(MoqAdapterError::LateGroup { newer, .. })) = (alias, &result) {
            self.late_objects = self.late_objects.saturating_add(1);
            self.first_late_object.get_or_insert_with(|| MoqLateObject {
                track: self.catalog.media_kind(track, alias),
                alias,
                location,
                subgroup,
                newer_group: GroupId(*newer),
            });
            self.pending_events
                .push(MoqClientEngineEvent::ObjectRejected {
                    error: Arc::new(ObjectFailure::LateGroup {
                        alias,
                        group: location.group,
                        subgroup: subgroup.unwrap_or(SubgroupId(0)),
                        object: location.object,
                        newer: GroupId(*newer),
                    }),
                    needs_video_keyframe: false,
                });
            return;
        }
        // A missing catalog prefix is recoverable. Both ordered subscription
        // and FETCH drivers treat an ObjectRejected catalog event as terminal.
        if !standalone && is_catalog && matches!(result, Err(MoqAdapterError::CatalogGap { .. })) {
            return;
        }
        let result = result.ctx(wrap, |e| {
            let context = if let Some(alias) = alias {
                frame!(
                    "moq.receive",
                    alias = alias.0,
                    group = location.group.0,
                    object = location.object.0,
                    bytes,
                    datagram = subgroup.is_none()
                )
            } else {
                frame!(
                    "moq.fetch_object",
                    request = request_id.0,
                    group = location.group.0,
                    object = location.object.0,
                    bytes,
                    standalone
                )
            };
            let context = if let Some(subgroup) = subgroup {
                context.field("subgroup", subgroup.0)
            } else {
                context
            };
            context.with_reason(e.reason())
        });
        match result {
            Ok(frames) => {
                if !standalone {
                    if alias.is_some() {
                        self.catalog.mark_live(track, location);
                    } else if !self.commit_fill_object(track, location) {
                        return;
                    }
                }
                if is_catalog && self.ingest.last_catalog_location() == Some(location) {
                    if T::ENABLED {
                        self.emit_catalog_snapshot(
                            now,
                            TapDir::Rx,
                            self.ingest.catalog_for_inspection(),
                        );
                    }
                    if !standalone {
                        self.reconcile_object_streams();
                        self.catalog_updated(now, unit_id);
                    }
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
                    if let Some(name) = item.track_name.as_ref()
                        && self.ingest.catalog().is_some()
                        && !self.catalog.selected(&self.mode, name)
                    {
                        continue;
                    }
                    if !independent {
                        self.catalog
                            .observe_media(track, location.group, &item.frame);
                    }
                    self.emit_pull_frame(now, item.frame, unit_id);
                }
            }
            Err(error) => {
                if standalone && let Some(batch) = &mut self.fetches.batch {
                    batch.decode_result = Err(Arc::new(error));
                } else {
                    if is_catalog {
                        // A malformed object is not a missing prefix. Preserve
                        // the original typed cause and never retry corrupt data.
                        self.protocol_failure
                            .get_or_insert("invalid MSF catalog object");
                        self.cancel_pull_requests();
                    }
                    if independent {
                        self.pending_events
                            .push(MoqClientEngineEvent::ObjectRejected {
                                error: Arc::new(error),
                                needs_video_keyframe: false,
                            });
                    } else {
                        self.reject_object(error, track, location.group);
                    }
                }
            }
        }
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

#[cfg(test)]
mod tests;
