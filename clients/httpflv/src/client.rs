//! Thin single-loop async HTTP/HTTPS-FLV pull client (`HttpFlvClient`).
//!
//! Runs over any [`HttpClientBackend`] (`HyperHttpBackend` when `hyper-client` is enabled, or
//! `NativeHttp1Backend` without `hyper`), following `30x` redirects and answering `401` Basic/Digest
//! challenges before streaming response body chunks into [`FlvStreamDemuxEngine`].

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
    sink::{ClientControl, DeliveryDriver, DeliveryProgress, FrameSink},
    tap::{NoopTap, WireTap},
};
use flv_formats::header::FLVHeader;
use tokio::{sync::mpsc, time::timeout};
use tokio_util::bytes::Bytes;
use url::Url;

use crate::{
    engine::{FlvStreamDemuxConfig, FlvStreamDemuxEngine},
    errors::{HttpFlvClientError, HttpFlvClientResult},
};

#[derive(Clone)]
pub struct HttpFlvClientConfig {
    pub session: client_utils::sink::SessionOptions,
    pub http: HttpClientConfig,
    pub read_idle_timeout: Duration,
    pub extra_headers: Vec<(String, String)>,
    pub demux: FlvStreamDemuxConfig,
}

impl fmt::Debug for HttpFlvClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpFlvClientConfig")
            .field("http", &self.http)
            .field("read_idle_timeout", &self.read_idle_timeout)
            .field("demux", &self.demux)
            .finish_non_exhaustive()
    }
}

impl Default for HttpFlvClientConfig {
    fn default() -> Self {
        Self {
            session: Default::default(),
            http: HttpClientConfig::default(),
            read_idle_timeout: Duration::from_secs(15),
            extra_headers: Vec::new(),
            demux: FlvStreamDemuxConfig::default(),
        }
    }
}

#[derive(Clone)]
pub struct HttpFlvPullReport {
    pub final_url: Url,
    pub response_head: HttpResponseHead,
    pub flv_header: Option<FLVHeader>,
    pub tags_received: u64,
    pub frames_emitted: u64,
    pub bytes_received: u64,
}

impl fmt::Debug for HttpFlvPullReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpFlvPullReport")
            .field("status", &self.response_head.status)
            .field("tags_received", &self.tags_received)
            .field("frames_emitted", &self.frames_emitted)
            .field("bytes_received", &self.bytes_received)
            .finish_non_exhaustive()
    }
}

pub struct HttpFlvClient<B: HttpClientBackend = DefaultHttpBackend, T: WireTap = NoopTap> {
    config: HttpFlvClientConfig,
    tap: T,
    _backend: PhantomData<B>,
}

impl<B: HttpClientBackend> Default for HttpFlvClient<B, NoopTap> {
    fn default() -> Self {
        Self::new(HttpFlvClientConfig::default())
    }
}

impl<B: HttpClientBackend> HttpFlvClient<B, NoopTap> {
    pub fn new(config: HttpFlvClientConfig) -> Self {
        Self {
            config,
            tap: NoopTap,
            _backend: PhantomData,
        }
    }
}

impl<B: HttpClientBackend, T: WireTap> HttpFlvClient<B, T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> HttpFlvClient<B, T2> {
        HttpFlvClient {
            config: self.config,
            tap,
            _backend: PhantomData,
        }
    }

    #[inline]
    pub fn config(&self) -> &HttpFlvClientConfig {
        &self.config
    }

    /// Pull an HTTP/HTTPS-FLV live stream into `sink` without a control channel.
    pub async fn pull_into_sink<S: FrameSink>(
        self,
        url: &Url,
        sink: &mut S,
    ) -> HttpFlvClientResult<HttpFlvPullReport> {
        self.pull(url, sink, None).await
    }

    /// Pull an HTTP/HTTPS-FLV live stream into `sink`, driving HTTP body I/O, Sans-I/O FLV tag
    /// demuxing, [`WireTap`] emission, and optional [`ClientControl`] commands in a single loop.
    pub async fn pull<S: FrameSink>(
        self,
        url: &Url,
        sink: &mut S,
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> HttpFlvClientResult<HttpFlvPullReport> {
        let mut headers = Vec::with_capacity(self.config.extra_headers.len() + 1);
        headers.push(("Accept".to_owned(), "video/x-flv, */*".to_owned()));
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
            return Err(HttpFlvClientError::UnexpectedHttpStatus {
                status: response_head.status,
            });
        }

        let mut demux = FlvStreamDemuxEngine::new(self.config.demux);
        let mut batch = Vec::with_capacity(8);
        let idle_timeout = self.config.read_idle_timeout;

        let mut delivery = DeliveryDriver::new(sink, session.delivery, true)?;
        'body: loop {
            // Keep one body read alive across media wakeups. Its idle deadline
            // must never restart merely because the consumer made progress.
            let read = timeout(idle_timeout, conn.next_body_chunk());
            tokio::pin!(read);
            let chunk = loop {
                tokio::select! {
                    _=session.cancellation.cancelled()=>break 'body,
                    command=recv_control(&mut control_rx)=>{
                        if command==Some(ClientControl::Stop){break 'body}
                    }
                    result=delivery.progress()=>{
                        if result?==DeliveryProgress::ConsumerClosed{break 'body}
                    }
                    result=&mut read=>break result.map_err(|_| HttpFlvClientError::ReadIdleTimeout(idle_timeout))??,
                }
            };
            let Some(chunk) = chunk else {
                demux.finish_eof()?;
                let drain = delivery.drain(false);
                tokio::pin!(drain);
                loop {
                    tokio::select! {
                        _=session.cancellation.cancelled()=>break 'body,
                        command=recv_control(&mut control_rx)=>if command==Some(ClientControl::Stop){break 'body},
                        result=&mut drain=>{result?;break 'body}
                    }
                }
            };
            batch.clear();
            let awaiting_header = demux.flv_header().is_none();
            demux.push_bytes(&chunk, Instant::now(), &mut shared_tap, &mut batch)?;
            if awaiting_header && demux.flv_header().is_some_and(|h| h.has_video()) {
                delivery.set_video_track(true);
            }
            for item in batch.drain(..) {
                while !delivery.can_accept(&item) {
                    tokio::select! {
                        _=session.cancellation.cancelled()=>break 'body,
                        command=recv_control(&mut control_rx)=>if command==Some(ClientControl::Stop){break 'body},
                        result=delivery.progress()=>if result?==DeliveryProgress::ConsumerClosed{break 'body},
                    }
                }
                delivery.offer(item)?;
            }
        }

        Ok(HttpFlvPullReport {
            final_url,
            response_head,
            flv_header: demux.flv_header(),
            tags_received: demux.tags_received(),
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
