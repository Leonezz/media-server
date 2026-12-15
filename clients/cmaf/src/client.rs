//! Async CMAF chunked HTTP/HTTPS ingest push client (`CmafClient`).

use std::{
    fmt,
    marker::PhantomData,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use client_utils::{
    http::{
        DefaultHttpBackend, HttpClient, HttpClientBackend, HttpClientConfig, HttpMethod,
        HttpResponseHead, HttpStreamingUpload,
    },
    sink::{ClientControl, SessionOptions},
    tap::{NoopTap, WireTap},
};
use media_core::MediaFrame;
use mp4_adapter::live::Fmp4StreamMuxConfig;
use tokio::{sync::mpsc, time::timeout};
use tokio_util::bytes::Bytes;
use url::Url;

use crate::{
    engine::CmafIngestMuxEngine,
    errors::{CmafClientError, CmafClientResult},
};

#[derive(Clone)]
pub struct CmafClientConfig {
    pub session: SessionOptions,
    pub http: HttpClientConfig,
    pub write_stall_timeout: Duration,
    pub ingest_method: HttpMethod,
    pub extra_headers: Vec<(String, String)>,
    pub mux: Fmp4StreamMuxConfig,
}

impl fmt::Debug for CmafClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CmafClientConfig")
            .field("http", &self.http)
            .field("write_stall_timeout", &self.write_stall_timeout)
            .field("ingest_method", &self.ingest_method)
            .field("mux", &self.mux)
            .finish_non_exhaustive()
    }
}

impl Default for CmafClientConfig {
    fn default() -> Self {
        Self {
            session: SessionOptions::default(),
            http: HttpClientConfig::default(),
            write_stall_timeout: Duration::from_secs(15),
            ingest_method: HttpMethod::Post,
            extra_headers: Vec::new(),
            mux: Fmp4StreamMuxConfig::default(),
        }
    }
}

#[derive(Clone)]
pub struct CmafPushReport {
    pub final_url: Url,
    pub response_head: HttpResponseHead,
    pub frames_published: u64,
    pub fragments_sent: u64,
    pub bytes_sent: u64,
}

impl fmt::Debug for CmafPushReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CmafPushReport")
            .field("status", &self.response_head.status)
            .field("frames_published", &self.frames_published)
            .field("fragments_sent", &self.fragments_sent)
            .field("bytes_sent", &self.bytes_sent)
            .finish_non_exhaustive()
    }
}

pub struct CmafClient<B: HttpClientBackend = DefaultHttpBackend, T: WireTap = NoopTap> {
    config: CmafClientConfig,
    tap: T,
    _backend: PhantomData<B>,
}

impl<B: HttpClientBackend> Default for CmafClient<B, NoopTap> {
    fn default() -> Self {
        Self::new(CmafClientConfig::default())
    }
}

impl<B: HttpClientBackend> CmafClient<B, NoopTap> {
    pub fn new(config: CmafClientConfig) -> Self {
        Self {
            config,
            tap: NoopTap,
            _backend: PhantomData,
        }
    }
}

impl<B: HttpClientBackend, T: WireTap> CmafClient<B, T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> CmafClient<B, T2> {
        CmafClient {
            config: self.config,
            tap,
            _backend: PhantomData,
        }
    }

    #[inline]
    pub fn config(&self) -> &CmafClientConfig {
        &self.config
    }

    /// Push a [`MediaFrame`] stream as chunked CMAF (`POST` / `PUT`) to an ingest endpoint.
    pub async fn push(
        self,
        url: &Url,
        frame_rx: &mut mpsc::Receiver<MediaFrame>,
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> CmafClientResult<CmafPushReport> {
        let mut headers = Vec::with_capacity(self.config.extra_headers.len() + 1);
        headers.push(("Content-Type".to_owned(), "video/mp4".to_owned()));
        headers.extend(self.config.extra_headers.iter().cloned());

        let http_client = HttpClient::<B>::new(self.config.http.clone(), url)?;
        let mut shared_tap = Arc::new(Mutex::new(self.tap));
        let session = &self.config.session;
        let (final_url, mut upload) = session
            .setup(
                &mut control_rx,
                http_client.start_streaming_upload_with_tap(
                    url,
                    self.config.ingest_method,
                    headers,
                    shared_tap.clone(),
                ),
            )
            .await?;

        if let Some(early) = upload.early_response()
            && !(200..300).contains(&early.status)
        {
            return Err(CmafClientError::UnexpectedHttpStatus {
                status: early.status,
            });
        }

        let mut engine = CmafIngestMuxEngine::new(self.config.mux)?;
        let write_timeout = self.config.write_stall_timeout;

        loop {
            let next_frame = tokio::select! {
                biased;
                _ = session.cancellation.cancelled() => {
                    return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                }
                command = recv_control(&mut control_rx) => {
                    if command == Some(ClientControl::Stop) {
                        break;
                    }
                    continue;
                }
                frame = frame_rx.recv() => frame,
            };

            let Some(frame) = next_frame else {
                break;
            };

            if let Some(chunk) = engine.push_frame(&frame, Instant::now(), &mut shared_tap)?
                && let Some(early) =
                    write_chunk_with_timeout(&mut upload, chunk, write_timeout, session).await?
                && !(200..300).contains(&early.status)
            {
                return Err(CmafClientError::UnexpectedHttpStatus {
                    status: early.status,
                });
            }
        }

        let (response_head, _body) = session
            .until_cancelled(async {
                timeout(write_timeout, async {
                    if let Some(tail) = engine.flush(Instant::now(), &mut shared_tap)?
                        && let Some(early) = upload.write_chunk(tail).await?
                        && !(200..300).contains(&early.status)
                    {
                        return Err(CmafClientError::UnexpectedHttpStatus {
                            status: early.status,
                        });
                    }
                    let (head, body) = upload.finish().await?;
                    Ok::<_, CmafClientError>((head, body))
                })
                .await
                .map_err(|_| CmafClientError::WriteStallTimeout(write_timeout))?
            })
            .await?;
        if !(200..300).contains(&response_head.status) {
            return Err(CmafClientError::UnexpectedHttpStatus {
                status: response_head.status,
            });
        }

        let stats = engine.stats();
        Ok(CmafPushReport {
            final_url,
            response_head,
            frames_published: engine.frames_published(),
            fragments_sent: stats.fragments_written,
            bytes_sent: stats.bytes_written,
        })
    }
}

async fn write_chunk_with_timeout<U: HttpStreamingUpload>(
    upload: &mut U,
    chunk: Bytes,
    stall_timeout: Duration,
    session: &SessionOptions,
) -> CmafClientResult<Option<HttpResponseHead>> {
    session
        .until_cancelled(async {
            let res = timeout(stall_timeout, upload.write_chunk(chunk))
                .await
                .map_err(|_| CmafClientError::WriteStallTimeout(stall_timeout))??;
            Ok(res)
        })
        .await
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
