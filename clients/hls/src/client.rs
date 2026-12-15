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
use hls_formats::types::ByteRange;
use mp4_adapter::{demux::Mp4FileInfo, errors::Mp4AdapterError, live::Fmp4StreamDemuxConfig};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::bytes::{Bytes, BytesMut};
use url::Url;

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
                    let body =
                        collect_body_per_chunk_timeout(&mut conn, max_playlist_bytes, idle_timeout)
                            .await?;
                    Ok::<(Url, Bytes), HlsClientError>((final_url, body))
                })
                .await?;
            let text = std::str::from_utf8(&bytes).map_err(|_| {
                HlsClientError::InvalidPlaylist("playlist response is not valid UTF-8")
            })?;
            engine.ingest_playlist_for(HlsTrackRole::Primary, &final_url, text)?
        };

        let mut delivery = DeliveryDriver::new(sink, session.delivery, false)?;
        let mut action = initial_action;

        'outer: loop {
            if session.cancellation.is_cancelled() {
                break;
            }
            if engine.take_layer_switch_pending() {
                action = engine.next_action();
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
                HlsAction::WaitThenReload {
                    role,
                    delay,
                    url: target,
                } => {
                    let sleep = tokio::time::sleep(delay);
                    tokio::pin!(sleep);
                    loop {
                        tokio::select! {
                            _ = session.cancellation.cancelled() => break 'outer,
                            command = recv_control(&mut control_rx) => {
                                match command {
                                    Some(ClientControl::Stop) => break 'outer,
                                    Some(ClientControl::SelectLayer(layer)) => {
                                        let next_layer = (!layer.is_empty()).then_some(layer);
                                        if engine.set_preferred_layer(next_layer) {
                                            let _ = engine.take_layer_switch_pending();
                                            action = engine.next_action();
                                            break;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            result = delivery.progress() => {
                                if result? == DeliveryProgress::ConsumerClosed {
                                    break 'outer;
                                }
                            }
                            _ = &mut sleep => {
                                action = HlsAction::FetchPlaylist { role, url: target };
                                break;
                            }
                        }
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
                    let (final_url, bytes) = match fetch_bytes_interruptible(
                        &http_client,
                        &target,
                        &self.config.extra_headers,
                        "application/vnd.apple.mpegurl, */*",
                        None,
                        is_blocking,
                        self.config.max_playlist_bytes,
                        head_timeout,
                        idle_timeout,
                        &mut engine,
                        &mut shared_tap,
                        session,
                        &mut control_rx,
                        &mut delivery,
                    )
                    .await?
                    {
                        FetchResult::Ok(url_out, b) => (url_out, b),
                        FetchResult::BlockingReloadRejected => {
                            action = engine.handle_blocking_reload_rejected(role);
                            continue;
                        }
                        FetchResult::NotFound => {
                            return Err(HlsClientError::UnexpectedHttpStatus { status: 404 });
                        }
                        FetchResult::Stopped => break 'outer,
                    };
                    let text = std::str::from_utf8(&bytes).map_err(|_| {
                        HlsClientError::InvalidPlaylist("playlist response is not valid UTF-8")
                    })?;
                    action = engine.ingest_playlist_for(role, &final_url, text)?;
                }
                HlsAction::FetchInit {
                    role,
                    url: target,
                    byte_range,
                } => {
                    let bytes = match fetch_bytes_interruptible(
                        &http_client,
                        &target,
                        &self.config.extra_headers,
                        "video/mp4, */*",
                        byte_range,
                        false,
                        self.config.max_segment_bytes,
                        idle_timeout,
                        idle_timeout,
                        &mut engine,
                        &mut shared_tap,
                        session,
                        &mut control_rx,
                        &mut delivery,
                    )
                    .await?
                    {
                        FetchResult::Ok(_, b) => b,
                        FetchResult::BlockingReloadRejected => unreachable!(),
                        FetchResult::NotFound => {
                            return Err(HlsClientError::UnexpectedHttpStatus { status: 404 });
                        }
                        FetchResult::Stopped => break 'outer,
                    };
                    if !push_and_offer(
                        &mut engine,
                        role,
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
                    engine.note_init_fetched(role, &target, byte_range, bytes.len());
                    action = engine.next_action();
                }
                HlsAction::FetchSegment {
                    role,
                    url: target,
                    msn,
                    byte_range,
                } => {
                    let bytes = match fetch_bytes_interruptible(
                        &http_client,
                        &target,
                        &self.config.extra_headers,
                        "video/mp4, */*",
                        byte_range,
                        false,
                        self.config.max_segment_bytes,
                        idle_timeout,
                        idle_timeout,
                        &mut engine,
                        &mut shared_tap,
                        session,
                        &mut control_rx,
                        &mut delivery,
                    )
                    .await?
                    {
                        FetchResult::Ok(_, b) => b,
                        FetchResult::BlockingReloadRejected => unreachable!(),
                        FetchResult::NotFound => {
                            action = engine.handle_missing_segment(role, msn);
                            continue;
                        }
                        FetchResult::Stopped => break 'outer,
                    };
                    if !push_and_offer(
                        &mut engine,
                        role,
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
                    engine.note_segment_fetched(role, msn);
                    action = engine.next_action();
                }
                HlsAction::FetchPart {
                    role,
                    url: target,
                    msn,
                    part,
                    byte_range,
                } => {
                    let bytes = match fetch_bytes_interruptible(
                        &http_client,
                        &target,
                        &self.config.extra_headers,
                        "video/mp4, */*",
                        byte_range,
                        false,
                        self.config.max_segment_bytes,
                        idle_timeout,
                        idle_timeout,
                        &mut engine,
                        &mut shared_tap,
                        session,
                        &mut control_rx,
                        &mut delivery,
                    )
                    .await?
                    {
                        FetchResult::Ok(_, b) => b,
                        FetchResult::BlockingReloadRejected => unreachable!(),
                        FetchResult::NotFound => {
                            action = engine.handle_missing_part(role, msn, part);
                            continue;
                        }
                        FetchResult::Stopped => break 'outer,
                    };
                    if !push_and_offer(
                        &mut engine,
                        role,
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
                    engine.note_part_fetched(role, msn, part);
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
            file_info: engine.combined_file_info(),
            boxes_received: engine.boxes_received(),
            frames_emitted: engine.frames_emitted(),
            bytes_received: engine.bytes_received(),
        })
    }
}

enum FetchResult {
    Ok(Url, Bytes),
    BlockingReloadRejected,
    NotFound,
    Stopped,
}

async fn collect_body_per_chunk_timeout<C: HttpClientConnection>(
    conn: &mut C,
    max_bytes: usize,
    chunk_idle_timeout: Duration,
) -> HlsClientResult<Bytes> {
    let mut acc = BytesMut::new();
    loop {
        let next = timeout(chunk_idle_timeout, conn.next_body_chunk())
            .await
            .map_err(|_| HlsClientError::ReadIdleTimeout(chunk_idle_timeout))??;
        let Some(chunk) = next else {
            return Ok(acc.freeze());
        };
        if acc.len().saturating_add(chunk.len()) > max_bytes {
            return Err(
                client_utils::errors::ClientUtilsError::HttpProtocol(format!(
                    "HTTP response body exceeded max_bytes ({max_bytes})"
                ))
                .into(),
            );
        }
        acc.extend_from_slice(&chunk);
    }
}

fn slice_for_byte_range(
    status: u16,
    body: Bytes,
    byte_range: Option<ByteRange>,
) -> HlsClientResult<Bytes> {
    let Some(br) = byte_range else {
        return Ok(body);
    };
    let expected_len = usize::try_from(br.length).map_err(|_| {
        HlsClientError::InvalidPlaylist("BYTERANGE length exceeds addressable memory")
    })?;
    if status == 206 {
        if body.len() != expected_len {
            return Err(
                client_utils::errors::ClientUtilsError::HttpProtocol(format!(
                    "HTTP 206 Partial Content length {} did not match requested BYTERANGE {}",
                    body.len(),
                    expected_len
                ))
                .into(),
            );
        }
        return Ok(body);
    }
    let start = usize::try_from(br.offset.unwrap_or(0)).map_err(|_| {
        HlsClientError::InvalidPlaylist("BYTERANGE offset exceeds addressable memory")
    })?;
    let end = start
        .checked_add(expected_len)
        .ok_or(HlsClientError::InvalidPlaylist(
            "BYTERANGE start+length overflow",
        ))?;
    if end > body.len() {
        return Err(
            client_utils::errors::ClientUtilsError::HttpProtocol(format!(
                "HTTP 200 body ({} B) shorter than requested BYTERANGE ({}..{})",
                body.len(),
                start,
                end
            ))
            .into(),
        );
    }
    Ok(body.slice(start..end))
}

#[allow(clippy::too_many_arguments)]
async fn fetch_bytes_interruptible<B: HttpClientBackend, T: WireTap, S: FrameSink>(
    http_client: &HttpClient<B>,
    target: &Url,
    extra_headers: &[(String, String)],
    accept: &str,
    byte_range: Option<ByteRange>,
    is_blocking_playlist: bool,
    max_bytes: usize,
    head_timeout: Duration,
    chunk_idle_timeout: Duration,
    engine: &mut HlsPullEngine,
    shared_tap: &mut Arc<Mutex<T>>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    delivery: &mut DeliveryDriver<&mut S>,
) -> HlsClientResult<FetchResult> {
    let mut headers = Vec::with_capacity(extra_headers.len() + 2);
    headers.push(("Accept".to_owned(), accept.to_owned()));
    if let Some(br) = byte_range {
        let start = br.offset.unwrap_or(0);
        let end = start.saturating_add(br.length.saturating_sub(1));
        headers.push(("Range".to_owned(), format!("bytes={start}-{end}")));
    }
    headers.extend(extra_headers.iter().cloned());

    let head_fut = timeout(
        head_timeout,
        http_client.execute_with_tap(
            target,
            HttpMethod::Get,
            headers,
            Bytes::new(),
            shared_tap.clone(),
        ),
    );
    tokio::pin!(head_fut);
    let (final_url, head, mut conn) = loop {
        tokio::select! {
            _ = session.cancellation.cancelled() => return Ok(FetchResult::Stopped),
            command = recv_control(control_rx) => {
                match command {
                    Some(ClientControl::Stop) => return Ok(FetchResult::Stopped),
                    Some(ClientControl::SelectLayer(layer)) => {
                        let next_layer = (!layer.is_empty()).then_some(layer);
                        let _ = engine.set_preferred_layer(next_layer);
                    }
                    _ => {}
                }
            }
            result = delivery.progress() => {
                if result? == DeliveryProgress::ConsumerClosed {
                    return Ok(FetchResult::Stopped);
                }
            }
            res = &mut head_fut => {
                break res.map_err(|_| HlsClientError::ReadIdleTimeout(head_timeout))??;
            }
        }
    };

    if head.status == 404 {
        return Ok(FetchResult::NotFound);
    }
    if is_blocking_playlist && matches!(head.status, 400 | 501) {
        return Ok(FetchResult::BlockingReloadRejected);
    }
    let status_ok = head.status == 200 || (byte_range.is_some() && head.status == 206);
    if !status_ok {
        return Err(HlsClientError::UnexpectedHttpStatus {
            status: head.status,
        });
    }

    let mut acc = BytesMut::new();
    loop {
        let next_chunk = {
            let chunk_fut = timeout(chunk_idle_timeout, conn.next_body_chunk());
            tokio::pin!(chunk_fut);
            loop {
                tokio::select! {
                    _ = session.cancellation.cancelled() => return Ok(FetchResult::Stopped),
                    command = recv_control(control_rx) => {
                        match command {
                            Some(ClientControl::Stop) => return Ok(FetchResult::Stopped),
                            Some(ClientControl::SelectLayer(layer)) => {
                                let next_layer = (!layer.is_empty()).then_some(layer);
                                let _ = engine.set_preferred_layer(next_layer);
                            }
                            _ => {}
                        }
                    }
                    result = delivery.progress() => {
                        if result? == DeliveryProgress::ConsumerClosed {
                            return Ok(FetchResult::Stopped);
                        }
                    }
                    res = &mut chunk_fut => {
                        break res.map_err(|_| HlsClientError::ReadIdleTimeout(chunk_idle_timeout))??;
                    }
                }
            }
        };
        let Some(chunk) = next_chunk else {
            break;
        };
        if acc.len().saturating_add(chunk.len()) > max_bytes {
            return Err(
                client_utils::errors::ClientUtilsError::HttpProtocol(format!(
                    "HTTP response body exceeded max_bytes ({max_bytes})"
                ))
                .into(),
            );
        }
        acc.extend_from_slice(&chunk);
    }

    let sliced = slice_for_byte_range(head.status, acc.freeze(), byte_range)?;
    Ok(FetchResult::Ok(final_url, sliced))
}

#[allow(clippy::too_many_arguments)]
async fn push_and_offer<T: WireTap, S: FrameSink>(
    engine: &mut HlsPullEngine,
    role: HlsTrackRole,
    bytes: &[u8],
    batch: &mut Vec<client_utils::sink::SequencedMediaFrame>,
    shared_tap: &mut Arc<Mutex<T>>,
    delivery: &mut DeliveryDriver<&mut S>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
) -> HlsClientResult<bool> {
    batch.clear();
    let had_video = engine
        .combined_file_info()
        .is_some_and(|i| i.video_codec.is_some());
    engine.push_media_bytes_for(role, bytes, Instant::now(), shared_tap, batch)?;
    if !engine.is_at_box_boundary(role) {
        return Err(HlsClientError::Mp4Adapter(
            Mp4AdapterError::InvalidFragment(
                "truncated ISO BMFF box at end of HLS response".into(),
            ),
        ));
    }
    if !had_video
        && let Some(info) = engine.combined_file_info()
        && info.video_codec.is_some()
    {
        delivery.set_video_track(true);
    }
    for item in batch.drain(..) {
        while !delivery.can_accept(&item) {
            tokio::select! {
                _ = session.cancellation.cancelled() => return Ok(false),
                command = recv_control(control_rx) => {
                    match command {
                        Some(ClientControl::Stop) => return Ok(false),
                        Some(ClientControl::SelectLayer(layer)) => {
                            let next_layer = (!layer.is_empty()).then_some(layer);
                            let _ = engine.set_preferred_layer(next_layer);
                        }
                        _ => {}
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
