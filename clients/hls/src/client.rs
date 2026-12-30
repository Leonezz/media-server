//! Async HLS & Low-Latency HLS pull client (`HlsClient`) with dual HTTP backends and `WireTap`.

use std::{fmt, marker::PhantomData, time::Duration};

use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};
use url::Url;
use yams_diagnostics::{ResultExt, frame, reason};

use client_utils::{
    http::{
        DefaultHttpBackend, HttpClient, HttpClientBackend, HttpClientConfig, redact_url_for_debug,
    },
    sink::{ClientControl, FrameSink, SessionOptions},
    tap::{NoopTap, WireTap},
};
use hls_formats::types::ByteRange;
use httpfmp4_client::engine::MpegTsBoundary;
use httpfmp4_client::errors::HttpFmp4ClientError;
use httpfmp4_client::segmented::{
    ByteSliceRange, ManifestFetchOutcome, SegmentKind, SegmentSource, SegmentStreamOutcome,
    SegmentedConfig, SegmentedDriver,
};
use media_core::delivery::DeliveryPolicy;
use mp4_adapter::{cenc::CencKeyRing, demux::Mp4FileInfo, live::Fmp4StreamDemuxConfig};

use crate::{
    engine::{
        HlsAction, HlsPullEngine, HlsPullMode, HlsTrackRole, MediaRequest,
        has_ll_hls_blocking_query,
    },
    errors::{HlsClientError, HlsClientResult},
};

#[derive(Clone)]
pub struct HlsClientConfig {
    pub session: SessionOptions,
    pub http: HttpClientConfig,
    pub read_idle_timeout: Duration,
    pub extra_headers: Vec<(String, String)>,
    pub low_latency: bool,
    pub preferred_layer: Option<String>,
    pub max_playlist_bytes: usize,
    pub max_segment_bytes: usize,
    pub cenc_keys: CencKeyRing,
    pub pull_subtitles: bool,
    pub demux: Fmp4StreamDemuxConfig,
}

impl fmt::Debug for HlsClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlsClientConfig")
            .field("http", &self.http)
            .field("read_idle_timeout", &self.read_idle_timeout)
            .field("low_latency", &self.low_latency)
            .field("preferred_layer", &self.preferred_layer)
            .field("max_playlist_bytes", &self.max_playlist_bytes)
            .field("max_segment_bytes", &self.max_segment_bytes)
            .field("pull_subtitles", &self.pull_subtitles)
            .field("demux", &self.demux)
            .finish_non_exhaustive()
    }
}

impl Default for HlsClientConfig {
    fn default() -> Self {
        Self {
            session: SessionOptions::default(),
            http: HttpClientConfig::default(),
            read_idle_timeout: Duration::from_secs(15),
            extra_headers: Vec::new(),
            low_latency: true,
            preferred_layer: None,
            max_playlist_bytes: 2 * 1024 * 1024,
            max_segment_bytes: 32 * 1024 * 1024,
            cenc_keys: CencKeyRing::default(),
            pull_subtitles: false,
            demux: Fmp4StreamDemuxConfig::default(),
        }
    }
}

#[derive(Clone)]
pub struct HlsPullReport {
    pub final_url: Url,
    pub playlists_fetched: u64,
    pub segments_fetched: u64,
    pub parts_fetched: u64,
    pub segments_skipped: u64,
    pub parts_skipped: u64,
    pub file_info: Option<Mp4FileInfo>,
    pub boxes_received: u64,
    pub frames_emitted: u64,
    pub bytes_received: u64,
}

impl fmt::Debug for HlsPullReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlsPullReport")
            .field("final_url", &redact_url_for_debug(&self.final_url))
            .field("playlists_fetched", &self.playlists_fetched)
            .field("segments_fetched", &self.segments_fetched)
            .field("parts_fetched", &self.parts_fetched)
            .field("segments_skipped", &self.segments_skipped)
            .field("parts_skipped", &self.parts_skipped)
            .field("boxes_received", &self.boxes_received)
            .field("frames_emitted", &self.frames_emitted)
            .field("bytes_received", &self.bytes_received)
            .finish_non_exhaustive()
    }
}

/// A single address-free snapshot of the HLS engine at shutdown. Durations
/// start at setup. Media requests include full segments and parts, never init.
/// Demux output may include configuration and samples withheld from the sink.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct HlsPullProgress {
    pub first_playlist: Option<Duration>,
    pub first_media_request: Option<Duration>,
    pub first_media_complete: Option<Duration>,
    pub playlists_fetched: u64,
    pub segments_fetched: u64,
    pub parts_fetched: u64,
    pub bytes_received: u64,
    pub boxes_received: u64,
    pub frames_emitted: u64,
    pub media_samples_received: u64,
}

// Keep the counters in the engine. Read them once, even on a setup error,
// a failed drain or a dropped pull future, without polling the media path.
struct ObservedPull<'a> {
    engine: &'a mut HlsPullEngine,
    observer: Option<oneshot::Sender<HlsPullProgress>>,
    first_playlist: Option<Duration>,
    first_media_request: Option<Duration>,
    first_media_complete: Option<Duration>,
}

impl Drop for ObservedPull<'_> {
    fn drop(&mut self) {
        if let Some(tx) = self.observer.take() {
            let _ = tx.send(HlsPullProgress {
                first_playlist: self.first_playlist,
                first_media_request: self.first_media_request,
                first_media_complete: self.first_media_complete,
                playlists_fetched: self.engine.playlists_fetched(),
                segments_fetched: self.engine.segments_fetched(),
                parts_fetched: self.engine.parts_fetched(),
                bytes_received: self.engine.bytes_received(),
                boxes_received: self.engine.boxes_received(),
                frames_emitted: self.engine.frames_emitted(),
                media_samples_received: self.engine.media_samples_received(),
            });
        }
    }
}

pub struct HlsClient<B: HttpClientBackend = DefaultHttpBackend, T: WireTap = NoopTap> {
    config: HlsClientConfig,
    tap: T,
    observer: Option<oneshot::Sender<HlsPullProgress>>,
    _backend: PhantomData<fn() -> B>,
}

impl<B: HttpClientBackend> Default for HlsClient<B, NoopTap> {
    fn default() -> Self {
        Self::new(HlsClientConfig::default())
    }
}

impl<B: HttpClientBackend> HlsClient<B, NoopTap> {
    pub fn new(config: HlsClientConfig) -> Self {
        Self {
            config,
            tap: NoopTap,
            observer: None,
            _backend: PhantomData,
        }
    }
}

impl<B: HttpClientBackend, T: WireTap> HlsClient<B, T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> HlsClient<B, T2> {
        HlsClient {
            config: self.config,
            tap,
            observer: self.observer,
            _backend: PhantomData,
        }
    }

    /// Observe the final engine counters, including on cancellation or error.
    /// If setup never starts, the sender closes without a snapshot.
    pub fn with_progress(mut self, tx: oneshot::Sender<HlsPullProgress>) -> Self {
        self.observer = Some(tx);
        self
    }

    pub fn config(&self) -> &HlsClientConfig {
        &self.config
    }

    pub async fn pull_into_sink<S: FrameSink>(
        self,
        url: &Url,
        sink: &mut S,
    ) -> HlsClientResult<HlsPullReport> {
        self.pull(url, sink, None).await
    }

    pub async fn pull<S: FrameSink>(
        self,
        url: &Url,
        sink: &mut S,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> HlsClientResult<HlsPullReport> {
        let http_client = HttpClient::<B>::new(self.config.http.clone(), url)?;
        self.pull_with_source(url, http_client, sink, control_rx)
            .await
    }

    /// Drive the same selection, ordering, and fragment engine on a supplied
    /// source. The source is responsible for constraining every resource URI.
    pub async fn pull_with_source<S: FrameSink>(
        self,
        url: &Url,
        source: impl SegmentSource<T>,
        sink: &mut S,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> HlsClientResult<HlsPullReport> {
        let session = &self.config.session;
        let mode = if self.config.low_latency {
            HlsPullMode::AutoLowLatency
        } else {
            HlsPullMode::StandardSegments
        };
        let require_complete = matches!(session.delivery, DeliveryPolicy::Ordered { .. });

        let mut demux = self.config.demux;
        if demux.demux.cenc_keys.is_empty() && !self.config.cenc_keys.is_empty() {
            demux.demux.cenc_keys = self.config.cenc_keys;
        }
        let mut engine = HlsPullEngine::for_source(
            mode,
            self.config.preferred_layer.clone(),
            demux,
            source.purpose(),
        )
        .with_require_complete(require_complete)
        .with_pull_subtitles(self.config.pull_subtitles);
        engine.sequencer_mut().bind(&self.tap);

        let config = SegmentedConfig {
            session,
            extra_headers: &self.config.extra_headers,
            idle_timeout: self.config.read_idle_timeout,
            max_segment_bytes: self.config.max_segment_bytes,
            max_manifest_bytes: self.config.max_playlist_bytes,
            manifest: client_utils::tap::ManifestKind::HlsPlaylist,
            segment_accept: "video/mp4, video/mp2t, */*",
        };
        let mut driver = SegmentedDriver::new(config, source, self.tap, sink, control_rx)?;
        let mut observed = ObservedPull {
            engine: &mut engine,
            observer: self.observer,
            first_playlist: None,
            first_media_request: None,
            first_media_complete: None,
        };
        let engine = &mut *observed.engine;
        let started = Instant::now();
        let (first_url, body) = driver.setup(url).await?;
        if observed.observer.is_some() {
            observed.first_playlist = Some(started.elapsed());
        }
        engine.schedule_playlist(
            HlsTrackRole::Primary,
            &first_url,
            playlist_text(&body)?,
            Some(started.into_std()),
        )?;
        let result: HlsClientResult<()> = async {
            if engine.has_pending_sidecars()
                && !Box::pin(flush_hls_sidecars(&mut driver, engine)).await?
            {
                return Ok(());
            }
            while driver.running()? {
                if engine.has_pending_sidecars()
                    && !Box::pin(flush_hls_sidecars(&mut driver, engine)).await?
                {
                    break;
                }
                if let Some(layer) = driver.take_pending_layer() {
                    engine.set_preferred_layer(layer);
                }
                let action = engine.next_action();
                let (role, url, range, request) = match action {
                    HlsAction::MissingSegment { msn, .. } => {
                        return Err(HlsClientError::MissingSegment { msn });
                    }
                    HlsAction::MissingPart { msn, part, .. } => {
                        return Err(HlsClientError::MissingPart { msn, part });
                    }
                    HlsAction::FinishTimeline {
                        role,
                        next_sequence,
                    } => {
                        let boundary = MpegTsBoundary::Timeline;
                        let input = engine
                            .end_input(role, boundary)
                            .expect("scheduled TS timeline");
                        if !driver.finish_track(input, boundary).await? {
                            break;
                        }
                        engine.note_timeline_finished(role, next_sequence);
                        continue;
                    }
                    HlsAction::Finished => {
                        if engine.has_pending_sidecars()
                            && !Box::pin(flush_hls_sidecars(&mut driver, engine)).await?
                        {
                            break;
                        }
                        let boundary = MpegTsBoundary::Stream;
                        for role in [HlsTrackRole::Primary, HlsTrackRole::Audio] {
                            if let Some(input) = engine.end_input(role, boundary)
                                && !driver.finish_track(input, boundary).await?
                            {
                                return Ok(());
                            }
                        }
                        engine.finish_eof()?;
                        break;
                    }
                    HlsAction::WaitThenReload { role, delay, url } => {
                        let delay =
                            engine.remaining_reload_wait(role, delay, Instant::now().into_std());
                        let Some(remaining) = driver.wait_reload(delay).await? else {
                            break;
                        };
                        let action = if remaining.is_zero() {
                            HlsAction::FetchPlaylist { role, url }
                        } else {
                            HlsAction::WaitThenReload {
                                role,
                                delay: remaining,
                                url,
                            }
                        };
                        engine.enqueue_front(action);
                        continue;
                    }
                    HlsAction::FetchPlaylist { role, url } => {
                        let is_probe = engine.is_variant_probe(role);
                        let blocking = has_ll_hls_blocking_query(&url).then(|| {
                            Duration::from_secs(
                                engine
                                    .media_target_duration()
                                    .saturating_mul(3)
                                    .saturating_add(5),
                            )
                        });
                        let started = Instant::now();
                        let outcome = match driver
                            .manifest_with_interrupt(&url, blocking, blocking.is_some() || is_probe)
                            .await
                        {
                            Err(HttpFmp4ClientError::UnexpectedHttpStatus {
                                status: 404 | 410,
                            }) if is_probe => {
                                engine.abandon_variant_probe(role);
                                continue;
                            }
                            result => result?,
                        };
                        match outcome {
                            ManifestFetchOutcome::Ok { final_url, body } => {
                                engine.schedule_playlist(
                                    role,
                                    &final_url,
                                    playlist_text(&body)?,
                                    Some(started.into_std()),
                                )?;
                            }
                            ManifestFetchOutcome::BlockingReloadRejected => {
                                engine.schedule_blocking_reload_fallback(role)
                            }
                            ManifestFetchOutcome::LayerSwitchInterrupted => {
                                engine.interrupt_manifest(role, url);
                            }
                            ManifestFetchOutcome::Stopped => break,
                        }
                        continue;
                    }
                    HlsAction::FetchInit { role, ref init } => {
                        (role, &init.url, init.byte_range, MediaRequest::Init)
                    }
                    HlsAction::FetchSegment {
                        role,
                        ref url,
                        msn,
                        byte_range,
                    }
                    | HlsAction::FetchPart {
                        role,
                        ref url,
                        msn,
                        byte_range,
                        ..
                    } => (role, url, byte_range, MediaRequest::Media(msn)),
                };
                let kind = match action {
                    HlsAction::FetchInit { .. } => SegmentKind::Initialization,
                    HlsAction::FetchPart { msn, part, .. }
                        if !engine.part_ends_segment(role, msn, part) =>
                    {
                        SegmentKind::Part
                    }
                    _ => SegmentKind::Media,
                };
                let observe_media = observed.observer.is_some()
                    && matches!(kind, SegmentKind::Media | SegmentKind::Part);
                if observe_media && observed.first_media_request.is_none() {
                    observed.first_media_request = Some(started.elapsed());
                }
                let outcome = driver
                    .segment(
                        url,
                        range.map(to_byte_slice_range),
                        kind,
                        engine.track_input(role, request),
                    )
                    .await?;
                use SegmentStreamOutcome::{
                    Completed, ConsumedWithoutMedia, Missing, ProbeRejected, Stopped,
                };
                if observe_media
                    && matches!(outcome, Completed)
                    && observed.first_media_complete.is_none()
                {
                    observed.first_media_complete = Some(started.elapsed());
                }
                match (action, outcome) {
                    (_, Stopped) => break,
                    (_, ProbeRejected(_)) => unreachable!("HLS probes playlists only"),
                    (HlsAction::FetchInit { .. }, ConsumedWithoutMedia) => {
                        return Err(mp4_adapter::errors::Mp4AdapterError::InvalidFragment(
                            "initialization segment yielded no usable initialization".into(),
                        )
                        .into());
                    }
                    (HlsAction::FetchInit { .. }, Missing) => {
                        return Err(HlsClientError::UnexpectedHttpStatus { status: 404 });
                    }
                    (HlsAction::FetchInit { init, .. }, Completed) => {
                        engine.note_init_fetched(role, init)
                    }
                    (HlsAction::FetchSegment { msn, .. }, ConsumedWithoutMedia) => {
                        engine.finish_media_gap(role, msn, None)?
                    }
                    (HlsAction::FetchSegment { msn, .. }, Missing) => {
                        engine.schedule_missing_segment(role, msn)?
                    }
                    (HlsAction::FetchSegment { msn, .. }, Completed) => {
                        engine.note_segment_fetched(role, msn)
                    }
                    (HlsAction::FetchPart { msn, part, .. }, ConsumedWithoutMedia) => {
                        engine.finish_media_gap(role, msn, Some(part))?
                    }
                    (HlsAction::FetchPart { msn, part, .. }, Missing) => {
                        engine.schedule_missing_part(role, msn, part)?
                    }
                    (HlsAction::FetchPart { msn, part, .. }, Completed) => {
                        engine.note_part_fetched(role, msn, part)
                    }
                    _ => unreachable!("only segment requests reach this point"),
                }
            }
            Ok(())
        }
        .await;
        driver.finish(result).await?;
        let final_url = engine.media_url().cloned().unwrap_or_else(|| url.clone());
        Ok(HlsPullReport {
            final_url,
            playlists_fetched: engine.playlists_fetched(),
            segments_fetched: engine.segments_fetched(),
            parts_fetched: engine.parts_fetched(),
            segments_skipped: engine.segments_skipped(),
            parts_skipped: engine.parts_skipped(),
            file_info: engine.combined_file_info(),
            boxes_received: engine.boxes_received(),
            frames_emitted: engine.frames_emitted(),
            bytes_received: engine.bytes_received(),
        })
    }
}

async fn flush_hls_sidecars<R: SegmentSource<T>, T: WireTap, S: FrameSink>(
    driver: &mut SegmentedDriver<'_, '_, R, T, S>,
    engine: &mut HlsPullEngine,
) -> HlsClientResult<bool> {
    while let Some(sub_url) = engine.take_pending_subtitle_playlist() {
        match driver
            .fetch_text(&sub_url, "application/vnd.apple.mpegurl, */*")
            .await
        {
            Ok(ManifestFetchOutcome::Ok { final_url, body }) => {
                engine.schedule_subtitle_playlist(&final_url, playlist_text(&body)?)?;
            }
            Ok(ManifestFetchOutcome::Stopped) => return Ok(false),
            Ok(
                ManifestFetchOutcome::BlockingReloadRejected
                | ManifestFetchOutcome::LayerSwitchInterrupted,
            )
            | Err(HttpFmp4ClientError::UnexpectedHttpStatus { status: 404 | 410 }) => {}
            Err(err) => return Err(err.into()),
        }
    }
    while let Some((seq, vtt_url)) = engine.take_pending_subtitle_segment() {
        match driver.fetch_text(&vtt_url, "text/vtt, */*").await {
            Ok(ManifestFetchOutcome::Ok { body, .. }) => {
                engine.schedule_subtitle_vtt(seq, playlist_text(&body)?)?;
            }
            Ok(ManifestFetchOutcome::Stopped) => return Ok(false),
            Ok(
                ManifestFetchOutcome::BlockingReloadRejected
                | ManifestFetchOutcome::LayerSwitchInterrupted,
            )
            | Err(HttpFmp4ClientError::UnexpectedHttpStatus { status: 404 | 410 }) => {
                engine.note_subtitle_segment_fetched(seq);
            }
            Err(err) => return Err(err.into()),
        }
    }
    while let Some(frame) = engine.take_pending_metadata() {
        if !driver
            .offer_metadata(frame, std::time::Instant::now(), engine.sequencer_mut())
            .await?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn to_byte_slice_range(br: ByteRange) -> ByteSliceRange {
    ByteSliceRange {
        offset: br.offset.unwrap_or(0),
        length: br.length,
    }
}

fn playlist_text(body: &[u8]) -> HlsClientResult<&str> {
    std::str::from_utf8(body).ctx(HlsClientError::InvalidUtf8, |e| {
        frame!("hls.decode_playlist", bytes = body.len())
            .with_reason(reason!("hls.invalid_utf8", byte_offset = e.valid_up_to()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_playlist_encoding_keeps_utf8_offset_without_the_response() {
        let error = playlist_text(b"PRIVATE\xff").unwrap_err();
        assert!(matches!(error, HlsClientError::InvalidUtf8(_)));
        let cause = yams_diagnostics::find_source::<std::str::Utf8Error>(&error).unwrap();
        assert_eq!(cause.valid_up_to(), 7);
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "hls.invalid_utf8");
        assert!(report.to_string().contains("byte_offset=7"));
        assert!(!format!("{error} {error:?} {report}").contains("PRIVATE"));
    }

    #[test]
    fn hls_pull_report_debug_redacts_signed_and_credentialed_url() {
        let report = HlsPullReport {
            final_url: Url::parse(
                "https://user:s3cr3t@cdn.example.com/PRIVATE_PATH/hls/v1/live/s/index.m3u8?sig=top_secret_sig&token=abc#frag",
            )
            .unwrap(),
            playlists_fetched: 3,
            segments_fetched: 4,
            parts_fetched: 0,
            segments_skipped: 0,
            parts_skipped: 0,
            file_info: None,
            boxes_received: 10,
            frames_emitted: 120,
            bytes_received: 65_536,
        };
        assert!(report.final_url.path().contains("PRIVATE_PATH"));
        let formatted = format!("{report:?} {report:#?}");
        for secret in [
            "user",
            "s3cr3t",
            "top_secret_sig",
            "PRIVATE_PATH",
            "abc",
            "frag",
        ] {
            assert!(!formatted.contains(secret), "leaked {secret}: {formatted}");
        }
        assert!(formatted.contains("https://cdn.example.com"));
    }
}
