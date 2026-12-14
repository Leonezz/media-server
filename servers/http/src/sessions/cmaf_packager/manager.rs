//! Shared background CMAF segmenter lifecycle manager and LL-HLS blocking handle.
//!
//! Each active `(StreamIdentifier, Option<LayerId>, TrackSelection)` owns at most one
//! background `StreamCenter` subscription + `CmafSegmenter` task whose outputs live in an
//! in-memory sliding window (`CmafWindow`), reusable across HLS, LL-HLS, and future DASH.

use std::{
    collections::{HashMap, VecDeque},
    pin::Pin,
    sync::{
        Arc, RwLock,
        atomic::{AtomicI64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures::{Stream, stream};
use hls_formats::playlist::MediaPlaylist;
use mp4_adapter::{
    cmaf::{CmafEvent, CmafInitSegment, CmafSegmenter, CmafSegmenterConfig},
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
use tokio::{sync::watch, task::JoinSet};
use tokio_util::{bytes::Bytes, sync::CancellationToken};

use crate::sessions::lookahead::{
    DEFAULT_LOOKAHEAD_MAX_BYTES, DEFAULT_LOOKAHEAD_MAX_FRAMES, LookaheadError,
    resolve_codecs_lookahead,
};

use super::{
    errors::{CmafPackagerError, CmafPackagerResult},
    obs::CmafPackagerObs,
    window::{CmafCursor, CmafWindow, DashWindowSnapshot},
};

#[derive(Debug, Clone)]
pub struct CmafPackagerConfig {
    pub window_segments: usize,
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
            idle_timeout: Duration::from_secs(30),
            eos_grace: Duration::from_secs(15),
            init_timeout: Duration::from_secs(5),
            block_timeout: Duration::from_secs(6),
            segmenter: CmafSegmenterConfig::default(),
        }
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

#[derive(Debug, Clone)]
pub struct CmafPackagerManager {
    config: CmafPackagerConfig,
    packagers: Arc<RwLock<HashMap<PackagerKey, ManagedPackager>>>,
    tasks: Arc<tokio::sync::Mutex<JoinSet<()>>>,
    shutdown: CancellationToken,
}

impl Default for CmafPackagerManager {
    fn default() -> Self {
        Self::new(CmafPackagerConfig::default())
    }
}

impl CmafPackagerManager {
    pub fn new(config: CmafPackagerConfig) -> Self {
        Self {
            config,
            packagers: Arc::new(RwLock::new(HashMap::new())),
            tasks: Arc::new(tokio::sync::Mutex::new(JoinSet::new())),
            shutdown: CancellationToken::new(),
        }
    }

    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    pub async fn shutdown_and_wait(&self) {
        self.shutdown.cancel();
        let mut tasks = self.tasks.lock().await;
        while tasks.join_next().await.is_some() {}
        self.packagers
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Return the active CMAF packager for `(stream, options)`, lazily spawning one against the
    /// live publication returned by `StreamCenter::describe` if none exists (or if replaced).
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
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        if self.shutdown.is_cancelled() {
            return Err(StreamCenterError::Closed.into());
        }
        if let Ok(mut tasks) = self.tasks.try_lock() {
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
                // Allow active / EOS-grace packager windows to serve `#EXT-X-ENDLIST` and
                // trailing segments briefly after the publisher closes.
                let guard = self.packagers.read().unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = guard.get(&key)
                    && !existing.handle.is_failed()
                {
                    existing.handle.touch();
                    return Ok(existing.handle.clone());
                }
                return Err(err.into());
            }
            Err(err) => return Err(err.into()),
        };
        let pub_key = desc.key();

        {
            let guard = self.packagers.read().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.get(&key)
                && existing.publication_key == pub_key
                && !existing.handle.is_failed()
            {
                existing.handle.touch();
                return Ok(existing.handle.clone());
            }
        }

        let stop = self.shutdown.child_token();
        let (handle, prev_stop) = {
            let mut guard = self.packagers.write().unwrap_or_else(|e| e.into_inner());
            if self.shutdown.is_cancelled() {
                return Err(StreamCenterError::Closed.into());
            }
            if let Some(existing) = guard.get(&key)
                && existing.publication_key == pub_key
                && !existing.handle.is_failed()
            {
                existing.handle.touch();
                return Ok(existing.handle.clone());
            }

            let (watch_tx, _) = watch::channel(CmafCursor::default());
            let handle = Arc::new(CmafPackagerHandle {
                config: self.config.clone(),
                window: RwLock::new(CmafWindow::new(self.config.window_segments)),
                watch_tx,
                terminal_error: RwLock::new(None),
                last_accessed_unix_ms: AtomicI64::new(now_unix_ms()),
            });
            handle.touch();

            let prev = guard.insert(
                key.clone(),
                ManagedPackager {
                    publication_key: pub_key.clone(),
                    handle: handle.clone(),
                    stop: stop.clone(),
                },
            );
            (handle, prev.map(|p| p.stop))
        };
        if let Some(old_stop) = prev_stop {
            old_stop.cancel();
        }

        let packagers = self.packagers.clone();
        let task_handle = handle.clone();
        let center_clone = center.clone();
        let options_clone = options.clone();
        let meta_clone = meta.clone();
        let grant_clone = grant.clone();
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

        let mut tasks = self.tasks.lock().await;
        if self.shutdown.is_cancelled() {
            stop.cancel();
            remove_if_same(&packagers, &key, &task_handle);
            return Err(StreamCenterError::Closed.into());
        }
        tasks.spawn(async move {
            run_packager_loop(
                protocol,
                key,
                pub_key,
                options_clone,
                meta_clone,
                grant_clone,
                center_clone,
                obs,
                task_handle,
                packagers,
                stop,
            )
            .await;
        });

        Ok(handle)
    }
}

#[derive(Debug, Clone)]
enum TerminalReason {
    StreamNotFound,
    NoCompatibleTracks,
    RequestTooLarge,
    Mp4Adapter(String),
    StreamCenter,
}

impl TerminalReason {
    fn to_error(&self) -> CmafPackagerError {
        match self {
            Self::StreamNotFound => CmafPackagerError::NotFound,
            Self::NoCompatibleTracks => CmafPackagerError::NoCompatibleTracks,
            Self::RequestTooLarge => {
                CmafPackagerError::StreamCenterError(StreamCenterError::RequestTooLarge)
            }
            Self::Mp4Adapter(msg) => CmafPackagerError::Mp4AdapterError(
                mp4_adapter::errors::Mp4AdapterError::InvalidFragment(msg.clone()),
            ),
            Self::StreamCenter => CmafPackagerError::StreamCenterError(StreamCenterError::Closed),
        }
    }
}

pub struct CmafPackagerHandle {
    config: CmafPackagerConfig,
    window: RwLock<CmafWindow>,
    watch_tx: watch::Sender<CmafCursor>,
    terminal_error: RwLock<Option<TerminalReason>>,
    last_accessed_unix_ms: AtomicI64,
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
        self.last_accessed_unix_ms
            .store(now_unix_ms(), Ordering::Relaxed);
    }

    #[inline]
    pub fn last_accessed_age(&self) -> Duration {
        let last = self.last_accessed_unix_ms.load(Ordering::Relaxed);
        let diff_ms = now_unix_ms().saturating_sub(last).max(0) as u64;
        Duration::from_millis(diff_ms)
    }

    #[inline]
    pub fn is_failed(&self) -> bool {
        self.watch_tx.borrow().failed
    }

    fn set_failed(&self, reason: TerminalReason) {
        *self
            .terminal_error
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(reason);
        let next = {
            let mut win = self.window.write().unwrap_or_else(|e| e.into_inner());
            win.mark_failed();
            win.cursor
        };
        let _ = self.watch_tx.send(next);
    }

    fn terminal_or_default(&self) -> CmafPackagerError {
        self.terminal_error
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(CmafPackagerError::NotFound, TerminalReason::to_error)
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
            if c.init_ready && (c.latest_part.is_some() || c.latest_msn.is_some() || c.ended) {
                return Ok(());
            }
            if c.ended {
                return Err(CmafPackagerError::NotFound);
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
                return if c.init_ready {
                    Ok(())
                } else {
                    Err(CmafPackagerError::NotFound)
                };
            }
            let satisfied = c.init_ready
                && match part {
                    Some(target_part) => {
                        c.current_msn > target_msn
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
            if c.ended || msn < c.current_msn {
                return Err(CmafPackagerError::NotFound);
            }
            if let Some((lm, lp)) = c.latest_part
                && lm == msn
                && lp >= part_index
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

    pub fn render_hls_media_playlist(&self) -> MediaPlaylist {
        self.touch();
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .render_hls_media_playlist(
                self.config.segmenter.part_target_duration_ns,
                self.config.segmenter.target_segment_duration_ns,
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
            if c.ended || msn != c.current_msn {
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
                let cursor = {
                    let win = st.handle.window.read().unwrap_or_else(|e| e.into_inner());
                    while let Some(chunk) = win.get_part_raw_moof_mdat(st.msn, st.next_part_idx) {
                        st.pending.push_back(chunk);
                        st.next_part_idx += 1;
                    }
                    win.cursor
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
                if cursor.current_msn > st.msn || cursor.ended {
                    return None;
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
                            return None;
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

#[allow(clippy::too_many_arguments)]
async fn run_packager_loop(
    protocol: PlayProtocol,
    key: PackagerKey,
    pub_key: PublicationKey,
    options: PlaybackOptions,
    meta: RequestMeta,
    grant: Grant,
    center: StreamCenterHandle,
    mut obs: CmafPackagerObs,
    handle: Arc<CmafPackagerHandle>,
    packagers: Arc<RwLock<HashMap<PackagerKey, ManagedPackager>>>,
    stop: CancellationToken,
) {
    let stream_key = key.0.to_string();
    let mut request = SubscribeRequest::same_publication(protocol, pub_key, options.clone());
    request.endpoint = EndpointInfo::new(Some(obs.session_id().to_owned()), meta.peer_addr);
    request.attributes = grant.attributes;
    let mut subscription = match center.subscribe(request).await {
        Ok(sub) => sub,
        Err(StreamCenterError::StreamNotFound(_)) => {
            handle.set_failed(TerminalReason::StreamNotFound);
            remove_if_same(&packagers, &key, &handle);
            obs.close(&stream_key, "stream_not_found");
            return;
        }
        Err(_) => {
            handle.set_failed(TerminalReason::StreamCenter);
            remove_if_same(&packagers, &key, &handle);
            obs.close(&stream_key, "subscribe_failed");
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
    )
    .await
    {
        Ok(frames) => frames,
        Err(LookaheadError::Cancelled) => {
            remove_if_same(&packagers, &key, &handle);
            obs.close(&stream_key, "shutdown");
            return;
        }
        Err(LookaheadError::StreamCenter(_)) => {
            handle.set_failed(TerminalReason::StreamCenter);
            remove_if_same(&packagers, &key, &handle);
            obs.close(&stream_key, "stream_error");
            return;
        }
        Err(LookaheadError::RequestTooLarge) => {
            handle.set_failed(TerminalReason::RequestTooLarge);
            remove_if_same(&packagers, &key, &handle);
            obs.close(&stream_key, "request_too_large");
            return;
        }
    };

    has_audio &= audio.is_some_and(supports_audio_codec);
    has_video &= video.is_some_and(supports_video_codec);
    if options.negotiate(has_audio, has_video).is_err() {
        handle.set_failed(TerminalReason::NoCompatibleTracks);
        remove_if_same(&packagers, &key, &handle);
        obs.close(&stream_key, "no_compatible_tracks");
        return;
    }

    let mut seg_cfg = handle.config.segmenter;
    seg_cfg.expect_video = has_video;
    seg_cfg.expect_audio = has_audio;

    let mut segmenter = match CmafSegmenter::new(seg_cfg) {
        Ok(s) => s,
        Err(err) => {
            handle.set_failed(TerminalReason::Mp4Adapter(err.to_string()));
            remove_if_same(&packagers, &key, &handle);
            obs.close(&stream_key, "segmenter_init_failed");
            return;
        }
    };

    obs.on_connected(&stream_key, subscription.id(), has_video, has_audio);

    for frame in pending.drain(..) {
        match segmenter.push_frame(&frame) {
            Ok(events) => apply_events(&handle, &obs, events),
            Err(err) => {
                handle.set_failed(TerminalReason::Mp4Adapter(err.to_string()));
                remove_if_same(&packagers, &key, &handle);
                obs.close(&stream_key, "mux_error");
                return;
            }
        }
    }

    let mut idle_tick = tokio::time::interval(Duration::from_secs(1));
    idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut close_reason = "eos";
    let mut keep_after_eos = false;

    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                close_reason = "shutdown";
                break;
            }
            _ = idle_tick.tick() => {
                if handle.last_accessed_age() >= handle.config.idle_timeout {
                    close_reason = "idle_timeout";
                    break;
                }
            }
            msg = subscription.recv() => {
                match msg {
                    Ok(Some(frame)) => {
                        match segmenter.push_frame(&frame) {
                            Ok(events) => apply_events(&handle, &obs, events),
                            Err(err) => {
                                handle.set_failed(TerminalReason::Mp4Adapter(err.to_string()));
                                close_reason = "mux_error";
                                break;
                            }
                        }
                    }
                    Ok(None) => {
                        match segmenter.finish() {
                            Ok(events) => {
                                apply_events(&handle, &obs, events);
                                let next = {
                                    let mut win =
                                        handle.window.write().unwrap_or_else(|e| e.into_inner());
                                    win.mark_ended();
                                    win.cursor
                                };
                                let _ = handle.watch_tx.send(next);
                                keep_after_eos = true;
                            }
                            Err(err) => {
                                handle.set_failed(TerminalReason::Mp4Adapter(err.to_string()));
                                close_reason = "mux_eos_error";
                            }
                        }
                        break;
                    }
                    Err(_) => {
                        handle.set_failed(TerminalReason::StreamCenter);
                        close_reason = "stream_error";
                        break;
                    }
                }
            }
        }
    }

    if keep_after_eos {
        tokio::select! {
            _ = stop.cancelled() => { close_reason = "shutdown"; }
            _ = tokio::time::sleep(handle.config.eos_grace) => {}
        }
    }

    remove_if_same(&packagers, &key, &handle);
    obs.close(&stream_key, close_reason);
}

fn apply_events(handle: &CmafPackagerHandle, obs: &CmafPackagerObs, events: Vec<CmafEvent>) {
    if events.is_empty() {
        return;
    }
    let next = {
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
        win.cursor
    };
    let _ = handle.watch_tx.send(next);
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

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
