use std::{backtrace::Backtrace, collections::HashMap};

use amf_formats::{Value, Version};
use num::ToPrimitive;
use tokio_util::{bytes::Buf, either::Either};
use wire_codec::{ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith};

use crate::{
    chunk::errors::{ChunkMessageError, ChunkMessageResult},
    commands::consts::s2c_command_names,
};

use super::{
    CallCommandRequest, CallCommandResponse, ConnectCommandRequest, ConnectCommandRequestObject,
    ConnectCommandResponse, CreateStreamCommandRequest, CreateStreamCommandResponse,
    DeleteStreamCommand, OnStatusCommand, PauseCommand, Play2Command, PlayCommand, PublishCommand,
    ReceiveAudioCommand, ReceiveVideoCommand, RtmpC2SCommands, RtmpS2CCommands,
    RtmpS2CCommandsType, SeekCommand, consts::c2s_command_names,
};

mod requests;
mod responses;

// Keep the byte reader and the inspecting cursor on the same decoder.
macro_rules! decode_with_cursor {
    ($context:ty => $($command:ty),+ $(,)?) => {
        $(impl WireDecodeWith<$context> for $command {
            type Error = ChunkMessageError;

            fn decode_with<B: Buf + Clone>(
                reader: &mut ByteReader<B>,
                context: $context,
            ) -> ChunkMessageResult<Self> {
                Self::decode_wire_with(reader, context)
            }
        })+
    };
}

decode_with_cursor!(Version =>
    RtmpC2SCommands, ConnectCommandRequest, CreateStreamCommandRequest,
    PlayCommand, Play2Command, DeleteStreamCommand, ReceiveAudioCommand,
    ReceiveVideoCommand, PublishCommand, SeekCommand, PauseCommand,
    RtmpS2CCommands, ConnectCommandResponse, CallCommandResponse,
    CreateStreamCommandResponse, OnStatusCommand,
);
decode_with_cursor!((Version, String) => CallCommandRequest);
decode_with_cursor!((Version, RtmpS2CCommandsType) => RtmpS2CCommands);

fn unexpected(reason: impl Into<String>) -> ChunkMessageError {
    ChunkMessageError::UnexpectedAmfType {
        amf_type: reason.into(),
        backtrace: Backtrace::capture(),
    }
}

fn number(reader: &mut impl ByteCursor, version: Version) -> ChunkMessageResult<f64> {
    Value::read_number(reader, version)?.ok_or_else(|| unexpected("expect number type"))
}

fn read_transaction_id(
    reader: &mut impl ByteCursor,
    version: Version,
    command: &str,
    expected: u8,
) -> ChunkMessageResult<u8> {
    let id = number(reader, version)?
        .to_u8()
        .ok_or_else(|| unexpected("transaction id out of range"))?;
    if id != expected {
        tracing::warn!("{command} transaction_id should be {expected}, got {id} instead");
    }
    Ok(id)
}

fn read_stream_header(
    reader: &mut impl ByteCursor,
    version: Version,
    command: &str,
) -> ChunkMessageResult<u8> {
    let id = read_transaction_id(reader, version, command, 0)?;
    Value::read_null(reader, version)?.ok_or_else(|| unexpected("expect null type"))?;
    Ok(id)
}

fn optional_object(
    reader: &mut impl ByteCursor,
    version: Version,
) -> Option<HashMap<String, Value>> {
    if reader.has_remaining() {
        Value::read_object(reader, version).unwrap_or(None)
    } else {
        None
    }
}

fn optional_value(reader: &mut impl ByteCursor, version: Version) -> Option<Value> {
    if reader.has_remaining() {
        Value::decode_wire_with(reader, version).ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tokio_util::bytes::BytesMut;
    use wire_codec::ByteWriter;

    #[test]
    fn large_connect_response_over_2048_bytes_and_optional_fields_inspect_cleanly() {
        let mut buf = BytesMut::new();
        let mut bw = ByteWriter::new(&mut buf);
        amf_formats::Value::write_str("_result", &mut bw, amf_formats::Version::Amf0).unwrap();
        amf_formats::Value::write_number(1.0, &mut bw, amf_formats::Version::Amf0).unwrap();
        let mut props = HashMap::new();
        props.insert(
            "bigBlob".to_owned(),
            amf_formats::Value::AMF0Value(amf_formats::amf0::Value::String("x".repeat(2500))),
        );
        amf_formats::Value::write_key_value_pairs(props, &mut bw, amf_formats::Version::Amf0)
            .unwrap();
        let bytes = buf.freeze();
        assert!(bytes.len() > 2048);

        let report = RtmpS2CCommands::inspect_bytes_with(bytes, amf_formats::Version::Amf0);
        assert!(report.is_ok());
        assert!(matches!(
            report.parsed.unwrap(),
            RtmpS2CCommands::Connect(_)
        ));
        assert!(
            report.tree.diagnostics.is_empty(),
            "optional trailing field omission must not emit diagnostics: {:?}",
            report.tree.diagnostics
        );

        let mut req_buf = BytesMut::new();
        let mut req_bw = ByteWriter::new(&mut req_buf);
        amf_formats::Value::write_number(1.0, &mut req_bw, amf_formats::Version::Amf0).unwrap();
        amf_formats::Value::write_key_value_pairs(
            HashMap::new(),
            &mut req_bw,
            amf_formats::Version::Amf0,
        )
        .unwrap();
        let req_rep =
            ConnectCommandRequest::inspect_bytes_with(req_buf.freeze(), amf_formats::Version::Amf0);
        assert!(req_rep.is_ok());
        assert!(req_rep.tree.diagnostics.is_empty());
    }

    #[test]
    fn invalid_command_numbers_return_errors_for_both_cursor_types() {
        for (command, id, pos) in [
            ("seek", 256.0, 123.0),
            ("seek", 0.0, -1.0),
            ("pause", 0.0, f64::NAN),
        ] {
            let mut buf = BytesMut::new();
            let mut writer = ByteWriter::new(&mut buf);
            let version = Version::Amf0;
            Value::write_str(command, &mut writer, version).unwrap();
            Value::write_number(id, &mut writer, version).unwrap();
            Value::write_null(&mut writer, version).unwrap();
            if command == "pause" {
                Value::write_bool(true, &mut writer, version).unwrap();
            }
            Value::write_number(pos, &mut writer, version).unwrap();
            let bytes = buf.freeze();
            assert!(matches!(
                RtmpC2SCommands::decode_with_from_bytes(bytes.clone(), version),
                Err(ChunkMessageError::UnexpectedAmfType { .. })
            ));
            assert!(!RtmpC2SCommands::inspect_bytes_with(bytes, version).is_ok());
        }
    }
}
