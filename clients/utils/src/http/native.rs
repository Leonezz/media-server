//! Zero-`hyper` pure Sans-I/O HTTP/1.1 client codec (`Http1ClientCodec`) and async Tokio driver
//! (`NativeHttp1Backend`).

use std::{
    fmt::{self, Write as _},
    ops::Range,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::{
    bytes::{Buf as _, Bytes, BytesMut},
    io::poll_read_buf,
};

use yams_diagnostics::{ResultExt, frame, reason};

use crate::{
    errors::{ClientUtilsError, ClientUtilsResult, HttpProtocolError},
    http::{
        HttpClientBackend, HttpClientConnection, HttpEndpoint, HttpMethod, HttpRequest,
        HttpResponseHead, HttpStreamingUpload, UploadProgress, message::response_header_value,
    },
    tap::{
        HttpBodyKind, MAX_HTTP_HEAD_BYTES, NoopTap, TapDir, TapEvent, TapSignalingEvent, WireTap,
        find_crlf_crlf,
    },
    tls::ClientTlsConfig,
};

const MAX_CHUNK_SIZE_LINE: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyFraming {
    Idle,
    WaitingHeaders { req_method: HttpMethod },
    FixedLength { remaining: u64 },
    Chunked(ChunkedPhase),
    UntilEof,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkedPhase {
    WaitingSizeLine,
    ReadingData { remaining: usize },
    WaitingDataCrlf,
    WaitingTrailers,
}

/// Output produced by a single synchronous step of [`Http1ClientCodec`].
#[derive(Clone)]
pub enum Http1DecodeOutput {
    NeedMoreData,
    /// `1xx` interim response header block (raw wire bytes included).
    Informational {
        head: HttpResponseHead,
        raw_head: Bytes,
    },
    /// Final response status + headers (raw wire bytes included).
    ResponseHead {
        head: HttpResponseHead,
        raw_head: Bytes,
        body_complete: bool,
    },
    /// De-chunked response body slice.
    BodyChunk(Bytes),
    /// Response body finished cleanly; connection may be reused for Keep-Alive if not EOF-delimited.
    MessageComplete,
}

impl fmt::Debug for Http1DecodeOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NeedMoreData => f.write_str("NeedMoreData"),
            Self::Informational { head, raw_head } => f
                .debug_struct("Informational")
                .field("status", &head.status)
                .field("head_bytes", &raw_head.len())
                .finish_non_exhaustive(),
            Self::ResponseHead {
                head,
                raw_head,
                body_complete,
            } => f
                .debug_struct("ResponseHead")
                .field("status", &head.status)
                .field("head_bytes", &raw_head.len())
                .field("body_complete", body_complete)
                .finish_non_exhaustive(),
            Self::BodyChunk(body) => f
                .debug_struct("BodyChunk")
                .field("bytes", &body.len())
                .finish(),
            Self::MessageComplete => f.write_str("MessageComplete"),
        }
    }
}

/// Pure synchronous Sans-I/O HTTP/1.1 client protocol state machine.
///
/// Can be driven directly over in-memory buffers or reassembled `.pcap` TCP payloads without
/// any async runtime.
#[derive(Debug)]
pub struct Http1ClientCodec {
    state: BodyFraming,
}

impl Default for Http1ClientCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl Http1ClientCodec {
    pub const fn new() -> Self {
        Self {
            state: BodyFraming::Idle,
        }
    }

    pub fn is_idle(&self) -> bool {
        matches!(self.state, BodyFraming::Idle)
    }

    /// Encode an [`HttpRequest`] into `out` and transition the codec to `WaitingHeaders`.
    /// Returns the exact encoded header block range (`..=\r\n\r\n`) for wire tapping.
    pub fn encode_request(&mut self, req: &HttpRequest, out: &mut BytesMut) -> Range<usize> {
        let start = out.len();
        out.extend_from_slice(req.method.as_str().as_bytes());
        out.extend_from_slice(b" ");
        out.extend_from_slice(req.target.as_bytes());
        out.extend_from_slice(b" HTTP/1.1\r\n");

        let mut has_content_len = false;
        for (k, v) in &req.headers {
            if k.eq_ignore_ascii_case("content-length") {
                has_content_len = true;
            }
            out.extend_from_slice(k.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(v.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        if !has_content_len
            && (!req.body.is_empty()
                || matches!(
                    req.method,
                    HttpMethod::Post | HttpMethod::Put | HttpMethod::Patch
                ))
        {
            let cl = req.body.len().to_string();
            out.extend_from_slice(b"Content-Length: ");
            out.extend_from_slice(cl.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"\r\n");
        let raw_head = start..out.len();

        if !req.body.is_empty() {
            out.extend_from_slice(&req.body);
        }

        self.state = BodyFraming::WaitingHeaders {
            req_method: req.method,
        };
        raw_head
    }

    /// Encode an [`HttpRequest`] header block using `Transfer-Encoding: chunked` (without sending
    /// a fixed `Content-Length`) and transition the codec to `WaitingHeaders`.
    pub fn encode_chunked_request_head(
        &mut self,
        req: &HttpRequest,
        out: &mut BytesMut,
    ) -> Range<usize> {
        let start = out.len();
        out.extend_from_slice(req.method.as_str().as_bytes());
        out.extend_from_slice(b" ");
        out.extend_from_slice(req.target.as_bytes());
        out.extend_from_slice(b" HTTP/1.1\r\n");

        let mut has_te = false;
        for (k, v) in &req.headers {
            if k.eq_ignore_ascii_case("content-length") {
                continue;
            }
            if k.eq_ignore_ascii_case("transfer-encoding") {
                has_te = true;
            }
            out.extend_from_slice(k.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(v.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        if !has_te {
            out.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
        }
        out.extend_from_slice(b"\r\n");
        let raw_head = start..out.len();
        self.state = BodyFraming::WaitingHeaders {
            req_method: req.method,
        };
        raw_head
    }

    /// Advance the HTTP/1.1 response parser over `in_buf`.
    pub fn decode_step(&mut self, in_buf: &mut BytesMut) -> ClientUtilsResult<Http1DecodeOutput> {
        self.decode_step_tapped(in_buf, &mut NoopTap)
    }

    fn decode_step_tapped<T: WireTap>(
        &mut self,
        in_buf: &mut BytesMut,
        tap: &mut T,
    ) -> ClientUtilsResult<Http1DecodeOutput> {
        match self.state {
            BodyFraming::Idle => Ok(Http1DecodeOutput::NeedMoreData),
            BodyFraming::WaitingHeaders { req_method } => {
                let Some(end_pos) =
                    header_end(in_buf).inspect_err(|_| tap_failed_response_head(tap, in_buf))?
                else {
                    return Ok(Http1DecodeOutput::NeedMoreData);
                };
                let raw_head = in_buf.split_to(end_pos + 4).freeze();
                let head = parse_response_head(&raw_head[..end_pos])
                    .inspect_err(|_| tap_failed_response_head(tap, &raw_head))?;

                if (100..200).contains(&head.status) && head.status != 101 {
                    return Ok(Http1DecodeOutput::Informational { head, raw_head });
                }

                // RFC 9112 §6.3 message body length rules
                let no_body = req_method == HttpMethod::Head
                    || (100..200).contains(&head.status)
                    || head.status == 204
                    || head.status == 304;

                if no_body {
                    self.state = BodyFraming::Idle;
                    return Ok(Http1DecodeOutput::ResponseHead {
                        head,
                        raw_head,
                        body_complete: true,
                    });
                }

                let is_chunked = head.header_values("Transfer-Encoding").any(|v| {
                    v.split(',')
                        .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
                });

                if is_chunked {
                    self.state = BodyFraming::Chunked(ChunkedPhase::WaitingSizeLine);
                    return Ok(Http1DecodeOutput::ResponseHead {
                        head,
                        raw_head,
                        body_complete: false,
                    });
                }

                if let Some(cl_str) = head.header("Content-Length") {
                    let len = cl_str
                        .trim()
                        .parse::<u64>()
                        .inspect_err(|_| tap_failed_response_head(tap, &raw_head))
                        .ctx(HttpProtocolError::Header, |_| {
                            frame!("http.content_length")
                                .with_reason(reason!("http.invalid_length"))
                        })?;
                    if len == 0 {
                        self.state = BodyFraming::Idle;
                        return Ok(Http1DecodeOutput::ResponseHead {
                            head,
                            raw_head,
                            body_complete: true,
                        });
                    }
                    self.state = BodyFraming::FixedLength { remaining: len };
                    return Ok(Http1DecodeOutput::ResponseHead {
                        head,
                        raw_head,
                        body_complete: false,
                    });
                }

                self.state = BodyFraming::UntilEof;
                Ok(Http1DecodeOutput::ResponseHead {
                    head,
                    raw_head,
                    body_complete: false,
                })
            }
            BodyFraming::FixedLength { remaining } => {
                if remaining == 0 {
                    self.state = BodyFraming::Idle;
                    return Ok(Http1DecodeOutput::MessageComplete);
                }
                if in_buf.is_empty() {
                    return Ok(Http1DecodeOutput::NeedMoreData);
                }
                let take = (in_buf.len() as u64).min(remaining) as usize;
                let chunk = in_buf.split_to(take).freeze();
                let left = remaining - (take as u64);
                self.state = BodyFraming::FixedLength { remaining: left };
                Ok(body_chunk(tap, HttpBodyKind::Body, chunk))
            }
            BodyFraming::UntilEof => {
                if in_buf.is_empty() {
                    return Ok(Http1DecodeOutput::NeedMoreData);
                }
                let chunk = in_buf.split().freeze();
                Ok(body_chunk(tap, HttpBodyKind::Body, chunk))
            }
            BodyFraming::Chunked(phase) => self.decode_chunked(phase, in_buf, tap),
        }
    }

    /// Notify the codec that the underlying TCP/TLS transport reached EOF.
    pub fn on_eof(&mut self) -> ClientUtilsResult<bool> {
        match self.state {
            BodyFraming::Idle => Ok(true),
            BodyFraming::UntilEof => {
                self.state = BodyFraming::Idle;
                Ok(true)
            }
            BodyFraming::FixedLength { remaining: 0 } => {
                self.state = BodyFraming::Idle;
                Ok(true)
            }
            BodyFraming::WaitingHeaders { .. } => Err(HttpProtocolError::TruncatedHeaders.into()),
            BodyFraming::FixedLength { remaining } => {
                Err(HttpProtocolError::TruncatedBody { remaining }.into())
            }
            BodyFraming::Chunked(_) => Err(HttpProtocolError::TruncatedChunk.into()),
        }
    }

    // Called once when the driver abandons a failed response. Never attribute
    // read-ahead after an invalid delimiter/size line to the current chunk.
    fn tap_incomplete_chunk<T: WireTap>(&self, buf: &mut BytesMut, tap: &mut T) {
        if !T::ENABLED || !T::HTTP_BODY || buf.is_empty() {
            return;
        }
        let len = match self.state {
            BodyFraming::Chunked(ChunkedPhase::WaitingSizeLine) => {
                let line = &buf[..buf.len().min(MAX_CHUNK_SIZE_LINE)];
                find_crlf(line).map_or(line.len(), |end| end + 2)
            }
            BodyFraming::Chunked(ChunkedPhase::WaitingDataCrlf) => buf.len().min(2),
            BodyFraming::Chunked(ChunkedPhase::WaitingTrailers) => {
                buf.len().min(MAX_HTTP_HEAD_BYTES)
            }
            _ => return,
        };
        consume_framing(buf, len, tap, HttpBodyKind::IncompleteChunk);
    }

    fn decode_chunked<T: WireTap>(
        &mut self,
        phase: ChunkedPhase,
        in_buf: &mut BytesMut,
        tap: &mut T,
    ) -> ClientUtilsResult<Http1DecodeOutput> {
        match phase {
            ChunkedPhase::WaitingSizeLine => {
                let line_prefix = &in_buf[..in_buf.len().min(MAX_CHUNK_SIZE_LINE)];
                let Some(crlf_pos) = find_crlf(line_prefix) else {
                    if in_buf.len() >= MAX_CHUNK_SIZE_LINE {
                        return Err(ClientUtilsError::HttpProtocol(
                            "chunk size line too long".into(),
                        ));
                    }
                    return Ok(Http1DecodeOutput::NeedMoreData);
                };
                // Only the size is ASCII. A quoted extension can contain opaque octets.
                // Keep the line available to a capture tap until validation succeeds.
                let digits = in_buf[..crlf_pos]
                    .split(|&b| b == b';')
                    .next()
                    .unwrap_or_default()
                    .trim_ascii_end();
                let digits = std::str::from_utf8(digits).ctx(HttpProtocolError::Body, |e| {
                    frame!("http.chunk_digits", byte_offset = e.valid_up_to())
                })?;
                // from_str_radix also accepts a leading '+', which HTTP does not.
                if digits.starts_with('+') {
                    return Err(ClientUtilsError::HttpProtocol(
                        "invalid HTTP chunk size".into(),
                    ));
                }
                let size = usize::from_str_radix(digits, 16)
                    .ctx(HttpProtocolError::Body, |_| {
                        frame!("http.chunk_size", digits = digits.len())
                    })?;
                consume_framing(in_buf, crlf_pos + 2, tap, HttpBodyKind::ChunkSize { size });
                let next = if size == 0 {
                    ChunkedPhase::WaitingTrailers
                } else {
                    ChunkedPhase::ReadingData { remaining: size }
                };
                self.state = BodyFraming::Chunked(next);
                self.decode_chunked(next, in_buf, tap)
            }
            ChunkedPhase::ReadingData { remaining } => {
                if in_buf.is_empty() {
                    return Ok(Http1DecodeOutput::NeedMoreData);
                }
                let take = in_buf.len().min(remaining);
                let chunk = in_buf.split_to(take).freeze();
                let left = remaining - take;
                if left == 0 {
                    self.state = BodyFraming::Chunked(ChunkedPhase::WaitingDataCrlf);
                } else {
                    self.state =
                        BodyFraming::Chunked(ChunkedPhase::ReadingData { remaining: left });
                }
                Ok(body_chunk(tap, HttpBodyKind::ChunkData, chunk))
            }
            ChunkedPhase::WaitingDataCrlf => {
                if in_buf.len() < 2 {
                    return Ok(Http1DecodeOutput::NeedMoreData);
                }
                if &in_buf[..2] != b"\r\n" {
                    return Err(ClientUtilsError::HttpProtocol(
                        "missing CRLF after HTTP chunk data".into(),
                    ));
                }
                consume_framing(in_buf, 2, tap, HttpBodyKind::ChunkDelimiter);
                self.state = BodyFraming::Chunked(ChunkedPhase::WaitingSizeLine);
                self.decode_chunked(ChunkedPhase::WaitingSizeLine, in_buf, tap)
            }
            ChunkedPhase::WaitingTrailers => {
                let len = if in_buf.starts_with(b"\r\n") {
                    2
                } else if let Some(end_pos) = header_end(in_buf)? {
                    end_pos + 4
                } else {
                    return Ok(Http1DecodeOutput::NeedMoreData);
                };
                consume_framing(in_buf, len, tap, HttpBodyKind::Trailers);
                self.state = BodyFraming::Idle;
                Ok(Http1DecodeOutput::MessageComplete)
            }
        }
    }
}

// Header-only taps expect parsed responses. Full captures can also inspect the
// bounded prefix that failed parsing, without changing the codec's read cursor.
fn tap_failed_response_head<T: WireTap>(tap: &mut T, buf: &[u8]) {
    if !T::ENABLED || !T::HTTP_BODY || buf.is_empty() {
        return;
    }
    let prefix = &buf[..buf.len().min(MAX_HTTP_HEAD_BYTES)];
    // Also stop at a blank line with malformed LF framing. The parser still
    // rejects it, but any body read ahead must not be attributed to the head.
    let mut len = 0;
    for line in prefix.split_inclusive(|&b| b == b'\n') {
        len += line.len();
        if len > line.len() && (line == b"\r\n" || line == b"\n") {
            break;
        }
    }
    tap.on_event(
        Instant::now(),
        TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
            direction: TapDir::Rx,
            status_code: None,
            raw_head: Bytes::copy_from_slice(&prefix[..len]),
        }),
    );
}

#[inline]
fn body_chunk<T: WireTap>(tap: &mut T, kind: HttpBodyKind, chunk: Bytes) -> Http1DecodeOutput {
    if T::ENABLED && T::HTTP_BODY {
        tap.on_http_body(Instant::now(), kind, chunk.clone());
    }
    Http1DecodeOutput::BodyChunk(chunk)
}

#[inline]
fn consume_framing<T: WireTap>(in_buf: &mut BytesMut, len: usize, tap: &mut T, kind: HttpBodyKind) {
    if T::ENABLED && T::HTTP_BODY {
        tap.on_http_body(Instant::now(), kind, in_buf.split_to(len).freeze());
    } else {
        in_buf.advance(len);
    }
}

#[inline]
fn find_crlf(haystack: &[u8]) -> Option<usize> {
    haystack.windows(2).position(|w| w == b"\r\n")
}

// Include the final CRLF pair in the limit, but never count read-ahead from
// the body or the next response.
fn header_end(buf: &[u8]) -> ClientUtilsResult<Option<usize>> {
    let end = find_crlf_crlf(&buf[..buf.len().min(MAX_HTTP_HEAD_BYTES)]);
    if end.is_none() && buf.len() >= MAX_HTTP_HEAD_BYTES {
        return Err(ClientUtilsError::HttpProtocol(
            "HTTP response header or trailer block exceeds 64 KiB".into(),
        ));
    }
    Ok(end)
}

pub(super) fn parse_response_head(header_bytes: &[u8]) -> ClientUtilsResult<HttpResponseHead> {
    // Parse delimiters before interpreting field values. A non-UTF-8 field
    // must not change the decoding of any other field or the tapped bytes.
    let mut lines = header_bytes.split_inclusive(|&b| b == b'\n').map(|line| {
        let line = line.strip_suffix(b"\r\n").unwrap_or(line);
        if line.iter().any(|&b| b.is_ascii_control() && b != b'\t') {
            return Err(ClientUtilsError::HttpProtocol(
                "invalid control character in HTTP response head".into(),
            ));
        }
        Ok(line)
    });
    let status_line = lines
        .next()
        .transpose()?
        .ok_or_else(|| ClientUtilsError::HttpProtocol("empty HTTP response".into()))?;
    let status_line = std::str::from_utf8(status_line).ctx(HttpProtocolError::Status, |e| {
        frame!("http.status_line", byte_offset = e.valid_up_to())
    })?;

    let (version, rest) = status_line
        .split_once(' ')
        .ok_or_else(|| ClientUtilsError::HttpProtocol("malformed HTTP status line".into()))?;
    if !version.starts_with("HTTP/1.") {
        return Err(ClientUtilsError::HttpProtocol(
            "unsupported HTTP version".into(),
        ));
    }
    let rest = rest.trim_start();
    let (status_str, reason) = match rest.split_once(' ') {
        Some((code, r)) => (code, r.trim()),
        None => (rest, ""),
    };
    let status = status_str
        .parse::<u16>()
        .ctx(HttpProtocolError::Status, |_| frame!("http.status_code"))?;

    let mut headers = Vec::new();
    for line in lines {
        let line = line?;
        let colon = line
            .iter()
            .position(|&b| b == b':')
            .ok_or_else(|| ClientUtilsError::HttpProtocol("malformed HTTP header line".into()))?;
        let (name, val) = (&line[..colon], &line[colon + 1..]);
        if name.is_empty()
            || !name
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        {
            return Err(ClientUtilsError::HttpProtocol(
                "invalid HTTP header name".into(),
            ));
        }
        let name = std::str::from_utf8(name).expect("ASCII field name");
        headers.push((name.to_owned(), response_header_value(name, val)?));
    }

    Ok(HttpResponseHead {
        version: version.to_owned(),
        status,
        reason: reason.to_owned(),
        headers,
    })
}

/// Zero-`hyper` HTTP/1.1 client backend built on [`Http1ClientCodec`].
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeHttp1Backend;

pub struct NativeHttp1Connection<T: WireTap> {
    stream: crate::dial::TransportStream,
    codec: Http1ClientCodec,
    in_buf: BytesMut,
    out_buf: BytesMut,
    body_finished: bool,
    tap: Arc<Mutex<T>>,
}

impl HttpClientBackend for NativeHttp1Backend {
    type Connection<T: WireTap> = NativeHttp1Connection<T>;
    type Upload<T: WireTap> = NativeHttp1Upload<T>;

    async fn connect<T: WireTap>(
        endpoint: &HttpEndpoint,
        tls_cfg: &ClientTlsConfig,
        connect_timeout: Duration,
        tap: Arc<Mutex<T>>,
    ) -> ClientUtilsResult<Self::Connection<T>> {
        let effective_tls;
        let tls_opt = if endpoint.is_tls {
            if tls_cfg.alpn_protocols.is_empty() {
                effective_tls = tls_cfg.clone().with_alpn(vec![b"http/1.1".to_vec()]);
                Some(&effective_tls)
            } else {
                Some(tls_cfg)
            }
        } else {
            None
        };
        let stream = crate::dial::Dialer::new(connect_timeout, tls_opt)
            .connect(&endpoint.host, endpoint.port, &mut tap.clone())
            .await?
            .stream;
        Ok(NativeHttp1Connection {
            stream,
            codec: Http1ClientCodec::new(),
            in_buf: BytesMut::with_capacity(16 * 1024),
            out_buf: BytesMut::with_capacity(4 * 1024),
            body_finished: true,
            tap,
        })
    }

    async fn start_streaming_upload<T: WireTap>(
        endpoint: &HttpEndpoint,
        req_head: HttpRequest,
        tls_cfg: &ClientTlsConfig,
        connect_timeout: Duration,
        tap: Arc<Mutex<T>>,
    ) -> ClientUtilsResult<Self::Upload<T>> {
        let deadline = tokio::time::Instant::now()
            .checked_add(connect_timeout)
            .ok_or(ClientUtilsError::InvalidTimeout)?;
        let mut conn = Self::connect(endpoint, tls_cfg, connect_timeout, tap).await?;
        conn.out_buf.clear();
        let raw_req_head = conn
            .codec
            .encode_chunked_request_head(&req_head, &mut conn.out_buf);
        tokio::time::timeout_at(deadline, async {
            conn.stream.write_all(&conn.out_buf).await?;
            conn.stream.flush().await
        })
        .await
        .map_err(|_| {
            ClientUtilsError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "HTTP/1.1 upload header flush timed out",
            ))
        })??;
        if T::ENABLED
            && let Ok(mut guard) = conn.tap.lock()
        {
            guard.on_event(
                Instant::now(),
                TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                    direction: TapDir::Tx,
                    status_code: None,
                    raw_head: Bytes::copy_from_slice(&conn.out_buf[raw_req_head]),
                }),
            );
        }
        conn.out_buf.clear();
        Ok(NativeHttp1Upload {
            progress: UploadProgress::default(),
            conn,
            write_pos: 0,
            needs_flush: false,
            write_failed: false,
            rx_eof: false,
            saw_continue: false,
            early_response: None,
        })
    }
}

enum DrainOutcome {
    Flushed,
    EarlyResponse(HttpResponseHead),
    PeerWriteClosed(std::io::Error),
}

#[inline]
fn is_peer_close_io_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
    )
}

pub struct NativeHttp1Upload<T: WireTap> {
    progress: UploadProgress,
    conn: NativeHttp1Connection<T>,
    write_pos: usize,
    needs_flush: bool,
    write_failed: bool,
    rx_eof: bool,
    saw_continue: bool,
    early_response: Option<HttpResponseHead>,
}

impl<T: WireTap> NativeHttp1Upload<T> {
    /// Returns `true` if staged chunk bytes or a stream flush are still pending in the write cursor.
    pub fn has_pending_write(&self) -> bool {
        self.write_pos < self.conn.out_buf.len() || self.needs_flush
    }

    fn poll_incoming_heads(
        &mut self,
        cx: &mut Context<'_>,
        fail_on_eof: bool,
    ) -> Poll<ClientUtilsResult<Option<HttpResponseHead>>> {
        loop {
            match self
                .conn
                .codec
                .decode_step_tapped(&mut self.conn.in_buf, &mut self.conn.tap)?
            {
                Http1DecodeOutput::Informational { head, raw_head } => {
                    if T::ENABLED
                        && let Ok(mut guard) = self.conn.tap.lock()
                    {
                        guard.on_event(
                            Instant::now(),
                            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                                direction: TapDir::Rx,
                                status_code: Some(head.status),
                                raw_head,
                            }),
                        );
                    }
                    if head.status == 100 {
                        self.saw_continue = true;
                    }
                }
                Http1DecodeOutput::ResponseHead {
                    head,
                    raw_head,
                    body_complete,
                } => {
                    if T::ENABLED
                        && let Ok(mut guard) = self.conn.tap.lock()
                    {
                        guard.on_event(
                            Instant::now(),
                            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                                direction: TapDir::Rx,
                                status_code: Some(head.status),
                                raw_head,
                            }),
                        );
                    }
                    self.conn.body_finished = body_complete;
                    self.early_response = Some(head.clone());
                    return Poll::Ready(Ok(Some(head)));
                }
                Http1DecodeOutput::NeedMoreData => {
                    match poll_read_buf(Pin::new(&mut self.conn.stream), cx, &mut self.conn.in_buf)
                    {
                        Poll::Ready(Ok(0)) => {
                            self.rx_eof = true;
                            if fail_on_eof {
                                tap_failed_response_head(&mut self.conn.tap, &self.conn.in_buf);
                                return Poll::Ready(Err(ClientUtilsError::HttpProtocol(
                                    HttpProtocolError::TruncatedHeaders,
                                )));
                            }
                            return Poll::Ready(Ok(None));
                        }
                        Poll::Ready(Ok(_)) => continue,
                        Poll::Ready(Err(err)) => {
                            self.rx_eof = true;
                            if fail_on_eof {
                                tap_failed_response_head(&mut self.conn.tap, &self.conn.in_buf);
                                return Poll::Ready(Err(err.into()));
                            }
                            return Poll::Ready(Ok(None));
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
                _ => {
                    return Poll::Ready(Err(ClientUtilsError::HttpProtocol(
                        "unexpected codec state while reading upload response headers".into(),
                    )));
                }
            }
        }
    }

    async fn drain_out_buf(&mut self) -> ClientUtilsResult<Option<HttpResponseHead>> {
        let outcome: DrainOutcome =
            std::future::poll_fn(|cx| -> Poll<ClientUtilsResult<DrainOutcome>> {
                if let Poll::Ready(res) = self.poll_incoming_heads(cx, false)
                    && let Some(head) = res?
                {
                    return Poll::Ready(Ok(DrainOutcome::EarlyResponse(head)));
                }

                while self.write_pos < self.conn.out_buf.len() {
                    let remaining = &self.conn.out_buf[self.write_pos..];
                    match Pin::new(&mut self.conn.stream).poll_write(cx, remaining) {
                        Poll::Ready(Ok(0)) => {
                            self.write_failed = true;
                            return Poll::Ready(Err(std::io::Error::new(
                                std::io::ErrorKind::WriteZero,
                                "write zero bytes to HTTP/1.1 upload stream",
                            )
                            .into()));
                        }
                        Poll::Ready(Ok(n)) => {
                            let accepted = n.min(remaining.len());
                            self.progress.note_write();
                            self.write_pos += accepted;
                            self.needs_flush = true;
                            if self.write_pos >= self.conn.out_buf.len() {
                                self.conn.out_buf.clear();
                                self.write_pos = 0;
                            }
                        }
                        Poll::Ready(Err(err)) => {
                            self.write_failed = true;
                            if is_peer_close_io_error(&err) {
                                return Poll::Ready(Ok(DrainOutcome::PeerWriteClosed(err)));
                            }
                            return Poll::Ready(Err(err.into()));
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }

                if self.needs_flush {
                    match Pin::new(&mut self.conn.stream).poll_flush(cx) {
                        Poll::Ready(Ok(())) => {
                            self.needs_flush = false;
                        }
                        Poll::Ready(Err(err)) => {
                            self.write_failed = true;
                            if is_peer_close_io_error(&err) {
                                return Poll::Ready(Ok(DrainOutcome::PeerWriteClosed(err)));
                            }
                            return Poll::Ready(Err(err.into()));
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }

                if let Poll::Ready(res) = self.poll_incoming_heads(cx, false)
                    && let Some(head) = res?
                {
                    return Poll::Ready(Ok(DrainOutcome::EarlyResponse(head)));
                }

                Poll::Ready(Ok(DrainOutcome::Flushed))
            })
            .await?;

        match outcome {
            DrainOutcome::Flushed => Ok(None),
            DrainOutcome::EarlyResponse(head) => Ok(Some(head)),
            DrainOutcome::PeerWriteClosed(err) => {
                if let Ok(head) = self.read_response_head().await {
                    self.early_response = Some(head.clone());
                    Ok(Some(head))
                } else {
                    Err(err.into())
                }
            }
        }
    }

    async fn read_response_head(&mut self) -> ClientUtilsResult<HttpResponseHead> {
        loop {
            match self
                .conn
                .codec
                .decode_step_tapped(&mut self.conn.in_buf, &mut self.conn.tap)?
            {
                Http1DecodeOutput::Informational { head, raw_head } => {
                    if T::ENABLED
                        && let Ok(mut guard) = self.conn.tap.lock()
                    {
                        guard.on_event(
                            Instant::now(),
                            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                                direction: TapDir::Rx,
                                status_code: Some(head.status),
                                raw_head,
                            }),
                        );
                    }
                    if head.status == 100 {
                        self.saw_continue = true;
                    }
                }
                Http1DecodeOutput::ResponseHead {
                    head,
                    raw_head,
                    body_complete,
                } => {
                    if T::ENABLED
                        && let Ok(mut guard) = self.conn.tap.lock()
                    {
                        guard.on_event(
                            Instant::now(),
                            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                                direction: TapDir::Rx,
                                status_code: Some(head.status),
                                raw_head,
                            }),
                        );
                    }
                    self.conn.body_finished = body_complete;
                    return Ok(head);
                }
                Http1DecodeOutput::NeedMoreData => {
                    let n = self
                        .conn
                        .stream
                        .read_buf(&mut self.conn.in_buf)
                        .await
                        .inspect_err(|_| {
                            tap_failed_response_head(&mut self.conn.tap, &self.conn.in_buf)
                        })?;
                    if n == 0 {
                        tap_failed_response_head(&mut self.conn.tap, &self.conn.in_buf);
                        return Err(ClientUtilsError::HttpProtocol(
                            HttpProtocolError::TruncatedHeaders,
                        ));
                    }
                }
                _ => {
                    return Err(ClientUtilsError::HttpProtocol(
                        "unexpected codec state while reading upload response headers".into(),
                    ));
                }
            }
        }
    }
}

impl<T: WireTap> HttpStreamingUpload for NativeHttp1Upload<T> {
    fn write_progress(&self) -> UploadProgress {
        self.progress.clone()
    }

    fn early_response(&self) -> Option<&HttpResponseHead> {
        self.early_response.as_ref()
    }

    fn poll_early_response(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<ClientUtilsResult<HttpResponseHead>> {
        if let Some(head) = &self.early_response {
            return Poll::Ready(Ok(head.clone()));
        }
        if self.rx_eof && self.conn.in_buf.is_empty() {
            return Poll::Pending;
        }
        match self.poll_incoming_heads(cx, false) {
            Poll::Ready(Ok(Some(head))) => Poll::Ready(Ok(head)),
            Poll::Ready(Ok(None)) | Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
        }
    }

    async fn poll_continue_or_response(
        &mut self,
        wait_timeout: Duration,
    ) -> ClientUtilsResult<Option<HttpResponseHead>> {
        if let Some(head) = &self.early_response {
            return Ok(Some(head.clone()));
        }
        if self.saw_continue {
            return Ok(None);
        }
        match tokio::time::timeout(
            wait_timeout,
            std::future::poll_fn(|cx| match self.poll_incoming_heads(cx, true) {
                Poll::Ready(res) => Poll::Ready(res),
                Poll::Pending if self.saw_continue => Poll::Ready(Ok(None)),
                Poll::Pending => Poll::Pending,
            }),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Ok(None),
        }
    }

    async fn write_chunk(&mut self, chunk: Bytes) -> ClientUtilsResult<Option<HttpResponseHead>> {
        if let Some(head) = &self.early_response {
            return Ok(Some(head.clone()));
        }
        if self.write_failed {
            return Err(ClientUtilsError::HttpProtocol(
                "cannot write chunk after HTTP/1.1 upload stream error".into(),
            ));
        }
        if chunk.is_empty() && !self.has_pending_write() {
            return Ok(None);
        }

        if !chunk.is_empty() {
            if self.write_pos > 0 {
                self.conn.out_buf.advance(self.write_pos);
                self.write_pos = 0;
            }
            let _ = write!(&mut self.conn.out_buf, "{:X}\r\n", chunk.len());
            self.conn.out_buf.extend_from_slice(&chunk);
            self.conn.out_buf.extend_from_slice(b"\r\n");
        }

        self.drain_out_buf().await
    }

    async fn finish(mut self) -> ClientUtilsResult<(HttpResponseHead, Bytes)> {
        if let Some(head) = self.early_response.take() {
            let body = self.conn.collect_body(64 * 1024).await?;
            return Ok((head, body));
        }

        if !self.write_failed {
            if self.write_pos > 0 {
                self.conn.out_buf.advance(self.write_pos);
                self.write_pos = 0;
            }
            self.conn.out_buf.extend_from_slice(b"0\r\n\r\n");
            if let Some(head) = self.drain_out_buf().await? {
                let body = self.conn.collect_body(64 * 1024).await?;
                return Ok((head, body));
            }
        }

        let head = self.read_response_head().await?;
        let body = self.conn.collect_body(64 * 1024).await?;
        Ok((head, body))
    }
}

impl<T: WireTap> NativeHttp1Connection<T> {
    fn finish_failed_capture(&mut self) {
        if T::ENABLED && T::HTTP_BODY {
            self.body_finished = true;
            self.codec
                .tap_incomplete_chunk(&mut self.in_buf, &mut self.tap);
        }
    }
}

impl<T: WireTap> HttpClientConnection for NativeHttp1Connection<T> {
    async fn send_request(&mut self, req: HttpRequest) -> ClientUtilsResult<HttpResponseHead> {
        if !self.codec.is_idle() {
            return Err(ClientUtilsError::HttpProtocol(
                "cannot send new HTTP/1.1 request before previous response body is drained".into(),
            ));
        }
        self.out_buf.clear();
        let raw_req_head = self.codec.encode_request(&req, &mut self.out_buf);
        self.stream.write_all(&self.out_buf).await?;
        self.stream.flush().await?;

        if T::ENABLED
            && let Ok(mut guard) = self.tap.lock()
        {
            guard.on_event(
                Instant::now(),
                TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                    direction: TapDir::Tx,
                    status_code: None,
                    raw_head: Bytes::copy_from_slice(&self.out_buf[raw_req_head]),
                }),
            );
        }

        loop {
            match self
                .codec
                .decode_step_tapped(&mut self.in_buf, &mut self.tap)?
            {
                Http1DecodeOutput::Informational { head, raw_head } => {
                    if T::ENABLED
                        && let Ok(mut guard) = self.tap.lock()
                    {
                        guard.on_event(
                            Instant::now(),
                            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                                direction: TapDir::Rx,
                                status_code: Some(head.status),
                                raw_head,
                            }),
                        );
                    }
                }
                Http1DecodeOutput::ResponseHead {
                    head,
                    raw_head,
                    body_complete,
                } => {
                    if T::ENABLED
                        && let Ok(mut guard) = self.tap.lock()
                    {
                        guard.on_event(
                            Instant::now(),
                            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                                direction: TapDir::Rx,
                                status_code: Some(head.status),
                                raw_head,
                            }),
                        );
                    }
                    self.body_finished = body_complete;
                    return Ok(head);
                }
                Http1DecodeOutput::NeedMoreData => {
                    let n = self
                        .stream
                        .read_buf(&mut self.in_buf)
                        .await
                        .inspect_err(|_| tap_failed_response_head(&mut self.tap, &self.in_buf))?;
                    if n == 0 {
                        tap_failed_response_head(&mut self.tap, &self.in_buf);
                        return Err(ClientUtilsError::HttpProtocol(
                            HttpProtocolError::TruncatedHeaders,
                        ));
                    }
                }
                _ => {
                    return Err(ClientUtilsError::HttpProtocol(
                        "unexpected codec state while reading headers".into(),
                    ));
                }
            }
        }
    }

    async fn next_body_chunk(&mut self) -> ClientUtilsResult<Option<Bytes>> {
        if self.body_finished {
            return Ok(None);
        }

        loop {
            let step = self
                .codec
                .decode_step_tapped(&mut self.in_buf, &mut self.tap)
                .inspect_err(|_| self.finish_failed_capture())?;
            match step {
                Http1DecodeOutput::BodyChunk(chunk) => return Ok(Some(chunk)),
                Http1DecodeOutput::MessageComplete => {
                    self.body_finished = true;
                    return Ok(None);
                }
                Http1DecodeOutput::NeedMoreData => {
                    let n = self
                        .stream
                        .read_buf(&mut self.in_buf)
                        .await
                        .inspect_err(|err| {
                            if err.kind() == std::io::ErrorKind::UnexpectedEof {
                                self.finish_failed_capture();
                            }
                        })?;
                    if n == 0 {
                        self.codec
                            .on_eof()
                            .inspect_err(|_| self.finish_failed_capture())?;
                        self.body_finished = true;
                        return Ok(None);
                    }
                }
                _ => {
                    return Err(ClientUtilsError::HttpProtocol(
                        "unexpected codec output while reading body".into(),
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct BodyTap {
        parts: Vec<(HttpBodyKind, Bytes)>,
        wire: Vec<u8>,
    }

    impl WireTap for BodyTap {
        const ENABLED: bool = true;
        const HTTP_BODY: bool = true;

        fn on_event(&mut self, _: Instant, event: TapEvent) {
            if let TapEvent::Signaling(TapSignalingEvent::HttpRawHead { raw_head, .. }) = event {
                self.wire.extend_from_slice(&raw_head);
            }
        }

        fn on_http_body(&mut self, _: Instant, kind: HttpBodyKind, raw: Bytes) {
            self.wire.extend_from_slice(&raw);
            self.parts.push((kind, raw));
        }
    }

    #[test]
    fn malformed_numbers_keep_the_original_parse_error_and_hide_the_input() {
        use yams_diagnostics::{DiagnosticReport, find_source};
        for (head, op) in [
            ("HTTP/1.1 PRIVATE_STATUS bad\r\n\r\n", "http.status_code"),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: PRIVATE_LENGTH\r\n\r\n",
                "http.content_length",
            ),
        ] {
            let mut codec = Http1ClientCodec {
                state: BodyFraming::WaitingHeaders {
                    req_method: HttpMethod::Get,
                },
            };
            let err = codec.decode_step(&mut BytesMut::from(head)).unwrap_err();
            assert!(matches!(err, ClientUtilsError::HttpProtocol(_)));
            assert!(find_source::<std::num::ParseIntError>(&err).is_some());
            let report = DiagnosticReport::capture(&err);
            assert_eq!(report.frames()[0].operation(), op);
            assert!(!format!("{report} {err} {err:?}").contains("PRIVATE_"));
        }
    }

    #[test]
    fn failed_response_heads_are_bounded_opt_in_and_do_not_consume_read_ahead() {
        #[derive(Default)]
        struct FailedHeadTap(Vec<Bytes>);
        impl WireTap for FailedHeadTap {
            const ENABLED: bool = true;
            const HTTP_BODY: bool = true;
            fn on_event(&mut self, _: Instant, event: TapEvent) {
                let TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                    direction: TapDir::Rx,
                    status_code: None,
                    raw_head,
                }) = event
                else {
                    panic!("expected only the failed response head");
                };
                self.0.push(raw_head);
            }
        }

        let oversized = vec![b'x'; MAX_HTTP_HEAD_BYTES];
        for head in [
            b"HTTP/1.1 bad status\r\n\r\n".as_slice(),
            b"HTTP/1.1 200 OK\r\nmissing-colon\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: nope\r\n\r\n",
            oversized.as_slice(),
        ] {
            let state = BodyFraming::WaitingHeaders {
                req_method: HttpMethod::Get,
            };
            let mut buf = BytesMut::from(head);
            buf.extend_from_slice(b"NEXT");
            let mut ordinary = buf.clone();
            let mut tap = FailedHeadTap::default();
            let err = Http1ClientCodec { state }
                .decode_step_tapped(&mut buf, &mut tap)
                .unwrap_err();
            assert!(matches!(&err, ClientUtilsError::HttpProtocol(_)));
            assert_eq!(tap.0.len(), 1);
            assert_eq!(tap.0[0].as_ref(), head);
            let mut head_only = crate::tap::MemoryTap::new();
            let ordinary_err = Http1ClientCodec { state }
                .decode_step_tapped(&mut ordinary, &mut head_only)
                .unwrap_err();
            assert_eq!(err.to_string(), ordinary_err.to_string());
            assert_eq!(buf, ordinary);
            if head.len() < MAX_HTTP_HEAD_BYTES {
                assert_eq!(&buf[..], b"NEXT");
            } else {
                assert_eq!(buf.len(), MAX_HTTP_HEAD_BYTES + 4);
            }
            assert!(head_only.is_empty());
        }
    }

    #[test]
    fn request_head_ranges_exclude_prior_output_and_body() {
        let request =
            HttpRequest::new(HttpMethod::Post, "/stream").with_body(Bytes::from_static(b"media"));
        for chunked in [false, true] {
            let mut out = BytesMut::from(&b"prior"[..]);
            let mut codec = Http1ClientCodec::new();
            let head = if chunked {
                codec.encode_chunked_request_head(&request, &mut out)
            } else {
                codec.encode_request(&request, &mut out)
            };
            assert_eq!(head.start, 5);
            assert!(out[head.clone()].starts_with(b"POST /stream HTTP/1.1\r\n"));
            assert!(out[head.clone()].ends_with(b"\r\n\r\n"));
            assert_eq!(
                &out[head.end..],
                if chunked { &b""[..] } else { &b"media"[..] }
            );
        }
    }

    #[test]
    fn raw_chunk_tap_preserves_fragments_extensions_and_trailers() {
        use HttpBodyKind::*;

        let mut codec = Http1ClientCodec::new();
        codec.encode_request(
            &HttpRequest::new(HttpMethod::Get, "/"),
            &mut BytesMut::new(),
        );
        let mut rx = BytesMut::from(&b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"[..]);
        assert!(matches!(
            codec.decode_step(&mut rx).unwrap(),
            Http1DecodeOutput::ResponseHead { .. }
        ));
        let mut tap = BodyTap::default();
        let fragments: &[&[u8]] = &[
            b"03;ex",
            b"t=\"foo\xff\"\r",
            b"\na",
            b"bc\r",
            b"\n2\r\n\0\xff\r\n0;end=yes\r",
            b"\nX-A: one\r\nX-B: two\r",
            b"\n\r",
            b"\n",
        ];
        let mut media = Vec::new();
        for part in fragments {
            rx.extend_from_slice(part);
            while let Http1DecodeOutput::BodyChunk(chunk) =
                codec.decode_step_tapped(&mut rx, &mut tap).unwrap()
            {
                assert_eq!(tap.parts.last().unwrap().1.as_ptr(), chunk.as_ptr());
                media.extend_from_slice(&chunk);
            }
        }
        assert!(codec.is_idle());
        assert_eq!(media, b"abc\0\xff");
        assert_eq!(tap.wire, fragments.concat());
        let expected: &[(HttpBodyKind, &[u8])] = &[
            (ChunkSize { size: 3 }, b"03;ext=\"foo\xff\"\r\n"),
            (ChunkData, b"a"),
            (ChunkData, b"bc"),
            (ChunkDelimiter, b"\r\n"),
            (ChunkSize { size: 2 }, b"2\r\n"),
            (ChunkData, b"\0\xff"),
            (ChunkDelimiter, b"\r\n"),
            (ChunkSize { size: 0 }, b"0;end=yes\r\n"),
            (Trailers, b"X-A: one\r\nX-B: two\r\n\r\n"),
        ];
        let actual: Vec<_> = tap
            .parts
            .iter()
            .map(|(kind, raw)| (*kind, raw.as_ref()))
            .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn terminal_chunk_tap_keeps_only_the_failed_framing_prefix() {
        for (phase, wire, expected) in [
            (ChunkedPhase::WaitingSizeLine, "1;part", "1;part"),
            (
                ChunkedPhase::WaitingSizeLine,
                "bad-size\r\nlater",
                "bad-size\r\n",
            ),
            (ChunkedPhase::WaitingDataCrlf, "\r", "\r"),
            (ChunkedPhase::WaitingDataCrlf, "??later", "??"),
            (ChunkedPhase::WaitingTrailers, "X-Key: a\r", "X-Key: a\r"),
        ] {
            let mut codec = Http1ClientCodec {
                state: BodyFraming::Chunked(phase),
            };
            let mut tap = BodyTap::default();
            let mut rx = BytesMut::from(wire);
            if let Ok(step) = codec.decode_step_tapped(&mut rx, &mut tap) {
                assert!(matches!(step, Http1DecodeOutput::NeedMoreData));
                let error = codec.on_eof().unwrap_err();
                assert!(matches!(
                    error,
                    ClientUtilsError::HttpProtocol(HttpProtocolError::TruncatedChunk)
                ));
                assert_eq!(error.reason().code(), "http.truncated_chunk");
            }
            assert!(tap.parts.is_empty());
            codec.tap_incomplete_chunk(&mut rx, &mut tap);
            assert_eq!(tap.parts.len(), 1);
            assert_eq!(tap.parts[0].0, HttpBodyKind::IncompleteChunk);
            assert_eq!(tap.parts[0].1.as_ref(), expected.as_bytes());
            assert_eq!(&rx[..], &wire.as_bytes()[expected.len()..]);
        }
    }

    #[test]
    fn ordinary_event_taps_do_not_receive_response_body_bytes() {
        struct HeadOnly;
        impl WireTap for HeadOnly {
            const ENABLED: bool = true;

            fn on_http_body(&mut self, _: Instant, _: HttpBodyKind, _: Bytes) {
                panic!("raw body capture must be opt-in");
            }
        }

        let mut codec = Http1ClientCodec::new();
        codec.encode_request(
            &HttpRequest::new(HttpMethod::Get, "/"),
            &mut BytesMut::new(),
        );
        let mut rx = BytesMut::from(
            &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx\r\n0\r\n\r\n"[..],
        );
        let mut tap = HeadOnly;
        codec.decode_step_tapped(&mut rx, &mut tap).unwrap();
        assert!(
            matches!(codec.decode_step_tapped(&mut rx, &mut tap).unwrap(), Http1DecodeOutput::BodyChunk(chunk) if chunk.as_ref() == b"x")
        );
        assert!(matches!(
            codec.decode_step_tapped(&mut rx, &mut tap).unwrap(),
            Http1DecodeOutput::MessageComplete
        ));
    }

    #[test]
    fn incomplete_http_responses_are_retryable_but_malformed_framing_is_not() {
        for response in [
            b"HTTP/1.1 200 OK\r\nContent-Le".as_slice(),
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhi",
        ] {
            let mut codec = Http1ClientCodec {
                state: BodyFraming::WaitingHeaders {
                    req_method: HttpMethod::Get,
                },
            };
            let mut bytes = BytesMut::from(response);
            if response.ends_with(b"hi") {
                codec.decode_step(&mut bytes).unwrap();
                assert!(matches!(
                    codec.decode_step(&mut bytes).unwrap(),
                    Http1DecodeOutput::BodyChunk(_)
                ));
            }
            assert!(matches!(
                codec.decode_step(&mut bytes).unwrap(),
                Http1DecodeOutput::NeedMoreData
            ));
            let error = codec.on_eof().unwrap_err();
            let ClientUtilsError::HttpProtocol(cause) = error else {
                panic!("missing HTTP cause")
            };
            assert!(cause.is_transport_interruption());
            if response.ends_with(b"hi") {
                assert!(matches!(
                    cause,
                    HttpProtocolError::TruncatedBody { remaining: 3 }
                ));
            } else {
                assert!(matches!(cause, HttpProtocolError::TruncatedHeaders));
            }
        }
        assert!(!HttpProtocolError::Violation("invalid framing").is_transport_interruption());
    }

    #[test]
    fn raw_plain_body_tap_respects_content_length_and_eof() {
        for fixed in [false, true] {
            let mut codec = Http1ClientCodec::new();
            codec.encode_request(
                &HttpRequest::new(HttpMethod::Get, "/"),
                &mut BytesMut::new(),
            );
            let header = if fixed {
                "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n"
            } else {
                "HTTP/1.1 200 OK\r\n\r\n"
            };
            let mut rx = BytesMut::from(header.as_bytes());
            codec.decode_step(&mut rx).unwrap();
            let mut tap = BodyTap::default();
            for part in [b"F".as_slice(), b"LV"] {
                rx.extend_from_slice(part);
                if fixed && part == b"LV" {
                    rx.extend_from_slice(b"NEXT");
                }
                let Http1DecodeOutput::BodyChunk(data) =
                    codec.decode_step_tapped(&mut rx, &mut tap).unwrap()
                else {
                    panic!("expected body fragment");
                };
                assert_eq!(data.as_ref(), part);
                assert_eq!(tap.parts.last(), Some(&(HttpBodyKind::Body, data)));
            }
            if fixed {
                assert!(matches!(
                    codec.decode_step_tapped(&mut rx, &mut tap).unwrap(),
                    Http1DecodeOutput::MessageComplete
                ));
                assert_eq!(&rx[..], b"NEXT");
            } else {
                assert!(codec.on_eof().unwrap());
            }
            assert_eq!(tap.wire, b"FLV");
        }
    }

    #[test]
    fn framing_limits_include_delimiters_and_exclude_read_ahead() {
        let cases: &[(BodyFraming, usize, &[u8], &[u8])] = &[
            (
                BodyFraming::WaitingHeaders {
                    req_method: HttpMethod::Get,
                },
                MAX_HTTP_HEAD_BYTES,
                b"HTTP/1.1 200 OK\r\nX: ",
                b"\r\n\r\n",
            ),
            (
                BodyFraming::Chunked(ChunkedPhase::WaitingTrailers),
                MAX_HTTP_HEAD_BYTES,
                b"X: ",
                b"\r\n\r\n",
            ),
            (
                BodyFraming::Chunked(ChunkedPhase::WaitingSizeLine),
                MAX_CHUNK_SIZE_LINE,
                b"0;extension=",
                b"\r\n",
            ),
        ];
        for &(state, limit, prefix, end) in cases {
            let mut valid = BytesMut::from(prefix);
            valid.resize(limit - end.len(), b'x');
            valid.extend_from_slice(end);
            let last = valid.split_off(limit - 1);
            let mut codec = Http1ClientCodec { state };
            assert!(matches!(
                codec.decode_step(&mut valid).unwrap(),
                Http1DecodeOutput::NeedMoreData
            ));
            valid.extend_from_slice(&last);
            if matches!(state, BodyFraming::Chunked(ChunkedPhase::WaitingSizeLine)) {
                valid.extend_from_slice(b"\r\n");
            }
            valid.extend_from_slice(b"NEXT");
            codec.decode_step(&mut valid).unwrap();
            assert_eq!(&valid[..], b"NEXT");

            // Both a single oversized read with a terminator present and a
            // fragmented, still unterminated block must stop at the limit.
            let mut oversized = BytesMut::from(prefix);
            oversized.resize(limit, b'x');
            for suffix in [b"".as_slice(), end] {
                let mut buf = oversized.clone();
                buf.extend_from_slice(suffix);
                let mut codec = Http1ClientCodec { state };
                assert!(matches!(
                    codec.decode_step(&mut buf),
                    Err(ClientUtilsError::HttpProtocol(_))
                ));
            }
        }
    }

    #[test]
    fn obs_text_does_not_relax_framing_or_status_parsing() {
        for head in [
            b"HTTP/1.1 2\xff0 OK".as_slice(),
            b"HTTP/1.1 200 OK\r\nX-\xff: a",
            b"HTTP/1.1 200 OK\r\nContent-Length: \xa03",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\xff",
            b"HTTP/1.1 200 OK\r\nX: a\x00\xff",
            b"HTTP/1.1 200 OK\r\nX: \xff\nFake: value",
        ] {
            assert!(parse_response_head(head).is_err());
        }
    }

    #[tokio::test]
    async fn native_connection_forwards_headers_and_empty_trailers_in_wire_order() {
        const REQUEST: &[u8] = b"GET /live.flv?x=%2b HTTP/1.1\r\nHost: example.test\r\n\r\n";
        const RESPONSE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nX-Raw: \x80\xe9\xff\r\nX-Utf8: caf\xc3\xa9\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nFLV\r\n0\r\n\r\n";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = url::Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut received = [0; REQUEST.len()];
            socket.read_exact(&mut received).await.unwrap();
            assert_eq!(received.as_slice(), REQUEST);
            socket.write_all(RESPONSE).await.unwrap();
        });
        let tap = Arc::new(Mutex::new(BodyTap::default()));
        let mut conn = NativeHttp1Backend::connect(
            &HttpEndpoint::from_url(&url).unwrap(),
            &ClientTlsConfig::default(),
            Duration::from_secs(5),
            tap.clone(),
        )
        .await
        .unwrap();
        let request = HttpRequest::new(HttpMethod::Get, "/live.flv?x=%2b")
            .with_header("Host", "example.test");
        let response = conn.send_request(request).await.unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.header("X-Raw"), Some("\u{80}éÿ"));
        assert_eq!(response.header("X-Utf8"), Some("café"));
        assert_eq!(&conn.collect_body(3).await.unwrap()[..], b"FLV");
        server.await.unwrap();
        let recorded = tap.lock().unwrap();
        assert_eq!(recorded.wire, [REQUEST, RESPONSE].concat());
        assert_eq!(
            recorded.parts.last(),
            Some(&(HttpBodyKind::Trailers, Bytes::from_static(b"\r\n")))
        );
    }

    #[test]
    fn debug_cannot_reveal_interim_or_final_response_bytes() {
        let mut codec = Http1ClientCodec::new();
        let req = HttpRequest::new(HttpMethod::Get, "/").with_header("Host", "example.test");
        let _ = codec.encode_request(&req, &mut BytesMut::new());
        let mut rx = BytesMut::from(
            &b"HTTP/1.1 100 Continue\r\nSet-Cookie: PRIVATE_COOKIE\r\n\r\nHTTP/1.1 302 Found\r\nLocation: /PRIVATE_PATH\r\nContent-Length: 12\r\n\r\nPRIVATE_BODY"[..],
        );
        for kind in ["Informational", "ResponseHead", "BodyChunk"] {
            let step = codec.decode_step(&mut rx).unwrap();
            let debug = format!("{step:?} {step:#?}");
            assert!(debug.contains(kind));
            assert!(!debug.contains("PRIVATE_"));
            match step {
                Http1DecodeOutput::Informational { head, .. } => {
                    assert_eq!(head.header("Set-Cookie"), Some("PRIVATE_COOKIE"))
                }
                Http1DecodeOutput::ResponseHead { head, .. } => {
                    assert_eq!(head.header("Location"), Some("/PRIVATE_PATH"))
                }
                Http1DecodeOutput::BodyChunk(bytes) => assert_eq!(&bytes[..], b"PRIVATE_BODY"),
                _ => panic!("unexpected decode step"),
            }
        }
    }

    #[test]
    fn test_sans_io_http1_codec_pcap_style_chunked_replay() {
        let mut codec = Http1ClientCodec::new();
        let mut tx = BytesMut::new();
        let req = HttpRequest::new(HttpMethod::Get, "/live/stream.flv")
            .with_header("Host", "example.com");
        let _ = codec.encode_request(&req, &mut tx);
        assert!(tx.starts_with(b"GET /live/stream.flv HTTP/1.1\r\n"));

        // Feed fragmented response bytes 7 bytes at a time (pure synchronous Sans-I/O!)
        let wire = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;ext=1\r\nabc\r\n4\r\n1234\r\n0\r\nX-Trailer: ok\r\n\r\n";
        let mut rx = BytesMut::new();
        let mut status = None;
        let mut body = Vec::new();
        let mut done = false;

        for part in wire.chunks(7) {
            rx.extend_from_slice(part);
            loop {
                match codec.decode_step(&mut rx).unwrap() {
                    Http1DecodeOutput::NeedMoreData => break,
                    Http1DecodeOutput::Informational { head, .. } => {
                        assert_eq!(head.status, 100);
                    }
                    Http1DecodeOutput::ResponseHead { head, .. } => {
                        status = Some(head.status);
                    }
                    Http1DecodeOutput::BodyChunk(c) => body.extend_from_slice(&c),
                    Http1DecodeOutput::MessageComplete => {
                        done = true;
                    }
                }
            }
        }

        assert_eq!(status, Some(200));
        assert_eq!(body, b"abc1234");
        assert!(done);
        assert!(codec.is_idle());
    }
}
