//! Pure Sans-I/O RTMP / Enhanced-RTMP client session engine (`RtmpClientEngine`) supporting both
//! **Play (Pull)** and **Publish (Push)**.

use std::{
    cmp::min,
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapSequencer, TapUnitId, WireTap},
};
use flv_adapter::FlvDemuxState;
pub use rtmp_formats::protocol_control::ChunkSize;
use rtmp_formats::{
    chunk::{self, errors::ChunkMessageError},
    commands::{RtmpS2CCommandsType, RtmpStatusCode},
    flow_control::RtmpFlowControl,
};
use smallvec::SmallVec;
use tokio_util::bytes::{Buf, BytesMut};
use yams_diagnostics::{FailureCount, ResultExt};

use crate::{
    errors::{RtmpClientError, RtmpClientResult, RtmpEofStage},
    handshake::{
        RtmpClientHandshakeEngine, RtmpClientHandshakePolicy, RtmpNegotiatedHandshakeMode,
    },
    url::RtmpTargetUrl,
};

mod commands;
mod media;
#[cfg(test)]
mod tests;
mod wire;

type ChunkUnits = SmallVec<[TapUnitId; 4]>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtmpClientMode {
    Play {
        buffer_length_ms: u32,
    },
    Publish {
        publishing_type: String,
        send_fc_publish: bool,
    },
}

impl RtmpClientMode {
    pub fn play() -> Self {
        Self::Play {
            buffer_length_ms: 1_000,
        }
    }

    pub fn publish_live() -> Self {
        Self::Publish {
            publishing_type: "live".to_owned(),
            send_fc_publish: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RtmpClientEngineConfig {
    pub handshake_policy: RtmpClientHandshakePolicy,
    pub out_chunk_size: ChunkSize,
    pub window_ack_size: u32,
    pub flash_ver: String,
    pub enable_enhanced_rtmp: bool,
    pub emit_mod_ex: bool,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
}

impl Default for RtmpClientEngineConfig {
    fn default() -> Self {
        Self {
            handshake_policy: RtmpClientHandshakePolicy::ComplexPreferred,
            out_chunk_size: ChunkSize::try_from(4_096).expect("valid default RTMP chunk size"),
            window_ack_size: 2_500_000,
            flash_ver: format!(
                "FMLE/3.0 (compatible; yams-client/{})",
                env!("CARGO_PKG_VERSION")
            ),
            enable_enhanced_rtmp: true,
            emit_mod_ex: true,
            read_timeout: Duration::from_secs(15),
            write_timeout: Duration::from_secs(15),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtmpClientPhase {
    Handshaking,
    WaitingConnectResult,
    WaitingCreateStream { create_tx_id: u64 },
    WaitingPlayStart { stream_id: u32 },
    WaitingPublishStart { stream_id: u32 },
    Playing { stream_id: u32 },
    Publishing { stream_id: u32 },
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtmpClientTimeout {
    ReadIdle,
    WriteStall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtmpStreamEnd {
    Status(RtmpStatusCode),
    StreamEof { stream_id: u32 },
}

#[derive(Debug)]
pub enum RtmpClientEvent {
    HandshakeCompleted {
        mode: RtmpNegotiatedHandshakeMode,
    },
    Connected,
    PlayStarted {
        stream_id: u32,
    },
    PublishStarted {
        stream_id: u32,
    },
    MediaFrame(SequencedMediaFrame),
    ReconnectRequested {
        tc_url: Option<crate::url::ReconnectTarget>,
    },
    StreamEnded {
        reason: RtmpStreamEnd,
    },
}

pub struct RtmpClientEngine {
    target: RtmpTargetUrl,
    mode: RtmpClientMode,
    config: RtmpClientEngineConfig,

    handshake: RtmpClientHandshakeEngine,
    chunk_reader: chunk::reader::Reader,
    chunk_writer: chunk::writer::Writer,
    flow_control: RtmpFlowControl,

    in_buf: BytesMut,
    out_buf: BytesMut,
    total_rx_bytes: u64,
    total_tx_bytes: u64,

    phase: RtmpClientPhase,
    next_tx_id: u64,
    pending_txs: HashMap<u64, RtmpS2CCommandsType>,
    unknown_messages: FailureCount,

    flv_demux_state: FlvDemuxState,
    flv_mux: flv_adapter::FlvMuxState,
    flv_options: flv_adapter::FlvMuxOptions,

    sequencer: TapSequencer,
    inbound_csid_units: HashMap<u32, ChunkUnits>,
    frames_received: u64,
    frames_published: u64,

    last_rx_at: Instant,
    pending_write_since: Option<Instant>,
    events: VecDeque<RtmpClientEvent>,
    // An aggregate may yield whole tags before a later tag fails.
    after_events: Option<Box<RtmpClientError>>,
}

impl RtmpClientEngine {
    pub fn new(
        target: RtmpTargetUrl,
        mode: RtmpClientMode,
        config: RtmpClientEngineConfig,
        now: Instant,
    ) -> Self {
        Self {
            target,
            mode,
            handshake: RtmpClientHandshakeEngine::new(config.handshake_policy),
            chunk_reader: chunk::reader::Reader::new(),
            chunk_writer: chunk::writer::Writer::new(),
            flow_control: RtmpFlowControl::new(config.out_chunk_size),
            config,
            in_buf: BytesMut::with_capacity(8 * 1024),
            out_buf: BytesMut::with_capacity(8 * 1024),
            total_rx_bytes: 0,
            total_tx_bytes: 0,
            phase: RtmpClientPhase::Handshaking,
            next_tx_id: 2,
            pending_txs: HashMap::new(),
            unknown_messages: FailureCount::default(),
            flv_demux_state: FlvDemuxState::default(),
            flv_mux: flv_adapter::FlvMuxState::default(),
            flv_options: flv_adapter::FlvMuxOptions::STANDARD,
            sequencer: TapSequencer::new(),
            inbound_csid_units: HashMap::new(),
            frames_received: 0,
            frames_published: 0,
            last_rx_at: now,
            pending_write_since: None,
            events: VecDeque::new(),
            after_events: None,
        }
    }

    #[inline]
    pub fn phase(&self) -> RtmpClientPhase {
        self.phase
    }

    #[inline]
    pub fn target(&self) -> &RtmpTargetUrl {
        &self.target
    }

    #[inline]
    pub fn is_playing(&self) -> bool {
        matches!(self.phase, RtmpClientPhase::Playing { .. })
    }

    #[inline]
    pub fn is_publishing(&self) -> bool {
        matches!(self.phase, RtmpClientPhase::Publishing { .. })
    }

    #[inline]
    pub fn total_rx_bytes(&self) -> u64 {
        self.total_rx_bytes
    }

    #[inline]
    pub fn total_tx_bytes(&self) -> u64 {
        self.total_tx_bytes
    }

    #[inline]
    pub fn frames_received(&self) -> u64 {
        self.frames_received
    }

    #[inline]
    pub fn frames_published(&self) -> u64 {
        self.frames_published
    }

    #[inline]
    pub fn out_buf(&self) -> &[u8] {
        &self.out_buf
    }

    #[inline]
    pub fn has_pending_outbound(&self) -> bool {
        !self.out_buf.is_empty()
    }

    pub(crate) fn finish_play_input(&self) -> RtmpClientResult<()> {
        if !self.is_playing() {
            return Err(RtmpClientError::UnexpectedEof(
                RtmpEofStage::PlayNegotiation,
            ));
        }
        if !self.in_buf.is_empty() || self.chunk_reader.incomplete_bytes() != 0 {
            return Err(RtmpClientError::UnexpectedEof(RtmpEofStage::PartialMessage));
        }
        Ok(())
    }

    /// Normally consumed by the next step after all prefix events. A driver
    /// that fails while delivering that prefix will not step again.
    pub(crate) fn take_deferred_error(&mut self) -> Option<RtmpClientError> {
        let error = self.after_events.take()?;
        self.phase = RtmpClientPhase::Closed;
        Some(*error)
    }

    pub fn feed_inbound(&mut self, now: Instant, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.in_buf.extend_from_slice(bytes);
            self.total_rx_bytes = self.total_rx_bytes.saturating_add(bytes.len() as u64);
            self.last_rx_at = now;
        }
    }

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

    pub fn take_outbound(&mut self) -> BytesMut {
        let len = self.out_buf.len();
        let out = self.out_buf.split();
        self.total_tx_bytes = self.total_tx_bytes.saturating_add(len as u64);
        self.pending_write_since = None;
        out
    }

    pub fn poll_timeout(&self) -> Option<Instant> {
        if self.phase == RtmpClientPhase::Closed {
            return None;
        }

        let write_deadline = if !self.out_buf.is_empty() && !self.config.write_timeout.is_zero() {
            self.pending_write_since
                .and_then(|t0| t0.checked_add(self.config.write_timeout))
        } else {
            None
        };

        // Publishers send media continuously while servers may remain silent during active ingest.
        let read_deadline = if !self.config.read_timeout.is_zero()
            && !matches!(self.phase, RtmpClientPhase::Publishing { .. })
        {
            self.last_rx_at.checked_add(self.config.read_timeout)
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

    pub fn handle_timeout(&mut self, now: Instant) -> Option<RtmpClientTimeout> {
        if self.phase == RtmpClientPhase::Closed {
            return None;
        }
        if !self.out_buf.is_empty()
            && !self.config.write_timeout.is_zero()
            && let Some(since) = self.pending_write_since
            && now.saturating_duration_since(since) >= self.config.write_timeout
        {
            self.phase = RtmpClientPhase::Closed;
            return Some(RtmpClientTimeout::WriteStall);
        }
        if !self.config.read_timeout.is_zero()
            && !matches!(self.phase, RtmpClientPhase::Publishing { .. })
            && now.saturating_duration_since(self.last_rx_at) >= self.config.read_timeout
        {
            self.phase = RtmpClientPhase::Closed;
            return Some(RtmpClientTimeout::ReadIdle);
        }
        None
    }

    /// Advance the client RTMP state machine over buffered inbound bytes, emitting events and
    /// queuing outbound handshake / chunk bytes into `out_buf`.
    pub fn step<T: WireTap>(
        &mut self,
        now: Instant,
        now_epoch_ms: u32,
        c1_entropy: &[u8; 1528],
        c2_entropy: &[u8; 1528],
        tap: &mut T,
    ) -> RtmpClientResult<Option<RtmpClientEvent>> {
        if let Some(ev) = self.events.pop_front() {
            return Ok(Some(ev));
        }
        if let Some(error) = self.take_deferred_error() {
            return Err(error);
        }
        if self.phase == RtmpClientPhase::Closed {
            return Ok(None);
        }

        if !self.handshake.is_done() {
            let was_empty = self.out_buf.is_empty();
            let done = self.handshake.step(
                now,
                now_epoch_ms,
                (c1_entropy, c2_entropy),
                &mut self.in_buf,
                &mut self.out_buf,
                tap,
            )?;
            if was_empty && !self.out_buf.is_empty() {
                self.pending_write_since = Some(now);
            }
            if done {
                self.sequencer.bind(tap);
                let mode = self
                    .handshake
                    .negotiated_mode()
                    .unwrap_or(RtmpNegotiatedHandshakeMode::Simple);
                self.queue_connect_preamble(now, tap)?;
                self.phase = RtmpClientPhase::WaitingConnectResult;
                return Ok(Some(RtmpClientEvent::HandshakeCompleted { mode }));
            }
            return Ok(None);
        }

        loop {
            let start = self.chunk_reader.total_bytes_read();
            let step = match self.chunk_reader.read_s2c_step(
                &mut self.in_buf,
                &self.pending_txs,
                T::ENABLED,
            ) {
                Ok(step) => step,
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
                    return Err(error).ctx(RtmpClientError::ChunkMessage, |e| {
                        self.chunk_reader.read_context(start, e)
                    });
                }
            };
            self.flow_control
                .maybe_queue_read_ack(&self.chunk_reader, &mut self.chunk_writer)?;
            let Some(step) = step else {
                self.flush_writer_to_out_buf(now);
                return Ok(None);
            };
            if let Err(error) = self.process_chunk(now, step, tap) {
                let Some(first) = self.events.pop_front() else {
                    return Err(error);
                };
                self.after_events = Some(Box::new(error));
                return Ok(Some(first));
            }
            self.flush_writer_to_out_buf(now);
            if !self.events.is_empty() || self.phase == RtmpClientPhase::Closed {
                return Ok(self.events.pop_front());
            }
        }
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
}
