use std::backtrace::Backtrace;

use num::ToPrimitive;
use tokio_util::{bytes::Buf, either::Either};
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith, WireSchema,
};

#[derive(WireSchema)]
#[wire(name = "rtmp_command")]
struct RtmpCommandSchema;

use crate::{chunk::errors::ChunkMessageError, commands::consts::s2c_command_names};

use super::{
    CallCommandRequest, CallCommandResponse, ConnectCommandRequest, ConnectCommandRequestObject,
    ConnectCommandResponse, CreateStreamCommandRequest, CreateStreamCommandResponse,
    DeleteStreamCommand, OnStatusCommand, PauseCommand, Play2Command, PlayCommand, PublishCommand,
    ReceiveAudioCommand, ReceiveVideoCommand, RtmpC2SCommands, RtmpS2CCommands,
    RtmpS2CCommandsType, SeekCommand, consts::c2s_command_names,
};

impl WireInspectWith<amf_formats::Version> for RtmpC2SCommands {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let command_name = amf_formats::Value::read_string(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect string type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;

        match command_name.as_str() {
            c2s_command_names::CONNECT => Ok(RtmpC2SCommands::Connect(
                ConnectCommandRequest::decode_wire_with(reader, header)?,
            )),
            c2s_command_names::CLOSE => todo!(),
            c2s_command_names::CREATE_STREAM => Ok(RtmpC2SCommands::CreateStream(
                CreateStreamCommandRequest::decode_wire_with(reader, header)?,
            )),
            c2s_command_names::PLAY => Ok(RtmpC2SCommands::Play(PlayCommand::decode_wire_with(
                reader, header,
            )?)),
            c2s_command_names::PLAY2 => Ok(RtmpC2SCommands::Play2(Play2Command::decode_wire_with(
                reader, header,
            )?)),
            c2s_command_names::DELETE_STREAM => Ok(RtmpC2SCommands::DeleteStream(
                DeleteStreamCommand::decode_wire_with(reader, header)?,
            )),
            c2s_command_names::CLOSE_STREAM => todo!(),
            c2s_command_names::RECEIVE_AUDIO => Ok(RtmpC2SCommands::ReceiveAudio(
                ReceiveAudioCommand::decode_wire_with(reader, header)?,
            )),
            c2s_command_names::RECEIVE_VIDEO => Ok(RtmpC2SCommands::ReceiveVideo(
                ReceiveVideoCommand::decode_wire_with(reader, header)?,
            )),
            c2s_command_names::PUBLISH => Ok(RtmpC2SCommands::Publish(
                PublishCommand::decode_wire_with(reader, header)?,
            )),
            c2s_command_names::SEEK => Ok(RtmpC2SCommands::Seek(SeekCommand::decode_wire_with(
                reader, header,
            )?)),
            c2s_command_names::PAUSE => Ok(RtmpC2SCommands::Pause(PauseCommand::decode_wire_with(
                reader, header,
            )?)),
            procedure_name => Ok(RtmpC2SCommands::Call(CallCommandRequest::decode_wire_with(
                reader,
                (header, procedure_name.to_owned()),
            )?)),
        }
    }
}

impl WireDecodeWith<amf_formats::Version> for RtmpC2SCommands {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<amf_formats::Version> for ConnectCommandRequest {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = amf_formats::Value::read_number(reader, header)?
            .ok_or_else(|| ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            })?
            .to_u8()
            .expect("trasaction id overflow u8");
        if transaction_id != 1 {
            tracing::warn!(
                "connect transaction_id should be 1, got {} instead",
                transaction_id
            );
        }
        let command_object_map = amf_formats::Value::read_object(reader, header)?;
        if command_object_map.is_none() {
            return Err(ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect a key-value pair type".to_string(),
                backtrace: Backtrace::capture(),
            });
        }
        let command_object_map = command_object_map.expect("there must be some value");
        let command_object: ConnectCommandRequestObject = command_object_map.try_into()?;

        let optional_user_arguments =
            amf_formats::Value::read_object(reader, header).unwrap_or(None);
        Ok(ConnectCommandRequest {
            command_name: c2s_command_names::CONNECT.to_string(),
            transaction_id,
            command_object,
            optional_user_arguments,
        })
    }
}

impl WireDecodeWith<amf_formats::Version> for ConnectCommandRequest {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<amf_formats::Version> for CreateStreamCommandRequest {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = amf_formats::Value::read_number(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;

        let command_object = amf_formats::Value::read_object(reader, header).unwrap_or(None);
        Ok(CreateStreamCommandRequest {
            command_name: c2s_command_names::CREATE_STREAM.to_string(),
            transaction_id,
            command_object,
        })
    }
}

impl WireDecodeWith<amf_formats::Version> for CreateStreamCommandRequest {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<amf_formats::Version> for PlayCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = amf_formats::Value::read_number(reader, header)?
            .ok_or_else(|| ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            })?
            .to_u8()
            .expect("transaction id overflow u8");
        if transaction_id != 0 {
            tracing::warn!(
                "play transaction_id should be 0, got {} instead",
                transaction_id
            );
        }
        let _ = amf_formats::Value::read_null(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect a null type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        });
        let stream_name = amf_formats::Value::read_string(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect string type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        let start = amf_formats::Value::read_number(reader, header)?
            .ok_or_else(|| ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            })?
            .to_i64()
            .expect("overflow i64");
        let duration = amf_formats::Value::read_number(reader, header).unwrap_or(None);
        let reset = amf_formats::Value::read_bool(reader, header).unwrap_or(None);
        Ok(PlayCommand {
            _command_name: c2s_command_names::PLAY.to_string(),
            _transaction_id: transaction_id,
            stream_name,
            start,
            duration: duration.unwrap_or(-1.0).to_i64().unwrap(),
            reset: reset.unwrap_or(false),
        })
    }
}

impl WireDecodeWith<amf_formats::Version> for PlayCommand {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<amf_formats::Version> for Play2Command {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = amf_formats::Value::read_number(reader, header)?
            .ok_or_else(|| ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            })?
            .to_u8()
            .expect("transaction id overflow u8");
        if transaction_id != 0 {
            tracing::warn!(
                "play2 transaction_id should be 0, got {} instead",
                transaction_id
            );
        }
        amf_formats::Value::read_null(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect null type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;

        Ok(Play2Command {
            _command_name: c2s_command_names::PLAY2.to_string(),
            _transaction_id: transaction_id,
            parameters: amf_formats::Value::read_object(reader, header)
                .unwrap_or(None)
                .unwrap_or_default(),
        })
    }
}

impl WireDecodeWith<amf_formats::Version> for Play2Command {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<amf_formats::Version> for DeleteStreamCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = amf_formats::Value::read_number(reader, header)?
            .ok_or_else(|| ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            })?
            .to_u8()
            .expect("transaction id overflow u8");
        if transaction_id != 0 {
            tracing::warn!(
                "deleteStream transaction_id should be 0, got {} instead",
                transaction_id
            );
        }
        amf_formats::Value::read_null(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect null type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        let stream_id = amf_formats::Value::read_number(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        Ok(DeleteStreamCommand {
            _command_name: c2s_command_names::DELETE_STREAM.to_string(),
            _transaction_id: transaction_id,
            stream_id,
        })
    }
}

impl WireDecodeWith<amf_formats::Version> for DeleteStreamCommand {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<amf_formats::Version> for ReceiveAudioCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = amf_formats::Value::read_number(reader, header)?
            .ok_or_else(|| ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            })?
            .to_u8()
            .expect("transaction id overflow u8");

        if transaction_id != 0 {
            tracing::warn!(
                "receiveAudio transaction_id should be 0, got {} instead",
                transaction_id
            );
        }

        amf_formats::Value::read_null(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect null type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        let bool_flag = amf_formats::Value::read_bool(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect bool type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        Ok(ReceiveAudioCommand {
            _command_name: c2s_command_names::RECEIVE_AUDIO.to_string(),
            _transaction_id: transaction_id,
            bool_flag,
        })
    }
}

impl WireDecodeWith<amf_formats::Version> for ReceiveAudioCommand {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<amf_formats::Version> for ReceiveVideoCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = amf_formats::Value::read_number(reader, header)?
            .ok_or_else(|| ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            })?
            .to_u8()
            .expect("transaction id overflow u8");

        if transaction_id != 0 {
            tracing::warn!(
                "receiveVideo transaction_id should be 0, got {} instead",
                transaction_id
            );
        }

        amf_formats::Value::read_null(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect null type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        let bool_flag = amf_formats::Value::read_bool(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect bool type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        Ok(ReceiveVideoCommand {
            _command_name: c2s_command_names::RECEIVE_VIDEO.to_string(),
            _transaction_id: transaction_id,
            bool_flag,
        })
    }
}

impl WireDecodeWith<amf_formats::Version> for ReceiveVideoCommand {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<amf_formats::Version> for PublishCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = amf_formats::Value::read_number(reader, header)?
            .ok_or_else(|| ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            })?
            .to_u8()
            .expect("transaction id overflow u8");

        if transaction_id != 0 {
            tracing::warn!(
                "publish transaction_id should be 0, got {} instead",
                transaction_id
            );
        }

        amf_formats::Value::read_null(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect null type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        let publishing_name =
            amf_formats::Value::read_string(reader, header)?.ok_or_else(|| {
                ChunkMessageError::UnexpectedAmfType {
                    amf_type: "expect string type".to_owned(),
                    backtrace: Backtrace::capture(),
                }
            })?;
        let publishing_type =
            amf_formats::Value::read_string(reader, header)?.ok_or_else(|| {
                ChunkMessageError::UnexpectedAmfType {
                    amf_type: "expect string type".to_owned(),
                    backtrace: Backtrace::capture(),
                }
            })?;
        if publishing_type != "live" && publishing_type != "record" && publishing_type != "append" {
            return Err(ChunkMessageError::UnexpectedAmfType {
                amf_type: format!(
                    "expect publish type to be live, record or append, got {}",
                    publishing_type
                ),
                backtrace: Backtrace::capture(),
            });
        }

        Ok(PublishCommand {
            _command_name: c2s_command_names::PUBLISH.to_string(),
            _transaction_id: transaction_id,
            publishing_name,
            publishing_type,
        })
    }
}

impl WireDecodeWith<amf_formats::Version> for PublishCommand {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<amf_formats::Version> for SeekCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = amf_formats::Value::read_number(reader, header)?
            .ok_or_else(|| ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            })?
            .to_u8()
            .expect("transaction id overflow u8");
        if transaction_id != 0 {
            tracing::warn!(
                "seek transaction_id should be 0, got {} instead",
                transaction_id
            );
        }

        amf_formats::Value::read_null(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect null type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        let milliseconds = amf_formats::Value::read_number(reader, header)?
            .ok_or_else(|| ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            })?
            .to_u64()
            .expect("milliseconds overflow u64");
        Ok(SeekCommand {
            _command_name: c2s_command_names::SEEK.to_string(),
            _transaction_id: transaction_id,
            milliseconds,
        })
    }
}

impl WireDecodeWith<amf_formats::Version> for SeekCommand {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<amf_formats::Version> for PauseCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = amf_formats::Value::read_number(reader, header)?
            .ok_or_else(|| ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            })?
            .to_u8()
            .expect("transaction id overflow u8");
        if transaction_id != 0 {
            tracing::warn!(
                "pause transaction_id should be 0, got {} instead",
                transaction_id
            );
        }
        amf_formats::Value::read_null(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect null type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        let pause_flag = amf_formats::Value::read_bool(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect bool type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        let milliseconds = amf_formats::Value::read_number(reader, header)?
            .ok_or_else(|| ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            })?
            .to_u64()
            .expect("milliseconds overflow u64");
        Ok(PauseCommand {
            _command_name: c2s_command_names::PAUSE.to_string(),
            _transaction_id: transaction_id,
            pause_flag,
            milliseconds,
        })
    }
}

impl WireDecodeWith<amf_formats::Version> for PauseCommand {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<(amf_formats::Version, String)> for CallCommandRequest {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: (amf_formats::Version, String),
    ) -> Result<Self, Self::Error> {
        let transaction_id =
            amf_formats::Value::read_number(reader, header.0)?.ok_or_else(|| {
                ChunkMessageError::UnexpectedAmfType {
                    amf_type: "expect number type".to_owned(),
                    backtrace: Backtrace::capture(),
                }
            })?;
        let command_object = amf_formats::Value::read_object(reader, header.0)?;

        let optional_arguments = amf_formats::Value::decode_wire_with(reader, header.0).ok();
        Ok(CallCommandRequest {
            procedure_name: header.1,
            transaction_id,
            command_object,
            optional_arguments: optional_arguments.map(Either::Left),
        })
    }
}

impl WireDecodeWith<(amf_formats::Version, String)> for CallCommandRequest {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: (amf_formats::Version, String),
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl WireInspectWith<amf_formats::Version> for RtmpS2CCommands {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        version: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let mut peek_buf = [0u8; 2048];
        let peek_len = reader.peek_up_to(&mut peek_buf);
        let mut peek = ByteReader::from_slice(&peek_buf[..peek_len]);
        let cmd_name = amf_formats::Value::read_string(&mut peek, version)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect s2c command name string".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;

        if cmd_name == s2c_command_names::ON_STATUS {
            return OnStatusCommand::decode_wire_with(reader, version)
                .map(RtmpS2CCommands::OnStatus);
        }

        let tx_id = amf_formats::Value::read_number(&mut peek, version)?.unwrap_or(0.0);
        if (tx_id - 1.0).abs() < f64::EPSILON {
            let mut candidate = ByteReader::from_slice(&peek_buf[..peek_len]);
            if let Ok(resp) = ConnectCommandResponse::decode_with(&mut candidate, version)
                && resp.properties.is_some()
            {
                return ConnectCommandResponse::decode_wire_with(reader, version)
                    .map(RtmpS2CCommands::Connect);
            }
        }

        {
            let mut candidate = ByteReader::from_slice(&peek_buf[..peek_len]);
            if CreateStreamCommandResponse::decode_with(&mut candidate, version).is_ok() {
                return CreateStreamCommandResponse::decode_wire_with(reader, version)
                    .map(RtmpS2CCommands::CreateStream);
            }
        }

        CallCommandResponse::decode_wire_with(reader, version).map(RtmpS2CCommands::Call)
    }
}

impl WireDecodeWith<amf_formats::Version> for RtmpS2CCommands {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<(amf_formats::Version, RtmpS2CCommandsType)> for RtmpS2CCommands {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: (amf_formats::Version, RtmpS2CCommandsType),
    ) -> Result<Self, Self::Error> {
        match header.1 {
            RtmpS2CCommandsType::Connect => Ok(RtmpS2CCommands::Connect(
                ConnectCommandResponse::decode_wire_with(reader, header.0)?,
            )),
            RtmpS2CCommandsType::Call => Ok(RtmpS2CCommands::Call(
                CallCommandResponse::decode_wire_with(reader, header.0)?,
            )),
            RtmpS2CCommandsType::CreateStream => Ok(RtmpS2CCommands::CreateStream(
                CreateStreamCommandResponse::decode_wire_with(reader, header.0)?,
            )),
            RtmpS2CCommandsType::OnStatus => Ok(RtmpS2CCommands::OnStatus(
                OnStatusCommand::decode_wire_with(reader, header.0)?,
            )),
        }
    }
}

impl WireDecodeWith<(amf_formats::Version, RtmpS2CCommandsType)> for RtmpS2CCommands {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: (amf_formats::Version, RtmpS2CCommandsType),
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl WireInspectWith<amf_formats::Version> for ConnectCommandResponse {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let command_name = amf_formats::Value::read_string(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect string type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        if command_name != s2c_command_names::RESULT && command_name != s2c_command_names::ERROR {
            return Err(ChunkMessageError::UnexpectedCommandName(format!(
                "expect _result or _error, got: {}",
                command_name
            )));
        }

        let transaction_id = amf_formats::Value::read_number(reader, header)?
            .ok_or_else(|| ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            })?
            .to_u8()
            .expect("transaction id overflow u8");
        if transaction_id != 1 {
            tracing::warn!(
                "connect response transaction_id should be 1, got {} instead",
                transaction_id
            );
        }

        let properties = amf_formats::Value::read_object(reader, header).unwrap_or(None);
        let information = amf_formats::Value::decode_wire_with(reader, header).ok();

        Ok(ConnectCommandResponse {
            success: command_name == s2c_command_names::RESULT,
            transaction_id,
            properties,
            information: information.map(Either::Left),
        })
    }
}

impl WireDecodeWith<amf_formats::Version> for ConnectCommandResponse {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<amf_formats::Version> for CallCommandResponse {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let command_name = amf_formats::Value::read_string(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect string type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        let transaction_id = amf_formats::Value::read_number(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        let command_object = amf_formats::Value::read_object(reader, header).unwrap_or(None);
        let response = amf_formats::Value::read_object(reader, header).unwrap_or(None);
        Ok(CallCommandResponse {
            command_name,
            transaction_id,
            command_object,
            response,
        })
    }
}

impl WireDecodeWith<amf_formats::Version> for CallCommandResponse {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<amf_formats::Version> for CreateStreamCommandResponse {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let command_name = amf_formats::Value::read_string(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect string type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        if command_name != s2c_command_names::RESULT && command_name != s2c_command_names::ERROR {
            return Err(ChunkMessageError::UnexpectedCommandName(format!(
                "expect _result or _error, got: {}",
                command_name
            )));
        }

        let transaction_id = amf_formats::Value::read_number(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        let command_object = amf_formats::Value::read_object(reader, header)?;
        let stream_id = amf_formats::Value::read_number(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        Ok(CreateStreamCommandResponse {
            success: command_name == s2c_command_names::RESULT,
            transaction_id,
            command_object,
            stream_id,
        })
    }
}

impl WireDecodeWith<amf_formats::Version> for CreateStreamCommandResponse {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<amf_formats::Version> for OnStatusCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &RtmpCommandSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let command_name = amf_formats::Value::read_string(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect string type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;
        if command_name != s2c_command_names::ON_STATUS {
            return Err(ChunkMessageError::UnexpectedCommandName(format!(
                "expect onStatus, got: {}",
                command_name
            )));
        }

        let transaction_id = amf_formats::Value::read_number(reader, header)?
            .ok_or_else(|| ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect number type".to_owned(),
                backtrace: Backtrace::capture(),
            })?
            .to_u8()
            .expect("transaction id overflow u8");
        if transaction_id != 0 {
            tracing::warn!(
                "onStatus transaction_id should be 0, got {} instead",
                transaction_id
            );
        }

        amf_formats::Value::read_null(reader, header)?.ok_or_else(|| {
            ChunkMessageError::UnexpectedAmfType {
                amf_type: "expect null type".to_owned(),
                backtrace: Backtrace::capture(),
            }
        })?;

        let info_object = amf_formats::Value::read_object(reader, header)?;
        match &info_object {
            None => {
                return Err(ChunkMessageError::UnexpectedAmfType {
                    amf_type: "expect key-value pair type, got a null".to_string(),
                    backtrace: Backtrace::capture(),
                });
            }
            Some(map) => {
                let level = map.get("level");
                match level {
                    None => {
                        return Err(ChunkMessageError::UnexpectedAmfType {
                            amf_type: "expect a level field".to_string(),
                            backtrace: Backtrace::capture(),
                        });
                    }
                    Some(value) => match value.try_as_str() {
                        None => {
                            return Err(ChunkMessageError::UnexpectedAmfType {
                                amf_type: format!(
                                    "expect level field to be string, got a {:?}",
                                    value
                                ),
                                backtrace: Backtrace::capture(),
                            });
                        }
                        Some(str) => {
                            if str != "warning" && str != "status" && str != "error" {
                                return Err(ChunkMessageError::UnexpectedAmfType {
                                    amf_type: format!(
                                        "expect level field value to be warning, status or error. got: {}",
                                        str
                                    ),
                                    backtrace: Backtrace::capture(),
                                });
                            }
                        }
                    },
                };
                if map.get("code").is_none() {
                    return Err(ChunkMessageError::UnexpectedAmfType {
                        amf_type: "expect a code field".to_string(),
                        backtrace: Backtrace::capture(),
                    });
                };
                if map.get("description").is_none() {
                    return Err(ChunkMessageError::UnexpectedAmfType {
                        amf_type: "expect a description field".to_string(),
                        backtrace: Backtrace::capture(),
                    });
                }
            }
        }
        Ok(OnStatusCommand {
            command_name,
            transaction_id,
            info_object: info_object.expect("there must be some value"),
        })
    }
}

impl WireDecodeWith<amf_formats::Version> for OnStatusCommand {
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}
