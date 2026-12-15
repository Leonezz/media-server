//! Shared HTTP fetch, bounded chunked fMP4 demuxing, cooperative [`DeliveryDriver`] pumping,
//! and serialized [`ClientControl`] mailbox for segmented pull clients (`hls-client`, `dash-client`)
//! as well as continuous `httpfmp4-client` streams.

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::Poll,
    time::{Duration, Instant},
};

use tokio::{
    sync::mpsc::{self, error::TryRecvError},
    time::timeout,
};
use tokio_util::bytes::{Bytes, BytesMut};
use url::Url;

use client_utils::{
    errors::{ClientUtilsError, ClientUtilsResult},
    http::{HttpClient, HttpClientBackend, HttpClientConnection, HttpMethod},
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SequencedMediaFrame,
        SessionOptions,
    },
    tap::WireTap,
};
use mp4_adapter::errors::Mp4AdapterError;

use crate::errors::{HttpFmp4ClientError, HttpFmp4ClientResult};

/// Maximum byte slice fed into [`crate::engine::HttpFmp4DemuxEngine`] in one synchronous step.
pub const DEMUX_CHUNK_STEP_BYTES: usize = 16 * 1024;

/// Maximum decoded [`SequencedMediaFrame`]s offered to [`DeliveryDriver`] before pumping the sink
/// and cooperatively yielding to consumer tasks.
pub const DELIVERY_BATCH_FRAMES: usize = 8;

/// Protocol-neutral byte range (`Range: bytes=offset-(offset+length-1)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSliceRange {
    pub offset: u64,
    pub length: u64,
}

/// Serialized control mailbox ensuring `ClientControl::SelectLayer` observed during an in-flight
/// HTTP read or sink wait is applied at a single deterministic transition point in the pull loop.
#[derive(Debug, Default)]
pub struct SegmentedControlState {
    pending_layer: Option<Option<String>>,
    stopped: bool,
}

impl SegmentedControlState {
    #[inline]
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    #[inline]
    pub fn has_pending_layer(&self) -> bool {
        self.pending_layer.is_some()
    }

    #[inline]
    pub fn record_control(&mut self, cmd: ClientControl) {
        match cmd {
            ClientControl::Stop => {
                self.stopped = true;
            }
            ClientControl::SelectLayer(layer) => {
                let normalized = (!layer.is_empty()).then_some(layer);
                self.pending_layer = Some(normalized);
            }
            _ => {}
        }
    }

    #[inline]
    pub fn take_pending_layer(&mut self) -> Option<Option<String>> {
        self.pending_layer.take()
    }
}

pub async fn recv_control(
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
) -> Option<ClientControl> {
    match control_rx.as_deref_mut() {
        Some(rx) => match rx.recv().await {
            Some(cmd) => Some(cmd),
            None => {
                *control_rx = None;
                std::future::pending().await
            }
        },
        None => std::future::pending().await,
    }
}

/// Drain any immediately queued [`ClientControl`] messages without blocking.
/// Returns `false` if [`ClientControl::Stop`] was received.
pub fn drain_ready_controls(
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ctrl_state: &mut SegmentedControlState,
) -> bool {
    if ctrl_state.is_stopped() {
        return false;
    }
    let mut disconnected = false;
    if let Some(rx) = control_rx.as_deref_mut() {
        loop {
            match rx.try_recv() {
                Ok(cmd) => {
                    ctrl_state.record_control(cmd);
                    if ctrl_state.is_stopped() {
                        return false;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
    }
    if disconnected {
        *control_rx = None;
    }
    !ctrl_state.is_stopped()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NonBlockingPump {
    Idle,
    Blocked,
    ConsumerClosed,
}

async fn pump_delivery_nonblocking<S: FrameSink>(
    delivery: &mut DeliveryDriver<&mut S>,
) -> ClientUtilsResult<NonBlockingPump> {
    while !delivery.is_idle() {
        let step = {
            let mut prog = Box::pin(delivery.progress());
            std::future::poll_fn(|cx| Poll::Ready(Pin::as_mut(&mut prog).poll(cx))).await
        };
        match step {
            Poll::Ready(Ok(DeliveryProgress::ConsumerClosed)) => {
                return Ok(NonBlockingPump::ConsumerClosed);
            }
            Poll::Ready(Ok(DeliveryProgress::Advanced | DeliveryProgress::RequestKeyframe)) => {}
            Poll::Ready(Err(err)) => return Err(err),
            Poll::Pending => return Ok(NonBlockingPump::Blocked),
        }
    }
    Ok(NonBlockingPump::Idle)
}

/// Offer `frames` to `delivery` in bounded batches of [`DELIVERY_BATCH_FRAMES`], actively pumping
/// ready items into the underlying [`FrameSink`] and yielding cooperatively while the consumer
/// makes progress so large GOP segments (e.g. 4s 60fps = 240 frames) never falsely overflow
/// [`media_core::delivery::LiveBacklog`].
///
/// Returns `Ok(false)` when stopped via cancellation, `ClientControl::Stop`, or `ConsumerClosed`.
pub async fn offer_frames_bounded<S: FrameSink>(
    delivery: &mut DeliveryDriver<&mut S>,
    frames: &mut Vec<SequencedMediaFrame>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ctrl_state: &mut SegmentedControlState,
) -> ClientUtilsResult<bool> {
    if session.cancellation.is_cancelled() || !drain_ready_controls(control_rx, ctrl_state) {
        frames.clear();
        return Ok(false);
    }

    let mut batch_count = 0usize;
    for item in frames.drain(..) {
        while !delivery.can_accept(&item) {
            tokio::select! {
                _ = session.cancellation.cancelled() => return Ok(false),
                command = recv_control(control_rx) => {
                    if let Some(cmd) = command {
                        ctrl_state.record_control(cmd);
                        if ctrl_state.is_stopped() {
                            return Ok(false);
                        }
                    }
                }
                result = delivery.progress() => {
                    if result? == DeliveryProgress::ConsumerClosed {
                        return Ok(false);
                    }
                }
            }
        }
        delivery.offer(item)?;
        batch_count += 1;

        if batch_count >= DELIVERY_BATCH_FRAMES {
            batch_count = 0;
            if !pump_and_yield_delivery(delivery, session, control_rx, ctrl_state).await? {
                return Ok(false);
            }
        }
    }

    if !delivery.is_idle() {
        return pump_and_yield_delivery(delivery, session, control_rx, ctrl_state).await;
    }

    Ok(true)
}

async fn pump_and_yield_delivery<S: FrameSink>(
    delivery: &mut DeliveryDriver<&mut S>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ctrl_state: &mut SegmentedControlState,
) -> ClientUtilsResult<bool> {
    match pump_delivery_nonblocking(delivery).await? {
        NonBlockingPump::ConsumerClosed => return Ok(false),
        NonBlockingPump::Idle => return Ok(true),
        NonBlockingPump::Blocked => {}
    }

    let mut stalled_yields = 0u8;
    loop {
        let before_submitted = delivery.submitted();
        tokio::task::yield_now().await;
        if session.cancellation.is_cancelled() || !drain_ready_controls(control_rx, ctrl_state) {
            return Ok(false);
        }
        match pump_delivery_nonblocking(delivery).await? {
            NonBlockingPump::ConsumerClosed => return Ok(false),
            NonBlockingPump::Idle => return Ok(true),
            NonBlockingPump::Blocked => {
                if delivery.submitted() > before_submitted {
                    stalled_yields = 0;
                } else {
                    stalled_yields += 1;
                    if stalled_yields >= 2 {
                        return Ok(true);
                    }
                }
            }
        }
    }
}

/// Drain all queued frames in `delivery` before EOF or before returning an `Ordered` truncation error.
pub async fn drain_delivery_interruptible<S: FrameSink>(
    delivery: &mut DeliveryDriver<&mut S>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ctrl_state: &mut SegmentedControlState,
) -> ClientUtilsResult<bool> {
    if session.cancellation.is_cancelled() || !drain_ready_controls(control_rx, ctrl_state) {
        return Ok(false);
    }
    let drain = delivery.drain(false);
    tokio::pin!(drain);
    loop {
        tokio::select! {
            _ = session.cancellation.cancelled() => return Ok(false),
            command = recv_control(control_rx) => {
                if let Some(cmd) = command {
                    ctrl_state.record_control(cmd);
                    if ctrl_state.is_stopped() {
                        return Ok(false);
                    }
                }
            }
            result = &mut drain => {
                result?;
                return Ok(true);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadWaitOutcome {
    Elapsed,
    LayerSwitchPending,
    Stopped,
}

/// Sleep for `delay` before a manifest/playlist reload while driving `delivery.progress()`,
/// cancellation, and [`ClientControl`] commands (`SelectLayer` interrupts the wait immediately).
pub async fn wait_reload_interruptible<S: FrameSink>(
    delay: Duration,
    delivery: &mut DeliveryDriver<&mut S>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ctrl_state: &mut SegmentedControlState,
) -> ClientUtilsResult<ReloadWaitOutcome> {
    if session.cancellation.is_cancelled() || !drain_ready_controls(control_rx, ctrl_state) {
        return Ok(ReloadWaitOutcome::Stopped);
    }
    if ctrl_state.has_pending_layer() {
        return Ok(ReloadWaitOutcome::LayerSwitchPending);
    }
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = session.cancellation.cancelled() => return Ok(ReloadWaitOutcome::Stopped),
            command = recv_control(control_rx) => {
                if let Some(cmd) = command {
                    ctrl_state.record_control(cmd);
                    if ctrl_state.is_stopped() {
                        return Ok(ReloadWaitOutcome::Stopped);
                    }
                    if ctrl_state.has_pending_layer() {
                        return Ok(ReloadWaitOutcome::LayerSwitchPending);
                    }
                }
            }
            result = delivery.progress() => {
                if result? == DeliveryProgress::ConsumerClosed {
                    return Ok(ReloadWaitOutcome::Stopped);
                }
            }
            _ = &mut sleep => return Ok(ReloadWaitOutcome::Elapsed),
        }
    }
}

pub struct ManifestFetchRequest<'a> {
    pub url: &'a Url,
    pub extra_headers: &'a [(String, String)],
    pub accept: &'a str,
    pub max_bytes: usize,
    pub head_timeout: Duration,
    pub chunk_idle_timeout: Duration,
    pub is_blocking_reload: bool,
}

pub enum ManifestFetchOutcome {
    Ok { final_url: Url, body: Bytes },
    NotFound,
    BlockingReloadRejected,
    LayerSwitchInterrupted,
    Stopped,
}

/// Fetch a playlist or MPD document with per-chunk idle timeouts while servicing sink progress,
/// cancellation, and [`ClientControl`] messages.
pub async fn fetch_manifest_bytes<B: HttpClientBackend, T: WireTap, S: FrameSink>(
    http_client: &HttpClient<B>,
    req: ManifestFetchRequest<'_>,
    shared_tap: &mut Arc<Mutex<T>>,
    delivery: &mut DeliveryDriver<&mut S>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ctrl_state: &mut SegmentedControlState,
) -> HttpFmp4ClientResult<ManifestFetchOutcome> {
    if session.cancellation.is_cancelled() || !drain_ready_controls(control_rx, ctrl_state) {
        return Ok(ManifestFetchOutcome::Stopped);
    }
    if req.is_blocking_reload && ctrl_state.has_pending_layer() {
        return Ok(ManifestFetchOutcome::LayerSwitchInterrupted);
    }

    let mut headers = Vec::with_capacity(req.extra_headers.len() + 1);
    headers.push(("Accept".to_owned(), req.accept.to_owned()));
    headers.extend(req.extra_headers.iter().cloned());

    let head_fut = timeout(
        req.head_timeout,
        http_client.execute_with_tap(
            req.url,
            HttpMethod::Get,
            headers,
            Bytes::new(),
            shared_tap.clone(),
        ),
    );
    tokio::pin!(head_fut);
    let (final_url, head, mut conn) = loop {
        tokio::select! {
            _ = session.cancellation.cancelled() => return Ok(ManifestFetchOutcome::Stopped),
            command = recv_control(control_rx) => {
                if let Some(cmd) = command {
                    ctrl_state.record_control(cmd);
                    if ctrl_state.is_stopped() {
                        return Ok(ManifestFetchOutcome::Stopped);
                    }
                    if req.is_blocking_reload && ctrl_state.has_pending_layer() {
                        return Ok(ManifestFetchOutcome::LayerSwitchInterrupted);
                    }
                }
            }
            result = delivery.progress() => {
                if result? == DeliveryProgress::ConsumerClosed {
                    return Ok(ManifestFetchOutcome::Stopped);
                }
            }
            res = &mut head_fut => {
                break res.map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(req.head_timeout))??;
            }
        }
    };

    if head.status == 404 {
        return Ok(ManifestFetchOutcome::NotFound);
    }
    if req.is_blocking_reload && matches!(head.status, 400 | 501) {
        return Ok(ManifestFetchOutcome::BlockingReloadRejected);
    }
    if head.status != 200 {
        return Err(HttpFmp4ClientError::UnexpectedHttpStatus {
            status: head.status,
        });
    }

    let mut acc = BytesMut::new();
    loop {
        let next_chunk = {
            let chunk_fut = timeout(req.chunk_idle_timeout, conn.next_body_chunk());
            tokio::pin!(chunk_fut);
            loop {
                tokio::select! {
                    _ = session.cancellation.cancelled() => return Ok(ManifestFetchOutcome::Stopped),
                    command = recv_control(control_rx) => {
                        if let Some(cmd) = command {
                            ctrl_state.record_control(cmd);
                            if ctrl_state.is_stopped() {
                                return Ok(ManifestFetchOutcome::Stopped);
                            }
                            if req.is_blocking_reload && ctrl_state.has_pending_layer() {
                                return Ok(ManifestFetchOutcome::LayerSwitchInterrupted);
                            }
                        }
                    }
                    result = delivery.progress() => {
                        if result? == DeliveryProgress::ConsumerClosed {
                            return Ok(ManifestFetchOutcome::Stopped);
                        }
                    }
                    res = &mut chunk_fut => {
                        break res.map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(req.chunk_idle_timeout))??;
                    }
                }
            }
        };
        let Some(chunk) = next_chunk else {
            break;
        };
        if acc.len().saturating_add(chunk.len()) > req.max_bytes {
            return Err(ClientUtilsError::HttpProtocol(format!(
                "HTTP manifest response body exceeded max_bytes ({})",
                req.max_bytes
            ))
            .into());
        }
        acc.extend_from_slice(&chunk);
    }

    Ok(ManifestFetchOutcome::Ok {
        final_url,
        body: acc.freeze(),
    })
}

/// Collect a response body during initial `SessionOptions::setup` with per-chunk `idle_timeout`.
pub async fn collect_setup_body<C: HttpClientConnection>(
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

pub struct SegmentFetchRequest<'a> {
    pub url: &'a Url,
    pub extra_headers: &'a [(String, String)],
    pub accept: &'a str,
    pub byte_range: Option<ByteSliceRange>,
    pub max_bytes: usize,
    pub idle_timeout: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentStreamOutcome {
    Completed { bytes_fetched: usize },
    NotFound,
    Stopped,
}

/// Stream an fMP4 initialization segment, full segment, LL-HLS partial segment, or LL-DASH CTE
/// chunked segment directly from `conn.next_body_chunk()`, demuxing in bounded [`DEMUX_CHUNK_STEP_BYTES`]
/// slices and pumping decoded frames in [`DELIVERY_BATCH_FRAMES`] batches without buffering the
/// entire segment in memory.
#[allow(clippy::too_many_arguments)]
pub async fn stream_fmp4_segment<B, T, S, C, FChunk, FDemux, FBox>(
    http_client: &HttpClient<B>,
    req: SegmentFetchRequest<'_>,
    shared_tap: &mut Arc<Mutex<T>>,
    batch: &mut Vec<SequencedMediaFrame>,
    delivery: &mut DeliveryDriver<&mut S>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ctrl_state: &mut SegmentedControlState,
    ctx: &mut C,
    mut on_network_chunk: FChunk,
    mut demux_slice: FDemux,
    is_at_box_boundary: FBox,
) -> HttpFmp4ClientResult<SegmentStreamOutcome>
where
    B: HttpClientBackend,
    T: WireTap,
    S: FrameSink,
    FChunk: FnMut(&mut C),
    FDemux: FnMut(
        &mut C,
        &[u8],
        Instant,
        &mut Arc<Mutex<T>>,
        &mut Vec<SequencedMediaFrame>,
    ) -> HttpFmp4ClientResult<bool>,
    FBox: FnOnce(&C) -> bool,
{
    if session.cancellation.is_cancelled() || !drain_ready_controls(control_rx, ctrl_state) {
        return Ok(SegmentStreamOutcome::Stopped);
    }

    let expected_range = if let Some(br) = req.byte_range {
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

    let mut headers = Vec::with_capacity(req.extra_headers.len() + 2);
    headers.push(("Accept".to_owned(), req.accept.to_owned()));
    if let Some(br) = req.byte_range {
        let end = br.offset.saturating_add(br.length.saturating_sub(1));
        headers.push(("Range".to_owned(), format!("bytes={}-{end}", br.offset)));
    }
    headers.extend(req.extra_headers.iter().cloned());

    let head_fut = timeout(
        req.idle_timeout,
        http_client.execute_with_tap(
            req.url,
            HttpMethod::Get,
            headers,
            Bytes::new(),
            shared_tap.clone(),
        ),
    );
    tokio::pin!(head_fut);
    let (_final_url, head, mut conn) = loop {
        tokio::select! {
            _ = session.cancellation.cancelled() => return Ok(SegmentStreamOutcome::Stopped),
            command = recv_control(control_rx) => {
                if let Some(cmd) = command {
                    ctrl_state.record_control(cmd);
                    if ctrl_state.is_stopped() {
                        return Ok(SegmentStreamOutcome::Stopped);
                    }
                }
            }
            result = delivery.progress() => {
                if result? == DeliveryProgress::ConsumerClosed {
                    return Ok(SegmentStreamOutcome::Stopped);
                }
            }
            res = &mut head_fut => {
                break res.map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(req.idle_timeout))??;
            }
        }
    };

    if head.status == 404 {
        return Ok(SegmentStreamOutcome::NotFound);
    }
    let status_ok = head.status == 200 || (req.byte_range.is_some() && head.status == 206);
    if !status_ok {
        return Err(HttpFmp4ClientError::UnexpectedHttpStatus {
            status: head.status,
        });
    }

    let mut raw_body_bytes = 0usize;
    let mut demuxed_bytes = 0usize;
    let mut video_announced = false;

    loop {
        let next_chunk = {
            let chunk_fut = timeout(req.idle_timeout, conn.next_body_chunk());
            tokio::pin!(chunk_fut);
            loop {
                tokio::select! {
                    _ = session.cancellation.cancelled() => return Ok(SegmentStreamOutcome::Stopped),
                    command = recv_control(control_rx) => {
                        if let Some(cmd) = command {
                            ctrl_state.record_control(cmd);
                            if ctrl_state.is_stopped() {
                                return Ok(SegmentStreamOutcome::Stopped);
                            }
                        }
                    }
                    result = delivery.progress() => {
                        if result? == DeliveryProgress::ConsumerClosed {
                            return Ok(SegmentStreamOutcome::Stopped);
                        }
                    }
                    res = &mut chunk_fut => {
                        break res.map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(req.idle_timeout))??;
                    }
                }
            }
        };

        let Some(chunk) = next_chunk else {
            break;
        };
        if chunk.is_empty() {
            continue;
        }
        on_network_chunk(ctx);

        let prev_raw = raw_body_bytes;
        raw_body_bytes = raw_body_bytes.saturating_add(chunk.len());
        let max_allowed = match (head.status, expected_range) {
            (200, Some((_, end, _))) => req.max_bytes.max(end),
            _ => req.max_bytes,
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
            batch.clear();
            let has_video = demux_slice(ctx, piece, Instant::now(), shared_tap, batch)?;
            demuxed_bytes = demuxed_bytes.saturating_add(piece.len());
            if !video_announced && has_video {
                delivery.set_video_track(true);
                video_announced = true;
            }
            if !batch.is_empty()
                && !offer_frames_bounded(delivery, batch, session, control_rx, ctrl_state).await?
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

    if !is_at_box_boundary(ctx) {
        return Err(HttpFmp4ClientError::Mp4Adapter(
            Mp4AdapterError::InvalidFragment(
                "truncated ISO BMFF box at end of segment response".into(),
            ),
        ));
    }

    Ok(SegmentStreamOutcome::Completed {
        bytes_fetched: demuxed_bytes,
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
    };
    use codec_h264::{
        avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use futures::StreamExt;
    use tokio_util::bytes::Bytes;
    use wire_codec::WireDecode;

    use client_utils::sink::{DeliveryDriver, SequencedMediaFrame, SessionOptions, frame_channel};
    use media_core::{
        MediaFrame,
        delivery::{DeliveryError, DeliveryPolicy, QueueLimits},
    };

    use super::*;

    const SPS: &[u8] = &[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ];
    const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
    const NON_IDR: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];

    fn build_240_frame_4s_60fps_batch() -> Vec<SequencedMediaFrame> {
        let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
        let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
        let avcc = AvcDecoderConfigurationRecord::try_from((
            &Sps::try_from(&sps).unwrap(),
            &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
        ))
        .unwrap();
        let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();
        let pframe = NalUnit::decode_exact(Bytes::from_static(NON_IDR)).unwrap();

        let now = Instant::now();
        let mut out = Vec::with_capacity(241);
        out.push(SequencedMediaFrame {
            frame_seq: 0,
            received_at: now,
            frame: MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(avcc)),
                layer_id: None,
            },
        });
        for idx in 0..240u64 {
            let is_key = idx == 0;
            out.push(SequencedMediaFrame {
                frame_seq: idx + 1,
                received_at: now,
                frame: MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        if is_key {
                            FrameType::KeyFrame
                        } else {
                            FrameType::CodedFrames
                        },
                        MediaFrameTimestamp::with_timestamp_nano(idx * 16_666_667),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![if is_key { idr.clone() } else { pframe.clone() }],
                    },
                },
            });
        }
        out
    }

    #[tokio::test]
    async fn fast_async_sink_delivers_all_240_frames_of_4s_60fps_segment_under_default_live_policy()
    {
        // Channel capacity (16) is far smaller than the 240-frame GOP and default Live limit (180).
        let (mut sink, mut rx) = frame_channel(16);
        let consumer = tokio::spawn(async move {
            let mut video_frames = 0usize;
            while let Some(item) = rx.next().await {
                if matches!(item.frame, MediaFrame::Video { .. }) {
                    video_frames += 1;
                }
            }
            video_frames
        });

        let session = SessionOptions::default(); // DeliveryPolicy::Live (limit = 180)
        let mut batch = build_240_frame_4s_60fps_batch();
        let mut ctrl_state = SegmentedControlState::default();
        let mut none_ctrl: Option<&mut mpsc::Receiver<ClientControl>> = None;
        {
            let mut delivery = DeliveryDriver::new(&mut sink, session.delivery, true).unwrap();
            assert!(
                offer_frames_bounded(
                    &mut delivery,
                    &mut batch,
                    &session,
                    &mut none_ctrl,
                    &mut ctrl_state,
                )
                .await
                .unwrap()
            );
            assert!(
                drain_delivery_interruptible(
                    &mut delivery,
                    &session,
                    &mut none_ctrl,
                    &mut ctrl_state,
                )
                .await
                .unwrap()
            );
        }
        drop(sink);

        let delivered_video = consumer.await.unwrap();
        assert_eq!(delivered_video, 240);
    }

    #[tokio::test]
    async fn genuinely_stalled_slow_sink_triggers_live_recovery_and_timeout_without_deadlock() {
        let (mut sink, _stalled_rx) = frame_channel(1);
        let session = SessionOptions {
            delivery: DeliveryPolicy::Live {
                limits: QueueLimits::new(16, 1024 * 1024, Duration::from_millis(50)).unwrap(),
                recovery_timeout: Duration::from_millis(35),
            },
            ..Default::default()
        };
        let mut delivery = DeliveryDriver::new(&mut sink, session.delivery, true).unwrap();
        let mut batch = build_240_frame_4s_60fps_batch();
        let mut ctrl_state = SegmentedControlState::default();
        let mut none_ctrl: Option<&mut mpsc::Receiver<ClientControl>> = None;

        // Offering 240 frames to a permanently stalled sink under Live must NOT deadlock; it crops
        // via LiveBacklog recovery and then times out cleanly on drain/recovery expiry.
        let offer_res = tokio::time::timeout(
            Duration::from_secs(1),
            offer_frames_bounded(
                &mut delivery,
                &mut batch,
                &session,
                &mut none_ctrl,
                &mut ctrl_state,
            ),
        )
        .await
        .expect("offer_frames_bounded must not deadlock on stalled Live sink");

        let final_res = match offer_res {
            Ok(_) => {
                tokio::time::sleep(Duration::from_millis(45)).await;
                drain_delivery_interruptible(
                    &mut delivery,
                    &session,
                    &mut none_ctrl,
                    &mut ctrl_state,
                )
                .await
            }
            Err(err) => Err(err),
        };
        assert!(
            matches!(
                final_res,
                Err(ClientUtilsError::DeliveryTimeout)
                    | Err(ClientUtilsError::Delivery(DeliveryError::RecoveryTimeout))
            ),
            "expected Live recovery/delivery timeout on stalled sink, got {final_res:?}"
        );
    }
}
