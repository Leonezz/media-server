//! Authorize access to CMAF windows, resolve live publications, and own the
//! complete lifecycle of workers registered for those windows.

#[cfg(test)]
use std::{future::Future, pin::Pin};
use std::{
    sync::{Arc, Mutex, RwLock, RwLockReadGuard},
    time::Duration,
};

use tokio::task::{JoinError, JoinSet};
use tokio_util::sync::CancellationToken;

use observability::ObservabilityHub;
use server_utils::auth::{AuthProtocol, AuthorizedRequest, PlayIntent};
use server_utils::playback::{Playback, SourceLease};
use stream_center::{errors::StreamCenterError, stream_center::StreamCenterHandle};
use stream_types::{PublicationKey, StreamIdentifier};
use yams_diagnostics::{ContextError, frame, log_failure, log_task_exit, reason};

use super::{
    SegmentFormat,
    config::CmafPackagerConfig,
    errors::{CmafPackagerError, CmafPackagerResult},
    handle::CmafPackagerHandle,
    registry::{Commit, PackagerKey, PackagerRegistry, ResolvedWindow},
    worker::{PackagerInputs, run_packager_loop},
};

const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_DESCRIBE_RETRIES: usize = 4;

/// A manifest may expand into several authorized layers. Only workers that
/// actually win a registration keep the reservation after the request ends.
#[derive(Debug)]
pub(crate) enum SelectedPublication {
    Local(PublicationKey),
    Leased(Arc<SourceLease>),
    /// Existing workers hold their own leases. A late miss can rebuild only
    /// this live generation, never a retained or newly dialed publication.
    ReuseLive(PublicationKey),
    Retained(PublicationKey),
}

impl SelectedPublication {
    fn key(&self) -> &PublicationKey {
        match self {
            Self::Local(key) | Self::Retained(key) | Self::ReuseLive(key) => key,
            Self::Leased(source) => source.key(),
        }
    }

    fn for_worker(
        &self,
        manager: &CmafPackagerManager,
        playback: &Playback,
    ) -> CmafPackagerResult<Option<Arc<SourceLease>>> {
        match self {
            Self::Local(_) => Ok(None),
            Self::Leased(source) => Ok(Some(source.clone())),
            Self::ReuseLive(key) => {
                manager.check_start_capacity(&key.stream_id, Some(key))?;
                Ok(playback.retain(key)?.map(Arc::new))
            }
            Self::Retained(_) => Err(CmafPackagerError::NotFound),
        }
    }
}

// Worker-level packaging errors are already reported by the handle. The
// manager owns only failures to complete the task itself.
fn observe_worker_exit(result: Result<(), JoinError>) {
    if let Err(error) = result {
        log_task_exit!("cmaf.worker", &error);
    }
}

fn reap_finished_workers(tasks: &mut JoinSet<()>) {
    while let Some(result) = tasks.try_join_next() {
        observe_worker_exit(result);
    }
}

async fn drain_workers(tasks: &mut JoinSet<()>) {
    while let Some(result) = tasks.join_next().await {
        observe_worker_exit(result);
    }
}

struct CmafPackagerInner {
    config: CmafPackagerConfig,
    vod_archive: RwLock<Option<Arc<crate::sessions::vod::VodArchiveManager>>>,
    registry: Arc<RwLock<PackagerRegistry>>,
    tasks: Mutex<JoinSet<()>>,
    shutdown: CancellationToken,
    #[cfg(test)]
    after_describe_hook: Mutex<Option<Pin<Box<dyn Future<Output = ()> + Send>>>>,
}

impl std::fmt::Debug for CmafPackagerInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CmafPackagerInner")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Drop for CmafPackagerInner {
    fn drop(&mut self) {
        self.shutdown.cancel();
        let tasks = self.tasks.get_mut().unwrap_or_else(|e| e.into_inner());
        reap_finished_workers(tasks);
        tasks.abort_all();
    }
}

#[derive(Debug, Clone)]
pub struct CmafPackagerManager {
    inner: Arc<CmafPackagerInner>,
}

impl Default for CmafPackagerManager {
    fn default() -> Self {
        Self::new(CmafPackagerConfig::default())
    }
}

impl CmafPackagerManager {
    pub fn new(config: CmafPackagerConfig) -> Self {
        Self {
            inner: Arc::new(CmafPackagerInner {
                config,
                vod_archive: RwLock::new(None),
                registry: Arc::new(RwLock::new(PackagerRegistry::default())),
                tasks: Mutex::new(JoinSet::new()),
                shutdown: CancellationToken::new(),
                #[cfg(test)]
                after_describe_hook: Mutex::new(None),
            }),
        }
    }

    pub(crate) fn set_vod_archive(&self, vod: Arc<crate::sessions::vod::VodArchiveManager>) {
        *self
            .inner
            .vod_archive
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(vod);
    }

    #[inline]
    pub fn config(&self) -> &CmafPackagerConfig {
        &self.inner.config
    }

    #[cfg(test)]
    pub(crate) fn set_after_describe_hook(&self, hook: impl Future<Output = ()> + Send + 'static) {
        *self
            .inner
            .after_describe_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::pin(hook));
    }

    #[cfg(test)]
    fn take_after_describe_hook(&self) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        self.inner
            .after_describe_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    fn registry(&self) -> RwLockReadGuard<'_, PackagerRegistry> {
        self.inner
            .registry
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn supports_clear_alternatives(&self) -> bool {
        // No clear MPEG-TS or ISO BMFF alternative on a protected service.
        self.config().cenc().is_none()
    }

    pub fn active_packager_count(&self) -> usize {
        self.registry().count()
    }

    pub(crate) fn select_live(
        &self,
        intent: &PlayIntent,
        format: SegmentFormat,
        key: &PublicationKey,
        layers: &[String],
        playback: &Playback,
    ) -> Result<SelectedPublication, StreamCenterError> {
        {
            let registry = self.registry();
            let covered = registry.covered_windows(intent, format, key, layers);
            if covered == layers.len().max(1)
                || !registry.can_start_generation(
                    &intent.stream,
                    Some(key),
                    self.config().max_packagers(),
                )
            {
                // A full registry can still serve the available subset. No
                // live interest is taken until a missing layer can start.
                if covered == 0 {
                    return Err(StreamCenterError::Busy);
                }
                return Ok(SelectedPublication::ReuseLive(key.clone()));
            }
        }
        // Never call a provider under the registry lock. Commit checks the
        // slot again after authorization and any intervening describe.
        Ok(match playback.retain(key)? {
            Some(source) => SelectedPublication::Leased(Arc::new(source)),
            None => SelectedPublication::Local(key.clone()),
        })
    }

    pub(crate) fn resolve_retained_manifest_layers(
        &self,
        intent: &PlayIntent,
        format: SegmentFormat,
        expected: Option<&PublicationKey>,
        expand: bool,
    ) -> Option<(PublicationKey, Vec<String>)> {
        self.registry()
            .retained_layers(intent, format, expected, expand)
    }

    pub(crate) fn check_start_capacity(
        &self,
        stream: &StreamIdentifier,
        current: Option<&PublicationKey>,
    ) -> CmafPackagerResult<()> {
        if !self
            .registry()
            .can_start_generation(stream, current, self.config().max_packagers())
        {
            return Err(StreamCenterError::Busy.into());
        }
        Ok(())
    }

    pub fn shutdown(&self) {
        self.inner.shutdown.cancel();
    }

    pub async fn shutdown_and_wait(&self) {
        self.inner.shutdown.cancel();
        let mut tasks = {
            let mut guard = self.inner.tasks.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        if let Err(elapsed) =
            tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, drain_workers(&mut tasks)).await
        {
            log_failure!(
                WARN,
                "cmaf.drain",
                &ContextError::with_frame(
                    elapsed,
                    frame!(
                        "cmaf.drain",
                        remaining = tasks.len(),
                        timeout_s = SHUTDOWN_DRAIN_TIMEOUT.as_secs()
                    )
                ),
                reason!("cmaf.drain_timeout"),
                "CMAF workers exceeded the shutdown deadline"
            );
            tasks.abort_all();
            drain_workers(&mut tasks).await;
        }
        let drained = self
            .inner
            .registry
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .drain();
        for item in drained {
            item.close();
        }
    }

    pub(crate) fn check_access(
        &self,
        request: &AuthorizedRequest<PlayIntent>,
        format: SegmentFormat,
    ) -> CmafPackagerResult<()> {
        if request.grant().is_expired()
            || !matches!(
                (request.meta().protocol, format),
                (
                    AuthProtocol::Hls,
                    SegmentFormat::Cmaf | SegmentFormat::MpegTs
                ) | (
                    AuthProtocol::Dash,
                    SegmentFormat::Cmaf | SegmentFormat::DashIsoff
                )
            )
        {
            return Err(CmafPackagerError::Forbidden);
        }
        if format != SegmentFormat::Cmaf && !self.supports_clear_alternatives() {
            return Err(CmafPackagerError::NoCompatibleTracks);
        }
        if self.inner.shutdown.is_cancelled() {
            return Err(StreamCenterError::Closed.into());
        }
        Ok(())
    }

    /// Look up an existing active or `eos_grace`-retained CMAF packager window strictly by its
    /// non-reusable `instance_id` and verify that the authorized request's `(stream, layer, tracks)`
    /// matches the instance's key. Never starts a new packager and never falls back to a different
    /// publication generation.
    pub fn get_by_instance(
        &self,
        request: &AuthorizedRequest<PlayIntent>,
        instance_id: &str,
    ) -> CmafPackagerResult<Arc<CmafPackagerHandle>> {
        self.resolve_by_instance(request, instance_id, SegmentFormat::Cmaf)
            .map(|window| window.handle)
    }

    /// An HTTP asset also needs the observation lease for its pending response.
    pub(crate) fn resolve_by_instance(
        &self,
        request: &AuthorizedRequest<PlayIntent>,
        instance_id: &str,
        format: SegmentFormat,
    ) -> CmafPackagerResult<ResolvedWindow> {
        self.check_access(request, format)?;
        self.registry()
            .by_instance(&PackagerKey::new(request.payload(), format), instance_id)
            .ok_or(CmafPackagerError::NotFound)
    }

    /// A withdrawn HLS playlist may still have outstanding asset leases.
    /// This exact-instance lookup never reactivates an idle live source.
    pub(crate) fn resolve_hls_asset(
        &self,
        request: &AuthorizedRequest<PlayIntent>,
        instance_id: &str,
        format: SegmentFormat,
    ) -> CmafPackagerResult<ResolvedWindow> {
        self.check_access(request, format)?;
        if request.meta().protocol != AuthProtocol::Hls {
            return Err(CmafPackagerError::Forbidden);
        }
        self.registry()
            .hls_asset(&PackagerKey::new(request.payload(), format), instance_id)
            .ok_or(CmafPackagerError::NotFound)
    }

    /// Return the active CMAF packager for the authorized `PlayIntent`, lazily spawning one
    /// against the live publication returned by `StreamCenter::describe_layer` if none exists
    /// (or if superseded by a newer publication).
    pub async fn get_or_start(
        &self,
        request: &AuthorizedRequest<PlayIntent>,
        center: &StreamCenterHandle,
        obs_hub: &ObservabilityHub,
    ) -> CmafPackagerResult<Arc<CmafPackagerHandle>> {
        self.get_or_start_for_publication(
            request,
            SegmentFormat::Cmaf,
            None,
            center,
            &Playback::default(),
            obs_hub,
        )
        .await
        .map(|window| window.handle)
    }

    /// Same as [`Self::get_or_start`], except when a manifest selection is provided,
    /// strictly binds to or spawns against that exact [`PublicationKey`] so multi-layer master
    /// playlists and MPDs never mix layers across publication generations.
    pub(crate) async fn get_or_start_for_publication(
        &self,
        request: &AuthorizedRequest<PlayIntent>,
        format: SegmentFormat,
        selection: Option<&SelectedPublication>,
        center: &StreamCenterHandle,
        playback: &Playback,
        obs_hub: &ObservabilityHub,
    ) -> CmafPackagerResult<ResolvedWindow> {
        self.check_access(request, format)?;
        let expected_publication = selection.map(SelectedPublication::key);
        if let Ok(mut tasks) = self.inner.tasks.try_lock() {
            reap_finished_workers(&mut tasks);
        }

        let intent = request.payload();
        let key = PackagerKey::new(intent, format);
        let layer = intent.options.preferred_layer();
        let mut expiry = crate::sessions::GrantDeadline::new(request.grant().expires_at);
        for _ in 0..MAX_DESCRIBE_RETRIES {
            let observed = {
                let registry = self.registry();
                if let Some(target) = expected_publication
                    && let Some(handle) = registry.retained(&key, target)
                {
                    return Ok(handle);
                }
                registry.revision()
            };

            let desc = match expiry
                .run_control(playback.inspect(center, &intent.stream, layer))
                .await
            {
                crate::sessions::BoundedControl::GrantExpired => {
                    return Err(CmafPackagerError::Forbidden);
                }
                crate::sessions::BoundedControl::Timeout(elapsed) => {
                    return Err(CmafPackagerError::describe_timeout(elapsed));
                }
                crate::sessions::BoundedControl::Ready(desc) => desc,
            };
            self.check_access(request, format)?;
            let publication = match desc {
                Ok(desc) => desc.key(),
                Err(err @ StreamCenterError::StreamNotFound(_)) => {
                    let registry = self.registry();
                    let retained = match expected_publication {
                        Some(target) => registry.retained(&key, target),
                        None => registry.active(&key, None),
                    };
                    return retained.ok_or_else(|| err.into());
                }
                Err(err) => return Err(err.into()),
            };
            if let Some(target) = expected_publication
                && &publication != target
            {
                return self
                    .registry()
                    .retained(&key, target)
                    .ok_or(CmafPackagerError::NotFound);
            }

            #[cfg(test)]
            if let Some(hook) = self.take_after_describe_hook() {
                hook.await;
            }

            if let Some(handle) = self.registry().active(&key, Some(&publication)) {
                return Ok(handle);
            }

            // Every new layer of this manifest uses the same reservation.
            // A concurrent winner never inherits the loser's lease.
            let source = match selection {
                Some(selection) => selection.for_worker(self, playback)?,
                None => None,
            };
            // No await between committing a slot and assigning its worker. Shutdown
            // takes the task set under the same mutex before draining the registry.
            let (entry, evicted) = {
                let mut registry = self
                    .inner
                    .registry
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                let mut tasks = self.inner.tasks.lock().unwrap_or_else(|e| e.into_inner());
                self.check_access(request, format)?;
                let (entry, evicted) = match registry.commit(
                    &key,
                    &publication,
                    observed,
                    &self.inner.config,
                    &self.inner.shutdown,
                )? {
                    Commit::Retry => continue,
                    Commit::Existing(handle) => return Ok(handle),
                    Commit::Inserted { entry, evicted } => (entry, evicted),
                };
                let vod = self
                    .inner
                    .vod_archive
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                tasks.spawn(run_packager_loop(
                    entry.clone(),
                    intent.options.clone(),
                    center.clone(),
                    obs_hub.clone(),
                    self.inner.registry.clone(),
                    PackagerInputs {
                        playback: playback.clone(),
                        source,
                        vod_archive: vod,
                    },
                ));
                (entry, evicted)
            };
            if let Some(old) = evicted {
                old.close();
            }
            return Ok(entry.resolved());
        }
        Err(StreamCenterError::Busy.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture_logs() -> (
        yams_diagnostics::testing::LogBuffer,
        tracing::subscriber::DefaultGuard,
    ) {
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(logs.writer())
            .finish();
        (logs, yams_diagnostics::testing::set_default!(subscriber))
    }

    #[tokio::test]
    async fn request_reaps_a_panicked_worker_without_changing_the_new_request_error() {
        use server_utils::auth::{AdmissionService, AuthCredential, RequestMeta, authorize};
        use stream_center::stream_center::StreamCenter;

        let manager = CmafPackagerManager::default();
        let auth = authorize(
            &AdmissionService::local_development(),
            RequestMeta::new(
                AuthProtocol::Hls,
                Some("127.0.0.1:1234".parse().unwrap()),
                None,
            ),
            PlayIntent {
                stream: StreamIdentifier::new("live".into(), "next".into()).unwrap(),
                options: Default::default(),
            },
            &AuthCredential::None,
        )
        .await
        .unwrap();
        let crashed = manager
            .inner
            .tasks
            .lock()
            .unwrap()
            .spawn(async { panic!("PRIVATE_WORKER_PAYLOAD") });
        while !crashed.is_finished() {
            tokio::task::yield_now().await;
        }

        let (logs, _guard) = capture_logs();
        let closed = StreamCenter::new().handle();
        let result = manager
            .get_or_start(&auth, &closed, &ObservabilityHub::noop())
            .await;
        assert!(matches!(
            result,
            Err(CmafPackagerError::StreamCenterError(
                StreamCenterError::Closed
            ))
        ));
        let output = logs.contents();
        assert_eq!(output.lines().count(), 1, "{output}");
        assert!(output.contains("task.panicked") && !output.contains("PRIVATE"));
        manager.shutdown_and_wait().await;
        assert_eq!(logs.contents(), output);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_reports_worker_panic_and_drain_timeout_once_without_panic_text() {
        let manager = CmafPackagerManager::default();
        let (logs, _guard) = capture_logs();
        let stalled = {
            let mut tasks = manager.inner.tasks.lock().unwrap();
            tasks.spawn(async {});
            tasks.spawn(async { panic!("PRIVATE_WORKER_PAYLOAD") });
            tasks.spawn(std::future::pending())
        };
        manager.shutdown_and_wait().await;
        assert!(
            stalled.is_finished(),
            "shutdown must reap the stalled worker"
        );
        manager.shutdown_and_wait().await;
        let output = logs.contents();
        assert_eq!(output.lines().count(), 2, "{output}");
        assert_eq!(output.matches("task.panicked").count(), 1, "{output}");
        for field in [
            "ERROR",
            "cmaf.worker",
            "task_id=",
            "WARN",
            "cmaf.drain_timeout",
            "remaining=1",
        ] {
            assert!(output.contains(field), "{output}");
        }
        assert!(!output.contains("PRIVATE"));
        assert!(!output.contains("task.cancelled"));
    }

    #[derive(Debug)]
    struct ExpiringGrant(Duration);
    impl server_utils::auth::Authenticator for ExpiringGrant {
        fn authenticate<'a>(
            &'a self,
            _: &'a server_utils::auth::AuthRequest<'_>,
        ) -> server_utils::auth::AuthFuture<'a> {
            let ttl = self.0;
            Box::pin(async move {
                Ok(server_utils::auth::Identity {
                    subject: server_utils::auth::Subject::Authenticated {
                        issuer: "test".into(),
                        id: "u".into(),
                    },
                    expires_at: Some(tokio::time::Instant::now() + ttl),
                })
            })
        }
    }
    impl server_utils::auth::AccessPolicy for ExpiringGrant {
        fn evaluate(
            &self,
            _: server_utils::auth::PolicyInput<'_>,
        ) -> Result<server_utils::auth::Decision, server_utils::auth::AuthError> {
            Ok(server_utils::auth::Decision::Allow(Default::default()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_center_times_out_describe_with_503_and_respects_shorter_grant() {
        use axum::response::IntoResponse;
        use server_utils::auth::{AdmissionService, AuthCredential, RequestMeta, authorize};
        use stream_center::stream_center::StreamCenter;
        use yams_diagnostics::find_source;

        let manager = CmafPackagerManager::default();
        let _center = StreamCenter::new();
        let id = StreamIdentifier::new("live".into(), "stalled_desc".into()).unwrap();
        let auth = authorize(
            &AdmissionService::local_development(),
            RequestMeta::new(
                AuthProtocol::Hls,
                Some("127.0.0.1:1234".parse().unwrap()),
                None,
            ),
            PlayIntent {
                stream: id.clone(),
                options: Default::default(),
            },
            &AuthCredential::None,
        )
        .await
        .unwrap();

        let (logs, _guard) = capture_logs();
        let err = manager
            .get_or_start(&auth, &_center.handle(), &ObservabilityHub::noop())
            .await
            .unwrap_err();
        assert!(matches!(err, CmafPackagerError::ControlTimeout(_)));
        assert!(find_source::<tokio::time::error::Elapsed>(&err).is_some());
        let http = crate::errors::HttpServerError::from(err);
        assert_eq!(http.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(http.reason().code(), "cmaf.describe_timeout");
        assert_eq!(
            http.into_response().status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        let output = logs.contents();
        assert_eq!(output.lines().count(), 1, "{output}");
        assert!(
            output.contains("WARN") && output.contains("cmaf.describe_timeout"),
            "{output}"
        );

        let short_auth = AdmissionService::new(
            Arc::new(ExpiringGrant(Duration::from_secs(1))),
            Arc::new(ExpiringGrant(Duration::from_secs(1))),
        );
        let auth = authorize(
            &short_auth,
            RequestMeta::new(AuthProtocol::Hls, None, None),
            PlayIntent {
                stream: id,
                options: Default::default(),
            },
            &AuthCredential::None,
        )
        .await
        .unwrap();
        let err = manager
            .get_or_start(&auth, &_center.handle(), &ObservabilityHub::noop())
            .await
            .unwrap_err();
        assert!(matches!(err, CmafPackagerError::Forbidden));
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_center_worker_subscribe_timeout_logs_once_without_duplicate_response_log() {
        use axum::response::IntoResponse;
        use stream_center::stream_center::StreamCenter;
        use stream_types::PublicationId;
        use yams_diagnostics::find_source;

        let _center = StreamCenter::new();
        let registry = Arc::new(RwLock::new(PackagerRegistry::default()));
        let intent = PlayIntent {
            stream: StreamIdentifier::new("live".into(), "stalled_worker".into()).unwrap(),
            options: Default::default(),
        };
        let key = PackagerKey::new(&intent, SegmentFormat::Cmaf);
        let publication = PublicationKey {
            stream_id: intent.stream.clone(),
            id: PublicationId::default(),
        };
        let config = CmafPackagerConfig::default();
        let stop = CancellationToken::new();
        let Commit::Inserted { entry, .. } = registry
            .write()
            .unwrap()
            .commit(&key, &publication, 0, &config, &stop)
            .unwrap()
        else {
            panic!("expected newly inserted packager entry");
        };
        let handle = entry.handle.clone();

        let (logs, _guard) = capture_logs();
        run_packager_loop(
            entry,
            intent.options,
            _center.handle(),
            ObservabilityHub::noop(),
            registry,
            PackagerInputs {
                playback: Playback::default(),
                source: None,
                vod_archive: None,
            },
        )
        .await;
        let output = logs.contents();
        assert_eq!(output.lines().count(), 1, "{output}");
        assert!(
            output.contains("WARN") && output.contains("cmaf.subscribe_timeout"),
            "{output}"
        );

        let err = handle.terminal_or_default();
        assert!(matches!(err, CmafPackagerError::SubscribeTimeout(_)));
        assert!(find_source::<tokio::time::error::Elapsed>(&err).is_some());
        let http = crate::errors::HttpServerError::from(err);
        assert_eq!(http.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(http.reason().code(), "cmaf.subscribe_timeout");
        assert_eq!(
            http.into_response().status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(logs.contents(), output);
    }
}
