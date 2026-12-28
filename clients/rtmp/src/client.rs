//! Thin single-loop Tokio driver (`RtmpClient`) over TCP (`rtmp://`) and TLS (`rtmps://`).

use std::{
    net::SocketAddr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use client_utils::{
    dial::{ConnectedStream, Dialer, PendingWrite, wait_protocol_timer, write_step},
    errors::ClientUtilsError,
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SessionOptions, settle_delivery,
    },
    tap::{NoopTap, WireTap},
    tls::ClientTlsConfig,
};
use media_core::MediaFrame;
use rand::RngCore;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};
use yams_diagnostics::{Diagnostic, log_failure};

use crate::{
    engine::{
        RtmpClientEngine, RtmpClientEngineConfig, RtmpClientEvent, RtmpClientMode, RtmpClientPhase,
        RtmpClientTimeout,
    },
    errors::{RtmpClientError, RtmpClientResult, RtmpEofStage},
    handshake::RtmpNegotiatedHandshakeMode,
    url::RtmpTargetUrl,
};

#[derive(Debug, Clone)]
pub struct RtmpClientConfig {
    pub session: SessionOptions,
    pub connect_timeout: Duration,
    pub play_buffer_length_ms: u32,
    pub publishing_type: String,
    pub send_fc_publish: bool,
    pub tls: ClientTlsConfig,
    pub engine: RtmpClientEngineConfig,
}

impl Default for RtmpClientConfig {
    fn default() -> Self {
        Self {
            session: Default::default(),
            connect_timeout: Duration::from_secs(10),
            play_buffer_length_ms: 1_000,
            publishing_type: "live".to_owned(),
            send_fc_publish: true,
            tls: ClientTlsConfig::default(),
            engine: RtmpClientEngineConfig::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RtmpSessionReport {
    pub is_tls: bool,
    pub local_addr: SocketAddr,
    pub peer_addr: SocketAddr,
    pub handshake_mode: Option<RtmpNegotiatedHandshakeMode>,
    pub stream_id: Option<u32>,
    pub frames_received: u64,
    pub frames_published: u64,
    pub total_rx_bytes: u64,
    pub total_tx_bytes: u64,
    pub reconnect_tc_url: Option<crate::url::ReconnectTarget>,
}

pub struct RtmpClient<T: WireTap = NoopTap> {
    config: RtmpClientConfig,
    tap: T,
}

impl Default for RtmpClient<NoopTap> {
    fn default() -> Self {
        Self::new(RtmpClientConfig::default())
    }
}

impl RtmpClient<NoopTap> {
    pub fn new(config: RtmpClientConfig) -> Self {
        Self {
            config,
            tap: NoopTap,
        }
    }
}

impl<T: WireTap> RtmpClient<T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> RtmpClient<T2> {
        RtmpClient {
            config: self.config,
            tap,
        }
    }

    #[inline]
    pub fn config(&self) -> &RtmpClientConfig {
        &self.config
    }

    /// Pull (`play`) a live RTMP / RTMPS stream into `sink` without a control channel.
    pub async fn pull_into_sink<S: FrameSink>(
        self,
        raw_url: &str,
        sink: &mut S,
    ) -> RtmpClientResult<RtmpSessionReport> {
        self.pull(raw_url, sink, None).await
    }

    /// Pull (`play`) a live RTMP / RTMPS stream into `sink`.
    pub async fn pull<S: FrameSink>(
        self,
        raw_url: &str,
        sink: &mut S,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtmpClientResult<RtmpSessionReport> {
        let target = RtmpTargetUrl::parse(raw_url)?;
        self.pull_target(target, sink, control_rx).await
    }

    pub async fn pull_target<S: FrameSink>(
        mut self,
        target: RtmpTargetUrl,
        sink: &mut S,
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtmpClientResult<RtmpSessionReport> {
        media_core::delivery::validate_duration(self.config.connect_timeout)
            .map_err(|_| client_utils::errors::ClientUtilsError::InvalidTimeout)?;
        let session = &self.config.session;
        let mut delivery = DeliveryDriver::new(sink, session.delivery, true)?;
        let write_timeout = self.config.engine.write_timeout;
        let ConnectedStream {
            stream,
            local_addr,
            peer_addr,
            setup_deadline,
        } = session
            .setup(&mut control_rx, async {
                Dialer::new(
                    self.config.connect_timeout,
                    target.is_tls.then_some(&self.config.tls),
                )
                .connect(&target.host, target.port, &mut self.tap)
                .await
                .map_err(ClientUtilsError::Network)
            })
            .await?;
        let (mut reader, mut transport) = tokio::io::split(stream);
        let mut flush = PendingWrite::default();

        let (c1_entropy, c2_entropy) = generate_handshake_entropy();
        let mut engine = RtmpClientEngine::new(
            target,
            RtmpClientMode::Play {
                buffer_length_ms: self.config.play_buffer_length_ms,
            },
            self.config.engine.clone(),
            Instant::now(),
        );

        let mut handshake_mode = None;
        let mut active_stream_id = None;
        let mut reconnect_tc_url = None;
        let mut rx_scratch = vec![0u8; 16 * 1024];
        enum PlayEnd {
            Eof,
            Stopped,
        }
        let input: RtmpClientResult<PlayEnd> = async {
            // Keep at most one unsubmitted frame. Resume decoding buffered
            // chunks before issuing a new socket read.
            let mut pending = None;
            loop {
                if session.cancellation.is_cancelled() {
                    return Err(ClientUtilsError::Cancelled.into());
                }
                if pending
                    .as_ref()
                    .is_some_and(|item| delivery.can_accept(item))
                {
                    delivery.offer(pending.take().unwrap())?;
                }
                if pending.is_none() {
                    let now = Instant::now();
                    let mut stream_ended = false;
                    while let Some(ev) = engine.step(
                        now,
                        current_epoch_ms(),
                        &c1_entropy,
                        &c2_entropy,
                        &mut self.tap,
                    )? {
                        match ev {
                            RtmpClientEvent::HandshakeCompleted { mode } => {
                                handshake_mode = Some(mode);
                            }
                            RtmpClientEvent::PlayStarted { stream_id } => {
                                active_stream_id = Some(stream_id);
                            }
                            RtmpClientEvent::MediaFrame(item) => {
                                if matches!(&item.frame, MediaFrame::Metadata { metadata, .. } if metadata.video_codec.is_some())
                                {
                                    delivery.set_video_track(true);
                                }
                                if !delivery.can_accept(&item) {
                                    pending = Some(item);
                                    break;
                                }
                                delivery.offer(item)?;
                            }
                            RtmpClientEvent::ReconnectRequested { tc_url } => {
                                reconnect_tc_url = tc_url;
                            }
                            RtmpClientEvent::StreamEnded { .. } => {
                                stream_ended = true;
                            }
                            RtmpClientEvent::Connected | RtmpClientEvent::PublishStarted { .. } => {}
                        }
                    }
                    if stream_ended || engine.phase() == RtmpClientPhase::Closed {
                        break;
                    }
                }
                let deadline = engine.poll_timeout();
                let setup = (!engine.is_playing()).then_some(setup_deadline);
                tokio::select! {
                    _ = flush.stalled(write_timeout), if flush.is_pending() && !engine.has_pending_outbound() => {
                        return Err(RtmpClientError::WriteStallTimeout(write_timeout));
                    }
                    _ = session.cancellation.cancelled() => {
                        return Err(ClientUtilsError::Cancelled.into());
                    }
                    maybe_ctrl = recv_control(&mut control_rx) => {
                        if let Some(ClientControl::Stop) = maybe_ctrl {
                            return Ok(PlayEnd::Stopped);
                        }
                    }
                    result = write_step(&mut transport, engine.out_buf()), if engine.has_pending_outbound() || flush.is_pending() => {
                        let written = result?;
                        flush.complete();
                        if let Some(n) = written {
                            engine.on_outbound_written(Instant::now(), n);
                            flush.start();
                        }
                    }
                    result = delivery.progress() => {
                        if result? == DeliveryProgress::ConsumerClosed {
                            return Ok(PlayEnd::Stopped);
                        }
                    }
                    timer = wait_protocol_timer(deadline, setup) => {
                        timer?;
                        if let Some(kind) = engine.handle_timeout(Instant::now()) {
                            return Err(match kind {
                                RtmpClientTimeout::ReadIdle => {
                                    RtmpClientError::ReadIdleTimeout(self.config.engine.read_timeout)
                                }
                                RtmpClientTimeout::WriteStall => {
                                    RtmpClientError::WriteStallTimeout(self.config.engine.write_timeout)
                                }
                            });
                        }
                    }
                    read_res = reader.read(&mut rx_scratch), if pending.is_none() => {
                        let n = read_res?;
                        if n == 0 {
                            engine.finish_play_input()?;
                            break;
                        }
                        let now = Instant::now();
                        engine.feed_inbound(now, &rx_scratch[..n]);
                    }
                }
            }

            Ok(PlayEnd::Eof)
        }
        .await;

        if matches!(input, Ok(PlayEnd::Stopped)) {
            stop(session, &mut engine, &mut transport, &mut self.tap).await?;
        } else {
            // An aggregate can fail before the driver sees its first frame.
            // Preserve that failure if delivery or I/O prevents the next step.
            let input = input.map_err(|error| {
                if !matches!(
                    error,
                    RtmpClientError::ClientUtils(ClientUtilsError::Cancelled)
                ) && let Some(primary) = engine.take_deferred_error()
                {
                    log_failure!(
                        WARN,
                        "rtmp.aggregate_prefix",
                        &error,
                        error.diagnostic_or("rtmp.pull"),
                        "RTMP pull failed while delivering the aggregate prefix",
                        frames_received = engine.frames_received(),
                        frames_submitted = delivery.submitted()
                    );
                    return primary;
                }
                error
            });
            let drained = session
                .until_stopped(&mut control_rx, delivery.drain(false))
                .await;
            settle_delivery("rtmp.drain", input.map(drop), drained)?;
        }
        Ok(RtmpSessionReport {
            is_tls: engine.target().is_tls,
            local_addr,
            peer_addr,
            handshake_mode,
            stream_id: active_stream_id,
            frames_received: engine.frames_received(),
            frames_published: engine.frames_published(),
            total_rx_bytes: engine.total_rx_bytes(),
            total_tx_bytes: engine.total_tx_bytes(),
            reconnect_tc_url,
        })
    }

    /// Push (`publish`) live [`MediaFrame`]s from `frames_rx` to an RTMP / RTMPS server.
    pub async fn push(
        self,
        raw_url: &str,
        frames_rx: &mut mpsc::Receiver<MediaFrame>,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtmpClientResult<RtmpSessionReport> {
        let target = RtmpTargetUrl::parse(raw_url)?;
        self.push_target(target, frames_rx, control_rx).await
    }

    pub async fn push_target(
        mut self,
        target: RtmpTargetUrl,
        frames_rx: &mut mpsc::Receiver<MediaFrame>,
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtmpClientResult<RtmpSessionReport> {
        media_core::delivery::validate_duration(self.config.connect_timeout)
            .map_err(|_| client_utils::errors::ClientUtilsError::InvalidTimeout)?;
        let session = &self.config.session;
        let write_timeout = self.config.engine.write_timeout;
        let ConnectedStream {
            stream,
            local_addr,
            peer_addr,
            setup_deadline,
        } = session
            .setup(&mut control_rx, async {
                Dialer::new(
                    self.config.connect_timeout,
                    target.is_tls.then_some(&self.config.tls),
                )
                .connect(&target.host, target.port, &mut self.tap)
                .await
                .map_err(ClientUtilsError::Network)
            })
            .await?;
        let (mut reader, mut transport) = tokio::io::split(stream);
        let mut flush = PendingWrite::default();

        let (c1_entropy, c2_entropy) = generate_handshake_entropy();
        let mut engine = RtmpClientEngine::new(
            target,
            RtmpClientMode::Publish {
                publishing_type: self.config.publishing_type.clone(),
                send_fc_publish: self.config.send_fc_publish,
            },
            self.config.engine.clone(),
            Instant::now(),
        );

        let mut handshake_mode = None;
        let mut active_stream_id = None;
        let mut reconnect_tc_url = None;
        let mut rx_scratch = vec![0u8; 8 * 1024];

        let _ = engine.step(
            Instant::now(),
            current_epoch_ms(),
            &c1_entropy,
            &c2_entropy,
            &mut self.tap,
        )?;

        loop {
            if session.cancellation.is_cancelled() {
                return Err(ClientUtilsError::Cancelled.into());
            }
            let deadline = engine.poll_timeout();
            let setup = (!engine.is_publishing()).then_some(setup_deadline);
            let can_publish_frames = engine.is_publishing() && engine.out_buf().len() < 512 * 1024;
            tokio::select! {
                _ = flush.stalled(write_timeout), if flush.is_pending() && !engine.has_pending_outbound() => {
                    return Err(RtmpClientError::WriteStallTimeout(write_timeout));
                }
                _ = session.cancellation.cancelled() => {
                    return Err(ClientUtilsError::Cancelled.into());
                }
                maybe_ctrl = recv_control(&mut control_rx) => {
                    if let Some(ClientControl::Stop) = maybe_ctrl {
                        stop(session, &mut engine, &mut transport, &mut self.tap).await?;
                        break;
                    }
                }
                result = write_step(&mut transport, engine.out_buf()), if engine.has_pending_outbound() || flush.is_pending() => {
                    let written = result?;
                    flush.complete();
                    if let Some(n) = written {
                        engine.on_outbound_written(Instant::now(), n);
                        flush.start();
                    }
                }
                timer = wait_protocol_timer(deadline, setup) => {
                    timer?;
                    if let Some(kind) = engine.handle_timeout(Instant::now()) {
                        return Err(match kind {
                            RtmpClientTimeout::ReadIdle => {
                                RtmpClientError::ReadIdleTimeout(self.config.engine.read_timeout)
                            }
                            RtmpClientTimeout::WriteStall => {
                                RtmpClientError::WriteStallTimeout(self.config.engine.write_timeout)
                            }
                        });
                    }
                }
                read_res = reader.read(&mut rx_scratch) => {
                    let n = read_res?;
                    if n == 0 {
                        if !engine.is_publishing() {
                            return Err(RtmpClientError::UnexpectedEof(RtmpEofStage::PublishNegotiation));
                        }
                        return Err(RtmpClientError::UnexpectedEof(RtmpEofStage::Publishing));
                    }
                    let now = Instant::now();
                    engine.feed_inbound(now, &rx_scratch[..n]);
                    while let Some(ev) = engine.step(
                        now,
                        current_epoch_ms(),
                        &c1_entropy,
                        &c2_entropy,
                        &mut self.tap,
                    )? {
                        match ev {
                            RtmpClientEvent::HandshakeCompleted { mode } => {
                                handshake_mode = Some(mode);
                            }
                            RtmpClientEvent::PublishStarted { stream_id } => {
                                active_stream_id = Some(stream_id);
                            }
                            RtmpClientEvent::ReconnectRequested { tc_url } => {
                                reconnect_tc_url = tc_url;
                            }
                            _ => {}
                        }
                    }
                }
                maybe_frame = frames_rx.recv(), if can_publish_frames => {
                    match maybe_frame {
                        Some(frame) => {
                            engine.push_media_frame(Instant::now(), &frame, &mut self.tap)?;
                        }
                        None => {
                            // Upstream media source finished cleanly -> send FCUnpublish + deleteStream
                            engine.initiate_close(Instant::now(), &mut self.tap)?;
                            drain_outbound_until_stopped(
                                session,
                                &mut control_rx,
                                &mut engine,
                                &mut transport,
                                write_timeout,
                            )
                            .await?;
                            break;
                        }
                    }
                }
            }
        }

        Ok(RtmpSessionReport {
            is_tls: engine.target().is_tls,
            local_addr,
            peer_addr,
            handshake_mode,
            stream_id: active_stream_id,
            frames_received: engine.frames_received(),
            frames_published: engine.frames_published(),
            total_rx_bytes: engine.total_rx_bytes(),
            total_tx_bytes: engine.total_tx_bytes(),
            reconnect_tc_url,
        })
    }
}

async fn drain_outbound_until_stopped(
    session: &SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    engine: &mut RtmpClientEngine,
    transport: &mut (impl tokio::io::AsyncWrite + Unpin),
    idle: Duration,
) -> RtmpClientResult<()> {
    session
        .until_stopped(control_rx, drain_outbound(engine, transport, idle))
        .await
        .map(drop)
}

async fn stop(
    session: &SessionOptions,
    engine: &mut RtmpClientEngine,
    transport: &mut (impl tokio::io::AsyncWrite + Unpin),
    tap: &mut impl WireTap,
) -> RtmpClientResult<()> {
    engine.initiate_close(Instant::now(), tap)?;
    // Explicit Stop is bounded even if the peer is making slow progress.
    let limit = Duration::from_secs(2);
    let result = session
        .until_cancelled(async {
            tokio::time::timeout(limit, drain_outbound(engine, transport, limit))
                .await
                .map_err(|_| RtmpClientError::WriteStallTimeout(limit))?
        })
        .await;
    match result {
        Err(error @ RtmpClientError::ClientUtils(ClientUtilsError::Cancelled)) => Err(error),
        Err(error) => {
            log_failure!(
                WARN,
                "rtmp.stop",
                &error,
                error.diagnostic_or("rtmp.stop"),
                "failed to flush RTMP teardown after Stop",
                pending_bytes = engine.out_buf().len()
            );
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

async fn drain_outbound(
    engine: &mut RtmpClientEngine,
    transport: &mut (impl tokio::io::AsyncWrite + Unpin),
    idle: Duration,
) -> RtmpClientResult<()> {
    // At source EOF one last large frame may still be queued. Each positive
    // short write advances the same engine cursor and earns a fresh interval.
    loop {
        let next = write_step(transport, engine.out_buf());
        let written = if idle.is_zero() {
            next.await?
        } else {
            tokio::time::timeout(idle, next)
                .await
                .map_err(|_| RtmpClientError::WriteStallTimeout(idle))??
        };
        let Some(n) = written else { break };
        engine.on_outbound_written(Instant::now(), n);
    }
    if idle.is_zero() {
        transport.shutdown().await?;
    } else {
        tokio::time::timeout(idle, transport.shutdown())
            .await
            .map_err(|_| RtmpClientError::WriteStallTimeout(idle))??;
    }
    Ok(())
}

fn generate_handshake_entropy() -> ([u8; 1528], [u8; 1528]) {
    let mut c1 = [0u8; 1528];
    let mut c2 = [0u8; 1528];
    let mut rng = rand::rng();
    rng.fill_bytes(&mut c1);
    rng.fill_bytes(&mut c2);
    (c1, c2)
}

fn current_epoch_ms() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u32
}

async fn recv_control(
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
) -> Option<ClientControl> {
    match control_rx.as_deref_mut() {
        Some(rx) => match rx.recv().await {
            Some(cmd) => Some(cmd),
            None => {
                *control_rx = None;
                std::future::pending().await
            }
        },
        None => std::future::pending().await,
    }
}

#[cfg(test)]
#[path = "../../utils/tests/support/blocked.rs"]
mod blocked;

#[cfg(test)]
mod tests {
    use client_utils::sink::{SequencedMediaFrame, TokioMpscMediaSink};
    use media_core::delivery::{DeliveryError, DeliveryPolicy, QueueLimits};
    use yams_diagnostics::{DiagnosticReport, find_source, testing::LogBuffer};

    use super::*;

    fn capture_logs() -> (LogBuffer, tracing::subscriber::DefaultGuard) {
        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        (logs, yams_diagnostics::testing::set_default!(subscriber))
    }

    // Zero tags uses an ordinary audio message and a truncated next chunk.
    // Otherwise all complete audio tags and the truncation share one Aggregate.
    async fn pull_truncated(
        aggregate_tags: u8,
        session: SessionOptions,
        sink: &mut impl FrameSink,
        controls: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtmpClientResult<RtmpSessionReport> {
        use amf_formats::Version;
        use rtmp_formats::{
            chunk::writer::Writer,
            commands::{RtmpStatusCode, RtmpStatusLevel},
        };
        use tokio_util::bytes::Bytes;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "rtmp://{}/live/test?token=PRIVATE_TOKEN",
            listener.local_addr().unwrap()
        );
        let peer = async {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut intro = [0; crate::handshake::RTMP_C0C1_LEN];
            tcp.read_exact(&mut intro).await.unwrap();
            let mut response = vec![0; crate::handshake::RTMP_S0S1S2_LEN];
            response[0] = 3;
            let mut writer = Writer::new();
            writer
                .write_connect_response(
                    true,
                    1.0,
                    "test",
                    31.0,
                    Default::default(),
                    RtmpStatusLevel::Status,
                    RtmpStatusCode::ConnectSuccess,
                    "ok",
                    Version::Amf0,
                )
                .unwrap();
            writer
                .write_create_stream_response(true, 2.0, None, 1.0)
                .unwrap();
            writer
                .write_on_status_response(
                    RtmpStatusLevel::Status,
                    RtmpStatusCode::PlayStart,
                    "ok",
                    Version::Amf0,
                    None,
                )
                .unwrap();
            if aggregate_tags > 0 {
                response.extend_from_slice(writer.buffer());
                // AAC config, optional samples, then one byte of the next tag header.
                let len = 19 * aggregate_tags + 1;
                response.extend_from_slice(&[4, 0, 0, 0, 0, 0, len, 22, 1, 0, 0, 0]);
                for i in 0..aggregate_tags {
                    response.extend_from_slice(&[8, 0, 0, 4, 0, 0, i, 0, 0, 0, 0]);
                    if i == 0 {
                        response.extend_from_slice(&[0xaf, 0, 0x12, 8]);
                    } else {
                        response.extend_from_slice(&[0xaf, 1, 1, 2]);
                    }
                    response.extend_from_slice(&15u32.to_be_bytes());
                }
                response.push(9);
            } else {
                writer
                    .write_audio_on_stream(1, Bytes::from_static(&[0xaf, 0, 0x12, 8]), 0)
                    .unwrap();
                response.extend_from_slice(writer.buffer());
                response.extend_from_slice(&[3, 0]); // incomplete next chunk
            }
            tcp.write_all(&response).await.unwrap();
            tcp.shutdown().await.unwrap();
            let _ = tokio::io::copy(&mut tcp, &mut tokio::io::sink()).await;
        };
        let client = RtmpClient::new(RtmpClientConfig {
            session,
            ..Default::default()
        });
        let ((), result) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(peer, client.pull(&url, sink, controls))
        })
        .await
        .unwrap();
        result
    }

    #[tokio::test]
    async fn accepted_audio_survives_tcp_truncation_and_a_malformed_sibling_tag() {
        let (logs, _guard) = capture_logs();
        for aggregate in [false, true] {
            let (tx, mut rx) = mpsc::channel(4);
            let mut sink = Box::pin(futures::sink::unfold(
                tx,
                |tx, item: SequencedMediaFrame| async move {
                    tokio::task::yield_now().await;
                    tx.send(item.frame_seq).await.unwrap();
                    Ok::<_, ClientUtilsError>(tx)
                },
            ));
            let result = pull_truncated(
                u8::from(aggregate),
                SessionOptions::ordered(),
                &mut sink,
                None,
            )
            .await;
            if aggregate {
                assert!(
                    matches!(result, Err(RtmpClientError::FlvFormat(_))),
                    "{result:?}"
                );
                let report = DiagnosticReport::capture(result.as_ref().unwrap_err());
                assert_eq!(report.code(), "wire.unexpected_eof", "{report}");
                assert!(report.to_string().contains("index=1"), "{report}");
            } else {
                assert!(
                    matches!(
                        result,
                        Err(RtmpClientError::UnexpectedEof(RtmpEofStage::PartialMessage))
                    ),
                    "{result:?}"
                );
            }
            assert_eq!(rx.try_recv().unwrap(), 0);
            assert!(rx.try_recv().is_err());
        }
        assert!(!logs.contents().contains("rtmp.aggregate_prefix"));
    }

    fn single_frame_session(bytes: usize) -> SessionOptions {
        let stall_timeout = Duration::from_secs(2);
        SessionOptions {
            delivery: DeliveryPolicy::Ordered {
                limits: QueueLimits::new(1, bytes, stall_timeout).unwrap(),
                stall_timeout,
            },
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn malformed_aggregate_precedes_a_rejected_prefix_and_logs_only_the_secondary_failure() {
        let (logs, _guard) = capture_logs();
        let (tx, mut rx) = mpsc::channel(1);
        let mut sink = TokioMpscMediaSink::new(tx);

        // The following incomplete chunk hasn't been parsed yet. Don't look
        // ahead after an ordinary delivery failure.
        let error = pull_truncated(0, single_frame_session(1), &mut sink, None)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            RtmpClientError::ClientUtils(ClientUtilsError::Delivery(DeliveryError::FrameTooLarge))
        ));
        assert!(!logs.contents().contains("client.frame_too_large"));

        let error = pull_truncated(1, single_frame_session(1), &mut sink, None)
            .await
            .unwrap_err();
        assert!(matches!(error, RtmpClientError::FlvFormat(_)));
        assert!(matches!(
            find_source::<wire_codec::WireCodecError>(&error),
            Some(wire_codec::WireCodecError::UnexpectedEof { .. })
        ));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "wire.unexpected_eof");
        assert!(report.to_string().contains("index=1"), "{report}");
        assert!(rx.try_recv().is_err());
        let output = logs.contents();
        assert_eq!(
            output.matches("rtmp.aggregate_prefix").count(),
            1,
            "{output}"
        );
        assert!(output.contains("client.frame_too_large"), "{output}");
        assert!(
            output.contains("frames_received=1") && output.contains("frames_submitted=0"),
            "{output}"
        );
        assert!(!output.contains("PRIVATE") && !output.contains("wire.unexpected_eof"));
    }

    #[tokio::test]
    async fn stop_and_cancel_interrupt_a_blocked_aggregate_prefix() {
        let (logs, _guard) = capture_logs();
        for cancel in [false, true] {
            let session = single_frame_session(64 * 1024);
            let cancellation = session.cancellation.clone();
            let (tx, mut controls) = mpsc::channel(1);
            let (mut sink, started) = blocked::blocked_sink();
            // One frame is flushing, one queued and one pending. The next
            // step cannot run until the sink makes progress.
            let interrupt = async {
                let first = tokio::time::timeout(Duration::from_secs(4), started)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(first, 0);
                if cancel {
                    cancellation.cancel();
                } else {
                    tx.send(ClientControl::Stop).await.unwrap();
                }
            };
            let ((), result) = tokio::join!(
                interrupt,
                pull_truncated(3, session, &mut sink, Some(&mut controls))
            );
            if cancel {
                assert!(matches!(
                    result,
                    Err(RtmpClientError::ClientUtils(ClientUtilsError::Cancelled))
                ));
            } else {
                result.unwrap();
            }
        }
        assert!(!logs.contents().contains("rtmp.aggregate_prefix"));
    }

    #[tokio::test]
    async fn stop_reports_a_failed_close_once_without_changing_the_stop_result() {
        let (logs, _guard) = capture_logs();
        let mut engine = RtmpClientEngine::new(
            RtmpTargetUrl::parse("rtmp://localhost/live/PRIVATE").unwrap(),
            RtmpClientMode::publish_live(),
            Default::default(),
            Instant::now(),
        );
        engine
            .step(Instant::now(), 0, &[0; 1528], &[0; 1528], &mut NoopTap)
            .unwrap();
        let (mut writer, peer) = tokio::io::duplex(8);
        drop(peer);
        stop(
            &SessionOptions::default(),
            &mut engine,
            &mut writer,
            &mut NoopTap,
        )
        .await
        .unwrap();
        let output = logs.contents();
        assert_eq!(output.matches("rtmp.stop").count(), 1, "{output}");
        assert!(output.contains("io.broken_pipe"), "{output}");
        assert!(!output.contains("PRIVATE"), "{output}");
    }

    #[tokio::test(start_paused = true)]
    async fn final_write_renews_on_partial_progress_and_fails_on_a_stall() {
        for stalled in [false, true] {
            let mut engine = RtmpClientEngine::new(
                RtmpTargetUrl::parse("rtmp://localhost/live/short").unwrap(),
                RtmpClientMode::publish_live(),
                RtmpClientEngineConfig::default(),
                Instant::now(),
            );
            engine
                .step(Instant::now(), 0, &[0; 1528], &[0; 1528], &mut NoopTap)
                .unwrap();
            let expected = engine.out_buf().to_vec();
            assert!(expected.len() > 1024);
            let (mut writer, mut peer) = tokio::io::duplex(256);
            let start = tokio::time::Instant::now();
            let read = async {
                if stalled {
                    return;
                }
                for chunk in expected.chunks(256) {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let mut bytes = vec![0; chunk.len()];
                    peer.read_exact(&mut bytes).await.unwrap();
                    assert_eq!(bytes, chunk);
                }
            };
            let (result, ()) = tokio::join!(
                drain_outbound(&mut engine, &mut writer, Duration::from_secs(1)),
                read
            );
            if stalled {
                assert!(matches!(result, Err(RtmpClientError::WriteStallTimeout(_))));
                assert_eq!(engine.out_buf(), &expected[256..]);
            } else {
                result.unwrap();
                assert!(start.elapsed() > Duration::from_secs(2));
                assert!(engine.out_buf().is_empty());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn outbound_drain_returns_cancelled_on_token_and_ok_on_stop_without_blocking() {
        // 1. Hard CancellationToken returns Err(Cancelled) immediately even when socket is stalled
        {
            let mut engine = RtmpClientEngine::new(
                RtmpTargetUrl::parse("rtmp://localhost/live/cancel").unwrap(),
                RtmpClientMode::publish_live(),
                RtmpClientEngineConfig::default(),
                Instant::now(),
            );
            engine
                .step(Instant::now(), 0, &[0; 1528], &[0; 1528], &mut NoopTap)
                .unwrap();
            let (mut writer, _stalled_peer) = tokio::io::duplex(64);
            let session = SessionOptions::default();
            let cancel = session.cancellation.clone();
            let start = tokio::time::Instant::now();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(25)).await;
                cancel.cancel();
            });
            let mut ctrl = None;
            let err = drain_outbound_until_stopped(
                &session,
                &mut ctrl,
                &mut engine,
                &mut writer,
                Duration::from_secs(10),
            )
            .await
            .expect_err("CancellationToken must return Err(Cancelled)");
            assert!(matches!(
                err,
                RtmpClientError::ClientUtils(ClientUtilsError::Cancelled)
            ));
            assert_eq!(start.elapsed(), Duration::from_millis(25));
        }

        // 2. ClientControl::Stop interrupts clean EOF drain immediately returning Ok(())
        {
            let mut engine = RtmpClientEngine::new(
                RtmpTargetUrl::parse("rtmp://localhost/live/stop").unwrap(),
                RtmpClientMode::publish_live(),
                RtmpClientEngineConfig::default(),
                Instant::now(),
            );
            engine
                .step(Instant::now(), 0, &[0; 1528], &[0; 1528], &mut NoopTap)
                .unwrap();
            let (mut writer, _stalled_peer) = tokio::io::duplex(64);
            let session = SessionOptions::default();
            let (ctrl_tx, mut ctrl_rx) = mpsc::channel(2);
            let start = tokio::time::Instant::now();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                ctrl_tx.send(ClientControl::Stop).await.unwrap();
            });
            let mut ctrl = Some(&mut ctrl_rx);
            drain_outbound_until_stopped(
                &session,
                &mut ctrl,
                &mut engine,
                &mut writer,
                Duration::from_secs(10),
            )
            .await
            .expect("ClientControl::Stop during EOF drain must return Ok(())");
            assert_eq!(start.elapsed(), Duration::from_millis(40));
        }
    }
}
