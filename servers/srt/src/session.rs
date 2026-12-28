//! Per-session async driver owning `SrtSessionEngine`, `MpegTs` mux/demux, and RAII `StreamCenter` guards.

use std::{net::SocketAddr, sync::Arc, time::Instant};

use bytes::{Bytes, BytesMut};
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsDemuxConfig, MpegTsMuxer, MpegTsStreamDemuxEngine};
use observability::ObservabilityHub;
use server_utils::{auth::Grant, playback::LiveSubscription};
use srt_formats::SrtPacket;
use srt_proto::{
    SRT_MAX_LIVE_PAYLOAD, SrtAction, SrtDelivery, SrtProtoError, SrtSessionEngine, SrtState,
};
use stream_center::events::Publication;
use tokio::{net::UdpSocket, sync::mpsc};
use tokio_util::sync::CancellationToken;
use wire_codec::{ByteWriter, WireEncode};
use yams_diagnostics::{Diagnostic, DiagnosticReport, FailureCount};

use crate::obs::{SrtSessionObs, record_queue_drop};

pub(crate) enum PreparedMediaResource {
    Publish {
        publication: Publication,
        grant: Grant,
    },
    Play {
        subscription: Box<LiveSubscription>,
        muxer: Box<MpegTsMuxer>,
        grant: Grant,
    },
}

impl PreparedMediaResource {
    pub(crate) async fn close(self, session_id: &str) {
        match self {
            Self::Publish { publication, .. } => {
                if let Err(err) = publication.close().await
                    && tracing::enabled!(tracing::Level::DEBUG)
                {
                    let report = DiagnosticReport::capture(&err)
                        .with_fallback(err.diagnostic_or("srt.publication_close"));
                    tracing::debug!(
                        operation = "srt.publication_close",
                        session_id,
                        code = report.code(),
                        truncated = report.truncated(),
                        error = %report,
                        "SRT publication close failed"
                    );
                }
            }
            Self::Play { subscription, .. } => {
                if let Err(err) = subscription.close().await
                    && tracing::enabled!(tracing::Level::DEBUG)
                {
                    let report = DiagnosticReport::capture(&err)
                        .with_fallback(err.diagnostic_or("srt.subscription_close"));
                    tracing::debug!(
                        operation = "srt.subscription_close",
                        session_id,
                        code = report.code(),
                        truncated = report.truncated(),
                        error = %report,
                        "SRT subscription close failed"
                    );
                }
            }
        }
    }
}

pub(crate) async fn send_srt_packet(
    socket: &UdpSocket,
    peer: SocketAddr,
    pkt: &SrtPacket,
) -> std::io::Result<()> {
    let buf = encode_srt_packet(pkt)?;
    socket.send_to(&buf, peer).await?;
    Ok(())
}

pub(crate) fn encode_srt_packet(pkt: &SrtPacket) -> std::io::Result<Bytes> {
    let mut buf = BytesMut::with_capacity(1400);
    pkt.encode(&mut ByteWriter::new(&mut buf))
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(buf.freeze())
}

enum PublishInput {
    Payload(SrtDelivery),
    Shutdown,
}

async fn exec_actions(
    socket: &UdpSocket,
    peer: SocketAddr,
    actions: Vec<SrtAction>,
    obs: &SrtSessionObs,
    deliveries: &mut Vec<PublishInput>,
    send_failures: &mut FailureCount,
) -> bool {
    let mut closed = false;
    for action in actions {
        match action {
            SrtAction::SendPacket(pkt) => {
                let is_rexmit = matches!(pkt, SrtPacket::Data(ref d) if d.header.retransmitted);
                if let Err(err) = send_srt_packet(socket, peer, &pkt).await {
                    if let Some(count) = send_failures.record_at(Instant::now()) {
                        tracing::debug!(
                            operation = "srt.send",
                            count,
                            kind = ?err.kind(),
                            "UDP send failed"
                        );
                    }
                    closed = true;
                } else {
                    obs.record_tx(is_rexmit);
                }
            }
            SrtAction::DeliverPayload(item) => {
                deliveries.push(PublishInput::Payload(item));
            }
            SrtAction::Established(_) => {}
            SrtAction::Closed(reason) => {
                if reason.is_none() {
                    deliveries.push(PublishInput::Shutdown);
                }
                closed = true;
            }
        }
    }
    closed
}

/// Handle a per-packet error on an established UDP session without tearing down the session
/// on single malformed, unauthenticated, or bad-MAC packets.
fn is_recoverable_packet_error(err: &SrtProtoError) -> bool {
    matches!(
        err,
        SrtProtoError::Unsecure
            | SrtProtoError::BadSecret
            | SrtProtoError::Crypto(_)
            | SrtProtoError::Format(_)
            | SrtProtoError::Wire(_)
            | SrtProtoError::InvalidHandshake(_)
            | SrtProtoError::BufferFull { .. }
            | SrtProtoError::PayloadTooLarge { .. }
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_session(
    socket: Arc<UdpSocket>,
    peer_addr: SocketAddr,
    session_id: String,
    stream_key: String,
    mut engine: SrtSessionEngine,
    initial_actions: Vec<SrtAction>,
    mut rx: mpsc::Receiver<(Instant, SrtPacket)>,
    obs_hub: Option<ObservabilityHub>,
    resource: PreparedMediaResource,
    cancel: CancellationToken,
) {
    let (role, publication_id) = match &resource {
        PreparedMediaResource::Publish { publication, .. } => ("publish", publication.id()),
        PreparedMediaResource::Play { subscription, .. } => ("play", subscription.publication().id),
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
    obs.bind_publication(publication_id);

    let mut deliveries = Vec::new();
    let mut send_failures = FailureCount::default();
    let mut packet_failures = FailureCount::default();
    let mut mux_failures = FailureCount::default();

    if exec_actions(
        &socket,
        peer_addr,
        initial_actions,
        &obs,
        &mut deliveries,
        &mut send_failures,
    )
    .await
    {
        resource.close(&session_id).await;
        obs.close("initial_actions_failed");
        return;
    }

    let mut close_reason = "ended";
    match resource {
        PreparedMediaResource::Publish { publication, grant } => {
            let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
            let mut frames = Vec::new();
            let mut closed = false;
            let mut ingress = server_utils::ingress::LiveIngress::new(
                &publication,
                &cancel,
                grant.expires_at,
                &session_id,
            );
            'ingest: while !closed {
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
                                if exec_actions(&socket, peer_addr, acts, &obs, &mut deliveries, &mut send_failures).await {
                                    closed = true;
                                }
                            }
                            Err(err) if is_recoverable_packet_error(&err) => {
                                if let Some(count) = packet_failures.record_at(Instant::now())
                                    && tracing::enabled!(tracing::Level::WARN)
                                {
                                    let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("srt.on_packet"));
                                    tracing::warn!(
                                        operation = "srt.on_packet",
                                        session_id,
                                        count,
                                        code = report.code(),
                                        truncated = report.truncated(),
                                        error = %report,
                                        "dropped invalid SRT publish packet"
                                    );
                                }
                            }
                            Err(err) => {
                                if tracing::enabled!(tracing::Level::WARN) {
                                    let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("srt.on_packet"));
                                    tracing::warn!(
                                        operation = "srt.on_packet",
                                        session_id,
                                        code = report.code(),
                                        truncated = report.truncated(),
                                        error = %report,
                                        "fatal SRT publish protocol error"
                                    );
                                }
                                closed = true;
                            }
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        let now = Instant::now();
                        match engine.poll(now) {
                            Ok(acts) => {
                                if exec_actions(&socket, peer_addr, acts, &obs, &mut deliveries, &mut send_failures).await {
                                    closed = true;
                                }
                            }
                            Err(err) => {
                                if !matches!(err, SrtProtoError::Timeout)
                                    && tracing::enabled!(tracing::Level::WARN)
                                {
                                    let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("srt.poll"));
                                    tracing::warn!(
                                        operation = "srt.poll",
                                        session_id,
                                        code = report.code(),
                                        truncated = report.truncated(),
                                        error = %report,
                                        "SRT publish timer error"
                                    );
                                }
                                closed = true;
                            }
                        }
                    }
                }
                obs.record_dropped_too_late(engine.dropped_too_late());
                // Only peer SHUTDOWN can certify the final unbounded PES. A
                // cancellation, timeout or missing tail never enters this path.
                for chunk in deliveries.drain(..) {
                    let decoded = match chunk {
                        PublishInput::Payload(item) => {
                            let prefix = if item.skipped_before != 0 {
                                demux.notify_discontinuity(&mut frames)
                            } else {
                                Ok(())
                            };
                            prefix.and_then(|()| demux.push_bytes(&item.payload, &mut frames))
                        }
                        PublishInput::Shutdown if engine.has_receive_gap() => break,
                        PublishInput::Shutdown => demux.finish_eof(&mut frames),
                    };
                    for frame in frames.drain(..) {
                        if ingress.send(frame, engine.idle_deadline()).await.is_break() {
                            break 'ingest;
                        }
                    }
                    if let Err(err) = decoded {
                        if tracing::enabled!(tracing::Level::WARN) {
                            let report = DiagnosticReport::capture(&err)
                                .with_fallback(err.diagnostic_or("srt.ts_demux"));
                            tracing::warn!(
                                operation = "srt.ts_demux",
                                session_id,
                                code = report.code(),
                                truncated = report.truncated(),
                                error = %report,
                                "MPEG-TS demux error in SRT publish session"
                            );
                        }
                        closed = true;
                        break;
                    }
                }
            }
            if engine.state() != SrtState::Closed {
                let acts = engine.close(Instant::now());
                let _ = exec_actions(
                    &socket,
                    peer_addr,
                    acts,
                    &obs,
                    &mut deliveries,
                    &mut send_failures,
                )
                .await;
            }
            if let Err(err) = publication.close().await
                && tracing::enabled!(tracing::Level::DEBUG)
            {
                let report = DiagnosticReport::capture(&err)
                    .with_fallback(err.diagnostic_or("srt.publication_close"));
                tracing::debug!(
                    operation = "srt.publication_close",
                    session_id,
                    code = report.code(),
                    truncated = report.truncated(),
                    error = %report,
                    "SRT publication close failed"
                );
            }
        }
        PreparedMediaResource::Play {
            mut subscription,
            mut muxer,
            grant,
        } => {
            let mut frame_ts_buf = BytesMut::with_capacity(4096);
            let mut dropping_until_keyframe = false;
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
                                if exec_actions(&socket, peer_addr, acts, &obs, &mut deliveries, &mut send_failures).await {
                                    closed = true;
                                }
                            }
                            Err(err) if is_recoverable_packet_error(&err) => {
                                if let Some(count) = packet_failures.record_at(Instant::now())
                                    && tracing::enabled!(tracing::Level::WARN)
                                {
                                    let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("srt.on_packet"));
                                    tracing::warn!(
                                        operation = "srt.on_packet",
                                        session_id,
                                        count,
                                        code = report.code(),
                                        truncated = report.truncated(),
                                        error = %report,
                                        "dropped invalid SRT play packet"
                                    );
                                }
                            }
                            Err(err) => {
                                if tracing::enabled!(tracing::Level::WARN) {
                                    let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("srt.on_packet"));
                                    tracing::warn!(
                                        operation = "srt.on_packet",
                                        session_id,
                                        code = report.code(),
                                        truncated = report.truncated(),
                                        error = %report,
                                        "fatal SRT play protocol error"
                                    );
                                }
                                closed = true;
                            }
                        }
                        deliveries.clear();
                    }
                    frame_res = subscription.recv() => {
                        match frame_res {
                            Ok(Some(frame)) => {
                                let is_video_key = frame.is_video_key_frame();
                                let is_video_non_key = frame.is_video() && !frame.is_sequence_header() && !is_video_key;
                                if dropping_until_keyframe && is_video_non_key {
                                    record_queue_drop();
                                    continue;
                                }
                                if dropping_until_keyframe && is_video_key {
                                    // Emit PAT/PMT ahead of recovery IDR.
                                    muxer.mark_segment_boundary();
                                }
                                frame_ts_buf.clear();
                                if let Err(err) = muxer.push_frame(&frame, &mut frame_ts_buf) {
                                    let sample = mux_failures.record_at(Instant::now());
                                    let terminal = muxer.video_rejection(&frame, &err).is_some();
                                    observability::counter!(
                                        "yams_mpegts_mux_failures_total", "protocol" => "srt",
                                        "outcome" => if terminal { "closed" } else { "skipped" }
                                    ).increment(1);
                                    if terminal {
                                        if tracing::enabled!(tracing::Level::WARN) {
                                            let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("srt.ts_mux"));
                                            tracing::warn!(operation = "srt.ts_mux", session_id, count = mux_failures.total(), code = report.code(), error = %report, "cannot deliver the selected MPEG-TS video track");
                                        }
                                        close_reason = "mux_failed";
                                        break;
                                    }
                                    if let Some(count) = sample
                                        && tracing::enabled!(tracing::Level::DEBUG)
                                    {
                                        let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("srt.ts_mux"));
                                        tracing::debug!(
                                            operation = "srt.ts_mux",
                                            session_id,
                                            count,
                                            code = report.code(),
                                            truncated = report.truncated(),
                                            error = %report,
                                            "failed to mux frame for SRT playback"
                                        );
                                    }
                                    continue;
                                }
                                if frame_ts_buf.is_empty() {
                                    continue;
                                }
                                let chunks_needed = frame_ts_buf.len().div_ceil(SRT_MAX_LIVE_PAYLOAD);
                                if engine.send_buffer_free() < chunks_needed {
                                    // Drop whole frame cleanly instead of truncating mid-frame chunks.
                                    if matches!(&frame, MediaFrame::Video { .. }) {
                                        dropping_until_keyframe = true;
                                        muxer.mark_segment_boundary();
                                    }
                                    frame_ts_buf.clear();
                                    record_queue_drop();
                                    continue;
                                }
                                if is_video_key {
                                    dropping_until_keyframe = false;
                                }
                                let now = Instant::now();
                                while !frame_ts_buf.is_empty() {
                                    let take = frame_ts_buf.len().min(SRT_MAX_LIVE_PAYLOAD);
                                    let chunk = frame_ts_buf.split_to(take).freeze();
                                    match engine.send_payload(chunk, now) {
                                        Ok(acts) => {
                                            if exec_actions(&socket, peer_addr, acts, &obs, &mut deliveries, &mut send_failures).await {
                                                closed = true;
                                                break;
                                            }
                                        }
                                        Err(SrtProtoError::BufferFull { .. }) => {
                                            if matches!(&frame, MediaFrame::Video { .. }) {
                                                dropping_until_keyframe = true;
                                                muxer.mark_segment_boundary();
                                            }
                                            frame_ts_buf.clear();
                                            record_queue_drop();
                                            break;
                                        }
                                        Err(err) => {
                                            if tracing::enabled!(tracing::Level::WARN) {
                                                let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("srt.send_payload"));
                                                tracing::warn!(
                                                    operation = "srt.send_payload",
                                                    session_id,
                                                    code = report.code(),
                                                    truncated = report.truncated(),
                                                    error = %report,
                                                    "fatal SRT play send error"
                                                );
                                            }
                                            closed = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            Ok(None) => closed = true,
                            Err(err) => {
                                if tracing::enabled!(tracing::Level::WARN) {
                                    let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("srt.sub_recv"));
                                    tracing::warn!(
                                        operation = "srt.sub_recv",
                                        session_id,
                                        code = report.code(),
                                        truncated = report.truncated(),
                                        error = %report,
                                        "SRT subscription recv error"
                                    );
                                }
                                closed = true;
                            }
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        match engine.poll(Instant::now()) {
                            Ok(acts) => {
                                if exec_actions(&socket, peer_addr, acts, &obs, &mut deliveries, &mut send_failures).await {
                                    closed = true;
                                }
                            }
                            Err(err) => {
                                if !matches!(err, SrtProtoError::Timeout)
                                    && tracing::enabled!(tracing::Level::WARN)
                                {
                                    let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("srt.poll"));
                                    tracing::warn!(
                                        operation = "srt.poll",
                                        session_id,
                                        code = report.code(),
                                        truncated = report.truncated(),
                                        error = %report,
                                        "SRT play timer error"
                                    );
                                }
                                closed = true;
                            }
                        }
                    }
                }
            }
            if engine.state() != SrtState::Closed {
                let acts = engine.close(Instant::now());
                let _ = exec_actions(
                    &socket,
                    peer_addr,
                    acts,
                    &obs,
                    &mut deliveries,
                    &mut send_failures,
                )
                .await;
            }
            if let Err(err) = subscription.close().await
                && tracing::enabled!(tracing::Level::DEBUG)
            {
                let report = DiagnosticReport::capture(&err)
                    .with_fallback(err.diagnostic_or("srt.subscription_close"));
                tracing::debug!(
                    operation = "srt.subscription_close",
                    session_id,
                    code = report.code(),
                    truncated = report.truncated(),
                    error = %report,
                    "SRT subscription close failed"
                );
            }
        }
    }
    obs.close(close_reason);
}
