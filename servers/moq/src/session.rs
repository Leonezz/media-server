use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use moq_adapter::{
    egress::{MoqEgressEngine, MoqEgressEvent, MoqStandardTrackKind},
    ingest::MoqIngestEngine,
};
use moq_formats::{
    primitives::{
        FullTrackName, GroupId, Location, ObjectId, RequestId, SubscriberPriority, TrackAlias,
        TrackNamespace,
    },
    transport::{
        error_codes::RequestErrorCode,
        messages::{
            FetchMode, FetchRequest, PublishNamespaceRequest, PublishRequest, SubscribeRequest,
        },
        params::{GroupOrder, MessageParameter, SubscriptionFilter},
    },
};
use observability::ObservabilityHub;
use quinn_proto::{Connection, ConnectionEvent, ConnectionHandle, EndpointEvent, Transmit};
use server_utils::auth::{
    AuthAction, AuthCredential, AuthProtocol, AuthRequest, SharedAuthMiddleware,
};
use stream_center::{
    control::StreamControl,
    events::{EndpointInfo, PublishResponse, StreamCenterEvent, StreamTrackIds, SubscribeResponse},
    gop::MediaFrame,
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier},
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
    time,
};
use uuid::Uuid;

use crate::{
    engine::{
        connection_driver::QuicMoqConnectionDriver,
        moqt_engine::{MoqtEngineConfig, MoqtSessionEvent},
    },
    obs::{MoqSessionObs, MoqSessionRole, MoqTrackSnapshot},
};

pub enum SessionInput {
    ConnectionEvent(Box<ConnectionEvent>),
    Shutdown,
}

pub struct EndpointFeedback {
    pub handle: ConnectionHandle,
    pub event: EndpointEvent,
}

struct ActiveSubscriberTrack {
    request_id: RequestId,
    track_kind: MoqStandardTrackKind,
    track_alias: TrackAlias,
    group_order: GroupOrder,
    waiting_initial_catalog: bool,
    groups_sent: u64,
    objects_sent: u64,
    bytes_sent: u64,
}

struct EgressStreamBinding {
    stream_id: StreamIdentifier,
    subscribe_id: Uuid,
    media_rx: mpsc::Receiver<MediaFrame>,
    control_tx: mpsc::Sender<StreamControl>,
    packager: MoqEgressEngine,
    subscribed_tracks: Vec<ActiveSubscriberTrack>,
}

struct IngestTrackStats {
    name: String,
    alias: u64,
    codec: Option<String>,
    last_group: Option<GroupId>,
    groups_rx: u64,
    objects_rx: u64,
    bytes_rx: u64,
}

struct IngestStreamBinding {
    stream_id: StreamIdentifier,
    namespace: TrackNamespace,
    frame_tx: mpsc::Sender<MediaFrame>,
    control_rx: mpsc::Receiver<StreamControl>,
    depackager: MoqIngestEngine,
    subscribed_track_names: HashSet<String>,
    track_stats: HashMap<String, IngestTrackStats>,
}

const STREAM_CENTER_OP_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_CENTER_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);

pub struct MoqSessionTask {
    session_id: String,
    handle: ConnectionHandle,
    peer_addr: SocketAddr,
    udp_v4: Option<Arc<UdpSocket>>,
    udp_v6: Option<Arc<UdpSocket>>,
    driver: QuicMoqConnectionDriver,
    rx: mpsc::Receiver<SessionInput>,
    ep_tx: mpsc::UnboundedSender<EndpointFeedback>,
    stream_center_tx: mpsc::UnboundedSender<StreamCenterEvent>,
    auth: SharedAuthMiddleware,
    obs_hub: ObservabilityHub,
    obs: Option<MoqSessionObs>,

    session_path: Option<String>,
    egress: Option<EgressStreamBinding>,
    ingest: Option<IngestStreamBinding>,
}

impl MoqSessionTask {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        handle: ConnectionHandle,
        peer_addr: SocketAddr,
        conn: Connection,
        wt_path_prefix: String,
        moqt_cfg: MoqtEngineConfig,
        udp_v4: Option<Arc<UdpSocket>>,
        udp_v6: Option<Arc<UdpSocket>>,
        rx: mpsc::Receiver<SessionInput>,
        ep_tx: mpsc::UnboundedSender<EndpointFeedback>,
        stream_center_tx: mpsc::UnboundedSender<StreamCenterEvent>,
        auth: SharedAuthMiddleware,
        obs_hub: ObservabilityHub,
    ) -> Self {
        Self {
            session_id: format!("moq-{}", Uuid::new_v4()),
            handle,
            peer_addr,
            udp_v4,
            udp_v6,
            driver: QuicMoqConnectionDriver::new(conn, wt_path_prefix, moqt_cfg),
            rx,
            ep_tx,
            stream_center_tx,
            auth,
            obs_hub,
            obs: None,
            session_path: None,
            egress: None,
            ingest: None,
        }
    }

    pub async fn run(mut self) {
        let mut tx_buf = Vec::with_capacity(65536);
        let mut stats_tick = time::interval(Duration::from_millis(250));
        stats_tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

        let mut close_reason = "closed".to_owned();

        // Initial drive for server handshake flight
        let (terminated, mut next_deadline) =
            self.step_and_flush(&mut tx_buf, &mut close_reason).await;
        if terminated {
            self.cleanup(&close_reason).await;
            return;
        }

        loop {
            let sleep_fut = async {
                match next_deadline {
                    Some(dl) => time::sleep_until(time::Instant::from_std(dl)).await,
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                biased;

                maybe_in = self.rx.recv() => {
                    match maybe_in {
                        Some(SessionInput::ConnectionEvent(ev)) => {
                            self.driver.handle_connection_event(*ev);
                        }
                        Some(SessionInput::Shutdown) | None => {
                            close_reason = "server_shutdown".to_owned();
                            break;
                        }
                    }
                }
                maybe_frame = recv_egress_frame(&mut self.egress) => {
                    if let Some(frame) = maybe_frame {
                        self.handle_egress_media_batch(frame);
                    } else {
                        // Upstream stream ended
                        close_reason = "upstream_ended".to_owned();
                        break;
                    }
                }
                maybe_ctrl = recv_ingest_control(&mut self.ingest) => {
                    if let Some(StreamControl::RequestKeyFrame) = maybe_ctrl {
                        tracing::debug!(session = %self.session_id, "forwarding keyframe request to MoQ publisher");
                    }
                }
                () = sleep_fut => {
                    self.driver.handle_timeout(Instant::now());
                }
                _ = stats_tick.tick() => {
                    self.sample_telemetry(Instant::now(), false);
                }
            }

            let (done, dl) = self.step_and_flush(&mut tx_buf, &mut close_reason).await;
            next_deadline = dl;
            if done {
                break;
            }
        }

        self.cleanup(&close_reason).await;
    }

    /// Drive Sans-I/O engines, process high-level MOQT events, and transmit outgoing UDP datagrams.
    /// Returns `(terminated, next_timeout)`.
    async fn step_and_flush(
        &mut self,
        tx_buf: &mut Vec<u8>,
        close_reason: &mut String,
    ) -> (bool, Option<Instant>) {
        let mut last_deadline;
        loop {
            let now = Instant::now();
            let poll = self.driver.drive(now);
            last_deadline = poll.next_timeout;

            // Register observability node as soon as TLS ALPN negotiation completes
            if self.obs.is_none()
                && let Some(ul_kind) = self.driver.underlay_kind()
            {
                let ver = self
                    .driver
                    .negotiated_version()
                    .map_or_else(|| "unknown".to_owned(), |v| v.to_string());
                self.obs = Some(MoqSessionObs::register(
                    &self.obs_hub,
                    self.session_id.clone(),
                    ul_kind,
                    self.driver.alpn().to_owned(),
                    ver,
                    self.peer_addr,
                ));
            }

            for ep_ev in poll.endpoint_events {
                let is_drained = ep_ev.is_drained();
                let _ = self.ep_tx.send(EndpointFeedback {
                    handle: self.handle,
                    event: ep_ev,
                });
                if is_drained {
                    if let Some(r) = poll.close_reason {
                        *close_reason = r;
                    }
                    return (true, None);
                }
            }

            let had_moqt_events = !poll.moqt_events.is_empty();
            for ev in poll.moqt_events {
                self.process_moqt_event(now, ev).await;
            }
            if had_moqt_events {
                self.sample_telemetry(now, true);
            }

            self.flush_udp_transmits(Instant::now(), tx_buf).await;

            if poll.is_closed {
                if let Some(r) = poll.close_reason {
                    *close_reason = r;
                }
                return (true, None);
            }

            if !had_moqt_events {
                break;
            }
        }

        (false, last_deadline)
    }

    async fn flush_udp_transmits(&mut self, now: Instant, tx_buf: &mut Vec<u8>) {
        while let Some(transmit) = self.driver.poll_transmit(now, 1, tx_buf) {
            self.send_udp_transmit(&transmit, tx_buf).await;
        }
    }

    async fn send_udp_transmit(&self, transmit: &Transmit, buf: &[u8]) {
        let payload = &buf[..transmit.size];
        match transmit.destination.ip() {
            IpAddr::V4(_) => {
                if let Some(sock) = &self.udp_v4 {
                    let _ = sock.send_to(payload, transmit.destination).await;
                }
            }
            IpAddr::V6(_) => {
                if let Some(sock) = &self.udp_v6 {
                    let _ = sock.send_to(payload, transmit.destination).await;
                } else if let Some(sock) = &self.udp_v4 {
                    let _ = sock.send_to(payload, transmit.destination).await;
                }
            }
        }
    }

    async fn process_moqt_event(&mut self, now: Instant, ev: MoqtSessionEvent) {
        match ev {
            MoqtSessionEvent::SetupCompleted {
                version,
                path,
                peer_implementation,
            } => {
                self.session_path = path.clone();
                if let Some(obs) = &mut self.obs {
                    obs.on_setup_completed(now, version.to_string(), path, peer_implementation);
                }
            }
            MoqtSessionEvent::PublishNamespaceRequested { request, .. } => {
                self.on_publish_namespace(request).await;
            }
            MoqtSessionEvent::PublishRequested { request, .. } => {
                self.on_publish_track(request).await;
            }
            MoqtSessionEvent::SubscribeRequested { request, .. } => {
                self.on_subscribe_track(request).await;
            }
            MoqtSessionEvent::FetchRequested { request, .. } => {
                self.on_fetch_track(request).await;
            }
            MoqtSessionEvent::ServerSubscribeAccepted { track, .. } => {
                tracing::debug!(
                    session = %self.session_id,
                    %track,
                    "upstream MoQ publisher accepted server SUBSCRIBE"
                );
            }
            MoqtSessionEvent::InboundObject {
                track,
                track_alias,
                group_id,
                object_id,
                properties,
                payload,
                ..
            } => {
                self.on_inbound_object(
                    now,
                    track,
                    track_alias,
                    group_id,
                    object_id,
                    properties,
                    payload,
                )
                .await;
            }
            MoqtSessionEvent::SubscriberRequestedNewGroup { .. } => {
                if let Some(eg) = &self.egress {
                    let _ = eg.control_tx.try_send(StreamControl::RequestKeyFrame);
                }
            }
            MoqtSessionEvent::RequestCancelled { request_id } => {
                if let Some(eg) = &mut self.egress {
                    eg.subscribed_tracks.retain(|t| t.request_id != request_id);
                }
            }
            MoqtSessionEvent::FetchAccepted { .. }
            | MoqtSessionEvent::PublishNamespaceAccepted { .. }
            | MoqtSessionEvent::PublishAccepted { .. }
            | MoqtSessionEvent::RequestRejected { .. }
            | MoqtSessionEvent::InboundFetchObject { .. }
            | MoqtSessionEvent::FetchStreamFinished { .. }
            | MoqtSessionEvent::GoawayReceived { .. } => {}
        }
    }

    async fn on_publish_namespace(&mut self, req: PublishNamespaceRequest) {
        let Some(stream_id) = self.resolve_stream_id(&req.namespace) else {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::NotSupported,
                    "namespace must be ['yams', app, stream] or [app, stream]",
                );
            }
            return;
        };

        if !self
            .authorize_action(AuthAction::Publish, &stream_id, &req.parameters)
            .await
        {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::Unauthorized,
                    "publish unauthorized",
                );
            }
            return;
        }

        if let Err(reason) = self.ensure_ingest_binding(&stream_id, &req.namespace).await {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(req.request_id, RequestErrorCode::InternalError, reason);
            }
            return;
        }

        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.accept_publish_namespace(req.request_id);
            // Automatically subscribe to publisher's catalog track first
            let cat_track =
                FullTrackName::new(req.namespace.clone(), FullTrackName::CATALOG_TRACK_NAME);
            if moqt
                .send_server_subscribe(cat_track, SubscriberPriority(0))
                .is_some()
                && let Some(ing) = &mut self.ingest
            {
                ing.subscribed_track_names
                    .insert(FullTrackName::CATALOG_TRACK_NAME.to_owned());
            }
        }
    }

    async fn on_publish_track(&mut self, req: PublishRequest) {
        let Some(stream_id) = self.resolve_stream_id(&req.track.namespace) else {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::NotSupported,
                    "invalid namespace",
                );
            }
            return;
        };

        if !self
            .authorize_action(AuthAction::Publish, &stream_id, &req.parameters)
            .await
        {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::Unauthorized,
                    "publish unauthorized",
                );
            }
            return;
        }

        if let Err(reason) = self
            .ensure_ingest_binding(&stream_id, &req.track.namespace)
            .await
        {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(req.request_id, RequestErrorCode::InternalError, reason);
            }
            return;
        }

        if let Some(ing) = &mut self.ingest {
            ing.subscribed_track_names.insert(req.track.name.clone());
        }
        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.accept_publish(req.request_id, req.track, req.track_alias);
        }
    }

    async fn ensure_ingest_binding(
        &mut self,
        stream_id: &StreamIdentifier,
        namespace: &TrackNamespace,
    ) -> Result<(), String> {
        if self.ingest.is_some() {
            return Ok(());
        }
        let mut ctx = HashMap::new();
        ctx.insert("session_id".to_owned(), self.session_id.clone());
        ctx.insert("peer_addr".to_owned(), self.peer_addr.to_string());

        let (res_tx, res_rx) = oneshot::channel();
        self.stream_center_tx
            .send(StreamCenterEvent::Publish {
                protocol: PublishProtocol::MoQ,
                stream_id: stream_id.clone(),
                endpoint: EndpointInfo::new(Some(self.session_id.clone()), Some(self.peer_addr)),
                track_ids: Box::new(StreamTrackIds::default()),
                context: ctx,
                result_sender: res_tx,
            })
            .map_err(|_| "StreamCenter unavailable".to_owned())?;

        let PublishResponse {
            frame_sender,
            control_receiver,
        } = time::timeout(STREAM_CENTER_OP_TIMEOUT, res_rx)
            .await
            .map_err(|_| "StreamCenter publish timed out".to_owned())?
            .map_err(|_| "StreamCenter publish canceled".to_owned())?
            .map_err(|e| e.to_string())?;

        if let Some(obs) = &mut self.obs {
            obs.on_stream_bound(MoqSessionRole::Publish, &stream_id.to_string());
        }

        self.ingest = Some(IngestStreamBinding {
            stream_id: stream_id.clone(),
            namespace: namespace.clone(),
            frame_tx: frame_sender,
            control_rx: control_receiver,
            depackager: MoqIngestEngine::new(),
            subscribed_track_names: HashSet::new(),
            track_stats: HashMap::new(),
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn on_inbound_object(
        &mut self,
        now: Instant,
        track: FullTrackName,
        track_alias: TrackAlias,
        group_id: GroupId,
        object_id: ObjectId,
        properties: Vec<moq_formats::loc::LocProperty>,
        payload: tokio_util::bytes::Bytes,
    ) {
        let Some(ing) = &mut self.ingest else {
            return;
        };

        let payload_len = payload.len();
        if let Some(obs) = &self.obs {
            obs.on_media_bytes(now, payload_len, None);
        }

        let stat = ing
            .track_stats
            .entry(track.name.clone())
            .or_insert_with(|| IngestTrackStats {
                name: track.name.clone(),
                alias: track_alias.0,
                codec: None,
                last_group: None,
                groups_rx: 0,
                objects_rx: 0,
                bytes_rx: 0,
            });
        stat.alias = track_alias.0;
        if stat.last_group != Some(group_id) {
            stat.last_group = Some(group_id);
            stat.groups_rx += 1;
        }
        stat.objects_rx += 1;
        stat.bytes_rx += payload_len as u64;

        match ing
            .depackager
            .on_media_object(&track.name, group_id, object_id, &properties, payload)
        {
            Ok(frames) => {
                // Update codec labels in track stats from parsed catalog
                if let Some(cat) = ing.depackager.catalog() {
                    for ct in &cat.tracks {
                        if let Some(st) = ing.track_stats.get_mut(&ct.name) {
                            st.codec = ct.codec.as_ref().map(ToString::to_string);
                        }
                    }
                }

                // Subscribe to any newly discovered media tracks declared in catalog
                if track.name == FullTrackName::CATALOG_TRACK_NAME {
                    let declared = ing.depackager.declared_media_track_names();
                    let ns = ing.namespace.clone();
                    for tname in declared {
                        if ing.subscribed_track_names.insert(tname.clone())
                            && let Some(moqt) = self.driver.moqt_mut()
                        {
                            let prio = if tname.contains("audio") {
                                SubscriberPriority(32)
                            } else {
                                SubscriberPriority(64)
                            };
                            let _ = moqt
                                .send_server_subscribe(FullTrackName::new(ns.clone(), tname), prio);
                        }
                    }
                }

                for frame in frames {
                    let _ = ing.frame_tx.send(frame).await;
                }
            }
            Err(e) => {
                tracing::warn!(
                    session = %self.session_id,
                    track = %track,
                    "failed to depackage inbound MoQ object: {e}"
                );
            }
        }
    }

    async fn on_subscribe_track(&mut self, req: SubscribeRequest) {
        let Some(stream_id) = self.resolve_stream_id(&req.track.namespace) else {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::TrackDoesNotExist,
                    "invalid namespace",
                );
            }
            return;
        };

        let Some(track_kind) = MoqStandardTrackKind::from_track_name(&req.track.name) else {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::TrackDoesNotExist,
                    format!("unknown track '{}'", req.track.name),
                );
            }
            return;
        };

        if !self
            .authorize_action(AuthAction::Play, &stream_id, &req.parameters)
            .await
        {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::Unauthorized,
                    "subscribe unauthorized",
                );
            }
            return;
        }

        if let Err(reason) = self.ensure_egress_binding(&stream_id).await {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(req.request_id, RequestErrorCode::TrackDoesNotExist, reason);
            }
            return;
        }

        let group_order = req.group_order();
        let filter = req.filter();
        let Some(moqt) = self.driver.moqt_mut() else {
            return;
        };
        let alias = moqt.accept_subscribe(
            req.request_id,
            &req.track,
            track_kind.default_publisher_priority(),
        );

        let Some(eg) = &mut self.egress else {
            return;
        };

        let mut sub_entry = ActiveSubscriberTrack {
            request_id: req.request_id,
            track_kind,
            track_alias: alias,
            group_order,
            waiting_initial_catalog: false,
            groups_sent: 0,
            objects_sent: 0,
            bytes_sent: 0,
        };

        match track_kind {
            MoqStandardTrackKind::Catalog => {
                if let Some(cat_obj) = eg.packager.latest_catalog_object().cloned() {
                    sub_entry.groups_sent = 1;
                    sub_entry.objects_sent = 1;
                    sub_entry.bytes_sent = cat_obj.payload.len() as u64;
                    moqt.send_subgroup_object(alias, &cat_obj, group_order);
                } else {
                    sub_entry.waiting_initial_catalog = true;
                }
            }
            MoqStandardTrackKind::Video | MoqStandardTrackKind::Audio => {
                if filter != SubscriptionFilter::NextGroupStart {
                    let bootstrap = eg.packager.latest_cached_group(track_kind);
                    if !bootstrap.is_empty() {
                        sub_entry.groups_sent += 1;
                        for obj in &bootstrap {
                            sub_entry.objects_sent += 1;
                            sub_entry.bytes_sent += obj.payload.len() as u64;
                            moqt.send_subgroup_object(alias, obj, group_order);
                        }
                    }
                }
            }
        }

        eg.subscribed_tracks.push(sub_entry);
    }

    async fn on_fetch_track(&mut self, req: FetchRequest) {
        let (track_kind, start, end) = match &req.mode {
            FetchMode::Standalone { track, start, end } => {
                let Some(stream_id) = self.resolve_stream_id(&track.namespace) else {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_request(
                            req.request_id,
                            RequestErrorCode::TrackDoesNotExist,
                            "invalid namespace",
                        );
                    }
                    return;
                };
                if !self
                    .authorize_action(AuthAction::Play, &stream_id, &req.parameters)
                    .await
                {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_request(
                            req.request_id,
                            RequestErrorCode::Unauthorized,
                            "fetch unauthorized",
                        );
                    }
                    return;
                }
                if self.ensure_egress_binding(&stream_id).await.is_err() {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_request(
                            req.request_id,
                            RequestErrorCode::TrackDoesNotExist,
                            "stream not found",
                        );
                    }
                    return;
                }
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
                let Some(eg) = &self.egress else {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_request(
                            req.request_id,
                            RequestErrorCode::InvalidJoiningRequestId,
                            "no active subscription",
                        );
                    }
                    return;
                };
                let Some(sub) = eg
                    .subscribed_tracks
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
                let largest = eg
                    .packager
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
                let Some(eg) = &self.egress else {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_request(
                            req.request_id,
                            RequestErrorCode::InvalidJoiningRequestId,
                            "no active subscription",
                        );
                    }
                    return;
                };
                let Some(sub) = eg
                    .subscribed_tracks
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
                let largest = eg
                    .packager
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

        let Some(eg) = &self.egress else {
            return;
        };
        let objs = eg.packager.fetch_range(track_kind, start, end);
        let end_loc = objs.last().map_or(end, |o| Location {
            group: o.group_id,
            object: o.object_id,
        });
        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.fulfill_fetch(req.request_id, req.group_order, end_loc, &objs);
        }
    }

    async fn ensure_egress_binding(&mut self, stream_id: &StreamIdentifier) -> Result<(), String> {
        if let Some(existing) = &mut self.egress {
            // Drain any immediately queued frames so catalog/GOP cache is up to date
            while let Ok(frame) = existing.media_rx.try_recv() {
                let _ = existing.packager.push_frame(&frame);
            }
            return Ok(());
        }

        // Query StreamCenter::Describe first so we immediately synthesize MSF Catalog even before the next live frame arrives!
        let mut packager = MoqEgressEngine::new(2);
        let (desc_tx, desc_rx) = oneshot::channel();
        if self
            .stream_center_tx
            .send(StreamCenterEvent::Describe {
                stream_id: stream_id.clone(),
                result_sender: desc_tx,
            })
            .is_ok()
            && let Ok(Ok(Ok(desc))) = time::timeout(STREAM_CENTER_OP_TIMEOUT, desc_rx).await
        {
            if let Some(vcfg) = desc.video_config {
                let _ = packager.push_frame(&MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(vcfg),
                    layer_id: None,
                });
            }
            if let Some(acfg) = desc.audio_conifg
                && let Ok(afmt) = acfg.audio_format()
            {
                let _ = packager.push_frame(&MediaFrame::AudioConfig {
                    timestamp_nano: 0,
                    audio_format: afmt,
                    config: Box::new(acfg),
                });
            }
        }

        let mut ctx = HashMap::new();
        ctx.insert("session_id".to_owned(), self.session_id.clone());
        ctx.insert("peer_addr".to_owned(), self.peer_addr.to_string());
        ctx.insert("backtraceGopCnt".to_owned(), "1".to_owned());

        let (sub_tx, sub_rx) = oneshot::channel();
        self.stream_center_tx
            .send(StreamCenterEvent::Subscribe {
                stream_id: stream_id.clone(),
                protocol: PlayProtocol::MoQ,
                endpoint: EndpointInfo::new(Some(self.session_id.clone()), Some(self.peer_addr)),
                context: ctx,
                result_sender: sub_tx,
            })
            .map_err(|_| "StreamCenter unavailable".to_owned())?;

        let SubscribeResponse {
            subscribe_id,
            mut media_receiver,
            control_sender,
            ..
        } = time::timeout(STREAM_CENTER_OP_TIMEOUT, sub_rx)
            .await
            .map_err(|_| "StreamCenter subscribe timed out".to_owned())?
            .map_err(|_| "StreamCenter subscribe canceled".to_owned())?
            .map_err(|e| e.to_string())?;

        while let Ok(frame) = media_receiver.try_recv() {
            let _ = packager.push_frame(&frame);
        }
        if packager
            .largest_location(MoqStandardTrackKind::Video)
            .is_none()
            && packager
                .largest_location(MoqStandardTrackKind::Audio)
                .is_none()
            && let Ok(Some(first)) =
                tokio::time::timeout(Duration::from_millis(60), media_receiver.recv()).await
        {
            let _ = packager.push_frame(&first);
            while let Ok(frame) = media_receiver.try_recv() {
                let _ = packager.push_frame(&frame);
            }
        }

        if let Some(obs) = &mut self.obs {
            obs.on_stream_bound(MoqSessionRole::Play, &stream_id.to_string());
        }

        self.egress = Some(EgressStreamBinding {
            stream_id: stream_id.clone(),
            subscribe_id,
            media_rx: media_receiver,
            control_tx: control_sender,
            packager,
            subscribed_tracks: Vec::new(),
        });
        Ok(())
    }

    fn handle_egress_media_batch(&mut self, first_frame: MediaFrame) {
        const MAX_NORMAL_BATCH: usize = 32;
        const LAG_FAST_FORWARD_THRESHOLD: usize = 180;

        let mut batch = Vec::with_capacity(MAX_NORMAL_BATCH);
        batch.push(first_frame);

        if let Some(eg) = &mut self.egress {
            let pending = eg.media_rx.len();
            let drain_limit = if pending > LAG_FAST_FORWARD_THRESHOLD {
                pending.min(2048)
            } else {
                pending.min(MAX_NORMAL_BATCH - 1)
            };
            for _ in 0..drain_limit {
                match eg.media_rx.try_recv() {
                    Ok(f) => batch.push(f),
                    Err(_) => break,
                }
            }
            if pending > LAG_FAST_FORWARD_THRESHOLD {
                if let Some(last_kf_idx) = batch.iter().rposition(MediaFrame::is_video_key_frame) {
                    let mut compacted = Vec::with_capacity(batch.len() - last_kf_idx + 4);
                    for (idx, f) in batch.into_iter().enumerate() {
                        if idx >= last_kf_idx || f.is_sequence_header() || f.is_metadata() {
                            compacted.push(f);
                        }
                    }
                    batch = compacted;
                } else if pending > LAG_FAST_FORWARD_THRESHOLD * 2 {
                    let _ = eg.control_tx.try_send(StreamControl::RequestKeyFrame);
                }
            }
        }

        for frame in batch {
            self.handle_egress_media_frame(frame);
        }
    }

    fn handle_egress_media_frame(&mut self, frame: MediaFrame) {
        let now = Instant::now();
        let ingested = frame.ingested_at();
        let Some(eg) = &mut self.egress else {
            return;
        };
        let Ok(events) = eg.packager.push_frame(&frame) else {
            return;
        };
        let Some(moqt) = self.driver.moqt_mut() else {
            return;
        };

        for ev in events {
            match ev {
                MoqEgressEvent::GroupEnded { track, group_id } => {
                    for sub in &eg.subscribed_tracks {
                        if sub.track_kind == track {
                            moqt.finish_subgroup(sub.track_alias, group_id);
                        }
                    }
                }
                MoqEgressEvent::Object(obj) => {
                    let mut delivered_bytes = 0usize;
                    for sub in &mut eg.subscribed_tracks {
                        if sub.track_kind == obj.track {
                            sub.waiting_initial_catalog = false;
                            if obj.object_id.0 == 0 {
                                sub.groups_sent += 1;
                            }
                            sub.objects_sent += 1;
                            sub.bytes_sent += obj.payload.len() as u64;
                            delivered_bytes += obj.payload.len();
                            moqt.send_subgroup_object(sub.track_alias, &obj, sub.group_order);
                        }
                    }
                    if delivered_bytes > 0
                        && let Some(obs) = &self.obs
                    {
                        obs.on_media_bytes(now, delivered_bytes, ingested);
                    }
                }
            }
        }
    }

    fn resolve_stream_id(&self, namespace: &TrackNamespace) -> Option<StreamIdentifier> {
        if let Some((app, stream_name)) = namespace.to_yams_stream()
            && !app.is_empty()
            && !stream_name.is_empty()
        {
            return Some(StreamIdentifier {
                app: app.to_owned(),
                stream_name: stream_name.to_owned(),
            });
        }
        // Fallback: parse WebTransport / SETUP path `/moq/<app>/<stream>`
        let path = self.session_path.as_deref()?;
        let clean = path.split('?').next().unwrap_or(path).trim_matches('/');
        let parts: Vec<&str> = clean.split('/').collect();
        match parts.as_slice() {
            [_, app, stream] => Some(StreamIdentifier {
                app: (*app).to_owned(),
                stream_name: (*stream).to_owned(),
            }),
            [app, stream] => Some(StreamIdentifier {
                app: (*app).to_owned(),
                stream_name: (*stream).to_owned(),
            }),
            _ => None,
        }
    }

    async fn authorize_action(
        &self,
        action: AuthAction,
        stream_id: &StreamIdentifier,
        params: &[MessageParameter],
    ) -> bool {
        let mut cred = AuthCredential::None;
        for p in params {
            if let MessageParameter::AuthorizationToken(
                moq_formats::transport::params::AuthToken::UseValue { token_value, .. }
                | moq_formats::transport::params::AuthToken::Register { token_value, .. },
            ) = p
                && let Ok(s) = std::str::from_utf8(token_value)
            {
                cred = AuthCredential::Bearer(s.to_owned());
                break;
            }
        }
        if cred == AuthCredential::None
            && let Some(path) = &self.session_path
            && let Some((_, q)) = path.split_once('?')
        {
            let qmap: HashMap<String, String> = q
                .split('&')
                .filter_map(|kv| kv.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
            cred = AuthCredential::from_query_params(&qmap);
        }

        let req = AuthRequest::new(AuthProtocol::Moq, action)
            .with_stream(&stream_id.app, &stream_id.stream_name)
            .with_peer_addr(Some(self.peer_addr))
            .with_credential(cred);

        self.auth.authenticate(&req).await.is_allowed()
    }

    fn sample_telemetry(&mut self, now: Instant, force: bool) {
        let Some(obs) = &mut self.obs else {
            return;
        };
        let rtt = self.driver.rtt();
        let stats = self.driver.connection().stats();
        let (req_rx, req_tx, groups_reset) = self.driver.moqt().map_or((0, 0, 0), |m| {
            (m.requests_rx(), m.requests_tx(), m.groups_reset_dropped())
        });

        let mut tracks = Vec::new();
        let mut namespaces = Vec::new();
        let mut active_subs = 0usize;
        let mut active_pubs = 0usize;

        if let Some(eg) = &self.egress {
            active_subs = eg.subscribed_tracks.len();
            for sub in &eg.subscribed_tracks {
                tracks.push(MoqTrackSnapshot {
                    name: sub.track_kind.track_name().to_owned(),
                    direction: "outbound".to_owned(),
                    alias: sub.track_alias.0,
                    codec: None,
                    groups_total: sub.groups_sent,
                    objects_total: sub.objects_sent,
                    bytes_total: sub.bytes_sent,
                });
            }
        }

        if let Some(ing) = &self.ingest {
            namespaces.push(ing.namespace.to_string());
            active_pubs = ing.track_stats.len();
            for st in ing.track_stats.values() {
                tracks.push(MoqTrackSnapshot {
                    name: st.name.clone(),
                    direction: "inbound".to_owned(),
                    alias: st.alias,
                    codec: st.codec.clone(),
                    groups_total: st.groups_rx,
                    objects_total: st.objects_rx,
                    bytes_total: st.bytes_rx,
                });
            }
        }

        obs.sample_quic_and_tracks(
            now,
            force,
            rtt,
            &stats,
            req_rx,
            req_tx,
            active_subs,
            active_pubs,
            &namespaces,
            groups_reset,
            &tracks,
        );
    }

    async fn cleanup(mut self, reason: &str) {
        self.sample_telemetry(Instant::now(), true);
        if let Some(eg) = self.egress.take() {
            let (tx, rx) = oneshot::channel();
            let _ = self.stream_center_tx.send(StreamCenterEvent::Unsubscribe {
                stream_id: eg.stream_id,
                uuid: eg.subscribe_id,
                result_sender: tx,
            });
            let _ = time::timeout(STREAM_CENTER_CLEANUP_TIMEOUT, rx).await;
        }
        if let Some(ing) = self.ingest.take() {
            let (tx, rx) = oneshot::channel();
            let _ = self.stream_center_tx.send(StreamCenterEvent::Unpublish {
                stream_id: ing.stream_id,
                result_sender: tx,
            });
            let _ = time::timeout(STREAM_CENTER_CLEANUP_TIMEOUT, rx).await;
        }
        if let Some(obs) = self.obs.take() {
            obs.close(reason);
        }
    }
}

async fn recv_egress_frame(egress: &mut Option<EgressStreamBinding>) -> Option<MediaFrame> {
    match egress {
        Some(eg) => eg.media_rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn recv_ingest_control(ingest: &mut Option<IngestStreamBinding>) -> Option<StreamControl> {
    match ingest {
        Some(ing) => ing.control_rx.recv().await,
        None => std::future::pending().await,
    }
}
