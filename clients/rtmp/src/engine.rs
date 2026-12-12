//! Pure Sans-I/O RTMP / Enhanced-RTMP client session engine (`RtmpClientEngine`) supporting both
//! **Play (Pull)** and **Publish (Push)**.

use std::{
    cmp::min,
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use amf_formats::AmfComplexObject;
use client_utils::{
    sink::SequencedMediaFrame,
    tap::{
        TapDir, TapEvent, TapQosEvent, TapSequencer, TapSignalingEvent, TapTransportKind,
        TapUnitId, WireTap,
    },
};
use flv_adapter::FlvDemuxState;
use flv_formats::tag::flv_tag_header::{FLVTagHeader, FLVTagType};
use media_core::MediaFrame;
use rtmp_formats::{
    chunk::{
        self, ChunkBasicHeader, ChunkMessage, ChunkMessageCommonHeader, RtmpChunkMessageBody,
        consts::{MAX_TIMESTAMP, csid},
        writer::RawOutboundChunk,
    },
    commands::{
        CallCommandRequest, CapsExInfo, ConnectCommandRequest, ConnectCommandRequestObject,
        CreateStreamCommandRequest, DeleteStreamCommand, FourCCInfo, OnStatusCommand, PlayCommand,
        PublishCommand, RtmpC2SCommands, RtmpS2CCommands, RtmpS2CCommandsType,
        consts::{audio_codecs, c2s_command_names, s2c_command_names, video_codecs},
    },
    flow_control::RtmpFlowControl,
    message::{RtmpMessageType, RtmpUserMessageBody},
    user_control::UserControlEvent,
};
use smallvec::SmallVec;
use tokio_util::{
    bytes::{Buf, Bytes, BytesMut},
    either::Either,
};
use wire_codec::{ByteReader, WireDecode, WireEncode};

use crate::{
    errors::{RtmpClientError, RtmpClientResult},
    handshake::{
        RtmpClientHandshakeEngine, RtmpClientHandshakePolicy, RtmpNegotiatedHandshakeMode,
    },
    url::RtmpTargetUrl,
};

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
    pub out_chunk_size: u32,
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
            out_chunk_size: 4_096,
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
        tc_url: Option<String>,
        description: String,
    },
    StreamEnded {
        reason: String,
    },
}

#[derive(Debug)]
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
    message_stream_id: Option<u32>,

    flv_demux_state: FlvDemuxState,
    publish_nalu_length_size: Option<u8>,

    sequencer: TapSequencer,
    inbound_csid_units: HashMap<u32, SmallVec<[TapUnitId; 4]>>,
    frames_received: u64,
    frames_published: u64,

    last_rx_at: Instant,
    pending_write_since: Option<Instant>,
    events: VecDeque<RtmpClientEvent>,
}

impl RtmpClientEngine {
    pub fn new(
        target: RtmpTargetUrl,
        mode: RtmpClientMode,
        config: RtmpClientEngineConfig,
        now: Instant,
    ) -> Self {
        let out_chunk_size = config.out_chunk_size.max(1);
        Self {
            target,
            mode,
            handshake: RtmpClientHandshakeEngine::new(config.handshake_policy),
            chunk_reader: chunk::reader::Reader::new(),
            chunk_writer: chunk::writer::Writer::new(),
            flow_control: RtmpFlowControl::new(out_chunk_size),
            config,
            in_buf: BytesMut::with_capacity(8 * 1024),
            out_buf: BytesMut::with_capacity(8 * 1024),
            total_rx_bytes: 0,
            total_tx_bytes: 0,
            phase: RtmpClientPhase::Handshaking,
            next_tx_id: 2,
            pending_txs: HashMap::new(),
            message_stream_id: None,
            flv_demux_state: FlvDemuxState::default(),
            publish_nalu_length_size: None,
            sequencer: TapSequencer::new(),
            inbound_csid_units: HashMap::new(),
            frames_received: 0,
            frames_published: 0,
            last_rx_at: now,
            pending_write_since: None,
            events: VecDeque::new(),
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
                .map(|t0| t0 + self.config.write_timeout)
        } else {
            None
        };

        // Publishers send media continuously while servers may remain silent during active ingest.
        let read_deadline = if !self.config.read_timeout.is_zero()
            && !matches!(self.phase, RtmpClientPhase::Publishing { .. })
        {
            Some(self.last_rx_at + self.config.read_timeout)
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
            && now >= since + self.config.write_timeout
        {
            self.phase = RtmpClientPhase::Closed;
            return Some(RtmpClientTimeout::WriteStall);
        }
        if !self.config.read_timeout.is_zero()
            && !matches!(self.phase, RtmpClientPhase::Publishing { .. })
            && now >= self.last_rx_at + self.config.read_timeout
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
                let mode = self
                    .handshake
                    .negotiated_mode()
                    .unwrap_or(RtmpNegotiatedHandshakeMode::Simple);
                self.queue_connect_preamble(now, tap)?;
                self.phase = RtmpClientPhase::WaitingConnectResult;
                self.events
                    .push_back(RtmpClientEvent::HandshakeCompleted { mode });
                // Do not return early yet if pipelined server chunks arrived right behind S2;
                // the caller will drain `HandshakeCompleted` first and invoke `step` again.
                return Ok(self.events.pop_front());
            }
            return Ok(None);
        }

        loop {
            match self
                .chunk_reader
                .read_s2c_step(&mut self.in_buf, &self.pending_txs, T::ENABLED)
            {
                Ok(Some(step_out)) => {
                    self.flow_control
                        .maybe_queue_read_ack(&self.chunk_reader, &mut self.chunk_writer)?;

                    if T::ENABLED
                        && let Some(raw_chunk) = step_out.raw_chunk
                    {
                        let unit_id = self.sequencer.next_unit_id();
                        self.inbound_csid_units
                            .entry(raw_chunk.csid)
                            .or_default()
                            .push(unit_id);
                        tap.on_event(
                            now,
                            TapEvent::TransportUnit {
                                id: unit_id,
                                direction: TapDir::Rx,
                                kind: TapTransportKind::RtmpChunk {
                                    csid: raw_chunk.csid,
                                    msid: raw_chunk.msid,
                                    msg_type_id: raw_chunk.msg_type_id,
                                    timestamp: raw_chunk.timestamp,
                                    fmt: raw_chunk.fmt,
                                    raw_header: raw_chunk.raw_header,
                                },
                                payload: raw_chunk.raw_chunk_data,
                            },
                        );
                    }

                    if let Some((msg, raw_msg_payload)) = step_out.completed {
                        let csid = msg.header.basic_header.chunk_stream_id();
                        let assembled_units = if T::ENABLED {
                            self.inbound_csid_units.remove(&csid).unwrap_or_default()
                        } else {
                            SmallVec::new()
                        };
                        self.dispatch_inbound_message(
                            now,
                            msg,
                            raw_msg_payload,
                            assembled_units,
                            tap,
                        )?;
                        self.flush_writer_to_out_buf(now);
                        if let Some(ev) = self.events.pop_front() {
                            return Ok(Some(ev));
                        }
                        if self.phase == RtmpClientPhase::Closed {
                            return Ok(None);
                        }
                    } else {
                        self.flush_writer_to_out_buf(now);
                    }
                }
                Ok(None) => {
                    self.flow_control
                        .maybe_queue_read_ack(&self.chunk_reader, &mut self.chunk_writer)?;
                    self.flush_writer_to_out_buf(now);
                    return Ok(self.events.pop_front());
                }
                Err(rtmp_formats::chunk::errors::ChunkMessageError::UnknownMessageType {
                    type_id,
                    ..
                }) => {
                    tracing::warn!(
                        target: "rtmp_client",
                        type_id,
                        "ignoring unknown inbound RTMP message type"
                    );
                }
                Err(err) => return Err(err.into()),
            }
        }
    }

    /// Encode and queue an outbound [`MediaFrame`] while in `Publishing` phase.
    pub fn push_media_frame<T: WireTap>(
        &mut self,
        now: Instant,
        frame: &MediaFrame,
        tap: &mut T,
    ) -> RtmpClientResult<u64> {
        let RtmpClientPhase::Publishing { stream_id } = self.phase else {
            return Err(RtmpClientError::Protocol(format!(
                "cannot publish media frame in phase {:?}",
                self.phase
            )));
        };

        if let MediaFrame::VideoConfig { config, .. } = frame {
            self.publish_nalu_length_size = config.nalu_length_size();
        }
        let emit_mod_ex = self.config.enable_enhanced_rtmp && self.config.emit_mod_ex;
        let tag = flv_adapter::media_frame_to_flv_tag_with_options(
            frame,
            self.publish_nalu_length_size.unwrap_or(4),
            emit_mod_ex,
        )?;
        let payload = tag.body_with_filter.encode_to_bytes()?;
        let ts = tag.tag_header.timestamp;

        let (chunk_csid, msg_type, body) = match tag.tag_header.tag_type {
            FLVTagType::Audio => (
                u32::from(csid::AUDIO),
                RtmpMessageType::Audio,
                RtmpUserMessageBody::Audio { payload },
            ),
            FLVTagType::Video => (
                u32::from(csid::VIDEO),
                RtmpMessageType::Video,
                RtmpUserMessageBody::Video { payload },
            ),
            FLVTagType::Script => (
                u32::from(csid::NET_CONNECTION_COMMAND2),
                RtmpMessageType::AMF0Data,
                RtmpUserMessageBody::MetaData { payload },
            ),
        };

        let chunk_msg = ChunkMessage {
            header: ChunkMessageCommonHeader {
                basic_header: ChunkBasicHeader::new(0, chunk_csid)?,
                timestamp: ts,
                message_length: 0,
                message_type_id: msg_type.into(),
                message_stream_id: stream_id,
                extended_timestamp_enabled: ts >= MAX_TIMESTAMP,
            },
            chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(body)),
        };

        let frame_seq = self.sequencer.next_frame_seq();
        if T::ENABLED {
            let mut tx_units: SmallVec<[TapUnitId; 4]> = SmallVec::new();
            let sequencer = &mut self.sequencer;
            let _ = self.chunk_writer.write_observed(
                chunk_msg,
                amf_formats::Version::Amf0,
                Some(|raw: RawOutboundChunk| {
                    let uid = sequencer.next_unit_id();
                    tx_units.push(uid);
                    tap.on_event(
                        now,
                        TapEvent::TransportUnit {
                            id: uid,
                            direction: TapDir::Tx,
                            kind: TapTransportKind::RtmpChunk {
                                csid: raw.csid,
                                msid: raw.msid,
                                msg_type_id: raw.msg_type_id,
                                timestamp: raw.timestamp,
                                fmt: raw.fmt,
                                raw_header: raw.raw_header,
                            },
                            payload: raw.raw_chunk_data,
                        },
                    );
                }),
            )?;
            let is_keyframe = frame.is_video_key_frame() || frame.is_sequence_header();
            tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq,
                    units: tx_units,
                    missing_fragments: 0,
                    is_keyframe,
                }),
            );
        } else {
            self.chunk_writer
                .write(chunk_msg, amf_formats::Version::Amf0)?;
        }

        self.frames_published += 1;
        self.flush_writer_to_out_buf(now);
        Ok(frame_seq)
    }

    /// Queue graceful stream teardown commands (`FCUnpublish` when publishing + `deleteStream`)
    /// and transition the engine to `Closed`.
    pub fn initiate_close<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        if self.phase == RtmpClientPhase::Closed {
            return Ok(());
        }

        if matches!(self.phase, RtmpClientPhase::Publishing { .. })
            && let RtmpClientMode::Publish {
                send_fc_publish: true,
                ..
            } = &self.mode
        {
            let tx = self.alloc_tx_id();
            let call = CallCommandRequest {
                procedure_name: "FCUnpublish".to_owned(),
                transaction_id: tx as f64,
                command_object: None,
                optional_arguments: Some(Either::Left(amf_formats::string(
                    self.target.stream_target.clone(),
                    amf_formats::Version::Amf0,
                ))),
            };
            self.write_c2s_command(
                now,
                u32::from(csid::NET_CONNECTION_COMMAND),
                0,
                "FCUnpublish",
                tx as f64,
                RtmpC2SCommands::Call(call),
                tap,
            )?;
        }

        if let Some(stream_id) = self.message_stream_id.take() {
            self.write_c2s_command(
                now,
                u32::from(csid::NET_STREAM_COMMAND),
                stream_id,
                c2s_command_names::DELETE_STREAM,
                0.0,
                RtmpC2SCommands::DeleteStream(DeleteStreamCommand::new(f64::from(stream_id))),
                tap,
            )?;
        }

        self.phase = RtmpClientPhase::Closed;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    fn alloc_tx_id(&mut self) -> u64 {
        let id = self.next_tx_id;
        self.next_tx_id += 1;
        id
    }

    fn queue_connect_preamble<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        self.chunk_writer
            .write_set_chunk_size(self.flow_control.out_chunk_size)?;
        self.chunk_writer
            .write_window_ack_size_message(self.config.window_ack_size)?;

        let is_play = matches!(self.mode, RtmpClientMode::Play { .. });
        let (caps_ex_info, four_cc_list, video_four_cc_info, audio_four_cc_info) =
            if self.config.enable_enhanced_rtmp {
                let caps = CapsExInfo {
                    support_reconnect: true,
                    support_mod_ex: true,
                    support_multi_track: true,
                    support_timestamp_nano: true,
                };
                let capability = FourCCInfo {
                    can_decode: is_play,
                    can_encode: !is_play,
                    can_forward: true,
                };
                let v_list = ["hvc1", "av01", "vp09", "vp08", "avc1"];
                let a_list = ["Opus", "mp4a"];
                let mut four_ccs = Vec::with_capacity(v_list.len() + a_list.len());
                let mut v_map = HashMap::with_capacity(v_list.len());
                let mut a_map = HashMap::with_capacity(a_list.len());
                for cc in v_list {
                    four_ccs.push(cc.to_owned());
                    v_map.insert(cc.to_owned(), capability);
                }
                for cc in a_list {
                    four_ccs.push(cc.to_owned());
                    a_map.insert(cc.to_owned(), capability);
                }
                (Some(caps), Some(four_ccs), Some(v_map), Some(a_map))
            } else {
                (None, None, None, None)
            };

        let req_obj = ConnectCommandRequestObject {
            app: self.target.app.clone(),
            flash_version: self.config.flash_ver.clone(),
            swf_url: String::new(),
            tc_url: self.target.tc_url.clone(),
            fpad: false,
            audio_codecs: audio_codecs::SUPPORT_SND_ALL,
            video_codecs: video_codecs::SUPPORT_VID_ALL,
            video_function: 1,
            page_url: String::new(),
            object_encoding: amf_formats::Version::Amf0,
            caps_ex_info,
            four_cc_list,
            video_four_cc_info,
            audio_four_cc_info,
        };

        self.pending_txs.insert(1, RtmpS2CCommandsType::Connect);
        self.write_c2s_command(
            now,
            u32::from(csid::NET_CONNECTION_COMMAND),
            0,
            c2s_command_names::CONNECT,
            1.0,
            RtmpC2SCommands::Connect(ConnectCommandRequest::new(req_obj)),
            tap,
        )?;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn write_c2s_command<T: WireTap>(
        &mut self,
        now: Instant,
        cmd_csid: u32,
        msid: u32,
        cmd_name: &str,
        transaction_id: f64,
        command: RtmpC2SCommands,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        let msg = ChunkMessage {
            header: ChunkMessageCommonHeader {
                basic_header: ChunkBasicHeader::new(0, cmd_csid)?,
                timestamp: 0,
                message_length: 0,
                message_type_id: RtmpMessageType::AMF0Command.into(),
                message_stream_id: msid,
                extended_timestamp_enabled: false,
            },
            chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                RtmpUserMessageBody::C2SCommand(command),
            )),
        };

        if T::ENABLED {
            let sequencer = &mut self.sequencer;
            let raw_payload = self.chunk_writer.write_observed(
                msg,
                amf_formats::Version::Amf0,
                Some(|raw: RawOutboundChunk| {
                    let uid = sequencer.next_unit_id();
                    tap.on_event(
                        now,
                        TapEvent::TransportUnit {
                            id: uid,
                            direction: TapDir::Tx,
                            kind: TapTransportKind::RtmpChunk {
                                csid: raw.csid,
                                msid: raw.msid,
                                msg_type_id: raw.msg_type_id,
                                timestamp: raw.timestamp,
                                fmt: raw.fmt,
                                raw_header: raw.raw_header,
                            },
                            payload: raw.raw_chunk_data,
                        },
                    );
                }),
            )?;
            tap.on_event(
                now,
                TapEvent::Signaling(TapSignalingEvent::RtmpAmfCommand {
                    direction: TapDir::Tx,
                    csid: cmd_csid,
                    msid,
                    amf_version: 0,
                    name: Arc::from(cmd_name),
                    transaction_id,
                    raw_payload,
                }),
            );
        } else {
            self.chunk_writer.write(msg, amf_formats::Version::Amf0)?;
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

    fn dispatch_inbound_message<T: WireTap>(
        &mut self,
        now: Instant,
        msg: ChunkMessage,
        raw_msg_payload: Option<Bytes>,
        assembled_units: SmallVec<[TapUnitId; 4]>,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        let header = msg.header;
        match msg.chunk_message_body {
            RtmpChunkMessageBody::ProtocolControl(ctrl) => {
                self.flow_control.handle_protocol_control(
                    ctrl,
                    &mut self.chunk_reader,
                    &mut self.chunk_writer,
                )?;
            }
            RtmpChunkMessageBody::UserControl(user_ev) => {
                self.handle_user_control(user_ev)?;
            }
            RtmpChunkMessageBody::RtmpUserMessage(user_msg) => match *user_msg {
                RtmpUserMessageBody::S2Command(cmd) => {
                    if T::ENABLED
                        && let Some(raw_payload) = raw_msg_payload
                    {
                        let (name, tx_id) = Self::inspect_s2c_command(&cmd);
                        let amf_version =
                            if header.message_type_id == u8::from(RtmpMessageType::AMF3Command) {
                                3
                            } else {
                                0
                            };
                        tap.on_event(
                            now,
                            TapEvent::Signaling(TapSignalingEvent::RtmpAmfCommand {
                                direction: TapDir::Rx,
                                csid: header.basic_header.chunk_stream_id(),
                                msid: header.message_stream_id,
                                amf_version,
                                name: Arc::from(name),
                                transaction_id: tx_id,
                                raw_payload,
                            }),
                        );
                    }
                    self.handle_s2c_command(now, cmd, tap)?;
                }
                RtmpUserMessageBody::Audio { payload } => {
                    self.handle_inbound_media_tag(
                        now,
                        FLVTagType::Audio,
                        header.timestamp,
                        payload,
                        assembled_units,
                        tap,
                    )?;
                }
                RtmpUserMessageBody::Video { payload } => {
                    self.handle_inbound_media_tag(
                        now,
                        FLVTagType::Video,
                        header.timestamp,
                        payload,
                        assembled_units,
                        tap,
                    )?;
                }
                RtmpUserMessageBody::MetaData { payload } => {
                    self.handle_inbound_media_tag(
                        now,
                        FLVTagType::Script,
                        header.timestamp,
                        payload,
                        assembled_units,
                        tap,
                    )?;
                }
                RtmpUserMessageBody::Aggregate { payload } => {
                    self.handle_inbound_aggregate(
                        now,
                        header.timestamp,
                        payload,
                        assembled_units,
                        tap,
                    )?;
                }
                _ => {}
            },
        }
        Ok(())
    }

    fn inspect_s2c_command(cmd: &RtmpS2CCommands) -> (&str, f64) {
        match cmd {
            RtmpS2CCommands::Connect(c) => (
                if c.success {
                    s2c_command_names::RESULT
                } else {
                    s2c_command_names::ERROR
                },
                f64::from(c.transaction_id),
            ),
            RtmpS2CCommands::CreateStream(c) => (
                if c.success {
                    s2c_command_names::RESULT
                } else {
                    s2c_command_names::ERROR
                },
                c.transaction_id,
            ),
            RtmpS2CCommands::Call(c) => (c.command_name.as_str(), c.transaction_id),
            RtmpS2CCommands::OnStatus(_) => (s2c_command_names::ON_STATUS, 0.0),
        }
    }

    fn handle_user_control(&mut self, event: UserControlEvent) -> RtmpClientResult<()> {
        match event {
            UserControlEvent::PingRequest { timestamp } => {
                self.chunk_writer.write_ping_response(timestamp)?;
            }
            UserControlEvent::StreamEOF { stream_id }
                if self.message_stream_id == Some(stream_id)
                    && matches!(self.phase, RtmpClientPhase::Playing { .. }) =>
            {
                self.events.push_back(RtmpClientEvent::StreamEnded {
                    reason: format!("StreamEOF(stream_id={stream_id})"),
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_s2c_command<T: WireTap>(
        &mut self,
        now: Instant,
        cmd: RtmpS2CCommands,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        match cmd {
            RtmpS2CCommands::Connect(resp) => {
                self.pending_txs.remove(&1);
                if !resp.success {
                    self.phase = RtmpClientPhase::Closed;
                    let (code, description) = Self::extract_connect_error_info(&resp.information);
                    return Err(RtmpClientError::CommandRejected {
                        stage: "connect",
                        code,
                        description,
                    });
                }

                self.events.push_back(RtmpClientEvent::Connected);

                match &self.mode {
                    RtmpClientMode::Play { .. } => {
                        let create_tx = self.alloc_tx_id();
                        self.pending_txs
                            .insert(create_tx, RtmpS2CCommandsType::CreateStream);
                        self.write_c2s_command(
                            now,
                            u32::from(csid::NET_CONNECTION_COMMAND),
                            0,
                            c2s_command_names::CREATE_STREAM,
                            create_tx as f64,
                            RtmpC2SCommands::CreateStream(CreateStreamCommandRequest::new(
                                create_tx as f64,
                            )),
                            tap,
                        )?;
                        self.phase = RtmpClientPhase::WaitingCreateStream {
                            create_tx_id: create_tx,
                        };
                    }
                    RtmpClientMode::Publish {
                        send_fc_publish, ..
                    } => {
                        let send_fc = *send_fc_publish;
                        if send_fc {
                            for proc_name in ["releaseStream", "FCPublish"] {
                                let tx = self.alloc_tx_id();
                                self.pending_txs.insert(tx, RtmpS2CCommandsType::Call);
                                let call = CallCommandRequest {
                                    procedure_name: proc_name.to_owned(),
                                    transaction_id: tx as f64,
                                    command_object: None,
                                    optional_arguments: Some(Either::Left(amf_formats::string(
                                        self.target.stream_target.clone(),
                                        amf_formats::Version::Amf0,
                                    ))),
                                };
                                self.write_c2s_command(
                                    now,
                                    u32::from(csid::NET_CONNECTION_COMMAND),
                                    0,
                                    proc_name,
                                    tx as f64,
                                    RtmpC2SCommands::Call(call),
                                    tap,
                                )?;
                            }
                        }

                        let create_tx = self.alloc_tx_id();
                        self.pending_txs
                            .insert(create_tx, RtmpS2CCommandsType::CreateStream);
                        self.write_c2s_command(
                            now,
                            u32::from(csid::NET_CONNECTION_COMMAND),
                            0,
                            c2s_command_names::CREATE_STREAM,
                            create_tx as f64,
                            RtmpC2SCommands::CreateStream(CreateStreamCommandRequest::new(
                                create_tx as f64,
                            )),
                            tap,
                        )?;
                        self.phase = RtmpClientPhase::WaitingCreateStream {
                            create_tx_id: create_tx,
                        };
                    }
                }
            }
            RtmpS2CCommands::CreateStream(resp) => {
                let tx_u64 = resp.transaction_id.round() as u64;
                self.pending_txs.remove(&tx_u64);
                if !resp.success {
                    self.phase = RtmpClientPhase::Closed;
                    return Err(RtmpClientError::CommandRejected {
                        stage: "createStream",
                        code: "NetStream.Create.Failed".to_owned(),
                        description: "server rejected createStream".to_owned(),
                    });
                }

                let stream_id = (resp.stream_id.round() as u32).max(1);
                self.message_stream_id = Some(stream_id);

                match &self.mode {
                    RtmpClientMode::Play { buffer_length_ms } => {
                        let buf_ms = *buffer_length_ms;
                        let target_name = self.target.stream_target.clone();
                        self.write_c2s_command(
                            now,
                            u32::from(csid::NET_STREAM_COMMAND),
                            stream_id,
                            c2s_command_names::PLAY,
                            0.0,
                            RtmpC2SCommands::Play(PlayCommand::new(target_name, -2, -1, false)),
                            tap,
                        )?;
                        self.chunk_writer
                            .write_set_buffer_length(stream_id, buf_ms)?;
                        self.phase = RtmpClientPhase::WaitingPlayStart { stream_id };
                    }
                    RtmpClientMode::Publish {
                        publishing_type, ..
                    } => {
                        let pub_type = publishing_type.clone();
                        let target_name = self.target.stream_target.clone();
                        self.write_c2s_command(
                            now,
                            u32::from(csid::NET_STREAM_COMMAND),
                            stream_id,
                            c2s_command_names::PUBLISH,
                            0.0,
                            RtmpC2SCommands::Publish(PublishCommand::new(target_name, pub_type)),
                            tap,
                        )?;
                        self.phase = RtmpClientPhase::WaitingPublishStart { stream_id };
                    }
                }
            }
            RtmpS2CCommands::Call(resp) => {
                let tx_u64 = resp.transaction_id.round() as u64;
                self.pending_txs.remove(&tx_u64);
                if resp.command_name == s2c_command_names::ERROR {
                    self.phase = RtmpClientPhase::Closed;
                    return Err(RtmpClientError::CommandRejected {
                        stage: "rpc_call",
                        code: "NetStream.Publish.Rejected".to_owned(),
                        description: format!(
                            "RPC call (tx={}) returned _error",
                            resp.transaction_id
                        ),
                    });
                }
            }
            RtmpS2CCommands::OnStatus(status) => {
                self.handle_on_status(status)?;
            }
        }
        Ok(())
    }

    fn handle_on_status(&mut self, status: OnStatusCommand) -> RtmpClientResult<()> {
        let level = status
            .info_object
            .extract_string_field("level")
            .unwrap_or_default();
        let code = status
            .info_object
            .extract_string_field("code")
            .unwrap_or_default();
        let description = status
            .info_object
            .extract_string_field("description")
            .unwrap_or_default();

        if code == "NetConnection.Connect.ReconnectRequest" {
            let tc_url = status.info_object.extract_string_field("tcUrl");
            self.events.push_back(RtmpClientEvent::ReconnectRequested {
                tc_url,
                description,
            });
            return Ok(());
        }

        match self.phase {
            RtmpClientPhase::WaitingPlayStart { stream_id } => {
                if level == "error"
                    || matches!(
                        code.as_str(),
                        "NetStream.Play.StreamNotFound"
                            | "NetStream.Play.Failed"
                            | "NetStream.Play.Rejected"
                    )
                {
                    self.phase = RtmpClientPhase::Closed;
                    return Err(RtmpClientError::CommandRejected {
                        stage: "play",
                        code,
                        description,
                    });
                }
                if code == "NetStream.Play.Start" {
                    self.phase = RtmpClientPhase::Playing { stream_id };
                    self.events
                        .push_back(RtmpClientEvent::PlayStarted { stream_id });
                }
            }
            RtmpClientPhase::WaitingPublishStart { stream_id } => {
                if level == "error"
                    || (code.starts_with("NetStream.Publish.") && code != "NetStream.Publish.Start")
                {
                    self.phase = RtmpClientPhase::Closed;
                    return Err(RtmpClientError::CommandRejected {
                        stage: "publish",
                        code,
                        description,
                    });
                }
                if code == "NetStream.Publish.Start" {
                    self.phase = RtmpClientPhase::Publishing { stream_id };
                    self.events
                        .push_back(RtmpClientEvent::PublishStarted { stream_id });
                }
            }
            RtmpClientPhase::Playing { .. } => {
                if matches!(
                    code.as_str(),
                    "NetStream.Play.Stop"
                        | "NetStream.Play.Complete"
                        | "NetStream.Play.UnpublishNotify"
                ) {
                    self.events
                        .push_back(RtmpClientEvent::StreamEnded { reason: code });
                } else if level == "error" {
                    self.phase = RtmpClientPhase::Closed;
                    return Err(RtmpClientError::CommandRejected {
                        stage: "playing",
                        code,
                        description,
                    });
                }
            }
            RtmpClientPhase::Publishing { .. } if level == "error" => {
                self.phase = RtmpClientPhase::Closed;
                return Err(RtmpClientError::CommandRejected {
                    stage: "publishing",
                    code,
                    description,
                });
            }
            _ => {}
        }

        Ok(())
    }

    fn extract_connect_error_info(
        info: &Option<Either<amf_formats::Value, HashMap<String, amf_formats::Value>>>,
    ) -> (String, String) {
        let map = match info {
            Some(Either::Right(m)) => Some(m.clone()),
            Some(Either::Left(v)) => v
                .clone()
                .try_into_pairs()
                .ok()
                .map(|it| it.collect::<HashMap<_, _>>()),
            None => None,
        };
        if let Some(m) = map {
            let code = m
                .extract_string_field("code")
                .unwrap_or_else(|| "NetConnection.Connect.Rejected".to_owned());
            let desc = m
                .extract_string_field("description")
                .unwrap_or_else(|| "connection rejected".to_owned());
            (code, desc)
        } else {
            (
                "NetConnection.Connect.Rejected".to_owned(),
                "connection rejected".to_owned(),
            )
        }
    }

    fn handle_inbound_media_tag<T: WireTap>(
        &mut self,
        now: Instant,
        tag_type: FLVTagType,
        timestamp_ms: u32,
        payload: Bytes,
        assembled_units: SmallVec<[TapUnitId; 4]>,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        if !matches!(
            self.phase,
            RtmpClientPhase::WaitingPlayStart { .. } | RtmpClientPhase::Playing { .. }
        ) {
            return Ok(());
        }

        let frames = self
            .flv_demux_state
            .demux_body(tag_type, timestamp_ms, payload)?;
        for mut frame in frames {
            frame.set_ingested_at(now);
            let frame_seq = self.sequencer.next_frame_seq();
            self.frames_received += 1;
            if T::ENABLED {
                let is_keyframe = frame.is_video_key_frame() || frame.is_sequence_header();
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        frame_seq,
                        units: assembled_units.clone(),
                        missing_fragments: 0,
                        is_keyframe,
                    }),
                );
            }
            self.events
                .push_back(RtmpClientEvent::MediaFrame(SequencedMediaFrame {
                    frame_seq,
                    received_at: now,
                    frame,
                }));
        }
        Ok(())
    }

    fn handle_inbound_aggregate<T: WireTap>(
        &mut self,
        now: Instant,
        aggregate_timestamp_ms: u32,
        payload: Bytes,
        assembled_units: SmallVec<[TapUnitId; 4]>,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        let mut reader = ByteReader::from_bytes(payload);
        let mut first_sub_ts: Option<u32> = None;

        while reader.has_remaining() {
            let sub_header = FLVTagHeader::decode(&mut reader)?;
            let body_bytes = reader
                .read_bytes(sub_header.data_size as usize)
                .map_err(flv_formats::errors::FLVError::from)?;
            reader
                .advance(4)
                .map_err(flv_formats::errors::FLVError::from)?;

            let base_ts = *first_sub_ts.get_or_insert(sub_header.timestamp);
            let offset_ms = i64::from(aggregate_timestamp_ms) - i64::from(base_ts);
            let effective_ts =
                (i64::from(sub_header.timestamp) + offset_ms).clamp(0, i64::from(u32::MAX)) as u32;

            self.handle_inbound_media_tag(
                now,
                sub_header.tag_type,
                effective_ts,
                body_bytes,
                assembled_units.clone(),
                tap,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use client_utils::tap::NoopTap;

    use super::*;

    #[test]
    fn pull_keeps_enhanced_aac_format_across_tags() {
        let now = Instant::now();
        let mut engine = RtmpClientEngine::new(
            RtmpTargetUrl::parse("rtmp://localhost/live/aac").unwrap(),
            RtmpClientMode::play(),
            Default::default(),
            now,
        );
        engine.phase = RtmpClientPhase::Playing { stream_id: 1 };
        for (ts, body) in [
            (0, b"\x90mp4a\x12\x08".as_slice()),
            (20, b"\x97\x02\x07\xa1\x20\x01mp4a\x01\x02\x03"),
        ] {
            engine
                .handle_inbound_media_tag(
                    now,
                    FLVTagType::Audio,
                    ts,
                    Bytes::from_static(body),
                    SmallVec::new(),
                    &mut NoopTap,
                )
                .unwrap();
        }
        let Some(RtmpClientEvent::MediaFrame(item)) = engine.events.pop_back() else {
            panic!("expected media")
        };
        let MediaFrame::Audio {
            frame_info,
            payload,
        } = item.frame
        else {
            panic!("expected AAC")
        };
        assert_eq!(frame_info.format.sample_rate.as_hz(), 44_100);
        assert_eq!(frame_info.format.channels.count(), 1);
        assert_eq!(frame_info.timestamp_nano, 20_500_000);
        assert_eq!(payload.as_ref(), &[1, 2, 3]);
    }
}
