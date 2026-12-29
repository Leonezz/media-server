use std::collections::VecDeque;

use bytes::{Bytes, BytesMut};
use wire_codec::{
    BitCoding, BitHit, BitPos, BitSpan, ByteReader, ByteWriter, FieldQuantity, FieldRole,
    NodeStatus, PayloadProgress, RefOrigin, RefRole, SyntaxNode, SyntaxTree, SyntaxValue,
    WireCodecError, WireDecode, WireDecodeWith, WireEncode, WireInspect, WireInspectWith,
};
use yams_diagnostics::Diagnostic;

use crate::{
    errors::FLVError,
    tag::{
        FLVTag,
        enhanced::{AvMultiTrackType, coverage},
        flv_tag_body::FLVTagBody,
        video_tag_header::{FrameTypeFLV, VideoCommand, VideoTagHeader},
        video_tag_header_info::VideoTagHeaderWithoutMultiTrack,
    },
};

use super::ex_video_header::{ExVideoTagHeader, VideoFourCC, VideoModifiers, VideoPacketType};

const ONE_TRACK: &[u8] = b"\x97\x02\0\0\x05\x06\x03avc1\x07";

fn field<'a>(tree: &'a SyntaxTree, path: &str) -> &'a SyntaxNode {
    tree.find_by_path(path)
        .unwrap_or_else(|| panic!("missing {path}\n{tree}"))
}

fn round_trip(raw: &[u8]) -> (ExVideoTagHeader, SyntaxTree) {
    let report = ExVideoTagHeader::inspect_slice(raw);
    let header = report.parsed.unwrap();
    assert_eq!(ExVideoTagHeader::decode_exact(raw).unwrap(), header);
    assert_eq!(header.encoded_len().unwrap(), raw.len());
    assert_eq!(header.encode_to_bytes().unwrap().as_ref(), raw);
    coverage(&report.tree, raw.len());
    (header, report.tree)
}

#[test]
fn video_tag_keeps_every_discriminator_and_timestamp_at_original_bits() {
    let raw = Bytes::from_static(b"\x09\0\0\x0e\0\0\0\0\0\0\0\x97\x02\0\0\x05\x06\x03avc1\x07AB");
    let report = FLVTag::inspect_bytes(raw.clone());
    let tree = &report.tree;
    coverage(tree, raw.len());
    for tag in [
        FLVTag::decode_exact(raw.clone()).unwrap(),
        report.parsed.unwrap(),
    ] {
        assert_eq!(tag.encode_to_bytes().unwrap(), raw);
        let FLVTagBody::Video {
            header: VideoTagHeader::Enhanced(header),
            body,
        } = tag.body_with_filter.body
        else {
            panic!("expected enhanced video")
        };
        assert_eq!(header.frame_type, FrameTypeFLV::KeyFrame);
        assert_eq!(header.packet_type, VideoPacketType::CodedFramesX);
        assert_eq!(header.timestamp_nano(), Some(5));
        assert_eq!(header.track_type, Some(AvMultiTrackType::OneTrack));
        assert_eq!(header.tracks[&7].codec, VideoFourCC::AVC);
        assert_eq!(header.tracks[&7].composition_time, None);
        assert_eq!(header.tracks[&7].payload, None);
        assert_eq!(body.as_ptr(), raw[23..].as_ptr());
        assert_eq!(body.as_ref(), b"AB");
    }

    let enhanced = field(tree, "body_with_filter.body.enhanced");
    assert_eq!(enhanced.role(), FieldRole::Scope);
    assert_eq!(enhanced.desc.key, "flv-formats/video_tag_header@2.enhanced");
    assert_eq!(&raw[enhanced.span.byte_range()], ONE_TRACK);
    let flag = field(tree, "enhanced.flags.is_ex_header");
    assert_eq!(flag.value, SyntaxValue::Bool(true));
    assert_eq!(flag.role(), FieldRole::Transient);
    assert_eq!(flag.coding, BitCoding::Flag);
    assert_eq!(flag.span.start, BitPos::new(11, 0));
    assert_eq!(flag.span.end, BitPos::new(11, 1));
    assert_eq!(tree.node_at_bit(flag.span.start), BitHit::Node(flag.id));
    for (path, start, width, code, label) in [
        ("flags.frame_type", 1, 3, 1, "KeyFrame"),
        ("flags.packet_type", 4, 4, 7, "ModEx"),
        (
            "mod_ex[0].flags.mod_ex_type",
            40,
            4,
            0,
            "TimestampOffsetNano",
        ),
        ("mod_ex[0].flags.packet_type", 44, 4, 6, "Multitrack"),
        ("multitrack_flags.multi_track_type", 48, 4, 0, "OneTrack"),
        ("multitrack_flags.packet_type", 52, 4, 3, "CodedFramesX"),
    ] {
        let node = field(tree, &format!("enhanced.{path}"));
        assert_eq!(node.span.start, BitPos::from_total_bits(11, start));
        assert_eq!(node.span.end, BitPos::from_total_bits(11, start + width));
        assert_eq!(node.coding, BitCoding::Bits(width as u8));
        assert_eq!(node.value, SyntaxValue::UInt(code));
        assert_eq!(node.value_info().unwrap().label, label);
        for bit in start..start + width {
            assert_eq!(
                tree.node_at_bit(BitPos::from_total_bits(11, bit)),
                BitHit::Node(node.id)
            );
        }
    }
    let nano = field(tree, "enhanced.mod_ex[0].timestamp_nano");
    assert_eq!(nano.span, BitSpan::from_byte_range(13, 16));
    assert_eq!(nano.coding, BitCoding::BytesBe(3));
    assert_eq!(&raw[nano.span.byte_range()], b"\0\0\x05");
    assert_eq!(tree.node_at_bit(BitPos::new(15, 7)), BitHit::Node(nano.id));
    assert_eq!(field(tree, "enhanced.mod_ex[0]").index, Some(0));
    assert_eq!(
        field(tree, "enhanced.mod_ex[0].flags.mod_ex_type").role(),
        FieldRole::Transient
    );
    assert_eq!(
        field(tree, "enhanced.multitrack_flags.multi_track_type").role(),
        FieldRole::Stored
    );
    let inner = field(tree, "enhanced.multitrack_flags.packet_type");
    assert_eq!(inner.role(), FieldRole::Stored);
    assert_eq!(
        inner.desc.key,
        "flv-formats/ex_video_tag_header@2.packet_type"
    );
    for path in [
        "enhanced.flags.packet_type",
        "enhanced.mod_ex[0].flags.packet_type",
    ] {
        let wrapper = field(tree, path);
        assert_eq!(wrapper.desc.key, inner.desc.key);
        assert_ne!(wrapper.id, inner.id);
    }
    assert!(
        inner
            .semantics()
            .sources()
            .any(|(origin, r)| origin == RefOrigin::Value
                && r.spec == &media_standards::ENHANCED_RTMP_V1
                && r.clause == Some("Table 4")
                && r.role == RefRole::ValueTable)
    );
    assert!(inner.semantics().sources().any(|(_, r)|
        r.spec == &media_standards::ENHANCED_RTMP_V2 && r.role == RefRole::Syntax));
    for node in [flag, field(tree, "enhanced.flags.frame_type")] {
        assert!(
            node.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::ENHANCED_RTMP_V1
                    && r.clause == Some("Table 4")
                    && r.role == RefRole::Syntax)
        );
        assert!(
            node.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::ENHANCED_RTMP_V2 && r.role == RefRole::Syntax)
        );
    }
}

#[test]
fn supplied_first_byte_is_validated_but_never_mapped_onto_the_suffix() {
    let raw = Bytes::from([ONE_TRACK, b"payload"].concat());
    let (full, suffix) = ExVideoTagHeader::inspect_prefix(raw.clone());
    let expected = full.parsed.unwrap();
    assert_eq!(&suffix[..], b"payload");
    let (plain, left) = ExVideoTagHeader::decode_prefix(raw.clone()).unwrap();
    assert_eq!((plain, left), (expected.clone(), suffix.clone()));
    let tail = raw.slice(1..);
    let (ctx, rest) = ExVideoTagHeader::inspect_prefix_with(tail.clone(), raw[0]);
    let (plain, left) = ExVideoTagHeader::decode_with_prefix(tail.clone(), raw[0]).unwrap();
    assert_eq!(plain, expected);
    assert_eq!(ctx.parsed.unwrap(), expected);
    assert_eq!(rest, suffix);
    assert_eq!(left, suffix);
    coverage(&ctx.tree, ONE_TRACK.len() - 1);
    assert!(
        !ctx.tree
            .nodes
            .iter()
            .any(|n| n.name() == "is_ex_header" || n.name() == "frame_type")
    );
    assert_eq!(
        field(&ctx.tree, "mod_ex[0].timestamp_nano")
            .span
            .byte_range(),
        1..4
    );
    assert_eq!(
        field(&ctx.tree, "multitrack_flags.packet_type").span.start,
        BitPos::new(5, 4)
    );
    for result in [
        ExVideoTagHeader::decode_exact(raw.clone()),
        ExVideoTagHeader::inspect_bytes(raw).parsed,
        ExVideoTagHeader::decode_with_exact(tail.clone(), ONE_TRACK[0]),
        ExVideoTagHeader::inspect_bytes_with(tail.clone(), ONE_TRACK[0]).parsed,
    ] {
        assert!(matches!(
            result,
            Err(FLVError::Wire(WireCodecError::TrailingBytes(7)))
        ));
    }
    for (header, code) in [
        (0x17, "flv.missing_ex_video_header_flag"),
        (0x80, "flv.frame_type"),
        (0x9f, "flv.video_packet_type"),
    ] {
        let mut reader = ByteReader::new(tail.clone());
        let plain = ExVideoTagHeader::decode_with(&mut reader, header).unwrap_err();
        let (ctx, rest) = ExVideoTagHeader::inspect_prefix_with(tail.clone(), header);
        assert_eq!(plain.diagnostic().unwrap().code(), code);
        assert_eq!(ctx.parsed.unwrap_err().diagnostic(), plain.diagnostic());
        assert_eq!(rest, tail);
        assert_eq!(reader.into_inner(), tail);
        assert_eq!(ctx.tree.root().unwrap().span.wire_bits(), 0);
    }
}

#[test]
fn repeated_modifiers_keep_nonminimal_lengths_extra_bytes_and_explicit_zero() {
    let raw = b"\x97\x03\x0f\x42\x3fZ\x07\xff\0\x02\0\0\0\x03hvc1";
    let (header, tree) = round_trip(raw);
    assert_eq!(header.packet_mod_ex.entries().len(), 2);
    assert_eq!(header.packet_mod_ex.entries()[0].timestamp_nano(), 999_999);
    assert_eq!(header.timestamp_nano(), Some(0));
    assert_eq!(
        field(&tree, "mod_ex[0].timestamp_nano").span.byte_range(),
        2..5
    );
    let extra = field(&tree, "mod_ex[0].extension");
    assert!(extra.is_opaque());
    assert_eq!(&raw[extra.span.byte_range()], b"Z");
    assert_eq!(
        field(&tree, "mod_ex[0].flags.packet_type").value,
        SyntaxValue::UInt(7)
    );
    assert_eq!(
        field(&tree, "mod_ex[1].mod_ex_data_size").value,
        SyntaxValue::UInt(255)
    );
    let size = field(&tree, "mod_ex[1].mod_ex_data_size_extended");
    assert_eq!(size.span.byte_range(), 8..10);
    assert_eq!(size.value, SyntaxValue::UInt(2));
    assert_eq!(
        field(&tree, "mod_ex[1].timestamp_nano").span.byte_range(),
        10..13
    );
    assert_eq!(
        field(&tree, "mod_ex[1].flags.packet_type").value,
        SyntaxValue::UInt(3)
    );
    for split in 0..=raw.len() {
        let mut chunks = VecDeque::with_capacity(raw.len());
        chunks.resize(raw.len() - split, 0);
        chunks.extend(&raw[..split]);
        chunks.drain(..raw.len() - split);
        chunks.extend(&raw[split..]);
        assert_eq!(ExVideoTagHeader::decode_exact(chunks).unwrap(), header);
    }
    let (command, _) = round_trip(b"\xd7\x02\0\0\x01\0\x01");
    assert_eq!(command.video_command, Some(VideoCommand::EndSeek));
    assert!(command.tracks.is_empty());
    let (command, _) = round_trip(b"\xd6\0");
    assert_eq!(command.video_command, Some(VideoCommand::StartSeek));
    assert_eq!(command.track_type, None);
    let (metadata, _) = round_trip(b"\xd4hvc1");
    assert_eq!(metadata.video_command, None);
    assert_eq!(metadata.packet_type, VideoPacketType::Metadata);
    assert_eq!(metadata.timestamp_nano(), None);
}

#[test]
fn pooled_modifier_extensions_keep_their_own_boundaries() {
    let raw = b"\x97\x03\0\0\x01A\x07\x02\0\0\x02\x07\xff\0\x04\0\0\x03BC\x03avc1";
    let (header, _) = round_trip(raw);
    let modifiers = &header.packet_mod_ex;
    assert_eq!(
        modifiers
            .iter()
            .map(|(item, extra)| (item.timestamp_nano(), extra))
            .collect::<Vec<_>>(),
        [(1, &b"A"[..]), (2, b""), (3, b"BC")]
    );
    assert_eq!(modifiers.iter().nth(2).unwrap().1, b"BC");
}

#[test]
fn modifier_length_limits_keep_the_full_extension_and_next_nibble() {
    for (prefix, len) in [(&b"\xfe"[..], 255), (b"\xff\xff\xff", 65_536)] {
        let mut raw = vec![0x97];
        raw.extend_from_slice(prefix);
        let start = raw.len();
        raw.extend_from_slice(b"\0\0\x05");
        raw.resize(start + len, 0x77);
        raw.extend_from_slice(b"\x03avc1");
        let (header, tree) = round_trip(&raw);
        assert_eq!(header.timestamp_nano(), Some(5));
        let extra = field(&tree, "mod_ex[0].extension");
        assert_eq!(extra.span.byte_range(), start + 3..start + len);
        let next = field(&tree, "mod_ex[0].flags.packet_type");
        assert_eq!(next.span.start, BitPos::new((start + len) as u32, 4));
        assert_eq!(next.value, SyntaxValue::UInt(3));
    }
}

fn failure(raw: &[u8], committed: usize, path: &str, status: NodeStatus) -> (FLVError, SyntaxTree) {
    let mut reader = ByteReader::new(raw);
    let plain = ExVideoTagHeader::decode(&mut reader).unwrap_err();
    let (report, suffix) = ExVideoTagHeader::inspect_prefix(Bytes::copy_from_slice(raw));
    let traced = report.parsed.unwrap_err();
    assert_eq!(reader.into_inner(), &raw[committed..], "{path}");
    assert_eq!(suffix.as_ref(), &raw[committed..], "{path}");
    match (&plain, &traced) {
        (
            FLVError::Wire(WireCodecError::UnexpectedEof {
                needed: a,
                remaining: b,
                unit: u,
                ..
            }),
            FLVError::Wire(WireCodecError::UnexpectedEof {
                needed: c,
                remaining: d,
                unit: v,
                ..
            }),
        ) => {
            assert_eq!((a, b, u), (c, d, v));
            assert_eq!(status, NodeStatus::Truncated);
        }
        _ => {
            assert_eq!(plain.diagnostic(), traced.diagnostic());
            assert_eq!(status, NodeStatus::Invalid);
        }
    }
    let node = field(&report.tree, path);
    assert_eq!(node.status, status);
    assert_eq!(report.tree.diagnostics.len(), 1);
    assert_eq!(report.tree.diagnostics[0].node_id, node.id);
    assert_eq!(report.tree.diagnostics[0].span, node.span);
    if raw
        .first()
        .is_some_and(|byte| byte & ExVideoTagHeader::IS_EX_HEADER_BIT != 0)
    {
        let mut reader = ByteReader::new(raw);
        let err = VideoTagHeader::decode(&mut reader).unwrap_err();
        let (outer, rest) = VideoTagHeader::inspect_prefix(Bytes::copy_from_slice(raw));
        assert_eq!(err.diagnostic(), plain.diagnostic());
        assert_eq!(outer.parsed.unwrap_err().diagnostic(), traced.diagnostic());
        assert_eq!(reader.into_inner(), &raw[committed..]);
        assert_eq!(rest, suffix);
        let nested = field(&outer.tree, &format!("enhanced.{path}"));
        assert_eq!((nested.status, nested.span), (status, node.span));
    }
    (traced, report.tree)
}

#[test]
fn truncated_fields_cover_only_the_available_prefix_without_committing_it() {
    let empty = VideoTagHeader::inspect_slice(&[]);
    assert!(matches!(
        empty.parsed,
        Err(FLVError::Wire(WireCodecError::UnexpectedEof { .. }))
    ));
    assert_eq!(field(&empty.tree, "flags").status, NodeStatus::Truncated);
    assert_eq!(empty.tree.root().unwrap().span.wire_bits(), 0);
    let raw = b"\x97\xff\0\x04\x01\x02\x03XY\x06\x01avc1\x07\xff\xff\xff";
    let (header, _) = round_trip(raw);
    assert_eq!(header.tracks[&7].composition_time, Some(-1));
    for (start, end, path) in [
        (0, 1, "flags"),
        (1, 2, "mod_ex[0].mod_ex_data_size"),
        (2, 4, "mod_ex[0].mod_ex_data_size_extended"),
        (4, 9, "mod_ex[0].mod_ex_data"),
        (9, 10, "mod_ex[0].flags"),
        (10, 11, "multitrack_flags"),
        (11, 15, "four_cc"),
        (15, 16, "track_id"),
        (16, 19, "composition_time"),
    ] {
        for end_of_input in start..end {
            let input = &raw[..end_of_input];
            let (err, tree) = failure(input, start, path, NodeStatus::Truncated);
            assert!(
                matches!(err, FLVError::Wire(WireCodecError::UnexpectedEof { needed, remaining, .. })
                if needed == end - start && remaining == end_of_input - start)
            );
            let node = field(&tree, path);
            assert_eq!(node.span, BitSpan::from_byte_range(start, end_of_input));
            assert_eq!(node.value, SyntaxValue::Incomplete);
            assert!(node.value_info().is_none());
            if start >= 10 {
                assert_eq!(
                    field(&tree, "mod_ex[0].timestamp_nano").value,
                    SyntaxValue::UInt(0x010203)
                );
            } else {
                assert!(tree.find_by_path("timestamp_nano").is_none());
            }
            if start > 0 {
                let tail = &input[1..];
                let mut reader = ByteReader::new(tail);
                let (ctx, rest) =
                    ExVideoTagHeader::inspect_prefix_with(Bytes::copy_from_slice(tail), raw[0]);
                for result in [
                    ExVideoTagHeader::decode_with(&mut reader, raw[0]),
                    ctx.parsed,
                ] {
                    assert!(matches!(
                        result,
                        Err(FLVError::Wire(WireCodecError::UnexpectedEof { .. }))
                    ));
                }
                assert_eq!(reader.into_inner(), &input[start..]);
                assert_eq!(rest.as_ref(), &input[start..]);
                assert_eq!(
                    field(&ctx.tree, path).span,
                    BitSpan::from_byte_range(start - 1, end_of_input - 1)
                );
            }
        }
    }
}

#[test]
fn invalid_discriminators_pin_the_rejected_bits_and_keep_their_raw_code() {
    for (input, committed, path, start, width, raw, code) in [
        (
            &b"\x17rest"[..],
            1,
            "flags.is_ex_header",
            0,
            1,
            0,
            "flv.missing_ex_video_header_flag",
        ),
        (
            b"\xf0rest",
            1,
            "flags.frame_type",
            1,
            3,
            7,
            "flv.frame_type",
        ),
        (
            b"\x9crest",
            1,
            "flags.packet_type",
            4,
            4,
            12,
            "flv.video_packet_type",
        ),
        (
            b"\x97\x02\0\0\x05\x10rest",
            6,
            "mod_ex[0].flags.mod_ex_type",
            40,
            4,
            1,
            "flv.video_modex_type",
        ),
        (
            b"\x97\x02\0\0\x05\x0frest",
            6,
            "mod_ex[0].flags.packet_type",
            44,
            4,
            15,
            "flv.video_packet_type",
        ),
        (
            b"\x96\x31rest",
            2,
            "multitrack_flags.multi_track_type",
            8,
            4,
            3,
            "flv.multitrack_type",
        ),
        (
            b"\x96\x16rest",
            2,
            "multitrack_flags.packet_type",
            12,
            4,
            6,
            "flv.unexpected_video_packet_wrapper",
        ),
        (
            b"\x96\x07rest",
            2,
            "multitrack_flags.packet_type",
            12,
            4,
            7,
            "flv.unexpected_video_packet_wrapper",
        ),
        (
            b"\x96\x0frest",
            2,
            "multitrack_flags.packet_type",
            12,
            4,
            15,
            "flv.video_packet_type",
        ),
    ] {
        let (error, tree) = failure(input, committed, path, NodeStatus::Invalid);
        assert_eq!(error.diagnostic().unwrap().code(), code);
        let node = field(&tree, path);
        assert_eq!(node.span.start, BitPos::from_total_bits(0, start));
        assert_eq!(node.span.end, BitPos::from_total_bits(0, start + width));
        assert_eq!(
            node.value,
            if width == 1 {
                SyntaxValue::Bool(false)
            } else {
                SyntaxValue::UInt(raw)
            }
        );
        assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
        if raw == 6 {
            assert_eq!(node.value_info().unwrap().label, "Multitrack");
            assert_eq!(field(&tree, "flags.packet_type").status, NodeStatus::Ok);
        }
    }
}

#[test]
fn modifier_data_is_opaque_without_a_known_trailing_type() {
    for (data, start) in [
        (&b"\x97\0A\x13avc1"[..], 2),
        (b"\x97\xff\0\x01AB\x13avc1", 4),
        (b"\x97\x03\xff\xff\xffX\x13avc1", 2),
    ] {
        let end = data.len() - 5;
        let (error, tree) = failure(
            data,
            end + 1,
            "mod_ex[0].flags.mod_ex_type",
            NodeStatus::Invalid,
        );
        assert!(matches!(error, FLVError::UnknownVideoPacketModExType(1)));
        let payload = field(&tree, "mod_ex[0].mod_ex_data");
        assert!(payload.is_opaque());
        assert_eq!(payload.span.byte_range(), start..end);
        assert!(tree.find_by_path("timestamp_nano").is_none());
        let kind = field(&tree, "mod_ex[0].flags.mod_ex_type");
        assert_eq!(kind.span.start, BitPos::new(end as u32, 0));
        assert_eq!(kind.span.end, BitPos::new(end as u32, 4));
        assert_eq!(tree.node_at_bit(kind.span.start), BitHit::Node(kind.id));

        let (_, truncated) = failure(&data[..end], end, "mod_ex[0].flags", NodeStatus::Truncated);
        assert!(truncated.find_by_path("timestamp_nano").is_none());
        assert_eq!(
            field(&truncated, "mod_ex[0].mod_ex_data").span.byte_range(),
            start..end
        );
    }
}

#[test]
fn modifier_lookahead_cannot_borrow_the_next_record_as_a_type() {
    let input = Bytes::from_static(b"\x09\0\0\x05\0\0\0\0\0\0\0\x97\x02\0\0\x05\x03avc1");
    let mut plain = ByteReader::new(input.clone());
    let (report, rest) = FLVTag::inspect_prefix(input);
    for result in [FLVTag::decode(&mut plain), report.parsed] {
        assert!(matches!(
            result,
            Err(FLVError::Wire(WireCodecError::UnexpectedEof { .. }))
        ));
    }
    assert_eq!(plain.into_inner(), rest);
    assert_eq!(rest.as_ref(), b"\x03avc1");
    assert_eq!(
        field(&report.tree, "mod_ex[0].flags").status,
        NodeStatus::Truncated
    );
    assert_eq!(
        field(&report.tree, "mod_ex[0].mod_ex_data")
            .span
            .byte_range(),
        13..16
    );
    assert!(report.tree.find_by_path("timestamp_nano").is_none());
}

#[test]
fn debug_and_header_conversion_errors_do_not_include_extension_or_track_bytes() {
    let raw = b"\x97\x08\0\0\x05SECRET\x06\x13avc1\x07\0\0\x05FRAME\x09\0\0\x01X";
    let (header, _) = round_trip(raw);
    let error = VideoTagHeaderWithoutMultiTrack::try_from(&header).unwrap_err();
    assert!(matches!(error, FLVError::InconsistentHeader(_)));
    for text in [
        format!("{header:?}"),
        format!("{:?}", header.packet_mod_ex),
        format!("{:?}", header.tracks[&7]),
        format!("{error:?}"),
        error.to_string(),
    ] {
        assert!(!text.contains("SECRET"));
        assert!(!text.contains("FRAME"));
    }
}

#[test]
fn malformed_offsets_fail_on_the_size_or_timestamp_and_writes_roll_back() {
    for (raw, start, end) in [
        (&b"\x97\x01AB\x03avc1"[..], 1, 2),
        (b"\x97\xff\0\x01AB\x03avc1", 2, 4),
    ] {
        let path = if start == 1 {
            "mod_ex[0].mod_ex_data_size"
        } else {
            "mod_ex[0].mod_ex_data_size_extended"
        };
        let (error, tree) = failure(raw, end + 3, path, NodeStatus::Invalid);
        assert!(matches!(
            error,
            FLVError::InvalidVideoTimestampOffsetSize(2)
        ));
        assert_eq!(field(&tree, path).span.byte_range(), start..end);
        assert!(tree.find_by_path("timestamp_nano").is_none());
    }
    let raw = b"\x97\x02\0\0\x05\x07\x02\x0f\x42\x40\x03avc1";
    let path = "mod_ex[1].timestamp_nano";
    let (error, tree) = failure(raw, 11, path, NodeStatus::Invalid);
    assert!(matches!(
        error,
        FLVError::InvalidVideoTimestampOffset(1_000_000)
    ));
    assert_eq!(field(&tree, path).span.byte_range(), 7..10);
    assert_eq!(field(&tree, path).value, SyntaxValue::UInt(1_000_000));
    assert_eq!(
        field(&tree, "mod_ex[0].timestamp_nano").status,
        NodeStatus::Ok
    );

    assert!(matches!(
        VideoModifiers::try_new(1_000_000),
        Err(FLVError::InvalidVideoTimestampOffset(1_000_000))
    ));
    assert!(matches!(
        ExVideoTagHeader::try_single_track(
            FrameTypeFLV::KeyFrame,
            VideoPacketType::CodedFramesX,
            VideoFourCC::AVC,
            None,
            Some(1_000_000)
        ),
        Err(FLVError::InvalidVideoTimestampOffset(1_000_000))
    ));

    let mut header = ExVideoTagHeader::decode_exact(ONE_TRACK).unwrap();
    let mut output = BytesMut::from(&b"previous"[..]);
    for wrapper in [VideoPacketType::ModEx, VideoPacketType::Multitrack] {
        assert!(matches!(
            ExVideoTagHeader::try_single_track(FrameTypeFLV::KeyFrame, wrapper, VideoFourCC::AVC, None, None),
            Err(FLVError::UnexpectedVideoPacketWrapper(code)) if code == wrapper as u8
        ));
        header.packet_type = wrapper;
        assert!(
            matches!(header.encoded_len(), Err(FLVError::UnexpectedVideoPacketWrapper(code)) if code == wrapper as u8)
        );
        assert!(
            matches!(header.encode(&mut ByteWriter::new(&mut output)), Err(FLVError::UnexpectedVideoPacketWrapper(code)) if code == wrapper as u8)
        );
        assert_eq!(output.as_ref(), b"previous");
    }
    header.packet_type = VideoPacketType::Metadata;
    header.frame_type = FrameTypeFLV::CommandFrame;
    assert!(matches!(
        header.encoded_len(),
        Err(FLVError::InconsistentHeader(_))
    ));
    assert!(matches!(
        header.encode(&mut ByteWriter::new(&mut output)),
        Err(FLVError::InconsistentHeader(_))
    ));
    assert_eq!(output.as_ref(), b"previous");
}

#[test]
fn indexed_tracks_bind_their_own_size_cts_and_zero_copy_payload() {
    for raw in [
        &b"\x96\x11avc1\x07\0\0\x04\xff\xff\xfeA\x09\0\0\x04\0\0\0B"[..],
        b"\x96\x21avc1\x07\0\0\x04\xff\xff\xfeAvp09\x09\0\0\x01B",
    ] {
        let (header, tree) = round_trip(raw);
        assert_eq!(header.tracks[&7].composition_time, Some(-2));
        let mixed = header.track_type == Some(AvMultiTrackType::ManyTracksManyCodecs);
        assert_eq!(
            header.tracks[&9].composition_time,
            if mixed { None } else { Some(0) }
        );
        assert_eq!(
            field(&tree, "track[0].track_data.composition_time").value,
            SyntaxValue::Int(-2)
        );
        let source = Bytes::copy_from_slice(raw);
        let parsed = ExVideoTagHeader::decode_exact(source.clone()).unwrap();
        for (ordinal, id) in [(0, 7), (1, 9)] {
            let scope = format!("track[{ordinal}]");
            assert_eq!(field(&tree, &scope).index, Some(ordinal));
            let size = field(&tree, &format!("{scope}.track_data_size"));
            let data = field(&tree, &format!("{scope}.track_data"));
            let payload = field(&tree, &format!("{scope}.track_data.track_payload"));
            assert_eq!(
                size.desc.semantics.quantity,
                Some(FieldQuantity::PayloadBytes)
            );
            assert_eq!(size.span.end, data.span.start);
            let relation = tree.length_bound(size.id).unwrap();
            assert_eq!(tree.length_bound(data.id), Some(relation));
            assert_eq!(relation.payload, data.id);
            assert_eq!(
                relation.progress,
                PayloadProgress::Consumed(data.span.byte_range().len() as u32)
            );
            assert_eq!(payload.role(), FieldRole::Opaque);
            let bytes = parsed.tracks[&id].payload.as_ref().unwrap();
            assert_eq!(bytes.as_ptr(), source[payload.span.byte_range()].as_ptr());
            assert_eq!(
                tree.node_at_bit(payload.span.start),
                BitHit::Node(payload.id)
            );
        }
        let id = field(&tree, "track[1].track_id").span.byte_range();
        let mut duplicate = raw.to_vec();
        duplicate[id.start] = 7;
        let (err, partial) = failure(&duplicate, id.end, "track[1].track_id", NodeStatus::Invalid);
        assert!(matches!(err, FLVError::DuplicateVideoTrackId(7)));
        assert_eq!(field(&partial, "track[1].track_id").span.byte_range(), id);
        assert_eq!(
            field(&partial, "track[0].track_data.track_payload").status,
            NodeStatus::Ok
        );
        assert!(partial.find_by_path("track[1].track_data_size").is_none());
    }
}

#[test]
fn track_indices_follow_encounter_order_even_when_ids_descend() {
    let raw = b"\x96\x13hvc1\x09\0\0\x01B\x07\0\0\x01A";
    let report = ExVideoTagHeader::inspect_slice(raw);
    let header = report.parsed.unwrap();
    coverage(&report.tree, raw.len());
    for (i, id) in [(0, 9), (1, 7)] {
        let field = field(&report.tree, &format!("track[{i}].track_id"));
        assert_eq!(field.value, SyntaxValue::UInt(id));
        assert_eq!(raw[field.span.byte_range()], [id as u8]);
    }
    // The existing encoder canonicalizes the map by ID, independently of inspection order.
    let encoded = header.encode_to_bytes().unwrap();
    assert_eq!(encoded.as_ref(), b"\x96\x13hvc1\x07\0\0\x01A\x09\0\0\x01B");
    assert_eq!(ExVideoTagHeader::decode_exact(encoded).unwrap(), header);
}

#[test]
fn short_track_and_short_cts_do_not_consume_the_next_entry() {
    for (raw, consumed, path, end, progress) in [
        (
            &b"\x96\x11avc1\x07\0\0\x04AB"[..],
            10,
            "track[0].track_data",
            12,
            PayloadProgress::ShortBy(2),
        ),
        (
            b"\x96\x11avc1\x07\0\0\x02AB\x09\0\0\x03\0\0\0",
            12,
            "track[0].track_data.composition_time",
            12,
            PayloadProgress::Consumed(0),
        ),
    ] {
        let (_, tree) = failure(raw, consumed, path, NodeStatus::Truncated);
        assert_eq!(field(&tree, path).span.byte_range(), 10..end);
        let size = field(&tree, "track[0].track_data_size");
        assert_eq!(tree.length_bound(size.id).unwrap().progress, progress);
        assert!(tree.find_by_path("track[1]").is_none());
    }
}

#[test]
fn inspection_budget_does_not_cut_off_modifier_decoding() {
    let count = SyntaxTree::MAX_NODES / 6 + 1;
    let mut bytes = vec![0x97];
    for _ in 0..count {
        bytes.extend_from_slice(b"\x02\0\0\x05\x07");
    }
    bytes.extend_from_slice(b"\x02\0\0\x06\x03avc1");
    let report = ExVideoTagHeader::inspect_slice(&bytes);
    assert!(report.tree.coverage().budget_exhausted);
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed, ExVideoTagHeader::decode_exact(&bytes[..]).unwrap());
    assert_eq!(parsed.timestamp_nano(), Some(6));
    assert_eq!(parsed.packet_mod_ex.entries().len(), count + 1);
    assert_eq!(VideoModifiers::try_new(0).unwrap().heap_bytes(), 0);
    // Count spare capacity too. A handle per entry would cost ~12x at this size.
    assert!(parsed.packet_mod_ex.heap_bytes() <= bytes.len() * 4);
    assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), bytes);
}
