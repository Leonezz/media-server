//! Async HLS & Low-Latency HLS pull client (`HlsClient`) with dual HTTP backends and `WireTap`.

use std::{
    fmt,
    marker::PhantomData,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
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
use hls_formats::types::ByteRange;
use httpfmp4_client::{
    errors::HttpFmp4ClientError,
    segmented::{
        ByteSliceRange, ManifestFetchOutcome, ManifestFetchRequest, ReloadWaitOutcome,
        SegmentFetchRequest, SegmentStreamOutcome, SegmentedControlState, collect_setup_body,
        drain_delivery_interruptible, drain_ready_controls, fetch_manifest_bytes,
        stream_fmp4_segment, wait_reload_interruptible,
    },
};
use media_core::delivery::DeliveryPolicy;
use mp4_adapter::{demux::Mp4FileInfo, live::Fmp4StreamDemuxConfig};

use crate::{
    engine::{HlsAction, HlsPullEngine, HlsPullMode, HlsTrackRole, has_ll_hls_blocking_query},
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

pub struct HlsClient<B: HttpClientBackend = DefaultHttpBackend, T: WireTap = NoopTap> {
    config: HlsClientConfig,
    tap: T,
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
            _backend: PhantomData,
        }
    }
}

impl<B: HttpClientBackend, T: WireTap> HlsClient<B, T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> HlsClient<B, T2> {
        HlsClient {
            config: self.config,
            tap,
            _backend: PhantomData,
        }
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
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> HlsClientResult<HlsPullReport> {
        let http_client = HttpClient::<B>::new(self.config.http.clone(), url)?;
        let mut shared_tap = Arc::new(Mutex::new(self.tap));
        let session = &self.config.session;
        let mode = if self.config.low_latency {
            HlsPullMode::AutoLowLatency
        } else {
            HlsPullMode::StandardSegments
        };
        let require_complete = matches!(session.delivery, DeliveryPolicy::Ordered { .. });

        let mut engine =
            HlsPullEngine::new(mode, self.config.preferred_layer.clone(), self.config.demux)
                .with_require_complete(require_complete);
        let mut batch = Vec::with_capacity(16);
        let idle_timeout = self.config.read_idle_timeout;

        // Bound initial playlist fetch & probe under `session.setup` so Cancel/Stop aborts setup promptly.
        {
            let mut headers = Vec::with_capacity(self.config.extra_headers.len() + 1);
            headers.push((
                "Accept".to_owned(),
                "application/vnd.apple.mpegurl, */*".to_owned(),
            ));
            headers.extend(self.config.extra_headers.iter().cloned());
            let max_playlist_bytes = self.config.max_playlist_bytes;
            let tap = shared_tap.clone();
            let http = &http_client;
            let (final_url, bytes) = session
                .setup(&mut control_rx, async move {
                    let (final_url, head, mut conn) = timeout(
                        idle_timeout,
                        http.execute_with_tap(url, HttpMethod::Get, headers, Bytes::new(), tap),
                    )
                    .await
                    .map_err(|_| HlsClientError::ReadIdleTimeout(idle_timeout))??;
                    if head.status != 200 {
                        return Err(HlsClientError::UnexpectedHttpStatus {
                            status: head.status,
                        });
                    }
                    let body = collect_setup_body(&mut conn, max_playlist_bytes, idle_timeout)
                        .await
                        .map_err(map_segmented_err)?;
                    Ok::<(Url, Bytes), HlsClientError>((final_url, body))
                })
                .await?;
            let text = std::str::from_utf8(&bytes).map_err(|_| {
                HlsClientError::InvalidPlaylist("playlist response is not valid UTF-8")
            })?;
            engine.schedule_playlist_for(HlsTrackRole::Primary, &final_url, text)?;
        };

        let mut delivery = DeliveryDriver::new(sink, session.delivery, false)?;
        let mut ctrl_state = SegmentedControlState::default();

        let loop_res: HlsClientResult<()> = async {
            'outer: loop {
                if session.cancellation.is_cancelled()
                    || !drain_ready_controls(&mut control_rx, &mut ctrl_state)
                {
                    break;
                }
                if let Some(next_layer) = ctrl_state.take_pending_layer() {
                    let _ = engine.set_preferred_layer(next_layer);
                }
                let action = engine.next_action();
                let dispatched_gen = action
                    .role()
                    .map_or_else(|| engine.layer_generation(), |r| engine.track_generation(r));

                match action {
                    HlsAction::Finished => {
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
                    HlsAction::WaitThenReload {
                        role,
                        delay,
                        url: target,
                    } => {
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
                                engine
                                    .enqueue_front(HlsAction::FetchPlaylist { role, url: target });
                            }
                            ReloadWaitOutcome::LayerSwitchPending => {
                                let remaining = delay.saturating_sub(wait_started.elapsed());
                                if remaining.is_zero() {
                                    engine.enqueue_front(HlsAction::FetchPlaylist {
                                        role,
                                        url: target,
                                    });
                                } else {
                                    engine.enqueue_front(HlsAction::WaitThenReload {
                                        role,
                                        delay: remaining,
                                        url: target,
                                    });
                                }
                            }
                            ReloadWaitOutcome::Stopped => break 'outer,
                        }
                    }
                    HlsAction::FetchPlaylist { role, url: target } => {
                        let is_blocking = has_ll_hls_blocking_query(&target);
                        let head_timeout = if is_blocking {
                            idle_timeout.max(Duration::from_secs(
                                engine
                                    .media_target_duration()
                                    .saturating_mul(3)
                                    .saturating_add(5),
                            ))
                        } else {
                            idle_timeout
                        };
                        let outcome = fetch_manifest_bytes(
                            &http_client,
                            ManifestFetchRequest {
                                url: &target,
                                extra_headers: &self.config.extra_headers,
                                accept: "application/vnd.apple.mpegurl, */*",
                                max_bytes: self.config.max_playlist_bytes,
                                head_timeout,
                                chunk_idle_timeout: idle_timeout,
                                is_blocking_reload: is_blocking,
                            },
                            &mut shared_tap,
                            &mut delivery,
                            session,
                            &mut control_rx,
                            &mut ctrl_state,
                        )
                        .await
                        .map_err(map_segmented_err)?;

                        if engine.track_generation(role) != dispatched_gen {
                            continue 'outer;
                        }

                        match outcome {
                            ManifestFetchOutcome::Ok { final_url, body } => {
                                let text = std::str::from_utf8(&body).map_err(|_| {
                                    HlsClientError::InvalidPlaylist(
                                        "playlist response is not valid UTF-8",
                                    )
                                })?;
                                engine.schedule_playlist_for(role, &final_url, text)?;
                            }
                            ManifestFetchOutcome::BlockingReloadRejected => {
                                engine.schedule_blocking_reload_fallback(role);
                            }
                            ManifestFetchOutcome::LayerSwitchInterrupted => {
                                engine
                                    .enqueue_front(HlsAction::FetchPlaylist { role, url: target });
                            }
                            ManifestFetchOutcome::NotFound => {
                                return Err(HlsClientError::UnexpectedHttpStatus { status: 404 });
                            }
                            ManifestFetchOutcome::Stopped => break 'outer,
                        }
                    }
                    HlsAction::FetchInit {
                        role,
                        url: target,
                        byte_range,
                    } => {
                        let before = engine.track_content_counters(role);
                        let outcome = stream_role_segment(
                            &http_client,
                            role,
                            &target,
                            byte_range,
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

                        if engine.track_generation(role) != dispatched_gen {
                            continue 'outer;
                        }

                        match outcome {
                            SegmentStreamOutcome::Completed { bytes_fetched } => {
                                let after = engine.track_content_counters(role);
                                if after.0 <= before.0 {
                                    return Err(HlsClientError::Mp4Adapter(
                                        mp4_adapter::errors::Mp4AdapterError::InvalidFragment(
                                            "empty or missing moov in HLS initialization segment"
                                                .to_owned(),
                                        ),
                                    ));
                                }
                                engine.note_init_fetched(role, &target, byte_range, bytes_fetched);
                            }
                            SegmentStreamOutcome::NotFound => {
                                return Err(HlsClientError::UnexpectedHttpStatus { status: 404 });
                            }
                            SegmentStreamOutcome::Stopped => break 'outer,
                        }
                    }
                    HlsAction::FetchSegment {
                        role,
                        url: target,
                        msn,
                        byte_range,
                    } => {
                        let before = engine.track_content_counters(role);
                        let outcome = stream_role_segment(
                            &http_client,
                            role,
                            &target,
                            byte_range,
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

                        if engine.track_generation(role) != dispatched_gen {
                            continue 'outer;
                        }

                        match outcome {
                            SegmentStreamOutcome::Completed { .. } => {
                                let after = engine.track_content_counters(role);
                                if after.1 > before.1 && after.2 > before.2 {
                                    engine.note_segment_fetched(role, msn);
                                } else {
                                    engine.schedule_missing_segment(role, msn)?;
                                }
                            }
                            SegmentStreamOutcome::NotFound => {
                                engine.schedule_missing_segment(role, msn)?;
                            }
                            SegmentStreamOutcome::Stopped => break 'outer,
                        }
                    }
                    HlsAction::FetchPart {
                        role,
                        url: target,
                        msn,
                        part,
                        byte_range,
                    } => {
                        let before = engine.track_content_counters(role);
                        let outcome = stream_role_segment(
                            &http_client,
                            role,
                            &target,
                            byte_range,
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

                        if engine.track_generation(role) != dispatched_gen {
                            continue 'outer;
                        }

                        match outcome {
                            SegmentStreamOutcome::Completed { .. } => {
                                let after = engine.track_content_counters(role);
                                if after.1 > before.1 && after.2 > before.2 {
                                    engine.note_part_fetched(role, msn, part);
                                } else {
                                    engine.schedule_missing_part(role, msn, part)?;
                                }
                            }
                            SegmentStreamOutcome::NotFound => {
                                engine.schedule_missing_part(role, msn, part)?;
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

fn to_byte_slice_range(br: ByteRange) -> ByteSliceRange {
    ByteSliceRange {
        offset: br.offset.unwrap_or(0),
        length: br.length,
    }
}

fn map_segmented_err(err: HttpFmp4ClientError) -> HlsClientError {
    match err {
        HttpFmp4ClientError::ClientUtils(e) => HlsClientError::ClientUtils(e),
        HttpFmp4ClientError::Mp4Adapter(e) => HlsClientError::Mp4Adapter(e),
        HttpFmp4ClientError::Mp4Format(e) => {
            HlsClientError::Mp4Adapter(mp4_adapter::errors::Mp4AdapterError::Format(e))
        }
        HttpFmp4ClientError::UnexpectedHttpStatus { status } => {
            HlsClientError::UnexpectedHttpStatus { status }
        }
        HttpFmp4ClientError::ReadIdleTimeout(d) => HlsClientError::ReadIdleTimeout(d),
    }
}

fn map_hls_to_segmented_err(err: HlsClientError) -> HttpFmp4ClientError {
    match err {
        HlsClientError::ClientUtils(e) => HttpFmp4ClientError::ClientUtils(e),
        HlsClientError::Mp4Adapter(e) => HttpFmp4ClientError::Mp4Adapter(e),
        HlsClientError::UnexpectedHttpStatus { status } => {
            HttpFmp4ClientError::UnexpectedHttpStatus { status }
        }
        HlsClientError::ReadIdleTimeout(d) => HttpFmp4ClientError::ReadIdleTimeout(d),
        other => HttpFmp4ClientError::ClientUtils(
            client_utils::errors::ClientUtilsError::HttpProtocol(other.to_string()),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_role_segment<B: HttpClientBackend, T: WireTap, S: FrameSink>(
    http_client: &HttpClient<B>,
    role: HlsTrackRole,
    target: &Url,
    byte_range: Option<ByteRange>,
    extra_headers: &[(String, String)],
    max_segment_bytes: usize,
    idle_timeout: Duration,
    engine: &mut HlsPullEngine,
    batch: &mut Vec<client_utils::sink::SequencedMediaFrame>,
    shared_tap: &mut Arc<Mutex<T>>,
    delivery: &mut DeliveryDriver<&mut S>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ctrl_state: &mut SegmentedControlState,
) -> HlsClientResult<SegmentStreamOutcome> {
    stream_fmp4_segment(
        http_client,
        SegmentFetchRequest {
            url: target,
            extra_headers,
            accept: "video/mp4, */*",
            byte_range: byte_range.map(to_byte_slice_range),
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
        |_| {},
        |eng, slice, now, tap, out| {
            eng.push_media_bytes_for(role, slice, now, tap, out)
                .map_err(map_hls_to_segmented_err)?;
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
    fn hls_pull_report_debug_redacts_signed_and_credentialed_url() {
        let report = HlsPullReport {
            final_url: Url::parse(
                "https://user:s3cr3t@cdn.example.com/hls/v1/live/s/index.m3u8?sig=top_secret_sig&token=abc#frag",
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
        let formatted = format!("{report:?}");
        for secret in ["user", "s3cr3t", "top_secret_sig", "abc", "frag"] {
            assert!(!formatted.contains(secret), "leaked {secret}: {formatted}");
        }
        assert!(formatted.contains("https://cdn.example.com/hls/v1/live/s/index.m3u8?[REDACTED]"));
    }
}
