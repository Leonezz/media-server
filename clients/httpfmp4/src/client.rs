//! Async HTTP/HTTPS-fMP4 pull client (`HttpFmp4Client`).

use std::{
    fmt,
    marker::PhantomData,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use client_utils::{
    http::{
        DefaultHttpBackend, HttpClient, HttpClientBackend, HttpClientConfig, HttpClientConnection,
        HttpMethod, HttpResponseHead,
    },
    sink::{ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SessionOptions},
    tap::{NoopTap, WireTap},
};
use mp4_adapter::{demux::Mp4FileInfo, live::Fmp4StreamDemuxConfig};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::bytes::Bytes;
use url::Url;

use crate::{
    engine::HttpFmp4DemuxEngine,
    errors::{HttpFmp4ClientError, HttpFmp4ClientResult},
};

#[derive(Clone)]
pub struct HttpFmp4ClientConfig {
    pub session: SessionOptions,
    pub http: HttpClientConfig,
    pub read_idle_timeout: Duration,
    pub extra_headers: Vec<(String, String)>,
    pub demux: Fmp4StreamDemuxConfig,
}

impl fmt::Debug for HttpFmp4ClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpFmp4ClientConfig")
            .field("http", &self.http)
            .field("read_idle_timeout", &self.read_idle_timeout)
            .field("demux", &self.demux)
            .finish_non_exhaustive()
    }
}

impl Default for HttpFmp4ClientConfig {
    fn default() -> Self {
        Self {
            session: SessionOptions::default(),
            http: HttpClientConfig::default(),
            read_idle_timeout: Duration::from_secs(15),
            extra_headers: Vec::new(),
            demux: Fmp4StreamDemuxConfig::default(),
        }
    }
}

#[derive(Clone)]
pub struct HttpFmp4PullReport {
    pub final_url: Url,
    pub response_head: HttpResponseHead,
    pub file_info: Option<Mp4FileInfo>,
    pub boxes_received: u64,
    pub frames_emitted: u64,
    pub bytes_received: u64,
}

impl fmt::Debug for HttpFmp4PullReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpFmp4PullReport")
            .field("status", &self.response_head.status)
            .field("boxes_received", &self.boxes_received)
            .field("frames_emitted", &self.frames_emitted)
            .field("bytes_received", &self.bytes_received)
            .finish_non_exhaustive()
    }
}

pub struct HttpFmp4Client<B: HttpClientBackend = DefaultHttpBackend, T: WireTap = NoopTap> {
    config: HttpFmp4ClientConfig,
    tap: T,
    _backend: PhantomData<B>,
}

impl<B: HttpClientBackend> Default for HttpFmp4Client<B, NoopTap> {
    fn default() -> Self {
        Self::new(HttpFmp4ClientConfig::default())
    }
}

impl<B: HttpClientBackend> HttpFmp4Client<B, NoopTap> {
    pub fn new(config: HttpFmp4ClientConfig) -> Self {
        Self {
            config,
            tap: NoopTap,
            _backend: PhantomData,
        }
    }
}

impl<B: HttpClientBackend, T: WireTap> HttpFmp4Client<B, T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> HttpFmp4Client<B, T2> {
        HttpFmp4Client {
            config: self.config,
            tap,
            _backend: PhantomData,
        }
    }

    #[inline]
    pub fn config(&self) -> &HttpFmp4ClientConfig {
        &self.config
    }

    /// Pull an HTTP/HTTPS-fMP4 live stream into `sink` without a control channel.
    pub async fn pull_into_sink<S: FrameSink>(
        self,
        url: &Url,
        sink: &mut S,
    ) -> HttpFmp4ClientResult<HttpFmp4PullReport> {
        self.pull(url, sink, None).await
    }

    /// Pull an HTTP/HTTPS-fMP4 live stream into `sink`, driving chunked body I/O, Sans-I/O fMP4
    /// demuxing, [`WireTap`] emission, and optional [`ClientControl`] commands in a single loop.
    pub async fn pull<S: FrameSink>(
        self,
        url: &Url,
        sink: &mut S,
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> HttpFmp4ClientResult<HttpFmp4PullReport> {
        let mut headers = Vec::with_capacity(self.config.extra_headers.len() + 1);
        headers.push(("Accept".to_owned(), "video/mp4, */*".to_owned()));
        headers.extend(self.config.extra_headers.iter().cloned());

        let http_client = HttpClient::<B>::new(self.config.http.clone(), url)?;
        let mut shared_tap = Arc::new(Mutex::new(self.tap));
        let session = &self.config.session;
        let (final_url, response_head, mut conn) = session
            .setup(
                &mut control_rx,
                http_client.execute_with_tap(
                    url,
                    HttpMethod::Get,
                    headers,
                    Bytes::new(),
                    shared_tap.clone(),
                ),
            )
            .await?;

        if response_head.status != 200 {
            return Err(HttpFmp4ClientError::UnexpectedHttpStatus {
                status: response_head.status,
            });
        }

        let mut demux = HttpFmp4DemuxEngine::new(self.config.demux);
        let mut batch = Vec::with_capacity(16);
        let idle_timeout = self.config.read_idle_timeout;
        let mut delivery = DeliveryDriver::new(sink, session.delivery, false)?;

        'body: loop {
            let read = timeout(idle_timeout, conn.next_body_chunk());
            tokio::pin!(read);
            let chunk = loop {
                tokio::select! {
                    _ = session.cancellation.cancelled() => break 'body,
                    command = recv_control(&mut control_rx) => {
                        if command == Some(ClientControl::Stop) {
                            break 'body;
                        }
                    }
                    result = delivery.progress() => {
                        if result? == DeliveryProgress::ConsumerClosed {
                            break 'body;
                        }
                    }
                    result = &mut read => {
                        break result.map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(idle_timeout))??;
                    }
                }
            };
            let Some(chunk) = chunk else {
                demux.finish_eof()?;
                let drain = delivery.drain(false);
                tokio::pin!(drain);
                loop {
                    tokio::select! {
                        _ = session.cancellation.cancelled() => break 'body,
                        command = recv_control(&mut control_rx) => {
                            if command == Some(ClientControl::Stop) {
                                break 'body;
                            }
                        }
                        result = &mut drain => {
                            result?;
                            break 'body;
                        }
                    }
                }
            };

            if chunk.is_empty() {
                continue;
            }
            batch.clear();
            let had_info = demux.file_info().is_some();
            demux.push_bytes(&chunk, Instant::now(), &mut shared_tap, &mut batch)?;
            if !had_info
                && let Some(info) = demux.file_info()
                && info.video_codec.is_some()
            {
                delivery.set_video_track(true);
            }
            for item in batch.drain(..) {
                while !delivery.can_accept(&item) {
                    tokio::select! {
                        _ = session.cancellation.cancelled() => break 'body,
                        command = recv_control(&mut control_rx) => {
                            if command == Some(ClientControl::Stop) {
                                break 'body;
                            }
                        }
                        result = delivery.progress() => {
                            if result? == DeliveryProgress::ConsumerClosed {
                                break 'body;
                            }
                        }
                    }
                }
                delivery.offer(item)?;
            }
        }

        Ok(HttpFmp4PullReport {
            final_url,
            response_head,
            file_info: demux.file_info().cloned(),
            boxes_received: demux.boxes_received(),
            frames_emitted: demux.frames_emitted(),
            bytes_received: demux.bytes_received(),
        })
    }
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
