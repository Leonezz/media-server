//! Shared handle for reading CMAF init segments, playlists, full segments, and blocking LL-HLS parts.

#[cfg(test)]
use std::{future::Future, pin::Pin, sync::Mutex};
use std::{
    sync::{
        RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::sync::watch;
use tokio_util::bytes::Bytes;
use uuid::Uuid;

use hls_formats::playlist::MediaPlaylist;
use mp4_adapter::{cmaf::CmafInitSegment, errors::Mp4AdapterError};
use server_utils::auth::Grant;
use stream_center::errors::StreamCenterError;

use super::{
    config::CmafPackagerConfig,
    errors::{CmafPackagerError, CmafPackagerResult},
    window::{CmafCursor, CmafWindow, DashWindowSnapshot},
};

#[derive(Debug, Clone)]
pub(super) enum TerminalReason {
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
    pub(super) fn from_stream_center(err: StreamCenterError) -> Self {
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

    pub(super) fn from_mp4_adapter(err: Mp4AdapterError) -> Self {
        match err {
            Mp4AdapterError::UnsupportedCodec(msg) => Self::UnsupportedCodec(msg),
            Mp4AdapterError::NoSupportedTracks => Self::NoCompatibleTracks,
            other => Self::Mp4AdapterInternal(other.to_string()),
        }
    }

    pub(super) fn to_error(&self) -> CmafPackagerError {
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
    instance_id: String,
    config: CmafPackagerConfig,
    window: RwLock<CmafWindow>,
    watch_tx: watch::Sender<CmafCursor>,
    terminal_error: RwLock<Option<TerminalReason>>,
    created_at: tokio::time::Instant,
    last_touch_ms: AtomicU64,
    #[cfg(test)]
    before_part_lock_hook: Mutex<Option<Pin<Box<dyn Future<Output = ()> + Send>>>>,
}

impl std::fmt::Debug for CmafPackagerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CmafPackagerHandle")
            .field("instance_id", &self.instance_id)
            .field("cursor", &*self.watch_tx.borrow())
            .finish_non_exhaustive()
    }
}

impl CmafPackagerHandle {
    pub(super) fn new(config: CmafPackagerConfig) -> Self {
        let (watch_tx, _) = watch::channel(CmafCursor::default());
        let window_segments = config.window_segments();
        let handle = Self {
            instance_id: Uuid::now_v7().simple().to_string(),
            config,
            window: RwLock::new(CmafWindow::new(window_segments)),
            watch_tx,
            terminal_error: RwLock::new(None),
            created_at: tokio::time::Instant::now(),
            last_touch_ms: AtomicU64::new(0),
            #[cfg(test)]
            before_part_lock_hook: Mutex::new(None),
        };
        handle.touch();
        handle
    }

    #[inline]
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    #[inline]
    pub(super) fn config(&self) -> &CmafPackagerConfig {
        &self.config
    }

    #[inline]
    pub(super) fn window(&self) -> &RwLock<CmafWindow> {
        &self.window
    }

    #[inline]
    pub(super) fn subscribe_cursor(&self) -> watch::Receiver<CmafCursor> {
        self.watch_tx.subscribe()
    }

    #[inline]
    pub(super) fn notify_cursor(&self, next: CmafCursor) {
        let _ = self.watch_tx.send_replace(next);
    }

    #[cfg(test)]
    pub(crate) fn set_before_part_lock_hook(
        &self,
        hook: impl Future<Output = ()> + Send + 'static,
    ) {
        *self
            .before_part_lock_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::pin(hook));
    }

    #[cfg(test)]
    fn take_before_part_lock_hook(&self) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        self.before_part_lock_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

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

    pub fn all_segments_independent(&self) -> bool {
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .all_segments_independent()
    }

    /// Returns `true` only when every Media Segment that this variant's Media Playlist has
    /// emitted AND can ever emit in the future is guaranteed to be independently decodable
    /// (RFC 8216 §4.3.5.1 requirement for `#EXT-X-INDEPENDENT-SEGMENTS` on a Master Playlist).
    pub fn master_guarantees_independent_segments(&self) -> bool {
        let win = self.window.read().unwrap_or_else(|e| e.into_inner());
        if !win.all_segments_independent() {
            return false;
        }
        if win.cursor.ended {
            return true;
        }
        if win.init.as_ref().is_some_and(|init| !init.has_video) {
            return true;
        }
        let seg_cfg = self.config.segmenter();
        seg_cfg.max_segment_duration_ns == 0 && seg_cfg.max_segment_bytes == usize::MAX
    }

    pub(super) fn set_failed(&self, reason: TerminalReason) {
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

    pub(super) fn set_closed(&self) {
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

    pub(super) fn terminal_or_default(&self) -> CmafPackagerError {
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
        let deadline = tokio::time::Instant::now().checked_add(self.config.init_timeout());
        loop {
            let _ = rx.borrow_and_update();
            let c = self.window.read().unwrap_or_else(|e| e.into_inner()).cursor;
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
                _ = sleep_until_optional(deadline) => return Err(CmafPackagerError::InitTimeout),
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
        let deadline = tokio::time::Instant::now().checked_add(self.config.init_timeout());
        loop {
            let _ = rx.borrow_and_update();
            let c = self.window.read().unwrap_or_else(|e| e.into_inner()).cursor;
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
                _ = sleep_until_optional(deadline) => return Err(CmafPackagerError::InitTimeout),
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
        let deadline = tokio::time::Instant::now().checked_add(self.config.block_timeout());
        loop {
            let _ = rx.borrow_and_update();
            let c = self.window.read().unwrap_or_else(|e| e.into_inner()).cursor;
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
                _ = sleep_until_optional(deadline) => return Err(CmafPackagerError::BlockTimeout),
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
        let deadline = tokio::time::Instant::now().checked_add(self.config.block_timeout());

        loop {
            let _ = rx.borrow_and_update();

            #[cfg(test)]
            if let Some(hook) = self.take_before_part_lock_hook() {
                hook.await;
            }

            let c = {
                let win = self.window.read().unwrap_or_else(|e| e.into_inner());
                if let Some(bytes) = win.get_part_bytes(msn, part_index) {
                    return Ok(bytes);
                }
                win.cursor
            };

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
                _ = sleep_until_optional(deadline) => return Err(CmafPackagerError::BlockTimeout),
                changed = rx.changed() => {
                    if changed.is_err() {
                        return Err(CmafPackagerError::NotFound);
                    }
                }
            }
        }
    }

    pub fn render_hls_media_playlist(
        &self,
        asset_prefix: &str,
        query_suffix: &str,
    ) -> MediaPlaylist {
        self.touch();
        let seg_cfg = self.config.segmenter();
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .render_hls_media_playlist(
                seg_cfg.part_target_duration_ns,
                seg_cfg.target_segment_duration_ns,
                seg_cfg.max_segment_duration_ns,
                asset_prefix,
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
        let seg_cfg = self.config.segmenter();
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .dash_snapshot(
                seg_cfg.target_segment_duration_ns,
                seg_cfg.part_target_duration_ns,
            )
    }
}

pub(super) async fn sleep_until_optional(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(dl) => tokio::time::sleep_until(dl).await,
        None => std::future::pending::<()>().await,
    }
}
