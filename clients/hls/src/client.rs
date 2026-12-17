//! Async HLS & Low-Latency HLS pull client (`HlsClient`) with dual HTTP backends and `WireTap`.

use std::{fmt, marker::PhantomData, time::Duration};

use tokio::sync::mpsc;
use url::Url;

use client_utils::{
    http::{
        DefaultHttpBackend, HttpClient, HttpClientBackend, HttpClientConfig, redact_url_for_debug,
    },
    sink::{ClientControl, FrameSink, SessionOptions},
    tap::{NoopTap, WireTap},
};
use hls_formats::types::ByteRange;
use httpfmp4_client::segmented::{
    ByteSliceRange, ManifestFetchOutcome, SegmentKind, SegmentStreamOutcome, SegmentedConfig,
    SegmentedDriver,
};
use media_core::delivery::DeliveryPolicy;
use mp4_adapter::{demux::Mp4FileInfo, live::Fmp4StreamDemuxConfig};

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
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> HlsClientResult<HlsPullReport> {
        let http_client = HttpClient::<B>::new(self.config.http.clone(), url)?;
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

        let config = SegmentedConfig {
            session,
            extra_headers: &self.config.extra_headers,
            idle_timeout: self.config.read_idle_timeout,
            max_segment_bytes: self.config.max_segment_bytes,
            max_manifest_bytes: self.config.max_playlist_bytes,
            manifest_accept: "application/vnd.apple.mpegurl, */*",
            segment_accept: "video/mp4, */*",
        };
        let mut driver = SegmentedDriver::new(config, http_client, self.tap, sink, control_rx)?;
        let (first_url, body) = driver.setup(url).await?;
        engine.schedule_playlist_for(HlsTrackRole::Primary, &first_url, playlist_text(&body)?)?;
        let result: HlsClientResult<()> = async {
            while driver.running()? {
                if let Some(layer) = driver.take_pending_layer() {
                    engine.set_preferred_layer(layer);
                }
                match engine.next_action() {
                    HlsAction::MissingSegment { msn, .. } => {
                        return Err(HlsClientError::MissingSegment { msn });
                    }
                    HlsAction::MissingPart { msn, part, .. } => {
                        return Err(HlsClientError::MissingPart { msn, part });
                    }
                    HlsAction::Finished => {
                        engine.finish_eof()?;
                        driver.drain().await?;
                        break;
                    }
                    HlsAction::WaitThenReload { role, delay, url } => {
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
                        let outcome = match driver
                            .manifest_with_interrupt(&url, blocking, blocking.is_some() || is_probe)
                            .await
                            .map_err(HlsClientError::from)
                        {
                            Err(HlsClientError::UnexpectedHttpStatus { status: 404 | 410 })
                                if is_probe =>
                            {
                                if !driver.running()? {
                                    break;
                                }
                                if let Some(layer) = driver.take_pending_layer() {
                                    engine.set_preferred_layer(layer);
                                }
                                if engine.variant_probe_url(role) == Some(&url) {
                                    engine.abandon_variant_probe(role);
                                }
                                continue;
                            }
                            Err(err) if is_probe => {
                                if !driver.running()? {
                                    break;
                                }
                                if let Some(layer) = driver.take_pending_layer() {
                                    engine.set_preferred_layer(layer);
                                }
                                if engine.variant_probe_url(role) != Some(&url) {
                                    continue;
                                }
                                return Err(err);
                            }
                            result => result?,
                        };
                        match outcome {
                            ManifestFetchOutcome::Ok { final_url, body } => {
                                if is_probe {
                                    if !driver.running()? {
                                        break;
                                    }
                                    if let Some(layer) = driver.take_pending_layer() {
                                        engine.set_preferred_layer(layer);
                                    }
                                    if engine.variant_probe_url(role) != Some(&url) {
                                        continue;
                                    }
                                }
                                engine.schedule_playlist_for(
                                    role,
                                    &final_url,
                                    playlist_text(&body)?,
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
                    }
                    HlsAction::FetchInit { role, init } => {
                        match driver
                            .segment(
                                &init.url,
                                init.byte_range.map(to_byte_slice_range),
                                SegmentKind::Initialization,
                                engine.track_input(role, MediaRequest::Init),
                            )
                            .await?
                        {
                            SegmentStreamOutcome::Completed => engine.note_init_fetched(role, init),
                            SegmentStreamOutcome::Missing => {
                                return Err(HlsClientError::UnexpectedHttpStatus { status: 404 });
                            }
                            SegmentStreamOutcome::Stopped => break,
                        }
                    }

                    HlsAction::FetchSegment {
                        role,
                        url,
                        msn,
                        byte_range,
                    } => {
                        match driver
                            .segment(
                                &url,
                                byte_range.map(to_byte_slice_range),
                                SegmentKind::Media,
                                engine.track_input(role, MediaRequest::Media(msn)),
                            )
                            .await?
                        {
                            SegmentStreamOutcome::Completed => {
                                engine.note_segment_fetched(role, msn)
                            }
                            SegmentStreamOutcome::Missing => {
                                engine.schedule_missing_segment(role, msn)?
                            }
                            SegmentStreamOutcome::Stopped => break,
                        }
                    }
                    HlsAction::FetchPart {
                        role,
                        url,
                        msn,
                        part,
                        byte_range,
                    } => {
                        match driver
                            .segment(
                                &url,
                                byte_range.map(to_byte_slice_range),
                                SegmentKind::Media,
                                engine.track_input(role, MediaRequest::Media(msn)),
                            )
                            .await?
                        {
                            SegmentStreamOutcome::Completed => {
                                engine.note_part_fetched(role, msn, part)
                            }
                            SegmentStreamOutcome::Missing => {
                                engine.schedule_missing_part(role, msn, part)?
                            }
                            SegmentStreamOutcome::Stopped => break,
                        }
                    }
                }
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            // Preserve the original failure while flushing the accepted ordered prefix.
            if !session.cancellation.is_cancelled() {
                let _ = driver.drain().await;
            }
            return Err(error);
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

fn playlist_text(body: &[u8]) -> HlsClientResult<&str> {
    std::str::from_utf8(body)
        .map_err(|_| HlsClientError::InvalidPlaylist("playlist response is not valid UTF-8"))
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
