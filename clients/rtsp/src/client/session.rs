//! Shared RTSP dialog driver. A UDP fallback creates a fresh connection and
//! fresh transport state while keeping the same sink, control channel and tap.
use std::{
    future::ready,
    net::SocketAddr,
    time::{Duration, Instant},
};

use client_utils::{
    dial::{ConnectedStream, DialStage, Dialer, PendingWrite, TransportStream, write_step},
    errors::ClientUtilsError,
    sink::{ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SequencedMediaFrame},
    tap::WireTap,
};
use media_core::MediaFrame;
use rand::Rng;
use rtp_session::clock::ClockAnchor;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
    time::{sleep_until, timeout},
};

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
    sdp::RtspPublishTracks,
    url::RtspTargetUrl,
};

pub(super) trait Media: Send {
    fn tracks(&self) -> Option<&RtspPublishTracks> {
        None
    }

    fn progress(&mut self) -> impl Future<Output = RtspClientResult<MediaProgress>> + Send;
    fn can_accept(&self, _item: &SequencedMediaFrame) -> bool {
        true
    }
    fn deliver(&mut self, _item: SequencedMediaFrame) -> RtspClientResult<()> {
        Ok(())
    }
    fn set_video_track(&mut self, _active: bool) {}
    fn finish(&mut self) -> impl Future<Output = RtspClientResult<()>> + Send {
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
    async fn finish(&mut self) -> RtspClientResult<()> {
        Ok(self.drain(false).await?)
    }
}

enum Exit {
    Complete,
    RetryOverTcp,
}

struct Session {
    engine: RtspClientEngine,
    reader: tokio::io::ReadHalf<TransportStream>,
    tcp: tokio::io::WriteHalf<TransportStream>,
    udp: UdpTracks,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    negotiated: Vec<RtspNegotiatedTransport>,
    video_setup: bool,
    fell_back: bool,
    pending: Option<SequencedMediaFrame>,
    play_started: Option<Instant>,
    setup_deadline: Option<Instant>,
}

impl<T: WireTap> RtspClient<T> {
    pub(super) async fn run_session(
        mut self,
        target: RtspTargetUrl,
        mut media: impl Media,
        mut controls: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RtspClientResult<RtspSessionReport> {
        if self.config.engine.base_local_ssrc == RtspClientEngineConfig::default().base_local_ssrc {
            self.config.engine.base_local_ssrc = rand::rng().random();
        }
        if target.url_credentials.is_some() && self.config.engine.auth.is_some() {
            return Err(RtspClientError::InvalidUrl(
                "conflicting credentials".into(),
            ));
        }
        let mut forced_tcp = false;
        loop {
            let mut session = self
                .config
                .session
                .setup(
                    &mut controls,
                    Session::connect(&target, &self.config, media.tracks(), &mut self.tap),
                )
                .await?;
            let exit = session
                .drive(&self.config, &mut self.tap, &mut media, &mut controls)
                .await;
            let exit = match exit {
                Ok(exit) => exit,
                Err(error) => {
                    let mut scratch = [0; 8192];
                    tokio::select! {
                        biased;
                        _ = self.config.session.cancellation.cancelled() => {},
                        _ = session.teardown(&mut scratch, &mut self.tap) => {},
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

impl Session {
    async fn connect<T: WireTap>(
        target: &RtspTargetUrl,
        config: &RtspClientConfig,
        tracks: Option<&RtspPublishTracks>,
        tap: &mut T,
    ) -> RtspClientResult<Self> {
        let setup_deadline = Instant::now().checked_add(config.connect_timeout);
        let ConnectedStream {
            stream: tcp,
            local_addr,
            peer_addr,
        } = Dialer::new(config.connect_timeout, target.is_tls.then_some(&config.tls))
            .connect(&target.host, target.port, tap)
            .await?;
        let anchor = ClockAnchor::now();
        let engine = match tracks {
            Some(tracks) => RtspClientEngine::new_publish(
                target.clone(),
                peer_addr.ip(),
                tracks,
                config.engine.clone(),
                anchor,
                Instant::now(),
            )?,
            None => RtspClientEngine::new_play(
                target.clone(),
                peer_addr.ip(),
                config.engine.clone(),
                anchor,
                Instant::now(),
            ),
        };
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
        })
    }

    fn report(self, mut target: RtspTargetUrl, forced_tcp: bool) -> RtspSessionReport {
        target.url_credentials = None;
        target.request_uri.set_query(None);
        target.request_uri.set_fragment(None);
        let engine = self.engine;
        RtspSessionReport {
            target,
            local_addr: self.local_addr,
            peer_addr: self.peer_addr,
            session_id: engine.session_id().map(str::to_owned),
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
                .map(|t| t + config.udp_media_fallback_timeout)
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
        let mut udp_scratch = vec![0u8; 2048];

        let mut flush = PendingWrite::default();
        let mut datagram = PendingWrite::default();
        let write_timeout = config.engine.write_timeout;
        let mut tcp_eof = false;
        let exit = loop {
            if config.session.cancellation.is_cancelled() {
                break Exit::Complete;
            }
            self.drain_events(media, tap).await?;
            let reading = self.pending.is_none();
            if reading
                && tcp_eof
                && let Some((index, is_rtcp, n)) = self.udp.try_receive(&mut udp_scratch)
            {
                self.engine.handle_udp_datagram(
                    Instant::now(),
                    index,
                    is_rtcp,
                    &udp_scratch[..n],
                    tap,
                )?;
                continue;
            }
            if reading && (tcp_eof || self.engine.phase() == RtspClientPhase::Closed) {
                config.session.until_cancelled(media.finish()).await?;
                return Ok(Exit::Complete);
            }

            if self.engine.has_pending_udp() {
                datagram.start();
            }
            let deadline = self.engine.poll_timeout();
            let fallback = self.fallback_deadline(config);
            let can_publish = self.engine.is_recording()
                && !flush.is_pending()
                && !self.engine.has_pending_sample()
                && !self.engine.has_pending_outbound()
                && !self.engine.has_pending_udp();
            tokio::select! {
                _ = config.session.cancellation.cancelled() => break Exit::Complete,
                _ = wait_deadline(self.setup_deadline), if publishing && !self.engine.is_recording() => {
                    return Err(ClientUtilsError::DialTimeout(DialStage::Protocol).into());
                }
                _ = datagram.stalled(write_timeout), if datagram.is_pending() => {
                    return Err(RtspClientError::WriteStallTimeout(write_timeout));
                }
                _ = flush.stalled(write_timeout), if flush.is_pending() && !self.engine.has_pending_outbound() => {
                    return Err(RtspClientError::WriteStallTimeout(write_timeout));
                }
                result = write_step(&mut self.tcp, self.engine.out_buf()), if self.engine.has_pending_outbound() || flush.is_pending() => {
                    let written = result?;
                    flush.complete();
                    if let Some(n) = written {
                        self.engine.on_outbound_written(Instant::now(), n);
                        flush.start();
                    }
                }
                sent = self.udp.send(self.engine.pending_udp()), if self.engine.has_pending_udp() => {
                    sent?;
                    self.engine.pop_outbound_udp();
                    datagram.complete();
                }
                ctrl = recv_control(controls) => match ctrl {
                    ClientControl::Stop => break Exit::Complete,
                    ClientControl::RequestKeyFrame if !publishing => {
                        self.engine.request_keyframe(Instant::now(), random_rtcp_jitter(), tap)?;
                    }
                    _ => continue,
                },
                _ = wait_deadline(fallback) => break Exit::RetryOverTcp,
                _ = wait_deadline(deadline) => {
                    if let Some(kind) = self.engine.handle_timeout(Instant::now(), random_rtcp_jitter(), tap)? {
                        return Err(timeout_to_err(kind, &config.engine));
                    }
                }
                result = self.udp.receive(&mut udp_scratch), if reading => {
                    let (index, is_rtcp, n) = result?;
                    self.engine.handle_udp_datagram(Instant::now(), index, is_rtcp, &udp_scratch[..n], tap)?;
                }
                result = self.reader.read(&mut tcp_scratch), if reading => {
                    let n = result?;
                    if n == 0 {
                        if publishing {
                            return Err(RtspClientError::UnexpectedEof(if self.engine.is_recording() {
                                "active rtsp publish stream"
                            } else { "rtsp publish negotiation" }));
                        }
                        self.engine.finish_play_input()?;
                        tcp_eof = true;
                        continue;
                    }
                    self.engine.feed_inbound(Instant::now(), &tcp_scratch[..n]);
                }
                // The next source frame (including EOF) cannot overtake a
                // partially submitted sample. Re-enter select after each batch.
                _ = ready(()), if self.engine.can_resume_egress() => {
                    self.engine.resume_egress(Instant::now(), tap)?;
                    tokio::task::yield_now().await;
                }
                result = media.progress(), if !publishing || can_publish => {
                    match result? {
                        MediaProgress::End => break Exit::Complete,
                        MediaProgress::Frame(frame) => self.engine.push_media_frame(Instant::now(), *frame, tap)?,
                        MediaProgress::Keyframe => self.engine.request_keyframe(Instant::now(), random_rtcp_jitter(), tap)?,
                        MediaProgress::Advanced => {}
                    }
                }
            }
        };
        tokio::select! {
            biased;
            _ = config.session.cancellation.cancelled() => {},
            _ = self.teardown(&mut tcp_scratch, tap) => {},
        }
        Ok(exit)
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
        }
        while let Some(event) = self.engine.step(Instant::now(), tap)? {
            match event {
                RtspClientEvent::NeedUdpPorts { track_index } => {
                    let ports = self.udp.bind(track_index, self.local_addr.ip()).await?;
                    self.engine
                        .provide_udp_ports(Instant::now(), track_index, ports, tap)?;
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
                    self.udp.connect(track_index, &transport).await?;
                    self.video_setup |=
                        matches!(media_type, sdp_formats::session::SDPMediaType::Video);
                    self.negotiated.push(transport);
                }
                RtspClientEvent::PlayStarted { .. } => {
                    self.play_started = Some(Instant::now());
                    media.set_video_track(self.video_setup);
                }
                RtspClientEvent::PublishStarted { .. } => {}
                RtspClientEvent::MediaFrame(item) => {
                    if !media.can_accept(&item) {
                        self.pending = Some(item);
                        break;
                    }
                    media.deliver(item)?;
                }
                RtspClientEvent::KeyFrameRequested | RtspClientEvent::TeardownCompleted => {}
            }
        }
        Ok(())
    }

    async fn teardown<T: WireTap>(&mut self, scratch: &mut [u8], tap: &mut T) {
        let _ = timeout(Duration::from_secs(2), async {
            if self.engine.initiate_teardown(Instant::now(), tap).is_ok() {
                let _ = flush_all_outbound(&mut self.engine, &mut self.tcp, &self.udp).await;
                while self.engine.phase() == RtspClientPhase::WaitingTeardown {
                    match self.reader.read(scratch).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            self.engine.feed_inbound(Instant::now(), &scratch[..n]);
                            while let Ok(Some(_)) = self.engine.step(Instant::now(), tap) {}
                        }
                    }
                }
            }
            let _ = self.tcp.shutdown().await;
        })
        .await;
    }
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
