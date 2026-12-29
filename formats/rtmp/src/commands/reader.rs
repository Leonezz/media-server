use std::collections::HashMap;

use amf_formats::{Value, Version};
use bytes::Buf;
use either::Either;
use num::ToPrimitive;
use wire_codec::{ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith};
use yams_diagnostics::SourceLocation;

use crate::{
    chunk::errors::{ChunkMessageError, ChunkMessageResult},
    commands::consts::s2c_command_names,
};

use super::{
    CallCommandRequest, CallCommandResponse, ConnectCommandRequest, ConnectCommandRequestObject,
    ConnectCommandResponse, CreateStreamCommandRequest, CreateStreamCommandResponse,
    DeleteStreamCommand, OnStatusCommand, PauseCommand, Play2Command, PlayCommand, PublishCommand,
    ReceiveAudioCommand, ReceiveVideoCommand, RtmpC2SCommands, RtmpS2CCommands,
    RtmpS2CCommandsType, RtmpStatusLevel, SeekCommand, consts::c2s_command_names,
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

#[track_caller]
fn unexpected(expected: &'static str) -> ChunkMessageError {
    ChunkMessageError::UnexpectedAmfType {
        expected,
        origin: SourceLocation::caller(),
    }
}

fn number(reader: &mut impl ByteCursor, version: Version) -> ChunkMessageResult<f64> {
    Value::read_number(reader, version)?.ok_or_else(|| unexpected("expect number type"))
}

// Keep accepting and echoing the actual id used by the peer, including
// nonstandard ids. The parser does not own the transaction sequence.
fn read_transaction_id(reader: &mut impl ByteCursor, version: Version) -> ChunkMessageResult<u8> {
    number(reader, version)?
        .to_u8()
        .ok_or_else(|| unexpected("transaction id out of range"))
}

fn read_stream_header(reader: &mut impl ByteCursor, version: Version) -> ChunkMessageResult<u8> {
    let id = read_transaction_id(reader, version)?;
    Value::read_null(reader, version)?.ok_or_else(|| unexpected("expect null type"))?;
    Ok(id)
}

// Omitting a trailing field is permitted. Malformed bytes in a present
// value still have to reach the session, even for a field we do not use.
fn optional_object(
    reader: &mut impl ByteCursor,
    version: Version,
) -> ChunkMessageResult<Option<HashMap<String, Value>>> {
    if reader.has_remaining() {
        Ok(Value::read_object(reader, version)?)
    } else {
        Ok(None)
    }
}

fn optional_value(
    reader: &mut impl ByteCursor,
    version: Version,
) -> ChunkMessageResult<Option<Value>> {
    if reader.has_remaining() {
        Ok(Some(Value::decode_wire_with(reader, version)?))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use std::collections::HashMap;
    use wire_codec::ByteWriter;

    #[test]
    fn connect_result_accepts_information_maps_but_never_invents_capabilities() {
        use amf_formats::amf0::{self, Value::ECMAArray};
        use wire_codec::WireEncodeWith;
        let information = ECMAArray(vec![
            ("capsEx".into(), amf0::number(12)),
            (
                "audioFourCcInfoMap".into(),
                ECMAArray(vec![
                    ("mp4a".into(), amf0::number(1)),
                    ("*".into(), amf0::number(2)),
                ]),
            ),
            (
                "videoFourCcInfoMap".into(),
                ECMAArray(vec![
                    ("avc1".into(), amf0::number(2)),
                    ("*".into(), amf0::number(4)),
                ]),
            ),
        ]);
        for (mask, nano) in [
            (None, true),
            (Some(0.0), false),
            (Some(256.0), false),
            (Some(12.5), false),
        ] {
            let response = ConnectCommandResponse {
                success: true,
                transaction_id: 1,
                properties: mask
                    .map(|n| HashMap::from([("capsEx".into(), amf0::number(n).into())])),
                information: Some(Either::Left(information.clone().into())),
            };
            let wire = response.encode_with_to_bytes(Version::Amf0).unwrap();
            let inspected = ConnectCommandResponse::inspect_bytes_with(wire.clone(), Version::Amf0);
            assert!(inspected.tree.diagnostics.is_empty());
            let normal = ConnectCommandResponse::decode_with_exact(wire, Version::Amf0).unwrap();
            for result in [normal, inspected.parsed.unwrap()] {
                let peer = result.into_enhanced();
                assert_eq!(peer.supports_nano_offsets(), nano);
                assert!(!peer.accepts_audio("mp4a"));
                assert!(peer.accepts_video("avc1"));
            }
        }
    }

    #[test]
    fn vendor_status_survives_inspection_and_reencoding_without_becoming_a_public_code() {
        use bytes::Bytes;
        use wire_codec::{BitHit, BitPos, SyntaxValue, WireEncodeWith};

        // AMF0 onStatus, transaction 0, null, then {level, code}.
        let input = Bytes::from_static(
            b"\x02\0\x08onStatus\0\0\0\0\0\0\0\0\0\x05\x03\
              \0\x05level\x02\0\x07warning\0\x04code\x02\0\x0eVendor.PRIVATE\0\0\x09",
        );
        let version = Version::Amf0;
        let decoded = OnStatusCommand::decode_with_exact(input.clone(), version).unwrap();
        let report = OnStatusCommand::inspect_bytes_with(input.clone(), version);
        assert!(report.tree.diagnostics.is_empty());
        for (path, range, value) in [
            ("property[0].string", 32..39, "warning"),
            ("property[1].string", 48..62, "Vendor.PRIVATE"),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.value, SyntaxValue::Text(value.into()));
            assert_eq!(node.span.byte_range(), range);
            assert_eq!(&input[range.clone()], value.as_bytes());
            assert_eq!(
                report.tree.node_at_bit(BitPos::from_byte(range.start)),
                BitHit::Node(node.id)
            );
        }
        let encoded = decoded.encode_with_to_bytes(version).unwrap();
        for status in [
            decoded,
            report.parsed.unwrap(),
            OnStatusCommand::decode_with_exact(encoded, version).unwrap(),
        ] {
            assert_eq!(status.level(), Some(RtmpStatusLevel::Warning));
            assert_eq!(status.code(), None);
            assert_eq!(
                status.info_object["code"].try_as_str(),
                Some("Vendor.PRIVATE")
            );
            assert!(!format!("{status:?}").contains("PRIVATE"));
        }
    }

    #[test]
    fn unrecognized_level_is_invalid_in_both_decoders() {
        use bytes::Bytes;

        let input = Bytes::from_static(
            b"\x02\0\x08onStatus\0\0\0\0\0\0\0\0\0\x05\x03\
              \0\x05level\x02\0\x07PRIVATE\0\x04code\x02\0\x01x\0\0\x09",
        );
        let version = Version::Amf0;
        let report = OnStatusCommand::inspect_bytes_with(input.clone(), version);
        for error in [
            OnStatusCommand::decode_with_exact(input, version).unwrap_err(),
            report.parsed.unwrap_err(),
        ] {
            assert!(matches!(
                error,
                ChunkMessageError::UnexpectedAmfType {
                    expected: "expect level to be warning, status or error",
                    ..
                }
            ));
            assert!(!format!("{error:?} {error}").contains("PRIVATE"));
        }
        let diagnostic = report
            .tree
            .diagnostics
            .last()
            .expect("invalid status level");
        assert!(!diagnostic.message.contains("PRIVATE"));
    }

    #[test]
    fn transaction_just_below_one_is_not_a_connect_reply() {
        use bytes::Bytes;
        use wire_codec::{BitHit, BitPos, SyntaxValue};

        // AMF0 _error, the f64 immediately below 1, and an empty command object.
        let input =
            Bytes::from_static(b"\x02\0\x06_error\0\x3f\xef\xff\xff\xff\xff\xff\xff\x03\0\0\x09");
        let id = 1.0_f64.next_down();
        let command = RtmpS2CCommands::decode_with_exact(input.clone(), Version::Amf0).unwrap();
        let report = RtmpS2CCommands::inspect_bytes_with(input.clone(), Version::Amf0);
        assert!(report.tree.diagnostics.is_empty());
        for parsed in [command, report.parsed.unwrap()] {
            assert!(matches!(parsed, RtmpS2CCommands::Call(reply) if reply.transaction_id == id));
        }
        let node = report.tree.find_by_path("number").unwrap();
        assert_eq!(node.value, SyntaxValue::Float(id));
        assert_eq!(node.span.byte_range(), 10..18);
        assert_eq!(&input[node.span.byte_range()], &id.to_be_bytes());
        assert_eq!(
            report.tree.node_at_bit(BitPos::from_byte(10)),
            BitHit::Node(node.id)
        );
    }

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
    fn play_distinguishes_an_omitted_reset_from_a_numeric_or_boolean_flag() {
        let mut raw = BytesMut::new();
        let version = Version::Amf0;
        let mut writer = ByteWriter::new(&mut raw);
        Value::write_number(0, &mut writer, version).unwrap();
        Value::write_null(&mut writer, version).unwrap();
        Value::write_str("stream", &mut writer, version).unwrap();
        let command = PlayCommand::decode_with_exact(&raw[..], version).unwrap();
        assert_eq!(
            (command.start, command.duration, command.reset),
            (-2, -1, None)
        );
        let mut writer = ByteWriter::new(&mut raw);
        Value::write_number(-1, &mut writer, version).unwrap();
        Value::write_number(-1, &mut writer, version).unwrap();
        for flag in [false, true] {
            for numeric in [false, true] {
                let mut bytes = raw.clone();
                let mut w = ByteWriter::new(&mut bytes);
                if numeric {
                    Value::write_number(u8::from(flag), &mut w, version).unwrap();
                } else {
                    Value::write_bool(flag, &mut w, version).unwrap();
                }
                assert_eq!(
                    PlayCommand::inspect_slice_with(&bytes, version)
                        .parsed
                        .unwrap()
                        .reset,
                    Some(flag)
                );
            }
        }
    }

    #[test]
    fn missing_optional_arguments_are_allowed_but_truncated_amf_keeps_the_cause() {
        use amf_formats::errors::AmfError;
        use wire_codec::WireCodecError;
        let version = Version::Amf0;
        let mut buf = BytesMut::new();
        let mut writer = ByteWriter::new(&mut buf);
        Value::write_number(1.0, &mut writer, version).unwrap();
        Value::write_key_value_pairs(HashMap::new(), &mut writer, version).unwrap();
        assert!(ConnectCommandRequest::decode_with_exact(buf.clone().freeze(), version).is_ok());

        // AMF0 string, declares 32 bytes but supplies only seven.
        buf.extend_from_slice(b"\x02\x00\x20PRIVATE");
        let input = buf.freeze();
        let report = ConnectCommandRequest::inspect_bytes_with(input.clone(), version);
        for err in [
            ConnectCommandRequest::decode_with_exact(input, version).unwrap_err(),
            report.parsed.unwrap_err(),
        ] {
            assert!(
                matches!(
                    err,
                    ChunkMessageError::Amf(AmfError::Wire(WireCodecError::UnexpectedEof {
                        needed: 32,
                        remaining: 7,
                        ..
                    }))
                ),
                "{err:?}"
            );
            assert!(!format!("{err:?} {err}").contains("PRIVATE"));
        }
        let diagnostic = report.tree.diagnostics.last().unwrap();
        assert!(!diagnostic.message.contains("PRIVATE"));
        let node = &report.tree.nodes[diagnostic.node_id.index()];
        assert_eq!(node.status, wire_codec::NodeStatus::Truncated);
        assert_eq!(diagnostic.span.byte_range().len(), 7);
    }

    #[test]
    fn text_code_tables_resolve_the_original_amf_command_values() {
        use wire_codec::{SyntaxValue, ValueDomain};

        // The AMF cursor owns each string span. Resolve its value in the RTMP field's code space.
        let publish = PublishCommand::F.publishing_type.descriptor();
        assert_eq!(publish.semantics.domain, Some(ValueDomain::Code));
        for (mode, label) in [
            ("live", Some("Live")),
            ("record", Some("Record")),
            ("append", Some("Append")),
            ("Live", None),
        ] {
            let mut raw = b"\x02\0\x07publish\0\0\0\0\0\0\0\0\0\x05\x02\0\x01x\x02\0".to_vec();
            raw.push(mode.len() as u8);
            let offset = raw.len();
            raw.extend_from_slice(mode.as_bytes());
            let report = RtmpC2SCommands::inspect_slice_with(&raw, Version::Amf0);
            let text = report
                .tree
                .nodes
                .iter()
                .find(|node| node.span.byte_range() == (offset..raw.len()))
                .unwrap();
            assert_eq!(text.value, SyntaxValue::Text(mode.into()));
            assert_eq!(
                publish
                    .resolve(Some(&text.value))
                    .value
                    .map(|info| info.label),
                label
            );
            for parsed in [
                report.parsed,
                RtmpC2SCommands::decode_with_exact(&raw[..], Version::Amf0),
            ] {
                match label {
                    Some(_) => assert!(
                        matches!(parsed, Ok(RtmpC2SCommands::Publish(p)) if p.publishing_type == mode)
                    ),
                    None => assert!(matches!(
                        parsed,
                        Err(ChunkMessageError::UnexpectedAmfType { .. })
                    )),
                }
            }
        }
        let response = CallCommandResponse::F.command_name.descriptor();
        for (name, label) in [
            ("_result", Some("Result")),
            ("_error", Some("Error")),
            ("verifyClient", None),
        ] {
            let mut raw = BytesMut::new();
            let mut writer = ByteWriter::new(&mut raw);
            Value::write_str(name, &mut writer, Version::Amf0).unwrap();
            Value::write_number(2, &mut writer, Version::Amf0).unwrap();
            let report = CallCommandResponse::inspect_slice_with(&raw, Version::Amf0);
            assert_eq!(report.parsed.unwrap().command_name, name);
            let text = report.tree.find_by_path("string").unwrap();
            assert_eq!(
                response
                    .resolve(Some(&text.value))
                    .value
                    .map(|info| info.label),
                label
            );
        }
    }

    #[test]
    fn command_errors_never_reflect_remote_names_or_publish_modes() {
        let version = Version::Amf0;
        let mut buf = BytesMut::new();
        let mut writer = ByteWriter::new(&mut buf);
        Value::write_str("PRIVATE_COMMAND", &mut writer, version).unwrap();
        let reply = ConnectCommandResponse::decode_with_exact(buf.freeze(), version).unwrap_err();
        assert!(matches!(
            reply,
            ChunkMessageError::UnexpectedCommandName("_result or _error")
        ));
        let mut buf = BytesMut::new();
        let mut writer = ByteWriter::new(&mut buf);
        Value::write_number(0.0, &mut writer, version).unwrap();
        Value::write_null(&mut writer, version).unwrap();
        Value::write_str("PRIVATE_NAME", &mut writer, version).unwrap();
        Value::write_str("PRIVATE_MODE", &mut writer, version).unwrap();
        let request = PublishCommand::decode_with_exact(buf.freeze(), version).unwrap_err();
        assert!(matches!(
            request,
            ChunkMessageError::UnexpectedAmfType { .. }
        ));
        for error in [reply, request] {
            assert!(!format!("{error:?} {error}").contains("PRIVATE_"));
        }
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
                RtmpC2SCommands::decode_with_exact(bytes.clone(), version),
                Err(ChunkMessageError::UnexpectedAmfType { .. })
            ));
            assert!(!RtmpC2SCommands::inspect_bytes_with(bytes, version).is_ok());
        }
    }
}
