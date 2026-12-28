//! AV2 §§5.4.11, 5.13, 6.12, 6.17.6.2, 7.3.8.9 and 7.14.4.

use bytes::{Bytes, BytesMut};
use codec_av2::{
    assembly::{
        Av2AssemblyError as Problem, Av2RandomAccess, Av2TemporalAssembler, Av2TemporalUnit,
    },
    errors::{Av2CodecError, Av2CodecResult},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuStream, Av2ObuType as Kind},
    quantizer::{Av2QuantizerSize::*, NUM_CUSTOM_QMS},
};
use wire_codec::{
    BitHit, BitPos, BitWrite, ByteReader, ByteWriter, MsbBitWriter, NodeStatus, SyntaxTree,
    SyntaxValue, WireDecode, WireEncode, WireInspect,
};

// First entry explicitly selects the level 1 default. The level 14 matrix
// uses copies, both transpose branches, a symmetric plane and a wrapped delta.
const COLOR: &[u8] = &[
    0x12, 0x58, 0x80, 0x05, 0xa8, 0x8c, 0x80, 0x45, 0x80, 0x43, 0x46, 0x20, 0x80, 0x29, 0x98, 0x3f,
    0xc1, 0x20, 0xe7,
];
const MONO: &[u8] = &[
    0x0b, 0x58, 0x00, 0x02, 0x00, 0x20, 0x20, 0x3f, 0x81, 0xf8, 0x10, 0x70,
];
const RESET: &[u8] = &[4, 0x58, 0, 1, 0x80];
const IVF: &[u8] = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");

fn obu(raw: &[u8]) -> Av2Obu {
    Av2Obu::decode_exact(raw).unwrap()
}

fn partition(tree: &SyntaxTree, len: usize) {
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    assert!(!tree.output_budget_exhausted);
    let root = tree.root().unwrap();
    assert_eq!(root.span.start, BitPos::from_byte(0));
    assert_eq!(root.span.end, BitPos::from_byte(len));
    for parent in &tree.nodes {
        assert_eq!(parent.status, NodeStatus::Ok);
        let mut cursor = parent.span.start;
        let mut children = false;
        for node in tree.nodes.iter().filter(|n| n.parent == Some(parent.id)) {
            assert!(node.span.start >= parent.span.start && node.span.end <= parent.span.end);
            if node.span.effective_bits != 0 {
                assert_eq!(node.span.start, cursor);
                cursor = node.span.end;
                children = true;
            }
        }
        if children {
            assert_eq!(cursor, parent.span.end, "{}", parent.name());
        }
    }
}

fn field(tree: &SyntaxTree, path: &str, from: usize, to: usize, value: SyntaxValue) {
    let path = format!("open_bitstream_unit.quantizer_matrix_obu.{path}");
    let node = tree
        .find_by_path(&path)
        .unwrap_or_else(|| panic!("missing {path}"));
    assert_eq!(node.span.start, BitPos::from_total_bits(0, from), "{path}");
    assert_eq!(node.span.end, BitPos::from_total_bits(0, to), "{path}");
    assert_eq!(node.value, value, "{path}");
    for i in from..to {
        assert_eq!(
            tree.node_at_bit(BitPos::from_total_bits(0, i)),
            BitHit::Node(node.id)
        );
    }
}

#[test]
fn sparse_color_levels_reconstruct_weights_and_preserve_physical_fields() {
    use SyntaxValue::{Bool, Int, UInt};
    let original = obu(COLOR);
    let report = Av2Obu::inspect_slice(COLOR);
    assert_eq!(original, report.parsed.unwrap());
    assert_eq!(original.encode_to_vec().unwrap(), COLOR);
    partition(&report.tree, COLOR.len());
    let data = original.quantization_matrix().unwrap();
    assert!(!data.is_reset());
    assert_eq!(data.qm_bit_map, 0x4002);
    assert!(data.qm_chroma_info_present_flag);
    assert_eq!(
        data.levels()
            .map(|(id, m)| (id, m.is_some()))
            .collect::<Vec<_>>(),
        [(1, false), (14, true)]
    );
    for id in [0, 1, 2, 15, 16, 255] {
        assert!(data.matrix(id).is_none());
    }
    let custom = data.matrix(14).unwrap();
    let y = custom.plane(Tx8x8, 0).unwrap();
    assert_eq!(y.qm_copy_from_previous_plane, None);
    assert_eq!(y.qm_8x8_is_symmetric, Some(true));
    assert_eq!(&*y.quant_delta, &[1, 2, -1, 2, -34]);
    // c = 5 copies (2, 0), making the predictor 34 again, before the repeat marker.
    assert_eq!(&y.weights()[..3], &[33, 35, 34]);
    assert_eq!(&y.weights()[8..11], &[35, 36, 34]);
    assert!(y.weights()[16..].iter().all(|&v| v == 34));
    let u = custom.plane(Tx8x8, 1).unwrap();
    assert_eq!(u.qm_copy_from_previous_plane, Some(true));
    assert_eq!(u.qm_8x8_is_symmetric, None);
    assert!(u.quant_delta.is_empty());
    assert_eq!(u.weights(), y.weights());
    let v = custom.plane(Tx8x8, 2).unwrap();
    assert_eq!(v.qm_copy_from_previous_plane, Some(false));
    assert_eq!(v.qm_8x8_is_symmetric, Some(false));
    assert_eq!(v.weights(), &[255; 64]);
    let wide = custom.plane(Tx8x4, 0).unwrap().weights();
    let high = custom.plane(Tx4x8, 0).unwrap();
    assert_eq!(&wide[..2], &[35, 41]);
    assert_eq!(wide[8], 37);
    assert_eq!(high.qm_4x8_is_transpose_of_8x4, Some(true));
    for row in 0..8 {
        for col in 0..4 {
            assert_eq!(high.weights()[row * 4 + col], wide[col * 8 + row]);
        }
    }
    assert_eq!(custom.plane(Tx8x4, 2).unwrap().weights(), &[31; 32]);
    assert_eq!(
        custom.plane(Tx4x8, 1).unwrap().qm_4x8_is_transpose_of_8x4,
        Some(false)
    );
    assert_eq!(custom.plane(Tx4x8, 2).unwrap().weights(), &[28; 32]);
    assert_eq!(custom.weight(0, (4, 4), 0, 1), Some(34));
    assert_eq!(custom.weight(0, (8, 8), 0, 1), Some(35));
    assert_eq!(custom.weight(0, (8, 4), 1, 0), Some(37));
    assert_eq!(custom.weight(0, (4, 8), 0, 1), Some(37));
    assert_eq!(custom.weight(3, (4, 8), 0, 1), None);
    assert_eq!(custom.weight(0, (8, 4), 4, 0), None);
    assert_eq!(custom.weight(1, (16, 8), 0, 0), None);

    for (name, from, to, value) in [
        ("qm_bit_map", 16, 31, UInt(0x4002)),
        ("qm_chroma_info_present_flag", 31, 32, Bool(true)),
        ("level[1].qm_is_default_flag", 32, 33, Bool(true)),
        ("level[14].qm_is_default_flag", 33, 34, Bool(false)),
        (
            "level[14].transform[0].user_defined_qm[0].qm_8x8_is_symmetric",
            34,
            35,
            Bool(true),
        ),
        (
            "level[14].transform[0].user_defined_qm[0].coefficient[0].quant_delta",
            35,
            38,
            Int(1),
        ),
        (
            "level[14].transform[0].user_defined_qm[0].coefficient[3].quant_delta",
            43,
            46,
            Int(-1),
        ),
        (
            "level[14].transform[0].user_defined_qm[0].coefficient[6].quant_delta",
            51,
            64,
            Int(-34),
        ),
        (
            "level[14].transform[0].user_defined_qm[1].qm_copy_from_previous_plane",
            64,
            65,
            Bool(true),
        ),
        (
            "level[14].transform[0].user_defined_qm[2].coefficient[0].quant_delta",
            67,
            80,
            Int(-33),
        ),
        (
            "level[14].transform[1].user_defined_qm[0].coefficient[3].quant_delta",
            100,
            113,
            Int(-41),
        ),
        (
            "level[14].transform[2].user_defined_qm[0].qm_4x8_is_transpose_of_8x4",
            129,
            130,
            Bool(true),
        ),
        (
            "level[14].transform[2].user_defined_qm[1].coefficient[1].quant_delta",
            139,
            150,
            Int(-28),
        ),
        ("trailing_one_bit", 151, 152, Bool(true)),
    ] {
        field(&report.tree, name, from, to, value);
    }
    assert!(
        report
            .tree
            .find_by_path("level[14].transform[0].user_defined_qm[0].coefficient[2].quant_delta")
            .is_none()
    );
    let marker = report
        .tree
        .find_by_path("level[14].transform[0].user_defined_qm[0].coefficient[6].quant_delta")
        .unwrap();
    assert_eq!(&COLOR[marker.span.byte_range()], &[0x80, 0x45]);
}

#[test]
fn monochrome_signed_limits_and_reset_have_no_implied_wire_fields() {
    let record = obu(MONO);
    let report = Av2Obu::inspect_slice(MONO);
    assert_eq!(record, report.parsed.unwrap());
    partition(&report.tree, MONO.len());
    let data = record.quantization_matrix().unwrap();
    assert!(!data.qm_chroma_info_present_flag);
    let m = data.matrix(0).unwrap();
    assert!(m.plane(Tx8x8, 1).is_none());
    let plane = m.plane(Tx8x8, 0).unwrap();
    assert_eq!(&*plane.quant_delta, &[-128, 127, -31]);
    assert_eq!(plane.weights()[0], 160);
    assert!(plane.weights()[1..].iter().all(|&x| x == 31));
    assert_eq!(m.plane(Tx4x8, 0).unwrap().weights(), &[32; 32]);
    field(
        &report.tree,
        "level[0].transform[0].user_defined_qm[0].coefficient[0].quant_delta",
        34,
        51,
        SyntaxValue::Int(-128),
    );
    field(
        &report.tree,
        "level[0].transform[0].user_defined_qm[0].coefficient[1].quant_delta",
        51,
        66,
        SyntaxValue::Int(127),
    );
    assert!(
        !report
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "qm_copy_from_previous_plane")
    );
    let reset = Av2Obu::inspect_slice(RESET);
    partition(&reset.tree, RESET.len());
    let reset = reset.parsed.unwrap();
    let data = reset.quantization_matrix().unwrap();
    assert!(data.is_reset());
    assert_eq!(data.levels().count(), 0);
    assert!(data.matrix(0).is_none());
    // A non-minimal Annex B length and extra zero padding must survive intact.
    let padded = [0x85, 0, 0x58, 0, 1, 0x80, 0];
    let record = obu(&padded);
    assert_eq!(record.quantization_matrix(), Some(data));
    assert_eq!(record.encode_to_vec().unwrap(), padded);
    partition(&Av2Obu::inspect_slice(&padded).tree, padded.len());
}

#[test]
fn invalid_deltas_truncation_and_stop_errors_remain_inside_the_declared_obu() {
    for (last, delta) in [(0x70, -129), (0x10, 128)] {
        let mut raw = vec![6, 0x58, 0, 2, 0, 0x20, last];
        raw.extend_from_slice(RESET);
        let mut plain = ByteReader::new(Bytes::copy_from_slice(&raw));
        let error = Av2Obu::decode(&mut plain).unwrap_err();
        assert!(matches!(error, Av2CodecError::QuantizerDelta(v) if v == delta));
        let (report, remainder) = Av2Obu::inspect_prefix(Bytes::from(raw));
        assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
        assert_eq!(plain.remaining(), remainder.len());
        let node = report
            .tree
            .find_by_path("level[0].transform[0].user_defined_qm[0].coefficient[0].quant_delta")
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.start.to_wire_bits(), 34);
        assert_eq!(node.span.end.to_wire_bits(), 51);
        assert_eq!(node.value, SyntaxValue::Int(delta));
    }
    for cut in 2..COLOR.len() {
        let mut raw = COLOR[..cut].to_vec();
        raw[0] = (cut - 1) as u8;
        raw.extend_from_slice(RESET);
        let mut plain = ByteReader::new(Bytes::copy_from_slice(&raw));
        let error = Av2Obu::decode(&mut plain).unwrap_err();
        let (report, remainder) = Av2Obu::inspect_prefix(Bytes::from(raw));
        assert_eq!(
            error.to_string(),
            report.parsed.unwrap_err().to_string(),
            "cut {cut}"
        );
        assert_eq!(plain.remaining(), remainder.len());
        assert!(
            report
                .tree
                .nodes
                .iter()
                .any(|node| node.status == NodeStatus::Truncated),
            "cut {cut}"
        );
        assert!(
            report
                .tree
                .nodes
                .iter()
                .all(|node| node.span.end.to_wire_bits() <= cut as u64 * 8)
        );
    }
    for (bad, name) in [(0, "trailing_one_bit"), (0x81, "trailing_zero_bit")] {
        let raw = [4, 0x58, 0, 1, bad];
        let report = Av2Obu::inspect_slice(&raw);
        assert_eq!(
            obu_error(&raw).to_string(),
            report.parsed.unwrap_err().to_string()
        );
        assert!(
            report
                .tree
                .nodes
                .iter()
                .any(|n| n.name() == name && n.status == NodeStatus::Invalid)
        );
    }
}

fn obu_error(raw: &[u8]) -> Av2CodecError {
    Av2Obu::decode_exact(raw).unwrap_err()
}

fn sequence() -> Av2Obu {
    obu(&IVF[46..68])
}

fn named_default(level: u8) -> Av2Obu {
    let mask = ((1u16 << level) << 1 | 1).to_be_bytes();
    obu(&[4, 0x58, mask[0], mask[1], 0xc0])
}

fn at_layer(record: Av2Obu, t: u8, m: u8, x: u8) -> Av2Obu {
    let header = Av2ObuHeader::try_new(record.header().obu_type, t, Some((m, x))).unwrap();
    Av2Obu::try_new(header, record.payload().clone()).unwrap()
}

// Intra-only headers for the supplied SVT sequence. One matrix set, no
// segmentation and all post-quantizer filters off. The tile is not decoded.
fn picture(kind: Kind, y: u8, uv: u8, hidden: bool, layer: Option<u8>, hint: u8) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_bits(3, 0b111).unwrap();
    let key = kind == Kind::ClosedLoopKey;
    if key {
        bits.write_bits(3, 1).unwrap();
    } else {
        bits.write_bit(false);
    }
    bits.write_bit(!hidden);
    if hidden {
        bits.write_bit(false);
    }
    bits.write_bit(false); // default size
    bits.write_bits(7, hint.into()).unwrap();
    if !key {
        bits.write_bit(true); // refresh one reference
    }
    if !key || layer.is_some() {
        bits.write_bits(3, u64::from(layer.unwrap_or(2))).unwrap();
    }
    bits.write_bits(3, 0).unwrap(); // screen tools, intra BC, disable CDF
    bits.write_bits(8, 124).unwrap();
    bits.write_bit(false); // segmentation
    bits.write_bit(true); // using_qmatrix
    bits.write_bits(4, y.into()).unwrap();
    bits.write_bit(uv == y);
    if uv != y {
        bits.write_bits(4, uv.into()).unwrap();
        if sequence()
            .sequence_syntax()
            .unwrap()
            .sequence_transform_quant_entropy_config
            .separate_uv_delta_q
        {
            bits.write_bits(4, uv.into()).unwrap();
        }
    }
    bits.write_bits(13, 0).unwrap(); // delta Q, filters and transforms
    bits.byte_align_zero();
    bits.write_bits(8, 0xb0).unwrap();
    let header = Av2ObuHeader::try_new(kind, 0, layer.map(|m| (m, 0))).unwrap();
    Av2Obu::try_new(header, bits.into_bytes()).unwrap()
}

fn key(level: u8) -> Av2Obu {
    picture(Kind::ClosedLoopKey, level, level, false, None, 4)
}

fn regular(level: u8, hint: u8) -> Av2Obu {
    picture(Kind::RegularTileGroup, level, level, false, None, hint)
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
fn binds_actual_levels_once_per_source_and_distinguishes_all_default_forms() {
    let mut a = Av2TemporalAssembler::default();
    let first = a
        .assemble_external_unit(
            100,
            vec![
                sequence(),
                obu(COLOR),
                picture(Kind::ClosedLoopKey, 14, 1, false, None, 4),
            ],
        )
        .unwrap();
    assert_eq!(first.random_access(), Av2RandomAccess::Closed);
    let f = &first.frames()[0];
    assert_eq!(f.quantization_matrix_levels().collect::<Vec<_>>(), [1, 14]);
    assert!(std::ptr::eq(
        f.quantization_matrix_obu(1).unwrap(),
        f.quantization_matrix_obu(14).unwrap()
    ));
    assert_eq!(f.quantization_matrix_offset(14), Some(122));
    assert_eq!(f.quantization_matrix_offset(1), Some(122));
    assert!(!f.quantization_matrix_is_external(14));
    assert!(f.quantization_matrix(1).is_none());
    assert!(
        !f.quantization_matrix_obu(1)
            .unwrap()
            .quantization_matrix()
            .unwrap()
            .is_reset()
    );
    assert_eq!(
        f.quantization_matrix(14).unwrap().weight(0, (8, 8), 0, 0),
        Some(33)
    );
    assert_eq!(
        f.quantization_matrix_obu(14)
            .unwrap()
            .encode_to_vec()
            .unwrap(),
        COLOR
    );
    for level in [0, 15, 255] {
        assert_eq!(f.quantization_matrix_offset(level), None);
        assert_eq!(f.quantization_matrix_obu(level), None);
        assert_eq!(f.quantization_matrix(level), None);
        assert!(!f.quantization_matrix_is_external(level));
    }
    let next = a.assemble_external_unit(200, vec![regular(14, 5)]).unwrap();
    assert_eq!(
        next.frames()[0]
            .quantization_matrix_levels()
            .collect::<Vec<_>>(),
        [14]
    );
    assert_eq!(next.frames()[0].quantization_matrix_offset(14), Some(122));
    assert!(a.parameter_offsets().any(|s| s == 122));
    let reset = a
        .assemble_external_unit(300, vec![obu(RESET), named_default(1), regular(14, 6)])
        .unwrap();
    let frame = &reset.frames()[0];
    assert!(
        frame
            .quantization_matrix_obu(14)
            .unwrap()
            .quantization_matrix()
            .unwrap()
            .is_reset()
    );
    assert_eq!(frame.quantization_matrix_offset(14), Some(300));
    assert!(frame.quantization_matrix(14).is_none());
    let selected = a.assemble_external_unit(400, vec![regular(1, 7)]).unwrap();
    assert_eq!(
        selected.frames()[0].quantization_matrix_offset(1),
        Some(305)
    );
    let disabled = a.assemble_external_unit(500, vec![regular(15, 8)]).unwrap();
    assert!(
        disabled.frames()[0]
            .quantization_matrix_levels()
            .next()
            .is_none()
    );
    let fresh = a
        .assemble_external_unit(600, vec![sequence(), key(14)])
        .unwrap();
    assert!(
        fresh.frames()[0]
            .quantization_matrix_levels()
            .next()
            .is_none()
    );
    assert!(!a.parameter_offsets().any(|s| s == 300 || s == 305));
    // Later updates cannot change a previously committed frame.
    assert_eq!(f.quantization_matrix_offset(14), Some(122));
    assert!(
        first.retained_heap_bytes()
            > fresh.retained_heap_bytes() + obu(COLOR).retained_heap_bytes()
    );
}

#[test]
fn masks_are_disjoint_between_frame_headers_but_can_change_within_a_tu() {
    let mut a = Av2TemporalAssembler::default();
    for (first, second, error) in [
        (
            obu(RESET),
            obu(RESET),
            Problem::QuantizationMatrixResetOrder,
        ),
        (
            obu(COLOR),
            obu(RESET),
            Problem::QuantizationMatrixResetOrder,
        ),
        (
            obu(COLOR),
            named_default(14),
            Problem::DuplicateQuantizationMatrix(14),
        ),
    ] {
        let offset = 22 + first.encoded_len();
        rejected(
            a.assemble_external_unit(0, vec![sequence(), first.clone(), second.clone(), key(15)]),
            offset,
            error,
        );
        rejected(
            a.install_external_parameters(0, &[sequence(), first, second]),
            offset,
            error,
        );
    }
    let hidden = picture(Kind::ClosedLoopKey, 14, 14, true, None, 4);
    let update = 22 + COLOR.len() + hidden.encoded_len();
    let unit = a
        .assemble_external_unit(
            0,
            vec![
                sequence(),
                obu(COLOR),
                hidden,
                named_default(14),
                regular(14, 4),
            ],
        )
        .unwrap();
    assert_eq!(unit.frames().len(), 2);
    assert_eq!(unit.frames()[0].quantization_matrix_offset(14), Some(22));
    assert!(unit.frames()[0].quantization_matrix(14).is_some());
    assert_eq!(
        unit.frames()[1].quantization_matrix_offset(14),
        Some(update)
    );
    assert!(unit.frames()[1].quantization_matrix(14).is_none());
}

#[test]
fn external_and_in_band_sources_with_the_same_offset_do_not_alias_or_resurrect() {
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(100, &[sequence(), obu(COLOR)])
        .unwrap();
    let first = a.assemble_external_unit(122, vec![key(14)]).unwrap();
    assert!(first.frames()[0].quantization_matrix_is_external(14));
    assert_eq!(first.frames()[0].quantization_matrix_offset(14), Some(122));
    // A later error in this TU must not retire the external definition.
    rejected(
        a.assemble_external_unit(122, vec![named_default(14), obu(RESET), key(14)]),
        127,
        Problem::QuantizationMatrixResetOrder,
    );
    let after_error = a.assemble_external_unit(122, vec![key(14)]).unwrap();
    assert!(after_error.frames()[0].quantization_matrix(14).is_some());
    let inline = a
        .assemble_external_unit(122, vec![obu(COLOR), key(14)])
        .unwrap();
    assert_eq!(inline.frames()[0].quantization_matrix_offset(14), Some(122));
    assert!(!inline.frames()[0].quantization_matrix_is_external(14));
    let replay = a.assemble_external_unit(122, vec![key(14)]).unwrap();
    assert!(replay.frames()[0].quantization_matrix_is_external(14));
    let replaced = a
        .assemble_external_unit(122, vec![named_default(14), regular(14, 5)])
        .unwrap();
    assert!(!replaced.frames()[0].quantization_matrix_is_external(14));
    assert!(replaced.frames()[0].quantization_matrix(14).is_none());
    let cold = a
        .assemble_external_unit(
            300,
            vec![picture(Kind::ClosedLoopKey, 14, 1, false, None, 4)],
        )
        .unwrap();
    assert!(cold.frames()[0].quantization_matrix_obu(14).is_none());
    assert!(cold.frames()[0].quantization_matrix_is_external(1));
    assert_eq!(cold.frames()[0].quantization_matrix_offset(1), Some(122));
}

#[test]
fn planes_and_layer_ids_are_checked_only_when_the_level_is_selected() {
    let mut a = Av2TemporalAssembler::default();
    let _ = a
        .assemble_external_unit(0, vec![sequence(), obu(MONO), key(1)])
        .unwrap();
    rejected(
        a.assemble_external_unit(400, vec![regular(0, 5)]),
        400,
        Problem::QuantizationMatrixPlanes(0),
    );
    let update = at_layer(obu(COLOR), 1, 0, 0);
    // A dormant external level isn't an OBU in the coded sequence.
    // An in-band QM and its frame must first agree on T and M.
    rejected(
        a.assemble_external_unit(0, vec![sequence(), update.clone(), key(2)]),
        sequence().encoded_len() + update.encoded_len(),
        Problem::ObuOrder,
    );
    a.install_external_parameters(0, &[sequence(), at_layer(obu(COLOR), 0, 1, 0)])
        .unwrap();
    let _ = a.assemble_external_unit(90, vec![key(2)]).unwrap();
    a.install_external_parameters(0, &[sequence(), update])
        .unwrap();
    let _ = a.assemble_external_unit(100, vec![key(2)]).unwrap();
    rejected(
        a.assemble_external_unit(200, vec![regular(14, 5)]),
        200,
        Problem::QuantizationMatrixLayer(14),
    );
    // A single-level default retains its original TLayerId.
    rejected(
        a.assemble_external_unit(300, vec![key(1)]),
        300,
        Problem::QuantizationMatrixLayer(1),
    );
    let unrestricted = at_layer(obu(RESET), 1, 0, 0);
    a.install_external_parameters(0, &[sequence(), unrestricted])
        .unwrap();
    let reset = a.assemble_external_unit(400, vec![key(14)]).unwrap();
    assert_eq!(reset.frames()[0].quantization_matrix_offset(14), Some(22));
    assert!(reset.frames()[0].quantization_matrix_is_external(14));
}

fn all_levels(short: bool) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_bits(16, 0xffff).unwrap(); // all 15 levels, all planes
    for _ in 0..NUM_CUSTOM_QMS {
        bits.write_bit(false); // user-defined
        for (t, count) in [(0, 64), (1, 32), (2, 32)] {
            for plane in 0..3 {
                if plane > 0 {
                    bits.write_bit(short);
                    if short {
                        continue;
                    }
                }
                if t == 0 {
                    bits.write_bit(false);
                } else if t == 2 {
                    bits.write_bit(short);
                    if short {
                        continue;
                    }
                }
                if short {
                    bits.write_se(-32).unwrap();
                } else {
                    for _ in 0..count {
                        bits.write_se(-128).unwrap();
                    }
                }
            }
        }
    }
    bits.write_bit(true);
    bits.byte_align_zero();
    Av2Obu::try_new(
        Av2ObuHeader::new(Kind::QuantizationMatrix),
        bits.into_bytes(),
    )
    .unwrap()
}

#[test]
fn maximum_legal_delta_stream_fits_the_matrix_parameter_limit() {
    let large = all_levels(false);
    assert!(large.encoded_len() > Av2TemporalAssembler::MAX_PARAMETER_BYTES);
    assert!(large.encoded_len() < Av2TemporalAssembler::MAX_QUANTIZER_BYTES);
    assert_eq!(
        large.quantization_matrix().unwrap().levels().count(),
        NUM_CUSTOM_QMS
    );
    let encoded = large.encode_to_bytes().unwrap();
    let report = Av2Obu::inspect_bytes(encoded.clone());
    assert_eq!(report.parsed.unwrap(), large);
    assert_eq!(obu(&encoded), large);
    let mut a = Av2TemporalAssembler::default();
    let unit = a
        .assemble_external_unit(0, vec![sequence(), large, key(14)])
        .unwrap();
    let last = unit.frames()[0]
        .quantization_matrix(14)
        .unwrap()
        .plane(Tx4x8, 2)
        .unwrap();
    assert_eq!(last.quant_delta.len(), 32);
    assert_eq!(last.weights()[0], 160);
    assert_eq!(last.weights()[31], 32);
    let mut raw = vec![0; Av2TemporalAssembler::MAX_QUANTIZER_BYTES];
    raw[..3].copy_from_slice(&[0, 1, 0x80]);
    let oversized = Av2Obu::try_new(
        Av2ObuHeader::new(Kind::QuantizationMatrix),
        Bytes::from(raw),
    )
    .unwrap();
    rejected(
        a.install_external_parameters(700, &[oversized]),
        700,
        Problem::ParameterLimit,
    );
}

#[test]
fn compact_copy_and_repeat_updates_charge_the_expanded_storage_before_commit() {
    let compact = all_levels(true);
    let raw = compact.encode_to_vec().unwrap();
    let heap = compact.retained_heap_bytes() - compact.payload().len();
    assert!(heap >= NUM_CUSTOM_QMS * 3 * (64 + 32 + 32));
    let limit = Av2ObuStream::MAX_QUANTIZER_HEAP_BYTES / heap;
    assert!(limit > 0 && limit < Av2ObuStream::MAX_OBUS as usize);
    let mut stream = Av2ObuStream::decode_exact(raw.repeat(limit).as_slice()).unwrap();
    stream.obus.push(compact.clone());
    let mut bytes = BytesMut::from(&b"prefix"[..]);
    let error = stream.encode(&mut ByteWriter::new(&mut bytes)).unwrap_err();
    assert!(matches!(error, Av2CodecError::QuantizerLimit { .. }));
    assert_eq!(&bytes[..], b"prefix");
    drop(stream);
    assert!(Av2ObuStream::decode_exact(raw.repeat(limit + 1).as_slice()).is_err());
    let mut a = Av2TemporalAssembler::default();
    a.push(0, obu(&[1, 8])).unwrap();
    for i in 0..limit {
        assert!(
            a.push(2 + i * raw.len(), compact.clone())
                .unwrap()
                .is_none()
        );
    }
    let offset = 2 + limit * raw.len();
    rejected(a.push(offset, compact), offset, Problem::UnitLimit);
    assert!(a.finish().unwrap().is_none());
    assert!(
        a.assemble_external_unit(0, vec![sequence(), key(14)])
            .unwrap()
            .is_closed_random_access()
    );
}

fn switching(kind: Kind, restricted: bool, hint: u8, level: u8) -> Av2Obu {
    let mut bits = MsbBitWriter::new();
    bits.write_bits(3, 0b111).unwrap();
    bits.write_bit(restricted);
    if kind == Kind::RasFrame {
        bits.write_bits(3, 0).unwrap();
    }
    bits.write_bit(true);
    bits.write_bits(7, hint.into()).unwrap();
    if kind == Kind::Switch {
        bits.write_bits(8, 1).unwrap();
    }
    bits.write_bits(3, 0).unwrap();
    bits.write_bits(7, 95).unwrap();
    bits.write_bits(7, 63).unwrap();
    bits.write_bits(5, 0b00110).unwrap(); // screen tools, precision, interpolation, CDF
    bits.write_bits(8, 124).unwrap();
    bits.write_bits(2, 0b01).unwrap(); // no segments, using_qmatrix
    bits.write_bits(4, level.into()).unwrap();
    bits.write_bit(true); // qm_uv_same_as_y
    bits.write_bits(15, 0).unwrap(); // delta Q, filters and inter transform controls
    bits.byte_align_zero();
    bits.write_bits(8, 0xb0).unwrap();
    Av2Obu::try_new(Av2ObuHeader::new(kind), bits.into_bytes()).unwrap()
}

fn matrix_source(unit: &Av2TemporalUnit) -> Option<usize> {
    unit.frames().last().unwrap().quantization_matrix_offset(14)
}

#[test]
fn reset_uses_actual_switch_flag_and_preserves_this_temporal_units_updates() {
    for (kind, restricted, reset) in [
        (Kind::Switch, false, false),
        (Kind::Switch, true, true),
        (Kind::RasFrame, false, true),
        (Kind::RasFrame, true, true),
    ] {
        let mut a = Av2TemporalAssembler::default();
        let _ = a
            .assemble_external_unit(0, vec![sequence(), obu(COLOR), key(14)])
            .unwrap();
        let switch = a
            .assemble_external_unit(100, vec![sequence(), switching(kind, restricted, 5, 14)])
            .unwrap();
        assert_eq!(
            matrix_source(&switch),
            (!reset).then_some(22),
            "{kind:?} {restricted}"
        );
        let again = a
            .assemble_external_unit(
                200,
                vec![sequence(), obu(COLOR), switching(kind, restricted, 6, 14)],
            )
            .unwrap();
        assert_eq!(matrix_source(&again), Some(222), "{kind:?} {restricted}");
    }
}

#[test]
fn leading_updates_are_not_available_to_a_following_regular_picture() {
    let mut a = Av2TemporalAssembler::default();
    let _ = a
        .assemble_external_unit(0, vec![sequence(), obu(COLOR), key(14)])
        .unwrap();
    // OLK at hint 6 precedes the leading picture at hint 5 in coding order.
    let open = obu(&[8, 0x14, 0xe4, 0x41, 0x80, 0x7c, 0, 0, 0xb0]);
    let _ = a
        .assemble_external_unit(100, vec![sequence(), open])
        .unwrap();
    assert!(!a.parameter_offsets().any(|o| o == 22));
    let leading = picture(Kind::LeadingTileGroup, 14, 14, false, None, 5);
    let lead = a
        .assemble_external_unit(200, vec![obu(COLOR), leading])
        .unwrap();
    assert_eq!(matrix_source(&lead), Some(200));
    let mut repaired = a.clone();
    rejected(
        a.assemble_external_unit(300, vec![regular(14, 7)]),
        300,
        Problem::MissingQuantizationMatrix(14),
    );
    let regular = repaired
        .assemble_external_unit(300, vec![obu(RESET), regular(14, 7)])
        .unwrap();
    assert_eq!(matrix_source(&regular), Some(300));
}

#[test]
fn svt_key_keeps_the_same_tile_while_referencing_a_user_defined_matrix() {
    // The original SVT key has five alignment zeros. Replacing using_qmatrix
    // with 1, level 14 and qm_uv_same_as_y fills those bits exactly. The
    // resulting default and custom cases both decode with AVM 1.0.
    let mut key = IVF[68..286].to_vec();
    assert_eq!(&key[3..9], &[0xe6, 0, 0x10, 0x88, 0, 0]);
    key[3..9].copy_from_slice(&[0xe6, 0, 0x10, 0x9e, 0xc0, 0]);
    let mut a = Av2TemporalAssembler::default();
    for (update, referenced, custom) in [
        (None, true, false),
        (Some(RESET), true, false),
        (Some(&[4, 0x58, 0x80, 1, 0xc0][..]), true, false),
        (Some(COLOR), true, true),
        (Some(COLOR), false, false),
    ] {
        let mut input = IVF[44..68].to_vec();
        input.extend_from_slice(update.unwrap_or_default());
        input.extend_from_slice(if referenced { &key } else { &IVF[68..286] });
        let stream = Av2ObuStream::decode_exact(&input[..]).unwrap();
        assert_eq!(stream.encode_to_vec().unwrap(), input);
        let mut offset = 44;
        for record in stream.obus {
            let len = record.encoded_len();
            assert!(a.push(offset, record).unwrap().is_none());
            offset += len;
        }
        let unit = a.finish().unwrap().unwrap();
        let frame = &unit.frames()[0];
        assert!(unit.is_closed_random_access());
        codec_av2::decode::check_unit(&unit).unwrap();
        assert_eq!(frame.quantization_matrix(14).is_some(), custom);
        assert_eq!(
            matrix_source(&unit),
            (referenced && update.is_some()).then_some(68)
        );
        assert_eq!(
            frame.quantization_matrix_levels().count(),
            usize::from(referenced && update.is_some())
        );
        let data = frame.info().tile_groups[0].tiles[0].data.clone();
        let record = &unit.obus()[frame.obu_range().start].obu;
        assert_eq!(&record.payload()[data], &IVF[77..286]);
    }
}

#[test]
fn an_intervening_update_supersedes_external_data_even_if_bytes_return() {
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(0, &[sequence(), obu(COLOR)])
        .unwrap();
    let hidden = picture(Kind::ClosedLoopKey, 14, 14, true, None, 4);
    let repeated = a
        .assemble_external_unit(
            200,
            vec![named_default(14), hidden, obu(COLOR), regular(14, 4)],
        )
        .unwrap();
    assert!(repeated.frames()[0].quantization_matrix(14).is_none());
    assert!(repeated.frames()[1].quantization_matrix(14).is_some());
    let next = a
        .assemble_external_unit(
            300,
            vec![picture(Kind::ClosedLoopKey, 14, 1, false, None, 4)],
        )
        .unwrap();
    assert!(next.frames()[0].quantization_matrix_obu(14).is_none());
    assert_eq!(next.frames()[0].quantization_matrix_offset(1), Some(22));
}

#[test]
fn extended_layers_with_the_same_level_number_have_independent_banks() {
    let mut a = Av2TemporalAssembler::default();
    let second = at_layer(named_default(14), 0, 0, 1);
    let start = a
        .assemble_external_unit(
            100,
            vec![
                sequence(),
                obu(COLOR),
                key(14),
                at_layer(sequence(), 0, 0, 1),
                second,
                at_layer(key(14), 0, 0, 1),
            ],
        )
        .unwrap();
    let offsets = [start.obus()[1].offset, start.obus()[4].offset];
    assert_eq!(
        start.frames()[0].quantization_matrix_offset(14),
        Some(offsets[0])
    );
    assert_eq!(
        start.frames()[1].quantization_matrix_offset(14),
        Some(offsets[1])
    );
    let next = a
        .assemble_external_unit(400, vec![regular(14, 5), at_layer(regular(14, 5), 0, 0, 1)])
        .unwrap();
    for (i, frame) in next.frames().iter().enumerate() {
        assert_eq!(frame.quantization_matrix_offset(14), Some(offsets[i]));
        assert_eq!(frame.quantization_matrix(14).is_some(), i == 0);
    }
}

fn embedded_sequence(transitive: bool) -> Av2Obu {
    // M2 directly depends only on M1. M1 optionally depends on M0.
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
}

#[test]
fn embedded_layer_dependency_is_checked_on_the_selected_level() {
    // The transitive presence map is for reset, not for accessing a definition.
    let seq = embedded_sequence(true);
    let layer_key = |m| picture(Kind::ClosedLoopKey, 14, 14, false, Some(m), 4);
    let mut a = Av2TemporalAssembler::default();
    let initial = vec![seq, obu(COLOR), layer_key(0), layer_key(1)];
    let unit = a.assemble_external_unit(0, initial.clone()).unwrap();
    assert_eq!(unit.frames()[1].quantization_matrix_offset(14), Some(23));
    let offset = unit.encoded_len();
    let mut invalid = initial.clone();
    invalid.push(layer_key(2));
    rejected(
        a.assemble_external_unit(0, invalid),
        offset,
        Problem::QuantizationMatrixLayer(14),
    );
    let mut fixed = initial;
    fixed.insert(3, at_layer(named_default(14), 0, 1, 0));
    fixed.push(layer_key(2));
    let updated = a.assemble_external_unit(0, fixed).unwrap();
    assert_eq!(matrix_source(&updated), Some(updated.obus()[3].offset));
    assert!(updated.frames()[0].quantization_matrix(14).is_some());
    assert!(updated.frames()[2].quantization_matrix(14).is_none());
}

#[test]
fn restricted_switch_resets_the_matrix_of_a_transitively_dependent_layer_only() {
    for transitive in [false, true] {
        let mut a = Av2TemporalAssembler::default();
        let key = |m, level| picture(Kind::ClosedLoopKey, level, level, false, Some(m), 4);
        let first = a
            .assemble_external_unit(
                40,
                vec![
                    embedded_sequence(transitive),
                    key(0, 15),
                    key(1, 15),
                    at_layer(obu(COLOR), 0, 2, 0),
                    key(2, 14),
                ],
            )
            .unwrap();
        let offset = first.obus()[3].offset;
        assert_eq!(matrix_source(&first), Some(offset));
        // A restricted switch in M0 has no need for M2's private level.
        a.assemble_external_unit(200, vec![switching(Kind::Switch, true, 1, 15)])
            .unwrap();
        let next = a
            .assemble_external_unit(300, vec![at_layer(regular(14, 5), 0, 2, 0)])
            .unwrap();
        assert_eq!(matrix_source(&next), (!transitive).then_some(offset));
        assert_eq!(
            next.frames()[0].quantization_matrix(14).is_some(),
            !transitive
        );
    }
}
