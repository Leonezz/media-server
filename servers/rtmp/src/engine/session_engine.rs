use std::{
    cmp::min,
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

use flv_adapter::FlvDemuxState;
use flv_formats::tag::{
    FLVTag,
    flv_tag_header::{FLVTagHeader, FLVTagType},
};
use rtmp_formats::{
    chunk::{
        self, ChunkMessage, ChunkMessageCommonHeader, RtmpChunkMessageBody,
        errors::ChunkMessageError,
    },
    commands::{
        CallCommandRequest, ConnectCommandRequest, ConnectCommandRequestObject,
        CreateStreamCommandRequest, DeleteStreamCommand, PauseCommand, Play2Command, PlayCommand,
        PublishCommand, ReceiveAudioCommand, ReceiveVideoCommand, RtmpC2SCommands, SeekCommand,
        consts::RESPONSE_STREAM_ID,
    },
    message::RtmpUserMessageBody,
    protocol_control::{
        AbortMessage, Acknowledgement, ProtocolControlMessage, SetChunkSize,
        SetPeerBandWidthLimitType, SetPeerBandwidth, WindowAckSize,
    },
    user_control::UserControlEvent,
};
use server_utils::stream_properities::StreamProperties;
use stream_center::gop::MediaFrame;
use tokio_util::{
    bytes::{Buf, Bytes, BytesMut},
    either::Either,
};
use url::Url;
use wire_codec::{ByteReader, WireDecode, WireEncode};

use crate::{
    config::RtmpSessionConfig,
    consts::{DEFAULT_WINDOW_ACK_SIZE, FMS_CAPABILITIES, FMSVER, response_code, response_level},
    errors::{RtmpServerError, RtmpServerResult},
};

use super::handshake::{RtmpHandshakeMode, RtmpServerHandshakeEngine};

#[derive(Debug, Clone, PartialEq)]
pub enum RtmpPublishReply {
    /// Triggered by `releaseStream` or `FCPublish` RPC call; reply is `_result` / `_error`.
    Call { transaction_id: f64 },
    /// Triggered by `publish` command; reply is `onStatus(NetStream.Publish.Start | Rejected)`.
    PublishCommand { publishing_type: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtmpPlayState {
    pub message_stream_id: u32,
    pub receive_audio: bool,
    pub receive_video: bool,
    pub paused: bool,
    pub buffer_length_ms: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtmpEnginePhase {
    Handshaking,
    Handshaken,
    Connected,
    PendingPublish,
    Publishing,
    PendingPlay { message_stream_id: u32, reset: bool },
    Playing(RtmpPlayState),
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtmpTimeoutKind {
    ReadIdle,
    WriteStall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtmpEngineStats {
    pub total_rx_bytes: u64,
    pub total_tx_bytes: u64,
    pub in_chunk_size: u32,
    pub out_chunk_size: u32,
    pub window_ack_size: Option<u32>,
    pub peer_bandwidth: Option<u32>,
}

#[derive(Debug)]
pub enum RtmpEngineEvent {
    HandshakeCompleted {
        mode: RtmpHandshakeMode,
    },
    Connected(ConnectCommandRequestObject),
    PublishRequested {
        app: String,
        stream_name: String,
        stream_context: HashMap<String, String>,
        reply: RtmpPublishReply,
    },
    UnpublishRequested {
        app: String,
        stream_name: String,
    },
    PlayRequested {
        app: String,
        stream_name: String,
        stream_context: HashMap<String, String>,
        message_stream_id: u32,
        reset: bool,
    },
    StreamDeleted {
        app: String,
        stream_name: String,
        was_publishing: bool,
        was_playing: bool,
    },
    IngressMediaFrames(Vec<MediaFrame>),
}

/// Pure Sans-I/O RTMP Server Session State Machine.
///
/// Owns C0/C1/C2 handshake, Chunk Stream mux/demux, Window Ack & Peer Bandwidth flow control,
/// NetConnection / NetStream command state transitions, FLV / Enhanced-RTMP multi-codec media
/// framing, and monotonic `Instant` read/write deadlines without performing any socket I/O or syscalls.
#[derive(Debug)]
pub struct RtmpSessionEngine {
    handshake: RtmpServerHandshakeEngine,
    chunk_reader: chunk::reader::Reader,
    chunk_writer: chunk::writer::Writer,
    in_buf: BytesMut,
    out_buf: BytesMut,

    in_chunk_size: u32,
    out_chunk_size: u32,
    peer_window_ack_size: Option<u32>,
    last_acked_total_rx: u64,
    peer_bandwidth: Option<SetPeerBandwidth>,
    peer_acked_sequence: Option<u32>,

    total_rx_bytes: u64,
    total_tx_bytes: u64,

    phase: RtmpEnginePhase,
    connect_info: ConnectCommandRequestObject,
    stream_properties: StreamProperties,
    ingress_demux: FlvDemuxState,
    egress_nalu_length: Option<u8>,
    client_receive_audio: bool,
    client_receive_video: bool,
    client_buffer_length_ms: Option<u32>,

    last_rx_at: Instant,
    pending_write_since: Option<Instant>,
    read_timeout: Duration,
    write_timeout: Duration,

    events: VecDeque<RtmpEngineEvent>,
}

impl RtmpSessionEngine {
    pub fn new(config: RtmpSessionConfig, now: Instant) -> Self {
        Self {
            handshake: RtmpServerHandshakeEngine::new(false),
            chunk_reader: chunk::reader::Reader::new(),
            chunk_writer: chunk::writer::Writer::new(),
            in_buf: BytesMut::with_capacity(8192),
            out_buf: BytesMut::with_capacity(8192),
            in_chunk_size: 128,
            out_chunk_size: config.chunk_size.max(1),
            peer_window_ack_size: None,
            last_acked_total_rx: 0,
            peer_bandwidth: None,
            peer_acked_sequence: None,
            total_rx_bytes: 0,
            total_tx_bytes: 0,
            phase: RtmpEnginePhase::Handshaking,
            connect_info: ConnectCommandRequestObject::default(),
            stream_properties: StreamProperties::default(),
            ingress_demux: FlvDemuxState::single_video_track(),
            egress_nalu_length: None,
            client_receive_audio: true,
            client_receive_video: true,
            client_buffer_length_ms: None,
            last_rx_at: now,
            pending_write_since: None,
            read_timeout: Duration::from_millis(config.read_timeout_ms),
            write_timeout: Duration::from_millis(config.write_timeout_ms),
            events: VecDeque::new(),
        }
    }

    #[inline]
    pub fn phase(&self) -> &RtmpEnginePhase {
        &self.phase
    }

    #[inline]
    pub fn is_playing(&self) -> bool {
        matches!(self.phase, RtmpEnginePhase::Playing(_))
    }

    #[inline]
    pub fn is_publishing(&self) -> bool {
        matches!(self.phase, RtmpEnginePhase::Publishing)
    }

    #[inline]
    pub fn play_state(&self) -> Option<&RtmpPlayState> {
        match &self.phase {
            RtmpEnginePhase::Playing(state) => Some(state),
            _ => None,
        }
    }

    #[inline]
    pub fn connect_info(&self) -> &ConnectCommandRequestObject {
        &self.connect_info
    }

    #[inline]
    pub fn stream_properties(&self) -> &StreamProperties {
        &self.stream_properties
    }

    #[inline]
    pub fn peer_acked_sequence(&self) -> Option<u32> {
        self.peer_acked_sequence
    }

    #[inline]
    pub fn last_rx_at(&self) -> Instant {
        self.last_rx_at
    }

    #[inline]
    pub fn stats(&self) -> RtmpEngineStats {
        RtmpEngineStats {
            total_rx_bytes: self.total_rx_bytes,
            total_tx_bytes: self.total_tx_bytes,
            in_chunk_size: self.in_chunk_size,
            out_chunk_size: self.out_chunk_size,
            window_ack_size: self.peer_window_ack_size,
            peer_bandwidth: self.peer_bandwidth.as_ref().map(|b| b.size),
        }
    }

    #[inline]
    pub fn out_buf(&self) -> &[u8] {
        &self.out_buf
    }

    #[inline]
    pub fn has_pending_outbound(&self) -> bool {
        !self.out_buf.is_empty()
    }

    #[inline]
    pub fn pending_outbound_len(&self) -> usize {
        self.out_buf.len()
    }

    #[inline]
    pub fn in_buf_is_empty(&self) -> bool {
        self.in_buf.is_empty()
    }

    /// Append raw TCP bytes received from the peer into the engine's inbound buffer.
    pub fn feed_inbound(&mut self, now: Instant, data: &[u8]) {
        if !data.is_empty() {
            self.in_buf.extend_from_slice(data);
            self.total_rx_bytes = self.total_rx_bytes.saturating_add(data.len() as u64);
            self.last_rx_at = now;
        }
    }

    /// Notify the engine that `bytes_written` bytes from the front of `out_buf()` have been
    /// written to the underlying socket.
    pub fn on_outbound_written(&mut self, now: Instant, bytes_written: usize) {
        if bytes_written == 0 {
            return;
        }
        let consume = bytes_written.min(self.out_buf.len());
        self.out_buf.advance(consume);
        self.total_tx_bytes = self.total_tx_bytes.saturating_add(consume as u64);
        self.pending_write_since = if self.out_buf.is_empty() {
            None
        } else {
            Some(now)
        };
    }

    /// Drain and return all currently queued outbound wire bytes (convenience for in-memory tests).
    pub fn take_outbound(&mut self, now: Instant) -> BytesMut {
        let len = self.out_buf.len();
        let out = self.out_buf.split();
        self.total_tx_bytes = self.total_tx_bytes.saturating_add(len as u64);
        let _ = now;
        self.pending_write_since = None;
        out
    }

    /// Return the earliest monotonic deadline (read idle or write stall) that the I/O driver
    /// should sleep until.
    pub fn poll_timeout(&self) -> Option<Instant> {
        if matches!(self.phase, RtmpEnginePhase::Closed) {
            return None;
        }

        let write_deadline = if !self.out_buf.is_empty() && !self.write_timeout.is_zero() {
            self.pending_write_since.map(|t0| t0 + self.write_timeout)
        } else {
            None
        };

        // RTMP viewers frequently send zero bytes during active playback; do not apply read idle
        // timeout while in `Playing` or `PendingPlay`.
        let read_deadline = if !self.read_timeout.is_zero()
            && !matches!(
                self.phase,
                RtmpEnginePhase::Playing(_) | RtmpEnginePhase::PendingPlay { .. }
            ) {
            Some(self.last_rx_at + self.read_timeout)
        } else {
            None
        };

        match (read_deadline, write_deadline) {
            (Some(r), Some(w)) => Some(min(r, w)),
            (Some(r), None) => Some(r),
            (None, Some(w)) => Some(w),
            (None, None) => None,
        }
    }

    /// Check whether a read-idle or write-stall deadline has expired at `now`.
    pub fn handle_timeout(&mut self, now: Instant) -> Option<RtmpTimeoutKind> {
        if matches!(self.phase, RtmpEnginePhase::Closed) {
            return None;
        }

        if !self.out_buf.is_empty()
            && !self.write_timeout.is_zero()
            && let Some(since) = self.pending_write_since
            && now >= since + self.write_timeout
        {
            self.phase = RtmpEnginePhase::Closed;
            return Some(RtmpTimeoutKind::WriteStall);
        }

        if !self.read_timeout.is_zero()
            && !matches!(
                self.phase,
                RtmpEnginePhase::Playing(_) | RtmpEnginePhase::PendingPlay { .. }
            )
            && now >= self.last_rx_at + self.read_timeout
        {
            self.phase = RtmpEnginePhase::Closed;
            return Some(RtmpTimeoutKind::ReadIdle);
        }

        None
    }

    /// Step the RTMP protocol state machine over buffered inbound bytes until either more wire
    /// data is needed (`Ok(None)`) or an engine event requires host handling (`Ok(Some(event))`).
    pub fn step(
        &mut self,
        now: Instant,
        now_epoch_ms: u32,
        s1_entropy: &[u8; 1528],
        s2_entropy: &[u8; 1528],
    ) -> RtmpServerResult<Option<RtmpEngineEvent>> {
        if let Some(ev) = self.events.pop_front() {
            return Ok(Some(ev));
        }

        // Suspend inbound chunk parsing while awaiting an external async publish/play decision so
        // pipelined media frames behind `publish` are never dropped.
        if matches!(
            self.phase,
            RtmpEnginePhase::PendingPublish
                | RtmpEnginePhase::PendingPlay { .. }
                | RtmpEnginePhase::Closed
        ) {
            return Ok(None);
        }

        if !self.handshake.is_done() {
            let was_empty = self.out_buf.is_empty();
            let done = self.handshake.step(
                now_epoch_ms,
                s1_entropy,
                s2_entropy,
                &mut self.in_buf,
                &mut self.out_buf,
            )?;
            if was_empty && !self.out_buf.is_empty() {
                self.pending_write_since = Some(now);
            }
            if done {
                let mode = self.handshake.mode().unwrap_or(RtmpHandshakeMode::Simple);
                self.phase = RtmpEnginePhase::Handshaken;
                self.chunk_writer
                    .write_set_chunk_size(self.out_chunk_size)?;
                self.flush_writer_to_out_buf(now);
                return Ok(Some(RtmpEngineEvent::HandshakeCompleted { mode }));
            }
            return Ok(None);
        }

        loop {
            match self.chunk_reader.read(&mut self.in_buf, true) {
                Ok(Some(chunk_message)) => {
                    self.maybe_queue_read_ack()?;
                    self.dispatch_chunk_message(chunk_message)?;
                    self.flush_writer_to_out_buf(now);
                    if let Some(ev) = self.events.pop_front() {
                        return Ok(Some(ev));
                    }
                    if matches!(
                        self.phase,
                        RtmpEnginePhase::PendingPublish
                            | RtmpEnginePhase::PendingPlay { .. }
                            | RtmpEnginePhase::Closed
                    ) {
                        return Ok(None);
                    }
                }
                Ok(None) => {
                    self.maybe_queue_read_ack()?;
                    self.flush_writer_to_out_buf(now);
                    return Ok(None);
                }
                Err(ChunkMessageError::IncompleteChunk) => {
                    self.maybe_queue_read_ack()?;
                    self.flush_writer_to_out_buf(now);
                    continue;
                }
                Err(ChunkMessageError::UnknownMessageType { type_id, backtrace }) => {
                    self.maybe_queue_read_ack()?;
                    tracing::warn!(
                        "ignoring unknown rtmp message type_id={}, backtrace={}",
                        type_id,
                        backtrace
                    );
                }
                Err(err) => {
                    return Err(err.into());
                }
            }
        }
    }

    pub fn accept_publish(
        &mut self,
        now: Instant,
        reply: &RtmpPublishReply,
    ) -> RtmpServerResult<()> {
        self.ingress_demux = FlvDemuxState::single_video_track();
        self.phase = RtmpEnginePhase::Publishing;
        match reply {
            RtmpPublishReply::Call { transaction_id } => {
                self.chunk_writer
                    .write_call_response(true, *transaction_id, None, None)?;
            }
            RtmpPublishReply::PublishCommand { .. } => {
                self.chunk_writer.write_on_status_response(
                    response_level::STATUS,
                    response_code::NET_STREAM_PUBLISH_START_SUCCESS,
                    "publish start",
                    self.connect_info.object_encoding,
                    None,
                )?;
            }
        }
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    pub fn reject_publish(
        &mut self,
        now: Instant,
        reply: &RtmpPublishReply,
        reason: &str,
    ) -> RtmpServerResult<()> {
        self.phase = RtmpEnginePhase::Connected;
        match reply {
            RtmpPublishReply::Call { transaction_id } => {
                self.chunk_writer
                    .write_call_response(false, *transaction_id, None, None)?;
            }
            RtmpPublishReply::PublishCommand { .. } => {
                self.chunk_writer.write_on_status_response(
                    response_level::ERROR,
                    response_code::NET_STREAM_PUBLISH_REJECTED,
                    reason,
                    self.connect_info.object_encoding,
                    None,
                )?;
            }
        }
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    pub fn accept_play(&mut self, now: Instant) -> RtmpServerResult<()> {
        let (message_stream_id, reset) = match self.phase {
            RtmpEnginePhase::PendingPlay {
                message_stream_id,
                reset,
            } => (message_stream_id, reset),
            _ => (u32::from(RESPONSE_STREAM_ID), false),
        };

        self.egress_nalu_length = None;
        self.phase = RtmpEnginePhase::Playing(RtmpPlayState {
            message_stream_id,
            receive_audio: self.client_receive_audio,
            receive_video: self.client_receive_video,
            paused: false,
            buffer_length_ms: self.client_buffer_length_ms,
        });

        self.chunk_writer
            .write_set_chunk_size(self.out_chunk_size)?;
        self.chunk_writer.write_stream_begin(message_stream_id)?;
        if reset {
            self.chunk_writer.write_on_status_response(
                response_level::STATUS,
                response_code::NET_STREAM_PLAY_RESET,
                "reset stream",
                self.connect_info.object_encoding,
                None,
            )?;
        }
        self.chunk_writer.write_on_status_response(
            response_level::STATUS,
            response_code::NET_STREAM_PLAY_START,
            "play start",
            self.connect_info.object_encoding,
            None,
        )?;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    pub fn reject_play_auth(&mut self, now: Instant, reason: &str) -> RtmpServerResult<()> {
        self.phase = RtmpEnginePhase::Connected;
        self.chunk_writer.write_on_status_response(
            response_level::ERROR,
            response_code::NET_STREAM_PLAY_FAILED,
            reason,
            self.connect_info.object_encoding,
            None,
        )?;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    pub fn reject_play_not_found(&mut self, now: Instant) -> RtmpServerResult<()> {
        let message_stream_id = match self.phase {
            RtmpEnginePhase::PendingPlay {
                message_stream_id, ..
            } => message_stream_id,
            _ => u32::from(RESPONSE_STREAM_ID),
        };
        self.phase = RtmpEnginePhase::Connected;
        self.chunk_writer
            .write_set_chunk_size(self.out_chunk_size)?;
        self.chunk_writer.write_stream_begin(message_stream_id)?;
        self.chunk_writer.write_on_status_response(
            response_level::ERROR,
            response_code::NET_STREAM_PLAY_NOT_FOUND,
            "stream not found",
            self.connect_info.object_encoding,
            None,
        )?;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    /// Encode an egress `MediaFrame` into RTMP chunks in `out_buf` if permitted by the viewer's
    /// active `Playing` state (`receive_audio`, `receive_video`, `paused`).
    ///
    /// Sequence headers (`VideoConfig`, `AudioConfig`) and `Metadata` always pass through even
    /// while muted/paused so decoder configuration stays synchronized on unpause/unmute.
    pub fn push_egress_frame(
        &mut self,
        now: Instant,
        frame: &MediaFrame,
    ) -> RtmpServerResult<bool> {
        let RtmpEnginePhase::Playing(play) = &self.phase else {
            return Ok(false);
        };

        if let MediaFrame::VideoConfig { config, .. } = frame {
            self.egress_nalu_length = config.nalu_length_size();
        }

        match frame {
            MediaFrame::Video { .. } if play.paused || !play.receive_video => {
                return Ok(false);
            }
            MediaFrame::Audio { .. } if play.paused || !play.receive_audio => {
                return Ok(false);
            }
            _ => {}
        }

        let tag = flv_adapter::media_frame_to_flv_tag(frame, self.egress_nalu_length.unwrap_or(4))?;
        self.write_flv_tag(tag)?;
        self.flush_writer_to_out_buf(now);
        Ok(true)
    }

    pub fn write_reconnect_request(
        &mut self,
        now: Instant,
        new_tc_url: &str,
        description: Option<&str>,
    ) -> RtmpServerResult<()> {
        let mut tc_url_arg = HashMap::new();
        tc_url_arg.insert(
            "tcUrl".to_string(),
            amf_formats::string(new_tc_url, self.connect_info.object_encoding),
        );
        self.chunk_writer.write_on_status_response(
            response_level::STATUS,
            response_code::NET_CONNECTION_CONNECT_RECONNECT_REQUEST,
            description.unwrap_or("The streaming server is undergoing updates."),
            self.connect_info.object_encoding,
            Some(tc_url_arg),
        )?;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    fn write_flv_tag(&mut self, tag: FLVTag) -> RtmpServerResult<()> {
        let payload_bytes = tag.body_with_filter.encode_to_bytes()?;
        match tag.tag_header.tag_type {
            FLVTagType::Audio => {
                self.chunk_writer
                    .write_audio(payload_bytes, tag.tag_header.timestamp)?;
            }
            FLVTagType::Video => {
                self.chunk_writer
                    .write_video(payload_bytes, tag.tag_header.timestamp)?;
            }
            FLVTagType::Script => {
                self.chunk_writer
                    .write_meta(payload_bytes, tag.tag_header.timestamp)?;
            }
        }
        Ok(())
    }

    fn flush_writer_to_out_buf(&mut self, now: Instant) {
        if !self.chunk_writer.has_pending_bytes() {
            return;
        }
        let was_empty = self.out_buf.is_empty();
        self.chunk_writer.drain_into(&mut self.out_buf);
        if was_empty && !self.out_buf.is_empty() {
            self.pending_write_since = Some(now);
        }
    }

    fn maybe_queue_read_ack(&mut self) -> RtmpServerResult<()> {
        let Some(win) = self.peer_window_ack_size else {
            return Ok(());
        };
        if win == 0 {
            return Ok(());
        }
        let total = self.chunk_reader.total_bytes_read();
        if total.saturating_sub(self.last_acked_total_rx) >= u64::from(win) {
            self.last_acked_total_rx = total;
            let seq = self.chunk_reader.get_bytes_read();
            self.chunk_writer.write_acknowledgement_message(seq)?;
        }
        Ok(())
    }

    fn dispatch_chunk_message(&mut self, message: ChunkMessage) -> RtmpServerResult<()> {
        let header = message.header;
        match message.chunk_message_body {
            RtmpChunkMessageBody::ProtocolControl(control) => {
                self.handle_protocol_control(control)?;
            }
            RtmpChunkMessageBody::UserControl(event) => {
                self.handle_user_control(event)?;
            }
            RtmpChunkMessageBody::RtmpUserMessage(user_msg) => {
                self.handle_user_message(*user_msg, &header)?;
            }
        }
        Ok(())
    }

    fn handle_protocol_control(&mut self, msg: ProtocolControlMessage) -> RtmpServerResult<()> {
        match msg {
            ProtocolControlMessage::SetChunkSize(SetChunkSize { chunk_size }) => {
                let effective = (chunk_size & 0x7FFF_FFFF).max(1);
                self.in_chunk_size = effective;
                let old = self.chunk_reader.set_chunk_size(effective as usize);
                tracing::trace!("updated inbound chunk size: {} -> {}", old, effective);
            }
            ProtocolControlMessage::Abort(AbortMessage { chunk_stream_id }) => {
                tracing::debug!("rtmp abort chunk_stream_id={}", chunk_stream_id);
                self.chunk_reader.abort_chunk_message(chunk_stream_id);
            }
            ProtocolControlMessage::Ack(Acknowledgement { sequence_number }) => {
                tracing::trace!("rtmp peer ack sequence_number={}", sequence_number);
                self.peer_acked_sequence = Some(sequence_number);
            }
            ProtocolControlMessage::WindowAckSize(WindowAckSize { size }) => {
                tracing::debug!("rtmp peer window_ack_size={}", size);
                self.peer_window_ack_size = Some(size);
            }
            ProtocolControlMessage::SetPeerBandwidth(request) => {
                tracing::debug!("rtmp set_peer_bandwidth={:?}", request);
                let mut reply_window_ack = None;
                match &mut self.peer_bandwidth {
                    None => {
                        reply_window_ack = Some(request.size);
                        self.peer_bandwidth = Some(request);
                    }
                    Some(limit) => match request.limit_type {
                        SetPeerBandWidthLimitType::Hard => {
                            if limit.size != request.size {
                                reply_window_ack = Some(request.size);
                            }
                            *limit = request;
                        }
                        SetPeerBandWidthLimitType::Soft => {
                            let new_size = min(limit.size, request.size);
                            if new_size != limit.size {
                                reply_window_ack = Some(new_size);
                            }
                            limit.size = new_size;
                            limit.limit_type = SetPeerBandWidthLimitType::Soft;
                        }
                        SetPeerBandWidthLimitType::Dynamic => {
                            if limit.limit_type == SetPeerBandWidthLimitType::Hard {
                                if limit.size != request.size {
                                    reply_window_ack = Some(request.size);
                                }
                                limit.size = request.size;
                            }
                        }
                    },
                }

                if let Some(size) = reply_window_ack {
                    self.chunk_writer.write_window_ack_size_message(size)?;
                }
            }
        }
        Ok(())
    }

    fn handle_user_control(&mut self, event: UserControlEvent) -> RtmpServerResult<()> {
        match event {
            UserControlEvent::SetBufferLength {
                stream_id: _,
                buffer_length,
            } => {
                self.client_buffer_length_ms = Some(buffer_length);
                if let RtmpEnginePhase::Playing(play) = &mut self.phase {
                    play.buffer_length_ms = Some(buffer_length);
                }
            }
            UserControlEvent::PingRequest { timestamp } => {
                tracing::trace!("rtmp ping request timestamp={}", timestamp);
                self.chunk_writer.write_ping_response(timestamp)?;
            }
            UserControlEvent::PingResponse { timestamp } => {
                tracing::trace!("rtmp ping response timestamp={}", timestamp);
            }
            other => {
                tracing::debug!("ignoring rtmp user control event: {:?}", other);
            }
        }
        Ok(())
    }

    fn handle_user_message(
        &mut self,
        message: RtmpUserMessageBody,
        header: &ChunkMessageCommonHeader,
    ) -> RtmpServerResult<()> {
        match message {
            RtmpUserMessageBody::C2SCommand(command) => {
                self.handle_c2s_command(command, header)?;
            }
            RtmpUserMessageBody::Audio { payload } => {
                self.handle_ingress_media(header, RtmpUserMessageBody::Audio { payload })?;
            }
            RtmpUserMessageBody::Video { payload } => {
                self.handle_ingress_media(header, RtmpUserMessageBody::Video { payload })?;
            }
            RtmpUserMessageBody::MetaData { payload } => {
                self.handle_ingress_media(header, RtmpUserMessageBody::MetaData { payload })?;
            }
            RtmpUserMessageBody::Aggregate { payload } => {
                self.handle_ingress_media(header, RtmpUserMessageBody::Aggregate { payload })?;
            }
            RtmpUserMessageBody::S2Command(command) => {
                tracing::warn!("ignoring unexpected s2c command from client: {:?}", command);
            }
            RtmpUserMessageBody::SharedObject() => {
                tracing::debug!("ignoring rtmp shared object message");
            }
        }
        Ok(())
    }

    fn handle_ingress_media(
        &mut self,
        header: &ChunkMessageCommonHeader,
        body: RtmpUserMessageBody,
    ) -> RtmpServerResult<()> {
        if !matches!(self.phase, RtmpEnginePhase::Publishing) {
            tracing::warn!(
                "ignoring inbound rtmp media message (type_id={}) outside Publishing phase ({:?})",
                header.message_type_id,
                self.phase
            );
            return Ok(());
        }

        let frames = self.demux_rtmp_media(header, body)?;
        if !frames.is_empty() {
            self.events
                .push_back(RtmpEngineEvent::IngressMediaFrames(frames));
        }
        Ok(())
    }

    fn demux_rtmp_media(
        &mut self,
        header: &ChunkMessageCommonHeader,
        frame: RtmpUserMessageBody,
    ) -> RtmpServerResult<Vec<MediaFrame>> {
        let (kind, payload) = match frame {
            RtmpUserMessageBody::Audio { payload } => (FLVTagType::Audio, payload),
            RtmpUserMessageBody::Video { payload } => (FLVTagType::Video, payload),
            RtmpUserMessageBody::MetaData { payload } => (FLVTagType::Script, payload),
            RtmpUserMessageBody::Aggregate { payload } => {
                return self.parse_aggregate_frame(header, payload);
            }
            _ => return Ok(Vec::new()),
        };
        Ok(self
            .ingress_demux
            .demux_body(kind, header.timestamp, payload)?
            .into_vec())
    }

    pub fn parse_aggregate_frame(
        &mut self,
        header: &ChunkMessageCommonHeader,
        payload: Bytes,
    ) -> RtmpServerResult<Vec<MediaFrame>> {
        let mut reader = ByteReader::from_bytes(payload);
        let mut first_sub_ts: Option<u32> = None;
        let mut result = Vec::new();

        while reader.has_remaining() {
            let sub_header = FLVTagHeader::decode(&mut reader)?;
            let body_bytes = reader
                .read_bytes(sub_header.data_size as usize)
                .map_err(flv_formats::errors::FLVError::from)?;
            // Skip trailing 4-byte PreviousTagSize inside Aggregate sub-tag.
            reader
                .advance(4)
                .map_err(flv_formats::errors::FLVError::from)?;

            let base_ts = *first_sub_ts.get_or_insert(sub_header.timestamp);
            let offset_ms = i64::from(header.timestamp) - i64::from(base_ts);
            let effective_ts =
                (i64::from(sub_header.timestamp) + offset_ms).clamp(0, i64::from(u32::MAX)) as u32;

            result.extend(self.ingress_demux.demux_body(
                sub_header.tag_type,
                effective_ts,
                body_bytes,
            )?);
        }

        Ok(result)
    }

    fn handle_c2s_command(
        &mut self,
        command: RtmpC2SCommands,
        header: &ChunkMessageCommonHeader,
    ) -> RtmpServerResult<()> {
        match command {
            RtmpC2SCommands::Connect(request) => self.handle_connect(request)?,
            RtmpC2SCommands::CreateStream(request) => self.handle_create_stream(request)?,
            RtmpC2SCommands::Call(request) => self.handle_call(request)?,
            RtmpC2SCommands::Publish(request) => self.handle_publish(request)?,
            RtmpC2SCommands::Play(request) => self.handle_play(request, header)?,
            RtmpC2SCommands::Play2(request) => self.handle_play2(request, header)?,
            RtmpC2SCommands::DeleteStream(request) => self.handle_delete_stream(request)?,
            RtmpC2SCommands::ReceiveAudio(request) => self.handle_receive_audio(request),
            RtmpC2SCommands::ReceiveVideo(request) => self.handle_receive_video(request),
            RtmpC2SCommands::Pause(request) => self.handle_pause(request)?,
            RtmpC2SCommands::Seek(request) => self.handle_seek(request)?,
        }
        Ok(())
    }

    fn handle_connect(&mut self, request: ConnectCommandRequest) -> RtmpServerResult<()> {
        self.chunk_writer
            .write_window_ack_size_message(DEFAULT_WINDOW_ACK_SIZE)?;
        self.chunk_writer.write_set_peer_bandwidth(
            DEFAULT_WINDOW_ACK_SIZE,
            SetPeerBandWidthLimitType::Dynamic,
        )?;

        if let Ok(tc_url) = Url::parse(&request.command_object.tc_url) {
            for (k, v) in tc_url.query_pairs() {
                self.stream_properties
                    .stream_context
                    .insert(k.into_owned(), v.into_owned());
            }
        }

        let raw_app = request.command_object.app.trim_matches('/');
        if let Ok(app_url) = Url::parse(&format!("rtmp://fake_host/{raw_app}")) {
            let app_path = app_url.path().trim_matches('/').to_owned();
            self.stream_properties.app = if app_path.is_empty() {
                request.command_object.app.clone()
            } else {
                app_path
            };
            for (k, v) in app_url.query_pairs() {
                self.stream_properties
                    .stream_context
                    .insert(k.into_owned(), v.into_owned());
            }
        } else {
            self.stream_properties.app = request.command_object.app.clone();
        }

        self.connect_info = request.command_object;
        self.phase = RtmpEnginePhase::Connected;

        self.chunk_writer.write_connect_response(
            true,
            request.transaction_id.into(),
            FMSVER,
            FMS_CAPABILITIES,
            response_code::NET_CONNECTION_CONNECT_SUCCESS,
            response_level::STATUS,
            "Connection Succeeded.",
            self.connect_info.object_encoding,
        )?;

        self.events
            .push_back(RtmpEngineEvent::Connected(self.connect_info.clone()));
        Ok(())
    }

    fn handle_create_stream(
        &mut self,
        request: CreateStreamCommandRequest,
    ) -> RtmpServerResult<()> {
        self.chunk_writer.write_create_stream_response(
            true,
            request.transaction_id,
            None,
            RESPONSE_STREAM_ID.into(),
        )?;
        Ok(())
    }

    fn handle_call(&mut self, request: CallCommandRequest) -> RtmpServerResult<()> {
        match request.procedure_name.as_str() {
            "releaseStream" | "FCPublish" => {
                let Some(raw_stream) = Self::extract_call_stream_name(&request) else {
                    tracing::warn!(
                        "ignoring {} call without stream name: {:?}",
                        request.procedure_name,
                        request
                    );
                    return Ok(());
                };

                let stream_name = self.apply_stream_target(&raw_stream)?;
                if matches!(self.phase, RtmpEnginePhase::Publishing)
                    && self.stream_properties.stream_name == stream_name
                {
                    self.chunk_writer.write_call_response(
                        true,
                        request.transaction_id,
                        None,
                        None,
                    )?;
                    return Ok(());
                }

                self.phase = RtmpEnginePhase::PendingPublish;
                self.events.push_back(RtmpEngineEvent::PublishRequested {
                    app: self.stream_properties.app.clone(),
                    stream_name,
                    stream_context: self.stream_properties.stream_context.clone(),
                    reply: RtmpPublishReply::Call {
                        transaction_id: request.transaction_id,
                    },
                });
            }
            "FCUnpublish" => {
                let raw_stream = Self::extract_call_stream_name(&request);
                self.chunk_writer
                    .write_call_response(true, request.transaction_id, None, None)?;
                if matches!(self.phase, RtmpEnginePhase::Publishing) {
                    self.phase = RtmpEnginePhase::Connected;
                    let stream_name = raw_stream
                        .and_then(|s| Self::parse_stream_target(&s).ok().map(|(n, _)| n))
                        .unwrap_or_else(|| self.stream_properties.stream_name.clone());
                    self.events.push_back(RtmpEngineEvent::UnpublishRequested {
                        app: self.stream_properties.app.clone(),
                        stream_name,
                    });
                }
            }
            _ => {
                tracing::debug!("ignoring rtmp rpc call: {:?}", request);
            }
        }
        Ok(())
    }

    fn handle_publish(&mut self, request: PublishCommand) -> RtmpServerResult<()> {
        let stream_name = self.apply_stream_target(&request.publishing_name)?;

        if matches!(self.phase, RtmpEnginePhase::Publishing)
            && self.stream_properties.stream_name == stream_name
        {
            self.chunk_writer.write_on_status_response(
                response_level::STATUS,
                response_code::NET_STREAM_PUBLISH_START_SUCCESS,
                "publish start",
                self.connect_info.object_encoding,
                None,
            )?;
            return Ok(());
        }

        self.phase = RtmpEnginePhase::PendingPublish;
        self.events.push_back(RtmpEngineEvent::PublishRequested {
            app: self.stream_properties.app.clone(),
            stream_name,
            stream_context: self.stream_properties.stream_context.clone(),
            reply: RtmpPublishReply::PublishCommand {
                publishing_type: request.publishing_type,
            },
        });
        Ok(())
    }

    fn handle_play(
        &mut self,
        request: PlayCommand,
        header: &ChunkMessageCommonHeader,
    ) -> RtmpServerResult<()> {
        let stream_name = self.apply_stream_target(&request.stream_name)?;
        let message_stream_id = header.message_stream_id;
        let reset = request.reset;

        self.phase = RtmpEnginePhase::PendingPlay {
            message_stream_id,
            reset,
        };
        self.events.push_back(RtmpEngineEvent::PlayRequested {
            app: self.stream_properties.app.clone(),
            stream_name,
            stream_context: self.stream_properties.stream_context.clone(),
            message_stream_id,
            reset,
        });
        Ok(())
    }

    fn handle_play2(
        &mut self,
        request: Play2Command,
        header: &ChunkMessageCommonHeader,
    ) -> RtmpServerResult<()> {
        if let Some(stream_val) = request.parameters.get("streamName")
            && let Some(stream_str) = stream_val.try_as_str()
        {
            return self.handle_play(PlayCommand::new(stream_str, -2, -1, false), header);
        }

        tracing::warn!(
            "unsupported play2 request without streamName: {:?}",
            request
        );
        self.chunk_writer.write_on_status_response(
            response_level::ERROR,
            response_code::NET_STREAM_PLAY_FAILED,
            "play2 dynamic transition not supported",
            self.connect_info.object_encoding,
            None,
        )?;
        Ok(())
    }

    fn handle_delete_stream(&mut self, request: DeleteStreamCommand) -> RtmpServerResult<()> {
        tracing::info!("rtmp deleteStream request: {:?}", request);
        let was_publishing = matches!(self.phase, RtmpEnginePhase::Publishing);
        let was_playing = matches!(self.phase, RtmpEnginePhase::Playing(_));
        if was_publishing || was_playing {
            self.phase = RtmpEnginePhase::Connected;
        }

        self.chunk_writer.write_on_status_response(
            response_level::STATUS,
            response_code::NET_STREAM_DELETE_SUCCESS,
            "delete stream success",
            self.connect_info.object_encoding,
            None,
        )?;

        self.events.push_back(RtmpEngineEvent::StreamDeleted {
            app: self.stream_properties.app.clone(),
            stream_name: self.stream_properties.stream_name.clone(),
            was_publishing,
            was_playing,
        });
        Ok(())
    }

    fn handle_receive_audio(&mut self, request: ReceiveAudioCommand) {
        self.client_receive_audio = request.bool_flag;
        if let RtmpEnginePhase::Playing(play) = &mut self.phase {
            play.receive_audio = request.bool_flag;
        }
    }

    fn handle_receive_video(&mut self, request: ReceiveVideoCommand) {
        self.client_receive_video = request.bool_flag;
        if let RtmpEnginePhase::Playing(play) = &mut self.phase {
            play.receive_video = request.bool_flag;
        }
    }

    fn handle_pause(&mut self, request: PauseCommand) -> RtmpServerResult<()> {
        if let RtmpEnginePhase::Playing(play) = &mut self.phase {
            play.paused = request.pause_flag;
            let (code, desc) = if request.pause_flag {
                (
                    response_code::NET_STREAM_PAUSE_NOTIFY,
                    "Paused live stream.",
                )
            } else {
                (
                    response_code::NET_STREAM_UNPAUSE_NOTIFY,
                    "Unpaused live stream.",
                )
            };
            self.chunk_writer.write_on_status_response(
                response_level::STATUS,
                code,
                desc,
                self.connect_info.object_encoding,
                None,
            )?;
        } else {
            tracing::debug!(
                "ignoring pause request outside Playing phase: {:?}",
                request
            );
        }
        Ok(())
    }

    fn handle_seek(&mut self, request: SeekCommand) -> RtmpServerResult<()> {
        tracing::debug!("rejecting seek on live rtmp stream: {:?}", request);
        self.chunk_writer.write_on_status_response(
            response_level::ERROR,
            response_code::NET_STREAM_SEEK_FAILED,
            "seek is not supported on live streams",
            self.connect_info.object_encoding,
            None,
        )?;
        Ok(())
    }

    fn extract_call_stream_name(request: &CallCommandRequest) -> Option<String> {
        match &request.optional_arguments {
            Some(Either::Left(amf_any)) => amf_any.try_as_str().map(str::to_owned),
            _ => None,
        }
    }

    fn apply_stream_target(&mut self, raw_target: &str) -> RtmpServerResult<String> {
        let (stream_name, query_params) = Self::parse_stream_target(raw_target)?;
        self.stream_properties.stream_name = stream_name.clone();
        for (k, v) in query_params {
            self.stream_properties.stream_context.insert(k, v);
        }
        Ok(stream_name)
    }

    fn parse_stream_target(raw_target: &str) -> RtmpServerResult<(String, Vec<(String, String)>)> {
        let trimmed = raw_target.trim().trim_start_matches('/');
        if trimmed.is_empty() {
            return Err(RtmpServerError::InvalidStreamParam(
                "stream name must not be empty".to_owned(),
            ));
        }

        let url = Url::parse(&format!("rtmp://fake_host/{trimmed}")).map_err(|err| {
            RtmpServerError::InvalidStreamParam(format!(
                "invalid stream target '{}': {}",
                raw_target, err
            ))
        })?;

        let stream_name = url
            .path_segments()
            .and_then(|mut segs| segs.next())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RtmpServerError::InvalidStreamParam(format!(
                    "missing stream name in target '{}'",
                    raw_target
                ))
            })?
            .to_owned();

        let query_params = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();

        Ok((stream_name, query_params))
    }
}

#[cfg(test)]
mod tests {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
    };
    use rtmp_formats::{
        chunk::{reader::Reader, writer::Writer},
        commands::RtmpS2CCommands,
        handshake::{C0S0Packet, C1S1Packet, Version, consts::RTMP_HANDSHAKE_SIZE},
    };
    use stream_center::gop::MediaFrame;
    use wire_codec::ByteWriter;

    use super::*;

    fn test_config() -> RtmpSessionConfig {
        RtmpSessionConfig {
            chunk_size: 4096,
            write_timeout_ms: 5_000,
            read_timeout_ms: 10_000,
        }
    }

    fn sample_vp8_keyframe(ts_ms: u64) -> MediaFrame {
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(ts_ms),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[
                    0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00,
                ]),
            },
        }
    }

    fn drive_simple_handshake(engine: &mut RtmpSessionEngine, now: Instant) -> BytesMut {
        let mut client_hs = BytesMut::new();
        C0S0Packet {
            version: Version::V3,
        }
        .encode(&mut ByteWriter::new(&mut client_hs))
        .unwrap();
        C1S1Packet {
            timestamp: Duration::from_millis(100),
            zeros: 0,
            random_bytes: [0x11; 1528],
        }
        .encode(&mut ByteWriter::new(&mut client_hs))
        .unwrap();
        client_hs.extend_from_slice(&[0x22; RTMP_HANDSHAKE_SIZE]);

        engine.feed_inbound(now, &client_hs);
        let ev = engine
            .step(now, 200, &[0x33; 1528], &[0x44; 1528])
            .unwrap()
            .expect("expected HandshakeCompleted");
        assert!(matches!(
            ev,
            RtmpEngineEvent::HandshakeCompleted {
                mode: RtmpHandshakeMode::Simple
            }
        ));
        let mut out = engine.take_outbound(now);
        // Strip S0+S1+S2 (3073 bytes), leaving post-handshake SetChunkSize chunk!
        out.advance(1 + 2 * RTMP_HANDSHAKE_SIZE);
        out
    }

    fn decode_all_s2c(reader: &mut Reader, mut bytes: BytesMut) -> Vec<ChunkMessage> {
        let mut msgs = Vec::new();
        while !bytes.is_empty() {
            match reader.read(&mut bytes, false) {
                Ok(Some(msg)) => {
                    if let RtmpChunkMessageBody::ProtocolControl(
                        ProtocolControlMessage::SetChunkSize(SetChunkSize { chunk_size }),
                    ) = &msg.chunk_message_body
                    {
                        reader.set_chunk_size(*chunk_size as usize);
                    }
                    msgs.push(msg);
                }
                Ok(None) => break,
                Err(ChunkMessageError::IncompleteChunk) => continue,
                Err(e) => panic!("unexpected s2c decode error: {e:?}"),
            }
        }
        msgs
    }

    fn sample_connect_request(app: &str, tc_url: &str) -> ConnectCommandRequest {
        ConnectCommandRequest::new(ConnectCommandRequestObject {
            app: app.to_owned(),
            flash_version: "FMLE/3.0".to_owned(),
            tc_url: tc_url.to_owned(),
            four_cc_list: Some(vec!["hvc1".to_owned(), "av01".to_owned()]),
            ..Default::default()
        })
    }

    fn test_media_header(timestamp: u32) -> ChunkMessageCommonHeader {
        ChunkMessageCommonHeader {
            basic_header: chunk::ChunkBasicHeader::new(0, 6).unwrap(),
            timestamp,
            message_length: 0,
            message_type_id: rtmp_formats::message::RtmpMessageType::Audio.into(),
            message_stream_id: 1,
            extended_timestamp_enabled: false,
        }
    }

    #[test]
    fn enhanced_aac_uses_asc_across_ordinary_and_aggregate_tags_and_resets_on_republish() {
        let now = Instant::now();
        let mut engine = RtmpSessionEngine::new(test_config(), now);
        let reply = RtmpPublishReply::PublishCommand {
            publishing_type: "live".into(),
        };
        engine.accept_publish(now, &reply).unwrap();
        let audio = |body| RtmpUserMessageBody::Audio {
            payload: Bytes::from_static(body),
        };
        // 44.1 kHz mono ASC, then Enhanced AAC with a 500,000 ns ModEx offset.
        let config = b"\x90mp4a\x12\x08";
        let sample = b"\x97\x02\x07\xa1\x20\x01mp4a\x01\x02\x03";
        let cfg = engine
            .demux_rtmp_media(&test_media_header(0), audio(config))
            .unwrap();
        let [MediaFrame::AudioConfig { audio_format, .. }] = cfg.as_slice() else {
            panic!("expected config")
        };
        assert_eq!(audio_format.sample_rate.as_hz(), 44_100);
        assert_eq!(audio_format.channels.count(), 1);
        let ordinary = engine
            .demux_rtmp_media(&test_media_header(20), audio(sample))
            .unwrap();
        // Aggregate carries offsets relative to the first sub-tag. The empty
        // sequence end is a control marker and emits no media frame.
        let mut aggregate = BytesMut::new();
        for (timestamp, bytes) in [(500, sample.as_slice()), (520, sample), (530, b"\x92mp4a")] {
            let hdr = FLVTagHeader {
                tag_type: FLVTagType::Audio,
                data_size: bytes.len() as u32,
                timestamp,
                filter_enabled: false,
            };
            hdr.encode(&mut ByteWriter::new(&mut aggregate)).unwrap();
            aggregate.extend_from_slice(bytes);
            ByteWriter::new(&mut aggregate).write_u32_be(11 + bytes.len() as u32);
        }
        let batched = engine
            .demux_rtmp_media(
                &test_media_header(40),
                RtmpUserMessageBody::Aggregate {
                    payload: aggregate.freeze(),
                },
            )
            .unwrap();
        assert_eq!(ordinary.len(), 1);
        assert_eq!(batched.len(), 2);
        for (frame, ms) in ordinary.iter().chain(&batched).zip([20, 40, 60]) {
            let MediaFrame::Audio {
                frame_info,
                payload,
            } = frame
            else {
                panic!("expected AAC")
            };
            assert_eq!(frame_info.format, *audio_format);
            assert_eq!(payload.as_ref(), &[1, 2, 3]);
            assert_eq!(frame_info.timestamp_nano, ms * 1_000_000 + 500_000);
        }
        engine
            .handle_delete_stream(DeleteStreamCommand::new(1.0))
            .unwrap();
        engine.accept_publish(now, &reply).unwrap();
        // The new stream may use another track ID on the same connection.
        let next = engine
            .demux_rtmp_media(&test_media_header(0), audio(b"\x95\x00mp4a\x07\x11\x90"))
            .unwrap();
        assert!(
            matches!(&next[0], MediaFrame::AudioConfig {audio_format, ..}
            if audio_format.sample_rate.as_hz() == 48_000 && audio_format.channels.count() == 2)
        );
    }

    #[test]
    fn legacy_aac_sequence_header_overrides_placeholder_stereo_flags() {
        let mut engine = RtmpSessionEngine::new(test_config(), Instant::now());
        let mut decode = |body| {
            engine
                .demux_rtmp_media(
                    &test_media_header(0),
                    RtmpUserMessageBody::Audio {
                        payload: Bytes::from_static(body),
                    },
                )
                .unwrap()
        };
        decode(b"\xaf\x00\x12\x08");
        let frames = decode(b"\xaf\x01\x01\x02");
        assert!(matches!(&frames[0], MediaFrame::Audio { frame_info, .. }
            if frame_info.format.channels.count() == 1));
    }

    #[test]
    fn playback_encodes_the_viewed_streams_nalu_length_independently_of_ingress() {
        let now = Instant::now();
        let mut engine = RtmpSessionEngine::new(test_config(), now);
        // Ingest AVC with a one-byte length prefix, then play an AVC source with two.
        let video = |body| RtmpUserMessageBody::Video {
            payload: Bytes::from_static(body),
        };
        engine
            .demux_rtmp_media(
                &test_media_header(0),
                video(b"\x17\x00\x00\x00\x00\x01\x42\x00\x1e\xfc\xe0\x00"),
            )
            .unwrap();
        let frames = engine
            .demux_rtmp_media(
                &test_media_header(10),
                video(b"\x17\x01\x00\x00\x00\x04\x65\x01\x02\x03"),
            )
            .unwrap();
        let config = FlvDemuxState::default()
            .demux_body(
                FLVTagType::Video,
                0,
                Bytes::from_static(b"\x17\x00\x00\x00\x00\x01\x42\x00\x1e\xfd\xe0\x00"),
            )
            .unwrap();
        engine.accept_play(now).unwrap();
        engine.push_egress_frame(now, &config[0]).unwrap();
        engine.push_egress_frame(now, &frames[0]).unwrap();
        assert_eq!(engine.ingress_demux.video_nalu_length_for(0), 1);
        let messages = decode_all_s2c(&mut Reader::new(), engine.take_outbound(now));
        assert!(messages.iter().any(|m| matches!(&m.chunk_message_body,
            RtmpChunkMessageBody::RtmpUserMessage(body)
                if matches!(body.as_ref(), RtmpUserMessageBody::Video { payload }
                    if payload.as_ref() == b"\x17\x01\x00\x00\x00\x00\x04\x65\x01\x02\x03")
        )));
    }

    #[test]
    fn publish_rejects_distinct_tracks_in_one_tag_or_across_tags() {
        use flv_adapter::errors::FlvAdapterError;

        let mut engine = RtmpSessionEngine::new(test_config(), Instant::now());
        let video = |bytes| RtmpUserMessageBody::Video {
            payload: Bytes::from_static(bytes),
        };
        let audio = |bytes| RtmpUserMessageBody::Audio {
            payload: Bytes::from_static(bytes),
        };
        let mut decode = |body| engine.demux_rtmp_media(&test_media_header(0), body);
        // ManyTracks, one pair containing ID 0 and another with no ID 0.
        for msg in [
            video(b"\x96\x11vp08\x00\x00\x00\x01\x11\x07\x00\x00\x01\x11"),
            audio(b"\x95\x10mp4a\x05\x00\x00\x02\x12\x08\x07\x00\x00\x02\x11\x90"),
        ] {
            assert!(matches!(
                decode(msg),
                Err(RtmpServerError::FlvAdapterError(
                    FlvAdapterError::MultipleTracks(_)
                ))
            ));
        }
        let frames = decode(video(b"\x96\x01vp08\x07\x11\x00\x01")).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].video_layer(), None);
        assert!(decode(video(b"\x96\x01vp08\x06\x11\x00\x01")).is_err());
        decode(audio(b"\x95\x00mp4a\x07\x11\x90")).unwrap();
        assert!(decode(audio(b"\x95\x00mp4a\x06\x12\x08")).is_err());
    }

    #[test]
    fn sans_io_publish_pipeline_and_aggregate_over_4_3_seconds_no_panic() {
        let t0 = Instant::now();
        let mut engine = RtmpSessionEngine::new(test_config(), t0);
        let mut s2c_reader = Reader::new();

        let post_hs = drive_simple_handshake(&mut engine, t0);
        let hs_msgs = decode_all_s2c(&mut s2c_reader, post_hs);
        assert_eq!(hs_msgs.len(), 1);

        // Client pipelines Connect + CreateStream + Publish("cam1?token=xyz") + Aggregate at t=10_000ms (> 4.295s!)
        let mut c2s = Writer::new();
        c2s.write_set_chunk_size(4096).unwrap();
        c2s.write_connect_request(sample_connect_request("live", "rtmp://127.0.0.1/live"))
            .unwrap();
        c2s.write_create_stream_request(CreateStreamCommandRequest::new(2.0))
            .unwrap();
        c2s.write_publish_request(PublishCommand::new("cam1?token=secret123", "live"))
            .unwrap();

        // Build an Aggregate message at timestamp 10_000ms (> u32::MAX / 1_000_000 = 4294ms!)
        // containing an Enhanced-FLV VP8 keyframe sub-tag at sub-timestamp 500ms and another at 533ms.
        let vp8_frame = sample_vp8_keyframe(0);
        let flv_tag = flv_adapter::media_frame_to_flv_tag(&vp8_frame, 4).unwrap();
        let sub_body = flv_tag.body_with_filter.encode_to_bytes().unwrap();

        let mut agg_payload = BytesMut::new();
        for sub_ts in [500u32, 533u32] {
            let hdr = FLVTagHeader {
                tag_type: FLVTagType::Video,
                data_size: sub_body.len() as u32,
                timestamp: sub_ts,
                filter_enabled: false,
            };
            let prev_size = 11 + sub_body.len() as u32;
            hdr.encode(&mut ByteWriter::new(&mut agg_payload)).unwrap();
            agg_payload.extend_from_slice(&sub_body);
            ByteWriter::new(&mut agg_payload).write_u32_be(prev_size);
        }

        c2s.write(
            ChunkMessage {
                header: ChunkMessageCommonHeader {
                    basic_header: rtmp_formats::chunk::ChunkBasicHeader::new(0, 6).unwrap(),
                    timestamp: 10_000,
                    message_length: agg_payload.len() as u32,
                    message_type_id: rtmp_formats::message::RtmpMessageType::Aggregate.into(),
                    message_stream_id: 1,
                    extended_timestamp_enabled: false,
                },
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::Aggregate {
                        payload: agg_payload.freeze(),
                    },
                )),
            },
            amf_formats::Version::Amf0,
        )
        .unwrap();

        // Feed the entire pipelined stream at once!
        engine.feed_inbound(t0, &c2s.take_bytes());

        // 1. Connected event
        let ev1 = engine
            .step(t0, 200, &[0; 1528], &[0; 1528])
            .unwrap()
            .unwrap();
        assert!(matches!(ev1, RtmpEngineEvent::Connected(_)));

        // 2. PublishRequested event (with parsed query param `token=secret123`!)
        // Notice Aggregate behind `publish` is preserved in `in_buf` while `PendingPublish`!
        let ev2 = engine
            .step(t0, 200, &[0; 1528], &[0; 1528])
            .unwrap()
            .unwrap();
        let reply = match ev2 {
            RtmpEngineEvent::PublishRequested {
                app,
                stream_name,
                stream_context,
                reply,
            } => {
                assert_eq!(app, "live");
                assert_eq!(stream_name, "cam1");
                assert_eq!(
                    stream_context.get("token").map(String::as_str),
                    Some("secret123")
                );
                reply
            }
            other => panic!("expected PublishRequested, got {other:?}"),
        };
        assert!(
            engine
                .step(t0, 200, &[0; 1528], &[0; 1528])
                .unwrap()
                .is_none()
        );

        // Host approves publish
        engine.accept_publish(t0, &reply).unwrap();

        // 3. Pipelined Aggregate message now demuxes cleanly into 2 VP8 frames at 10_000ms and 10_033ms!
        let ev3 = engine
            .step(t0, 200, &[0; 1528], &[0; 1528])
            .unwrap()
            .unwrap();
        match ev3 {
            RtmpEngineEvent::IngressMediaFrames(frames) => {
                assert_eq!(frames.len(), 2);
                assert_eq!(frames[0].get_presentation_timestamp_ns(), 10_000_000_000);
                assert_eq!(frames[1].get_presentation_timestamp_ns(), 10_033_000_000);
            }
            other => panic!("expected IngressMediaFrames, got {other:?}"),
        }
    }

    #[test]
    fn play_session_processes_inbound_ping_ack_mute_and_pause_during_playback() {
        let t0 = Instant::now();
        let mut engine = RtmpSessionEngine::new(test_config(), t0);
        let mut s2c_reader = Reader::new();
        let _ = decode_all_s2c(&mut s2c_reader, drive_simple_handshake(&mut engine, t0));

        let mut c2s = Writer::new();
        c2s.write_window_ack_size_message(32).unwrap();
        c2s.write_connect_request(sample_connect_request("live", "rtmp://127.0.0.1/live"))
            .unwrap();
        c2s.write_create_stream_request(CreateStreamCommandRequest::new(2.0))
            .unwrap();
        c2s.write_play_request(PlayCommand::new("room42", -2, -1, true))
            .unwrap();

        engine.feed_inbound(t0, &c2s.take_bytes());
        assert!(matches!(
            engine.step(t0, 0, &[0; 1528], &[0; 1528]).unwrap(),
            Some(RtmpEngineEvent::Connected(_))
        ));
        assert!(matches!(
            engine.step(t0, 0, &[0; 1528], &[0; 1528]).unwrap(),
            Some(RtmpEngineEvent::PlayRequested {
                stream_name,
                reset: true,
                ..
            }) if stream_name == "room42"
        ));

        engine.accept_play(t0).unwrap();
        let _ = decode_all_s2c(&mut s2c_reader, engine.take_outbound(t0));
        assert!(engine.is_playing());

        // Push a VP8 video frame -> delivered (`Ok(true)`)
        let video_frame = sample_vp8_keyframe(33);
        assert!(engine.push_egress_frame(t0, &video_frame).unwrap());
        let _ = decode_all_s2c(&mut s2c_reader, engine.take_outbound(t0));

        // While actively playing, viewer sends `Ack(4096)`, `PingRequest(7777)`, and `ReceiveVideo(false)`!
        c2s.write_acknowledgement_message(4096).unwrap();
        c2s.write_ping_request(7777).unwrap();
        c2s.write_receive_video_request(ReceiveVideoCommand::new(false))
            .unwrap();

        engine.feed_inbound(t0, &c2s.take_bytes());
        assert!(
            engine
                .step(t0, 0, &[0; 1528], &[0; 1528])
                .unwrap()
                .is_none()
        );
        assert_eq!(engine.peer_acked_sequence(), Some(4096));
        assert!(!engine.play_state().unwrap().receive_video);

        // Verify server emitted PingResponse(7777) (and Acknowledgement due to WindowAckSize=64)!
        let s2c_msgs = decode_all_s2c(&mut s2c_reader, engine.take_outbound(t0));
        assert!(s2c_msgs.iter().any(|m| matches!(
            m.chunk_message_body,
            RtmpChunkMessageBody::UserControl(UserControlEvent::PingResponse { timestamp: 7777 })
        )));
        assert!(s2c_msgs.iter().any(|m| matches!(
            m.chunk_message_body,
            RtmpChunkMessageBody::ProtocolControl(ProtocolControlMessage::Ack(_))
        )));

        // Coded video frame is now filtered out (`Ok(false)`), without blocking or panicking!
        assert!(!engine.push_egress_frame(t0, &video_frame).unwrap());

        // Viewer sends Pause(true) -> Pause.Notify, then Pause(false) + ReceiveVideo(true) -> video resumes!
        c2s.write_pause_request(PauseCommand::new(true, 0)).unwrap();
        engine.feed_inbound(t0, &c2s.take_bytes());
        let _ = engine.step(t0, 0, &[0; 1528], &[0; 1528]).unwrap();
        assert!(engine.play_state().unwrap().paused);
        let pause_msgs = decode_all_s2c(&mut s2c_reader, engine.take_outbound(t0));
        assert!(pause_msgs.iter().any(|m| matches!(
            &m.chunk_message_body,
            RtmpChunkMessageBody::RtmpUserMessage(body)
                if matches!(**body, RtmpUserMessageBody::S2Command(RtmpS2CCommands::OnStatus(_)))
        )));

        c2s.write_receive_video_request(ReceiveVideoCommand::new(true))
            .unwrap();
        c2s.write_pause_request(PauseCommand::new(false, 0))
            .unwrap();
        engine.feed_inbound(t0, &c2s.take_bytes());
        let _ = engine.step(t0, 0, &[0; 1528], &[0; 1528]).unwrap();
        let _ = engine.take_outbound(t0);
        assert!(engine.push_egress_frame(t0, &video_frame).unwrap());
    }

    #[test]
    fn pre_publish_media_and_seek_do_not_panic_and_timeouts_are_deterministic() {
        let t0 = Instant::now();
        let mut engine = RtmpSessionEngine::new(test_config(), t0);
        let _ = drive_simple_handshake(&mut engine, t0);

        let mut c2s = Writer::new();
        c2s.write_connect_request(sample_connect_request("live", "rtmp://127.0.0.1/live"))
            .unwrap();
        // Send unexpected Video before `publish` + `Seek` (previously `unreachable!()` and `todo!()`)!
        c2s.write_video(Bytes::from_static(&[0x17, 0x00, 0x00, 0x00, 0x00]), 0)
            .unwrap();
        c2s.write_seek_request(SeekCommand::new(1000)).unwrap();

        engine.feed_inbound(t0, &c2s.take_bytes());
        let _ = engine.step(t0, 0, &[0; 1528], &[0; 1528]).unwrap();
        assert!(
            engine
                .step(t0, 0, &[0; 1528], &[0; 1528])
                .unwrap()
                .is_none()
        );

        // `out_buf` is non-empty (Connect response + Seek error response), so write_timeout (5s)
        // fires before read_timeout (10s)!
        assert_eq!(engine.poll_timeout(), Some(t0 + Duration::from_secs(5)));
        assert_eq!(
            engine.handle_timeout(t0 + Duration::from_secs(5)),
            Some(RtmpTimeoutKind::WriteStall)
        );
        assert_eq!(engine.phase(), &RtmpEnginePhase::Closed);

        // Verify ReadIdle when `out_buf` is drained:
        let mut idle_engine = RtmpSessionEngine::new(test_config(), t0);
        assert_eq!(
            idle_engine.poll_timeout(),
            Some(t0 + Duration::from_secs(10))
        );
        assert_eq!(
            idle_engine.handle_timeout(t0 + Duration::from_secs(9)),
            None
        );
        assert_eq!(
            idle_engine.handle_timeout(t0 + Duration::from_secs(10)),
            Some(RtmpTimeoutKind::ReadIdle)
        );
    }
}
