use std::{
    ops::Range,
    sync::{Arc, Condvar, Mutex, OnceLock},
    time::{Duration, Instant},
};

mod recording;
pub use recording::{open_recording, open_recording_observed};

use analyzer_core::{AnalysisSession, InputFormat};
use client_utils::{
    errors::{ClientUtilsError, ClientUtilsResult},
    http::{HttpMediaRoute, native::NativeHttp1Backend},
    sink::{ClientControl, SequencedMediaFrame, SessionOptions},
    tap::{
        HttpBodyKind, ManifestKind, TapEvent, TapHandshakeEvent, TapQosEvent, TapSignalingEvent,
        TapTransportKind, TapUnitId, WireTap,
    },
};
use codec_common::video::VideoConfig;
use dash_client::{
    client::{DashClient, DashClientConfig},
    errors::DashClientError,
};
use hls_client::{
    client::{HlsClient, HlsClientConfig},
    errors::HlsClientError,
};
use httpflv_client::{
    client::{HttpFlvClient, HttpFlvClientConfig},
    errors::HttpFlvClientError,
};
use httpfmp4_client::{
    client::{HttpFmp4Client, HttpFmp4ClientConfig},
    errors::HttpFmp4ClientError,
};
use media_core::MediaFrame;
use moq_client::client::{MoqClient, MoqClientConfig};
use moq_client::errors::MoqClientError;
use mp4_adapter::errors::Mp4AdapterError;
use rtmp_client::client::{RtmpClient, RtmpClientConfig};
use rtmp_client::errors::RtmpClientError;
use rtsp_client::client::{RtspClient, RtspClientConfig};
use rtsp_client::errors::RtspClientError;
use tokio::sync::{Notify, mpsc};
use tokio_util::bytes::Bytes;
use url::{Position, Url};
use wire_codec::WireEncode;

use crate::{
    accumulator::LiveSessionAccumulator,
    errors::{LiveCaptureError, LiveCaptureResult},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveProtocol {
    HttpFlv,
    HttpFmp4,
    Hls,
    Dash,
    Rtmp,
    Rtsp,
    Moq,
}

impl LiveProtocol {
    pub const fn supports_strip(self) -> bool {
        matches!(
            self,
            Self::HttpFlv | Self::HttpFmp4 | Self::Hls | Self::Dash
        )
    }

    pub fn from_url(raw: &str) -> LiveCaptureResult<(Self, InputFormat)> {
        let parsed = Url::parse(raw).map_err(|e| LiveCaptureError::InvalidUrl(e.to_string()))?;
        match parsed.scheme() {
            "http" | "https" => match HttpMediaRoute::from_url(&parsed) {
                Some(HttpMediaRoute::MoqWebTransport) => Ok((Self::Moq, InputFormat::Unknown)),
                Some(HttpMediaRoute::Hls) => Ok((Self::Hls, InputFormat::Mp4)),
                Some(HttpMediaRoute::Dash) => Ok((Self::Dash, InputFormat::Mp4)),
                Some(HttpMediaRoute::Cmaf | HttpMediaRoute::Fmp4) => {
                    Ok((Self::HttpFmp4, InputFormat::Mp4))
                }
                Some(HttpMediaRoute::Whip | HttpMediaRoute::Whep) => {
                    Err(LiveCaptureError::UnsupportedWebRtc)
                }
                Some(HttpMediaRoute::Flv) | None => Ok((Self::HttpFlv, InputFormat::Flv)),
            },
            "rtmp" | "rtmps" => Ok((Self::Rtmp, InputFormat::Unknown)),
            "rtsp" | "rtsps" => Ok((Self::Rtsp, InputFormat::Rtsp)),
            "moq" | "moqt" | "quic" | "wt" => Ok((Self::Moq, InputFormat::Unknown)),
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

/// Budget counters cover queued input and the retained prefix. Protocol
/// metadata and reassembly also count, so these are not transport throughput.
#[derive(Debug, Clone, Copy)]
pub struct CaptureUsage {
    pub bytes: usize,
    pub records: usize,
    pub limits: CaptureLimits,
}

/// Fixed at connection time so a capture never starts or stops recording
/// HTTP messages halfway through a chunk.
#[derive(Debug, Clone, Copy, Default)]
pub struct CaptureOptions {
    pub limits: CaptureLimits,
    pub strip_transport: bool,
}

enum Input {
    Tap(Instant, TapEvent),
    HttpBody(Instant, HttpBodyKind, Bytes),
    HttpMedia(Range<usize>),
    HttpBox(Instant, TapUnitId, [u8; 4], usize),
    Manifest(Instant, ManifestKind, Bytes),
    Frame(SequencedMediaFrame),
}

impl Input {
    // A file recording has no network arrival clock. Its reader supplies
    // the same instant for all events, preserving the encoded media clock.
    fn apply(self, accumulator: &mut LiveSessionAccumulator, recorded_at: Option<Instant>) -> bool {
        match self {
            Self::Tap(now, event) => accumulator.push_tap_event(recorded_at.unwrap_or(now), event),
            Self::HttpBody(now, kind, raw) => return accumulator.push_http_body(now, kind, raw),
            Self::HttpMedia(window) => {
                accumulator.begin_http_media(window);
                return false;
            }
            Self::HttpBox(now, id, kind, len) => accumulator.push_http_box(now, id, kind, len),
            Self::Manifest(now, kind, raw) => {
                accumulator.push_manifest(recorded_at.unwrap_or(now), kind, raw)
            }
            Self::Frame(frame) => accumulator.push_media_frame(frame),
        }
        true
    }

    /// Bound both payload bytes and metadata (including fan-out and fragments).
    fn cost(&self) -> (usize, usize) {
        match self {
            Self::HttpBody(_, _, raw) | Self::Manifest(_, _, raw) => (raw.len(), 1),
            Self::HttpMedia(_) | Self::HttpBox(..) => (0, 1),
            Self::Frame(item) => {
                match &item.frame {
                    MediaFrame::Video { payload, .. } => {
                        (item.frame.payload_bytes_len(), 1 + payload.units_cnt())
                    }
                    MediaFrame::VideoConfig { config, .. } => {
                        // The accumulator retains an extra sub-unit only for a
                        // supplied avcC/hvcC. Do not synthesize one for budgeting.
                        match &**config {
                            VideoConfig::H264(h264) => h264
                                .avc_decoder_configuration_record
                                .as_ref()
                                .map_or((0, 1), |avcc| {
                                    (avcc.encode_to_bytes().map_or(0, |bytes| bytes.len()), 2)
                                }),
                            VideoConfig::Hevc(hevc) => hevc
                                .hvcc
                                .as_ref()
                                .map_or((0, 1), |hvcc| (hvcc.encoded_len(), 2)),
                            _ => (0, 1),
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
                    TapTransportKind::IsobmffBox { .. } => 0,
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
    format: InputFormat,
    limits: CaptureLimits,
    stop: Notify,
    finished: Condvar,
}

impl Feed {
    fn new(format: InputFormat, limits: CaptureLimits, bytes: usize) -> Self {
        Self {
            inbox: Mutex::new(Inbox {
                pending: Vec::new(),
                frames: 0,
                packets: 0,
                bytes,
                records: 0,
                status: LiveStatus::Connecting,
                paused: false,
                full: false,
            }),
            limits,
            format,
            stop: Notify::new(),
            finished: Condvar::new(),
        }
    }

    fn push(&self, input: Input) -> ClientUtilsResult<()> {
        // MP4 payloads are retained in their source boxes. Charge the frame
        // and its sub-units for metadata, never charge the same bytes twice.
        let (bytes, count) = match &input {
            Input::Frame(item) if self.format == InputFormat::Mp4 => {
                let extra = match &item.frame {
                    MediaFrame::Video { payload, .. } => payload.units_cnt(),
                    MediaFrame::VideoConfig { .. } => 3,
                    _ => 1,
                };
                (0, 1 + extra)
            }
            _ => input.cost(),
        };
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
            Input::HttpBox(..) | Input::Tap(_, TapEvent::TransportUnit { .. }) => {
                inbox.packets += 1;
                if self.format == InputFormat::Flv {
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
    const HTTP_BODY: bool = true;

    fn on_http_body(&mut self, now: Instant, kind: HttpBodyKind, raw: Bytes) {
        let _ = self.0.push(Input::HttpBody(now, kind, raw));
    }

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        // In a reconstructed FLV, the core's container index establishes exact
        // tag/frame links. Other clients need the separate correlation events.
        if matches!(&event, TapEvent::Qos(qos) if self.0.format == InputFormat::Flv || !matches!(qos, TapQosEvent::FrameLineage { .. }))
        {
            return;
        }
        let _ = self.0.push(Input::Tap(now, event));
    }
}

/// The HTTP-FLV demuxer supplies whole tags through WireTap.
/// Leave HTTP_BODY disabled so the native codec can skip framing callbacks,
/// and discard connection / header events before they consume any Feed budget.
struct FlvTagsOnly(CaptureWriter);

impl WireTap for FlvTagsOnly {
    const ENABLED: bool = true;

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        if matches!(
            &event,
            TapEvent::TransportUnit {
                kind: TapTransportKind::FlvTag { .. },
                ..
            }
        ) {
            self.0.on_event(now, event);
        }
    }
}

/// Retain each media byte once. Full captures share the original HTTP body,
/// stripped captures retain complete demuxed boxes. A manifest is protocol
/// signaling in either mode, regardless of URL spelling or HTTP content type.
struct IsobmffHttpTap {
    inner: CaptureWriter,
    strip: bool,
}

impl IsobmffHttpTap {
    fn new(inner: CaptureWriter, strip: bool) -> Self {
        Self { inner, strip }
    }
}

impl WireTap for IsobmffHttpTap {
    const ENABLED: bool = true;
    const HTTP_BODY: bool = true;

    fn on_http_media(&mut self, window: Range<usize>) {
        if !self.strip {
            let _ = self.inner.0.push(Input::HttpMedia(window));
        }
    }

    fn on_manifest(&mut self, now: Instant, kind: ManifestKind, raw: Bytes) {
        let _ = self.inner.0.push(Input::Manifest(now, kind, raw));
    }

    fn on_http_body(&mut self, now: Instant, kind: HttpBodyKind, raw: Bytes) {
        if !self.strip {
            self.inner.on_http_body(now, kind, raw);
        }
    }

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        match &event {
            TapEvent::TransportUnit {
                id,
                kind: TapTransportKind::IsobmffBox { box_type },
                payload,
                ..
            } => {
                if !self.strip {
                    let _ = self
                        .inner
                        .0
                        .push(Input::HttpBox(now, *id, *box_type, payload.len()));
                    return;
                }
            }
            TapEvent::Qos(TapQosEvent::FrameLineage { .. }) => {}
            _ if self.strip => return,
            _ => {}
        }
        self.inner.on_event(now, event);
    }
}

impl futures::Sink<SequencedMediaFrame> for CaptureWriter {
    type Error = ClientUtilsError;
    fn poll_ready(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<ClientUtilsResult<()>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<ClientUtilsResult<()>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn poll_close(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<ClientUtilsResult<()>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn start_send(
        self: std::pin::Pin<&mut Self>,
        item: SequencedMediaFrame,
    ) -> ClientUtilsResult<()> {
        if self.0.format == InputFormat::Flv
            || (self.0.format == InputFormat::Mp4 && item.frame.is_metadata())
        {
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
        Self::start_with_options(url, CaptureOptions::default())
    }

    pub fn start_with_limits(
        url: impl Into<String>,
        limits: CaptureLimits,
    ) -> LiveCaptureResult<Arc<Self>> {
        Self::start_with_options(
            url,
            CaptureOptions {
                limits,
                ..Default::default()
            },
        )
    }

    pub fn start_with_options(
        url: impl Into<String>,
        options: CaptureOptions,
    ) -> LiveCaptureResult<Arc<Self>> {
        let url = url.into();
        let (protocol, format) = LiveProtocol::from_url(&url)?;
        if options.strip_transport && !protocol.supports_strip() {
            return Err(LiveCaptureError::StripTransportUnsupported);
        }
        let parsed_url =
            Url::parse(&url).map_err(|e| LiveCaptureError::InvalidUrl(e.to_string()))?;
        if !parsed_url.has_host() {
            return Err(LiveCaptureError::InvalidUrl("missing host".into()));
        }
        let display_name = redact_url(&url);
        let accumulator = LiveSessionAccumulator::new(display_name.clone(), format);
        let feed = Arc::new(Feed::new(format, options.limits, accumulator.stats().2));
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
            // Only the stop branch below owns cancellation. Stop during setup
            // is reported as Cancelled because there is no session report yet.
            let pull = async move {
                let result = match protocol {
                    LiveProtocol::HttpFlv => {
                        let client = HttpFlvClient::<NativeHttp1Backend>::new(HttpFlvClientConfig{session:SessionOptions::ordered(),..Default::default()});
                        if options.strip_transport {
                            client.with_tap(FlvTagsOnly(tap))
                                .pull(&parsed_url, &mut sink, Some(&mut control_rx)).await
                        } else {
                            client.with_tap(tap)
                                .pull(&parsed_url, &mut sink, Some(&mut control_rx)).await
                        }
                    }
                        .map(|_| ())
                        .or_else(|e| match e {
                            HttpFlvClientError::ClientUtils(ClientUtilsError::Cancelled) => Ok(()),
                            HttpFlvClientError::UnexpectedHttpStatus { status, .. }
                            | HttpFlvClientError::ClientUtils(ClientUtilsError::HttpStatus { status, .. }) =>
                                Err(format!("HTTP-FLV request returned HTTP {status}")),
                            // Protocol errors may include the offending header or status line.
                            HttpFlvClientError::ClientUtils(ClientUtilsError::HttpProtocol(_)) =>
                                Err("HTTP-FLV protocol error".to_owned()),
                            other => Err(other.to_string()),
                        }),
                    LiveProtocol::HttpFmp4 => HttpFmp4Client::<NativeHttp1Backend>::new(
                        HttpFmp4ClientConfig {
                            session: SessionOptions::ordered(),
                            ..Default::default()
                        },
                    )
                    .with_tap(IsobmffHttpTap::new(tap, options.strip_transport))
                    .pull(&parsed_url, &mut sink, Some(&mut control_rx))
                    .await
                    .map(|_| ())
                    .or_else(|e| match e {
                        HttpFmp4ClientError::ClientUtils(ClientUtilsError::Cancelled) => Ok(()),
                        HttpFmp4ClientError::Mp4Adapter(Mp4AdapterError::MissingMoov) => {
                            Err(crate::errors::MISSING_INIT.to_owned())
                        }
                        HttpFmp4ClientError::Mp4Adapter(Mp4AdapterError::MissingMoof) => {
                            Err(crate::errors::MISSING_FRAGMENT.to_owned())
                        }
                        HttpFmp4ClientError::UnexpectedHttpStatus { status, .. }
                        | HttpFmp4ClientError::ClientUtils(ClientUtilsError::HttpStatus {
                            status,
                            ..
                        }) => Err(format!("HTTP-fMP4 request returned HTTP {status}")),
                        HttpFmp4ClientError::ClientUtils(ClientUtilsError::HttpProtocol(_)) => {
                            Err("HTTP-fMP4 protocol error".to_owned())
                        }
                        other => Err(other.to_string()),
                    }),
                    LiveProtocol::Hls => HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
                        session: SessionOptions::ordered(),
                        ..Default::default()
                    })
                    .with_tap(IsobmffHttpTap::new(tap, options.strip_transport))
                    .pull(&parsed_url, &mut sink, Some(&mut control_rx))
                    .await
                    .map(|_| ())
                    .or_else(|e| match e {
                        HlsClientError::ClientUtils(ClientUtilsError::Cancelled) => Ok(()),
                        HlsClientError::UnexpectedHttpStatus { status, .. }
                        | HlsClientError::ClientUtils(ClientUtilsError::HttpStatus {
                            status,
                            ..
                        }) => Err(format!("HLS request returned HTTP {status}")),
                        HlsClientError::ClientUtils(ClientUtilsError::HttpProtocol(_)) => {
                            Err("HLS protocol error".to_owned())
                        }
                        other => Err(other.to_string()),
                    }),
                    LiveProtocol::Dash => DashClient::<NativeHttp1Backend>::new(DashClientConfig {
                        session: SessionOptions::ordered(),
                        ..Default::default()
                    })
                    .with_tap(IsobmffHttpTap::new(tap, options.strip_transport))
                    .pull(&parsed_url, &mut sink, Some(&mut control_rx))
                    .await
                    .map(|_| ())
                    .or_else(|e| match e {
                        DashClientError::ClientUtils(ClientUtilsError::Cancelled) => Ok(()),
                        DashClientError::UnexpectedHttpStatus { status, .. }
                        | DashClientError::ClientUtils(ClientUtilsError::HttpStatus {
                            status,
                            ..
                        }) => Err(format!("DASH request returned HTTP {status}")),
                        DashClientError::ClientUtils(ClientUtilsError::HttpProtocol(_)) => {
                            Err("DASH protocol error".to_owned())
                        }
                        other => Err(other.to_string()),
                    }),
                    LiveProtocol::Rtmp => RtmpClient::new(RtmpClientConfig{session:SessionOptions::ordered(),..Default::default()})
                        .with_tap(tap)
                        .pull(&url, &mut sink, Some(&mut control_rx))
                        .await.map(|_| ()).or_else(|error| match error {
                            RtmpClientError::ClientUtils(ClientUtilsError::Cancelled) => Ok(()),
                            other => Err(other.to_string()),
                        }),
                    LiveProtocol::Rtsp => RtspClient::new(RtspClientConfig{session:SessionOptions::ordered(),..Default::default()})
                        .with_tap(tap)
                        .pull(&url, &mut sink, Some(&mut control_rx))
                        .await.map(|_| ()).or_else(|error| match error {
                            RtspClientError::ClientUtils(ClientUtilsError::Cancelled) => Ok(()),
                            other => Err(other.to_string()),
                        }),
                    LiveProtocol::Moq => MoqClient::new(MoqClientConfig{session:SessionOptions::ordered(),..Default::default()})
                        .with_tap(tap)
                        .pull_into_sink(&url, sink, Some(control_rx))
                        .await.or_else(|error| match error {
                            MoqClientError::ClientUtils(ClientUtilsError::Cancelled) => Ok(()),
                            other => Err(other.to_string()),
                        }),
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

    pub fn usage(&self) -> CaptureUsage {
        let inbox = self.feed.inbox.lock().unwrap();
        CaptureUsage {
            bytes: inbox.bytes,
            records: inbox.records,
            limits: self.feed.limits,
        }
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
        let (pending, terminal) = {
            let mut inbox = self.feed.inbox.lock().unwrap();
            let terminal = inbox.status.is_terminal();
            if respect_pause && inbox.paused && !terminal {
                return None;
            }
            (std::mem::take(&mut inbox.pending), terminal)
        };
        let mut changed = false;
        for item in pending {
            changed |= item.apply(&mut publisher.accumulator, None);
        }
        // A previous poll can have drained all pending fragments before the
        // terminal status arrives, including a stop or capture limit.
        if terminal {
            changed |= publisher.accumulator.finish_http();
        }
        if !changed && let Some(session) = &publisher.cached {
            return Some(session.clone());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supplied_hvcc_consumes_bytes_and_a_subunit_in_the_capture_budget() {
        use codec_common::video::HevcVideoConfig;
        use wire_codec::WireDecode;

        // A 23-byte configuration header followed by one PPS array.
        let raw = [
            1, 1, 0x40, 0, 0, 0, 0, 0, 0, 0, 0, 0, 90, 0xf0, 0, 0xfc, 0xfd, 0xf8, 0xf8, 0, 0, 0x0f,
            1, 0xa2, 0, 1, 0, 3, 0x44, 1, 0xc0,
        ];
        let frame = |hvcc| SequencedMediaFrame {
            frame_seq: 0,
            received_at: Instant::now(),
            frame: MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::Hevc(Box::new(HevcVideoConfig {
                    hvcc,
                    ..Default::default()
                }))),
                layer_id: None,
            },
        };
        assert_eq!(Input::Frame(frame(None)).cost(), (0, 1));
        let config = || frame(Some(WireDecode::decode_exact(raw.as_slice()).unwrap()));
        assert_eq!(Input::Frame(config()).cost(), (raw.len(), 2));
        for (max_bytes, max_records) in [(raw.len() - 1, 2), (raw.len(), 1)] {
            let feed = Feed::new(
                InputFormat::Unknown,
                CaptureLimits {
                    max_bytes,
                    max_records,
                },
                0,
            );
            assert!(feed.push(Input::Frame(config())).is_err());
            assert!(feed.inbox.lock().unwrap().pending.is_empty());
        }
        let mut live = LiveSessionAccumulator::new("hevc", InputFormat::Rtsp);
        live.push_media_frame(config());
        let session = live.snapshot();
        assert_eq!(session.source.as_slice(), &raw);
        assert_eq!(session.frames.len() + session.sub_units.len(), 2);
    }

    #[test]
    fn strip_transport_discards_tls_and_http_before_the_inbox() {
        let limits = CaptureLimits {
            max_bytes: 13,
            max_records: 0,
        };
        let feed = Arc::new(Feed::new(InputFormat::Flv, limits, 13));
        let mut writer = FlvTagsOnly(CaptureWriter(feed.clone()));
        let now = Instant::now();
        writer.on_event(
            now,
            TapEvent::Handshake(TapHandshakeEvent::TlsEstablished {
                protocol_version: "TLSv1.3",
                cipher_suite: "TLS_AES_128_GCM_SHA256",
                alpn: None,
                peer_certs_der: vec![Bytes::from_static(b"cert")],
            }),
        );
        writer.on_event(
            now,
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction: client_utils::tap::TapDir::Rx,
                status_code: Some(200),
                raw_head: Bytes::from_static(b"HTTP/1.1 200 OK\r\n\r\n"),
            }),
        );
        writer.on_http_body(now, HttpBodyKind::Body, Bytes::from_static(b"FLV"));
        let inbox = feed.inbox.lock().unwrap();
        assert!(!inbox.full);
        assert!(inbox.pending.is_empty());
        assert_eq!((inbox.bytes, inbox.records), (13, 0));
    }

    #[test]
    fn http_framing_and_payload_share_the_same_ordered_capture_budget() {
        for limits in [
            CaptureLimits {
                max_bytes: 13 + 3 + 4,
                ..Default::default()
            },
            CaptureLimits {
                max_records: 2,
                ..Default::default()
            },
        ] {
            let feed = Arc::new(Feed::new(InputFormat::Flv, limits, 13));
            let mut writer = CaptureWriter(feed.clone());
            let now = Instant::now();
            writer.on_http_body(
                now,
                HttpBodyKind::ChunkSize { size: 4 },
                Bytes::from_static(b"4\r\n"),
            );
            writer.on_http_body(now, HttpBodyKind::ChunkData, Bytes::from_static(b"abcd"));
            writer.on_http_body(
                now,
                HttpBodyKind::ChunkDelimiter,
                Bytes::from_static(b"\r\n"),
            );
            let inbox = feed.inbox.lock().unwrap();
            assert!(inbox.full);
            assert_eq!(inbox.bytes, 20);
            assert_eq!((inbox.frames, inbox.packets), (0, 0));
            assert!(matches!(
                &inbox.pending[..],
                [
                    Input::HttpBody(_, HttpBodyKind::ChunkSize { size: 4 }, _),
                    Input::HttpBody(_, HttpBodyKind::ChunkData, _),
                ]
            ));
            drop(inbox);

            // A poll drains the prefix before the failed status is published.
            // The final poll must still flush the chunk, without faking a CRLF.
            let handle = LiveCaptureHandle {
                display_name: "budget".to_owned(),
                protocol: LiveProtocol::HttpFlv,
                feed: feed.clone(),
                publisher: Mutex::new(Publisher {
                    accumulator: LiveSessionAccumulator::new("budget", InputFormat::Flv),
                    cached: None,
                }),
                control_tx: mpsc::channel(1).0,
            };
            let prefix = handle.snapshot();
            assert!(prefix.transport.is_empty());
            feed.finish(Ok(()));
            let (revision, terminal) = handle.snapshot_if_changed(prefix.revision).unwrap();
            assert_eq!(terminal.transport.len(), 1);
            assert!(terminal.transport[0].summary.contains("truncated"));
            assert_eq!(
                terminal.transport[0].http.as_ref().unwrap().bytes.as_ref(),
                b"4\r\nabcd"
            );
            assert!(handle.snapshot_if_changed(revision).is_none());
        }
    }

    #[test]
    fn from_url_detects_http_fmp4_hls_dash_and_httpflv() {
        assert_eq!(
            LiveProtocol::from_url("http://127.0.0.1:8000/fmp4/v1/live/demo").unwrap(),
            (LiveProtocol::HttpFmp4, InputFormat::Mp4)
        );
        assert_eq!(
            LiveProtocol::from_url("http://127.0.0.1:8000/hls/v1/live/demo/master.m3u8").unwrap(),
            (LiveProtocol::Hls, InputFormat::Mp4)
        );
        assert_eq!(
            LiveProtocol::from_url("http://127.0.0.1:8000/dash/v1/live/demo/manifest.mpd").unwrap(),
            (LiveProtocol::Dash, InputFormat::Mp4)
        );
        assert_eq!(
            LiveProtocol::from_url("http://127.0.0.1:8000/live_stream/v1/live/demo.flv").unwrap(),
            (LiveProtocol::HttpFlv, InputFormat::Flv)
        );
        assert_eq!(
            LiveProtocol::from_url("https://host/live_stream/v1/hls/main.flv").unwrap(),
            (LiveProtocol::HttpFlv, InputFormat::Flv)
        );
        assert_eq!(
            LiveProtocol::from_url("https://host/dash/init.mp4?token=a.mpd").unwrap(),
            (LiveProtocol::HttpFmp4, InputFormat::Mp4)
        );
        assert!(LiveProtocol::from_url("https://host/webrtc/v1/whep/live/s").is_err());
        for ext in [".fmp4", ".cmfv", ".cmfa", ".cmf", ".cmfs"] {
            assert_eq!(
                LiveProtocol::from_url(&format!("http://127.0.0.1:8000/live/demo{ext}")).unwrap(),
                (LiveProtocol::HttpFmp4, InputFormat::Mp4)
            );
        }
        assert_eq!(
            LiveProtocol::from_url("https://127.0.0.1:4443/moq/live/demo").unwrap(),
            (LiveProtocol::Moq, InputFormat::Unknown)
        );
    }

    #[test]
    fn mp4_capture_charges_media_once_and_preserves_protocol_signaling() {
        for strip in [false, true] {
            let feed = Arc::new(Feed::new(InputFormat::Mp4, CaptureLimits::default(), 0));
            let mut tap = IsobmffHttpTap::new(CaptureWriter(feed.clone()), strip);
            let now = Instant::now();
            let playlist = Bytes::from_static(b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
            tap.on_http_body(now, HttpBodyKind::Body, playlist.clone());
            tap.on_manifest(now, ManifestKind::HlsPlaylist, playlist.clone());
            let payload = Bytes::from(vec![0xAB; 4096]);
            tap.on_http_media(0..usize::MAX);
            tap.on_http_body(now, HttpBodyKind::Body, payload.clone());
            tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id: TapUnitId(0),
                    kind: TapTransportKind::IsobmffBox { box_type: *b"mdat" },
                    direction: client_utils::tap::TapDir::Rx,
                    payload,
                },
            );
            let inbox = feed.inbox.lock().unwrap();
            assert_eq!(inbox.packets, 1);
            assert_eq!(
                inbox.bytes,
                4096 + if strip {
                    playlist.len()
                } else {
                    playlist.len() * 2
                }
            );
            assert!(
                inbox
                    .pending
                    .iter()
                    .any(|i| matches!(i, Input::Manifest(..)))
            );
            assert_eq!(
                inbox
                    .pending
                    .iter()
                    .any(|i| matches!(i, Input::HttpBody(..))),
                !strip
            );
            assert_eq!(
                inbox
                    .pending
                    .iter()
                    .any(|i| matches!(i, Input::HttpBox(..))),
                !strip
            );
        }
    }
}
