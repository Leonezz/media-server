//! One bounded append-only journal per Hub. Readers use watch for wakeups only.
use serde::{Deserialize, Serialize};

pub const EVENT_TARGET: &str = "yams.event";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum EventLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct EventRecord {
    pub runtime_id: String,
    #[serde(with = "sequence")]
    #[cfg_attr(feature = "json-schema", schemars(with = "String"))]
    pub seq: u64,
    #[serde(skip)]
    #[cfg(feature = "enabled")]
    pub(crate) instance_seq: u64,
    pub timestamp_unix_ms: u64,
    pub last_seen_unix_ms: u64,
    pub level: EventLevel,
    pub domain: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<String>,
    pub occurrences: u64,
    pub fields: serde_json::Map<String, serde_json::Value>,
}

mod sequence {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};
    pub fn serialize<S: Serializer>(value: &u64, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(value)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        String::deserialize(d)?.parse().map_err(D::Error::custom)
    }
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventQuery {
    pub domain: Option<String>,
    pub kind: Option<String>,
    pub node: Option<String>,
    pub instance_id: Option<String>,
    pub stream: Option<String>,
    pub min_level: Option<EventLevel>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
    #[serde(skip)]
    pub access_scope: u64,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PageStatus {
    #[default]
    Ok,
    Gap,
    Reset,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EventPage {
    pub status: PageStatus,
    pub events: Vec<EventRecord>,
    pub cursor: String,
    pub has_more: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct EventStoreConfig {
    pub global_capacity: usize,
    pub byte_capacity: usize,
    pub max_event_bytes: usize,
    pub coalesce_window_ms: u64,
    pub max_events_per_node_per_sec: u32,
}

impl Default for EventStoreConfig {
    fn default() -> Self {
        Self {
            global_capacity: 512,
            byte_capacity: 2 * 1024 * 1024,
            max_event_bytes: 8 * 1024,
            coalesce_window_ms: 1_000,
            max_events_per_node_per_sec: 50,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct EventStats {
    pub observed: u64,
    pub suppressed: u64,
    pub rejected: u64,
    pub evicted: u64,
    pub gaps: u64,
}

#[cfg(feature = "enabled")]
mod imp {
    use std::{
        collections::{HashMap, VecDeque, hash_map::RandomState},
        hash::BuildHasher,
        sync::{
            Arc, Mutex, Weak,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use super::{
        EventLevel, EventPage, EventQuery, EventRecord, EventStats, EventStoreConfig, PageStatus,
    };
    use crate::clock::{now_ms, unix_now_ms};
    use tokio::sync::watch;

    const MAX_KEYS: usize = 4096;
    const MAX_GROUPS: usize = 256;
    const MAX_PAGE: usize = 200;

    #[derive(Debug, Default)]
    struct Log {
        next: u64,
        // Only live, registered instances have counters. Retained events
        // carry their local number after the registration has been sealed.
        instance_sequences: HashMap<String, u64>,
        ring: VecDeque<(Arc<EventRecord>, usize)>,
        bytes: usize,
        stats: EventStats,
        rate_second: u64,
        rates: HashMap<String, u32>,
        // A window never mutates its already published first record.
        windows: VecDeque<(u64, EventRecord)>,
    }

    #[derive(Debug)]
    pub(crate) struct EventStore {
        pub(crate) runtime_id: String,
        config: EventStoreConfig,
        inner: Mutex<Log>,
        changed: watch::Sender<u64>,
        salt: RandomState,
    }

    #[derive(Clone, Debug, Default)]
    pub struct EventSink {
        store: Weak<EventStore>,
        instance: Option<Arc<Instance>>,
    }

    #[derive(Debug)]
    struct Instance {
        id: String,
        key: String,
        open: AtomicBool,
    }

    impl EventSink {
        pub fn enabled(&self) -> bool {
            self.store.strong_count() > 0
                && self
                    .instance
                    .as_ref()
                    .is_none_or(|x| x.open.load(Ordering::Acquire))
        }

        // A terminal record bypasses the ordinary per-second rate limit. Seal
        // under the journal lock, flushing this instance's summaries before it.
        pub(crate) fn seal(
            &self,
            terminal: Option<(&'static str, &'static str, serde_json::Value)>,
        ) {
            let Some(instance) = &self.instance else {
                return;
            };
            let Some(store) = self.store.upgrade() else {
                return;
            };
            let Ok(mut log) = store.inner.lock() else {
                return;
            };
            if !instance.open.swap(false, Ordering::AcqRel) {
                return;
            }
            let mut ready = Vec::new();
            log.windows.retain_mut(|(_, summary)| {
                if summary.instance_id.as_deref() != Some(instance.id.as_str()) {
                    return true;
                }
                if summary.occurrences > 0 {
                    ready.push(summary.clone());
                }
                false
            });
            for summary in ready {
                store.commit(&mut log, summary);
            }
            let committed = terminal.and_then(|(domain, kind, fields)| {
                let record = self.record(&store, EventLevel::Info, domain, kind, fields)?;
                log.stats.observed += 1;
                store.commit(&mut log, record).then_some((domain, kind))
            });
            log.instance_sequences.remove(&instance.id);
            drop(log);
            if let Some((domain, kind)) = committed {
                tracing::event!(target: super::EVENT_TARGET, tracing::Level::INFO, domain, kind);
            }
        }

        pub fn emit(
            &self,
            level: EventLevel,
            domain: &'static str,
            kind: &'static str,
            fields: serde_json::Value,
        ) {
            let Some(store) = self.store.upgrade() else {
                return;
            };
            let Some(rec) = self.record(&store, level, domain, kind, fields) else {
                return;
            };
            let Ok(mut log) = store.inner.lock() else {
                return;
            };
            if !self.enabled() {
                return;
            }
            // Mirror only the input that was committed. Flushing a prior
            // summary is independent of accepting this event.
            if !store.record(&mut log, rec, now_ms()) {
                return;
            }
            drop(log);
            tracing::event!(target: super::EVENT_TARGET,tracing::Level::INFO,domain,kind,?level);
        }

        fn record(
            &self,
            store: &EventStore,
            level: EventLevel,
            domain: &'static str,
            kind: &'static str,
            fields: serde_json::Value,
        ) -> Option<EventRecord> {
            let serde_json::Value::Object(mut fields) = fields else {
                return None;
            };
            let extract = |value: serde_json::Value| {
                if let serde_json::Value::String(s) = value {
                    Some(s)
                } else {
                    None
                }
            };
            let node = fields
                .remove("node")
                .and_then(extract)
                .or_else(|| self.instance.as_ref().map(|x| x.key.clone()));
            let stream = fields.remove("stream").and_then(extract);
            let instance = self
                .instance
                .as_ref()
                .filter(|x| Some(x.key.as_str()) == node.as_deref());
            let unix = unix_now_ms();
            Some(EventRecord {
                runtime_id: store.runtime_id.clone(),
                seq: 0,
                instance_seq: 0,
                timestamp_unix_ms: unix,
                last_seen_unix_ms: unix,
                level,
                domain: domain.into(),
                kind: kind.into(),
                node,
                stream,
                instance_id: instance.map(|x| x.id.clone()),
                occurrences: 1,
                fields,
            })
        }
    }

    impl EventStore {
        pub(crate) fn new(config: EventStoreConfig) -> Self {
            Self {
                runtime_id: uuid::Uuid::new_v4().simple().to_string(),
                config,
                inner: Mutex::new(Log::default()),
                changed: watch::channel(0).0,
                salt: RandomState::new(),
            }
        }

        pub(crate) fn sink(self: &Arc<Self>, instance: Option<(String, String)>) -> EventSink {
            EventSink {
                store: Arc::downgrade(self),
                instance: instance.map(|(id, key)| {
                    Arc::new(Instance {
                        id,
                        key,
                        open: AtomicBool::new(true),
                    })
                }),
            }
        }

        pub(crate) fn summary(&self) -> (u64, usize, usize, EventStats) {
            let Ok(log) = self.inner.lock() else {
                return Default::default();
            };
            let count = |level| log.ring.iter().filter(|(r, _)| r.level == level).count();
            (
                log.next,
                count(EventLevel::Warn),
                count(EventLevel::Error),
                log.stats,
            )
        }

        pub(crate) fn node_events(&self, instance: &str) -> Vec<EventRecord> {
            let Ok(log) = self.inner.lock() else {
                return Vec::new();
            };
            let records: Vec<_> = log
                .ring
                .iter()
                .filter(|(r, _)| r.instance_id.as_deref() == Some(instance))
                .map(|(r, _)| r.clone())
                .collect();
            drop(log);
            records.into_iter().map(|r| r.as_ref().clone()).collect()
        }

        fn commit(&self, log: &mut Log, mut rec: EventRecord) -> bool {
            rec.seq = log.next + 1;
            let size = serde_json::to_vec(&rec).map_or(usize::MAX, |bytes| bytes.len());
            if size > self.config.max_event_bytes
                || size > self.config.byte_capacity
                || self.config.global_capacity == 0
            {
                log.stats.rejected += 1;
                return false;
            }
            while log.ring.len() >= self.config.global_capacity
                || log.bytes > self.config.byte_capacity - size
            {
                if let Some((_, bytes)) = log.ring.pop_front() {
                    log.bytes -= bytes;
                    log.stats.evicted += 1;
                }
            }
            log.bytes += size;
            log.next = rec.seq;
            if let Some(id) = &rec.instance_id {
                let seq = log.instance_sequences.entry(id.clone()).or_default();
                *seq += 1;
                rec.instance_seq = *seq;
            }
            log.ring.push_back((Arc::new(rec), size));
            self.changed.send_replace(log.next);
            true
        }

        fn flush_due(&self, log: &mut Log, now: u64) {
            while log
                .windows
                .front()
                .is_some_and(|(deadline, _)| *deadline <= now)
            {
                if let Some((_, summary)) = log.windows.pop_front()
                    && summary.occurrences > 0
                {
                    self.commit(log, summary);
                }
            }
        }

        pub(crate) fn tick(&self) {
            if let Ok(mut log) = self.inner.lock() {
                self.flush_due(&mut log, now_ms());
            }
        }

        fn record(&self, log: &mut Log, rec: EventRecord, now: u64) -> bool {
            self.flush_due(log, now);
            log.stats.observed += 1;
            let can_group = rec.level != EventLevel::Info
                && self.config.coalesce_window_ms > 0
                && (rec.instance_id.is_some() || rec.stream.is_some());
            if can_group
                && let Some((_, pending)) = log.windows.iter_mut().find(|(_, p)| {
                    p.level == rec.level
                        && p.domain == rec.domain
                        && p.kind == rec.kind
                        && p.node == rec.node
                        && p.instance_id == rec.instance_id
                        && p.stream == rec.stream
                        && p.fields == rec.fields
                })
            {
                pending.occurrences += 1;
                pending.last_seen_unix_ms = rec.timestamp_unix_ms;
                log.stats.suppressed += 1;
                return false;
            }
            if log.rate_second != now / 1000 {
                log.rate_second = now / 1000;
                log.rates.clear();
            }
            let key = rec
                .instance_id
                .as_ref()
                .or(rec.node.as_ref())
                .or(rec.stream.as_ref())
                .map(String::as_str)
                .unwrap_or_default();
            if key.len() > 512 || (log.rates.len() >= MAX_KEYS && !log.rates.contains_key(key)) {
                log.stats.rejected += 1;
                return false;
            }
            let count = log.rates.entry(key.to_owned()).or_default();
            if *count >= self.config.max_events_per_node_per_sec {
                log.stats.rejected += 1;
                return false;
            }
            *count += 1;
            if !self.commit(log, rec) {
                return false;
            }
            if can_group
                && log.windows.len() == MAX_GROUPS
                && let Some(index) = log.windows.iter().position(|(_, r)| r.occurrences == 0)
            {
                // A one-off diagnostic must not displace an accumulated summary.
                log.windows.remove(index);
            }
            if can_group
                && log.windows.len() < MAX_GROUPS
                && let Some((r, _)) = log.ring.back()
            {
                let mut summary = r.as_ref().clone();
                summary.occurrences = 0;
                log.windows
                    .push_back((now.saturating_add(self.config.coalesce_window_ms), summary));
            }
            true
        }

        pub(crate) fn read(&self, q: &EventQuery) -> EventPage {
            let scope = self.salt.hash_one((
                &q.domain,
                &q.kind,
                &q.node,
                &q.instance_id,
                &q.stream,
                q.min_level.map(|l| l as u8),
                q.access_scope,
            ));
            let prefix = format!("{}.{scope:016x}.", self.runtime_id);
            let Ok(mut log) = self.inner.lock() else {
                return EventPage::default();
            };
            self.flush_due(&mut log, now_ms());
            let mut status = PageStatus::Ok;
            // Only the bounded ring and its immediate predecessor are valid
            // resume positions. Expose a scoped opaque ID, never the offset.
            let token = |position: u64| self.salt.hash_one((scope, position));
            let after = q.cursor.as_deref().and_then(|cursor| {
                let Some(id) = cursor
                    .strip_prefix(&prefix)
                    .filter(|s| s.len() == 16)
                    .and_then(|s| u64::from_str_radix(s, 16).ok())
                else {
                    status = PageStatus::Reset;
                    return None;
                };
                let start = log.next - log.ring.len() as u64;
                let position = (start..=log.next).rev().find(|&n| token(n) == id);
                if position.is_none() {
                    log.stats.gaps += 1;
                    status = PageStatus::Gap;
                }
                position
            });
            let matches = |r: &EventRecord| {
                q.min_level.is_none_or(|v| r.level >= v)
                    && q.domain.as_ref().is_none_or(|v| v == &r.domain)
                    && q.kind.as_ref().is_none_or(|v| v == &r.kind)
                    && q.node.as_ref().is_none_or(|v| Some(v) == r.node.as_ref())
                    && q.stream
                        .as_ref()
                        .is_none_or(|v| Some(v) == r.stream.as_ref())
                    && q.instance_id
                        .as_ref()
                        .is_none_or(|v| Some(v) == r.instance_id.as_ref())
            };
            let limit = q.limit.unwrap_or(MAX_PAGE).clamp(1, MAX_PAGE);
            let mut records = Vec::new();
            let mut scanned = log.next;
            if status == PageStatus::Ok
                && let Some(after) = after
            {
                for (rec, _) in &log.ring {
                    if rec.seq <= after || !matches(rec) {
                        continue;
                    }
                    if records.len() == limit {
                        scanned = rec.seq - 1;
                        break;
                    }
                    records.push(rec.clone());
                }
            } else {
                // A gap or reset carries an explicit replacement tail in the same batch.
                records.extend(
                    log.ring
                        .iter()
                        .rev()
                        .filter(|(r, _)| matches(r))
                        .take(limit)
                        .map(|(r, _)| r.clone()),
                );
                records.reverse();
            }
            let has_more = scanned < log.next;
            drop(log);
            EventPage {
                status,
                events: records
                    .into_iter()
                    .map(|r| {
                        let mut record = r.as_ref().clone();
                        if q.instance_id.is_some() {
                            record.seq = record.instance_seq;
                        }
                        record
                    })
                    .collect(),
                cursor: format!("{prefix}{:016x}", token(scanned)),
                has_more,
            }
        }

        pub(crate) fn subscribe(self: &Arc<Self>, query: EventQuery) -> EventReceiver {
            EventReceiver {
                store: self.clone(),
                changed: self.changed.subscribe(),
                query,
                initial: true,
            }
        }
    }

    pub struct EventReceiver {
        store: Arc<EventStore>,
        changed: watch::Receiver<u64>,
        query: EventQuery,
        initial: bool,
    }

    impl EventReceiver {
        pub async fn recv(&mut self) -> Option<EventPage> {
            loop {
                self.changed.borrow_and_update();
                let page = self.store.read(&self.query);
                self.query.cursor = Some(page.cursor.clone());
                if self.initial || page.status != PageStatus::Ok || !page.events.is_empty() {
                    self.initial = false;
                    return Some(page);
                }
                // Advance the private scan position on unrelated writes. Only
                // arm a timer when a real aggregation window needs flushing.
                let due = self
                    .store
                    .inner
                    .lock()
                    .ok()?
                    .windows
                    .front()
                    .map(|(at, _)| *at);
                let changed = if let Some(due) = due {
                    let wait = Duration::from_millis(due.saturating_sub(now_ms()));
                    match tokio::time::timeout(wait, self.changed.changed()).await {
                        Ok(result) => result,
                        Err(_) => continue,
                    }
                } else {
                    self.changed.changed().await
                };
                changed.ok()?;
            }
        }
    }
}

#[cfg(not(feature = "enabled"))]
mod imp {
    use super::{EventLevel, EventPage};
    #[derive(Debug, Clone, Default)]
    pub struct EventSink;
    impl EventSink {
        pub const fn enabled(&self) -> bool {
            false
        }
        pub fn emit(&self, _: EventLevel, _: &'static str, _: &'static str, _: serde_json::Value) {}
    }
    pub struct EventReceiver;
    impl EventReceiver {
        pub async fn recv(&mut self) -> Option<EventPage> {
            None
        }
    }
}
#[cfg(feature = "enabled")]
pub(crate) use imp::EventStore;
pub use imp::{EventReceiver, EventSink};
