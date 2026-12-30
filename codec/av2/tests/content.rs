//! AV2 v1.0.0 §§5.15, 6.14 and 7.3.8.10–11. The CI bytes below were
//! assembled from the syntax tables, independently of the codec reader.
use bytes::Bytes;
use codec_av2::{
    assembly::{Av2AssemblyError as Problem, Av2RandomAccess, Av2TemporalAssembler},
    content::{
        Av2AspectRatioIdc, Av2ChromaPosition, Av2Color, Av2ColorDescriptionIdc as Id,
        Av2ContentInterpretation, Av2MatrixCoefficients as Matrix, Av2ScanType,
        Av2TransferCharacteristics as Transfer,
    },
    errors::{Av2CodecError, Av2CodecResult},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuStream, Av2ObuType as Kind},
};
use wire_codec::{
    BitHit, BitPos, NodeStatus, SyntaxTree, SyntaxValue, WireDecode, WireEncode, WireInspect,
    cicp::CicpMatrixCoefficientsV4 as CicpMatrix,
};

const IVF: &[u8] = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
const BT709: &[u8] = &[3, 0x60, 0x60, 0x34];
const PQ: &[u8] = &[3, 0x60, 0x60, 0x44];
const EMPTY: &[u8] = &[3, 0x60, 0, 0x40];
const CLOCK: &[u8] = &[0x0b, 0x60, 4, 0, 0, 3, 0xe9, 0, 0, 0x75, 0x30, 0xa4];
const ALL: &[u8] = &[
    0x12, 0x60, 0xbc, 0x01, 0x22, 0x01, 0x36, 0x6f, 0xf2, 0x90, 0, 0, 0x0f, 0xa4, 0, 0x03, 0xa9,
    0x82, 0x90,
];

fn obu(raw: &[u8]) -> Av2Obu {
    Av2Obu::decode_exact(raw).unwrap()
}

fn content(raw: &[u8]) -> Av2ContentInterpretation {
    let parsed = obu(raw);
    assert_eq!(parsed, Av2Obu::inspect_slice(raw).parsed.unwrap());
    assert_eq!(parsed.encode_to_vec().unwrap(), raw);
    *parsed.content_interpretation().unwrap()
}

#[test]
fn canonical_ci_from_container_properties_uses_the_independent_syntax_vectors() {
    for raw in [
        ALL,
        EMPTY,
        BT709,
        PQ,
        CLOCK,
        &[3, 0x60, 0x60, 0x9a],
        &[7, 0x60, 0x60, 0xff, 0xff, 0xff, 0xfe, 0xe8],
        &[5, 0x60, 0x38, 0x56, 0xc3, 0x90],
    ] {
        let value = content(raw);
        let record = value.to_obu(0, None).unwrap();
        assert_eq!(record.encode_to_vec().unwrap(), raw);
        let explicit = value.to_obu(2, Some((1, 3))).unwrap();
        assert_eq!(explicit.payload(), record.payload());
        assert_eq!(explicit.header().tlayer_id(), 2);
        assert_eq!(explicit.header().mlayer_id(), 1);
        assert_eq!(explicit.header().xlayer_id(), 3);
    }
    // Constructed records use the shortest length and zero-alignment.
    let padded = [0x84, 0, 0x60, 0x60, 0x34, 0];
    assert_eq!(content(&padded).to_obu(0, None).unwrap(), obu(BT709));
}

#[test]
fn ci_writer_refuses_unrepresentable_properties_and_invalid_layers() {
    let mut value = content(ALL);
    assert!(value.to_obu(4, None).is_err());
    assert!(value.to_obu(0, Some((0, 31))).is_err());
    value.aspect_ratio.as_mut().unwrap().ci_sar_width = u32::MAX;
    assert!(value.to_obu(0, None).is_err());
    let mut value = content(BT709);
    value
        .color_description
        .as_mut()
        .unwrap()
        .ci_color_description_idc = Id::Explicit;
    assert!(value.to_obu(0, None).is_err());
}

fn path(name: &str) -> String {
    format!("open_bitstream_unit.content_interpretation_obu.{name}")
}

fn partition(tree: &SyntaxTree, bytes: usize) {
    assert!(tree.diagnostics.is_empty() && !tree.output_budget_exhausted);
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..bytes);
    for node in &tree.nodes {
        assert_eq!(node.status, NodeStatus::Ok, "{}", node.name());
        let mut next = node.span.start;
        for child in tree
            .nodes
            .iter()
            .filter(|c| c.parent == Some(node.id) && c.span.effective_bits != 0)
        {
            assert_eq!(child.span.start, next, "{}", child.name());
            assert!(child.span.end.to_wire_bits() <= node.span.end.to_wire_bits());
            next = child.span.end;
        }
        if next != node.span.start {
            assert_eq!(next, node.span.end, "{}", node.name());
        }
    }
}

#[test]
fn full_syntax_uses_physical_bit_coordinates_and_keeps_the_next_record() {
    use SyntaxValue::{Bool, UInt};
    let input = Bytes::from([ALL, BT709].concat());
    let (decoded, remainder) = Av2Obu::decode_prefix(input.clone()).unwrap();
    let (report, tail) = Av2Obu::inspect_prefix(input.clone());
    assert_eq!(tail, remainder);
    assert_eq!(remainder.as_ref(), BT709);
    assert_eq!(decoded, report.parsed.unwrap());
    assert_eq!(decoded.payload().as_ptr(), input[2..].as_ptr());
    assert_eq!(decoded.encode_to_vec().unwrap(), ALL);
    let value = decoded.content_interpretation().unwrap();
    assert_eq!(value.ci_scan_type_idc, Av2ScanType::InterlacedField);
    assert_eq!(
        value.color(),
        Some(Av2Color::try_new(9, 16, 9, true).unwrap())
    );
    let grid = value.chroma_positions.unwrap();
    assert_eq!(
        grid.ci_chroma_sample_position_top,
        Av2ChromaPosition::TopLeft
    );
    assert_eq!(
        grid.ci_chroma_sample_position_bottom,
        Av2ChromaPosition::Bottom
    );
    let sar = value.aspect_ratio.unwrap();
    assert_eq!(sar.ci_aspect_ratio_idc, Av2AspectRatioIdc::Extended);
    assert_eq!(sar.ratio(), Some((4, 3)));
    let clock = value.timing_info.unwrap();
    assert_eq!(clock.num_units_in_display_tick.get(), 1001);
    assert_eq!(clock.time_scale.get(), 60_000);
    assert_eq!(clock.num_ticks_per_picture_minus_1, Some(1));
    let tree = report.tree;
    partition(&tree, ALL.len());
    for (name, first, end, expected) in [
        ("ci_scan_type_idc", 16, 18, UInt(2)),
        ("ci_color_description_present_flag", 18, 19, Bool(true)),
        ("ci_chroma_sample_position_present_flag", 19, 20, Bool(true)),
        ("ci_aspect_ratio_info_present_flag", 20, 21, Bool(true)),
        ("ci_timing_info_present_flag", 21, 22, Bool(true)),
        ("ci_reserved_2bit", 22, 24, UInt(0)),
        (
            "ci_color_description_idc.prefix[0].rg_bit",
            24,
            25,
            Bool(false),
        ),
        ("ci_color_description_idc.remainder", 25, 27, UInt(0)),
        ("ci_color_description_idc.value", 27, 27, UInt(0)),
        ("ci_color_primaries", 27, 35, UInt(9)),
        ("ci_transfer_characteristics", 35, 43, UInt(16)),
        ("ci_matrix_coefficients", 43, 51, UInt(9)),
        ("ci_full_range_flag", 51, 52, Bool(true)),
        ("ci_chroma_sample_position_top", 52, 55, UInt(2)),
        ("ci_chroma_sample_position_bottom", 55, 60, UInt(5)),
        ("ci_aspect_ratio_idc", 60, 68, UInt(255)),
        ("ci_sar_width", 68, 73, UInt(4)),
        ("ci_sar_height", 73, 78, UInt(3)),
        ("timing_info.num_units_in_display_tick", 78, 110, UInt(1001)),
        ("timing_info.time_scale", 110, 142, UInt(60_000)),
        ("timing_info.equal_picture_interval", 142, 143, Bool(true)),
        (
            "timing_info.num_ticks_per_picture_minus_1",
            143,
            146,
            UInt(1),
        ),
        ("obu_extension_flag", 146, 147, Bool(false)),
        ("trailing_one_bit", 147, 148, Bool(true)),
    ] {
        let field = tree
            .find_by_path(&path(name))
            .unwrap_or_else(|| panic!("missing {name}"));
        assert_eq!(field.value, expected, "{name}");
        assert_eq!(
            field.span.start,
            BitPos::from_total_bits(0, first),
            "{name}"
        );
        assert_eq!(field.span.end, BitPos::from_total_bits(0, end), "{name}");
        for bit in first..end {
            assert_eq!(
                tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                BitHit::Node(field.id),
                "{name}"
            );
        }
    }
    let cp = tree.find_by_path(&path("ci_color_primaries")).unwrap();
    assert_eq!(&input[cp.span.byte_range()], &[1, 0x22]);
    let padded = [0x84, 0, 0x60, 0x60, 0x34, 0];
    assert_eq!(content(&padded), content(BT709));
    partition(&Av2Obu::inspect_slice(&padded).tree, padded.len());
}

#[test]
fn presets_explicit_codes_and_unassigned_selectors_remain_distinct() {
    for (last, index, p, t, m, full) in [
        (0x34, Id::Bt709Sdr, 1, 1, 1, true),
        (0x24, Id::Bt709Sdr, 1, 1, 1, false),
        (0x44, Id::Bt2100Pq, 9, 16, 9, false),
        (0x74, Id::Bt2100Hlg, 9, 18, 9, true),
        (0x82, Id::Srgb, 1, 13, 0, false),
        (0x9a, Id::Sycc, 1, 13, 5, true),
    ] {
        let raw = [3, 0x60, 0x60, last];
        let ci = content(&raw);
        let desc = ci.color_description.unwrap();
        assert_eq!(desc.ci_color_description_idc, index);
        assert!(desc.explicit.is_none());
        assert_eq!(ci.color(), Some(Av2Color::try_new(p, t, m, full).unwrap()));
        assert!(
            Av2Obu::inspect_slice(&raw)
                .tree
                .find_by_path(&path("ci_color_primaries"))
                .is_none()
        );
    }
    for (raw, code) in [
        (&[3, 0x60, 0x60, 0xaa][..], 6),
        (&[7, 0x60, 0x60, 0xff, 0xff, 0xff, 0xfe, 0xe8], 127),
    ] {
        let ci = content(raw);
        let desc = ci.color_description.unwrap();
        assert!(matches!(desc.ci_color_description_idc, Id::Reserved(_)));
        assert_eq!(desc.ci_color_description_idc.as_u8(), code);
        assert!(desc.ci_full_range_flag && ci.color().is_none());
    }
    let ci = content(EMPTY);
    assert!(ci.color_description.is_none() && ci.color().is_none());
    assert!(ci.chroma_positions.is_none() && ci.aspect_ratio.is_none() && ci.timing_info.is_none());
    let explicit = content(&[6, 0x60, 0x60, 0, 0x20, 0x20, 0x34]);
    assert_eq!(explicit.color(), content(BT709).color());
    assert_eq!(
        explicit.color_description.unwrap().ci_color_description_idc,
        Id::Explicit
    );
    for (bytes, tc, mc) in [
        (
            [0, 0x20, 0x60, 0x74],
            Transfer::Reserved3,
            Matrix::Reserved3,
        ),
        (
            [1, 0x21, 0xe1, 0xf4],
            Transfer::Reserved15,
            Matrix::Cicp(CicpMatrix::IptC2),
        ),
        (
            [1, 0x20, 0x02, 0x14],
            Transfer::Reserved0,
            Matrix::Cicp(CicpMatrix::YCgCoRe),
        ),
        (
            [1, 0x22, 0x02, 0x34],
            Transfer::try_from(16).unwrap(),
            Matrix::Cicp(CicpMatrix::YCgCoRo),
        ),
    ] {
        let raw = [&[6, 0x60, 0x60][..], &bytes].concat();
        let color = content(&raw).color().unwrap();
        assert_eq!((color.transfer, color.matrix), (tc, mc));
        let report = Av2Obu::inspect_slice(&raw);
        let transfer = report
            .tree
            .find_by_path(&path("ci_transfer_characteristics"))
            .unwrap();
        assert_eq!(transfer.value, SyntaxValue::UInt(tc.as_u8().into()));
        let expected = match tc {
            Transfer::Reserved0 | Transfer::Reserved3 | Transfer::Reserved15 => {
                wire_codec::ValueStatus::Reserved
            }
            Transfer::Cicp(_) => wire_codec::ValueStatus::Assigned,
        };
        assert_eq!(transfer.value_info().unwrap().status, expected);
        if tc == Transfer::Reserved15 {
            use wire_codec::{InspectValues, cicp::CicpTransferCharacteristicsV4};
            assert_eq!(
                CicpTransferCharacteristicsV4::TABLE
                    .lookup(15)
                    .unwrap()
                    .status,
                wire_codec::ValueStatus::Assigned
            );
        }
        let node = report
            .tree
            .find_by_path(&path("ci_matrix_coefficients"))
            .unwrap();
        let status = if mc == Matrix::Reserved3 {
            wire_codec::ValueStatus::Reserved
        } else {
            wire_codec::ValueStatus::Assigned
        };
        assert_eq!(node.value, SyntaxValue::UInt(mc.as_u8().into()));
        assert_eq!(node.value_info().unwrap().status, status);
        assert!(
            node.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::H273_V4)
        );
    }
    let future = content(&[6, 0x60, 0x60, 0x0f, 0x6f, 0x6f, 0x74])
        .color()
        .unwrap();
    assert_eq!(future, Av2Color::try_new(123, 123, 123, true).unwrap());
}

#[test]
fn sample_locations_ratios_and_variable_intervals_do_not_invent_wire_fields() {
    let progressive = [3, 0x60, 0x50, 0x68];
    let grid = content(&progressive).chroma_positions.unwrap();
    assert_eq!(
        grid.ci_chroma_sample_position_top,
        Av2ChromaPosition::TopLeft
    );
    assert_eq!(
        grid.ci_chroma_sample_position_bottom,
        grid.ci_chroma_sample_position_top
    );
    assert!(
        Av2Obu::inspect_slice(&progressive)
            .tree
            .find_by_path(&path("ci_chroma_sample_position_bottom"))
            .is_none()
    );
    let grid = content(&[4, 0x60, 0x10, 0x32, 0x40])
        .chroma_positions
        .unwrap();
    assert_eq!(
        grid.ci_chroma_sample_position_top,
        Av2ChromaPosition::Bottom
    );
    assert_eq!(
        grid.ci_chroma_sample_position_bottom,
        Av2ChromaPosition::Center
    );
    for (id, pair) in [
        (0, 0),
        (1, 1),
        (12, 11),
        (10, 11),
        (16, 11),
        (40, 33),
        (24, 11),
        (20, 11),
        (32, 11),
        (80, 33),
        (18, 11),
        (15, 11),
        (64, 33),
        (160, 99),
        (4, 3),
        (3, 2),
        (2, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let raw = [4, 0x60, 8, id as u8, 0x40];
        let ratio = content(&raw).aspect_ratio.unwrap();
        assert_eq!(ratio.ratio(), (id != 0).then_some(pair));
        assert!(
            Av2Obu::inspect_slice(&raw)
                .tree
                .find_by_path(&path("ci_sar_width"))
                .is_none()
        );
    }
    for id in 17..=254 {
        assert!(Av2Obu::decode_exact(&[4, 0x60, 8, id, 0x40][..]).is_err());
    }
    assert_eq!(
        content(&[5, 0x60, 8, 255, 0x12, 0x29])
            .aspect_ratio
            .unwrap()
            .ratio(),
        Some((8, 9))
    );
    assert_eq!(
        content(&[4, 0x60, 8, 255, 0x99])
            .aspect_ratio
            .unwrap()
            .ratio(),
        None
    );
    let max = [12, 0x60, 8, 255, 0, 0, 0, 1, 0xff, 0xff, 0xff, 0xfe, 0xd0];
    assert_eq!(
        content(&max).aspect_ratio.unwrap().ci_sar_width,
        u32::MAX - 1
    );
    let mut variable = CLOCK.to_vec();
    *variable.last_mut().unwrap() = 0x20;
    let clock = content(&variable).timing_info.unwrap();
    assert_eq!(clock.time_scale.get(), 30_000);
    assert_eq!(clock.num_ticks_per_picture_minus_1, None);
}

#[test]
fn malformed_fields_and_truncation_stop_at_the_declared_boundary() {
    for (raw, name, first) in [
        (&[3, 0x60, 0x61, 0x34][..], "ci_reserved_2bit", 22),
        (&[3, 0x60, 0x60, 0x3c], "obu_extension_flag", 28),
        (&[3, 0x60, 0x60, 0x30], "trailing_one_bit", 29),
        (&[3, 0x60, 0x60, 0x35], "trailing_zero_bit", 31),
        (&[6, 0x60, 0x60, 0, 0x62, 1, 0x34], "ci_color_primaries", 27),
        (&[4, 0x60, 8, 17, 0x40], "ci_aspect_ratio_idc", 24),
        (
            &[4, 0x60, 0xd0, 0x3a, 0x40],
            "ci_chroma_sample_position_top",
            24,
        ),
        (
            &[4, 0x60, 0x90, 0x31, 0xd0],
            "ci_chroma_sample_position_bottom",
            29,
        ),
        (&[7, 0x60, 0x60, 255, 255, 255, 255, 0xe8], "rg_bit", 55),
        (
            &[11, 0x60, 4, 0, 0, 0, 0, 0, 0, 0, 1, 0x20],
            "num_units_in_display_tick",
            24,
        ),
        (
            &[11, 0x60, 4, 0, 0, 0, 1, 0, 0, 0, 0, 0x20],
            "time_scale",
            56,
        ),
        (&[8, 0x60, 8, 255, 0, 0, 0, 0, 0x80], "ci_sar_width", 32),
    ] {
        let (report, tail) = Av2Obu::inspect_prefix(Bytes::from([raw, BT709].concat()));
        assert_eq!(tail.as_ref(), BT709);
        let plain = Av2Obu::decode_exact(raw).unwrap_err();
        assert_eq!(plain.to_string(), report.parsed.unwrap_err().to_string());
        let field = report
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == name && n.status == NodeStatus::Invalid)
            .unwrap_or_else(|| panic!("{}: {plain:?}", name));
        assert_eq!(
            field.span.start,
            BitPos::from_total_bits(0, first),
            "{name}"
        );
        assert!(
            report
                .tree
                .diagnostics
                .iter()
                .any(|d| d.node_id == field.id && d.span == field.span)
        );
    }
    for cut in 0..ALL.len() {
        let truncated = &ALL[..cut];
        let report = Av2Obu::inspect_slice(truncated);
        assert_eq!(
            Av2Obu::decode_exact(truncated).unwrap_err().to_string(),
            report.parsed.unwrap_err().to_string()
        );
        assert!(
            report
                .tree
                .nodes
                .iter()
                .any(|n| n.status == NodeStatus::Truncated)
        );
    }
    for bytes in 1..ALL.len() - 1 {
        let mut short = ALL[..=bytes].to_vec();
        short[0] = bytes as u8;
        let (report, suffix) = Av2Obu::inspect_prefix(Bytes::from([&short[..], BT709].concat()));
        assert_eq!(suffix.as_ref(), BT709);
        assert_eq!(
            Av2Obu::decode_exact(short.as_slice())
                .unwrap_err()
                .to_string(),
            report.parsed.unwrap_err().to_string()
        );
    }
}

#[test]
fn inspection_budget_does_not_shorten_a_valid_obu_stream() {
    let bytes = Bytes::from(ALL.repeat(5000));
    let ordinary = Av2ObuStream::decode_exact(bytes.clone()).unwrap();
    let report = Av2ObuStream::inspect_bytes(bytes);
    assert!(report.tree.output_budget_exhausted);
    assert_eq!(report.parsed.unwrap(), ordinary);
    assert_eq!(ordinary.obus.len(), 5000);
}

fn seq() -> Av2Obu {
    obu(&IVF[46..68])
}

fn key() -> Av2Obu {
    obu(&IVF[68..286])
}

fn open(hint: u8) -> Av2Obu {
    use wire_codec::{BitWrite, MsbBitWriter};

    let mut b = MsbBitWriter::new();
    b.write_bits(3, 0b111).unwrap(); // first group, MFH 0, sequence 0
    b.write_bits(3, 1).unwrap(); // long-term ID plus one
    b.write_bits(3, 0).unwrap(); // no long-term dependencies
    b.write_bit(true); // implicit output
    b.write_bit(false); // inherited size
    b.write_bits(7, hint.into()).unwrap();
    b.write_bits(6, 0).unwrap(); // refresh slot 0, screen content, intra BC, disable CDF
    b.write_bytes(&[0x7c, 0, 0, 0xb0]).unwrap();
    Av2Obu::try_new(Av2ObuHeader::new(Kind::OpenLoopKey), b.into_bytes()).unwrap()
}

fn regular() -> Av2Obu {
    obu(&IVF[300..530])
}

fn layer(value: Av2Obu, m: u8, x: u8) -> Av2Obu {
    let header = Av2ObuHeader::try_new(value.header().obu_type, 0, Some((m, x))).unwrap();
    Av2Obu::try_new(header, value.payload().clone()).unwrap()
}

fn rejected<T: std::fmt::Debug>(result: Av2CodecResult<T>, offset: usize, expected: Problem) {
    let error = result.unwrap_err();
    assert_eq!(error.assembly_offset(), Some(offset), "{error}");
    assert!(
        matches!(error, Av2CodecError::Assembly { problem, .. } if problem == expected),
        "{error}"
    );
}

#[test]
fn a_new_closed_sequence_replaces_the_ci_and_retains_its_physical_origin() {
    // Two identical SVT closed keys, adding only the Table 6.13 preset to
    // the second. AVM 1.0.0 produces the same two unmodified I420 pictures.
    let mut assembler = Av2TemporalAssembler::default();
    let mut units = Vec::new();
    for (offset, bytes) in [
        (44, &IVF[44..46]),
        (46, &IVF[46..68]),
        (68, &IVF[68..286]),
        (298, &IVF[44..46]),
        (300, &IVF[46..68]),
        (322, BT709),
        (326, &IVF[68..286]),
        (556, &IVF[298..300]),
        (558, &IVF[300..530]),
    ] {
        if let Some(unit) = assembler.push(offset, obu(bytes)).unwrap() {
            units.push(unit);
        }
    }
    units.push(assembler.finish().unwrap().unwrap());
    assert_eq!(units.len(), 3);
    let first = units[0].config().unwrap();
    let second = units[1].config().unwrap();
    let retained = units[2].config().unwrap();
    assert!(first.content_interpretation().is_none() && first.color().is_none());
    assert!(units[1].is_closed_random_access());
    assert_eq!(units[1].encoded_len(), 246);
    assert!(first.same_coding_parameters(second) && !first.same_decoder_config(second));
    assert!(second.same_decoder_config(retained));
    assert!(second.retained_heap_bytes() >= first.retained_heap_bytes() + BT709.len());
    assert!(
        units[1].retained_heap_bytes() >= units[1].encoded_len() + second.retained_heap_bytes()
    );
    assert_eq!(retained.content_offset(), Some(322));
    assert!(assembler.parameter_offsets().any(|p| p == 322));
    assert!(!retained.content_is_external());
    assert_eq!(
        retained.content_obu().unwrap().encode_to_vec().unwrap(),
        BT709
    );
    assert_ne!(
        retained.content_obu().unwrap().payload().as_ptr(),
        units[1].obus()[2].obu.payload().as_ptr()
    );
    assert_eq!(
        retained.color(),
        Some(Av2Color::try_new(1, 1, 1, true).unwrap())
    );
    let reset = assembler
        .assemble_external_unit(800, vec![seq(), key()])
        .unwrap();
    assert!(reset.config().unwrap().same_decoder_config(first));
    assert!(!assembler.parameter_offsets().any(|p| p == 322));
    assert_eq!(retained.content_offset(), Some(322));
}

#[test]
fn repetitions_update_provenance_but_cancellation_metadata_does_not_cancel_ci() {
    let mut a = Av2TemporalAssembler::default();
    let first = a
        .assemble_external_unit(0, vec![seq(), obu(BT709), key()])
        .unwrap();
    let copy = obu(&[4, 0x60, 0x60, 0x34, 0]);
    let next = a
        .assemble_external_unit(300, vec![copy, regular()])
        .unwrap();
    assert!(
        first
            .config()
            .unwrap()
            .same_decoder_config(next.config().unwrap())
    );
    assert_eq!(next.config().unwrap().content_offset(), Some(300));
    let cancel = obu(&[4, 0x20, 8, 1, 0x80]);
    let following = a
        .assemble_external_unit(600, vec![cancel, obu(&IVF[532..551])])
        .unwrap();
    assert_eq!(following.config().unwrap().content_offset(), Some(300));
    assert!(
        following
            .config()
            .unwrap()
            .same_decoder_config(first.config().unwrap())
    );
    let empty = a
        .assemble_external_unit(700, vec![seq(), obu(EMPTY), key()])
        .unwrap();
    assert!(empty.config().unwrap().content_interpretation().is_some());
    assert_eq!(empty.config().unwrap().color(), None);
    assert!(
        !first
            .config()
            .unwrap()
            .same_decoder_config(empty.config().unwrap())
    );
}

#[test]
fn late_conflicting_misplaced_and_oversized_declarations_do_not_commit() {
    let mut a = Av2TemporalAssembler::default();
    a.assemble_external_unit(0, vec![seq(), key()]).unwrap();
    rejected(
        a.assemble_external_unit(500, vec![obu(BT709), regular()]),
        500,
        Problem::MissingContent(0),
    );
    assert_eq!(a.parameter_offsets().count(), 0);
    a.assemble_external_unit(600, vec![seq(), obu(BT709), key()])
        .unwrap();
    rejected(
        a.assemble_external_unit(900, vec![obu(PQ), regular()]),
        900,
        Problem::ContentChange(0),
    );
    rejected(
        a.assemble_external_unit(901, vec![regular()]),
        901,
        Problem::MissingSequence(0),
    );
    rejected(
        a.assemble_external_unit(1, vec![seq(), obu(BT709), obu(BT709), key()]),
        27,
        Problem::ObuOrder,
    );
    let wrong_t = Av2Obu::try_new(
        Av2ObuHeader::try_new(Kind::ContentInterpretation, 1, None).unwrap(),
        Bytes::from_static(&BT709[2..]),
    )
    .unwrap();
    rejected(
        a.assemble_external_unit(2, vec![seq(), wrong_t, key()]),
        28,
        Problem::ObuOrder,
    );
    let mut too_large = BT709[2..].to_vec();
    too_large.resize(Av2TemporalAssembler::MAX_PARAMETER_BYTES, 0);
    let oversized = Av2Obu::try_new(
        Av2ObuHeader::new(Kind::ContentInterpretation),
        too_large.into(),
    )
    .unwrap();
    rejected(
        a.install_external_parameters(20, std::slice::from_ref(&oversized)),
        20,
        Problem::ParameterLimit,
    );
    a.push(0, obu(&[1, 8])).unwrap();
    rejected(a.push(2, oversized), 2, Problem::ParameterLimit);
    assert!(a.finish().unwrap().is_none());
    assert!(
        a.assemble_external_unit(1000, vec![seq(), obu(PQ), key()])
            .unwrap()
            .is_closed_random_access()
    );
}

#[test]
fn external_obus_and_container_properties_have_different_origins() {
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(30, &[seq(), obu(BT709)])
        .unwrap();
    let unit = a.assemble_external_unit(52, vec![key()]).unwrap();
    let external = unit.config().unwrap();
    assert_eq!(external.content_offset(), Some(52));
    assert!(external.content_is_external() && external.content_obu().is_some());
    let color = external.color().unwrap();
    let value = Av2ContentInterpretation::from_color(color);
    assert_eq!(value.color(), Some(color));
    rejected(
        unit.clone().with_external_content(value),
        52,
        Problem::ExternalContentConflict,
    );
    rejected(
        a.assemble_external_unit(100, vec![obu(PQ), key()]),
        100,
        Problem::ContentChange(0),
    );
    let recovered = a.assemble_external_unit(200, vec![key()]).unwrap();
    assert!(recovered.config().unwrap().same_decoder_config(external));
    a.install_external_parameters(300, &[seq()]).unwrap();
    let raw = a.assemble_external_unit(400, vec![key()]).unwrap();
    let projected = raw.clone().with_external_content(value).unwrap();
    assert_eq!(projected.obus(), raw.obus());
    assert_eq!(projected.encoded_len(), raw.encoded_len());
    let config = projected.config().unwrap();
    assert_eq!(config.content_interpretation(), Some(&value));
    assert_eq!(config.color(), Some(color));
    assert!(config.content_is_external());
    assert!(config.content_obu().is_none() && config.content_offset().is_none());
    let original = raw.config().unwrap();
    assert!(original.color().is_none() && !original.content_is_external());
    assert!(config.same_coding_parameters(original) && !config.same_decoder_config(original));
    assert_eq!(
        config.retained_heap_bytes() - original.retained_heap_bytes(),
        size_of::<Av2ContentInterpretation>() + 2 * size_of::<usize>()
    );
    rejected(
        projected.with_external_content(value),
        400,
        Problem::ExternalContentConflict,
    );
    let mut invalid = value;
    invalid.color_description.as_mut().unwrap().explicit = None;
    assert!(raw.with_external_content(invalid).is_err());
    let next = a.assemble_external_unit(700, vec![regular()]).unwrap();
    assert_eq!(next.config().unwrap().color(), None);
    let in_band = a
        .assemble_external_unit(900, vec![obu(BT709), key()])
        .unwrap();
    rejected(
        in_band.with_external_content(value),
        904,
        Problem::ExternalContentConflict,
    );
    for (p, t, m) in [
        (256, 1, 1),
        (1, 257, 1),
        (1, 1, 65535),
        (3, 1, 1),
        (1, 0, 1),
        (1, 15, 1),
        (1, 1, 3),
    ] {
        assert!(Av2Color::try_new(p, t, m, false).is_err(), "{p}/{t}/{m}");
    }
}

#[test]
fn all_instructions_in_one_layer_receive_properties_and_other_layers_cannot_share_them() {
    let hidden = obu(&[8, 0x10, 0xe4, 4, 0x0f, 0x80, 0, 0, 0xb0]);
    let show = obu(&[2, 0x30, 0xc6]);
    let value = Av2ContentInterpretation::from_color(content(BT709).color().unwrap());
    let mut a = Av2TemporalAssembler::default();
    let group = a
        .assemble_external_unit(0, vec![seq(), hidden, show])
        .unwrap();
    let projected = group.with_external_content(value).unwrap();
    assert_eq!(projected.frames().len(), 2);
    for frame in projected.frames() {
        assert_eq!(frame.config().content_interpretation(), Some(&value));
        assert!(frame.config().content_is_external() && frame.config().content_obu().is_none());
    }
    let both = a
        .assemble_external_unit(
            0,
            vec![seq(), key(), layer(seq(), 0, 1), layer(key(), 0, 1)],
        )
        .unwrap();
    let offset = both.obus()[both.frames()[1].obu_range().start].offset;
    rejected(
        both.with_external_content(value),
        offset,
        Problem::ExternalContentLayers,
    );
    let mixed = a
        .assemble_external_unit(
            0,
            vec![
                seq(),
                obu(BT709),
                key(),
                layer(seq(), 0, 1),
                layer(key(), 0, 1),
            ],
        )
        .unwrap();
    assert_eq!(mixed.frames()[0].config().color(), value.color());
    assert_eq!(mixed.frames()[1].config().color(), None);
    let next = a
        .assemble_external_unit(
            400,
            vec![
                regular(),
                layer(seq(), 0, 1),
                layer(obu(PQ), 0, 1),
                layer(key(), 0, 1),
            ],
        )
        .unwrap();
    assert_eq!(next.frames()[0].config().content_offset(), Some(22));
    assert_eq!(next.frames()[1].config().color(), content(PQ).color());
}

#[test]
fn open_keys_reset_the_active_ci_while_switch_access_reports_prior_dependencies() {
    let ras = || obu(&[10, 0x54, 0xf1, 2, 0x2f, 0xbf, 0x33, 0xe0, 0, 0, 0xb0]);
    let mut a = Av2TemporalAssembler::default();
    a.assemble_external_unit(0, vec![seq(), obu(BT709), key()])
        .unwrap();
    let carried = a.assemble_external_unit(400, vec![seq(), ras()]).unwrap();
    assert_eq!(carried.config().unwrap().content_offset(), Some(22));
    assert_eq!(carried.random_access(), Av2RandomAccess::RequiresContext);
    let inline = a
        .assemble_external_unit(500, vec![seq(), obu(BT709), ras()])
        .unwrap();
    assert_eq!(inline.random_access(), Av2RandomAccess::OpenOrSwitch);
    assert_eq!(inline.config().unwrap().content_offset(), Some(522));
    let reset = a.assemble_external_unit(600, vec![seq(), open(2)]).unwrap();
    assert_eq!(reset.frames()[0].info().order_hint, Some(2));
    assert_eq!(reset.config().unwrap().content_offset(), None);
    assert!(!a.parameter_offsets().any(|offset| offset == 522));
    rejected(
        a.assemble_external_unit(700, vec![seq(), obu(PQ), open(3)]),
        722,
        Problem::ContentChange(0),
    );
    let cold = a
        .assemble_external_unit(800, vec![seq(), obu(PQ), open(3)])
        .unwrap();
    assert_eq!(cold.config().unwrap().color(), content(PQ).color());
    a.install_external_parameters(1000, &[seq(), obu(BT709)])
        .unwrap();
    a.assemble_external_unit(1100, vec![obu(BT709), key()])
        .unwrap();
    let available = a.assemble_external_unit(1400, vec![ras()]).unwrap();
    assert_eq!(available.random_access(), Av2RandomAccess::OpenOrSwitch);
    assert!(available.config().unwrap().content_is_external());
}

#[test]
fn embedded_layer_inheritance_uses_the_highest_reachable_declaration() {
    // §5.4.1, max_mlayer_id = 2. M2 directly depends only on M1.
    // In the first map M1 also depends on M0. The other excludes M0.
    let sequence = |transitive| {
        obu(&[
            0x16,
            4,
            0x88,
            0x0a,
            1,
            0x46,
            0x6f,
            0xf7,
            0xd5,
            if transitive { 0x7c } else { 0x6c },
            0x41,
            0xe2,
            0xee,
            0x69,
            0x31,
            0x8b,
            0x2b,
            0x17,
            0xef,
            0x4d,
            0xcd,
            0x15,
            0xa1,
        ])
    };
    // A multi-layer CLK explicitly selects its refresh slot (§5.18.2).
    // All three output pictures carry order hint 4.
    let layered_key = |m: u8| {
        let slot = [3, 0x43, 0x83][usize::from(m)];
        layer(obu(&[8, 0x10, 0xe2, 8, slot, 0xe0, 0, 0, 0xb0]), m, 0)
    };
    let mut a = Av2TemporalAssembler::default();
    let multi = a
        .assemble_external_unit(
            10,
            vec![
                sequence(true),
                obu(BT709),
                layered_key(0),
                layer(obu(PQ), 1, 0),
                layered_key(1),
                layered_key(2),
            ],
        )
        .unwrap();
    assert_eq!(multi.frames().len(), 3);
    assert_eq!(multi.frames()[0].config().color(), content(BT709).color());
    for frame in &multi.frames()[1..] {
        assert_eq!(frame.config().color(), content(PQ).color());
        assert_eq!(
            frame.config().content_offset(),
            Some(multi.obus()[3].offset)
        );
        assert!(!frame.config().content_is_external());
    }
    assert!(multi.config().is_none());
    for (via_m1, with_m1, expected) in [
        (true, false, Some(BT709)),
        (false, false, None),
        (true, true, Some(PQ)),
    ] {
        let mut defs = vec![sequence(via_m1), obu(BT709)];
        if with_m1 {
            defs.push(layer(obu(PQ), 1, 0));
        }
        a.install_external_parameters(80, &defs).unwrap();
        let projected = a.assemble_external_unit(200, vec![layered_key(2)]).unwrap();
        let config = projected.config().unwrap();
        assert_eq!(
            config.color(),
            expected.and_then(|raw| content(raw).color())
        );
        assert_eq!(config.content_is_external(), expected.is_some());
        assert_eq!(
            config.content_offset(),
            expected.map(|_| if with_m1 { 107 } else { 103 })
        );
    }
    let mut other = CLOCK.to_vec();
    other[6] -= 1;
    rejected(
        a.install_external_parameters(10, &[sequence(true), obu(CLOCK), layer(obu(&other), 1, 0)]),
        45,
        Problem::ContentTiming,
    );
    // A supplied bank can precede the selected sequence. Detect an
    // out-of-domain parameter at its own position, even if it is unselected.
    a.install_external_parameters(40, &[layer(obu(BT709), 3, 0), sequence(true)])
        .unwrap();
    rejected(
        a.assemble_external_unit(370, vec![key()]),
        40,
        Problem::LayerDependency,
    );
}

#[test]
fn a_non_key_copy_after_an_open_key_must_match_both_the_original_and_reset_state() {
    for raw in [BT709, EMPTY] {
        let mut a = Av2TemporalAssembler::default();
        a.assemble_external_unit(0, vec![seq(), obu(raw), key()])
            .unwrap();
        let reset = a.assemble_external_unit(300, vec![seq(), open(1)]).unwrap();
        assert_eq!(reset.frames()[0].info().order_hint, Some(1));
        assert_eq!(reset.config().unwrap().content_interpretation(), None);
        let copy = a.assemble_external_unit(400, vec![obu(raw), regular()]);
        if raw == EMPTY {
            assert_eq!(copy.unwrap().config().unwrap().content_offset(), Some(400));
        } else {
            rejected(copy, 400, Problem::ContentChange(0));
        }
    }
}
