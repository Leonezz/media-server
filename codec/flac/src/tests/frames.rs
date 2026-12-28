//! RFC 9639 Appendix D.1–D.3. The byte strings exclude unrelated metadata
//! blocks. Channel properties and samples also checked against libFLAC.
#[cfg(feature = "decode")]
mod pcm;

use super::{EXAMPLE, check_coverage};
use crate::{
    ChannelAssignment, FlacError, Frame, FrameBoundary, IndexedFrame, ResidualCoding,
    ResidualMethod, SampleField, Samples, StreamInfo,
};
use bytes::{Bytes, BytesMut};
use std::collections::VecDeque;
use wire_codec::{
    BitCoding, BitHit, BitPos, ByteReader, ByteWriter, NodeStatus, SyntaxTree, SyntaxValue,
    WireCodecError, WireDecode, WireDecodeWith, WireEncode, WireInspectWith,
};

const D2_INFO: &[u8] = &[
    0x00, 0x10, 0x00, 0x10, 0x00, 0x00, 0x17, 0x00, 0x00, 0x44, 0x0a, 0xc4, 0x42, 0xf0, 0x00, 0x00,
    0x00, 0x13, 0xd5, 0xb0, 0x56, 0x49, 0x75, 0xe9, 0x8b, 0x8d, 0x8b, 0x93, 0x04, 0x22, 0x75, 0x7b,
    0x81, 0x03,
];
const D2_FIXED: &[u8] = &[
    0xff, 0xf8, 0x69, 0x98, 0x00, 0x0f, 0x99, 0x12, 0x08, 0x67, 0x01, 0x62, 0x3d, 0x14, 0x42, 0x99,
    0x8f, 0x5d, 0xf7, 0x0d, 0x6f, 0xe0, 0x0c, 0x17, 0xca, 0xeb, 0x21, 0x00, 0x0e, 0xe7, 0xa7, 0x7a,
    0x24, 0xa1, 0x59, 0x0c, 0x12, 0x17, 0xb6, 0x03, 0x09, 0x7b, 0x78, 0x4f, 0xaa, 0x9a, 0x33, 0xd2,
    0x85, 0xe0, 0x70, 0xad, 0x5b, 0x1b, 0x48, 0x51, 0xb4, 0x01, 0x0d, 0x99, 0xd2, 0xcd, 0x1a, 0x68,
    0xf1, 0xe6, 0xb8, 0x10,
];
const D2_LAST: &[u8] = &[
    0xff, 0xf8, 0x69, 0x18, 0x01, 0x02, 0xa4, 0x02, 0xc3, 0x82, 0xc4, 0x0b, 0xc1, 0x4a, 0x03, 0xee,
    0x48, 0xdd, 0x03, 0xb6, 0x7c, 0x13, 0x30,
];
const D3_INFO: &[u8] = &[
    0x10, 0x00, 0x10, 0x00, 0x00, 0x00, 0x1f, 0x00, 0x00, 0x1f, 0x07, 0xd0, 0x00, 0x70, 0x00, 0x00,
    0x00, 0x18, 0xf8, 0xf9, 0xe3, 0x96, 0xf5, 0xcb, 0xcf, 0xc6, 0xdc, 0x80, 0x7f, 0x99, 0x77, 0x90,
    0x6b, 0x32,
];
const D3_LPC: &[u8] = &[
    0xff, 0xf8, 0x68, 0x02, 0x00, 0x17, 0xe9, 0x44, 0x00, 0x4f, 0x6f, 0x31, 0x3d, 0x10, 0x47, 0xd2,
    0x27, 0xcb, 0x6d, 0x09, 0x08, 0x31, 0x45, 0x2b, 0xdc, 0x28, 0x22, 0x22, 0x80, 0x57, 0xa3,
];

fn check_codes(indexed: &IndexedFrame, tree: &SyntaxTree) {
    let block = usize::from(indexed.frame().header().block_size());
    let subframes = indexed.frame().subframes();
    assert!(indexed.index().codes(subframes.len()).is_none());
    for (channel, sub) in subframes.iter().enumerate() {
        let index = indexed.index();
        assert!(index.sample(channel, block).is_none());
        assert!(index.sample(channel, usize::MAX).is_none());
        for i in 0..block {
            let code = index.sample(channel, i).unwrap();
            let (kind, suffix) = match sub.samples() {
                Samples::Constant(_) => (SampleField::Constant, "samples".to_string()),
                Samples::Verbatim(_) => (SampleField::Verbatim, format!("sample[{i}].samples")),
                Samples::Predicted(p) if i < p.warm_up().len() => {
                    (SampleField::WarmUp, format!("samples.sample[{i}].warm_up"))
                }
                Samples::Predicted(p) => {
                    let partitions = p.residual().partitions();
                    let n = i / (block / partitions.len());
                    let coding = partitions[n].coding();
                    let field = match coding {
                        ResidualCoding::Raw(0) => "raw_width".into(),
                        _ => format!("sample[{i}].values"),
                    };
                    (
                        SampleField::Residual(coding),
                        format!("samples.residual.partitions[{n}].{field}"),
                    )
                }
            };
            let path = format!("subframes[{channel}].{suffix}");
            let node = tree.find_by_path(&path).unwrap_or_else(|| panic!("{path}"));
            assert_eq!(kind, code.field(), "{path}");
            assert_eq!(
                code.bit_range(),
                node.span.start.to_wire_bits() as u32..node.span.end.to_wire_bits() as u32,
                "{path}"
            );
            assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
        }
    }
}

fn check_frame(info: &[u8], input: &[u8]) -> (Frame, SyntaxTree) {
    let info = StreamInfo::decode_exact(info).unwrap();
    let raw = Bytes::copy_from_slice(input);
    let report = Frame::inspect_bytes_with(raw.clone(), &info);
    let value = report.parsed.unwrap();
    assert_eq!(value, Frame::decode_with_exact(raw.clone(), &info).unwrap());
    check_coverage(&report.tree, raw.len());
    let indexed = IndexedFrame::decode_with_exact(raw.clone(), &info).unwrap();
    assert_eq!(indexed.frame(), &value);
    check_codes(&indexed, &report.tree);
    let traced = IndexedFrame::inspect_bytes_with(raw.clone(), &info);
    assert_eq!(traced.parsed.unwrap(), indexed);
    assert_eq!(traced.tree.nodes, report.tree.nodes);
    let mut output = BytesMut::from(&[0x55][..]);
    value.encode(&mut ByteWriter::new(&mut output)).unwrap();
    assert_eq!(output[0], 0x55);
    assert_eq!(&output[1..], input);
    assert_eq!(value.stream_info(), &info);

    for split in 0..=raw.len() {
        let mut buf = VecDeque::with_capacity(raw.len());
        for &byte in raw[..split].iter().rev() {
            buf.push_front(byte);
        }
        buf.extend(&raw[split..]);
        assert_eq!(
            IndexedFrame::decode_with_exact(buf.clone(), &info).unwrap(),
            indexed
        );
        assert_eq!(Frame::decode_with_exact(buf, &info).unwrap(), value);
    }
    for len in 0..raw.len() {
        let mut reader = ByteReader::new(raw.slice(..len));
        let plain = Frame::decode_with(&mut reader, &info).unwrap_err();
        let error = IndexedFrame::decode_with_exact(raw.slice(..len), &info).unwrap_err();
        assert_eq!(error.to_string(), plain.to_string(), "cut {len}");
        let (partial, rest) = Frame::inspect_prefix_with(raw.slice(..len), &info);
        assert_eq!(reader.into_inner(), rest, "cut {len}");
        assert!(
            matches!(plain, FlacError::Wire(WireCodecError::UnexpectedEof { .. })),
            "cut {len}: {plain}"
        );
        assert_eq!(
            partial.parsed.unwrap_err().to_string(),
            plain.to_string(),
            "cut {len}"
        );
        let diagnostic = &partial.tree.diagnostics[0];
        let node = partial.tree.get(diagnostic.node_id).unwrap();
        assert_eq!(node.status, NodeStatus::Truncated, "cut {len}");
        assert_eq!(diagnostic.span.end, BitPos::from_byte(len), "cut {len}");
        assert_eq!(node.span, diagnostic.span);
    }
    let extra = Bytes::from([input, &[0, 1]].concat());
    for result in [
        IndexedFrame::decode_with_exact(extra.clone(), &info).map(|x| x.into_parts().0),
        Frame::decode_with_exact(extra.clone(), &info),
        Frame::inspect_bytes_with(extra, &info).parsed,
    ] {
        assert!(matches!(
            result,
            Err(FlacError::Wire(WireCodecError::TrailingBytes(2)))
        ));
    }
    (value, report.tree)
}

#[test]
fn wasted_bits_and_verbatim_values_are_per_channel() {
    let (frame, tree) = check_frame(&EXAMPLE[8..42], &EXAMPLE[42..]);
    assert_eq!(frame.sample_range(FrameBoundary::Last).unwrap(), 0..1);
    assert_eq!(frame.crc16(), 0xaa9a);
    for (n, wasted, expected) in [(0, 2, 6397), (1, 4, 651)] {
        let sub = &frame.subframes()[n];
        assert_eq!(sub.wasted_bits(), wasted);
        assert_eq!(sub.bit_range(), 56 + n * 24..80 + n * 24);
        let Samples::Verbatim(values) = sub.samples() else {
            panic!()
        };
        assert_eq!(values, &[expected]);
    }
    let node = tree
        .find_by_path("subframes[1].wasted_bits_minus_one")
        .unwrap();
    assert_eq!(node.value, SyntaxValue::UInt(3));
    assert_eq!(node.span.start, BitPos::from_byte(11));
    assert_eq!(node.span.end, BitPos::new(11, 4));
    assert_eq!(tree.node_at_bit(BitPos::new(11, 2)), BitHit::Node(node.id));
}

#[test]
fn fixed_side_right_and_short_tail_have_contiguous_sample_ranges() {
    let (frame, tree) = check_frame(D2_INFO, D2_FIXED);
    assert_eq!(
        frame.header().channel_assignment(),
        ChannelAssignment::SideRight
    );
    assert_eq!(frame.sample_range(FrameBoundary::Interior).unwrap(), 0..16);
    for (n, warmup, k) in [(0, 4302, 11), (1, 6070, 12)] {
        let Samples::Predicted(p) = frame.subframes()[n].samples() else {
            panic!()
        };
        assert_eq!(p.warm_up(), &[warmup]);
        assert!(p.linear().is_none());
        assert_eq!(p.residual().method(), ResidualMethod::Rice4);
        assert_eq!(
            p.residual().partitions()[0].coding(),
            ResidualCoding::Rice(k)
        );
        assert_eq!(p.residual().values().len(), 15);
    }
    let first = tree
        .find_by_path("subframes[0].samples.residual.partitions[0].sample[1].values")
        .unwrap();
    assert_eq!(first.value, SyntaxValue::Int(3194));
    assert_eq!(first.coding, BitCoding::SignedRice(11));
    assert_eq!(first.span.start, BitPos::new(11, 3));
    assert_eq!(first.span.end, BitPos::new(13, 2));
    let info = StreamInfo::decode_exact(D2_INFO).unwrap();
    let indexed = IndexedFrame::decode_with_exact(D2_FIXED, &info).unwrap();
    assert_eq!(indexed.index().sample(0, 1).unwrap().bit_range(), 91..106);
    assert_eq!(tree.node_at_bit(BitPos::new(12, 0)), BitHit::Node(first.id));
    let (tail, _) = check_frame(D2_INFO, D2_LAST);
    assert_eq!(tail.sample_range(FrameBoundary::Last).unwrap(), 16..19);
    assert_eq!(tail.subframes()[1].wasted_bits(), 1);
}

#[test]
fn linear_prediction_keeps_signed_coefficients_and_escape_partitions() {
    let (frame, tree) = check_frame(D3_INFO, D3_LPC);
    assert_eq!(frame.sample_range(FrameBoundary::Last).unwrap(), 0..24);
    let Samples::Predicted(p) = frame.subframes()[0].samples() else {
        panic!()
    };
    let lpc = p.linear().unwrap();
    assert_eq!(lpc.precision(), 4);
    assert_eq!(lpc.right_shift(), 2);
    assert_eq!(lpc.coefficients(), &[7, -6, 2]);
    assert_eq!(p.warm_up(), &[0, 79, 111]);
    let modes = p
        .residual()
        .partitions()
        .iter()
        .map(|part| part.coding())
        .collect::<Vec<_>>();
    use ResidualCoding::{Raw, Rice};
    assert_eq!(modes, [Rice(3), Raw(5), Rice(2), Rice(1)]);
    let node = tree
        .find_by_path("linear.coefficient[1].coefficients")
        .unwrap();
    assert_eq!(node.value, SyntaxValue::Int(-6));
    assert_eq!(node.span.start, BitPos::new(12, 5));
    assert_eq!(node.span.end, BitPos::new(13, 1));
    assert_eq!(tree.node_at_bit(BitPos::new(12, 6)), BitHit::Node(node.id));
}

// Build a separately bounded 8-bit, mono frame with an explicit block size.
fn mono(count: u8, fields: &[(u32, u64)]) -> Bytes {
    synthetic(0x02, count, fields)
}

fn synthetic(assignment_and_depth: u8, count: u8, fields: &[(u32, u64)]) -> Bytes {
    let mut frame = vec![0xff, 0xf8, 0x68, assignment_and_depth, 0];
    frame.push(count - 1);
    synthetic_block(frame, fields)
}

fn synthetic_block(mut frame: Vec<u8>, fields: &[(u32, u64)]) -> Bytes {
    use wire_codec::{
        BitWrite, MsbBitWriter,
        crc::{crc8_07, crc16_8005},
    };
    frame.push(crc8_07(0, &frame));
    let mut bits = MsbBitWriter::new();
    for &(width, value) in fields {
        bits.write_bits(width, value).unwrap();
    }
    bits.byte_align_zero();
    frame.extend_from_slice(&bits.into_bytes());
    frame.extend_from_slice(&crc16_8005(0, &frame).to_be_bytes());
    frame.into()
}

fn invalid_frame(input: Bytes, field: &str) -> FlacError {
    let info = StreamInfo::decode_exact(D3_INFO).unwrap();
    let mut plain = ByteReader::new(input.clone());
    let error = Frame::decode_with(&mut plain, &info).unwrap_err();
    let (report, rest) = Frame::inspect_prefix_with(input, &info);
    assert_eq!(
        error.to_string(),
        report.parsed.unwrap_err().to_string(),
        "{field}"
    );
    assert_eq!(plain.into_inner(), rest);
    let diagnostic = &report.tree.diagnostics[0];
    let node = report.tree.get(diagnostic.node_id).unwrap();
    assert_eq!(node.name(), field, "{error}");
    assert_eq!(node.status, NodeStatus::Invalid, "{field}");
    assert_eq!(node.span, diagnostic.span);
    assert!(report.tree.find_by_path("header.header_crc8").is_some());
    error
}

#[test]
fn constants_zero_width_escape_and_rice5_preserve_sample_counts() {
    let constant = mono(3, &[(8, 0), (8, 0x80)]);
    let (frame, _) = check_frame(D3_INFO, &constant);
    assert!(matches!(
        frame.subframes()[0].samples(),
        Samples::Constant(-128)
    ));
    assert!(matches!(
        frame.sample_range(FrameBoundary::Last),
        Err(FlacError::FrameSize { .. })
    ));

    // Four samples, fixed order 0, two partitions. First two are
    // implicit zeroes. Parameter 30 gives two 31-bit Rice codewords.
    let raw = mono(
        4,
        &[
            (8, 0x10),
            (2, 1),
            (4, 1),
            (5, 31),
            (5, 0),
            (5, 30),
            (31, 1 << 30 | 1),
            (31, 1 << 30 | 2),
        ],
    );
    let (frame, tree) = check_frame(D3_INFO, &raw);
    let Samples::Predicted(p) = frame.subframes()[0].samples() else {
        panic!()
    };
    let r = p.residual();
    assert_eq!(r.method(), ResidualMethod::Rice5);
    assert_eq!(r.partitions()[0].coding(), ResidualCoding::Raw(0));
    assert_eq!(r.partitions()[1].coding(), ResidualCoding::Rice(30));
    assert_eq!(r.values(), &[0, 0, -1, 1]);
    assert!(tree.find_by_path("partitions[0].sample[0]").is_none());
    assert_eq!(
        tree.find_by_path("partitions[1].sample[2].values")
            .unwrap()
            .value,
        SyntaxValue::Int(-1)
    );
}

#[test]
fn invalid_subframe_fields_are_local_and_do_not_fall_through_to_crc() {
    for code in (2..=7).chain(13..=31) {
        let err = invalid_frame(mono(8, &[(8, code << 1)]), "subframe_type");
        assert!(matches!(err,FlacError::SubframeType(actual) if u64::from(actual)==code));
    }
    assert!(matches!(
        invalid_frame(mono(8, &[(8, 0x80)]), "zero_padding"),
        FlacError::SubframePadding
    ));
    assert!(matches!(
        invalid_frame(mono(1, &[(8, 0x12)]), "subframe_type"),
        FlacError::PredictorOrder { .. }
    ));
    assert!(matches!(
        invalid_frame(mono(8, &[(8, 0x01), (8, 1)]), "wasted_bits_minus_one"),
        FlacError::Wire(WireCodecError::ValueOutOfRange { .. })
    ));
    assert!(matches!(
        invalid_frame(
            mono(2, &[(8, 0x40), (8, 0), (4, 15)]),
            "precision_minus_one"
        ),
        FlacError::PredictorPrecision
    ));
    assert!(matches!(
        invalid_frame(
            mono(2, &[(8, 0x40), (8, 0), (4, 0), (5, 16)]),
            "right_shift"
        ),
        FlacError::NegativeShift(-16)
    ));
    for method in [2, 3] {
        assert!(matches!(
            invalid_frame(mono(4, &[(8, 0x10), (2, method)]), "method"),
            FlacError::ResidualMethod(_)
        ));
    }
    for (count, order) in [(5, 1), (4, 2), (4, 15)] {
        assert!(matches!(
            invalid_frame(
                mono(count, &[(8, 0x12), (8, 0), (2, 0), (4, order)]),
                "partition_order"
            ),
            FlacError::PartitionOrder { .. }
        ));
    }
    // Parameter 30, unary quotient 3 and all remainder bits set.
    let minimum = mono(
        1,
        &[
            (8, 0x10),
            (2, 1),
            (4, 0),
            (5, 30),
            (4, 1),
            (30, (1 << 30) - 1),
        ],
    );
    assert!(matches!(
        invalid_frame(minimum, "values"),
        FlacError::ResidualLimit
    ));
}

#[test]
fn footer_padding_and_checksum_are_distinct_failures() {
    let bad_padding = mono(1, &[(8, 0x10), (2, 0), (4, 0), (4, 0), (1, 1), (1, 1)]);
    assert!(matches!(
        invalid_frame(bad_padding, "zero_padding"),
        FlacError::FramePadding
    ));
    let mut raw = D3_LPC.to_vec();
    *raw.last_mut().unwrap() ^= 1;
    assert!(matches!(
        invalid_frame(raw.into(), "crc16"),
        FlacError::FrameCrc {
            expected: 0x57a3,
            actual: 0x57a2
        }
    ));
}

#[test]
fn verbatim_middle_page_and_prefixed_reader_keep_frame_relative_codes() {
    use wire_codec::{InspectOptions, TableSelection};
    let info = StreamInfo::decode_exact(D3_INFO).unwrap();
    let mut fields = vec![(8, 2)];
    fields.extend((0..240).map(|n| (8, n)));
    let raw = mono(240, &fields);
    let mut reader = ByteReader::new(Bytes::from([&[9; 13][..], &raw].concat()));
    reader.advance(13).unwrap();
    let indexed = IndexedFrame::decode_with(&mut reader, &info).unwrap();
    assert!(reader.into_inner().is_empty());
    assert_eq!(
        indexed,
        IndexedFrame::decode_with_exact(raw.clone(), &info).unwrap()
    );
    let options =
        InspectOptions::default().with_table_selection(TableSelection::containing_byte(128, 8));
    let report = IndexedFrame::inspect_bytes_with_options(raw, &info, options);
    assert_eq!(report.parsed.unwrap(), indexed);
    assert_eq!(report.tree.omitted_ranges().len(), 2);
    for i in 0..240 {
        let code = indexed.index().sample(0, i).unwrap();
        let start = (8 + i as u32) * 8;
        assert_eq!(code.field(), SampleField::Verbatim);
        assert_eq!(code.bit_range(), start..start + 8);
        assert_eq!(
            report
                .tree
                .find_by_path(&format!("sample[{i}].samples"))
                .is_some(),
            (120..128).contains(&i)
        );
    }
}

#[test]
fn first_zero_width_partition_starts_after_the_predictor_warm_up() {
    let raw = mono(
        8,
        &[
            (8, 0x14),
            (8, 5),
            (8, 6),
            (2, 0),
            (4, 1),
            (4, 15),
            (5, 0),
            (4, 15),
            (5, 0),
        ],
    );
    let (frame, _) = check_frame(D3_INFO, &raw);
    let indexed = IndexedFrame::decode_with_exact(raw, frame.stream_info()).unwrap();
    let rows = indexed.index().codes(0).unwrap();
    assert_eq!(
        rows.iter().map(|r| r.end_sample()).collect::<Vec<_>>(),
        [1, 2, 4, 8]
    );
    assert_eq!(rows[0].field(), SampleField::WarmUp);
    assert_eq!(rows[1].field(), SampleField::WarmUp);
    assert_eq!(
        rows[2].field(),
        SampleField::Residual(ResidualCoding::Raw(0))
    );
    assert_eq!(rows[2].bit_range(), 90..95);
    assert_eq!(rows[3].bit_range(), 99..104);
}

#[test]
fn truncated_large_blocks_stop_at_the_first_missing_field_with_and_without_an_index() {
    use wire_codec::crc::crc8_07;
    let info = StreamInfo::decode_exact(D3_INFO).unwrap();
    for (size, body) in [
        (u16::MAX, &[0x02][..]),       // Verbatim, no literal
        (u16::MAX, &[0x10, 0x00][..]), // Fixed(0), one truncated partition
        (32_768, &[0x10, 0x3c][..]),   // 32,768 partitions
        (32_768, &[0x10, 0x7c][..]),   // Rice5
    ] {
        let mut raw = vec![0xff, 0xf8, 0x78, 0x02, 0];
        raw.extend_from_slice(&(size - 1).to_be_bytes());
        raw.push(crc8_07(0, &raw));
        raw.extend_from_slice(body);
        let input = Bytes::from(raw);
        let mut plain = ByteReader::new(input.clone());
        let mut indexed = ByteReader::new(input.clone());
        let error = Frame::decode_with(&mut plain, &info).unwrap_err();
        let indexed_error = IndexedFrame::decode_with(&mut indexed, &info).unwrap_err();
        assert!(matches!(
            error,
            FlacError::Wire(WireCodecError::UnexpectedEof { .. })
        ));
        assert_eq!(indexed_error.to_string(), error.to_string());
        let (report, rest) = Frame::inspect_prefix_with(input.clone(), &info);
        let (indexed_report, indexed_rest) = IndexedFrame::inspect_prefix_with(input, &info);
        assert_eq!(plain.into_inner(), rest);
        assert_eq!(indexed.into_inner(), rest);
        assert_eq!(indexed_rest, rest);
        assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
        assert_eq!(
            indexed_report.parsed.unwrap_err().to_string(),
            error.to_string()
        );
        assert_eq!(indexed_report.tree.nodes, report.tree.nodes);
        assert_eq!(indexed_report.tree.diagnostics, report.tree.diagnostics);
        assert!(
            report
                .tree
                .nodes
                .iter()
                .any(|n| n.status == NodeStatus::Truncated)
        );
    }
}

#[test]
fn shared_fields_have_one_run_per_channel_even_at_the_maximum_block_size() {
    let info = StreamInfo::decode_exact(D3_INFO).unwrap();
    let cases = [
        (
            [(8, 0), (8, 0x80)].as_slice(),
            SampleField::Constant,
            8usize,
        ),
        (
            &[(8, 0x10), (2, 0), (4, 0), (4, 15), (5, 0)],
            SampleField::Residual(ResidualCoding::Raw(0)),
            5,
        ),
    ];
    for (fields, field, bits) in cases {
        let raw = synthetic_block(
            vec![0xff, 0xf8, 0x78, 0x72, 0, 0xff, 0xfe],
            &fields.repeat(8),
        );
        let indexed = IndexedFrame::decode_with_exact(raw.clone(), &info).unwrap();
        let report = IndexedFrame::inspect_bytes_with(raw.clone(), &info);
        assert_eq!(report.parsed.unwrap(), indexed);
        let (frame, index) = indexed.into_parts();
        assert_eq!(frame.header().block_size(), u16::MAX);
        let mut previous_end = 0;
        for channel in 0..8 {
            let row = index.sample(channel, 0).unwrap();
            assert_eq!(index.codes(channel).unwrap(), &[row]);
            assert_eq!(row.end_sample(), u16::MAX);
            assert_eq!(row.field(), field);
            assert_eq!(row.bit_range().len(), bits);
            assert!(row.bit_range().start > previous_end);
            previous_end = row.bit_range().end;
            assert_eq!(index.sample(channel, 65_534), Some(row));
            assert!(index.sample(channel, 65_535).is_none());
        }
        assert!(index.sample(8, 0).is_none());
        // A tiny prefix declaring the same block never yields a usable index.
        for n in 0..=9 {
            let prefix = raw.slice(..n);
            let (plain, tail) = Frame::inspect_prefix_with(prefix.clone(), &info);
            let (indexed, rest) = IndexedFrame::inspect_prefix_with(prefix, &info);
            assert_eq!(rest, tail);
            assert_eq!(
                indexed.parsed.unwrap_err().to_string(),
                plain.parsed.unwrap_err().to_string()
            );
            assert_eq!(indexed.tree.nodes, plain.tree.nodes);
        }
    }
}

#[test]
fn folding_partitions_preserves_all_channels_without_nested_allocations() {
    use wire_codec::{
        BitWrite, InspectOptions, MsbBitWriter, TableSelection,
        crc::{crc8_07, crc16_8005},
    };
    // Eight channels of 16,384 samples. Each of the 256 partitions
    // fits on one page individually, but the frame has 131,072 values.
    let mut raw = vec![0xff, 0xf8, 0x78, 0x72, 0, 0x3f, 0xff];
    raw.push(crc8_07(0, &raw));
    let mut bits = MsbBitWriter::new();
    for _ in 0..8 {
        bits.write_bits(8, 0x10).unwrap();
        bits.write_bits(2, 0).unwrap();
        bits.write_bits(4, 8).unwrap();
        for _ in 0..256 {
            bits.write_bits(4, 0).unwrap();
            bits.write_bits(64, u64::MAX).unwrap();
        }
    }
    bits.byte_align_zero();
    raw.extend_from_slice(&bits.into_bytes());
    raw.extend_from_slice(&crc16_8005(0, &raw).to_be_bytes());
    let info = StreamInfo::decode_exact(D3_INFO).unwrap();
    let raw = Bytes::from(raw);
    let frame = Frame::decode_with_exact(raw.clone(), &info).unwrap();
    let report = Frame::inspect_bytes_with(raw.clone(), &info);
    assert_eq!(report.parsed.unwrap(), frame);
    let tree = report.tree;
    assert!(!tree.output_budget_exhausted);
    assert_eq!(tree.omitted_ranges().len(), 8);
    assert_eq!(tree.omitted_entry_count(), 8 * (256 - 64));
    assert!(tree.find_by_path("crc16").is_some());
    for (index, s) in frame.subframes().iter().enumerate() {
        let Samples::Predicted(p) = s.samples() else {
            panic!()
        };
        assert_eq!(p.residual().values().len(), 16384);
        assert_eq!(p.residual().partitions().len(), 256);
        let node = tree.find_by_path(&format!("subframes[{index}]")).unwrap();
        let bits = node.span.start.to_wire_bits() as usize..node.span.end.to_wire_bits() as usize;
        assert_eq!(bits, s.bit_range());
    }
    let selection = TableSelection::containing_byte(raw.len() - 3, 8);
    let options = InspectOptions::default().with_table_selection(selection);
    let indexed = IndexedFrame::decode_with_exact(raw.clone(), &info).unwrap();
    let report = IndexedFrame::inspect_bytes_with_options(raw.clone(), &info, options.clone());
    assert_eq!(report.parsed.unwrap(), indexed);
    let last = indexed.index().sample(7, 16_383).unwrap();
    assert_eq!(last.field(), SampleField::Residual(ResidualCoding::Rice(0)));
    assert_eq!(last.bit_range().len(), 1);
    let mut corrupt = raw.to_vec();
    *corrupt.last_mut().unwrap() ^= 1;
    let failure = IndexedFrame::inspect_bytes_with(Bytes::from(corrupt), &info);
    assert!(matches!(failure.parsed, Err(FlacError::FrameCrc { .. })));
    assert_eq!(
        failure.tree.find_by_path("crc16").unwrap().status,
        NodeStatus::Invalid
    );
    let selected = Frame::inspect_bytes_with_options(raw, &info, options);
    assert_eq!(selected.parsed.unwrap(), frame);
    assert!(
        selected
            .tree
            .find_by_path("subframes[7].samples.residual.partitions[255].sample[16383].values")
            .is_some()
    );
}

#[test]
fn nested_pages_keep_the_consumed_prefix_of_a_failing_partition() {
    use wire_codec::{InspectOptions, TableSelection};
    // Fixed predictor of order zero, 128 partitions of 128 samples.
    // Skip 70 partitions with the all-zero escape. In partition 70,
    // follow 100 good Rice-5 codes with an illegal signed minimum.
    let mut fields = vec![(8, 0x10), (2, 1), (4, 7)];
    for _ in 0..70 {
        fields.extend([(5, 31), (5, 0)]);
    }
    fields.push((5, 30));
    fields.extend([(31, 1 << 30); 100]);
    let start = 8 * 8 + fields.iter().map(|(n, _)| *n as usize).sum::<usize>();
    fields.push((34, (1 << 31) - 1));
    let bad = synthetic_block(vec![0xff, 0xf8, 0x78, 0x02, 0, 0x3f, 0xff], &fields);
    let info = StreamInfo::decode_exact(D3_INFO).unwrap();
    let first_byte = start.div_ceil(8);
    for (input, status) in [
        (bad.clone(), NodeStatus::Invalid),
        (bad.slice(..first_byte + 1), NodeStatus::Truncated),
    ] {
        let mut reader = ByteReader::new(input.clone());
        let error = Frame::decode_with(&mut reader, &info).unwrap_err();
        let tail = reader.into_inner();
        assert!(matches!(
            (&error, status),
            (FlacError::ResidualLimit, NodeStatus::Invalid)
                | (
                    FlacError::Wire(WireCodecError::UnexpectedEof { .. }),
                    NodeStatus::Truncated
                )
        ));
        // Exercise both folded levels, then select a valid prefix in
        // the failing partition and the consumed part of the bad code.
        for byte in [None, Some(first_byte - 6), Some(first_byte)] {
            let mut options = InspectOptions::default();
            if let Some(offset) = byte {
                options = options.with_table_selection(TableSelection::containing_byte(offset, 8));
            }
            let (indexed, indexed_rest) =
                IndexedFrame::inspect_prefix_with_options(input.clone(), &info, options.clone());
            let (report, rest) = Frame::inspect_prefix_with_options(input.clone(), &info, options);
            assert_eq!(indexed_rest, tail);
            assert_eq!(indexed.parsed.unwrap_err().to_string(), error.to_string());
            assert_eq!(indexed.tree.nodes, report.tree.nodes);
            assert_eq!(indexed.tree.diagnostics, report.tree.diagnostics);
            assert_eq!(rest, tail);
            assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
            let tree = report.tree;
            let path = "partitions[70].sample[9060].values";
            let node = tree.find_by_path(path).unwrap();
            assert_eq!(node.status, status);
            assert_eq!(tree.diagnostics[0].node_id, node.id);
            assert_eq!(node.span.start.to_wire_bits() as usize, start);
            let ranges: Vec<_> = tree
                .omitted_ranges()
                .iter()
                .map(|node| {
                    let SyntaxValue::OmittedRange {
                        start_index,
                        end_index,
                        ..
                    } = node.value
                    else {
                        unreachable!()
                    };
                    start_index..end_index
                })
                .collect();
            if byte == Some(first_byte) {
                assert_eq!(
                    tree.node_at_bit(BitPos::from_byte(first_byte)),
                    BitHit::Node(node.id)
                );
            }
            if byte.is_none() {
                assert_eq!(ranges, [64..70, 9024..9060]);
            } else {
                assert_eq!(ranges, [0..64, 8960..9056]);
                for sample in 9056..9060 {
                    assert!(
                        tree.find_by_path(&format!("partitions[70].sample[{sample}].values"))
                            .is_some()
                    );
                }
            }
        }
    }
}

#[test]
fn an_invalid_sample_in_a_folded_partition_keeps_both_indices() {
    // A raw-width zero escape in every earlier partition, then a
    // forbidden signed Rice value hidden in the last partition.
    let mut bits = vec![(8, 0x10), (2, 1), (4, 7)];
    for _ in 0..127 {
        bits.extend([(5, 31), (5, 0)]);
    }
    bits.extend([(5, 30), (34, (1 << 31) - 1)]);
    let bad = mono(128, &bits);
    let info = StreamInfo::decode_exact(D3_INFO).unwrap();
    let report = Frame::inspect_bytes_with(bad.clone(), &info);
    assert!(matches!(
        Frame::decode_with_exact(bad, &info),
        Err(FlacError::ResidualLimit)
    ));
    assert!(matches!(report.parsed, Err(FlacError::ResidualLimit)));
    let node = report
        .tree
        .find_by_path("partitions[127].sample[127].values")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(report.tree.diagnostics[0].node_id, node.id);
    assert_eq!(report.tree.omitted_entry_count(), 63);
}

#[test]
fn paged_rice_and_raw_errors_keep_their_subframe_indices() {
    use wire_codec::{InspectOptions, TableSelection, TableWindow};
    let info = StreamInfo::decode_exact(D3_INFO).unwrap();
    // Fixed order one. Partition zero has one warm-up and 79 signed
    // Rice codewords. The other 80 values use the four-bit escape.
    let mut fields = vec![(8, 0x12), (8, 0x7f), (2, 0), (4, 1), (4, 1)];
    fields.extend([(2, 2); 79]);
    fields.extend([(4, 15), (5, 4)]);
    fields.extend([(4, 14); 80]);
    let raw = mono(160, &fields);
    let report = Frame::inspect_bytes_with(raw.clone(), &info);
    let frame = report.parsed.unwrap();
    assert_eq!(frame, Frame::decode_with_exact(raw.clone(), &info).unwrap());
    let tree = report.tree;
    assert_eq!(tree.omitted_entry_count(), 31);
    assert_eq!(tree.omitted_ranges().len(), 2);
    check_coverage(&tree, raw.len());
    let mut options = InspectOptions::default();
    for (partition, idx) in [(0, 79), (1, 159)] {
        let path = format!(
            "partitions[{partition}].sample[{}]",
            if partition == 0 { 1 } else { 80 }
        );
        let start = tree.find_by_path(&path).unwrap().span.start;
        options = options.with_table_selection(TableSelection::window_at_bit(
            start,
            TableWindow::new(idx, idx + 1),
        ));
    }
    let selected = Frame::inspect_bytes_with_options(raw.clone(), &info, options);
    assert_eq!(selected.parsed.unwrap(), frame);
    check_coverage(&selected.tree, raw.len());
    for (p, index, value, width) in [(0, 79, 0, 2), (1, 159, -2, 4)] {
        let path = format!("partitions[{p}].sample[{index}].values");
        let node = selected.tree.find_by_path(&path).unwrap();
        assert_eq!(node.value, SyntaxValue::Int(value));
        assert_eq!(node.span.effective_bits, width);
        assert_eq!(
            selected.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
        assert!(tree.find_by_path(&path).is_none());
    }

    // The very last value, outside the visible page, is forbidden.
    let mut values = vec![(8, 0x10), (2, 1), (4, 0), (5, 30)];
    values.extend([(31, 1 << 30); 65]);
    values.push((34, (1 << 31) - 1));
    let bad = mono(66, &values);
    let report = Frame::inspect_bytes_with(bad.clone(), &info);
    assert!(matches!(
        Frame::decode_with_exact(bad, &info),
        Err(FlacError::ResidualLimit)
    ));
    assert!(matches!(report.parsed, Err(FlacError::ResidualLimit)));
    let field = report
        .tree
        .find_by_path("partitions[0].sample[65].values")
        .unwrap();
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(field.id, report.tree.diagnostics[0].node_id);
}

#[test]
fn syntax_budget_cannot_skip_footer_verification_or_hide_a_channel_range() {
    use wire_codec::crc::{crc8_07, crc16_8005};
    // Explicitly expand a maximum-size verbatim block to exercise
    // exhaustion even after the default inspection starts folding rows.
    let full = wire_codec::InspectOptions::new().with_table_inline_limit(usize::MAX);
    let info = StreamInfo::decode_exact(D3_INFO).unwrap();
    let mut block = vec![0xff, 0xf8, 0x78, 0x02, 0, 0xff, 0xfe];
    block.push(crc8_07(0, &block));
    block.push(2);
    block.resize(block.len() + usize::from(u16::MAX), 0x7f);
    let end = block.len() * 8;
    block.extend_from_slice(&crc16_8005(0, &block).to_be_bytes());
    let inspect = |data: &[u8]| {
        Frame::inspect_bytes_with_options(Bytes::copy_from_slice(data), &info, full.clone())
    };
    let report = inspect(&block);
    assert!(report.tree.output_budget_exhausted);
    let frame = report.parsed.unwrap();
    assert_eq!(frame, Frame::decode_with_exact(&block[..], &info).unwrap());
    assert_eq!(frame.subframes()[0].bit_range(), 64..end);
    drop(report.tree);
    let report = Frame::inspect_slice_with(&block, &info);
    assert_eq!(report.parsed.unwrap(), frame);
    let t = report.tree;
    assert!(!t.output_budget_exhausted);
    assert_eq!(
        t.omitted_entry_count(),
        u64::from(u16::MAX) - wire_codec::DEFAULT_TABLE_INLINE_LIMIT as u64
    );
    assert_eq!(
        t.find_by_path("crc16").unwrap().span.byte_range(),
        block.len() - 2..block.len()
    );
    check_coverage(&t, block.len());
    let options = wire_codec::InspectOptions::new().with_table_selection(
        wire_codec::TableSelection::containing_byte(block.len() - 3, 8),
    );
    let last = Frame::inspect_bytes_with_options(Bytes::copy_from_slice(&block), &info, options);
    let value = last
        .tree
        .find_by_path("subframes[0].sample[65534].samples")
        .unwrap();
    assert_eq!(value.span.byte_range(), block.len() - 3..block.len() - 2);
    assert_eq!(value.value, SyntaxValue::Int(127));
    assert_eq!(last.parsed.unwrap(), frame);
    *block.last_mut().unwrap() ^= 1;
    let bad = Frame::inspect_slice_with(&block, &info);
    assert_eq!(
        bad.tree.find_by_path("crc16").unwrap().status,
        NodeStatus::Invalid
    );
    assert!(matches!(bad.parsed, Err(FlacError::FrameCrc { .. })));
    let report = inspect(&block);
    assert!(report.tree.output_budget_exhausted);
    assert!(matches!(report.parsed, Err(FlacError::FrameCrc { .. })));
    assert!(matches!(
        Frame::decode_with_exact(&block[..], &info),
        Err(FlacError::FrameCrc { .. })
    ));
}

#[test]
fn inherited_precision_and_one_sided_frame_bounds_use_the_current_stream() {
    use wire_codec::{
        BitWrite, MsbBitWriter,
        crc::{crc8_07, crc16_8005},
    };
    for precision in [4u8, 10, 20, 32] {
        let mut header = vec![0xff, 0xf8, 0x60, 0, 0, 0];
        header.push(crc8_07(0, &header));
        let mut bits = MsbBitWriter::new();
        bits.write_bits(8, 0).unwrap();
        bits.write_bits(precision.into(), 1 << (precision - 1))
            .unwrap();
        bits.byte_align_zero();
        header.extend_from_slice(&bits.into_bytes());
        header.extend_from_slice(&crc16_8005(0, &header).to_be_bytes());
        let mut data = D3_INFO.to_vec();
        data[4..10].fill(0);
        data[if precision < 16 { 6 } else { 9 }] = header.len() as u8;
        let properties = (0xfffffu64 << 44) | (u64::from(precision - 1) << 36) | 1;
        data[10..18].copy_from_slice(&properties.to_be_bytes());
        data[18..].fill(0);
        let (frame, _) = check_frame(&data, &header);
        assert_eq!(frame.sample_range(FrameBoundary::Last).unwrap(), 0..1);
        let Samples::Constant(value) = frame.subframes()[0].samples() else {
            panic!()
        };
        assert_eq!(*value, -(1i64 << (precision - 1)));
        #[cfg(feature = "decode")]
        assert_eq!(
            frame.decode_pcm(FrameBoundary::Last).unwrap(),
            [*value as i32]
        );
    }
}

#[test]
fn decorrelated_channels_can_straddle_bytes_and_need_a_signed_33rd_bit() {
    use wire_codec::{
        BitWrite, MsbBitWriter,
        crc::{crc8_07, crc16_8005},
    };
    // One sample, 32-bit side/right. L = i32::MAX, R = i32::MIN.
    let mut raw = vec![0xff, 0xf8, 0x60, 0x9e, 0, 0];
    raw.push(crc8_07(0, &raw));
    let mut body = MsbBitWriter::new();
    body.write_bits(8, 0).unwrap();
    body.write_bits(33, 0xffff_ffff).unwrap();
    body.write_bits(8, 0).unwrap();
    body.write_bits(32, 0x8000_0000).unwrap();
    body.byte_align_zero();
    raw.extend_from_slice(&body.into_bytes());
    raw.extend_from_slice(&crc16_8005(0, &raw).to_be_bytes());
    let mut info = EXAMPLE[8..42].to_vec();
    info[4..10].fill(0);
    info[13] = 0xf0;
    info[12] |= 1;
    info[18..].fill(0);
    let (frame, tree) = check_frame(&info, &raw);
    #[cfg(feature = "decode")]
    assert_eq!(
        frame.decode_pcm(FrameBoundary::Last).unwrap(),
        [i32::MAX, i32::MIN]
    );
    let channels = frame.subframes();
    assert_eq!(channels[0].bit_range(), 56..97);
    assert_eq!(channels[1].bit_range(), 97..137);
    assert!(matches!(
        channels[0].samples(),
        Samples::Constant(4_294_967_295)
    ));
    assert!(matches!(
        channels[1].samples(),
        Samples::Constant(-2_147_483_648)
    ));
    let next = tree.find_by_path("subframes[1].zero_padding").unwrap();
    assert_eq!(next.span.start, BitPos::new(12, 1));
    assert_eq!(tree.node_at_bit(BitPos::new(12, 1)), BitHit::Node(next.id));
}
