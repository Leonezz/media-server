use std::{
    ops::Range,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

mod drivers;
mod recording;
pub use client_utils::http::redact_url;
use drivers::{Driver, Pull};
pub use recording::{open_recording, open_recording_observed, recording_manifest_extensions};

use analyzer_core::{
    AnalysisSession, CaptureBoundary, CaptureEnd, CaptureInput, CaptureLimit, CaptureRejection,
    InputFormat, RtpUnitLinks,
};
pub use analyzer_core::{CaptureDelivery, CaptureLimits, CaptureUsage, LiveProtocol};
use analyzer_inputs::{VideoInput, ingest::moq::MoqSignaling};
use client_utils::{
    errors::{ClientUtilsError, ClientUtilsResult},
    http::{native::NativeHttp1Backend, redact_url_for_debug},
    sink::{ClientControl, SequencedMediaFrame, SessionOptions},
    tap::{
        HttpBodyKind, HttpResponseLane, ManifestKind, TapBoxPosition, TapDir, TapEvent,
        TapFrameSource, TapHandshakeEvent, TapQosEvent, TapSignalingEvent, TapTransportKind,
        TapUnitId, WireTap,
    },
};
use dash_client::client::{DashClient, DashClientConfig};
use hls_client::client::{HlsClient, HlsClientConfig};
use httpflv_client::client::{HttpFlvClient, HttpFlvClientConfig};
use httpfmp4_client::client::{HttpFmp4Client, HttpFmp4ClientConfig};
use moq_client::client::{MoqClient, MoqClientConfig};
use rtmp_client::client::{RtmpClient, RtmpClientConfig};
use rtsp_client::client::{RtspClient, RtspClientConfig};
use tokio::sync::{Notify, mpsc};
use tokio_util::bytes::Bytes;
use url::Url;
use yams_diagnostics::{
    ContextError, Diagnostic, ResultExt, find_source, frame, log_failure, reason,
};

use crate::{
    accumulator::LiveSessionAccumulator,
    errors::{CaptureFailure, CaptureIssue, LiveCaptureError, LiveCaptureResult},
};

/// Result of inspecting a raw URL string for interactive capture forms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveUrlResolution {
    Ready {
        protocol: LiveProtocol,
        http_choices: Vec<LiveProtocol>,
    },
    NeedsHttpProtocol {
        choices: Vec<LiveProtocol>,
    },
    Invalid,
}

fn normalize_url_for_parse(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("srt://") {
        srt_proto::normalize_srt_url(trimmed)
    } else if trimmed.starts_with("rist://") {
        rist_proto::normalize_rist_url(trimmed).1
    } else {
        trimmed.to_owned()
    }
}

/// Resolve a live capture protocol strictly from an explicit selection or a
/// unique non-HTTP URL scheme. Never inspects HTTP paths or extensions.
pub fn resolve_protocol(
    raw: &str,
    explicit: Option<LiveProtocol>,
) -> LiveCaptureResult<(LiveProtocol, InputFormat)> {
    let protocol = resolve_driver(&Url::parse(&normalize_url_for_parse(raw))?, explicit)?.protocol;
    Ok((protocol, protocol.input_format()))
}

pub fn available_protocols() -> impl Iterator<Item = LiveProtocol> {
    drivers::installed().iter().map(|d| d.protocol)
}

/// Whether capture can pin the leaf certificate for this protocol.
pub fn supports_certificate_pins(protocol: LiveProtocol) -> bool {
    protocol == analyzer_inputs::protocols::MOQ
}

pub fn choices_for_scheme(scheme: &str) -> Vec<LiveProtocol> {
    available_protocols()
        .filter(|p| p.accepts_scheme(scheme))
        .collect()
}

fn resolve_driver(
    parsed: &Url,
    explicit: Option<LiveProtocol>,
) -> LiveCaptureResult<&'static Driver> {
    let mut choices = drivers::installed()
        .iter()
        .filter(|d| d.protocol.accepts_scheme(parsed.scheme()));
    if let Some(protocol) = explicit {
        return choices
            .find(|d| d.protocol == protocol)
            .ok_or(LiveCaptureError::ProtocolSchemeMismatch { protocol });
    }
    let first = choices.next().ok_or(LiveCaptureError::UnsupportedScheme)?;
    if choices.next().is_some() || matches!(parsed.scheme(), "http" | "https") {
        return Err(LiveCaptureError::ProtocolRequired);
    }
    Ok(first)
}

/// The same drivers feed the picker and capture admission. Changing a URL
/// to a unique scheme discards any stale selection from the HTTP picker.
pub fn resolve_url_for_ui(raw: &str, selected_http: Option<LiveProtocol>) -> LiveUrlResolution {
    let Ok(parsed) = Url::parse(&normalize_url_for_parse(raw)) else {
        return LiveUrlResolution::Invalid;
    };
    if !parsed.has_host() {
        return LiveUrlResolution::Invalid;
    }
    let choices = choices_for_scheme(parsed.scheme());
    if choices.is_empty() {
        return LiveUrlResolution::Invalid;
    }
    if choices.len() == 1 && !matches!(parsed.scheme(), "http" | "https") {
        return LiveUrlResolution::Ready {
            protocol: choices[0],
            http_choices: vec![],
        };
    }
    match selected_http.filter(|p| choices.contains(p)) {
        Some(protocol) => LiveUrlResolution::Ready {
            protocol,
            http_choices: choices,
        },
        None => LiveUrlResolution::NeedsHttpProtocol { choices },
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
    Failed(CaptureIssue),
}

impl LiveStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Stopped { .. } | Self::Failed(_))
    }
}

/// Fixed at connection time so a capture never starts or stops recording
/// HTTP messages halfway through a chunk.
#[derive(Debug, Clone, Default)]
pub struct CaptureOptions {
    pub protocol: Option<LiveProtocol>,
    /// Ordered by default. Live permits recovery at decodable boundaries.
    pub delivery: CaptureDelivery,
    pub limits: CaptureLimits,
    pub strip_transport: bool,
    /// Explicit SHA-256 leaf certificate pins for this MoQ connection only.
    /// Empty uses the normal system trust roots.
    pub moq_cert_sha256: Vec<String>,
    /// Optional STUN/TURN server URIs for WHEP capture only.
    pub ice_servers: Vec<String>,
}

impl CaptureOptions {
    /// Resolve the same capture contract for interactive and headless hosts
    /// before starting the client or allocating its feed.
    pub fn validate_protocol(&self, protocol: LiveProtocol) -> LiveCaptureResult<()> {
        if self.strip_transport && !protocol.supports_strip() {
            return Err(LiveCaptureError::StripTransportUnsupported);
        }
        if self.delivery == CaptureDelivery::Live && !protocol.live_delivery {
            return Err(LiveCaptureError::LiveDeliveryUnsupported { protocol });
        }
        Ok(())
    }
}

enum Input {
    Tap(Instant, TapEvent),
    Moq(Instant, TapDir, MoqSignaling),
    HttpHead(HttpResponseLane, Instant, TapDir, Option<u16>, Bytes),
    HttpBody(HttpResponseLane, Instant, HttpBodyKind, Bytes),
    HttpMedia(HttpResponseLane, Range<usize>),
    HttpBox(
        HttpResponseLane,
        Instant,
        TapUnitId,
        [u8; 4],
        usize,
        Option<TapBoxPosition>,
    ),
    HttpTsPacket(Instant, TapUnitId, usize, u16, u8, bool, bool, u64),
    Manifest(Instant, ManifestKind, Bytes),
    Frame(SequencedMediaFrame),
}

impl Input {
    // Classify only a rejected admission. In particular, never retain the
    // manifest, headers, participant identifiers, or a partial media buffer.
    fn category(&self) -> CaptureInput {
        match self {
            Self::Tap(_, TapEvent::TransportUnit { .. }) => CaptureInput::Transport,
            Self::Tap(_, TapEvent::Signaling(_)) | Self::Moq(..) | Self::HttpHead(..) => {
                CaptureInput::Signaling
            }
            Self::Tap(_, TapEvent::Handshake(_)) => CaptureInput::Handshake,
            Self::Tap(_, TapEvent::Qos(_)) => CaptureInput::Qos,
            Self::HttpBody(_, _, kind, _) => match kind {
                HttpBodyKind::Body => CaptureInput::HttpBody,
                HttpBodyKind::ChunkSize { .. } => CaptureInput::ChunkSize,
                HttpBodyKind::ChunkData => CaptureInput::ChunkData,
                HttpBodyKind::ChunkDelimiter => CaptureInput::ChunkDelimiter,
                HttpBodyKind::Trailers => CaptureInput::Trailers,
                HttpBodyKind::IncompleteChunk => CaptureInput::IncompleteChunk,
            },
            Self::HttpMedia(..) => CaptureInput::MediaWindow,
            Self::HttpBox(..) => CaptureInput::Box,
            Self::HttpTsPacket(..) => CaptureInput::TsPacket,
            Self::Manifest(..) => CaptureInput::Manifest,
            Self::Frame(_) => CaptureInput::Frame,
        }
    }

    // A file recording has no network arrival clock. Its reader supplies
    // the same instant for all events, preserving the encoded media clock.
    fn apply(self, accumulator: &mut LiveSessionAccumulator, recorded_at: Option<Instant>) {
        match self {
            Self::Tap(now, event) => accumulator.push_tap_event(recorded_at.unwrap_or(now), event),
            Self::Moq(now, direction, transcript) => {
                accumulator.push_moq_signaling(recorded_at.unwrap_or(now), direction, transcript)
            }
            Self::HttpHead(lane, now, direction, status, raw) => {
                accumulator.push_http_head(lane, now, direction, status, raw);
            }
            Self::HttpBody(HttpResponseLane::Serial, now, kind, raw) => {
                accumulator.push_http_body(now, kind, raw);
            }
            Self::HttpBody(lane, now, kind, raw) => {
                accumulator.push_paired_body(lane, now, kind, raw)
            }
            Self::HttpMedia(HttpResponseLane::Serial, window) => {
                accumulator.begin_http_media(window);
            }
            Self::HttpMedia(lane, window) => accumulator.begin_paired_media(lane, window),
            Self::HttpBox(HttpResponseLane::Serial, now, id, kind, len, position) => {
                accumulator.push_http_box(now, id, kind, len, position)
            }
            Self::HttpBox(lane, now, id, kind, len, position) => {
                accumulator.push_paired_box(lane, now, id, kind, len, position)
            }
            Self::HttpTsPacket(now, id, len, pid, cc, pusi, discontinuity, stream_offset) => {
                accumulator.push_http_ts_packet(
                    now,
                    id,
                    len,
                    pid,
                    cc,
                    pusi,
                    discontinuity,
                    stream_offset,
                )
            }
            Self::Manifest(now, kind, raw) => {
                accumulator.push_manifest(recorded_at.unwrap_or(now), kind, raw)
            }
            Self::Frame(frame) => accumulator.push_media_frame(frame),
        }
    }

    /// Bound both payload bytes and metadata (including fan-out and fragments).
    fn cost(&self) -> (usize, usize) {
        match self {
            Self::Moq(_, _, transcript) => (transcript.retained_bytes(), 1),
            Self::HttpHead(_, _, _, _, raw)
            | Self::HttpBody(_, _, _, raw)
            | Self::Manifest(_, _, raw) => (raw.len(), 1),
            Self::HttpMedia(..) | Self::HttpBox(..) | Self::HttpTsPacket(..) => (0, 1),
            Self::Frame(item) => VideoInput::from_frame(&item.frame)
                .map_or_else(|| (item.frame.payload_bytes_len(), 1), VideoInput::cost),
            Self::Tap(_, TapEvent::TransportUnit { payload, kind, .. }) => {
                let extra = match kind {
                    TapTransportKind::RtmpChunk { raw_header, .. } => raw_header.len(),
                    TapTransportKind::MoqObject { loc_header, .. } => {
                        return (
                            payload.len().saturating_add(loc_header.len()),
                            1 + usize::from(!loc_header.is_empty()),
                        );
                    }
                    TapTransportKind::FlvTag { .. } => flv_formats::file::PreviousTagSize::LEN,
                    TapTransportKind::IsobmffBox { .. } => 0,
                    _ => 0,
                };
                (payload.len() + extra, 1)
            }
            Self::Tap(_, TapEvent::Qos(TapQosEvent::FrameLineage { units, source, .. })) => {
                let extra = match source {
                    Some(TapFrameSource::RtpVideo(video)) => video.retained_records(),
                    Some(TapFrameSource::MpegTsVideo(video)) => video.retained_records(),
                    Some(TapFrameSource::MpegTsVvc(vvc)) => {
                        vvc.framed_slices.len()
                            + vvc.source.nals.len()
                            + vvc
                                .source
                                .pes
                                .iter()
                                .map(|pes| 1 + pes.header_slices.len())
                                .sum::<usize>()
                    }
                    _ => 0,
                };
                (0, 1 + units.len() + extra)
            }
            Self::Tap(
                _,
                TapEvent::Signaling(TapSignalingEvent::Sdp {
                    direction: TapDir::Rx,
                    negotiation: Some(_),
                    sdp_text,
                    ..
                }),
            ) => (sdp_text.len(), 2), // Signal and its negotiation link.
            Self::Tap(_, TapEvent::Signaling(sig)) => (
                match sig {
                    TapSignalingEvent::SipControl { .. } => 0,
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
                    TapHandshakeEvent::DtlsEstablished { .. } => 0,
                    _ => 0,
                },
                1,
            ),
            Self::Tap(_, TapEvent::Qos(TapQosEvent::LiveQueue(decision))) => {
                (0, 1 + decision.related_frames().count())
            }
            // Charge both negotiation and track lookups before admission.
            // A decision owns its input and any distinct window origin,
            // including references that arrive before the physical packet.
            Self::Tap(_, TapEvent::Qos(TapQosEvent::RtpTrackConfigured(_))) => (0, 3),
            Self::Tap(
                _,
                TapEvent::Qos(
                    TapQosEvent::SequenceGap { source, .. }
                    | TapQosEvent::RtpAdmission { source, .. }
                    | TapQosEvent::RtxRecovered { source, .. }
                    | TapQosEvent::RtxSkipped { source, .. },
                ),
            ) => {
                let units = RtpUnitLinks::new(source.unit, source.generation);
                (
                    0,
                    1 + units.links().count() + 2 * usize::from(source.negotiation.is_some()),
                )
            }
            // One runtime decision and its explicit input link, including
            // a link waiting for the datagram to arrive.
            Self::Tap(_, TapEvent::Qos(_)) => (0, 2),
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
    outcome: Option<Result<CaptureEnd, Arc<CaptureFailure>>>,
    accepted_inputs: usize,
    first_rejected: Option<CaptureRejection>,
}

impl Inbox {
    fn boundary(&self, limits: CaptureLimits) -> CaptureBoundary {
        let end = self.outcome.as_ref().map(|outcome| match outcome {
            Ok(end) => *end,
            Err(error) => match error.as_ref() {
                CaptureFailure::Limit { .. } => CaptureEnd::Limit,
                _ => CaptureEnd::Failed,
            },
        });
        CaptureBoundary {
            usage: CaptureUsage {
                bytes: self.bytes,
                records: self.records,
                limits,
            },
            accepted_inputs: self.accepted_inputs,
            first_rejected: self.first_rejected,
            end,
        }
    }

    fn status(&self) -> LiveStatus {
        let (frames, packets, bytes) = (self.frames, self.packets, self.bytes);
        match &self.outcome {
            Some(Err(error)) => LiveStatus::Failed(error.issue()),
            Some(Ok(_)) => LiveStatus::Stopped {
                frames,
                packets,
                bytes,
            },
            None if self.paused => LiveStatus::Paused {
                frames,
                packets,
                bytes,
            },
            None if self.records == 0 => LiveStatus::Connecting,
            None => LiveStatus::Streaming {
                frames,
                packets,
                bytes,
            },
        }
    }
}

/// Both client callbacks enqueue into one bounded inbox. The only consumer is the
/// snapshot publisher. It swaps the batch out before parsing, copying or running rules.
struct Feed {
    inbox: Mutex<Inbox>,
    format: InputFormat,
    is_mpegts: AtomicBool,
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
                outcome: None,
                paused: false,
                accepted_inputs: 0,
                first_rejected: None,
            }),
            limits,
            format,
            is_mpegts: AtomicBool::new(format == analyzer_inputs::formats::MPEG_TS),
            stop: Notify::new(),
            finished: Condvar::new(),
        }
    }

    // Tap callbacks cannot return a failure. Rejection always leaves a terminal
    // result or a latched limit, which also tells the media Sink to close.
    fn try_push(&self, input: Input) -> bool {
        self.try_push_with_samples(input, 0)
    }

    fn try_push_with_samples(&self, input: Input, samples: usize) -> bool {
        // MP4 payloads are retained in their source boxes. Charge the frame
        // and its sub-units for metadata, never charge the same bytes twice.
        let (bytes, count) = match &input {
            Input::Frame(item)
                if self.format == analyzer_inputs::formats::MP4
                    || self.is_mpegts.load(Ordering::Acquire) =>
            {
                let records = VideoInput::from_frame(&item.frame).map_or(2, |input| input.cost().1);
                (0, records)
            }
            _ => input.cost(),
        };
        self.push_locked(
            &mut self.inbox.lock().unwrap(),
            input,
            bytes,
            count.checked_add(samples),
        )
    }

    fn push_locked(
        &self,
        inbox: &mut Inbox,
        input: Input,
        bytes: usize,
        attempted_records: Option<usize>,
    ) -> bool {
        if inbox.first_rejected.is_some() || inbox.outcome.is_some() {
            return false;
        }
        let next_bytes = inbox
            .bytes
            .checked_add(bytes)
            .filter(|&v| v <= self.limits.max_bytes);
        let next_records = attempted_records
            .and_then(|n| inbox.records.checked_add(n))
            .filter(|&v| v <= self.limits.max_records);
        let (Some(next_bytes), Some(next_records)) = (next_bytes, next_records) else {
            let exceeded = if next_bytes.is_some() {
                CaptureLimit::Records
            } else if next_records.is_some() {
                CaptureLimit::Bytes
            } else {
                CaptureLimit::Both
            };
            inbox.first_rejected = Some(CaptureRejection {
                input: input.category(),
                exceeded,
                bytes,
                records: attempted_records,
            });
            self.stop.notify_one();
            return false;
        };
        match &input {
            Input::Frame(_) => inbox.frames += 1,
            Input::HttpBox(..)
            | Input::HttpTsPacket(..)
            | Input::Tap(_, TapEvent::TransportUnit { .. }) => {
                inbox.packets += 1;
                if self.format == analyzer_inputs::formats::FLV {
                    inbox.frames += 1;
                }
            }
            _ => {}
        }
        inbox.bytes = next_bytes;
        inbox.records = next_records;
        inbox.accepted_inputs += 1;
        inbox.pending.push(input);
        true
    }

    fn finish(&self, result: Result<CaptureEnd, CaptureFailure>) {
        let mut inbox = self.inbox.lock().unwrap();
        // Once a limit closes the sink, its own SinkClosed error must not
        // replace the actual reason the immutable prefix ended.
        let secondary = if inbox.first_rejected.is_some() {
            inbox.outcome = Some(Err(Arc::new(CaptureFailure::Limit {
                max_bytes: self.limits.max_bytes,
                max_records: self.limits.max_records,
                bytes: inbox.bytes,
                records: inbox.records,
            })));
            result.err()
        } else {
            inbox.outcome = Some(result.map_err(Arc::new));
            None
        };
        drop(inbox);
        self.finished.notify_all();
        if let Some(error) = secondary
            && !matches!(
                find_source::<ClientUtilsError>(&error),
                Some(ClientUtilsError::SinkClosed)
            )
        {
            log_failure!(
                WARN,
                "capture.cleanup",
                &error,
                error.diagnostic_or("capture.cleanup"),
                "Additional failure after capture reached its limit"
            );
        }
    }
}

struct CaptureWriter(Arc<Feed>);

impl WireTap for CaptureWriter {
    const ENABLED: bool = true;
    const HTTP_BODY: bool = true;

    fn on_http_body(&mut self, now: Instant, kind: HttpBodyKind, raw: Bytes) {
        self.0
            .try_push(Input::HttpBody(HttpResponseLane::Serial, now, kind, raw));
    }

    fn try_on_flush_cancelled(&mut self, now: Instant, frame_seq: u64, submission: u64) {
        if self.0.format != analyzer_inputs::formats::FLV
            && let Ok(mut inbox) = self.0.inbox.try_lock()
        {
            let input = Input::Tap(now, TapEvent::flush_cancelled(frame_seq, submission));
            let (bytes, count) = input.cost();
            self.0.push_locked(&mut inbox, input, bytes, Some(count));
        }
    }

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        // In a reconstructed FLV, the core's container index establishes exact
        // tag/frame links. Other clients need the separate correlation events.
        if let TapEvent::Qos(qos) = &event
            && (self.0.format == analyzer_inputs::formats::FLV
                || !matches!(
                    qos,
                    TapQosEvent::FrameLineage { .. }
                        | TapQosEvent::FrameDelivery { .. }
                        | TapQosEvent::LiveQueue(_)
                        | TapQosEvent::RtpTrackConfigured(_)
                        | TapQosEvent::SequenceGap { .. }
                        | TapQosEvent::RtxRecovered { .. }
                        | TapQosEvent::RtxSkipped { .. }
                        | TapQosEvent::RtpAdmission { .. }
                ))
        {
            return;
        }
        // The raw tap can hold a complete authorization token or signed URI.
        // Never put those bytes or the catalog's private namespace in the inbox.
        let input = match event {
            TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                direction,
                stream_id,
                raw_bytes,
                ..
            }) => Input::Moq(now, direction, MoqSignaling::capture(stream_id, raw_bytes)),
            TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                direction,
                raw_json,
                ..
            }) => Input::Moq(now, direction, MoqSignaling::catalog(raw_json)),
            event => Input::Tap(now, event),
        };
        self.0.try_push(input);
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

/// Forward only MPEG-TS packets, handshakes, and QoS lineage when `strip_transport` is enabled.
struct MpegTsOnlyTap {
    inner: CaptureWriter,
    strip: bool,
}

impl WireTap for MpegTsOnlyTap {
    const ENABLED: bool = true;

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        if self.strip
            && matches!(
                &event,
                TapEvent::TransportUnit {
                    kind: TapTransportKind::SrtPacket { .. }
                        | TapTransportKind::RistGre { .. }
                        | TapTransportKind::Rtp { .. }
                        | TapTransportKind::Rtcp { .. },
                    ..
                }
            )
        {
            return;
        }
        self.inner.on_event(now, event);
    }
}

/// Retain each media byte once. Full captures share the original HTTP body,
/// stripped captures retain complete demuxed boxes. A manifest is protocol
/// signaling in either mode, regardless of URL spelling or HTTP content type.
struct IsobmffHttpTap {
    inner: CaptureWriter,
    strip: bool,
    lane: HttpResponseLane,
}

impl IsobmffHttpTap {
    fn new(inner: CaptureWriter, strip: bool) -> Self {
        Self {
            inner,
            strip,
            lane: HttpResponseLane::Serial,
        }
    }
}

impl WireTap for IsobmffHttpTap {
    const ENABLED: bool = true;
    const HTTP_BODY: bool = true;

    fn on_http_lane(&mut self, lane: HttpResponseLane) {
        // Polling an idle reader must not consume a capture record.
        self.lane = lane;
    }

    fn on_http_media(&mut self, window: Range<usize>) {
        if !self.strip {
            self.inner.0.try_push(Input::HttpMedia(self.lane, window));
        }
    }

    fn on_manifest(&mut self, now: Instant, kind: ManifestKind, raw: Bytes) {
        self.inner.0.try_push(Input::Manifest(now, kind, raw));
    }

    fn on_http_body(&mut self, now: Instant, kind: HttpBodyKind, raw: Bytes) {
        if !self.strip {
            self.inner
                .0
                .try_push(Input::HttpBody(self.lane, now, kind, raw));
        }
    }

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        match &event {
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction,
                status_code,
                raw_head,
            }) if !self.strip && self.lane != HttpResponseLane::Serial => {
                self.inner.0.try_push(Input::HttpHead(
                    self.lane,
                    now,
                    *direction,
                    *status_code,
                    raw_head.clone(),
                ));
                return;
            }
            TapEvent::TransportUnit {
                id,
                kind: TapTransportKind::IsobmffBox { box_type, position },
                payload,
                ..
            } => {
                // A tiny run can expand to many records on a track with
                // no delivery callbacks. Charge those rows at box admission
                // in either storage mode, before the inbox lock is taken.
                let samples = mp4_formats::mp4_box::Mp4Box::declared_samples(payload);
                let input = if self.strip {
                    Input::Tap(now, event)
                } else {
                    Input::HttpBox(self.lane, now, *id, *box_type, payload.len(), *position)
                };
                self.inner.0.try_push_with_samples(input, samples);
                return;
            }
            TapEvent::TransportUnit {
                id,
                kind:
                    TapTransportKind::MpegTsPacket {
                        pid,
                        continuity_counter,
                        payload_unit_start,
                        discontinuity,
                        stream_offset,
                        ..
                    },
                payload,
                ..
            } => {
                self.inner.0.is_mpegts.store(true, Ordering::Release);
                let input = if self.strip {
                    Input::Tap(now, event)
                } else {
                    Input::HttpTsPacket(
                        now,
                        *id,
                        payload.len(),
                        *pid,
                        *continuity_counter,
                        *payload_unit_start,
                        *discontinuity,
                        *stream_offset,
                    )
                };
                self.inner.0.try_push(input);
                return;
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
        if self.0.format == analyzer_inputs::formats::FLV
            || ((self.0.format == analyzer_inputs::formats::MP4
                || self.0.is_mpegts.load(Ordering::Acquire))
                && item.frame.is_metadata())
        {
            return Ok(());
        }
        self.0
            .try_push(Input::Frame(item))
            .then_some(())
            .ok_or(ClientUtilsError::SinkClosed)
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

const STOP_GRACE: Duration = Duration::from_millis(500);

fn runtime() -> std::io::Result<tokio::runtime::Handle> {
    // Open is infrequent. Serialize initialization and keep only a successfully
    // constructed runtime so a transient resource failure remains retryable.
    static RUNTIME: Mutex<Option<tokio::runtime::Runtime>> = Mutex::new(None);
    let mut runtime = RUNTIME.lock().unwrap();
    if let Some(rt) = runtime.as_ref() {
        return Ok(rt.handle().clone());
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("yams-analyzer-live")
        .build()?;
    Ok(runtime.insert(rt).handle().clone())
}

pub fn start_capture_with_options(
    url: String,
    protocol: Option<LiveProtocol>,
    strip_transport: bool,
) -> LiveCaptureResult<(Arc<LiveCaptureHandle>, Arc<AnalysisSession>)> {
    let handle = LiveCaptureHandle::start_with_options(
        url,
        CaptureOptions {
            protocol,
            strip_transport,
            ..Default::default()
        },
    )?;
    let (_, snapshot) = handle
        .snapshot_if_changed(0)?
        .ok_or(LiveCaptureError::InitialSnapshot)?;
    Ok((handle, snapshot))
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
        let parsed_url = Url::parse(&normalize_url_for_parse(&url))?;
        let driver = resolve_driver(&parsed_url, options.protocol)?;
        let protocol = driver.protocol;
        let format = protocol.input_format();
        options.validate_protocol(protocol)?;
        if !parsed_url.has_host() {
            return Err(LiveCaptureError::MissingHost);
        }
        let moq_verification = drivers::moq_verification(protocol, options.moq_cert_sha256)?;
        let ice_servers = drivers::ice_servers(protocol, options.ice_servers)?;
        let display_name = redact_url_for_debug(&parsed_url);
        let drivers::PreparedPull { transport, start } = (driver.prepare)(url, parsed_url)?;
        let session = SessionOptions {
            delivery: match options.delivery {
                CaptureDelivery::Ordered => media_core::delivery::DeliveryPolicy::ordered(),
                CaptureDelivery::Live => media_core::delivery::DeliveryPolicy::live(),
            },
            ..Default::default()
        };
        let accumulator = LiveSessionAccumulator::for_capture(
            display_name.clone(),
            protocol,
            transport,
            options.delivery,
        );
        // Reconstructed inputs (e.g. FLV) already carry a header before
        // connecting. Charge it before handing ownership to the pull task.
        let initial_bytes = accumulator.stats().2;
        if initial_bytes > options.limits.max_bytes {
            return Err(LiveCaptureError::HeaderTooLarge {
                required: initial_bytes,
                limit: options.limits.max_bytes,
            });
        }
        let feed = Arc::new(Feed::new(format, options.limits, initial_bytes));
        let (control_tx, control_rx) = mpsc::channel(16);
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
        let rt = runtime().ctx(LiveCaptureError::Runtime, |error| {
            frame!("capture.runtime").with_reason(error.diagnostic())
        })?;
        let worker = rt.spawn(start(Pull {
            strip: options.strip_transport,
            session,
            moq_verification,
            ice_servers,
            feed: feed.clone(),
            control_rx,
        }));
        rt.spawn(supervise(feed, protocol, worker, control_tx));
        Ok(handle)
    }

    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    pub fn usage(&self) -> CaptureUsage {
        let inbox = self.feed.inbox.lock().unwrap();
        inbox.boundary(self.feed.limits).usage
    }

    pub fn status(&self) -> LiveStatus {
        self.feed.inbox.lock().unwrap().status()
    }

    /// The original error is owned by the handle, never by the UI summary.
    pub fn failure(&self) -> Option<Arc<CaptureFailure>> {
        self.feed
            .inbox
            .lock()
            .unwrap()
            .outcome
            .as_ref()?
            .as_ref()
            .err()
            .cloned()
    }

    pub fn snapshot(&self) -> analyzer_core::AnalyzerResult<AnalysisSession> {
        Ok(self
            .publish(false)?
            .expect("explicit snapshot always available")
            .as_ref()
            .clone())
    }

    /// A paused capture or unchanged revision has no update. Indexing errors
    /// propagate separately so readers never mistake a failed append for idle.
    pub fn snapshot_if_changed(
        &self,
        last_revision: u64,
    ) -> analyzer_core::AnalyzerResult<Option<(u64, Arc<AnalysisSession>)>> {
        Ok(self.publish(true)?.and_then(|session| {
            (session.revision != last_revision).then_some((session.revision, session))
        }))
    }

    fn publish(
        &self,
        respect_pause: bool,
    ) -> analyzer_core::AnalyzerResult<Option<Arc<AnalysisSession>>> {
        let mut publisher = self.publisher.lock().unwrap();
        let (pending, boundary) = {
            let mut inbox = self.feed.inbox.lock().unwrap();
            if respect_pause && inbox.paused && inbox.outcome.is_none() {
                return Ok(None);
            }
            // The counters and the inputs they paid for form one immutable
            // cut. New admissions during indexing belong to the next revision.
            (
                std::mem::take(&mut inbox.pending),
                inbox.boundary(self.feed.limits),
            )
        };
        if pending.is_empty()
            && let Some(cached) = &publisher.cached
            && cached.capture == Some(boundary)
        {
            return Ok(Some(cached.clone()));
        }
        // Invalidate before draining. A failed append must be retried even
        // when no more events arrive. The terminal cut flushes exactly once.
        publisher.cached = None;
        for item in pending {
            item.apply(&mut publisher.accumulator, None);
        }
        let session = Arc::new(publisher.accumulator.snapshot_capture(boundary)?);
        publisher.cached = Some(session.clone());
        Ok(Some(session))
    }

    pub fn is_paused(&self) -> bool {
        self.feed.inbox.lock().unwrap().paused
    }

    /// Freeze publication while continuing to collect traffic within the same bounds.
    pub fn set_paused(&self, is_paused: bool) {
        let mut inbox = self.feed.inbox.lock().unwrap();
        inbox.paused = is_paused;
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
            .wait_timeout_while(inbox, timeout, |i| i.outcome.is_none())
            .unwrap();
        match &inbox.outcome {
            Some(Ok(_)) => Ok(()),
            Some(Err(error)) => Err(LiveCaptureError::Session(error.clone())),
            None => Err(LiveCaptureError::StopTimeout),
        }
    }

    /// Success only confirms admission to the session's control queue.
    pub fn request_keyframe(&self) -> LiveCaptureResult<()> {
        use mpsc::error::TrySendError;
        match self.control_tx.try_send(ClientControl::RequestKeyFrame) {
            Ok(()) => Ok(()),
            Err(error @ TrySendError::Full(_)) => Err(error).at(LiveCaptureError::ControlFull),
            Err(error @ TrySendError::Closed(_)) => Err(error).at(LiveCaptureError::ControlClosed),
        }
    }
}

impl Drop for LiveCaptureHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

// Only the supervisor publishes a terminal result. Even a panic before the
// first callback must wake stop waiters and release the final snapshot.
async fn supervise(
    feed: Arc<Feed>,
    protocol: LiveProtocol,
    mut worker: tokio::task::JoinHandle<Result<(), CaptureFailure>>,
    control: mpsc::Sender<ClientControl>,
) {
    let mut completion = CaptureEnd::Completed;
    let exit = tokio::select! {
        biased;
        exit = &mut worker => exit,
        _ = feed.stop.notified() => {
            completion = CaptureEnd::StopRequested;
            // Include queue admission in the grace period. During setup the
            // worker may not yet poll control, or may already have exited.
            let graceful = async {
                if control.send(ClientControl::Stop).await.is_err() {
                    // Receiver closure alone cannot distinguish EOF from failure.
                    tracing::debug!(operation = "capture.stop", "Control receiver already closed");
                }
                (&mut worker).await
            };
            match tokio::time::timeout(STOP_GRACE, graceful).await {
                Ok(exit) => exit,
                Err(error) => {
                    completion = CaptureEnd::ForcedStop;
                    worker.abort();
                    log_failure!(WARN, "capture.stop", &error, reason!("capture.force_stop"),
                        "Capture exceeded its shutdown grace period", protocol = protocol.label());
                    worker.await
                }
            }
        },
    };
    let result = match exit {
        // abort() may race with a clean return. The join result is the only
        // evidence that the worker was actually cancelled.
        Ok(result) => result.map(|()| match completion {
            CaptureEnd::ForcedStop => CaptureEnd::StopRequested,
            end => end,
        }),
        Err(join) if completion == CaptureEnd::ForcedStop && join.is_cancelled() => Ok(completion),
        Err(join) => Err(join).ctx(CaptureFailure::Worker, |error| {
            let reason = if error.is_cancelled() {
                reason!("task.cancelled")
            } else {
                reason!("task.panicked")
            };
            frame!("capture.worker", protocol = protocol.label()).with_reason(reason)
        }),
    };
    feed.finish(result);
}

#[track_caller]
fn capture_result<T, E>(
    result: Result<T, E>,
    wrap: fn(ContextError) -> CaptureFailure,
    strip_transport: bool,
) -> Result<(), CaptureFailure>
where
    E: std::error::Error + Diagnostic + Send + Sync + 'static,
{
    if let Err(error) = &result
        && matches!(
            find_source::<ClientUtilsError>(error),
            Some(ClientUtilsError::Cancelled)
        )
    {
        return Ok(());
    }
    result.map(|_| ()).ctx(wrap, |e| {
        frame!("capture.pull", strip_transport).with_reason(e.diagnostic())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use media_core::MediaFrame;

    #[test]
    fn cancellation_skips_a_busy_inbox_and_respects_the_capture_budget() {
        let limits = CaptureLimits {
            max_bytes: 0,
            max_records: 2,
        };
        let feed = Arc::new(Feed::new(analyzer_inputs::formats::RTSP, limits, 0));
        let mut tap = CaptureWriter(feed.clone());
        let now = Instant::now();
        let held = feed.inbox.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            tap.try_on_flush_cancelled(now, 7, 1);
            tx.send(tap).unwrap();
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(5));
        drop(held);
        worker.join().unwrap();
        let mut tap = result.expect("cancellation waited for the capture inbox");
        tap.try_on_flush_cancelled(now, 8, 2);
        tap.try_on_flush_cancelled(now, 9, 3);
        let inbox = feed.inbox.lock().unwrap();
        assert!(matches!(
            inbox.pending.as_slice(),
            [Input::Tap(
                _,
                TapEvent::Qos(TapQosEvent::FrameDelivery {
                    frame_seq: 8,
                    submission: Some(2),
                    step: client_utils::tap::TapDeliveryStep::FlushCancelled,
                })
            )]
        ));
        assert_eq!(inbox.records, 2);
        assert_eq!(
            inbox.first_rejected.as_ref().unwrap().input,
            CaptureInput::Qos
        );
    }

    #[tokio::test(start_paused = true)]
    async fn one_slot_delivery_distinguishes_live_trimming_from_ordered_rejection() {
        use analyzer_core::{
            DeliveryStep, LiveQueueDecision, QueueEffect, QueueFrameAction, QueueTrigger,
            RecoveryCause,
        };
        use client_utils::sink::DeliveryDriver;
        use media_core::delivery::{DeliveryPolicy, QueueLimits};

        let limit = QueueLimits::new(1, 1 << 20, Duration::from_secs(2)).unwrap();
        for (policy, kept) in [
            (
                DeliveryPolicy::Live {
                    limits: limit,
                    recovery_timeout: Duration::from_secs(3),
                },
                22,
            ),
            (
                DeliveryPolicy::Ordered {
                    limits: limit,
                    stall_timeout: Duration::from_secs(2),
                },
                11,
            ),
        ] {
            let limits = CaptureLimits {
                max_records: 100,
                max_bytes: 1 << 20,
            };
            let feed = Arc::new(Feed::new(analyzer_inputs::formats::RTSP, limits, 0));
            let tap = Arc::new(Mutex::new(CaptureWriter(feed.clone())));
            let mut driver =
                DeliveryDriver::new_with_tap(CaptureWriter(feed.clone()), policy, true, &tap)
                    .unwrap();
            let mut acc = LiveSessionAccumulator::new("one slot", analyzer_inputs::formats::RTSP);
            let apply = |acc: &mut LiveSessionAccumulator| {
                for input in std::mem::take(&mut feed.inbox.lock().unwrap().pending) {
                    input.apply(acc, None);
                }
            };
            driver.offer(crate::tests::media(11)).unwrap();
            apply(&mut acc);
            let first = acc.snapshot().unwrap();
            assert_eq!(driver.offer(crate::tests::media(22)).is_ok(), kept == 22);
            driver.drain(true).await.unwrap();
            apply(&mut acc);
            let session = acc.snapshot().unwrap();
            assert_eq!(session.frames.len(), 1);
            assert!(first.queries().live_queue_events(11).is_none());
            let receipts: Vec<_> = session
                .transport
                .iter()
                .filter_map(|t| session.queries().delivery_evidence(t.id))
                .map(|e| (e.frame_seq, e.step, e.record))
                .collect();
            let record = Some(analyzer_core::FrameId(0));
            assert_eq!(
                receipts,
                [
                    (11, DeliveryStep::Offered, None),
                    (
                        22,
                        if kept == 22 {
                            DeliveryStep::Offered
                        } else {
                            DeliveryStep::OfferRejected
                        },
                        None
                    ),
                    (kept, DeliveryStep::Submitted, record),
                    (kept, DeliveryStep::Flushed, record),
                ]
            );
            let query = session.queries();
            if kept == 11 {
                assert!(query.live_queue_events(11).is_none());
                assert!(query.live_queue_events(22).is_none());
                continue;
            }
            let removed = query.live_queue_events(11).unwrap();
            let trigger = query.live_queue_events(22).unwrap();
            assert_eq!(removed.len(), 1);
            assert_eq!(trigger.len(), 2);
            assert_eq!(removed[0], trigger[0]);
            let cause = RecoveryCause::FrameLimit;
            for (event, frame, action) in [
                (trigger[0], 11, QueueFrameAction::Trimmed { cause }),
                (trigger[1], 22, QueueFrameAction::RecoveryPoint { cause }),
            ] {
                assert_eq!(
                    query.live_queue_decision(event),
                    Some(&LiveQueueDecision {
                        trigger: QueueTrigger::Offer { frame_seq: 22 },
                        effect: QueueEffect::Frame { frame, action },
                    })
                );
                assert!(query.delivery_evidence(event).is_none());
            }
        }
    }

    #[test]
    fn a_live_queue_decision_is_charged_for_each_distinct_input_before_admission() {
        use analyzer_core::{
            LiveQueueDecision, QueueEffect, QueueFrameAction, QueueTrigger, RecoveryCause,
        };
        let decision = |frame| {
            TapEvent::Qos(TapQosEvent::LiveQueue(LiveQueueDecision {
                trigger: QueueTrigger::Offer { frame_seq: 22 },
                effect: QueueEffect::Frame {
                    frame,
                    action: QueueFrameAction::Trimmed {
                        cause: RecoveryCause::ByteLimit,
                    },
                },
            }))
        };
        let now = Instant::now();
        assert_eq!(Input::Tap(now, decision(22)).cost(), (0, 2));
        let limits = CaptureLimits {
            max_bytes: 0,
            max_records: 2,
        };
        let feed = Arc::new(Feed::new(analyzer_inputs::formats::RTSP, limits, 0));
        CaptureWriter(feed.clone()).on_event(now, decision(11));
        let inbox = feed.inbox.lock().unwrap();
        assert!(inbox.pending.is_empty());
        assert_eq!(inbox.records, 0);
        let rejected = inbox.first_rejected.as_ref().unwrap();
        assert_eq!(rejected.input, CaptureInput::Qos);
        assert_eq!(rejected.records, Some(3));
    }

    #[test]
    fn a_capture_limit_after_submission_leaves_the_flush_unconfirmed() {
        use client_utils::tap::TapDeliveryStep;
        let limits = CaptureLimits {
            max_bytes: 0,
            max_records: 2,
        };
        let feed = Arc::new(Feed::new(analyzer_inputs::formats::RTSP, limits, 0));
        let mut tap = CaptureWriter(feed.clone());
        let now = Instant::now();
        for step in [TapDeliveryStep::Submitted, TapDeliveryStep::Flushed] {
            tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::FrameDelivery {
                    frame_seq: 8,
                    submission: Some(1),
                    step,
                }),
            );
        }
        let mut inbox = feed.inbox.lock().unwrap();
        let boundary = inbox.boundary(limits);
        assert_eq!(boundary.accepted_inputs, 1);
        assert_eq!(boundary.first_rejected.unwrap().input, CaptureInput::Qos);
        let mut acc = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
        for input in std::mem::take(&mut inbox.pending) {
            input.apply(&mut acc, Some(now));
        }
        let session = acc.snapshot().unwrap();
        assert_eq!(session.transport.len(), 1);
        let event = session
            .queries()
            .delivery_evidence(session.transport[0].id)
            .unwrap();
        assert_eq!(event.step, analyzer_core::DeliveryStep::Submitted);
        assert_eq!(event.record, None);
    }

    #[test]
    fn negotiation_links_are_charged_before_any_of_the_event_is_visible() {
        use crate::tests::rtp_negotiation::{description, receive, selected};
        use analyzer_core::{RtpLookup, RtpNegotiationId, SignalingId, TransportId};

        let id = RtpNegotiationId(1);
        let now = Instant::now();
        let events = [
            description(Some(id), TapDir::Rx),
            selected(id, 0),
            receive(Some(id), 1),
        ];
        // One SDP and its identity, a configuration with two indexes, and a
        // decision with an input link plus the same two indexes.
        for (records, accepted, used, rejected) in [
            (1, 0, 0, Some(2)),
            (4, 1, 2, Some(3)),
            (8, 2, 5, Some(4)),
            (9, 3, 9, None),
        ] {
            let limits = CaptureLimits {
                max_records: records,
                ..Default::default()
            };
            let feed = Arc::new(Feed::new(analyzer_inputs::formats::RTSP, limits, 0));
            let mut tap = CaptureWriter(feed.clone());
            for event in &events {
                tap.on_event(now, event.clone());
            }
            let mut inbox = feed.inbox.lock().unwrap();
            assert_eq!((inbox.accepted_inputs, inbox.records), (accepted, used));
            assert_eq!(inbox.first_rejected.and_then(|r| r.records), rejected);
            let mut acc = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
            for input in std::mem::take(&mut inbox.pending) {
                input.apply(&mut acc, None);
            }
            let session = acc.snapshot().unwrap();
            let q = session.queries();
            assert_eq!(
                q.rtp_remote_sdp(id),
                if accepted > 0 {
                    RtpLookup::Unique(SignalingId(0))
                } else {
                    RtpLookup::Missing
                }
            );
            assert_eq!(
                q.rtp_configuration(id, 0),
                if accepted > 1 {
                    RtpLookup::Unique(TransportId(0))
                } else {
                    RtpLookup::Missing
                }
            );
            assert_eq!(q.rtp_evidence(TransportId(1)).is_some(), accepted > 2);
            assert_eq!(
                q.rtp_track_events(id, Some(0))
                    .map_or(0, |events| events.len()),
                session.transport.len()
            );
        }
    }

    #[test]
    fn rtp_evidence_charges_each_input_link_before_admission_and_omits_feedback_text() {
        use client_utils::tap::{TapRtpAdmission, TapRtpSource};

        let limits = CaptureLimits {
            max_bytes: 0,
            max_records: 6,
        };
        let feed = Arc::new(Feed::new(analyzer_inputs::formats::RTSP, limits, 0));
        let mut tap = CaptureWriter(feed.clone());
        let source = TapRtpSource {
            negotiation: None,
            unit: TapUnitId(9),
            track_key: 1,
            media_ssrc: Some(7),
            generation: Some(TapUnitId(4)),
        };
        let now = Instant::now();
        for (generation, records) in [(None, 2), (Some(source.unit), 2), (source.generation, 3)] {
            let event = TapEvent::Qos(TapQosEvent::RtpAdmission {
                source: TapRtpSource {
                    generation,
                    ..source
                },
                seq: 12,
                decision: TapRtpAdmission::Accepted,
            });
            assert_eq!(Input::Tap(now, event).cost(), (0, records));
        }
        for event in [
            TapQosEvent::Feedback {
                kind: "NACK",
                direction: TapDir::Tx,
                detail: "PRIVATE".into(),
            },
            TapQosEvent::RtpAdmission {
                source,
                seq: 12,
                decision: TapRtpAdmission::Accepted,
            },
            TapQosEvent::SequenceGap {
                source,
                expected_seq: 11,
                actual_seq: 12,
            },
            TapQosEvent::RtxRecovered {
                source,
                rtx_ssrc: 8,
                rtx_seq: 20,
                recovered_seq: 11,
                repaired_gap: true,
            },
        ] {
            tap.on_event(now, TapEvent::Qos(event));
        }
        let mut inbox = feed.inbox.lock().unwrap();
        let boundary = inbox.boundary(limits);
        assert_eq!(boundary.accepted_inputs, 2);
        assert_eq!(boundary.usage.records, 6);
        assert_eq!(
            boundary.first_rejected,
            Some(CaptureRejection {
                input: CaptureInput::Qos,
                exceeded: CaptureLimit::Records,
                bytes: 0,
                records: Some(3),
            })
        );
        let mut acc = LiveSessionAccumulator::new("rtp", analyzer_inputs::formats::RTSP);
        for input in std::mem::take(&mut inbox.pending) {
            input.apply(&mut acc, Some(now));
        }
        let session = acc.snapshot().unwrap();
        assert_eq!(session.transport.len(), 2);
        assert!(matches!(
            session
                .queries()
                .rtp_evidence(session.transport[1].id)
                .unwrap()
                .decision,
            analyzer_core::RtpDecision::SequenceGap {
                expected_seq: 11,
                actual_seq: 12
            }
        ));
        assert!(session.packets.is_empty());
    }

    fn test_handle() -> (LiveCaptureHandle, mpsc::Receiver<ClientControl>) {
        let (control_tx, control_rx) = mpsc::channel(1);
        let feed = Arc::new(Feed::new(
            analyzer_inputs::formats::FLV,
            CaptureLimits::default(),
            13,
        ));
        let handle = LiveCaptureHandle {
            display_name: "test".into(),
            protocol: analyzer_inputs::protocols::HTTP_FLV,
            feed,
            publisher: Mutex::new(Publisher {
                accumulator: LiveSessionAccumulator::new("test", analyzer_inputs::formats::FLV),
                cached: None,
            }),
            control_tx,
        };
        (handle, control_rx)
    }

    #[tokio::test]
    async fn collector_panic_preserves_the_join_error_and_unblocks_waiters() {
        let (handle, rx) = test_handle();
        let worker = tokio::spawn(async move {
            drop(rx);
            panic!("PRIVATE_PANIC");
        });
        supervise(
            handle.feed.clone(),
            handle.protocol,
            worker,
            handle.control_tx.clone(),
        )
        .await;
        assert!(matches!(handle.status(), LiveStatus::Failed(_)));
        assert_eq!(
            handle.snapshot().unwrap().capture.unwrap().end,
            Some(CaptureEnd::Failed)
        );
        let error = handle.stop_and_wait(Duration::ZERO).unwrap_err();
        assert!(
            find_source::<tokio::task::JoinError>(&error)
                .unwrap()
                .is_panic()
        );
        let message = format!("{error:?} {}", error.public_message());
        assert!(
            message.contains("task.panicked") && message.contains("protocol=HTTP-FLV"),
            "{message}"
        );
        assert!(!message.contains("PRIVATE_"));
        assert!(matches!(
            handle.request_keyframe(),
            Err(LiveCaptureError::ControlClosed(_))
        ));
    }

    #[test]
    fn moq_handshake_failures_keep_typed_causes_and_only_display_safe_hints() {
        use moq_client::errors::MoqClientError;
        use moq_proto::errors::{MoqProtoError, QuicExtension};

        let classify = |cause: MoqProtoError| {
            let failure = capture_result(
                Err::<(), _>(MoqClientError::from(cause)),
                CaptureFailure::Moq,
                false,
            )
            .unwrap_err();
            assert!(matches!(
                find_source::<MoqClientError>(&failure),
                Some(MoqClientError::Proto(_))
            ));
            let issue = failure.issue();
            let session = LiveCaptureError::Session(Arc::new(failure));
            assert_eq!(session.to_string(), issue.to_string());
            assert!(!session.public_message().contains("PRIVATE_PEER"));
            issue
        };

        for (extension, issue) in [
            (QuicExtension::Datagram, CaptureIssue::MoqDatagramRequired),
            (
                QuicExtension::ResetStreamAt,
                CaptureIssue::MoqResetStreamAtRequired,
            ),
        ] {
            assert_eq!(
                classify(MoqProtoError::MissingQuicExtension(extension)),
                issue
            );
        }
        // The HTTP/3 decoder attaches a reviewed reason to Decode. Nothing
        // from the underlying error text may be used to classify a failure.
        for advertised in [false, true] {
            let context = frame!("moq.webtransport").with_reason(reason!(
                "moq.webtransport_setting_required",
                setting = 0x33_u64,
                advertised
            ));
            let error = ContextError::with_frame(std::io::Error::other("PRIVATE_PEER"), context)
                .into_variant(MoqProtoError::Decode);
            assert_eq!(
                classify(error),
                CaptureIssue::MoqWebTransportSettingRequired
            );
        }
        for status in [307, 403, 503] {
            assert_eq!(
                classify(MoqProtoError::ConnectRejected(status)),
                CaptureIssue::HttpStatus(status)
            );
        }
        assert_eq!(
            classify(MoqProtoError::ConnectRejected(600)),
            CaptureIssue::Other
        );
        assert_eq!(
            classify(MoqProtoError::Protocol("PRIVATE_PEER QUIC DATAGRAM")),
            CaptureIssue::Other
        );
    }

    #[test]
    fn a_limit_reports_an_independent_cleanup_failure_but_not_its_own_closed_sink() {
        use httpflv_client::errors::HttpFlvClientError;
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);
        for source in [
            ClientUtilsError::SinkClosed,
            ClientUtilsError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "PRIVATE_DETAIL",
            )),
        ] {
            let limits = CaptureLimits {
                max_records: 0,
                ..Default::default()
            };
            let feed = Feed::new(analyzer_inputs::formats::FLV, limits, 13);
            assert!(!feed.try_push(Input::HttpMedia(HttpResponseLane::Serial, 0..2)));
            feed.finish(
                capture_result(
                    Err::<(), _>(HttpFlvClientError::ClientUtils(source)),
                    CaptureFailure::HttpFlv,
                    false,
                )
                .map(|()| CaptureEnd::Completed),
            );
            assert!(matches!(
                feed.inbox.lock().unwrap().status(),
                LiveStatus::Failed(CaptureIssue::Limit { .. })
            ));
        }
        let output = logs.contents();
        assert_eq!(output.matches("capture.cleanup").count(), 1, "{output}");
        assert!(output.contains("io.broken_pipe") && !output.contains("PRIVATE_"));
        assert!(!output.contains("client.sink_closed"));
    }

    #[tokio::test(start_paused = true)]
    async fn full_control_queue_cannot_prevent_a_forced_stop_and_join() {
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);
        let (handle, rx) = test_handle();
        handle.request_keyframe().unwrap();
        let full = handle.request_keyframe().unwrap_err();
        assert!(matches!(full, LiveCaptureError::ControlFull(_)));
        assert!(find_source::<mpsc::error::TrySendError<ClientControl>>(&full).is_some());
        let worker = tokio::spawn(async move {
            let _rx = rx;
            std::future::pending().await
        });
        let worker_exit = worker.abort_handle();
        handle.stop();
        supervise(
            handle.feed.clone(),
            handle.protocol,
            worker,
            handle.control_tx.clone(),
        )
        .await;
        assert!(worker_exit.is_finished());
        handle.stop_and_wait(Duration::ZERO).unwrap();
        assert!(matches!(handle.status(), LiveStatus::Stopped { .. }));
        assert_eq!(
            handle.snapshot().unwrap().capture.unwrap().end,
            Some(CaptureEnd::ForcedStop)
        );
        let output = logs.contents();
        assert_eq!(
            output.matches("operation=\"capture.stop\"").count(),
            1,
            "{output}"
        );
        assert!(output.contains("capture.force_stop") && !output.contains("task.cancelled"));
    }

    #[test]
    fn admission_counts_demuxed_configuration_and_nested_picture_units() {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoConfig, VideoFrameInfo, VideoFrameUnit},
        };
        let config = |c| MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(c),
            layer_id: None,
        };
        let sample = |payload: VideoFrameUnit| MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                payload.codec_id(),
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload,
        };
        let cases = [
            (config(VideoConfig::Vp8(Default::default())), (8, 2)),
            (config(VideoConfig::Vp9(Default::default())), (8, 2)),
            (config(VideoConfig::Av1(Default::default())), (4, 2)),
            // Two pictures and the physical superframe index.
            (
                sample(VideoFrameUnit::Vp9 {
                    frame: Bytes::from_static(&[0x88, 0x8b, 0xc1, 1, 1, 0xc1]),
                }),
                (6, 4),
            ),
            // A sequence OBU (including the payload mount) and a frame OBU.
            (
                sample(VideoFrameUnit::Av1 {
                    frame: Bytes::from_static(&[0x0a, 4, 0x18, 0, 0, 0x11, 0x32, 1, 0x30]),
                }),
                (9, 4),
            ),
        ];
        for (frame, (bytes, records)) in cases {
            let item = || SequencedMediaFrame {
                frame_seq: 0,
                received_at: Instant::now(),
                frame: frame.clone(),
            };
            assert_eq!(Input::Frame(item()).cost(), (bytes, records));
            for (max_bytes, max_records, expected) in [
                (bytes - 1, records, false),
                (bytes, records - 1, false),
                (bytes, records, true),
            ] {
                let feed = Feed::new(
                    analyzer_inputs::formats::RTSP,
                    CaptureLimits {
                        max_bytes,
                        max_records,
                    },
                    0,
                );
                assert_eq!(feed.try_push(Input::Frame(item())), expected);
                assert_eq!(
                    feed.inbox.lock().unwrap().pending.len(),
                    usize::from(expected)
                );
            }
            let mut live = LiveSessionAccumulator::new("units", analyzer_inputs::formats::RTSP);
            live.push_media_frame(item());
            let session = live.snapshot().unwrap();
            assert_eq!(session.source.len(), bytes);
            assert_eq!(session.frames.len() + session.sub_units.len(), records);
        }
    }

    #[test]
    fn rtsp_vvc_declarations_charge_their_snapshot_without_physical_nals() {
        use rtp_formats::codec::vvc::{RtpVvcFmtp, VvcDonMode, VvcRtpPacket, VvcRtpPayload};
        use wire_codec::WireDecodeWith;

        let raw = include_bytes!("../../inputs/tests/vtm.vvc");
        let nal = |range: Range<usize>| {
            let packet = VvcRtpPacket::decode_with_exact(&raw[range], VvcDonMode::InOrder).unwrap();
            let VvcRtpPayload::Single(unit) = packet.payload else {
                panic!()
            };
            unit
        };
        let cfg = RtpVvcFmtp {
            sprop_sps: vec![nal(11..124)],
            sprop_pps: vec![nal(128..144)],
            ..Default::default()
        }
        .to_declarative_video_config()
        .unwrap()
        .unwrap();
        let bytes = size_of_val(&cfg) + cfg.retained_heap_bytes();
        let input = || SequencedMediaFrame {
            frame_seq: 0,
            received_at: Instant::now(),
            frame: MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(cfg.clone().into()),
                layer_id: None,
            },
        };
        assert_eq!(Input::Frame(input()).cost(), (bytes, 1));
        for (max_bytes, max_records, accepts) in
            [(bytes - 1, 1, false), (bytes, 0, false), (bytes, 1, true)]
        {
            let feed = Feed::new(
                analyzer_inputs::formats::RTSP,
                CaptureLimits {
                    max_bytes,
                    max_records,
                },
                0,
            );
            assert_eq!(feed.try_push(Input::Frame(input())), accepts);
            assert_eq!(
                feed.inbox.lock().unwrap().pending.len(),
                usize::from(accepts)
            );
        }
        let mut live = LiveSessionAccumulator::new("vvc", analyzer_inputs::formats::RTSP);
        live.push_media_frame(input());
        let session = live.snapshot().unwrap();
        assert!(session.source.as_slice().is_empty());
        assert!(session.sub_units.is_empty());
        assert_eq!(session.frames.len(), 1);
    }

    #[test]
    fn supplied_hvcc_consumes_bytes_and_a_subunit_in_the_capture_budget() {
        use codec_common::video::{HevcVideoConfig, VideoConfig};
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
                InputFormat::UNKNOWN,
                CaptureLimits {
                    max_bytes,
                    max_records,
                },
                0,
            );
            assert!(!feed.try_push(Input::Frame(config())));
            assert!(feed.inbox.lock().unwrap().pending.is_empty());
        }
        let mut live = LiveSessionAccumulator::new("hevc", analyzer_inputs::formats::RTSP);
        live.push_media_frame(config());
        let session = live.snapshot().unwrap();
        assert_eq!(session.source.as_slice(), &raw);
        assert_eq!(session.frames.len() + session.sub_units.len(), 2);
    }

    #[test]
    fn invalid_endpoints_fail_before_capture_admission() {
        use analyzer_inputs::protocols::{MOQ, RTSP};
        use moq_client::errors::MoqClientError;
        use rtsp_client::errors::RtspClientError;

        for (url, protocol) in [
            ("moqt://127.0.0.1:0/moq/live/PRIVATE", MOQ),
            ("wt://127.0.0.1/moq/PRIVATE", MOQ),
            ("https://127.0.0.1/moq/live/PRIVATE/../demo", MOQ),
            ("rtsp://viewer:PRIVATE@127.0.0.1:0/live/demo", RTSP),
            ("rtsps://viewer:PRIVATE@127.0.0.1/live/demo#PRIVATE", RTSP),
        ] {
            let selected = Some(protocol);
            assert_eq!(resolve_protocol(url, selected).unwrap().0, protocol);
            let error = LiveCaptureHandle::start_with_options(
                url,
                CaptureOptions {
                    protocol: selected,
                    ..Default::default()
                },
            )
            .err()
            .expect("an invalid endpoint must never return a capture handle");
            assert!(matches!(error, LiveCaptureError::InvalidUrl(_)));
            if protocol == MOQ {
                assert!(matches!(
                    find_source::<MoqClientError>(&error),
                    Some(MoqClientError::InvalidUrl(_))
                ));
            } else {
                assert!(matches!(
                    find_source::<RtspClientError>(&error),
                    Some(RtspClientError::InvalidUrl(_))
                ));
            }
            let diagnostic = format!("{error:?} {error} {}", error.public_message());
            assert!(!diagnostic.contains("PRIVATE"));
            assert!(!diagnostic.contains(url));
        }
    }

    #[test]
    fn a_reconstructed_header_must_fit_before_a_connection_is_started() {
        for limit in [1, 12] {
            let err = LiveCaptureHandle::start_with_options(
                "http://127.0.0.1:1/PRIVATE.flv?sig=PRIVATE",
                CaptureOptions {
                    protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                    limits: CaptureLimits {
                        max_bytes: limit,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .err()
            .expect("the header alone exceeds the budget");
            assert!(
                matches!(err, LiveCaptureError::HeaderTooLarge { required: 13, limit: cap } if cap == limit)
            );
            assert!(!err.public_message().contains("PRIVATE"));
        }
    }

    #[test]
    fn moqt_inbox_only_accepts_masked_control_and_budgeted_loc_records() {
        let raw = Bytes::from_static(b"\xaf\x00\x0a\x01\x08/PRIVATE");
        let catalog = Bytes::from_static(br#"{"version":"draft-02","tracks":[]}"#);
        let limits = CaptureLimits {
            max_bytes: raw.len() + catalog.len() + 5,
            max_records: 3,
        };
        let feed = Arc::new(Feed::new(InputFormat::UNKNOWN, limits, 0));
        let mut writer = CaptureWriter(feed.clone());
        let now = Instant::now();
        writer.on_event(
            now,
            TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                stream_id: 2,
                direction: TapDir::Tx,
                msg_kind: "PRIVATE",
                raw_bytes: raw,
            }),
        );
        writer.on_event(
            now,
            TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                direction: TapDir::Rx,
                namespace: "PRIVATE".into(),
                raw_json: catalog.clone(),
            }),
        );
        writer.on_event(
            now,
            TapEvent::TransportUnit {
                id: TapUnitId(10),
                direction: TapDir::Rx,
                kind: TapTransportKind::MoqObject {
                    request_id: 8,
                    delivery: client_utils::tap::TapMoqDelivery::Subgroup {
                        track_alias: 3,
                        subgroup_id: 0,
                    },
                    group_id: 0,
                    object_id: 1,
                    status: 0,
                    loc_header: Bytes::from_static(&[16, 1]),
                },
                payload: Bytes::from_static(&[0, 1, 2]),
            },
        );
        let mut inbox = feed.inbox.lock().unwrap();
        let [
            Input::Moq(_, TapDir::Tx, control),
            Input::Moq(_, TapDir::Rx, snapshot),
        ] = inbox.pending.as_slice()
        else {
            panic!("expected only safe signaling records");
        };
        assert_eq!(
            control.retained_bytes(),
            b"\xaf\x00\x0a\x01\x08/xxxxxxx".len()
        );
        assert_eq!(snapshot.retained_bytes(), catalog.len());
        let rejection = inbox.first_rejected.as_ref().unwrap();
        assert_eq!(rejection.exceeded, CaptureLimit::Records);
        assert_eq!(rejection.records, Some(2));
        assert_eq!(rejection.bytes, 5);
        assert_eq!(inbox.packets, 0);
        let pending = std::mem::take(&mut inbox.pending);
        drop(inbox);
        let mut acc = LiveSessionAccumulator::new("capture", InputFormat::UNKNOWN);
        for input in pending {
            input.apply(&mut acc, None);
        }
        let session = acc.snapshot().unwrap();
        assert_eq!(session.signaling.len(), 2);
        assert_eq!(
            session.signaling[0].redacted_frame().unwrap().as_ref(),
            b"\xaf\x00\x0a\x01\x08/xxxxxxx"
        );
        assert_eq!(
            session.signaling[1]
                .redacted_transcript()
                .unwrap()
                .as_bytes(),
            catalog.as_ref()
        );
        assert!(!format!("{:?}", session.signaling).contains("PRIVATE"));
    }

    #[test]
    fn strip_transport_discards_tls_and_http_before_the_inbox() {
        let limits = CaptureLimits {
            max_bytes: 13,
            max_records: 0,
        };
        let feed = Arc::new(Feed::new(analyzer_inputs::formats::FLV, limits, 13));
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
        assert!(inbox.first_rejected.is_none());
        assert!(inbox.pending.is_empty());
        assert_eq!((inbox.bytes, inbox.records), (13, 0));
    }

    #[test]
    fn only_the_terminal_cut_can_publish_while_paused() {
        let (handle, _) = test_handle();
        let idle = handle.snapshot().unwrap();
        let before = idle.capture.unwrap();
        assert_eq!(before.end, None);
        assert_eq!(before.accepted_inputs, 0);
        handle.set_paused(true);
        assert!(!handle.feed.try_push_with_samples(
            Input::HttpBody(
                HttpResponseLane::Serial,
                Instant::now(),
                HttpBodyKind::ChunkData,
                Bytes::from_static(b"PRIVATE")
            ),
            usize::MAX,
        ));
        assert!(handle.snapshot_if_changed(idle.revision).unwrap().is_none());
        handle.feed.finish(Ok(CaptureEnd::StopRequested));
        let (revision, terminal) = handle.snapshot_if_changed(idle.revision).unwrap().unwrap();
        let boundary = terminal.capture.unwrap();
        assert_eq!(boundary.usage, before.usage);
        assert_eq!(boundary.accepted_inputs, 0);
        assert_eq!(boundary.end, Some(CaptureEnd::Limit));
        assert_eq!(boundary.first_rejected.unwrap().records, None);
        assert_eq!(
            boundary.first_rejected.unwrap().exceeded,
            CaptureLimit::Records
        );
        assert_eq!(idle.capture.unwrap().first_rejected, None);
        assert_eq!(terminal.source_id, idle.source_id);
        assert!(handle.snapshot_if_changed(revision).unwrap().is_none());
    }

    #[test]
    fn http_framing_and_payload_share_the_same_ordered_capture_budget() {
        for (limits, exceeded) in [
            (
                CaptureLimits {
                    max_bytes: 13 + 3 + 4,
                    ..Default::default()
                },
                CaptureLimit::Bytes,
            ),
            (
                CaptureLimits {
                    max_records: 2,
                    ..Default::default()
                },
                CaptureLimit::Records,
            ),
            (
                CaptureLimits {
                    max_bytes: 20,
                    max_records: 2,
                },
                CaptureLimit::Both,
            ),
        ] {
            let feed = Arc::new(Feed::new(analyzer_inputs::formats::FLV, limits, 13));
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
            // A later rejected event must not replace the original cause.
            writer.on_http_body(now, HttpBodyKind::Trailers, Bytes::from_static(b"PRIVATE"));
            let inbox = feed.inbox.lock().unwrap();
            let rejection = CaptureRejection {
                input: CaptureInput::ChunkDelimiter,
                bytes: 2,
                records: Some(1),
                exceeded,
            };
            assert_eq!(inbox.first_rejected, Some(rejection));
            assert_eq!(inbox.bytes, 20);
            assert_eq!((inbox.frames, inbox.packets), (0, 0));
            assert!(matches!(
                &inbox.pending[..],
                [
                    Input::HttpBody(_, _, HttpBodyKind::ChunkSize { size: 4 }, _),
                    Input::HttpBody(_, _, HttpBodyKind::ChunkData, _),
                ]
            ));
            drop(inbox);

            // A poll drains the prefix before the failed status is published.
            // The final poll must still flush the chunk, without faking a CRLF.
            let handle = LiveCaptureHandle {
                display_name: "budget".to_owned(),
                protocol: analyzer_inputs::protocols::HTTP_FLV,
                feed: feed.clone(),
                publisher: Mutex::new(Publisher {
                    accumulator: LiveSessionAccumulator::new(
                        "budget",
                        analyzer_inputs::formats::FLV,
                    ),
                    cached: None,
                }),
                control_tx: mpsc::channel(1).0,
            };
            let prefix = handle.snapshot().unwrap();
            assert!(prefix.transport.is_empty());
            let boundary = prefix.capture.unwrap();
            assert_eq!(boundary.accepted_inputs, 2);
            assert_eq!(
                boundary.usage,
                CaptureUsage {
                    bytes: 20,
                    records: 2,
                    limits
                }
            );
            assert_eq!(boundary.first_rejected, Some(rejection));
            assert_eq!(boundary.end, None);
            feed.finish(Ok(CaptureEnd::Completed));
            let (revision, terminal) = handle
                .snapshot_if_changed(prefix.revision)
                .unwrap()
                .unwrap();
            assert_eq!(terminal.transport.len(), 1);
            assert_eq!(
                terminal.capture,
                Some(CaptureBoundary {
                    end: Some(CaptureEnd::Limit),
                    ..boundary
                })
            );
            assert_eq!(prefix.capture.unwrap().end, None);
            assert!(terminal.transport[0].summary.contains("truncated"));
            assert_eq!(
                terminal.transport[0].wire.as_ref().unwrap().bytes.as_ref(),
                b"4\r\nabcd"
            );
            assert!(handle.snapshot_if_changed(revision).unwrap().is_none());
        }
    }

    #[test]
    fn only_explicitly_supported_drivers_accept_live_delivery() {
        use analyzer_inputs::protocols::{RTSP, WHEP};
        for protocol in available_protocols() {
            let mut options = CaptureOptions::default();
            assert_eq!(options.delivery, CaptureDelivery::Ordered);
            options.validate_protocol(protocol).unwrap();
            options.delivery = CaptureDelivery::Live;
            if [RTSP, WHEP].contains(&protocol) {
                options.validate_protocol(protocol).unwrap();
            } else {
                assert!(matches!(
                    options.validate_protocol(protocol),
                    Err(LiveCaptureError::LiveDeliveryUnsupported { protocol: selected }) if selected == protocol
                ));
            }
        }
    }

    #[test]
    fn resolve_protocol_requires_explicit_choice_for_http_and_https() {
        for url in [
            "http://127.0.0.1:8000/fmp4/v1/live/demo",
            "http://127.0.0.1:8000/hls/v1/live/demo/master.m3u8",
            "http://127.0.0.1:8000/dash/v1/live/demo/manifest.mpd",
            "http://127.0.0.1:8000/live_stream/v1/live/demo.flv",
            "https://host/dash/init.mp4?token=a.mpd",
            "https://host/webrtc/v1/whep/live/s",
            "https://127.0.0.1:4443/moq/live/demo",
        ] {
            assert!(matches!(
                resolve_protocol(url, None),
                Err(LiveCaptureError::ProtocolRequired)
            ));
        }

        for (url, expected, format) in [
            (
                "rtmp://127.0.0.1:1935/live/demo",
                analyzer_inputs::protocols::RTMP,
                InputFormat::UNKNOWN,
            ),
            (
                "rtmps://127.0.0.1:1936/live/demo",
                analyzer_inputs::protocols::RTMP,
                InputFormat::UNKNOWN,
            ),
            (
                "rtsp://127.0.0.1:8554/live/demo",
                analyzer_inputs::protocols::RTSP,
                analyzer_inputs::formats::RTSP,
            ),
            (
                "rtsps://127.0.0.1:8555/live/demo",
                analyzer_inputs::protocols::RTSP,
                analyzer_inputs::formats::RTSP,
            ),
            (
                "moq://127.0.0.1:4443/moq/live/demo",
                analyzer_inputs::protocols::MOQ,
                InputFormat::UNKNOWN,
            ),
            (
                "moqt://127.0.0.1:4443/moq/live/demo",
                analyzer_inputs::protocols::MOQ,
                InputFormat::UNKNOWN,
            ),
            (
                "quic://127.0.0.1:4443/moq/live/demo",
                analyzer_inputs::protocols::MOQ,
                InputFormat::UNKNOWN,
            ),
            (
                "wt://127.0.0.1:4443/moq/live/demo",
                analyzer_inputs::protocols::MOQ,
                InputFormat::UNKNOWN,
            ),
        ] {
            assert_eq!(resolve_protocol(url, None).unwrap(), (expected, format));
        }

        for (url, explicit, format) in [
            (
                "http://127.0.0.1:8000/opaque/path",
                analyzer_inputs::protocols::HTTP_FLV,
                analyzer_inputs::formats::FLV,
            ),
            (
                "http://127.0.0.1:8000/live/demo.flv",
                analyzer_inputs::protocols::HTTP_FMP4,
                analyzer_inputs::formats::MP4,
            ),
            (
                "https://127.0.0.1:8443/cmaf/live/index.mpd",
                analyzer_inputs::protocols::HLS,
                analyzer_inputs::formats::MP4,
            ),
            (
                "https://127.0.0.1:8443/hls/live/index.m3u8",
                analyzer_inputs::protocols::DASH,
                analyzer_inputs::formats::MP4,
            ),
            (
                "https://127.0.0.1:4443/custom/live/demo",
                analyzer_inputs::protocols::MOQ,
                InputFormat::UNKNOWN,
            ),
        ] {
            assert_eq!(
                resolve_protocol(url, Some(explicit)).unwrap(),
                (explicit, format)
            );
        }

        for (url, explicit) in [
            (
                "http://127.0.0.1:4443/moq/live/demo",
                analyzer_inputs::protocols::MOQ,
            ),
            (
                "http://127.0.0.1:1935/live/demo",
                analyzer_inputs::protocols::RTMP,
            ),
            (
                "rtmp://127.0.0.1:1935/live/demo",
                analyzer_inputs::protocols::HTTP_FLV,
            ),
            (
                "rtsp://127.0.0.1:8554/live/demo",
                analyzer_inputs::protocols::HLS,
            ),
            (
                "moqt://127.0.0.1:4443/moq/live/demo",
                analyzer_inputs::protocols::DASH,
            ),
        ] {
            assert!(matches!(
                resolve_protocol(url, Some(explicit)),
                Err(LiveCaptureError::ProtocolSchemeMismatch { protocol }) if protocol == explicit
            ));
        }

        assert_eq!(
            resolve_url_for_ui("http://example.org/live.flv", None),
            LiveUrlResolution::NeedsHttpProtocol {
                choices: vec![
                    analyzer_inputs::protocols::HTTP_FLV,
                    analyzer_inputs::protocols::HTTP_FMP4,
                    analyzer_inputs::protocols::HTTP_TS,
                    analyzer_inputs::protocols::HLS,
                    analyzer_inputs::protocols::DASH,
                    analyzer_inputs::protocols::WHEP
                ]
            }
        );
        assert_eq!(
            resolve_url_for_ui(
                "http://example.org/live.flv",
                Some(analyzer_inputs::protocols::MOQ)
            ),
            LiveUrlResolution::NeedsHttpProtocol {
                choices: vec![
                    analyzer_inputs::protocols::HTTP_FLV,
                    analyzer_inputs::protocols::HTTP_FMP4,
                    analyzer_inputs::protocols::HTTP_TS,
                    analyzer_inputs::protocols::HLS,
                    analyzer_inputs::protocols::DASH,
                    analyzer_inputs::protocols::WHEP
                ]
            }
        );
        assert_eq!(
            resolve_url_for_ui(
                "http://example.org/live.flv",
                Some(analyzer_inputs::protocols::HTTP_FLV)
            ),
            LiveUrlResolution::Ready {
                protocol: analyzer_inputs::protocols::HTTP_FLV,
                http_choices: vec![
                    analyzer_inputs::protocols::HTTP_FLV,
                    analyzer_inputs::protocols::HTTP_FMP4,
                    analyzer_inputs::protocols::HTTP_TS,
                    analyzer_inputs::protocols::HLS,
                    analyzer_inputs::protocols::DASH,
                    analyzer_inputs::protocols::WHEP
                ]
            }
        );
        assert_eq!(
            resolve_url_for_ui(
                "http://example.org/live.ts",
                Some(analyzer_inputs::protocols::HTTP_TS)
            ),
            LiveUrlResolution::Ready {
                protocol: analyzer_inputs::protocols::HTTP_TS,
                http_choices: vec![
                    analyzer_inputs::protocols::HTTP_FLV,
                    analyzer_inputs::protocols::HTTP_FMP4,
                    analyzer_inputs::protocols::HTTP_TS,
                    analyzer_inputs::protocols::HLS,
                    analyzer_inputs::protocols::DASH,
                    analyzer_inputs::protocols::WHEP
                ]
            }
        );
        assert_eq!(
            resolve_url_for_ui(
                "http://example.org/whep/live",
                Some(analyzer_inputs::protocols::WHEP)
            ),
            LiveUrlResolution::Ready {
                protocol: analyzer_inputs::protocols::WHEP,
                http_choices: vec![
                    analyzer_inputs::protocols::HTTP_FLV,
                    analyzer_inputs::protocols::HTTP_FMP4,
                    analyzer_inputs::protocols::HTTP_TS,
                    analyzer_inputs::protocols::HLS,
                    analyzer_inputs::protocols::DASH,
                    analyzer_inputs::protocols::WHEP
                ]
            }
        );
        assert_eq!(
            resolve_url_for_ui("https://example.org/moq/live/cam", None),
            LiveUrlResolution::NeedsHttpProtocol {
                choices: vec![
                    analyzer_inputs::protocols::HTTP_FLV,
                    analyzer_inputs::protocols::HTTP_FMP4,
                    analyzer_inputs::protocols::HTTP_TS,
                    analyzer_inputs::protocols::HLS,
                    analyzer_inputs::protocols::DASH,
                    analyzer_inputs::protocols::WHEP,
                    analyzer_inputs::protocols::MOQ
                ]
            }
        );
        assert_eq!(
            resolve_url_for_ui(
                "https://example.org/moq/live/cam",
                Some(analyzer_inputs::protocols::MOQ)
            ),
            LiveUrlResolution::Ready {
                protocol: analyzer_inputs::protocols::MOQ,
                http_choices: vec![
                    analyzer_inputs::protocols::HTTP_FLV,
                    analyzer_inputs::protocols::HTTP_FMP4,
                    analyzer_inputs::protocols::HTTP_TS,
                    analyzer_inputs::protocols::HLS,
                    analyzer_inputs::protocols::DASH,
                    analyzer_inputs::protocols::WHEP,
                    analyzer_inputs::protocols::MOQ
                ]
            }
        );
        assert_eq!(
            resolve_url_for_ui("rtsp://viewer:secret@[::1]:8554/live", None),
            LiveUrlResolution::Ready {
                protocol: analyzer_inputs::protocols::RTSP,
                http_choices: vec![]
            }
        );
        assert_eq!(
            resolve_url_for_ui("rtsp:///no-host", None),
            LiveUrlResolution::Invalid
        );
        assert_eq!(
            resolve_url_for_ui("ftp://example.org/live", None),
            LiveUrlResolution::Invalid
        );
    }

    #[test]
    fn paired_http_keeps_wire_order_and_maps_a_box_across_the_other_response() {
        use HttpResponseLane::{Companion, Primary};
        use analyzer_core::WireDirection;

        let (handle, mut tap) = paired_capture(Default::default());
        let head = Bytes::from_static(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
        let size = Bytes::from_static(b"8\r\n");
        let crlf = Bytes::from_static(b"\r\n");
        let a = Bytes::from_static(b"\0\0\0\x08free");
        let b = Bytes::from_static(b"\0\0\0\x08skip");
        let start = Instant::now();
        let time = |step| start + std::time::Duration::from_millis(step);
        let begin = |tap: &mut IsobmffHttpTap, lane, step| {
            tap.on_http_lane(lane);
            tap.on_event(
                time(step),
                TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                    direction: TapDir::Rx,
                    status_code: Some(200),
                    raw_head: head.clone(),
                }),
            );
            tap.on_http_media(0..usize::MAX);
            tap.on_http_body(
                time(step + 1),
                HttpBodyKind::ChunkSize { size: 8 },
                size.clone(),
            );
        };
        let complete = |tap: &mut IsobmffHttpTap, step, unit, payload: Bytes| {
            let id = TapUnitId(unit);
            tap.on_event(
                time(step),
                TapEvent::TransportUnit {
                    id,
                    kind: TapTransportKind::IsobmffBox {
                        box_type: payload[4..].try_into().unwrap(),
                        position: Some(TapBoxPosition {
                            stream: id,
                            init: None,
                            discontinuity_sequence: None,
                            offset: 0,
                        }),
                    },
                    direction: TapDir::Rx,
                    payload,
                },
            );
            tap.on_http_body(time(step + 1), HttpBodyKind::ChunkDelimiter, crlf.clone());
        };
        begin(&mut tap, Primary, 0);
        tap.on_http_body(time(2), HttpBodyKind::ChunkData, a.slice(..3));
        begin(&mut tap, Companion, 3);
        tap.on_http_body(time(5), HttpBodyKind::ChunkData, b.clone());
        complete(&mut tap, 6, 0, b.clone());

        let prefix = handle.snapshot().unwrap();
        let first = head.len() + size.len();
        let second = 2 * first + 3;
        assert_eq!(prefix.source.as_slice(), b.as_ref());
        assert_eq!(prefix.wire_media_spans(0..8)[0].wire, second..second + 8);
        assert_eq!(prefix.packets.len(), 1);
        let (record, local) = prefix.wire_record_at(WireDirection::Rx, first).unwrap();
        assert!(prefix.transport_packet_at(record, local).is_none());

        tap.on_http_lane(Primary);
        tap.on_http_body(time(8), HttpBodyKind::ChunkData, a.slice(3..));
        complete(&mut tap, 9, 1, a.clone());
        let session = handle.snapshot().unwrap();
        let rx = session.wire_stream(WireDirection::Rx).unwrap();
        let expected = [
            &head[..],
            &size,
            &a[..3],
            &head,
            &size,
            &b,
            &crlf,
            &a[3..],
            &crlf,
        ]
        .concat();
        assert_eq!(rx.as_slice(), expected);
        assert!(session.transport.iter().map(|e| e.timestamp_us).is_sorted());
        assert_eq!(session.source.as_slice(), [b.as_ref(), a.as_ref()].concat());
        assert_eq!(session.packets.len(), 2);
        let segments = session.wire_media_spans(8..16);
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].wire, first..first + 3);
        assert_eq!(segments[0].media, 8..11);
        assert_eq!(segments[1].wire, second + 10..second + 15);
        assert_eq!(segments[1].media, 11..16);
        for byte in 0..rx.len() {
            let (id, local) = session.wire_record_at(WireDirection::Rx, byte).unwrap();
            let packet = session.transport_packet_at(id, local).map(|p| p.index);
            let expected = if (second..second + 8).contains(&byte) {
                Some(0)
            } else if segments.iter().any(|s| s.wire.contains(&byte)) {
                Some(1)
            } else {
                None
            };
            assert_eq!(packet, expected, "wire byte {byte}");
        }
        assert!(prefix.transport_packet_at(record, local).is_none());
        assert_eq!(prefix.source.as_slice(), b.as_ref());
    }

    fn paired_capture(limits: CaptureLimits) -> (LiveCaptureHandle, IsobmffHttpTap) {
        let format = analyzer_inputs::formats::MP4;
        let feed = Arc::new(Feed::new(format, limits, 0));
        let tap = IsobmffHttpTap::new(CaptureWriter(feed.clone()), false);
        let handle = LiveCaptureHandle {
            display_name: "paired".into(),
            protocol: analyzer_inputs::protocols::DASH,
            feed,
            publisher: Mutex::new(Publisher {
                accumulator: LiveSessionAccumulator::new("paired", format),
                cached: None,
            }),
            control_tx: mpsc::channel(1).0,
        };
        (handle, tap)
    }

    #[test]
    fn paired_http_publishes_complete_boxes_without_waiting_for_aligned_reads() {
        use HttpResponseLane::{Companion, Primary};
        use analyzer_core::{
            EntityAnchor, PacketId, TransportId, WireDirection, inspect_lineage_node,
        };
        let mut live = LiveSessionAccumulator::new("unaligned", analyzer_inputs::formats::MP4);
        let start = Instant::now();
        let time = |step| start + Duration::from_millis(step);
        let a = Bytes::from_static(b"\0\0\0\x08free\0\0\0\x08skip\0\0\0");
        let b = Bytes::from_static(b"\0\0\0\x08wide");
        let pos = |stream, offset| {
            Some(TapBoxPosition {
                stream: TapUnitId(stream),
                init: None,
                discontinuity_sequence: None,
                offset,
            })
        };
        live.begin_paired_media(Primary, 0..usize::MAX);
        live.begin_paired_media(Companion, 0..usize::MAX);
        live.push_paired_body(Primary, time(0), HttpBodyKind::Body, a.slice(..11));
        live.push_paired_box(Primary, time(1), TapUnitId(0), *b"free", 8, pos(0, 0));
        let before = live.snapshot().unwrap();
        let first = TransportId(0);
        assert_eq!(before.source.as_slice(), &a[..8]);
        assert!(before.transport_packet_at(first, 8).is_none());

        live.push_paired_body(Companion, time(2), HttpBodyKind::Body, b.clone());
        live.push_paired_box(Companion, time(3), TapUnitId(1), *b"wide", 8, pos(1, 0));
        live.push_paired_body(Primary, time(4), HttpBodyKind::Body, a.slice(11..));
        live.push_paired_box(Primary, time(5), TapUnitId(2), *b"skip", 8, pos(0, 8));
        let session = live.snapshot().unwrap();
        assert_eq!(session.source.as_slice(), [&a[..8], &b, &a[8..16]].concat());
        assert_eq!(
            session.wire_stream(WireDirection::Rx).unwrap().as_slice(),
            [&a[..11], &b, &a[11..]].concat()
        );
        assert!(session.packets.iter().map(|p| p.arrival_us).is_sorted());
        assert_eq!(
            session.transport_packet_ranges(first).collect::<Vec<_>>(),
            [0..1, 2..3]
        );
        assert_eq!(
            session
                .transport_packets(first)
                .map(|p| p.index)
                .collect::<Vec<_>>(),
            [0, 2]
        );
        let wire = session.transport[0].wire.as_ref().unwrap();
        assert_eq!(
            wire.media_spans().collect::<Vec<_>>(),
            [(0..8, 0..8), (8..11, 16..19)]
        );
        assert_eq!(wire.media_slice(7..9), None);
        assert_eq!(wire.media_slice(8..11), Some(16..19));
        assert_eq!(wire.packet_overlap(&session.packets[1]), None);
        let segments = session.wire_media_spans(7..20);
        assert_eq!(
            segments.iter().map(|s| s.wire.clone()).collect::<Vec<_>>(),
            [7..8, 11..19, 8..11, 19..20]
        );
        let lineage = session.resolve_lineage(EntityAnchor::Transport(first));
        let view = inspect_lineage_node(&session, lineage.active_node().unwrap()).unwrap();
        assert_eq!(
            view.transport_packet_nodes()
                .map(|(_, id)| id)
                .collect::<Vec<_>>(),
            [PacketId(0), PacketId(2)]
        );
        assert!(before.transport_packet_at(first, 8).is_none());
        assert_eq!(
            session.transport_packet_at(first, 8).unwrap().id,
            PacketId(2)
        );

        // A new response retains the incomplete tail without borrowing its
        // bytes for the next box, or cancelling the other lane's prefix.
        live.push_paired_body(Companion, time(6), HttpBodyKind::Body, b.slice(..2));
        live.push_http_head(
            Primary,
            time(7),
            TapDir::Rx,
            Some(200),
            Bytes::from_static(b"HTTP/1.1 200 OK\r\n\r\n"),
        );
        live.begin_paired_media(Primary, 0..usize::MAX);
        live.push_paired_body(Companion, time(8), HttpBodyKind::Body, b.slice(2..));
        live.push_paired_box(Companion, time(9), TapUnitId(3), *b"wide", 8, pos(1, 8));
        live.push_paired_body(Primary, time(10), HttpBodyKind::Body, a.slice(..8));
        live.push_paired_box(Primary, time(11), TapUnitId(4), *b"free", 8, pos(0, 16));
        live.finish_http();
        let final_session = live.snapshot_final().unwrap();
        assert_eq!(final_session.packets.len(), 5);
        assert_eq!(
            &final_session.source.as_slice()[24..],
            [&a[16..], &b, &a[..8]].concat()
        );
        assert!(
            final_session
                .transport_packet_at(TransportId(2), 5)
                .is_none()
        );
        assert_eq!(final_session.wire_media_spans(27..35).len(), 2);
    }

    #[test]
    fn paired_http_shares_capture_limits_and_finishes_only_the_observed_prefix() {
        use HttpResponseLane::{Companion, Primary};
        for end in [
            CaptureEnd::StopRequested,
            CaptureEnd::Completed,
            CaptureEnd::Limit,
        ] {
            let limits = CaptureLimits {
                max_records: 6,
                max_bytes: 10,
            };
            let (handle, mut tap) = paired_capture(limits);
            let now = Instant::now();
            for _ in 0..100 {
                tap.on_http_lane(Companion);
                tap.on_http_lane(Primary);
            }
            for (lane, data) in [(Primary, b"ab"), (Companion, b"cd")] {
                tap.on_http_lane(lane);
                tap.on_http_media(0..usize::MAX);
                tap.on_http_body(
                    now,
                    HttpBodyKind::ChunkSize { size: 8 },
                    Bytes::from_static(b"8\r\n"),
                );
                tap.on_http_body(now, HttpBodyKind::ChunkData, Bytes::from_static(data));
            }
            let prefix = handle.snapshot().unwrap();
            assert!(prefix.packets.is_empty());
            assert_eq!(prefix.transport.len(), 4);
            assert_eq!(prefix.capture.unwrap().accepted_inputs, 6);
            if end == CaptureEnd::Limit {
                tap.on_http_body(
                    now,
                    HttpBodyKind::ChunkDelimiter,
                    Bytes::from_static(b"\r\n"),
                );
            }
            handle.feed.finish(Ok(if end == CaptureEnd::Limit {
                CaptureEnd::Completed
            } else {
                end
            }));
            let final_session = handle.snapshot().unwrap();
            let boundary = final_session.capture.unwrap();
            assert_eq!(boundary.end, Some(end));
            assert_eq!(
                boundary.usage,
                CaptureUsage {
                    bytes: 10,
                    records: 6,
                    limits
                }
            );
            assert_eq!(boundary.first_rejected.is_some(), end == CaptureEnd::Limit);
            let rx = final_session
                .wire_stream(analyzer_core::WireDirection::Rx)
                .unwrap();
            assert_eq!(rx.as_slice(), b"8\r\nab8\r\ncd");
            assert_eq!(
                final_session
                    .transport
                    .iter()
                    .filter(|e| e.summary.contains("truncated"))
                    .count(),
                2
            );
            assert!(
                prefix
                    .transport
                    .iter()
                    .all(|e| !e.summary.contains("truncated"))
            );
            assert!(final_session.packets.is_empty());
        }
    }

    #[test]
    fn fragment_inventory_counts_even_without_a_delivered_frame() {
        // A zero-column trun may describe many samples with 8 bytes of
        // payload. The capture must reject its expansion before queuing it.
        let payload = Bytes::from_static(&[
            0, 0, 0, 32, b'm', b'o', b'o', b'f', 0, 0, 0, 24, b't', b'r', b'a', b'f', 0, 0, 0, 16,
            b't', b'r', b'u', b'n', 0, 0, 0, 0, 0, 0, 0, 3,
        ]);
        for strip in [false, true] {
            for max_records in [3, 4] {
                let limits = CaptureLimits {
                    max_records,
                    ..Default::default()
                };
                let feed = Arc::new(Feed::new(analyzer_inputs::formats::MP4, limits, 0));
                let mut tap = IsobmffHttpTap::new(CaptureWriter(feed.clone()), strip);
                tap.on_event(
                    Instant::now(),
                    TapEvent::TransportUnit {
                        id: TapUnitId(0),
                        kind: TapTransportKind::IsobmffBox {
                            box_type: *b"moof",
                            position: None,
                        },
                        direction: client_utils::tap::TapDir::Rx,
                        payload: payload.clone(),
                    },
                );
                let inbox = feed.inbox.lock().unwrap();
                assert_eq!(inbox.first_rejected.is_some(), max_records < 4);
                assert_eq!(
                    inbox.pending.len(),
                    usize::from(inbox.first_rejected.is_none())
                );
                assert_eq!(
                    inbox.records,
                    if inbox.first_rejected.is_some() { 0 } else { 4 }
                );
                assert_eq!(
                    inbox.bytes,
                    if strip && inbox.first_rejected.is_none() {
                        payload.len()
                    } else {
                        0
                    }
                );
            }
        }
    }

    #[test]
    fn mp4_capture_charges_media_once_and_preserves_protocol_signaling() {
        for strip in [false, true] {
            let feed = Arc::new(Feed::new(
                analyzer_inputs::formats::MP4,
                CaptureLimits::default(),
                0,
            ));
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
                    kind: TapTransportKind::IsobmffBox {
                        box_type: *b"mdat",
                        position: None,
                    },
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

    #[test]
    fn terminal_publish_flushes_pending_pts_discontinuity_once_without_duplicates() {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
        };

        let feed = Arc::new(Feed::new(
            analyzer_inputs::formats::RTSP,
            CaptureLimits::default(),
            0,
        ));
        let mut acc = LiveSessionAccumulator::new("live-gap", analyzer_inputs::formats::RTSP);
        for (seq, ts_ms) in [(0u64, 0u64), (1, 600)] {
            acc.push_media_frame(SequencedMediaFrame {
                frame_seq: seq,
                received_at: Instant::now(),
                frame: MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::VP8,
                        if seq == 0 {
                            FrameType::KeyFrame
                        } else {
                            FrameType::CodedFrames
                        },
                        MediaFrameTimestamp::new(ts_ms * 1_000_000, ts_ms * 1_000_000),
                    ),
                    payload: VideoFrameUnit::Vp8 {
                        frame: Bytes::from_static(&[1, 2, 3]),
                    },
                },
            });
        }
        let handle = LiveCaptureHandle {
            display_name: "live-gap".to_owned(),
            protocol: analyzer_inputs::protocols::RTSP,
            feed: feed.clone(),
            publisher: Mutex::new(Publisher {
                accumulator: acc,
                cached: None,
            }),
            control_tx: mpsc::channel(1).0,
        };
        let prefix = handle.snapshot().unwrap();
        assert!(
            prefix
                .diagnostics
                .iter()
                .all(|d| d.code != "PTS_DISCONTINUITY"),
            "buffered video frames must wait for reorder window or terminal flush"
        );
        feed.finish(Ok(CaptureEnd::Completed));
        let (revision, terminal) = handle
            .snapshot_if_changed(prefix.revision)
            .unwrap()
            .expect("terminal flush must publish a new revision");
        assert_eq!(
            terminal
                .diagnostics
                .iter()
                .filter(|d| d.code == "PTS_DISCONTINUITY")
                .count(),
            1
        );
        assert!(handle.snapshot_if_changed(revision).unwrap().is_none());
        let repeated = handle.snapshot().unwrap();
        assert_eq!(repeated.diagnostics, terminal.diagnostics);
    }
}
