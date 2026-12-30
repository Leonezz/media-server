use std::collections::HashMap;

use amf_formats::{DecodeContext, Text, Value, Version};
use bytes::Buf;
use either::Either;
use num::ToPrimitive;
use wire_codec::{
    ByteCursor, ByteReader, FieldSpec, StructSchema, WireDecodeWith, WireInspectWith,
};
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

// XML and XMLDocument remain acceptable to the command parser. Only an AMF
// String can establish the RTMP field role after successful dispatch.
fn delegated_string<C: ByteCursor, T>(
    reader: &mut C,
    context: &mut DecodeContext,
    index: u32,
    field: FieldSpec,
    expected: &'static str,
    apply: impl FnOnce(&mut C, String) -> ChunkMessageResult<T>,
    selected: impl FnOnce(&T) -> bool,
) -> ChunkMessageResult<T> {
    let (result, _) = reader.delegated_text(
        Value::SCHEMA.root,
        index,
        field,
        |reader| {
            context
                .read_text(reader)?
                .ok_or_else(|| unexpected(expected))
        },
        |reader, value| {
            let is_string = matches!(value, Text::String(_));
            apply(reader, value.into()).map(|result| (result, is_string))
        },
        |(result, is_string)| *is_string && selected(result),
    )?;
    Ok(result)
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

    fn assert_delegated_string(
        tree: &wire_codec::SyntaxTree,
        path: &str,
        field: wire_codec::FieldSpec,
        version: Version,
        raw: &[u8],
        argument: std::ops::Range<usize>,
        label: Option<&str>,
    ) {
        use wire_codec::{BitCoding, BitHit, BitPos, BitSpan, SyntaxValue};

        assert!(tree.diagnostics.is_empty());
        let role = tree.find_by_path(path).expect("missing RTMP argument role");
        assert_eq!(role.desc, field.descriptor());
        assert_eq!(tree.nodes.iter().filter(|n| n.desc == role.desc).count(), 1);
        assert_eq!(role.coding, BitCoding::Group);
        assert_eq!(
            role.span,
            BitSpan::from_byte_range(argument.start, argument.end)
        );
        assert_eq!(role.value_info().map(|info| info.label), label);
        let (branch, prefix) = match version {
            Version::Amf0 => ("amf0", 3),
            Version::Amf3 => ("amf3", 2),
        };
        let amf = tree.find_by_path(&format!("{path}.{branch}")).unwrap();
        assert_eq!(amf.parent, Some(role.id));
        assert_eq!(amf.span, role.span);
        let text = tree
            .find_by_path(&format!("{path}.{branch}.string"))
            .unwrap();
        let start = argument.start + prefix;
        assert_eq!(text.span, BitSpan::from_byte_range(start, argument.end));
        assert_eq!(
            tree.node_at_bit(BitPos::from_byte(start)),
            BitHit::Node(text.id)
        );
        assert!(text.value_info().is_none());
        match version {
            Version::Amf0 => assert!(matches!(&text.value, SyntaxValue::Text(s)
                if s.as_bytes() == &raw[text.span.byte_range()])),
            Version::Amf3 => assert!(matches!(text.value, SyntaxValue::BytesRange { .. })),
        }
        match &role.value {
            SyntaxValue::Text(key) if label.is_some() => {
                assert_eq!(key.as_bytes(), &raw[text.span.byte_range()]);
            }
            SyntaxValue::Group if label.is_none() => {}
            _ => panic!("only registered names may be projected onto the RTMP role"),
        }
        for group in tree
            .nodes
            .iter()
            .filter(|node| node.coding == BitCoding::Group)
        {
            let mut next = group.span.start;
            for child in tree
                .nodes
                .iter()
                .filter(|node| node.parent == Some(group.id))
            {
                assert_eq!(child.span.start, next);
                next = child.span.end;
            }
            assert_eq!(next, group.span.end);
        }
    }

    fn assert_unbound_argument(
        tree: &wire_codec::SyntaxTree,
        index: u32,
    ) -> &wire_codec::SyntaxNode {
        let source = tree
            .nodes
            .iter()
            .find(|node| node.desc == Value::SCHEMA.root.descriptor() && node.index == Some(index))
            .expect("uncommitted argument keeps its AMF source");
        assert_eq!(source.value, wire_codec::SyntaxValue::Group);
        assert!(source.value_info().is_none());
        source
    }

    // publish, transaction 0, null, stream name "live", followed by the mode.
    fn publish_prefix(version: Version) -> &'static [u8] {
        match version {
            Version::Amf0 => b"\x02\0\x07publish\0\0\0\0\0\0\0\0\0\x05\x02\0\x04live",
            Version::Amf3 => b"\x06\x0fpublish\x04\0\x01\x06\x09live",
        }
    }

    #[test]
    fn publish_delegates_only_the_fifth_argument_even_when_the_name_matches() {
        for version in [Version::Amf0, Version::Amf3] {
            let prefix = publish_prefix(version);
            for (mode, label) in [("live", "Live"), ("record", "Record"), ("append", "Append")] {
                let mut raw = BytesMut::from(prefix);
                Value::write_str(mode, &mut ByteWriter::new(&mut raw), version).unwrap();
                let report = RtmpC2SCommands::inspect_slice_with(&raw, version);
                let split = prefix.len() + 1;
                let mut fragmented = std::collections::VecDeque::with_capacity(raw.len());
                for &byte in raw[..split].iter().rev() {
                    fragmented.push_front(byte);
                }
                fragmented.extend(&raw[split..]);
                assert_eq!(fragmented.as_slices(), raw.split_at(split));
                for parsed in [
                    report.parsed,
                    RtmpC2SCommands::decode_with_exact(fragmented, version),
                ] {
                    assert!(matches!(parsed, Ok(RtmpC2SCommands::Publish(p))
                        if p.publishing_name == "live" && p.publishing_type == mode));
                }
                assert_delegated_string(
                    &report.tree,
                    "publishing_type[4]",
                    PublishCommand::F.publishing_type,
                    version,
                    &raw,
                    prefix.len()..raw.len(),
                    Some(label),
                );
            }
        }
    }

    #[test]
    fn xml_text_keeps_its_amf_type_even_when_it_spells_a_known_rtmp_code() {
        use wire_codec::{BitHit, BitPos};

        for (version, mode, command, marker_offset, label) in [
            (
                Version::Amf0,
                &b"\x0f\0\0\0\x04live"[..],
                &b"\x0f\0\0\0\x07_result"[..],
                0,
                "XML document",
            ),
            (
                Version::Amf3,
                b"\x07\x09live",
                b"\x07\x0f_result",
                0,
                "XML document",
            ),
            (Version::Amf3, b"\x0b\x09live", b"\x0b\x0f_result", 0, "XML"),
            (
                Version::Amf0,
                b"\x11\x07\x09live",
                b"\x11\x07\x0f_result",
                1,
                "XML document",
            ),
            (
                Version::Amf0,
                b"\x11\x0b\x09live",
                b"\x11\x0b\x0f_result",
                1,
                "XML",
            ),
        ] {
            let check_source =
                |tree: &wire_codec::SyntaxTree, index, range: std::ops::Range<usize>| {
                    assert!(tree.diagnostics.is_empty());
                    assert_eq!(
                        assert_unbound_argument(tree, index).span.byte_range(),
                        range
                    );
                    let offset = range.start + marker_offset;
                    let BitHit::Node(id) = tree.node_at_bit(BitPos::from_byte(offset)) else {
                        panic!("missing AMF XML marker");
                    };
                    let node = &tree.nodes[id.index()];
                    assert_eq!(node.span.byte_range(), offset..offset + 1);
                    assert_eq!(node.value_info().unwrap().label, label);
                };

            let prefix = publish_prefix(version);
            let raw = [prefix, mode].concat();
            let report = RtmpC2SCommands::inspect_slice_with(&raw, version);
            for parsed in [
                report.parsed,
                RtmpC2SCommands::decode_with_exact(&raw[..], version),
            ] {
                assert!(matches!(parsed, Ok(RtmpC2SCommands::Publish(command))
                    if command.publishing_type == "live"));
            }
            assert!(report.tree.find_by_path("publishing_type[4]").is_none());
            check_source(&report.tree, 4, prefix.len()..raw.len());

            let mut raw = BytesMut::from(command);
            let end = raw.len();
            Value::write_number(2, &mut ByteWriter::new(&mut raw), version).unwrap();
            for (report, plain) in reply_paths(&raw, version, RtmpS2CCommandsType::Call) {
                for parsed in [report.parsed, plain] {
                    assert!(matches!(parsed, Ok(RtmpS2CCommands::Call(reply))
                        if reply.command_name == "_result" && reply.transaction_id == 2.0));
                }
                assert!(report.tree.find_by_path("command_name[0]").is_none());
                check_source(&report.tree, 0, 0..end);
            }
        }
    }

    #[test]
    fn publish_distinguishes_string_references_from_xml_object_references() {
        use wire_codec::{BitSpan, SyntaxValue};

        // The AMF 3 command name takes string index 0. With an AMF 0 command
        // name the first AVM+ string still has index 0. XML uses the object table.
        for (version, name, reference, is_string) in [
            (Version::Amf3, &b"\x06\x09live"[..], &b"\x06\x02"[..], true),
            (Version::Amf3, b"\x07\x09live", b"\x07\0", false),
            (Version::Amf3, b"\x0b\x09live", b"\x0b\0", false),
            (Version::Amf0, b"\x11\x06\x09live", b"\x11\x06\0", true),
            (Version::Amf0, b"\x11\x0b\x09live", b"\x11\x0b\0", false),
        ] {
            let (prefix, branch) = match version {
                Version::Amf3 => (&b"\x06\x0fpublish\x04\0\x01"[..], "amf3"),
                Version::Amf0 => (
                    &b"\x02\0\x07publish\0\0\0\0\0\0\0\0\0\x05"[..],
                    "amf0.avmplus",
                ),
            };
            let raw = [prefix, name, reference].concat();
            let start = prefix.len() + name.len();
            let report = RtmpC2SCommands::inspect_slice_with(&raw, version);
            for parsed in [
                report.parsed,
                RtmpC2SCommands::decode_with_exact(&raw[..], version),
            ] {
                let RtmpC2SCommands::Publish(command) = parsed.unwrap() else {
                    panic!("expected publish");
                };
                assert_eq!(command.publishing_name, "live");
                assert_eq!(command.publishing_type, "live");
            }
            assert!(report.tree.diagnostics.is_empty());
            let role = report.tree.find_by_path("publishing_type[4]");
            let source = if is_string {
                let role = role.unwrap();
                assert_eq!(role.value_info().unwrap().label, "Live");
                assert_eq!(role.value, SyntaxValue::Text("live".into()));
                role
            } else {
                assert!(role.is_none());
                assert_unbound_argument(&report.tree, 4)
            };
            assert_eq!(source.span, BitSpan::from_byte_range(start, raw.len()));
            let path = format!("{}.{branch}", report.tree.node_path(source.id));
            let header = report.tree.find_by_path(&format!("{path}.u29")).unwrap();
            assert_eq!(header.span.byte_range(), raw.len() - 1..raw.len());
            assert_eq!(
                header.value,
                SyntaxValue::UInt((*reference.last().unwrap()).into())
            );
            assert!(
                report
                    .tree
                    .find_by_path(&format!("{path}.string"))
                    .is_none()
            );
        }
    }

    #[test]
    fn incomplete_and_out_of_range_references_never_commit_a_publish_role() {
        use amf_formats::errors::AmfError;
        use wire_codec::{NodeStatus, WireCodecError};

        let version = Version::Amf3;
        for (argument, status) in [
            (&b"\x06"[..], NodeStatus::Truncated),
            (&b"\x06\x04"[..], NodeStatus::Invalid),
        ] {
            let bytes = [publish_prefix(version), argument].concat();
            let report = RtmpC2SCommands::inspect_slice_with(&bytes, version);
            for parsed in [
                report.parsed,
                RtmpC2SCommands::decode_with_exact(&bytes[..], version),
            ] {
                match parsed {
                    Err(ChunkMessageError::Amf(AmfError::OutOfRangeReference { index: 2 })) => {
                        assert_eq!(status, NodeStatus::Invalid);
                    }
                    Err(ChunkMessageError::Amf(AmfError::Wire(
                        WireCodecError::UnexpectedEof { .. },
                    ))) => {
                        assert_eq!(status, NodeStatus::Truncated);
                    }
                    _ => panic!("expected AMF reference failure"),
                }
            }
            assert!(report.tree.find_by_path("publishing_type[4]").is_none());
            assert_eq!(assert_unbound_argument(&report.tree, 4).status, status);
        }
    }

    type ReplyReport = wire_codec::InspectReport<RtmpS2CCommands, ChunkMessageError>;

    fn reply_paths(
        raw: &[u8],
        version: Version,
        kind: RtmpS2CCommandsType,
    ) -> [(ReplyReport, ChunkMessageResult<RtmpS2CCommands>); 2] {
        let typed = (version, kind);
        [
            (
                RtmpS2CCommands::inspect_slice_with(raw, version),
                RtmpS2CCommands::decode_with_exact(raw, version),
            ),
            (
                RtmpS2CCommands::inspect_slice_with(raw, typed),
                RtmpS2CCommands::decode_with_exact(raw, typed),
            ),
        ]
    }

    #[test]
    fn call_delegates_the_same_argument_after_typed_and_automatic_dispatch() {
        for version in [Version::Amf0, Version::Amf3] {
            for (name, label) in [
                ("_result", Some("Result")),
                ("_error", Some("Error")),
                ("verifyClient", None),
            ] {
                let mut raw = BytesMut::new();
                Value::write_str(name, &mut ByteWriter::new(&mut raw), version).unwrap();
                let end = raw.len();
                Value::write_number(2, &mut ByteWriter::new(&mut raw), version).unwrap();
                for (report, plain) in reply_paths(&raw, version, RtmpS2CCommandsType::Call) {
                    for parsed in [report.parsed, plain] {
                        assert!(matches!(parsed, Ok(RtmpS2CCommands::Call(reply))
                            if reply.command_name == name && reply.transaction_id == 2.0));
                    }
                    assert_delegated_string(
                        &report.tree,
                        "command_name[0]",
                        CallCommandResponse::F.command_name,
                        version,
                        &raw,
                        0..end,
                        label,
                    );
                }
            }
        }
    }

    #[test]
    fn other_reply_kinds_never_acquire_a_call_role() {
        use RtmpS2CCommandsType::{Connect, CreateStream, OnStatus};

        for (kind, raw) in [
            (
                Connect,
                &b"\x02\0\x07_result\0\x3f\xf0\0\0\0\0\0\0\x03\0\0\x09"[..],
            ),
            (
                CreateStream,
                &b"\x02\0\x07_result\0\x40\0\0\0\0\0\0\0\x05\0\x40\x08\0\0\0\0\0\0"[..],
            ),
            (
                OnStatus,
                &b"\x02\0\x08onStatus\0\0\0\0\0\0\0\0\0\x05\x03\
                \0\x05level\x02\0\x06status\0\x04code\x02\0\x01x\0\0\x09"[..],
            ),
        ] {
            let [automatic, typed] = reply_paths(raw, Version::Amf0, kind);
            assert_unbound_argument(&automatic.0.tree, 0);
            for (report, plain) in [automatic, typed] {
                for parsed in [report.parsed, plain] {
                    assert!(matches!(
                        (kind, parsed.unwrap()),
                        (Connect, RtmpS2CCommands::Connect(_))
                            | (CreateStream, RtmpS2CCommands::CreateStream(_))
                            | (OnStatus, RtmpS2CCommands::OnStatus(_))
                    ));
                }
                assert!(report.tree.diagnostics.is_empty());
                assert!(report.tree.find_by_path("amf0.string").is_some());
                assert!(report.tree.find_by_path("command_name[0]").is_none());
            }
        }
    }

    #[test]
    fn a_truncated_name_or_transaction_never_commits_the_call_role() {
        use amf_formats::errors::AmfError;
        use wire_codec::WireCodecError;

        // Every prefix ends inside the name or before the mandatory transaction id is complete.
        for (version, raw) in [
            (Version::Amf0, &b"\x02\0\x07_result\0\x40\0\0\0\0\0\0\0"[..]),
            (Version::Amf3, &b"\x06\x0f_result\x04\x02"[..]),
        ] {
            for end in 0..raw.len() {
                for (report, plain) in reply_paths(&raw[..end], version, RtmpS2CCommandsType::Call)
                {
                    for parsed in [report.parsed, plain] {
                        assert!(matches!(
                            parsed,
                            Err(ChunkMessageError::Amf(AmfError::Wire(
                                WireCodecError::UnexpectedEof { .. }
                            )))
                        ));
                    }
                    assert!(!report.tree.diagnostics.is_empty());
                    assert_unbound_argument(&report.tree, 0);
                    assert!(report.tree.find_by_path("command_name[0]").is_none());
                }
            }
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
        assert!(!format!("{reply:?} {reply}").contains("PRIVATE_"));
        let mut buf = BytesMut::new();
        let mut writer = ByteWriter::new(&mut buf);
        Value::write_number(0.0, &mut writer, version).unwrap();
        Value::write_null(&mut writer, version).unwrap();
        Value::write_str("PRIVATE_NAME", &mut writer, version).unwrap();
        for invalid in ["Live", "PRIVATE_MODE"] {
            let mut raw = buf.clone();
            Value::write_str(invalid, &mut ByteWriter::new(&mut raw), version).unwrap();
            let report = PublishCommand::inspect_slice_with(&raw, version);
            for parsed in [
                report.parsed,
                PublishCommand::decode_with_exact(&raw[..], version),
            ] {
                let error = parsed.unwrap_err();
                assert!(matches!(error, ChunkMessageError::UnexpectedAmfType { .. }));
                assert!(!format!("{error:?} {error}").contains("PRIVATE_"));
            }
            assert_unbound_argument(&report.tree, 4);
            assert!(report.tree.find_by_path("publishing_type[4]").is_none());
            assert!(
                report
                    .tree
                    .diagnostics
                    .iter()
                    .all(|d| !d.message.contains("PRIVATE_"))
            );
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
