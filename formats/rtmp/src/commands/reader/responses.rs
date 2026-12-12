use super::*;

impl RtmpS2CCommands {
    /// Decode a Server-to-Client AMF command message using the client's pending
    /// `transaction_id -> RtmpS2CCommandsType` map to disambiguate `_result` and `_error` replies.
    pub fn decode_with_tx_context<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        version: Version,
        pending_txs: &HashMap<u64, RtmpS2CCommandsType>,
    ) -> Result<Self, ChunkMessageError> {
        let mut peek = reader.clone();
        let cmd_name = Value::read_string(&mut peek, version)?
            .ok_or_else(|| unexpected("expect s2c command name string"))?;

        if cmd_name == s2c_command_names::ON_STATUS {
            return OnStatusCommand::decode_with(reader, version).map(RtmpS2CCommands::OnStatus);
        }

        if (cmd_name == s2c_command_names::RESULT || cmd_name == s2c_command_names::ERROR)
            && let Ok(Some(tx_f64)) = Value::read_number(&mut peek, version)
            && tx_f64 >= 0.0
            && let Some(&expected_kind) = pending_txs.get(&(tx_f64.round() as u64))
        {
            return Self::decode_with(reader, (version, expected_kind));
        }

        Self::decode_with(reader, version)
    }
}

impl WireInspectWith<Version> for RtmpS2CCommands {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        version: Version,
    ) -> Result<Self, Self::Error> {
        let cmd_name = Value::read_string(reader, version)?
            .ok_or_else(|| unexpected("expect s2c command name string"))?;

        if cmd_name == s2c_command_names::ON_STATUS {
            return decode_on_status_tail(reader, version, cmd_name).map(RtmpS2CCommands::OnStatus);
        }

        let tx_id = number(reader, version)?;

        let is_result_or_error =
            cmd_name == s2c_command_names::RESULT || cmd_name == s2c_command_names::ERROR;

        let third_obj = optional_object(reader, version);

        if is_result_or_error && (tx_id - 1.0).abs() < f64::EPSILON && third_obj.is_some() {
            let information = optional_value(reader, version);
            return Ok(RtmpS2CCommands::Connect(ConnectCommandResponse {
                success: cmd_name == s2c_command_names::RESULT,
                transaction_id: tx_id
                    .to_u8()
                    .ok_or_else(|| unexpected("transaction id out of range"))?,
                properties: third_obj,
                information: information.map(Either::Left),
            }));
        }

        if is_result_or_error && reader.has_remaining() {
            let mut num_peek = [0u8; 16];
            let peek_len = reader.peek_up_to(&mut num_peek);
            let mut num_reader = ByteReader::from_slice(&num_peek[..peek_len]);
            if matches!(Value::read_number(&mut num_reader, version), Ok(Some(_))) {
                let stream_id = number(reader, version)?;
                return Ok(RtmpS2CCommands::CreateStream(CreateStreamCommandResponse {
                    success: cmd_name == s2c_command_names::RESULT,
                    transaction_id: tx_id,
                    command_object: third_obj,
                    stream_id,
                }));
            }
        }

        let response = optional_object(reader, version);
        Ok(RtmpS2CCommands::Call(CallCommandResponse {
            command_name: cmd_name,
            transaction_id: tx_id,
            command_object: third_obj,
            response,
        }))
    }
}

impl WireInspectWith<(Version, RtmpS2CCommandsType)> for RtmpS2CCommands {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: (Version, RtmpS2CCommandsType),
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

impl WireInspectWith<Version> for ConnectCommandResponse {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let command_name =
            Value::read_string(reader, header)?.ok_or_else(|| unexpected("expect string type"))?;
        if command_name != s2c_command_names::RESULT && command_name != s2c_command_names::ERROR {
            return Err(ChunkMessageError::UnexpectedCommandName(format!(
                "expect _result or _error, got: {}",
                command_name
            )));
        }

        let transaction_id = read_transaction_id(reader, header, "connect response", 1)?;

        let properties = optional_object(reader, header);
        let information = optional_value(reader, header);

        Ok(ConnectCommandResponse {
            success: command_name == s2c_command_names::RESULT,
            transaction_id,
            properties,
            information: information.map(Either::Left),
        })
    }
}

impl WireInspectWith<Version> for CallCommandResponse {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let command_name =
            Value::read_string(reader, header)?.ok_or_else(|| unexpected("expect string type"))?;
        let transaction_id = number(reader, header)?;
        let command_object = optional_object(reader, header);
        let response = optional_object(reader, header);
        Ok(CallCommandResponse {
            command_name,
            transaction_id,
            command_object,
            response,
        })
    }
}

impl WireInspectWith<Version> for CreateStreamCommandResponse {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let command_name =
            Value::read_string(reader, header)?.ok_or_else(|| unexpected("expect string type"))?;
        if command_name != s2c_command_names::RESULT && command_name != s2c_command_names::ERROR {
            return Err(ChunkMessageError::UnexpectedCommandName(format!(
                "expect _result or _error, got: {}",
                command_name
            )));
        }

        let transaction_id = number(reader, header)?;
        let command_object = Value::read_object(reader, header).unwrap_or(None);
        let stream_id = match Value::read_number(reader, header) {
            Ok(Some(id)) => id,
            _ if command_name == s2c_command_names::ERROR => 0.0,
            _ => {
                return Err(ChunkMessageError::UnexpectedAmfType {
                    amf_type: "expect numeric stream_id in createStream _result".to_owned(),
                    backtrace: Backtrace::capture(),
                });
            }
        };
        Ok(CreateStreamCommandResponse {
            success: command_name == s2c_command_names::RESULT,
            transaction_id,
            command_object,
            stream_id,
        })
    }
}

impl WireInspectWith<Version> for OnStatusCommand {
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        reader: &mut C,
        header: Version,
    ) -> Result<Self, Self::Error> {
        let command_name =
            Value::read_string(reader, header)?.ok_or_else(|| unexpected("expect string type"))?;
        if command_name != s2c_command_names::ON_STATUS {
            return Err(ChunkMessageError::UnexpectedCommandName(format!(
                "expect onStatus, got: {}",
                command_name
            )));
        }
        decode_on_status_tail(reader, header, command_name)
    }
}

fn decode_on_status_tail<C: ByteCursor>(
    reader: &mut C,
    header: Version,
    command_name: String,
) -> Result<OnStatusCommand, ChunkMessageError> {
    let transaction_id = read_stream_header(reader, header, "onStatus")?;

    let info_object = Value::read_object(reader, header)?
        .ok_or_else(|| unexpected("expect key-value pair type, got a null"))?;
    let level = info_object
        .get("level")
        .ok_or_else(|| unexpected("expect a level field"))?;
    let level = level
        .try_as_str()
        .ok_or_else(|| unexpected(format!("expect level field to be string, got a {level:?}")))?;
    if !matches!(level, "warning" | "status" | "error") {
        return Err(unexpected(format!(
            "expect level field value to be warning, status or error. got: {level}"
        )));
    }
    if !info_object.contains_key("code") {
        return Err(unexpected("expect a code field"));
    }
    Ok(OnStatusCommand {
        command_name,
        transaction_id,
        info_object,
    })
}
