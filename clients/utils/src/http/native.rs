//! Zero-`hyper` pure Sans-I/O HTTP/1.1 client codec (`Http1ClientCodec`) and async Tokio driver
//! (`NativeHttp1Backend`).

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::bytes::{Buf as _, Bytes, BytesMut};

use crate::{
    errors::{ClientUtilsError, ClientUtilsResult},
    http::{
        HttpClientBackend, HttpClientConnection, HttpEndpoint, HttpMethod, HttpRequest,
        HttpResponseHead, MaybeTlsStream,
    },
    tap::{TapDir, TapEvent, TapSignalingEvent, WireTap, find_crlf_crlf},
    tls::ClientTlsConfig,
};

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
#[derive(Debug, Clone)]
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
    /// Returns the exact encoded header block slice (`..=\r\n\r\n`) for wire tapping.
    pub fn encode_request(&mut self, req: &HttpRequest, out: &mut BytesMut) -> Bytes {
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
        let raw_head = Bytes::copy_from_slice(&out[start..]);

        if !req.body.is_empty() {
            out.extend_from_slice(&req.body);
        }

        self.state = BodyFraming::WaitingHeaders {
            req_method: req.method,
        };
        raw_head
    }

    /// Advance the HTTP/1.1 response parser over `in_buf`.
    pub fn decode_step(&mut self, in_buf: &mut BytesMut) -> ClientUtilsResult<Http1DecodeOutput> {
        match self.state {
            BodyFraming::Idle => Ok(Http1DecodeOutput::NeedMoreData),
            BodyFraming::WaitingHeaders { req_method } => {
                let Some(end_pos) = find_crlf_crlf(in_buf) else {
                    if in_buf.len() > 65_536 {
                        return Err(ClientUtilsError::HttpProtocol(
                            "HTTP response header block exceeds 64 KiB".into(),
                        ));
                    }
                    return Ok(Http1DecodeOutput::NeedMoreData);
                };
                let raw_head = in_buf.split_to(end_pos + 4).freeze();
                let head = parse_response_head(&raw_head[..end_pos])?;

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
                    let len = cl_str.trim().parse::<u64>().map_err(|e| {
                        ClientUtilsError::HttpProtocol(format!(
                            "invalid Content-Length '{cl_str}': {e}"
                        ))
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
                Ok(Http1DecodeOutput::BodyChunk(chunk))
            }
            BodyFraming::UntilEof => {
                if in_buf.is_empty() {
                    return Ok(Http1DecodeOutput::NeedMoreData);
                }
                let chunk = in_buf.split().freeze();
                Ok(Http1DecodeOutput::BodyChunk(chunk))
            }
            BodyFraming::Chunked(phase) => self.decode_chunked(phase, in_buf),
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
            _ => Err(ClientUtilsError::HttpProtocol(
                "unexpected EOF before HTTP/1.1 message completed".into(),
            )),
        }
    }

    fn decode_chunked(
        &mut self,
        phase: ChunkedPhase,
        in_buf: &mut BytesMut,
    ) -> ClientUtilsResult<Http1DecodeOutput> {
        match phase {
            ChunkedPhase::WaitingSizeLine => {
                let Some(crlf_pos) = find_crlf(in_buf) else {
                    if in_buf.len() > 4096 {
                        return Err(ClientUtilsError::HttpProtocol(
                            "chunk size line too long".into(),
                        ));
                    }
                    return Ok(Http1DecodeOutput::NeedMoreData);
                };
                let line_bytes = in_buf.split_to(crlf_pos + 2);
                let line = std::str::from_utf8(&line_bytes[..crlf_pos]).map_err(|e| {
                    ClientUtilsError::HttpProtocol(format!("invalid UTF-8 in chunk size line: {e}"))
                })?;
                let hex_part = line.split(';').next().unwrap_or("").trim();
                let size = usize::from_str_radix(hex_part, 16).map_err(|e| {
                    ClientUtilsError::HttpProtocol(format!("invalid chunk size '{hex_part}': {e}"))
                })?;
                if size == 0 {
                    self.state = BodyFraming::Chunked(ChunkedPhase::WaitingTrailers);
                    self.decode_chunked(ChunkedPhase::WaitingTrailers, in_buf)
                } else {
                    self.state =
                        BodyFraming::Chunked(ChunkedPhase::ReadingData { remaining: size });
                    self.decode_chunked(ChunkedPhase::ReadingData { remaining: size }, in_buf)
                }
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
                Ok(Http1DecodeOutput::BodyChunk(chunk))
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
                in_buf.advance(2);
                self.state = BodyFraming::Chunked(ChunkedPhase::WaitingSizeLine);
                self.decode_step(in_buf)
            }
            ChunkedPhase::WaitingTrailers => {
                if in_buf.len() >= 2 && &in_buf[..2] == b"\r\n" {
                    in_buf.advance(2);
                    self.state = BodyFraming::Idle;
                    return Ok(Http1DecodeOutput::MessageComplete);
                }
                if let Some(end_pos) = find_crlf_crlf(in_buf) {
                    in_buf.advance(end_pos + 4);
                    self.state = BodyFraming::Idle;
                    return Ok(Http1DecodeOutput::MessageComplete);
                }
                Ok(Http1DecodeOutput::NeedMoreData)
            }
        }
    }
}

#[inline]
fn find_crlf(haystack: &[u8]) -> Option<usize> {
    haystack.windows(2).position(|w| w == b"\r\n")
}

fn parse_response_head(header_bytes: &[u8]) -> ClientUtilsResult<HttpResponseHead> {
    let text = std::str::from_utf8(header_bytes).map_err(|e| {
        ClientUtilsError::HttpProtocol(format!("non-UTF8 HTTP response headers: {e}"))
    })?;
    let mut lines = text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| ClientUtilsError::HttpProtocol("empty HTTP response".into()))?;

    let (version, rest) = status_line.split_once(' ').ok_or_else(|| {
        ClientUtilsError::HttpProtocol(format!("malformed HTTP status line: {status_line}"))
    })?;
    if !version.starts_with("HTTP/1.") {
        return Err(ClientUtilsError::HttpProtocol(format!(
            "unsupported HTTP version: {version}"
        )));
    }
    let rest = rest.trim_start();
    let (status_str, reason) = match rest.split_once(' ') {
        Some((code, r)) => (code, r.trim()),
        None => (rest, ""),
    };
    let status = status_str.parse::<u16>().map_err(|e| {
        ClientUtilsError::HttpProtocol(format!("invalid HTTP status code '{status_str}': {e}"))
    })?;

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, val) = line.split_once(':').ok_or_else(|| {
            ClientUtilsError::HttpProtocol(format!("malformed HTTP header line: {line}"))
        })?;
        headers.push((name.trim().to_owned(), val.trim().to_owned()));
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
    stream: MaybeTlsStream,
    codec: Http1ClientCodec,
    in_buf: BytesMut,
    out_buf: BytesMut,
    body_finished: bool,
    tap: Arc<Mutex<T>>,
}

impl HttpClientBackend for NativeHttp1Backend {
    type Connection<T: WireTap> = NativeHttp1Connection<T>;

    async fn connect<T: WireTap>(
        endpoint: &HttpEndpoint,
        tls_cfg: &ClientTlsConfig,
        connect_timeout: Duration,
        tap: Arc<Mutex<T>>,
    ) -> ClientUtilsResult<Self::Connection<T>> {
        let (stream, _local, _peer) =
            MaybeTlsStream::dial(endpoint, tls_cfg, connect_timeout, &tap).await?;
        Ok(NativeHttp1Connection {
            stream,
            codec: Http1ClientCodec::new(),
            in_buf: BytesMut::with_capacity(16 * 1024),
            out_buf: BytesMut::with_capacity(4 * 1024),
            body_finished: true,
            tap,
        })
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
                    raw_head: raw_req_head,
                }),
            );
        }

        loop {
            match self.codec.decode_step(&mut self.in_buf)? {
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
                    let n = self.stream.read_buf(&mut self.in_buf).await?;
                    if n == 0 {
                        return Err(ClientUtilsError::HttpProtocol(
                            "EOF while waiting for HTTP/1.1 response headers".into(),
                        ));
                    }
                }
                other => {
                    return Err(ClientUtilsError::HttpProtocol(format!(
                        "unexpected codec state while reading headers: {other:?}"
                    )));
                }
            }
        }
    }

    async fn next_body_chunk(&mut self) -> ClientUtilsResult<Option<Bytes>> {
        if self.body_finished {
            return Ok(None);
        }

        loop {
            match self.codec.decode_step(&mut self.in_buf)? {
                Http1DecodeOutput::BodyChunk(chunk) => return Ok(Some(chunk)),
                Http1DecodeOutput::MessageComplete => {
                    self.body_finished = true;
                    return Ok(None);
                }
                Http1DecodeOutput::NeedMoreData => {
                    let n = self.stream.read_buf(&mut self.in_buf).await?;
                    if n == 0 {
                        self.codec.on_eof()?;
                        self.body_finished = true;
                        return Ok(None);
                    }
                }
                other => {
                    return Err(ClientUtilsError::HttpProtocol(format!(
                        "unexpected codec output while reading body: {other:?}"
                    )));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
