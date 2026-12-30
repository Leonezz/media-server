//! Shared RTSP dialog driver. A UDP fallback creates a fresh connection and
//! fresh transport state while keeping the same sink, control channel and tap.
use std::{
    collections::VecDeque,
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
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, PlaybackTracks,
        SequencedMediaFrame, settle_delivery,
    },
    tap::{TapSequencer, WireTap},
};
use media_core::{MediaFrame, delivery::DeliveryPolicy};
use rand::Rng;
use rtp_session::clock::ClockAnchor;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
    time::timeout,
};
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure, reason};

use super::{
    RtspClient, RtspClientConfig, RtspSessionReport, RtspUdpFallback,
    transport::{PlaybackEdge, PlaybackTail, UdpTracks, flush_all_outbound},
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

// Keep control, feedback and timers live even during a large replay GOP.
// The byte budget is a soft watermark: never truncate the last datagram.
const UDP_BURST_PACKETS: usize = 16;
const PUBLISH_CONTROL_BURST: usize = 16;
const UDP_BURST_BYTES: usize = 64 * 1024;
const UDP_BURST_TIME: Duration = Duration::from_millis(1);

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
    fn set_playback_tracks(&mut self, _tracks: Option<PlaybackTracks>) {}
    fn active_video_layer(&self) -> Option<&str> {
        None
    }
    fn require_video_keyframe(&mut self) {}
    fn on_video_source_changed(&mut self) {}
    fn request_keyframe(&mut self) {}
    fn finish(
        &mut self,
        _prefix: VecDeque<SequencedMediaFrame>,
    ) -> impl Future<Output = ClientUtilsResult<()>> + Send {
        ready(Ok(()))
    }
}

pub(super) enum MediaProgress {
    Frame(Box<MediaFrame>),
    Advanced,
    Keyframe,
    End,
}
impl<S: FrameSink, T: WireTap> Media for DeliveryDriver<S, T> {
    fn active_video_layer(&self) -> Option<&str> {
        DeliveryDriver::active_video_layer(self)
    }
    fn require_video_keyframe(&mut self) {
        DeliveryDriver::require_video_keyframe(self);
    }
    fn on_video_source_changed(&mut self) {
        DeliveryDriver::on_video_source_changed(self);
    }
    fn set_playback_tracks(&mut self, tracks: Option<PlaybackTracks>) {
        DeliveryDriver::set_playback_tracks(self, tracks);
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
    async fn finish(&mut self, prefix: VecDeque<SequencedMediaFrame>) -> ClientUtilsResult<()> {
        self.drain_with_prefix(false, prefix).await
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
    setup_tracks: PlaybackTracks,
    rejected_udp: Option<usize>,
    pending: Option<SequencedMediaFrame>,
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
            let mut previous_udp = None;
            let mut sequence = TapSequencer::new();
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
                            sequence,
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
                        if session.silent_forced_udp(&self.config)
                            && matches!(
                                error,
                                RtspClientError::ReadIdleTimeout(_)
                                    | RtspClientError::ClientUtils(ClientUtilsError::Delivery(
                                        media_core::delivery::DeliveryError::RecoveryTimeout
                                    ))
                            )
                        {
                            return Err(session.no_udp_rtp(Some(Box::new(error))));
                        }
                        return Err(error);
                    }
                };
                match exit {
                    Exit::Complete => return Ok(session.report(target, previous_udp)),
                    Exit::RetryOverTcp => {
                        media.set_playback_tracks(None);
                        tracing::warn!(
                            "no UDP RTP packets were accepted within {:?}, falling back to TCP Interleaved",
                            self.config.udp_media_fallback_timeout
                        );
                        previous_udp = Some(RtspUdpFallback::MediaTimeout {
                            play_started_ms: session
                                .engine
                                .play_started_ms()
                                .expect("fallback requires PLAY"),
                            tracks: session.track_reports(),
                        });
                        sequence = session.engine.into_tap_sequencer();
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
        sequence: TapSequencer,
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
            sequence,
        );
        let (reader, tcp) = tokio::io::split(tcp);
        Ok(Self {
            engine,
            reader,
            tcp,
            udp: UdpTracks::default(),
            local_addr,
            peer_addr,
            setup_tracks: PlaybackTracks::default(),
            rejected_udp: None,
            pending: None,
            setup_deadline,
            tcp_unclean: false,
            keepalive_failures: Default::default(),
            multicast_interface: config.multicast_interface,
        })
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Session<S> {
    fn report(
        self,
        mut target: RtspTargetUrl,
        previous_udp: Option<RtspUdpFallback>,
    ) -> RtspSessionReport {
        target.url_credentials = None;
        target.request_uri.set_path("");
        target.request_uri.set_query(None);
        target.request_uri.set_fragment(None);
        let tracks = self.track_reports();
        let engine = self.engine;
        RtspSessionReport {
            target,
            local_addr: self.local_addr,
            peer_addr: self.peer_addr,
            session_established: engine.session_established(),
            play_started_ms: engine.play_started_ms(),
            tracks,
            udp_fallback: previous_udp.or_else(|| {
                self.rejected_udp
                    .map(|track_index| RtspUdpFallback::SetupRejected { track_index })
            }),
            frames_received: engine.frames_received(),
            frames_published: engine.frames_published(),
            rtp_packets_received: engine.rtp_packets_received(),
            rtp_packets_sent: engine.rtp_packets_sent(),
            total_rx_bytes: engine.total_rx_bytes(),
            total_tx_bytes: engine.total_tx_bytes(),
        }
    }

    fn track_reports(&self) -> Vec<crate::engine::RtspTrackReport> {
        let mut tracks = self.engine.track_reports();
        for (index, track) in tracks.iter_mut().enumerate() {
            track.udp_receive_buffer_bytes = self.udp.rtp_receive_buffer(index);
        }
        tracks
    }

    // One bounded diagnostic per negotiated track at session exit. Avoid
    // exposing endpoint addresses, the control URI or the Session token.
    fn no_udp_rtp(&self, source: Option<Box<RtspClientError>>) -> RtspClientError {
        let tracks = self.track_reports();
        let (mut datagrams, mut rtcp, mut unexpected_pt) = (0u64, 0u64, 0u64);
        for (index, track) in tracks.iter().enumerate() {
            let RtspNegotiatedTransport::UdpUnicast {
                local_rtp,
                local_rtcp,
                remote_rtp,
                remote_rtcp,
            } = &track.transport
            else {
                continue;
            };
            let p = &track.progress;
            datagrams = datagrams
                .saturating_add(p.udp_rtp_datagrams)
                .saturating_add(p.udp_rtcp_datagrams);
            rtcp = rtcp.saturating_add(p.rtcp_packets_received);
            unexpected_pt = unexpected_pt.saturating_add(p.unexpected_payload_type);
            tracing::warn!(
                code = "rtsp.udp_no_accepted_rtp",
                track = index,
                payload_type = track.payload_type,
                play_started_ms = self.engine.play_started_ms(),
                client_rtp_port = local_rtp.port(),
                client_rtcp_port = local_rtcp.port(),
                server_rtp_port = remote_rtp.port(),
                server_rtcp_port = remote_rtcp.port(),
                rtcp_mux = track.transport.rtcp_mux(),
                udp_receive_buffer_bytes = track.udp_receive_buffer_bytes,
                first_datagram_ms = p.first_datagram_ms,
                udp_rtp_datagrams = p.udp_rtp_datagrams,
                udp_rtcp_datagrams = p.udp_rtcp_datagrams,
                udp_rtcp_sent = p.udp_rtcp_sent,
                first_udp_rtcp_sent_ms = p.first_udp_rtcp_sent_ms,
                rtp_packets_received = p.rtp_packets_received,
                rtcp_packets_received = p.rtcp_packets_received,
                unexpected_payload_type = p.unexpected_payload_type,
                "RTSP PLAY succeeded but no UDP RTP was accepted on the track"
            );
        }
        RtspClientError::NoUdpRtp {
            tracks: tracks.len(),
            datagrams,
            rtp: self.engine.rtp_packets_received(),
            rtcp,
            unexpected_pt,
            source,
        }
    }

    fn silent_forced_udp(&self, config: &RtspClientConfig) -> bool {
        config.engine.transport == RtspTransportPreference::UdpUnicast
            && self.engine.play_started_at().is_some()
            && !self.engine.has_accepted_rtp()
    }

    fn fallback_deadline(&self, config: &RtspClientConfig) -> Option<Instant> {
        if config.engine.transport == RtspTransportPreference::UdpWithTcpFallback
            && self.engine.is_using_udp()
            && self.engine.is_playing()
            && !self.engine.has_accepted_rtp()
        {
            self.engine
                .play_started_at()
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
                let mut prefix = match &input {
                    // These failures already identify the end of the ordered
                    // prefix. Do not readmit frames after a gap or rejected offer.
                    Err(
                        RtspClientError::RtpFormat(
                            rtp_formats::errors::RtpError::IncompleteAccessUnit(_),
                        )
                        | RtspClientError::ClientUtils(
                            ClientUtilsError::Delivery(_) | ClientUtilsError::Cancelled,
                        ),
                    )
                    | Ok(_) => VecDeque::new(),
                    Err(_) => self.engine.take_playout_prefix(now_std(), tap),
                };
                if let Some(pending) = self.pending.take() {
                    prefix.push_front(pending);
                }
                let drained = config
                    .session
                    .until_stopped(controls, media.finish(prefix))
                    .await;
                // An explicit Stop or a closed consumer says nothing about UDP
                // reachability. Diagnose silence only at peer EOF or timeout.
                if settle_delivery("rtsp.drain", input.map(drop), drained)?.is_some()
                    && self.silent_forced_udp(config)
                {
                    return Err(self.no_udp_rtp(None));
                }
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
        // A short receive buffer silently truncates larger UDP datagrams
        // on some platforms and turns them into WSAEMSGSIZE on Windows.
        let udp_capacity = if self.engine.is_using_udp() {
            usize::from(u16::MAX)
        } else {
            0
        };
        let mut udp_scratch = vec![0u8; udp_capacity];

        let mut flush = PendingWrite::default();
        let mut datagram = PendingWrite::default();
        let write_timeout = config.engine.write_timeout;
        let mut queued = PlaybackTail::new();
        let mut pending_bye = None;
        let mut tcp_eof = false;
        let mut udp_drained = false;
        let mut ingest_finished = false;
        let reason = loop {
            if config.session.cancellation.is_cancelled() {
                break DriveBreak::Cancelled;
            }
            if publishing && controls.as_deref_mut().is_some_and(take_publish_stop) {
                break DriveBreak::Stopped;
            }
            self.drain_events(media, tap, config.session.delivery)
                .await?;
            let sink_ready = self.pending.is_none();
            let pending_ingest = self.engine.pending_ingest();
            if sink_ready && tcp_eof && !ingest_finished {
                if !udp_drained && let Some(index) = pending_ingest {
                    // Protocol timers stop at TCP EOF. Resume the ready
                    // suffix before dequeuing the next buffered datagram.
                    self.engine.poll_ingest_track(now_std(), index, tap)?;
                    continue;
                }
                if queued.is_empty() {
                    // Feed complete tail AUs through the same event and
                    // backpressure path before closing the delivery driver.
                    udp_drained = true;
                    ingest_finished = self.engine.finish_ingest(now_std(), tap);
                    continue;
                }
            }
            if sink_ready && (ingest_finished || self.engine.phase() == RtspClientPhase::Closed) {
                break DriveBreak::InputEnded;
            }

            // Leave timers, writes, feedback and sink progress selectable
            // while the preceding batch still owns the receive window.
            let can_ingest = sink_ready && pending_ingest.is_none();
            let have_tail = !queued.is_empty() || pending_bye.is_some();
            let reading = can_ingest && !have_tail && !tcp_eof;
            if !tcp_eof && self.engine.has_pending_udp() {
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
                _ = datagram.stalled(write_timeout), if !tcp_eof && datagram.is_pending() => {
                    self.tcp_unclean = true;
                    return Err(RtspClientError::WriteStallTimeout(write_timeout));
                }
                _ = flush.stalled(write_timeout), if !tcp_eof && flush.is_pending() && !self.engine.has_pending_outbound() => {
                    self.tcp_unclean = true;
                    return Err(RtspClientError::WriteStallTimeout(write_timeout));
                }
                result = write_step(&mut self.tcp, self.engine.out_buf()), if !tcp_eof && (self.engine.has_pending_outbound() || flush.is_pending()) => {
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
                sent = self.udp.send(self.engine.pending_udp()), if !tcp_eof && self.engine.has_pending_udp() => {
                    sent?;
                    self.engine.pop_outbound_udp(now_std());
                    datagram.complete();
                }
                ctrl = recv_control(controls) => match ctrl {
                    ClientControl::Stop => break DriveBreak::Stopped,
                    ClientControl::RequestKeyFrame if !publishing && !tcp_eof => {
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
                _ = ready(()), if can_ingest && !control_pending && have_tail => {
                    if let Some(packet) = queued.pop_front() {
                        let packet = packet?;
                        self.engine.handle_udp_datagram(
                            now_std(), packet.track, packet.rtcp, &packet.data, tap,
                        )?;
                    } else if let Some(bye) = pending_bye.take() {
                        self.engine.commit_control(now_std(), bye, tap)?;
                    }
                    tokio::task::consume_budget().await;
                }
                result = self.udp.receive(&mut udp_scratch), if reading => {
                    let mut packet = result?;
                    let start = now_std();
                    let mut bytes = 0;
                    for count in 1..=UDP_BURST_PACKETS {
                        let (track, rtcp, len) = packet;
                        if rtcp && !publishing {
                            // Authenticate and decode once. Reports and feedback
                            // must not drain a continuously active media port.
                            if let Some(packet) = self.engine.receive_udp_datagram(
                                now_std(), track, rtcp, &udp_scratch[..len], tap,
                            )? {
                                if packet.has_bye() {
                                    queued = self.udp.playback_tail(
                                        PlaybackEdge::Bye { track }, &mut udp_scratch,
                                    );
                                    pending_bye = Some(packet);
                                } else {
                                    self.engine.commit_control(now_std(), packet, tap)?;
                                }
                            }
                            break;
                        }
                        self.engine.handle_udp_datagram(now_std(), track, rtcp, &udp_scratch[..len], tap)?;
                        bytes += len;
                        if count == UDP_BURST_PACKETS || !self.engine.is_playing() || bytes >= UDP_BURST_BYTES
                            || config.session.cancellation.is_cancelled()
                            || controls.as_deref().is_some_and(|rx| !rx.is_empty())
                            || self.engine.has_pending_udp() || self.engine.has_pending_outbound()
                        {
                            break;
                        }
                        // Do not dequeue another packet when Ordered delivery
                        // has retained a blocked sample outside the driver.
                        self.drain_events(media, tap, config.session.delivery).await?;
                        let now = now_std();
                        if self.pending.is_some() || self.engine.pending_ingest().is_some()
                            || now.saturating_duration_since(start) >= UDP_BURST_TIME
                            || self.engine.poll_timeout().is_some_and(|deadline| now >= deadline)
                            || fallback.is_some_and(|deadline| now >= deadline)
                        {
                            break;
                        }
                        let Some(next) = self.udp.try_receive(&mut udp_scratch)? else {
                            break;
                        };
                        packet = next;
                    }
                }
                result = self.reader.read(tcp_scratch), if reading => {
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
                        queued = self.udp.playback_tail(PlaybackEdge::Eof, &mut udp_scratch);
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
                        MediaProgress::Keyframe if tcp_eof => {}
                        MediaProgress::Keyframe => self.engine.request_recovery_keyframe(now_std(), random_rtcp_jitter(), tap)?,
                        MediaProgress::Advanced => {}
                    }
                }
            }
        };
        Ok(reason)
    }

    // Follow the same SETUP-to-layer mapping as the ingest adapter. Until
    // a configuration selects a layer, any video sender can satisfy startup.
    fn affects_video_layer(&self, media: &impl Media, track_index: usize) -> bool {
        media.active_video_layer().is_none_or(|active| {
            self.engine
                .presentation()
                .and_then(|plan| plan.video_layer_id(track_index))
                .as_deref()
                == Some(active)
        })
    }

    async fn drain_events<T: WireTap>(
        &mut self,
        media: &mut impl Media,
        tap: &mut T,
        delivery: DeliveryPolicy,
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
                    self.rejected_udp = Some(track_index);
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
                    if media.tracks().is_none()
                        && let Some(plan) = self.engine.presentation()
                    {
                        self.udp.tune_receiver(track_index, plan.tracks.len());
                    }
                    match media_type {
                        sdp_formats::session::SDPMediaType::Video => self.setup_tracks.video = true,
                        sdp_formats::session::SDPMediaType::Audio => self.setup_tracks.audio = true,
                        _ => {}
                    }
                }
                RtspClientEvent::PlayStarted { .. } => {
                    media.set_playback_tracks(Some(self.setup_tracks));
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
                RtspClientEvent::RtpDiscontinuity {
                    track_index,
                    video,
                    cause,
                } => {
                    if matches!(delivery, DeliveryPolicy::Ordered { .. }) {
                        return Err(rtp_formats::errors::RtpError::from(cause).into());
                    }
                    if video && self.affects_video_layer(media, track_index) {
                        media.require_video_keyframe();
                    }
                }
                RtspClientEvent::VideoSourceChanged { track_index } => {
                    if matches!(delivery, DeliveryPolicy::Live { .. })
                        && self.affects_video_layer(media, track_index)
                    {
                        media.on_video_source_changed();
                    }
                }
                RtspClientEvent::MediaFrame(item) => {
                    // RTP can beat the PLAY response. The completed SETUPs are
                    // already authoritative when handing off this early prefix.
                    if self.engine.phase() == RtspClientPhase::WaitingPlay {
                        media.set_playback_tracks(Some(self.setup_tracks));
                    }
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
                self.engine.pop_outbound_udp(now_std());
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
        let limit = config.connect_timeout.min(Duration::from_secs(2));
        if config.engine.write_timeout.is_zero() {
            limit
        } else {
            limit.min(config.engine.write_timeout)
        }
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
            // A server request or authentication challenge can arrive while
            // TEARDOWN is outstanding. Only control output remains legal.
            if self.engine.has_pending_outbound() {
                flush_all_outbound(&mut self.engine, &mut self.tcp, &self.udp).await?;
            }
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

// A completed first RTP write also arms an immediate sender report. An
// already queued Stop must win before a timer can refill a clean TCP
// buffer. Feedback from this channel only applies to playback. Take a
// bounded FIFO prefix so a busy sender cannot starve transport or timers.
fn take_publish_stop(rx: &mut mpsc::Receiver<ClientControl>) -> bool {
    for _ in 0..rx.len().min(PUBLISH_CONTROL_BURST) {
        match rx.try_recv() {
            Ok(ClientControl::Stop) => return true,
            Ok(ClientControl::RequestKeyFrame | ClientControl::SelectLayer(_)) => {}
            Err(_) => break,
        }
    }
    false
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
