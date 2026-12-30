//! Shared checked RFC 6455 WebSocket pull client handshake and frame transport.

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rand::Rng;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
    time::{Instant as TokioInstant, timeout, timeout_at},
};
use tokio_util::bytes::Bytes;
use url::Url;
use ws_formats::{
    WsAssemblerConfig, WsFrame, WsMessage, WsMessageAssembler, WsOpcode, compute_websocket_accept,
};

use crate::{
    auth::ClientAuth,
    dial::{Dialer, TransportStream},
    errors::{ClientUtilsError, ClientUtilsResult, HttpProtocolError},
    http::{HttpClientConfig, HttpResponseHead},
    sink::{ClientControl, SessionOptions},
    tap::{TapDir, TapEvent, TapSequencer, TapTransportKind, WireTap, find_crlf_crlf},
};

const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HANDSHAKE_BYTES: usize = 16 * 1024;
const RESERVED_HEADERS: &[&str] = &[
    "host",
    "upgrade",
    "connection",
    "sec-websocket-key",
    "sec-websocket-version",
    "sec-websocket-accept",
];

fn validate_header_component(name: &str, value: &str) -> ClientUtilsResult<()> {
    if name.is_empty()
        || !name.bytes().all(|b| {
            matches!(
                b,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
                    | b'0'..=b'9'
                    | b'A'..=b'Z'
                    | b'a'..=b'z'
            )
        })
    {
        return Err(HttpProtocolError::Violation("invalid WebSocket header name").into());
    }
    if value
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0 || (b < 0x20 && b != b'\t') || b == 0x7F)
    {
        return Err(HttpProtocolError::Violation("invalid WebSocket header value").into());
    }
    Ok(())
}

fn validate_ws_request_target(url: &Url) -> ClientUtilsResult<String> {
    let target = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    };
    if target
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == b' ' || b == 0)
    {
        return Err(ClientUtilsError::InvalidUrl(
            "WebSocket target contains illegal control or whitespace byte".into(),
        ));
    }
    Ok(target)
}

fn format_host_header(url: &Url) -> ClientUtilsResult<String> {
    let host = &url[url::Position::BeforeHost..url::Position::AfterHost];
    let host_hdr = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    };
    validate_header_component("Host", &host_hdr)?;
    Ok(host_hdr)
}

fn parse_ws_response_head(raw: &str) -> ClientUtilsResult<HttpResponseHead> {
    let mut lines = raw.split("\r\n");
    let status_line = lines.next().ok_or(HttpProtocolError::TruncatedHeaders)?;
    let mut parts = status_line.splitn(3, ' ');
    let version = parts
        .next()
        .filter(|v| v.starts_with("HTTP/1."))
        .ok_or(HttpProtocolError::Violation(
            "invalid HTTP version in WS upgrade",
        ))?
        .to_owned();
    let status: u16 =
        parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or(HttpProtocolError::Violation(
                "invalid HTTP status in WS upgrade",
            ))?;
    let reason = parts.next().unwrap_or("").to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once(':') else {
            return Err(
                HttpProtocolError::Violation("malformed HTTP header line in WS upgrade").into(),
            );
        };
        headers.push((k.trim().to_owned(), v.trim().to_owned()));
    }
    Ok(HttpResponseHead {
        version,
        status,
        reason,
        headers,
    })
}

fn validate_upgrade_response(
    head: &HttpResponseHead,
    expected_accept: &str,
) -> ClientUtilsResult<()> {
    if head.status != 101 {
        return Err(ClientUtilsError::HttpStatus {
            status: head.status,
            reason: head.reason.clone(),
        });
    }
    let upgrade_ok = head.headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("upgrade") && v.trim().eq_ignore_ascii_case("websocket")
    });
    if !upgrade_ok {
        return Err(
            HttpProtocolError::Violation("WS upgrade response missing Upgrade: websocket").into(),
        );
    }
    let conn_ok = head
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("connection"))
        .flat_map(|(_, v)| v.split(','))
        .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"));
    if !conn_ok {
        return Err(HttpProtocolError::Violation(
            "WS upgrade response missing Connection: Upgrade",
        )
        .into());
    }
    let mut accept_values = head
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-accept"))
        .map(|(_, v)| v.trim());
    let Some(accept) = accept_values.next() else {
        return Err(HttpProtocolError::Violation(
            "WS upgrade response missing Sec-WebSocket-Accept",
        )
        .into());
    };
    if accept_values.next().is_some() || accept != expected_accept {
        return Err(HttpProtocolError::Violation(
            "WS upgrade response invalid Sec-WebSocket-Accept",
        )
        .into());
    }
    Ok(())
}

/// Active RFC 6455 client connection yielding non-empty binary media payloads.
pub struct WsClientConnection {
    stream: TransportStream,
    response_head: HttpResponseHead,
    asm: WsMessageAssembler,
    read_buf: Vec<u8>,
    read_idle_timeout: Duration,
    idle_deadline: TokioInstant,
    eof: bool,
}

impl WsClientConnection {
    /// Dial `ws://` or `wss://` and perform a checked, cancelable RFC 6455 §4.1 handshake.
    pub async fn connect<T: WireTap>(
        url: &Url,
        http_cfg: &HttpClientConfig,
        session: &SessionOptions,
        read_idle_timeout: Duration,
        extra_headers: &[(String, String)],
        tap: &mut T,
        control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> ClientUtilsResult<Self> {
        let secure = match url.scheme() {
            "wss" => true,
            "ws" => false,
            _ => return Err(ClientUtilsError::InvalidUrl("expected ws or wss".into())),
        };
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
            return Err(ClientUtilsError::InvalidUrl(
                "invalid WebSocket authority or fragment".into(),
            ));
        }
        if !secure
            && (http_cfg.auth.is_some()
                || extra_headers.iter().any(|(name, _)| {
                    ["authorization", "proxy-authorization", "cookie"]
                        .iter()
                        .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
                }))
        {
            return Err(ClientUtilsError::InvalidUrl(
                "WebSocket credentials require wss".into(),
            ));
        }
        let host = crate::host::url_dial_host(url)
            .ok_or_else(|| ClientUtilsError::InvalidUrl("missing host".into()))?;
        let target = validate_ws_request_target(url)?;
        let host_hdr = format_host_header(url)?;

        let mut seen = HashSet::new();
        let mut auth_header: Option<String> = None;
        if let Some(auth) = &http_cfg.auth
            && let Some(val) = match auth {
                ClientAuth::Bearer { token } => Some(format!("Bearer {token}")),
                ClientAuth::Basic { username, password }
                | ClientAuth::UsernamePassword { username, password } => {
                    Some(crate::auth::encode_basic_auth(username, password))
                }
            }
        {
            validate_header_component("Authorization", &val)?;
            seen.insert("authorization".to_owned());
            auth_header = Some(val);
        }
        for (k, v) in extra_headers {
            validate_header_component(k, v)?;
            let lower = k.to_ascii_lowercase();
            if RESERVED_HEADERS.contains(&lower.as_str()) {
                return Err(HttpProtocolError::Violation(
                    "duplicate reserved WebSocket handshake header",
                )
                .into());
            }
            if !seen.insert(lower) {
                return Err(
                    HttpProtocolError::Violation("duplicate WebSocket handshake header").into(),
                );
            }
        }

        let mut key_raw = [0u8; 16];
        rand::rng().fill(&mut key_raw);
        let ws_key = STANDARD.encode(key_raw);
        let expected_accept = compute_websocket_accept(&ws_key)?;

        let tls = secure.then_some(&http_cfg.tls);
        let port = url.port().unwrap_or(if secure { 443 } else { 80 });
        let dialer = Dialer::new(http_cfg.connect_timeout, tls);
        let connected = session
            .setup(control_rx, async {
                dialer
                    .connect(host, port, tap)
                    .await
                    .map_err(ClientUtilsError::Network)
            })
            .await?;
        let mut stream = connected.stream;

        let mut req = format!(
            "GET {target} HTTP/1.1\r\nHost: {host_hdr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\n"
        );
        if let Some(val) = auth_header {
            req.push_str(&format!("Authorization: {val}\r\n"));
        }
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");

        let handshake = async {
            write_all_stream(&mut stream, req.as_bytes()).await?;
            let mut head_buf = Vec::with_capacity(1024);
            let mut tmp = [0u8; 2048];
            let deadline = TokioInstant::now() + read_idle_timeout;
            let head_end = loop {
                let n = timeout_at(deadline, read_stream(&mut stream, &mut tmp))
                    .await
                    .map_err(|_| {
                        std::io::Error::new(std::io::ErrorKind::TimedOut, "ws handshake timeout")
                    })?
                    .map_err(ClientUtilsError::Io)?;
                if n == 0 {
                    return Err(HttpProtocolError::TruncatedHeaders.into());
                }
                head_buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_crlf_crlf(&head_buf) {
                    break pos + 4;
                }
                if head_buf.len() > MAX_HANDSHAKE_BYTES {
                    return Err(HttpProtocolError::BodyLimit {
                        limit: MAX_HANDSHAKE_BYTES,
                    }
                    .into());
                }
            };
            let head_str = std::str::from_utf8(&head_buf[..head_end]).map_err(|_| {
                HttpProtocolError::Violation("non-UTF-8 WebSocket upgrade response head")
            })?;
            let response_head = parse_ws_response_head(head_str)?;
            validate_upgrade_response(&response_head, &expected_accept)?;
            let mut asm = WsMessageAssembler::new(WsAssemblerConfig::client_default());
            if head_buf.len() > head_end {
                asm.push_bytes(&head_buf[head_end..])?;
            }
            Ok::<_, ClientUtilsError>((response_head, asm))
        };

        let (response_head, asm) = session.setup(control_rx, handshake).await?;
        Ok(Self {
            stream,
            response_head,
            asm,
            read_buf: vec![0u8; 16 * 1024],
            read_idle_timeout,
            idle_deadline: TokioInstant::now() + read_idle_timeout,
            eof: false,
        })
    }

    pub fn response_head(&self) -> &HttpResponseHead {
        &self.response_head
    }

    pub fn into_response_head(self) -> HttpResponseHead {
        self.response_head
    }

    /// Pop an already-buffered non-empty binary media payload, handling Ping/Close frames.
    /// Use the same sequencer as the container demuxer. Both layers emit
    /// transport units into the same capture, even when their boundaries differ.
    /// Returns `Ok(None)` when more network bytes are needed (check `is_eof()`).
    pub async fn poll_buffered_binary<T: WireTap>(
        &mut self,
        tap: &mut T,
        sequencer: &mut TapSequencer,
    ) -> ClientUtilsResult<Option<Bytes>> {
        if self.eof {
            return Ok(None);
        }
        while let Some(msg) = self.asm.poll_message()? {
            match msg {
                WsMessage::Ping(payload) => {
                    let mask: [u8; 4] = rand::rng().random();
                    let pong = WsFrame::new(true, WsOpcode::Pong, payload, Some(mask))?;
                    let raw = pong.encode_to_bytes()?;
                    write_all_stream(&mut self.stream, &raw).await?;
                }
                WsMessage::Close { .. } => {
                    self.eof = true;
                    return Ok(None);
                }
                WsMessage::Binary(chunk) if !chunk.is_empty() => {
                    // Only non-empty media payload resets the media idle deadline.
                    self.idle_deadline = TokioInstant::now() + self.read_idle_timeout;
                    if T::ENABLED {
                        tap.on_event(
                            Instant::now(),
                            TapEvent::TransportUnit {
                                id: sequencer.next_unit_id(),
                                direction: TapDir::Rx,
                                kind: TapTransportKind::WebSocketFrame {
                                    opcode: WsOpcode::Binary as u8,
                                    fin: true,
                                },
                                payload: chunk.clone(),
                            },
                        );
                    }
                    return Ok(Some(chunk));
                }
                WsMessage::Binary(_) | WsMessage::Text(_) | WsMessage::Pong(_) => {}
            }
        }
        Ok(None)
    }

    pub fn is_eof(&self) -> bool {
        self.eof
    }

    pub fn idle_deadline(&self) -> TokioInstant {
        self.idle_deadline
    }

    /// Read more raw bytes from the underlying socket up to the absolute media `idle_deadline`.
    pub async fn read_more(&mut self) -> ClientUtilsResult<bool> {
        let n = timeout_at(
            self.idle_deadline,
            read_stream(&mut self.stream, &mut self.read_buf),
        )
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "ws media idle timeout"))?
        .map_err(ClientUtilsError::Io)?;
        if n == 0 {
            self.eof = true;
            return Ok(false);
        }
        self.asm.push_bytes(&self.read_buf[..n])?;
        Ok(true)
    }
}

async fn read_stream(stream: &mut TransportStream, buf: &mut [u8]) -> std::io::Result<usize> {
    match stream {
        TransportStream::Plain(s) => s.read(buf).await,
        TransportStream::Tls(s) => s.read(buf).await,
    }
}

async fn write_all_stream(stream: &mut TransportStream, data: &[u8]) -> ClientUtilsResult<()> {
    let res: std::io::Result<()> = timeout(WS_WRITE_TIMEOUT, async {
        match stream {
            TransportStream::Plain(s) => {
                s.write_all(data).await?;
                s.flush().await
            }
            TransportStream::Tls(s) => {
                s.write_all(data).await?;
                s.flush().await
            }
        }
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "websocket write timeout"))?;
    res.map_err(ClientUtilsError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_socket_and_host_header_use_correct_syntax() {
        let url = Url::parse("wss://[2001:db8::1]:8443/live").unwrap();
        assert_eq!(crate::host::url_dial_host(&url), Some("2001:db8::1"));
        assert_eq!(format_host_header(&url).unwrap(), "[2001:db8::1]:8443");
    }

    #[tokio::test]
    async fn plaintext_credentials_are_rejected_before_dial() {
        let url = Url::parse("ws://[::1]:1/live").unwrap();
        for (auth, headers) in [
            (
                Some(ClientAuth::UsernamePassword {
                    username: "user".into(),
                    password: "pwd".into(),
                }),
                vec![],
            ),
            (
                Some(ClientAuth::Bearer {
                    token: "token".into(),
                }),
                vec![],
            ),
            (
                None,
                vec![("AuThOrIzAtIoN".to_owned(), "Basic value".to_owned())],
            ),
            (None, vec![("Cookie".to_owned(), "id=value".to_owned())]),
        ] {
            let config = HttpClientConfig {
                auth,
                ..Default::default()
            };
            let result = WsClientConnection::connect(
                &url,
                &config,
                &SessionOptions::default(),
                Duration::from_secs(1),
                &headers,
                &mut crate::tap::NoopTap,
                &mut None,
            )
            .await;
            assert!(matches!(result, Err(ClientUtilsError::InvalidUrl(_))));
        }
    }

    #[test]
    fn handshake_header_and_upgrade_validation_rejects_crlf_duplicates_and_missing_tokens() {
        assert!(validate_header_component("X-Ok", "abc").is_ok());
        assert!(validate_header_component("X-Bad\r\nInjected", "1").is_err());
        assert!(validate_header_component("X-Ok", "val\r\nEvil: 1").is_err());
        assert!(validate_ws_request_target(&Url::parse("ws://127.0.0.1/live").unwrap()).is_ok());

        let expected = compute_websocket_accept("dGhlIHNhbXBsZSBub25jZQ==").unwrap();
        let ok = parse_ws_response_head(&format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: keep-alive, Upgrade\r\nSec-WebSocket-Accept: {expected}\r\n\r\n"
        ))
        .unwrap();
        assert!(validate_upgrade_response(&ok, &expected).is_ok());

        let no_upgrade = parse_ws_response_head(&format!(
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {expected}\r\n\r\n"
        ))
        .unwrap();
        assert!(validate_upgrade_response(&no_upgrade, &expected).is_err());

        let no_conn = parse_ws_response_head(&format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {expected}\r\n\r\n"
        ))
        .unwrap();
        assert!(validate_upgrade_response(&no_conn, &expected).is_err());

        let dup_accept = parse_ws_response_head(&format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {expected}\r\nSec-WebSocket-Accept: {expected}\r\n\r\n"
        ))
        .unwrap();
        assert!(validate_upgrade_response(&dup_accept, &expected).is_err());
    }
}
