//! Chunk assembly, flow control and WireTap emission for RTMP messages.
use std::{sync::Arc, time::Instant};

use client_utils::tap::{TapDir, TapEvent, TapSignalingEvent, TapTransportKind, WireTap};
use rtmp_formats::{
    chunk::{
        ChunkBasicHeader, ChunkMessage, ChunkMessageCommonHeader, RtmpChunkMessageBody,
        consts::csid, reader::InboundChunkStep, writer::RawOutboundChunk,
    },
    commands::{RtmpC2SCommands, RtmpS2CCommands, consts::s2c_command_names},
    message::{RtmpMessageType, RtmpUserMessageBody},
    user_control::UserControlEvent,
};
use tokio_util::bytes::Bytes;

use super::{ChunkUnits, RtmpClientEngine, RtmpClientEvent, RtmpClientPhase, RtmpStreamEnd};
use crate::errors::RtmpClientResult;

impl RtmpClientEngine {
    pub(super) fn process_chunk<T: WireTap>(
        &mut self,
        now: Instant,
        step: InboundChunkStep,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        if T::ENABLED
            && let Some(raw_chunk) = step.raw_chunk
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

        let Some((msg, raw_msg_payload)) = step.completed else {
            return Ok(());
        };
        let header = msg.header;
        let assembled_units = if T::ENABLED {
            self.inbound_csid_units
                .remove(&header.basic_header.chunk_stream_id())
                .unwrap_or_default()
        } else {
            ChunkUnits::new()
        };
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

                media => {
                    self.handle_inbound_media(now, header.timestamp, media, &assembled_units, tap)?
                }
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
                if self.phase == (RtmpClientPhase::Playing { stream_id }) =>
            {
                self.events.push_back(RtmpClientEvent::StreamEnded {
                    reason: RtmpStreamEnd::StreamEof { stream_id },
                });
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn write_c2s_command<T: WireTap>(
        &mut self,
        now: Instant,
        msid: u32,
        cmd_name: &str,
        transaction_id: f64,
        command: RtmpC2SCommands,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        let cmd_csid = u32::from(if msid == 0 {
            csid::NET_CONNECTION_COMMAND
        } else {
            csid::NET_STREAM_COMMAND
        });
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

        let raw_payload = self.write_message(now, msg, None, tap)?;
        if T::ENABLED {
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
        }
        Ok(())
    }

    pub(super) fn write_message<T: WireTap>(
        &mut self,
        now: Instant,
        message: ChunkMessage,
        mut units: Option<&mut ChunkUnits>,
        tap: &mut T,
    ) -> RtmpClientResult<Bytes> {
        let sequencer = &mut self.sequencer;
        let observer = |raw: RawOutboundChunk| {
            let uid = sequencer.next_unit_id();
            if let Some(units) = &mut units {
                units.push(uid);
            }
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
        };
        Ok(self.chunk_writer.write_observed(
            message,
            amf_formats::Version::Amf0,
            T::ENABLED.then_some(observer),
        )?)
    }
}
