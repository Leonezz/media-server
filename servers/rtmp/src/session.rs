use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use ::stream_center::{
    events::{EndpointInfo, StreamCenterEvent, SubscribeResponse},
    gop::MediaFrame,
    stream_center::StreamCenter,
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier},
};
use server_utils::auth::{
    AuthAction, AuthCredential, AuthDecision, AuthProtocol, AuthRequest, SharedAuthMiddleware,
    noop_auth_middleware,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc,
};
use uuid::Uuid;

use crate::{
    config::RtmpSessionConfig,
    engine::{RtmpEngineEvent, RtmpPublishReply, RtmpSessionEngine, RtmpTimeoutKind},
    errors::{RtmpServerError, RtmpServerResult},
    obs::RtmpSessionObs,
};

const READ_SCRATCH_LEN: usize = 16 * 1024;
const OUT_BUF_HIGH_WATERMARK: usize = 512 * 1024;
const EGRESS_BATCH_CAP: usize = 64;

#[derive(Debug)]
enum ActiveStreamRole {
    Idle,
    Publishing {
        app: String,
        stream_name: String,
        frame_sender: mpsc::Sender<MediaFrame>,
    },
    Playing {
        app: String,
        stream_name: String,
        play_id: Uuid,
        frame_receiver: mpsc::Receiver<MediaFrame>,
    },
}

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
                    count = Self::recv_play_batch(role, &mut egress_batch), if can_pull_play => {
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
            ActiveStreamRole::Publishing {
                app, stream_name, ..
            } => {
                tracing::info!(
                    "publish stats: stream={}/{}, rx_bytes={}, tx_bytes={}",
                    app,
                    stream_name,
                    stats.total_rx_bytes,
                    stats.total_tx_bytes
                );
            }
            ActiveStreamRole::Idle => {}
        }
    }

    async fn handle_engine_event(&mut self, event: RtmpEngineEvent) -> RtmpServerResult<()> {
        match event {
            RtmpEngineEvent::HandshakeCompleted { mode } => {
                tracing::debug!("rtmp handshake completed ({:?})", mode);
                self.obs.on_handshake_done();
            }
            RtmpEngineEvent::Connected(info) => {
                self.obs.on_connected(&info);
                tracing::info!("rtmp connect done: {:?}", info);
            }
            RtmpEngineEvent::PublishRequested {
                app,
                stream_name,
                stream_context,
                reply,
            } => {
                self.handle_publish_requested(app, stream_name, stream_context, reply)
                    .await?;
            }
            RtmpEngineEvent::UnpublishRequested { .. } => {
                let _ = self.teardown_active_role().await;
            }
            RtmpEngineEvent::PlayRequested {
                app,
                stream_name,
                stream_context,
                ..
            } => {
                self.handle_play_requested(app, stream_name, stream_context)
                    .await?;
            }
            RtmpEngineEvent::StreamDeleted { .. } => {
                let _ = self.teardown_active_role().await;
                self.obs.on_stream_deleted();
            }
            RtmpEngineEvent::IngressMediaFrames(frames) => {
                let ActiveStreamRole::Publishing { frame_sender, .. } = &self.role else {
                    return Ok(());
                };
                for frame in frames {
                    self.obs.on_ingress_frame(&frame);
                    frame_sender.send(frame).await.map_err(|err| {
                        tracing::error!("send media frame to stream center failed: {:?}", err);
                        RtmpServerError::ChannelSendFailed {
                            backtrace: std::backtrace::Backtrace::capture(),
                        }
                    })?;
                }
            }
        }
        Ok(())
    }

    async fn handle_publish_requested(
        &mut self,
        app: String,
        stream_name: String,
        stream_context: HashMap<String, String>,
        reply: RtmpPublishReply,
    ) -> RtmpServerResult<()> {
        let auth_req = AuthRequest::new(AuthProtocol::Rtmp, AuthAction::Publish)
            .with_stream(app.clone(), stream_name.clone())
            .with_peer_addr(self.peer_addr)
            .with_credential(AuthCredential::from_query_params(&stream_context))
            .with_query_params(stream_context.clone());

        match self.auth.authenticate(&auth_req).await {
            AuthDecision::Allow => {}
            AuthDecision::Unauthorized { reason, .. } | AuthDecision::Forbidden { reason } => {
                let _ = self.engine.reject_publish(Instant::now(), &reply, &reason);
                return Err(RtmpServerError::AuthDenied(reason));
            }
        }

        // Tear down any previous stream role on this connection before re-publishing.
        let _ = self.teardown_active_role().await;

        let publish_res = StreamCenter::publish_with_endpoint(
            &self.stream_center_event_sender,
            PublishProtocol::RTMP,
            &StreamIdentifier {
                stream_name: stream_name.clone(),
                app: app.clone(),
            },
            EndpointInfo::new(Some(self.obs.session_id().to_owned()), self.peer_addr),
            &stream_context,
        )
        .await;

        match publish_res {
            Ok(publish_response) => {
                let stream_key = format!("{app}/{stream_name}");
                self.obs.on_publish_started(&stream_key);
                self.role = ActiveStreamRole::Publishing {
                    app,
                    stream_name,
                    frame_sender: publish_response.frame_sender,
                };
                self.engine.accept_publish(Instant::now(), &reply)?;
                Ok(())
            }
            Err(err) => {
                let reason = err.to_string();
                self.engine
                    .reject_publish(Instant::now(), &reply, &reason)?;
                if matches!(reply, RtmpPublishReply::Call { .. }) {
                    // Preserve legacy `releaseStream` / `FCPublish` behavior where call errors
                    // return `_error` without tearing down the TCP connection immediately.
                    Ok(())
                } else {
                    Err(err.into())
                }
            }
        }
    }

    async fn handle_play_requested(
        &mut self,
        app: String,
        stream_name: String,
        stream_context: HashMap<String, String>,
    ) -> RtmpServerResult<()> {
        let auth_req = AuthRequest::new(AuthProtocol::Rtmp, AuthAction::Play)
            .with_stream(app.clone(), stream_name.clone())
            .with_peer_addr(self.peer_addr)
            .with_credential(AuthCredential::from_query_params(&stream_context))
            .with_query_params(stream_context.clone());

        match self.auth.authenticate(&auth_req).await {
            AuthDecision::Allow => {}
            AuthDecision::Unauthorized { reason, .. } | AuthDecision::Forbidden { reason } => {
                let _ = self.engine.reject_play_auth(Instant::now(), &reason);
                return Err(RtmpServerError::AuthDenied(reason));
            }
        }

        let _ = self.teardown_active_role().await;

        let subscribe_res: RtmpServerResult<SubscribeResponse> =
            StreamCenter::subscribe_with_endpoint(
                &self.stream_center_event_sender,
                PlayProtocol::RTMP,
                &StreamIdentifier {
                    stream_name: stream_name.clone(),
                    app: app.clone(),
                },
                EndpointInfo::new(Some(self.obs.session_id().to_owned()), self.peer_addr),
                &stream_context,
            )
            .await
            .map_err(Into::into);

        match subscribe_res {
            Ok(response) => {
                let stream_key = format!("{app}/{stream_name}");
                self.obs.on_play_started(&stream_key, response.subscribe_id);
                self.role = ActiveStreamRole::Playing {
                    app,
                    stream_name,
                    play_id: response.subscribe_id,
                    frame_receiver: response.media_receiver,
                };
                self.engine.accept_play(Instant::now())?;
            }
            Err(err) => {
                tracing::warn!(
                    "rtmp subscribe failed for {}/{}: {:?}",
                    app,
                    stream_name,
                    err
                );
                self.engine.reject_play_not_found(Instant::now())?;
            }
        }

        Ok(())
    }

    async fn teardown_active_role(&mut self) -> RtmpServerResult<()> {
        let prev = std::mem::replace(&mut self.role, ActiveStreamRole::Idle);
        match prev {
            ActiveStreamRole::Idle => Ok(()),
            ActiveStreamRole::Publishing {
                app, stream_name, ..
            } => {
                StreamCenter::unpublish(
                    &self.stream_center_event_sender,
                    &StreamIdentifier { stream_name, app },
                )
                .await?;
                Ok(())
            }
            ActiveStreamRole::Playing {
                app,
                stream_name,
                play_id,
                ..
            } => {
                StreamCenter::unsubscribe(
                    &self.stream_center_event_sender,
                    play_id,
                    &StreamIdentifier { stream_name, app },
                )
                .await?;
                Ok(())
            }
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

    async fn recv_play_batch(role: &mut ActiveStreamRole, dst: &mut Vec<MediaFrame>) -> usize {
        match role {
            ActiveStreamRole::Playing { frame_receiver, .. } => {
                dst.clear();
                frame_receiver.recv_many(dst, EGRESS_BATCH_CAP).await
            }
            _ => std::future::pending().await,
        }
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
        video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
    };
    use rtmp_formats::{
        chunk::{RtmpChunkMessageBody, errors::ChunkMessageError, reader::Reader, writer::Writer},
        commands::{
            ConnectCommandRequest, ConnectCommandRequestObject, CreateStreamCommandRequest,
            PlayCommand, PublishCommand,
        },
        handshake::{C0S0Packet, C1S1Packet, Version, consts::RTMP_HANDSHAKE_SIZE},
        message::RtmpUserMessageBody,
        protocol_control::{ProtocolControlMessage, SetChunkSize},
        user_control::UserControlEvent,
    };
    use stream_center::{gop::MediaFrame, stream_center::StreamCenter};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };
    use tokio_util::bytes::{Bytes, BytesMut};
    use wire_codec::{ByteWriter, WireEncode};

    use super::*;

    async fn client_simple_handshake(stream: &mut TcpStream) -> BytesMut {
        let mut c0c1 = BytesMut::new();
        C0S0Packet {
            version: Version::V3,
        }
        .encode(&mut ByteWriter::new(&mut c0c1))
        .unwrap();
        C1S1Packet {
            timestamp: Duration::from_millis(10),
            zeros: 0,
            random_bytes: [0x5A; 1528],
        }
        .encode(&mut ByteWriter::new(&mut c0c1))
        .unwrap();
        stream.write_all(&c0c1).await.unwrap();

        let mut rx = BytesMut::with_capacity(4096);
        while rx.len() < 1 + 2 * RTMP_HANDSHAKE_SIZE {
            let n = stream.read_buf(&mut rx).await.unwrap();
            assert!(n > 0);
        }
        let _s0s1s2 = rx.split_to(1 + 2 * RTMP_HANDSHAKE_SIZE);
        stream
            .write_all(&[0xA5; RTMP_HANDSHAKE_SIZE])
            .await
            .unwrap();
        rx
    }

    #[tokio::test]
    async fn tcp_loopback_publish_and_full_duplex_play_with_live_ping() {
        tokio::time::timeout(Duration::from_secs(3), tcp_loopback_inner())
            .await
            .expect("tcp_loopback timed out");
    }

    async fn tcp_loopback_inner() {
        let mut center = StreamCenter::default();
        let center_tx = center.get_event_sender();
        let center_task = tokio::spawn(async move {
            let _ = center.run().await;
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_center_tx = center_tx.clone();

        let accept_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (sock, _) = listener.accept().await.unwrap();
                let tx = server_center_tx.clone();
                tokio::spawn(async move {
                    let mut sess = RtmpSession::new(
                        sock,
                        tx,
                        RtmpSessionConfig {
                            chunk_size: 4096,
                            write_timeout_ms: 5_000,
                            read_timeout_ms: 5_000,
                        },
                    );
                    let _ = sess.run().await;
                    let _ = sess.clean_up().await;
                });
            }
        });

        // 1. Connect Publisher
        let mut pub_sock = TcpStream::connect(addr).await.unwrap();
        let mut pub_rx = client_simple_handshake(&mut pub_sock).await;
        let mut pub_reader = Reader::new();

        let mut pub_writer = Writer::new();
        pub_writer.write_set_chunk_size(4096).unwrap();
        pub_writer
            .write_connect_request(ConnectCommandRequest::new(ConnectCommandRequestObject {
                app: "live".to_owned(),
                tc_url: format!("rtmp://{addr}/live"),
                ..Default::default()
            }))
            .unwrap();
        pub_writer
            .write_create_stream_request(CreateStreamCommandRequest::new(2.0))
            .unwrap();
        pub_writer
            .write_publish_request(PublishCommand::new("test_stream", "live"))
            .unwrap();
        pub_sock.write_all(&pub_writer.take_bytes()).await.unwrap();

        // Wait until publisher receives `onStatus(NetStream.Publish.Start)`
        let mut publish_ready = false;
        while !publish_ready {
            loop {
                match pub_reader.read(&mut pub_rx, false) {
                    Ok(Some(msg)) => {
                        if let RtmpChunkMessageBody::ProtocolControl(
                            ProtocolControlMessage::SetChunkSize(SetChunkSize { chunk_size }),
                        ) = &msg.chunk_message_body
                        {
                            pub_reader.set_chunk_size(*chunk_size as usize);
                        }
                        if let RtmpChunkMessageBody::RtmpUserMessage(body) = &msg.chunk_message_body
                            && matches!(
                                **body,
                                RtmpUserMessageBody::S2Command(
                                    rtmp_formats::commands::RtmpS2CCommands::OnStatus(_)
                                )
                            )
                        {
                            publish_ready = true;
                        }
                    }
                    Ok(None) => break,
                    Err(ChunkMessageError::IncompleteChunk) => continue,
                    Err(e) => panic!("pub decode error: {e:?}"),
                }
            }
            if !publish_ready {
                pub_sock.read_buf(&mut pub_rx).await.unwrap();
            }
        }

        // 2. Connect Player
        let mut play_sock = TcpStream::connect(addr).await.unwrap();
        let mut play_rx = client_simple_handshake(&mut play_sock).await;
        let mut play_reader = Reader::new();

        let mut play_writer = Writer::new();
        play_writer
            .write_connect_request(ConnectCommandRequest::new(ConnectCommandRequestObject {
                app: "live".to_owned(),
                tc_url: format!("rtmp://{addr}/live"),
                ..Default::default()
            }))
            .unwrap();
        play_writer
            .write_create_stream_request(CreateStreamCommandRequest::new(2.0))
            .unwrap();
        play_writer
            .write_play_request(PlayCommand::new("test_stream", -2, -1, false))
            .unwrap();
        play_sock
            .write_all(&play_writer.take_bytes())
            .await
            .unwrap();

        // Wait until player receives `NetStream.Play.Start`
        let mut play_ready = false;
        while !play_ready {
            loop {
                match play_reader.read(&mut play_rx, false) {
                    Ok(Some(msg)) => {
                        if let RtmpChunkMessageBody::ProtocolControl(
                            ProtocolControlMessage::SetChunkSize(SetChunkSize { chunk_size }),
                        ) = &msg.chunk_message_body
                        {
                            play_reader.set_chunk_size(*chunk_size as usize);
                        }
                        if let RtmpChunkMessageBody::RtmpUserMessage(body) = &msg.chunk_message_body
                            && matches!(
                                **body,
                                RtmpUserMessageBody::S2Command(
                                    rtmp_formats::commands::RtmpS2CCommands::OnStatus(_)
                                )
                            )
                        {
                            play_ready = true;
                        }
                    }
                    Ok(None) => break,
                    Err(ChunkMessageError::IncompleteChunk) => continue,
                    Err(e) => panic!("play decode error: {e:?}"),
                }
            }
            if !play_ready {
                play_sock.read_buf(&mut play_rx).await.unwrap();
            }
        }

        // 3. Publisher sends Enhanced-RTMP VP8 video + Opus audio (so MixQueue has both A+V and pops immediately!),
        // AND Player simultaneously sends PingRequest(4242)!
        let vp8_frame = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(33),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[
                    0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00,
                ]),
            },
        };
        let opus_frame = MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                33_000_000,
            ),
            payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE]),
        };

        let expected_vp8_payload = flv_adapter::media_frame_to_flv_tag(&vp8_frame, 4)
            .unwrap()
            .body_with_filter
            .encode_to_bytes()
            .unwrap();
        let opus_payload = flv_adapter::media_frame_to_flv_tag(&opus_frame, 4)
            .unwrap()
            .body_with_filter
            .encode_to_bytes()
            .unwrap();

        pub_writer
            .write_video(expected_vp8_payload.clone(), 33)
            .unwrap();
        pub_writer.write_audio(opus_payload, 33).unwrap();
        // Send second video frame so subscriber gets both GOP-dump and live frame
        pub_writer
            .write_video(expected_vp8_payload.clone(), 66)
            .unwrap();
        pub_sock.write_all(&pub_writer.take_bytes()).await.unwrap();

        play_writer.write_ping_request(4242).unwrap();
        play_sock
            .write_all(&play_writer.take_bytes())
            .await
            .unwrap();

        let mut got_video = false;
        let mut got_pong = false;
        while !(got_video && got_pong) {
            loop {
                match play_reader.read(&mut play_rx, false) {
                    Ok(Some(msg)) => match msg.chunk_message_body {
                        RtmpChunkMessageBody::RtmpUserMessage(body) => {
                            if let RtmpUserMessageBody::Video { payload } = *body {
                                assert_eq!(payload, expected_vp8_payload);
                                got_video = true;
                            }
                        }
                        RtmpChunkMessageBody::UserControl(UserControlEvent::PingResponse {
                            timestamp: 4242,
                        }) => {
                            got_pong = true;
                        }
                        _ => {}
                    },
                    Ok(None) => break,
                    Err(ChunkMessageError::IncompleteChunk) => continue,
                    Err(e) => panic!("play media decode error: {e:?}"),
                }
            }
            if !(got_video && got_pong) {
                play_sock.read_buf(&mut play_rx).await.unwrap();
            }
        }

        drop(play_sock);
        drop(pub_sock);
        let _ = accept_task.await;
        center_task.abort();
    }
}
