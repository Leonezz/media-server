//! Shared HTTP fetch, bounded chunked fMP4 demuxing, cooperative [`DeliveryDriver`] pumping,
//! and serialized [`ClientControl`] mailbox for segmented pull clients (`hls-client`, `dash-client`)
//! as well as continuous `httpfmp4-client` streams.

use std::{future::Future, pin::Pin, task::Poll};

use client_utils::{
    errors::{ClientUtilsError, ClientUtilsResult},
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SequencedMediaFrame,
        SessionOptions, settle_delivery,
    },
};
use mp4_adapter::demux::Mp4FileInfo;
use tokio::sync::mpsc::{self, error::TryRecvError};
use yams_diagnostics::{Diagnostic, FailureCount, log_failure};

mod driver;
mod source;
mod track;
pub use driver::{
    ManifestFetchOutcome, SegmentKind, SegmentStreamOutcome, SegmentedConfig, SegmentedDriver,
};
pub use source::{
    ResourceBody, ResourceKind, ResourceRequest, ResourceResponse, SegmentPurpose, SegmentSource,
};
pub use track::{
    AccessPointProbe, MediaProgress, MpegTsVideoTail, SegmentContinuation, TrackInput,
    TrackResponse,
};

/// Combine selected tracks and their diagnostic facts. The correction belongs
/// to the selected audio source. Track rejections concern both inputs.
pub fn combined_file_info(
    primary: Option<&Mp4FileInfo>,
    external: Option<&Mp4FileInfo>,
) -> Option<Mp4FileInfo> {
    let (Some(primary), Some(external)) = (primary, external) else {
        return primary.or(external).cloned();
    };
    let mut merged = primary.clone();
    if merged.audio_codec.is_none() {
        merged.audio_codec = external.audio_codec;
        merged.audio_track_id = external.audio_track_id;
        merged.sample_rate = external.sample_rate;
        merged.channels = external.channels;
        merged.last_ac3_correction = external.last_ac3_correction;
    }
    if merged.video_codec.is_none() {
        merged.video_codec = external.video_codec;
        merged.video_track_id = external.video_track_id;
        merged.width = external.width;
        merged.height = external.height;
    }
    merged.is_fragmented |= external.is_fragmented;
    if let Some(other) = &external.skipped_tracks {
        if let Some(first) = &mut merged.skipped_tracks {
            let skipped = std::sync::Arc::make_mut(first);
            skipped.count = skipped.count.saturating_add(other.count);
        } else {
            merged.skipped_tracks = Some(other.clone());
        }
    }
    merged
        .skipped_track_details
        .extend_from_slice(&external.skipped_track_details);
    merged
        .skipped_essential_groups
        .extend_from_slice(&external.skipped_essential_groups);
    Some(merged)
}

/// Failures of optional layer changes that the owner has decided to absorb.
/// Never pass a candidate URL, representation ID or layer preference here.
#[derive(Default)]
pub struct LayerFailures(FailureCount);

impl LayerFailures {
    pub fn record<E: std::error::Error + Diagnostic + 'static>(
        &mut self,
        stage: &'static str,
        error: &E,
    ) {
        if let Some(count) = self.0.record() {
            log_failure!(
                WARN,
                "segmented.layer_fallback",
                error,
                error.diagnostic_or("segmented.candidate"),
                "layer change failed, retaining current playback",
                stage = stage,
                count = count
            );
        }
    }
}

/// Maximum byte slice fed into [`crate::engine::HttpFmp4DemuxEngine`] in one synchronous step.
pub const DEMUX_CHUNK_STEP_BYTES: usize = 16 * 1024;

/// Maximum decoded [`SequencedMediaFrame`]s offered to [`DeliveryDriver`] before pumping the sink
/// and cooperatively yielding to consumer tasks.
pub const DELIVERY_BATCH_FRAMES: usize = 8;

/// Validate manifest-provided delays before committing a reload plan. Keep
/// timeouts representable on platforms using signed nanosecond clocks.
pub fn reload_duration(seconds: f64) -> Option<std::time::Duration> {
    let delay = std::time::Duration::try_from_secs_f64(seconds).ok()?;
    i64::try_from(delay.as_nanos()).ok()?;
    Some(delay)
}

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
fn drain_ready_controls(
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

/// A demux step may have completed several records before reporting an error.
/// Offer that prefix even if the malformed record shared the same HTTP read.
pub(crate) async fn offer_decoded_prefix<S: FrameSink>(
    decoded: crate::errors::HttpFmp4ClientResult<()>,
    delivery: &mut DeliveryDriver<&mut S>,
    frames: &mut Vec<SequencedMediaFrame>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ctrl_state: &mut SegmentedControlState,
) -> crate::errors::HttpFmp4ClientResult<bool> {
    let offered = if frames.is_empty() {
        Ok(true)
    } else {
        offer_frames_bounded(delivery, frames, session, control_rx, ctrl_state).await
    };
    settle_delivery("fmp4.prefix", decoded, offered)
}

/// Offer `frames` to `delivery` in bounded batches of [`DELIVERY_BATCH_FRAMES`], actively pumping
/// ready items into the underlying [`FrameSink`] and yielding cooperatively while the consumer
/// makes progress so large GOP segments (e.g. 4s 60fps = 240 frames) never falsely overflow
/// [`media_core::delivery::LiveBacklog`].
///
/// Returns `Ok(false)` when cooperatively stopped via `ClientControl::Stop` or `ConsumerClosed`,
/// or `Err(ClientUtilsError::Cancelled)` when `session.cancellation` fires.
pub async fn offer_frames_bounded<S: FrameSink>(
    delivery: &mut DeliveryDriver<&mut S>,
    frames: &mut Vec<SequencedMediaFrame>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ctrl_state: &mut SegmentedControlState,
) -> ClientUtilsResult<bool> {
    if session.cancellation.is_cancelled() {
        frames.clear();
        return Err(ClientUtilsError::Cancelled);
    }
    if !drain_ready_controls(control_rx, ctrl_state) {
        frames.clear();
        return Ok(false);
    }

    let mut batch_count = 0usize;
    for item in frames.drain(..) {
        while !delivery.can_accept(&item) {
            tokio::select! {
                _ = session.cancellation.cancelled() => return Err(ClientUtilsError::Cancelled),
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
        if session.cancellation.is_cancelled() {
            return Err(ClientUtilsError::Cancelled);
        }
        if !drain_ready_controls(control_rx, ctrl_state) {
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
    if ctrl_state.is_stopped() || delivery.is_terminated() {
        return Ok(false);
    }
    if session.cancellation.is_cancelled() {
        return Err(ClientUtilsError::Cancelled);
    }
    if !drain_ready_controls(control_rx, ctrl_state) {
        return Ok(false);
    }
    let drain = delivery.drain(false);
    tokio::pin!(drain);
    loop {
        tokio::select! {
            _ = session.cancellation.cancelled() => return Err(ClientUtilsError::Cancelled),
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

#[cfg(test)]
mod tests {
    use client_utils::errors::ClientUtilsError;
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

    #[tokio::test]
    async fn malformed_box_precedes_a_failed_prefix_flush() {
        use crate::errors::HttpFmp4ClientError;
        use mp4_adapter::errors::Mp4AdapterError;
        let session = SessionOptions::ordered();
        let mut sink = Box::pin(futures::sink::unfold(
            (),
            |(), _: SequencedMediaFrame| async {
                Err::<(), _>(ClientUtilsError::Io(std::io::Error::other("sink")))
            },
        ));
        let mut delivery = DeliveryDriver::new(&mut sink, session.delivery, false).unwrap();
        let mut frames = build_240_frame_4s_60fps_batch();
        frames.truncate(1);
        let mut state = SegmentedControlState::default();
        let result = offer_decoded_prefix(
            Err(Mp4AdapterError::InvalidFragment("bad box".into()).into()),
            &mut delivery,
            &mut frames,
            &session,
            &mut None,
            &mut state,
        )
        .await;
        assert!(matches!(
            result,
            Err(HttpFmp4ClientError::Mp4Adapter(
                Mp4AdapterError::InvalidFragment(_)
            ))
        ));
        assert_eq!(delivery.submitted(), 1);
        assert!(delivery.is_terminated());
        assert!(
            !drain_delivery_interruptible(&mut delivery, &session, &mut None, &mut state)
                .await
                .unwrap()
        );
    }

    const SPS: &[u8] = &[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ];
    const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
    const NON_IDR: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];

    pub(super) fn build_240_frame_4s_60fps_batch() -> Vec<SequencedMediaFrame> {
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

    #[tokio::test]
    async fn hard_cancellation_returns_err_cancelled_while_stop_control_returns_ok_false() {
        let (mut sink, _stalled_rx) = frame_channel(1);
        let session = SessionOptions::ordered();
        session.cancellation.cancel();

        let mut delivery = DeliveryDriver::new(&mut sink, session.delivery, true).unwrap();
        let mut batch = build_240_frame_4s_60fps_batch();
        let mut ctrl_state = SegmentedControlState::default();
        let mut none_ctrl: Option<&mut mpsc::Receiver<ClientControl>> = None;

        let err = offer_frames_bounded(
            &mut delivery,
            &mut batch,
            &session,
            &mut none_ctrl,
            &mut ctrl_state,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ClientUtilsError::Cancelled));

        let drain_err =
            drain_delivery_interruptible(&mut delivery, &session, &mut none_ctrl, &mut ctrl_state)
                .await
                .unwrap_err();
        assert!(matches!(drain_err, ClientUtilsError::Cancelled));

        let coop_session = SessionOptions::ordered();
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(2);
        ctrl_tx.send(ClientControl::Stop).await.unwrap();
        let mut some_ctrl = Some(&mut ctrl_rx);
        let mut coop_state = SegmentedControlState::default();
        let mut coop_batch = build_240_frame_4s_60fps_batch();
        assert!(
            !offer_frames_bounded(
                &mut delivery,
                &mut coop_batch,
                &coop_session,
                &mut some_ctrl,
                &mut coop_state,
            )
            .await
            .unwrap()
        );
    }
}
