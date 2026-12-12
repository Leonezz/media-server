//! Zero-cost raw packet, handshake, signaling, and frame-lineage tap contracts (`WireTap`).
//!
//! Normal origin-pull / relay sessions instantiate clients with [`NoopTap`] (`ENABLED = false`),
//! compiling away all event allocations and copies via dead-code elimination. Diagnostic consumers
//! (`analyzer/*`) attach [`MemoryTap`], [`FuturesChannelTap`], or custom implementations.

use std::{
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use futures::channel::mpsc as futures_mpsc;
use smallvec::SmallVec;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::bytes::{Bytes, BytesMut};

/// Wire direction relative to the local client endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TapDir {
    Tx,
    Rx,
}

/// Raw HTTP/1 response body fragments, in consumption order, before dechunking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpBodyKind {
    /// A piece of a Content-Length or EOF-delimited body.
    Body,
    /// The complete size line, including extensions and CRLF, also for the last chunk.
    ChunkSize { size: usize },
    /// A piece of the current chunk, possibly smaller than its declared size.
    ChunkData,
    /// The CRLF following a non-empty chunk's data.
    ChunkDelimiter,
    /// Trailer fields including the final blank line, or just CRLF for no trailers.
    Trailers,
    /// Only on a terminal protocol error or EOF. The remaining bytes of the
    /// failed size line, data delimiter or trailer block, with no invented suffix.
    IncompleteChunk,
}

/// Monotonically increasing identifier of a raw transport unit within a single client session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TapUnitId(pub u64);

/// Per-session monotonic counter issuing [`TapUnitId`]s and `frame_seq` numbers.
#[derive(Debug, Default, Clone)]
pub struct TapSequencer {
    next_unit: u64,
    next_frame: u64,
}

impl TapSequencer {
    pub const fn new() -> Self {
        Self {
            next_unit: 0,
            next_frame: 0,
        }
    }

    #[inline]
    pub fn next_unit_id(&mut self) -> TapUnitId {
        let id = TapUnitId(self.next_unit);
        self.next_unit += 1;
        id
    }

    #[inline]
    pub fn next_frame_seq(&mut self) -> u64 {
        let seq = self.next_frame;
        self.next_frame += 1;
        seq
    }
}

/// Underlying wire transport carrying an RTP or RTCP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtpWireTransport {
    Udp {
        local: SocketAddr,
        remote: SocketAddr,
    },
    TcpInterleaved {
        channel: u8,
    },
}

/// Tier 1: Connection & cryptographic/protocol handshake events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapHandshakeEvent {
    TcpConnected {
        local_addr: SocketAddr,
        peer_addr: SocketAddr,
        duration: Duration,
    },
    TlsEstablished {
        protocol_version: &'static str,
        cipher_suite: &'static str,
        alpn: Option<Vec<u8>>,
        peer_certs_der: Vec<Bytes>,
    },
    StunTransaction {
        tx_id: [u8; 12],
        direction: TapDir,
        peer_addr: SocketAddr,
        is_retransmit: bool,
        rtt: Option<Duration>,
        raw: Bytes,
    },
    TurnLifecycle {
        stage: &'static str,
        server_addr: SocketAddr,
        relayed_addr: Option<SocketAddr>,
        detail: String,
    },
    RtmpHandshake {
        step: &'static str,
        direction: TapDir,
        raw: Bytes,
    },
    IcePairCheck {
        local_cand: String,
        remote_cand: String,
        direction: TapDir,
        rtt: Option<Duration>,
        nominated: bool,
    },
    DtlsEstablished {
        srtp_profile: String,
        peer_fingerprint: String,
        srtp_keying_material: Option<Vec<u8>>,
    },
    QuicEstablished {
        underlay: &'static str,
        alpn: String,
        local_addr: SocketAddr,
        remote_addr: SocketAddr,
    },
}

/// Tier 2: Raw signaling dialog transcripts.
#[derive(Debug, Clone, PartialEq)]
pub enum TapSignalingEvent {
    HttpRawHead {
        direction: TapDir,
        status_code: Option<u16>,
        raw_head: Bytes,
    },
    Sdp {
        kind: &'static str,
        direction: TapDir,
        sdp_text: Arc<str>,
    },
    RtspControl {
        direction: TapDir,
        summary: String,
        raw_bytes: Bytes,
    },
    RtmpAmfCommand {
        direction: TapDir,
        csid: u32,
        msid: u32,
        amf_version: u8,
        name: Arc<str>,
        transaction_id: f64,
        raw_payload: Bytes,
    },
    MoqtControl {
        direction: TapDir,
        stream_id: u64,
        msg_kind: &'static str,
        raw_bytes: Bytes,
    },
    MsfCatalog {
        namespace: String,
        raw_json: Bytes,
    },
}

/// Tier 3: Protocol-specific indexing metadata attached to a raw [`TapEvent::TransportUnit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapTransportKind {
    FlvTag {
        tag_type: u8,
        timestamp_ms: u32,
        stream_id: u32,
    },
    RtmpChunk {
        csid: u32,
        msid: u32,
        msg_type_id: u8,
        timestamp: u32,
        fmt: u8,
        raw_header: Bytes,
    },
    Rtp {
        transport: RtpWireTransport,
        ssrc: u32,
        payload_type: u8,
        seq: u16,
        timestamp: u32,
        marker: bool,
        is_rtx: bool,
    },
    Rtcp {
        transport: RtpWireTransport,
    },
    MoqObject {
        track_alias: u64,
        group_id: u64,
        subgroup_id: Option<u64>,
        object_id: u64,
        status: u8,
        loc_header: Bytes,
    },
    TurnData {
        peer_addr: SocketAddr,
        channel_number: Option<u16>,
    },
}

/// Tier 4: Transport-level QoS & assembled `MediaFrame` lineage correlation events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapQosEvent {
    SequenceGap {
        track_key: u64,
        expected_seq: u64,
        actual_seq: u64,
    },
    Feedback {
        kind: &'static str,
        direction: TapDir,
        detail: String,
    },
    RtxRecovered {
        media_ssrc: u32,
        rtx_seq: u16,
        recovered_seq: u16,
    },
    FrameLineage {
        frame_seq: u64,
        units: SmallVec<[TapUnitId; 4]>,
        missing_fragments: u16,
        is_keyframe: bool,
    },
}

/// Unified timestamped diagnostic event emitted through [`WireTap`].
#[derive(Debug, Clone, PartialEq)]
pub enum TapEvent {
    Handshake(TapHandshakeEvent),
    Signaling(TapSignalingEvent),
    TransportUnit {
        id: TapUnitId,
        direction: TapDir,
        kind: TapTransportKind,
        payload: Bytes,
    },
    Qos(TapQosEvent),
}

/// Zero-cost monomorphized wire tap hook.
pub trait WireTap: Send + 'static {
    /// Compile-time switch allowing `if T::ENABLED` blocks to be completely eliminated for [`NoopTap`].
    const ENABLED: bool = false;

    /// Opt into raw response body framing on the native HTTP/1 backend.
    const HTTP_BODY: bool = false;

    /// Whether sensitive cryptographic keying material (e.g. DTLS-SRTP keys) should be exported.
    #[inline(always)]
    fn wants_keylog(&self) -> bool {
        false
    }

    #[inline(always)]
    fn on_event(&mut self, _now: Instant, _event: TapEvent) {}

    #[inline(always)]
    fn on_http_body(&mut self, _now: Instant, _kind: HttpBodyKind, _raw: Bytes) {}
}

/// Default zero-sized tap with zero runtime overhead.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopTap;

impl WireTap for NoopTap {}

impl<T: WireTap> WireTap for Arc<Mutex<T>> {
    const ENABLED: bool = T::ENABLED;
    const HTTP_BODY: bool = T::HTTP_BODY;

    #[inline]
    fn wants_keylog(&self) -> bool {
        if !T::ENABLED {
            return false;
        }
        self.lock().is_ok_and(|g| g.wants_keylog())
    }

    #[inline]
    fn on_event(&mut self, now: Instant, event: TapEvent) {
        if T::ENABLED
            && let Ok(mut guard) = self.lock()
        {
            guard.on_event(now, event);
        }
    }

    #[inline]
    fn on_http_body(&mut self, now: Instant, kind: HttpBodyKind, raw: Bytes) {
        if T::ENABLED
            && T::HTTP_BODY
            && let Ok(mut guard) = self.lock()
        {
            guard.on_http_body(now, kind, raw);
        }
    }
}

/// Shared in-memory event collector for unit and integration tests.
#[derive(Debug, Default, Clone)]
pub struct MemoryTap {
    events: Arc<Mutex<Vec<(Instant, TapEvent)>>>,
    export_keylog: bool,
}

impl MemoryTap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_keylog(mut self, export_keylog: bool) -> Self {
        self.export_keylog = export_keylog;
        self
    }

    pub fn snapshot(&self) -> Vec<(Instant, TapEvent)> {
        self.events
            .lock()
            .expect("MemoryTap mutex poisoned")
            .clone()
    }

    pub fn len(&self) -> usize {
        self.events.lock().expect("MemoryTap mutex poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl WireTap for MemoryTap {
    const ENABLED: bool = true;

    #[inline]
    fn wants_keylog(&self) -> bool {
        self.export_keylog
    }

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        self.events
            .lock()
            .expect("MemoryTap mutex poisoned")
            .push((now, event));
    }
}

/// Runtime-agnostic tap streaming events over `futures::channel::mpsc` (e.g. into `analyzer-gpui`).
#[derive(Debug, Clone)]
pub struct FuturesChannelTap {
    tx: futures_mpsc::UnboundedSender<(Instant, TapEvent)>,
    export_keylog: bool,
}

impl FuturesChannelTap {
    pub fn unbounded(
        export_keylog: bool,
    ) -> (Self, futures_mpsc::UnboundedReceiver<(Instant, TapEvent)>) {
        let (tx, rx) = futures_mpsc::unbounded();
        (Self { tx, export_keylog }, rx)
    }
}

impl WireTap for FuturesChannelTap {
    const ENABLED: bool = true;

    #[inline]
    fn wants_keylog(&self) -> bool {
        self.export_keylog
    }

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        let _ = self.tx.unbounded_send((now, event));
    }
}

pub(crate) const MAX_HTTP_HEAD_BYTES: usize = 64 * 1024;

/// Incremental `\r\n\r\n` HTTP raw header sniffer used by `TapHttpHeadIo` to capture exact wire
/// header casing and formatting before `hyper` normalizes header names to lowercase.
#[derive(Debug, Default)]
struct HttpHeadSniffer {
    buf: BytesMut,
    done: bool,
}

impl HttpHeadSniffer {
    fn feed(&mut self, bytes: &[u8]) -> Option<Bytes> {
        if self.done || bytes.is_empty() {
            return None;
        }
        let max_take = bytes
            .len()
            .min(MAX_HTTP_HEAD_BYTES.saturating_sub(self.buf.len()));
        self.buf.extend_from_slice(&bytes[..max_take]);
        if let Some(pos) = find_crlf_crlf(&self.buf) {
            self.done = true;
            let raw = self.buf.split_to(pos + 4).freeze();
            self.buf.clear();
            return Some(raw);
        }
        if self.buf.len() >= MAX_HTTP_HEAD_BYTES {
            self.done = true;
            self.buf.clear();
        }
        None
    }

    fn reset(&mut self) {
        self.buf.clear();
        self.done = false;
    }
}

#[inline]
pub fn find_crlf_crlf(haystack: &[u8]) -> Option<usize> {
    haystack.windows(4).position(|w| w == b"\r\n\r\n")
}

#[inline]
pub fn parse_status_code_from_raw_head(raw_head: &[u8]) -> Option<u16> {
    let first_line_end = raw_head.windows(2).position(|w| w == b"\r\n")?;
    let line = std::str::from_utf8(&raw_head[..first_line_end]).ok()?;
    let mut parts = line.split_whitespace();
    let proto = parts.next()?;
    if !proto.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse::<u16>().ok()
}

/// Zero-cost `AsyncRead + AsyncWrite` wrapper that sniffs verbatim HTTP request/response header
/// blocks (`..=\r\n\r\n`) on the wire when `T::ENABLED` is `true` and compiles to a pure
/// passthrough when `T = NoopTap`.
pub struct TapHttpHeadIo<S, T: WireTap> {
    inner: S,
    tap: Arc<Mutex<T>>,
    tx_sniffer: HttpHeadSniffer,
    rx_sniffer: HttpHeadSniffer,
}

impl<S, T: WireTap> TapHttpHeadIo<S, T> {
    pub fn new(inner: S, tap: Arc<Mutex<T>>) -> Self {
        Self {
            inner,
            tap,
            tx_sniffer: HttpHeadSniffer::default(),
            rx_sniffer: HttpHeadSniffer::default(),
        }
    }

    /// Re-arm sniffers before issuing a subsequent request on a Keep-Alive connection.
    pub fn prepare_next_exchange(&mut self) {
        if T::ENABLED {
            self.tx_sniffer.reset();
            self.rx_sniffer.reset();
        }
    }

    pub fn into_inner(self) -> (S, Arc<Mutex<T>>) {
        (self.inner, self.tap)
    }
}

impl<S: AsyncRead + Unpin, T: WireTap> AsyncRead for TapHttpHeadIo<S, T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        if T::ENABLED && matches!(&res, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            let newly_read = &buf.filled()[before..];
            if let Some(raw_head) = self.rx_sniffer.feed(newly_read) {
                let status_code = parse_status_code_from_raw_head(&raw_head);
                if let Ok(mut guard) = self.tap.lock() {
                    guard.on_event(
                        Instant::now(),
                        TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                            direction: TapDir::Rx,
                            status_code,
                            raw_head,
                        }),
                    );
                }
            }
        }
        res
    }
}

impl<S: AsyncWrite + Unpin, T: WireTap> AsyncWrite for TapHttpHeadIo<S, T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let res = Pin::new(&mut self.inner).poll_write(cx, buf);
        if T::ENABLED
            && let Poll::Ready(Ok(n)) = &res
            && *n > 0
            && let Some(raw_head) = self.tx_sniffer.feed(&buf[..*n])
            && let Ok(mut guard) = self.tap.lock()
        {
            guard.on_event(
                Instant::now(),
                TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                    direction: TapDir::Tx,
                    status_code: None,
                    raw_head,
                }),
            );
        }
        res
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
