//! Shared background CMAF segmenter lifecycle manager and LL-HLS / LL-DASH blocking handle.
//!
//! Each active `(StreamIdentifier, Option<LayerId>, TrackSelection)` owns at most one
//! background `StreamCenter` subscription + `CmafSegmenter` task whose outputs live in an
//! in-memory sliding window (`CmafWindow`), reusable across HLS, LL-HLS, MPEG-DASH, and LL-DASH.

use std::{
    collections::{HashMap, VecDeque},
    pin::Pin,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use futures::{Stream, stream};
use tokio::{sync::watch, task::JoinSet};
use tokio_util::{bytes::Bytes, sync::CancellationToken};

use hls_formats::playlist::MediaPlaylist;
use mp4_adapter::{
    cmaf::{CmafEvent, CmafInitSegment, CmafSegmenter, CmafSegmenterConfig},
    errors::Mp4AdapterError,
    track::{supports_audio_codec, supports_video_codec},
};
use observability::ObservabilityHub;
use server_utils::auth::{Grant, RequestMeta};
use stream_center::{
    errors::StreamCenterError,
    events::{PublicationKey, SubscribeRequest},
    stream_center::StreamCenterHandle,
    stream_source::PlayProtocol,
};
use stream_types::{EndpointInfo, PlaybackOptions, StreamIdentifier, TrackSelection};

use crate::sessions::lookahead::{
    DEFAULT_LOOKAHEAD_MAX_BYTES, DEFAULT_LOOKAHEAD_MAX_FRAMES, LookaheadError,
    resolve_codecs_lookahead,
};

use super::{
    errors::{CmafPackagerError, CmafPackagerResult},
    obs::CmafPackagerObs,
    window::{CmafCursor, CmafWindow, DashWindowSnapshot},
};

const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const KEYFRAME_RECOVERY_PART_THRESHOLD: usize = 16;
const KEYFRAME_RECOVERY_COOLDOWN: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct CmafPackagerConfig {
    pub window_segments: usize,
    pub max_packagers: usize,
    pub idle_timeout: Duration,
    pub eos_grace: Duration,
    pub init_timeout: Duration,
    pub block_timeout: Duration,
    pub segmenter: CmafSegmenterConfig,
}

impl Default for CmafPackagerConfig {
    fn default() -> Self {
        Self {
            window_segments: 6,
            max_packagers: 256,
            idle_timeout: Duration::from_secs(30),
            eos_grace: Duration::from_secs(15),
            init_timeout: Duration::from_secs(5),
            block_timeout: Duration::from_secs(6),
            segmenter: CmafSegmenterConfig::default(),
        }
    }
}

impl CmafPackagerConfig {
    /// Validate domain bounds for operator-configured CMAF packager parameters.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(2..=128).contains(&self.window_segments) {
            return Err("expected between 2 and 128 segments in CMAF sliding window");
        }
        if self.max_packagers == 0 {
            return Err("expected max_packagers >= 1");
        }
        let target_ns = self.segmenter.target_segment_duration_ns;
        if !(500_000_000..=60_000_000_000).contains(&target_ns) {
            return Err("expected target segment duration between 500ms and 60000ms");
        }
        let part_ns = self.segmenter.part_target_duration_ns;
        if part_ns < 50_000_000 || part_ns >= target_ns {
            return Err(
                "expected part target duration >= 50ms and strictly less than target segment duration",
            );
        }
        let min_idle_ns = target_ns.saturating_mul(2);
        if self.idle_timeout < Duration::from_nanos(min_idle_ns)
            || self.idle_timeout > Duration::from_millis(86_400_000)
        {
            return Err(
                "expected CMAF idle timeout between 2 * target segment duration and 86400000ms",
            );
        }
        if self.eos_grace > Duration::from_millis(3_600_000) {
            return Err("expected CMAF EOS grace <= 3600000ms");
        }
        if self.init_timeout.is_zero() || self.block_timeout.is_zero() {
            return Err("expected positive init_timeout and block_timeout");
        }
        Ok(())
    }

    fn sanitized(mut self) -> Self {
        self.window_segments = self.window_segments.clamp(2, 128);
        self.max_packagers = self.max_packagers.max(1);
        if self.init_timeout.is_zero() {
            self.init_timeout = Duration::from_millis(1);
        }
        if self.block_timeout.is_zero() {
            self.block_timeout = Duration::from_millis(1);
        }
        self
    }
}

type PackagerKey = (StreamIdentifier, Option<String>, u8);

fn track_key(tracks: TrackSelection) -> u8 {
    match tracks {
        TrackSelection::Auto => 0,
        TrackSelection::AudioOnly => 1,
        TrackSelection::VideoOnly => 2,
    }
}

#[derive(Debug, Clone)]
struct ManagedPackager {
    publication_key: PublicationKey,
    handle: Arc<CmafPackagerHandle>,
    stop: CancellationToken,
}

#[derive(Debug)]
struct CmafPackagerInner {
    config: CmafPackagerConfig,
    packagers: Arc<RwLock<HashMap<PackagerKey, ManagedPackager>>>,
    tasks: Mutex<JoinSet<()>>,
    shutdown: CancellationToken,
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
                config: config.sanitized(),
                packagers: Arc::new(RwLock::new(HashMap::new())),
                tasks: Mutex::new(JoinSet::new()),
                shutdown: CancellationToken::new(),
            }),
        }
    }

    pub fn try_new(config: CmafPackagerConfig) -> Result<Self, &'static str> {
        config.validate()?;
        Ok(Self::new(config))
    }

    #[inline]
    pub fn config(&self) -> &CmafPackagerConfig {
        &self.inner.config
    }

    pub fn active_packager_count(&self) -> usize {
        self.inner
            .packagers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Return all active or EOS-grace layer keys (`None` for single-layer, `Some(rid)` for fixed
    /// simulcast layers) currently retained for `(stream, tracks)`.
    pub fn active_layers_for_stream(
        &self,
        stream: &StreamIdentifier,
        tracks: TrackSelection,
    ) -> Vec<Option<String>> {
        let tk = track_key(tracks);
        let guard = self
            .inner
            .packagers
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let mut layers: Vec<Option<String>> = guard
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
                .packagers
                .write()
                .unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, v)| v).collect()
        };
        for item in drained {
            item.handle.set_closed();
            item.stop.cancel();
        }
    }

    /// Return the active CMAF packager for `(stream, options)`, lazily spawning one against the
    /// live publication returned by `StreamCenter::describe_layer` if none exists (or if replaced).
    #[allow(clippy::too_many_arguments)]
    pub async fn get_or_start(
        &self,
        protocol: PlayProtocol,
        stream: &StreamIdentifier,
        options: &PlaybackOptions,
        meta: &RequestMeta,
        grant: &Grant,
        center: &StreamCenterHandle,
        obs_hub: &ObservabilityHub,
    ) -> CmafPackagerResult<Arc<CmafPackagerHandle>> {
        let _ = meta;
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        if self.inner.shutdown.is_cancelled() {
            return Err(StreamCenterError::Closed.into());
        }
        if let Ok(mut tasks) = self.inner.tasks.try_lock() {
            while tasks.try_join_next().is_some() {}
        }

        let key: PackagerKey = (
            stream.clone(),
            options.preferred_layer().map(str::to_owned),
            track_key(options.tracks()),
        );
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
                    .packagers
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = guard.get(&key)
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

        {
            let guard = self
                .inner
                .packagers
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.get(&key)
                && existing.publication_key == pub_key
                && !existing.handle.is_closed_or_failed()
            {
                existing.handle.touch();
                return Ok(existing.handle.clone());
            }
        }

        let (handle, prev_managed, evicted_managed) = {
            let mut guard = self
                .inner
                .packagers
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if self.inner.shutdown.is_cancelled() {
                return Err(StreamCenterError::Closed.into());
            }
            if let Some(existing) = guard.get(&key)
                && existing.publication_key == pub_key
                && !existing.handle.is_closed_or_failed()
            {
                existing.handle.touch();
                return Ok(existing.handle.clone());
            }

            guard.retain(|_, v| !v.handle.is_closed_or_failed());

            let mut evicted = None;
            if !guard.contains_key(&key) && guard.len() >= self.inner.config.max_packagers {
                if let Some(evict_key) = guard
                    .iter()
                    .filter(|(_, m)| m.handle.is_ended())
                    .max_by_key(|(_, m)| m.handle.last_accessed_age())
                    .map(|(k, _)| k.clone())
                {
                    evicted = guard.remove(&evict_key);
                }
                if guard.len() >= self.inner.config.max_packagers {
                    return Err(StreamCenterError::Busy.into());
                }
            }

            // Lock `tasks` synchronously under `packagers.write()` with zero `.await` points so
            // cancellation can never orphan a map entry, observability registration, or background task.
            let mut tasks = self.inner.tasks.lock().unwrap_or_else(|e| e.into_inner());
            if self.inner.shutdown.is_cancelled() {
                return Err(StreamCenterError::Closed.into());
            }

            let stop = self.inner.shutdown.child_token();
            let (watch_tx, _) = watch::channel(CmafCursor::default());
            let handle = Arc::new(CmafPackagerHandle {
                config: self.inner.config.clone(),
                window: RwLock::new(CmafWindow::new(self.inner.config.window_segments)),
                watch_tx,
                terminal_error: RwLock::new(None),
                created_at: tokio::time::Instant::now(),
                last_touch_ms: AtomicU64::new(0),
            });
            handle.touch();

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

            let prev = guard.insert(
                key.clone(),
                ManagedPackager {
                    publication_key: pub_key.clone(),
                    handle: handle.clone(),
                    stop: stop.clone(),
                },
            );

            let packagers = self.inner.packagers.clone();
            let task_handle = handle.clone();
            let center_clone = center.clone();
            let options_clone = options.clone();
            tasks.spawn(async move {
                run_packager_loop(
                    protocol,
                    key,
                    pub_key,
                    options_clone,
                    center_clone,
                    obs,
                    task_handle,
                    packagers,
                    stop,
                )
                .await;
            });

            (handle, prev, evicted)
        };

        for old in [prev_managed, evicted_managed].into_iter().flatten() {
            old.handle.set_closed();
            old.stop.cancel();
        }

        Ok(handle)
    }
}

#[derive(Debug, Clone)]
enum TerminalReason {
    StreamNotFound,
    NoCompatibleTracks,
    InvalidLayer(String),
    Busy,
    Closed,
    LookaheadOverflow,
    UnsupportedCodec(String),
    Mp4AdapterInternal(String),
    StreamCenterInternal,
}

impl TerminalReason {
    fn from_stream_center(err: StreamCenterError) -> Self {
        match err {
            StreamCenterError::StreamNotFound(_) | StreamCenterError::PublicationChanged => {
                Self::StreamNotFound
            }
            StreamCenterError::TrackUnavailable => Self::NoCompatibleTracks,
            StreamCenterError::InvalidLayer(layer) => Self::InvalidLayer(layer),
            StreamCenterError::Busy | StreamCenterError::Delivery(_) => Self::Busy,
            StreamCenterError::Closed => Self::Closed,
            StreamCenterError::ReplayTooLarge | StreamCenterError::RequestTooLarge => {
                Self::LookaheadOverflow
            }
            _ => Self::StreamCenterInternal,
        }
    }

    fn from_mp4_adapter(err: Mp4AdapterError) -> Self {
        match err {
            Mp4AdapterError::UnsupportedCodec(msg) => Self::UnsupportedCodec(msg),
            Mp4AdapterError::NoSupportedTracks => Self::NoCompatibleTracks,
            other => Self::Mp4AdapterInternal(other.to_string()),
        }
    }

    fn to_error(&self) -> CmafPackagerError {
        match self {
            Self::StreamNotFound => CmafPackagerError::NotFound,
            Self::NoCompatibleTracks => CmafPackagerError::NoCompatibleTracks,
            Self::InvalidLayer(layer) => {
                CmafPackagerError::StreamCenterError(StreamCenterError::InvalidLayer(layer.clone()))
            }
            Self::Busy => CmafPackagerError::StreamCenterError(StreamCenterError::Busy),
            Self::Closed => CmafPackagerError::StreamCenterError(StreamCenterError::Closed),
            Self::LookaheadOverflow => CmafPackagerError::LookaheadOverflow,
            Self::UnsupportedCodec(msg) => {
                CmafPackagerError::Mp4AdapterError(Mp4AdapterError::UnsupportedCodec(msg.clone()))
            }
            Self::Mp4AdapterInternal(msg) => {
                CmafPackagerError::Mp4AdapterError(Mp4AdapterError::InvalidFragment(msg.clone()))
            }
            Self::StreamCenterInternal => {
                CmafPackagerError::StreamCenterError(StreamCenterError::SourceFailed)
            }
        }
    }
}

pub struct CmafPackagerHandle {
    config: CmafPackagerConfig,
    window: RwLock<CmafWindow>,
    watch_tx: watch::Sender<CmafCursor>,
    terminal_error: RwLock<Option<TerminalReason>>,
    created_at: tokio::time::Instant,
    last_touch_ms: AtomicU64,
}

impl std::fmt::Debug for CmafPackagerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CmafPackagerHandle")
            .field("cursor", &*self.watch_tx.borrow())
            .finish_non_exhaustive()
    }
}

impl CmafPackagerHandle {
    #[inline]
    pub fn touch(&self) {
        let elapsed_ms = u64::try_from(self.created_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_touch_ms.store(elapsed_ms, Ordering::Relaxed);
    }

    #[inline]
    pub fn last_accessed_age(&self) -> Duration {
        let now_ms = u64::try_from(self.created_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let last_ms = self.last_touch_ms.load(Ordering::Relaxed);
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }

    #[inline]
    pub fn is_failed(&self) -> bool {
        self.watch_tx.borrow().failed
    }

    #[inline]
    pub fn is_ended(&self) -> bool {
        let c = *self.watch_tx.borrow();
        c.ended && !c.closed && !c.failed
    }

    #[inline]
    pub fn is_closed_or_failed(&self) -> bool {
        let c = *self.watch_tx.borrow();
        c.closed || c.failed
    }

    fn set_failed(&self, reason: TerminalReason) {
        *self
            .terminal_error
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(reason);
        let next = {
            let mut win = self.window.write().unwrap_or_else(|e| e.into_inner());
            win.mark_failed();
            win.mark_closed();
            win.cursor
        };
        let _ = self.watch_tx.send_replace(next);
    }

    fn set_closed(&self) {
        let next = {
            let mut win = self.window.write().unwrap_or_else(|e| e.into_inner());
            if win.cursor.closed {
                return;
            }
            win.mark_closed();
            win.cursor
        };
        let _ = self.watch_tx.send_replace(next);
    }

    fn terminal_or_default(&self) -> CmafPackagerError {
        self.terminal_error
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(CmafPackagerError::NotFound, TerminalReason::to_error)
    }

    fn terminal_or_closed(&self) -> CmafPackagerError {
        self.terminal_error
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(
                CmafPackagerError::StreamCenterError(StreamCenterError::Closed),
                TerminalReason::to_error,
            )
    }

    pub async fn wait_init_ready(&self, grant: &Grant) -> CmafPackagerResult<()> {
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        self.touch();
        let mut rx = self.watch_tx.subscribe();
        let deadline = tokio::time::Instant::now() + self.config.init_timeout;
        loop {
            let c = *rx.borrow_and_update();
            if c.failed {
                return Err(self.terminal_or_default());
            }
            if c.init_ready {
                return Ok(());
            }
            if c.ended {
                return Err(CmafPackagerError::NotFound);
            }
            if c.closed {
                return Err(self.terminal_or_closed());
            }
            tokio::select! {
                biased;
                _ = grant.expired() => return Err(CmafPackagerError::Forbidden),
                _ = tokio::time::sleep_until(deadline) => return Err(CmafPackagerError::InitTimeout),
                changed = rx.changed() => {
                    if changed.is_err() {
                        return Err(self.terminal_or_default());
                    }
                }
            }
        }
    }

    pub async fn wait_ready(&self, grant: &Grant) -> CmafPackagerResult<()> {
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        self.touch();
        let mut rx = self.watch_tx.subscribe();
        let deadline = tokio::time::Instant::now() + self.config.init_timeout;
        loop {
            let c = *rx.borrow_and_update();
            if c.failed {
                return Err(self.terminal_or_default());
            }
            if c.init_ready && (c.latest_part.is_some() || c.latest_msn.is_some()) {
                return Ok(());
            }
            if c.ended {
                return if c.init_ready && (c.latest_part.is_some() || c.latest_msn.is_some()) {
                    Ok(())
                } else {
                    Err(CmafPackagerError::NotFound)
                };
            }
            if c.closed {
                return Err(self.terminal_or_closed());
            }
            tokio::select! {
                biased;
                _ = grant.expired() => return Err(CmafPackagerError::Forbidden),
                _ = tokio::time::sleep_until(deadline) => return Err(CmafPackagerError::InitTimeout),
                changed = rx.changed() => {
                    if changed.is_err() {
                        return Err(self.terminal_or_default());
                    }
                }
            }
        }
    }

    pub async fn wait_for_playlist(
        &self,
        msn: Option<u64>,
        part: Option<u32>,
        grant: &Grant,
    ) -> CmafPackagerResult<()> {
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        self.touch();
        let Some(target_msn) = msn else {
            return self.wait_ready(grant).await;
        };

        let mut rx = self.watch_tx.subscribe();
        let deadline = tokio::time::Instant::now() + self.config.block_timeout;
        loop {
            let c = *rx.borrow_and_update();
            if c.failed {
                return Err(self.terminal_or_default());
            }
            if c.ended {
                return if c.init_ready && (c.latest_part.is_some() || c.latest_msn.is_some()) {
                    Ok(())
                } else {
                    Err(CmafPackagerError::NotFound)
                };
            }
            if c.closed {
                return Err(self.terminal_or_closed());
            }
            if c.init_ready && target_msn > c.current_msn.saturating_add(1) {
                return Err(CmafPackagerError::BadRequest(
                    "requested _HLS_msn is too far in the future",
                ));
            }
            let satisfied = c.init_ready
                && match part {
                    Some(target_part) => {
                        c.current_msn > target_msn.saturating_add(1)
                            || c.latest_part.is_some_and(|(lm, lp)| {
                                lm > target_msn || (lm == target_msn && lp >= target_part)
                            })
                    }
                    None => {
                        c.current_msn > target_msn
                            || c.latest_msn.is_some_and(|lm| lm >= target_msn)
                    }
                };
            if satisfied {
                return Ok(());
            }

            tokio::select! {
                biased;
                _ = grant.expired() => return Err(CmafPackagerError::Forbidden),
                _ = tokio::time::sleep_until(deadline) => return Err(CmafPackagerError::BlockTimeout),
                changed = rx.changed() => {
                    if changed.is_err() {
                        return Err(self.terminal_or_default());
                    }
                }
            }
        }
    }

    pub async fn get_init(&self, grant: &Grant) -> CmafPackagerResult<CmafInitSegment> {
        self.touch();
        self.wait_init_ready(grant).await?;
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .init
            .clone()
            .ok_or(CmafPackagerError::NotFound)
    }

    pub fn get_segment(&self, msn: u64, grant: &Grant) -> CmafPackagerResult<Bytes> {
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        self.touch();
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get_segment_bytes(msn)
            .ok_or(CmafPackagerError::NotFound)
    }

    pub async fn get_part_blocking(
        &self,
        msn: u64,
        part_index: u32,
        grant: &Grant,
    ) -> CmafPackagerResult<Bytes> {
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        self.touch();
        let mut rx = self.watch_tx.subscribe();
        let deadline = tokio::time::Instant::now() + self.config.block_timeout;

        loop {
            if let Some(bytes) = self
                .window
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get_part_bytes(msn, part_index)
            {
                return Ok(bytes);
            }
            let c = *rx.borrow_and_update();
            if c.failed {
                return Err(self.terminal_or_default());
            }
            if c.ended || c.closed || msn < c.current_msn {
                return Err(CmafPackagerError::NotFound);
            }
            if c.init_ready && msn > c.current_msn.saturating_add(1) {
                return Err(CmafPackagerError::NotFound);
            }
            if let Some((lm, lp)) = c.latest_part
                && (lm > msn || (lm == msn && lp >= part_index))
            {
                return Err(CmafPackagerError::NotFound);
            }

            tokio::select! {
                biased;
                _ = grant.expired() => return Err(CmafPackagerError::Forbidden),
                _ = tokio::time::sleep_until(deadline) => return Err(CmafPackagerError::BlockTimeout),
                changed = rx.changed() => {
                    if changed.is_err() {
                        return Err(CmafPackagerError::NotFound);
                    }
                }
            }
        }
    }

    pub fn render_hls_media_playlist(&self, query_suffix: &str) -> MediaPlaylist {
        self.touch();
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .render_hls_media_playlist(
                self.config.segmenter.part_target_duration_ns,
                self.config.segmenter.target_segment_duration_ns,
                query_suffix,
            )
    }

    pub fn init_info(&self) -> Option<CmafInitSegment> {
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .init
            .clone()
    }

    pub fn estimated_bandwidth_bps(&self) -> u64 {
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .estimated_bandwidth_bps()
    }

    pub fn dash_snapshot(&self) -> Option<DashWindowSnapshot> {
        self.touch();
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .dash_snapshot(
                self.config.segmenter.target_segment_duration_ns,
                self.config.segmenter.part_target_duration_ns,
            )
    }

    pub async fn open_dash_segment(
        self: &Arc<Self>,
        msn: u64,
        grant: &Grant,
    ) -> CmafPackagerResult<DashSegmentStream> {
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        self.touch();
        self.wait_ready(grant).await?;

        let styp = {
            let win = self.window.read().unwrap_or_else(|e| e.into_inner());
            if grant.is_expired() {
                return Err(CmafPackagerError::Forbidden);
            }
            if let Some(bytes) = win.get_segment_bytes(msn) {
                return Ok(DashSegmentStream::Complete(bytes));
            }
            let c = win.cursor;
            if c.failed {
                return Err(self.terminal_or_default());
            }
            if c.ended || c.closed || msn != c.current_msn {
                return Err(CmafPackagerError::NotFound);
            }
            win.styp_bytes.clone()
        };

        struct ChunkedState {
            handle: Arc<CmafPackagerHandle>,
            watch_rx: watch::Receiver<CmafCursor>,
            grant: Grant,
            msn: u64,
            next_part_idx: u32,
            styp: Option<Bytes>,
            pending: VecDeque<Bytes>,
            deadline: tokio::time::Instant,
            done: bool,
        }

        let state = ChunkedState {
            handle: Arc::clone(self),
            watch_rx: self.watch_tx.subscribe(),
            grant: grant.clone(),
            msn,
            next_part_idx: 0,
            styp: (!styp.is_empty()).then_some(styp),
            pending: VecDeque::new(),
            deadline: tokio::time::Instant::now() + self.config.block_timeout,
            done: false,
        };

        let chunk_stream = stream::unfold(state, |mut st| async move {
            if st.done {
                return None;
            }
            if st.grant.is_expired() {
                st.done = true;
                return Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "playback grant expired",
                    )),
                    st,
                ));
            }
            if let Some(head) = st.styp.take() {
                return Some((Ok(head), st));
            }
            if let Some(chunk) = st.pending.pop_front() {
                return Some((Ok(chunk), st));
            }

            loop {
                let (cursor, finalized_parts) = {
                    let win = st.handle.window.read().unwrap_or_else(|e| e.into_inner());
                    while let Some(chunk) = win.get_part_raw_moof_mdat(st.msn, st.next_part_idx) {
                        st.pending.push_back(chunk);
                        st.next_part_idx += 1;
                    }
                    (win.cursor, win.finalized_part_count(st.msn))
                };

                if let Some(chunk) = st.pending.pop_front() {
                    st.handle.touch();
                    st.deadline = tokio::time::Instant::now() + st.handle.config.block_timeout;
                    return Some((Ok(chunk), st));
                }

                if cursor.failed {
                    st.done = true;
                    return Some((Err(std::io::Error::other("CMAF packager failed")), st));
                }
                if cursor.current_msn > st.msn || cursor.ended || cursor.closed {
                    st.done = true;
                    if finalized_parts == Some(st.next_part_idx) && st.next_part_idx > 0 {
                        return None;
                    }
                    return Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "DASH CTE client lagged behind CMAF part window",
                        )),
                        st,
                    ));
                }

                tokio::select! {
                    biased;
                    _ = st.grant.expired() => {
                        st.done = true;
                        return Some((
                            Err(std::io::Error::new(
                                std::io::ErrorKind::PermissionDenied,
                                "playback grant expired",
                            )),
                            st,
                        ));
                    }
                    _ = tokio::time::sleep_until(st.deadline) => {
                        st.done = true;
                        return Some((
                            Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "DASH CTE segment timed out",
                            )),
                            st,
                        ));
                    }
                    changed = st.watch_rx.changed() => {
                        if changed.is_err() {
                            st.done = true;
                            return Some((
                                Err(std::io::Error::new(
                                    std::io::ErrorKind::BrokenPipe,
                                    "CMAF packager channel closed",
                                )),
                                st,
                            ));
                        }
                    }
                }
            }
        });

        Ok(DashSegmentStream::Chunked(DashChunkedSegmentStream {
            inner: Box::pin(chunk_stream),
        }))
    }
}

pub struct DashChunkedSegmentStream {
    inner: Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>,
}

impl Stream for DashChunkedSegmentStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

pub enum DashSegmentStream {
    Complete(Bytes),
    Chunked(DashChunkedSegmentStream),
}

struct PackagerLoopGuard {
    packagers: Arc<RwLock<HashMap<PackagerKey, ManagedPackager>>>,
    key: PackagerKey,
    stream_key: String,
    handle: Arc<CmafPackagerHandle>,
    obs: CmafPackagerObs,
    close_reason: &'static str,
}

impl Drop for PackagerLoopGuard {
    fn drop(&mut self) {
        self.handle.set_closed();
        remove_if_same(&self.packagers, &self.key, &self.handle);
        self.obs.close(&self.stream_key, self.close_reason);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_packager_loop(
    protocol: PlayProtocol,
    key: PackagerKey,
    pub_key: PublicationKey,
    options: PlaybackOptions,
    center: StreamCenterHandle,
    obs: CmafPackagerObs,
    handle: Arc<CmafPackagerHandle>,
    packagers: Arc<RwLock<HashMap<PackagerKey, ManagedPackager>>>,
    stop: CancellationToken,
) {
    let stream_key = key.0.to_string();
    let mut guard = PackagerLoopGuard {
        packagers,
        key,
        stream_key,
        handle,
        obs,
        close_reason: "aborted",
    };

    let mut request = SubscribeRequest::same_publication(protocol, pub_key, options.clone());
    request.endpoint = EndpointInfo::new(Some(guard.obs.session_id().to_owned()), None);
    request.attributes = Default::default();
    let subscribe_res = tokio::select! {
        biased;
        _ = stop.cancelled() => {
            guard.handle.set_failed(TerminalReason::Closed);
            guard.close_reason = "shutdown";
            return;
        }
        res = center.subscribe(request) => res,
    };
    let mut subscription = match subscribe_res {
        Ok(sub) => sub,
        Err(err) => {
            let close_reason = match &err {
                StreamCenterError::StreamNotFound(_) | StreamCenterError::PublicationChanged => {
                    "stream_not_found"
                }
                StreamCenterError::TrackUnavailable => "track_unavailable",
                StreamCenterError::InvalidLayer(_) => "invalid_layer",
                _ => "subscribe_failed",
            };
            guard
                .handle
                .set_failed(TerminalReason::from_stream_center(err));
            guard.close_reason = close_reason;
            return;
        }
    };

    let mut has_audio = options.tracks().audio() && subscription.has_audio();
    let mut has_video = options.tracks().video() && subscription.has_video();
    let mut audio = subscription.snapshot().audio.codec();
    let mut video = subscription.snapshot().video.codec();

    if has_video
        && video.is_none_or(supports_video_codec)
        && let Err(error) = subscription.request_keyframe()
    {
        tracing::debug!(%error, "CMAF packager keyframe request was not delivered");
    }

    let mut pending = match resolve_codecs_lookahead(
        &mut subscription,
        has_audio,
        has_video,
        &mut audio,
        &mut video,
        Duration::from_millis(200),
        DEFAULT_LOOKAHEAD_MAX_FRAMES,
        DEFAULT_LOOKAHEAD_MAX_BYTES,
        Some(&stop),
        None,
    )
    .await
    {
        Ok(frames) => frames,
        Err(LookaheadError::Cancelled | LookaheadError::Forbidden) => {
            guard.handle.set_failed(TerminalReason::Closed);
            guard.close_reason = "shutdown";
            return;
        }
        Err(LookaheadError::StreamCenter(err)) => {
            guard
                .handle
                .set_failed(TerminalReason::from_stream_center(err));
            guard.close_reason = "stream_error";
            return;
        }
        Err(LookaheadError::RequestTooLarge) => {
            guard.handle.set_failed(TerminalReason::LookaheadOverflow);
            guard.close_reason = "lookahead_overflow";
            return;
        }
    };

    has_audio &= audio.is_some_and(supports_audio_codec);
    has_video &= video.is_some_and(supports_video_codec);
    if options.negotiate(has_audio, has_video).is_err() {
        guard.handle.set_failed(TerminalReason::NoCompatibleTracks);
        guard.close_reason = "no_compatible_tracks";
        return;
    }

    let mut seg_cfg = guard.handle.config.segmenter;
    seg_cfg.expect_video = has_video;
    seg_cfg.expect_audio = has_audio;

    let mut segmenter = match CmafSegmenter::new(seg_cfg) {
        Ok(s) => s,
        Err(err) => {
            guard
                .handle
                .set_failed(TerminalReason::from_mp4_adapter(err));
            guard.close_reason = "segmenter_init_failed";
            return;
        }
    };

    guard
        .obs
        .on_connected(&guard.stream_key, subscription.id(), has_video, has_audio);

    let mut last_keyframe_req = tokio::time::Instant::now();

    for frame in pending.drain(..) {
        match segmenter.push_frame(&frame) {
            Ok(events) => {
                let _ = apply_events(&guard.handle, &guard.obs, events);
            }
            Err(err) => {
                guard
                    .handle
                    .set_failed(TerminalReason::from_mp4_adapter(err));
                guard.close_reason = "mux_error";
                return;
            }
        }
    }

    guard.handle.touch();
    let tick_period = (guard.handle.config.idle_timeout / 2)
        .clamp(Duration::from_millis(20), Duration::from_secs(1));
    let mut idle_tick = tokio::time::interval(tick_period);
    idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    guard.close_reason = "eos";
    let mut keep_after_eos = false;

    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                guard.handle.set_failed(TerminalReason::Closed);
                guard.close_reason = "shutdown";
                break;
            }
            _ = idle_tick.tick() => {
                if guard.handle.last_accessed_age() >= guard.handle.config.idle_timeout {
                    guard.close_reason = "idle_timeout";
                    break;
                }
            }
            msg = subscription.recv() => {
                match msg {
                    Ok(Some(frame)) => {
                        match segmenter.push_frame(&frame) {
                            Ok(events) => {
                                let active_parts = apply_events(&guard.handle, &guard.obs, events);
                                if has_video
                                    && active_parts >= KEYFRAME_RECOVERY_PART_THRESHOLD
                                    && last_keyframe_req.elapsed() >= KEYFRAME_RECOVERY_COOLDOWN
                                {
                                    last_keyframe_req = tokio::time::Instant::now();
                                    let _ = subscription.request_keyframe();
                                }
                            }
                            Err(err) => {
                                guard
                                    .handle
                                    .set_failed(TerminalReason::from_mp4_adapter(err));
                                guard.close_reason = "mux_error";
                                break;
                            }
                        }
                    }
                    Ok(None) => {
                        match segmenter.finish() {
                            Ok(events) => {
                                let _ = apply_events(&guard.handle, &guard.obs, events);
                                let (next, has_media_output) = {
                                    let mut win = guard
                                        .handle
                                        .window
                                        .write()
                                        .unwrap_or_else(|e| e.into_inner());
                                    win.mark_ended();
                                    let has_media = win.cursor.init_ready
                                        && (win.cursor.latest_msn.is_some()
                                            || win.cursor.latest_part.is_some());
                                    (win.cursor, has_media)
                                };
                                let _ = guard.handle.watch_tx.send_replace(next);
                                keep_after_eos =
                                    has_media_output && !guard.handle.config.eos_grace.is_zero();
                            }
                            Err(err) => {
                                guard
                                    .handle
                                    .set_failed(TerminalReason::from_mp4_adapter(err));
                                guard.close_reason = "mux_eos_error";
                            }
                        }
                        break;
                    }
                    Err(err) => {
                        guard
                            .handle
                            .set_failed(TerminalReason::from_stream_center(err));
                        guard.close_reason = "stream_error";
                        break;
                    }
                }
            }
        }
    }

    drop(subscription);

    if keep_after_eos {
        tokio::select! {
            _ = stop.cancelled() => { guard.close_reason = "shutdown"; }
            _ = tokio::time::sleep(guard.handle.config.eos_grace) => {}
        }
    }
}

fn apply_events(
    handle: &CmafPackagerHandle,
    obs: &CmafPackagerObs,
    events: Vec<CmafEvent>,
) -> usize {
    if events.is_empty() {
        return handle
            .window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .current_parts
            .len();
    }
    let (next, active_parts) = {
        let mut win = handle.window.write().unwrap_or_else(|e| e.into_inner());
        for ev in events {
            match ev {
                CmafEvent::Init(init) => {
                    obs.on_init_ready(init.bytes.len());
                    win.set_init(init);
                }
                CmafEvent::Part(part) => {
                    obs.on_part_produced(part.bytes.len());
                    win.push_part(part);
                }
                CmafEvent::Segment(seg) => {
                    obs.on_segment_produced();
                    win.push_segment(seg);
                }
            }
        }
        (win.cursor, win.current_parts.len())
    };
    let _ = handle.watch_tx.send_replace(next);
    active_parts
}

fn remove_if_same(
    packagers: &RwLock<HashMap<PackagerKey, ManagedPackager>>,
    key: &PackagerKey,
    handle: &Arc<CmafPackagerHandle>,
) {
    let mut guard = packagers.write().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(key)
        && Arc::ptr_eq(&existing.handle, handle)
    {
        guard.remove(key);
    }
}
