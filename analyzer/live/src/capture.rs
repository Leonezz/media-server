use std::{
    sync::{Arc, Condvar, Mutex, OnceLock},
    time::{Duration, Instant},
};

use analyzer_core::{AnalysisSession, InputFormat};
use client_utils::{
    errors::{ClientUtilsError, ClientUtilsResult},
    http::DefaultHttpBackend,
    sink::{ClientControl, MediaSink, SequencedMediaFrame},
    tap::{TapEvent, TapHandshakeEvent, TapQosEvent, TapSignalingEvent, TapTransportKind, WireTap},
};
use codec_common::video::VideoConfig;
use httpflv_client::client::{HttpFlvClient, HttpFlvClientConfig};
use moq_client::client::{MoqClient, MoqClientConfig};
use rtmp_client::client::{RtmpClient, RtmpClientConfig};
use rtsp_client::client::{RtspClient, RtspClientConfig};
use stream_center::gop::MediaFrame;
use tokio::sync::{Notify, mpsc};
use url::{Position, Url};
use wire_codec::WireEncode;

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
        let parsed = Url::parse(raw).map_err(|e| LiveCaptureError::InvalidUrl(e.to_string()))?;
        match parsed.scheme().to_ascii_lowercase().as_str() {
            "http" | "https" => Ok((Self::HttpFlv, InputFormat::Flv)),
            "rtmp" | "rtmps" => Ok((Self::Rtmp, InputFormat::Unknown)),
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

/// A display label safe for tabs, reports and error messages. Stream keys can be in
/// the path just as easily as in the query or the URL's user information.
pub fn redact_url(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(url) if url.has_host() => {
            format!(
                "{}://{}",
                url.scheme(),
                &url[Position::BeforeHost..Position::AfterPort]
            )
        }
        _ => "[invalid stream URL]".to_owned(),
    }
}

/// A capture keeps an immutable prefix. Stop at a limit rather than recycling IDs
/// that may still be selected in the workbench or referenced in a report.
#[derive(Debug, Clone, Copy)]
pub struct CaptureLimits {
    pub max_bytes: usize,
    pub max_records: usize,
}

impl Default for CaptureLimits {
    fn default() -> Self {
        Self {
            max_bytes: 64 * 1024 * 1024,
            max_records: 200_000,
        }
    }
}

enum Input {
    Tap(Instant, TapEvent),
    Frame(SequencedMediaFrame),
}

impl Input {
    /// Bound both payload bytes and metadata (including fan-out and fragments).
    fn cost(&self) -> (usize, usize) {
        match self {
            Self::Frame(item) => {
                match &item.frame {
                    MediaFrame::Video { payload, .. } => {
                        (item.frame.payload_bytes_len(), 1 + payload.units_cnt())
                    }
                    MediaFrame::VideoConfig { config, .. } => {
                        // The generic payload counter excludes decoder configuration.
                        if let VideoConfig::H264(h264) = &**config
                            && let Some(avcc) = &h264.avc_decoder_configuration_record
                        {
                            (avcc.encode_to_bytes().map_or(0, |bytes| bytes.len()), 2)
                        } else {
                            (0, 1)
                        }
                    }
                    _ => (item.frame.payload_bytes_len(), 1),
                }
            }
            Self::Tap(_, TapEvent::TransportUnit { payload, kind, .. }) => {
                let extra = match kind {
                    TapTransportKind::RtmpChunk { raw_header, .. } => raw_header.len(),
                    TapTransportKind::MoqObject { loc_header, .. } => loc_header.len(),
                    TapTransportKind::FlvTag { .. } => 4, // PreviousTagSize
                    _ => 0,
                };
                (payload.len() + extra, 1)
            }
            Self::Tap(_, TapEvent::Qos(TapQosEvent::FrameLineage { units, .. })) => {
                (0, 1 + units.len())
            }
            Self::Tap(_, TapEvent::Signaling(sig)) => (
                match sig {
                    TapSignalingEvent::HttpRawHead { raw_head, .. } => raw_head.len(),
                    TapSignalingEvent::RtspControl { raw_bytes, .. }
                    | TapSignalingEvent::MoqtControl { raw_bytes, .. } => raw_bytes.len(),
                    TapSignalingEvent::RtmpAmfCommand { raw_payload, .. } => raw_payload.len(),
                    TapSignalingEvent::Sdp { sdp_text, .. } => sdp_text.len(),
                    TapSignalingEvent::MsfCatalog { raw_json, .. } => raw_json.len(),
                },
                1,
            ),
            Self::Tap(_, TapEvent::Handshake(hs)) => (
                match hs {
                    TapHandshakeEvent::StunTransaction { raw, .. }
                    | TapHandshakeEvent::RtmpHandshake { raw, .. } => raw.len(),
                    TapHandshakeEvent::TlsEstablished { peer_certs_der, .. } => {
                        peer_certs_der.iter().map(|c| c.len()).sum()
                    }
                    _ => 0,
                },
                1,
            ),
            Self::Tap(_, TapEvent::Qos(_)) => (0, 1),
        }
    }
}

struct Inbox {
    pending: Vec<Input>,
    frames: usize,
    packets: usize,
    bytes: usize,
    records: usize,
    paused: bool,
    status: LiveStatus,
    full: bool,
}

impl Inbox {
    fn update_status(&mut self) {
        if self.status.is_terminal() {
            return;
        }
        let (frames, packets, bytes) = (self.frames, self.packets, self.bytes);
        self.status = if self.paused {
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

/// Both client callbacks enqueue into one bounded inbox. The only consumer is the
/// snapshot publisher. It swaps the batch out before parsing, copying or running rules.
struct Feed {
    inbox: Mutex<Inbox>,
    flv: bool,
    limits: CaptureLimits,
    stop: Notify,
    finished: Condvar,
}

impl Feed {
    fn push(&self, input: Input) -> ClientUtilsResult<()> {
        let (bytes, count) = input.cost();
        let mut inbox = self.inbox.lock().unwrap();
        if inbox.full || inbox.status.is_terminal() {
            return Err(ClientUtilsError::SinkClosed);
        }
        if inbox.bytes.saturating_add(bytes) > self.limits.max_bytes
            || inbox.records.saturating_add(count) > self.limits.max_records
        {
            inbox.full = true;
            self.stop.notify_one();
            return Err(ClientUtilsError::SinkClosed);
        }
        match &input {
            Input::Frame(_) => inbox.frames += 1,
            Input::Tap(_, TapEvent::TransportUnit { .. }) => {
                inbox.packets += 1;
                if self.flv {
                    inbox.frames += 1;
                }
            }
            _ => {}
        }
        inbox.bytes += bytes;
        inbox.records += count;
        inbox.pending.push(input);
        inbox.update_status();
        Ok(())
    }

    fn finish(&self, result: Result<(), String>) {
        let mut inbox = self.inbox.lock().unwrap();
        inbox.status = if inbox.full {
            LiveStatus::Failed(format!(
                "Capture limit reached ({} bytes / {} records). Retained the captured prefix.",
                self.limits.max_bytes, self.limits.max_records
            ))
        } else if let Err(error) = result {
            LiveStatus::Failed(error)
        } else {
            LiveStatus::Stopped {
                frames: inbox.frames,
                packets: inbox.packets,
                bytes: inbox.bytes,
            }
        };
        self.finished.notify_all();
    }
}

struct CaptureWriter(Arc<Feed>);

impl WireTap for CaptureWriter {
    const ENABLED: bool = true;

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        // In a reconstructed FLV, the core's container index establishes exact
        // tag/frame links. Other clients need the separate correlation events.
        if matches!(&event, TapEvent::Qos(qos) if self.0.flv || !matches!(qos, TapQosEvent::FrameLineage { .. }))
        {
            return;
        }
        let _ = self.0.push(Input::Tap(now, event));
    }
}

impl MediaSink for CaptureWriter {
    async fn send_frame(&mut self, item: SequencedMediaFrame) -> ClientUtilsResult<()> {
        if self.0.flv {
            return Ok(());
        }
        self.0.push(Input::Frame(item))
    }
}

struct Publisher {
    accumulator: LiveSessionAccumulator,
    cached: Option<Arc<AnalysisSession>>,
}

pub struct LiveCaptureHandle {
    display_name: String,
    pub protocol: LiveProtocol,
    feed: Arc<Feed>,
    publisher: Mutex<Publisher>,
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
    pub fn start(url: impl Into<String>) -> LiveCaptureResult<Arc<Self>> {
        Self::start_with_limits(url, CaptureLimits::default())
    }

    pub fn start_with_limits(
        url: impl Into<String>,
        limits: CaptureLimits,
    ) -> LiveCaptureResult<Arc<Self>> {
        let url = url.into();
        let (protocol, format) = LiveProtocol::from_url(&url)?;
        let parsed_url =
            Url::parse(&url).map_err(|e| LiveCaptureError::InvalidUrl(e.to_string()))?;
        if !parsed_url.has_host() {
            return Err(LiveCaptureError::InvalidUrl("missing host".into()));
        }
        let display_name = redact_url(&url);
        let accumulator = LiveSessionAccumulator::new(display_name.clone(), format);
        let feed = Arc::new(Feed {
            inbox: Mutex::new(Inbox {
                pending: Vec::new(),
                frames: 0,
                packets: 0,
                bytes: accumulator.stats().2,
                records: 0,
                status: LiveStatus::Connecting,
                paused: false,
                full: false,
            }),
            limits,
            flv: protocol == LiveProtocol::HttpFlv,
            stop: Notify::new(),
            finished: Condvar::new(),
        });
        let (control_tx, mut control_rx) = mpsc::channel(16);
        let handle = Arc::new(Self {
            display_name,
            protocol,
            feed: feed.clone(),
            control_tx: control_tx.clone(),
            publisher: Mutex::new(Publisher {
                accumulator,
                cached: None,
            }),
        });
        runtime().spawn(async move {
            let mut sink = CaptureWriter(feed.clone());
            let tap = CaptureWriter(feed.clone());
            let pull = async move {
                let result = match protocol {
                    LiveProtocol::HttpFlv => HttpFlvClient::<DefaultHttpBackend>::new(HttpFlvClientConfig::default())
                        .with_tap(tap)
                        .pull(&parsed_url, &mut sink, Some(&mut control_rx))
                        .await
                        .map(|_| ())
                        .map_err(|e| match e {
                            httpflv_client::errors::HttpFlvClientError::UnexpectedHttpStatus { status, .. } =>
                                format!("HTTP-FLV request returned HTTP {status}"),
                            other => other.to_string(),
                        }),
                    LiveProtocol::Rtmp => RtmpClient::new(RtmpClientConfig::default())
                        .with_tap(tap)
                        .pull(&url, &mut sink, Some(&mut control_rx))
                        .await.map(|_| ()).map_err(|e| e.to_string()),
                    LiveProtocol::Rtsp => RtspClient::new(RtspClientConfig::default())
                        .with_tap(tap)
                        .pull(&url, &mut sink, Some(&mut control_rx))
                        .await.map(|_| ()).map_err(|e| e.to_string()),
                    LiveProtocol::Moq => MoqClient::new(MoqClientConfig::default())
                        .with_tap(tap)
                        .pull_into_sink(&url, sink, Some(control_rx))
                        .await.map_err(|e| e.to_string()),
                };
                result.map_err(|error| redact_error(error, &parsed_url))
            };
            tokio::pin!(pull);
            let result = tokio::select! {
                result = &mut pull => result,
                _ = feed.stop.notified() => {
                    // Give an established session a chance to send TEARDOWN. During
                    // DNS/handshake clients may not poll control_rx, so bound the wait.
                    let _ = control_tx.try_send(ClientControl::Stop);
                    tokio::time::timeout(Duration::from_millis(500), &mut pull).await.unwrap_or(Ok(()))
                },
            };
            feed.finish(result);
        });
        Ok(handle)
    }

    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    pub fn status(&self) -> LiveStatus {
        self.feed.inbox.lock().unwrap().status.clone()
    }

    pub fn snapshot(&self) -> AnalysisSession {
        self.publish(false)
            .expect("explicit snapshot always available")
            .as_ref()
            .clone()
    }

    /// Call on a worker, passing zero on the first poll. A published revision is
    /// shared by all readers, and idle or paused polling does no indexing work.
    pub fn snapshot_if_changed(&self, last_revision: u64) -> Option<(u64, Arc<AnalysisSession>)> {
        let session = self.publish(true)?;
        (session.revision != last_revision).then_some((session.revision, session))
    }

    fn publish(&self, respect_pause: bool) -> Option<Arc<AnalysisSession>> {
        let mut publisher = self.publisher.lock().unwrap();
        let pending = {
            let mut inbox = self.feed.inbox.lock().unwrap();
            if respect_pause && inbox.paused && !inbox.status.is_terminal() {
                return None;
            }
            if inbox.pending.is_empty()
                && let Some(session) = &publisher.cached
            {
                return Some(session.clone());
            }
            std::mem::take(&mut inbox.pending)
        };
        for item in pending {
            match item {
                Input::Tap(now, event) => publisher.accumulator.push_tap_event(now, event),
                Input::Frame(frame) => publisher.accumulator.push_media_frame(frame),
            }
        }
        let session = Arc::new(publisher.accumulator.snapshot());
        publisher.cached = Some(session.clone());
        Some(session)
    }

    pub fn is_paused(&self) -> bool {
        self.feed.inbox.lock().unwrap().paused
    }

    /// Freeze publication while continuing to collect traffic within the same bounds.
    pub fn set_paused(&self, is_paused: bool) {
        let mut inbox = self.feed.inbox.lock().unwrap();
        inbox.paused = is_paused;
        inbox.update_status();
    }

    pub fn stop(&self) {
        self.feed.stop.notify_one();
    }

    pub fn stop_and_wait(&self, timeout: Duration) -> LiveCaptureResult<()> {
        self.stop();
        let inbox = self.feed.inbox.lock().unwrap();
        let (inbox, _) = self
            .feed
            .finished
            .wait_timeout_while(inbox, timeout, |i| !i.status.is_terminal())
            .unwrap();
        match &inbox.status {
            LiveStatus::Stopped { .. } => Ok(()),
            LiveStatus::Failed(error) => Err(LiveCaptureError::ClientFailed(error.clone())),
            _ => Err(LiveCaptureError::StopTimeout),
        }
    }

    pub fn request_keyframe(&self) {
        let _ = self.control_tx.try_send(ClientControl::RequestKeyFrame);
    }
}

impl Drop for LiveCaptureHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn redact_error(mut error: String, url: &Url) -> String {
    error = error.replace(url.as_str(), &redact_url(url.as_str()));
    for value in [
        url.username(),
        url.password().unwrap_or_default(),
        url.path(),
        url.query().unwrap_or_default(),
    ] {
        if !value.is_empty() && value != "/" {
            error = error.replace(value, "[redacted]");
        }
    }
    for (_, value) in url.query_pairs() {
        if !value.is_empty() {
            error = error.replace(value.as_ref(), "[redacted]");
        }
    }
    error
}
