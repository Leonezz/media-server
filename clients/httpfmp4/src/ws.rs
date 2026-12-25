//! Minimal RFC 6455 WebSocket pull transport for `ws://` and `wss://` fMP4 streams.

use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use client_utils::{
    auth::ClientAuth,
    dial::{Dialer, TransportStream},
    errors::ClientUtilsError,
    http::{HttpClientConfig, HttpResponseHead},
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SessionOptions, settle_delivery,
    },
    tap::{TapDir, TapEvent, TapSequencer, TapTransportKind, WireTap, find_crlf_crlf},
};
use mp4_adapter::live::Fmp4StreamDemuxConfig;
use rand::Rng;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
    time::timeout,
};
use url::Url;
use ws_formats::{
    WsAssemblerConfig, WsFrame, WsMessage, WsMessageAssembler, WsOpcode, compute_websocket_accept,
};

use crate::{
    client::HttpFmp4PullReport,
    engine::HttpFmp4DemuxEngine,
    errors::{HttpFmp4ClientError, HttpFmp4ClientResult},
    segmented::{
        DEMUX_CHUNK_STEP_BYTES, SegmentedControlState, drain_delivery_interruptible,
        offer_decoded_prefix, recv_control,
    },
};

#[allow(clippy::too_many_arguments)]
pub(crate) async fn pull_ws<S: FrameSink, T: WireTap>(
    url: &Url,
    http_cfg: &HttpClientConfig,
    session: &SessionOptions,
    demux_cfg: Fmp4StreamDemuxConfig,
    read_idle_timeout: Duration,
    extra_headers: &[(String, String)],
    mut tap: T,
    sink: &mut S,
    mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
) -> HttpFmp4ClientResult<HttpFmp4PullReport> {
    let host = url
        .host_str()
        .ok_or_else(|| ClientUtilsError::InvalidUrl("missing host".into()))?;
    let tls = (url.scheme() == "wss").then_some(&http_cfg.tls);
    let port = url
        .port()
        .unwrap_or(if url.scheme() == "wss" { 443 } else { 80 });
    let dialer = Dialer::new(http_cfg.connect_timeout, tls);
    let connected = session
        .setup(&mut control_rx, dialer.connect(host, port, &mut tap))
        .await?;
    let mut stream = connected.stream;

    let mut key_raw = [0u8; 16];
    rand::rng().fill(&mut key_raw);
    let ws_key = STANDARD.encode(key_raw);
    let expected_accept = compute_websocket_accept(&ws_key)
        .map_err(|_| HttpFmp4ClientError::UnexpectedHttpStatus { status: 400 })?;
    let target = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    };
    let host_hdr = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    };
    let mut req = format!(
        "GET {target} HTTP/1.1\r\nHost: {host_hdr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\n"
    );
    if let Some(auth) = &http_cfg.auth
        && let Some(val) = match auth {
            ClientAuth::Bearer { token } => Some(format!("Bearer {token}")),
            ClientAuth::Basic { username, password }
            | ClientAuth::UsernamePassword { username, password } => {
                Some(client_utils::auth::encode_basic_auth(username, password))
            }
        }
    {
        req.push_str(&format!("Authorization: {val}\r\n"));
    }
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");

    write_all_stream(&mut stream, req.as_bytes()).await?;
    let mut head_buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    let head_end = loop {
        let n = timeout(read_idle_timeout, read_stream(&mut stream, &mut tmp))
            .await
            .map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(read_idle_timeout))?
            .map_err(ClientUtilsError::Io)?;
        if n == 0 {
            return Err(HttpFmp4ClientError::UnexpectedHttpStatus { status: 502 });
        }
        head_buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_crlf_crlf(&head_buf) {
            break pos + 4;
        }
        if head_buf.len() > 16 * 1024 {
            return Err(HttpFmp4ClientError::UnexpectedHttpStatus { status: 431 });
        }
    };
    let head_str = std::str::from_utf8(&head_buf[..head_end])
        .map_err(|_| HttpFmp4ClientError::UnexpectedHttpStatus { status: 400 })?;
    let response_head = parse_ws_response_head(head_str)?;
    if response_head.status != 101 {
        return Err(HttpFmp4ClientError::UnexpectedHttpStatus {
            status: response_head.status,
        });
    }
    let accept_ok = response_head.headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("sec-websocket-accept") && v.trim() == expected_accept
    });
    if !accept_ok {
        return Err(HttpFmp4ClientError::UnexpectedHttpStatus { status: 502 });
    }

    let mut asm = WsMessageAssembler::new(WsAssemblerConfig::client_default());
    if head_buf.len() > head_end {
        asm.push_bytes(&head_buf[head_end..])
            .map_err(|_| HttpFmp4ClientError::UnexpectedHttpStatus { status: 400 })?;
    }
    let mut demux = HttpFmp4DemuxEngine::new(demux_cfg);
    let mut batch = Vec::with_capacity(16);
    let mut tap_seq = TapSequencer::new();
    let mut delivery = DeliveryDriver::new(sink, session.delivery, false)?;
    let mut ctrl_state = SegmentedControlState::default();
    let mut read_buf = [0u8; 16 * 1024];

    let result: HttpFmp4ClientResult<()> = async {
        'body: loop {
            if session.cancellation.is_cancelled() {
                return Err(ClientUtilsError::Cancelled.into());
            }
            while let Some(msg) = asm
                .poll_message()
                .map_err(|_| HttpFmp4ClientError::UnexpectedHttpStatus { status: 400 })?
            {
                match msg {
                    WsMessage::Ping(payload) => {
                        let mask: [u8; 4] = rand::rng().random();
                        if let Ok(pong) = WsFrame::new(true, WsOpcode::Pong, payload, Some(mask))
                            && let Ok(raw) = pong.encode_to_bytes()
                        {
                            write_all_stream(&mut stream, &raw).await?;
                        }
                    }
                    WsMessage::Close { .. } => {
                        demux.finish_eof()?;
                        break 'body;
                    }
                    WsMessage::Binary(chunk) => {
                        if T::ENABLED {
                            tap.on_event(
                                Instant::now(),
                                TapEvent::TransportUnit {
                                    id: tap_seq.next_unit_id(),
                                    direction: TapDir::Rx,
                                    kind: TapTransportKind::WebSocketFrame {
                                        opcode: WsOpcode::Binary as u8,
                                        fin: true,
                                    },
                                    payload: chunk.clone(),
                                },
                            );
                        }
                        for piece in chunk.chunks(DEMUX_CHUNK_STEP_BYTES) {
                            batch.clear();
                            let had_info = demux.file_info().is_some();
                            let push_res =
                                demux.push_bytes(piece, Instant::now(), &mut tap, &mut batch);
                            if !had_info
                                && let Some(info) = demux.file_info()
                                && info.video_codec.is_some()
                            {
                                delivery.set_video_track(true);
                            }
                            if !offer_decoded_prefix(
                                push_res,
                                &mut delivery,
                                &mut batch,
                                session,
                                &mut control_rx,
                                &mut ctrl_state,
                            )
                            .await?
                            {
                                break 'body;
                            }
                        }
                    }
                    WsMessage::Text(_) | WsMessage::Pong(_) => {}
                }
            }
            let n = {
                let read = timeout(read_idle_timeout, read_stream(&mut stream, &mut read_buf));
                tokio::pin!(read);
                loop {
                    tokio::select! {
                        _ = session.cancellation.cancelled() => {
                            return Err(ClientUtilsError::Cancelled.into());
                        }
                        command = recv_control(&mut control_rx) => {
                            if let Some(cmd) = command {
                                ctrl_state.record_control(cmd);
                                if ctrl_state.is_stopped() {
                                    break 'body;
                                }
                            }
                        }
                        result = delivery.progress() => {
                            if result? == DeliveryProgress::ConsumerClosed {
                                break 'body;
                            }
                        }
                        result = &mut read => break result
                            .map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(read_idle_timeout))?
                            .map_err(ClientUtilsError::Io)?,
                    }
                }
            };
            if n == 0 {
                demux.finish_eof()?;
                break 'body;
            }
            asm.push_bytes(&read_buf[..n])
                .map_err(|_| HttpFmp4ClientError::UnexpectedHttpStatus { status: 400 })?;
        }
        Ok(())
    }
    .await;

    let drained =
        drain_delivery_interruptible(&mut delivery, session, &mut control_rx, &mut ctrl_state)
            .await;
    settle_delivery("wsfmp4.drain", result, drained)?;

    Ok(HttpFmp4PullReport {
        final_url: url.clone(),
        response_head,
        file_info: demux.file_info().cloned(),
        boxes_received: demux.boxes_received(),
        frames_emitted: demux.frames_emitted(),
        bytes_received: demux.bytes_received(),
    })
}

fn parse_ws_response_head(raw: &str) -> HttpFmp4ClientResult<HttpResponseHead> {
    let mut lines = raw.split("\r\n");
    let status_line = lines
        .next()
        .ok_or(HttpFmp4ClientError::UnexpectedHttpStatus { status: 400 })?;
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("HTTP/1.1").to_owned();
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or(HttpFmp4ClientError::UnexpectedHttpStatus { status: 400 })?;
    let reason = parts.next().unwrap_or("").to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    Ok(HttpResponseHead {
        version,
        status,
        reason,
        headers,
    })
}

async fn read_stream(stream: &mut TransportStream, buf: &mut [u8]) -> std::io::Result<usize> {
    match stream {
        TransportStream::Plain(s) => s.read(buf).await,
        TransportStream::Tls(s) => s.read(buf).await,
    }
}

async fn write_all_stream(stream: &mut TransportStream, data: &[u8]) -> HttpFmp4ClientResult<()> {
    let res: std::io::Result<()> = async {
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
    }
    .await;
    res.map_err(|e| ClientUtilsError::Io(e).into())
}
