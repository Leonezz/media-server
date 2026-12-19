use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{
    BitHit, BitPos, ByteReader, ByteWriter, FieldRole, NodeStatus, SyntaxTree, SyntaxValue,
    WireCodecError, WireDecode, WireEncode, WireInspect,
};
use yams_diagnostics::Diagnostic;

use super::{
    ex_audio_body::{AudioChannel, AudioChannelOrder, AudioMultichannelConfig, make_channel_masks},
    ex_audio_header::{AudioFourCC, AudioPacketType, ExAudioTagHeader},
};
use crate::{
    errors::FLVError,
    tag::{
        FLVTag, audio_tag_header::AudioTagHeader, enhanced::AvMultiTrackType,
        flv_tag_body::FLVTagBody,
    },
};

fn coverage(tree: &SyntaxTree, len: usize) {
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..len);
    assert!(tree.diagnostics.is_empty());
    for node in &tree.nodes {
        assert_eq!(node.status, NodeStatus::Ok);
        let mut pos = node.span.start;
        let mut visited = false;
        for child in tree.nodes.iter().filter(|n| n.parent == Some(node.id)) {
            if child.role() == FieldRole::Computed {
                assert_eq!(child.span.effective_bits, 0);
                continue;
            }
            assert_eq!(pos, child.span.start, "{}", child.name());
            assert!(child.span.end <= node.span.end);
            pos = child.span.end;
            visited = true;
        }
        if visited {
            assert_eq!(pos, node.span.end, "{}", node.name());
        }
    }
}

#[test]
fn enhanced_coded_frames_keep_packet_type_and_fourcc_at_the_original_tag_offsets() {
    for (fourcc, codec) in [(b".mp3", AudioFourCC::MP3), (b"ac-3", AudioFourCC::AC3)] {
        let mut bytes = vec![8, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0x91];
        bytes.extend_from_slice(fourcc);
        bytes.extend_from_slice(&[0x01, 0x02]);
        let raw = Bytes::from(bytes);
        let report = FLVTag::inspect_bytes(raw.clone());
        let plain = FLVTag::decode_exact(raw.clone()).unwrap();
        assert_eq!(plain.encode_to_bytes().unwrap(), raw);
        coverage(&report.tree, raw.len());
        let FLVTagBody::Audio {
            header: AudioTagHeader::Enhanced(header),
            body,
        } = report.parsed.unwrap().body_with_filter.body
        else {
            panic!("enhanced audio expected")
        };
        assert_eq!(body, raw.slice(16..));
        assert_eq!(header.packet_type, AudioPacketType::CodedFrames);
        assert_eq!(header.tracks[&0].codec, codec);
        let packet = report
            .tree
            .find_by_path("enhanced.flags.packet_type")
            .unwrap();
        assert_eq!(packet.value, SyntaxValue::UInt(1));
        assert_eq!(packet.span.start, BitPos::new(11, 4));
        assert_eq!(packet.span.end, BitPos::new(12, 0));
        let cc = report.tree.find_by_path("enhanced.four_cc").unwrap();
        assert_eq!(
            cc.value,
            SyntaxValue::UInt(u32::from_be_bytes(*fourcc).into())
        );
        assert_eq!(&raw[cc.span.byte_range()], fourcc);
        assert_eq!(
            report.tree.node_at_bit(BitPos::new(15, 7)),
            BitHit::Node(cc.id)
        );
        let (header, suffix) = ExAudioTagHeader::decode_prefix(raw.slice(11..)).unwrap();
        assert_eq!(header.encode_to_bytes().unwrap(), raw.slice(11..16));
        assert_eq!(suffix, body);
        for len in 0..5 {
            let input = raw.slice(11..11 + len);
            let report = ExAudioTagHeader::inspect_bytes(input.clone());
            for parsed in [ExAudioTagHeader::decode_exact(input), report.parsed] {
                assert!(matches!(
                    parsed,
                    Err(FLVError::Wire(WireCodecError::UnexpectedEof { .. }))
                ));
            }
            let field = report
                .tree
                .find_by_path(if len == 0 { "flags" } else { "four_cc" })
                .unwrap();
            assert_eq!(field.status, NodeStatus::Truncated);
            assert_eq!(report.tree.diagnostics[0].span, field.span);
        }
    }
    let bad = AudioTagHeader::inspect_slice(b"\x93ac-3");
    assert!(matches!(
        bad.parsed,
        Err(FLVError::UnknownAudioPacketType(3))
    ));
    assert_eq!(bad.tree.diagnostics[0].span.start, BitPos::new(0, 4));
}

#[test]
fn timestamp_modifier_owns_the_ui24_and_both_flag_nibbles() {
    let raw = &b"\x97\x02\x01\x02\x03\x01ac-3"[..];
    let report = ExAudioTagHeader::inspect_slice(raw);
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed.packet_mod_ex.timestamp_nano, Some(0x010203));
    assert_eq!(parsed.packet_type, AudioPacketType::CodedFrames);
    assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), raw);
    coverage(&report.tree, raw.len());
    for (field, value, start, end) in [
        (
            "timestamp_nano",
            0x010203,
            BitPos::new(2, 0),
            BitPos::new(5, 0),
        ),
        ("flags.mod_ex_type", 0, BitPos::new(5, 0), BitPos::new(5, 4)),
        ("flags.packet_type", 1, BitPos::new(5, 4), BitPos::new(6, 0)),
    ] {
        let node = report
            .tree
            .find_by_path(&format!("mod_ex[0].{field}"))
            .unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(value));
        assert_eq!((node.span.start, node.span.end), (start, end));
        assert_eq!(report.tree.node_at_bit(start), BitHit::Node(node.id));
    }
    for split in 0..=raw.len() {
        let mut input = std::collections::VecDeque::with_capacity(raw.len());
        input.resize(raw.len() - split, 0);
        input.extend(&raw[..split]);
        input.drain(..raw.len() - split);
        input.extend(&raw[split..]);
        let plain = ExAudioTagHeader::decode_exact(input).unwrap();
        assert_eq!(plain.encode_to_bytes().unwrap().as_ref(), raw);
    }
    for len in 0..raw.len() {
        let input = &raw[..len];
        let report = ExAudioTagHeader::inspect_slice(input);
        for result in [ExAudioTagHeader::decode_exact(input), report.parsed] {
            assert!(matches!(
                result,
                Err(FLVError::Wire(WireCodecError::UnexpectedEof { .. }))
            ));
        }
        let diagnostic = &report.tree.diagnostics[0];
        assert_eq!(diagnostic.span.end, BitPos::from_byte(len));
        assert_eq!(
            report.tree.get(diagnostic.node_id).unwrap().status,
            NodeStatus::Truncated
        );
    }
}

#[test]
fn invalid_timestamp_modifier_size_is_rejected_before_the_payload() {
    for (raw, size, field) in [
        (
            &b"\x97\x01\x01\x02\x01ac-3"[..],
            2,
            "mod_ex[0].mod_ex_data_size",
        ),
        (
            b"\x97\x03\x01\x02\x03\x04\x01ac-3",
            4,
            "mod_ex[0].mod_ex_data_size",
        ),
        (
            b"\x97\xff\x00\x03\x01\x02\x03\x04\x01ac-3",
            4,
            "mod_ex[0].mod_ex_data_size_extended",
        ),
    ] {
        let mut reader = ByteReader::new(raw);
        let (report, suffix) = ExAudioTagHeader::inspect_prefix(Bytes::copy_from_slice(raw));
        for result in [ExAudioTagHeader::decode(&mut reader), report.parsed] {
            assert!(
                matches!(result, Err(FLVError::InvalidAudioTimestampOffsetSize(actual)) if actual == size)
            );
        }
        assert_eq!(reader.into_inner(), &suffix[..]);
        assert_eq!(&suffix[..size], &[1, 2, 3, 4][..size]);
        let node = report.tree.find_by_path(field).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        assert_eq!(report.tree.diagnostics[0].span, node.span);
    }
}

#[test]
fn multitrack_rejects_duplicate_ids_before_consuming_the_second_payload() {
    for raw in [
        &b"\x95\x11.mp3\x07\x00\x00\x01A\x07\x00\x00\x01B"[..],
        &b"\x95\x21.mp3\x07\x00\x00\x01Aac-3\x07\x00\x00\x01B"[..],
    ] {
        let mut reader = ByteReader::new(raw);
        let (report, suffix) = ExAudioTagHeader::inspect_prefix(Bytes::copy_from_slice(raw));
        for result in [ExAudioTagHeader::decode(&mut reader), report.parsed] {
            assert!(matches!(result, Err(FLVError::DuplicateAudioTrackId(7))));
        }
        assert_eq!(reader.into_inner(), &suffix[..]);
        assert_eq!(suffix.as_ref(), b"\x00\x00\x01B");
        let first = report.tree.find_by_path("track[0].track_payload").unwrap();
        assert_eq!(&raw[first.span.byte_range()], b"A");
        let id = report.tree.find_by_path("track[1].track_id").unwrap();
        assert_eq!(id.status, NodeStatus::Invalid);
        assert_eq!(id.span.byte_range(), raw.len() - 5..raw.len() - 4);
        assert_eq!(report.tree.diagnostics[0].node_id, id.id);
        assert_eq!(report.tree.diagnostics[0].span, id.span);

        let mut unique = raw.to_vec();
        unique[raw.len() - 5] = 8;
        let report = ExAudioTagHeader::inspect_slice(&unique);
        coverage(&report.tree, unique.len());
        let header = report.parsed.unwrap();
        assert_eq!(header.tracks.len(), 2);
        assert_eq!(header.encode_to_bytes().unwrap().as_ref(), &unique[..]);
    }
}

#[test]
fn single_track_length_and_writer_reject_unrepresentable_tracks_without_data_loss() {
    let mut prefix = BytesMut::from(&b"prefix"[..]);
    let mut check_invalid = |header: &ExAudioTagHeader| {
        assert!(matches!(
            header.encoded_len(),
            Err(FLVError::InconsistentHeader(_))
        ));
        assert!(matches!(
            header.encode(&mut ByteWriter::new(&mut prefix)),
            Err(FLVError::InconsistentHeader(_))
        ));
        assert_eq!(&prefix[..], b"prefix");
    };
    let mut header =
        ExAudioTagHeader::single_track(AudioPacketType::CodedFrames, AudioFourCC::MP3, Some(1));
    header.tracks.insert(9, header.tracks[&0].clone());
    check_invalid(&header);
    header.track_type = Some(AvMultiTrackType::OneTrack);
    check_invalid(&header);
    header.tracks.remove(&0);
    let encoded = header.encode_to_bytes().unwrap();
    assert_eq!(encoded.len(), header.encoded_len().unwrap());
    assert_eq!(encoded.as_ref(), b"\x97\x02\x00\x00\x01\x05\x01.mp3\x09");
    header.track_type = None;
    check_invalid(&header);
    header.track_type = Some(AvMultiTrackType::OneTrack);
    header.tracks.get_mut(&9).unwrap().payload = Some(Bytes::from_static(b"lost"));
    check_invalid(&header);
}

#[test]
fn native_ui32_flags_map_in_ascending_speaker_order() {
    let raw = [1, 6, 0, 0, 6, 0x0f];
    let plain = AudioMultichannelConfig::decode_exact(&raw[..]).unwrap();
    let encoded = plain.encode_to_bytes().unwrap();
    assert_eq!(&encoded[..], &raw);
    let report = AudioMultichannelConfig::inspect_bytes(encoded);
    assert_eq!(report.parsed.unwrap(), plain);
    assert_eq!(plain.channel_order, AudioChannelOrder::Native);
    use AudioChannel::*;
    assert_eq!(
        plain.channel_mapping,
        [
            FrontLeft,
            FrontRight,
            FrontCenter,
            LowFrequency1,
            SideLeft,
            SideRight
        ]
    );
    assert_eq!(make_channel_masks(&plain.channel_mapping), 0x60f);
    coverage(&report.tree, raw.len());
    let left = report
        .tree
        .find_by_path("channel_mask.speaker[9].present")
        .unwrap();
    assert_eq!(left.value, SyntaxValue::Bool(true));
    assert_eq!(left.span.start, BitPos::new(4, 6));
    assert_eq!(
        report.tree.node_at_bit(left.span.start),
        BitHit::Node(left.id)
    );
    let last = report
        .tree
        .find_by_path("channel_mask.speaker[23].present")
        .unwrap();
    assert_eq!(last.value, SyntaxValue::Bool(false));
    assert_eq!(last.span.start, BitPos::new(3, 0));
}

#[test]
fn explicit_slots_and_unknown_positions_round_trip_without_reordering() {
    use AudioChannel::*;
    for (input, expected) in [
        (&[0u8, 2][..], vec![Unknown, Unknown]),
        (
            &[2u8, 4, 1, 0, 0xfe, 0xff][..],
            vec![FrontRight, FrontLeft, Unused, Unknown],
        ),
    ] {
        let plain = AudioMultichannelConfig::decode_exact(input).unwrap();
        assert_eq!(plain.channel_mapping, expected);
        assert_eq!(&plain.encode_to_bytes().unwrap()[..], input);
        let mut with_suffix = input.to_vec();
        with_suffix.push(0xaa);
        let (report, suffix) = AudioMultichannelConfig::inspect_prefix(with_suffix.clone().into());
        assert_eq!(report.parsed.unwrap(), plain);
        assert_eq!(&suffix[..], &[0xaa]);
        let (decoded, remaining) =
            AudioMultichannelConfig::decode_prefix(&with_suffix[..]).unwrap();
        assert_eq!(decoded, plain);
        assert_eq!(remaining, &suffix[..]);
        coverage(&report.tree, input.len());
        if plain.channel_order == AudioChannelOrder::Custom {
            let unknown = report
                .tree
                .find_by_path("channel[3].channel_mapping")
                .unwrap();
            assert_eq!(unknown.value, SyntaxValue::UInt(0xff));
            assert_eq!(unknown.span.byte_range(), 5..6);
            assert_eq!(
                report.tree.node_at_bit(BitPos::new(5, 3)),
                BitHit::Node(unknown.id)
            );
        }
        for result in [
            AudioMultichannelConfig::decode_exact(&with_suffix[..]),
            AudioMultichannelConfig::inspect_slice(&with_suffix).parsed,
        ] {
            assert!(matches!(
                result,
                Err(FLVError::Wire(WireCodecError::TrailingBytes(1)))
            ));
        }
    }
}

#[test]
fn malformed_channel_declarations_fail_on_the_relevant_field() {
    for (raw, path, code) in [
        (&[3u8][..], "channel_order", "flv.channel_order"),
        (&[0, 0][..], "channel_count", "flv.channel_count"),
        (&[1, 25][..], "channel_count", "flv.channel_count"),
        (
            &[2, 3, 0, 24, 1][..],
            "channel[1].channel_mapping",
            "flv.audio_channel",
        ),
        (
            &[1, 2, 1, 0, 0, 3][..],
            "channel_mask.reserved",
            "flv.reserved_channel_flags",
        ),
        (
            &[1, 2, 0, 0, 0, 1][..],
            "channel_mask",
            "flv.native_channel_count",
        ),
    ] {
        let mut reader = ByteReader::new(raw);
        let error = AudioMultichannelConfig::decode(&mut reader).unwrap_err();
        let (report, suffix) = AudioMultichannelConfig::inspect_prefix(Bytes::copy_from_slice(raw));
        let traced = report.parsed.unwrap_err();
        assert_eq!(error.diagnostic().unwrap().code(), code);
        assert_eq!(error.diagnostic(), traced.diagnostic());
        assert_eq!(reader.into_inner(), &suffix[..]);
        let field = report.tree.find_by_path(path).unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].node_id, field.id);
    }
    for raw in [[2, 4, 0, 1, 0xfe, 0xff], [1, 6, 0, 0, 6, 0x0f]] {
        for len in 0..raw.len() {
            let input = &raw[..len];
            let report = AudioMultichannelConfig::inspect_slice(input);
            for result in [AudioMultichannelConfig::decode_exact(input), report.parsed] {
                assert!(matches!(
                    result,
                    Err(FLVError::Wire(WireCodecError::UnexpectedEof { .. }))
                ));
            }
            let diagnostic = &report.tree.diagnostics[0];
            assert_eq!(
                report.tree.get(diagnostic.node_id).unwrap().status,
                NodeStatus::Truncated
            );
            assert_eq!(diagnostic.span.end, BitPos::from_byte(len));
            if len >= 2 {
                assert_eq!(
                    report.tree.find_by_path("channel_count").unwrap().value,
                    SyntaxValue::UInt(raw[1].into())
                );
            }
        }
    }
}

#[test]
fn unrepresentable_mappings_and_header_failures_preserve_the_output_prefix() {
    use AudioChannel::*;
    use AudioChannelOrder::*;
    let mut prefix = BytesMut::from(&b"previous"[..]);
    for (order, mapping) in [
        (Native, vec![FrontLeft, FrontLeft]),
        (Native, vec![FrontRight, FrontLeft]),
        (Native, vec![Unknown]),
        (Native, vec![Unused]),
        (Custom, vec![Unknown; 256]),
        (Unspecified, vec![FrontLeft]),
        (Unspecified, vec![]),
    ] {
        let config = AudioMultichannelConfig {
            channel_order: order,
            channel_mapping: mapping,
        };
        let err = config
            .encode(&mut ByteWriter::new(&mut prefix))
            .unwrap_err();
        assert!(matches!(
            err,
            FLVError::InvalidChannelMapping { .. } | FLVError::InvalidChannelCount { .. }
        ));
        assert_eq!(&prefix[..], b"previous");
    }
    let header = ExAudioTagHeader::default();
    let err = header
        .encode(&mut ByteWriter::new(&mut prefix))
        .unwrap_err();
    assert!(matches!(err, FLVError::InconsistentHeader(_)));
    assert_eq!(&prefix[..], b"previous");
}
