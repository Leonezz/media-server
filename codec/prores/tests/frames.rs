use std::collections::VecDeque;

use bytes::Bytes;
use codec_prores::{Chroma, FieldOrder, ProResError, ProResFrame};
use wire_codec::{
    BitHit, BitPos, ByteReader, NodeStatus, SyntaxTree, SyntaxValue, WireCodecError, WireDecode,
    WireFrame, WireInspect,
};

// A single 16x16 4:2:2 picture with three short entropy partitions.
// The structural reader leaves their coding to the coefficient decoder.
const ONE: &[u8] = &[
    0, 0, 0, 48, b'i', b'c', b'p', b'f', 0, 20, 0, 0, b't', b'e', b's', b't', 0, 16, 0, 16, 0x80,
    0x13, 1, 1, 1, 0, 0, 0, 0x40, 0, 0, 0, 20, 0, 1, 0x30, 0, 10, 0x30, 5, 0, 2, 0, 1, 0x83, 0x80,
    0x82, 0x82,
];

fn cover(tree: &SyntaxTree, n: usize) {
    assert!(tree.diagnostics.is_empty(), "{tree}");
    assert_eq!(tree.root().unwrap().span.wire_bits(), n as u64 * 8);
    for parent in &tree.nodes {
        let mut pos = parent.span.start;
        let mut any = false;
        for child in tree.nodes.iter().filter(|c| c.parent == Some(parent.id)) {
            assert_eq!(child.span.start, pos, "{child:?}");
            assert!(child.span.end <= parent.span.end);
            pos = child.span.end;
            any = true;
        }
        if any {
            assert_eq!(pos, parent.span.end);
        }
    }
}

fn field(tree: &SyntaxTree, path: &str, offset: usize, len: u64, value: u64) {
    let node = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("{path}: {tree}"));
    assert_eq!(node.value, SyntaxValue::UInt(value));
    assert_eq!(node.span.start, BitPos::from_total_bits(0, offset));
    assert_eq!(node.span.wire_bits(), len);
    assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
}

#[test]
fn frame_offsets_and_inspection_follow_the_same_grammar() {
    let raw = Bytes::from_static(ONE);
    let report = ProResFrame::inspect_bytes(raw.clone());
    let frame = report.parsed.unwrap();
    assert_eq!(frame, ProResFrame::decode_exact(raw.clone()).unwrap());
    assert_eq!(frame.header.chroma, Chroma::Yuv422);
    assert_eq!(frame.header.order, FieldOrder::Progressive);
    assert_eq!(frame.header.luma_matrix, [4; 64]);
    assert_eq!(frame.header.chroma_matrix, frame.header.luma_matrix);
    let sl = &frame.pictures[0].slices[0];
    assert_eq!((sl.mb_x, sl.mb_y, sl.width_in_mb), (0, 0, 1));
    assert_eq!(sl.luma.range(), 44..46);
    assert_eq!(sl.cb.range(), 46..47);
    assert_eq!(sl.cr.range(), 47..48);
    assert_eq!(sl.alpha, None);
    cover(&report.tree, raw.len());
    for (name, offset, len, val) in [
        ("frame_size", 0, 32, 48),
        ("body.header.horizontal_size", 128, 16, 16),
        ("body.header.flags.chroma_format", 160, 2, 2),
        ("body.header.flags.interlace_mode", 164, 2, 0),
        ("body.picture[0].picture_size", 232, 32, 20),
        (
            "body.picture[0].slice_table.entry[0].coded_size_of_slice",
            288,
            16,
            10,
        ),
        ("body.picture[0].slice[0].quantization_index", 312, 8, 5),
    ] {
        field(&report.tree, name, offset, len, val);
    }
    let mut parts = VecDeque::with_capacity(64);
    parts.extend([1; 40]);
    parts.extend(&raw[..20]);
    parts.drain(..40);
    parts.extend(&raw[20..]);
    assert!(!parts.as_slices().1.is_empty());
    assert_eq!(ProResFrame::decode_exact(parts).unwrap(), frame);
    let all = Bytes::from(ONE.repeat(2));
    let (decoded, tail) = ProResFrame::decode_prefix(all.clone()).unwrap();
    let (inspected, rest) = ProResFrame::inspect_prefix(all.clone());
    assert_eq!(decoded, frame);
    assert_eq!(inspected.parsed.unwrap(), frame);
    assert_eq!(tail, raw);
    assert_eq!(rest, raw);
    assert!(ProResFrame::decode_exact(all.clone()).is_err());
    assert!(ProResFrame::inspect_bytes(all).parsed.is_err());
}

#[test]
fn header_tables_use_rdd36_codes_and_keep_version_checks_separate() {
    use wire_codec::{InspectLabel, InspectValues, ValueDomain, ValueStatus::*};

    let mut raw = ONE.to_vec();
    raw[11] = 1;
    raw[20..=25].copy_from_slice(&[0xc0, 0x3a, 12, 16, 9, 0]);
    let report = ProResFrame::inspect_slice(&raw);
    let frame = report.parsed.unwrap();
    assert_eq!(frame, ProResFrame::decode_exact(&raw[..]).unwrap());
    assert_eq!(frame.header.chroma, Chroma::Yuv444);
    for (path, code, label) in [
        ("bitstream_version", 1, "Version 1"),
        ("flags.chroma_format", 3, "4:4:4"),
        ("flags.interlace_mode", 0, "Progressive"),
        ("display.aspect_ratio_information", 3, "16:9"),
        ("display.frame_rate_code", 10, "120000/1001 fps"),
        ("color_primaries", 12, "P3-D65"),
        ("transfer_characteristic", 16, "SMPTE ST 2084 (PQ)"),
        ("matrix_coefficients", 9, "BT.2020"),
        ("alpha_flags.alpha_channel_type", 0, "No alpha"),
    ] {
        let node = report
            .tree
            .find_by_path(&format!("body.header.{path}"))
            .unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(code));
        assert_eq!(node.desc.semantics.domain, Some(ValueDomain::Code));
        let info = node.value_info().unwrap();
        assert_eq!((info.status, info.label), (Assigned, label), "{path}");
    }
    // Chroma's Rust discriminants differ from the two-bit codes.
    assert_eq!(Chroma::Yuv444.value_info(), Chroma::TABLE.lookup(3));
    assert_eq!(Chroma::Yuv422.value_info(), Chroma::TABLE.lookup(2));

    for (offset, value, path, status) in [
        (11, 2, "bitstream_version", None),
        (20, 0, "flags.chroma_format", Some(Reserved)),
        (20, 0xc0, "flags.chroma_format", Some(Assigned)),
        (20, 0x8c, "flags.interlace_mode", Some(Reserved)),
        (25, 1, "alpha_flags.alpha_channel_type", Some(Assigned)),
        (25, 3, "alpha_flags.alpha_channel_type", Some(Reserved)),
    ] {
        let mut raw = ONE.to_vec(); // Version 0
        raw[offset] = value;
        let report = ProResFrame::inspect_slice(&raw);
        assert!(report.parsed.is_err());
        assert!(ProResFrame::decode_exact(&raw[..]).is_err());
        let node = report
            .tree
            .find_by_path(&format!("body.header.{path}"))
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.value_info().map(|v| v.status), status, "{path}");
    }
}

#[test]
fn display_and_colour_codes_preserve_unspecified_and_reserved_ranges() {
    use wire_codec::ValueStatus::*;

    for (display, primaries, transfer, matrix, expected) in [
        (0x00, 0, 0, 0, [Unspecified; 5]),
        (0x00, 2, 2, 2, [Unspecified; 5]),
        (0x1b, 11, 1, 6, [Assigned; 5]),
        (0x4c, 13, 18, 10, [Reserved; 5]),
        (0xff, 255, 255, 255, [Reserved; 5]),
    ] {
        let mut raw = ONE.to_vec();
        raw[21..=24].copy_from_slice(&[display, primaries, transfer, matrix]);
        let report = ProResFrame::inspect_slice(&raw);
        assert_eq!(
            report.parsed.unwrap(),
            ProResFrame::decode_exact(&raw[..]).unwrap()
        );
        for (path, status) in [
            "display.aspect_ratio_information",
            "display.frame_rate_code",
            "color_primaries",
            "transfer_characteristic",
            "matrix_coefficients",
        ]
        .into_iter()
        .zip(expected)
        {
            let node = report
                .tree
                .find_by_path(&format!("body.header.{path}"))
                .unwrap();
            assert_eq!(node.value_info().unwrap().status, status, "{path}");
            let limit = 1 << node.span.wire_bits();
            assert!(node.desc.semantics.values.unwrap().lookup(limit).is_none());
        }
    }
}

#[test]
fn every_truncated_prefix_keeps_matching_progress_and_diagnostics() {
    for n in 0..ONE.len() {
        let data = Bytes::from_static(&ONE[..n]);
        assert_eq!(
            ProResFrame::peek_frame_len(&data).unwrap(),
            (n >= 8).then_some(48)
        );
        let mut r = ByteReader::from_bytes(data.clone());
        let err = ProResFrame::decode(&mut r).unwrap_err();
        let (inspect, tail) = ProResFrame::inspect_prefix(data.clone());
        for e in [
            err,
            inspect.parsed.unwrap_err(),
            ProResFrame::decode_exact(data.clone()).unwrap_err(),
            ProResFrame::inspect_bytes(data).parsed.unwrap_err(),
        ] {
            assert!(
                matches!(e, ProResError::Wire(WireCodecError::UnexpectedEof { .. })),
                "{n}: {e}"
            );
        }
        assert_eq!(r.into_inner(), tail, "{n}");
        let diagnostic = &inspect.tree.diagnostics[0];
        let bad = inspect.tree.get(diagnostic.node_id).unwrap();
        assert_eq!(bad.status, NodeStatus::Truncated, "{n}: {}", inspect.tree);
        assert_eq!(bad.span.end, BitPos::from_byte(n), "{n}: {}", inspect.tree);
    }
}

#[test]
fn invalid_identifiers_versions_sizes_and_partitions_stop_at_the_named_field() {
    for (offset, value, path) in [
        (3, 8, "frame_size"),
        (4, b'x', "frame_identifier"),
        (9, 19, "body.header.frame_header_size"),
        (11, 2, "body.header.bitstream_version"),
        (17, 0, "body.header.horizontal_size"),
        (19, 0, "body.header.vertical_size"),
        (20, 0xc0, "body.header.flags.chroma_format"),
        (20, 0x8c, "body.header.flags.interlace_mode"),
        (25, 2, "body.header.alpha_flags.alpha_channel_type"),
        (
            27,
            2,
            "body.header.matrix_flags.load_luma_quantization_matrix",
        ),
        (28, 0x38, "body.picture[0].flags.picture_header_size"),
        (32, 21, "body.picture[0].picture_size"),
        (
            37,
            9,
            "body.picture[0].slice_table.entry[0].coded_size_of_slice",
        ),
        (38, 0x28, "body.picture[0].slice[0].flags.slice_header_size"),
        (39, 0, "body.picture[0].slice[0].quantization_index"),
        (39, 225, "body.picture[0].slice[0].quantization_index"),
        (41, 3, "body.picture[0].slice[0].coded_size_of_y_data"),
        (43, 2, "body.picture[0].slice[0].coded_size_of_cb_data"),
    ] {
        let mut raw = ONE.to_vec();
        raw[offset] = value;
        let bytes = Bytes::from(raw);
        let mut reader = ByteReader::from_bytes(bytes.clone());
        let plain = ProResFrame::decode(&mut reader).unwrap_err();
        let (report, tail) = ProResFrame::inspect_prefix(bytes);
        let inspected = report.parsed.unwrap_err();
        assert_eq!(
            std::mem::discriminant(&plain),
            std::mem::discriminant(&inspected)
        );
        assert_eq!(reader.into_inner(), tail);
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path}: {}", report.tree));
        assert_eq!(node.status, NodeStatus::Invalid, "{path}: {}", report.tree);
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
    }
}

#[test]
fn optional_weights_and_variant_headers_preserve_the_next_offset() {
    let mut bytes = ONE.to_vec();
    bytes[27] = 2;
    bytes[9] = 85;
    bytes.splice(28..28, [vec![7; 64], vec![0x12]].concat());
    bytes[28 + 65] = 0x48;
    bytes[32 + 65] = 22;
    bytes.insert(36 + 65, 0xab);
    bytes[37 + 66] = 11;
    bytes[38 + 66] = 0x38;
    bytes.insert(44 + 66, 0xcd);
    bytes.extend([0, 0]);
    bytes[3] = bytes.len() as u8;
    let report = ProResFrame::inspect_slice(&bytes);
    let frame = report.parsed.unwrap();
    assert_eq!(frame.header.luma_matrix, [7; 64]);
    assert_eq!(frame.header.chroma_matrix, [7; 64]);
    assert_eq!(frame.pictures[0].slices[0].luma.range(), 111..113);
    cover(&report.tree, bytes.len());
    field(
        &report.tree,
        "body.header.luma_quantization_matrix.entry[63].weight",
        91 * 8,
        8,
        7,
    );
    bytes[91] = 1;
    let bad = ProResFrame::inspect_slice(&bytes);
    assert!(bad.parsed.is_err());
    assert_eq!(
        bad.tree
            .find_by_path("body.header.luma_quantization_matrix.entry[63].weight")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
    bytes[91] = 7;
    *bytes.last_mut().unwrap() = 1;
    let bad = ProResFrame::inspect_slice(&bytes);
    assert!(bad.parsed.is_err());
    assert_eq!(
        bad.tree.find_by_path("body.stuffing").unwrap().status,
        NodeStatus::Invalid
    );
}

#[test]
fn odd_fields_and_slice_tails_are_derived_from_geometry_even_if_the_legacy_count_is_wrong() {
    use codec_prores::{Alpha, Field};
    let slice = [0x40, 1, 0, 1, 0, 1, 0, 1, 0x80, 0x81, 0x82, 0x83];
    for (order, first, second) in [
        (1, Field::Top, Field::Bottom),
        (2, Field::Bottom, Field::Top),
    ] {
        let mut bytes = ONE[..28].to_vec();
        bytes[11] = 1;
        bytes[17] = 207;
        bytes[19] = 33;
        bytes[20] = 0xc0 | order << 2;
        bytes[25] = 2;
        for field in [first, second] {
            let count = if field == Field::Top { 6 } else { 3 };
            bytes.extend([0x40, 0, 0, 0, 8 + 14 * count, 0, 0xff, 0x30]);
            bytes.extend([0, 12].repeat(count.into()));
            bytes.extend(slice.repeat(count.into()));
        }
        bytes[3] = bytes.len() as u8;
        let report = ProResFrame::inspect_slice(&bytes);
        let frame = report.parsed.unwrap();
        cover(&report.tree, bytes.len());
        assert_eq!(frame.header.alpha, Alpha::Sixteen);
        assert_eq!(frame.header.chroma, Chroma::Yuv444);
        assert_eq!(frame.pictures.len(), 2);
        for (picture, side) in frame.pictures.iter().zip([first, second]) {
            assert_eq!(picture.field, side);
            assert_eq!(picture.height, if side == Field::Top { 17 } else { 16 });
            assert_eq!(picture.slices.len(), if side == Field::Top { 6 } else { 3 });
            for row in picture.slices.as_chunks::<3>().0 {
                for (s, (x, width)) in row.iter().zip([(0, 8), (8, 4), (12, 1)]) {
                    assert_eq!((s.mb_x, s.width_in_mb), (x, width));
                    assert_eq!(&bytes[s.alpha.unwrap().range()], &[0x83]);
                }
            }
        }
    }
}

#[test]
fn limits_are_checked_before_reserving_a_frame_or_table() {
    let mut oversized = ONE.to_vec();
    oversized[..4].fill(255);
    assert!(matches!(
        ProResFrame::peek_frame_len(&oversized),
        Err(ProResError::Limit { .. })
    ));
    let mut many = ONE.to_vec();
    many[16..20].fill(255);
    many[35] = 0;
    assert!(matches!(
        ProResFrame::decode_exact(many.as_slice()),
        Err(ProResError::Limit { .. })
    ));
    let mut short = ONE.to_vec();
    short[3] = 47;
    let raw = Bytes::from([short, ONE.to_vec()].concat());
    let (report, tail) = ProResFrame::inspect_prefix(raw);
    assert!(report.parsed.is_err());
    assert_eq!(tail.len(), 49);
    assert_eq!(&tail[1..], ONE);
}

#[test]
fn bounded_body_has_no_synthetic_prefix_and_all_offsets_start_at_its_first_byte() {
    use codec_prores::Framing;
    use wire_codec::{WireDecodeWith, WireInspectWith};
    let raw = Bytes::from_static(&ONE[8..]);
    let report = ProResFrame::inspect_bytes_with(raw.clone(), Framing::Body);
    let frame = report.parsed.unwrap();
    cover(&report.tree, raw.len());
    assert_eq!(
        frame,
        ProResFrame::decode_with_exact(&raw[..], Framing::Body).unwrap()
    );
    assert_eq!(frame.frame_size as usize, raw.len());
    let slice = &frame.pictures[0].slices[0];
    assert_eq!(slice.luma.range(), 36..38);
    assert_eq!(&raw[slice.cr.range()], &ONE[47..]);
    assert!(report.tree.find_by_path("frame_size").is_none());
    assert!(report.tree.find_by_path("frame_identifier").is_none());
    field(&report.tree, "body.header.horizontal_size", 64, 16, 16);
    field(
        &report.tree,
        "body.picture[0].slice[0].quantization_index",
        248,
        8,
        5,
    );
    assert!(ProResFrame::decode_exact(raw.clone()).is_err());
    assert!(ProResFrame::decode_with_exact(ONE, Framing::Body).is_err());
    for n in 0..raw.len() {
        let r = ProResFrame::inspect_bytes_with(raw.slice(..n), Framing::Body);
        let inspect = r.parsed.unwrap_err();
        let normal = ProResFrame::decode_with_exact(&raw[..n], Framing::Body).unwrap_err();
        assert_eq!(
            std::mem::discriminant(&inspect),
            std::mem::discriminant(&normal)
        );
        assert!(!r.tree.diagnostics.is_empty(), "{n}");
    }
    let mut bad = raw.to_vec();
    bad[0..2].copy_from_slice(&19u16.to_be_bytes());
    let r = ProResFrame::inspect_bytes_with(Bytes::from(bad), Framing::Body);
    assert!(r.parsed.is_err());
    let range = r
        .tree
        .find_by_path("body.header.frame_header_size")
        .unwrap();
    assert_eq!(range.span.byte_range(), 0..2);
    assert_eq!(range.status, NodeStatus::Invalid);
}

#[test]
fn display_header_shares_the_bounded_record_grammar_without_reading_picture_data() {
    use codec_prores::Framing;
    let expected = ProResFrame::decode_exact(ONE).unwrap().header;
    for (framing, start) in [(Framing::Body, 8), (Framing::Frame, 0)] {
        let mut bytes = ONE[start..].to_vec();
        assert_eq!(
            ProResFrame::header_from_record(&bytes, framing).unwrap(),
            expected
        );
        for end in 0..28 - start {
            assert!(ProResFrame::header_from_record(&bytes[..end], framing).is_err());
        }
        bytes[28 - start] = 0;
        assert_eq!(
            ProResFrame::header_from_record(&bytes, framing).unwrap(),
            expected
        );
    }
    assert!(matches!(
        ProResFrame::header_from_record(&ONE[..47], Framing::Frame),
        Err(ProResError::Wire(WireCodecError::UnexpectedEof { .. }))
    ));
    assert!(matches!(
        ProResFrame::header_from_record(&ONE.repeat(2), Framing::Frame),
        Err(ProResError::Wire(WireCodecError::TrailingBytes(48)))
    ));
}

#[test]
fn a_body_for_a_frame_consumer_keeps_its_original_byte_coordinates() {
    let body = &ONE[8..];
    let prefix = ProResFrame::prefix_for_body(body.len()).unwrap();
    assert_eq!(prefix, ONE[..8]);
    let raw = [prefix.as_slice(), body].concat();
    let report = ProResFrame::inspect_bytes(Bytes::from(raw));
    assert_eq!(report.parsed.unwrap().frame_size as usize, ONE.len());
    assert_eq!(
        report
            .tree
            .find_by_path("frame_identifier")
            .unwrap()
            .span
            .byte_range(),
        4..8
    );
    assert!(ProResFrame::prefix_for_body(19).is_err());
    assert!(ProResFrame::prefix_for_body(usize::MAX).is_err());
}
