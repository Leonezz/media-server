use std::{
    cmp::min,
    collections::VecDeque,
    time::{Duration, Instant},
};

use codec_common::video::VideoCodecCommon;
use flv_adapter::FlvDemuxState;
use rtmp_formats::{
    chunk::{self, ChunkMessage, RtmpChunkMessageBody, errors::ChunkMessageError},
    flow_control::RtmpFlowControl,
    message::RtmpUserMessageBody,
    user_control::UserControlEvent,
};
use server_utils::auth::{AuthCredential, PlayIntent, PublishIntent};
use server_utils::playback::AudioFallback;
use stream_center::gop::MediaFrame;
use stream_types::PlaybackOptions;
use tokio_util::bytes::{Buf, BytesMut};
use yams_diagnostics::{FailureCount, ResultExt};

use super::handshake::{RtmpHandshakeMode, RtmpServerHandshakeEngine};
use crate::{
    config::RtmpSessionConfig,
    errors::{RtmpServerError, RtmpServerResult},
};

mod commands;
mod media;
mod streams;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayRejection {
    Busy,
    Rejected,
    UnsupportedAudio,
    UnsupportedVideo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishRejection {
    NameInUse,
    Busy,
    Rejected,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RtmpPublishReply {
    /// Triggered by `releaseStream` or `FCPublish` RPC call; reply is `_result` / `_error`.
    Call { transaction_id: f64 },
    /// Triggered by `publish` command; reply is `onStatus(NetStream.Publish.Start | Rejected)`.
    PublishCommand,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtmpPlayState {
    pub message_stream_id: u32,
    /// The negotiated subset is independent of transient receive/pause commands.
    pub playback: PlaybackOptions,
    fallback: AudioFallback<VideoCodecCommon>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RtmpTimeoutKind {
    #[error("RTMP reader idle")]
    ReadIdle,
    #[error("RTMP write stalled for {timeout_ms} ms with {pending_bytes} bytes pending")]
    WriteStall {
        pending_bytes: usize,
        timeout_ms: u64,
    },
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

/// Safe projection of Connect. Client URLs and free-form strings stay on the wire.
#[derive(Debug, Clone, Default)]
pub struct RtmpConnectInfo {
    pub app: String,
    pub object_encoding: amf_formats::Version,
    pub four_cc_list: Vec<String>,
}

#[derive(Debug)]
pub enum RtmpEngineEvent {
    HandshakeCompleted {
        mode: RtmpHandshakeMode,
    },
    Connected(RtmpConnectInfo, AuthCredential),
    PublishRequested {
        intent: PublishIntent,
        credential: AuthCredential,
        reply: RtmpPublishReply,
    },
    UnpublishRequested,
    PlayRequested {
        intent: PlayIntent,
        credential: AuthCredential,
        message_stream_id: u32,
        reset: bool,
    },
    StreamDeleted,
    IngressMediaFrames(Vec<MediaFrame>),
}

/// Pure Sans-I/O RTMP Server Session State Machine.
///
/// Owns C0/C1/C2 handshake, Chunk Stream mux/demux, Window Ack & Peer Bandwidth flow control,
/// NetConnection / NetStream command state transitions, FLV / Enhanced-RTMP multi-codec media
/// framing, and monotonic `Instant` read/write deadlines without performing any socket I/O or syscalls.
pub struct RtmpSessionEngine {
    handshake: RtmpServerHandshakeEngine,
    chunk_reader: chunk::reader::Reader,
    chunk_writer: chunk::writer::Writer,
    in_buf: BytesMut,
    resume_input: bool,
    unknown_messages: FailureCount,
    ignored_commands: FailureCount,
    premature_media: FailureCount,
    out_buf: BytesMut,

    flow_control: RtmpFlowControl,

    total_rx_bytes: u64,
    total_tx_bytes: u64,

    phase: RtmpEnginePhase,
    connect_info: RtmpConnectInfo,
    scope_hash: std::hash::RandomState,
    // FMLE confirmations and late FCUnpublish must match the authorization scope.
    publish_scope: Option<(PublishIntent, u64)>,
    ingress_demux: FlvDemuxState,
    // A single aggregate may contain both complete media and a failed sub-tag.
    // Deliver the prefix once, then surface the cause before any further input.
    pending_aggregate_error: Option<Box<RtmpServerError>>,
    flv_mux: flv_adapter::FlvMuxState,
    flv_options: flv_adapter::FlvMuxOptions,
    client_receive_audio: bool,
    client_receive_video: bool,
    client_buffer_length_ms: Option<u32>,

    last_rx_at: Instant,
    pending_write_since: Option<Instant>,
    read_timeout: Duration,
    write_timeout: Duration,

    events: VecDeque<RtmpEngineEvent>,
}

impl RtmpEnginePhase {
    fn suspends_input(&self) -> bool {
        matches!(
            self,
            Self::PendingPublish | Self::PendingPlay { .. } | Self::Closed
        )
    }
}

impl RtmpSessionEngine {
    pub fn new(config: RtmpSessionConfig, now: Instant) -> Self {
        Self {
            handshake: RtmpServerHandshakeEngine::new(false),
            chunk_reader: chunk::reader::Reader::new(),
            chunk_writer: chunk::writer::Writer::new(),
            resume_input: false,
            unknown_messages: FailureCount::default(),
            ignored_commands: FailureCount::default(),
            premature_media: FailureCount::default(),
            in_buf: BytesMut::with_capacity(8192),
            out_buf: BytesMut::with_capacity(8192),
            flow_control: RtmpFlowControl::new(config.chunk_size),
            total_rx_bytes: 0,
            total_tx_bytes: 0,
            phase: RtmpEnginePhase::Handshaking,
            connect_info: RtmpConnectInfo::default(),
            scope_hash: std::hash::RandomState::new(),
            publish_scope: None,
            ingress_demux: FlvDemuxState::single_video_track(),
            pending_aggregate_error: None,
            flv_mux: flv_adapter::FlvMuxState::default(),
            flv_options: flv_adapter::FlvMuxOptions::negotiated(false, false, false, false),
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

    pub(crate) fn pending_audio(&self) -> Option<(Instant, VideoCodecCommon)> {
        self.play_state()?.fallback.pending()
    }

    #[inline]
    pub fn peer_acked_sequence(&self) -> Option<u32> {
        self.flow_control.peer_acked_sequence
    }

    #[inline]
    pub fn last_rx_at(&self) -> Instant {
        self.last_rx_at
    }

    #[inline]
    pub(crate) fn enhanced_audio_seen(&self) -> bool {
        self.ingress_demux.enhanced_audio_seen()
    }

    pub(crate) fn sends_mp3_fourcc(&self) -> bool {
        self.flv_options.mp3_fourcc()
    }

    pub(crate) fn mux_options(&self) -> flv_adapter::FlvMuxOptions {
        self.flv_options
    }

    pub fn stats(&self) -> RtmpEngineStats {
        RtmpEngineStats {
            total_rx_bytes: self.total_rx_bytes,
            total_tx_bytes: self.total_tx_bytes,
            in_chunk_size: self.flow_control.in_chunk_size.get(),
            out_chunk_size: self.flow_control.out_chunk_size.get(),
            window_ack_size: self.flow_control.peer_window_ack_size,
            peer_bandwidth: self.flow_control.peer_bandwidth.as_ref().map(|b| b.size),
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
    pub fn buffered_input(&self) -> usize {
        self.in_buf.len()
    }
    pub fn needs_step(&self) -> bool {
        self.resume_input || !self.events.is_empty() || self.has_pending_aggregate_error()
    }
    pub(crate) fn has_pending_aggregate_error(&self) -> bool {
        self.pending_aggregate_error.is_some()
    }
    pub(crate) fn take_pending_aggregate_error(&mut self) -> Option<RtmpServerError> {
        self.pending_aggregate_error.take().map(|error| *error)
    }
    pub fn incomplete_input(&self) -> bool {
        !self.in_buf.is_empty() || self.chunk_reader.incomplete_bytes() > 0
    }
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

    pub(crate) fn discard_outbound(&mut self) {
        self.out_buf.clear();
        self.pending_write_since = None;
    }

    /// Drain and return all currently queued outbound wire bytes (convenience for in-memory tests).
    pub fn take_outbound(&mut self, _now: Instant) -> BytesMut {
        let len = self.out_buf.len();
        let out = self.out_buf.split();
        self.total_tx_bytes = self.total_tx_bytes.saturating_add(len as u64);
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
            return Some(RtmpTimeoutKind::WriteStall {
                pending_bytes: self.out_buf.len(),
                // Constructed from the session's u64 millisecond setting.
                timeout_ms: self.write_timeout.as_millis() as u64,
            });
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
        if let Some(error) = self.take_pending_aggregate_error() {
            return Err(error);
        }

        // Suspend inbound chunk parsing while awaiting an external async publish/play decision so
        // pipelined media frames behind `publish` are never dropped.
        if self.phase.suspends_input() {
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
                    .write_set_chunk_size(self.flow_control.out_chunk_size)?;
                self.flush_writer_to_out_buf(now);
                return Ok(Some(RtmpEngineEvent::HandshakeCompleted { mode }));
            }
            return Ok(None);
        }

        self.resume_input = false;
        for _ in 0..32 {
            let start = self.chunk_reader.total_bytes_read();
            let message = self.chunk_reader.read_chunk(&mut self.in_buf, true);
            let message = match message {
                Ok(message) => message,
                Err(ChunkMessageError::UnknownMessageType { type_id }) => {
                    if let Some(count) = self.unknown_messages.record() {
                        tracing::warn!(
                            operation = "rtmp.read_chunk",
                            type_id,
                            count,
                            "Ignoring unknown RTMP message"
                        );
                    }
                    self.flow_control
                        .maybe_queue_read_ack(&self.chunk_reader, &mut self.chunk_writer)?;
                    self.flush_writer_to_out_buf(now);
                    continue;
                }
                Err(error) => {
                    return Err(error).ctx(RtmpServerError::ChunkMessage, |e| {
                        self.chunk_reader.read_context(start, e)
                    });
                }
            };
            self.flow_control
                .maybe_queue_read_ack(&self.chunk_reader, &mut self.chunk_writer)?;
            match message {
                Some(step) => {
                    let Some((chunk_message, _)) = step.completed else {
                        self.flush_writer_to_out_buf(now);
                        continue;
                    };
                    self.dispatch_chunk_message(chunk_message)?;
                    self.flush_writer_to_out_buf(now);
                    if let Some(ev) = self.events.pop_front() {
                        return Ok(Some(ev));
                    }
                    if self.phase.suspends_input() {
                        return Ok(None);
                    }
                }
                None => {
                    self.flush_writer_to_out_buf(now);
                    return Ok(None);
                }
            }
        }
        self.resume_input = !self.in_buf.is_empty();
        Ok(None)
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

    fn ignored_command(&mut self, code: &'static str) {
        if let Some(count) = self.ignored_commands.record() {
            tracing::debug!(
                operation = "rtmp.command",
                code,
                count,
                "RTMP command not applied"
            );
        }
    }

    fn dispatch_chunk_message(&mut self, message: ChunkMessage) -> RtmpServerResult<()> {
        let header = message.header;
        match message.chunk_message_body {
            RtmpChunkMessageBody::ProtocolControl(control) => {
                self.flow_control.handle_protocol_control(
                    control,
                    &mut self.chunk_reader,
                    &mut self.chunk_writer,
                )?;
            }
            RtmpChunkMessageBody::UserControl(event) => {
                self.handle_user_control(event)?;
            }
            RtmpChunkMessageBody::RtmpUserMessage(user_msg) => match *user_msg {
                RtmpUserMessageBody::C2SCommand(command) => {
                    self.handle_c2s_command(command, &header)?
                }
                RtmpUserMessageBody::S2Command(_) => {
                    self.ignored_command("rtmp.unexpected_server_command");
                }
                RtmpUserMessageBody::SharedObject() => {
                    self.ignored_command("rtmp.shared_object");
                }
                media => self.handle_ingress_media(&header, media)?,
            },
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
            _ => {
                tracing::debug!("ignoring unsupported rtmp user control event");
            }
        }
        Ok(())
    }
}
