use tokio_util::bytes::Bytes;

use super::*;
use crate::chunk::{errors::ChunkMessageError, reader::Reader};
use crate::commands::{RtmpS2CCommands, RtmpStatusCode, RtmpStatusLevel};

fn read_server_command(mut wire: BytesMut) -> RtmpS2CCommands {
    let mut reader = Reader::new();
    let message = loop {
        let step = reader.read_chunk(&mut wire, false).unwrap().unwrap();
        if let Some((message, _)) = step.completed {
            break message;
        }
    };
    assert!(wire.is_empty());
    let RtmpChunkMessageBody::RtmpUserMessage(body) = message.chunk_message_body else {
        panic!("expected a user message");
    };
    let RtmpUserMessageBody::S2Command(command) = *body else {
        panic!("expected a server command");
    };
    command
}

#[test]
fn call_error_preserves_the_transaction_and_sends_only_the_status_code() {
    let mut writer = Writer::new();
    writer
        .write_call_error(7.0, RtmpStatusCode::PublishBadName)
        .unwrap();
    let RtmpS2CCommands::Call(reply) = read_server_command(writer.take_bytes()) else {
        panic!("expected an RPC reply");
    };
    assert_eq!(reply.command_name, "_error");
    assert_eq!(reply.transaction_id, 7.0);
    assert!(reply.command_object.is_none());
    let response = reply.response.unwrap();
    assert_eq!(response.len(), 1);
    assert_eq!(
        response["code"].try_as_str(),
        Some("NetStream.Publish.BadName")
    );
}

#[test]
fn on_status_extensions_cannot_replace_the_response_fields() {
    use amf_formats::Version::Amf0;

    let mut writer = Writer::new();
    let fields = [
        ("level", "error"),
        ("code", "other"),
        ("description", "other"),
        ("tcUrl", "rtmp://new/live"),
    ]
    .map(|(key, value)| (key.into(), amf_formats::string(value, Amf0)));
    writer
        .write_on_status_response(
            RtmpStatusLevel::Status,
            RtmpStatusCode::ConnectReconnectRequest,
            "reconnect",
            Amf0,
            Some(fields.into()),
        )
        .unwrap();
    let RtmpS2CCommands::OnStatus(status) = read_server_command(writer.take_bytes()) else {
        panic!("expected onStatus");
    };
    for (key, value) in [
        ("level", "status"),
        ("code", "NetConnection.Connect.ReconnectRequest"),
        ("description", "reconnect"),
        ("tcUrl", "rtmp://new/live"),
    ] {
        assert_eq!(status.info_object[key].try_as_str(), Some(value), "{key}");
    }
}

#[test]
fn rejected_length_leaves_the_wire_and_compression_state_unchanged() {
    let mut writer = Writer::new();
    writer.write_video(Bytes::from_static(b"first"), 0).unwrap();
    let previous = writer.buffer().to_vec();
    let written = writer.get_bytes_written();
    assert!(matches!(
        writer.write_video(Bytes::from(vec![0; 0x100_0000]), 99),
        Err(ChunkMessageError::Wire(
            wire_codec::WireCodecError::LengthOverflow {
                value: 0x100_0000,
                max: 0xFF_FFFF,
            }
        ))
    ));
    assert_eq!(writer.buffer(), previous);
    assert_eq!(writer.get_bytes_written(), written);
    writer.write_video(Bytes::from_static(b"again"), 0).unwrap();
    assert_eq!(writer.buffer()[previous.len()] >> 6, 3);
}

#[test]
fn writer_header_compression_and_non_monotonic_rollback_roundtrip() {
    let mut writer = Writer::new();
    let mut reader = Reader::new();
    writer
        .write_set_chunk_size(ChunkSize::try_from(64).unwrap())
        .unwrap();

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
        match reader.read_chunk(&mut wire, false) {
            Ok(Some(crate::chunk::reader::InboundChunkStep {
                completed: Some((msg, _)),
                ..
            })) => match msg.chunk_message_body {
                RtmpChunkMessageBody::ProtocolControl(ProtocolControlMessage::SetChunkSize(s)) => {
                    reader.set_chunk_size(s.chunk_size);
                }
                RtmpChunkMessageBody::RtmpUserMessage(_) => {
                    decoded_ts.push(msg.header.timestamp);
                }
                _ => {}
            },
            Ok(None) => break,
            Ok(Some(crate::chunk::reader::InboundChunkStep {
                completed: None, ..
            })) => {}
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
    let size = ChunkSize::try_from(4).unwrap();
    writer.write_set_chunk_size(size).unwrap();
    let mut wire = writer.take_bytes();
    assert!(reader.read_chunk(&mut wire, false).unwrap().is_some());
    reader.set_chunk_size(size);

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
fn chunk_size_preserves_all_31_bits_and_only_caps_the_effective_size() {
    use crate::{flow_control::RtmpFlowControl, protocol_control::SetChunkSize};
    use wire_codec::{
        BitHit, BitPos, BitSpan, NodeStatus, SyntaxValue, WireCodecError, WireDecode, WireEncode,
        WireInspect,
    };

    for value in [1u32, 0xff_ffff, 0x100_0000, 0x7fff_ffff] {
        let raw = value.to_be_bytes();
        let size = SetChunkSize::decode_exact(&raw[..]).unwrap();
        let report = SetChunkSize::inspect_slice(&raw);
        assert_eq!(report.parsed.unwrap().chunk_size, size.chunk_size);
        let field = report.tree.find_by_path("chunk_size").unwrap();
        assert_eq!(field.value, SyntaxValue::UInt(u64::from(value)));
        assert_eq!(field.span, BitSpan::from_byte_range(0, 4));
        assert_eq!(
            report.tree.node_at_bit(BitPos::new(3, 7)),
            BitHit::Node(field.id)
        );
        assert_eq!(size.chunk_size.get(), value);
        assert_eq!(size.encode_to_vec().unwrap(), raw);
        let mut writer = Writer::new();
        writer.write_set_chunk_size(size.chunk_size).unwrap();
        assert!(writer.buffer().ends_with(&raw));
        let effective = value.min(0xff_ffff);
        assert_eq!(writer.chunk_size, effective as usize);
        let mut flow = RtmpFlowControl::new(ChunkSize::INITIAL);
        flow.handle_protocol_control(
            ProtocolControlMessage::SetChunkSize(size),
            &mut Reader::new(),
            &mut writer,
        )
        .unwrap();
        assert_eq!(flow.in_chunk_size.get(), value);
        assert_eq!(flow.in_chunk_size.effective(), effective as usize);
        assert_eq!(flow.out_chunk_size, ChunkSize::INITIAL);
    }
    for available in 0..4 {
        let bytes = &[0x7f, 0xff, 0xff, 0xff][..available];
        let report = SetChunkSize::inspect_slice(bytes);
        for result in [SetChunkSize::decode_exact(bytes), report.parsed] {
            assert!(matches!(
                result,
                Err(ChunkMessageError::Wire(
                    WireCodecError::UnexpectedEof { .. }
                ))
            ));
        }
        let field = report.tree.find_by_path("chunk_size").unwrap();
        assert_eq!(field.status, NodeStatus::Truncated);
        assert_eq!(
            report.tree.diagnostics[0].span.end,
            BitPos::from_byte(available)
        );
    }
    for value in [0u32, 0x8000_0000, 0x8000_0001, u32::MAX] {
        let report = SetChunkSize::inspect_slice(&value.to_be_bytes());
        assert!(matches!(report.parsed, Err(ChunkMessageError::InvalidChunkSize(n)) if n == value));
        assert_eq!(
            report.tree.find_by_path("chunk_size").unwrap().status,
            NodeStatus::Invalid
        );
        assert!(matches!(
            SetChunkSize::decode_exact(&value.to_be_bytes()[..]),
            Err(ChunkMessageError::InvalidChunkSize(n)) if n == value
        ));
        let mut writer = Writer::new();
        writer
            .write_set_chunk_size(ChunkSize::try_from(4).unwrap())
            .unwrap();
        let prefix = writer.buffer().to_vec();
        let result = ChunkSize::try_from(value).and_then(|size| writer.write_set_chunk_size(size));
        assert!(matches!(result, Err(ChunkMessageError::InvalidChunkSize(n)) if n == value));
        assert_eq!(writer.buffer(), prefix);
        assert_eq!(writer.get_bytes_written(), prefix.len() as u64);
        assert_eq!(writer.chunk_size, 4);
    }
}

fn control_chunk(message_type_id: u8, chunk_message_body: RtmpChunkMessageBody) -> ChunkMessage {
    ChunkMessage {
        header: ChunkMessageCommonHeader {
            basic_header: ChunkBasicHeader::new(0, 2).unwrap(),
            timestamp: 0,
            message_length: 0,
            message_type_id,
            message_stream_id: 0,
            extended_timestamp_enabled: false,
        },
        chunk_message_body,
    }
}

fn assert_control_rejected(message: ChunkMessage) -> ChunkMessageError {
    let mut writer = Writer::new();
    writer.write_window_ack_size_message(100).unwrap();
    let prefix = writer.buffer().to_vec();
    let mut observed = 0;
    let error = writer
        .write_observed(message, amf_formats::Version::Amf0, Some(|_| observed += 1))
        .unwrap_err();
    assert_eq!(observed, 0);
    assert_eq!(writer.buffer(), prefix);
    assert_eq!(writer.get_bytes_written(), prefix.len() as u64);
    assert_eq!(writer.chunk_size, ChunkSize::INITIAL.effective());

    // CSID 2 must still inherit its type and length from the first window message.
    writer.write_window_ack_size_message(200).unwrap();
    assert_eq!(&writer.buffer()[prefix.len()..], &[0xc2, 0, 0, 0, 200]);
    writer.write_video(Bytes::from_static(b"abc"), 0).unwrap();
    let mut wire = writer.take_bytes();
    let mut reader = Reader::new();
    for (type_id, bytes) in [
        (5, &100u32.to_be_bytes()[..]),
        (5, &200u32.to_be_bytes()),
        (9, b"abc"),
    ] {
        let (message, payload) = reader
            .read_s2c_step(&mut wire, &HashMap::new(), true)
            .unwrap()
            .unwrap()
            .completed
            .unwrap();
        assert_eq!(message.header.message_type_id, type_id);
        assert_eq!(payload.unwrap(), bytes);
    }
    assert!(wire.is_empty());
    error
}

#[test]
fn mismatched_control_types_leave_output_and_compression_unchanged() {
    use crate::{
        protocol_control::{Acknowledgement, SetChunkSize},
        user_control::UserControlEvent,
    };
    use yams_diagnostics::Diagnostic;

    let set_size = || {
        RtmpChunkMessageBody::ProtocolControl(ProtocolControlMessage::SetChunkSize(SetChunkSize {
            chunk_size: ChunkSize::try_from(1).unwrap(),
        }))
    };
    let ack = RtmpChunkMessageBody::ProtocolControl(ProtocolControlMessage::Ack(Acknowledgement {
        sequence_number: 0,
    }));
    let video = RtmpChunkMessageBody::RtmpUserMessage(Box::new(RtmpUserMessageBody::Video {
        payload: Bytes::from_static(&[0, 0, 0, 1]),
    }));
    let user_control =
        RtmpChunkMessageBody::UserControl(UserControlEvent::StreamBegin { stream_id: 1 });
    for (type_id, body, expected) in [
        (3, set_size(), Some(1)),
        (1, ack, Some(3)),
        (9, set_size(), Some(1)),
        (1, video, None),
        (1, user_control, None),
    ] {
        let error = assert_control_rejected(control_chunk(type_id, body));
        assert!(matches!(
            error,
            ChunkMessageError::ProtocolControlTypeMismatch { header_type, body_control_type }
                if header_type == type_id && body_control_type == expected
        ));
        assert_eq!(
            error.diagnostic().unwrap().code(),
            "rtmp.control_type_mismatch"
        );
    }
}

#[test]
fn invalid_control_routes_do_not_switch_chunk_size_or_notify_observers() {
    use crate::protocol_control::SetChunkSize;
    use yams_diagnostics::Diagnostic;

    for (csid, message_stream_id) in [(3, 0), (2, 1), (320, u32::MAX)] {
        let mut message = control_chunk(
            1,
            RtmpChunkMessageBody::ProtocolControl(ProtocolControlMessage::SetChunkSize(
                SetChunkSize {
                    chunk_size: ChunkSize::try_from(1).unwrap(),
                },
            )),
        );
        message.header.basic_header = ChunkBasicHeader::new(0, csid).unwrap();
        message.header.message_stream_id = message_stream_id;
        let error = assert_control_rejected(message);
        assert!(matches!(
            error,
            ChunkMessageError::InvalidControlRoute {
                csid: actual_csid,
                message_stream_id: actual_stream,
            } if (actual_csid, actual_stream) == (csid, message_stream_id)
        ));
        assert_eq!(
            error.diagnostic().unwrap().code(),
            "rtmp.invalid_control_route"
        );
    }
}

#[test]
fn generic_writer_applies_chunk_size_after_the_last_control_byte() {
    use crate::protocol_control::SetChunkSize;
    use wire_codec::WireDecode;

    let mut writer = Writer::new();
    let message = SetChunkSize::decode_exact(&[0u8, 0, 0, 1][..]).unwrap();
    writer
        .write(
            control_chunk(
                1,
                RtmpChunkMessageBody::ProtocolControl(ProtocolControlMessage::SetChunkSize(
                    message,
                )),
            ),
            amf_formats::Version::Amf0,
        )
        .unwrap();
    assert_eq!(writer.take_bytes().len(), 16);
    writer.write_video(Bytes::from_static(b"abc"), 0).unwrap();
    // First chunk has a 12-byte header, followed by two format-3 continuations.
    let bytes = writer.take_bytes();
    assert_eq!(bytes.len(), 12 + 3 + 2);
    assert_eq!(&bytes[12..], b"a\xc6b\xc6c");
}

#[test]
fn chunk_size_changes_take_effect_after_the_control_message() {
    let mut writer = Writer::new();
    let mut reader = Reader::new();
    for size in [1, 8] {
        let size = ChunkSize::try_from(size).unwrap();
        writer.write_set_chunk_size(size).unwrap();
        let mut wire = writer.take_bytes();
        loop {
            match reader.read_chunk(&mut wire, false) {
                Ok(Some(crate::chunk::reader::InboundChunkStep {
                    completed: None, ..
                })) => continue,
                Ok(Some(crate::chunk::reader::InboundChunkStep {
                    completed: Some((msg, _)),
                    ..
                })) => {
                    assert!(
                        matches!(msg.chunk_message_body, RtmpChunkMessageBody::ProtocolControl(ProtocolControlMessage::SetChunkSize(value)) if value.chunk_size == size)
                    );
                    reader.set_chunk_size(size);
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
            reader.read_chunk(&mut captured, false),
            Ok(Some(crate::chunk::reader::InboundChunkStep {
                completed: None,
                ..
            }))
        ));
        let decoded = reader
            .read_chunk(&mut captured, false)
            .unwrap()
            .unwrap()
            .completed
            .unwrap()
            .0;
        assert_eq!(decoded.header.basic_header.chunk_stream_id(), csid);
        assert_eq!(decoded.header.message_length, 130);
        assert!(captured.is_empty());
    }
}
