use std::{
    io,
    net::SocketAddr,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use server_utils::auth::{SharedAuthMiddleware, noop_auth_middleware};
use stream_center::events::StreamCenterEvent;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc,
};

use crate::{
    config::RtmpSessionConfig,
    engine::{RtmpSessionEngine, RtmpTimeoutKind},
    errors::{RtmpServerError, RtmpServerResult},
    obs::RtmpSessionObs,
};

mod binding;
#[cfg(test)]
mod tests;
use binding::ActiveStreamRole;

const READ_SCRATCH_LEN: usize = 16 * 1024;
const OUT_BUF_HIGH_WATERMARK: usize = 512 * 1024;
const EGRESS_BATCH_CAP: usize = 64;

/// Async Tokio TCP I/O & `StreamCenter` driver around the pure Sans-I/O [`RtmpSessionEngine`].
#[derive(Debug)]
pub struct RtmpSession {
    peer_addr: Option<SocketAddr>,
    io: TcpStream,
    engine: RtmpSessionEngine,
    role: ActiveStreamRole,
    stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
    obs: RtmpSessionObs,
    auth: SharedAuthMiddleware,
}

impl RtmpSession {
    pub fn new(
        io: TcpStream,
        stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
        config: RtmpSessionConfig,
    ) -> Self {
        let peer_addr = io.peer_addr().ok();
        let _ = io.set_nodelay(true);
        Self {
            peer_addr,
            io,
            engine: RtmpSessionEngine::new(config, Instant::now()),
            role: ActiveStreamRole::Idle,
            stream_center_event_sender,
            obs: RtmpSessionObs::noop(),
            auth: noop_auth_middleware(),
        }
    }

    pub fn with_auth(mut self, auth: SharedAuthMiddleware) -> Self {
        self.auth = auth;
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

    pub async fn run(&mut self) -> RtmpServerResult<()> {
        self.obs.on_session_start();

        let mut s1_entropy = [0u8; 1528];
        let mut s2_entropy = [0u8; 1528];
        utils::random::random_fill(&mut s1_entropy);
        utils::random::random_fill(&mut s2_entropy);

        let mut read_scratch = vec![0u8; READ_SCRATCH_LEN];
        let mut egress_batch = Vec::with_capacity(EGRESS_BATCH_CAP);

        loop {
            while let Some(event) = self.engine.step(
                Instant::now(),
                Self::now_epoch_ms(),
                &s1_entropy,
                &s2_entropy,
            )? {
                if let Err(err) = self.handle_engine_event(event).await {
                    let _ = self.flush_all_outbound().await;
                    return Err(err);
                }
            }
            self.obs.sync_engine(&self.engine.stats());

            if let Some(timeout_kind) = self.engine.handle_timeout(Instant::now()) {
                match timeout_kind {
                    RtmpTimeoutKind::ReadIdle => {
                        tracing::info!(
                            "rtmp session read idle timeout (peer={:?}), closing",
                            self.peer_addr
                        );
                    }
                    RtmpTimeoutKind::WriteStall => {
                        tracing::warn!(
                            "rtmp session write stall timeout (peer={:?}, pending_out={}), closing",
                            self.peer_addr,
                            self.engine.pending_outbound_len()
                        );
                    }
                }
                return Ok(());
            }

            let has_outbound = self.engine.has_pending_outbound();
            let can_pull_play = self.engine.is_playing()
                && self.engine.pending_outbound_len() < OUT_BUF_HIGH_WATERMARK
                && matches!(self.role, ActiveStreamRole::Playing { .. });
            let next_deadline = self.engine.poll_timeout();

            enum LoopAction {
                InboundRead(usize),
                OutboundWritten(usize),
                PlayFramesReceived(usize),
                DeadlineReached,
                PeerClosed,
            }

            let action = {
                let (mut rd, mut wr) = self.io.split();
                let out_slice = self.engine.out_buf();
                let role = &mut self.role;

                tokio::select! {
                    write_res = wr.write(out_slice), if has_outbound => {
                        match write_res {
                            Ok(0) => LoopAction::PeerClosed,
                            Ok(n) => LoopAction::OutboundWritten(n),
                            Err(err) if Self::is_transient_io(&err) => continue,
                            Err(err) if Self::is_peer_disconnect(&err) => {
                                tracing::info!("rtmp peer disconnected during write: {}", err);
                                LoopAction::PeerClosed
                            }
                            Err(err) => return Err(RtmpServerError::Io(err)),
                        }
                    }
                    read_res = rd.read(&mut read_scratch) => {
                        match read_res {
                            Ok(0) => LoopAction::PeerClosed,
                            Ok(n) => LoopAction::InboundRead(n),
                            Err(err) if Self::is_transient_io(&err) => continue,
                            Err(err) if Self::is_peer_disconnect(&err) => {
                                tracing::info!("rtmp peer disconnected during read: {}", err);
                                LoopAction::PeerClosed
                            }
                            Err(err) => return Err(RtmpServerError::Io(err)),
                        }
                    }
                    count = role.recv_play_batch(&mut egress_batch), if can_pull_play => {
                        LoopAction::PlayFramesReceived(count)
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
                    let _ = self.flush_all_outbound().await;
                    tracing::info!(
                        "rtmp play stream ended because publisher closed (peer={:?})",
                        self.peer_addr
                    );
                    return Ok(());
                }
                LoopAction::PlayFramesReceived(_count) => {
                    let now = Instant::now();
                    for frame in egress_batch.drain(..) {
                        if self.engine.push_egress_frame(now, &frame)? {
                            self.obs.on_egress_frame_sent(&frame);
                        }
                    }
                    self.obs.sync_engine(&self.engine.stats());
                }
                LoopAction::DeadlineReached => {}
                LoopAction::PeerClosed => {
                    let _ = self.flush_all_outbound().await;
                    tracing::info!("rtmp connection closed cleanly by peer");
                    return Ok(());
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
            ActiveStreamRole::Playing { play_id, .. } => {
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
                    play_id,
                    rx_audio,
                    rx_video,
                    paused,
                    buf_len,
                    stats.total_rx_bytes,
                    stats.total_tx_bytes
                );
            }
            ActiveStreamRole::Publishing { stream_id, .. } => {
                tracing::info!(
                    "publish stats: stream={}, rx_bytes={}, tx_bytes={}",
                    stream_id,
                    stats.total_rx_bytes,
                    stats.total_tx_bytes
                );
            }
            ActiveStreamRole::Idle => {}
        }
    }

    async fn flush_all_outbound(&mut self) -> io::Result<()> {
        while self.engine.has_pending_outbound() {
            let n = self.io.write(self.engine.out_buf()).await?;
            if n == 0 {
                break;
            }
            self.engine.on_outbound_written(Instant::now(), n);
        }
        self.io.flush().await?;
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
