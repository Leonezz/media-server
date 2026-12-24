use tokio_util::bytes::Bytes;

use super::*;
use crate::chunk::{errors::ChunkMessageError, reader::Reader};
use crate::protocol_control::ProtocolControlMessage;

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
        match reader.read_chunk(&mut wire, false) {
            Ok(Some(crate::chunk::reader::InboundChunkStep {
                completed: Some((msg, _)),
                ..
            })) => match msg.chunk_message_body {
                RtmpChunkMessageBody::ProtocolControl(ProtocolControlMessage::SetChunkSize(s)) => {
                    reader.set_chunk_size(s.chunk_size as usize);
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
    writer.write_set_chunk_size(4).unwrap();
    let mut wire = writer.take_bytes();
    assert!(reader.read_chunk(&mut wire, false).unwrap().is_some());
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
fn chunk_size_preserves_all_31_bits_and_only_caps_the_effective_size() {
    use crate::{flow_control::RtmpFlowControl, protocol_control::SetChunkSize};
    use wire_codec::{WireDecode, WireEncode, WireInspect};

    for value in [1u32, 0xff_ffff, 0x100_0000, 0x7fff_ffff] {
        let raw = value.to_be_bytes();
        let size = SetChunkSize::decode_exact(&raw[..]).unwrap();
        assert_eq!(size.chunk_size, value);
        assert_eq!(size.encode_to_vec().unwrap(), raw);
        let mut writer = Writer::new();
        writer.write_set_chunk_size(value).unwrap();
        assert!(writer.buffer().ends_with(&raw));
        let effective = value.min(0xff_ffff);
        assert_eq!(writer.chunk_size, effective as usize);
        let mut flow = RtmpFlowControl::new(128);
        flow.handle_protocol_control(
            ProtocolControlMessage::SetChunkSize(size),
            &mut Reader::new(),
            &mut writer,
        )
        .unwrap();
        assert_eq!(flow.in_chunk_size, effective);
    }
    for value in [0u32, 0x8000_0000, 0x8000_0001, u32::MAX] {
        let report = SetChunkSize::inspect_slice(&value.to_be_bytes());
        assert!(matches!(report.parsed, Err(ChunkMessageError::InvalidChunkSize(n)) if n == value));
        assert_eq!(
            report.tree.find_by_path("chunk_size").unwrap().status,
            wire_codec::NodeStatus::Invalid
        );
        assert!(
            SetChunkSize { chunk_size: value }
                .encode_to_bytes()
                .is_err()
        );
        let mut writer = Writer::new();
        let initial = writer.chunk_size;
        assert!(writer.write_set_chunk_size(value).is_err());
        assert!(writer.buffer().is_empty());
        assert_eq!(writer.chunk_size, initial);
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
