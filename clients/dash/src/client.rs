//! Async MPEG-DASH & LL-DASH CTE pull client (`DashClient`) with dual HTTP backends and `WireTap`.

use std::{
    fmt,
    marker::PhantomData,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use tokio::{sync::mpsc, time::timeout};
use tokio_util::bytes::Bytes;
use url::Url;

use client_utils::{
    http::{
        DefaultHttpBackend, HttpClient, HttpClientBackend, HttpClientConfig, HttpMethod,
        redact_url_for_debug,
    },
    sink::{ClientControl, DeliveryDriver, FrameSink, SessionOptions},
    tap::{NoopTap, WireTap},
};
use httpfmp4_client::{
    errors::HttpFmp4ClientError,
    segmented::{
        ManifestFetchOutcome, ManifestFetchRequest, ReloadWaitOutcome, SegmentFetchRequest,
        SegmentStreamOutcome, SegmentedControlState, collect_setup_body,
        drain_delivery_interruptible, drain_ready_controls, fetch_manifest_bytes,
        stream_fmp4_segment, wait_reload_interruptible,
    },
};
use media_core::delivery::DeliveryPolicy;
use mp4_adapter::{demux::Mp4FileInfo, live::Fmp4StreamDemuxConfig};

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
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> DashClientResult<DashPullReport> {
        let http_client = HttpClient::<B>::new(self.config.http.clone(), url)?;
        let mut shared_tap = Arc::new(Mutex::new(self.tap));
        let session = &self.config.session;
        let mode = if self.config.low_latency {
            DashPullMode::AutoLowLatency
        } else {
            DashPullMode::StandardSegments
        };
        let require_complete = matches!(session.delivery, DeliveryPolicy::Ordered { .. });

        let mut engine =
            DashPullEngine::new(mode, self.config.preferred_layer.clone(), self.config.demux)
                .with_require_complete(require_complete);
        let mut batch = Vec::with_capacity(16);
        let idle_timeout = self.config.read_idle_timeout;

        // Bound initial manifest fetch & probe under `session.setup` with per-chunk `read_idle_timeout`.
        {
            let mut headers = Vec::with_capacity(self.config.extra_headers.len() + 1);
            headers.push(("Accept".to_owned(), "application/dash+xml, */*".to_owned()));
            headers.extend(self.config.extra_headers.iter().cloned());
            let max_manifest_bytes = self.config.max_manifest_bytes;
            let tap = shared_tap.clone();
            let http = &http_client;
            let (final_url, bytes) = session
                .setup(&mut control_rx, async move {
                    let (final_url, head, mut conn) = timeout(
                        idle_timeout,
                        http.execute_with_tap(url, HttpMethod::Get, headers, Bytes::new(), tap),
                    )
                    .await
                    .map_err(|_| DashClientError::ReadIdleTimeout(idle_timeout))??;
                    if head.status != 200 {
                        return Err(DashClientError::UnexpectedHttpStatus {
                            status: head.status,
                        });
                    }
                    let body = collect_setup_body(&mut conn, max_manifest_bytes, idle_timeout)
                        .await
                        .map_err(map_segmented_err)?;
                    Ok::<(Url, Bytes), DashClientError>((final_url, body))
                })
                .await?;
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| DashClientError::InvalidManifest("MPD response is not valid UTF-8"))?;
            engine.schedule_manifest_at(&final_url, text, now_unix_ms())?;
        }

        let mut delivery = DeliveryDriver::new(sink, session.delivery, false)?;
        let mut ctrl_state = SegmentedControlState::default();

        let loop_res: DashClientResult<()> = async {
            'outer: loop {
                if session.cancellation.is_cancelled()
                    || !drain_ready_controls(&mut control_rx, &mut ctrl_state)
                {
                    break;
                }
                if let Some(next_layer) = ctrl_state.take_pending_layer() {
                    let _ = engine.set_preferred_layer(next_layer)?;
                }
                let dispatched_gen = engine.layer_generation();
                let action = engine.next_action()?;

                match action {
                    DashAction::Finished => {
                        engine.finish_eof()?;
                        let _ = drain_delivery_interruptible(
                            &mut delivery,
                            session,
                            &mut control_rx,
                            &mut ctrl_state,
                        )
                        .await?;
                        break 'outer;
                    }
                    DashAction::WaitThenReload { delay, url: target } => {
                        let wait_started = Instant::now();
                        match wait_reload_interruptible(
                            delay,
                            &mut delivery,
                            session,
                            &mut control_rx,
                            &mut ctrl_state,
                        )
                        .await?
                        {
                            ReloadWaitOutcome::Elapsed => {
                                engine.enqueue_front(DashAction::FetchManifest(target));
                            }
                            ReloadWaitOutcome::LayerSwitchPending => {
                                let remaining = delay.saturating_sub(wait_started.elapsed());
                                if remaining.is_zero() {
                                    engine.enqueue_front(DashAction::FetchManifest(target));
                                } else {
                                    engine.enqueue_front(DashAction::WaitThenReload {
                                        delay: remaining,
                                        url: target,
                                    });
                                }
                            }
                            ReloadWaitOutcome::Stopped => break 'outer,
                        }
                    }
                    DashAction::FetchManifest(target) => {
                        let outcome = fetch_manifest_bytes(
                            &http_client,
                            ManifestFetchRequest {
                                url: &target,
                                extra_headers: &self.config.extra_headers,
                                accept: "application/dash+xml, */*",
                                max_bytes: self.config.max_manifest_bytes,
                                head_timeout: idle_timeout,
                                chunk_idle_timeout: idle_timeout,
                                is_blocking_reload: false,
                            },
                            &mut shared_tap,
                            &mut delivery,
                            session,
                            &mut control_rx,
                            &mut ctrl_state,
                        )
                        .await
                        .map_err(map_segmented_err)?;

                        if engine.layer_generation() != dispatched_gen {
                            continue 'outer;
                        }

                        match outcome {
                            ManifestFetchOutcome::Ok { final_url, body } => {
                                let text = std::str::from_utf8(&body).map_err(|_| {
                                    DashClientError::InvalidManifest(
                                        "MPD response is not valid UTF-8",
                                    )
                                })?;
                                engine.schedule_manifest_at(&final_url, text, now_unix_ms())?;
                            }
                            ManifestFetchOutcome::NotFound => {
                                return Err(DashClientError::UnexpectedHttpStatus { status: 404 });
                            }
                            ManifestFetchOutcome::BlockingReloadRejected
                            | ManifestFetchOutcome::LayerSwitchInterrupted => {
                                engine.enqueue_front(DashAction::FetchManifest(target));
                            }
                            ManifestFetchOutcome::Stopped => break 'outer,
                        }
                    }
                    DashAction::FetchInit { role, url: target } => {
                        let before = engine.track_content_counters(role);
                        let outcome = stream_dash_segment(
                            &http_client,
                            role,
                            &target,
                            false,
                            &self.config.extra_headers,
                            self.config.max_segment_bytes,
                            idle_timeout,
                            &mut engine,
                            &mut batch,
                            &mut shared_tap,
                            &mut delivery,
                            session,
                            &mut control_rx,
                            &mut ctrl_state,
                        )
                        .await?;

                        if engine.layer_generation() != dispatched_gen {
                            continue 'outer;
                        }

                        match outcome {
                            SegmentStreamOutcome::Completed { bytes_fetched } => {
                                let after = engine.track_content_counters(role);
                                if after.0 <= before.0 {
                                    return Err(DashClientError::Mp4Adapter(
                                        mp4_adapter::errors::Mp4AdapterError::InvalidFragment(
                                            "empty or missing moov in DASH initialization segment"
                                                .to_owned(),
                                        ),
                                    ));
                                }
                                engine.note_init_fetched(role, &target, bytes_fetched);
                            }
                            SegmentStreamOutcome::NotFound => {
                                return Err(DashClientError::UnexpectedHttpStatus { status: 404 });
                            }
                            SegmentStreamOutcome::Stopped => break 'outer,
                        }
                    }
                    DashAction::FetchSegment {
                        role,
                        url: target,
                        number,
                        chunked,
                    } => {
                        let before = engine.track_content_counters(role);
                        let outcome = stream_dash_segment(
                            &http_client,
                            role,
                            &target,
                            chunked,
                            &self.config.extra_headers,
                            self.config.max_segment_bytes,
                            idle_timeout,
                            &mut engine,
                            &mut batch,
                            &mut shared_tap,
                            &mut delivery,
                            session,
                            &mut control_rx,
                            &mut ctrl_state,
                        )
                        .await?;

                        if engine.layer_generation() != dispatched_gen {
                            continue 'outer;
                        }

                        match outcome {
                            SegmentStreamOutcome::Completed { .. } => {
                                let after = engine.track_content_counters(role);
                                if after.1 > before.1 && after.2 > before.2 {
                                    engine.note_segment_fetched(role, number);
                                } else {
                                    engine.schedule_missing_segment(role, number)?;
                                }
                            }
                            SegmentStreamOutcome::NotFound => {
                                engine.schedule_missing_segment(role, number)?;
                            }
                            SegmentStreamOutcome::Stopped => break 'outer,
                        }
                    }
                }
            }
            Ok(())
        }
        .await;

        if let Err(err) = loop_res {
            let _ = drain_delivery_interruptible(
                &mut delivery,
                session,
                &mut control_rx,
                &mut ctrl_state,
            )
            .await;
            return Err(err);
        }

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

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn map_segmented_err(err: HttpFmp4ClientError) -> DashClientError {
    match err {
        HttpFmp4ClientError::ClientUtils(e) => DashClientError::ClientUtils(e),
        HttpFmp4ClientError::Mp4Adapter(e) => DashClientError::Mp4Adapter(e),
        HttpFmp4ClientError::Mp4Format(e) => {
            DashClientError::Mp4Adapter(mp4_adapter::errors::Mp4AdapterError::Format(e))
        }
        HttpFmp4ClientError::UnexpectedHttpStatus { status } => {
            DashClientError::UnexpectedHttpStatus { status }
        }
        HttpFmp4ClientError::ReadIdleTimeout(d) => DashClientError::ReadIdleTimeout(d),
    }
}

fn map_dash_to_segmented_err(err: DashClientError) -> HttpFmp4ClientError {
    match err {
        DashClientError::ClientUtils(e) => HttpFmp4ClientError::ClientUtils(e),
        DashClientError::Mp4Adapter(e) => HttpFmp4ClientError::Mp4Adapter(e),
        DashClientError::UnexpectedHttpStatus { status } => {
            HttpFmp4ClientError::UnexpectedHttpStatus { status }
        }
        DashClientError::ReadIdleTimeout(d) => HttpFmp4ClientError::ReadIdleTimeout(d),
        other => HttpFmp4ClientError::ClientUtils(
            client_utils::errors::ClientUtilsError::HttpProtocol(other.to_string()),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_dash_segment<B: HttpClientBackend, T: WireTap, S: FrameSink>(
    http_client: &HttpClient<B>,
    role: DashTrackRole,
    target: &Url,
    count_chunks: bool,
    extra_headers: &[(String, String)],
    max_segment_bytes: usize,
    idle_timeout: Duration,
    engine: &mut DashPullEngine,
    batch: &mut Vec<client_utils::sink::SequencedMediaFrame>,
    shared_tap: &mut Arc<Mutex<T>>,
    delivery: &mut DeliveryDriver<&mut S>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ctrl_state: &mut SegmentedControlState,
) -> DashClientResult<SegmentStreamOutcome> {
    stream_fmp4_segment(
        http_client,
        SegmentFetchRequest {
            url: target,
            extra_headers,
            accept: "video/mp4, audio/mp4, */*",
            byte_range: None,
            max_bytes: max_segment_bytes,
            idle_timeout,
        },
        shared_tap,
        batch,
        delivery,
        session,
        control_rx,
        ctrl_state,
        engine,
        |eng| {
            if count_chunks {
                eng.note_chunk_received();
            }
        },
        |eng, slice, now, tap, out| {
            eng.push_media_bytes_for(role, slice, now, tap, out)
                .map_err(map_dash_to_segmented_err)?;
            Ok(eng
                .combined_file_info()
                .is_some_and(|i| i.video_codec.is_some()))
        },
        |eng| eng.is_at_box_boundary(role),
    )
    .await
    .map_err(map_segmented_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dash_pull_report_debug_redacts_signed_and_credentialed_url() {
        let report = DashPullReport {
            final_url: Url::parse(
                "https://user:s3cr3t@cdn.example.com/dash/v1/live/s/manifest.mpd?sig=top_secret_sig&token=abc#frag",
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
        let formatted = format!("{report:?}");
        for secret in ["user", "s3cr3t", "top_secret_sig", "abc", "frag"] {
            assert!(!formatted.contains(secret), "leaked {secret}: {formatted}");
        }
        assert!(
            formatted.contains("https://cdn.example.com/dash/v1/live/s/manifest.mpd?[REDACTED]")
        );
    }
}
