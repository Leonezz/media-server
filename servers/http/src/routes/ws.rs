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
    auth::{
        AuthCredential, AuthError, AuthProtocol, AuthorizedRequest, RequestMeta, ResourceAction,
        ResourceIntent, authorize,
    },
    params::decode_segment,
};
use stream_types::{LayerId, LayerSelection};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, oneshot},
    time::{Instant, timeout},
};
use tokio_util::{bytes::Bytes, sync::CancellationToken};
use webrtc_signaling::{
    MutationDecision, WebRtcPatchPayload, WebRtcPatchSessionRequest, WebRtcPatchSessionResponse,
    WebRtcSelectLayerRequest, WebRtcSignalingError,
};
use ws_formats::{
    WsAssemblerConfig, WsFrame, WsMessage, WsMessageAssembler, WsOpcode, compute_websocket_accept,
};
use yams_diagnostics::DiagnosticReport;

use crate::{
    errors::{HttpServerError, HttpServerResult},
    server::{ControlPermits, HttpServerContext, UpgradePermitSender, WsTasks},
    sessions::{
        httpflv::session::{HttpFlvSession, HttpFlvSessionConfig},
        httpfmp4::session::HttpFmp4Session,
    },
};

use super::media::{Flv, Fmp4, single_header};

const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const WS_PING_INTERVAL: Duration = Duration::from_secs(15);
const WS_READ_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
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

fn spawn_ws_task<F>(tasks: Option<&WsTasks>, fut: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    if let Some(registry) = tasks {
        registry.spawn(fut);
    } else {
        tokio::spawn(fut);
    }
}

async fn write_ws_frame(
    io: &mut TokioIo<hyper::upgrade::Upgraded>,
    frame: &WsFrame,
) -> std::io::Result<()> {
    let raw = frame
        .encode_to_bytes()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    timeout(WS_WRITE_TIMEOUT, async {
        io.write_all(&raw).await?;
        io.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "websocket write timeout"))?
}

async fn stream_media_over_ws<S, E>(
    operation: &'static str,
    on_upgrade: hyper::upgrade::OnUpgrade,
    permit_rx: oneshot::Receiver<OwnedSemaphorePermit>,
    mut stream: S,
    shutdown: Option<CancellationToken>,
    expiry: Option<Instant>,
) where
    S: futures::Stream<Item = Result<Bytes, E>> + Unpin + Send + 'static,
    E: std::error::Error + Send + 'static,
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
    let mut ping_at = Instant::now() + WS_PING_INTERVAL;
    let mut idle_deadline = Instant::now() + WS_READ_IDLE_TIMEOUT;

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
            _ = tokio::time::sleep_until(idle_deadline) => {
                let _ = write_ws_frame(&mut io, &close_frame(1001, "idle timeout")).await;
                break;
            }
            _ = tokio::time::sleep_until(ping_at) => {
                if write_ws_frame(&mut io, &ping_frame()).await.is_err() {
                    break;
                }
                ping_at = Instant::now() + WS_PING_INTERVAL;
            }
            read_res = io.read(&mut read_buf) => {
                match read_res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        idle_deadline = Instant::now() + WS_READ_IDLE_TIMEOUT;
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
                    Some(Err(err)) => {
                        if tracing::enabled!(tracing::Level::WARN) {
                            let report = DiagnosticReport::capture(&err);
                            tracing::warn!(
                                operation = "http.ws.media",
                                stream_kind = operation,
                                code = report.code(),
                                truncated = report.truncated(),
                                error = %report,
                                "WebSocket media stream failed"
                            );
                        }
                        let _ = write_ws_frame(&mut io, &close_frame(1011, "stream error")).await;
                        break;
                    }
                    None => {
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
    ws_tasks: Option<Extension<WsTasks>>,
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
    .with_playback(ctx.playback)
    .with_observability(&ctx.observability, shutdown.as_ref());
    let session_id = session.session_id().to_owned();
    let mut body = session.into_body_stream().await?;
    body.lifetime.shutdown = shutdown.clone();
    let on_upgrade = hyper::upgrade::on(&mut req);
    let (resp, permit_rx) = build_switching_response(&accept, Some(&session_id))?;
    spawn_ws_task(
        ws_tasks.as_ref().map(|Extension(t)| t),
        stream_media_over_ws("http.ws.flv", on_upgrade, permit_rx, body, shutdown, expiry),
    );
    Ok(resp)
}

pub(crate) async fn serve_fmp4(
    State(ctx): State<HttpServerContext>,
    shutdown: Option<Extension<CancellationToken>>,
    ws_tasks: Option<Extension<WsTasks>>,
    Fmp4(request): Fmp4,
    mut req: Request,
) -> HttpServerResult<Response> {
    let accept = validate_ws_handshake(req.headers())?;
    let expiry = request.grant().expires_at;
    let shutdown = shutdown.map(|Extension(stop)| stop);
    let session = HttpFmp4Session::new(ctx.httpfmp4_config, ctx.stream_center, request)
        .with_playback(ctx.playback)
        .with_observability(&ctx.observability, shutdown.as_ref());
    let session_id = session.session_id().to_owned();
    let mut body = session.into_body_stream().await?;
    body.lifetime.shutdown = shutdown.clone();
    let on_upgrade = hyper::upgrade::on(&mut req);
    let (resp, permit_rx) = build_switching_response(&accept, Some(&session_id))?;
    spawn_ws_task(
        ws_tasks.as_ref().map(|Extension(t)| t),
        stream_media_over_ws(
            "http.ws.fmp4",
            on_upgrade,
            permit_rx,
            body,
            shutdown,
            expiry,
        ),
    );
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
    control_permits: Option<Extension<ControlPermits>>,
    ws_tasks: Option<Extension<WsTasks>>,
    mut req: Request,
) -> HttpServerResult<Response> {
    if req.uri().query().is_some() {
        return Err(StatusCode::BAD_REQUEST.into());
    }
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
    // The verified authorization retains the identity/policy/expiry without keeping raw credentials.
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
    drop(credential);
    let initial_expiry = initial.grant().expires_at;
    let shutdown = shutdown.map(|Extension(stop)| stop);
    let control_permits = control_permits.map(|Extension(p)| p);
    let on_upgrade = hyper::upgrade::on(&mut req);
    let (resp, permit_rx) = build_switching_response(&accept, Some(&session_id))?;

    spawn_ws_task(ws_tasks.as_ref().map(|Extension(t)| t), async move {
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
                            &signaling,
                            &initial,
                            control_permits.as_ref(),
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

fn auth_error_json(err: &AuthError) -> String {
    let (status, code) = match err {
        AuthError::Unauthorized { .. } => (401u16, "unauthorized"),
        AuthError::Forbidden { .. } => (403, "forbidden"),
        AuthError::Unavailable { .. } => (503, "unavailable"),
    };
    serde_json::json!({ "type": "error", "status": status, "code": code }).to_string()
}

fn signaling_error_json(err: &WebRtcSignalingError) -> String {
    let (status, code) = match err {
        WebRtcSignalingError::Forbidden => (403u16, "forbidden"),
        WebRtcSignalingError::BadRequest(_) | WebRtcSignalingError::InvalidDescription(_) => {
            (400, "bad_request")
        }
        WebRtcSignalingError::NotFound(_) => (404, "not_found"),
        WebRtcSignalingError::Conflict(_) => (409, "conflict"),
        WebRtcSignalingError::PreconditionFailed(_) => (412, "precondition_failed"),
        WebRtcSignalingError::PreconditionRequired(_) => (428, "precondition_required"),
        WebRtcSignalingError::Unavailable | WebRtcSignalingError::SourceUnavailable(_) => {
            (503, "unavailable")
        }
        WebRtcSignalingError::OutcomeUnknown => (503, "outcome_unknown"),
        WebRtcSignalingError::Internal(_) => (500, "internal_error"),
    };
    serde_json::json!({ "type": "error", "status": status, "code": code }).to_string()
}

async fn handle_webrtc_ws_cmd(
    signaling: &webrtc_signaling::WebRtcSignaling,
    initial: &AuthorizedRequest<ResourceIntent>,
    control_permits: Option<&ControlPermits>,
    text: &str,
) -> String {
    let Ok(cmd) = serde_json::from_str::<WebRtcWsCommand>(text) else {
        return r#"{"type":"error","status":400,"code":"invalid_command"}"#.to_owned();
    };
    // Acquire global control concurrency only for the duration of this single command.
    let _cmd_permit = if let Some(permits) = control_permits {
        match permits.0.try_acquire() {
            Ok(permit) => Some(permit),
            Err(_) => {
                return r#"{"type":"error","status":429,"code":"too_many_requests"}"#.to_owned();
            }
        }
    } else {
        None
    };
    match cmd {
        WebRtcWsCommand::Trickle { sdp_frag, if_match } => {
            let authorization = match initial.reauthorize(ResourceAction::Patch) {
                Ok(auth) => auth,
                Err(err) => return auth_error_json(&err),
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
                Err(err) => signaling_error_json(&err),
            }
        }
        WebRtcWsCommand::SelectLayer { encoding_id } => {
            let (action, layer) = match encoding_id {
                Some(id) => {
                    let Ok(lid) = LayerId::new(id) else {
                        return r#"{"type":"error","status":400,"code":"invalid_layer"}"#
                            .to_owned();
                    };
                    (ResourceAction::SelectLayer, LayerSelection::Fixed(lid))
                }
                None => (ResourceAction::ResetLayer, LayerSelection::Auto),
            };
            let authorization = match initial.reauthorize(action) {
                Ok(auth) => auth,
                Err(err) => return auth_error_json(&err),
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
                Err(err) => signaling_error_json(&err),
            }
        }
    }
}

fn close_frame(code: u16, reason: &str) -> WsFrame {
    WsFrame::close(code, reason)
        .unwrap_or_else(|_| WsFrame::new(true, WsOpcode::Close, Bytes::new(), None).unwrap())
}

fn ping_frame() -> WsFrame {
    WsFrame::ping(Bytes::new()).expect("valid ping frame")
}

fn pong_frame(payload: Bytes) -> WsFrame {
    WsFrame::new(true, WsOpcode::Pong, payload, None)
        .unwrap_or_else(|_| WsFrame::new(true, WsOpcode::Pong, Bytes::new(), None).unwrap())
}

fn text_frame(text: String) -> WsFrame {
    WsFrame::new(true, WsOpcode::Text, Bytes::from(text), None).expect("unmasked server text frame")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webrtc_ws_error_json_preserves_distinct_status_codes() {
        let v: serde_json::Value =
            serde_json::from_str(&auth_error_json(&AuthError::unauthorized("nope"))).unwrap();
        assert_eq!(v["status"], 401);
        assert_eq!(v["code"], "unauthorized");

        let v: serde_json::Value =
            serde_json::from_str(&auth_error_json(&AuthError::forbidden("nope"))).unwrap();
        assert_eq!(v["status"], 403);

        let v: serde_json::Value =
            serde_json::from_str(&auth_error_json(&AuthError::unavailable())).unwrap();
        assert_eq!(v["status"], 503);

        for (err, status, code) in [
            (WebRtcSignalingError::NotFound("s".into()), 404, "not_found"),
            (
                WebRtcSignalingError::PreconditionFailed("e".into()),
                412,
                "precondition_failed",
            ),
            (
                WebRtcSignalingError::PreconditionRequired("e".into()),
                428,
                "precondition_required",
            ),
            (WebRtcSignalingError::Unavailable, 503, "unavailable"),
        ] {
            let v: serde_json::Value = serde_json::from_str(&signaling_error_json(&err)).unwrap();
            assert_eq!(v["status"], status);
            assert_eq!(v["code"], code);
        }
    }
}
