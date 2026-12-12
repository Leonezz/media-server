use std::{cmp::min, collections::HashMap};

use tokio_util::{
    bytes::{Bytes, BytesMut},
    either::Either,
};
use wire_codec::{ByteWriter, WireEncode, WireEncodeWith};

use crate::{
    commands::{
        CallCommandRequest, CallCommandResponse, ConnectCommandRequest, ConnectCommandResponse,
        CreateStreamCommandRequest, CreateStreamCommandResponse, DeleteStreamCommand,
        OnStatusCommand, PauseCommand, Play2Command, PlayCommand, PublishCommand,
        ReceiveAudioCommand, ReceiveVideoCommand, RtmpC2SCommands, RtmpS2CCommands, SeekCommand,
        consts::s2c_command_names::{self, ON_STATUS},
    },
    message::{RtmpMessageType, RtmpUserMessageBody},
    protocol_control::{
        AbortMessage, Acknowledgement, ProtocolControlMessage, ProtocolControlMessageType,
        SetChunkSize, SetPeerBandWidthLimitType, SetPeerBandwidth, WindowAckSize,
        consts::PROTOCOL_CONTROL_MESSAGE_STREAM_ID,
    },
    user_control::{
        UserControlEvent,
        consts::{USER_CONTROL_MESSAGE_STREAM_ID, USER_CONTROL_MESSAGE_TYPE},
    },
};

use super::{
    ChunkBasicHeader, ChunkBasicHeaderType, ChunkMessage, ChunkMessageCommonHeader, Csid,
    RtmpChunkMessageBody,
    consts::{MAX_TIMESTAMP, csid},
    errors::ChunkMessageResult,
};

#[derive(Debug, Clone)]
pub struct RawOutboundChunk {
    pub csid: u32,
    pub msid: u32,
    pub msg_type_id: u8,
    pub timestamp: u32,
    pub fmt: u8,
    pub raw_header: Bytes,
    pub raw_chunk_data: Bytes,
}

#[derive(Debug, Default)]
struct WriteContext {
    timestamp: u32,
    timestamp_delta: u32,
    extended_timestamp: Option<u32>,
    message_length: u32,
    message_stream_id: u32,
    message_type_id: u8,
}

type ChunkMessageWriteContext = HashMap<Csid, WriteContext>;

#[derive(Debug)]
pub struct Writer {
    inner: BytesMut,
    context: ChunkMessageWriteContext,
    chunk_size: usize,
    bytes_written: u64,
}

impl Writer {
    pub fn new() -> Self {
        Self {
            inner: BytesMut::with_capacity(4096),
            context: ChunkMessageWriteContext::new(),
            chunk_size: 128,
            bytes_written: 0,
        }
    }

    #[inline]
    pub fn get_bytes_written(&self) -> u64 {
        self.bytes_written
    }

    #[inline]
    pub fn buffer(&self) -> &[u8] {
        &self.inner
    }

    #[inline]
    pub fn pending_len(&self) -> usize {
        self.inner.len()
    }

    #[inline]
    pub fn has_pending_bytes(&self) -> bool {
        !self.inner.is_empty()
    }

    #[inline]
    pub fn take_bytes(&mut self) -> BytesMut {
        self.inner.split()
    }

    #[inline]
    pub fn drain_into(&mut self, dst: &mut BytesMut) -> usize {
        let n = self.inner.len();
        if n > 0 {
            dst.extend_from_slice(&self.inner);
            self.inner.clear();
        }
        n
    }

    pub fn write(
        &mut self,
        value: ChunkMessage,
        version: amf_formats::Version,
    ) -> ChunkMessageResult<()> {
        let _ = self.write_observed(value, version, None::<fn(RawOutboundChunk)>)?;
        Ok(())
    }

    pub fn write_observed<F>(
        &mut self,
        mut value: ChunkMessage,
        version: amf_formats::Version,
        mut observer: Option<F>,
    ) -> ChunkMessageResult<Bytes>
    where
        F: FnMut(RawOutboundChunk),
    {
        let bytes: Bytes = match value.chunk_message_body {
            RtmpChunkMessageBody::ProtocolControl(message) => message.encode_to_bytes()?,
            RtmpChunkMessageBody::UserControl(message) => message.encode_to_bytes()?,
            RtmpChunkMessageBody::RtmpUserMessage(message) => match *message {
                RtmpUserMessageBody::MetaData { payload }
                | RtmpUserMessageBody::Audio { payload }
                | RtmpUserMessageBody::Video { payload }
                | RtmpUserMessageBody::Aggregate { payload } => payload,
                other => other.encode_with_to_bytes(version)?,
            },
        };

        if bytes.len() > 0xFF_FFFF {
            return Err(super::errors::ChunkMessageError::InvalidMessage(
                "message exceeds 24-bit RTMP length".into(),
            ));
        }
        value.header.message_length = bytes.len() as u32;
        let mut basic = value.header.basic_header.clone();
        let csid = basic.chunk_stream_id;
        let mut offset = 0;
        // Empty messages still need one header. Continuations repeat exactly
        // the extended field of the initial header (absolute or delta).
        let mut extended = None;
        loop {
            let start = self.inner.len();
            if offset == 0 {
                extended = self.write_first_header(&mut basic, &value.header)?;
            } else {
                basic.fmt = 3;
                self.write_basic_header(&basic);
            }
            if let Some(timestamp) = extended {
                ByteWriter::new(&mut self.inner).write_u32_be(timestamp);
            }

            let end = min(offset + self.chunk_size, bytes.len());
            if let Some(cb) = &mut observer {
                cb(RawOutboundChunk {
                    csid,
                    msid: value.header.message_stream_id,
                    msg_type_id: value.header.message_type_id,
                    timestamp: value.header.timestamp,
                    fmt: basic.fmt,
                    raw_header: Bytes::copy_from_slice(&self.inner[start..]),
                    raw_chunk_data: bytes.slice(offset..end),
                });
            }
            self.inner.extend_from_slice(&bytes[offset..end]);
            self.bytes_written += (self.inner.len() - start) as u64;
            if end == bytes.len() {
                break;
            }
            offset = end;
        }
        Ok(bytes)
    }

    pub fn write_set_chunk_size(&mut self, chunk_size: u32) -> ChunkMessageResult<()> {
        let chunk_size =
            (chunk_size & 0x7FFF_FFFF).min(crate::protocol_control::consts::MAX_CHUNK_SIZE);
        if chunk_size == 0 {
            return Err(super::errors::ChunkMessageError::InvalidMessage(
                "invalid zero chunk size".into(),
            ));
        }
        self.write(
            ChunkMessage {
                header: Self::make_protocol_control_common_header(
                    4,
                    ProtocolControlMessageType::SetChunkSize,
                )?,
                chunk_message_body: RtmpChunkMessageBody::ProtocolControl(
                    ProtocolControlMessage::SetChunkSize(SetChunkSize { chunk_size }),
                ),
            },
            amf_formats::Version::Amf0,
        )?;
        self.chunk_size = chunk_size as usize;
        Ok(())
    }

    pub fn write_abort_message(&mut self, chunk_stream_id: u32) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_protocol_control_common_header(
                    4,
                    ProtocolControlMessageType::Abort,
                )?,
                chunk_message_body: RtmpChunkMessageBody::ProtocolControl(
                    ProtocolControlMessage::Abort(AbortMessage { chunk_stream_id }),
                ),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_acknowledgement_message(
        &mut self,
        sequence_number: u32,
    ) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_protocol_control_common_header(
                    4,
                    ProtocolControlMessageType::Acknowledgement,
                )?,
                chunk_message_body: RtmpChunkMessageBody::ProtocolControl(
                    ProtocolControlMessage::Ack(Acknowledgement { sequence_number }),
                ),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_window_ack_size_message(
        &mut self,
        window_ack_size: u32,
    ) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_protocol_control_common_header(
                    4,
                    ProtocolControlMessageType::WindowAckSize,
                )?,
                chunk_message_body: RtmpChunkMessageBody::ProtocolControl(
                    ProtocolControlMessage::WindowAckSize(WindowAckSize {
                        size: window_ack_size,
                    }),
                ),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_set_peer_bandwidth(
        &mut self,
        ack_window_size: u32,
        limit_type: SetPeerBandWidthLimitType,
    ) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_protocol_control_common_header(
                    5,
                    ProtocolControlMessageType::SetPeerBandwidth,
                )?,
                chunk_message_body: RtmpChunkMessageBody::ProtocolControl(
                    ProtocolControlMessage::SetPeerBandwidth(SetPeerBandwidth {
                        size: ack_window_size,
                        limit_type,
                    }),
                ),
            },
            amf_formats::Version::Amf0,
        )
    }

    fn make_protocol_control_common_header(
        size: u32,
        message_type: ProtocolControlMessageType,
    ) -> ChunkMessageResult<ChunkMessageCommonHeader> {
        Ok(ChunkMessageCommonHeader {
            basic_header: ChunkBasicHeader::new(0, csid::PROTOCOL_CONTROL.into())?,
            timestamp: 0,
            message_length: size,
            message_type_id: message_type.into(),
            message_stream_id: PROTOCOL_CONTROL_MESSAGE_STREAM_ID.into(),
            extended_timestamp_enabled: false,
        })
    }

    pub fn write_stream_begin(&mut self, stream_id: u32) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_user_control_common_header(6)?,
                chunk_message_body: RtmpChunkMessageBody::UserControl(
                    UserControlEvent::StreamBegin { stream_id },
                ),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_stream_eof(&mut self, stream_id: u32) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_user_control_common_header(6)?,
                chunk_message_body: RtmpChunkMessageBody::UserControl(
                    UserControlEvent::StreamEOF { stream_id },
                ),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_stream_dry(&mut self, stream_id: u32) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_user_control_common_header(6)?,
                chunk_message_body: RtmpChunkMessageBody::UserControl(
                    UserControlEvent::StreamDry { stream_id },
                ),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_set_buffer_length(
        &mut self,
        stream_id: u32,
        buffer_length: u32,
    ) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_user_control_common_header(10)?,
                chunk_message_body: RtmpChunkMessageBody::UserControl(
                    UserControlEvent::SetBufferLength {
                        stream_id,
                        buffer_length,
                    },
                ),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_stream_ids_recorded(&mut self, stream_id: u32) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_user_control_common_header(6)?,
                chunk_message_body: RtmpChunkMessageBody::UserControl(
                    UserControlEvent::StreamIdsRecorded { stream_id },
                ),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_ping_request(&mut self, timestamp: u32) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_user_control_common_header(6)?,
                chunk_message_body: RtmpChunkMessageBody::UserControl(
                    UserControlEvent::PingRequest { timestamp },
                ),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_ping_response(&mut self, timestamp: u32) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_user_control_common_header(6)?,
                chunk_message_body: RtmpChunkMessageBody::UserControl(
                    UserControlEvent::PingResponse { timestamp },
                ),
            },
            amf_formats::Version::Amf0,
        )
    }

    fn make_user_control_common_header(size: u32) -> ChunkMessageResult<ChunkMessageCommonHeader> {
        Ok(ChunkMessageCommonHeader {
            basic_header: ChunkBasicHeader::new(0, csid::USER_CONTROL.into())?,
            timestamp: 0,
            message_length: size,
            message_type_id: USER_CONTROL_MESSAGE_TYPE,
            message_stream_id: USER_CONTROL_MESSAGE_STREAM_ID.into(),
            extended_timestamp_enabled: false,
        })
    }

    pub fn write_connect_request(
        &mut self,
        message: ConnectCommandRequest,
    ) -> ChunkMessageResult<()> {
        let version = message.command_object.object_encoding;
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::Connect(message)),
                )),
            },
            version,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn write_connect_response(
        &mut self,
        success: bool,
        transaction_id: f64,
        fmsver: &str,
        capabilities: f64,
        code: &str,
        level: &str,
        description: &str,
        encoding: amf_formats::Version,
    ) -> ChunkMessageResult<()> {
        let mut properties = HashMap::new();
        properties.insert("fmsVer".into(), amf_formats::string(fmsver, encoding));
        properties.insert(
            "capabilities".into(),
            amf_formats::number(capabilities, encoding),
        );

        let mut information = HashMap::new();
        information.insert("level".into(), amf_formats::string(level, encoding));
        information.insert("code".into(), amf_formats::string(code, encoding));
        information.insert(
            "description".into(),
            amf_formats::string(description, encoding),
        );
        information.insert(
            "objectEncoding".into(),
            amf_formats::number(encoding as u8, encoding),
        );
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::S2Command(RtmpS2CCommands::Connect(
                        ConnectCommandResponse {
                            success,
                            transaction_id: transaction_id as u8,
                            properties: Some(properties),
                            information: Some(Either::Right(information)),
                        },
                    )),
                )),
            },
            encoding,
        )
    }

    pub fn write_call_request(&mut self, message: CallCommandRequest) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::Call(message)),
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_call_response(
        &mut self,
        success: bool,
        transaction_id: f64,
        command_object: Option<HashMap<String, amf_formats::Value>>,
        response: Option<HashMap<String, amf_formats::Value>>,
    ) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::S2Command(RtmpS2CCommands::Call(CallCommandResponse {
                        command_name: if success {
                            s2c_command_names::RESULT.to_string()
                        } else {
                            s2c_command_names::ERROR.to_string()
                        },
                        transaction_id,
                        command_object,
                        response,
                    })),
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_create_stream_request(
        &mut self,
        message: CreateStreamCommandRequest,
    ) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::CreateStream(message)),
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_create_stream_response(
        &mut self,
        success: bool,
        transaction_id: f64,
        command_object: Option<HashMap<String, amf_formats::Value>>,
        stream_id: f64,
    ) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::S2Command(RtmpS2CCommands::CreateStream(
                        CreateStreamCommandResponse {
                            success,
                            transaction_id,
                            command_object,
                            stream_id,
                        },
                    )),
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_play_request(&mut self, message: PlayCommand) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::Play(message)),
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_play2_request(&mut self, message: Play2Command) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::Play2(message)),
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_delete_stream_request(
        &mut self,
        message: DeleteStreamCommand,
    ) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::DeleteStream(message)),
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_receive_audio_request(
        &mut self,
        message: ReceiveAudioCommand,
    ) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::ReceiveAudio(message)),
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_receive_video_request(
        &mut self,
        message: ReceiveVideoCommand,
    ) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::ReceiveVideo(message)),
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_publish_request(&mut self, message: PublishCommand) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::Publish(message)),
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_seek_request(&mut self, message: SeekCommand) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::Seek(message)),
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_pause_request(&mut self, message: PauseCommand) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::Pause(message)),
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_on_status_response(
        &mut self,
        level: &str,
        code: &str,
        description: &str,
        encoding: amf_formats::Version,
        additional: Option<HashMap<String, amf_formats::Value>>,
    ) -> ChunkMessageResult<()> {
        let mut info_object = HashMap::new();
        info_object.insert("level".into(), amf_formats::string(level, encoding));
        info_object.insert("code".into(), amf_formats::string(code, encoding));
        info_object.insert(
            "description".into(),
            amf_formats::string(description, encoding),
        );
        if let Some(additional) = additional {
            info_object.extend(additional);
        }
        self.write(
            ChunkMessage {
                header: Self::make_command_common_header()?,
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::S2Command(RtmpS2CCommands::OnStatus(OnStatusCommand {
                        command_name: ON_STATUS.into(),
                        transaction_id: 0,
                        info_object,
                    })),
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    fn make_command_common_header() -> ChunkMessageResult<ChunkMessageCommonHeader> {
        Ok(ChunkMessageCommonHeader {
            basic_header: ChunkBasicHeader::new(0, csid::NET_CONNECTION_COMMAND.into())?,
            timestamp: 0,
            message_length: 0, //NOTE - length will be justified later
            message_type_id: RtmpMessageType::AMF0Command.into(),
            message_stream_id: 0,
            extended_timestamp_enabled: false,
        })
    }

    pub fn write_meta(&mut self, meta: Bytes, timestamp: u32) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: ChunkMessageCommonHeader {
                    basic_header: ChunkBasicHeader::new(0, csid::NET_CONNECTION_COMMAND2.into())?,
                    timestamp,
                    message_length: 0,
                    message_type_id: RtmpMessageType::AMF0Data.into(),
                    message_stream_id: 0,
                    extended_timestamp_enabled: timestamp >= MAX_TIMESTAMP,
                },
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::MetaData { payload: meta },
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_audio(&mut self, message: Bytes, timestamp: u32) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: ChunkMessageCommonHeader {
                    basic_header: ChunkBasicHeader::new(0, csid::AUDIO.into())?,
                    timestamp,
                    message_length: 0,
                    message_type_id: RtmpMessageType::Audio.into(),
                    message_stream_id: 0,
                    extended_timestamp_enabled: timestamp >= MAX_TIMESTAMP,
                },
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::Audio { payload: message },
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_video(&mut self, message: Bytes, timestamp: u32) -> ChunkMessageResult<()> {
        self.write_video_on_stream(0, message, timestamp)
    }

    pub fn write_meta_on_stream(
        &mut self,
        message_stream_id: u32,
        meta: Bytes,
        timestamp: u32,
    ) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: ChunkMessageCommonHeader {
                    basic_header: ChunkBasicHeader::new(0, csid::NET_CONNECTION_COMMAND2.into())?,
                    timestamp,
                    message_length: 0,
                    message_type_id: RtmpMessageType::AMF0Data.into(),
                    message_stream_id,
                    extended_timestamp_enabled: timestamp >= MAX_TIMESTAMP,
                },
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::MetaData { payload: meta },
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_audio_on_stream(
        &mut self,
        message_stream_id: u32,
        message: Bytes,
        timestamp: u32,
    ) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: ChunkMessageCommonHeader {
                    basic_header: ChunkBasicHeader::new(0, csid::AUDIO.into())?,
                    timestamp,
                    message_length: 0,
                    message_type_id: RtmpMessageType::Audio.into(),
                    message_stream_id,
                    extended_timestamp_enabled: timestamp >= MAX_TIMESTAMP,
                },
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::Audio { payload: message },
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_video_on_stream(
        &mut self,
        message_stream_id: u32,
        message: Bytes,
        timestamp: u32,
    ) -> ChunkMessageResult<()> {
        self.write(
            ChunkMessage {
                header: ChunkMessageCommonHeader {
                    basic_header: ChunkBasicHeader::new(0, csid::VIDEO.into())?,
                    timestamp,
                    message_length: 0,
                    message_type_id: RtmpMessageType::Video.into(),
                    message_stream_id,
                    extended_timestamp_enabled: timestamp >= MAX_TIMESTAMP,
                },
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::Video { payload: message },
                )),
            },
            amf_formats::Version::Amf0,
        )
    }

    fn write_first_header(
        &mut self,
        basic: &mut ChunkBasicHeader,
        message: &ChunkMessageCommonHeader,
    ) -> ChunkMessageResult<Option<u32>> {
        let csid = basic.chunk_stream_id;
        let previous = self.context.get(&csid).filter(|ctx| {
            ctx.message_stream_id == message.message_stream_id && message.timestamp >= ctx.timestamp
        });

        // A new stream or a timestamp rollback requires an absolute header.
        let delta = previous.map_or(0, |ctx| message.timestamp - ctx.timestamp);
        basic.fmt = match previous {
            None => 0,
            Some(ctx)
                if ctx.message_type_id != message.message_type_id
                    || ctx.message_length != message.message_length =>
            {
                1
            }
            Some(ctx) if ctx.timestamp_delta != delta => 2,
            Some(_) => 3,
        };
        let field = if basic.fmt == 0 {
            message.timestamp
        } else {
            delta
        };
        let extended = if basic.fmt == 3 {
            previous.and_then(|ctx| ctx.extended_timestamp)
        } else {
            (field >= MAX_TIMESTAMP).then_some(field)
        };
        self.write_basic_header(basic);
        let mut writer = ByteWriter::new(&mut self.inner);
        if basic.fmt < 3 {
            writer.write_u24_be(field.min(MAX_TIMESTAMP))?;
        }
        if basic.fmt < 2 {
            writer.write_u24_be(message.message_length)?;
            writer.write_u8(message.message_type_id);
        }
        if basic.fmt == 0 {
            writer.write_u32_le(message.message_stream_id);
        }

        self.context.insert(
            csid,
            WriteContext {
                timestamp: message.timestamp,
                timestamp_delta: delta,
                extended_timestamp: extended,
                message_length: message.message_length,
                message_stream_id: message.message_stream_id,
                message_type_id: message.message_type_id,
            },
        );
        Ok(extended)
    }

    fn write_basic_header(&mut self, header: &ChunkBasicHeader) {
        self.inner.reserve(20);
        let mut w = ByteWriter::new(&mut self.inner);
        match header.header_type {
            ChunkBasicHeaderType::Type1 => {
                let first_byte = (header.fmt << 6) + header.chunk_stream_id as u8;
                w.write_u8(first_byte);
            }
            ChunkBasicHeaderType::Type2 => {
                let first_byte = header.fmt << 6;
                w.write_u8(first_byte);
                w.write_u8((header.chunk_stream_id - 64) as u8);
            }
            ChunkBasicHeaderType::Type3 => {
                let first_byte = (header.fmt << 6) | 1;
                w.write_u8(first_byte);
                w.write_u16_le((header.chunk_stream_id - 64) as u16);
            }
        }
    }
}

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::bytes::Bytes;

    use super::*;
    use crate::chunk::{errors::ChunkMessageError, reader::Reader};

    #[test]
    fn writer_header_compression_and_non_monotonic_rollback_roundtrip() {
        let mut writer = Writer::new();
        let mut reader = Reader::new();
        writer.write_set_chunk_size(64).unwrap();

        // 1. Type 0 initial video (100 bytes @ ts=50)
        writer
            .write_video(Bytes::from(vec![0x11; 100]), 50)
            .unwrap();
        // 1b. Same length & doubled timestamp (100 bytes @ ts=100) MUST emit Type 2 (not Type 3!)
        writer
            .write_video(Bytes::from(vec![0x12; 100]), 100)
            .unwrap();
        // 2. Type 1 different length (40 bytes @ ts=133)
        writer
            .write_video(Bytes::from(vec![0x22; 40]), 133)
            .unwrap();
        // 3. Type 2 same length, new delta (40 bytes @ ts=167, delta=34)
        writer
            .write_video(Bytes::from(vec![0x33; 40]), 167)
            .unwrap();
        // 4. Type 3 same length & same delta (40 bytes @ ts=201, delta=34)
        writer
            .write_video(Bytes::from(vec![0x44; 40]), 201)
            .unwrap();
        // 5. Non-monotonic rollback (ts=50 < 201) MUST emit Type 0 without panicking!
        writer.write_video(Bytes::from(vec![0x55; 20]), 50).unwrap();

        let total_written = writer.get_bytes_written();
        let mut wire = writer.take_bytes();
        assert_eq!(wire.len() as u64, total_written);

        let mut decoded_ts = Vec::new();
        loop {
            match reader.read(&mut wire, false) {
                Ok(Some(msg)) => match msg.chunk_message_body {
                    RtmpChunkMessageBody::ProtocolControl(
                        ProtocolControlMessage::SetChunkSize(s),
                    ) => {
                        reader.set_chunk_size(s.chunk_size as usize);
                    }
                    RtmpChunkMessageBody::RtmpUserMessage(_) => {
                        decoded_ts.push(msg.header.timestamp);
                    }
                    _ => {}
                },
                Ok(None) => break,
                Err(ChunkMessageError::IncompleteChunk) => {}
                Err(e) => panic!("unexpected decode error: {e:?}"),
            }
        }
        assert!(wire.is_empty());
        assert_eq!(decoded_ts, vec![50, 100, 133, 167, 201, 50]);
    }

    #[test]
    fn continuations_use_the_timestamp_field_of_their_message_header() {
        let mut writer = Writer::new();
        let mut reader = Reader::new();
        writer.write_set_chunk_size(4).unwrap();
        let mut wire = writer.take_bytes();
        assert!(reader.read(&mut wire, false).unwrap().is_some());
        reader.set_chunk_size(4);

        // Absolute, repeated absolute, short delta above the 24-bit limit, long delta.
        for (index, ts) in [
            MAX_TIMESTAMP,
            MAX_TIMESTAMP,
            MAX_TIMESTAMP + 33,
            2 * MAX_TIMESTAMP + 33,
        ]
        .into_iter()
        .enumerate()
        {
            let payload = Bytes::from(vec![index as u8; 9]);
            writer
                .write_video_on_stream(7, payload.clone(), ts)
                .unwrap();
            let mut wire = writer.take_bytes();
            let mut captured = BytesMut::new();
            let mut count = 0;
            loop {
                let step = reader
                    .read_s2c_step(&mut wire, &HashMap::new(), true)
                    .unwrap()
                    .unwrap();
                let chunk = step.raw_chunk.unwrap();
                assert_eq!(chunk.timestamp, ts);
                assert_eq!(chunk.msid, 7);
                if count > 0 {
                    assert_eq!(chunk.fmt, 3);
                    if index == 2 {
                        assert_eq!(chunk.raw_header.len(), 1);
                    } else {
                        assert_eq!(&chunk.raw_header[1..], &MAX_TIMESTAMP.to_be_bytes());
                    }
                }
                count += 1;
                captured.extend_from_slice(&chunk.raw_chunk_data);
                if let Some((message, raw)) = step.completed {
                    assert_eq!(message.header.timestamp, ts);
                    assert_eq!(raw.as_ref(), Some(&payload));
                    break;
                }
            }
            assert_eq!(count, 3);
            assert_eq!(captured.freeze(), payload);
            assert!(wire.is_empty());
        }
    }

    #[test]
    fn chunk_size_changes_take_effect_after_the_control_message() {
        let mut writer = Writer::new();
        let mut reader = Reader::new();
        for size in [1, 8] {
            writer.write_set_chunk_size(size).unwrap();
            let mut wire = writer.take_bytes();
            loop {
                match reader.read(&mut wire, false) {
                    Err(ChunkMessageError::IncompleteChunk) => continue,
                    Ok(Some(msg)) => {
                        assert!(
                            matches!(msg.chunk_message_body, RtmpChunkMessageBody::ProtocolControl(ProtocolControlMessage::SetChunkSize(value)) if value.chunk_size == size)
                        );
                        reader.set_chunk_size(size as usize);
                        break;
                    }
                    result => panic!("unexpected chunk size result {result:?}"),
                }
            }
            assert!(wire.is_empty());
        }
    }

    #[test]
    fn observed_wire_matches_reader_at_chunk_stream_id_boundaries() {
        for csid in [2, 63, 64, 319, 320, 321, 65599] {
            let mut writer = Writer::new();
            let mut captured = BytesMut::new();
            let message = ChunkMessage {
                header: ChunkMessageCommonHeader {
                    basic_header: ChunkBasicHeader::new(0, csid).unwrap(),
                    timestamp: 42,
                    message_length: 0,
                    message_type_id: RtmpMessageType::Video.into(),
                    message_stream_id: 1,
                    extended_timestamp_enabled: false,
                },
                chunk_message_body: RtmpChunkMessageBody::RtmpUserMessage(Box::new(
                    RtmpUserMessageBody::Video {
                        payload: Bytes::from(vec![0x18; 130]),
                    },
                )),
            };
            writer
                .write_observed(
                    message,
                    amf_formats::Version::Amf0,
                    Some(|chunk: RawOutboundChunk| {
                        assert_eq!(chunk.csid, csid);
                        captured.extend_from_slice(&chunk.raw_header);
                        captured.extend_from_slice(&chunk.raw_chunk_data);
                    }),
                )
                .unwrap();
            assert_eq!(captured, writer.take_bytes());
            let mut reader = Reader::new();
            assert!(matches!(
                reader.read(&mut captured, false),
                Err(ChunkMessageError::IncompleteChunk)
            ));
            let decoded = reader.read(&mut captured, false).unwrap().unwrap();
            assert_eq!(decoded.header.basic_header.chunk_stream_id(), csid);
            assert_eq!(decoded.header.message_length, 130);
            assert!(captured.is_empty());
        }
    }
}
