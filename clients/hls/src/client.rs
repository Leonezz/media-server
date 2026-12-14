//! Async HLS & Low-Latency HLS pull client (`HlsClient`) with dual HTTP backends and `WireTap`.

use std::{
    fmt,
    marker::PhantomData,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use client_utils::{
    http::{
        DefaultHttpBackend, HttpClient, HttpClientBackend, HttpClientConfig, HttpClientConnection,
        HttpMethod,
    },
    sink::{ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SessionOptions},
    tap::{NoopTap, WireTap},
};
use mp4_adapter::{demux::Mp4FileInfo, live::Fmp4StreamDemuxConfig};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::bytes::Bytes;
use url::Url;

use crate::{
    engine::{HlsAction, HlsPullEngine, HlsPullMode},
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
    pub file_info: Option<Mp4FileInfo>,
    pub boxes_received: u64,
    pub frames_emitted: u64,
    pub bytes_received: u64,
}

impl fmt::Debug for HlsPullReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlsPullReport")
            .field("final_url", &self.final_url.as_str())
            .field("playlists_fetched", &self.playlists_fetched)
            .field("segments_fetched", &self.segments_fetched)
            .field("parts_fetched", &self.parts_fetched)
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

        let mut engine =
            HlsPullEngine::new(mode, self.config.preferred_layer.clone(), self.config.demux);
        let mut batch = Vec::with_capacity(16);
        let idle_timeout = self.config.read_idle_timeout;

        // Bound initial playlist fetch & probe under `session.setup` so Cancel/Stop aborts setup promptly.
        let initial_action = {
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
                    let body = timeout(idle_timeout, conn.collect_body(max_playlist_bytes))
                        .await
                        .map_err(|_| HlsClientError::ReadIdleTimeout(idle_timeout))??;
                    Ok::<(Url, Bytes), HlsClientError>((final_url, body))
                })
                .await?;
            let text = std::str::from_utf8(&bytes).map_err(|_| {
                HlsClientError::InvalidPlaylist("playlist response is not valid UTF-8")
            })?;
            engine.ingest_playlist(&final_url, text)?
        };

        let mut delivery = DeliveryDriver::new(sink, session.delivery, false)?;
        let mut action = initial_action;

        'outer: loop {
            if session.cancellation.is_cancelled() {
                break;
            }
            match action {
                HlsAction::Finished => {
                    engine.finish_eof()?;
                    let drain = delivery.drain(false);
                    tokio::pin!(drain);
                    loop {
                        tokio::select! {
                            _ = session.cancellation.cancelled() => break 'outer,
                            command = recv_control(&mut control_rx) => {
                                if command == Some(ClientControl::Stop) {
                                    break 'outer;
                                }
                            }
                            result = &mut drain => {
                                result?;
                                break 'outer;
                            }
                        }
                    }
                }
                HlsAction::WaitThenReload { delay, url: target } => {
                    let sleep = tokio::time::sleep(delay);
                    tokio::pin!(sleep);
                    loop {
                        tokio::select! {
                            _ = session.cancellation.cancelled() => break 'outer,
                            command = recv_control(&mut control_rx) => {
                                if command == Some(ClientControl::Stop) {
                                    break 'outer;
                                }
                            }
                            result = delivery.progress() => {
                                if result? == DeliveryProgress::ConsumerClosed {
                                    break 'outer;
                                }
                            }
                            _ = &mut sleep => {
                                action = HlsAction::FetchPlaylist(target);
                                break;
                            }
                        }
                    }
                }
                HlsAction::FetchPlaylist(target) => {
                    let (final_url, bytes) = match fetch_bytes_interruptible(
                        &http_client,
                        &target,
                        &self.config.extra_headers,
                        "application/vnd.apple.mpegurl, */*",
                        self.config.max_playlist_bytes,
                        idle_timeout,
                        &mut shared_tap,
                        session,
                        &mut control_rx,
                        &mut delivery,
                    )
                    .await?
                    {
                        FetchResult::Ok(url_out, b) => (url_out, b),
                        FetchResult::NotFound => {
                            return Err(HlsClientError::UnexpectedHttpStatus { status: 404 });
                        }
                        FetchResult::Stopped => break 'outer,
                    };
                    let text = std::str::from_utf8(&bytes).map_err(|_| {
                        HlsClientError::InvalidPlaylist("playlist response is not valid UTF-8")
                    })?;
                    action = engine.ingest_playlist(&final_url, text)?;
                }
                HlsAction::FetchInit(target) => {
                    let bytes = match fetch_bytes_interruptible(
                        &http_client,
                        &target,
                        &self.config.extra_headers,
                        "video/mp4, */*",
                        self.config.max_segment_bytes,
                        idle_timeout,
                        &mut shared_tap,
                        session,
                        &mut control_rx,
                        &mut delivery,
                    )
                    .await?
                    {
                        FetchResult::Ok(_, b) => b,
                        FetchResult::NotFound => {
                            return Err(HlsClientError::UnexpectedHttpStatus { status: 404 });
                        }
                        FetchResult::Stopped => break 'outer,
                    };
                    engine.note_init_fetched(bytes.len());
                    if !push_and_offer(
                        &mut engine,
                        &bytes,
                        &mut batch,
                        &mut shared_tap,
                        &mut delivery,
                        session,
                        &mut control_rx,
                    )
                    .await?
                    {
                        break 'outer;
                    }
                    action = engine.next_action();
                }
                HlsAction::FetchSegment { url: target, msn } => {
                    let bytes = match fetch_bytes_interruptible(
                        &http_client,
                        &target,
                        &self.config.extra_headers,
                        "video/mp4, */*",
                        self.config.max_segment_bytes,
                        idle_timeout,
                        &mut shared_tap,
                        session,
                        &mut control_rx,
                        &mut delivery,
                    )
                    .await?
                    {
                        FetchResult::Ok(_, b) => b,
                        FetchResult::NotFound => {
                            action = engine.handle_missing_part();
                            continue;
                        }
                        FetchResult::Stopped => break 'outer,
                    };
                    engine.note_segment_fetched(msn);
                    if !push_and_offer(
                        &mut engine,
                        &bytes,
                        &mut batch,
                        &mut shared_tap,
                        &mut delivery,
                        session,
                        &mut control_rx,
                    )
                    .await?
                    {
                        break 'outer;
                    }
                    action = engine.next_action();
                }
                HlsAction::FetchPart {
                    url: target,
                    msn,
                    part,
                } => {
                    let bytes = match fetch_bytes_interruptible(
                        &http_client,
                        &target,
                        &self.config.extra_headers,
                        "video/mp4, */*",
                        self.config.max_segment_bytes,
                        idle_timeout,
                        &mut shared_tap,
                        session,
                        &mut control_rx,
                        &mut delivery,
                    )
                    .await?
                    {
                        FetchResult::Ok(_, b) => b,
                        FetchResult::NotFound => {
                            action = engine.handle_missing_part();
                            continue;
                        }
                        FetchResult::Stopped => break 'outer,
                    };
                    engine.note_part_fetched(msn, part);
                    if !push_and_offer(
                        &mut engine,
                        &bytes,
                        &mut batch,
                        &mut shared_tap,
                        &mut delivery,
                        session,
                        &mut control_rx,
                    )
                    .await?
                    {
                        break 'outer;
                    }
                    action = engine.next_action();
                }
            }
        }

        let final_url = engine.media_url().cloned().unwrap_or_else(|| url.clone());
        Ok(HlsPullReport {
            final_url,
            playlists_fetched: engine.playlists_fetched(),
            segments_fetched: engine.segments_fetched(),
            parts_fetched: engine.parts_fetched(),
            file_info: engine.file_info().cloned(),
            boxes_received: engine.boxes_received(),
            frames_emitted: engine.frames_emitted(),
            bytes_received: engine.bytes_received(),
        })
    }
}

enum FetchResult {
    Ok(Url, Bytes),
    NotFound,
    Stopped,
}

#[allow(clippy::too_many_arguments)]
async fn fetch_bytes_interruptible<B: HttpClientBackend, T: WireTap, S: FrameSink>(
    http_client: &HttpClient<B>,
    target: &Url,
    extra_headers: &[(String, String)],
    accept: &str,
    max_bytes: usize,
    idle_timeout: Duration,
    shared_tap: &mut Arc<Mutex<T>>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    delivery: &mut DeliveryDriver<&mut S>,
) -> HlsClientResult<FetchResult> {
    let mut headers = Vec::with_capacity(extra_headers.len() + 1);
    headers.push(("Accept".to_owned(), accept.to_owned()));
    headers.extend(extra_headers.iter().cloned());

    let fut = async {
        let (final_url, head, mut conn) = http_client
            .execute_with_tap(
                target,
                HttpMethod::Get,
                headers,
                Bytes::new(),
                shared_tap.clone(),
            )
            .await?;
        if head.status == 404 {
            return Ok(FetchResult::NotFound);
        }
        if head.status != 200 {
            return Err(HlsClientError::UnexpectedHttpStatus {
                status: head.status,
            });
        }
        let body = conn.collect_body(max_bytes).await?;
        Ok::<FetchResult, HlsClientError>(FetchResult::Ok(final_url, body))
    };

    let timed = timeout(idle_timeout, fut);
    tokio::pin!(timed);
    loop {
        tokio::select! {
            _ = session.cancellation.cancelled() => return Ok(FetchResult::Stopped),
            command = recv_control(control_rx) => {
                if command == Some(ClientControl::Stop) {
                    return Ok(FetchResult::Stopped);
                }
            }
            result = delivery.progress() => {
                if result? == DeliveryProgress::ConsumerClosed {
                    return Ok(FetchResult::Stopped);
                }
            }
            res = &mut timed => {
                return res.map_err(|_| HlsClientError::ReadIdleTimeout(idle_timeout))?;
            }
        }
    }
}

async fn push_and_offer<T: WireTap, S: FrameSink>(
    engine: &mut HlsPullEngine,
    bytes: &[u8],
    batch: &mut Vec<client_utils::sink::SequencedMediaFrame>,
    shared_tap: &mut Arc<Mutex<T>>,
    delivery: &mut DeliveryDriver<&mut S>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
) -> HlsClientResult<bool> {
    batch.clear();
    let had_info = engine.file_info().is_some();
    engine.push_media_bytes(bytes, Instant::now(), shared_tap, batch)?;
    if !had_info
        && let Some(info) = engine.file_info()
        && info.video_codec.is_some()
    {
        delivery.set_video_track(true);
    }
    for item in batch.drain(..) {
        while !delivery.can_accept(&item) {
            tokio::select! {
                _ = session.cancellation.cancelled() => return Ok(false),
                command = recv_control(control_rx) => {
                    if command == Some(ClientControl::Stop) {
                        return Ok(false);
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
    }
    Ok(true)
}

async fn recv_control(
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
