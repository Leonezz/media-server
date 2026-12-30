//! Async CMAF chunked HTTP/HTTPS ingest push client (`CmafClient`).

use std::{
    fmt,
    marker::PhantomData,
    sync::{Arc, Mutex},
    task::Poll,
    time::{Duration, Instant},
};

use client_utils::{
    http::{
        DefaultHttpBackend, HttpClient, HttpClientBackend, HttpClientConfig, HttpMethod,
        HttpResponseHead, HttpStreamingUpload, redact_url_for_debug,
    },
    sink::{ClientControl, SessionOptions},
    tap::{NoopTap, WireTap},
};
use media_core::MediaFrame;
use mp4_adapter::live::Fmp4StreamMuxConfig;
use tokio::sync::mpsc;
use url::Url;
use yams_diagnostics::{ContextError, Diagnostic, frame};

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
    pub bytes_muxed: u64,
    pub bytes_sent: u64,
}

impl fmt::Debug for CmafPushReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CmafPushReport")
            .field("final_url", &redact_url_for_debug(&self.final_url))
            .field("status", &self.response_head.status)
            .field("frames_published", &self.frames_published)
            .field("fragments_sent", &self.fragments_sent)
            .field("bytes_muxed", &self.bytes_muxed)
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

        if let Some(early) = upload.early_response() {
            return Err(early_server_response_error(early.status, 0));
        }

        let mut engine = CmafIngestMuxEngine::for_tap(self.config.mux, &shared_tap)?;
        let write_timeout = self.config.write_stall_timeout;
        let mut bytes_sent = 0u64;
        let mut stop_at = None;
        let mut reconfigure = None;

        loop {
            let deadline = engine.next_deadline();
            let chunk = tokio::select! {
                biased;
                _ = session.cancellation.cancelled() => {
                    return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                }
                early = upload.wait_early_response() => {
                    let head = early?;
                    return Err(early_server_response_error(head.status, bytes_sent));
                }
                command = recv_control(&mut control_rx) => {
                    if command == Some(ClientControl::Stop) {
                        stop_at = Some(tokio::time::Instant::now() + STOP_GRACE);
                        break;
                    }
                    continue;
                }
                _ = async {
                    if let Some(at) = deadline {
                        tokio::time::sleep_until(at.into()).await;
                    } else {
                        std::future::pending().await
                    }
                } => engine.flush(Instant::now(), &mut shared_tap)?,
                frame = frame_rx.recv() => {
                    let Some(frame) = frame else { break };
                    match engine.push_frame(&frame, Instant::now(), &mut shared_tap) {
                        // The next description was rejected before mutating
                        // the muxer. Finish the committed prefix and await the
                        // ingest response before asking the caller to re-open.
                        Err(CmafClientError::Mp4Adapter(error)) if error.requires_new_init() => {
                            reconfigure = Some(error);
                            break;
                        }
                        result => result?,
                    }
                }
            };

            if let Some(chunk) = chunk {
                let chunk_len = chunk.len() as u64;
                let writing = async {
                    Ok(upload
                        .write_progress()
                        .timeout(write_timeout, upload.write_chunk(chunk))
                        .await
                        .map_err(|_| CmafClientError::WriteStallTimeout(write_timeout))??)
                };
                if let Some(early) =
                    drive_upload(session, &mut control_rx, &mut stop_at, writing).await?
                {
                    return Err(early_server_response_error(early.status, bytes_sent));
                }
                bytes_sent = bytes_sent.saturating_add(chunk_len);
                if stop_at.is_some() {
                    break;
                }
            }
        }

        let finish = drive_upload(session, &mut control_rx, &mut stop_at, async {
            upload
                .write_progress()
                .timeout(write_timeout, async {
                    if let Some(tail) = engine.flush(Instant::now(), &mut shared_tap)? {
                        let tail_len = tail.len() as u64;
                        if let Some(early) = upload.write_chunk(tail).await? {
                            return Err(early_server_response_error(early.status, bytes_sent));
                        }
                        bytes_sent = bytes_sent.saturating_add(tail_len);
                    }
                    if let Some(early) = poll_early_response_once(&mut upload).await? {
                        return Err(early_server_response_error(early.status, bytes_sent));
                    }
                    let (head, _body) = upload.finish().await?;
                    if !(200..300).contains(&head.status) {
                        return Err(CmafClientError::UnexpectedHttpStatus {
                            status: head.status,
                        });
                    }
                    Ok(head)
                })
                .await
                .map_err(|_| CmafClientError::WriteStallTimeout(write_timeout))?
        })
        .await;
        let response_head = match (reconfigure, finish) {
            (None, result) => result?,
            (Some(change), Ok(_)) => return Err(change.into()),
            (Some(change), Err(error)) => {
                let context = frame!(
                    "cmaf.finish",
                    trigger = change.diagnostic_or("mp4.configuration_changed").code(),
                    bytes_sent
                )
                .with_reason(error.diagnostic());
                return Err(CmafClientError::FinishAfterChange {
                    change,
                    source: ContextError::with_frame(error, context),
                });
            }
        };

        let stats = engine.stats();
        Ok(CmafPushReport {
            final_url,
            response_head,
            frames_published: engine.frames_published(),
            fragments_sent: stats.fragments_written,
            bytes_muxed: stats.bytes_written,
            bytes_sent,
        })
    }
}

fn early_server_response_error(status: u16, bytes_sent: u64) -> CmafClientError {
    if (200..300).contains(&status) {
        CmafClientError::EarlyServerResponse { status, bytes_sent }
    } else {
        CmafClientError::UnexpectedHttpStatus { status }
    }
}

async fn poll_early_response_once<U: HttpStreamingUpload>(
    upload: &mut U,
) -> client_utils::errors::ClientUtilsResult<Option<HttpResponseHead>> {
    std::future::poll_fn(|cx| {
        Poll::Ready(match upload.poll_early_response(cx) {
            Poll::Ready(res) => res.map(Some),
            Poll::Pending => Ok(None),
        })
    })
    .await
}

// A cooperative Stop lets a responsive peer confirm the final chunk.
// A blocked body write and the final response share one absolute deadline.
const STOP_GRACE: Duration = Duration::from_secs(1);

async fn drive_upload<T>(
    session: &SessionOptions,
    controls: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    stop_at: &mut Option<tokio::time::Instant>,
    operation: impl Future<Output = CmafClientResult<T>>,
) -> CmafClientResult<T> {
    session
        .until_cancelled(async {
            tokio::pin!(operation);
            loop {
                if let Some(deadline) = *stop_at {
                    return tokio::time::timeout_at(deadline, &mut operation)
                        .await
                        .map_err(|_| client_utils::errors::ClientUtilsError::Cancelled)?;
                }
                tokio::select! {
                    result = &mut operation => return result,
                    command = recv_control(controls) => {
                        if command == Some(ClientControl::Stop) {
                            *stop_at = Some(tokio::time::Instant::now() + STOP_GRACE);
                        }
                    }
                }
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stop_during_write_keeps_one_future_and_one_cleanup_deadline() {
        let session = SessionOptions::default();
        let (tx, mut rx) = mpsc::channel(2);
        let mut controls = Some(&mut rx);
        let mut stop_at = None;
        let mut writes = 0;
        drive_upload(&session, &mut controls, &mut stop_at, async {
            writes += 1;
            tx.send(ClientControl::Stop).await.unwrap();
            while tx.capacity() < 2 {
                tokio::task::yield_now().await;
            }
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(writes, 1);
        assert!(stop_at.is_some());
        stop_at = Some(tokio::time::Instant::now());
        let result = drive_upload::<()>(
            &session,
            &mut controls,
            &mut stop_at,
            std::future::pending(),
        )
        .await;
        assert!(matches!(
            result,
            Err(CmafClientError::ClientUtils(
                client_utils::errors::ClientUtilsError::Cancelled
            ))
        ));
    }

    #[test]
    fn cmaf_push_report_debug_redacts_signed_url() {
        let report = CmafPushReport {
            final_url: Url::parse(
                "https://user:s3cr3t@ingest.example.com/PRIVATE_PATH/cmaf/v1/live/cam?sig=top_secret_sig&token=abc#frag_secret",
            )
            .unwrap(),
            response_head: HttpResponseHead {
                version: "HTTP/1.1".into(),
                status: 200,
                reason: "OK".into(),
                headers: Vec::new(),
            },
            frames_published: 30,
            fragments_sent: 2,
            bytes_muxed: 4096,
            bytes_sent: 4096,
        };
        assert!(report.final_url.path().contains("PRIVATE_PATH"));
        let formatted = format!("{report:?} {report:#?}");
        for secret in [
            "user",
            "s3cr3t",
            "top_secret_sig",
            "PRIVATE_PATH",
            "abc",
            "frag_secret",
        ] {
            assert!(!formatted.contains(secret), "leaked {secret}: {formatted}");
        }
        assert!(formatted.contains("https://ingest.example.com"));
    }
}
