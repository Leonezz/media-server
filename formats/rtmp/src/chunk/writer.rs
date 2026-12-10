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
    ChunkBasicHeader, ChunkBasicHeaderType, ChunkMessage, ChunkMessageCommonHeader,
    ChunkMessageHeader, Csid, RtmpChunkMessageBody,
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
    extended_timestamp_enabled: bool,
    message_length: u32,
    message_stream_id: u32,
    message_type_id: u8,
    previous_message_header: Option<ChunkMessageHeader>,
}

type ChunkMessageWriteContext = HashMap<Csid, WriteContext>;

#[derive(Debug)]
pub struct Writer {
    inner: BytesMut,
    context: ChunkMessageWriteContext,
    chunk_size: Option<u32>,
    bytes_written: u64,
}

impl Writer {
    pub fn new() -> Self {
        Self {
            inner: BytesMut::with_capacity(4096),
            context: ChunkMessageWriteContext::new(),
            chunk_size: Some(128),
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

        value.header.message_length = bytes.len() as u32;
        let msid = value.header.message_stream_id;
        let msg_type_id = value.header.message_type_id;
        let ts = value.header.timestamp;
        let (basic_header, message_header) = self.justify_message_type(&value.header);
        let csid = basic_header.chunk_stream_id;

        match self.chunk_size {
            None => {
                let hdr_start = self.inner.len();
                self.write_basic_header(&basic_header)?;
                self.write_message_header(&message_header, csid)?;
                let hdr_end = self.inner.len();
                if let Some(ref mut cb) = observer {
                    cb(RawOutboundChunk {
                        csid,
                        msid,
                        msg_type_id,
                        timestamp: ts,
                        fmt: basic_header.fmt,
                        raw_header: Bytes::copy_from_slice(&self.inner[hdr_start..hdr_end]),
                        raw_chunk_data: bytes.clone(),
                    });
                }

                self.inner.extend_from_slice(&bytes);

                self.bytes_written += (bytes.len() + (hdr_end - hdr_start)) as u64;
            }
            Some(len) => {
                let chunk_len = (len as usize).max(1);
                let first_len = min(bytes.len(), chunk_len);
                let hdr_start = self.inner.len();
                self.write_basic_header(&basic_header)?;
                self.write_message_header(&message_header, csid)?;
                let hdr_end = self.inner.len();
                let first_slice = bytes.slice(..first_len);
                if let Some(ref mut cb) = observer {
                    cb(RawOutboundChunk {
                        csid,
                        msid,
                        msg_type_id,
                        timestamp: ts,
                        fmt: basic_header.fmt,
                        raw_header: Bytes::copy_from_slice(&self.inner[hdr_start..hdr_end]),
                        raw_chunk_data: first_slice,
                    });
                }

                self.inner.extend_from_slice(&bytes[..first_len]);

                self.bytes_written += (first_len + (hdr_end - hdr_start)) as u64;

                let mut offset = first_len;
                while offset < bytes.len() {
                    let end = min(offset + chunk_len, bytes.len());
                    let cont_hdr = ChunkBasicHeader {
                        fmt: 3,
                        header_type: basic_header.header_type.clone(),
                        chunk_stream_id: csid,
                    };
                    let cont_hdr_start = self.inner.len();
                    self.write_basic_header(&cont_hdr)?;
                    if ts >= MAX_TIMESTAMP {
                        ByteWriter::new(&mut self.inner).write_u32_be(ts);
                    }
                    let cont_hdr_end = self.inner.len();
                    if let Some(ref mut cb) = observer {
                        cb(RawOutboundChunk {
                            csid,
                            msid,
                            msg_type_id,
                            timestamp: ts,
                            fmt: 3,
                            raw_header: Bytes::copy_from_slice(
                                &self.inner[cont_hdr_start..cont_hdr_end],
                            ),
                            raw_chunk_data: bytes.slice(offset..end),
                        });
                    }
                    self.inner.extend_from_slice(&bytes[offset..end]);
                    self.bytes_written += ((end - offset) + (cont_hdr_end - cont_hdr_start)) as u64;
                    offset = end;
                }
            }
        }
        Ok(bytes)
    }

    pub fn write_set_chunk_size(&mut self, chunk_size: u32) -> ChunkMessageResult<()> {
        self.chunk_size = Some(chunk_size);

        self.write(
            ChunkMessage {
                header: Self::make_protocol_control_common_header(
                    4,
                    ProtocolControlMessageType::SetChunkSize,
                )?,
                chunk_message_body: RtmpChunkMessageBody::ProtocolControl(
                    ProtocolControlMessage::SetChunkSize(SetChunkSize {
                        chunk_size: chunk_size & 0x7FFF_FFFF,
                    }),
                ),
            },
            amf_formats::Version::Amf0,
        )?;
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

    fn justify_message_type(
        &mut self,
        value: &ChunkMessageCommonHeader,
    ) -> (ChunkBasicHeader, ChunkMessageHeader) {
        let basic_header = value.basic_header.clone();

        // no context at all, this must be the first message of this chunk stream
        if !self.context.contains_key(&basic_header.chunk_stream_id) {
            return (
                basic_header,
                ChunkMessageHeader::Type0(super::ChunkMessageHeaderType0 {
                    timestamp: value.timestamp,
                    message_length: value.message_length,
                    message_type_id: value.message_type_id,
                    message_stream_id: value.message_stream_id,
                }),
            );
        }

        let Some(ctx) = self.context.get_mut(&basic_header.chunk_stream_id) else {
            return (
                basic_header,
                ChunkMessageHeader::Type0(super::ChunkMessageHeaderType0 {
                    timestamp: value.timestamp,
                    message_length: value.message_length,
                    message_type_id: value.message_type_id,
                    message_stream_id: value.message_stream_id,
                }),
            );
        };

        let Some(previous_message_header) = ctx.previous_message_header.as_ref() else {
            return (
                basic_header,
                ChunkMessageHeader::Type0(super::ChunkMessageHeaderType0 {
                    timestamp: value.timestamp,
                    message_length: value.message_length,
                    message_type_id: value.message_type_id,
                    message_stream_id: value.message_stream_id,
                }),
            );
        };

        // Non-monotonic timestamp rollback MUST emit an absolute Type 0 header rather than underflowing delta!
        if value.timestamp < ctx.timestamp || ctx.message_stream_id != value.message_stream_id {
            return (
                basic_header,
                ChunkMessageHeader::Type0(super::ChunkMessageHeaderType0 {
                    timestamp: value.timestamp,
                    message_length: value.message_length,
                    message_type_id: value.message_type_id,
                    message_stream_id: value.message_stream_id,
                }),
            );
        }

        let delta = value.timestamp - ctx.timestamp;

        if let ChunkMessageHeader::Type0(_) = previous_message_header
            && ctx.message_length == value.message_length
            && ctx.message_type_id == value.message_type_id
            && delta == 0
        {
            ctx.timestamp_delta = 0;
            return (
                ChunkBasicHeader {
                    fmt: 3,
                    ..basic_header
                },
                ChunkMessageHeader::Type3(super::ChunkMessageHeaderType3 {}),
            );
        }

        if ctx.message_length == value.message_length
            && ctx.message_type_id == value.message_type_id
            && !matches!(previous_message_header, ChunkMessageHeader::Type0(_))
            && ctx.timestamp_delta == delta
        {
            (
                ChunkBasicHeader {
                    fmt: 3,
                    ..basic_header
                },
                ChunkMessageHeader::Type3(super::ChunkMessageHeaderType3 {}),
            )
        } else if ctx.message_length == value.message_length
            && ctx.message_type_id == value.message_type_id
        {
            (
                ChunkBasicHeader {
                    fmt: 2,
                    ..basic_header
                },
                ChunkMessageHeader::Type2(super::ChunkMessageHeaderType2 {
                    timestamp_delta: delta,
                }),
            )
        } else {
            (
                ChunkBasicHeader {
                    fmt: 1,
                    ..basic_header
                },
                ChunkMessageHeader::Type1(super::ChunkMessageHeaderType1 {
                    timestamp_delta: delta,
                    message_length: value.message_length,
                    message_type_id: value.message_type_id,
                }),
            )
        }
    }

    fn write_basic_header(&mut self, header: &ChunkBasicHeader) -> ChunkMessageResult<()> {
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
                let first_byte = (header.fmt << 6) | 0b0011_1111;
                w.write_u8(first_byte);
                w.write_u16_be((header.chunk_stream_id - 64) as u16);
            }
        }
        Ok(())
    }

    fn write_message_header(
        &mut self,
        header: &ChunkMessageHeader,
        csid: Csid,
    ) -> ChunkMessageResult<()> {
        self.inner.reserve(20);
        match header {
            ChunkMessageHeader::Type0(header) => {
                let extended_timestamp_enabled = header.timestamp >= MAX_TIMESTAMP;
                let timestamp_field = header.timestamp.min(MAX_TIMESTAMP);
                {
                    let mut w = ByteWriter::new(&mut self.inner);
                    w.write_u24_be(timestamp_field)?;
                    w.write_u24_be(header.message_length)?;
                    w.write_u8(header.message_type_id);
                    w.write_u32_le(header.message_stream_id);
                    if extended_timestamp_enabled {
                        w.write_u32_be(header.timestamp);
                    }
                }

                let ctx = self.context.entry(csid).or_default();
                ctx.extended_timestamp_enabled = extended_timestamp_enabled;
                ctx.timestamp = header.timestamp;
                ctx.message_length = header.message_length;
                ctx.message_stream_id = header.message_stream_id;
                ctx.message_type_id = header.message_type_id;
                ctx.timestamp_delta = 0;
                ctx.previous_message_header = Some(ChunkMessageHeader::Type0(header.clone()));
            }
            ChunkMessageHeader::Type1(header) => {
                if !self.context.contains_key(&csid) {
                    return Err(super::errors::ChunkMessageError::InvalidMessageHead(
                        format!(
                            "invalid message header, got a type 1 header: {:?} while no context found for csid: {}",
                            header, csid
                        ),
                    ));
                }

                let extended_timestamp_enabled = header.timestamp_delta >= MAX_TIMESTAMP;
                let timestamp_delta_field = header.timestamp_delta.min(MAX_TIMESTAMP);
                {
                    let mut w = ByteWriter::new(&mut self.inner);
                    w.write_u24_be(timestamp_delta_field)?;
                    w.write_u24_be(header.message_length)?;
                    w.write_u8(header.message_type_id);
                    if extended_timestamp_enabled {
                        w.write_u32_be(header.timestamp_delta);
                    }
                }

                let ctx = self.context.get_mut(&csid).expect("checked contains_key");
                ctx.extended_timestamp_enabled = extended_timestamp_enabled;
                ctx.timestamp_delta = header.timestamp_delta;
                ctx.timestamp = ctx.timestamp.wrapping_add(header.timestamp_delta);
                ctx.message_length = header.message_length;
                ctx.message_type_id = header.message_type_id;
                ctx.previous_message_header = Some(ChunkMessageHeader::Type1(header.clone()));
            }
            ChunkMessageHeader::Type2(header) => {
                if !self.context.contains_key(&csid) {
                    return Err(super::errors::ChunkMessageError::InvalidMessageHead(
                        format!(
                            "invalid message header, got a type 2 header: {:?} while no context found for csid: {}",
                            header, csid
                        ),
                    ));
                }

                let extended_timestamp_enabled = header.timestamp_delta >= MAX_TIMESTAMP;
                let timestamp_delta_field = header.timestamp_delta.min(MAX_TIMESTAMP);
                {
                    let mut w = ByteWriter::new(&mut self.inner);
                    w.write_u24_be(timestamp_delta_field)?;
                    if extended_timestamp_enabled {
                        w.write_u32_be(header.timestamp_delta);
                    }
                }

                let ctx = self.context.get_mut(&csid).expect("checked contains_key");
                ctx.extended_timestamp_enabled = extended_timestamp_enabled;
                ctx.timestamp_delta = header.timestamp_delta;
                ctx.timestamp = ctx.timestamp.wrapping_add(header.timestamp_delta);
                ctx.previous_message_header = Some(ChunkMessageHeader::Type2(header.clone()));
            }
            ChunkMessageHeader::Type3(header) => {
                if let Some(ctx) = self.context.get_mut(&csid) {
                    if ctx.extended_timestamp_enabled {
                        let ts_delta = ctx.timestamp_delta;
                        ByteWriter::new(&mut self.inner).write_u32_be(ts_delta);
                    }
                    ctx.timestamp = ctx.timestamp.wrapping_add(ctx.timestamp_delta);
                    ctx.previous_message_header = Some(ChunkMessageHeader::Type3(header.clone()));
                } else {
                    return Err(super::errors::ChunkMessageError::InvalidMessageHead(
                        format!(
                            "invalid message header, got a type 3 header: {:?} while no context found for csid: {}",
                            header, csid
                        ),
                    ));
                }
            }
        }
        Ok(())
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
}
