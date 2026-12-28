use std::{
    io,
    net::SocketAddr,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use server_utils::tcp::OutboundWriter;
use server_utils::{auth::AdmissionService, playback::Playback};
use stream_center::stream_center::StreamCenterHandle;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadHalf, WriteHalf},
    net::TcpStream,
};

use yams_diagnostics::{FailureCount, ResultExt, frame, log_failure, reason};

use crate::{
    config::RtmpSessionConfig,
    engine::{PlayRejection, RtmpSessionEngine, RtmpTimeoutKind},
    errors::{RtmpServerError, RtmpServerResult},
    obs::RtmpSessionObs,
};

mod binding;
#[cfg(test)]
mod tests;
use binding::ActiveStreamRole;

const READ_SCRATCH_LEN: usize = 16 * 1024;
const OUT_BUF_HIGH_WATERMARK: usize = 512 * 1024;
const EGRESS_BATCH_CAP: usize = 1;

/// Async Tokio TCP/TLS I/O & `StreamCenter` driver around the pure Sans-I/O [`RtmpSessionEngine`].
pub struct RtmpSession<IO = TcpStream> {
    peer_addr: Option<SocketAddr>,
    reader: ReadHalf<IO>,
    writer: OutboundWriter<WriteHalf<IO>>,
    engine: RtmpSessionEngine,
    role: ActiveStreamRole,
    rejected_requests: FailureCount,
    failed_requests: FailureCount,
    center: StreamCenterHandle,
    obs: RtmpSessionObs,
    playback: Playback,
    auth: AdmissionService,
    connection: Option<server_utils::auth::VerifiedConnection>,
    grant: Option<server_utils::auth::Grant>,
}

impl RtmpSession<TcpStream> {
    pub fn new(
        io: TcpStream,
        center: StreamCenterHandle,
        config: RtmpSessionConfig,
        auth: AdmissionService,
    ) -> Self {
        let peer_addr = io.peer_addr().ok();
        if let Err(error) = io.set_nodelay(true) {
            tracing::debug!(operation = "rtmp.nodelay", kind = ?error.kind(), "TCP_NODELAY unavailable");
        }
        Self::with_stream(io, peer_addr, center, config, auth)
    }
}

impl<IO: AsyncRead + AsyncWrite + Unpin + Send> RtmpSession<IO> {
    pub fn with_stream(
        io: IO,
        peer_addr: Option<SocketAddr>,
        center: StreamCenterHandle,
        config: RtmpSessionConfig,
        auth: AdmissionService,
    ) -> Self {
        let (reader, writer) = tokio::io::split(io);
        Self {
            peer_addr,
            reader,
            writer: OutboundWriter::new(writer),
            engine: RtmpSessionEngine::new(config, Instant::now()),
            role: ActiveStreamRole::Idle,
            rejected_requests: FailureCount::default(),
            failed_requests: FailureCount::default(),
            center,
            obs: RtmpSessionObs::noop(),
            auth,
            playback: Playback::default(),
            connection: None,
            grant: None,
        }
    }

    pub fn with_playback(mut self, playback: Playback) -> Self {
        self.playback = playback;
        self
    }

    pub fn with_observability(
        mut self,
        peer_addr: Option<SocketAddr>,
        obs: RtmpSessionObs,
    ) -> Self {
        if peer_addr.is_some() {
            self.peer_addr = peer_addr;
        }
        self.obs = obs;
        self
    }

    pub(crate) fn session_id(&self) -> &str {
        self.obs.session_id()
    }

    pub async fn run(&mut self) -> RtmpServerResult<()> {
        self.obs.on_session_start();

        let mut s1_entropy = [0u8; 1528];
        let mut s2_entropy = [0u8; 1528];
        utils::random::random_fill(&mut s1_entropy);
        utils::random::random_fill(&mut s2_entropy);

        let mut read_scratch = vec![0u8; READ_SCRATCH_LEN];
        let mut egress_batch = Vec::with_capacity(EGRESS_BATCH_CAP);

        loop {
            if self.grant.as_ref().is_some_and(|g| g.is_expired()) {
                return Ok(());
            }
            let mut work = 0;
            // If the prefix filled this batch, its error is already known.
            // Collect it before EOF, a deadline or a new read can mask it.
            while (work < 32 || self.engine.has_pending_aggregate_error())
                && let Some(event) = self.engine.step(
                    Instant::now(),
                    Self::now_epoch_ms(),
                    &s1_entropy,
                    &s2_entropy,
                )?
            {
                work += 1;
                if let Err(err) = self.handle_engine_event(event).await {
                    // A stalled writer has already spent its entire budget.
                    if !matches!(
                        err,
                        RtmpServerError::Timeout(RtmpTimeoutKind::WriteStall { .. })
                    ) {
                        self.flush_after_exit().await;
                    }
                    // Parsing the aggregate failed before the driver tried to
                    // publish its prefix. Report only the secondary failure here.
                    if let Some(primary) = self.engine.take_pending_aggregate_error() {
                        log_failure!(
                            WARN,
                            "rtmp.aggregate_prefix",
                            &err,
                            err.reason(),
                            "RTMP aggregate prefix delivery failed",
                            session_id = self.session_id()
                        );
                        return Err(primary);
                    }
                    return Err(err);
                }
            }
            self.obs.sync_engine(&self.engine.stats());

            let pending_audio = self.engine.pending_audio();
            if let Some((until, codec)) = pending_audio
                && Instant::now() >= until
            {
                self.reject_playback(Instant::now(), PlayRejection::UnsupportedVideo)
                    .await;
                return Err(RtmpServerError::UnsupportedPlaybackVideo(codec));
            }
            match self.engine.handle_timeout(Instant::now()) {
                Some(RtmpTimeoutKind::ReadIdle) => {
                    tracing::debug!(
                        operation = "rtmp.read",
                        session_id = self.session_id(),
                        "Closing idle RTMP reader"
                    );
                    return Ok(());
                }
                Some(stall @ RtmpTimeoutKind::WriteStall { .. }) => return Err(stall.into()),
                None => {}
            }

            let has_outbound = self.engine.has_pending_outbound();
            let can_pull_play = self.engine.is_playing()
                && self.obs.can_queue_egress()
                && self.engine.pending_outbound_len() < OUT_BUF_HIGH_WATERMARK
                && matches!(self.role, ActiveStreamRole::Playing(_));
            let resume = work == 32 || self.engine.needs_step();
            let next_deadline = self
                .engine
                .poll_timeout()
                .into_iter()
                .chain(pending_audio.map(|(until, _)| until))
                .chain(
                    self.grant
                        .as_ref()
                        .and_then(|g| g.expires_at)
                        .map(|t| t.into_std()),
                )
                .min();

            enum LoopAction {
                InboundRead(usize),
                OutboundWritten(usize),
                PlayFramesReceived(usize),
                DeadlineReached,
                PeerClosed,
            }

            let action = {
                let rd = &mut self.reader;
                let wr = &mut self.writer;
                let out_slice = self.engine.out_buf();
                let role = &mut self.role;

                tokio::select! {
                    write_res = wr.commit_prefix(out_slice), if has_outbound => {
                        match write_res {
                            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
                            Ok(n) => LoopAction::OutboundWritten(n),
                            Err(err) if Self::is_transient_io(&err) => continue,
                            Err(err) if Self::is_peer_disconnect(&err) => {
                                tracing::debug!(operation = "rtmp.write", kind = ?err.kind(), session_id = self.session_id(), "RTMP peer disconnected");
                                LoopAction::PeerClosed
                            }
                            Err(err) => return Err(RtmpServerError::Io(err)),
                        }
                    }
                    _=tokio::task::yield_now(),if resume=>LoopAction::DeadlineReached,
                    read_res = rd.read(&mut read_scratch), if !resume => {
                        match read_res {
                            Ok(0) if self.engine.incomplete_input()=>return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
                            Ok(0) => LoopAction::PeerClosed,
                            Ok(n) => LoopAction::InboundRead(n),
                            Err(err) if Self::is_transient_io(&err) => continue,
                            Err(err) if Self::is_peer_disconnect(&err) => {
                                tracing::debug!(operation = "rtmp.read", kind = ?err.kind(), session_id = self.session_id(), "RTMP peer disconnected");
                                LoopAction::PeerClosed
                            }
                            Err(err) => return Err(RtmpServerError::Io(err)),
                        }
                    }
                    count = role.recv_play_batch(&mut egress_batch), if can_pull_play => {
                        LoopAction::PlayFramesReceived(count?)
                    }
                    _ = Self::sleep_until_opt(next_deadline), if next_deadline.is_some() => {
                        LoopAction::DeadlineReached
                    }
                }
            };

            match action {
                LoopAction::InboundRead(n) => {
                    self.engine.feed_inbound(Instant::now(), &read_scratch[..n]);
                }
                LoopAction::OutboundWritten(n) => {
                    self.engine.on_outbound_written(Instant::now(), n);
                    self.obs.sync_engine(&self.engine.stats());
                }
                LoopAction::PlayFramesReceived(0) => {
                    if let Some((_, codec)) = pending_audio {
                        self.reject_playback(Instant::now(), PlayRejection::UnsupportedVideo)
                            .await;
                        return Err(RtmpServerError::UnsupportedPlaybackVideo(codec));
                    }
                    let flushed = self.flush_all_outbound().await;
                    if flushed.as_ref().is_err_and(Self::is_peer_disconnect) {
                        tracing::debug!(
                            session_id = self.session_id(),
                            "RTMP peer closed during final flush"
                        );
                        return Ok(());
                    }
                    flushed.ctx(RtmpServerError::Flush, |error| {
                        frame!(
                            "rtmp.finish_play",
                            pending_bytes = self.engine.pending_outbound_len()
                        )
                        .with_reason(
                            if error.kind() == io::ErrorKind::TimedOut {
                                reason!("rtmp.flush_timeout")
                            } else {
                                reason!("rtmp.flush")
                            },
                        )
                    })?;
                    tracing::info!(
                        "rtmp play stream ended because publisher closed (peer={:?})",
                        self.peer_addr
                    );
                    return Ok(());
                }
                LoopAction::PlayFramesReceived(_count) => {
                    let now = Instant::now();
                    for mut frame in egress_batch.drain(..) {
                        let queued = match self.engine.push_egress_frame(now, &mut frame) {
                            Err(error @ RtmpServerError::UnsupportedPlaybackAudio(_)) => {
                                self.reject_playback(now, PlayRejection::UnsupportedAudio)
                                    .await;
                                return Err(error);
                            }
                            Err(error @ RtmpServerError::UnsupportedPlaybackVideo(_)) => {
                                self.reject_playback(now, PlayRejection::UnsupportedVideo)
                                    .await;
                                return Err(error);
                            }
                            result => result?,
                        };
                        if queued {
                            let end = self
                                .engine
                                .stats()
                                .total_tx_bytes
                                .saturating_add(self.engine.pending_outbound_len() as u64);
                            self.obs
                                .queue_egress(&frame, end, self.engine.sends_mp3_fourcc());
                        }
                    }
                    self.obs.sync_engine(&self.engine.stats());
                }
                LoopAction::DeadlineReached => {}
                LoopAction::PeerClosed => {
                    self.flush_after_exit().await;
                    tracing::debug!(session_id = self.session_id(), "RTMP peer closed");
                    return Ok(());
                }
            }
        }
    }

    // The command stays pinned while writes, EOF, timeouts and bounded
    // read-ahead continue. No later command can overtake an outstanding one.
    async fn external<T>(
        &mut self,
        stage: &'static str,
        operation: impl Future<Output = T>,
    ) -> RtmpServerResult<T> {
        Self::drive_external(
            &mut self.reader,
            &mut self.writer,
            &mut self.engine,
            &mut self.obs,
            self.grant.as_ref().and_then(|g| g.expires_at),
            stage,
            operation,
        )
        .await
    }

    async fn drive_external<T>(
        read: &mut ReadHalf<IO>,
        write: &mut OutboundWriter<WriteHalf<IO>>,
        engine: &mut RtmpSessionEngine,
        obs: &mut RtmpSessionObs,
        expiry: Option<tokio::time::Instant>,
        stage: &'static str,
        operation: impl Future<Output = T>,
    ) -> RtmpServerResult<T> {
        let until = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut buffer = [0; 8192];
        tokio::pin!(operation);
        loop {
            let deadline = engine
                .poll_timeout()
                .map(tokio::time::Instant::from_std)
                .into_iter()
                .chain(expiry)
                .fold(until, std::cmp::min);
            let available = (64 * 1024usize)
                .saturating_sub(engine.buffered_input())
                .min(buffer.len());
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => {
                    // Classify the earliest deadline, even when more than one
                    // expired while this task was waiting to be polled.
                    if let Some(kind) = engine.handle_timeout(deadline.into_std()) {
                        return Err(kind.into());
                    }
                    if expiry.is_some_and(|at| at <= deadline) {
                        return Err(server_utils::auth::AuthError::forbidden("expired grant").into());
                    }
                    return Err(RtmpServerError::OperationTimeout { stage });
                }
                value=&mut operation=>return Ok(value),
                n=write.commit_prefix(engine.out_buf()),if engine.has_pending_outbound()=>{
                    let n=n?;
                    if n==0{return Err(io::Error::from(io::ErrorKind::WriteZero).into());}
                    engine.on_outbound_written(Instant::now(),n);
                    obs.sync_engine(&engine.stats());
                }
                n=read.read(&mut buffer[..available]),if available>0=>{
                    let n=n?;
                    if n==0{return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());}
                    engine.feed_inbound(Instant::now(),&buffer[..n]);
                }
            }
        }
    }

    pub async fn clean_up(&mut self) -> RtmpServerResult<()> {
        self.clean_up_with_reason("closed").await
    }

    pub async fn clean_up_with_reason(&mut self, reason: &str) -> RtmpServerResult<()> {
        self.obs.close(reason);
        self.teardown_active_role().await
    }

    pub async fn log_stats(&self) {
        let stats = self.engine.stats();
        match &self.role {
            ActiveStreamRole::Playing(subscription) => {
                let (rx_audio, rx_video, paused, buf_len) = self
                    .engine
                    .play_state()
                    .map(|p| {
                        (
                            p.receive_audio,
                            p.receive_video,
                            p.paused,
                            p.buffer_length_ms,
                        )
                    })
                    .unwrap_or((true, true, false, None));
                tracing::info!(
                    "play stats: play_id={}, receive_audio={}, receive_video={}, paused={}, buffer_length={:?}, rx_bytes={}, tx_bytes={}",
                    subscription.id(),
                    rx_audio,
                    rx_video,
                    paused,
                    buf_len,
                    stats.total_rx_bytes,
                    stats.total_tx_bytes
                );
            }
            ActiveStreamRole::Publishing(publication) => {
                tracing::info!(
                    "publish stats: publication_id={}, rx_bytes={}, tx_bytes={}",
                    publication.id(),
                    stats.total_rx_bytes,
                    stats.total_tx_bytes
                );
            }
            ActiveStreamRole::Idle => {}
        }
    }

    // Codec discovery can follow Play.Start, including after a track change.
    // Send Play.Failed before closing so a viewer cannot mistake EOF for success.
    async fn reject_playback(&mut self, now: Instant, rejection: PlayRejection) {
        match self.engine.reject_play(now, rejection) {
            Ok(()) => self.flush_after_exit().await,
            Err(error) => log_failure!(
                WARN,
                "rtmp.reject_play",
                &error,
                error.reason(),
                "Failed to encode RTMP playback rejection",
                session_id = self.session_id()
            ),
        }
    }

    // A failed command or peer close already determined the session outcome.
    async fn flush_after_exit(&mut self) {
        if let Err(error) = self.flush_all_outbound().await
            && !Self::is_peer_disconnect(&error)
        {
            log_failure!(
                WARN,
                "rtmp.flush_on_exit",
                &error,
                reason!("rtmp.flush"),
                "RTMP final flush failed",
                session_id = self.session_id(),
                pending_bytes = self.engine.pending_outbound_len(),
                kind = tracing::field::debug(error.kind())
            );
        }
    }

    async fn flush_all_outbound(&mut self) -> io::Result<()> {
        tokio::time::timeout(std::time::Duration::from_secs(2), self.flush_remaining())
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
    }
    async fn flush_remaining(&mut self) -> io::Result<()> {
        while self.engine.has_pending_outbound() {
            let n = self.writer.commit_prefix(self.engine.out_buf()).await?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            self.engine.on_outbound_written(Instant::now(), n);
            self.obs.sync_engine(&self.engine.stats());
        }
        self.writer.flush().await?;
        self.obs.sync_engine(&self.engine.stats());
        Ok(())
    }

    async fn sleep_until_opt(deadline: Option<Instant>) {
        match deadline {
            Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
            None => std::future::pending().await,
        }
    }

    #[inline]
    fn now_epoch_ms() -> u32 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u32
    }

    #[inline]
    fn is_transient_io(err: &io::Error) -> bool {
        matches!(
            err.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        )
    }

    #[inline]
    fn is_peer_disconnect(err: &io::Error) -> bool {
        matches!(
            err.kind(),
            io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::UnexpectedEof
                | io::ErrorKind::BrokenPipe
        )
    }
}
