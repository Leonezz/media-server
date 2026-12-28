//! Async single-loop Tokio Media over QUIC (`Raw QUIC` & `WebTransport/H3`) client (`MoqClient<T>`).
//!
//! Drives the pure Sans-I/O [`MoqClientEngine`](crate::engine::MoqClientEngine) over a single bound UDP socket using one flat
//! `tokio::select!` event loop (no split send/recv tasks or interior socket locks).

mod control;
mod session;

use std::{
    net::SocketAddr,
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use client_utils::{
    sink::{ClientControl, DeliveryDriver, FrameSink, TokioMpscMediaSink},
    tap::{NoopTap, WireTap},
};
use media_core::MediaFrame;
use moq_formats::{
    primitives::FullTrackName,
    transport::params::{AuthToken, GroupOrder, LocationFilter},
};
use moq_proto::underlay_engine::MoqUnderlayKind;
use tokio::{sync::mpsc, time};

use self::control::{PendingControls, SetupOutcome, await_setup_with_controls};
use crate::{
    engine::{MoqFetchBatch, MoqFetchRange, MoqPublishMode, MoqSessionMode},
    errors::{MoqClientError, MoqClientResult, TimeoutStage},
    url::MoqTargetUrl,
};

impl MoqSessionMode {
    fn setup_stage(&self) -> TimeoutStage {
        match self {
            Self::PullSubscribe { .. } => TimeoutStage::SubscribeSetup,
            Self::PullFetch { .. } => TimeoutStage::FetchSetup,
            Self::Push { .. } => TimeoutStage::PublishSetup,
        }
    }
}

/// Measured I/O summary returned when a MoQ pull or push session completes.
///
/// - `frames_delivered`: frames (`Video`, `Audio`, and MSF-catalog-derived `VideoConfig` /
///   `AudioConfig` / `Metadata`) accepted and flushed by the playback `FrameSink` via
///   `DeliveryDriver` (excludes live-backlog drops, un-flushed items on `Stop`, and
///   `SinkClosed`-rejected items).
/// - `frames_published`: unique `Video` and `Audio` media objects actually submitted to outbound
///   MOQT streams (excludes MSF `catalog` updates, rejected input, frames dropped
///   while paused or without an active `PublishNamespace` subscriber, and
///   frames still queued awaiting `REQUEST_OK` when interrupted by `Stop` or cancellation).
/// - `bytes_received` / `bytes_sent`: actual QUIC/UDP wire datagram bytes read from or written to
///   the session socket across both Raw QUIC and WebTransport/HTTP/3 (includes handshake, control
///   and catalog streams, LOC object headers/payloads, ACKs, and terminal `CONNECTION_CLOSE`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MoqSessionReport {
    /// Sampled before closing the transport. Byte counters also include teardown.
    pub setup_progress: crate::engine::MoqSetupProgress,
    /// Normal subscription objects discarded after a newer group was
    /// committed. Ordered consumers fail explicitly on the first such gap.
    pub late_objects: u64,
    /// Bounded evidence for the first such object, independent of wire capture.
    pub first_late_object: Option<crate::engine::MoqLateObject>,
    pub frames_delivered: u64,
    pub frames_published: u64,
    pub bytes_received: u64,
    pub bytes_sent: u64,
}

/// Underlay selection policy when establishing a QUIC connection to a MoQ server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MoqUnderlayPreference {
    /// Derive underlay from URL scheme (`https://` & `wt://` -> `WebTransport`; `moqt://`, `moq://`, `quic://` -> `RawQuic`).
    #[default]
    AutoUrl,
    /// Force native Raw QUIC (`ALPN: moqt-23`).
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
    /// Request a fresh fill on an established subscription. Standalone
    /// history is returned separately by [MoqClient::fetch].
    Fill {
        track: FullTrackName,
        filter: LocationFilter,
        group_order: Option<GroupOrder>,
    },
}

impl From<ClientControl> for MoqControl {
    fn from(value: ClientControl) -> Self {
        Self::Client(value)
    }
}

/// Server certificate verification policy for outbound [`MoqClient`] QUIC / WebTransport connections.
#[derive(Debug, Clone, Default)]
pub enum MoqCertVerification {
    /// Standard X.509 chain verification against the operating system's native root store.
    #[default]
    SystemRoots,
    /// Standard X.509 chain verification against the supplied [`rustls::RootCertStore`].
    RootStore(Arc<rustls::RootCertStore>),
    /// Pin the server leaf certificate's SHA-256 digest against one or more 64-character hex digests.
    PinnedSha256Hex(Vec<String>),
    /// Disable server certificate verification (explicit opt-in for local testing / diagnostics only).
    SkipVerification,
}

impl From<moq_proto::tls::MoqCertVerification> for MoqCertVerification {
    fn from(value: moq_proto::tls::MoqCertVerification) -> Self {
        match value {
            moq_proto::tls::MoqCertVerification::RootStore(roots) => Self::RootStore(roots),
            moq_proto::tls::MoqCertVerification::PinnedSha256Hex(hashes) => {
                Self::PinnedSha256Hex(hashes)
            }
            moq_proto::tls::MoqCertVerification::SkipVerification => Self::SkipVerification,
        }
    }
}

impl MoqCertVerification {
    pub(crate) fn resolve(&self) -> MoqClientResult<moq_proto::tls::MoqCertVerification> {
        Ok(match self {
            Self::SystemRoots => moq_proto::tls::MoqCertVerification::RootStore(
                client_utils::tls::try_system_root_store()?,
            ),
            Self::RootStore(roots) => moq_proto::tls::MoqCertVerification::RootStore(roots.clone()),
            Self::PinnedSha256Hex(hashes) => {
                moq_proto::tls::MoqCertVerification::PinnedSha256Hex(hashes.clone())
            }
            Self::SkipVerification => moq_proto::tls::MoqCertVerification::SkipVerification,
        })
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
    /// Applies to subscription-delivered media, independent of the fill.
    pub subscription_filter: LocationFilter,
    /// None disables media fill. Catalog acquisition always fills the current group.
    pub fill: Option<LocationFilter>,
    /// An omitted GROUP_ORDER uses the publisher's preference.
    pub group_order: Option<GroupOrder>,
    pub publish_mode: MoqPublishMode,
}

impl Default for MoqClientConfig {
    fn default() -> Self {
        Self {
            session: Default::default(),
            underlay: MoqUnderlayPreference::AutoUrl,
            cert_verification: MoqCertVerification::SystemRoots,
            sni_server_name_override: None,
            bind_address: None,
            auth: None,
            setup_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(30),
            keep_alive_interval: Some(Duration::from_secs(10)),
            max_pending_video_groups: moq_proto::moqt_engine::DEFAULT_PENDING_VIDEO_GROUPS,
            want_video: true,
            want_audio: true,
            subscription_filter: LocationFilter::NextObject,
            fill: Some(LocationFilter::RelativeStart { groups: 1 }),
            group_order: None,
            publish_mode: MoqPublishMode::PublishTracks,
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

    /// Explicitly disable server certificate verification (local testing / diagnostics only).
    pub fn insecure(mut self) -> Self {
        self.cert_verification = MoqCertVerification::SkipVerification;
        self
    }
}

/// Single-loop async Media over QUIC client supporting `Raw QUIC` and `WebTransport/H3`
/// pull (`SUBSCRIBE`), historical `FETCH`, and push (`PUBLISH` & `PUBLISH_NAMESPACE`).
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
    ) -> MoqClientResult<MoqSessionReport> {
        self.pull_into_sink(url, TokioMpscMediaSink::new(frame_tx), control_rx)
            .await
    }

    /// Pull live media into any runtime-isolated [`FrameSink`].
    pub async fn pull_into_sink<S: FrameSink>(
        &self,
        url: &str,
        sink: S,
        control_rx: Option<mpsc::Receiver<ClientControl>>,
    ) -> MoqClientResult<MoqSessionReport> {
        self.pull_target(MoqTargetUrl::parse(url)?, sink, control_rx)
            .await
    }

    /// Subscribe to the namespace in an already parsed endpoint.
    pub async fn pull_target<S: FrameSink>(
        &self,
        target: MoqTargetUrl,
        sink: S,
        control_rx: Option<mpsc::Receiver<ClientControl>>,
    ) -> MoqClientResult<MoqSessionReport> {
        self.pull_loop(target, sink, control_rx).await
    }

    pub async fn pull_with_moq_control<S: FrameSink>(
        &self,
        url: &str,
        sink: S,
        control_rx: Option<mpsc::Receiver<MoqControl>>,
    ) -> MoqClientResult<MoqSessionReport> {
        self.pull_loop(MoqTargetUrl::parse(url)?, sink, control_rx)
            .await
    }

    fn setup_deadline(&self) -> MoqClientResult<Instant> {
        media_core::delivery::validate_duration(self.config.setup_timeout)
            .map_err(|_| client_utils::errors::ClientUtilsError::InvalidTimeout)?;
        media_core::delivery::validate_duration(self.config.idle_timeout)
            .map_err(|_| client_utils::errors::ClientUtilsError::InvalidTimeout)?;
        if let Some(keep_alive) = self.config.keep_alive_interval {
            media_core::delivery::validate_duration(keep_alive)
                .map_err(|_| client_utils::errors::ClientUtilsError::InvalidTimeout)?;
        }
        time::Instant::now()
            .checked_add(self.config.setup_timeout)
            .map(time::Instant::into_std)
            .ok_or_else(|| client_utils::errors::ClientUtilsError::InvalidTimeout.into())
    }

    async fn pull_loop<S: FrameSink, C: Into<MoqControl> + Send>(
        &self,
        target: MoqTargetUrl,
        sink: S,
        mut control_rx: Option<mpsc::Receiver<C>>,
    ) -> MoqClientResult<MoqSessionReport> {
        let setup_deadline = self.setup_deadline()?;
        let delivery =
            DeliveryDriver::new(sink, self.config.session.delivery, self.config.want_video)?;
        let mode = MoqSessionMode::PullSubscribe {
            want_video: self.config.want_video,
            want_audio: self.config.want_audio,
            filter: self.config.subscription_filter,
            fill: self.config.fill,
            group_order: self.config.group_order,
        };
        let mut controls = PendingControls::default();
        let session = match await_setup_with_controls(
            setup_deadline,
            &self.config.session,
            &mut control_rx,
            &mut controls,
            mode.setup_stage(),
            Box::pin(self.bind_and_connect(target, mode, setup_deadline)),
        )
        .await?
        {
            SetupOutcome::Connected(session) => session,
            SetupOutcome::Stopped => return Ok(MoqSessionReport::default()),
        };
        Box::pin(session.pull(delivery, control_rx, controls)).await
    }

    /// Execute a standalone MOQT `FETCH` for `track_name` using an absolute location filter, returning both
    /// raw [`crate::engine::FetchedMoqObject`]s and the contiguous [`MoqFetchBatch::frame_prefix`].
    /// A complete transfer can contain malformed media. Check [`MoqFetchBatch::decode_result`]
    /// after delivering the prefix to distinguish that case from successful decoding.
    pub async fn fetch(
        &self,
        url: &str,
        track_name: &str,
        filter: LocationFilter,
        group_order: GroupOrder,
    ) -> MoqClientResult<MoqFetchBatch> {
        self.fetch_target(
            MoqTargetUrl::parse(url)?,
            track_name,
            MoqFetchRange::Absolute(filter),
            group_order,
        )
        .await
    }

    /// Execute a standalone [`Self::fetch`] against an already parsed endpoint.
    /// [`MoqFetchRange::LatestGroup`] first resolves a bounded range on this session.
    pub async fn fetch_target(
        &self,
        target: MoqTargetUrl,
        track_name: &str,
        range: MoqFetchRange,
        group_order: GroupOrder,
    ) -> MoqClientResult<MoqFetchBatch> {
        let setup_deadline = self.setup_deadline()?;
        let mode = MoqSessionMode::PullFetch {
            track_name: track_name.to_owned(),
            range,
            group_order,
        };
        let stage = mode.setup_stage();
        let mut session = time::timeout_at(
            time::Instant::from_std(setup_deadline),
            self.config
                .session
                .until_cancelled(Box::pin(self.bind_and_connect(
                    target,
                    mode,
                    setup_deadline,
                ))),
        )
        .await
        .map_err(|_| MoqClientError::Timeout(stage))??;
        let result = Box::pin(session.fetch()).await;
        let (result, bytes_received, bytes_sent) = Box::pin(session.finish_io(result)).await;
        result.map(|mut batch| {
            batch.bytes_received = bytes_received;
            batch.bytes_sent = bytes_sent;
            batch
        })
    }

    /// Push live [`MediaFrame`]s (`PUBLISH` per track or `PUBLISH_NAMESPACE`) to a MoQ server.
    pub async fn push(
        &self,
        url: &str,
        frame_rx: mpsc::Receiver<MediaFrame>,
        control_rx: Option<mpsc::Receiver<ClientControl>>,
    ) -> MoqClientResult<MoqSessionReport> {
        self.push_with_keyframe_notify(url, frame_rx, control_rx, None)
            .await
    }

    /// Push live [`MediaFrame`]s with an optional callback channel notified whenever a subscriber/server
    /// sends `REQUEST_UPDATE` (`NewGroupRequest`). MoQ requests have no RID.
    /// A pending notification can coalesce later requests.
    pub async fn push_with_keyframe_notify(
        &self,
        url: &str,
        frame_rx: mpsc::Receiver<MediaFrame>,
        control_rx: Option<mpsc::Receiver<ClientControl>>,
        keyframe_req_tx: Option<mpsc::Sender<Option<String>>>,
    ) -> MoqClientResult<MoqSessionReport> {
        self.push_target(
            MoqTargetUrl::parse(url)?,
            frame_rx,
            control_rx,
            keyframe_req_tx,
        )
        .await
    }

    /// Publish using the exact namespace and transport path checked before dialing.
    pub async fn push_target(
        &self,
        target: MoqTargetUrl,
        frame_rx: mpsc::Receiver<MediaFrame>,
        mut control_rx: Option<mpsc::Receiver<ClientControl>>,
        keyframe_req_tx: Option<mpsc::Sender<Option<String>>>,
    ) -> MoqClientResult<MoqSessionReport> {
        let setup_deadline = self.setup_deadline()?;
        let mode = MoqSessionMode::Push {
            publish_mode: self.config.publish_mode,
            started_at: SystemTime::now(),
        };
        let mut controls = PendingControls::default();
        let mut session = match await_setup_with_controls(
            setup_deadline,
            &self.config.session,
            &mut control_rx,
            &mut controls,
            mode.setup_stage(),
            Box::pin(self.bind_and_connect(target, mode, setup_deadline)),
        )
        .await?
        {
            SetupOutcome::Connected(session) => session,
            SetupOutcome::Stopped => return Ok(MoqSessionReport::default()),
        };
        let result = Box::pin(session.publish(frame_rx, control_rx, keyframe_req_tx)).await;
        Box::pin(session.finish_report(result, 0)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalid_urls_are_rejected_before_tls_root_loading_or_socket_setup() {
        let client = MoqClient::default();
        let (tx, rx) = mpsc::channel(1);
        let pull_err = client.pull("http://127.0.0.1/moq/live/s", tx, None).await;
        assert!(matches!(pull_err, Err(MoqClientError::InvalidUrl(_))));

        let push_err = client.push("://bad", rx, None).await;
        assert!(matches!(push_err, Err(MoqClientError::ParseTarget(_))));

        let fetch_err = client
            .fetch(
                "rtmp://127.0.0.1/live/s",
                "video",
                LocationFilter::None,
                GroupOrder::Ascending,
            )
            .await;
        assert!(matches!(fetch_err, Err(MoqClientError::InvalidUrl(_))));
    }

    #[test]
    fn top_level_session_futures_stay_bounded_for_debug_stacks() {
        const MAX_BYTES: usize = 16 * 1024;
        let client = MoqClient::default();
        let (tx, rx) = mpsc::channel(1);
        let sink = TokioMpscMediaSink::new(tx.clone());

        let pull = client.pull("moqt://127.0.0.1/moq/live/s", tx, None);
        let pull_size = std::mem::size_of_val(&pull);
        let pull_sink = client.pull_into_sink("moqt://127.0.0.1/moq/live/s", sink, None);
        let pull_sink_size = std::mem::size_of_val(&pull_sink);
        let fetch = client.fetch(
            "moqt://127.0.0.1/moq/live/s",
            "video",
            LocationFilter::None,
            GroupOrder::Ascending,
        );
        let fetch_size = std::mem::size_of_val(&fetch);
        let push = client.push("moqt://127.0.0.1/moq/live/s", rx, None);
        let push_size = std::mem::size_of_val(&push);

        for (name, size) in [
            ("pull", pull_size),
            ("pull_into_sink", pull_sink_size),
            ("fetch", fetch_size),
            ("push", push_size),
        ] {
            assert!(
                size <= MAX_BYTES,
                "MoqClient::{name} future is {size} bytes (limit {MAX_BYTES})"
            );
        }
    }
}
