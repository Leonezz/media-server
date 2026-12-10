//! Thin single-loop Tokio driver (`RtspClient`) driving [`RtspClientEngine`] over TCP (`rtsp://`),
//! TLS (`rtsps://`), and per-track even/odd UDP RTP/RTCP unicast socket pairs.

use std::{
    collections::VecDeque,
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use client_utils::{
    sink::{ClientControl, MediaSink},
    tap::{NoopTap, TapEvent, TapHandshakeEvent, WireTap},
    tls::{ClientTlsConfig, RustlsClientStream},
};
use codec_common::{
    audio::{AudioCodecCommon, AudioConfig, OpusConfig},
    video::{VideoCodecCommon, VideoConfig, Vp8VideoConfig, Vp9VideoConfig},
};
use rand::Rng;
use rtp_session::clock::ClockAnchor;
use stream_center::gop::MediaFrame;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpStream, UdpSocket},
    sync::mpsc,
    time::{sleep_until, timeout},
};

use crate::{
    engine::{
        RtspClientEngine, RtspClientEngineConfig, RtspClientEvent, RtspClientPhase,
        RtspClientTimeout, RtspNegotiatedTransport, RtspTransportPreference,
    },
    errors::{RtspClientError, RtspClientResult},
    sdp::RtspPublishTracks,
    url::RtspTargetUrl,
};

#[derive(Debug, Clone)]
pub struct RtspClientConfig {
    pub connect_timeout: Duration,
    /// When `engine.transport == UdpWithTcpFallback`, maximum wait after `PLAY` with zero inbound
    /// UDP RTP packets before reconnecting over TCP Interleaved.
    pub udp_media_fallback_timeout: Duration,
    /// Maximum initial probe window used by [`RtspClient::push`] when auto-discovering audio/video
    /// tracks from incoming [`MediaFrame`]s before sending `ANNOUNCE`.
    pub publish_probe_timeout: Duration,
    pub tls: ClientTlsConfig,
    pub engine: RtspClientEngineConfig,
}

impl Default for RtspClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            udp_media_fallback_timeout: Duration::from_secs(3),
            publish_probe_timeout: Duration::from_millis(60),
            tls: ClientTlsConfig::default(),
            engine: RtspClientEngineConfig::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RtspSessionReport {
    pub target: RtspTargetUrl,
    pub local_addr: SocketAddr,
    pub peer_addr: SocketAddr,
    pub session_id: Option<String>,
    pub negotiated_transports: Vec<RtspNegotiatedTransport>,
    pub udp_fell_back_to_tcp: bool,
    pub frames_received: u64,
    pub frames_published: u64,
    pub rtp_packets_received: u64,
    pub rtp_packets_sent: u64,
    pub total_rx_bytes: u64,
    pub total_tx_bytes: u64,
}

enum RtspTransportStream {
    Plain(TcpStream),
    Tls(Box<RustlsClientStream<TcpStream>>),
}

impl RtspTransportStream {
    async fn dial<T: WireTap>(
        target: &RtspTargetUrl,
        tls_cfg: &ClientTlsConfig,
        connect_timeout: Duration,
        tap: &mut T,
    ) -> RtspClientResult<(Self, SocketAddr, SocketAddr)> {
        let t0 = Instant::now();
        let tcp = timeout(
            connect_timeout,
            TcpStream::connect((target.host.as_str(), target.port)),
        )
        .await
        .map_err(|_| RtspClientError::ConnectTimeout(connect_timeout))??;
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
            .map_err(|_| RtspClientError::ConnectTimeout(connect_timeout))??;
            Ok((Self::Tls(Box::new(tls)), local_addr, peer_addr))
        } else {
            Ok((Self::Plain(tcp), local_addr, peer_addr))
        }
    }
}

impl AsyncRead for RtspTransportStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for RtspTransportStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

struct UdpClientTrackSockets {
    track_index: usize,
    rtp_sock: UdpSocket,
    rtcp_sock: UdpSocket,
    connected: bool,
}

pub struct RtspClient<T: WireTap = NoopTap> {
    config: RtspClientConfig,
    tap: T,
}

impl Default for RtspClient<NoopTap> {
    fn default() -> Self {
        Self::new(RtspClientConfig::default())
    }
}

impl RtspClient<NoopTap> {
    pub fn new(config: RtspClientConfig) -> Self {
        Self {
            config,
            tap: NoopTap,
        }
    }
}

impl<T: WireTap> RtspClient<T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> RtspClient<T2> {
        RtspClient {
            config: self.config,
            tap,
        }
    }

    #[inline]
    pub fn config(&self) -> &RtspClientConfig {
        &self.config
    }

    /// Pull (`DESCRIBE -> SETUP -> PLAY`) a live RTSP / RTSPS stream into `sink`.
    pub async fn pull_into_sink<S: MediaSink>(
        self,
        raw_url: &str,
        sink: &mut S,
    ) -> RtspClientResult<RtspSessionReport> {
        self.pull(raw_url, sink, None).await
    }

    /// Pull (`DESCRIBE -> SETUP -> PLAY`) a live RTSP / RTSPS stream into `sink` with optional
    /// runtime [`ClientControl`] (`Stop` -> `TEARDOWN`, `RequestKeyFrame` -> RTCP `PLI`).
    pub async fn pull<S: MediaSink>(
        self,
        raw_url: &str,
        sink: &mut S,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtspClientResult<RtspSessionReport> {
        let target = RtspTargetUrl::parse(raw_url)?;
        self.pull_target(target, sink, control_rx).await
    }

    pub async fn pull_target<S: MediaSink>(
        mut self,
        target: RtspTargetUrl,
        sink: &mut S,
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtspClientResult<RtspSessionReport> {
        let mut engine_cfg = self.config.engine.clone();
        if engine_cfg.base_local_ssrc == RtspClientEngineConfig::default().base_local_ssrc {
            engine_cfg.base_local_ssrc = rand::rng().random();
        }
        let mut forced_tcp_fallback = false;

        loop {
            match self
                .run_pull_once(&target, &engine_cfg, sink, &mut control_rx)
                .await?
            {
                PullAttemptOutcome::Completed(mut report) => {
                    if forced_tcp_fallback {
                        report.udp_fell_back_to_tcp = true;
                    }
                    return Ok(*report);
                }
                PullAttemptOutcome::UdpMediaBlackholeFallback => {
                    tracing::warn!(
                        "no UDP RTP packets arrived within {:?} on {}; falling back to TCP Interleaved",
                        self.config.udp_media_fallback_timeout,
                        target.request_uri
                    );
                    forced_tcp_fallback = true;
                    engine_cfg.transport = RtspTransportPreference::TcpInterleaved;
                }
            }
        }
    }

    async fn run_pull_once<S: MediaSink>(
        &mut self,
        target: &RtspTargetUrl,
        engine_cfg: &RtspClientEngineConfig,
        sink: &mut S,
        control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtspClientResult<PullAttemptOutcome> {
        let (mut transport, local_addr, peer_addr) = RtspTransportStream::dial(
            target,
            &self.config.tls,
            self.config.connect_timeout,
            &mut self.tap,
        )
        .await?;

        let mut engine = RtspClientEngine::new_play(
            target.clone(),
            peer_addr.ip(),
            engine_cfg.clone(),
            ClockAnchor::now(),
            Instant::now(),
        );

        let mut udp_sockets: Vec<UdpClientTrackSockets> = Vec::new();
        let mut negotiated_transports: Vec<RtspNegotiatedTransport> = Vec::new();
        let mut udp_fell_back_to_tcp = false;
        let mut play_started_at: Option<Instant> = None;
        let mut tcp_scratch = vec![0u8; 16 * 1024];
        let mut udp_scratch = vec![0u8; 2048];

        drain_engine_events(
            &mut engine,
            local_addr.ip(),
            &mut udp_sockets,
            &mut negotiated_transports,
            &mut udp_fell_back_to_tcp,
            &mut play_started_at,
            Some(sink),
            &mut self.tap,
        )
        .await?;
        flush_all_outbound(&mut engine, &mut transport, &udp_sockets).await?;

        loop {
            let deadline = engine.poll_timeout();
            let udp_blackhole_deadline = if engine_cfg.transport
                == RtspTransportPreference::UdpWithTcpFallback
                && engine.is_using_udp()
                && engine.is_playing()
                && engine.rtp_packets_received() == 0
            {
                play_started_at.map(|t| t + self.config.udp_media_fallback_timeout)
            } else {
                None
            };
            let has_udp = !udp_sockets.is_empty();

            tokio::select! {
                biased;
                maybe_ctrl = recv_control(control_rx) => {
                    match maybe_ctrl {
                        Some(ClientControl::Stop) => {
                            graceful_teardown(&mut engine, &mut transport, &udp_sockets, &mut tcp_scratch, &mut self.tap).await;
                            break;
                        }
                        Some(ClientControl::RequestKeyFrame) => {
                            engine.request_keyframe(Instant::now(), random_rtcp_jitter(), &mut self.tap)?;
                            flush_all_outbound(&mut engine, &mut transport, &udp_sockets).await?;
                        }
                        Some(ClientControl::SelectLayer(_)) | None => {}
                    }
                }
                _ = wait_deadline(udp_blackhole_deadline) => {
                    graceful_teardown(&mut engine, &mut transport, &udp_sockets, &mut tcp_scratch, &mut self.tap).await;
                    return Ok(PullAttemptOutcome::UdpMediaBlackholeFallback);
                }
                _ = wait_deadline(deadline) => {
                    let now = Instant::now();
                    if let Some(kind) = engine.handle_timeout(now, random_rtcp_jitter(), &mut self.tap)? {
                        return Err(timeout_to_err(kind, engine_cfg));
                    }
                    drain_engine_events(
                        &mut engine,
                        local_addr.ip(),
                        &mut udp_sockets,
                        &mut negotiated_transports,
                        &mut udp_fell_back_to_tcp,
                        &mut play_started_at,
                        Some(sink),
                        &mut self.tap,
                    )
                    .await?;
                    flush_all_outbound(&mut engine, &mut transport, &udp_sockets).await?;
                }
                udp_res = recv_any_udp(&udp_sockets, &mut udp_scratch), if has_udp => {
                    let (track_index, is_rtcp, len) = udp_res?;
                    let now = Instant::now();
                    engine.handle_udp_datagram(now, track_index, is_rtcp, &udp_scratch[..len], &mut self.tap)?;
                    drain_engine_events(
                        &mut engine,
                        local_addr.ip(),
                        &mut udp_sockets,
                        &mut negotiated_transports,
                        &mut udp_fell_back_to_tcp,
                        &mut play_started_at,
                        Some(sink),
                        &mut self.tap,
                    )
                    .await?;
                    flush_all_outbound(&mut engine, &mut transport, &udp_sockets).await?;
                }
                tcp_res = transport.read(&mut tcp_scratch) => {
                    let n = tcp_res?;
                    if n == 0 {
                        if !engine.is_playing() && engine.phase() != RtspClientPhase::Closed {
                            return Err(RtspClientError::UnexpectedEof("rtsp play negotiation"));
                        }
                        while let Some((track_index, is_rtcp, len)) =
                            try_recv_any_udp(&udp_sockets, &mut udp_scratch)
                        {
                            engine.handle_udp_datagram(
                                Instant::now(),
                                track_index,
                                is_rtcp,
                                &udp_scratch[..len],
                                &mut self.tap,
                            )?;
                        }
                        drain_engine_events(
                            &mut engine,
                            local_addr.ip(),
                            &mut udp_sockets,
                            &mut negotiated_transports,
                            &mut udp_fell_back_to_tcp,
                            &mut play_started_at,
                            Some(sink),
                            &mut self.tap,
                        )
                        .await?;
                        break;
                    }
                    let now = Instant::now();
                    engine.feed_inbound(now, &tcp_scratch[..n]);
                    drain_engine_events(
                        &mut engine,
                        local_addr.ip(),
                        &mut udp_sockets,
                        &mut negotiated_transports,
                        &mut udp_fell_back_to_tcp,
                        &mut play_started_at,
                        Some(sink),
                        &mut self.tap,
                    )
                    .await?;
                    flush_all_outbound(&mut engine, &mut transport, &udp_sockets).await?;
                    if engine.phase() == RtspClientPhase::Closed {
                        break;
                    }
                }
            }
        }

        Ok(PullAttemptOutcome::Completed(Box::new(RtspSessionReport {
            target: target.clone(),
            local_addr,
            peer_addr,
            session_id: engine.session_id().map(str::to_owned),
            negotiated_transports,
            udp_fell_back_to_tcp,
            frames_received: engine.frames_received(),
            frames_published: engine.frames_published(),
            rtp_packets_received: engine.rtp_packets_received(),
            rtp_packets_sent: engine.rtp_packets_sent(),
            total_rx_bytes: engine.total_rx_bytes(),
            total_tx_bytes: engine.total_tx_bytes(),
        })))
    }

    /// Push (`ANNOUNCE -> SETUP;mode=RECORD -> RECORD`) live [`MediaFrame`]s from `frames_rx`,
    /// automatically probing initial [`RtspPublishTracks`] from incoming config/media frames.
    pub async fn push(
        self,
        raw_url: &str,
        frames_rx: &mut mpsc::Receiver<MediaFrame>,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtspClientResult<RtspSessionReport> {
        let target = RtspTargetUrl::parse(raw_url)?;
        let (tracks, staged) =
            probe_initial_publish_tracks(frames_rx, self.config.publish_probe_timeout).await?;
        self.push_target_inner(target, tracks, staged, frames_rx, control_rx)
            .await
    }

    /// Push (`ANNOUNCE -> SETUP;mode=RECORD -> RECORD`) with explicitly specified [`RtspPublishTracks`].
    pub async fn push_with_tracks(
        self,
        raw_url: &str,
        tracks: RtspPublishTracks,
        frames_rx: &mut mpsc::Receiver<MediaFrame>,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtspClientResult<RtspSessionReport> {
        let target = RtspTargetUrl::parse(raw_url)?;
        self.push_target_inner(target, tracks, VecDeque::new(), frames_rx, control_rx)
            .await
    }

    async fn push_target_inner(
        mut self,
        target: RtspTargetUrl,
        tracks: RtspPublishTracks,
        mut staged_frames: VecDeque<MediaFrame>,
        frames_rx: &mut mpsc::Receiver<MediaFrame>,
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtspClientResult<RtspSessionReport> {
        let (mut transport, local_addr, peer_addr) = RtspTransportStream::dial(
            &target,
            &self.config.tls,
            self.config.connect_timeout,
            &mut self.tap,
        )
        .await?;

        let mut engine_cfg = self.config.engine.clone();
        if engine_cfg.base_local_ssrc == RtspClientEngineConfig::default().base_local_ssrc {
            engine_cfg.base_local_ssrc = rand::rng().random();
        }

        let mut engine = RtspClientEngine::new_publish(
            target.clone(),
            peer_addr.ip(),
            &tracks,
            engine_cfg.clone(),
            ClockAnchor::now(),
            Instant::now(),
        )?;

        let mut udp_sockets: Vec<UdpClientTrackSockets> = Vec::new();
        let mut negotiated_transports: Vec<RtspNegotiatedTransport> = Vec::new();
        let mut udp_fell_back_to_tcp = false;
        let mut record_started_at: Option<Instant> = None;
        let mut tcp_scratch = vec![0u8; 8 * 1024];
        let mut udp_scratch = vec![0u8; 2048];

        drain_engine_events::<DummySink, T>(
            &mut engine,
            local_addr.ip(),
            &mut udp_sockets,
            &mut negotiated_transports,
            &mut udp_fell_back_to_tcp,
            &mut record_started_at,
            None,
            &mut self.tap,
        )
        .await?;
        flush_all_outbound(&mut engine, &mut transport, &udp_sockets).await?;

        loop {
            if engine.is_recording() && !staged_frames.is_empty() {
                let now = Instant::now();
                while let Some(frame) = staged_frames.pop_front() {
                    engine.push_media_frame(now, frame, &mut self.tap)?;
                }
                flush_all_outbound(&mut engine, &mut transport, &udp_sockets).await?;
            }

            let deadline = engine.poll_timeout();
            let can_publish = engine.is_recording();
            let has_udp = !udp_sockets.is_empty();

            tokio::select! {
                biased;
                maybe_ctrl = recv_control(&mut control_rx) => {
                    if let Some(ClientControl::Stop) = maybe_ctrl {
                        graceful_teardown(&mut engine, &mut transport, &udp_sockets, &mut tcp_scratch, &mut self.tap).await;
                        break;
                    }
                }
                _ = wait_deadline(deadline) => {
                    let now = Instant::now();
                    if let Some(kind) = engine.handle_timeout(now, random_rtcp_jitter(), &mut self.tap)? {
                        return Err(timeout_to_err(kind, &engine_cfg));
                    }
                    flush_all_outbound(&mut engine, &mut transport, &udp_sockets).await?;
                }
                udp_res = recv_any_udp(&udp_sockets, &mut udp_scratch), if has_udp => {
                    let (track_index, is_rtcp, len) = udp_res?;
                    let now = Instant::now();
                    engine.handle_udp_datagram(now, track_index, is_rtcp, &udp_scratch[..len], &mut self.tap)?;
                    drain_engine_events::<DummySink, T>(
                        &mut engine,
                        local_addr.ip(),
                        &mut udp_sockets,
                        &mut negotiated_transports,
                        &mut udp_fell_back_to_tcp,
                        &mut record_started_at,
                        None,
                        &mut self.tap,
                    )
                    .await?;
                    flush_all_outbound(&mut engine, &mut transport, &udp_sockets).await?;
                }
                tcp_res = transport.read(&mut tcp_scratch) => {
                    let n = tcp_res?;
                    if n == 0 {
                        if !engine.is_recording() {
                            return Err(RtspClientError::UnexpectedEof("rtsp publish negotiation"));
                        }
                        return Err(RtspClientError::UnexpectedEof("active rtsp publish stream"));
                    }
                    let now = Instant::now();
                    engine.feed_inbound(now, &tcp_scratch[..n]);
                    drain_engine_events::<DummySink, T>(
                        &mut engine,
                        local_addr.ip(),
                        &mut udp_sockets,
                        &mut negotiated_transports,
                        &mut udp_fell_back_to_tcp,
                        &mut record_started_at,
                        None,
                        &mut self.tap,
                    )
                    .await?;
                    flush_all_outbound(&mut engine, &mut transport, &udp_sockets).await?;
                    if engine.phase() == RtspClientPhase::Closed {
                        break;
                    }
                }
                maybe_frame = frames_rx.recv(), if can_publish => {
                    match maybe_frame {
                        Some(frame) => {
                            engine.push_media_frame(Instant::now(), frame, &mut self.tap)?;
                            flush_all_outbound(&mut engine, &mut transport, &udp_sockets).await?;
                        }
                        None => {
                            graceful_teardown(&mut engine, &mut transport, &udp_sockets, &mut tcp_scratch, &mut self.tap).await;
                            break;
                        }
                    }
                }
            }
        }

        Ok(RtspSessionReport {
            target,
            local_addr,
            peer_addr,
            session_id: engine.session_id().map(str::to_owned),
            negotiated_transports,
            udp_fell_back_to_tcp,
            frames_received: engine.frames_received(),
            frames_published: engine.frames_published(),
            rtp_packets_received: engine.rtp_packets_received(),
            rtp_packets_sent: engine.rtp_packets_sent(),
            total_rx_bytes: engine.total_rx_bytes(),
            total_tx_bytes: engine.total_tx_bytes(),
        })
    }
}

enum PullAttemptOutcome {
    Completed(Box<RtspSessionReport>),
    UdpMediaBlackholeFallback,
}

struct DummySink;

impl MediaSink for DummySink {
    async fn send_frame(
        &mut self,
        _item: client_utils::sink::SequencedMediaFrame,
    ) -> client_utils::errors::ClientUtilsResult<()> {
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn drain_engine_events<S: MediaSink, T: WireTap>(
    engine: &mut RtspClientEngine,
    local_bind_ip: IpAddr,
    udp_sockets: &mut Vec<UdpClientTrackSockets>,
    negotiated_transports: &mut Vec<RtspNegotiatedTransport>,
    udp_fell_back_to_tcp: &mut bool,
    started_at: &mut Option<Instant>,
    mut sink: Option<&mut S>,
    tap: &mut T,
) -> RtspClientResult<()> {
    while let Some(ev) = engine.step(Instant::now(), tap)? {
        match ev {
            RtspClientEvent::NeedUdpPorts { track_index } => {
                let (rtp_sock, rtcp_sock) = bind_even_odd_udp_pair(local_bind_ip).await?;
                let rtp_local = rtp_sock.local_addr()?;
                let rtcp_local = rtcp_sock.local_addr()?;
                udp_sockets.push(UdpClientTrackSockets {
                    track_index,
                    rtp_sock,
                    rtcp_sock,
                    connected: false,
                });
                engine.provide_udp_ports(
                    Instant::now(),
                    track_index,
                    (rtp_local, rtcp_local),
                    tap,
                )?;
            }
            RtspClientEvent::UdpFallbackToTcp { track_index } => {
                *udp_fell_back_to_tcp = true;
                udp_sockets.retain(|s| s.track_index != track_index);
            }
            RtspClientEvent::TrackSetupCompleted {
                track_index,
                transport,
                ..
            } => {
                if let RtspNegotiatedTransport::UdpUnicast {
                    remote_rtp,
                    remote_rtcp,
                    ..
                } = transport
                    && let Some(entry) = udp_sockets
                        .iter_mut()
                        .find(|s| s.track_index == track_index)
                {
                    entry.rtp_sock.connect(remote_rtp).await?;
                    entry.rtcp_sock.connect(remote_rtcp).await?;
                    entry.connected = true;
                }
                negotiated_transports.push(transport);
            }
            RtspClientEvent::PlayStarted { .. } | RtspClientEvent::PublishStarted { .. } => {
                *started_at = Some(Instant::now());
            }
            RtspClientEvent::MediaFrame(item) => {
                if let Some(ref mut s) = sink {
                    s.send_frame(item).await?;
                }
            }
            RtspClientEvent::KeyFrameRequested | RtspClientEvent::TeardownCompleted => {}
        }
    }
    Ok(())
}

async fn graceful_teardown<T: WireTap>(
    engine: &mut RtspClientEngine,
    transport: &mut RtspTransportStream,
    udp_sockets: &[UdpClientTrackSockets],
    tcp_scratch: &mut [u8],
    tap: &mut T,
) {
    if engine.initiate_teardown(Instant::now(), tap).is_ok() {
        let _ = flush_all_outbound(engine, transport, udp_sockets).await;
        let _ = timeout(Duration::from_secs(2), async {
            while engine.phase() == RtspClientPhase::WaitingTeardown {
                match transport.read(tcp_scratch).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        engine.feed_inbound(Instant::now(), &tcp_scratch[..n]);
                        while let Ok(Some(_)) = engine.step(Instant::now(), tap) {}
                    }
                }
            }
        })
        .await;
    }
    let _ = transport.shutdown().await;
}

async fn flush_all_outbound(
    engine: &mut RtspClientEngine,
    transport: &mut RtspTransportStream,
    udp_sockets: &[UdpClientTrackSockets],
) -> RtspClientResult<()> {
    while let Some(dgram) = engine.pop_outbound_udp() {
        if let Some(entry) = udp_sockets
            .iter()
            .find(|s| s.track_index == dgram.track_index)
        {
            let sock = if dgram.is_rtcp {
                &entry.rtcp_sock
            } else {
                &entry.rtp_sock
            };
            if entry.connected {
                let _ = sock.send(&dgram.payload).await;
            } else {
                let _ = sock.send_to(&dgram.payload, dgram.remote_addr).await;
            }
        }
    }

    while engine.has_pending_outbound() {
        let written = transport.write(engine.out_buf()).await?;
        if written == 0 {
            return Err(RtspClientError::UnexpectedEof("rtsp tcp write returned 0"));
        }
        engine.on_outbound_written(Instant::now(), written);
    }
    transport.flush().await?;
    Ok(())
}

async fn bind_even_odd_udp_pair(local_ip: IpAddr) -> RtspClientResult<(UdpSocket, UdpSocket)> {
    for _ in 0..48 {
        let candidate_even: u16 = (rand::rng().random_range(10_000u16..65_000u16)) & !1;
        let Ok(rtp_sock) = UdpSocket::bind(SocketAddr::new(local_ip, candidate_even)).await else {
            continue;
        };
        let Ok(rtcp_sock) = UdpSocket::bind(SocketAddr::new(local_ip, candidate_even + 1)).await
        else {
            continue;
        };
        return Ok((rtp_sock, rtcp_sock));
    }
    Err(RtspClientError::Io(io::Error::other(
        "failed to bind consecutive even/odd local UDP RTP/RTCP ports",
    )))
}

async fn recv_any_udp(
    udp_sockets: &[UdpClientTrackSockets],
    buf: &mut [u8],
) -> io::Result<(usize, bool, usize)> {
    std::future::poll_fn(|cx| {
        if udp_sockets.is_empty() {
            return Poll::Pending;
        }
        for item in udp_sockets {
            if !item.connected {
                continue;
            }
            let mut rb = ReadBuf::new(buf);
            if let Poll::Ready(res) = item.rtp_sock.poll_recv(cx, &mut rb) {
                res?;
                return Poll::Ready(Ok((item.track_index, false, rb.filled().len())));
            }
            let mut rb = ReadBuf::new(buf);
            if let Poll::Ready(res) = item.rtcp_sock.poll_recv(cx, &mut rb) {
                res?;
                return Poll::Ready(Ok((item.track_index, true, rb.filled().len())));
            }
        }
        Poll::Pending
    })
    .await
}

fn try_recv_any_udp(
    udp_sockets: &[UdpClientTrackSockets],
    buf: &mut [u8],
) -> Option<(usize, bool, usize)> {
    for item in udp_sockets {
        if !item.connected {
            continue;
        }
        if let Ok(len) = item.rtp_sock.try_recv(buf) {
            return Some((item.track_index, false, len));
        }
        if let Ok(len) = item.rtcp_sock.try_recv(buf) {
            return Some((item.track_index, true, len));
        }
    }
    None
}

async fn probe_initial_publish_tracks(
    frames_rx: &mut mpsc::Receiver<MediaFrame>,
    probe_timeout: Duration,
) -> RtspClientResult<(RtspPublishTracks, VecDeque<MediaFrame>)> {
    let mut staged = VecDeque::new();
    let mut tracks = RtspPublishTracks::default();
    let mut expected_video: Option<bool> = None;
    let mut expected_audio: Option<bool> = None;
    let mut probe_deadline: Option<Instant> = None;

    loop {
        let recv_fut = async {
            match probe_deadline {
                Some(dl) => timeout(
                    dl.saturating_duration_since(Instant::now()),
                    frames_rx.recv(),
                )
                .await
                .ok(),
                None => Some(frames_rx.recv().await),
            }
        };

        let Some(maybe_frame) = recv_fut.await else {
            break;
        };
        let Some(frame) = maybe_frame else {
            break;
        };

        match &frame {
            MediaFrame::Metadata { metadata, .. } => {
                expected_video = Some(metadata.video_codec.is_some());
                expected_audio = Some(metadata.audio_codec.is_some());
            }
            MediaFrame::VideoConfig { config, .. } => {
                if tracks.video.is_none() {
                    tracks.video = Some((**config).clone());
                }
            }
            MediaFrame::AudioConfig { config, .. } => {
                if tracks.audio.is_none() {
                    tracks.audio = Some((**config).clone());
                }
            }
            MediaFrame::Video { frame_info, .. } => {
                if tracks.video.is_none() {
                    match frame_info.codec_id {
                        VideoCodecCommon::VP8 => {
                            tracks.video = Some(VideoConfig::Vp8(Vp8VideoConfig::default()));
                        }
                        VideoCodecCommon::VP9 => {
                            tracks.video = Some(VideoConfig::Vp9(Vp9VideoConfig::default()));
                        }
                        _ => {}
                    }
                }
            }
            MediaFrame::Audio { frame_info, .. } => {
                if tracks.audio.is_none() && frame_info.codec_id == AudioCodecCommon::OPUS {
                    tracks.audio = Some(AudioConfig::Opus(OpusConfig::default()));
                }
            }
        }

        staged.push_back(frame);

        if tracks.video.is_some() && tracks.audio.is_some() {
            break;
        }
        let video_satisfied = expected_video.is_some_and(|want| !want || tracks.video.is_some());
        let audio_satisfied = expected_audio.is_some_and(|want| !want || tracks.audio.is_some());
        if video_satisfied && audio_satisfied && !tracks.is_empty() {
            break;
        }
        if !tracks.is_empty() && probe_deadline.is_none() {
            if probe_timeout.is_zero() {
                break;
            }
            probe_deadline = Some(Instant::now() + probe_timeout);
        }
    }

    if tracks.is_empty() {
        return Err(RtspClientError::NoSupportedMediaTracks);
    }
    Ok((tracks, staged))
}

fn timeout_to_err(kind: RtspClientTimeout, cfg: &RtspClientEngineConfig) -> RtspClientError {
    match kind {
        RtspClientTimeout::ReadIdle => RtspClientError::ReadIdleTimeout(cfg.read_timeout),
        RtspClientTimeout::WriteStall => RtspClientError::WriteStallTimeout(cfg.write_timeout),
    }
}

fn random_rtcp_jitter() -> f64 {
    rand::rng().random_range(0.5f64..1.5f64)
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
