//! Thin single-loop Tokio driver (`RtmpClient`) over TCP (`rtmp://`) and TLS (`rtmps://`).

use std::{
    net::SocketAddr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use client_utils::{
    dial::{
        ConnectedStream, Dialer, PendingWrite, TransportStream, wait_protocol_timer, write_step,
    },
    sink::{ClientControl, DeliveryDriver, DeliveryProgress, FrameSink},
    tap::{NoopTap, WireTap},
    tls::ClientTlsConfig,
};
use media_core::MediaFrame;
use rand::RngCore;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};

use crate::{
    engine::{
        RtmpClientEngine, RtmpClientEngineConfig, RtmpClientEvent, RtmpClientMode, RtmpClientPhase,
        RtmpClientTimeout,
    },
    errors::{RtmpClientError, RtmpClientResult},
    handshake::RtmpNegotiatedHandshakeMode,
    url::RtmpTargetUrl,
};

#[derive(Debug, Clone)]
pub struct RtmpClientConfig {
    pub session: client_utils::sink::SessionOptions,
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
        let session = &self.config.session;
        let write_timeout = self.config.engine.write_timeout;
        let ConnectedStream {
            stream,
            local_addr,
            peer_addr,
            setup_deadline,
        } = session
            .setup(
                &mut control_rx,
                Dialer::new(
                    self.config.connect_timeout,
                    target.is_tls.then_some(&self.config.tls),
                )
                .connect(&target.host, target.port, &mut self.tap),
            )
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
        let mut delivery = DeliveryDriver::new(sink, session.delivery, true)?;
        let mut drain = true;

        // Keep at most one unsubmitted frame. Resume decoding buffered
        // chunks before issuing a new socket read.
        let mut pending = None;
        loop {
            if session.cancellation.is_cancelled() {
                return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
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
                _=session.cancellation.cancelled()=> {
                    return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                }
                maybe_ctrl = recv_control(&mut control_rx) => {
                    if let Some(ClientControl::Stop) = maybe_ctrl {
                        engine.initiate_close(Instant::now(), &mut self.tap)?;
                        if let Err(
                            err @ RtmpClientError::ClientUtils(
                                client_utils::errors::ClientUtilsError::Cancelled,
                            ),
                        ) = session.until_cancelled(finish(&mut engine, &mut transport)).await
                        {
                            return Err(err);
                        }
                        drain = false;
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
                result=delivery.progress()=>{
                    if result?==DeliveryProgress::ConsumerClosed {
                        engine.initiate_close(Instant::now(),&mut self.tap)?;
                        if let Err(
                            err @ RtmpClientError::ClientUtils(
                                client_utils::errors::ClientUtilsError::Cancelled,
                            ),
                        ) = session.until_cancelled(finish(&mut engine, &mut transport)).await
                        {
                            return Err(err);
                        }
                        drain=false;
                        break;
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

        if drain {
            let finish_media = delivery.drain(false);
            tokio::pin!(finish_media);
            loop {
                tokio::select! {
                    biased;
                    _=session.cancellation.cancelled()=>{
                        return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                    },
                    ctrl=recv_control(&mut control_rx)=>if ctrl==Some(ClientControl::Stop){break},
                    result=&mut finish_media=>{result?;break}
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
        let session = &self.config.session;
        let write_timeout = self.config.engine.write_timeout;
        let ConnectedStream {
            stream,
            local_addr,
            peer_addr,
            setup_deadline,
        } = session
            .setup(
                &mut control_rx,
                Dialer::new(
                    self.config.connect_timeout,
                    target.is_tls.then_some(&self.config.tls),
                )
                .connect(&target.host, target.port, &mut self.tap),
            )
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
                return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
            }
            let deadline = engine.poll_timeout();
            let setup = (!engine.is_publishing()).then_some(setup_deadline);
            let can_publish_frames = engine.is_publishing() && engine.out_buf().len() < 512 * 1024;
            tokio::select! {
                _ = flush.stalled(write_timeout), if flush.is_pending() && !engine.has_pending_outbound() => {
                    return Err(RtmpClientError::WriteStallTimeout(write_timeout));
                }
                _ = session.cancellation.cancelled() => {
                    return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                }
                maybe_ctrl = recv_control(&mut control_rx) => {
                    if let Some(ClientControl::Stop) = maybe_ctrl {
                        engine.initiate_close(Instant::now(), &mut self.tap)?;
                        if let Err(
                            err @ RtmpClientError::ClientUtils(
                                client_utils::errors::ClientUtilsError::Cancelled,
                            ),
                        ) = session.until_cancelled(finish(&mut engine, &mut transport)).await
                        {
                            return Err(err);
                        }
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
                            return Err(RtmpClientError::UnexpectedEof("publish negotiation"));
                        }
                        return Err(RtmpClientError::UnexpectedEof("active publish stream"));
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
    session: &client_utils::sink::SessionOptions,
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    engine: &mut RtmpClientEngine,
    transport: &mut (impl tokio::io::AsyncWrite + Unpin),
    idle: Duration,
) -> RtmpClientResult<()> {
    let draining = drain_outbound(engine, transport, idle);
    tokio::pin!(draining);
    loop {
        tokio::select! {
            biased;
            _ = session.cancellation.cancelled() => {
                return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
            }
            ctrl = recv_control(control_rx) => {
                if ctrl == Some(ClientControl::Stop) {
                    return Ok(());
                }
            }
            res = &mut draining => return res,
        }
    }
}

async fn finish(
    engine: &mut RtmpClientEngine,
    transport: &mut tokio::io::WriteHalf<TransportStream>,
) -> RtmpClientResult<()> {
    // Explicit Stop is bounded even if the peer is making slow progress.
    let limit = Duration::from_secs(2);
    tokio::time::timeout(limit, drain_outbound(engine, transport, limit))
        .await
        .map_err(|_| RtmpClientError::WriteStallTimeout(limit))?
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
mod tests {
    use super::*;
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
            let session = client_utils::sink::SessionOptions::default();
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
                RtmpClientError::ClientUtils(client_utils::errors::ClientUtilsError::Cancelled)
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
            let session = client_utils::sink::SessionOptions::default();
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
