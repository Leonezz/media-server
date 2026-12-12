//! Shared RTSP dialog driver. A UDP fallback creates a fresh connection and
//! fresh transport state while keeping the same sink, control channel and tap.
use std::{
    future::{pending, ready},
    net::SocketAddr,
    time::{Duration, Instant},
};

use client_utils::{
    sink::{ClientControl, MediaSink, SequencedMediaFrame},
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
    transport::{RtspTransportStream, UdpTracks, flush_all_outbound},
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

    fn start_recording<T: WireTap>(
        &mut self,
        _engine: &mut RtspClientEngine,
        _tap: &mut T,
    ) -> RtspClientResult<()> {
        Ok(())
    }

    fn next_frame(&mut self) -> impl Future<Output = Option<MediaFrame>> + Send {
        pending()
    }

    fn deliver(
        &mut self,
        _item: SequencedMediaFrame,
    ) -> impl Future<Output = RtspClientResult<()>> + Send {
        ready(Ok(()))
    }
}

impl<S: MediaSink> Media for &mut S {
    async fn deliver(&mut self, item: SequencedMediaFrame) -> RtspClientResult<()> {
        self.send_frame(item).await?;
        Ok(())
    }
}

enum Exit {
    Complete,
    RetryOverTcp,
}

struct Session {
    engine: RtspClientEngine,
    tcp: RtspTransportStream,
    udp: UdpTracks,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    negotiated: Vec<RtspNegotiatedTransport>,
    fell_back: bool,
    play_started: Option<Instant>,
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
            let mut session =
                Session::connect(&target, &self.config, media.tracks(), &mut self.tap).await?;
            match session
                .drive(&self.config, &mut self.tap, &mut media, &mut controls)
                .await?
            {
                Exit::Complete => return Ok(session.report(target, forced_tcp)),
                Exit::RetryOverTcp => {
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
        let (tcp, local_addr, peer_addr) =
            RtspTransportStream::dial(target, &config.tls, config.connect_timeout, tap).await?;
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
        Ok(Self {
            engine,
            tcp,
            udp: UdpTracks::default(),
            local_addr,
            peer_addr,
            negotiated: Vec::new(),
            fell_back: false,
            play_started: None,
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

        let exit = loop {
            self.drain_events(media, tap).await?;
            flush_all_outbound(&mut self.engine, &mut self.tcp, &self.udp).await?;
            if self.engine.phase() == RtspClientPhase::Closed {
                return Ok(Exit::Complete);
            }

            let deadline = self.engine.poll_timeout();
            let fallback = self.fallback_deadline(config);
            tokio::select! {
                biased;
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
                result = self.udp.receive(&mut udp_scratch) => {
                    let (index, is_rtcp, n) = result?;
                    self.engine.handle_udp_datagram(Instant::now(), index, is_rtcp, &udp_scratch[..n], tap)?;
                }
                result = self.tcp.read(&mut tcp_scratch) => {
                    let n = result?;
                    if n == 0 {
                        if publishing {
                            return Err(RtspClientError::UnexpectedEof(if self.engine.is_recording() {
                                "active rtsp publish stream"
                            } else { "rtsp publish negotiation" }));
                        }
                        if !self.engine.is_playing() {
                            return Err(RtspClientError::UnexpectedEof("rtsp play negotiation"));
                        }
                        // UDP may have already delivered the last datagrams before TCP EOF.
                        while let Some((index, is_rtcp, n)) = self.udp.try_receive(&mut udp_scratch) {
                            self.engine.handle_udp_datagram(Instant::now(), index, is_rtcp, &udp_scratch[..n], tap)?;
                        }
                        self.drain_events(media, tap).await?;
                        return Ok(Exit::Complete);
                    }
                    self.engine.feed_inbound(Instant::now(), &tcp_scratch[..n]);
                }
                frame = media.next_frame(), if self.engine.is_recording() => {
                    let Some(frame) = frame else { break Exit::Complete };
                    self.engine.push_media_frame(Instant::now(), frame, tap)?;
                }
            }
        };
        self.teardown(&mut tcp_scratch, tap).await;
        Ok(exit)
    }

    async fn drain_events<T: WireTap>(
        &mut self,
        media: &mut impl Media,
        tap: &mut T,
    ) -> RtspClientResult<()> {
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
                    transport,
                    ..
                } => {
                    self.udp.connect(track_index, &transport).await?;
                    self.negotiated.push(transport);
                }
                RtspClientEvent::PlayStarted { .. } => self.play_started = Some(Instant::now()),
                RtspClientEvent::PublishStarted { .. } => {
                    media.start_recording(&mut self.engine, tap)?
                }
                RtspClientEvent::MediaFrame(item) => media.deliver(item).await?,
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
                    match self.tcp.read(scratch).await {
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
