//! A single delivery owner for serial resources and concurrent live audio/video.

use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{sync::mpsc, time::timeout};
use tokio_util::bytes::{Bytes, BytesMut};
use url::Url;

use client_utils::{
    errors::{ClientUtilsError, ClientUtilsResult, HttpProtocolError},
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SequencedMediaFrame,
        SessionOptions, settle_delivery,
    },
    tap::{HttpResponseLane, ManifestKind, TapSequencer, WireTap},
};
use mp4_adapter::errors::Mp4AdapterError;

use super::{
    ByteSliceRange, DEMUX_CHUNK_STEP_BYTES, ResourceBody, ResourceKind, ResourceRequest,
    ResourceResponse, SegmentContinuation, SegmentSource, SegmentedControlState, TrackInput,
    TrackResponse, drain_delivery_interruptible, drain_ready_controls, offer_decoded_prefix,
    recv_control,
};
use crate::{
    engine::{DemuxStep, MpegTsBoundary},
    errors::{HttpFmp4ClientError, HttpFmp4ClientResult},
};

mod paired;

pub struct SegmentedConfig<'a> {
    pub session: &'a SessionOptions,
    pub extra_headers: &'a [(String, String)],
    pub manifest: ManifestKind,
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
    /// LL-HLS media part. Its HTTP response may end within a video PES.
    Part,
    Subtitle,
}

#[derive(Debug)]
pub enum SegmentStreamOutcome {
    Completed,
    Missing,
    /// The demuxer has consumed transport packets, but the response provided
    /// neither samples nor valid continuation state. Do not replay this body.
    ConsumedWithoutMedia,
    /// Only a failed response has a cause. Superseded, missing or dependent
    /// probes need no warning. The owner must restore playback before reporting.
    ProbeRejected(Option<HttpFmp4ClientError>),
    Stopped,
}

pub struct SegmentedDriver<'a, 'ctrl, R: SegmentSource<T>, T: WireTap, S: FrameSink> {
    config: SegmentedConfig<'a>,
    source: R,
    tap: Arc<Mutex<T>>,
    batch: Vec<SequencedMediaFrame>,
    delivery: DeliveryDriver<&'a mut S>,
    controls: Option<&'ctrl mut mpsc::Receiver<ClientControl>>,
    state: SegmentedControlState,
}

impl<'a, 'ctrl, R: SegmentSource<T>, T: WireTap, S: FrameSink> SegmentedDriver<'a, 'ctrl, R, T, S> {
    pub fn new(
        config: SegmentedConfig<'a>,
        source: R,
        tap: T,
        sink: &'a mut S,
        controls: Option<&'ctrl mut mpsc::Receiver<ClientControl>>,
    ) -> ClientUtilsResult<Self> {
        Ok(Self {
            delivery: DeliveryDriver::new(sink, config.session.delivery, false)?,
            config,
            source,
            tap: Arc::new(Mutex::new(tap)),
            batch: Vec::with_capacity(16),
            controls,
            state: SegmentedControlState::default(),
        })
    }

    // Keep source futures alive while a single owner drives both decoders
    // and the delivery queue. No mutex or per-track frame queue is needed.
    fn segment_output(&mut self) -> (&R, SegmentOutput<'_, 'a, 'ctrl, T, S>) {
        (
            &self.source,
            SegmentOutput {
                config: &self.config,
                tap: &mut self.tap,
                batch: &mut self.batch,
                delivery: &mut self.delivery,
                controls: &mut self.controls,
                state: &mut self.state,
            },
        )
    }

    /// Active requests run to a boundary. Only uncommitted probes can be interrupted.
    pub fn running(&mut self) -> ClientUtilsResult<bool> {
        if self.config.session.cancellation.is_cancelled() {
            return Err(ClientUtilsError::Cancelled);
        }
        Ok(drain_ready_controls(&mut self.controls, &mut self.state))
    }

    pub fn take_pending_layer(&mut self) -> Option<Option<String>> {
        self.state.take_pending_layer()
    }

    /// Consume the session so an EOF flush failure can't start another drain.
    pub async fn finish<E: From<ClientUtilsError>>(
        mut self,
        upstream: Result<(), E>,
    ) -> Result<(), E> {
        let stage = match self.config.manifest {
            ManifestKind::HlsPlaylist => "hls.drain",
            ManifestKind::DashMpd => "dash.drain",
        };
        let drained = drain_delivery_interruptible(
            &mut self.delivery,
            self.config.session,
            &mut self.controls,
            &mut self.state,
        )
        .await;
        settle_delivery(stage, upstream, drained.map(drop))
    }

    /// Return any unexpired delay when a layer control interrupts a pending reload.
    pub async fn wait_reload(&mut self, delay: Duration) -> ClientUtilsResult<Option<Duration>> {
        let start = tokio::time::Instant::now();
        let deadline = start.checked_add(delay).ok_or_else(|| {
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

    fn manifest_accept(&self) -> &'static str {
        match self.config.manifest {
            ManifestKind::HlsPlaylist => "application/vnd.apple.mpegurl, */*",
            ManifestKind::DashMpd => "application/dash+xml, */*",
        }
    }

    /// Setup treats a stop as cancellation. Once a stream is active, stopping is a clean exit.
    pub async fn setup(&mut self, url: &Url) -> HttpFmp4ClientResult<(Url, Bytes)> {
        let idle = self.config.idle_timeout;
        let request = self.source.fetch(
            ResourceRequest {
                url,
                kind: ResourceKind::Manifest,
                accept: self.manifest_accept(),
                extra_headers: self.config.extra_headers,
            },
            self.tap.clone(),
        );
        self.config
            .session
            .setup(&mut self.controls, async {
                let (final_url, mut conn) = timeout(idle, request)
                    .await
                    .map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(idle))??
                    .into_complete()?;
                let body = read_manifest(&mut conn, self.config.max_manifest_bytes, idle).await?;
                if T::ENABLED {
                    self.tap.on_manifest(
                        std::time::Instant::now(),
                        self.config.manifest,
                        body.clone(),
                    );
                }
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
        let idle = self.config.idle_timeout;
        let head_timeout = blocking_timeout.unwrap_or(idle).max(idle);
        let request = self.source.fetch(
            ResourceRequest {
                url,
                kind: ResourceKind::Manifest,
                accept: self.manifest_accept(),
                extra_headers: self.config.extra_headers,
            },
            self.tap.clone(),
        );
        let operation = async {
            let response = timeout(head_timeout, request)
                .await
                .map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(head_timeout))??;
            if blocking_timeout.is_some()
                && matches!(response, ResourceResponse::Rejected(400 | 501))
            {
                return Ok(ManifestFetchOutcome::BlockingReloadRejected);
            }
            let (final_url, mut conn) = response.into_complete()?;
            let body = read_manifest(&mut conn, self.config.max_manifest_bytes, idle).await?;
            if T::ENABLED {
                self.tap.on_manifest(
                    std::time::Instant::now(),
                    self.config.manifest,
                    body.clone(),
                );
            }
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

    /// Fetch a non-manifest text sidecar (for example a WebVTT subtitle playlist or segment)
    /// without firing [`WireTap::on_manifest`].
    pub async fn fetch_text(
        &mut self,
        url: &Url,
        accept: &'static str,
    ) -> HttpFmp4ClientResult<ManifestFetchOutcome> {
        let idle = self.config.idle_timeout;
        let request = self.source.fetch(
            ResourceRequest {
                url,
                kind: ResourceKind::Manifest,
                accept,
                extra_headers: self.config.extra_headers,
            },
            self.tap.clone(),
        );
        let operation = async {
            let response = timeout(idle, request)
                .await
                .map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(idle))??;
            let (final_url, mut conn) = response.into_complete()?;
            let body = read_manifest(&mut conn, self.config.max_manifest_bytes, idle).await?;
            Ok(ManifestFetchOutcome::Ok { final_url, body })
        };
        match wait_with_delivery(
            operation,
            false,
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

    /// Fetch an exact byte range requiring HTTP `206 Partial Content`. Rejects `200 OK`
    /// full-object responses so `<SegmentBase>` requests never silently pull an entire archive.
    pub async fn fetch_range_206(
        &mut self,
        url: &Url,
        range: ByteSliceRange,
    ) -> HttpFmp4ClientResult<Option<Bytes>> {
        let len = usize::try_from(range.length).map_err(|_| {
            ClientUtilsError::HttpProtocol("BYTERANGE length exceeds addressable memory".into())
        })?;
        let start = usize::try_from(range.offset).map_err(|_| {
            ClientUtilsError::HttpProtocol("BYTERANGE offset exceeds addressable memory".into())
        })?;
        let end = start.checked_add(len).ok_or_else(|| {
            ClientUtilsError::HttpProtocol("BYTERANGE start+length overflow".into())
        })?;
        let max_bytes = self.config.max_segment_bytes;
        if len > max_bytes {
            return Err(
                ClientUtilsError::HttpProtocol(HttpProtocolError::BodyLimit { limit: max_bytes })
                    .into(),
            );
        }
        let idle = self.config.idle_timeout;
        let request = self.source.fetch(
            ResourceRequest {
                url,
                kind: ResourceKind::Segment { range: Some(range) },
                accept: self.config.segment_accept,
                extra_headers: self.config.extra_headers,
            },
            self.tap.clone(),
        );
        let operation = async {
            let response = timeout(idle, request)
                .await
                .map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(idle))??;
            let mut conn = match response {
                ResourceResponse::Range(body) => body,
                ResourceResponse::Complete { .. } => {
                    return Err(HttpFmp4ClientError::UnexpectedHttpStatus { status: 200 });
                }
                ResourceResponse::Rejected(404) => return Ok(None),
                ResourceResponse::Rejected(status) => {
                    return Err(HttpFmp4ClientError::UnexpectedHttpStatus { status });
                }
            };
            let mut acc = BytesMut::with_capacity(len.min(64 * 1024));
            loop {
                let next = timeout(idle, conn.next_chunk())
                    .await
                    .map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(idle))??;
                let Some(chunk) = next else {
                    break;
                };
                if acc.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(
                        ClientUtilsError::HttpProtocol(HttpProtocolError::BodyLimit {
                            limit: max_bytes,
                        })
                        .into(),
                    );
                }
                acc.extend_from_slice(&chunk);
            }
            if acc.len() != len {
                return Err(
                    ClientUtilsError::HttpProtocol(HttpProtocolError::RangeLength {
                        status: 206,
                        actual: acc.len(),
                        start,
                        end,
                    })
                    .into(),
                );
            }
            Ok(Some(acc.freeze()))
        };
        match wait_with_delivery(
            operation,
            false,
            &mut self.delivery,
            self.config.session,
            &mut self.controls,
            &mut self.state,
        )
        .await?
        {
            Wait::Done(result) => result,
            Wait::Stopped => Ok(None),
            Wait::LayerSwitch => Err(ClientUtilsError::Cancelled.into()),
        }
    }

    /// Offer an out-of-band timed metadata or subtitle frame through the shared [`DeliveryDriver`].
    pub async fn offer_metadata(
        &mut self,
        frame: media_core::MediaFrame,
        now: std::time::Instant,
        sequencer: &mut client_utils::tap::TapSequencer,
    ) -> ClientUtilsResult<bool> {
        self.batch.clear();
        self.batch.push(SequencedMediaFrame {
            frame_seq: sequencer.next_frame_seq(),
            received_at: now,
            frame,
        });
        super::offer_frames_bounded(
            &mut self.delivery,
            &mut self.batch,
            self.config.session,
            &mut self.controls,
            &mut self.state,
        )
        .await
    }

    /// A successful HTTP response commits progress only after the expected
    /// initialization or media evidence and a complete box boundary.
    pub async fn segment(
        &mut self,
        url: &Url,
        byte_range: Option<ByteSliceRange>,
        kind: SegmentKind,
        input: TrackInput<'_>,
    ) -> HttpFmp4ClientResult<SegmentStreamOutcome> {
        self.segment_with_range_policy(url, byte_range, false, kind, input)
            .await
    }

    /// Like [`Self::segment`], but strictly requires HTTP `206 Partial Content` for the
    /// requested byte range (rejecting `200 OK` full-file responses).
    pub async fn segment_strict_range(
        &mut self,
        url: &Url,
        byte_range: ByteSliceRange,
        kind: SegmentKind,
        input: TrackInput<'_>,
    ) -> HttpFmp4ClientResult<SegmentStreamOutcome> {
        self.segment_with_range_policy(url, Some(byte_range), true, kind, input)
            .await
    }

    /// Fetch an initialization, media, or subtitle segment with an explicit `206 Partial Content`
    /// requirement policy so callers can keep a single async await point.
    pub async fn segment_with_range_policy(
        &mut self,
        url: &Url,
        byte_range: Option<ByteSliceRange>,
        require_partial_206: bool,
        kind: SegmentKind,
        mut input: TrackInput<'_>,
    ) -> HttpFmp4ClientResult<SegmentStreamOutcome> {
        input.track.continuation.start_probe(
            tokio::time::Instant::now().into_std(),
            self.config.session.delivery.limits(),
        );
        match self
            .read_segment(url, byte_range, require_partial_206, kind, &mut input)
            .await
        {
            // The active decoder is still usable until the candidate has
            // emitted its first access point. Never absorb a Sink failure.
            Err(SegmentFailure::Response(err)) if !input.track.continuation.active() => {
                Ok(SegmentStreamOutcome::ProbeRejected(Some(err)))
            }
            Ok(SegmentStreamOutcome::Missing) if !input.track.continuation.active() => {
                Ok(SegmentStreamOutcome::ProbeRejected(None))
            }
            Err(SegmentFailure::Response(err) | SegmentFailure::Session(err)) => Err(err),
            Ok(outcome) => Ok(outcome),
        }
    }

    /// An ended HLS rendition can still own its last VVC picture. Use the
    /// same sequencer, track gates, wire tap and delivery limits as a read.
    pub async fn finish_track(
        &mut self,
        mut input: TrackInput<'_>,
        boundary: MpegTsBoundary,
    ) -> HttpFmp4ClientResult<bool> {
        if !self.running()? {
            return Ok(false);
        }
        if input.track.demux.has_pending_video() {
            input.track.continuation.resume_video_tail();
        }
        match self
            .segment_output()
            .1
            .decode(&mut input.track, input.sequencer, DemuxStep::End(boundary))
            .await
        {
            Ok(outcome) => Ok(outcome.is_none()),
            Err(SegmentFailure::Response(err) | SegmentFailure::Session(err)) => Err(err),
        }
    }

    async fn read_segment(
        &mut self,
        url: &Url,
        byte_range: Option<ByteSliceRange>,
        require_partial_206: bool,
        kind: SegmentKind,
        input: &mut TrackInput<'_>,
    ) -> Result<SegmentStreamOutcome, SegmentFailure> {
        let (kind, boundary) = match kind {
            SegmentKind::Part => (SegmentKind::Media, MpegTsBoundary::Part),
            _ => (kind, MpegTsBoundary::Segment),
        };
        let TrackInput {
            track: input,
            sequencer,
            chunk_counter,
        } = input;
        let evidence = SegmentEvidence::snapshot(input);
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

        let request = self.source.fetch(
            ResourceRequest {
                url,
                kind: ResourceKind::Segment { range: byte_range },
                accept: self.config.segment_accept,
                extra_headers: self.config.extra_headers,
            },
            self.tap.clone(),
        );
        let response = match wait_segment_io(
            request,
            &input.continuation,
            &self.config,
            &mut self.delivery,
            &mut self.controls,
            &mut self.state,
        )
        .await?
        {
            Wait::Done(response) => response,
            Wait::LayerSwitch => return Ok(SegmentStreamOutcome::ProbeRejected(None)),
            Wait::Stopped => return Ok(SegmentStreamOutcome::Stopped),
        };
        // A source may return an entire object or exactly the requested
        // range. Capture and demux must select the same bytes in either case.
        let (mut conn, partial, window) = match (response, expected_range) {
            (ResourceResponse::Complete { .. }, Some(_)) if require_partial_206 => {
                return Err(HttpFmp4ClientError::UnexpectedHttpStatus { status: 200 }.into());
            }
            (ResourceResponse::Complete { body, .. }, range) => (
                body,
                false,
                range.map_or(0..usize::MAX, |(lo, hi, _)| lo..hi),
            ),
            (ResourceResponse::Range(body), Some((_, _, len))) => (body, true, 0..len),
            (ResourceResponse::Rejected(404), _)
                if matches!(kind, SegmentKind::Media | SegmentKind::Subtitle) =>
            {
                return Ok(SegmentStreamOutcome::Missing);
            }
            (ResourceResponse::Range(_), None) => {
                return Err(HttpFmp4ClientError::UnexpectedHttpStatus { status: 206 }.into());
            }
            (ResourceResponse::Rejected(status), _) => {
                return Err(HttpFmp4ClientError::UnexpectedHttpStatus { status }.into());
            }
        };
        if T::ENABLED && T::HTTP_BODY {
            self.tap.on_http_media(window.clone());
        }
        let mut raw_body_bytes = 0usize;
        if input.primary
            && input.continuation.active()
            && *input.awaiting_video_keyframe
            && kind == SegmentKind::Media
        {
            self.delivery.require_video_keyframe();
        }
        loop {
            let chunk = match wait_segment_io(
                conn.next_chunk(),
                &input.continuation,
                &self.config,
                &mut self.delivery,
                &mut self.controls,
                &mut self.state,
            )
            .await?
            {
                Wait::Done(Some(chunk)) => chunk,
                Wait::Done(None) => break,
                Wait::LayerSwitch => return Ok(SegmentStreamOutcome::ProbeRejected(None)),
                Wait::Stopped => return Ok(SegmentStreamOutcome::Stopped),
            };
            if chunk.is_empty() {
                continue;
            }
            if let Some(counter) = chunk_counter.as_deref_mut() {
                *counter = counter.saturating_add(1);
            }
            let prev_raw = raw_body_bytes;
            let max_allowed = match (partial, expected_range) {
                (false, Some((_, end, _))) => max_bytes.max(end),
                _ => max_bytes,
            };
            charge_chunk(&mut raw_body_bytes, chunk.len(), max_allowed)?;

            let first = prev_raw.max(window.start);
            let last = raw_body_bytes.min(window.end);
            if first >= last {
                continue;
            }
            let effective_slice = &chunk[first - prev_raw..last - prev_raw];

            let (_, mut output) = self.segment_output();
            for piece in effective_slice.chunks(DEMUX_CHUNK_STEP_BYTES) {
                if let Some(outcome) = output
                    .decode(input, sequencer, DemuxStep::Bytes(piece))
                    .await?
                {
                    return Ok(outcome);
                }
            }
        }
        if let Some((start, end, expected_len)) = expected_range {
            if partial && raw_body_bytes != expected_len {
                return Err(
                    ClientUtilsError::HttpProtocol(HttpProtocolError::RangeLength {
                        status: 206,
                        actual: raw_body_bytes,
                        start,
                        end,
                    })
                    .into(),
                );
            }
            if !partial && raw_body_bytes < end {
                return Err(
                    ClientUtilsError::HttpProtocol(HttpProtocolError::RangeLength {
                        status: 200,
                        actual: raw_body_bytes,
                        start,
                        end,
                    })
                    .into(),
                );
            }
        }

        // A resource boundary can complete a PES but not necessarily a picture.
        if input.demux.has_ts_segment()
            && let Some(outcome) = self
                .segment_output()
                .1
                .decode(input, sequencer, DemuxStep::End(boundary))
                .await?
        {
            return Ok(outcome);
        }
        Ok(evidence.finish(input, kind)?)
    }
}

fn charge_chunk(total: &mut usize, bytes: usize, limit: usize) -> ClientUtilsResult<()> {
    *total =
        total
            .checked_add(bytes)
            .filter(|n| *n <= limit)
            .ok_or(ClientUtilsError::HttpProtocol(
                HttpProtocolError::BodyLimit { limit },
            ))?;
    Ok(())
}

struct SegmentOutput<'d, 'a, 'ctrl, T: WireTap, S: FrameSink> {
    config: &'d SegmentedConfig<'a>,
    tap: &'d mut Arc<Mutex<T>>,
    batch: &'d mut Vec<SequencedMediaFrame>,
    delivery: &'d mut DeliveryDriver<&'a mut S>,
    controls: &'d mut Option<&'ctrl mut mpsc::Receiver<ClientControl>>,
    state: &'d mut SegmentedControlState,
}

impl<T: WireTap, S: FrameSink> SegmentOutput<'_, '_, '_, T, S> {
    /// Decode one bounded piece, or flush an MPEG-TS response at EOF.
    /// Both serial and paired reads settle a valid prefix before a decode error.
    async fn decode(
        &mut self,
        input: &mut TrackResponse<'_>,
        sequencer: &mut TapSequencer,
        step: DemuxStep<'_>,
    ) -> Result<Option<SegmentStreamOutcome>, SegmentFailure> {
        self.batch.clear();
        let previous_init = input.demux.init_boxes_received();
        let previous_has_video = input.demux.has_video_track();
        let was_active = input.continuation.active();
        // A body and a newer control may become ready in the same poll.
        if !was_active {
            if self.config.session.cancellation.is_cancelled() {
                return Err(ClientUtilsError::Cancelled.into());
            }
            if !drain_ready_controls(self.controls, self.state) {
                return Ok(Some(SegmentStreamOutcome::Stopped));
            }
            if self.state.has_pending_layer() {
                return Ok(Some(SegmentStreamOutcome::ProbeRejected(None)));
            }
        }
        let now = tokio::time::Instant::now().into_std();
        let decoded = match step {
            DemuxStep::Bytes(bytes) => input.push(bytes, now, sequencer, self.tap, self.batch),
            DemuxStep::End(boundary) => {
                input.finish_mpegts(boundary, now, sequencer, self.tap, self.batch)
            }
        };
        if !input.continuation.active() {
            decoded?;
            return Ok(input
                .continuation
                .rejected()
                .then_some(SegmentStreamOutcome::ProbeRejected(None)));
        }
        if input.primary
            && (matches!(step, DemuxStep::End(_))
                || !was_active
                || input.demux.init_boxes_received() > previous_init
                || input.demux.has_video_track() != previous_has_video)
            && let Some(has_video) = input.demux.has_video_track()
        {
            if !has_video {
                *input.awaiting_video_keyframe = false;
            }
            self.delivery.set_video_track(has_video);
            if *input.awaiting_video_keyframe {
                self.delivery.require_video_keyframe();
            }
        }
        if !offer_decoded_prefix(
            decoded,
            self.delivery,
            self.batch,
            self.config.session,
            self.controls,
            self.state,
        )
        .await
        .map_err(SegmentFailure::Session)?
        {
            return Ok(Some(SegmentStreamOutcome::Stopped));
        }
        Ok(None)
    }
}

#[derive(Clone, Copy)]
struct SegmentEvidence {
    init: u64,
    fragments: u64,
    samples: u64,
    first_packet: u64,
}

impl SegmentEvidence {
    fn snapshot(input: &TrackResponse<'_>) -> Self {
        Self {
            init: input.demux.init_boxes_received(),
            fragments: input.demux.fragments_received(),
            samples: input.demux.media_samples_received(),
            first_packet: input.demux.next_ts_packet(),
        }
    }

    fn finish(
        self,
        input: &mut TrackResponse<'_>,
        kind: SegmentKind,
    ) -> HttpFmp4ClientResult<SegmentStreamOutcome> {
        // A complete HTTP response can still end inside a box or between
        // moof and mdat. Empty segments have their own semantics below.
        if !input.demux.is_at_box_boundary() {
            input.demux.finish_eof()?;
        }

        match kind {
            SegmentKind::Initialization if input.demux.init_boxes_received() <= self.init => Err(
                HttpFmp4ClientError::Mp4Adapter(Mp4AdapterError::InvalidFragment(
                    "empty or missing moov/PAT+PMT in initialization segment".into(),
                )),
            ),
            SegmentKind::Media if !input.continuation.active() => {
                Ok(SegmentStreamOutcome::ProbeRejected(None))
            }
            // Only decoder state advanced by this response counts. Replaying
            // accepted TS packets would invalidate the continuity counters.
            SegmentKind::Media if input.demux.ts_video_continues_since(self.first_packet) => {
                input.continuation.remember_video_tail();
                Ok(SegmentStreamOutcome::Completed)
            }
            SegmentKind::Media
                if input.demux.fragments_received() <= self.fragments
                    || input.demux.media_samples_received() <= self.samples =>
            {
                Ok(if input.demux.next_ts_packet() > self.first_packet {
                    SegmentStreamOutcome::ConsumedWithoutMedia
                } else {
                    SegmentStreamOutcome::Missing
                })
            }
            SegmentKind::Subtitle if input.demux.fragments_received() <= self.fragments => {
                Ok(SegmentStreamOutcome::Missing)
            }
            _ => Ok(SegmentStreamOutcome::Completed),
        }
    }
}

// Distinguish where an error came from. Network reads and a user-provided
// Sink can both return ClientUtilsError::Io.
enum SegmentFailure {
    Response(HttpFmp4ClientError),
    Session(HttpFmp4ClientError),
}

impl From<HttpFmp4ClientError> for SegmentFailure {
    fn from(error: HttpFmp4ClientError) -> Self {
        match error {
            HttpFmp4ClientError::ClientUtils(ClientUtilsError::Cancelled) => Self::Session(error),
            _ => Self::Response(error),
        }
    }
}

impl From<ClientUtilsError> for SegmentFailure {
    fn from(error: ClientUtilsError) -> Self {
        Self::from(HttpFmp4ClientError::from(error))
    }
}

async fn wait_segment_io<O, S: FrameSink>(
    operation: impl Future<Output = ClientUtilsResult<O>>,
    continuation: &SegmentContinuation<'_>,
    config: &SegmentedConfig<'_>,
    delivery: &mut DeliveryDriver<&mut S>,
    controls: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    state: &mut SegmentedControlState,
) -> Result<Wait<O>, SegmentFailure> {
    let limit =
        continuation.read_timeout(tokio::time::Instant::now().into_std(), config.idle_timeout);
    if limit.is_zero() {
        return Err(HttpFmp4ClientError::ReadIdleTimeout(limit).into());
    }
    let result = wait_with_delivery(
        timeout(limit, operation),
        !continuation.active(),
        delivery,
        config.session,
        controls,
        state,
    )
    .await
    .map_err(|err| SegmentFailure::Session(err.into()))?;
    match result {
        Wait::Done(value) => {
            Ok(Wait::Done(value.map_err(|_| {
                HttpFmp4ClientError::ReadIdleTimeout(limit)
            })??))
        }
        Wait::LayerSwitch => Ok(Wait::LayerSwitch),
        Wait::Stopped => Ok(Wait::Stopped),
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
    let mut completed = None;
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
        // Polling the HTTP operation can itself make cancellation or a
        // replacement ready. Apply the same guard before returning its
        // result, including an error, without polling a completed future.
        if let Some(output) = completed {
            return Ok(Wait::Done(output));
        }
        tokio::select! {
            _ = session.cancellation.cancelled() => return Err(ClientUtilsError::Cancelled),
            command = recv_control(controls) => {
                if let Some(command) = command { state.record_control(command); }
            }
            result = delivery.progress() => {
                if result? == DeliveryProgress::ConsumerClosed { return Ok(Wait::Stopped); }
            }
            output = &mut operation => completed = Some(output),
        }
    }
}

async fn read_manifest<C: ResourceBody>(
    conn: &mut C,
    max_bytes: usize,
    idle_timeout: Duration,
) -> HttpFmp4ClientResult<Bytes> {
    let mut acc = BytesMut::new();
    loop {
        let next = timeout(idle_timeout, conn.next_chunk())
            .await
            .map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(idle_timeout))??;
        let Some(chunk) = next else {
            return Ok(acc.freeze());
        };
        if acc.len().saturating_add(chunk.len()) > max_bytes {
            return Err(
                ClientUtilsError::HttpProtocol(HttpProtocolError::BodyLimit { limit: max_bytes })
                    .into(),
            );
        }
        acc.extend_from_slice(&chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segmented::{AccessPointProbe, tests::build_240_frame_4s_60fps_batch};

    #[tokio::test]
    async fn an_interrupt_queued_by_the_final_poll_precedes_the_candidate_response() {
        let session = SessionOptions::ordered();
        let (mut sink, _rx) = client_utils::sink::frame_channel(1);
        let mut delivery = DeliveryDriver::new(&mut sink, session.delivery, false).unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        let mut state = SegmentedControlState::default();
        for status in [200, 404, 500] {
            let response = async {
                tx.try_send(ClientControl::SelectLayer("replacement".into()))
                    .unwrap();
                status
            };
            let result = wait_with_delivery(
                response,
                true,
                &mut delivery,
                &session,
                &mut Some(&mut rx),
                &mut state,
            )
            .await
            .unwrap();
            assert!(matches!(result, Wait::LayerSwitch));
            assert_eq!(state.take_pending_layer(), Some(Some("replacement".into())));
        }
        let cancelled = wait_with_delivery(
            async {
                session.cancellation.cancel();
            },
            true,
            &mut delivery,
            &session,
            &mut Some(&mut rx),
            &mut state,
        )
        .await;
        assert!(matches!(cancelled, Err(ClientUtilsError::Cancelled)));
    }

    #[tokio::test(start_paused = true)]
    async fn speculative_reads_share_one_deadline_and_only_response_errors_can_fall_back() {
        let session = SessionOptions::ordered();
        let config = SegmentedConfig {
            session: &session,
            extra_headers: &[],
            manifest: ManifestKind::HlsPlaylist,
            segment_accept: "",
            idle_timeout: Duration::from_secs(30),
            max_manifest_bytes: 1024,
            max_segment_bytes: 1024,
        };
        let mut sink = Box::pin(futures::sink::unfold(
            (),
            |(), _: SequencedMediaFrame| async {
                Err::<(), _>(ClientUtilsError::Io(std::io::Error::other("sink")))
            },
        ));
        let mut delivery = DeliveryDriver::new(&mut sink, session.delivery, false).unwrap();
        let mut probe = AccessPointProbe::default();
        let mut input = SegmentContinuation::default().with_access_point_probe(&mut probe);
        let start = tokio::time::Instant::now();
        let limits = session.delivery.limits();
        input.start_probe(start.into_std(), limits);
        let mut state = SegmentedControlState::default();
        let mut control = None;
        let disconnect =
            async { Err::<(), _>(ClientUtilsError::Io(std::io::Error::other("body"))) };
        let network = wait_segment_io(
            disconnect,
            &input,
            &config,
            &mut delivery,
            &mut control,
            &mut state,
        )
        .await;
        assert!(matches!(
            network,
            Err(SegmentFailure::Response(HttpFmp4ClientError::ClientUtils(
                ClientUtilsError::Io(_)
            )))
        ));

        // Backends can also signal cancellation directly from a body read.
        let cancelled = wait_segment_io(
            async { Err::<(), _>(ClientUtilsError::Cancelled) },
            &input,
            &config,
            &mut delivery,
            &mut control,
            &mut state,
        )
        .await;
        assert!(matches!(
            cancelled,
            Err(SegmentFailure::Session(HttpFmp4ClientError::ClientUtils(
                ClientUtilsError::Cancelled
            )))
        ));

        // The same error while draining the old layer is terminal for the session.
        delivery
            .offer(build_240_frame_4s_60fps_batch().remove(0))
            .unwrap();
        let sink_failure = wait_segment_io::<(), _>(
            std::future::pending(),
            &input,
            &config,
            &mut delivery,
            &mut control,
            &mut state,
        )
        .await;
        assert!(matches!(
            sink_failure,
            Err(SegmentFailure::Session(HttpFmp4ClientError::ClientUtils(
                ClientUtilsError::Io(_)
            )))
        ));

        let (mut sink, _rx) = client_utils::sink::frame_channel(1);
        let mut delivery = DeliveryDriver::new(&mut sink, session.delivery, false).unwrap();
        tokio::time::advance(limits.max_age() / 2).await;
        input.start_probe(tokio::time::Instant::now().into_std(), limits);
        let stale = wait_segment_io::<(), _>(
            std::future::pending(),
            &input,
            &config,
            &mut delivery,
            &mut control,
            &mut state,
        )
        .await;
        assert!(matches!(
            stale,
            Err(SegmentFailure::Response(
                HttpFmp4ClientError::ReadIdleTimeout(_)
            ))
        ));
        assert_eq!(start.elapsed(), limits.max_age());
    }

    #[tokio::test]
    async fn unactivated_media_probe_at_eof_returns_probe_rejected() {
        use client_utils::tap::{NoopTap, TapSequencer};
        use mp4_adapter::live::Fmp4StreamDemuxConfig;

        use crate::{
            engine::HttpFmp4DemuxEngine,
            segmented::{MediaProgress, ResourceBody, ResourceResponse},
        };

        struct OnceBody(Option<Bytes>);
        impl ResourceBody for OnceBody {
            async fn next_chunk(&mut self) -> ClientUtilsResult<Option<Bytes>> {
                Ok(self.0.take())
            }
        }

        struct StaticSource(Bytes);
        impl<T: WireTap> SegmentSource<T> for StaticSource {
            type Body = OnceBody;
            async fn fetch(
                &self,
                request: ResourceRequest<'_>,
                _tap: Arc<Mutex<T>>,
            ) -> ClientUtilsResult<ResourceResponse<Self::Body>> {
                Ok(ResourceResponse::Complete {
                    final_url: request.url.clone(),
                    body: OnceBody(Some(self.0.clone())),
                })
            }
        }

        let styp = Bytes::from_static(b"\x00\x00\x00\x10stypmsdh\x00\x00\x00\x00");
        let session = SessionOptions::ordered();
        let config = SegmentedConfig {
            session: &session,
            extra_headers: &[],
            manifest: ManifestKind::DashMpd,
            segment_accept: "",
            idle_timeout: Duration::from_secs(5),
            max_manifest_bytes: 1024,
            max_segment_bytes: 4096,
        };
        let (mut sink, _rx) = client_utils::sink::frame_channel(4);
        let mut driver =
            SegmentedDriver::new(config, StaticSource(styp), NoopTap, &mut sink, None).unwrap();
        let mut demux = HttpFmp4DemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut seq = TapSequencer::new();
        let mut progress = MediaProgress::default();
        let mut probe = AccessPointProbe::default();
        let mut awaiting_kf = true;
        let url = Url::parse("https://example.org/probe.m4s").unwrap();
        let outcome = driver
            .segment(
                &url,
                None,
                SegmentKind::Media,
                TrackInput {
                    track: TrackResponse {
                        primary: true,
                        require_complete: true,
                        continuation: SegmentContinuation::resume(&mut progress)
                            .with_access_point_probe(&mut probe),
                        demux: &mut demux,
                        awaiting_video_keyframe: &mut awaiting_kf,
                    },
                    sequencer: &mut seq,
                    chunk_counter: None,
                },
            )
            .await
            .unwrap();
        assert!(matches!(outcome, SegmentStreamOutcome::ProbeRejected(None)));
        assert!(!probe.is_accepted());
    }
}
