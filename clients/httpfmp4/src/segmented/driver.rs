//! One serial HTTP and delivery owner per segmented pull session.

use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::{sync::mpsc, time::timeout};
use tokio_util::bytes::{Bytes, BytesMut};
use url::Url;

use client_utils::{
    errors::{ClientUtilsError, ClientUtilsResult},
    http::{HttpClient, HttpClientBackend, HttpClientConnection, HttpMethod},
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SequencedMediaFrame,
        SessionOptions,
    },
    tap::{TapSequencer, WireTap},
};
use media_core::MediaFrame;
use mp4_adapter::errors::Mp4AdapterError;

use super::{
    ByteSliceRange, DEMUX_CHUNK_STEP_BYTES, SegmentedControlState, drain_delivery_interruptible,
    drain_ready_controls, offer_frames_bounded, recv_control,
};
use crate::{
    engine::HttpFmp4DemuxEngine,
    errors::{HttpFmp4ClientError, HttpFmp4ClientResult},
};

pub struct SegmentedConfig<'a> {
    pub session: &'a SessionOptions,
    pub extra_headers: &'a [(String, String)],
    pub manifest_accept: &'static str,
    pub segment_accept: &'static str,
    pub idle_timeout: Duration,
    pub max_manifest_bytes: usize,
    pub max_segment_bytes: usize,
}

pub enum ManifestFetchOutcome {
    Ok { final_url: Url, body: Bytes },
    BlockingReloadRejected,
    LayerSwitchInterrupted,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentKind {
    Initialization,
    Media,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentStreamOutcome {
    Completed,
    Missing,
    Stopped,
}

/// A complete fragment may repackage the samples of several previously
/// streamed chunks. Compare decode times per track, never interleaved order
/// or presentation times (which can go backwards).
#[derive(Clone, Copy, Default)]
pub struct MediaProgress {
    audio: Option<u64>,
    video: Option<u64>,
}

impl MediaProgress {
    /// A new audio rendition must not inherit a video decoder's position.
    pub fn audio_only(self) -> Self {
        Self {
            audio: self.audio,
            video: None,
        }
    }

    /// Merge samples already delivered by an external audio rendition.
    pub fn include_audio(&mut self, other: Self) {
        self.audio = self.audio.max(other.audio);
    }

    fn position(&mut self, frame: &MediaFrame) -> Option<&mut Option<u64>> {
        match frame {
            MediaFrame::Audio { .. } => Some(&mut self.audio),
            MediaFrame::Video { .. } => Some(&mut self.video),
            _ => None,
        }
    }
}

pub enum SegmentContinuation<'a> {
    Fresh,
    Resume {
        after: MediaProgress,
        progress: &'a mut MediaProgress,
    },
}

impl<'a> SegmentContinuation<'a> {
    /// Only filter samples already delivered *before* this response. Keep the
    /// updated watermarks for later responses, including part-to-full promotion.
    pub fn resume(progress: &'a mut MediaProgress) -> Self {
        Self::Resume {
            after: *progress,
            progress,
        }
    }

    fn already_delivered(&mut self, frame: &MediaFrame) -> bool {
        let Self::Resume { after, .. } = self else {
            return false;
        };
        after
            .position(frame)
            .is_some_and(|last| last.is_some_and(|t| frame.get_decode_timestamp_ns() <= t))
    }

    fn record(&mut self, frame: &MediaFrame) {
        if let Self::Resume { progress, .. } = self
            && let Some(last) = progress.position(frame)
        {
            *last = (*last).max(Some(frame.get_decode_timestamp_ns()));
        }
    }
}

/// Borrow the selected track for exactly one response. Track selection and
/// recovery policy stay with its protocol engine.
pub struct TrackInput<'a> {
    pub primary: bool,
    pub require_complete: bool,
    pub continuation: SegmentContinuation<'a>,
    pub demux: &'a mut HttpFmp4DemuxEngine,
    pub sequencer: &'a mut TapSequencer,
    pub awaiting_video_keyframe: &'a mut bool,
    pub chunk_counter: Option<&'a mut u64>,
}

impl TrackInput<'_> {
    pub fn push<T: WireTap>(
        &mut self,
        bytes: &[u8],
        now: Instant,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HttpFmp4ClientResult<()> {
        let initial = out.len();
        let init_before = self.demux.init_boxes_received();
        if let Err(err) = self
            .demux
            .push_bytes_with_sequencer(bytes, now, self.sequencer, tap, out)
        {
            out.truncate(initial);
            return Err(err);
        }
        if self.demux.init_boxes_received() > init_before
            && self
                .demux
                .file_info()
                .is_some_and(|info| info.video_codec.is_none())
        {
            *self.awaiting_video_keyframe = false;
        }
        let mut index = 0;
        let mut dependent = false;
        out.retain(|item| {
            index += 1;
            if index <= initial {
                return true;
            }
            if self.continuation.already_delivered(&item.frame) {
                return false;
            }
            if *self.awaiting_video_keyframe && matches!(item.frame, MediaFrame::Video { .. }) {
                if !item.frame.is_video_key_frame() {
                    dependent = true;
                    return false;
                }
                *self.awaiting_video_keyframe = false;
            }
            self.continuation.record(&item.frame);
            true
        });
        if dependent && self.require_complete {
            return Err(Mp4AdapterError::InvalidFragment(
                "dependent video at a required random access boundary".into(),
            )
            .into());
        }
        Ok(())
    }
}

pub struct SegmentedDriver<'a, 'ctrl, B: HttpClientBackend, T: WireTap, S: FrameSink> {
    config: SegmentedConfig<'a>,
    http: HttpClient<B>,
    tap: Arc<Mutex<T>>,
    batch: Vec<SequencedMediaFrame>,
    delivery: DeliveryDriver<&'a mut S>,
    controls: Option<&'ctrl mut mpsc::Receiver<ClientControl>>,
    state: SegmentedControlState,
}

impl<'a, 'ctrl, B: HttpClientBackend, T: WireTap, S: FrameSink>
    SegmentedDriver<'a, 'ctrl, B, T, S>
{
    pub fn new(
        config: SegmentedConfig<'a>,
        http: HttpClient<B>,
        tap: T,
        sink: &'a mut S,
        controls: Option<&'ctrl mut mpsc::Receiver<ClientControl>>,
    ) -> ClientUtilsResult<Self> {
        Ok(Self {
            delivery: DeliveryDriver::new(sink, config.session.delivery, false)?,
            config,
            http,
            tap: Arc::new(Mutex::new(tap)),
            batch: Vec::with_capacity(16),
            controls,
            state: SegmentedControlState::default(),
        })
    }

    /// Controls arriving during a segment are coalesced and applied only before
    /// the next dispatch. No request can race a layer change.
    pub fn running(&mut self) -> ClientUtilsResult<bool> {
        if self.config.session.cancellation.is_cancelled() {
            return Err(ClientUtilsError::Cancelled);
        }
        Ok(drain_ready_controls(&mut self.controls, &mut self.state))
    }

    pub fn take_pending_layer(&mut self) -> Option<Option<String>> {
        self.state.take_pending_layer()
    }

    pub async fn drain(&mut self) -> ClientUtilsResult<()> {
        drain_delivery_interruptible(
            &mut self.delivery,
            self.config.session,
            &mut self.controls,
            &mut self.state,
        )
        .await?;
        Ok(())
    }

    /// Return any unexpired delay when a layer control interrupts a pending reload.
    pub async fn wait_reload(&mut self, delay: Duration) -> ClientUtilsResult<Option<Duration>> {
        let start = Instant::now();
        let deadline = tokio::time::Instant::now()
            .checked_add(delay)
            .ok_or_else(|| {
                ClientUtilsError::HttpProtocol("manifest reload exceeds the timer range".into())
            })?;
        match wait_with_delivery(
            tokio::time::sleep_until(deadline),
            true,
            &mut self.delivery,
            self.config.session,
            &mut self.controls,
            &mut self.state,
        )
        .await?
        {
            Wait::Done(()) => Ok(Some(Duration::ZERO)),
            Wait::LayerSwitch => Ok(Some(delay.saturating_sub(start.elapsed()))),
            Wait::Stopped => Ok(None),
        }
    }

    fn headers(&self, accept: &str) -> Vec<(String, String)> {
        let mut headers = Vec::with_capacity(self.config.extra_headers.len() + 2);
        headers.push(("Accept".to_owned(), accept.to_owned()));
        headers.extend(self.config.extra_headers.iter().cloned());
        headers
    }

    /// Setup treats a stop as cancellation. Once a stream is active, stopping is a clean exit.
    pub async fn setup(&mut self, url: &Url) -> HttpFmp4ClientResult<(Url, Bytes)> {
        let headers = self.headers(self.config.manifest_accept);
        let idle = self.config.idle_timeout;
        let request = self.http.execute_with_tap(
            url,
            HttpMethod::Get,
            headers,
            Bytes::new(),
            self.tap.clone(),
        );
        self.config
            .session
            .setup(&mut self.controls, async {
                let (final_url, head, mut conn) = timeout(idle, request)
                    .await
                    .map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(idle))??;
                if head.status != 200 {
                    return Err(HttpFmp4ClientError::UnexpectedHttpStatus {
                        status: head.status,
                    });
                }
                let body = read_manifest(&mut conn, self.config.max_manifest_bytes, idle).await?;
                Ok((final_url, body))
            })
            .await
    }

    /// Blocking LL-HLS requests can be interrupted by a layer change. The protocol
    /// engine decides whether to retry the old target or select another playlist.
    pub async fn manifest(
        &mut self,
        url: &Url,
        blocking_timeout: Option<Duration>,
    ) -> HttpFmp4ClientResult<ManifestFetchOutcome> {
        self.manifest_with_interrupt(url, blocking_timeout, blocking_timeout.is_some())
            .await
    }

    /// Fetch a manifest or candidate rendition probe, optionally allowing a queued
    /// [`ClientControl::SelectLayer`] command to abort the in-flight HTTP request.
    pub async fn manifest_with_interrupt(
        &mut self,
        url: &Url,
        blocking_timeout: Option<Duration>,
        interruptible: bool,
    ) -> HttpFmp4ClientResult<ManifestFetchOutcome> {
        let headers = self.headers(self.config.manifest_accept);
        let idle = self.config.idle_timeout;
        let head_timeout = blocking_timeout.unwrap_or(idle).max(idle);
        let http = &self.http;
        let request = http.execute_with_tap(
            url,
            HttpMethod::Get,
            headers,
            Bytes::new(),
            self.tap.clone(),
        );
        let operation = async {
            let (final_url, head, mut conn) = timeout(head_timeout, request)
                .await
                .map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(head_timeout))??;
            if blocking_timeout.is_some() && matches!(head.status, 400 | 501) {
                return Ok(ManifestFetchOutcome::BlockingReloadRejected);
            }
            if head.status != 200 {
                return Err(HttpFmp4ClientError::UnexpectedHttpStatus {
                    status: head.status,
                });
            }
            let body = read_manifest(&mut conn, self.config.max_manifest_bytes, idle).await?;
            Ok(ManifestFetchOutcome::Ok { final_url, body })
        };
        match wait_with_delivery(
            operation,
            interruptible,
            &mut self.delivery,
            self.config.session,
            &mut self.controls,
            &mut self.state,
        )
        .await?
        {
            Wait::Done(result) => result,
            Wait::Stopped => Ok(ManifestFetchOutcome::Stopped),
            Wait::LayerSwitch => Ok(ManifestFetchOutcome::LayerSwitchInterrupted),
        }
    }

    /// A successful HTTP response commits progress only after the expected
    /// initialization or media evidence and a complete box boundary.
    pub async fn segment(
        &mut self,
        url: &Url,
        byte_range: Option<ByteSliceRange>,
        kind: SegmentKind,
        mut input: TrackInput<'_>,
    ) -> HttpFmp4ClientResult<SegmentStreamOutcome> {
        let init_before = input.demux.init_boxes_received();
        let fragments_before = input.demux.fragments_received();
        let samples_before = input.demux.media_samples_received();
        let idle = self.config.idle_timeout;
        let max_bytes = self.config.max_segment_bytes;
        let expected_range = if let Some(br) = byte_range {
            let len = usize::try_from(br.length).map_err(|_| {
                ClientUtilsError::HttpProtocol("BYTERANGE length exceeds addressable memory".into())
            })?;
            let start = usize::try_from(br.offset).map_err(|_| {
                ClientUtilsError::HttpProtocol("BYTERANGE offset exceeds addressable memory".into())
            })?;
            let end = start.checked_add(len).ok_or_else(|| {
                ClientUtilsError::HttpProtocol("BYTERANGE start+length overflow".into())
            })?;
            Some((start, end, len))
        } else {
            None
        };

        let mut headers = self.headers(self.config.segment_accept);
        if let Some(br) = byte_range {
            let end = br.offset.saturating_add(br.length.saturating_sub(1));
            headers.push(("Range".to_owned(), format!("bytes={}-{end}", br.offset)));
        }
        let request = self.http.execute_with_tap(
            url,
            HttpMethod::Get,
            headers,
            Bytes::new(),
            self.tap.clone(),
        );
        let Wait::Done(response) = wait_with_delivery(
            timeout(idle, request),
            false,
            &mut self.delivery,
            self.config.session,
            &mut self.controls,
            &mut self.state,
        )
        .await?
        else {
            return Ok(SegmentStreamOutcome::Stopped);
        };
        let (_, head, mut conn) =
            response.map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(idle))??;
        if head.status == 404 && kind == SegmentKind::Media {
            return Ok(SegmentStreamOutcome::Missing);
        }
        if !(head.status == 200 || (byte_range.is_some() && head.status == 206)) {
            return Err(HttpFmp4ClientError::UnexpectedHttpStatus {
                status: head.status,
            });
        }
        let mut raw_body_bytes = 0usize;
        if input.primary && *input.awaiting_video_keyframe && kind == SegmentKind::Media {
            self.delivery.require_video_keyframe();
        }
        loop {
            let Wait::Done(next) = wait_with_delivery(
                timeout(idle, conn.next_body_chunk()),
                false,
                &mut self.delivery,
                self.config.session,
                &mut self.controls,
                &mut self.state,
            )
            .await?
            else {
                return Ok(SegmentStreamOutcome::Stopped);
            };
            let Some(chunk) = next.map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(idle))?? else {
                break;
            };
            if chunk.is_empty() {
                continue;
            }
            if let Some(counter) = input.chunk_counter.as_deref_mut() {
                *counter = counter.saturating_add(1);
            }
            let prev_raw = raw_body_bytes;
            raw_body_bytes = raw_body_bytes.saturating_add(chunk.len());
            let max_allowed = match (head.status, expected_range) {
                (200, Some((_, end, _))) => max_bytes.max(end),
                _ => max_bytes,
            };
            if raw_body_bytes > max_allowed {
                return Err(ClientUtilsError::HttpProtocol(format!(
                    "HTTP segment response body exceeded max_bytes ({max_allowed})"
                ))
                .into());
            }

            let effective_slice: &[u8] = match (head.status, expected_range) {
                (200, Some((start, end, _))) => {
                    let chunk_start = prev_raw;
                    let chunk_end = raw_body_bytes;
                    if chunk_end <= start || chunk_start >= end {
                        continue;
                    }
                    let rel_start = start.saturating_sub(chunk_start);
                    let rel_end = end.min(chunk_end) - chunk_start;
                    &chunk[rel_start..rel_end]
                }
                _ => &chunk,
            };

            for piece in effective_slice.chunks(DEMUX_CHUNK_STEP_BYTES) {
                self.batch.clear();
                let previous_init = input.demux.init_boxes_received();
                input.push(piece, Instant::now(), &mut self.tap, &mut self.batch)?;
                if input.primary
                    && input.demux.init_boxes_received() > previous_init
                    && let Some(info) = input.demux.file_info()
                {
                    self.delivery.set_video_track(info.video_codec.is_some());
                    if *input.awaiting_video_keyframe {
                        self.delivery.require_video_keyframe();
                    }
                }
                if !self.batch.is_empty()
                    && !offer_frames_bounded(
                        &mut self.delivery,
                        &mut self.batch,
                        self.config.session,
                        &mut self.controls,
                        &mut self.state,
                    )
                    .await?
                {
                    return Ok(SegmentStreamOutcome::Stopped);
                }
            }
        }
        if let Some((start, end, expected_len)) = expected_range {
            if head.status == 206 && raw_body_bytes != expected_len {
                return Err(ClientUtilsError::HttpProtocol(format!(
                    "HTTP 206 Partial Content length {} did not match requested BYTERANGE {}",
                    raw_body_bytes, expected_len
                ))
                .into());
            }
            if head.status == 200 && raw_body_bytes < end {
                return Err(ClientUtilsError::HttpProtocol(format!(
                    "HTTP 200 body ({} B) shorter than requested BYTERANGE ({}..{})",
                    raw_body_bytes, start, end
                ))
                .into());
            }
        }

        if !input.demux.is_at_box_boundary() {
            return Err(HttpFmp4ClientError::Mp4Adapter(
                Mp4AdapterError::InvalidFragment(
                    "truncated ISO BMFF box at end of segment response".into(),
                ),
            ));
        }

        match kind {
            SegmentKind::Initialization if input.demux.init_boxes_received() <= init_before => {
                Err(Mp4AdapterError::InvalidFragment(
                    "empty or missing moov in initialization segment".into(),
                )
                .into())
            }
            SegmentKind::Media
                if input.demux.fragments_received() <= fragments_before
                    || input.demux.media_samples_received() <= samples_before =>
            {
                Ok(SegmentStreamOutcome::Missing)
            }
            _ => Ok(SegmentStreamOutcome::Completed),
        }
    }
}

enum Wait<O> {
    Done(O),
    LayerSwitch,
    Stopped,
}

async fn wait_with_delivery<O, S: FrameSink>(
    operation: impl Future<Output = O>,
    interruptible: bool,
    delivery: &mut DeliveryDriver<&mut S>,
    session: &SessionOptions,
    controls: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    state: &mut SegmentedControlState,
) -> ClientUtilsResult<Wait<O>> {
    tokio::pin!(operation);
    loop {
        if session.cancellation.is_cancelled() {
            return Err(ClientUtilsError::Cancelled);
        }
        if !drain_ready_controls(controls, state) {
            return Ok(Wait::Stopped);
        }
        if interruptible && state.has_pending_layer() {
            return Ok(Wait::LayerSwitch);
        }
        tokio::select! {
            _ = session.cancellation.cancelled() => return Err(ClientUtilsError::Cancelled),
            command = recv_control(controls) => {
                if let Some(command) = command { state.record_control(command); }
            }
            result = delivery.progress() => {
                if result? == DeliveryProgress::ConsumerClosed { return Ok(Wait::Stopped); }
            }
            output = &mut operation => return Ok(Wait::Done(output)),
        }
    }
}

async fn read_manifest<C: HttpClientConnection>(
    conn: &mut C,
    max_bytes: usize,
    idle_timeout: Duration,
) -> HttpFmp4ClientResult<Bytes> {
    let mut acc = BytesMut::new();
    loop {
        let next = timeout(idle_timeout, conn.next_body_chunk())
            .await
            .map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(idle_timeout))??;
        let Some(chunk) = next else {
            return Ok(acc.freeze());
        };
        if acc.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ClientUtilsError::HttpProtocol(format!(
                "HTTP response body exceeded max_bytes ({max_bytes})"
            ))
            .into());
        }
        acc.extend_from_slice(&chunk);
    }
}
