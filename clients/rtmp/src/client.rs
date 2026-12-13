//! Thin single-loop Tokio driver (`RtmpClient`) over TCP (`rtmp://`) and TLS (`rtmps://`).

use std::{
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use client_utils::{
    sink::{ClientControl, MediaSink},
    tap::{NoopTap, TapEvent, TapHandshakeEvent, WireTap},
    tls::{ClientTlsConfig, RustlsClientStream},
};
use media_core::MediaFrame;
use rand::RngCore;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::TcpStream,
    sync::mpsc,
    time::{sleep_until, timeout},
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

enum RtmpTransportStream {
    Plain(TcpStream),
    Tls(Box<RustlsClientStream<TcpStream>>),
}

impl RtmpTransportStream {
    async fn dial<T: WireTap>(
        target: &RtmpTargetUrl,
        tls_cfg: &ClientTlsConfig,
        connect_timeout: Duration,
        tap: &mut T,
    ) -> RtmpClientResult<(Self, SocketAddr, SocketAddr)> {
        let t0 = Instant::now();
        let tcp = timeout(
            connect_timeout,
            TcpStream::connect((target.host.as_str(), target.port)),
        )
        .await
        .map_err(|_| RtmpClientError::ReadIdleTimeout(connect_timeout))??;
        let _ = tcp.set_nodelay(true);
        let local_addr = tcp.local_addr()?;
        let peer_addr = tcp.peer_addr()?;
        let connect_dur = t0.elapsed();

        if T::ENABLED {
            tap.on_event(
                Instant::now(),
                TapEvent::Handshake(TapHandshakeEvent::TcpConnected {
                    local_addr,
                    peer_addr,
                    duration: connect_dur,
                }),
            );
        }

        if target.is_tls {
            let rustls_cfg = tls_cfg.build_rustls_config();
            let tls = timeout(
                connect_timeout,
                RustlsClientStream::connect_with_tap(tcp, &target.host, rustls_cfg, tap),
            )
            .await
            .map_err(|_| RtmpClientError::ReadIdleTimeout(connect_timeout))??;
            Ok((Self::Tls(Box::new(tls)), local_addr, peer_addr))
        } else {
            Ok((Self::Plain(tcp), local_addr, peer_addr))
        }
    }
}

impl AsyncRead for RtmpTransportStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for RtmpTransportStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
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
    pub async fn pull_into_sink<S: MediaSink>(
        self,
        raw_url: &str,
        sink: &mut S,
    ) -> RtmpClientResult<RtmpSessionReport> {
        self.pull(raw_url, sink, None).await
    }

    /// Pull (`play`) a live RTMP / RTMPS stream into `sink`.
    pub async fn pull<S: MediaSink>(
        self,
        raw_url: &str,
        sink: &mut S,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtmpClientResult<RtmpSessionReport> {
        let target = RtmpTargetUrl::parse(raw_url)?;
        self.pull_target(target, sink, control_rx).await
    }

    pub async fn pull_target<S: MediaSink>(
        mut self,
        target: RtmpTargetUrl,
        sink: &mut S,
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtmpClientResult<RtmpSessionReport> {
        let (mut transport, local_addr, peer_addr) = RtmpTransportStream::dial(
            &target,
            &self.config.tls,
            self.config.connect_timeout,
            &mut self.tap,
        )
        .await?;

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

        // Kick off initial C0+C1 generation before entering the select loop.
        let _ = engine.step(
            Instant::now(),
            current_epoch_ms(),
            &c1_entropy,
            &c2_entropy,
            &mut self.tap,
        )?;
        flush_outbound(&mut engine, &mut transport).await?;

        loop {
            let deadline = engine.poll_timeout();
            tokio::select! {
                biased;
                maybe_ctrl = recv_control(&mut control_rx) => {
                    if let Some(ClientControl::Stop) = maybe_ctrl {
                        engine.initiate_close(Instant::now(), &mut self.tap)?;
                        let _ = flush_outbound(&mut engine, &mut transport).await;
                        let _ = transport.shutdown().await;
                        break;
                    }
                }
                _ = wait_deadline(deadline) => {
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
                read_res = transport.read(&mut rx_scratch) => {
                    let n = read_res?;
                    if n == 0 {
                        if !engine.is_playing() {
                            return Err(RtmpClientError::UnexpectedEof("play negotiation"));
                        }
                        break;
                    }
                    let now = Instant::now();
                    engine.feed_inbound(now, &rx_scratch[..n]);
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
                                sink.send_frame(item).await?;
                            }
                            RtmpClientEvent::ReconnectRequested { tc_url } => {
                                reconnect_tc_url = tc_url;
                            }
                            RtmpClientEvent::StreamEnded { .. } => {
                                stream_ended = true;
                            }
                            RtmpClientEvent::Connected
                            | RtmpClientEvent::PublishStarted { .. } => {}
                        }
                    }
                    flush_outbound(&mut engine, &mut transport).await?;
                    if stream_ended || engine.phase() == RtmpClientPhase::Closed {
                        break;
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
        let (mut transport, local_addr, peer_addr) = RtmpTransportStream::dial(
            &target,
            &self.config.tls,
            self.config.connect_timeout,
            &mut self.tap,
        )
        .await?;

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
        flush_outbound(&mut engine, &mut transport).await?;

        loop {
            let deadline = engine.poll_timeout();
            let can_publish_frames = engine.is_publishing();
            tokio::select! {
                biased;
                maybe_ctrl = recv_control(&mut control_rx) => {
                    if let Some(ClientControl::Stop) = maybe_ctrl {
                        engine.initiate_close(Instant::now(), &mut self.tap)?;
                        let _ = flush_outbound(&mut engine, &mut transport).await;
                        let _ = transport.shutdown().await;
                        break;
                    }
                }
                _ = wait_deadline(deadline) => {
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
                read_res = transport.read(&mut rx_scratch) => {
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
                    flush_outbound(&mut engine, &mut transport).await?;
                }
                maybe_frame = frames_rx.recv(), if can_publish_frames => {
                    match maybe_frame {
                        Some(frame) => {
                            engine.push_media_frame(Instant::now(), &frame, &mut self.tap)?;
                            flush_outbound(&mut engine, &mut transport).await?;
                        }
                        None => {
                            // Upstream media source finished cleanly -> send FCUnpublish + deleteStream
                            engine.initiate_close(Instant::now(), &mut self.tap)?;
                            flush_outbound(&mut engine, &mut transport).await?;
                            transport.shutdown().await?;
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

async fn flush_outbound(
    engine: &mut RtmpClientEngine,
    transport: &mut RtmpTransportStream,
) -> RtmpClientResult<()> {
    while engine.has_pending_outbound() {
        let written = transport.write(engine.out_buf()).await?;
        if written == 0 {
            return Err(RtmpClientError::UnexpectedEof("socket write returned 0"));
        }
        engine.on_outbound_written(Instant::now(), written);
    }
    transport.flush().await?;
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

async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(d) => sleep_until(d.into()).await,
        None => std::future::pending().await,
    }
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
