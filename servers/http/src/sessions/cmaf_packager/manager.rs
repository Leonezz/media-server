//! Authorize access to CMAF windows, resolve live publications, and own the
//! complete lifecycle of workers registered for those windows.

#[cfg(test)]
use std::{future::Future, pin::Pin};
use std::{
    sync::{Arc, Mutex, RwLock, RwLockReadGuard},
    time::Duration,
};

use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use observability::ObservabilityHub;
use server_utils::auth::{AuthProtocol, AuthorizedRequest, PlayIntent};
use stream_center::{
    errors::StreamCenterError, events::PublicationKey, stream_center::StreamCenterHandle,
    stream_source::PlayProtocol,
};
use stream_types::{StreamIdentifier, TrackSelection};

use super::{
    config::CmafPackagerConfig,
    errors::{CmafPackagerError, CmafPackagerResult},
    handle::CmafPackagerHandle,
    obs::CmafPackagerObs,
    registry::{Commit, PackagerKey, PackagerRegistry},
    worker::run_packager_loop,
};

const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_DESCRIBE_RETRIES: usize = 4;

fn play_protocol_for_auth(protocol: AuthProtocol) -> Option<PlayProtocol> {
    match protocol {
        AuthProtocol::Hls => Some(PlayProtocol::HLS),
        AuthProtocol::Dash => Some(PlayProtocol::DASH),
        _ => None,
    }
}

struct CmafPackagerInner {
    config: CmafPackagerConfig,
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
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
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
                registry: Arc::new(RwLock::new(PackagerRegistry::default())),
                tasks: Mutex::new(JoinSet::new()),
                shutdown: CancellationToken::new(),
                #[cfg(test)]
                after_describe_hook: Mutex::new(None),
            }),
        }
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

    pub fn active_packager_count(&self) -> usize {
        self.registry().count()
    }

    pub(crate) fn resolve_retained_manifest_layers(
        &self,
        stream: &StreamIdentifier,
        tracks: TrackSelection,
        preferred_layer: Option<&str>,
    ) -> Option<(PublicationKey, Vec<String>)> {
        self.registry()
            .retained_layers(stream, tracks, preferred_layer)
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
        if tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
            while tasks.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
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

    fn check_access(
        &self,
        request: &AuthorizedRequest<PlayIntent>,
    ) -> CmafPackagerResult<PlayProtocol> {
        if request.grant().is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        if self.inner.shutdown.is_cancelled() {
            return Err(StreamCenterError::Closed.into());
        }
        play_protocol_for_auth(request.meta().protocol).ok_or(CmafPackagerError::Forbidden)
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
        self.check_access(request)?;
        self.registry()
            .by_instance(&PackagerKey::from(request.payload()), instance_id)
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
        self.get_or_start_for_publication(request, None, center, obs_hub)
            .await
    }

    /// Same as [`Self::get_or_start`], except when `expected_publication` is `Some(pub_key)`,
    /// strictly binds to or spawns against that exact [`PublicationKey`] so multi-layer master
    /// playlists and MPDs never mix layers across publication generations.
    pub(crate) async fn get_or_start_for_publication(
        &self,
        request: &AuthorizedRequest<PlayIntent>,
        expected_publication: Option<&PublicationKey>,
        center: &StreamCenterHandle,
        obs_hub: &ObservabilityHub,
    ) -> CmafPackagerResult<Arc<CmafPackagerHandle>> {
        let protocol = self.check_access(request)?;
        if let Ok(mut tasks) = self.inner.tasks.try_lock() {
            while tasks.try_join_next().is_some() {}
        }

        let intent = request.payload();
        let key = PackagerKey::from(intent);
        let layer = intent.options.preferred_layer();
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

            let desc = center.describe_layer(&intent.stream, layer).await;
            self.check_access(request)?;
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

            // No await between committing a slot and assigning its worker. Shutdown
            // takes the task set under the same mutex before draining the registry.
            let (entry, evicted) = {
                let mut registry = self
                    .inner
                    .registry
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                let mut tasks = self.inner.tasks.lock().unwrap_or_else(|e| e.into_inner());
                self.check_access(request)?;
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
                let obs = CmafPackagerObs::register(
                    obs_hub,
                    if protocol == PlayProtocol::DASH {
                        "dash"
                    } else {
                        "hls"
                    },
                    intent.stream.to_string(),
                    layer.map(str::to_owned),
                );
                tasks.spawn(run_packager_loop(
                    protocol,
                    key,
                    publication,
                    intent.options.clone(),
                    center.clone(),
                    obs,
                    entry.handle.clone(),
                    self.inner.registry.clone(),
                    entry.stop.clone(),
                ));
                (entry, evicted)
            };
            if let Some(old) = evicted {
                old.close();
            }
            return Ok(entry.handle.clone());
        }
        Err(StreamCenterError::Busy.into())
    }
}
