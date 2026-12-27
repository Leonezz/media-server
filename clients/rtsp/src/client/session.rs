//! Shared RTSP dialog driver. A UDP fallback creates a fresh connection and
//! fresh transport state while keeping the same sink, control channel and tap.
use std::{
    future::ready,
    net::SocketAddr,
    time::{Duration, Instant},
};

use client_utils::{
    dial::{
        ConnectedStream, Dialer, PendingWrite, TransportStream, wait_deadline, wait_protocol_timer,
        write_step,
    },
    errors::{ClientUtilsError, ClientUtilsResult},
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SequencedMediaFrame,
        settle_delivery,
    },
    tap::WireTap,
};
use media_core::MediaFrame;
use rand::Rng;
use rtp_session::clock::ClockAnchor;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
    time::timeout,
};
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure, reason};

use super::{
    RtspClient, RtspClientConfig, RtspSessionReport,
    transport::{UdpTracks, flush_all_outbound},
};
use crate::{
    engine::{
        RtspClientEngine, RtspClientEngineConfig, RtspClientEvent, RtspClientPhase,
        RtspClientTimeout, RtspNegotiatedTransport, RtspTransportPreference,
    },
    errors::{RtspClientError, RtspClientResult},
    sdp::{RtspPresentationPlan, RtspPublishTracks},
    url::RtspTargetUrl,
};

pub(super) trait Media: Send {
    fn tracks(&self) -> Option<&RtspPublishTracks> {
        None
    }

    fn preflight_publish(
        &mut self,
        _plan: &RtspPresentationPlan,
        _config: &RtspClientEngineConfig,
    ) -> impl Future<Output = RtspClientResult<()>> + Send {
        ready(Ok(()))
    }

    fn progress(&mut self) -> impl Future<Output = RtspClientResult<MediaProgress>> + Send;
    fn can_accept(&self, _item: &SequencedMediaFrame) -> bool {
        true
    }
    fn deliver(&mut self, _item: SequencedMediaFrame) -> RtspClientResult<()> {
        Ok(())
    }
    fn set_video_track(&mut self, _active: bool) {}
    fn request_keyframe(&mut self) {}
    fn finish(&mut self) -> impl Future<Output = ClientUtilsResult<()>> + Send {
        ready(Ok(()))
    }
}

pub(super) enum MediaProgress {
    Frame(Box<MediaFrame>),
    Advanced,
    Keyframe,
    End,
}
impl<S: FrameSink> Media for DeliveryDriver<S> {
    fn set_video_track(&mut self, active: bool) {
        DeliveryDriver::set_video_track(self, active);
    }
    fn can_accept(&self, item: &SequencedMediaFrame) -> bool {
        DeliveryDriver::can_accept(self, item)
    }
    fn deliver(&mut self, item: SequencedMediaFrame) -> RtspClientResult<()> {
        Ok(self.offer(item)?)
    }
    async fn progress(&mut self) -> RtspClientResult<MediaProgress> {
        Ok(match self.progress().await? {
            DeliveryProgress::ConsumerClosed => MediaProgress::End,
            DeliveryProgress::Advanced => MediaProgress::Advanced,
            DeliveryProgress::RequestKeyframe => MediaProgress::Keyframe,
        })
    }
    async fn finish(&mut self) -> ClientUtilsResult<()> {
        self.drain(false).await
    }
}

enum Exit {
    Complete,
    RetryOverTcp,
}

enum DriveBreak {
    InputEnded,
    Cancelled,
    Stopped,
    MediaEnd,
    RetryOverTcp,
}

struct Session<S = TransportStream> {
    engine: RtspClientEngine,
    reader: tokio::io::ReadHalf<S>,
    tcp: tokio::io::WriteHalf<S>,
    udp: UdpTracks,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    negotiated: Vec<RtspNegotiatedTransport>,
    video_setup: bool,
    fell_back: bool,
    pending: Option<SequencedMediaFrame>,
    play_started: Option<Instant>,
    setup_deadline: Instant,
    tcp_unclean: bool,
    keepalive_failures: yams_diagnostics::FailureCount,
    multicast_interface: std::net::Ipv4Addr,
}

impl<T: WireTap> RtspClient<T> {
    // Prove Send here while Media is generic. Both pull and push borrow their
    // media endpoints and controls across awaits in a spawned task.
    pub(super) fn run_session(
        mut self,
        target: RtspTargetUrl,
        mut media: impl Media,
        mut controls: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> impl Future<Output = RtspClientResult<RtspSessionReport>> + Send {
        if self.config.engine.base_local_ssrc == RtspClientEngineConfig::default().base_local_ssrc {
            self.config.engine.base_local_ssrc = rand::rng().random();
        }
        async move {
            self.validate_target(&target)?;
            let mut forced_tcp = false;
            loop {
                let mut session = self
                    .config
                    .session
                    .setup(
                        &mut controls,
                        Box::pin(Session::connect(
                            &target,
                            &self.config,
                            &mut media,
                            &mut self.tap,
                        )),
                    )
                    .await?;
                let exit =
                    Box::pin(session.drive(&self.config, &mut self.tap, &mut media, &mut controls))
                        .await;
                let exit = match exit {
                    Ok(exit) => exit,
                    Err(error) => {
                        if session.can_teardown_on_error(&error) {
                            let mut scratch = vec![0; 8192];
                            Box::pin(session.teardown(
                                &self.config,
                                &mut scratch,
                                &mut self.tap,
                                &mut controls,
                            ))
                            .await;
                        }
                        return Err(error);
                    }
                };
                match exit {
                    Exit::Complete => return Ok(session.report(target, forced_tcp)),
                    Exit::RetryOverTcp => {
                        media.set_video_track(false);
                        tracing::warn!(
                            "no UDP RTP packets arrived within {:?}, falling back to TCP Interleaved",
                            self.config.udp_media_fallback_timeout
                        );
                        forced_tcp = true;
                        self.config.engine.transport = RtspTransportPreference::TcpInterleaved;
                    }
                }
            }
        }
    }
}

impl Session<TransportStream> {
    async fn connect<T: WireTap>(
        target: &RtspTargetUrl,
        config: &RtspClientConfig,
        media: &mut impl Media,
        tap: &mut T,
    ) -> RtspClientResult<Self> {
        let publish_plan = media
            .tracks()
            .map(|tracks| RtspClientEngine::prepare_publish(target, tracks, &config.engine))
            .transpose()?;
        if let Some(plan) = &publish_plan {
            media.preflight_publish(plan, &config.engine).await?;
        }
        let ConnectedStream {
            stream: tcp,
            local_addr,
            peer_addr,
            setup_deadline,
        } = Dialer::new(config.connect_timeout, target.is_tls.then_some(&config.tls))
            .connect(&target.host, target.port, tap)
            .await?;
        let now = now_std();
        let anchor = ClockAnchor::now();
        let engine = RtspClientEngine::from_publish_plan(
            target.clone(),
            peer_addr.ip(),
            publish_plan,
            config.engine.clone(),
            anchor,
            now,
        );
        let (reader, tcp) = tokio::io::split(tcp);
        Ok(Self {
            engine,
            reader,
            tcp,
            udp: UdpTracks::default(),
            local_addr,
            peer_addr,
            negotiated: Vec::new(),
            video_setup: false,
            fell_back: false,
            pending: None,
            play_started: None,
            setup_deadline,
            tcp_unclean: false,
            keepalive_failures: Default::default(),
            multicast_interface: config.multicast_interface,
        })
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Session<S> {
    fn report(self, mut target: RtspTargetUrl, forced_tcp: bool) -> RtspSessionReport {
        target.url_credentials = None;
        target.request_uri.set_path("");
        target.request_uri.set_query(None);
        target.request_uri.set_fragment(None);
        let engine = self.engine;
        RtspSessionReport {
            target,
            local_addr: self.local_addr,
            peer_addr: self.peer_addr,
            session_established: engine.session_established(),
            negotiated_transports: self.negotiated,
            udp_fell_back_to_tcp: self.fell_back || forced_tcp,
            frames_received: engine.frames_received(),
            frames_published: engine.frames_published(),
            rtp_packets_received: engine.rtp_packets_received(),
            rtp_packets_sent: engine.rtp_packets_sent(),
            total_rx_bytes: engine.total_rx_bytes(),
            total_tx_bytes: engine.total_tx_bytes(),
        }
    }

    fn fallback_deadline(&self, config: &RtspClientConfig) -> Option<Instant> {
        if config.engine.transport == RtspTransportPreference::UdpWithTcpFallback
            && self.engine.is_using_udp()
            && self.engine.is_playing()
            && self.engine.rtp_packets_received() == 0
        {
            self.play_started
                .and_then(|t| t.checked_add(config.udp_media_fallback_timeout))
        } else {
            None
        }
    }

    async fn drive<T: WireTap>(
        &mut self,
        config: &RtspClientConfig,
        tap: &mut T,
        media: &mut impl Media,
        controls: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtspClientResult<Exit> {
        let publishing = media.tracks().is_some();
        let mut tcp_scratch = vec![0u8; if publishing { 8192 } else { 16384 }];
        let input = self
            .drive_transport(config, tap, media, controls, &mut tcp_scratch)
            .await;
        let exit = match input {
            Ok(DriveBreak::Cancelled) => return Err(ClientUtilsError::Cancelled.into()),
            Ok(DriveBreak::InputEnded) | Err(_) if !publishing => {
                let drained = config.session.until_stopped(controls, media.finish()).await;
                settle_delivery("rtsp.drain", input.map(drop), drained)?;
                return Ok(Exit::Complete);
            }
            Err(error) => return Err(error),
            Ok(DriveBreak::InputEnded) => return Ok(Exit::Complete),
            Ok(DriveBreak::Stopped) => Exit::Complete,
            Ok(DriveBreak::MediaEnd) => {
                if publishing {
                    self.flush_media_outbound(config, controls).await?;
                }
                Exit::Complete
            }
            Ok(DriveBreak::RetryOverTcp) => Exit::RetryOverTcp,
        };
        if self.can_teardown_cleanly() {
            self.teardown(config, &mut tcp_scratch, tap, controls).await;
        }
        if config.session.cancellation.is_cancelled() {
            return Err(ClientUtilsError::Cancelled.into());
        }
        Ok(exit)
    }

    async fn drive_transport<T: WireTap>(
        &mut self,
        config: &RtspClientConfig,
        tap: &mut T,
        media: &mut impl Media,
        controls: &mut Option<&mut mpsc::Receiver<ClientControl>>,
        tcp_scratch: &mut [u8],
    ) -> RtspClientResult<DriveBreak> {
        let publishing = media.tracks().is_some();
        let mut udp_scratch = vec![0u8; 2048];

        let mut flush = PendingWrite::default();
        let mut datagram = PendingWrite::default();
        let write_timeout = config.engine.write_timeout;
        let mut tcp_eof = false;
        let mut udp_drained = false;
        let mut ingest_finished = false;
        let reason = loop {
            if config.session.cancellation.is_cancelled() {
                break DriveBreak::Cancelled;
            }
            self.drain_events(media, tap).await?;
            let reading = self.pending.is_none();
            if reading && tcp_eof && !ingest_finished {
                if !udp_drained
                    && let Some((index, is_rtcp, n)) = self.udp.try_receive(&mut udp_scratch)?
                {
                    self.engine.handle_udp_datagram(
                        now_std(),
                        index,
                        is_rtcp,
                        &udp_scratch[..n],
                        tap,
                    )?;
                } else {
                    // Feed complete tail AUs through the same event and
                    // backpressure path before closing the delivery driver.
                    udp_drained = true;
                    ingest_finished = self.engine.finish_ingest(now_std(), tap);
                }
                continue;
            }
            if reading && (tcp_eof || self.engine.phase() == RtspClientPhase::Closed) {
                break DriveBreak::InputEnded;
            }

            if self.engine.has_pending_udp() {
                datagram.start();
            }
            let effective_deadline = if tcp_eof {
                None
            } else {
                self.engine.poll_timeout()
            };
            let is_ready = if publishing {
                self.engine.is_recording()
            } else {
                self.engine.is_playing()
            };
            let setup = (!is_ready && !tcp_eof).then_some(self.setup_deadline);
            let fallback = if tcp_eof {
                None
            } else {
                self.fallback_deadline(config)
            };
            // A queued Stop takes precedence over accepting or resuming a
            // sample. Keep socket reads, partial writes and timers fair.
            let control_pending = controls.as_deref().is_some_and(|rx| !rx.is_empty());
            let can_publish = !control_pending
                && self.engine.is_recording()
                && !flush.is_pending()
                && !self.engine.has_pending_sample()
                && !self.engine.has_pending_outbound()
                && !self.engine.has_pending_udp();
            tokio::select! {
                _ = config.session.cancellation.cancelled() => break DriveBreak::Cancelled,
                _ = datagram.stalled(write_timeout), if datagram.is_pending() => {
                    self.tcp_unclean = true;
                    return Err(RtspClientError::WriteStallTimeout(write_timeout));
                }
                _ = flush.stalled(write_timeout), if flush.is_pending() && !self.engine.has_pending_outbound() => {
                    self.tcp_unclean = true;
                    return Err(RtspClientError::WriteStallTimeout(write_timeout));
                }
                result = write_step(&mut self.tcp, self.engine.out_buf()), if self.engine.has_pending_outbound() || flush.is_pending() => {
                    let written = match result {
                        Ok(w) => w,
                        Err(err) => {
                            self.tcp_unclean = true;
                            return Err(err.into());
                        }
                    };
                    flush.complete();
                    if let Some(n) = written {
                        self.engine.on_outbound_written(now_std(), n);
                        flush.start();
                    }
                }
                sent = self.udp.send(self.engine.pending_udp()), if self.engine.has_pending_udp() => {
                    sent?;
                    self.engine.pop_outbound_udp();
                    datagram.complete();
                }
                ctrl = recv_control(controls) => match ctrl {
                    ClientControl::Stop => break DriveBreak::Stopped,
                    ClientControl::RequestKeyFrame if !publishing => {
                        self.engine.request_keyframe(now_std(), random_rtcp_jitter(), tap)?;
                    }
                    _ => continue,
                },
                _ = wait_deadline(fallback) => break DriveBreak::RetryOverTcp,
                timer = wait_protocol_timer(effective_deadline, setup) => {
                    timer?;
                    if let Some(kind) = self.engine.handle_timeout(now_std(), random_rtcp_jitter(), tap)? {
                        return Err(timeout_to_err(kind, &config.engine));
                    }
                }
                result = self.udp.receive(&mut udp_scratch), if reading => {
                    let (index, is_rtcp, n) = result?;
                    self.engine.handle_udp_datagram(now_std(), index, is_rtcp, &udp_scratch[..n], tap)?;
                }
                result = self.reader.read(tcp_scratch), if reading && !tcp_eof => {
                    let n = match result {
                        Ok(n) => n,
                        Err(err) => {
                            self.tcp_unclean = true;
                            return Err(err.into());
                        }
                    };
                    if n == 0 {
                        self.tcp_unclean = true;
                        if publishing {
                            return Err(RtspClientError::UnexpectedEof(if self.engine.is_recording() {
                                "publishing"
                            } else { "publish_negotiation" }));
                        }
                        self.engine.finish_play_input()?;
                        tcp_eof = true;
                        continue;
                    }
                    self.engine.feed_inbound(now_std(), &tcp_scratch[..n]);
                }
                // The next source frame (including EOF) cannot overtake a
                // partially submitted sample. Re-enter select after each batch.
                _ = ready(()), if !control_pending && self.engine.can_resume_egress() => {
                    self.engine.resume_egress(now_std(), tap)?;
                    tokio::task::yield_now().await;
                }
                result = media.progress(), if !publishing || can_publish => {
                    match result? {
                        MediaProgress::End => break DriveBreak::MediaEnd,
                        MediaProgress::Frame(frame) => self.engine.push_media_frame(now_std(), *frame, tap)?,
                        MediaProgress::Keyframe => self.engine.request_keyframe(now_std(), random_rtcp_jitter(), tap)?,
                        MediaProgress::Advanced => {}
                    }
                }
            }
        };
        Ok(reason)
    }

    async fn drain_events<T: WireTap>(
        &mut self,
        media: &mut impl Media,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        if let Some(item) = self.pending.take() {
            if !media.can_accept(&item) {
                self.pending = Some(item);
                return Ok(());
            }
            media.deliver(item)?;
            self.engine.resume_read_idle(now_std());
        }
        while let Some(event) = self.engine.step(now_std(), tap)? {
            match event {
                RtspClientEvent::NeedUdpPorts { track_index } => {
                    let ports = self.udp.bind(track_index, self.local_addr.ip()).await?;
                    self.engine
                        .provide_udp_ports(now_std(), track_index, ports, tap)?;
                }
                RtspClientEvent::UdpFallbackToTcp { track_index } => {
                    self.fell_back = true;
                    self.udp.remove(track_index);
                }
                RtspClientEvent::TrackSetupCompleted {
                    track_index,
                    media_type,
                    transport,
                    ..
                } => {
                    match &transport {
                        RtspNegotiatedTransport::UdpMulticast {
                            group_ip: std::net::IpAddr::V4(group),
                            rtp_port,
                            rtcp_port,
                            ..
                        } => {
                            self.udp.join_multicast(
                                track_index,
                                *group,
                                *rtp_port,
                                *rtcp_port,
                                self.multicast_interface,
                            )?;
                        }
                        RtspNegotiatedTransport::UdpMulticast { .. } => {
                            return Err(RtspClientError::UnsupportedTransport {
                                method: "SETUP",
                                detail: "IPv6 RTSP multicast is not supported".to_owned(),
                            });
                        }
                        _ => self.udp.connect(track_index, &transport).await?,
                    }
                    self.video_setup |=
                        matches!(media_type, sdp_formats::session::SDPMediaType::Video);
                    self.negotiated.push(transport);
                }
                RtspClientEvent::PlayStarted { .. } => {
                    self.play_started = Some(now_std());
                    media.set_video_track(self.video_setup);
                }
                RtspClientEvent::PublishStarted { .. } => {}
                RtspClientEvent::KeepaliveRejected(error) => {
                    if let Some(count) = self.keepalive_failures.record() {
                        log_failure!(
                            WARN,
                            "rtsp.keepalive",
                            &error,
                            error.diagnostic_or("rtsp.keepalive_rejected"),
                            "RTSP peer rejected a keepalive",
                            count = count
                        );
                    }
                }
                RtspClientEvent::MediaFrame(item) => {
                    if !media.can_accept(&item) {
                        self.engine.pause_read_idle();
                        self.pending = Some(item);
                        break;
                    }
                    media.deliver(item)?;
                }
                RtspClientEvent::KeyFrameRequested => media.request_keyframe(),
                RtspClientEvent::TeardownCompleted => {}
            }
        }
        Ok(())
    }

    fn can_teardown_cleanly(&self) -> bool {
        !self.tcp_unclean
            && !self.engine.has_pending_outbound()
            && self.engine.session_established()
    }

    fn can_teardown_on_error(&self, error: &RtspClientError) -> bool {
        self.can_teardown_cleanly()
            && !matches!(
                error,
                RtspClientError::Io(_)
                    | RtspClientError::Datagram(_)
                    | RtspClientError::ShortDatagram { .. }
                    | RtspClientError::WriteStallTimeout(_)
                    | RtspClientError::ReadIdleTimeout(_)
                    | RtspClientError::UnexpectedEof(_)
                    | RtspClientError::RtspMessage(_)
                    | RtspClientError::Protocol(_)
                    | RtspClientError::ClientUtils(
                        ClientUtilsError::Network(
                            client_utils::errors::NetworkError::DialTimeout(_)
                                | client_utils::errors::NetworkError::Dial { .. }
                        ) | ClientUtilsError::Cancelled
                    )
            )
    }

    async fn flush_media_outbound(
        &mut self,
        config: &RtspClientConfig,
        controls: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtspClientResult<()> {
        let write_timeout = config.engine.write_timeout;
        let drain = async {
            while self.engine.has_pending_udp() {
                if write_timeout.is_zero() {
                    self.udp.send(self.engine.pending_udp()).await?;
                } else {
                    timeout(write_timeout, self.udp.send(self.engine.pending_udp()))
                        .await
                        .map_err(|_| RtspClientError::WriteStallTimeout(write_timeout))??;
                }
                self.engine.pop_outbound_udp();
            }
            loop {
                let step = write_step(&mut self.tcp, self.engine.out_buf());
                let res = if write_timeout.is_zero() {
                    step.await.map_err(RtspClientError::Io)
                } else {
                    match timeout(write_timeout, step).await {
                        Ok(Ok(w)) => Ok(w),
                        Ok(Err(e)) => Err(RtspClientError::Io(e)),
                        Err(_) => Err(RtspClientError::WriteStallTimeout(write_timeout)),
                    }
                };
                match res {
                    Ok(Some(n)) => {
                        self.engine.on_outbound_written(now_std(), n);
                        self.tcp_unclean = true;
                    }
                    Ok(None) => {
                        self.tcp_unclean = false;
                        return Ok(());
                    }
                    Err(err) => {
                        self.tcp_unclean = true;
                        return Err(err);
                    }
                }
            }
        };
        let outcome = config
            .session
            .until_stopped(controls, drain)
            .await
            .map(drop);
        if outcome.is_err() {
            self.tcp_unclean = true;
        }
        outcome
    }

    fn teardown_timeout(config: &RtspClientConfig) -> Duration {
        config
            .connect_timeout
            .min(config.engine.write_timeout)
            .min(Duration::from_secs(2))
    }

    async fn teardown<T: WireTap>(
        &mut self,
        config: &RtspClientConfig,
        scratch: &mut [u8],
        tap: &mut T,
        controls: &mut Option<&mut mpsc::Receiver<ClientControl>>,
    ) {
        let limit = Self::teardown_timeout(config);
        if limit.is_zero() {
            return;
        }
        let exchange = async {
            // A rejected TEARDOWN must not skip transport shutdown.
            if let Err(error) = self.exchange_teardown(scratch, tap).await {
                match error {
                    RtspClientError::UnexpectedEof(_)
                    | RtspClientError::UnexpectedStatus {
                        status: rtsp_formats::consts::status::RtspStatus::SessionNotFound,
                        ..
                    } => log_failure!(
                        DEBUG,
                        "rtsp.teardown",
                        &error,
                        error.diagnostic_or("rtsp.teardown"),
                        "peer already closed RTSP session"
                    ),
                    _ => log_failure!(
                        WARN,
                        "rtsp.teardown",
                        &error,
                        error.diagnostic_or("rtsp.teardown"),
                        "RTSP teardown failed"
                    ),
                }
            }
            self.tcp
                .shutdown()
                .await
                .ctx(RtspClientError::Teardown, |e| {
                    frame!("rtsp.tcp.shutdown").with_reason(e.diagnostic())
                })
        };
        let outcome = config
            .session
            .until_stopped(controls, async {
                timeout(limit, exchange)
                    .await
                    .ctx(RtspClientError::Teardown, |_| {
                        frame!("rtsp.teardown.wait", timeout_ms = limit.as_millis() as u64)
                            .with_reason(reason!("rtsp.teardown_timeout"))
                    })?
            })
            .await;
        if let Err(error) = outcome
            && !matches!(
                error,
                RtspClientError::ClientUtils(ClientUtilsError::Cancelled)
            )
        {
            log_failure!(
                WARN,
                "rtsp.shutdown",
                &error,
                error.diagnostic_or("rtsp.shutdown"),
                "RTSP session shutdown failed"
            );
        }
    }

    async fn exchange_teardown<T: WireTap>(
        &mut self,
        scratch: &mut [u8],
        tap: &mut T,
    ) -> RtspClientResult<()> {
        self.engine.initiate_teardown(now_std(), tap)?;
        flush_all_outbound(&mut self.engine, &mut self.tcp, &self.udp).await?;
        while self.engine.phase() == RtspClientPhase::WaitingTeardown {
            let n = self.reader.read(scratch).await?;
            if n == 0 {
                return Err(RtspClientError::UnexpectedEof("TEARDOWN"));
            }
            self.engine.feed_inbound(now_std(), &scratch[..n]);
            while self.engine.step(now_std(), tap)?.is_some() {}
        }
        Ok(())
    }
}

fn now_std() -> Instant {
    tokio::time::Instant::now().into_std()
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

async fn recv_control(
    control_rx: &mut Option<&mut mpsc::Receiver<ClientControl>>,
) -> ClientControl {
    match control_rx.as_deref_mut() {
        Some(rx) => match rx.recv().await {
            Some(cmd) => cmd,
            None => {
                *control_rx = None;
                std::future::pending().await
            }
        },
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;
