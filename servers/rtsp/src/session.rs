//! Drive RTSP framing, the media source and transport readiness on one task.
use std::{io, net::SocketAddr, time::Instant};

use rtp_session::clock::ClockAnchor;
use server_utils::auth::{SharedAuthMiddleware, noop_auth_middleware};
use stream_center::{
    control::StreamControl, events::StreamCenterEvent, gop::MediaFrame,
    stream_center::StreamCenter, stream_source::StreamIdentifier,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf},
    net::TcpStream,
    sync::mpsc::{self, UnboundedSender},
};
use utils::random::uniform_random_f64;

use crate::{
    engine::{RtspEngineEvent, RtspServerEngine},
    errors::RtspServerResult,
    middleware::RtspMiddleware,
    obs::RtspSessionObs,
};

mod control;
mod udp;
use udp::UdpTracks;

const TCP_READ_SCRATCH_LEN: usize = 16 * 1024;
const UDP_READ_SCRATCH_LEN: usize = 2048;
const OUT_BUF_HIGH_WATERMARK: usize = 512 * 1024;
const EGRESS_BATCH_CAP: usize = 64;

#[derive(Debug)]
enum ActiveRtspRole {
    Idle,
    Publishing {
        stream_id: StreamIdentifier,
        frame_sender: mpsc::Sender<MediaFrame>,
        control_receiver: mpsc::Receiver<StreamControl>,
    },
    Playing {
        frame_receiver: stream_center::events::MediaReceiver,
        control_sender: mpsc::Sender<StreamControl>,
    },
}

/// Single-loop async Tokio TCP/UDP & `StreamCenter` driver around [`RtspServerEngine`].
pub struct RtspSession<IO = TcpStream> {
    stream_center_event_sender: UnboundedSender<StreamCenterEvent>,
    reader: ReadHalf<IO>,
    writer: WriteHalf<IO>,
    peer_addr: SocketAddr,
    engine: RtspServerEngine,
    role: ActiveRtspRole,
    udp_tracks: UdpTracks,
    obs: RtspSessionObs,
    auth: SharedAuthMiddleware,
}

impl<IO> RtspSession<IO>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send,
{
    pub fn new(
        stream_center_event_sender: UnboundedSender<StreamCenterEvent>,
        io: IO,
        peer_addr: SocketAddr,
    ) -> Self {
        let (reader, writer) = tokio::io::split(io);
        Self {
            stream_center_event_sender,
            reader,
            writer,
            peer_addr,
            engine: RtspServerEngine::new(ClockAnchor::now()),
            role: ActiveRtspRole::Idle,
            udp_tracks: UdpTracks::default(),
            obs: RtspSessionObs::noop(),
            auth: noop_auth_middleware(),
        }
    }

    pub fn with_auth(mut self, auth: SharedAuthMiddleware) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_observability(mut self, obs: RtspSessionObs) -> Self {
        if let Some(mid) = obs.make_middleware() {
            self.engine.add_middleware(mid);
        }
        self.obs = obs;
        self
    }

    pub fn finish_observability(&mut self, reason: &str) {
        self.obs.close(reason);
    }

    pub fn with_middleware(mut self, middleware: Box<dyn RtspMiddleware + Send>) -> Self {
        self.engine.add_middleware(middleware);
        self
    }

    pub async fn run(&mut self) -> RtspServerResult<()> {
        tracing::info!("rtsp session is running, peer={}", self.peer_addr);
        let mut tcp_scratch = vec![0u8; TCP_READ_SCRATCH_LEN];
        let mut udp_scratch = vec![0u8; UDP_READ_SCRATCH_LEN];
        let mut egress_batch = Vec::with_capacity(EGRESS_BATCH_CAP);

        let run_res = self
            .event_loop(&mut tcp_scratch, &mut udp_scratch, &mut egress_batch)
            .await;
        self.cleanup_stream_role().await;
        run_res
    }

    async fn event_loop(
        &mut self,
        tcp_scratch: &mut [u8],
        udp_scratch: &mut [u8],
        egress_batch: &mut Vec<MediaFrame>,
    ) -> RtspServerResult<()> {
        loop {
            self.drain_engine().await?;

            self.engine
                .handle_timeout(Instant::now(), uniform_random_f64(0.5, 1.5))?;
            self.drain_engine().await?;

            let has_tcp_outbound = self.engine.has_pending_outbound();
            let can_pull_play = self.engine.is_playing()
                && self.engine.pending_outbound_len() < OUT_BUF_HIGH_WATERMARK;
            let next_deadline = self.engine.poll_timeout();

            tokio::select! {
                res = self.reader.read(tcp_scratch) => match res {
                    Ok(0) => break,
                    Ok(n) => self.engine.feed_inbound(&tcp_scratch[..n]),
                    Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {
                        tracing::info!("rtsp connection reset by peer: {}", self.peer_addr);
                        break;
                    }
                    Err(err) => return Err(err.into()),
                },
                res = self.writer.write(self.engine.out_buf()), if has_tcp_outbound => {
                    let n = res?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "rtsp tcp write returned 0 bytes",
                        ).into());
                    }
                    self.engine.on_outbound_written(n);
                }
                res = self.udp_tracks.receive(udp_scratch) => {
                    let (track_index, is_rtcp, len) = res?;
                    if let Some(event) = self.engine.handle_udp_datagram(
                        Instant::now(), track_index, is_rtcp, &udp_scratch[..len],
                    )? {
                        self.handle_engine_event(event).await?;
                    }
                }
                outcome = poll_role_channel(&mut self.role, can_pull_play, egress_batch) => match outcome {
                    RolePollOutcome::PlayBatch(0) => {
                        tracing::info!("upstream stream closed for rtsp player {}", self.peer_addr);
                        break;
                    }
                    RolePollOutcome::PlayBatch(_) => {
                        let now = Instant::now();
                        for frame in egress_batch.drain(..) {
                            self.engine.push_egress_frame(now, frame)?;
                        }
                    }
                    RolePollOutcome::PublisherControl(
                        StreamControl::RequestKeyFrame | StreamControl::RequestLayerKeyFrame { .. },
                    ) => {
                        self.engine.request_publisher_keyframe(Instant::now(), uniform_random_f64(0.5, 1.5))?;
                    }
                    RolePollOutcome::PublisherControl(_) => {}
                },
                _ = sleep_until_opt(next_deadline) => {}
            }
        }
        let _ = self.flush_all_tcp_outbound().await;
        Ok(())
    }

    async fn drain_engine(&mut self) -> RtspServerResult<()> {
        while let Some(event) = self.engine.step(Instant::now())? {
            self.handle_engine_event(event).await?;
        }
        self.udp_tracks.flush(&mut self.engine).await;
        Ok(())
    }

    async fn handle_engine_event(&mut self, event: RtspEngineEvent) -> RtspServerResult<()> {
        match event {
            RtspEngineEvent::IngressMediaFrames(frames) => {
                if let ActiveRtspRole::Publishing {
                    ref frame_sender, ..
                } = self.role
                {
                    for frame in frames {
                        if frame_sender.send(frame).await.is_err() {
                            return Err(io::Error::new(
                                io::ErrorKind::BrokenPipe,
                                "stream center frame receiver closed",
                            )
                            .into());
                        }
                    }
                }
            }
            RtspEngineEvent::KeyFrameRequested => {
                if let ActiveRtspRole::Playing {
                    ref control_sender, ..
                } = self.role
                {
                    let _ = control_sender.try_send(StreamControl::RequestKeyFrame);
                }
            }
            RtspEngineEvent::ControlRequest(request) => self.respond(request).await?,
        }
        Ok(())
    }

    pub(crate) async fn cleanup_stream_role(&mut self) {
        let prev_role = std::mem::replace(&mut self.role, ActiveRtspRole::Idle);
        match prev_role {
            ActiveRtspRole::Idle => {}
            ActiveRtspRole::Publishing { stream_id, .. } => {
                if let Err(err) =
                    StreamCenter::unpublish(&self.stream_center_event_sender, &stream_id).await
                {
                    tracing::debug!("rtsp unpublish cleanup notice: {}", err);
                }
            }
            ActiveRtspRole::Playing { .. } => {}
        }
    }

    async fn flush_all_tcp_outbound(&mut self) -> io::Result<()> {
        while self.engine.has_pending_outbound() {
            let n = self.writer.write(self.engine.out_buf()).await?;
            if n == 0 {
                break;
            }
            self.engine.on_outbound_written(n);
        }
        self.writer.flush().await
    }
}

enum RolePollOutcome {
    PlayBatch(usize),
    PublisherControl(StreamControl),
}

async fn poll_role_channel(
    role: &mut ActiveRtspRole,
    can_pull_play: bool,
    dst: &mut Vec<MediaFrame>,
) -> RolePollOutcome {
    match role {
        ActiveRtspRole::Playing { frame_receiver, .. } if can_pull_play => {
            RolePollOutcome::PlayBatch(frame_receiver.recv_many(dst, EGRESS_BATCH_CAP).await)
        }
        ActiveRtspRole::Publishing {
            control_receiver, ..
        } => match control_receiver.recv().await {
            Some(ctrl) => RolePollOutcome::PublisherControl(ctrl),
            None => std::future::pending().await,
        },
        _ => std::future::pending().await,
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;
