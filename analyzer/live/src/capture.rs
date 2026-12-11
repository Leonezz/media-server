use std::sync::{Arc, Mutex, OnceLock};

use analyzer_core::{AnalysisSession, InputFormat};
use client_utils::{
    http::DefaultHttpBackend,
    sink::{ClientControl, FuturesMpscMediaSink, SequencedMediaFrame},
    tap::FuturesChannelTap,
};
use futures::StreamExt;
use httpflv_client::client::{HttpFlvClient, HttpFlvClientConfig};
use moq_client::client::{MoqClient, MoqClientConfig};
use rtmp_client::client::{RtmpClient, RtmpClientConfig};
use rtsp_client::client::{RtspClient, RtspClientConfig};
use tokio::sync::mpsc;
use url::Url;

use crate::{
    accumulator::LiveSessionAccumulator,
    errors::{LiveCaptureError, LiveCaptureResult},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveProtocol {
    HttpFlv,
    Rtmp,
    Rtsp,
    Moq,
}

impl LiveProtocol {
    pub fn from_url(raw: &str) -> LiveCaptureResult<(Self, InputFormat)> {
        let parsed = Url::parse(raw)
            .map_err(|e| LiveCaptureError::InvalidUrl(raw.to_owned(), e.to_string()))?;
        match parsed.scheme().to_ascii_lowercase().as_str() {
            "http" | "https" => Ok((Self::HttpFlv, InputFormat::Flv)),
            "rtmp" | "rtmps" => Ok((Self::Rtmp, InputFormat::Flv)),
            "rtsp" | "rtsps" => Ok((Self::Rtsp, InputFormat::Rtsp)),
            "moq" | "moqt" => Ok((Self::Moq, InputFormat::Unknown)),
            other => Err(LiveCaptureError::UnsupportedScheme(other.to_owned())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveStatus {
    Connecting,
    Streaming {
        frames: usize,
        packets: usize,
        bytes: usize,
    },
    Paused {
        frames: usize,
        packets: usize,
        bytes: usize,
    },
    Stopped {
        frames: usize,
        packets: usize,
        bytes: usize,
    },
    Failed(String),
}

impl LiveStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Stopped { .. } | Self::Failed(_))
    }
}

/// Handle controlling a live streaming pull session (`httpflv-client` / `rtmp-client` /
/// `rtsp-client` / `moq-client`) running on a dedicated background Tokio runtime.
pub struct LiveCaptureHandle {
    pub url: String,
    pub protocol: LiveProtocol,
    acc: Arc<Mutex<LiveSessionAccumulator>>,
    status: Arc<Mutex<LiveStatus>>,
    paused: Arc<Mutex<bool>>,
    control_tx: mpsc::Sender<ClientControl>,
}

static LIVE_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

fn runtime() -> &'static tokio::runtime::Runtime {
    LIVE_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("yams-analyzer-live")
            .build()
            .expect("create analyzer-live tokio runtime")
    })
}

impl LiveCaptureHandle {
    /// Start pulling a live stream (`http(s)://...flv`, `rtmp(s)://...`, `rtsp(s)://...`, or `moq(t)://...`)
    /// in the background with full [`WireTap`] telemetry & frame lineage accumulation.
    pub fn start(url: impl Into<String>) -> LiveCaptureResult<Arc<Self>> {
        let url_str = url.into();
        let (protocol, format) = LiveProtocol::from_url(&url_str)?;
        let parsed_url = Url::parse(&url_str)
            .map_err(|e| LiveCaptureError::InvalidUrl(url_str.clone(), e.to_string()))?;

        let acc = Arc::new(Mutex::new(LiveSessionAccumulator::new(
            url_str.clone(),
            format,
        )));
        let status = Arc::new(Mutex::new(LiveStatus::Connecting));
        let paused = Arc::new(Mutex::new(false));
        let (control_tx, mut control_rx) = mpsc::channel(16);

        let (sink, mut frame_rx) = FuturesMpscMediaSink::channel(256);
        let (tap, mut tap_rx) = FuturesChannelTap::unbounded(false);

        let acc_collector = acc.clone();
        let status_collector = status.clone();
        let paused_collector = paused.clone();

        let rt = runtime();

        // Collector task draining MediaFrames & TapEvents
        let collector_handle = rt.spawn(async move {
            loop {
                tokio::select! {
                    maybe_frame = frame_rx.next() => {
                        match maybe_frame {
                            Some(item) => {
                                let (frames, packets, bytes) = {
                                    let mut guard = acc_collector.lock().unwrap();
                                    guard.push_media_frame(item);
                                    guard.stats()
                                };
                                update_streaming_status(&status_collector, &paused_collector, frames, packets, bytes);
                            }
                            None => break,
                        }
                    }
                    maybe_tap = tap_rx.next() => {
                        if let Some((now, ev)) = maybe_tap {
                            let (frames, packets, bytes) = {
                                let mut guard = acc_collector.lock().unwrap();
                                guard.push_tap_event(now, ev);
                                guard.stats()
                            };
                            update_streaming_status(&status_collector, &paused_collector, frames, packets, bytes);
                        }
                    }
                }
            }
            // Drain any remaining tap events after sink drops
            while let Ok((now, ev)) = tap_rx.try_recv() {
                acc_collector.lock().unwrap().push_tap_event(now, ev);
            }
        });

        let status_client = status.clone();
        let acc_client = acc.clone();
        let url_owned = url_str.clone();

        rt.spawn(async move {
            let res: Result<(), String> = match protocol {
                LiveProtocol::HttpFlv => {
                    let mut s = sink;
                    let client =
                        HttpFlvClient::<DefaultHttpBackend>::new(HttpFlvClientConfig::default())
                            .with_tap(tap);
                    client
                        .pull(&parsed_url, &mut s, Some(&mut control_rx))
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
                LiveProtocol::Rtmp => {
                    let mut s = sink;
                    let client = RtmpClient::new(RtmpClientConfig::default()).with_tap(tap);
                    client
                        .pull(&url_owned, &mut s, Some(&mut control_rx))
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
                LiveProtocol::Rtsp => {
                    let mut s = sink;
                    let client = RtspClient::new(RtspClientConfig::default()).with_tap(tap);
                    client
                        .pull(&url_owned, &mut s, Some(&mut control_rx))
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
                LiveProtocol::Moq => {
                    let client = MoqClient::new(MoqClientConfig::default()).with_tap(tap);
                    client
                        .pull_into_sink(&url_owned, sink, Some(control_rx))
                        .await
                        .map_err(|e| e.to_string())
                }
            };

            // `sink` and `tap` were consumed & dropped inside each match arm; wait for collector flush.
            let _ = collector_handle.await;

            let (frames, packets, bytes) = acc_client.lock().unwrap().stats();
            let mut st = status_client.lock().unwrap();
            match res {
                Ok(()) => {
                    *st = LiveStatus::Stopped {
                        frames,
                        packets,
                        bytes,
                    };
                }
                Err(err) => {
                    *st = LiveStatus::Failed(err);
                }
            }
        });

        Ok(Arc::new(Self {
            url: url_str,
            protocol,
            acc,
            status,
            paused,
            control_tx,
        }))
    }

    pub fn status(&self) -> LiveStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn snapshot(&self) -> AnalysisSession {
        self.acc.lock().unwrap().snapshot()
    }

    pub fn is_paused(&self) -> bool {
        *self.paused.lock().unwrap()
    }

    pub fn set_paused(&self, is_paused: bool) {
        *self.paused.lock().unwrap() = is_paused;
        let (frames, packets, bytes) = self.acc.lock().unwrap().stats();
        let mut st = self.status.lock().unwrap();
        if !st.is_terminal() {
            *st = if is_paused {
                LiveStatus::Paused {
                    frames,
                    packets,
                    bytes,
                }
            } else {
                LiveStatus::Streaming {
                    frames,
                    packets,
                    bytes,
                }
            };
        }
    }

    pub fn stop(&self) {
        let _ = self.control_tx.try_send(ClientControl::Stop);
    }

    pub fn request_keyframe(&self) {
        let _ = self.control_tx.try_send(ClientControl::RequestKeyFrame);
    }

    pub fn push_synthetic_frame_for_test(&self, frame: SequencedMediaFrame) {
        self.acc.lock().unwrap().push_media_frame(frame);
    }
}

fn update_streaming_status(
    status: &Arc<Mutex<LiveStatus>>,
    paused: &Arc<Mutex<bool>>,
    frames: usize,
    packets: usize,
    bytes: usize,
) {
    let is_paused = *paused.lock().unwrap();
    let mut st = status.lock().unwrap();
    if !st.is_terminal() {
        *st = if is_paused {
            LiveStatus::Paused {
                frames,
                packets,
                bytes,
            }
        } else {
            LiveStatus::Streaming {
                frames,
                packets,
                bytes,
            }
        };
    }
}
