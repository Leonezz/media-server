//! Single-loop async HTTP/HTTPS-TS pull client (`HttpTsClient`) with `WireTap` lineage.

use std::{
    fmt,
    marker::PhantomData,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use client_utils::{
    errors::ClientUtilsError,
    http::{
        DefaultHttpBackend, HttpClient, HttpClientBackend, HttpClientConfig, HttpClientConnection,
        HttpMethod, HttpResponseHead,
    },
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SessionOptions, settle_delivery,
    },
    tap::{NoopTap, WireTap},
};
use media_core::delivery::DeliveryPolicy;
use mpegts_adapter::{CcDiscontinuityPolicy, MpegTsDemuxConfig, MpegTsStreamInfo};
use tokio::{sync::mpsc, time::sleep_until};
use tokio_util::bytes::Bytes;
use url::Url;

use crate::{
    engine::MpegTsTapDemuxEngine,
    errors::{MpegTsClientError, MpegTsClientResult},
};

const DEMUX_CHUNK_STEP_BYTES: usize = 32 * 1024;

#[derive(Clone)]
pub struct HttpTsClientConfig {
    pub session: SessionOptions,
    pub http: HttpClientConfig,
    pub read_idle_timeout: Duration,
    pub extra_headers: Vec<(String, String)>,
    pub demux: MpegTsDemuxConfig,
}

impl fmt::Debug for HttpTsClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpTsClientConfig")
            .field("http", &self.http)
            .field("read_idle_timeout", &self.read_idle_timeout)
            .field("demux", &self.demux)
            .finish_non_exhaustive()
    }
}

impl Default for HttpTsClientConfig {
    fn default() -> Self {
        Self {
            session: Default::default(),
            http: HttpClientConfig::default(),
            read_idle_timeout: Duration::from_secs(15),
            extra_headers: Vec::new(),
            demux: MpegTsDemuxConfig::default(),
        }
    }
}

#[derive(Clone)]
pub struct HttpTsPullReport {
    pub final_url: Url,
    pub response_head: HttpResponseHead,
    pub stream_info: Option<MpegTsStreamInfo>,
    pub packets_received: u64,
    pub frames_emitted: u64,
    pub bytes_received: u64,
    pub cc_discontinuities: u64,
}

impl fmt::Debug for HttpTsPullReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpTsPullReport")
            .field("status", &self.response_head.status)
            .field("packets_received", &self.packets_received)
            .field("frames_emitted", &self.frames_emitted)
            .field("bytes_received", &self.bytes_received)
            .field("cc_discontinuities", &self.cc_discontinuities)
            .finish_non_exhaustive()
    }
}

pub struct HttpTsClient<B: HttpClientBackend = DefaultHttpBackend, T: WireTap = NoopTap> {
    config: HttpTsClientConfig,
    tap: T,
    _backend: PhantomData<B>,
}

impl<B: HttpClientBackend> Default for HttpTsClient<B, NoopTap> {
    fn default() -> Self {
        Self::new(HttpTsClientConfig::default())
    }
}

impl<B: HttpClientBackend> HttpTsClient<B, NoopTap> {
    pub fn new(config: HttpTsClientConfig) -> Self {
        Self {
            config,
            tap: NoopTap,
            _backend: PhantomData,
        }
    }
}

impl<B: HttpClientBackend, T: WireTap> HttpTsClient<B, T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> HttpTsClient<B, T2> {
        HttpTsClient {
            config: self.config,
            tap,
            _backend: PhantomData,
        }
    }

    pub async fn pull_into_sink<S: FrameSink>(
        self,
        url: &Url,
        sink: &mut S,
    ) -> MpegTsClientResult<HttpTsPullReport> {
        self.pull(url, sink, None).await
    }

    pub async fn pull<S: FrameSink>(
        self,
        url: &Url,
        sink: &mut S,
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> MpegTsClientResult<HttpTsPullReport> {
        let session = &self.config.session;
        let mut demux_cfg = self.config.demux;
        if matches!(session.delivery, DeliveryPolicy::Ordered { .. }) {
            demux_cfg.cc_policy = CcDiscontinuityPolicy::Fail;
            demux_cfg.strict_eof = true;
        }
        if self.config.read_idle_timeout.is_zero() {
            return Err(MpegTsClientError::InvalidConfig(
                "read_idle_timeout must be non-zero",
            ));
        }
        if let Err(err) = demux_cfg.validate() {
            return Err(match err {
                mpegts_adapter::MpegTsAdapterError::InvalidConfig(msg) => {
                    MpegTsClientError::InvalidConfig(msg)
                }
                other => other.into(),
            });
        }

        let mut headers = Vec::with_capacity(self.config.extra_headers.len() + 1);
        headers.push((
            "Accept".to_owned(),
            "video/mp2t, application/octet-stream, */*".to_owned(),
        ));
        headers.extend(self.config.extra_headers.iter().cloned());

        let http_client = HttpClient::<B>::new(self.config.http.clone(), url)?;
        let mut shared_tap = Arc::new(Mutex::new(self.tap));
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
            return Err(MpegTsClientError::HttpStatus(response_head.status));
        }
        if T::ENABLED && T::HTTP_BODY {
            shared_tap.on_http_media(0..usize::MAX);
        }

        let mut demux = MpegTsTapDemuxEngine::new(demux_cfg);
        let mut delivery = DeliveryDriver::new(sink, session.delivery, true)?;
        let mut batch = Vec::with_capacity(32);
        let mut sequencer = client_utils::tap::TapSequencer::for_tap(&shared_tap);
        let idle = self.config.read_idle_timeout;
        let mut idle_deadline = tokio::time::Instant::now() + idle;
        let mut last_video_track: Option<bool> = None;

        let read_body = async {
            loop {
                let chunk = loop {
                    let read = conn.next_body_chunk();
                    tokio::pin!(read);
                    let sleep = sleep_until(idle_deadline);
                    tokio::pin!(sleep);
                    tokio::select! {
                        result = delivery.progress() => {
                            if result? == DeliveryProgress::ConsumerClosed {
                                return Ok(());
                            }
                        }
                        result = &mut read => {
                            break result?;
                        }
                        () = &mut sleep => {
                            return Err(MpegTsClientError::ReadIdleTimeout(idle));
                        }
                    }
                };
                let Some(chunk) = chunk else {
                    let now = Instant::now();
                    batch.clear();
                    let decoded = demux.finish_eof_with_sequencer(
                        now,
                        &mut sequencer,
                        &mut shared_tap,
                        &mut batch,
                    );
                    if let Some(has_video) = demux.stream_info().map(|i| i.video_codec.is_some())
                        && last_video_track != Some(has_video)
                    {
                        last_video_track = Some(has_video);
                        delivery.set_video_track(has_video);
                    }
                    let offered = offer_batch(
                        &mut delivery,
                        &mut batch,
                        demux.last_batch_after_discontinuity(),
                        last_video_track == Some(false),
                    )
                    .await;
                    if demux.take_video_discontinuity() && last_video_track != Some(false) {
                        delivery.require_video_keyframe();
                    }
                    let _ = settle_delivery("httpts.eof", decoded, offered)?;
                    return Ok(());
                };
                if chunk.is_empty() {
                    continue;
                }
                idle_deadline = tokio::time::Instant::now() + idle;

                for slice in chunk.chunks(DEMUX_CHUNK_STEP_BYTES) {
                    batch.clear();
                    let decoded = demux.push_bytes_with_sequencer(
                        slice,
                        Instant::now(),
                        &mut sequencer,
                        &mut shared_tap,
                        &mut batch,
                    );
                    if let Some(has_video) = demux.stream_info().map(|i| i.video_codec.is_some())
                        && last_video_track != Some(has_video)
                    {
                        last_video_track = Some(has_video);
                        delivery.set_video_track(has_video);
                    }
                    let offered = offer_batch(
                        &mut delivery,
                        &mut batch,
                        demux.last_batch_after_discontinuity(),
                        last_video_track == Some(false),
                    )
                    .await;
                    if demux.take_video_discontinuity() && last_video_track != Some(false) {
                        delivery.require_video_keyframe();
                    }
                    if !settle_delivery("httpts.prefix", decoded, offered)? {
                        return Ok(());
                    }
                }
            }
        };

        let upstream = session.until_stopped(&mut control_rx, read_body).await;
        if !matches!(upstream, Ok(None)) {
            let drained = session
                .until_stopped(&mut control_rx, delivery.drain(false))
                .await;
            match settle_delivery("httpts.drain", upstream.map(drop), drained.map(drop)) {
                Err(MpegTsClientError::ClientUtils(ClientUtilsError::Cancelled))
                    if session.cancellation.is_cancelled() => {}
                result => result?,
            }
        }

        Ok(HttpTsPullReport {
            final_url,
            response_head,
            stream_info: demux.stream_info().cloned(),
            packets_received: demux.packets_received(),
            frames_emitted: demux.frames_emitted(),
            bytes_received: demux.bytes_received(),
            cc_discontinuities: demux.cc_discontinuities(),
        })
    }
}

async fn offer_batch<S: FrameSink>(
    delivery: &mut DeliveryDriver<&mut S>,
    batch: &mut Vec<client_utils::sink::SequencedMediaFrame>,
    after_discontinuity: &[bool],
    audio_only: bool,
) -> Result<bool, ClientUtilsError> {
    for (idx, item) in batch.drain(..).enumerate() {
        if !audio_only && after_discontinuity.get(idx).copied().unwrap_or(false) {
            delivery.require_video_keyframe();
        }
        while !delivery.can_accept(&item) {
            if delivery.progress().await? == DeliveryProgress::ConsumerClosed {
                return Ok(false);
            }
        }
        delivery.offer(item)?;
    }
    Ok(true)
}
