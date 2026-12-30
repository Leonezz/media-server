//! Async MPEG-DASH & LL-DASH CTE pull client (`DashClient`) with dual HTTP backends and `WireTap`.

use std::{
    fmt,
    marker::PhantomData,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::sync::mpsc;
use url::Url;
use yams_diagnostics::{ResultExt, frame, reason};

use client_utils::{
    http::{
        DefaultHttpBackend, HttpClient, HttpClientBackend, HttpClientConfig, redact_url_for_debug,
    },
    sink::{ClientControl, FrameSink, SessionOptions},
    tap::{NoopTap, WireTap},
};
use httpfmp4_client::segmented::{
    ManifestFetchOutcome, SegmentKind, SegmentSource, SegmentStreamOutcome, SegmentedConfig,
    SegmentedDriver,
};
use media_core::delivery::DeliveryPolicy;
use mp4_adapter::{cenc::CencKeyRing, demux::Mp4FileInfo, live::Fmp4StreamDemuxConfig};

use crate::{
    engine::{DashAction, DashPullEngine, DashPullMode, DashTrackRole},
    errors::{DashClientError, DashClientResult},
};

#[derive(Clone)]
pub struct DashClientConfig {
    pub session: SessionOptions,
    pub http: HttpClientConfig,
    pub read_idle_timeout: Duration,
    pub extra_headers: Vec<(String, String)>,
    pub low_latency: bool,
    pub preferred_layer: Option<String>,
    pub max_manifest_bytes: usize,
    pub max_segment_bytes: usize,
    pub cenc_keys: CencKeyRing,
    pub pull_subtitles: bool,
    pub demux: Fmp4StreamDemuxConfig,
}

impl fmt::Debug for DashClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DashClientConfig")
            .field("http", &self.http)
            .field("read_idle_timeout", &self.read_idle_timeout)
            .field("low_latency", &self.low_latency)
            .field("preferred_layer", &self.preferred_layer)
            .field("max_manifest_bytes", &self.max_manifest_bytes)
            .field("max_segment_bytes", &self.max_segment_bytes)
            .field("pull_subtitles", &self.pull_subtitles)
            .field("demux", &self.demux)
            .finish_non_exhaustive()
    }
}

impl Default for DashClientConfig {
    fn default() -> Self {
        Self {
            session: SessionOptions::default(),
            http: HttpClientConfig::default(),
            read_idle_timeout: Duration::from_secs(15),
            extra_headers: Vec::new(),
            low_latency: true,
            preferred_layer: None,
            max_manifest_bytes: 2 * 1024 * 1024,
            max_segment_bytes: 32 * 1024 * 1024,
            cenc_keys: CencKeyRing::default(),
            pull_subtitles: false,
            demux: Fmp4StreamDemuxConfig::default(),
        }
    }
}

#[derive(Clone)]
pub struct DashPullReport {
    pub final_url: Url,
    pub manifests_fetched: u64,
    pub segments_fetched: u64,
    pub segments_skipped: u64,
    pub chunks_received: u64,
    pub file_info: Option<Mp4FileInfo>,
    pub boxes_received: u64,
    pub frames_emitted: u64,
    pub bytes_received: u64,
}

impl fmt::Debug for DashPullReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DashPullReport")
            .field("final_url", &redact_url_for_debug(&self.final_url))
            .field("manifests_fetched", &self.manifests_fetched)
            .field("segments_fetched", &self.segments_fetched)
            .field("segments_skipped", &self.segments_skipped)
            .field("chunks_received", &self.chunks_received)
            .field("boxes_received", &self.boxes_received)
            .field("frames_emitted", &self.frames_emitted)
            .field("bytes_received", &self.bytes_received)
            .finish_non_exhaustive()
    }
}

pub struct DashClient<B: HttpClientBackend = DefaultHttpBackend, T: WireTap = NoopTap> {
    config: DashClientConfig,
    tap: T,
    _backend: PhantomData<fn() -> B>,
}

impl<B: HttpClientBackend> Default for DashClient<B, NoopTap> {
    fn default() -> Self {
        Self::new(DashClientConfig::default())
    }
}

impl<B: HttpClientBackend> DashClient<B, NoopTap> {
    pub fn new(config: DashClientConfig) -> Self {
        Self {
            config,
            tap: NoopTap,
            _backend: PhantomData,
        }
    }
}

impl<B: HttpClientBackend, T: WireTap> DashClient<B, T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> DashClient<B, T2> {
        DashClient {
            config: self.config,
            tap,
            _backend: PhantomData,
        }
    }

    pub fn config(&self) -> &DashClientConfig {
        &self.config
    }

    pub async fn pull_into_sink<S: FrameSink>(
        self,
        url: &Url,
        sink: &mut S,
    ) -> DashClientResult<DashPullReport> {
        self.pull(url, sink, None).await
    }

    pub async fn pull<S: FrameSink>(
        self,
        url: &Url,
        sink: &mut S,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> DashClientResult<DashPullReport> {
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
    ) -> DashClientResult<DashPullReport> {
        let session = &self.config.session;
        let mode = if self.config.low_latency {
            DashPullMode::AutoLowLatency
        } else {
            DashPullMode::StandardSegments
        };
        let require_complete = matches!(session.delivery, DeliveryPolicy::Ordered { .. });

        let mut demux = self.config.demux;
        if demux.demux.cenc_keys.is_empty() && !self.config.cenc_keys.is_empty() {
            demux.demux.cenc_keys = self.config.cenc_keys;
        }
        if self.config.pull_subtitles {
            demux.demux.include_subtitles = true;
        }
        let mut engine = DashPullEngine::for_source(
            mode,
            self.config.preferred_layer.clone(),
            demux,
            source.purpose(),
        )
        .with_require_complete(require_complete)
        .with_pull_subtitles(self.config.pull_subtitles);
        engine.sequencer_mut().bind(&self.tap);
        if let Some(scope) = source.http_scope() {
            engine = engine.with_http_scope(scope.clone());
        }

        let config = SegmentedConfig {
            session,
            extra_headers: &self.config.extra_headers,
            idle_timeout: self.config.read_idle_timeout,
            max_segment_bytes: self.config.max_segment_bytes,
            max_manifest_bytes: self.config.max_manifest_bytes,
            manifest: client_utils::tap::ManifestKind::DashMpd,
            segment_accept: "video/mp4, audio/mp4, */*",
        };
        let mut driver = SegmentedDriver::new(config, source, self.tap, sink, control_rx)?;
        let (first_url, body) = driver.setup(url).await?;
        engine.schedule_manifest_at(&first_url, manifest_text(&body)?, now_unix_ms())?;
        let result: DashClientResult<()> = async {
            if engine.has_pending_sidecars()
                && !Box::pin(flush_dash_sidecars(&mut driver, &mut engine)).await?
            {
                return Ok(());
            }
            while driver.running()? {
                if engine.has_pending_sidecars()
                    && !Box::pin(flush_dash_sidecars(&mut driver, &mut engine)).await?
                {
                    break;
                }
                if let Some(layer) = driver.take_pending_layer() {
                    engine.apply_layer_control(layer)?;
                }
                let (role, url, byte_range, number, chunked) = match engine.next_action()? {
                    DashAction::Finished => {
                        if engine.has_pending_sidecars() {
                            let _ = Box::pin(flush_dash_sidecars(&mut driver, &mut engine)).await?;
                        }
                        engine.finish_eof()?;
                        break;
                    }
                    DashAction::WaitThenReload { delay, url } => {
                        let Some(remaining) = driver.wait_reload(delay).await? else {
                            break;
                        };
                        let action = if remaining.is_zero() {
                            DashAction::FetchManifest(url)
                        } else {
                            DashAction::WaitThenReload {
                                delay: remaining,
                                url,
                            }
                        };
                        engine.enqueue_front(action);
                        continue;
                    }
                    DashAction::FetchManifest(url) => {
                        match driver.manifest(&url, None).await? {
                            ManifestFetchOutcome::Ok { final_url, body } => {
                                engine.schedule_manifest_at(
                                    &final_url,
                                    manifest_text(&body)?,
                                    now_unix_ms(),
                                )?;
                            }
                            ManifestFetchOutcome::BlockingReloadRejected
                            | ManifestFetchOutcome::LayerSwitchInterrupted => {
                                engine.enqueue_front(DashAction::FetchManifest(url))
                            }
                            ManifestFetchOutcome::Stopped => break,
                        }
                        continue;
                    }
                    DashAction::FetchSegmentIndex {
                        role,
                        url,
                        byte_range,
                    } => {
                        let Some(sidx_bytes) =
                            Box::pin(driver.fetch_range_206(&url, byte_range)).await?
                        else {
                            return Err(DashClientError::UnexpectedHttpStatus { status: 404 });
                        };
                        engine.schedule_segment_base_index(role, &url, byte_range, &sidx_bytes)?;
                        continue;
                    }
                    DashAction::FetchInit { role, url } => (role, url, None, None, false),
                    DashAction::FetchRangedInit {
                        role,
                        url,
                        byte_range,
                    } => (role, url, Some(byte_range), None, false),
                    DashAction::FetchSegment {
                        role,
                        url,
                        number,
                        chunked,
                    } => (role, url, None, Some(number), chunked),
                    DashAction::FetchRangedSegment {
                        role,
                        url,
                        number,
                        byte_range,
                    } => (role, url, Some(byte_range), Some(number), false),
                };
                if chunked
                    && let Some(number) = number
                    && let Some(other) = engine.take_chunked_companion(role)
                {
                    // One rendition may have a longer completed prefix. Neither
                    // queue order nor segment numbers identify the other track.
                    let (primary, audio) = match role {
                        DashTrackRole::Primary => ((url, number), other),
                        DashTrackRole::Audio => (other, (url, number)),
                    };
                    let (input, companion) = engine.paired_input();
                    let [video_result, audio_result] =
                        Box::pin(driver.paired_media([&primary.0, &audio.0], input, companion))
                            .await?;
                    // Committing the primary can replan a pending layer switch.
                    let audio_done =
                        settle_media(&mut engine, DashTrackRole::Audio, audio.1, audio_result)?;
                    let video_done =
                        settle_media(&mut engine, DashTrackRole::Primary, primary.1, video_result)?;
                    if !(audio_done && video_done) {
                        break;
                    }
                    continue;
                }
                let kind = if number.is_some() {
                    SegmentKind::Media
                } else {
                    SegmentKind::Initialization
                };
                let response = driver
                    .segment_with_range_policy(
                        &url,
                        byte_range,
                        byte_range.is_some(),
                        kind,
                        engine.track_input(role, byte_range.is_none() && chunked),
                    )
                    .await?;
                match (number, response) {
                    (Some(n), response) => {
                        if !settle_media(&mut engine, role, n, response)? {
                            break;
                        }
                    }
                    (_, SegmentStreamOutcome::Stopped) => break,
                    (_, SegmentStreamOutcome::ProbeRejected(error)) => {
                        engine.reject_probe_response(kind, error)?;
                    }
                    (None, SegmentStreamOutcome::Completed) => engine.note_init_fetched(role, &url),
                    (None, SegmentStreamOutcome::ConsumedWithoutMedia) => {
                        return Err(mp4_adapter::errors::Mp4AdapterError::InvalidFragment(
                            "initialization segment yielded no usable initialization".into(),
                        )
                        .into());
                    }
                    (None, SegmentStreamOutcome::Missing) => {
                        return Err(DashClientError::UnexpectedHttpStatus { status: 404 });
                    }
                }
            }
            Ok(())
        }
        .await;
        driver.finish(result).await?;
        let final_url = engine
            .manifest_url()
            .cloned()
            .unwrap_or_else(|| url.clone());
        Ok(DashPullReport {
            final_url,
            manifests_fetched: engine.manifests_fetched(),
            segments_fetched: engine.segments_fetched(),
            segments_skipped: engine.segments_skipped(),
            chunks_received: engine.chunks_received(),
            file_info: engine.combined_file_info(),
            boxes_received: engine.boxes_received(),
            frames_emitted: engine.frames_emitted(),
            bytes_received: engine.bytes_received(),
        })
    }
}

fn settle_media(
    engine: &mut DashPullEngine,
    role: DashTrackRole,
    number: u64,
    outcome: SegmentStreamOutcome,
) -> DashClientResult<bool> {
    match outcome {
        SegmentStreamOutcome::Stopped => return Ok(false),
        SegmentStreamOutcome::Completed => engine.note_segment_fetched(role, number)?,
        SegmentStreamOutcome::Missing => engine.schedule_missing_segment(role, number)?,
        SegmentStreamOutcome::ConsumedWithoutMedia => {
            return Err(DashClientError::MissingSegment { number });
        }
        SegmentStreamOutcome::ProbeRejected(error) => {
            engine.reject_probe_response(SegmentKind::Media, error)?;
        }
    }
    Ok(true)
}

async fn flush_dash_sidecars<R: SegmentSource<T>, T: WireTap, S: FrameSink>(
    driver: &mut SegmentedDriver<'_, '_, R, T, S>,
    engine: &mut DashPullEngine,
) -> DashClientResult<bool> {
    while let Some(frame) = engine.take_pending_metadata() {
        if !driver
            .offer_metadata(frame, std::time::Instant::now(), engine.sequencer_mut())
            .await?
        {
            return Ok(false);
        }
    }
    while let Some((is_init, num, sub_url)) = engine.take_pending_subtitle_fetch() {
        let kind = if is_init {
            SegmentKind::Initialization
        } else {
            SegmentKind::Subtitle
        };
        match driver
            .segment(&sub_url, None, kind, engine.subtitle_track_input())
            .await?
        {
            SegmentStreamOutcome::Stopped => return Ok(false),
            SegmentStreamOutcome::Completed => {
                if is_init {
                    engine.note_subtitle_init_fetched(&sub_url);
                } else {
                    engine.note_subtitle_segment_fetched(num);
                }
            }
            SegmentStreamOutcome::Missing
            | SegmentStreamOutcome::ConsumedWithoutMedia
            | SegmentStreamOutcome::ProbeRejected(_) => {
                if !is_init {
                    engine.note_subtitle_segment_fetched(num);
                }
            }
        }
    }
    Ok(true)
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn manifest_text(body: &[u8]) -> DashClientResult<&str> {
    std::str::from_utf8(body).ctx(DashClientError::InvalidUtf8, |e| {
        frame!("dash.decode_manifest", bytes = body.len())
            .with_reason(reason!("dash.invalid_utf8", byte_offset = e.valid_up_to()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_manifest_encoding_keeps_utf8_offset_without_the_response() {
        let error = manifest_text(b"PRIVATE\xff").unwrap_err();
        assert!(matches!(error, DashClientError::InvalidUtf8(_)));
        let cause = yams_diagnostics::find_source::<std::str::Utf8Error>(&error).unwrap();
        assert_eq!(cause.valid_up_to(), 7);
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "dash.invalid_utf8");
        assert!(report.to_string().contains("byte_offset=7"));
        assert!(!format!("{error} {error:?} {report}").contains("PRIVATE"));
    }

    #[test]
    fn dash_pull_report_debug_redacts_signed_and_credentialed_url() {
        let report = DashPullReport {
            final_url: Url::parse(
                "https://user:s3cr3t@cdn.example.com/PRIVATE_PATH/dash/v1/live/s/manifest.mpd?sig=top_secret_sig&token=abc#frag",
            )
            .unwrap(),
            manifests_fetched: 2,
            segments_fetched: 4,
            segments_skipped: 0,
            chunks_received: 8,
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
