//! Shared background CMAF segmenter lifecycle manager, slot generation tracker, and
//! non-reusable instance retention store.
//!
//! Each active `(StreamIdentifier, Option<LayerId>, TrackSelection)` owns at most one active
//! background `StreamCenter` subscription + `CmafSegmenter` task in `active_by_key`, while
//! `instances_by_id` retains both active and `eos_grace` windows by unique `instance_id`
//! (capped within `max_packagers`).

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
#[cfg(test)]
use std::{future::Future, pin::Pin};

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
    worker::run_packager_loop,
};

const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_DESCRIBE_RETRIES: usize = 4;
pub(super) const MAX_RETAINED_SLOT_GENERATIONS: usize = 4096;

pub(super) type PackagerKey = (StreamIdentifier, Option<String>, u8);

fn track_key(tracks: TrackSelection) -> u8 {
    match tracks {
        TrackSelection::Auto => 0,
        TrackSelection::AudioOnly => 1,
        TrackSelection::VideoOnly => 2,
    }
}

fn play_protocol_for_auth(protocol: AuthProtocol) -> Option<PlayProtocol> {
    match protocol {
        AuthProtocol::Hls => Some(PlayProtocol::HLS),
        AuthProtocol::Dash => Some(PlayProtocol::DASH),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub(super) struct ManagedPackager {
    pub(super) key: PackagerKey,
    pub(super) publication_key: PublicationKey,
    pub(super) handle: Arc<CmafPackagerHandle>,
    pub(super) stop: CancellationToken,
}

#[derive(Debug, Default)]
pub(super) struct PackagerRegistry {
    next_generation: u64,
    slot_generations: HashMap<PackagerKey, u64>,
    inactive_generation_order: VecDeque<PackagerKey>,
    pub(super) active_by_key: HashMap<PackagerKey, ManagedPackager>,
    pub(super) instances_by_id: HashMap<String, ManagedPackager>,
}

impl PackagerRegistry {
    #[inline]
    pub(super) fn slot_generation(&self, key: &PackagerKey) -> Option<u64> {
        self.slot_generations.get(key).copied()
    }

    pub(super) fn bump_slot_generation(&mut self, key: &PackagerKey) {
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.slot_generations
            .insert(key.clone(), self.next_generation);
    }

    fn record_inactive_key(&mut self, key: PackagerKey, max_retained: usize) {
        self.inactive_generation_order.push_back(key);
        while self.inactive_generation_order.len() > max_retained {
            if let Some(old_key) = self.inactive_generation_order.pop_front()
                && !self.active_by_key.contains_key(&old_key)
            {
                self.slot_generations.remove(&old_key);
            }
        }
    }

    pub(super) fn prune_closed(&mut self) {
        self.instances_by_id
            .retain(|_, m| !m.handle.is_closed_or_failed());
        let closed_keys: Vec<PackagerKey> = self
            .active_by_key
            .iter()
            .filter(|(_, m)| m.handle.is_closed_or_failed())
            .map(|(k, _)| k.clone())
            .collect();
        for k in closed_keys {
            self.active_by_key.remove(&k);
            self.bump_slot_generation(&k);
            self.record_inactive_key(k, MAX_RETAINED_SLOT_GENERATIONS);
        }
    }

    pub(super) fn remove_finished_instance(
        &mut self,
        key: &PackagerKey,
        handle: &Arc<CmafPackagerHandle>,
        max_retained: usize,
    ) {
        self.instances_by_id.remove(handle.instance_id());
        let remove_active = self
            .active_by_key
            .get(key)
            .is_some_and(|existing| Arc::ptr_eq(&existing.handle, handle));
        if remove_active {
            self.active_by_key.remove(key);
            self.bump_slot_generation(key);
            self.record_inactive_key(key.clone(), max_retained);
        }
    }

    pub(super) fn evict_one_reclaimable(
        &mut self,
        replacing_key: &PackagerKey,
    ) -> Option<ManagedPackager> {
        let candidate_id = self
            .instances_by_id
            .iter()
            .filter_map(|(id, m)| {
                let is_active_for_its_key = self
                    .active_by_key
                    .get(&m.key)
                    .is_some_and(|act| Arc::ptr_eq(&act.handle, &m.handle));
                let is_superseded = !is_active_for_its_key || &m.key == replacing_key;
                if is_superseded || m.handle.is_ended() {
                    // Rank superseded instances ahead of active EOS-grace windows, then oldest access first.
                    let tier: u8 = if !is_active_for_its_key {
                        2
                    } else if &m.key == replacing_key {
                        1
                    } else {
                        0
                    };
                    Some((id.clone(), (tier, m.handle.last_accessed_age())))
                } else {
                    None
                }
            })
            .max_by_key(|(_, rank)| *rank)
            .map(|(id, _)| id)?;

        let evicted = self.instances_by_id.remove(&candidate_id)?;
        let was_active = self
            .active_by_key
            .get(&evicted.key)
            .is_some_and(|act| Arc::ptr_eq(&act.handle, &evicted.handle));
        if was_active {
            self.active_by_key.remove(&evicted.key);
            self.bump_slot_generation(&evicted.key);
            self.record_inactive_key(evicted.key.clone(), MAX_RETAINED_SLOT_GENERATIONS);
        }
        Some(evicted)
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

    pub fn active_packager_count(&self) -> usize {
        let guard = self
            .inner
            .registry
            .read()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .instances_by_id
            .values()
            .filter(|m| !m.handle.is_closed_or_failed())
            .count()
    }

    /// Return all active or EOS-grace layer keys (`None` for single-layer, `Some(rid)` for fixed
    /// simulcast layers) currently retained as the latest slot for `(stream, tracks)`.
    pub fn active_layers_for_stream(
        &self,
        stream: &StreamIdentifier,
        tracks: TrackSelection,
    ) -> Vec<Option<String>> {
        let tk = track_key(tracks);
        let guard = self
            .inner
            .registry
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let mut layers: Vec<Option<String>> = guard
            .active_by_key
            .iter()
            .filter(|((s, _, t), managed)| {
                s == stream && *t == tk && !managed.handle.is_closed_or_failed()
            })
            .map(|((_, layer, _), _)| layer.clone())
            .collect();
        layers.sort();
        layers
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
        let drained: Vec<ManagedPackager> = {
            let mut guard = self
                .inner
                .registry
                .write()
                .unwrap_or_else(|e| e.into_inner());
            guard.active_by_key.clear();
            guard.instances_by_id.drain().map(|(_, v)| v).collect()
        };
        for item in drained {
            item.handle.set_closed();
            item.stop.cancel();
        }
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
        if play_protocol_for_auth(request.meta().protocol).is_none() || request.grant().is_expired()
        {
            return Err(CmafPackagerError::Forbidden);
        }
        if self.inner.shutdown.is_cancelled() {
            return Err(StreamCenterError::Closed.into());
        }

        let intent = request.payload();
        let expected_key: PackagerKey = (
            intent.stream.clone(),
            intent.options.preferred_layer().map(str::to_owned),
            track_key(intent.options.tracks()),
        );

        let guard = self
            .inner
            .registry
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let Some(managed) = guard.instances_by_id.get(instance_id) else {
            return Err(CmafPackagerError::NotFound);
        };
        if managed.key != expected_key || managed.handle.is_closed_or_failed() {
            return Err(CmafPackagerError::NotFound);
        }
        managed.handle.touch();
        Ok(managed.handle.clone())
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
        let Some(protocol) = play_protocol_for_auth(request.meta().protocol) else {
            return Err(CmafPackagerError::Forbidden);
        };
        let grant = request.grant();
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        if self.inner.shutdown.is_cancelled() {
            return Err(StreamCenterError::Closed.into());
        }
        if let Ok(mut tasks) = self.inner.tasks.try_lock() {
            while tasks.try_join_next().is_some() {}
        }

        let intent = request.payload();
        let stream = &intent.stream;
        let options = &intent.options;
        let key: PackagerKey = (
            stream.clone(),
            options.preferred_layer().map(str::to_owned),
            track_key(options.tracks()),
        );

        for _ in 0..MAX_DESCRIBE_RETRIES {
            let observed_gen = {
                let guard = self
                    .inner
                    .registry
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                guard.slot_generation(&key)
            };

            let desc = match center
                .describe_layer(stream, options.preferred_layer())
                .await
            {
                Ok(desc) => desc,
                Err(err @ StreamCenterError::StreamNotFound(_)) => {
                    // Allow active / EOS-grace packager windows to serve `#EXT-X-ENDLIST`, static MPDs,
                    // and trailing segments briefly after the publisher closes.
                    let guard = self
                        .inner
                        .registry
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(existing) = guard.active_by_key.get(&key)
                        && !existing.handle.is_closed_or_failed()
                    {
                        existing.handle.touch();
                        return Ok(existing.handle.clone());
                    }
                    return Err(err.into());
                }
                Err(err) => return Err(err.into()),
            };
            if grant.is_expired() {
                return Err(CmafPackagerError::Forbidden);
            }
            let pub_key = desc.key();

            #[cfg(test)]
            if let Some(hook) = self.take_after_describe_hook() {
                hook.await;
            }

            {
                let guard = self
                    .inner
                    .registry
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = guard.active_by_key.get(&key)
                    && existing.publication_key == pub_key
                    && !existing.handle.is_closed_or_failed()
                {
                    existing.handle.touch();
                    return Ok(existing.handle.clone());
                }
            }

            let commit_outcome = {
                let mut guard = self
                    .inner
                    .registry
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                if self.inner.shutdown.is_cancelled() {
                    return Err(StreamCenterError::Closed.into());
                }
                if let Some(existing) = guard.active_by_key.get(&key)
                    && existing.publication_key == pub_key
                    && !existing.handle.is_closed_or_failed()
                {
                    existing.handle.touch();
                    return Ok(existing.handle.clone());
                }

                // If another caller modified this slot while our `describe_layer` was in flight,
                // never overwrite or cancel the newer publication; re-run `describe_layer` instead.
                if guard.slot_generation(&key) != observed_gen {
                    None
                } else {
                    guard.prune_closed();

                    let max_packagers = self.inner.config.max_packagers();
                    let mut evicted = Vec::new();
                    while guard.instances_by_id.len() >= max_packagers {
                        if let Some(victim) = guard.evict_one_reclaimable(&key) {
                            evicted.push(victim);
                        } else {
                            break;
                        }
                    }
                    if guard.instances_by_id.len() >= max_packagers {
                        for victim in evicted {
                            victim.handle.set_closed();
                            victim.stop.cancel();
                        }
                        return Err(StreamCenterError::Busy.into());
                    }

                    // Lock `tasks` synchronously under `registry.write()` with zero `.await` points
                    // so cancellation can never orphan a map entry, observability node, or worker.
                    let mut tasks = self.inner.tasks.lock().unwrap_or_else(|e| e.into_inner());
                    if self.inner.shutdown.is_cancelled() {
                        for victim in evicted {
                            victim.handle.set_closed();
                            victim.stop.cancel();
                        }
                        return Err(StreamCenterError::Closed.into());
                    }

                    let stop = self.inner.shutdown.child_token();
                    let handle = Arc::new(CmafPackagerHandle::new(self.inner.config.clone()));
                    let instance_id = handle.instance_id().to_owned();

                    let proto_label = if protocol == PlayProtocol::DASH {
                        "dash"
                    } else {
                        "hls"
                    };
                    let obs = CmafPackagerObs::register(
                        obs_hub,
                        proto_label,
                        stream.to_string(),
                        options.preferred_layer().map(str::to_owned),
                    );

                    let managed = ManagedPackager {
                        key: key.clone(),
                        publication_key: pub_key.clone(),
                        handle: handle.clone(),
                        stop: stop.clone(),
                    };

                    guard.bump_slot_generation(&key);
                    guard.active_by_key.insert(key.clone(), managed.clone());
                    guard.instances_by_id.insert(instance_id, managed);

                    let registry = self.inner.registry.clone();
                    let task_handle = handle.clone();
                    let center_clone = center.clone();
                    let options_clone = options.clone();
                    let task_key = key.clone();
                    let task_protocol = protocol.clone();
                    tasks.spawn(async move {
                        run_packager_loop(
                            task_protocol,
                            task_key,
                            pub_key,
                            options_clone,
                            center_clone,
                            obs,
                            task_handle,
                            registry,
                            stop,
                        )
                        .await;
                    });

                    Some((handle, evicted))
                }
            };

            if let Some((handle, evicted)) = commit_outcome {
                for old in evicted {
                    old.handle.set_closed();
                    old.stop.cancel();
                }
                return Ok(handle);
            }
        }

        Err(StreamCenterError::Busy.into())
    }
}
