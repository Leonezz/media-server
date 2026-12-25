//! RFC 6455 WebSocket live streaming (`WS-FLV`, `WS-fMP4`) and WebRTC signaling control channel.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Extension,
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use futures::StreamExt;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use server_utils::{
    auth::{AuthCredential, AuthProtocol, RequestMeta, ResourceAction, ResourceIntent, authorize},
    params::decode_segment,
};
use stream_types::{LayerId, LayerSelection};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, oneshot},
    time::timeout,
};
use tokio_util::{bytes::Bytes, sync::CancellationToken};
use webrtc_signaling::{
    MutationDecision, WebRtcPatchPayload, WebRtcPatchSessionRequest, WebRtcPatchSessionResponse,
    WebRtcSelectLayerRequest,
};
use ws_formats::{
    WsAssemblerConfig, WsFrame, WsMessage, WsMessageAssembler, WsOpcode, compute_websocket_accept,
};

use crate::{
    errors::{HttpServerError, HttpServerResult},
    server::{HttpServerContext, UpgradePermitSender},
    sessions::{
        httpflv::session::{HttpFlvSession, HttpFlvSessionConfig},
        httpfmp4::session::HttpFmp4Session,
    },
};

use super::media::{Flv, Fmp4, single_header};

const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const WS_READ_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const WS_MAX_CONTROL_MSG_BYTES: usize = 32 * 1024;

pub(crate) fn is_ws_upgrade_request(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("websocket"))
}

fn validate_ws_handshake(headers: &HeaderMap) -> HttpServerResult<String> {
    let upgrade_ok = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("websocket"));
    let conn_ok = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"));
    if !upgrade_ok || !conn_ok {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let version = single_header(headers, header::SEC_WEBSOCKET_VERSION)?;
    if version != Some("13") {
        return Err(StatusCode::UPGRADE_REQUIRED.into());
    }
    let key = single_header(headers, header::SEC_WEBSOCKET_KEY)?.ok_or(StatusCode::BAD_REQUEST)?;
    compute_websocket_accept(key).map_err(|_| HttpServerError::from(StatusCode::BAD_REQUEST))
}

fn build_switching_response(
    accept: &str,
    session_id: Option<&str>,
) -> HttpServerResult<(Response, oneshot::Receiver<OwnedSemaphorePermit>)> {
    let (permit_tx, permit_rx) = oneshot::channel();
    let mut builder = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::UPGRADE, "websocket")
        .header(header::CONNECTION, "Upgrade")
        .header(header::SEC_WEBSOCKET_ACCEPT, accept)
        .header(header::CACHE_CONTROL, "private, no-store");
    if let Some(id) = session_id {
        builder = builder.header("x-yams-session-id", id);
    }
    let mut resp = builder
        .body(Body::empty())
        .map_err(|_| HttpServerError::from(StatusCode::INTERNAL_SERVER_ERROR))?;
    resp.extensions_mut()
        .insert(UpgradePermitSender(Arc::new(Mutex::new(Some(permit_tx)))));
    Ok((resp, permit_rx))
}

async fn write_ws_frame(
    io: &mut TokioIo<hyper::upgrade::Upgraded>,
    frame: &WsFrame,
) -> std::io::Result<()> {
    let raw = frame
        .encode_to_bytes()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    timeout(WS_WRITE_TIMEOUT, async {
        io.write_all(&raw).await?;
        io.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "websocket write timeout"))?
}

async fn stream_media_over_ws<S, E>(
    on_upgrade: hyper::upgrade::OnUpgrade,
    permit_rx: oneshot::Receiver<OwnedSemaphorePermit>,
    mut stream: S,
    shutdown: Option<CancellationToken>,
    expiry: Option<tokio::time::Instant>,
) where
    S: futures::Stream<Item = Result<Bytes, E>> + Unpin + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let Ok(upgraded) = on_upgrade.await else {
        return;
    };
    let _permit = permit_rx.await.ok();
    let mut io = TokioIo::new(upgraded);
    let mut asm = WsMessageAssembler::new(WsAssemblerConfig {
        require_masked: true,
        max_frame_bytes: 16 * 1024,
        max_message_bytes: 32 * 1024,
        max_fragments: 16,
    });
    let mut read_buf = [0u8; 2048];
    let stop = shutdown.unwrap_or_default();
    let expired = async {
        match expiry {
            Some(t) => tokio::time::sleep_until(t).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(expired);

    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                let _ = write_ws_frame(&mut io, &close_frame(1001, "shutdown")).await;
                break;
            }
            _ = &mut expired => {
                let _ = write_ws_frame(&mut io, &close_frame(1008, "grant expired")).await;
                break;
            }
            read_res = io.read(&mut read_buf) => {
                match read_res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if asm.push_bytes(&read_buf[..n]).is_err() {
                            let _ = write_ws_frame(&mut io, &close_frame(1002, "protocol error")).await;
                            break;
                        }
                        loop {
                            match asm.poll_message() {
                                Ok(Some(WsMessage::Ping(data))) => {
                                    if write_ws_frame(&mut io, &pong_frame(data)).await.is_err() {
                                        return;
                                    }
                                }
                                Ok(Some(WsMessage::Close { code, .. })) => {
                                    let _ = write_ws_frame(&mut io, &close_frame(code.unwrap_or(1000), "")).await;
                                    return;
                                }
                                Ok(Some(_)) => {}
                                Ok(None) => break,
                                Err(_) => {
                                    let _ = write_ws_frame(&mut io, &close_frame(1002, "protocol error")).await;
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            item = stream.next() => {
                match item {
                    Some(Ok(chunk)) if !chunk.is_empty() => {
                        if write_ws_frame(&mut io, &WsFrame::binary(chunk)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => {
                        let _ = write_ws_frame(&mut io, &close_frame(1000, "")).await;
                        break;
                    }
                }
            }
        }
    }
}

pub(crate) async fn serve_flv(
    State(ctx): State<HttpServerContext>,
    shutdown: Option<Extension<CancellationToken>>,
    Flv(request, mode): Flv,
    mut req: Request,
) -> HttpServerResult<Response> {
    let accept = validate_ws_handshake(req.headers())?;
    let expiry = request.grant().expires_at;
    let shutdown = shutdown.map(|Extension(stop)| stop);
    let session = HttpFlvSession::new(
        HttpFlvSessionConfig {
            chunk_size: ctx.httpflv_chunk_size.get(),
            mode,
        },
        ctx.stream_center,
        request,
    )
    .with_observability(&ctx.observability, shutdown.as_ref());
    let session_id = session.session_id().to_owned();
    let mut body = session.into_body_stream().await?;
    body.lifetime.shutdown = shutdown.clone();
    let on_upgrade = hyper::upgrade::on(&mut req);
    let (resp, permit_rx) = build_switching_response(&accept, Some(&session_id))?;
    tokio::spawn(stream_media_over_ws(
        on_upgrade, permit_rx, body, shutdown, expiry,
    ));
    Ok(resp)
}

pub(crate) async fn serve_fmp4(
    State(ctx): State<HttpServerContext>,
    shutdown: Option<Extension<CancellationToken>>,
    Fmp4(request): Fmp4,
    mut req: Request,
) -> HttpServerResult<Response> {
    let accept = validate_ws_handshake(req.headers())?;
    let expiry = request.grant().expires_at;
    let shutdown = shutdown.map(|Extension(stop)| stop);
    let session = HttpFmp4Session::new(ctx.httpfmp4_config, ctx.stream_center, request)
        .with_observability(&ctx.observability, shutdown.as_ref());
    let session_id = session.session_id().to_owned();
    let mut body = session.into_body_stream().await?;
    body.lifetime.shutdown = shutdown.clone();
    let on_upgrade = hyper::upgrade::on(&mut req);
    let (resp, permit_rx) = build_switching_response(&accept, Some(&session_id))?;
    tokio::spawn(stream_media_over_ws(
        on_upgrade, permit_rx, body, shutdown, expiry,
    ));
    Ok(resp)
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WebRtcWsCommand {
    Trickle {
        #[serde(rename = "sdpFrag")]
        sdp_frag: String,
        #[serde(rename = "ifMatch")]
        if_match: Option<String>,
    },
    SelectLayer {
        #[serde(rename = "encodingId")]
        encoding_id: Option<String>,
    },
}

pub(crate) async fn serve_webrtc_ws(
    State(ctx): State<HttpServerContext>,
    shutdown: Option<Extension<CancellationToken>>,
    mut req: Request,
) -> HttpServerResult<Response> {
    let signaling = ctx
        .signaling
        .clone()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let accept = validate_ws_handshake(req.headers())?;
    let path = req
        .uri()
        .path()
        .strip_prefix("/webrtc/v1/resource/")
        .and_then(|s| s.strip_suffix("/ws"))
        .ok_or(StatusCode::NOT_FOUND)?;
    let session_id = decode_segment(path).map_err(|_| StatusCode::BAD_REQUEST)?;
    if session_id.is_empty()
        || !session_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let credential = single_header(req.headers(), header::AUTHORIZATION)?
        .map(AuthCredential::from_authorization_header)
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .unwrap_or_default();
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|a| a.0);
    // Validate initial resource access BEFORE returning 101 Switching Protocols.
    let initial = authorize(
        &ctx.auth,
        RequestMeta::new(AuthProtocol::WebRtcResource, peer, None),
        ResourceIntent {
            session_id: session_id.clone(),
            action: ResourceAction::Patch,
        },
        &credential,
    )
    .await?;
    let initial_expiry = initial.grant().expires_at;
    let shutdown = shutdown.map(|Extension(stop)| stop);
    let on_upgrade = hyper::upgrade::on(&mut req);
    let (resp, permit_rx) = build_switching_response(&accept, Some(&session_id))?;

    tokio::spawn(async move {
        let Ok(upgraded) = on_upgrade.await else {
            return;
        };
        let _permit = permit_rx.await.ok();
        let mut io = TokioIo::new(upgraded);
        let mut asm = WsMessageAssembler::new(WsAssemblerConfig {
            require_masked: true,
            max_frame_bytes: WS_MAX_CONTROL_MSG_BYTES,
            max_message_bytes: WS_MAX_CONTROL_MSG_BYTES,
            max_fragments: 16,
        });
        let mut buf = [0u8; 4096];
        let stop = shutdown.unwrap_or_default();
        let expired = async {
            match initial_expiry {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(expired);
        loop {
            let n = tokio::select! {
                biased;
                _ = stop.cancelled() => {
                    let _ = write_ws_frame(&mut io, &close_frame(1001, "shutdown")).await;
                    break;
                }
                _ = &mut expired => {
                    let _ = write_ws_frame(&mut io, &close_frame(1008, "grant expired")).await;
                    break;
                }
                res = timeout(WS_READ_IDLE_TIMEOUT, io.read(&mut buf)) => match res {
                    Ok(Ok(n)) if n > 0 => n,
                    _ => break,
                }
            };
            if asm.push_bytes(&buf[..n]).is_err() {
                let _ = write_ws_frame(&mut io, &close_frame(1002, "protocol error")).await;
                break;
            }
            loop {
                let msg = match asm.poll_message() {
                    Ok(Some(m)) => m,
                    Ok(None) => break,
                    Err(_) => {
                        let _ = write_ws_frame(&mut io, &close_frame(1002, "protocol error")).await;
                        return;
                    }
                };
                match msg {
                    WsMessage::Ping(d) => {
                        if write_ws_frame(&mut io, &pong_frame(d)).await.is_err() {
                            return;
                        }
                    }
                    WsMessage::Close { code, .. } => {
                        let _ =
                            write_ws_frame(&mut io, &close_frame(code.unwrap_or(1000), "")).await;
                        return;
                    }
                    WsMessage::Text(text) => {
                        let reply_json = handle_webrtc_ws_cmd(
                            &ctx,
                            &signaling,
                            &session_id,
                            peer,
                            &credential,
                            &text,
                        )
                        .await;
                        let frame = text_frame(reply_json);
                        if write_ws_frame(&mut io, &frame).await.is_err() {
                            return;
                        }
                    }
                    WsMessage::Binary(_) | WsMessage::Pong(_) => {}
                }
            }
        }
    });
    Ok(resp)
}

async fn handle_webrtc_ws_cmd(
    ctx: &HttpServerContext,
    signaling: &webrtc_signaling::WebRtcSignaling,
    session_id: &str,
    peer: Option<SocketAddr>,
    credential: &AuthCredential,
    text: &str,
) -> String {
    let Ok(cmd) = serde_json::from_str::<WebRtcWsCommand>(text) else {
        return r#"{"type":"error","code":"invalid_command"}"#.to_owned();
    };
    match cmd {
        WebRtcWsCommand::Trickle { sdp_frag, if_match } => {
            let Ok(authorization) = authorize(
                &ctx.auth,
                RequestMeta::new(AuthProtocol::WebRtcResource, peer, None),
                ResourceIntent {
                    session_id: session_id.to_owned(),
                    action: ResourceAction::Patch,
                },
                credential,
            )
            .await
            else {
                return r#"{"type":"error","code":"forbidden"}"#.to_owned();
            };
            match signaling
                .patch(WebRtcPatchSessionRequest {
                    authorization,
                    decision: MutationDecision::default(),
                    if_match,
                    payload: WebRtcPatchPayload::TrickleIceSdpFrag(sdp_frag),
                })
                .await
            {
                Ok(WebRtcPatchSessionResponse::NoContent) => r#"{"type":"ack"}"#.to_owned(),
                Ok(WebRtcPatchSessionResponse::IceRestart { sdpfrag, new_etag }) => {
                    serde_json::json!({
                        "type": "ice_restart",
                        "sdpFrag": sdpfrag,
                        "etag": new_etag,
                    })
                    .to_string()
                }
                Err(_) => r#"{"type":"error","code":"patch_failed"}"#.to_owned(),
            }
        }
        WebRtcWsCommand::SelectLayer { encoding_id } => {
            let (action, layer) = match encoding_id {
                Some(id) => {
                    let Ok(lid) = LayerId::new(id) else {
                        return r#"{"type":"error","code":"invalid_layer"}"#.to_owned();
                    };
                    (ResourceAction::SelectLayer, LayerSelection::Fixed(lid))
                }
                None => (ResourceAction::ResetLayer, LayerSelection::Auto),
            };
            let Ok(authorization) = authorize(
                &ctx.auth,
                RequestMeta::new(AuthProtocol::WebRtcResource, peer, None),
                ResourceIntent {
                    session_id: session_id.to_owned(),
                    action,
                },
                credential,
            )
            .await
            else {
                return r#"{"type":"error","code":"forbidden"}"#.to_owned();
            };
            match signaling
                .select_layer(WebRtcSelectLayerRequest {
                    authorization,
                    decision: MutationDecision::default(),
                    layer,
                })
                .await
            {
                Ok(res) => serde_json::json!({
                    "type": "layer",
                    "activeLayer": res.active_layer,
                    "targetLayer": res.target_layer,
                    "availableLayers": res.available_layers,
                    "switchCount": res.switch_count,
                })
                .to_string(),
                Err(_) => r#"{"type":"error","code":"layer_failed"}"#.to_owned(),
            }
        }
    }
}

fn close_frame(code: u16, reason: &str) -> WsFrame {
    WsFrame::close(code, reason)
        .unwrap_or_else(|_| WsFrame::new(true, WsOpcode::Close, Bytes::new(), None).unwrap())
}

fn pong_frame(payload: Bytes) -> WsFrame {
    WsFrame::new(true, WsOpcode::Pong, payload, None)
        .unwrap_or_else(|_| WsFrame::new(true, WsOpcode::Pong, Bytes::new(), None).unwrap())
}

fn text_frame(text: String) -> WsFrame {
    WsFrame::new(true, WsOpcode::Text, Bytes::from(text), None).expect("unmasked server text frame")
}
