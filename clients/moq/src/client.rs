//! Async single-loop Tokio Media over QUIC (`Raw QUIC` & `WebTransport/H3`) client (`MoqClient<T>`).
//!
//! Drives the pure Sans-I/O [`MoqClientEngine`] over a single bound UDP socket using one flat
//! `tokio::select!` event loop (no split send/recv tasks or interior socket locks).

use std::{
    future::pending,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use client_utils::{
    sink::{ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, TokioMpscMediaSink},
    tap::{NoopTap, WireTap},
};
use media_core::MediaFrame;
use moq_formats::{
    primitives::{ALPN_H3, ALPN_MOQT, ALPN_MOQT_DRAFT23, Location},
    transport::{
        messages::FetchMode,
        params::{AuthToken, GroupOrder, SubscriptionFilter},
    },
};
use moq_proto::{
    connection_driver::ConnectionClose,
    moqt_engine::MoqtEngineConfig,
    tls::{MoqCertVerification, build_quic_client_config},
    underlay_engine::MoqUnderlayKind,
};
use tokio::{
    net::{UdpSocket, lookup_host},
    sync::mpsc,
    time,
};
use tokio_util::bytes::BytesMut;

use crate::{
    engine::{
        MoqClientEngine, MoqClientEngineEvent, MoqClientEngineParams, MoqFetchBatch,
        MoqPublishMode, MoqSessionMode, PublishDrain,
    },
    errors::{MoqClientError, MoqClientResult},
    url::MoqTargetUrl,
};

/// Underlay selection policy when establishing a QUIC connection to a MoQ server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MoqUnderlayPreference {
    /// Derive underlay from URL scheme (`https://` & `wt://` -> `WebTransport`; `moqt://`, `moq://`, `quic://` -> `RawQuic`).
    #[default]
    AutoUrl,
    /// Force native Raw QUIC (`ALPN: moqt`, `moqt-23`).
    RawQuic,
    /// Force WebTransport over HTTP/3 (`ALPN: h3`).
    WebTransport,
}

impl MoqUnderlayPreference {
    pub const fn resolve(self, url_default: MoqUnderlayKind) -> MoqUnderlayKind {
        match self {
            Self::AutoUrl => url_default,
            Self::RawQuic => MoqUnderlayKind::RawQuic,
            Self::WebTransport => MoqUnderlayKind::WebTransport,
        }
    }
}

/// Extended control commands for active MoQ pull sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoqControl {
    /// Standard cross-protocol control (`Stop`, `RequestKeyFrame`, `SelectLayer`).
    Client(ClientControl),
    /// Issue an in-session MOQT `FETCH` (`Standalone`, `RelativeJoining`, or `AbsoluteJoining`).
    Fetch {
        mode: FetchMode,
        group_order: GroupOrder,
    },
}

impl From<ClientControl> for MoqControl {
    fn from(value: ClientControl) -> Self {
        Self::Client(value)
    }
}

#[derive(Debug, Clone)]
pub struct MoqClientConfig {
    pub session: client_utils::sink::SessionOptions,
    pub underlay: MoqUnderlayPreference,
    pub cert_verification: MoqCertVerification,
    pub sni_server_name_override: Option<String>,
    pub bind_address: Option<SocketAddr>,
    /// Native USE_VALUE credential, sent only on requests for the selected namespace.
    pub auth: Option<AuthToken>,
    pub setup_timeout: Duration,
    pub idle_timeout: Duration,
    pub keep_alive_interval: Option<Duration>,
    pub max_pending_video_groups: NonZeroUsize,
    pub want_video: bool,
    pub want_audio: bool,
    pub subscription_filter: SubscriptionFilter,
    pub group_order: GroupOrder,
    pub publish_mode: MoqPublishMode,
    pub audio_over_datagram: bool,
}

impl Default for MoqClientConfig {
    fn default() -> Self {
        Self {
            session: Default::default(),
            underlay: MoqUnderlayPreference::AutoUrl,
            cert_verification: MoqCertVerification::SkipVerification,
            sni_server_name_override: None,
            bind_address: None,
            auth: None,
            setup_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(30),
            keep_alive_interval: Some(Duration::from_secs(10)),
            max_pending_video_groups: moq_proto::moqt_engine::DEFAULT_PENDING_VIDEO_GROUPS,
            want_video: true,
            want_audio: true,
            subscription_filter: SubscriptionFilter::LatestObject,
            group_order: GroupOrder::Ascending,
            publish_mode: MoqPublishMode::PublishTracks,
            audio_over_datagram: false,
        }
    }
}

impl MoqClientConfig {
    /// Configure W3C WebTransport `serverCertificateHashes` SHA-256 leaf fingerprint pinning.
    pub fn with_pinned_sha256_hashes(mut self, hashes: Vec<String>) -> Self {
        self.cert_verification = MoqCertVerification::PinnedSha256Hex(hashes);
        self
    }

    /// Configure standard X.509 CA chain verification against `roots`.
    pub fn with_root_store(mut self, roots: Arc<rustls::RootCertStore>) -> Self {
        self.cert_verification = MoqCertVerification::RootStore(roots);
        self
    }
}

/// Single-loop async Media over QUIC client supporting `Raw QUIC` and `WebTransport/H3`
/// pull (`SUBSCRIBE`), historical/joining `FETCH`, and push (`PUBLISH` & `PUBLISH_NAMESPACE`).
pub struct MoqClient<T: WireTap = NoopTap> {
    config: MoqClientConfig,
    tap: Arc<Mutex<T>>,
}

impl Default for MoqClient<NoopTap> {
    fn default() -> Self {
        Self::new(MoqClientConfig::default())
    }
}

impl MoqClient<NoopTap> {
    pub fn new(config: MoqClientConfig) -> Self {
        Self {
            config,
            tap: Arc::new(Mutex::new(NoopTap)),
        }
    }
}

impl<T: WireTap> MoqClient<T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> MoqClient<T2> {
        MoqClient {
            config: self.config,
            tap: Arc::new(Mutex::new(tap)),
        }
    }

    pub fn config(&self) -> &MoqClientConfig {
        &self.config
    }

    /// Pull live media (`SUBSCRIBE` `"catalog"` -> auto-subscribe `"video"` / `"audio"`) into a Tokio `MediaFrame` channel.
    pub async fn pull(
        &self,
        url: &str,
        frame_tx: mpsc::Sender<MediaFrame>,
        control_rx: Option<mpsc::Receiver<ClientControl>>,
    ) -> MoqClientResult<()> {
        self.pull_into_sink(url, TokioMpscMediaSink::new(frame_tx), control_rx)
            .await
    }

    /// Pull live media into any runtime-isolated [`FrameSink`].
    pub async fn pull_into_sink<S: FrameSink>(
        &self,
        url: &str,
        sink: S,
        control_rx: Option<mpsc::Receiver<ClientControl>>,
    ) -> MoqClientResult<()> {
        self.pull_loop(url, sink, control_rx).await
    }

    pub async fn pull_with_moq_control<S: FrameSink>(
        &self,
        url: &str,
        sink: S,
        control_rx: Option<mpsc::Receiver<MoqControl>>,
    ) -> MoqClientResult<()> {
        self.pull_loop(url, sink, control_rx).await
    }

    async fn pull_loop<S: FrameSink, C: Into<MoqControl> + Send>(
        &self,
        url: &str,
        sink: S,
        mut control_rx: Option<mpsc::Receiver<C>>,
    ) -> MoqClientResult<()> {
        let mut delivery =
            DeliveryDriver::new(sink, self.config.session.delivery, self.config.want_video)?;
        let mode = MoqSessionMode::PullSubscribe {
            want_video: self.config.want_video,
            want_audio: self.config.want_audio,
            filter: self.config.subscription_filter,
            group_order: self.config.group_order,
        };
        let setup_deadline = time::Instant::now()
            .checked_add(self.config.setup_timeout)
            .ok_or(moq_proto::errors::MoqProtoError::TimeoutOverflow("setup"))?
            .into_std();
        let mut early_controls = std::collections::VecDeque::new();
        let (udp, mut engine) = match await_setup_with_controls(
            setup_deadline,
            &self.config.session,
            &mut control_rx,
            &mut early_controls,
            "subscribe setup",
            self.bind_and_connect(url, mode),
        )
        .await?
        {
            SetupOutcome::Connected(pair) => pair,
            SetupOutcome::Stopped => return Ok(()),
        };
        for cmd in early_controls {
            match cmd {
                MoqControl::Client(ClientControl::Stop) => return Ok(()),
                MoqControl::Client(ClientControl::RequestKeyFrame) => {
                    let _ = engine.request_keyframe(Instant::now());
                }
                MoqControl::Client(ClientControl::SelectLayer(track_name)) => {
                    engine.select_video_track(Instant::now(), track_name);
                }
                MoqControl::Fetch { mode, group_order } => {
                    let _ = engine.send_fetch(Instant::now(), mode, group_order);
                }
            }
        }
        let mut tx_buf = Vec::with_capacity(65536);
        let mut rx_buf = vec![0u8; 65536];

        loop {
            self.flush_transmits(&udp, &mut engine, &mut tx_buf).await?;

            for ev in engine.poll_events() {
                match ev {
                    MoqClientEngineEvent::VideoTrack { active } => delivery.set_video_track(active),
                    MoqClientEngineEvent::Frame(item) => {
                        delivery.offer(item)?;
                    }
                    MoqClientEngineEvent::RequestRejected { code, .. } => {
                        engine.close(time::Instant::now().into_std(), "request rejected");
                        let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                        return Err(MoqClientError::RequestRejected { code });
                    }
                    MoqClientEngineEvent::ProtocolError(reason) => {
                        engine.close(time::Instant::now().into_std(), &reason);
                        let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                        return Err(moq_proto::errors::MoqProtoError::Protocol(reason).into());
                    }
                    MoqClientEngineEvent::Closed(reason) => {
                        let drained = drain_delivery_before_exit(
                            &self.config.session,
                            &mut delivery,
                            &mut control_rx,
                        )
                        .await;
                        return match reason {
                            ConnectionClose::UpstreamEnded
                                if engine.can_accept_clean_upstream_eof() =>
                            {
                                drained
                            }
                            _ => Err(MoqClientError::ConnectionClosed(reason)),
                        };
                    }
                    MoqClientEngineEvent::PublishFailed(error) => return Err(error.into()),
                    MoqClientEngineEvent::SetupCompleted { .. }
                    | MoqClientEngineEvent::FetchCompleted(_)
                    | MoqClientEngineEvent::PublishReady
                    | MoqClientEngineEvent::KeyframeRequested
                    | MoqClientEngineEvent::Goaway { .. } => {}
                }
            }

            let now = time::Instant::now().into_std();
            engine.drive(now);
            let mut next_deadline = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await?;
            if !engine.is_subscribe_setup_completed() {
                let now = time::Instant::now().into_std();
                if now >= setup_deadline {
                    engine.close(now, "subscribe setup timeout");
                    let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                    return Err(MoqClientError::Timeout("subscribe setup"));
                }
                next_deadline =
                    Some(next_deadline.map_or(setup_deadline, |d| d.min(setup_deadline)));
            }

            tokio::select! {
                _ = self.config.session.cancellation.cancelled() => {
                    engine.close(Instant::now(), "client cancelled");
                    let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                    return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                }

                result = delivery.progress() => match result? {
                    DeliveryProgress::Advanced => {}
                    DeliveryProgress::RequestKeyframe => { let _ = engine.request_keyframe(Instant::now()); }
                    DeliveryProgress::ConsumerClosed => {
                        engine.close(Instant::now(), "media sink closed");
                        let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                        return Ok(());
                    }
                },
                ctrl = recv_optional_control(&mut control_rx) => {
                    match ctrl.map(Into::into) {
                        Some(MoqControl::Client(ClientControl::Stop)) => {
                            engine.close(Instant::now(), "client stop");
                            let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                            return Ok(());
                        }
                        Some(MoqControl::Client(ClientControl::RequestKeyFrame)) => {
                            let _ = engine.request_keyframe(Instant::now());
                        }
                        Some(MoqControl::Client(ClientControl::SelectLayer(track_name))) => {
                            engine.select_video_track(Instant::now(), track_name);
                        }
                        Some(MoqControl::Fetch { mode, group_order }) => {
                            let _ = engine.send_fetch(Instant::now(), mode, group_order);
                        }
                        None => {
                            control_rx = None;
                        }
                    }
                }

                recv_res = udp.recv_from(&mut rx_buf) => {
                    let (n, src) = recv_res?;
                    drain_inbound_udp(&udp, &mut engine, &mut rx_buf, n, src);
                }

                () = sleep_until_optional(next_deadline) => {
                    engine.handle_timeout(Instant::now());
                }
            }
        }
    }

    /// Execute a standalone MOQT `FETCH` for `track_name` in `[start, end]` inclusive, returning both
    /// raw [`crate::engine::FetchedMoqObject`]s and depackaged [`client_utils::sink::SequencedMediaFrame`]s.
    pub async fn fetch(
        &self,
        url: &str,
        track_name: &str,
        start: Location,
        end: Location,
    ) -> MoqClientResult<MoqFetchBatch> {
        let mode = MoqSessionMode::PullFetch {
            track_name: track_name.to_owned(),
            start,
            end,
            group_order: self.config.group_order,
        };
        let setup_deadline = time::Instant::now()
            .checked_add(self.config.setup_timeout)
            .ok_or(moq_proto::errors::MoqProtoError::TimeoutOverflow("setup"))?
            .into_std();
        let (udp, mut engine) = time::timeout_at(
            time::Instant::from_std(setup_deadline),
            self.config
                .session
                .until_cancelled(self.bind_and_connect(url, mode)),
        )
        .await
        .map_err(|_| MoqClientError::Timeout("fetch setup"))??;
        let mut tx_buf = Vec::with_capacity(65536);
        let mut rx_buf = vec![0u8; 65536];
        let overall_deadline = time::Instant::now()
            .checked_add(self.config.idle_timeout)
            .ok_or(moq_proto::errors::MoqProtoError::TimeoutOverflow("idle"))?
            .into_std();

        loop {
            self.flush_transmits(&udp, &mut engine, &mut tx_buf).await?;

            for ev in engine.poll_events() {
                match ev {
                    MoqClientEngineEvent::FetchCompleted(batch) => {
                        engine.close(time::Instant::now().into_std(), "fetch complete");
                        let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                        return Ok(batch);
                    }
                    MoqClientEngineEvent::PublishFailed(error) => return Err(error.into()),
                    MoqClientEngineEvent::RequestRejected { code, .. } => {
                        engine.close(time::Instant::now().into_std(), "fetch rejected");
                        let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                        return Err(MoqClientError::RequestRejected { code });
                    }
                    MoqClientEngineEvent::ProtocolError(reason) => {
                        engine.close(time::Instant::now().into_std(), &reason);
                        let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                        return Err(moq_proto::errors::MoqProtoError::Protocol(reason).into());
                    }
                    MoqClientEngineEvent::Closed(reason) => {
                        return Err(MoqClientError::ConnectionClosed(reason));
                    }
                    MoqClientEngineEvent::SetupCompleted { .. }
                    | MoqClientEngineEvent::VideoTrack { .. }
                    | MoqClientEngineEvent::Frame(_)
                    | MoqClientEngineEvent::PublishReady
                    | MoqClientEngineEvent::KeyframeRequested
                    | MoqClientEngineEvent::Goaway { .. } => {}
                }
            }

            let now = time::Instant::now().into_std();
            if !engine.is_setup_completed() && now >= setup_deadline {
                engine.close(now, "fetch setup timeout");
                let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                return Err(MoqClientError::Timeout("fetch setup"));
            }
            if now >= overall_deadline {
                return Err(MoqClientError::Timeout("standalone FETCH"));
            }

            engine.drive(now);
            let cap = if engine.is_setup_completed() {
                overall_deadline
            } else {
                overall_deadline.min(setup_deadline)
            };
            let next_deadline = self
                .flush_transmits(&udp, &mut engine, &mut tx_buf)
                .await?
                .map(|d| d.min(cap))
                .or(Some(cap));

            tokio::select! {
                _ = self.config.session.cancellation.cancelled() => {
                    engine.close(Instant::now(), "client cancelled");
                    let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                    return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                }
                recv_res = udp.recv_from(&mut rx_buf) => {
                    let (n, src) = recv_res?;
                    drain_inbound_udp(&udp, &mut engine, &mut rx_buf, n, src);
                }

                () = sleep_until_optional(next_deadline) => {
                    engine.handle_timeout(Instant::now());
                }
            }
        }
    }

    /// Push live [`MediaFrame`]s (`PUBLISH` per track or `PUBLISH_NAMESPACE`) to a MoQ server.
    pub async fn push(
        &self,
        url: &str,
        frame_rx: mpsc::Receiver<MediaFrame>,
        control_rx: Option<mpsc::Receiver<ClientControl>>,
    ) -> MoqClientResult<()> {
        self.push_with_keyframe_notify(url, frame_rx, control_rx, None)
            .await
    }

    /// Push live [`MediaFrame`]s with an optional callback channel notified whenever a subscriber/server
    /// sends `REQUEST_UPDATE` (`NewGroupRequest`).
    pub async fn push_with_keyframe_notify(
        &self,
        url: &str,
        frame_rx: mpsc::Receiver<MediaFrame>,
        mut control_rx: Option<mpsc::Receiver<ClientControl>>,
        keyframe_req_tx: Option<mpsc::UnboundedSender<()>>,
    ) -> MoqClientResult<()> {
        let mode = MoqSessionMode::Push {
            publish_mode: self.config.publish_mode,
            audio_over_datagram: self.config.audio_over_datagram,
        };
        let setup_deadline = time::Instant::now()
            .checked_add(self.config.setup_timeout)
            .ok_or(moq_proto::errors::MoqProtoError::TimeoutOverflow("setup"))?
            .into_std();
        let mut early_controls = std::collections::VecDeque::new();
        let (udp, mut engine) = match await_setup_with_controls(
            setup_deadline,
            &self.config.session,
            &mut control_rx,
            &mut early_controls,
            "publish setup",
            self.bind_and_connect(url, mode),
        )
        .await?
        {
            SetupOutcome::Connected(pair) => pair,
            SetupOutcome::Stopped => return Ok(()),
        };
        let mut tx_buf = Vec::with_capacity(65536);
        let mut rx_buf = vec![0u8; 65536];
        let mut active_frame_rx = Some(frame_rx);
        let mut blocked_state = None;

        loop {
            self.flush_transmits(&udp, &mut engine, &mut tx_buf).await?;

            for ev in engine.poll_events() {
                match ev {
                    MoqClientEngineEvent::KeyframeRequested => {
                        if let Some(tx) = &keyframe_req_tx {
                            let _ = tx.send(());
                        }
                    }
                    MoqClientEngineEvent::RequestRejected { code, .. } => {
                        engine.close(time::Instant::now().into_std(), "publish rejected");
                        let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                        return Err(MoqClientError::RequestRejected { code });
                    }
                    MoqClientEngineEvent::ProtocolError(reason) => {
                        engine.close(time::Instant::now().into_std(), &reason);
                        let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                        return Err(moq_proto::errors::MoqProtoError::Protocol(reason).into());
                    }
                    MoqClientEngineEvent::PublishFailed(error) => {
                        engine.close(time::Instant::now().into_std(), "publication failed");
                        let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                        return Err(error.into());
                    }
                    MoqClientEngineEvent::Closed(reason) => {
                        return Err(MoqClientError::ConnectionClosed(reason));
                    }
                    MoqClientEngineEvent::SetupCompleted { .. }
                    | MoqClientEngineEvent::VideoTrack { .. }
                    | MoqClientEngineEvent::Frame(_)
                    | MoqClientEngineEvent::FetchCompleted(_)
                    | MoqClientEngineEvent::PublishReady
                    | MoqClientEngineEvent::Goaway { .. } => {}
                }
            }

            engine.drive(time::Instant::now().into_std());
            let mut next_deadline = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await?;
            let now = time::Instant::now().into_std();
            if !engine.is_setup_completed() {
                if now >= setup_deadline {
                    engine.close(now, "publish setup timeout");
                    let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                    return Err(MoqClientError::Timeout("publish setup"));
                }
                next_deadline =
                    Some(next_deadline.map_or(setup_deadline, |d| d.min(setup_deadline)));
            } else {
                if let Some(neg_deadline) =
                    engine.publish_negotiation_deadline(self.config.setup_timeout)?
                {
                    if now >= neg_deadline {
                        engine.close(now, "publish acceptance timeout");
                        let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                        return Err(MoqClientError::Timeout("publish acceptance"));
                    }
                    next_deadline =
                        Some(next_deadline.map_or(neg_deadline, |d| d.min(neg_deadline)));
                }
                if let Some(deadline) = engine.drain_deadline(now, self.config.idle_timeout)? {
                    if engine.is_push_drain_complete() {
                        engine.close(now, "publish complete");
                        let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                        return Ok(());
                    }
                    if now >= deadline {
                        engine.close(now, "publish drain timeout");
                        let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                        return Err(MoqClientError::Timeout("publish drain"));
                    }
                    next_deadline = Some(next_deadline.map_or(deadline, |d| d.min(deadline)));
                } else if !engine.can_accept_push_frame() {
                    let progress = engine.stream_progress();
                    let stall_dl = blocked_state
                        .get_or_insert_with(|| PublishDrain::new(now, progress))
                        .deadline(now, progress, self.config.idle_timeout)?;
                    if now >= stall_dl {
                        engine.close(now, "publish backpressure timeout");
                        let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                        return Err(MoqClientError::Timeout("publish drain"));
                    }
                    next_deadline = Some(next_deadline.map_or(stall_dl, |d| d.min(stall_dl)));
                } else {
                    blocked_state = None;
                }
            }

            let can_feed = engine.is_setup_completed() && engine.can_accept_push_frame();
            tokio::select! {
                _ = self.config.session.cancellation.cancelled() => {
                    engine.close(time::Instant::now().into_std(), "client cancelled");
                    let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                    return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                }

                ctrl = recv_optional_control(&mut control_rx) => {
                    match ctrl {
                        Some(ClientControl::Stop) => {
                            engine.close(time::Instant::now().into_std(), "client stop");
                            let _ = self.flush_transmits(&udp, &mut engine, &mut tx_buf).await;
                            return Ok(());
                        }
                        Some(ClientControl::RequestKeyFrame | ClientControl::SelectLayer(_)) => {}
                        None => {
                            control_rx = None;
                        }
                    }
                }

                recv_res = udp.recv_from(&mut rx_buf) => {
                    let (n, src) = recv_res?;
                    drain_inbound_udp(&udp, &mut engine, &mut rx_buf, n, src);
                }

                maybe_frame = recv_optional_frame(&mut active_frame_rx), if can_feed => {
                    match maybe_frame {
                        Some(frame) => {
                            let now = time::Instant::now().into_std();
                            engine.push_frame(now, &frame)?;
                            if let Some(rx) = &mut active_frame_rx {
                                for _ in 0..31 {
                                    if !engine.can_accept_push_frame() {
                                        break;
                                    }
                                    match rx.try_recv() {
                                        Ok(next_f) => engine.push_frame(now, &next_f)?,
                                        Err(_) => break,
                                    }
                                }
                            }
                        }
                        None => {
                            active_frame_rx = None;
                            let now = time::Instant::now().into_std();
                            engine.begin_graceful_push_drain(now);
                        }
                    }
                }

                () = sleep_until_optional(next_deadline) => {
                    engine.handle_timeout(time::Instant::now().into_std());
                }
            }
        }
    }

    async fn flush_transmits<U: WireTap>(
        &self,
        udp: &UdpSocket,
        engine: &mut MoqClientEngine<U>,
        tx_buf: &mut Vec<u8>,
    ) -> MoqClientResult<Option<Instant>> {
        for _ in 0..64 {
            let Some((dst, size)) = engine.poll_transmit(Instant::now(), tx_buf) else {
                return Ok(engine.next_timeout());
            };
            let packet = &tx_buf[..size];
            match udp.try_send_to(packet, dst) {
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    self.config
                        .session
                        .until_cancelled(async {
                            tokio::time::timeout(
                                self.config.idle_timeout,
                                udp.send_to(packet, dst),
                            )
                            .await
                            .map_err(|_| MoqClientError::Timeout("datagram write"))??;
                            Ok::<_, MoqClientError>(())
                        })
                        .await?;
                }
                other => {
                    other?;
                }
            }
        }
        Ok(Some(Instant::now()))
    }

    async fn bind_and_connect(
        &self,
        url: &str,
        mode: MoqSessionMode,
    ) -> MoqClientResult<(UdpSocket, MoqClientEngine<Arc<Mutex<T>>>)> {
        let target = MoqTargetUrl::parse(url)?;
        Instant::now()
            .checked_add(self.config.setup_timeout)
            .ok_or(moq_proto::errors::MoqProtoError::TimeoutOverflow("setup"))?;
        let resolved_underlay = self.config.underlay.resolve(target.default_underlay);
        let alpns = match resolved_underlay {
            MoqUnderlayKind::RawQuic => vec![ALPN_MOQT.to_vec(), ALPN_MOQT_DRAFT23.to_vec()],
            MoqUnderlayKind::WebTransport => vec![ALPN_H3.to_vec()],
        };

        let quic_cfg = build_quic_client_config(
            &alpns,
            self.config.cert_verification.clone(),
            if matches!(mode, MoqSessionMode::Push { .. }) {
                // QUIC transport parameters cover the handshake too. The
                // publication drain below owns the shorter media idle limit.
                self.config.idle_timeout.max(self.config.setup_timeout)
            } else {
                self.config.idle_timeout
            },
            self.config.keep_alive_interval,
        )?;

        let resolved: Vec<SocketAddr> = lookup_host(target.socket_lookup_target())
            .await
            .map_err(|e| MoqClientError::DnsResolution(format!("{}: {e}", target.authority)))?
            .collect();
        if resolved.is_empty() {
            return Err(MoqClientError::DnsResolution(target.authority.clone()));
        }

        let remote_addr = match self.config.bind_address {
            Some(bind) => resolved
                .iter()
                .copied()
                .find(|a| a.is_ipv4() == bind.is_ipv4())
                .unwrap_or(resolved[0]),
            None => resolved[0],
        };

        let bind_addr = self.config.bind_address.unwrap_or_else(|| {
            if remote_addr.is_ipv4() {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
            } else {
                SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
            }
        });

        let udp = UdpSocket::bind(bind_addr).await?;
        let local_addr = udp.local_addr()?;

        let server_name = self
            .config
            .sni_server_name_override
            .clone()
            .unwrap_or_else(|| target.host.clone());
        let engine = MoqClientEngine::connect(
            Instant::now(),
            quic_cfg,
            MoqClientEngineParams {
                local_addr,
                remote_addr,
                server_name,
                authority: target.authority,
                transport_path: target.transport_path,
                namespace: target.namespace,
                mode,
                auth: self.config.auth.clone(),
                moqt_cfg: MoqtEngineConfig {
                    setup_timeout: self.config.setup_timeout,
                    max_pending_video_groups: self.config.max_pending_video_groups,
                    server_implementation: format!("yams-moq-client/{}", env!("CARGO_PKG_VERSION")),
                    ..Default::default()
                },
            },
            self.tap.clone(),
        )?;

        Ok((udp, engine))
    }
}

fn drain_inbound_udp<T: WireTap>(
    udp: &UdpSocket,
    engine: &mut MoqClientEngine<T>,
    rx_buf: &mut [u8],
    first_len: usize,
    first_src: SocketAddr,
) {
    let now = Instant::now();
    engine.handle_datagram(now, first_src, BytesMut::from(&rx_buf[..first_len]));
    for _ in 0..32 {
        match udp.try_recv_from(rx_buf) {
            Ok((n, src)) => {
                engine.handle_datagram(Instant::now(), src, BytesMut::from(&rx_buf[..n]));
            }
            Err(_) => break,
        }
    }
}

async fn recv_optional_control<C>(rx: &mut Option<mpsc::Receiver<C>>) -> Option<C> {
    match rx {
        Some(r) => r.recv().await,
        None => pending().await,
    }
}

async fn recv_optional_frame(rx: &mut Option<mpsc::Receiver<MediaFrame>>) -> Option<MediaFrame> {
    match rx {
        Some(r) => r.recv().await,
        None => pending().await,
    }
}

async fn drain_delivery_before_exit<S: FrameSink, C: Into<MoqControl> + Send>(
    session: &client_utils::sink::SessionOptions,
    delivery: &mut DeliveryDriver<S>,
    control_rx: &mut Option<mpsc::Receiver<C>>,
) -> MoqClientResult<()> {
    let finish_media = delivery.drain(true);
    tokio::pin!(finish_media);
    loop {
        tokio::select! {
            _ = session.cancellation.cancelled() => return Err(client_utils::errors::ClientUtilsError::Cancelled.into()),
            ctrl = recv_optional_control(control_rx) => match ctrl.map(Into::into) {
                Some(MoqControl::Client(ClientControl::Stop)) => return Ok(()),
                Some(_) => {}
                None => *control_rx = None,
            },
            result = &mut finish_media => return result.map_err(Into::into),
        }
    }
}

async fn sleep_until_optional(deadline: Option<Instant>) {
    match deadline {
        Some(d) => time::sleep_until(time::Instant::from_std(d)).await,
        None => pending().await,
    }
}

enum SetupOutcome<V> {
    Connected(V),
    Stopped,
}

async fn await_setup_with_controls<V, C: Into<MoqControl>>(
    setup_deadline: Instant,
    session: &client_utils::sink::SessionOptions,
    control_rx: &mut Option<mpsc::Receiver<C>>,
    early_controls: &mut std::collections::VecDeque<MoqControl>,
    timeout_stage: &'static str,
    fut: impl std::future::Future<Output = MoqClientResult<V>>,
) -> MoqClientResult<SetupOutcome<V>> {
    tokio::pin!(fut);
    let deadline = time::Instant::from_std(setup_deadline);
    loop {
        tokio::select! {
            biased;
            _ = session.cancellation.cancelled() => {
                return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
            }
            _ = time::sleep_until(deadline) => {
                return Err(MoqClientError::Timeout(timeout_stage));
            }
            ctrl = recv_optional_control(control_rx) => {
                match ctrl.map(Into::into) {
                    Some(MoqControl::Client(ClientControl::Stop)) => {
                        return Ok(SetupOutcome::Stopped);
                    }
                    Some(other) => {
                        if early_controls.len() < 32 {
                            early_controls.push_back(other);
                        }
                    }
                    None => {
                        *control_rx = None;
                    }
                }
            }
            res = &mut fut => {
                return res.map(SetupOutcome::Connected);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use client_utils::{errors::ClientUtilsError, sink::SessionOptions};

    use super::*;

    #[tokio::test]
    async fn await_setup_with_controls_honors_stop_and_cancellation_during_dns_connect() {
        let session = SessionOptions::default();
        let (ctrl_tx, ctrl_rx) = mpsc::channel(4);
        let mut control_rx = Some(ctrl_rx);
        let mut early = VecDeque::new();
        ctrl_tx.send(ClientControl::RequestKeyFrame).await.unwrap();
        ctrl_tx.send(ClientControl::Stop).await.unwrap();

        let outcome = await_setup_with_controls(
            Instant::now() + Duration::from_secs(5),
            &session,
            &mut control_rx,
            &mut early,
            "subscribe setup",
            pending::<MoqClientResult<()>>(),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, SetupOutcome::Stopped));
        assert_eq!(early.len(), 1);

        let cancel_session = SessionOptions::default();
        cancel_session.cancellation.cancel();
        let mut no_ctrl: Option<mpsc::Receiver<ClientControl>> = None;
        let err = await_setup_with_controls(
            Instant::now() + Duration::from_secs(5),
            &cancel_session,
            &mut no_ctrl,
            &mut VecDeque::new(),
            "publish setup",
            pending::<MoqClientResult<()>>(),
        )
        .await
        .err()
        .expect("cancelled token must fail setup");
        assert!(matches!(
            err,
            MoqClientError::ClientUtils(ClientUtilsError::Cancelled)
        ));
    }
}
