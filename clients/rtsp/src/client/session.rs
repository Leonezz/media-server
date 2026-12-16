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
    sink::{ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SequencedMediaFrame},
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

enum DriveBreak {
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
                    if session.can_teardown_on_error(&error) {
                        let mut scratch = [0; 8192];
                        session
                            .teardown(&self.config, &mut scratch, &mut self.tap, &mut controls)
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

impl Session<TransportStream> {
    async fn connect<T: WireTap>(
        target: &RtspTargetUrl,
        config: &RtspClientConfig,
        tracks: Option<&RtspPublishTracks>,
        tap: &mut T,
    ) -> RtspClientResult<Self> {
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
        let engine = match tracks {
            Some(tracks) => RtspClientEngine::new_publish(
                target.clone(),
                peer_addr.ip(),
                tracks,
                config.engine.clone(),
                anchor,
                now,
            )?,
            None => RtspClientEngine::new_play(
                target.clone(),
                peer_addr.ip(),
                config.engine.clone(),
                anchor,
                now,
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
            tcp_unclean: false,
        })
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Session<S> {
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
        let reason = loop {
            if config.session.cancellation.is_cancelled() {
                break DriveBreak::Cancelled;
            }
            self.drain_events(media, tap).await?;
            let reading = self.pending.is_none();
            if reading
                && tcp_eof
                && let Some((index, is_rtcp, n)) = self.udp.try_receive(&mut udp_scratch)
            {
                self.engine.handle_udp_datagram(
                    now_std(),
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
            let is_ready = if publishing {
                self.engine.is_recording()
            } else {
                self.engine.is_playing()
            };
            let setup = (!is_ready).then_some(self.setup_deadline);
            let fallback = self.fallback_deadline(config);
            let can_publish = self.engine.is_recording()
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
                timer = wait_protocol_timer(deadline, setup) => {
                    timer?;
                    if let Some(kind) = self.engine.handle_timeout(now_std(), random_rtcp_jitter(), tap)? {
                        return Err(timeout_to_err(kind, &config.engine));
                    }
                }
                result = self.udp.receive(&mut udp_scratch), if reading => {
                    let (index, is_rtcp, n) = result?;
                    self.engine.handle_udp_datagram(now_std(), index, is_rtcp, &udp_scratch[..n], tap)?;
                }
                result = self.reader.read(&mut tcp_scratch), if reading => {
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
                                "active rtsp publish stream"
                            } else { "rtsp publish negotiation" }));
                        }
                        self.engine.finish_play_input()?;
                        tcp_eof = true;
                        continue;
                    }
                    self.engine.feed_inbound(now_std(), &tcp_scratch[..n]);
                }
                // The next source frame (including EOF) cannot overtake a
                // partially submitted sample. Re-enter select after each batch.
                _ = ready(()), if self.engine.can_resume_egress() => {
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
        match reason {
            DriveBreak::Cancelled => Err(client_utils::errors::ClientUtilsError::Cancelled.into()),
            DriveBreak::Stopped => {
                if self.can_teardown_cleanly() {
                    self.teardown(config, &mut tcp_scratch, tap, controls).await;
                    if config.session.cancellation.is_cancelled() {
                        return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                    }
                }
                Ok(Exit::Complete)
            }
            DriveBreak::MediaEnd => {
                if publishing {
                    self.flush_media_outbound(config, controls).await?;
                }
                if self.can_teardown_cleanly() {
                    self.teardown(config, &mut tcp_scratch, tap, controls).await;
                    if config.session.cancellation.is_cancelled() {
                        return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                    }
                }
                Ok(Exit::Complete)
            }
            DriveBreak::RetryOverTcp => {
                if self.can_teardown_cleanly() {
                    self.teardown(config, &mut tcp_scratch, tap, controls).await;
                    if config.session.cancellation.is_cancelled() {
                        return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                    }
                }
                Ok(Exit::RetryOverTcp)
            }
        }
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
                    self.udp.connect(track_index, &transport).await?;
                    self.video_setup |=
                        matches!(media_type, sdp_formats::session::SDPMediaType::Video);
                    self.negotiated.push(transport);
                }
                RtspClientEvent::PlayStarted { .. } => {
                    self.play_started = Some(now_std());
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

    fn can_teardown_cleanly(&self) -> bool {
        !self.tcp_unclean
            && !self.engine.has_pending_sample()
            && !self.engine.has_pending_outbound()
            && self.engine.session_id().is_some()
    }

    fn can_teardown_on_error(&self, error: &RtspClientError) -> bool {
        self.can_teardown_cleanly()
            && !matches!(
                error,
                RtspClientError::Io(_)
                    | RtspClientError::WriteStallTimeout(_)
                    | RtspClientError::ReadIdleTimeout(_)
                    | RtspClientError::UnexpectedEof(_)
                    | RtspClientError::RtspMessage(_)
                    | RtspClientError::Protocol(_)
                    | RtspClientError::ClientUtils(
                        client_utils::errors::ClientUtilsError::DialTimeout(_)
                            | client_utils::errors::ClientUtilsError::Dial { .. }
                            | client_utils::errors::ClientUtilsError::Cancelled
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
        let outcome = {
            tokio::pin!(drain);
            loop {
                tokio::select! {
                    biased;
                    _ = config.session.cancellation.cancelled() => {
                        break Err(client_utils::errors::ClientUtilsError::Cancelled.into());
                    }
                    ctrl = recv_control(controls) => {
                        if ctrl == ClientControl::Stop {
                            break Ok(());
                        }
                    }
                    res = &mut drain => break res,
                }
            }
        };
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
            if self.engine.initiate_teardown(now_std(), tap).is_ok()
                && flush_all_outbound(&mut self.engine, &mut self.tcp, &self.udp)
                    .await
                    .is_ok()
            {
                while self.engine.phase() == RtspClientPhase::WaitingTeardown {
                    match self.reader.read(scratch).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            self.engine.feed_inbound(now_std(), &scratch[..n]);
                            while let Ok(Some(_)) = self.engine.step(now_std(), tap) {}
                        }
                    }
                }
            }
            let _ = self.tcp.shutdown().await;
        };
        tokio::pin!(exchange);
        let sleep = tokio::time::sleep(limit);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                biased;
                _ = config.session.cancellation.cancelled() => break,
                ctrl = recv_control(controls) => {
                    if ctrl == ClientControl::Stop {
                        break;
                    }
                }
                _ = &mut sleep => break,
                () = &mut exchange => break,
            }
        }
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
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use client_utils::{dial::DialStage, errors::ClientUtilsError, tap::NoopTap};
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use rtsp_formats::{RtspMessage, RtspMessageFramed, consts::status::RtspStatus};
    use tokio::io::{DuplexStream, duplex};
    use tokio_util::{
        bytes::{Bytes, BytesMut},
        codec::Decoder,
    };

    use super::*;

    struct ScriptedPublishMedia {
        tracks: RtspPublishTracks,
        frames: Vec<MediaFrame>,
    }

    impl ScriptedPublishMedia {
        fn vp8(frames: Vec<MediaFrame>) -> Self {
            Self {
                tracks: RtspPublishTracks::new(
                    Some(VideoConfig::Vp8(Vp8VideoConfig::default())),
                    None,
                ),
                frames,
            }
        }
    }

    impl Media for ScriptedPublishMedia {
        fn tracks(&self) -> Option<&RtspPublishTracks> {
            Some(&self.tracks)
        }

        async fn progress(&mut self) -> RtspClientResult<MediaProgress> {
            if self.frames.is_empty() {
                Ok(MediaProgress::End)
            } else {
                Ok(MediaProgress::Frame(Box::new(self.frames.remove(0))))
            }
        }
    }

    struct IdlePullMedia;

    impl Media for IdlePullMedia {
        async fn progress(&mut self) -> RtspClientResult<MediaProgress> {
            std::future::pending().await
        }
    }

    fn sample_vp8_frame(ms: u64, size: usize) -> MediaFrame {
        let mut raw = vec![0x10, 0, 0, 0x9d, 1, 0x2a, 0x40, 1, 0xf0, 0];
        raw.resize(size, 0x5a);
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(ms),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from(raw),
            },
        }
    }

    fn build_duplex_session(
        stream: DuplexStream,
        config: &RtspClientConfig,
        tracks: Option<&RtspPublishTracks>,
    ) -> Session<DuplexStream> {
        let now = now_std();
        let target = RtspTargetUrl::parse("rtsp://127.0.0.1:8554/live/test").unwrap();
        let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51000);
        let peer_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8554);
        let anchor = ClockAnchor::now();
        let engine = match tracks {
            Some(t) => RtspClientEngine::new_publish(
                target,
                peer_addr.ip(),
                t,
                config.engine.clone(),
                anchor,
                now,
            )
            .unwrap(),
            None => RtspClientEngine::new_play(
                target,
                peer_addr.ip(),
                config.engine.clone(),
                anchor,
                now,
            ),
        };
        let (reader, tcp) = tokio::io::split(stream);
        Session {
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
            setup_deadline: now + config.connect_timeout,
            tcp_unclean: false,
        }
    }

    async fn read_next_rtsp_request(peer: &mut DuplexStream, buf: &mut BytesMut) -> String {
        let mut codec = RtspMessageFramed::default();
        let mut scratch = [0u8; 4096];
        loop {
            if let Some(msg) = codec.decode(buf).unwrap() {
                if let RtspMessage::Request(req) = msg {
                    return req.method().to_string();
                }
                continue;
            }
            let n = peer.read(&mut scratch).await.unwrap();
            assert!(n > 0, "unexpected EOF while waiting for RTSP request");
            buf.extend_from_slice(&scratch[..n]);
        }
    }

    async fn complete_publish_handshake(peer: &mut DuplexStream, buf: &mut BytesMut) {
        assert_eq!(read_next_rtsp_request(peer, buf).await, "ANNOUNCE");
        peer.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(read_next_rtsp_request(peer, buf).await, "SETUP");
        peer.write_all(
            b"RTSP/1.0 200 OK\r\nCSeq: 2\r\nSession: sess-1\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=RECORD\r\n\r\n",
        )
        .await
        .unwrap();
        assert_eq!(read_next_rtsp_request(peer, buf).await, "RECORD");
        peer.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: sess-1\r\n\r\n")
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn teardown_skipped_when_outbound_pending_or_transport_error() {
        let mut config = RtspClientConfig::default();
        config.engine.send_options = false;
        config.engine.transport = RtspTransportPreference::TcpInterleaved;
        config.engine.write_timeout = Duration::from_secs(1);

        let mut media = ScriptedPublishMedia::vp8(vec![sample_vp8_frame(0, 4096)]);
        // Small duplex buffer so the 4 KiB frame stalls mid-write after handshake.
        let (client_io, mut server_io) = duplex(512);
        let mut session = build_duplex_session(client_io, &config, media.tracks());

        assert!(
            !session.can_teardown_on_error(&RtspClientError::UnexpectedStatus {
                method: "SETUP",
                status: RtspStatus::BadRequest,
            }),
            "cannot teardown before a Session header is established"
        );

        let mut server_buf = BytesMut::new();
        let server = async {
            complete_publish_handshake(&mut server_io, &mut server_buf).await;
            // Stop reading so the client's 4 KiB interleaved RTP batch stalls.
            tokio::time::sleep(Duration::from_secs(5)).await;
        };
        let mut tap = NoopTap;
        let mut controls = None;
        let (drive_res, ()) = tokio::join!(
            session.drive(&config, &mut tap, &mut media, &mut controls),
            server
        );
        let err = drive_res.err().expect("stalled write must fail");
        assert!(matches!(err, RtspClientError::WriteStallTimeout(_)));
        assert!(!session.can_teardown_on_error(&err));
        assert!(session.engine.has_pending_outbound());
        assert!(
            !std::str::from_utf8(session.engine.out_buf())
                .unwrap_or("")
                .contains("TEARDOWN"),
            "TEARDOWN must not be appended onto unsent outbound bytes"
        );

        for non_teardown_err in [
            RtspClientError::WriteStallTimeout(Duration::from_secs(1)),
            RtspClientError::ReadIdleTimeout(Duration::from_secs(1)),
            RtspClientError::UnexpectedEof("eof"),
            RtspClientError::Io(std::io::ErrorKind::BrokenPipe.into()),
            RtspClientError::ClientUtils(ClientUtilsError::DialTimeout(DialStage::Protocol)),
            RtspClientError::ClientUtils(ClientUtilsError::Cancelled),
        ] {
            session.tcp_unclean = false;
            let rem = session.engine.out_buf().len();
            if rem > 0 {
                session.engine.on_outbound_written(now_std(), rem);
            }
            assert!(!session.can_teardown_on_error(&non_teardown_err));
        }

        // Only a clean TCP transport with an established session_id and an application error allows teardown.
        assert!(
            session.can_teardown_on_error(&RtspClientError::UnexpectedStatus {
                method: "RECORD",
                status: RtspStatus::InternalServerError,
            })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn publish_eof_surfaces_flush_error_and_teardown_bounds_wait_honors_stop_and_allows_clean_eof()
     {
        let config = RtspClientConfig {
            connect_timeout: Duration::from_secs(5),
            engine: RtspClientEngineConfig {
                send_options: false,
                transport: RtspTransportPreference::TcpInterleaved,
                write_timeout: Duration::from_millis(600),
                ..Default::default()
            },
            ..Default::default()
        };

        // 1. Peer drops TCP before queued media finishes flushing at source EOF -> surfaces Io error.
        {
            let mut media = ScriptedPublishMedia::vp8(vec![sample_vp8_frame(0, 2048)]);
            let (client_io, mut server_io) = duplex(512);
            let mut session = build_duplex_session(client_io, &config, media.tracks());
            let mut server_buf = BytesMut::new();
            let server = async {
                complete_publish_handshake(&mut server_io, &mut server_buf).await;
                drop(server_io);
            };
            let mut tap = NoopTap;
            let mut controls = None;
            let (res, ()) = tokio::join!(
                session.drive(&config, &mut tap, &mut media, &mut controls),
                server
            );
            assert!(
                res.is_err(),
                "publish EOF must surface media flush failure when peer drops before drain"
            );
        }

        // 2. Peer closes TCP cleanly right after reading TEARDOWN -> succeeds cleanly.
        {
            let mut media = ScriptedPublishMedia::vp8(vec![sample_vp8_frame(0, 120)]);
            let (client_io, mut server_io) = duplex(8192);
            let mut session = build_duplex_session(client_io, &config, media.tracks());
            let mut server_buf = BytesMut::new();
            let server = async {
                complete_publish_handshake(&mut server_io, &mut server_buf).await;
                assert_eq!(
                    read_next_rtsp_request(&mut server_io, &mut server_buf).await,
                    "TEARDOWN"
                );
                drop(server_io);
            };
            let mut tap = NoopTap;
            let mut controls = None;
            let (res, ()) = tokio::join!(
                session.drive(&config, &mut tap, &mut media, &mut controls),
                server
            );
            assert!(matches!(res, Ok(Exit::Complete)));
        }

        // 3. Peer never replies to TEARDOWN -> bounded by min(connect_timeout, write_timeout, 2s) = 600ms.
        {
            let mut media = ScriptedPublishMedia::vp8(Vec::new());
            let (client_io, mut server_io) = duplex(8192);
            let mut session = build_duplex_session(client_io, &config, media.tracks());
            let start = tokio::time::Instant::now();
            let mut server_buf = BytesMut::new();
            let server = async {
                complete_publish_handshake(&mut server_io, &mut server_buf).await;
                assert_eq!(
                    read_next_rtsp_request(&mut server_io, &mut server_buf).await,
                    "TEARDOWN"
                );
                server_io
            };
            let mut controls = None;
            let ((res, elapsed), _held_server_io) = tokio::join!(
                async {
                    let r = session
                        .drive(&config, &mut NoopTap, &mut media, &mut controls)
                        .await;
                    (r, start.elapsed())
                },
                server
            );
            assert!(matches!(res, Ok(Exit::Complete)));
            assert_eq!(elapsed, Duration::from_millis(600));
        }

        // 4. ClientControl::Stop during stalled TEARDOWN aborts wait immediately.
        {
            let mut media = ScriptedPublishMedia::vp8(Vec::new());
            let (client_io, mut server_io) = duplex(8192);
            let mut session = build_duplex_session(client_io, &config, media.tracks());
            let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
            let start = tokio::time::Instant::now();
            let mut server_buf = BytesMut::new();
            let server = async {
                complete_publish_handshake(&mut server_io, &mut server_buf).await;
                assert_eq!(
                    read_next_rtsp_request(&mut server_io, &mut server_buf).await,
                    "TEARDOWN"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
                ctrl_tx.send(ClientControl::Stop).await.unwrap();
            };
            let mut tap = NoopTap;
            let mut controls = Some(&mut ctrl_rx);
            let (res, ()) = tokio::join!(
                session.drive(&config, &mut tap, &mut media, &mut controls),
                server
            );
            assert!(matches!(res, Ok(Exit::Complete)));
            assert_eq!(start.elapsed(), Duration::from_millis(50));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pull_enforces_setup_deadline_before_play_starts() {
        let config = RtspClientConfig {
            connect_timeout: Duration::from_millis(800),
            engine: RtspClientEngineConfig {
                read_timeout: Duration::from_secs(30),
                ..Default::default()
            },
            ..Default::default()
        };

        let (client_io, _server_io) = duplex(4096);
        let mut session = build_duplex_session(client_io, &config, None);
        let mut media = IdlePullMedia;
        let mut controls = None;
        let start = tokio::time::Instant::now();
        let err = session
            .drive(&config, &mut NoopTap, &mut media, &mut controls)
            .await
            .err()
            .expect("stalled RTSP pull setup must time out");
        assert!(matches!(
            err,
            RtspClientError::ClientUtils(ClientUtilsError::DialTimeout(DialStage::Protocol))
        ));
        assert_eq!(start.elapsed(), Duration::from_millis(800));
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_returns_err_cancelled_and_stop_skips_teardown_when_outbound_pending() {
        // 1. CancellationToken during active session returns Err(Cancelled)
        {
            let config = RtspClientConfig::default();
            let cancel = config.session.cancellation.clone();
            let (client_io, _server_io) = duplex(4096);
            let mut session = build_duplex_session(client_io, &config, None);
            let mut media = IdlePullMedia;
            let mut controls = None;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                cancel.cancel();
            });
            let err = session
                .drive(&config, &mut NoopTap, &mut media, &mut controls)
                .await
                .err()
                .expect("CancellationToken must fail with Cancelled");
            assert!(matches!(
                err,
                RtspClientError::ClientUtils(ClientUtilsError::Cancelled)
            ));
        }

        // 2. CancellationToken during publish EOF flush_media_outbound returns Err(Cancelled)
        {
            let mut config = RtspClientConfig::default();
            config.engine.send_options = false;
            config.engine.transport = RtspTransportPreference::TcpInterleaved;
            config.engine.write_timeout = Duration::from_secs(5);
            let cancel = config.session.cancellation.clone();

            let mut media = ScriptedPublishMedia::vp8(vec![sample_vp8_frame(0, 4096)]);
            let (client_io, mut server_io) = duplex(512);
            let mut session = build_duplex_session(client_io, &config, media.tracks());
            let mut server_buf = BytesMut::new();
            let server = async {
                complete_publish_handshake(&mut server_io, &mut server_buf).await;
                tokio::time::sleep(Duration::from_millis(30)).await;
                cancel.cancel();
                server_io
            };
            let mut tap = NoopTap;
            let mut controls = None;
            let (res, _held) = tokio::join!(
                session.drive(&config, &mut tap, &mut media, &mut controls),
                server
            );
            assert!(matches!(
                res,
                Err(RtspClientError::ClientUtils(ClientUtilsError::Cancelled))
            ));
        }

        // 3. ClientControl::Stop while TCP out_buf() has unsent interleaved RTP bytes skips TEARDOWN immediately
        {
            let mut config = RtspClientConfig::default();
            config.engine.send_options = false;
            config.engine.transport = RtspTransportPreference::TcpInterleaved;
            config.engine.write_timeout = Duration::from_secs(5);

            // Keep 2 frames so MediaEnd has not fired yet when Frame 0 stalls in out_buf()
            let mut media = ScriptedPublishMedia::vp8(vec![
                sample_vp8_frame(0, 4096),
                sample_vp8_frame(33, 512),
            ]);
            let (client_io, mut server_io) = duplex(512);
            let mut session = build_duplex_session(client_io, &config, media.tracks());
            let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
            let start = tokio::time::Instant::now();
            let mut server_buf = BytesMut::new();
            let server = async {
                complete_publish_handshake(&mut server_io, &mut server_buf).await;
                tokio::time::sleep(Duration::from_millis(40)).await;
                ctrl_tx.send(ClientControl::Stop).await.unwrap();
                server_io
            };
            let mut controls = Some(&mut ctrl_rx);
            let ((res, elapsed), _held) = tokio::join!(
                async {
                    let r = session
                        .drive(&config, &mut NoopTap, &mut media, &mut controls)
                        .await;
                    (r, start.elapsed())
                },
                server
            );
            assert!(matches!(res, Ok(Exit::Complete)));
            assert_eq!(
                elapsed,
                Duration::from_millis(40),
                "Stop must not block for 2s when out_buf() has unsent bytes"
            );
            assert!(session.engine.has_pending_outbound());
            assert!(
                !String::from_utf8_lossy(session.engine.out_buf()).contains("TEARDOWN"),
                "TEARDOWN must never be appended behind a half-written TCP interleaved frame"
            );
        }
    }
}
