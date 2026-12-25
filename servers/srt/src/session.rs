//! Per-session async driver owning `SrtSessionEngine`, `MpegTs` mux/demux, and RAII `StreamCenter` guards.

use std::{net::SocketAddr, sync::Arc, time::Instant};

use bytes::{Bytes, BytesMut};
use mpegts_adapter::{MpegTsDemuxConfig, MpegTsMuxConfig, MpegTsMuxer, MpegTsStreamDemuxEngine};
use observability::ObservabilityHub;
use server_utils::auth::{Grant, PlayIntent, PublishIntent};
use srt_formats::SrtPacket;
use srt_proto::{SRT_MAX_LIVE_PAYLOAD, SrtAction, SrtSessionEngine, SrtState};
use stream_center::{
    events::{PublishRequest, SubscribeRequest},
    stream_center::StreamCenterHandle,
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::EndpointInfo;
use tokio::{net::UdpSocket, sync::mpsc};
use tokio_util::sync::CancellationToken;
use wire_codec::{ByteWriter, WireEncode};

use crate::obs::SrtSessionObs;

pub(crate) enum SessionMode {
    Publish { intent: PublishIntent, grant: Grant },
    Play { intent: PlayIntent, grant: Grant },
}

pub(crate) async fn send_srt_packet(
    socket: &UdpSocket,
    peer: SocketAddr,
    pkt: &SrtPacket,
) -> std::io::Result<()> {
    let mut buf = BytesMut::with_capacity(1400);
    pkt.encode(&mut ByteWriter::new(&mut buf))
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let _ = socket.send_to(&buf, peer).await?;
    Ok(())
}

async fn exec_actions(
    socket: &UdpSocket,
    peer: SocketAddr,
    actions: Vec<SrtAction>,
    obs: &SrtSessionObs,
    deliveries: &mut Vec<Bytes>,
) -> bool {
    let mut closed = false;
    for action in actions {
        match action {
            SrtAction::SendPacket(pkt) => {
                let is_rexmit = matches!(pkt, SrtPacket::Data(ref d) if d.header.retransmitted);
                if let Err(err) = send_srt_packet(socket, peer, &pkt).await {
                    tracing::debug!(operation = "srt.send", kind = ?err.kind(), "UDP send failed");
                    closed = true;
                } else {
                    obs.record_tx(is_rexmit);
                }
            }
            SrtAction::DeliverPayload(bytes) => {
                deliveries.push(bytes);
            }
            SrtAction::Established(_) => {}
            SrtAction::Closed(_) => {
                closed = true;
            }
        }
    }
    closed
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_session(
    socket: Arc<UdpSocket>,
    peer_addr: SocketAddr,
    session_id: String,
    mut engine: SrtSessionEngine,
    initial_actions: Vec<SrtAction>,
    mut rx: mpsc::Receiver<(Instant, SrtPacket)>,
    center: StreamCenterHandle,
    obs_hub: Option<ObservabilityHub>,
    mode: SessionMode,
    cancel: CancellationToken,
) {
    let (role, stream_key) = match &mode {
        SessionMode::Publish { intent, .. } => ("publish", intent.stream.to_string()),
        SessionMode::Play { intent, .. } => ("play", intent.stream.to_string()),
    };
    let obs = SrtSessionObs::register(
        obs_hub.as_ref(),
        &session_id,
        peer_addr,
        role,
        &stream_key,
        engine.is_encrypted(),
        engine.negotiated_latency_ms(),
    );

    let mut deliveries = Vec::new();
    if exec_actions(&socket, peer_addr, initial_actions, &obs, &mut deliveries).await {
        return;
    }

    match mode {
        SessionMode::Publish { intent, grant } => {
            let mut req = PublishRequest::new(PublishProtocol::SRT, intent.stream);
            req.endpoint = EndpointInfo::new(Some(session_id.clone()), Some(peer_addr));
            let publication = match center.publish(req).await {
                Ok(p) => p,
                Err(err) => {
                    tracing::warn!(
                        operation = "srt.publish_register",
                        session_id,
                        code = err.reason().code(),
                        "failed to register SRT publication"
                    );
                    let acts = engine.close(Instant::now());
                    let _ = exec_actions(&socket, peer_addr, acts, &obs, &mut deliveries).await;
                    return;
                }
            };

            let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
            let mut frames = Vec::new();
            let mut closed = false;
            while !closed {
                let deadline = tokio::time::Instant::from_std(engine.next_deadline(Instant::now()));
                tokio::select! {
                    _ = cancel.cancelled() => {
                        closed = true;
                    }
                    _ = grant.expired() => {
                        tracing::info!(operation = "srt.grant_expired", session_id, "SRT publish grant expired");
                        closed = true;
                    }
                    msg = rx.recv() => {
                        let Some((now, pkt)) = msg else { break; };
                        obs.record_rx();
                        match engine.on_packet(pkt, now) {
                            Ok(acts) => {
                                if exec_actions(&socket, peer_addr, acts, &obs, &mut deliveries).await {
                                    closed = true;
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    operation = "srt.on_packet",
                                    session_id,
                                    error = ?err,
                                    "SRT publish packet error"
                                );
                                closed = true;
                            }
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        let now = Instant::now();
                        match engine.poll(now) {
                            Ok(acts) => {
                                if exec_actions(&socket, peer_addr, acts, &obs, &mut deliveries).await {
                                    closed = true;
                                }
                            }
                            Err(_) => {
                                closed = true;
                            }
                        }
                    }
                }
                obs.record_dropped_too_late(engine.dropped_too_late());
                for chunk in deliveries.drain(..) {
                    if let Err(err) = demux.push_bytes(&chunk, &mut frames) {
                        tracing::warn!(
                            operation = "srt.ts_demux",
                            session_id,
                            error = ?err,
                            "MPEG-TS demux error in SRT publish session"
                        );
                        closed = true;
                        break;
                    }
                    for frame in frames.drain(..) {
                        if let Err(err) = publication.try_send(frame)
                            && matches!(err, stream_center::events::PublishError::Closed(_))
                        {
                            closed = true;
                            break;
                        }
                    }
                }
            }
            if engine.state() != SrtState::Closed {
                let acts = engine.close(Instant::now());
                let _ = exec_actions(&socket, peer_addr, acts, &obs, &mut deliveries).await;
            }
            if let Err(err) = publication.close().await {
                tracing::debug!(operation = "srt.publication_close", session_id, error = ?err);
            }
        }
        SessionMode::Play { intent, grant } => {
            let mut req =
                SubscribeRequest::current(PlayProtocol::SRT, intent.stream, intent.options);
            req.endpoint = EndpointInfo::new(Some(session_id.clone()), Some(peer_addr));
            let mut sub = match center.subscribe(req).await {
                Ok(s) => s,
                Err(err) => {
                    tracing::warn!(
                        operation = "srt.subscribe",
                        session_id,
                        code = err.reason().code(),
                        "failed to subscribe for SRT playback"
                    );
                    let acts = engine.close(Instant::now());
                    let _ = exec_actions(&socket, peer_addr, acts, &obs, &mut deliveries).await;
                    return;
                }
            };

            let mut muxer = match MpegTsMuxer::new(MpegTsMuxConfig::default()) {
                Ok(m) => m,
                Err(err) => {
                    tracing::error!(operation = "srt.mux_init", session_id, error = ?err);
                    let _ = sub.close().await;
                    return;
                }
            };
            let mut ts_buf = BytesMut::new();
            let mut closed = false;
            while !closed {
                let deadline = tokio::time::Instant::from_std(engine.next_deadline(Instant::now()));
                tokio::select! {
                    _ = cancel.cancelled() => {
                        closed = true;
                    }
                    _ = grant.expired() => {
                        tracing::info!(operation = "srt.grant_expired", session_id, "SRT play grant expired");
                        closed = true;
                    }
                    msg = rx.recv() => {
                        let Some((now, pkt)) = msg else { break; };
                        obs.record_rx();
                        match engine.on_packet(pkt, now) {
                            Ok(acts) => {
                                if exec_actions(&socket, peer_addr, acts, &obs, &mut deliveries).await {
                                    closed = true;
                                }
                            }
                            Err(_) => closed = true,
                        }
                        deliveries.clear();
                    }
                    frame_res = sub.recv() => {
                        match frame_res {
                            Ok(Some(frame)) => {
                                if let Err(err) = muxer.push_frame(&frame, &mut ts_buf) {
                                    tracing::debug!(operation = "srt.ts_mux", session_id, error = ?err);
                                    continue;
                                }
                                let now = Instant::now();
                                while !ts_buf.is_empty() {
                                    let take = ts_buf.len().min(SRT_MAX_LIVE_PAYLOAD);
                                    let chunk = ts_buf.split_to(take).freeze();
                                    match engine.send_payload(chunk, now) {
                                        Ok(acts) => {
                                            if exec_actions(&socket, peer_addr, acts, &obs, &mut deliveries).await {
                                                closed = true;
                                                break;
                                            }
                                        }
                                        Err(srt_proto::SrtProtoError::BufferFull { .. }) => {
                                            // Drop excess packet cleanly rather than stalling the source.
                                            crate::obs::record_queue_drop();
                                            break;
                                        }
                                        Err(_) => {
                                            closed = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            Ok(None) => closed = true,
                            Err(_) => closed = true,
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        match engine.poll(Instant::now()) {
                            Ok(acts) => {
                                if exec_actions(&socket, peer_addr, acts, &obs, &mut deliveries).await {
                                    closed = true;
                                }
                            }
                            Err(_) => closed = true,
                        }
                    }
                }
            }
            if engine.state() != SrtState::Closed {
                let acts = engine.close(Instant::now());
                let _ = exec_actions(&socket, peer_addr, acts, &obs, &mut deliveries).await;
            }
            if let Err(err) = sub.close().await {
                tracing::debug!(operation = "srt.subscription_close", session_id, error = ?err);
            }
        }
    }
}
