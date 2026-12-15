//! Async MPEG-DASH & LL-DASH CTE pull client (`DashClient`) with dual HTTP backends and `WireTap`.

use std::{
    fmt,
    marker::PhantomData,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use client_utils::{
    http::{
        DefaultHttpBackend, HttpClient, HttpClientBackend, HttpClientConfig, HttpClientConnection,
        HttpMethod,
    },
    sink::{ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SessionOptions},
    tap::{NoopTap, WireTap},
};
use mp4_adapter::{demux::Mp4FileInfo, errors::Mp4AdapterError, live::Fmp4StreamDemuxConfig};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::bytes::{Bytes, BytesMut};
use url::Url;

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
    pub chunks_received: u64,
    pub file_info: Option<Mp4FileInfo>,
    pub boxes_received: u64,
    pub frames_emitted: u64,
    pub bytes_received: u64,
}

impl fmt::Debug for DashPullReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DashPullReport")
            .field("final_url", &self.final_url.as_str())
            .field("manifests_fetched", &self.manifests_fetched)
            .field("segments_fetched", &self.segments_fetched)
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

        let mut engine =
            DashPullEngine::new(mode, self.config.preferred_layer.clone(), self.config.demux);
        let mut batch = Vec::with_capacity(16);
        let idle_timeout = self.config.read_idle_timeout;

        // Bound initial manifest fetch & probe under `session.setup` with per-chunk `read_idle_timeout`.
        let initial_action = {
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
                    let mut acc = BytesMut::new();
                    while let Some(chunk) =
                        timeout(idle_timeout, conn.next_body_chunk())
                            .await
                            .map_err(|_| DashClientError::ReadIdleTimeout(idle_timeout))??
                    {
                        if acc.len().saturating_add(chunk.len()) > max_manifest_bytes {
                            return Err(client_utils::errors::ClientUtilsError::HttpProtocol(
                                format!("MPD response exceeded max_bytes ({max_manifest_bytes})"),
                            )
                            .into());
                        }
                        acc.extend_from_slice(&chunk);
                    }
                    Ok::<(Url, Bytes), DashClientError>((final_url, acc.freeze()))
                })
                .await?;
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| DashClientError::InvalidManifest("MPD response is not valid UTF-8"))?;
            engine.ingest_manifest_at(&final_url, text, now_unix_ms())?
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
                DashAction::Finished => {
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
                DashAction::WaitThenReload { delay, url: target } => {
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
                                action = DashAction::FetchManifest(target);
                                break;
                            }
                        }
                    }
                }
                DashAction::FetchManifest(target) => {
                    let (final_url, bytes) = match fetch_bytes_interruptible(
                        &http_client,
                        &target,
                        &self.config.extra_headers,
                        "application/dash+xml, */*",
                        self.config.max_manifest_bytes,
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
                        FetchResult::NotFound => {
                            return Err(DashClientError::UnexpectedHttpStatus { status: 404 });
                        }
                        FetchResult::Stopped => break 'outer,
                    };
                    let text = std::str::from_utf8(&bytes).map_err(|_| {
                        DashClientError::InvalidManifest("MPD response is not valid UTF-8")
                    })?;
                    action = engine.ingest_manifest_at(&final_url, text, now_unix_ms())?;
                }
                DashAction::FetchInit { role, url: target } => {
                    let bytes = match fetch_bytes_interruptible(
                        &http_client,
                        &target,
                        &self.config.extra_headers,
                        "video/mp4, audio/mp4, */*",
                        self.config.max_segment_bytes,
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
                        FetchResult::NotFound => {
                            return Err(DashClientError::UnexpectedHttpStatus { status: 404 });
                        }
                        FetchResult::Stopped => break 'outer,
                    };
                    if !push_and_offer(
                        &mut engine,
                        role,
                        &bytes,
                        true,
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
                    engine.note_init_fetched(role, &target, bytes.len());
                    action = engine.next_action();
                }
                DashAction::FetchSegment {
                    role,
                    url: target,
                    number,
                    chunked,
                } => {
                    if chunked {
                        match stream_segment_chunks(
                            &http_client,
                            role,
                            &target,
                            &self.config.extra_headers,
                            self.config.max_segment_bytes,
                            idle_timeout,
                            &mut engine,
                            &mut batch,
                            &mut shared_tap,
                            &mut delivery,
                            session,
                            &mut control_rx,
                        )
                        .await?
                        {
                            StreamOutcome::Completed => {
                                engine.note_segment_fetched(role, number);
                                action = engine.next_action();
                            }
                            StreamOutcome::NotFound => {
                                action = engine.handle_missing_segment(role, number);
                            }
                            StreamOutcome::Stopped => break 'outer,
                        }
                    } else {
                        let bytes = match fetch_bytes_interruptible(
                            &http_client,
                            &target,
                            &self.config.extra_headers,
                            "video/mp4, audio/mp4, */*",
                            self.config.max_segment_bytes,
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
                            FetchResult::NotFound => {
                                action = engine.handle_missing_segment(role, number);
                                continue;
                            }
                            FetchResult::Stopped => break 'outer,
                        };
                        if !push_and_offer(
                            &mut engine,
                            role,
                            &bytes,
                            true,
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
                        engine.note_segment_fetched(role, number);
                        action = engine.next_action();
                    }
                }
            }
        }

        let final_url = engine
            .manifest_url()
            .cloned()
            .unwrap_or_else(|| url.clone());
        Ok(DashPullReport {
            final_url,
            manifests_fetched: engine.manifests_fetched(),
            segments_fetched: engine.segments_fetched(),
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

enum FetchResult {
    Ok(Url, Bytes),
    NotFound,
    Stopped,
}

enum StreamOutcome {
    Completed,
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
    engine: &mut DashPullEngine,
    shared_tap: &mut Arc<Mutex<T>>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    delivery: &mut DeliveryDriver<&mut S>,
) -> DashClientResult<FetchResult> {
    let mut headers = Vec::with_capacity(extra_headers.len() + 1);
    headers.push(("Accept".to_owned(), accept.to_owned()));
    headers.extend(extra_headers.iter().cloned());

    let head_fut = timeout(
        idle_timeout,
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
                break res.map_err(|_| DashClientError::ReadIdleTimeout(idle_timeout))??;
            }
        }
    };

    if head.status == 404 {
        return Ok(FetchResult::NotFound);
    }
    if head.status != 200 {
        return Err(DashClientError::UnexpectedHttpStatus {
            status: head.status,
        });
    }

    let mut acc = BytesMut::new();
    loop {
        let next_chunk = {
            let chunk_fut = timeout(idle_timeout, conn.next_body_chunk());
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
                        break res.map_err(|_| DashClientError::ReadIdleTimeout(idle_timeout))??;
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

    Ok(FetchResult::Ok(final_url, acc.freeze()))
}

#[allow(clippy::too_many_arguments)]
async fn stream_segment_chunks<B: HttpClientBackend, T: WireTap, S: FrameSink>(
    http_client: &HttpClient<B>,
    role: DashTrackRole,
    target: &Url,
    extra_headers: &[(String, String)],
    max_bytes: usize,
    idle_timeout: Duration,
    engine: &mut DashPullEngine,
    batch: &mut Vec<client_utils::sink::SequencedMediaFrame>,
    shared_tap: &mut Arc<Mutex<T>>,
    delivery: &mut DeliveryDriver<&mut S>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
) -> DashClientResult<StreamOutcome> {
    let mut headers = Vec::with_capacity(extra_headers.len() + 1);
    headers.push(("Accept".to_owned(), "video/mp4, audio/mp4, */*".to_owned()));
    headers.extend(extra_headers.iter().cloned());

    let head_fut = timeout(
        idle_timeout,
        http_client.execute_with_tap(
            target,
            HttpMethod::Get,
            headers,
            Bytes::new(),
            shared_tap.clone(),
        ),
    );
    tokio::pin!(head_fut);
    let (_, head, mut conn) = loop {
        tokio::select! {
            _ = session.cancellation.cancelled() => return Ok(StreamOutcome::Stopped),
            command = recv_control(control_rx) => {
                match command {
                    Some(ClientControl::Stop) => return Ok(StreamOutcome::Stopped),
                    Some(ClientControl::SelectLayer(layer)) => {
                        let next_layer = (!layer.is_empty()).then_some(layer);
                        let _ = engine.set_preferred_layer(next_layer);
                    }
                    _ => {}
                }
            }
            result = delivery.progress() => {
                if result? == DeliveryProgress::ConsumerClosed {
                    return Ok(StreamOutcome::Stopped);
                }
            }
            res = &mut head_fut => {
                break res.map_err(|_| DashClientError::ReadIdleTimeout(idle_timeout))??;
            }
        }
    };

    if head.status == 404 {
        return Ok(StreamOutcome::NotFound);
    }
    if head.status != 200 {
        return Err(DashClientError::UnexpectedHttpStatus {
            status: head.status,
        });
    }

    let mut total_bytes = 0usize;
    loop {
        let next_chunk = {
            let chunk_fut = timeout(idle_timeout, conn.next_body_chunk());
            tokio::pin!(chunk_fut);
            loop {
                tokio::select! {
                    _ = session.cancellation.cancelled() => return Ok(StreamOutcome::Stopped),
                    command = recv_control(control_rx) => {
                        match command {
                            Some(ClientControl::Stop) => return Ok(StreamOutcome::Stopped),
                            Some(ClientControl::SelectLayer(layer)) => {
                                let next_layer = (!layer.is_empty()).then_some(layer);
                                let _ = engine.set_preferred_layer(next_layer);
                            }
                            _ => {}
                        }
                    }
                    result = delivery.progress() => {
                        if result? == DeliveryProgress::ConsumerClosed {
                            return Ok(StreamOutcome::Stopped);
                        }
                    }
                    res = &mut chunk_fut => {
                        break res.map_err(|_| DashClientError::ReadIdleTimeout(idle_timeout))??;
                    }
                }
            }
        };

        let Some(chunk) = next_chunk else {
            if !engine.is_at_box_boundary(role) {
                return Err(DashClientError::Mp4Adapter(
                    Mp4AdapterError::InvalidFragment(
                        "truncated ISO BMFF box at end of chunked DASH segment".into(),
                    ),
                ));
            }
            return Ok(StreamOutcome::Completed);
        };
        total_bytes = total_bytes.saturating_add(chunk.len());
        if total_bytes > max_bytes {
            return Err(
                client_utils::errors::ClientUtilsError::HttpProtocol(format!(
                    "DASH segment exceeded max_bytes ({max_bytes})"
                ))
                .into(),
            );
        }
        engine.note_chunk_received();
        if !push_and_offer(
            engine, role, &chunk, false, batch, shared_tap, delivery, session, control_rx,
        )
        .await?
        {
            return Ok(StreamOutcome::Stopped);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn push_and_offer<T: WireTap, S: FrameSink>(
    engine: &mut DashPullEngine,
    role: DashTrackRole,
    bytes: &[u8],
    require_box_boundary: bool,
    batch: &mut Vec<client_utils::sink::SequencedMediaFrame>,
    shared_tap: &mut Arc<Mutex<T>>,
    delivery: &mut DeliveryDriver<&mut S>,
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
) -> DashClientResult<bool> {
    batch.clear();
    let had_video = engine
        .combined_file_info()
        .is_some_and(|i| i.video_codec.is_some());
    engine.push_media_bytes_for(role, bytes, Instant::now(), shared_tap, batch)?;
    if require_box_boundary && !engine.is_at_box_boundary(role) {
        return Err(DashClientError::Mp4Adapter(
            Mp4AdapterError::InvalidFragment(
                "truncated ISO BMFF box at end of DASH response".into(),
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
