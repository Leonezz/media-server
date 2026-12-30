//! Shared handle for reading CMAF init segments, playlists, full segments, and blocking LL-HLS parts.

#[cfg(test)]
use std::{future::Future, pin::Pin, sync::Mutex};
use std::{
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::sync::watch;
use tokio_util::bytes::Bytes;
use uuid::Uuid;
use yams_diagnostics::{ContextError, Diagnostic, frame, log_failure, reason};

use hls_formats::playlist::MediaPlaylist;
use mp4_adapter::{cmaf::CmafInitSegment, errors::Mp4AdapterError};
use server_utils::auth::Grant;
use stream_center::errors::StreamCenterError;

use crate::{server::delivery::WindowDelivery, sessions::lookahead::LookaheadLimit};

use super::{
    SegmentFormat,
    config::CmafPackagerConfig,
    errors::{CmafPackagerError, CmafPackagerResult},
    window::{CmafCursor, CmafWindow, DashWindowSnapshot},
};

/// A deliberate shutdown can wake a waiting reader with a Closed error
/// without making the window a failed packaging attempt.
#[derive(Clone, Copy)]
pub(super) enum PackagerExit {
    Closed(&'static str),
    Failed(&'static str),
}

#[derive(Debug, Clone)]
pub(super) enum TerminalReason {
    StreamNotFound,
    InitTimeout,
    NoCompatibleTracks,
    UnsupportedAudio(SegmentFormat, codec_common::audio::AudioCodecCommon),
    InvalidLayer(String),
    Busy,
    Closed,
    LookaheadOverflow(Arc<ContextError>),
    WindowLimit(super::window::WindowLimit),
    UnsupportedCodec(String),
    ConfigurationChanged(Arc<ContextError>),
    SubscribeTimeout(Arc<ContextError>),
    Worker(Arc<ContextError>),
}

impl TerminalReason {
    #[track_caller]
    pub(super) fn from_subscribe_timeout(elapsed: tokio::time::error::Elapsed) -> Self {
        Self::SubscribeTimeout(Arc::new(ContextError::with_frame(
            elapsed,
            frame!(
                "cmaf.subscribe",
                timeout_s = crate::sessions::STREAM_CENTER_CONTROL_TIMEOUT.as_secs()
            )
            .with_reason(reason!("cmaf.subscribe_timeout")),
        )))
    }

    #[track_caller]
    pub(super) fn from_lookahead(limit: LookaheadLimit) -> Self {
        let cause = limit.diagnostic();
        Self::LookaheadOverflow(Arc::new(ContextError::with_frame(
            limit,
            frame!("cmaf.lookahead").with_reason(cause),
        )))
    }

    #[track_caller]
    pub(super) fn from_stream_center(err: StreamCenterError, stage: &'static str) -> Self {
        match err {
            StreamCenterError::StreamNotFound(_) | StreamCenterError::PublicationChanged => {
                Self::StreamNotFound
            }
            StreamCenterError::TrackUnavailable => Self::NoCompatibleTracks,
            StreamCenterError::InvalidLayer(layer) => Self::InvalidLayer(layer),
            StreamCenterError::Busy | StreamCenterError::Delivery(_) => Self::Busy,
            StreamCenterError::Closed => Self::Closed,
            other => {
                // Centre admission budgets have the same retry status as
                // probe exhaustion, but retain their own category and source.
                let wrap = match other {
                    StreamCenterError::ReplayTooLarge | StreamCenterError::RequestTooLarge => {
                        Self::LookaheadOverflow
                    }
                    _ => Self::Worker,
                };
                let cause = other.reason();
                wrap(Arc::new(ContextError::with_frame(
                    other,
                    frame!("cmaf.stream", stage).with_reason(cause),
                )))
            }
        }
    }

    #[track_caller]
    pub(super) fn from_mp4_adapter(err: Mp4AdapterError, stage: &'static str) -> Self {
        match err {
            Mp4AdapterError::UnsupportedCodec(msg) => Self::UnsupportedCodec(msg),
            Mp4AdapterError::NoSupportedTracks => Self::NoCompatibleTracks,
            other => {
                let wrap = if other.requires_new_init() {
                    Self::ConfigurationChanged
                } else {
                    Self::Worker
                };
                let cause = other.diagnostic();
                wrap(Arc::new(ContextError::with_frame(
                    other,
                    frame!("cmaf.package", stage).with_reason(cause),
                )))
            }
        }
    }

    pub(super) fn to_error(&self) -> CmafPackagerError {
        match self {
            Self::StreamNotFound => CmafPackagerError::NotFound,
            Self::InitTimeout => CmafPackagerError::InitTimeout,
            Self::NoCompatibleTracks => CmafPackagerError::NoCompatibleTracks,
            Self::UnsupportedAudio(format, codec) => {
                CmafPackagerError::UnsupportedAudio(*format, *codec)
            }
            Self::InvalidLayer(layer) => {
                CmafPackagerError::StreamCenterError(StreamCenterError::InvalidLayer(layer.clone()))
            }
            Self::Busy => CmafPackagerError::StreamCenterError(StreamCenterError::Busy),
            Self::Closed => CmafPackagerError::StreamCenterError(StreamCenterError::Closed),
            Self::LookaheadOverflow(source) => {
                CmafPackagerError::LookaheadOverflow(Arc::clone(source))
            }
            Self::WindowLimit(limit) => CmafPackagerError::WindowLimit(*limit),
            Self::UnsupportedCodec(msg) => {
                CmafPackagerError::Mp4AdapterError(Mp4AdapterError::UnsupportedCodec(msg.clone()))
            }
            Self::ConfigurationChanged(source) => {
                CmafPackagerError::ConfigurationChanged(Arc::clone(source))
            }
            Self::SubscribeTimeout(source) => {
                CmafPackagerError::SubscribeTimeout(Arc::clone(source))
            }
            Self::Worker(source) => CmafPackagerError::Worker(Arc::clone(source)),
        }
    }
}

pub struct CmafPackagerHandle {
    instance_id: String,
    pub(crate) delivery: WindowDelivery,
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
    pub(super) fn new(config: CmafPackagerConfig, format: SegmentFormat) -> Self {
        let (watch_tx, _) = watch::channel(CmafCursor::default());
        let window_segments = config.window_segments();
        let mut win = CmafWindow::for_format(window_segments, format);
        if let Some(cenc) = config.cenc() {
            win.configure_cenc(config.key_uri().map(str::to_owned), cenc.constant_iv);
        }
        let handle = Self {
            instance_id: Uuid::now_v7().simple().to_string(),
            delivery: WindowDelivery::default(),
            config,
            window: RwLock::new(win),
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
    pub fn is_ended(&self) -> bool {
        let c = *self.watch_tx.borrow();
        c.ended && !c.closed && !c.failed
    }

    #[inline]
    pub fn is_closed_or_failed(&self) -> bool {
        let c = *self.watch_tx.borrow();
        c.closed || c.failed
    }

    pub(super) fn owes_media(&self) -> bool {
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .owes_media()
    }

    /// Serialize the final capacity check with playlist publication. The
    /// registry must never remove an instance that just promised a segment.
    pub(super) fn try_close_for_eviction(&self) -> bool {
        let cursor = {
            let mut window = self.window.write().unwrap_or_else(|e| e.into_inner());
            if window.owes_media() {
                return false;
            }
            window.mark_closed();
            window.cursor
        };
        self.notify_cursor(cursor);
        true
    }

    /// Returns `true` only when every Media Segment that this variant's Media Playlist has
    /// emitted AND can ever emit in the future is guaranteed to be independently decodable
    /// (RFC 8216 §4.3.5.1 requirement for `#EXT-X-INDEPENDENT-SEGMENTS` on a Master Playlist).
    pub fn master_guarantees_independent_segments(&self) -> bool {
        let win = self.window.read().unwrap_or_else(|e| e.into_inner());
        win.all_segments_independent()
            && (win.cursor.ended || win.init.as_ref().is_some_and(|init| !init.has_video))
    }

    pub(super) fn set_failed(&self, reason: TerminalReason) {
        match &reason {
            TerminalReason::WindowLimit(limit) => log_failure!(
                WARN,
                "cmaf.worker",
                limit,
                reason!("cmaf.window_limit"),
                "CMAF media retention limit reached",
                instance_id = self.instance_id()
            ),
            TerminalReason::Worker(source) => log_failure!(
                ERROR,
                "cmaf.worker",
                source.as_ref(),
                reason!("cmaf.worker"),
                "CMAF packaging stopped unexpectedly",
                instance_id = self.instance_id()
            ),
            TerminalReason::ConfigurationChanged(source) => log_failure!(
                WARN,
                "cmaf.worker",
                source.as_ref(),
                source.diagnostic_or("cmaf.configuration_changed"),
                "CMAF track configuration changed after initialization",
                instance_id = self.instance_id()
            ),
            TerminalReason::SubscribeTimeout(source) => log_failure!(
                WARN,
                "cmaf.worker",
                source.as_ref(),
                source.diagnostic_or("cmaf.subscribe_timeout"),
                "CMAF worker timed out subscribing to stream center",
                instance_id = self.instance_id()
            ),
            TerminalReason::LookaheadOverflow(source) => log_failure!(
                WARN,
                "cmaf.worker",
                source.as_ref(),
                reason!("cmaf.lookahead"),
                "CMAF packaging budget exhausted",
                instance_id = self.instance_id()
            ),
            _ => {}
        }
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

    pub(super) fn set_closed(&self) -> CmafCursor {
        let next = {
            let mut win = self.window.write().unwrap_or_else(|e| e.into_inner());
            if win.cursor.closed {
                return win.cursor;
            }
            win.mark_closed();
            win.cursor
        };
        let _ = self.watch_tx.send_replace(next);
        next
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

    pub(super) fn init_deadline(&self) -> tokio::time::Instant {
        self.created_at + self.config.init_timeout()
    }

    async fn wait_for_initial_data(
        &self,
        grant: &Grant,
        ready: fn(&CmafWindow) -> bool,
    ) -> CmafPackagerResult<()> {
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        self.touch();
        let mut rx = self.watch_tx.subscribe();
        let deadline = self.init_deadline();
        loop {
            let _ = rx.borrow_and_update();
            let (c, is_ready) = {
                let win = self.window.read().unwrap_or_else(|e| e.into_inner());
                (win.cursor, ready(&win))
            };
            if c.failed {
                return Err(self.terminal_or_default());
            }
            if is_ready {
                return Ok(());
            }
            if c.ended {
                return Err(CmafPackagerError::NotFound);
            }
            if c.closed {
                return Err(self.terminal_or_closed());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(CmafPackagerError::InitTimeout);
            }
            tokio::select! {
                biased;
                _ = grant.expired() => return Err(CmafPackagerError::Forbidden),
                // Recheck the published cursor if notification and timeout raced.
                _ = tokio::time::sleep_until(deadline) => {},
                changed = rx.changed() => {
                    if changed.is_err() {
                        return Err(self.terminal_or_default());
                    }
                }
            }
        }
    }

    pub async fn wait_ready(&self, grant: &Grant) -> CmafPackagerResult<()> {
        self.wait_for_initial_data(grant, CmafWindow::media_ready)
            .await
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
        let Some(target_msn) = msn else {
            return self.wait_ready(grant).await;
        };
        self.touch();

        let mut rx = self.watch_tx.subscribe();
        let deadline = tokio::time::Instant::now().checked_add(self.config.block_timeout());
        loop {
            let _ = rx.borrow_and_update();
            let (c, media_ready) = {
                let win = self.window.read().unwrap_or_else(|e| e.into_inner());
                (win.cursor, win.media_ready())
            };
            if c.failed {
                return Err(self.terminal_or_default());
            }
            if c.ended {
                return if media_ready {
                    Ok(())
                } else {
                    Err(CmafPackagerError::NotFound)
                };
            }
            if c.closed {
                return Err(self.terminal_or_closed());
            }
            if target_msn > c.current_msn.saturating_add(1) {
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

    /// Called once a CMAF asset is available, including retained HLS assets
    /// whose worker has already stopped. No second readiness wait is needed.
    pub(crate) fn init_mime(&self) -> CmafPackagerResult<&'static str> {
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .init
            .as_ref()
            .map(super::init_mime)
            .ok_or(CmafPackagerError::NotFound)
    }

    pub async fn get_init(&self, grant: &Grant) -> CmafPackagerResult<CmafInitSegment> {
        self.wait_for_initial_data(grant, |win| win.cursor.init_ready)
            .await?;
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .init
            .clone()
            .ok_or(CmafPackagerError::NotFound)
    }

    pub(crate) async fn get_hls_init(&self, grant: &Grant) -> CmafPackagerResult<Bytes> {
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        if self.is_closed_or_failed() {
            let window = self.window.read().unwrap_or_else(|e| e.into_inner());
            return window
                .init
                .as_ref()
                .filter(|_| window.owes_media())
                .map(|init| init.bytes.clone())
                .ok_or(CmafPackagerError::NotFound);
        }
        Ok(self.get_init(grant).await?.bytes)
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
            if msn > c.current_msn.saturating_add(1) {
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
    ) -> CmafPackagerResult<MediaPlaylist> {
        self.touch();
        let seg_cfg = self.config.segmenter();
        let window = self.window.read().unwrap_or_else(|e| e.into_inner());
        if window.cursor.closed {
            return Err(self.terminal_or_default());
        }
        Ok(window.render_hls_media_playlist(
            seg_cfg.part_target_duration_ns,
            seg_cfg.target_segment_duration_ns,
            seg_cfg.max_segment_duration_ns,
            asset_prefix,
            query_suffix,
        ))
    }

    pub fn hls_session_key(&self) -> Option<hls_formats::types::EncryptionKey> {
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .hls_encryption_key()
    }

    pub fn subtitle_language(&self) -> Option<String> {
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .subtitle_language()
    }

    pub fn subtitle_codec(&self) -> Option<&'static str> {
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .subtitle_codec()
    }

    pub fn has_subtitles(&self) -> bool {
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .has_subtitles()
    }

    pub fn render_hls_subtitle_playlist(
        &self,
        asset_prefix: &str,
        query_suffix: &str,
    ) -> Option<MediaPlaylist> {
        self.touch();
        let cfg = self.config.segmenter();
        let window = self.window.read().unwrap_or_else(|e| e.into_inner());
        if window.cursor.closed {
            return None;
        }
        window.render_hls_subtitle_playlist(
            cfg.target_segment_duration_ns,
            cfg.max_segment_duration_ns,
            asset_prefix,
            query_suffix,
        )
    }

    pub fn get_subtitle_init(&self, grant: &Grant) -> CmafPackagerResult<Bytes> {
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        self.touch();
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .subtitle_init_bytes()
            .ok_or(CmafPackagerError::NotFound)
    }

    pub fn get_subtitle_vtt(&self, msn: u64, grant: &Grant) -> CmafPackagerResult<Bytes> {
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        self.touch();
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .subtitle_vtt_segment(msn)
            .ok_or(CmafPackagerError::NotFound)
    }

    pub fn get_subtitle_cmaf(&self, msn: u64, grant: &Grant) -> CmafPackagerResult<Bytes> {
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        self.touch();
        self.window
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .subtitle_cmaf_segment(msn)
            .ok_or(CmafPackagerError::NotFound)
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
                seg_cfg
                    .target_segment_duration_ns
                    .min(seg_cfg.max_segment_duration_ns),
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, response::IntoResponse};
    use yams_diagnostics::{DiagnosticReport, find_source};

    #[test]
    fn center_budget_rejections_keep_their_original_reason_and_retry_status() {
        for cause in [
            StreamCenterError::ReplayTooLarge,
            StreamCenterError::RequestTooLarge,
        ] {
            let code = cause.reason().code();
            let terminal = TerminalReason::from_stream_center(cause, "subscribe");
            let error = crate::errors::HttpServerError::from(terminal.to_error());
            let source = find_source::<StreamCenterError>(&error).unwrap();
            assert_eq!(source.reason().code(), code);
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), code);
            assert!(report.to_string().contains("stage=subscribe"));
            assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    #[test]
    fn changed_track_configuration_is_not_an_internal_error_for_waiting_readers() {
        for cause in [
            Mp4AdapterError::VideoConfigurationChanged,
            Mp4AdapterError::AudioConfigurationChanged,
        ] {
            let logs = yams_diagnostics::testing::LogBuffer::default();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(logs.writer())
                .finish();
            let _guard = yams_diagnostics::testing::set_default!(subscriber);
            let code = cause.diagnostic().unwrap().code();
            let handle =
                CmafPackagerHandle::new(CmafPackagerConfig::default(), SegmentFormat::Cmaf);
            handle.set_failed(TerminalReason::from_mp4_adapter(cause, "live"));
            for error in [handle.terminal_or_default(), handle.terminal_or_closed()] {
                let error = crate::errors::HttpServerError::from(error);
                assert!(
                    find_source::<Mp4AdapterError>(&error)
                        .unwrap()
                        .requires_new_init()
                );
                assert_eq!(error.reason().code(), code);
                let report = DiagnosticReport::capture(&error);
                assert!(report.to_string().contains("stage=live"));
                assert_eq!(error.into_response().status(), StatusCode::NOT_ACCEPTABLE);
            }
            let output = logs.contents();
            assert_eq!(output.lines().count(), 1, "{output}");
            assert!(output.contains("WARN") && output.contains(code), "{output}");
            assert!(output.contains(handle.instance_id()), "{output}");
        }
    }

    #[test]
    fn waiting_readers_share_the_original_worker_failure_and_stage() {
        let handle = CmafPackagerHandle::new(CmafPackagerConfig::default(), SegmentFormat::Cmaf);
        let cause = Mp4AdapterError::SampleOutOfBounds {
            track_id: 2,
            sample_index: 47,
            offset: 1234,
            size: 5,
            file_len: 1236,
        };
        handle.set_failed(TerminalReason::from_mp4_adapter(cause, "eof"));
        let first = handle.terminal_or_default();
        let second = handle.terminal_or_closed();
        let one = find_source::<Mp4AdapterError>(&first).unwrap();
        let two = find_source::<Mp4AdapterError>(&second).unwrap();
        assert!(std::ptr::eq(one, two));
        assert!(matches!(
            one,
            Mp4AdapterError::SampleOutOfBounds {
                sample_index: 47,
                ..
            }
        ));
        let report = DiagnosticReport::capture(&first);
        assert_eq!(report.code(), "mp4.sample_out_of_bounds");
        assert!(report.to_string().contains("stage=eof"));
        for error in [first, second] {
            let response = crate::errors::HttpServerError::from(error).into_response();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        }
    }
}
