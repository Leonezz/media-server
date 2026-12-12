use super::*;

impl WireInspectWith<Version> for RtmpC2SCommands {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let command_name =
            Value::read_string(reader, header)?.ok_or_else(|| unexpected("expect string type"))?;

        match command_name.as_str() {
            c2s_command_names::CONNECT => Ok(RtmpC2SCommands::Connect(
                ConnectCommandRequest::decode_wire_with(reader, header)?,
            )),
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
            // `close`, `closeStream`, `releaseStream`, `FCPublish`, `FCUnpublish`, and custom RPCs
            _ => Ok(RtmpC2SCommands::Call(CallCommandRequest::decode_wire_with(
                reader,
                (header, command_name),
            )?)),
        }
    }
}

impl WireInspectWith<Version> for ConnectCommandRequest {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = read_transaction_id(reader, header, "connect", 1)?;
        let command_object: ConnectCommandRequestObject = Value::read_object(reader, header)?
            .ok_or_else(|| unexpected("expect a key-value pair type"))?
            .try_into()?;

        let optional_user_arguments = optional_object(reader, header);
        Ok(ConnectCommandRequest {
            command_name: c2s_command_names::CONNECT.to_string(),
            transaction_id,
            command_object,
            optional_user_arguments,
        })
    }
}

impl WireInspectWith<Version> for CreateStreamCommandRequest {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = number(reader, header)?;

        let command_object = optional_object(reader, header);
        Ok(CreateStreamCommandRequest {
            command_name: c2s_command_names::CREATE_STREAM.to_string(),
            transaction_id,
            command_object,
        })
    }
}

impl WireInspectWith<Version> for PlayCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = read_transaction_id(reader, header, "play", 0)?;
        // Some players leave the command object undefined.
        Value::read_null(reader, header)?;
        let stream_name =
            Value::read_string(reader, header)?.ok_or_else(|| unexpected("expect string type"))?;
        let start = number(reader, header)?
            .to_i64()
            .ok_or_else(|| unexpected("overflow i64"))?;
        let duration = if reader.has_remaining() {
            Value::read_number(reader, header).unwrap_or(None)
        } else {
            None
        };
        let reset = if reader.has_remaining() {
            Value::read_bool(reader, header).unwrap_or(None)
        } else {
            None
        };
        Ok(PlayCommand {
            _command_name: c2s_command_names::PLAY.to_string(),
            _transaction_id: transaction_id,
            stream_name,
            start,
            duration: duration
                .unwrap_or(-1.0)
                .to_i64()
                .ok_or_else(|| unexpected("duration out of range"))?,
            reset: reset.unwrap_or(false),
        })
    }
}

impl WireInspectWith<Version> for Play2Command {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = read_stream_header(reader, header, "play2")?;

        let parameters = if reader.has_remaining() {
            Value::read_object(reader, header)
                .unwrap_or(None)
                .unwrap_or_default()
        } else {
            Default::default()
        };
        Ok(Play2Command {
            _command_name: c2s_command_names::PLAY2.to_string(),
            _transaction_id: transaction_id,
            parameters,
        })
    }
}

impl WireInspectWith<Version> for DeleteStreamCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = read_stream_header(reader, header, "deleteStream")?;
        let stream_id = number(reader, header)?;
        Ok(DeleteStreamCommand {
            _command_name: c2s_command_names::DELETE_STREAM.to_string(),
            _transaction_id: transaction_id,
            stream_id,
        })
    }
}

impl WireInspectWith<Version> for ReceiveAudioCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = read_stream_header(reader, header, "receiveAudio")?;
        let bool_flag =
            Value::read_bool(reader, header)?.ok_or_else(|| unexpected("expect bool type"))?;
        Ok(ReceiveAudioCommand {
            _command_name: c2s_command_names::RECEIVE_AUDIO.to_string(),
            _transaction_id: transaction_id,
            bool_flag,
        })
    }
}

impl WireInspectWith<Version> for ReceiveVideoCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = read_stream_header(reader, header, "receiveVideo")?;
        let bool_flag =
            Value::read_bool(reader, header)?.ok_or_else(|| unexpected("expect bool type"))?;
        Ok(ReceiveVideoCommand {
            _command_name: c2s_command_names::RECEIVE_VIDEO.to_string(),
            _transaction_id: transaction_id,
            bool_flag,
        })
    }
}

impl WireInspectWith<Version> for PublishCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = read_stream_header(reader, header, "publish")?;
        let publishing_name =
            Value::read_string(reader, header)?.ok_or_else(|| unexpected("expect string type"))?;
        let publishing_type =
            Value::read_string(reader, header)?.ok_or_else(|| unexpected("expect string type"))?;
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

impl WireInspectWith<Version> for SeekCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = read_stream_header(reader, header, "seek")?;
        let milliseconds = number(reader, header)?
            .to_u64()
            .ok_or_else(|| unexpected("milliseconds overflow u64"))?;
        Ok(SeekCommand {
            _command_name: c2s_command_names::SEEK.to_string(),
            _transaction_id: transaction_id,
            milliseconds,
        })
    }
}

impl WireInspectWith<Version> for PauseCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let transaction_id = read_stream_header(reader, header, "pause")?;
        let pause_flag =
            Value::read_bool(reader, header)?.ok_or_else(|| unexpected("expect bool type"))?;
        let milliseconds = number(reader, header)?
            .to_u64()
            .ok_or_else(|| unexpected("milliseconds overflow u64"))?;
        Ok(PauseCommand {
            _command_name: c2s_command_names::PAUSE.to_string(),
            _transaction_id: transaction_id,
            pause_flag,
            milliseconds,
        })
    }
}

impl WireInspectWith<(Version, String)> for CallCommandRequest {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: (Version, String),
    ) -> Result<Self, Self::Error> {
        let transaction_id = number(reader, header.0)?;
        let command_object = Value::read_object(reader, header.0).unwrap_or(None);

        let optional_arguments = optional_value(reader, header.0);
        Ok(CallCommandRequest {
            procedure_name: header.1,
            transaction_id,
            command_object,
            optional_arguments: optional_arguments.map(Either::Left),
        })
    }
}
