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
    pub(super) spawn_seq: u64,
    pub(super) handle: Arc<CmafPackagerHandle>,
    pub(super) stop: CancellationToken,
}

#[derive(Debug, Default)]
pub(super) struct PackagerRegistry {
    next_generation: u64,
    next_spawn_seq: u64,
    slot_generations: HashMap<PackagerKey, u64>,
    inactive_generation_order: VecDeque<PackagerKey>,
    stream_generations: HashMap<StreamIdentifier, u64>,
    inactive_stream_order: VecDeque<StreamIdentifier>,
    pub(super) active_by_key: HashMap<PackagerKey, ManagedPackager>,
    pub(super) instances_by_id: HashMap<String, ManagedPackager>,
}

impl PackagerRegistry {
    #[inline]
    pub(super) fn alloc_spawn_seq(&mut self) -> u64 {
        self.next_spawn_seq = self.next_spawn_seq.wrapping_add(1).max(1);
        self.next_spawn_seq
    }

    #[inline]
    pub(super) fn slot_generation(&self, key: &PackagerKey) -> Option<u64> {
        self.slot_generations.get(key).copied()
    }

    #[inline]
    pub(super) fn stream_generation(&self, stream: &StreamIdentifier) -> Option<u64> {
        self.stream_generations.get(stream).copied()
    }

    pub(super) fn bump_slot_generation(&mut self, key: &PackagerKey) {
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.slot_generations
            .insert(key.clone(), self.next_generation);
    }

    pub(super) fn bump_stream_generation(&mut self, stream: &StreamIdentifier) {
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.stream_generations
            .insert(stream.clone(), self.next_generation);
        self.inactive_stream_order.push_back(stream.clone());
        while self.inactive_stream_order.len() > MAX_RETAINED_SLOT_GENERATIONS {
            if let Some(old_stream) = self.inactive_stream_order.pop_front()
                && !self.active_by_key.keys().any(|(s, _, _)| s == &old_stream)
            {
                self.stream_generations.remove(&old_stream);
            }
        }
    }

    /// Demote any active slots of `stream` belonging to an older `PublicationKey` out of
    /// `active_by_key` while keeping their windows in `instances_by_id` for `eos_grace`
    /// instance-bound playback.
    pub(super) fn demote_other_publications(
        &mut self,
        stream: &StreamIdentifier,
        active_pub_key: &PublicationKey,
    ) {
        let stale_keys: Vec<PackagerKey> = self
            .active_by_key
            .iter()
            .filter(|((s, _, _), m)| s == stream && &m.publication_key != active_pub_key)
            .map(|(k, _)| k.clone())
            .collect();
        if !stale_keys.is_empty() {
            for k in stale_keys {
                self.active_by_key.remove(&k);
                self.bump_slot_generation(&k);
                self.record_inactive_key(k, MAX_RETAINED_SLOT_GENERATIONS);
            }
            self.bump_stream_generation(stream);
        }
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

    /// Select the single most recent retained [`PublicationKey`] for `(stream, tracks)` (filtered
    /// by `preferred_layer` when specified) and return all retained layer keys belonging strictly
    /// to that same [`PublicationKey`].
    pub fn latest_retained_publication(
        &self,
        stream: &StreamIdentifier,
        tracks: TrackSelection,
        preferred_layer: Option<&str>,
    ) -> Option<(PublicationKey, Vec<Option<String>>)> {
        let tk = track_key(tracks);
        let guard = self
            .inner
            .registry
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let latest_pub = guard
            .active_by_key
            .iter()
            .filter(|((s, layer, t), managed)| {
                s == stream
                    && *t == tk
                    && !managed.handle.is_closed_or_failed()
                    && preferred_layer.is_none_or(|wanted| layer.as_deref() == Some(wanted))
            })
            .max_by_key(|(_, managed)| managed.spawn_seq)
            .map(|(_, managed)| managed.publication_key.clone())?;

        let mut layers: Vec<Option<String>> = guard
            .active_by_key
            .iter()
            .filter(|((s, _, t), managed)| {
                s == stream
                    && *t == tk
                    && managed.publication_key == latest_pub
                    && !managed.handle.is_closed_or_failed()
            })
            .map(|((_, layer, _), _)| layer.clone())
            .collect();
        layers.sort();
        Some((latest_pub, layers))
    }

    /// Resolve the single latest retained [`PublicationKey`] and its candidate fixed simulcast RIDs
    /// for top-level HLS master playlist and DASH MPD requests during `eos_grace` retention.
    ///
    /// Within the selected publication and [`TrackSelection`], explicit fixed layers (`Some(rid)`)
    /// take precedence whenever present — even if an un-layered (`None`) auto-layer packager was
    /// also cached on the same publication — falling back to auto-layer (`Vec::new()`) only when
    /// no fixed layers exist (or when `preferred_layer` / audio-only `tracks` requests single-layer).
    pub fn resolve_retained_manifest_layers(
        &self,
        stream: &StreamIdentifier,
        tracks: TrackSelection,
        preferred_layer: Option<&str>,
    ) -> Option<(PublicationKey, Vec<String>)> {
        let (retained_pub, cached) =
            self.latest_retained_publication(stream, tracks, preferred_layer)?;
        let rids = if preferred_layer.is_none() && tracks.video() {
            cached.into_iter().flatten().collect()
        } else {
            Vec::new()
        };
        Some((retained_pub, rids))
    }

    /// Return all active or EOS-grace layer keys (`None` for single-layer, `Some(rid)` for fixed
    /// simulcast layers) belonging to the single latest [`PublicationKey`] of `(stream, tracks)`.
    pub fn active_layers_for_stream(
        &self,
        stream: &StreamIdentifier,
        tracks: TrackSelection,
    ) -> Vec<Option<String>> {
        self.latest_retained_publication(stream, tracks, None)
            .map_or_else(Vec::new, |(_, layers)| layers)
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
        self.get_or_start_for_publication(request, None, center, obs_hub)
            .await
    }

    /// Same as [`Self::get_or_start`], except when `expected_publication` is `Some(pub_key)`,
    /// strictly binds to or spawns against that exact [`PublicationKey`] so multi-layer master
    /// playlists and MPDs never mix layers across publication generations.
    pub async fn get_or_start_for_publication(
        &self,
        request: &AuthorizedRequest<PlayIntent>,
        expected_publication: Option<&PublicationKey>,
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

        let find_retained_for_pub = |guard: &PackagerRegistry, target_pub: &PublicationKey| {
            if let Some(existing) = guard.active_by_key.get(&key)
                && &existing.publication_key == target_pub
                && !existing.handle.is_closed_or_failed()
            {
                existing.handle.touch();
                return Some(existing.handle.clone());
            }
            guard
                .instances_by_id
                .values()
                .filter(|m| {
                    m.key == key
                        && &m.publication_key == target_pub
                        && !m.handle.is_closed_or_failed()
                })
                .max_by_key(|m| m.spawn_seq)
                .map(|m| {
                    m.handle.touch();
                    m.handle.clone()
                })
        };

        for _ in 0..MAX_DESCRIBE_RETRIES {
            let (observed_gen, observed_stream_gen) = {
                let guard = self
                    .inner
                    .registry
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(target_pub) = expected_publication
                    && let Some(existing) = find_retained_for_pub(&guard, target_pub)
                {
                    return Ok(existing);
                }
                (guard.slot_generation(&key), guard.stream_generation(stream))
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
                    if let Some(target_pub) = expected_publication {
                        if let Some(existing) = find_retained_for_pub(&guard, target_pub) {
                            return Ok(existing);
                        }
                        return Err(err.into());
                    }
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
            if let Some(target_pub) = expected_publication
                && &pub_key != target_pub
            {
                let guard = self
                    .inner
                    .registry
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = find_retained_for_pub(&guard, target_pub) {
                    return Ok(existing);
                }
                return Err(CmafPackagerError::NotFound);
            }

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

                // If another caller modified this slot or superseded this stream's publication
                // while our `describe_layer` was in flight, never overwrite or mix generations;
                // re-run `describe_layer` instead.
                if guard.slot_generation(&key) != observed_gen
                    || guard.stream_generation(stream) != observed_stream_gen
                {
                    None
                } else {
                    guard.prune_closed();
                    let is_new_stream_pub = !guard
                        .active_by_key
                        .iter()
                        .any(|((s, _, _), m)| s == stream && m.publication_key == pub_key);
                    guard.demote_other_publications(stream, &pub_key);
                    if is_new_stream_pub {
                        guard.bump_stream_generation(stream);
                    }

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
                    let spawn_seq = guard.alloc_spawn_seq();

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
                        spawn_seq,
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
