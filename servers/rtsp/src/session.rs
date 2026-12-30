//! Drive RTSP framing, the media source and transport readiness on one task.
use std::{io, net::SocketAddr, time::Instant};

use rtp_formats::codec::vvc::VvcSendMode;
use rtp_session::clock::ClockAnchor;
use server_utils::auth::AdmissionService;
use server_utils::auth::{AuthorizedRequest, DescribeIntent, PublishIntent};
use server_utils::playback::{LiveSubscription, Playback, SourceLease};
use server_utils::tcp::OutboundWriter;
use stream_center::{
    control::StreamControl,
    errors::StreamCenterResult,
    events::{NegotiationSnapshot, Publication, ResourceLifetime},
    gop::MediaFrame,
    stream_center::StreamCenterHandle,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadHalf, WriteHalf},
    net::TcpStream,
};
use utils::random::uniform_random_f64;
use yams_diagnostics::{FailureCount, frame};

use crate::{
    engine::{RtspEngineEvent, RtspServerEngine},
    errors::{Deadline, RtspServerError, RtspServerResult},
    multicast::{MulticastMemberLease, MulticastRegistry},
    obs::RtspSessionObs,
};

mod control;
mod udp;
use udp::{RecordingEdge, UdpTracks};

const TCP_READ_SCRATCH_LEN: usize = 16 * 1024;
// FIN also means a client finished sending a pipeline and is awaiting replies.
// Allow local lookups to finish, but bound all remaining source waits together.
const HALF_CLOSE_GRACE: std::time::Duration = std::time::Duration::from_millis(250);
const UDP_READ_SCRATCH_LEN: usize = 65536;
const EGRESS_BATCH_CAP: usize = 1;

// Use the same monotonic clock for the Sans-I/O engine and its Tokio timers.
fn engine_now() -> Instant {
    tokio::time::Instant::now().into_std()
}

fn advance_tcp_write(engine: &mut RtspServerEngine, written: usize) -> io::Result<()> {
    if written == 0 {
        return Err(io::ErrorKind::WriteZero.into());
    }
    engine.on_outbound_written(engine_now(), written);
    Ok(())
}

#[derive(Debug)]
enum ActiveRtspRole {
    Idle,
    Announced(AuthorizedRequest<PublishIntent>),
    Publishing(Publication, AuthorizedRequest<PublishIntent>),
    Described {
        negotiation: Box<NegotiationSnapshot>,
        selected_layer: Option<String>,
        description: AuthorizedRequest<DescribeIntent>,
        source: Option<SourceLease>,
        multicast: Vec<MulticastMemberLease>,
    },
    Playing(LiveSubscription),
    /// Holds group leases alive for RAII member release and watches upstream close.
    PlayingMulticast {
        leases: Vec<MulticastMemberLease>,
        // Keep this viewer’s demand lease until group membership is released.
        _source: Option<SourceLease>,
    },
}

// A control deadline or server shutdown can interrupt TEARDOWN or rollback
// after close was submitted. Keep the acknowledgment on the session so the
// next cleanup waits for that same instance without issuing another close.
#[derive(Default)]
struct RoleRelease(Option<ResourceLifetime>);

impl RoleRelease {
    async fn close(
        &mut self,
        lifetime: ResourceLifetime,
        close: impl Future<Output = StreamCenterResult<()>>,
    ) -> StreamCenterResult<()> {
        debug_assert!(self.0.is_none());
        self.0 = Some(lifetime);
        let result = close.await;
        self.0 = None;
        result
    }

    async fn resume(&mut self) -> StreamCenterResult<()> {
        let Some(lifetime) = &self.0 else {
            return Ok(());
        };
        let result = lifetime.released().await;
        self.0 = None;
        result
    }
}

/// Single-loop async Tokio TCP/UDP & `StreamCenter` driver around [`RtspServerEngine`].
pub struct RtspSession<IO = TcpStream> {
    center: StreamCenterHandle,
    playback: Playback,
    vvc_send_mode: VvcSendMode,
    reader: ReadHalf<IO>,
    writer: OutboundWriter<WriteHalf<IO>>,
    peer_addr: SocketAddr,
    engine: RtspServerEngine,
    role: ActiveRtspRole,
    release: RoleRelease,
    udp_tracks: UdpTracks,
    multicast_registry: Option<MulticastRegistry>,
    obs: RtspSessionObs,
    auth: AdmissionService,
    expires_at: Option<tokio::time::Instant>,
    read_eof_deadline: Option<Instant>,
    control_failures: control::ControlFailures,
    keyframe_failures: FailureCount,
}

impl<IO> RtspSession<IO>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send,
{
    pub fn new(
        center: StreamCenterHandle,
        io: IO,
        peer_addr: SocketAddr,
        auth: AdmissionService,
    ) -> Self {
        let (reader, writer) = tokio::io::split(io);
        let obs = RtspSessionObs::noop();
        let mut engine = RtspServerEngine::new(ClockAnchor::now());
        engine.obs_session_id = Some(obs.session_id().to_owned());
        Self {
            center,
            playback: Playback::default(),
            vvc_send_mode: VvcSendMode::IN_ORDER,
            reader,
            writer: OutboundWriter::new(writer),
            peer_addr,
            engine,
            role: ActiveRtspRole::Idle,
            release: RoleRelease::default(),
            udp_tracks: UdpTracks::default(),
            multicast_registry: None,
            obs,
            auth,
            expires_at: None,
            read_eof_deadline: None,
            control_failures: Default::default(),
            keyframe_failures: Default::default(),
        }
    }

    pub fn with_playback(mut self, playback: Playback) -> Self {
        self.playback = playback;
        self
    }

    /// Apply only to locally generated DESCRIBE and PLAY tracks.
    pub fn with_vvc_send_mode(mut self, mode: VvcSendMode) -> Self {
        self.vvc_send_mode = mode;
        self
    }

    pub fn with_tls_control(mut self) -> Self {
        self.engine.set_tls_control(true);
        self
    }

    pub fn with_observability(mut self, obs: RtspSessionObs) -> Self {
        self.engine.obs_session_id = Some(obs.session_id().to_owned());
        self.engine.response_observer = obs.response_observer();
        self.obs = obs;
        self
    }

    pub(crate) fn with_multicast(mut self, registry: MulticastRegistry) -> Self {
        self.multicast_registry = Some(registry);
        self
    }

    pub(crate) fn session_id(&self) -> &str {
        self.obs.session_id()
    }

    pub fn finish_observability(&mut self, reason: &str) {
        self.obs.close(reason);
    }

    pub async fn run(&mut self) -> RtspServerResult<()> {
        match self.drive().await {
            Ok(()) => self.cleanup_stream_role().await,
            Err(error) => {
                self.cleanup_after_exit().await;
                Err(error)
            }
        }
    }

    // A failure or a shutdown has already determined the session outcome.
    pub(crate) async fn cleanup_after_exit(&mut self) {
        if let Err(error) = self.cleanup_stream_role().await {
            yams_diagnostics::log_failure!(
                WARN,
                "rtsp.cleanup",
                &error,
                error.reason(),
                "RTSP role closure was not confirmed",
                session_id = self.session_id()
            );
        }
    }

    pub(crate) async fn drive(&mut self) -> RtspServerResult<()> {
        tracing::info!("rtsp session is running, peer={}", self.peer_addr);
        let mut tcp_scratch = vec![0u8; TCP_READ_SCRATCH_LEN];
        let mut udp_scratch = vec![0u8; UDP_READ_SCRATCH_LEN];
        let mut egress_batch = Vec::with_capacity(EGRESS_BATCH_CAP);
        self.event_loop(&mut tcp_scratch, &mut udp_scratch, &mut egress_batch)
            .await
    }

    async fn event_loop(
        &mut self,
        tcp_scratch: &mut [u8],
        udp_scratch: &mut [u8],
        egress_batch: &mut Vec<MediaFrame>,
    ) -> RtspServerResult<()> {
        let mut write_deadline = None;
        let mut frame_deadline = None;
        let mut partial_frame = None;
        // OPTIONS, partial requests and failed SETUP attempts cannot keep an
        // unestablished presentation alive indefinitely.
        let mut setup_deadline = None;
        loop {
            self.engine
                .handle_timeout(engine_now(), uniform_random_f64(0.5, 1.5))?;
            let resume_input = self.drain_engine().await?;
            if self.engine.can_resume_egress() {
                self.engine.resume_egress(engine_now())?;
            }

            let has_tcp_outbound = self.engine.has_pending_outbound();
            let can_pull_play = self.engine.is_playing()
                && !self.engine.has_pending_sample()
                && self.engine.can_buffer_batch();
            let now = engine_now();
            if has_tcp_outbound {
                write_deadline.get_or_insert(now + std::time::Duration::from_secs(10));
            } else {
                write_deadline = None;
            }
            let input = self.engine.partial_input();
            if self.read_eof_deadline.is_some() && !resume_input {
                if input.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated RTSP frame",
                    )
                    .into());
                }
                break;
            }
            if input != partial_frame {
                partial_frame = input;
                frame_deadline = input.map(|_| now + std::time::Duration::from_secs(10));
            }
            let next_deadline = self.engine.poll_timeout();
            if matches!(
                self.engine.mode(),
                crate::engine::RtspEngineMode::Playing | crate::engine::RtspEngineMode::Recording
            ) {
                setup_deadline = None;
            } else {
                setup_deadline.get_or_insert_with(|| {
                    tokio::time::Instant::now() + crate::engine::SESSION_TIMEOUT
                });
            }

            tokio::select! {
                _=sleep_until_opt(self.expires_at.map(|t|t.into_std()))=>return Err(server_utils::auth::AuthError::forbidden("expired RTSP grant").into()),
                _ = sleep_until_opt(setup_deadline.map(|t| t.into_std())) =>
                    return Err(RtspServerError::timeout(Deadline, frame!("rtsp.setup"))),
                _ = sleep_until_opt(write_deadline) =>
                    return Err(RtspServerError::timeout(Deadline, frame!("rtsp.write", pending_bytes = self.engine.out_buf().len()))),
                _ = sleep_until_opt(frame_deadline) =>
                    return Err(RtspServerError::timeout(Deadline, frame!("rtsp.read_frame"))),
                _ = tokio::task::yield_now(), if resume_input || self.engine.can_resume_egress() => {}
                res = self.reader.read(tcp_scratch), if !resume_input => match res {
                    Ok(0) if input.is_some() => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated RTSP frame").into()),
                    Ok(0) => {
                        self.finish_recording().await?;
                        break;
                    }
                    Ok(n) => self.engine.feed_inbound(&tcp_scratch[..n]),
                    Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {
                        tracing::info!("rtsp connection reset by peer: {}", self.peer_addr);
                        break;
                    }
                    Err(err) => return Err(err.into()),
                },
                res = self.writer.commit_prefix(self.engine.out_buf()), if has_tcp_outbound => {
                    advance_tcp_write(&mut self.engine, res?)?;
                    write_deadline=None;
                }
                outcome = self.udp_tracks.send(self.engine.next_udp()) => {
                    if let Some(packet) = self.engine.pop_outbound_udp() {
                        self.engine.finish_udp(engine_now(), packet, outcome);
                    }
                    // Drain up to 15 additional ready datagrams without starving TCP control.
                    for _ in 0..15 {
                        let Some(next) = self.engine.next_udp() else {
                            break;
                        };
                        let Some(outcome) = self.udp_tracks.try_send(next) else {
                            break;
                        };
                        if let Some(packet) = self.engine.pop_outbound_udp() {
                            self.engine.finish_udp(engine_now(), packet, outcome);
                        }
                    }
                }
                res = self.udp_tracks.receive(udp_scratch) => {
                    let (track_index, is_rtcp, len) = res?;
                    self.receive_udp(track_index, is_rtcp, &udp_scratch[..len]).await?;
                }
                outcome = poll_role_channel(&mut self.role, can_pull_play, egress_batch) => match outcome? {
                    RolePollOutcome::PlayBatch(0) => {
                        tracing::info!("upstream stream closed for rtsp player {}", self.peer_addr);
                        break;
                    }
                    RolePollOutcome::PlayBatch(_) => {
                        let now = engine_now();
                        for frame in egress_batch.drain(..) {
                            self.engine.push_egress_frame(now, frame)?;
                        }
                    }
                    RolePollOutcome::PublisherControl(
                        StreamControl::RequestKeyFrame | StreamControl::RequestLayerKeyFrame { .. },
                    ) => {
                        self.engine.request_publisher_keyframe(engine_now(), uniform_random_f64(0.5, 1.5))?;
                    }
                    RolePollOutcome::PublicationEnded => break,
                },
                _ = sleep_until_opt(next_deadline) => {}
            }
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), self.flush_outbound())
            .await
            .map_err(|elapsed| {
                RtspServerError::timeout(
                    elapsed,
                    frame!(
                        "rtsp.final_drain",
                        pending_bytes = self.engine.pending_outbound_len()
                    ),
                )
            })??;
        Ok(())
    }

    async fn drain_engine(&mut self) -> RtspServerResult<bool> {
        for _ in 0..16 {
            let Some(event) = self.engine.step(engine_now())? else {
                return Ok(self.engine.needs_step());
            };
            self.handle_engine_event(event).await?;
        }
        Ok(true)
    }

    async fn handle_engine_event(&mut self, event: RtspEngineEvent) -> RtspServerResult<()> {
        match event {
            RtspEngineEvent::IngressMediaFrames(frames) => self.publish_ingress(frames).await?,
            RtspEngineEvent::KeyFrameRequested => {
                if let ActiveRtspRole::Playing(subscription) = &self.role
                    && let Err(error) = subscription.request_keyframe()
                    && let Some(count) = self.keyframe_failures.record()
                {
                    yams_diagnostics::log_failure!(
                        DEBUG,
                        "rtsp.keyframe",
                        &error,
                        error.reason(),
                        "RTSP keyframe request was not delivered",
                        count = count,
                        session_id = self.session_id()
                    );
                }
            }
            RtspEngineEvent::ControlRequest(request) => self.respond(request).await?,
        }
        Ok(())
    }

    async fn drain_recording_udp(&mut self, edge: RecordingEdge) -> RtspServerResult<()> {
        if self.engine.mode() == crate::engine::RtspEngineMode::Recording {
            let now = engine_now();
            let packets = self.udp_tracks.recording_tail(edge);
            const PACKETS_PER_TURN: usize = 16;
            for (i, packet) in packets.iter().enumerate() {
                if i != 0 && i.is_multiple_of(PACKETS_PER_TURN) {
                    tokio::task::yield_now().await;
                }
                let frames =
                    self.engine
                        .record_udp(now, packet.index, packet.rtcp, &packet.data)?;
                self.publish_ingress(frames).await?;
            }
        }
        Ok(())
    }

    async fn receive_udp(
        &mut self,
        track_index: usize,
        is_rtcp: bool,
        data: &[u8],
    ) -> RtspServerResult<()> {
        if is_rtcp && self.engine.mode() == crate::engine::RtspEngineMode::Recording {
            self.drain_recording_udp(RecordingEdge::Control(track_index))
                .await?;
            let frames = self
                .engine
                .record_udp(engine_now(), track_index, true, data)?;
            return self.publish_ingress(frames).await;
        }
        if let Some(event) =
            self.engine
                .handle_udp_datagram(engine_now(), track_index, is_rtcp, data)?
        {
            self.handle_engine_event(event).await?;
        }
        Ok(())
    }

    async fn finish_recording(&mut self) -> RtspServerResult<()> {
        self.drain_recording_udp(RecordingEdge::Finish).await?;
        loop {
            let (frames, finished) = self.engine.finish_recording(engine_now());
            self.publish_ingress(frames).await?;
            if finished {
                return Ok(());
            }
        }
    }

    async fn publish_ingress(&mut self, frames: Vec<MediaFrame>) -> RtspServerResult<()> {
        if let ActiveRtspRole::Publishing(publication, _) = &self.role {
            for frame in frames {
                let timeout = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
                tokio::time::timeout_at(
                    self.expires_at.map_or(timeout, |d| d.min(timeout)),
                    publication.send(frame),
                )
                .await
                .map_err(|elapsed| {
                    RtspServerError::timeout(elapsed, frame!("rtsp.publish_frame"))
                })??;
            }
        }
        Ok(())
    }

    pub(crate) async fn cleanup_stream_role(&mut self) -> RtspServerResult<()> {
        let prev_role = std::mem::replace(&mut self.role, ActiveRtspRole::Idle);
        self.expires_at = None;
        self.udp_tracks.clear();
        self.engine.reset_presentation();
        self.obs.reset_presentation();
        match prev_role {
            ActiveRtspRole::Publishing(publication, _) => {
                self.release
                    .close(publication.lifetime(), publication.close())
                    .await?;
            }
            ActiveRtspRole::Playing(subscription) => {
                self.release
                    .close(subscription.lifetime(), subscription.close())
                    .await?;
            }
            ActiveRtspRole::Idle
            | ActiveRtspRole::Announced(_)
            | ActiveRtspRole::Described { .. }
            | ActiveRtspRole::PlayingMulticast { .. } => self.release.resume().await?,
        }
        Ok(())
    }

    async fn flush_outbound(&mut self) -> io::Result<()> {
        while self.engine.has_pending_udp() {
            let outcome = self.udp_tracks.send(self.engine.next_udp()).await;
            if let Some(packet) = self.engine.pop_outbound_udp() {
                self.engine.finish_udp(engine_now(), packet, outcome);
            }
        }
        self.flush_tcp().await
    }

    async fn flush_tcp(&mut self) -> io::Result<()> {
        while self.engine.has_pending_outbound() {
            let n = self.writer.commit_prefix(self.engine.out_buf()).await?;
            advance_tcp_write(&mut self.engine, n)?;
        }
        self.writer.flush().await
    }
}

enum RolePollOutcome {
    PlayBatch(usize),
    PublisherControl(StreamControl),
    PublicationEnded,
}

async fn poll_role_channel(
    role: &mut ActiveRtspRole,
    can_pull_play: bool,
    dst: &mut Vec<MediaFrame>,
) -> RtspServerResult<RolePollOutcome> {
    Ok(match role {
        ActiveRtspRole::Playing(subscription) if can_pull_play => {
            RolePollOutcome::PlayBatch(subscription.recv_many(dst, EGRESS_BATCH_CAP).await?)
        }
        ActiveRtspRole::Publishing(publication, _) => match publication.recv_control().await {
            Some(ctrl) => RolePollOutcome::PublisherControl(ctrl),
            None => RolePollOutcome::PublicationEnded,
        },
        ActiveRtspRole::PlayingMulticast { leases, .. } if !leases.is_empty() => {
            wait_any_multicast_closed(leases).await;
            RolePollOutcome::PlayBatch(0)
        }
        _ => std::future::pending().await,
    })
}

async fn wait_any_multicast_closed(leases: &mut [MulticastMemberLease]) {
    std::future::poll_fn(|cx| {
        for lease in leases.iter_mut() {
            let fut = lease.wait_closed();
            tokio::pin!(fut);
            if fut.poll(cx).is_ready() {
                return std::task::Poll::Ready(());
            }
        }
        std::task::Poll::Pending
    })
    .await;
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;
