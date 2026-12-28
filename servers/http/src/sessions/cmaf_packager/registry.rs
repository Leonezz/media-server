//! Synchronous publication and window ownership. The manager holds the write lock
//! through worker registration, so an inserted window always has an owner.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use tokio_util::sync::CancellationToken;

use server_utils::auth::PlayIntent;
use stream_center::errors::StreamCenterError;
use stream_types::{PublicationKey, StreamIdentifier, TrackSelection};

use super::{
    CmafPackagerConfig, CmafPackagerHandle, CmafPackagerResult, SegmentFormat,
    obs::probe::WindowArchive,
};

const MAX_RECENT_CHANGES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct PackagerKey {
    pub(super) stream: StreamIdentifier,
    pub(super) format: SegmentFormat,
    layer: Option<String>,
    tracks: TrackSelection,
}

impl PackagerKey {
    pub(super) fn new(intent: &PlayIntent, format: SegmentFormat) -> Self {
        Self {
            format,
            stream: intent.stream.clone(),
            layer: intent.options.preferred_layer().map(str::to_owned),
            tracks: intent.options.tracks(),
        }
    }
}

#[derive(Debug)]
pub(super) struct ManagedPackager {
    pub(super) key: PackagerKey,
    pub(super) publication: PublicationKey,
    pub(super) handle: Arc<CmafPackagerHandle>,
    pub(super) archive: Arc<WindowArchive>,
    pub(super) stop: CancellationToken,
}

/// Acquire both references under the registry lock. The worker can finish
/// as soon as lookup returns, even before the handler starts its first wait.
pub(crate) struct ResolvedWindow {
    pub(crate) handle: Arc<CmafPackagerHandle>,
    pub(crate) archive: Arc<WindowArchive>,
}

impl ManagedPackager {
    pub(super) fn resolved(&self) -> ResolvedWindow {
        ResolvedWindow {
            handle: self.handle.clone(),
            archive: self.archive.clone(),
        }
    }

    fn acquire(&self) -> Option<ResolvedWindow> {
        if self.handle.is_closed_or_failed() {
            return None;
        }
        self.handle.touch();
        Some(self.resolved())
    }

    pub(super) fn close(&self) {
        self.handle.set_closed();
        self.stop.cancel();
    }
}

pub(super) enum Commit {
    Retry,
    Existing(ResolvedWindow),
    Inserted {
        entry: Arc<ManagedPackager>,
        evicted: Option<Arc<ManagedPackager>>,
    },
}

#[derive(Debug)]
struct Change {
    key: PackagerKey,
    publication_changed: bool,
}

/// A stream's active slots always belong to one publication. Superseded
/// instances remain addressable only by exact instance or publication.
#[derive(Debug, Default)]
pub(super) struct PackagerRegistry {
    active: HashMap<PackagerKey, Arc<ManagedPackager>>,
    instances: HashMap<String, Arc<ManagedPackager>>,
    revision: u64,
    recent_changes: VecDeque<Change>,
}

impl PackagerRegistry {
    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    fn record(&mut self, key: &PackagerKey, publication_changed: bool) {
        self.revision = self.revision.wrapping_add(1);
        if self.recent_changes.len() == MAX_RECENT_CHANGES {
            self.recent_changes.pop_front();
        }
        self.recent_changes.push_back(Change {
            key: key.clone(),
            publication_changed,
        });
    }

    // Only inspect changes made during describe_layer. If the history rolled
    // over, re-describe instead of mistaking a removed slot for an untouched one.
    fn changed_since(&self, key: &PackagerKey, observed: u64) -> bool {
        let changes = self.revision.wrapping_sub(observed);
        changes > self.recent_changes.len() as u64
            || self
                .recent_changes
                .iter()
                .rev()
                .take(changes as usize)
                .any(|change| {
                    &change.key == key
                        || (change.publication_changed && change.key.stream == key.stream)
                })
    }

    pub(super) fn count(&self) -> usize {
        self.instances
            .values()
            .filter(|m| !m.handle.is_closed_or_failed())
            .count()
    }

    pub(super) fn drain(&mut self) -> Vec<Arc<ManagedPackager>> {
        self.active.clear();
        self.instances.drain().map(|(_, entry)| entry).collect()
    }

    pub(super) fn by_instance(&self, key: &PackagerKey, id: &str) -> Option<ResolvedWindow> {
        self.instances.get(id).filter(|m| &m.key == key)?.acquire()
    }

    pub(super) fn hls_asset(&self, key: &PackagerKey, id: &str) -> Option<ResolvedWindow> {
        let entry = self.instances.get(id).filter(|m| &m.key == key)?;
        entry
            .acquire()
            .or_else(|| entry.handle.owes_media().then(|| entry.resolved()))
    }

    pub(super) fn active(
        &self,
        key: &PackagerKey,
        publication: Option<&PublicationKey>,
    ) -> Option<ResolvedWindow> {
        self.active
            .get(key)
            .filter(|m| publication.is_none_or(|p| p == &m.publication))?
            .acquire()
    }

    pub(super) fn retained(
        &self,
        key: &PackagerKey,
        publication: &PublicationKey,
    ) -> Option<ResolvedWindow> {
        self.active(key, Some(publication)).or_else(|| {
            self.instances
                .values()
                .filter(|m| &m.key == key && &m.publication == publication)
                .find_map(|m| m.acquire())
        })
    }

    pub(super) fn covered_windows(
        &self,
        intent: &PlayIntent,
        format: SegmentFormat,
        publication: &PublicationKey,
        layers: &[String],
    ) -> usize {
        let mut key = PackagerKey::new(intent, format);
        let present = |key: &PackagerKey| {
            self.active.get(key).is_some_and(|entry| {
                &entry.publication == publication && !entry.handle.is_closed_or_failed()
            })
        };
        if layers.is_empty() {
            return usize::from(present(&key));
        }
        layers
            .iter()
            .filter(|rid| {
                key.layer = Some((*rid).clone());
                present(&key)
            })
            .count()
    }

    /// Only unqualified video manifests expand into fixed layers. An additional
    /// auto-layer window never hides retained fixed layers from that publication.
    pub(super) fn retained_layers(
        &self,
        intent: &PlayIntent,
        format: SegmentFormat,
        expected: Option<&PublicationKey>,
        expand: bool,
    ) -> Option<(PublicationKey, Vec<String>)> {
        let mut candidates = self
            .active
            .values()
            .filter(|entry| {
                entry.key.stream == intent.stream
                    && entry.key.format == format
                    && expected.is_none_or(|p| p == &entry.publication)
                    && entry.key.tracks == intent.options.tracks()
                    && (expand || entry.key.layer.as_deref() == intent.options.preferred_layer())
                    && !entry.handle.is_closed_or_failed()
            })
            .peekable();
        let publication = candidates.peek()?.publication.clone();
        let mut layers = Vec::new();
        if expand {
            layers.extend(candidates.filter_map(|entry| entry.key.layer.clone()));
            layers.sort_unstable();
        }
        Some((publication, layers))
    }

    pub(super) fn remove_finished_instance(
        &mut self,
        key: &PackagerKey,
        handle: &Arc<CmafPackagerHandle>,
    ) {
        self.instances.remove(handle.instance_id());
        if self
            .active
            .get(key)
            .is_some_and(|m| Arc::ptr_eq(&m.handle, handle))
        {
            self.active.remove(key);
            let last = !self.active.keys().any(|k| k.stream == key.stream);
            self.record(key, last);
        }
    }

    /// A new generation also supersedes any active slots of this stream.
    /// This check never evicts; commit rechecks capacity under the write lock.
    pub(super) fn can_start_generation(
        &self,
        stream: &StreamIdentifier,
        current: Option<&PublicationKey>,
        limit: usize,
    ) -> bool {
        self.instances.len() < limit || self.reclaimable(stream, current).is_some()
    }

    fn reclaimable(
        &self,
        stream: &StreamIdentifier,
        current: Option<&PublicationKey>,
    ) -> Option<&Arc<ManagedPackager>> {
        // Reclaim superseded windows before the least recently accessed EOS window.
        self.instances
            .values()
            .filter_map(|m| {
                let superseded = (&m.key.stream == stream && current != Some(&m.publication))
                    || !self.active.get(&m.key).is_some_and(|a| Arc::ptr_eq(a, m));
                ((superseded || m.handle.is_ended() || m.handle.is_closed_or_failed())
                    && !m.handle.owes_media())
                .then(|| (m, (superseded, m.handle.last_accessed_age())))
            })
            .max_by_key(|(_, rank)| *rank)
            .map(|(entry, _)| entry)
    }

    fn evict_reclaimable(
        &mut self,
        stream: &StreamIdentifier,
        current: &PublicationKey,
    ) -> Option<Arc<ManagedPackager>> {
        let victim = self.reclaimable(stream, Some(current))?.clone();
        if !victim.handle.try_close_for_eviction() {
            return None;
        }
        self.remove_finished_instance(&victim.key, &victim.handle);
        Some(victim)
    }

    pub(super) fn commit(
        &mut self,
        key: &PackagerKey,
        publication: &PublicationKey,
        observed: u64,
        config: &CmafPackagerConfig,
        shutdown: &CancellationToken,
    ) -> CmafPackagerResult<Commit> {
        if let Some(existing) = self.active(key, Some(publication)) {
            return Ok(Commit::Existing(existing));
        }
        if self.changed_since(key, observed) {
            return Ok(Commit::Retry);
        }

        let publication_changed = !self.active.values().any(|m| &m.publication == publication);
        let evicted = if self.instances.len() >= config.max_packagers() {
            Some(
                self.evict_reclaimable(&key.stream, publication)
                    .ok_or(StreamCenterError::Busy)?,
            )
        } else {
            None
        };
        if publication_changed {
            // A rejected new generation cannot detach the previous one.
            self.active.retain(|k, _| k.stream != key.stream);
        }
        let entry = Arc::new(ManagedPackager {
            key: key.clone(),
            publication: publication.clone(),
            handle: Arc::new(CmafPackagerHandle::new(config.clone(), key.format)),
            archive: Arc::default(),
            stop: shutdown.child_token(),
        });
        self.record(key, publication_changed);
        self.active.insert(key.clone(), entry.clone());
        self.instances
            .insert(entry.handle.instance_id().to_owned(), entry.clone());
        Ok(Commit::Inserted { entry, evicted })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_descriptions_are_scoped_by_slot_and_publication_and_expire_with_history() {
        let mut registry = PackagerRegistry::default();
        let low = PackagerKey {
            format: SegmentFormat::Cmaf,
            stream: StreamIdentifier::new("live".into(), "test".into()).unwrap(),
            layer: Some("low".into()),
            tracks: TrackSelection::VideoOnly,
        };
        let high = PackagerKey {
            layer: Some("high".into()),
            ..low.clone()
        };
        let first = registry.revision();
        registry.record(&low, false);
        assert!(registry.changed_since(&low, first));
        assert!(!registry.changed_since(&high, first));
        registry.record(&low, true);
        assert!(registry.changed_since(&high, first));

        let observed = registry.revision();
        for _ in 0..MAX_RECENT_CHANGES {
            registry.record(&low, false);
        }
        assert!(!registry.changed_since(&high, observed));
        registry.record(&low, false);
        assert!(registry.changed_since(&high, observed));
        assert!(!registry.changed_since(&high, registry.revision()));
    }
}
