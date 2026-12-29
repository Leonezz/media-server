//! AV2 §§5.10–12, 6.10–11 and 7.3.8.5. The local and global examples
//! were packed independently from the syntax tables. THREE is the second
//! local set emitted by AVM with two sets of three operating points.
use bytes::Bytes;
use codec_av2::{
    assembly::{
        Av2AssemblyError, Av2LocalOperatingPoint, Av2OperatingPoint as Choice,
        Av2OperatingPointAssembler, Av2TemporalAssembler,
    },
    content::{Av2Color, Av2ColorDescriptionIdc},
    errors::{Av2CodecError, Av2CodecResult},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuStream, Av2ObuType as Kind, GLOBAL_XLAYER_ID as G},
    ops::{
        Av2BufferRemovalTiming as Timing, Av2OperatingPoint, Av2OperatingPointContext as Context,
        Av2OperatingPointLayers as Layers, Av2OperatingPointSetSource as Source,
        Av2OpsExtendedLayer, Av2OpsIntent as Intent, Av2OpsLayerSource as LayerSource,
        Av2OpsMlayerInfoIdc as Idc,
    },
    seq::{Av2LayerMapError as Conflict, Av2Level, Av2Profile},
};
use std::collections::VecDeque;
use wire_codec::{
    BitHit, BitPos, NodeStatus, SyntaxTree, SyntaxValue, WireDecode, WireEncode, WireInspect,
};

const IVF: &[u8] = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
const LOCAL: &[u8] = &[
    0x11, 0x48, 0x99, 0x90, 0xbc, 0x0b, 0x0c, 0x12, 0xd0, 2, 0x44, 2, 0x72, 0xaf, 0xc1, 0x44, 0xc0,
    0x40,
];
const GLOBAL: &[u8] = &[
    0x15, 0xc8, 0x1f, 0x29, 0, 9, 0x0e, 4, 0xd2, 0x20, 0, 0, 0, 0x80, 0x82, 0, 0x88, 0xcb, 0x40,
    0x19, 0x88, 0x40,
];
const WIDE_SEQUENCE: [u8; 14] = [
    0x0d, 4, 0x82, 0x0a, 0x95, 0xa7, 0xff, 0x1c, 0x39, 0xdd, 0xe4, 0x6e, 2, 0x20,
];
const WIDE_KEY: &[u8] = &[
    0x0e, 0x10, 0xe2, 0x46, 0, 0, 0x13, 0xaa, 0x9a, 1, 0x22, 0xa5, 0x41, 0xc2, 0xc0,
];
const LEVEL_20: &[u8] = &[0x0a, 0x48, 9, 0, 8, 4, 0, 4, 0, 0x44, 0x40];
const SIMPLE: &[u8] = &[8, 0x48, 9, 0, 0, 2, 0, 0x44, 0x40];
const DELAYS_4_3: &[u8] = &[0x0a, 0x48, 9, 0, 0, 4, 0x94, 0x90, 8, 0x80, 0x40];
const DELAYS_5_2: &[u8] = &[9, 0x48, 9, 0, 0, 3, 0x99, 0xc0, 0x22, 0x40];
const DELAYS_5_3: &[u8] = &[0x0a, 0x48, 9, 0, 0, 4, 0x98, 0x90, 8, 0x80, 0x40];
const THREE: &[u8] = &[
    0x0e, 0x48, 0x0b, 0, 0, 2, 0, 0x44, 2, 0, 0x44, 2, 0, 0x44, 0x40,
];
const EMPTY_MAP: &[u8] = &[8, 0x48, 9, 0, 0, 2, 0, 0, 0x40];
const CLEAR: &[u8] = &[3, 0x48, 8, 0x40];
const RESET: &[u8] = &[3, 0x48, 0x80, 0x40];
const GLOBAL_RESET: &[u8] = &[4, 0xc8, 0x1f, 0x80, 0x40];
const NO_MAPS: &[u8] = &[
    0x0c, 0xc8, 0x1f, 0x11, 0, 0, 5, 0x3f, 0xff, 0xff, 0xff, 0x80, 0x40,
];
const GLOBAL_2: &[u8] = &[0x0d, 0xc8, 0x1f, 0x11, 0, 1, 6, 0, 0, 0, 2, 0, 0x88, 0x40];
const INHERIT_2: &[u8] = &[0x0d, 0xc8, 0x1f, 0x19, 0, 2, 6, 0, 0, 0, 2, 8, 0, 0x40];
const SAME_SET: &[u8] = &[
    0x14, 0xc8, 0x1f, 0x12, 0, 2, 6, 0, 0, 0, 2, 0x40, 0x44, 6, 0, 0, 0, 2, 8, 0, 0x40,
];
const BRT: &[u8] = &[4, 0x3c, 0x8b, 0x41, 0xc7];
const BRT_ONE: &[u8] = &[3, 0x3c, 0x89, 0x82];
const BRT_LAYER: &[u8] = &[2, 0x3c, 2];
const BRT_MAX: &[u8] = &[6, 0x3c, 0x7f, 0xff, 0xff, 0xff, 0x7c];
const OPS_PATH: &str = "open_bitstream_unit.operating_point_set_obu";
const BRT_PATH: &str = "open_bitstream_unit.buffer_removal_timing_obu";

fn obu(raw: &[u8]) -> Av2Obu {
    Av2Obu::decode_exact(raw).unwrap()
}

fn check(raw: &[u8]) -> (Av2Obu, SyntaxTree) {
    let input = Bytes::from([raw, SIMPLE].concat());
    let (ordinary, suffix) = Av2Obu::decode_prefix(input.clone()).unwrap();
    let (report, tail) = Av2Obu::inspect_prefix(input.clone());
    assert_eq!(suffix, tail);
    assert_eq!(tail.as_ref(), SIMPLE);
    assert_eq!(ordinary, report.parsed.unwrap());
    assert_eq!(ordinary.encode_to_vec().unwrap(), raw);
    let payload = ordinary.payload();
    assert_eq!(
        payload.as_ptr(),
        input[raw.len() - payload.len()..].as_ptr()
    );
    assert_eq!(
        Av2Obu::try_new(ordinary.header(), payload.clone()).unwrap(),
        ordinary
    );
    for cut in 1..raw.len() {
        let mut split = VecDeque::with_capacity(raw.len());
        split.resize(raw.len() - cut, 0u8);
        split.extend(&raw[..cut]);
        split.drain(..raw.len() - cut);
        split.extend(&raw[cut..]);
        assert_eq!(Av2Obu::decode_exact(split).unwrap(), ordinary);
    }
    let tree = report.tree;
    assert!(tree.diagnostics.is_empty() && !tree.output_budget_exhausted);
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..raw.len());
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
            assert_eq!(node.span.end, next, "{}", node.name());
        }
    }
    (ordinary, tree)
}

fn fields(tree: &SyntaxTree, scope: &str, checks: &[(&str, usize, usize, SyntaxValue)]) {
    for (name, first, end, value) in checks {
        let path = format!("{scope}.{name}");
        let field = tree
            .find_by_path(&path)
            .unwrap_or_else(|| panic!("missing {path}"));
        assert_eq!(&field.value, value, "{path}");
        assert_eq!(
            field.span.start,
            BitPos::from_total_bits(0, *first),
            "{path}"
        );
        assert_eq!(field.span.end, BitPos::from_total_bits(0, *end), "{path}");
        for bit in *first..*end {
            assert_eq!(
                tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                BitHit::Node(field.id),
                "{path}"
            );
        }
    }
}

fn point(obu: &Av2Obu) -> &Av2OperatingPoint {
    &obu.operating_point_set().unwrap().operating_points()[0]
}

#[test]
fn local_fields_cover_alignment_timing_color_and_sparse_maps() {
    use SyntaxValue::{Bool, UInt};
    let (obu, tree) = check(LOCAL);
    let set = obu.operating_point_set().unwrap();
    assert!(set.ops_reset_flag);
    assert_eq!(
        (set.ops_id, set.priority(), set.intent()),
        (3, 9, Intent::GainMap)
    );
    assert_eq!(set.parameters.unwrap().ops_mlayer_info_idc, None);
    assert_eq!(set.operating_points().len(), 1);
    assert_eq!(
        obu.retained_heap_bytes(),
        obu.payload().len() + size_of::<Av2OperatingPoint>()
    );
    let op = point(&obu);
    assert_eq!(op.ops_data_size, 11);
    assert_eq!(op.ops_op_intent, Some(Intent::Multiview));
    let Layers::Local(layer) = op.layers else {
        panic!()
    };
    let ptl = layer.ops_seq_profile_tier_level_info.unwrap();
    assert_eq!(ptl.ops_seq_profile_idc, Av2Profile::Main420Ip1);
    assert_eq!(ptl.ops_level_idx, Av2Level::Level41);
    assert!(ptl.ops_tier_flag);
    assert_eq!(ptl.ops_mlayer_count, 2);
    let color = op.ops_color_info.unwrap();
    assert_eq!(
        color.ops_color_description_idc,
        Av2ColorDescriptionIdc::Explicit
    );
    assert_eq!(
        color.color(),
        Some(Av2Color::try_new(9, 16, 9, true).unwrap())
    );
    let model = op.ops_decoder_model_info.unwrap();
    assert_eq!(
        (
            model.ops_decoder_buffer_delay,
            model.ops_encoder_buffer_delay
        ),
        (4, 1)
    );
    assert!(model.ops_low_delay_mode_flag);
    assert_eq!(op.ops_initial_display_delay_minus_1, Some(15));
    let map = layer.ops_mlayer_info;
    assert_eq!(map.ops_mlayer_map, 5);
    assert_eq!(
        [0, 1, 2, 8].map(|m| map.tlayer_map(m)),
        [Some(1), None, Some(3), None]
    );

    fields(
        &tree,
        OPS_PATH,
        &[
            ("descriptor.ops_reset_flag", 16, 17, Bool(true)),
            ("descriptor.ops_id", 17, 21, UInt(3)),
            ("descriptor.ops_cnt", 21, 24, UInt(1)),
            ("parameters.ops_priority", 24, 28, UInt(9)),
            ("parameters.ops_intent", 28, 35, UInt(5)),
            ("parameters.ops_intent_present_flag", 35, 36, Bool(true)),
            ("parameters.ops_ptl_present_flag", 36, 37, Bool(true)),
            ("parameters.ops_color_info_present_flag", 37, 38, Bool(true)),
            ("parameters.ops_reserved_2bits", 38, 40, UInt(0)),
            ("operating_point_payload[0].ops_data_size", 40, 48, UInt(11)),
            ("suffix.obu_extension_flag", 136, 137, Bool(false)),
            ("suffix.trailing_one_bit", 137, 138, Bool(true)),
        ],
    );
    let data = format!("{OPS_PATH}.operating_point_payload[0].data");
    fields(
        &tree,
        &data,
        &[
            ("ops_op_intent", 48, 55, UInt(6)),
            (
                "ops_seq_profile_tier_level_info.ops_seq_profile_idc",
                55,
                60,
                UInt(1),
            ),
            (
                "ops_seq_profile_tier_level_info.ops_level_idx",
                60,
                65,
                UInt(5),
            ),
            (
                "ops_seq_profile_tier_level_info.ops_tier_flag",
                65,
                66,
                Bool(true),
            ),
            (
                "ops_seq_profile_tier_level_info.ops_mlayer_count",
                66,
                69,
                UInt(2),
            ),
            (
                "ops_seq_profile_tier_level_info.ops_ptl_reserved_2bits",
                69,
                71,
                UInt(0),
            ),
            (
                "ops_color_info.ops_color_description_idc.prefix[0].rg_bit",
                71,
                72,
                Bool(false),
            ),
            (
                "ops_color_info.ops_color_description_idc.remainder",
                72,
                74,
                UInt(0),
            ),
            (
                "ops_color_info.ops_color_description_idc.value",
                74,
                74,
                UInt(0),
            ),
            ("ops_color_info.ops_color_primaries", 74, 82, UInt(9)),
            (
                "ops_color_info.ops_transfer_characteristics",
                82,
                90,
                UInt(16),
            ),
            ("ops_color_info.ops_matrix_coefficients", 90, 98, UInt(9)),
            ("ops_color_info.ops_full_range_flag", 98, 99, Bool(true)),
            (
                "ops_decoder_model_info_for_this_op_present_flag",
                99,
                100,
                Bool(true),
            ),
            (
                "ops_decoder_model_info.ops_decoder_buffer_delay",
                100,
                105,
                UInt(4),
            ),
            (
                "ops_decoder_model_info.ops_encoder_buffer_delay",
                105,
                108,
                UInt(1),
            ),
            (
                "ops_decoder_model_info.ops_low_delay_mode_flag",
                108,
                109,
                Bool(true),
            ),
            (
                "ops_initial_display_delay_present_flag",
                109,
                110,
                Bool(true),
            ),
            ("ops_initial_display_delay_minus_1", 110, 114, UInt(15)),
            ("ops_mlayer_info.ops_mlayer_map", 114, 122, UInt(5)),
            (
                "ops_mlayer_info.embedded_layer[0].ops_tlayer_map",
                122,
                126,
                UInt(1),
            ),
            (
                "ops_mlayer_info.embedded_layer[2].ops_tlayer_map",
                126,
                130,
                UInt(3),
            ),
            ("byte_alignment[0].zero_bit", 130, 131, Bool(false)),
            ("byte_alignment[5].zero_bit", 135, 136, Bool(false)),
        ],
    );
    let code = tree
        .find_by_path(&format!("{data}.ops_color_info.ops_color_primaries"))
        .unwrap();
    assert_eq!(&LOCAL[code.span.byte_range()], &[2, 0x44]);
}

#[test]
fn global_fields_are_indexed_by_actual_extended_and_embedded_ids() {
    use SyntaxValue::{Bool, UInt};
    let (obu, tree) = check(GLOBAL);
    let set = obu.operating_point_set().unwrap();
    assert_eq!(
        set.parameters.unwrap().ops_mlayer_info_idc,
        Some(Idc::Explicit)
    );
    let Layers::Global(g) = &point(&obu).layers else {
        panic!()
    };
    assert_eq!(g.ops_xlayer_map, 0x4000_0001);
    assert_eq!(g.layers.len(), 2);
    let agg = g.ops_aggregate_info.unwrap();
    assert_eq!(agg.ops_config_idc.as_u8(), 1);
    assert_eq!(agg.ops_aggregate_level_idx, Av2Level::Level50);
    assert!(agg.ops_max_tier_flag);
    assert_eq!(agg.ops_max_interop.as_u8(), 2);
    assert_eq!((g.layers[0].xlayer_id, g.layers[1].xlayer_id), (0, 30));
    assert_eq!(
        g.layers[1]
            .ops_seq_profile_tier_level_info
            .unwrap()
            .ops_seq_profile_idc,
        Av2Profile::Main422Ip1
    );
    let LayerSource::Explicit(map) = g.layers[1].ops_mlayer_info else {
        panic!()
    };
    assert_eq!(map.tlayer_map(0), Some(3));
    assert_eq!(map.tlayer_map(1), Some(1));
    assert_eq!(
        obu.retained_heap_bytes(),
        obu.payload().len() + size_of::<Av2OperatingPoint>() + 2 * size_of::<Av2OpsExtendedLayer>()
    );
    fields(
        &tree,
        OPS_PATH,
        &[
            ("parameters.ops_mlayer_info_idc", 46, 48, UInt(1)),
            ("operating_point_payload[0].ops_data_size", 48, 56, UInt(14)),
        ],
    );
    fields(
        &tree,
        &format!("{OPS_PATH}.operating_point_payload[0].data"),
        &[
            ("ops_aggregate_info.ops_config_idc", 56, 62, UInt(1)),
            (
                "ops_aggregate_info.ops_aggregate_level_idx",
                62,
                67,
                UInt(6),
            ),
            ("ops_aggregate_info.ops_max_tier_flag", 67, 68, Bool(true)),
            ("ops_aggregate_info.ops_max_interop", 68, 72, UInt(2)),
            ("ops_xlayer_map", 74, 105, UInt(0x4000_0001)),
            (
                "extended_layer[0].ops_mlayer_info.ops_mlayer_map",
                121,
                129,
                UInt(1),
            ),
            (
                "extended_layer[30].ops_seq_profile_tier_level_info.ops_seq_profile_idc",
                133,
                138,
                UInt(3),
            ),
            (
                "extended_layer[30].ops_mlayer_info.ops_mlayer_map",
                149,
                157,
                UInt(3),
            ),
            (
                "extended_layer[30].ops_mlayer_info.embedded_layer[1].ops_tlayer_map",
                161,
                165,
                UInt(1),
            ),
        ],
    );
    let (mask, _) = check(NO_MAPS);
    let Layers::Global(g) = &point(&mask).layers else {
        panic!()
    };
    assert_eq!(g.ops_xlayer_map, 0x7fff_ffff);
    assert!(g.layers.is_empty());
    assert_eq!(
        mask.retained_heap_bytes(),
        mask.payload().len() + size_of::<Av2OperatingPoint>()
    );
    let (sparse, _) = check(&[9, 0x48, 9, 0, 0, 3, 0x28, 2, 0, 0x40]);
    let Layers::Local(l) = point(&sparse).layers else {
        panic!()
    };
    assert_eq!(l.ops_mlayer_info.tlayer_map(5), Some(0));
    assert_eq!(l.ops_mlayer_info.tlayer_map(7), Some(8));
}

#[test]
fn removal_times_distinguish_absence_zero_and_maximum_rice_code() {
    use SyntaxValue::{Bool, UInt};
    let (obu, tree) = check(BRT);
    let Timing::OperatingPoints(timing) = obu.buffer_removal_timing().unwrap() else {
        panic!()
    };
    assert_eq!(timing.br_ops_id, 1);
    assert_eq!(timing.br_time_op, [None, Some(0), Some(35)]);
    assert_eq!(
        obu.retained_heap_bytes(),
        obu.payload().len() + 3 * size_of::<Option<u16>>()
    );
    fields(
        &tree,
        BRT_PATH,
        &[
            ("br_ops_dependent_flag", 16, 17, Bool(true)),
            ("br_ops_id", 17, 21, UInt(1)),
            ("br_ops_cnt", 21, 24, UInt(3)),
            (
                "operating_point[0].br_decoder_model_present_op_flag",
                24,
                25,
                Bool(false),
            ),
            (
                "operating_point[1].br_decoder_model_present_op_flag",
                25,
                26,
                Bool(true),
            ),
            (
                "operating_point[1].br_time_op.prefix[0].rg_bit",
                26,
                27,
                Bool(false),
            ),
            ("operating_point[1].br_time_op.remainder", 27, 31, UInt(0)),
            ("operating_point[1].br_time_op.value", 31, 31, UInt(0)),
            (
                "operating_point[2].br_decoder_model_present_op_flag",
                31,
                32,
                Bool(true),
            ),
            (
                "operating_point[2].br_time_op.prefix[2].rg_bit",
                34,
                35,
                Bool(false),
            ),
            ("operating_point[2].br_time_op.remainder", 35, 39, UInt(3)),
            ("operating_point[2].br_time_op.value", 39, 39, UInt(35)),
            ("trailing_one_bit", 39, 40, Bool(true)),
        ],
    );
    for (raw, expected) in [(BRT_LAYER, 0), (BRT_MAX, 511)] {
        let (obu, tree) = check(raw);
        let Timing::Layer(t) = obu.buffer_removal_timing().unwrap() else {
            panic!()
        };
        assert_eq!(t.br_time, expected);
        assert_eq!(obu.retained_heap_bytes(), obu.payload().len());
        let end = 18 + usize::from(expected >> 4);
        fields(
            &tree,
            BRT_PATH,
            &[
                ("br_ops_dependent_flag", 16, 17, Bool(false)),
                (
                    "br_time.remainder",
                    end,
                    end + 4,
                    UInt(u64::from(expected & 15)),
                ),
                ("br_time.value", end + 4, end + 4, UInt(u64::from(expected))),
            ],
        );
    }
}

fn sequence() -> Av2Obu {
    obu(&IVF[46..68])
}

fn key() -> Av2Obu {
    obu(&IVF[68..286])
}

fn regular() -> Av2Obu {
    obu(&IVF[300..530])
}

fn source(offset: usize, external: bool) -> Source {
    Source {
        xlayer_id: 0,
        ops_id: 1,
        offset,
        external,
    }
}

fn invalid_at<T: std::fmt::Debug>(result: Av2CodecResult<T>, offset: usize, field: &str) {
    let error = result.unwrap_err();
    assert_eq!(error.assembly_offset(), Some(offset), "{error}");
    let Av2CodecError::FrameHeader { source, .. } = error else {
        panic!("{error}")
    };
    assert!(
        matches!(*source, Av2CodecError::InvalidField {field: name, ..} if name == field),
        "{source}"
    );
}

#[test]
fn assembly_binds_the_brt_to_its_original_obu_and_declared_set() {
    let mut assembler = Av2TemporalAssembler::default();
    // Preserve physical offsets even with a gap before the BRT.
    for (offset, value) in [
        (44, obu(&IVF[44..46])),
        (46, obu(THREE)),
        (61, sequence()),
        (100, obu(BRT)),
        (105, key()),
    ] {
        assert!(assembler.push(offset, value).unwrap().is_none());
    }
    let unit = assembler.finish().unwrap().unwrap();
    assert!(unit.is_closed_random_access());
    assert!(assembler.parameter_offsets().any(|x| x == 46));
    let frame = &unit.frames()[0];
    let binding = frame.removal_timings()[0];
    assert_eq!(binding.obu_index, 3);
    assert_eq!(frame.obu_range(), 4..5);
    assert_eq!(binding.operating_points, Some(source(46, false)));
    let record = &unit.obus()[binding.obu_index];
    assert_eq!(record.offset, 100);
    assert_eq!(
        record.obu.buffer_removal_timing(),
        obu(BRT).buffer_removal_timing()
    );
    assert_eq!(record.obu.encode_to_vec().unwrap(), BRT);

    let next = assembler
        .assemble_external_unit(400, vec![obu(BRT), regular()])
        .unwrap();
    let carried = next.frames()[0].removal_timings()[0];
    assert_eq!(carried.obu_index, 0);
    assert_eq!(carried.operating_points, binding.operating_points);
    let independent = assembler
        .assemble_external_unit(700, vec![sequence(), obu(BRT_LAYER), key()])
        .unwrap();
    assert!(independent.is_closed_random_access());
    assert_eq!(
        independent.frames()[0].removal_timings()[0].operating_points,
        None
    );
    // The old declaration persists for sequential filtering but is no
    // longer available as a reference at a cold start (§7.3.8.1).
    invalid_at(
        assembler.assemble_external_unit(1000, vec![sequence(), obu(BRT), key()]),
        1022,
        "br_ops_id",
    );
    assert!(!assembler.parameter_offsets().any(|x| x == 46));
    assert_eq!(frame.removal_timings(), &[binding]);
}

#[test]
fn external_origin_is_not_retroactively_changed_by_an_in_band_replacement() {
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(20, &[obu(THREE), sequence()])
        .unwrap();
    let first = a
        .assemble_external_unit(100, vec![obu(BRT), key()])
        .unwrap();
    let external = first.frames()[0].removal_timings()[0];
    assert_eq!(external.obu_index, 0);
    assert_eq!(external.operating_points, Some(source(20, true)));
    assert_eq!(first.obus().len(), 2);
    let saved = first.frames()[0].config();
    assert!(
        saved
            .external_parameters()
            .eq([(20, &obu(THREE)), (20 + THREE.len(), &sequence())])
    );
    // A failed unit does not commit its attempted replacement or reset.
    invalid_at(
        a.assemble_external_unit(400, vec![obu(SIMPLE), obu(BRT), regular()]),
        400 + SIMPLE.len(),
        "br_ops_cnt",
    );
    invalid_at(
        a.assemble_external_unit(700, vec![obu(CLEAR), obu(BRT), key()]),
        700 + CLEAR.len(),
        "br_ops_id",
    );
    let restored = a
        .assemble_external_unit(1000, vec![obu(BRT), key()])
        .unwrap();
    assert_eq!(restored.frames()[0].removal_timings(), &[external]);
    assert!(saved.same_external_parameters(restored.frames()[0].config()));
    let replacement = a
        .assemble_external_unit(1300, vec![obu(SIMPLE), obu(BRT_ONE), regular()])
        .unwrap();
    assert_eq!(
        replacement.frames()[0].removal_timings()[0].operating_points,
        Some(source(1300, false))
    );
    assert_eq!(first.frames()[0].removal_timings(), &[external]);
    let current = replacement.frames()[0].config();
    assert!(!saved.same_external_parameters(current));
    assert!(
        current
            .external_parameters()
            .eq([(20 + THREE.len(), &sequence())])
    );
    assert_eq!(saved.external_parameters().len(), 2);
    assert!(!a.parameter_offsets().any(|x| x == 20));
    assert!(a.parameter_offsets().any(|x| x == 1300));
    // A later failure cannot revive an already superseded external set.
    invalid_at(
        a.assemble_external_unit(1540, vec![obu(BRT), regular()]),
        1540,
        "br_ops_cnt",
    );
    invalid_at(
        a.assemble_external_unit(1550, vec![obu(BRT), key()]),
        1550,
        "br_ops_id",
    );
    assert!(!a.parameter_offsets().any(|x| x == 1300));
    let no_timing = a.assemble_external_unit(1600, vec![key()]).unwrap();
    assert!(no_timing.frames()[0].removal_timings().is_empty());
    a.reset();
    invalid_at(
        a.assemble_external_unit(1900, vec![sequence(), obu(BRT), key()]),
        1922,
        "br_ops_id",
    );
}

#[test]
fn broken_external_references_and_filtered_keys_report_the_declaration_offset() {
    let mut a = Av2TemporalAssembler::default();
    invalid_at(
        a.install_external_parameters(60, &[obu(INHERIT_2), obu(GLOBAL_2)]),
        60,
        "ops_embedded_ops_id",
    );
    a.install_external_parameters(
        60,
        &[obu(GLOBAL_2), obu(INHERIT_2), obu(EMPTY_MAP), sequence()],
    )
    .unwrap();
    let err = a.assemble_external_unit(500, vec![key()]).unwrap_err();
    assert_eq!(
        err.assembly_offset(),
        Some(60 + GLOBAL_2.len() + INHERIT_2.len())
    );
    assert!(matches!(
        err,
        Av2CodecError::Assembly {
            problem: Av2AssemblyError::OperatingPoint { id: 1, index: 0 },
            ..
        }
    ));
    a.install_external_parameters(0, &[]).unwrap();
    let err = a
        .assemble_external_unit(900, vec![obu(EMPTY_MAP), sequence(), key()])
        .unwrap_err();
    assert_eq!(err.assembly_offset(), Some(900));
    assert!(matches!(
        err,
        Av2CodecError::Assembly {
            problem: Av2AssemblyError::OperatingPoint { id: 1, index: 0 },
            ..
        }
    ));
}

fn apply(ctx: &mut Context, raw: &[u8], offset: usize) -> Av2CodecResult<()> {
    let value = obu(raw);
    ctx.apply(value.header(), value.operating_point_set().unwrap(), offset)
}

fn timing(ctx: &Context, raw: &[u8]) -> Av2CodecResult<Option<Source>> {
    let value = obu(raw);
    ctx.validate_timing(value.header(), value.buffer_removal_timing().unwrap())
}

#[test]
fn context_validates_count_namespace_access_and_scoped_reset() {
    let mut ctx = Context::default();
    assert_eq!(
        ctx.retained_heap_bytes(),
        Context::default().retained_heap_bytes()
    );
    assert_eq!(timing(&ctx, BRT_LAYER).unwrap(), None);
    assert!(timing(&ctx, BRT).is_err());
    let ext = obu(THREE);
    ctx.apply_external(ext.header(), ext.operating_point_set().unwrap(), 10)
        .unwrap();
    let bytes = ctx.retained_heap_bytes();
    assert!(bytes > 0);
    ctx.random_access(0);
    assert_eq!(timing(&ctx, BRT).unwrap(), Some(source(10, true)));
    assert!(timing(&ctx, BRT_ONE).is_err());
    assert!(timing(&ctx, &[3, 0x3c, 0x88, 0x80]).is_err());
    assert!(timing(&ctx, &[3, 0x3c, 0xa1, 0x82]).is_err());
    let other = Av2ObuHeader::try_new(Kind::BufferRemovalTiming, 0, Some((0, 2))).unwrap();
    let brt = obu(BRT);
    assert!(
        ctx.validate_timing(other, brt.buffer_removal_timing().unwrap())
            .is_err()
    );
    assert!(
        ctx.validate_timing(ext.header(), brt.buffer_removal_timing().unwrap())
            .is_err()
    );
    let header = Av2ObuHeader::try_new(Kind::OperatingPointSet, 0, Some((0, 2))).unwrap();
    assert!(
        ctx.apply(header, ext.operating_point_set().unwrap(), 15)
            .is_err()
    );
    let local_two = Av2Obu::try_new(header, ext.payload().clone()).unwrap();
    ctx.apply(header, local_two.operating_point_set().unwrap(), 16)
        .unwrap();
    assert_eq!(
        ctx.validate_timing(other, brt.buffer_removal_timing().unwrap())
            .unwrap()
            .unwrap()
            .offset,
        16
    );
    apply(&mut ctx, GLOBAL_2, 18).unwrap();
    apply(&mut ctx, SIMPLE, 20).unwrap();
    let snapshot = ctx.clone();
    assert_eq!(timing(&snapshot, BRT_ONE).unwrap(), Some(source(20, false)));
    assert!(snapshot.retained_heap_bytes() > bytes);
    ctx.random_access(0);
    assert!(timing(&ctx, BRT_ONE).is_err());
    assert!(ctx.layer_map(0, 1, 0, 0).is_some());
    assert!(apply(&mut ctx, INHERIT_2, 30).is_err());
    assert_eq!(timing(&snapshot, BRT_ONE).unwrap(), Some(source(20, false)));
    apply(&mut ctx, RESET, 40).unwrap();
    assert!(ctx.layer_map(0, 1, 0, 0).is_none());
    assert!(ctx.layer_map(2, 1, 0, 2).is_some());
    assert!(ctx.layer_map(G, 2, 0, 2).is_some());
    apply(&mut ctx, GLOBAL_RESET, 50).unwrap();
    assert!(ctx.layer_map(2, 1, 0, 2).is_none());
    assert!(ctx.layer_map(G, 2, 0, 2).is_none());
    ctx.discard_in_band();
    assert_eq!(timing(&ctx, BRT).unwrap(), Some(source(10, true)));
    assert_eq!(ctx.retained_heap_bytes(), bytes);
    apply(&mut ctx, LOCAL, 60).unwrap();
    assert!(ctx.layer_map(0, 1, 0, 0).is_none());
    assert!(ctx.layer_map(0, 3, 0, 0).is_some());
    apply(&mut ctx, SIMPLE, 70).unwrap();
    apply(&mut ctx, CLEAR, 80).unwrap();
    assert!(ctx.layer_map(0, 1, 0, 0).is_none());
    assert!(ctx.layer_map(0, 3, 0, 0).is_some());
}

#[test]
fn inherited_maps_are_frozen_and_conflicting_replacements_are_atomic() {
    let mut ctx = Context::default();
    let (same, tree) = check(SAME_SET);
    let s = same.operating_point_set().unwrap();
    assert_eq!(
        s.parameters.unwrap().ops_mlayer_info_idc,
        Some(Idc::Selectable)
    );
    let Layers::Global(g) = &s.operating_points()[1].layers else {
        panic!()
    };
    let LayerSource::Inherited(reference) = g.layers[0].ops_mlayer_info else {
        panic!()
    };
    assert_eq!(
        (
            reference.ops_embedded_ops_id,
            reference.ops_embedded_op_index
        ),
        (2, 0)
    );
    fields(
        &tree,
        &format!("{OPS_PATH}.operating_point_payload[1].data.extended_layer[2]"),
        &[
            (
                "ops_mlayer_explicit_info_flag",
                145,
                146,
                SyntaxValue::Bool(false),
            ),
            ("ops_embedded_ops_id", 146, 150, SyntaxValue::UInt(2)),
            ("ops_embedded_op_index", 150, 153, SyntaxValue::UInt(0)),
        ],
    );
    ctx.apply(same.header(), s, 10).unwrap();
    let inherited = ctx.layer_map(G, 2, 1, 2).unwrap();
    assert_eq!(inherited.origin.op_index, 0);
    assert_eq!(inherited.inherited_from, Some(inherited.origin));
    assert_eq!(inherited.info.tlayer_map(0), Some(1));

    apply(&mut ctx, GLOBAL_2, 20).unwrap();
    apply(&mut ctx, INHERIT_2, 30).unwrap();
    apply(
        &mut ctx,
        &[0x0d, 0xc8, 0x1f, 0x21, 0, 2, 6, 0, 0, 0, 2, 0x0c, 0, 0x40],
        40,
    )
    .unwrap();
    let last = *ctx.layer_map(G, 4, 0, 2).unwrap();
    assert_eq!(last.origin.set.offset, 20);
    assert_eq!(last.inherited_from.unwrap().set.offset, 30);
    assert!(
        apply(
            &mut ctx,
            &[0x0d, 0xc8, 0x1f, 0x19, 0, 2, 6, 0, 0, 0, 2, 8, 0x80, 0x40],
            50
        )
        .is_err()
    );
    assert_eq!(ctx.layer_map(G, 3, 0, 2).unwrap().origin.set.offset, 20);
    apply(
        &mut ctx,
        &[0x0d, 0xc8, 0x1f, 0x11, 0, 1, 6, 0, 0, 0, 2, 0, 0x98, 0x40],
        60,
    )
    .unwrap();
    assert_eq!(
        ctx.layer_map(G, 2, 0, 2).unwrap().info.tlayer_map(0),
        Some(3)
    );
    assert_eq!(*ctx.layer_map(G, 4, 0, 2).unwrap(), last);
    apply(&mut ctx, &[4, 0xc8, 0x1f, 0x18, 0x40], 70).unwrap();
    assert!(ctx.layer_map(G, 3, 0, 2).is_none());
    assert_eq!(*ctx.layer_map(G, 4, 0, 2).unwrap(), last);
    assert!(ctx.offsets().any(|o| o == 20));
    assert!(ctx.offsets().any(|o| o == 30));
    assert!(!ctx.offsets().any(|o| o == 50));
    for (i, raw) in [
        NO_MAPS,
        &[0x0d, 0xc8, 0x1f, 0x11, 0, 1, 6, 0, 0, 0, 1, 0, 0x88, 0x40],
    ]
    .into_iter()
    .enumerate()
    {
        apply(&mut ctx, raw, 80 + i).unwrap();
        assert!(ctx.layer_map(G, 2, 0, 2).is_none());
        assert!(apply(&mut ctx, INHERIT_2, 90 + i).is_err());
    }
}

#[test]
fn layer_dependencies_are_checked_at_activation_for_each_selected_row() {
    let mut seq = sequence().sequence_syntax().unwrap().clone();
    seq.prefix.max_mlayer_id = 2;
    seq.prefix.max_tlayer_id = 2;
    seq.mlayer_dependency_map = None;
    seq.tlayer_dependency_map.clear();
    let mut ctx = Context::default();
    apply(&mut ctx, &[9, 0x48, 9, 0, 0, 3, 1, 0x45, 0, 0x40], 100).unwrap();
    assert!(ctx.validate_sequence(1, &seq).is_ok());
    let (which, issue) = ctx.sequence_conflict(0, &seq).unwrap();
    assert_eq!(which.set, source(100, false));
    assert_eq!(
        issue,
        Conflict::Embedded {
            mlayer_id: 2,
            missing: 2
        }
    );
    assert!(matches!(
        ctx.validate_sequence(0, &seq),
        Err(Av2CodecError::InvalidField {
            field: "ops_mlayer_map",
            ..
        })
    ));
    seq.mlayer_dependency_map = Some(vec![1, 3, 5]);
    assert_eq!(
        ctx.sequence_conflict(0, &seq).unwrap().1,
        Conflict::Temporal {
            mlayer_id: 2,
            tlayer_id: 2,
            missing: 3
        }
    );
    assert!(matches!(
        ctx.validate_sequence(0, &seq),
        Err(Av2CodecError::InvalidField {
            field: "ops_tlayer_map",
            ..
        })
    ));
    seq.tlayer_dependency_map = vec![vec![1, 3, 4]];
    ctx.validate_sequence(0, &seq).unwrap();
    seq.tlayer_dependency_map = vec![vec![1, 3, 4], vec![1, 3, 7], vec![1, 3, 6]];
    assert_eq!(
        ctx.sequence_conflict(0, &seq).unwrap().1,
        Conflict::Temporal {
            mlayer_id: 2,
            tlayer_id: 2,
            missing: 2
        }
    );
    seq.tlayer_dependency_map[2][2] = 4;
    ctx.validate_sequence(0, &seq).unwrap();

    let frame = |kind, m, t, x| Av2ObuHeader::try_new(kind, t, Some((m, x))).unwrap();
    let key = frame(Kind::ClosedLoopKey, 0, 0, 0);
    let open = frame(Kind::OpenLoopKey, 1, 0, 0);
    let regular = frame(Kind::RegularTileGroup, 2, 2, 0);
    let other = frame(Kind::ClosedLoopKey, 0, 0, 1);
    assert_eq!(
        ctx.key_frame_conflict(0, [open, regular, key].into_iter()),
        Some(which)
    );
    assert_eq!(
        ctx.key_frame_conflict(0, [open, other].into_iter()),
        Some(which)
    );
    assert_eq!(
        ctx.key_frame_conflict(0, [other, regular].into_iter()),
        None
    );
    assert_eq!(
        ctx.key_frame_conflict(0, [open, key, regular].into_iter()),
        None
    );
    // A later key cannot cover an earlier non-key with the same layer IDs.
    let earlier = frame(Kind::RegularTileGroup, 0, 0, 0);
    assert_eq!(
        ctx.key_frame_conflict(0, [earlier, key].into_iter()),
        Some(which)
    );
}

#[test]
fn external_delay_sums_apply_from_activation_and_end_at_a_new_cvs() {
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(20, &[obu(DELAYS_4_3), sequence()])
        .unwrap();
    let initial = a
        .assemble_external_unit(100, vec![obu(BRT_ONE), key()])
        .unwrap();
    assert_eq!(
        initial.frames()[0].removal_timings()[0].operating_points,
        Some(source(20, true))
    );
    // The model used for the previous frame came from the external declaration.
    invalid_at(
        a.assemble_external_unit(400, vec![obu(DELAYS_5_3), obu(BRT_ONE), regular()]),
        400,
        "ops_encoder_buffer_delay",
    );
    a.assemble_external_unit(700, vec![obu(BRT_ONE), key()])
        .unwrap();
    a.assemble_external_unit(1000, vec![obu(DELAYS_5_2), obu(BRT_ONE), regular()])
        .unwrap();
    // A CLK resets the invariant even if the identifier is reused.
    a.assemble_external_unit(1300, vec![obu(DELAYS_5_3), obu(BRT_ONE), key()])
        .unwrap();

    // An external declaration replaced before its first frame is never activated.
    a.install_external_parameters(1600, &[obu(DELAYS_4_3), sequence()])
        .unwrap();
    let replaced = a
        .assemble_external_unit(1900, vec![obu(DELAYS_5_3), obu(BRT_ONE), key()])
        .unwrap();
    assert_eq!(
        replaced.frames()[0].removal_timings()[0].operating_points,
        Some(source(1900, false))
    );
}

#[test]
fn external_global_delay_sums_activate_only_on_the_selected_extended_layers() {
    let global = |delay, layers| {
        obu(&[
            13,
            0xc8,
            0x1f,
            9,
            0,
            0,
            6,
            delay,
            0x90,
            0,
            0,
            0,
            layers << 4,
            0x40,
        ])
    };
    let mut a = Av2TemporalAssembler::default();
    for layers in [1u8, 2] {
        // No layer maps or PTL are signalled. The 31-bit mask still
        // selects xlayer 0 or 1 and must govern decoder-model activation.
        let old = global(0x94, layers);
        assert_eq!(point(&old).ops_decoder_model_info.unwrap().total_delay(), 7);
        a.install_external_parameters(20, &[old, sequence()])
            .unwrap();
        a.assemble_external_unit(100, vec![key()]).unwrap();
        let new = global(0x98, layers);
        assert_eq!(point(&new).ops_decoder_model_info.unwrap().total_delay(), 8);
        let changed = a.assemble_external_unit(400, vec![new, regular()]);
        if layers == 1 {
            invalid_at(changed, 400, "ops_encoder_buffer_delay");
        } else {
            changed.unwrap();
        }
    }
}

#[test]
fn decoder_delays_use_wide_sums_and_survive_cancellation_until_the_next_cvs() {
    let (maximum, _) = check(&[
        0x18, 0x48, 9, 0, 0, 0x12, 0x80, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 1, 0xff, 0xff,
        0xff, 0xff, 0, 0x88, 0x40,
    ]);
    let model = point(&maximum).ops_decoder_model_info.unwrap();
    assert_eq!(model.ops_decoder_buffer_delay, u32::MAX - 1);
    assert_eq!(model.ops_encoder_buffer_delay, u32::MAX - 1);
    assert_eq!(model.total_delay(), 2 * u64::from(u32::MAX - 1));
    let mut ctx = Context::default();
    ctx.begin_sequence(0);
    ctx.random_access(0);
    apply(&mut ctx, DELAYS_4_3, 1).unwrap();
    apply(&mut ctx, DELAYS_5_2, 2).unwrap();
    assert!(apply(&mut ctx, DELAYS_5_3, 3).is_err());
    assert_eq!(timing(&ctx, BRT_ONE).unwrap().unwrap().offset, 2);
    apply(&mut ctx, RESET, 4).unwrap();
    ctx.random_access(0);
    ctx.begin_sequence(1);
    assert!(apply(&mut ctx, DELAYS_5_3, 5).is_err());
    ctx.begin_sequence(0);
    apply(&mut ctx, DELAYS_5_3, 6).unwrap();
    assert_eq!(timing(&ctx, BRT_ONE).unwrap().unwrap().offset, 6);
}

#[test]
fn inspect_output_budget_never_changes_success_or_a_late_failure() {
    let mut input = [LOCAL, GLOBAL, BRT].concat().repeat(2_000);
    let plain = Av2ObuStream::decode_exact(input.as_slice()).unwrap();
    let report = Av2ObuStream::inspect_slice(&input);
    assert_eq!(plain.obus.len(), 6_000);
    assert!(report.tree.output_budget_exhausted);
    assert_eq!(plain, report.parsed.unwrap());
    input.extend_from_slice(&[3, 0x48, 8, 0]);
    let err = Av2ObuStream::decode_exact(input.as_slice()).unwrap_err();
    let report = Av2ObuStream::inspect_slice(&input);
    assert!(report.tree.output_budget_exhausted);
    assert_eq!(err.to_string(), report.parsed.unwrap_err().to_string());
}

#[test]
fn only_output_frames_permit_multiple_removal_timings() {
    use codec_av2::assembly::{Av2Output, Av2RemovalTimeBinding};
    let mut assembler = Av2TemporalAssembler::default();
    let multi = assembler
        .assemble_external_unit(
            80,
            vec![
                obu(THREE),
                sequence(),
                obu(BRT_LAYER),
                obu(BRT),
                obu(BRT_MAX),
                key(),
            ],
        )
        .unwrap();
    let frame = &multi.frames()[0];
    assert_eq!(
        frame.removal_timings(),
        &[
            Av2RemovalTimeBinding {
                obu_index: 2,
                operating_points: None
            },
            Av2RemovalTimeBinding {
                obu_index: 3,
                operating_points: Some(source(80, false))
            },
            Av2RemovalTimeBinding {
                obu_index: 4,
                operating_points: None
            },
        ]
    );
    assert_eq!(frame.obu_range(), 5..6);
    assert!(
        multi.retained_heap_bytes()
            >= multi.encoded_len()
                + frame.config().retained_heap_bytes()
                + size_of_val(frame.removal_timings())
    );

    // §5.18.2, intra-only hidden picture at order hint 4, refresh slot 2,
    // followed by a show-existing instruction using that slot.
    let hidden = obu(&[8, 0x1c, 0xe0, 0x12, 0x83, 0xe0, 0, 0, 0xb0]);
    let show = obu(&[2, 0x30, 0xd6]);
    let pair = Av2TemporalAssembler::default()
        .assemble_external_unit(
            500,
            vec![
                sequence(),
                obu(BRT_LAYER),
                hidden.clone(),
                obu(BRT_MAX),
                obu(BRT_LAYER),
                show.clone(),
            ],
        )
        .unwrap();
    assert_eq!(pair.frames()[0].output(), Av2Output::NotOutput);
    assert_eq!(pair.frames()[0].removal_timings().len(), 1);
    assert_eq!(pair.frames()[1].output(), Av2Output::ShowExisting);
    assert_eq!(pair.frames()[1].removal_timings().len(), 2);
    let error = Av2TemporalAssembler::default()
        .assemble_external_unit(
            900,
            vec![sequence(), obu(BRT_LAYER), obu(BRT_MAX), hidden, show],
        )
        .unwrap_err();
    assert_eq!(
        error.assembly_offset(),
        Some(900 + sequence().encoded_len() + BRT_LAYER.len())
    );
    assert!(matches!(
        error,
        Av2CodecError::Assembly {
            problem: Av2AssemblyError::ObuOrder,
            ..
        }
    ));
}

#[test]
fn reserved_codes_reset_inference_and_nonminimal_leb128_are_lossless() {
    let (reserved, _) = check(&[
        0x0d, 0x48, 0x79, 0xf0, 0xf4, 7, 0xff, 0xff, 0xff, 0xff, 0xfd, 0xc0, 0x11, 0x40,
    ]);
    let set = reserved.operating_point_set().unwrap();
    assert_eq!(set.intent().as_u8(), 7);
    assert_eq!(set.priority(), 15);
    assert_eq!(set.ops_id, 15);
    assert_eq!(point(&reserved).ops_op_intent.unwrap().as_u8(), 127);
    let color = point(&reserved).ops_color_info.unwrap();
    assert!(color.ops_full_range_flag);
    assert!(color.explicit.is_none());
    assert_eq!(color.ops_color_description_idc.as_u8(), 127);
    assert_eq!(color.color(), None);
    let (reserved, _) = check(&[
        0x10, 0xc8, 0x1f, 0x11, 0, 8, 9, 0xff, 0xde, 0, 0, 0, 0, 0xf7, 0xd2, 0, 0x40,
    ]);
    let Layers::Global(g) = &point(&reserved).layers else {
        panic!()
    };
    let agg = g.ops_aggregate_info.unwrap();
    assert_eq!(agg.ops_config_idc.as_u8(), 63);
    assert_eq!(agg.ops_max_interop.as_u8(), 14);
    assert_eq!(agg.ops_aggregate_level_idx.as_u8(), 30);
    let layer = g.layers[0];
    assert_eq!(
        layer
            .ops_seq_profile_tier_level_info
            .unwrap()
            .ops_seq_profile_idc
            .as_u8(),
        29
    );
    assert_eq!(layer.ops_mlayer_info, LayerSource::Absent);
    for raw in [CLEAR, RESET, GLOBAL_RESET] {
        let (obu, tree) = check(raw);
        let set = obu.operating_point_set().unwrap();
        assert_eq!(set.priority(), 0);
        assert_eq!(set.intent(), Intent::Unspecified);
        assert!(set.parameters.is_none() && set.operating_points().is_empty());
        assert_eq!(obu.retained_heap_bytes(), obu.payload().len());
        assert!(
            tree.find_by_path(&format!("{OPS_PATH}.parameters"))
                .is_none()
        );
    }
    let long = &[
        15, 0x48, 9, 0, 0, 0x82, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0, 0, 0x44, 0x40,
    ];
    let (value, tree) = check(long);
    assert_eq!(
        value.operating_point_set(),
        obu(SIMPLE).operating_point_set()
    );
    fields(
        &tree,
        OPS_PATH,
        &[(
            "operating_point_payload[0].ops_data_size",
            40,
            104,
            SyntaxValue::UInt(2),
        )],
    );
    let (three, tree) = check(THREE);
    assert_eq!(
        three
            .operating_point_set()
            .unwrap()
            .operating_points()
            .len(),
        3
    );
    fields(
        &tree,
        OPS_PATH,
        &[(
            "operating_point_payload[2].ops_data_size",
            88,
            96,
            SyntaxValue::UInt(2),
        )],
    );
}

fn malformed(raw: &[u8], name: &str, position: usize, status: NodeStatus) {
    let (report, tail) = Av2Obu::inspect_prefix(Bytes::from([raw, SIMPLE].concat()));
    assert_eq!(tail.as_ref(), SIMPLE);
    let error = Av2Obu::decode_exact(raw).unwrap_err();
    assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
    let node = report
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == name && n.status == status)
        .unwrap_or_else(|| panic!("missing {status:?} {name} for {raw:02x?} ({error})"));
    assert_eq!(
        node.span.start,
        BitPos::from_total_bits(0, position),
        "{name} {error}"
    );
    assert!(
        report
            .tree
            .diagnostics
            .iter()
            .any(|d| d.node_id == node.id && d.span == node.span),
        "{name} {error}"
    );
}

#[test]
fn forbidden_values_and_references_report_their_physical_fields() {
    for (raw, byte, bits, field, start) in [
        (SIMPLE, 4, 1, "ops_reserved_2bits", 38),
        (LOCAL, 8, 4, "ops_ptl_reserved_2bits", 69),
        (GLOBAL, 5, 2, "ops_mlayer_info_idc", 46),
        (INHERIT_2, 3, 0x80, "ops_embedded_ops_id", 90),
        (SIMPLE, 7, 1, "zero_bit", 63),
        (LOCAL, 16, 0x20, "zero_bit", 130),
        (LOCAL, 17, 0x80, "obu_extension_flag", 136),
        (LOCAL, 17, 0x40, "trailing_one_bit", 137),
        (LOCAL, 17, 1, "trailing_zero_bit", 143),
        (BRT, 4, 1, "trailing_one_bit", 39),
        (BRT_LAYER, 2, 1, "trailing_zero_bit", 23),
        (BRT_MAX, 6, 0x80, "rg_bit", 48),
    ] {
        let mut bad = raw.to_vec();
        bad[byte] ^= bits;
        malformed(&bad, field, start, NodeStatus::Invalid);
    }
    for (raw, field, start) in [
        (
            &[
                0x11, 0x48, 9, 0, 0, 0x0b, 0x80, 0, 0, 0, 0x40, 0, 0, 0, 0x14, 2, 0x20, 0x40,
            ][..],
            "ops_decoder_buffer_delay",
            49,
        ),
        (
            &[0x0a, 0x48, 9, 0, 8, 4, 0, 0xa4, 0, 0x44, 0x40],
            "ops_tier_flag",
            58,
        ),
        (
            &[0x0a, 0x48, 9, 0, 8, 4, 1, 8, 0, 0x44, 0x40],
            "ops_mlayer_count",
            59,
        ),
        (
            &[0x0d, 0xc8, 0x1f, 0x11, 0, 2, 6, 0, 0, 0, 2, 8, 0, 0x40],
            "ops_embedded_op_index",
            94,
        ),
        (
            &[
                0x14, 0xc8, 0x1f, 0x12, 0, 2, 6, 0, 0, 0, 0, 0xc0, 0x44, 6, 0, 0, 0, 0, 0x88, 0,
                0x40,
            ],
            "ops_embedded_op_index",
            150,
        ),
        (
            &[
                0x0d, 0xc8, 0x1f, 0x19, 0, 2, 6, 0, 0, 0, 2, 0x0b, 0x80, 0x40,
            ],
            "ops_embedded_op_index",
            94,
        ),
    ] {
        malformed(raw, field, start, NodeStatus::Invalid);
    }
    // §6.10.2: a reference to an as-yet unseen, different ID needs
    // decoder context. It remains a complete, independently inspectable OBU.
    let (parsed, _) = check(INHERIT_2);
    let mut ctx = Context::default();
    assert!(
        ctx.apply(parsed.header(), parsed.operating_point_set().unwrap(), 100)
            .is_err()
    );
    assert_eq!(
        ctx.retained_heap_bytes(),
        Context::default().retained_heap_bytes()
    );
}

#[test]
fn each_point_is_bounded_even_if_a_following_point_could_complete_it() {
    let mut short = THREE.to_vec();
    short[5] = 1;
    malformed(&short, "ops_mlayer_map", 50, NodeStatus::Truncated);
    let first = Av2Obu::inspect_slice(&short).tree;
    assert!(
        first
            .find_by_path(&format!("{OPS_PATH}.operating_point_payload[1]"))
            .is_none()
    );
    let mut extra = THREE.to_vec();
    extra[5] = 3;
    malformed(&extra, "ops_data_size", 40, NodeStatus::Invalid);
    let mut zero = THREE.to_vec();
    zero[8] = 0;
    malformed(&zero, "ops_data_size", 64, NodeStatus::Invalid);
    for raw in [
        &[9, 0x48, 9, 0, 0, 0x80, 0x80, 0x80, 0x80, 0x10][..], // 2^32
        &[
            12, 0x48, 9, 0, 0, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80,
        ], // no stop within 8
    ] {
        malformed(raw, "ops_data_size", 40, NodeStatus::Invalid);
    }
}

#[test]
fn truncation_at_each_byte_never_reads_through_into_another_obu() {
    for raw in [LOCAL, GLOBAL, THREE, SAME_SET, BRT, BRT_MAX] {
        for cut in 0..raw.len() {
            let bytes = &raw[..cut];
            let report = Av2Obu::inspect_slice(bytes);
            assert_eq!(
                Av2Obu::decode_exact(bytes).unwrap_err().to_string(),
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
        for end in 2..raw.len() {
            let mut short = raw[..end].to_vec();
            short[0] = (end - 1) as u8;
            let (report, tail) =
                Av2Obu::inspect_prefix(Bytes::from([short.as_slice(), SIMPLE].concat()));
            assert_eq!(tail.as_ref(), SIMPLE);
            assert_eq!(
                Av2Obu::decode_exact(short.as_slice())
                    .unwrap_err()
                    .to_string(),
                report.parsed.unwrap_err().to_string()
            );
            assert!(
                report
                    .tree
                    .nodes
                    .iter()
                    .all(|n| n.span.end.to_wire_bits() <= (end * 8) as u64)
            );
        }
    }
}

#[test]
fn single_bit_payload_mutations_preserve_inspection_and_ordinary_decode_parity() {
    for raw in [LOCAL, GLOBAL, THREE, SAME_SET, BRT, BRT_MAX] {
        let first = 1 + obu(raw).header().encoded_len();
        for bit in first * 8..raw.len() * 8 {
            let mut sample = raw.to_vec();
            sample[bit / 8] ^= 0x80 >> (bit % 8);
            let (report, tail) =
                Av2Obu::inspect_prefix(Bytes::from([sample.as_slice(), SIMPLE].concat()));
            assert_eq!(tail.as_ref(), SIMPLE);
            match Av2Obu::decode_exact(sample.as_slice()) {
                Ok(value) => {
                    assert_eq!(value, report.parsed.unwrap());
                    assert_eq!(value.encode_to_vec().unwrap(), sample);
                    assert!(report.tree.diagnostics.is_empty());
                }
                Err(error) => {
                    assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
                    assert!(!report.tree.diagnostics.is_empty(), "{sample:02x?} {error}");
                }
            }
        }
    }
}

#[test]
fn leading_only_ops_is_unavailable_to_a_regular_frame_after_open_access() {
    // Open-loop key with no long-term dependencies and an immediate leading
    // frame refreshing slot 2. Both use the sequence from the SVT fixture.
    let open = obu(&[8, 0x14, 0xe0, 0x40, 0, 0x7c, 0, 0, 0xb0]);
    let leading = obu(&[8, 0x18, 0xe8, 0x0d, 7, 0xc0, 0, 0, 0xb0]);
    let mut a = Av2TemporalAssembler::default();
    a.assemble_external_unit(0, vec![sequence(), open]).unwrap();
    let skipped = a
        .assemble_external_unit(100, vec![obu(THREE), obu(BRT), leading])
        .unwrap();
    let binding = skipped.frames()[0].removal_timings()[0];
    assert_eq!(binding.operating_points, Some(source(100, false)));
    let mut repeated = a.clone();
    invalid_at(
        a.assemble_external_unit(200, vec![obu(BRT), regular()]),
        200,
        "br_ops_id",
    );
    let valid = repeated
        .assemble_external_unit(200, vec![obu(THREE), obu(BRT), regular()])
        .unwrap();
    assert_eq!(
        valid.frames()[0].removal_timings()[0].operating_points,
        Some(source(200, false))
    );
}

#[test]
fn only_an_equivalent_repetition_keeps_the_external_binding_at_random_access() {
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(20, &[obu(THREE), sequence()])
        .unwrap();
    let current = a
        .assemble_external_unit(100, vec![obu(THREE), obu(BRT), key()])
        .unwrap();
    assert_eq!(
        current.frames()[0].removal_timings()[0].operating_points,
        Some(source(100, false))
    );
    let cold = a
        .assemble_external_unit(500, vec![obu(BRT), key()])
        .unwrap();
    assert_eq!(
        cold.frames()[0].removal_timings()[0].operating_points,
        Some(source(20, true))
    );
    let repeated = current.frames()[0].config();
    assert!(repeated.same_external_parameters(cold.frames()[0].config()));
    assert_eq!(
        repeated.external_parameters().next(),
        Some((20, &obu(THREE)))
    );
    // Changing metadata alone also supersedes an external declaration.
    let mut changed = THREE.to_vec();
    changed[3] = 0x10;
    a.assemble_external_unit(800, vec![obu(&changed), regular()])
        .unwrap();
    invalid_at(
        a.assemble_external_unit(1200, vec![obu(BRT), key()]),
        1200,
        "br_ops_id",
    );

    let mut ctx = Context::default();
    for (offset, raw) in [(1, GLOBAL_2), (2, INHERIT_2)] {
        let v = obu(raw);
        ctx.apply_external(v.header(), v.operating_point_set().unwrap(), offset)
            .unwrap();
    }
    apply(
        &mut ctx,
        &[0x0d, 0xc8, 0x1f, 0x11, 0, 1, 6, 0, 0, 0, 2, 0, 0x98, 0x40],
        3,
    )
    .unwrap();
    apply(&mut ctx, INHERIT_2, 4).unwrap();
    ctx.random_access(2);
    // Same reference fields, different map. An unavailable in-band
    // resolution cannot be replaced by its earlier external result.
    assert!(
        apply(
            &mut ctx,
            &[0x0d, 0xc8, 0x1f, 0x21, 0, 2, 6, 0, 0, 0, 2, 0x0c, 0, 0x40],
            5
        )
        .is_err()
    );
}

#[test]
fn longest_payloads_fit_the_exact_size_bounds_without_losing_the_last_layer() {
    use wire_codec::{BitWrite, MsbBitWriter};
    let largest = |global: bool| {
        let mut b = MsbBitWriter::new();
        b.write_bits(7, 127).unwrap(); // intent
        b.write_bits(16, if global { 0xffff } else { 0xfffc })
            .unwrap(); // aggregate or PTL
        b.write_bits(32, 0xffff_fffe).unwrap(); // selector quotient 31
        b.write_bits(2, 3).unwrap();
        b.write_bit(true); // full range
        b.write_bit(true); // decoder model
        b.write_uvlc(u32::MAX - 1).unwrap();
        b.write_uvlc(u32::MAX - 1).unwrap();
        b.write_bit(true); // low delay
        b.write_bits(5, 31).unwrap(); // initial display delay
        if global {
            b.write_bits(31, 0x7fff_ffff).unwrap();
        }
        for _ in 0..if global { 31 } else { 1 } {
            if global {
                b.write_bits(16, 0xfffc).unwrap();
                b.write_bit(true); // explicit maps
            }
            b.write_bits(8, 0xff).unwrap();
            b.write_bits(32, 0xffff_ffff).unwrap();
        }
        b.into_vec()
    };
    let local = largest(false);
    assert_eq!(local.len(), 29);
    let input = [&[35, 0x48, 0x79, 0xff, 0xfc, 29][..], &local, &[0x40]].concat();
    assert_eq!(point(&check(&input).0).ops_data_size, 29);
    let global = largest(true);
    assert_eq!(global.len(), 249);
    // Annex B length 1763, seven 249-byte points, each prefixed by f9 01.
    let mut input = vec![0xe3, 0x0d, 0xc8, 0x1f, 0x7f, 0xff, 0xfe];
    for _ in 0..7 {
        input.extend_from_slice(&[0xf9, 1]);
        input.extend_from_slice(&global);
    }
    input.push(0x40);
    let v = obu(&input);
    assert_eq!(v.encode_to_vec().unwrap(), input);
    let report = Av2Obu::inspect_slice(&input);
    assert_eq!(v, report.parsed.unwrap());
    assert!(!report.tree.output_budget_exhausted && report.tree.diagnostics.is_empty());
    let op = v.operating_point_set().unwrap();
    assert_eq!(op.operating_points().len(), 7);
    let mut ctx = Context::default();
    ctx.apply(v.header(), op, 10).unwrap();
    assert_eq!(
        ctx.layer_map(G, 15, 6, 30).unwrap().info.tlayer_map(7),
        Some(15)
    );
    let bytes = ctx.retained_heap_bytes();
    for offset in 11..30 {
        ctx.apply(v.header(), op, offset).unwrap();
        assert_eq!(ctx.retained_heap_bytes(), bytes);
        assert!(!ctx.offsets().any(|x| x < offset));
    }
    malformed(
        &[5, 0x48, 9, 0, 0, 30],
        "ops_data_size",
        40,
        NodeStatus::Invalid,
    );
    malformed(
        &[7, 0xc8, 0x1f, 9, 0, 2, 0xfa, 1],
        "ops_data_size",
        48,
        NodeStatus::Invalid,
    );
}

#[test]
fn annex_a_numeric_limits_distinguish_maximum_parameters_from_reservations() {
    use codec_av2::seq::defined_av2_limits;
    for index in 0..32u8 {
        let level = Av2Level::try_from(index).unwrap();
        let profile = Av2Profile::try_from(index).unwrap();
        assert_eq!(level.allows_high_tier(), index >= 4);
        assert_eq!(
            defined_av2_limits(Av2Profile::Configurable, level),
            index <= 21 || index == 31
        );
        assert_eq!(
            defined_av2_limits(profile, Av2Level::MaximumParameters),
            index <= 4 || index == 31
        );
        assert_eq!(profile.factors().is_some(), index <= 4);
        assert_eq!(level.limits().is_some(), index <= 21);
        if let Some(l) = level.limits() {
            assert_eq!(l.high.is_some(), index >= 4);
            assert!(l.max_decode_rate > l.max_display_rate);
            assert_eq!(l.main.max_frame_headers_per_sec, l.max_header_rate);
            if let Some(high) = l.high {
                assert_eq!(high.max_frame_headers_per_sec, 3 * l.max_header_rate);
                assert_eq!(high.min_comp_basis, 4);
                assert!(high.max_bitrate > l.main.max_bitrate);
            }
            assert!(l.allows_picture(l.max_dimension, 16));
            assert!(l.allows_picture(16, l.max_dimension));
            assert!(!l.allows_picture(l.max_dimension + 1, 16));
            assert!(!l.allows_picture(16, l.max_dimension + 1));
            assert!(!l.allows_picture(15, 16));
            assert!(!l.allows_picture(16, 15));
            assert!(!l.allows_picture(u32::MAX, u32::MAX));
            let rows = l.max_tiles / l.max_tile_cols;
            assert!(l.allows_tile_grid(l.max_tile_cols, rows));
            assert!(!l.allows_tile_grid(l.max_tile_cols + 1, 1));
            assert!(!l.allows_tile_grid(l.max_tile_cols, rows + 1));
            assert!(!l.allows_tile_grid(0, 1));
            assert!(!l.allows_tile_grid(u16::MAX, u16::MAX));
        }
    }
    let low = Av2Level::Level20.limits().unwrap();
    assert_eq!(low.max_pic_size, 147_456);
    assert!(low.allows_picture(512, 288));
    assert!(!low.allows_picture(512, 289));
    assert_eq!(low.main.max_bitrate, 1_500_000);
    assert_eq!(
        low.main.decoder_bitrate(Av2Profile::Main422Ip1),
        Some(2_500_500)
    );
    assert_eq!(low.main.decoder_bitrate(Av2Profile::Configurable), None);
    let high = Av2Level::Level83.limits().unwrap();
    assert_eq!(high.max_display_rate, 68_451_041_280);
    assert_eq!(high.max_decode_rate, 75_296_145_408);
    assert_eq!(
        high.high.unwrap().decoder_bitrate(Av2Profile::Main444Ip1),
        Some(8_000_000_000)
    );
    assert!(high.allows_tile_grid(64, 8));
}

fn frame_conflict(
    ctx: &Context,
    header: Av2ObuHeader,
    chroma: codec_av2::seq::Av2ChromaFormat,
    coded: Option<(u32, u32)>,
    tiles: Option<codec_av2::seq::Av2TileGeometry>,
) -> Option<codec_av2::ops::Av2OperatingPointSource> {
    let mut seq = sequence().sequence_syntax().unwrap().clone();
    seq.prefix.chroma_format_idc = chroma;
    ctx.frame_conflict(header, &seq, coded, tiles, false)
}

#[test]
fn profile_and_level_apply_only_to_selected_frames_and_are_not_inherited() {
    use codec_av2::seq::Av2ChromaFormat::{Yuv420, Yuv422, Yuv444};
    let frame = |x, m, t| Av2ObuHeader::try_new(Kind::RegularTileGroup, t, Some((m, x))).unwrap();
    let base = frame(0, 0, 0);
    let mut ctx = Context::default();
    apply(&mut ctx, SIMPLE, 10).unwrap();
    let bytes = ctx.retained_heap_bytes();
    apply(&mut ctx, LEVEL_20, 20).unwrap();
    assert!(ctx.retained_heap_bytes() > bytes);
    assert_eq!(
        frame_conflict(&ctx, base, Yuv420, Some((512, 288)), None),
        None
    );
    let op = frame_conflict(&ctx, base, Yuv420, Some((512, 289)), None).unwrap();
    assert_eq!(op.set, source(20, false));
    assert_eq!(op.op_index, 0);
    assert_eq!(frame_conflict(&ctx, base, Yuv444, None, None), Some(op));
    for h in [frame(1, 0, 0), frame(0, 1, 0), frame(0, 0, 1)] {
        assert_eq!(frame_conflict(&ctx, h, Yuv444, Some((641, 16)), None), None);
    }
    // A global declaration for x=2 can carry a PTL without a layer map.
    let mut global = Context::default();
    apply(
        &mut global,
        &[
            0x10, 0xc8, 0x1f, 0x19, 0, 8, 9, 0, 0x81, 0, 0, 0, 2, 0, 2, 0, 0x40,
        ],
        30,
    )
    .unwrap();
    let x2 = frame(2, 0, 0);
    assert!(global.layer_map(G, 3, 0, 2).is_none());
    assert_eq!(frame_conflict(&global, base, Yuv444, None, None), None);
    assert_eq!(
        frame_conflict(&global, x2, Yuv422, None, None)
            .unwrap()
            .set
            .offset,
        30
    );
    // The same declaration now borrows a map from a point with no PTL.
    // Its own requirement remains in effect, even after the map is replaced.
    apply(&mut global, GLOBAL_2, 40).unwrap();
    apply(
        &mut global,
        &[
            0x11, 0xc8, 0x1f, 0x19, 0, 0x0a, 0x0a, 0, 0x81, 0, 0, 0, 2, 0, 2, 8, 0, 0x40,
        ],
        50,
    )
    .unwrap();
    assert_eq!(global.layer_map(G, 3, 0, 2).unwrap().origin.set.offset, 40);
    assert_eq!(
        frame_conflict(&global, frame(2, 0, 1), Yuv422, None, None),
        None
    );
    let mut update = GLOBAL_2.to_vec();
    update[12] = 0x98;
    apply(&mut global, &update, 60).unwrap();
    assert_eq!(
        frame_conflict(&global, x2, Yuv422, None, None)
            .unwrap()
            .set
            .offset,
        50
    );
    assert_eq!(
        frame_conflict(&global, frame(2, 0, 1), Yuv422, None, None),
        None
    );
    apply(&mut global, INHERIT_2, 70).unwrap();
    assert_eq!(frame_conflict(&global, x2, Yuv422, None, None), None);
}

#[test]
fn assembly_checks_the_actual_picture_against_sequence_and_operating_point_limits() {
    // Single-picture AVM stream (672x64 flat 8-bit 4:2:0). AVM chooses
    // level 2.0 based on area, despite the 640-sample dimension limit.
    let mut seq = WIDE_SEQUENCE;
    let key = obu(WIDE_KEY);
    let mut a = Av2TemporalAssembler::default();
    let original = obu(&seq);
    let prefix = original.sequence_header().unwrap();
    assert_eq!(prefix.seq_level_idx, Av2Level::Level20);
    assert_eq!(
        (prefix.max_frame_width(), prefix.max_frame_height()),
        (672, 64)
    );
    invalid_at(
        a.assemble_external_unit(50, vec![original, key.clone()]),
        50 + seq.len(),
        "seq_level_idx",
    );
    seq[3] |= 0x10; // level 2.1 can contain this picture
    let fixed = obu(&seq);
    assert_eq!(
        fixed.sequence_header().unwrap().seq_level_idx,
        Av2Level::Level21
    );
    let valid = a
        .assemble_external_unit(200, vec![fixed.clone(), key.clone()])
        .unwrap();
    assert_eq!(valid.frames()[0].display_size(), Some((672, 64)));
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(30, &[obu(LEVEL_20), fixed.clone()])
        .unwrap();
    assert!(matches!(
        a.assemble_external_unit(900, vec![key.clone()]),
        Err(Av2CodecError::Assembly {
            offset: 30,
            problem: Av2AssemblyError::OperatingPoint { id: 1, index: 0 }
        })
    ));
    let mut relaxed = LEVEL_20.to_vec();
    relaxed[7] |= 0x40; // ops_level_idx = 1
    a.install_external_parameters(40, &[obu(&relaxed), fixed])
        .unwrap();
    assert!(a.assemble_external_unit(1000, vec![key]).is_ok());
}

#[test]
fn skipped_leading_sets_and_committed_cancellations_have_distinct_lifetimes() {
    let mut ctx = Context::default();
    let ext = obu(THREE);
    ctx.apply_external(ext.header(), ext.operating_point_set().unwrap(), 11)
        .unwrap();
    let bytes = ctx.retained_heap_bytes();
    ctx.begin_temporal_unit(true);
    apply(&mut ctx, SIMPLE, 22).unwrap();
    ctx.commit_temporal_unit();
    assert!(ctx.retained_heap_bytes() > bytes);
    assert_eq!(timing(&ctx, BRT_ONE).unwrap(), Some(source(22, false)));
    ctx.begin_temporal_unit(false);
    assert_eq!(timing(&ctx, BRT).unwrap(), Some(source(11, true)));
    assert_eq!(ctx.retained_heap_bytes(), bytes);
    for change in [CLEAR, RESET, GLOBAL_RESET, SIMPLE] {
        let mut cancelled = ctx.clone();
        apply(&mut cancelled, change, 33).unwrap();
        cancelled.commit_temporal_unit();
        cancelled.discard_in_band();
        assert!(timing(&cancelled, BRT).is_err());
        let mut repeated = ctx.clone();
        apply(&mut repeated, change, 44).unwrap();
        apply(&mut repeated, THREE, 55).unwrap();
        repeated.commit_temporal_unit();
        repeated.random_access(0);
        assert!(timing(&repeated, BRT).is_err());
    }
}

#[test]
fn scaled_tile_limits_keep_the_right_edge_exception_and_reject_oversize_tiles() {
    for (level, high, width, area_factor) in [
        (Av2Level::Level20, false, 4096, 1),
        (Av2Level::Level63, true, 4096, 1),
        (Av2Level::Level70, false, 4096, 2),
        (Av2Level::Level73, true, 8192, 4),
        (Av2Level::Level80, false, 8192, 4),
        (Av2Level::Level83, true, 16384, 8),
    ] {
        let tier = level.limits().unwrap().tier(high).unwrap();
        assert_eq!(tier.max_tile_width, width);
        assert_eq!(tier.max_tile_area, 4096 * 2304 * area_factor);
        let height = tier.max_tile_area / width;
        assert!(tier.allows_tile(width, height, false));
        assert!(!tier.allows_tile(width, height + 1, false));
        assert!(!tier.allows_tile(width + 1, 8, true));
        assert!(tier.allows_tile(64, 8, false));
        assert!(!tier.allows_tile(56, 8, false));
        assert!(tier.allows_tile(56, 8, true));
        assert!(!tier.allows_tile(u32::MAX, u32::MAX, true));
    }
    assert_eq!(Av2Level::Level31.limits().unwrap().tier(true), None);
}

#[test]
fn eight_column_avm_grid_does_not_fit_a_four_column_operating_point() {
    use codec_av2::seq::{Av2ChromaFormat, Av2TileGeometry};
    // One 512x96 AVM picture, 64-pixel superblocks, --tile-columns=3.
    let mut seq = [
        0x0d, 4, 0x82, 0x0a, 0x86, 0xff, 0xdf, 0x1c, 0x39, 0xdd, 0xe4, 0x6e, 2, 0x20,
    ];
    let mut raw = vec![0x3c, 0x10, 0xe3, 0xc2, 0x30, 0];
    for i in 0..8 {
        if i != 7 {
            raw.push(5);
        }
        raw.extend_from_slice(&[0, 0x13, 0xaa, 0x9a, 1, 0x22]);
    }
    let key = obu(&raw);
    invalid_at(
        Av2TemporalAssembler::default().assemble_external_unit(100, vec![obu(&seq), key.clone()]),
        100 + seq.len(),
        "seq_level_idx",
    );
    seq[3] |= 0x40; // level 4.0, up to eight columns
    let ok = Av2TemporalAssembler::default()
        .assemble_external_unit(200, vec![obu(&seq), key.clone()])
        .unwrap();
    let grid = ok.frames()[0].tile_grid().unwrap();
    assert_eq!((grid.columns(), grid.rows()), (8, 1));
    let err = Av2TemporalAssembler::default()
        .assemble_external_unit(400, vec![obu(LEVEL_20), obu(&seq), key.clone()])
        .unwrap_err();
    assert!(matches!(
        err,
        Av2CodecError::Assembly {
            offset: 400,
            problem: Av2AssemblyError::OperatingPoint { id: 1, index: 0 }
        }
    ));
    // Isolate the area and width limits from the picture and grid checks.
    let mut ctx = Context::default();
    let mut level_6 = LEVEL_20.to_vec();
    level_6[6..8].copy_from_slice(&[2, 0x84]);
    apply(&mut ctx, &level_6, 600).unwrap();
    let conflict = |width, height| {
        frame_conflict(
            &ctx,
            key.header(),
            Av2ChromaFormat::Yuv420,
            None,
            Some(Av2TileGeometry {
                grid,
                max_width: width,
                max_height: height,
                min_inner_width: Some(64),
            }),
        )
    };
    assert_eq!(conflict(4096, 2304), None);
    assert_eq!(conflict(4096, 2312).unwrap().set.offset, 600);
    assert_eq!(conflict(4104, 16).unwrap().set.offset, 600);
}

#[test]
fn aggregate_constraints_point_to_the_first_incompatible_physical_field() {
    // IP2 permits three selected extended layers carrying 3 + 3 + 2
    // embedded layers. The ninth layer exceeds the combined limit.
    let (valid, _) = check(&[
        0x14, 0xc8, 0x1f, 0x19, 0, 8, 0x0d, 0, 0x82, 0, 0, 0, 3, 0x88, 0x86, 8, 0x86, 8, 0x84, 0,
        0x40,
    ]);
    let Layers::Global(layers) = &point(&valid).layers else {
        panic!()
    };
    let counts: Vec<_> = layers
        .layers
        .iter()
        .map(|layer| {
            layer
                .ops_seq_profile_tier_level_info
                .unwrap()
                .ops_mlayer_count
        })
        .collect();
    assert_eq!(counts, [3, 3, 2]);
    malformed(
        &[
            0x14, 0xc8, 0x1f, 0x19, 0, 8, 0x0d, 0, 0x82, 0, 0, 0, 3, 0x88, 0x86, 8, 0x86, 8, 0x86,
            0, 0x40,
        ],
        "ops_mlayer_count",
        148,
        NodeStatus::Invalid,
    );
    malformed(
        &[
            0x18, 0xc8, 0x1f, 0x19, 0, 8, 0x11, 0, 0x82, 0, 0, 0, 0x0f, 0x80, 0x82, 0, 0x82, 0,
            0x82, 0, 0x82, 0, 0x82, 0, 0x40,
        ],
        "ops_xlayer_map",
        74,
        NodeStatus::Invalid,
    );
    malformed(
        &[
            0x10, 0xc8, 0x1f, 0x19, 0, 8, 9, 0, 0x80, 0, 0, 0, 0, 0x84, 0x84, 0, 0x40,
        ],
        "ops_mlayer_count",
        116,
        NodeStatus::Invalid,
    );
    malformed(
        &[
            0x12, 0xc8, 0x1f, 0x19, 0, 8, 0x0b, 0, 0x81, 0, 0, 0, 1, 0x84, 0x82, 4, 0x84, 0, 0x40,
        ],
        "ops_mlayer_count",
        132,
        NodeStatus::Invalid,
    );
    malformed(
        &[
            0x10, 0xc8, 0x1f, 0x19, 0, 8, 9, 0, 0x82, 0, 0, 0, 0, 0x80, 0x92, 0, 0x40,
        ],
        "ops_tier_flag",
        115,
        NodeStatus::Invalid,
    );
    malformed(
        &[
            0x10, 0xc8, 0x1f, 0x19, 0, 8, 9, 0, 0x81, 0, 0, 0, 0, 0x8c, 0x82, 0, 0x40,
        ],
        "ops_seq_profile_idc",
        105,
        NodeStatus::Invalid,
    );

    // A configurable layer defers the chroma check to frame activation.
    use codec_av2::seq::Av2ChromaFormat::{Yuv420, Yuv444};
    let mut ctx = Context::default();
    let h = key().header();
    apply(
        &mut ctx,
        &[
            0x10, 0xc8, 0x1f, 0x19, 0, 8, 9, 0, 0x81, 0, 0, 0, 0, 0xfc, 0x82, 0, 0x40,
        ],
        15,
    )
    .unwrap();
    assert_eq!(frame_conflict(&ctx, h, Yuv420, None, None), None);
    assert_eq!(
        frame_conflict(&ctx, h, Yuv444, None, None)
            .unwrap()
            .set
            .offset,
        15
    );
    // A reserved aggregate alone supplies no additional known restriction.
    apply(
        &mut ctx,
        &[
            0x10, 0xc8, 0x1f, 0x19, 0, 8, 9, 0xfc, 0x8e, 0, 0, 0, 0, 0x90, 0x82, 0, 0x40,
        ],
        25,
    )
    .unwrap();
    assert_eq!(frame_conflict(&ctx, h, Yuv444, None, None), None);
}

#[test]
fn reference_capacity_uses_sequence_maxima_and_the_intermediate_buffer_only_for_video() {
    let low = Av2Level::Level20.limits().unwrap();
    let mut seq = sequence().sequence_syntax().unwrap().clone();
    seq.prefix.max_frame_width_minus_1 = 511;
    seq.prefix.max_frame_height_minus_1 = 287;
    seq.prefix.still_picture = false;
    seq.sequence_inter_config.num_ref_frames_minus_1 = None;
    assert_eq!(low.max_reference_frames(&seq, false), 8);
    assert_eq!(low.max_reference_frames(&seq, true), 7);

    let mut ctx = Context::default();
    apply(&mut ctx, LEVEL_20, 70).unwrap();
    let h = regular().header();
    let conflict = |s: &codec_av2::seq::Av2SequenceHeader, reserve| {
        ctx.frame_conflict(h, s, Some((128, 96)), None, reserve)
    };
    assert_eq!(conflict(&seq, false), None);
    assert_eq!(conflict(&seq, true).unwrap().set.offset, 70);
    seq.prefix.max_frame_height_minus_1 = 288;
    assert_eq!(conflict(&seq, false).unwrap().set.offset, 70);
    seq.prefix.still_picture = true;
    assert_eq!(conflict(&seq, false), None);
    seq.prefix.still_picture = false;
    seq.prefix.max_frame_height_minus_1 = 143;
    assert_eq!(low.max_reference_frames(&seq, false), 8);
    seq.sequence_inter_config.num_ref_frames_minus_1 = Some(15);
    assert_eq!(low.max_reference_frames(&seq, false), 16);
    assert_eq!(low.max_reference_frames(&seq, true), 15);
    assert_eq!(conflict(&seq, false), None);
    assert!(conflict(&seq, true).is_some());

    seq.prefix.max_frame_width_minus_1 = u16::MAX;
    seq.prefix.max_frame_height_minus_1 = u16::MAX;
    assert_eq!(low.max_reference_frames(&seq, true), 0);
    assert_eq!(
        Av2Level::Level83
            .limits()
            .unwrap()
            .max_reference_frames(&seq, false),
        0
    );
}

#[test]
fn multistream_allocation_uses_the_selected_index_and_exact_rate_ratios() {
    let msdo = obu(&[8, 0x50, 4, 0x24, 0x40, 2, 2, 2, 0x30]);
    let mut op = msdo.msdo().unwrap().clone();
    assert_eq!(op.multistream_large_picture_idc, Some(1));
    assert_eq!(op.multistream_level_idx, Av2Level::Level40);
    assert!(op.multistream_tier);
    let small = op.substream_limits(0).unwrap();
    let large = op.substream_limits(1).unwrap();
    assert_eq!(op.substream_limits(2), None);
    assert_eq!((small.max_height, small.max_width), (640, 384));
    assert_eq!((large.max_height, large.max_width), (1600, 896));
    assert_eq!((small.max_tiles, small.max_tile_cols), (3, 3));
    assert_eq!((large.max_tiles, large.max_tile_cols), (21, 7));
    assert_eq!(large.max_header_rate, 132);
    assert_eq!(large.max_bitrate.numerator, 60_000_000);
    assert_eq!(large.max_bitrate.denominator.get(), 3);
    assert_eq!(small.max_bitrate.numerator, 30_000_000);
    assert_eq!(small.max_bitrate.denominator.get(), 9);
    op.sub_streams[1].sub_xlayer_id = 30;
    assert_eq!(op.substream_limits(30), Some(large));
    assert_eq!(op.substream_limits(1), None);
    op.multistream_large_picture_idc = None;
    op.multistream_tier = false;
    let even = op.substream_limits(30).unwrap();
    assert_eq!(even, op.substream_limits(0).unwrap());
    assert_eq!((even.max_height, even.max_width), (960, 576));
    assert_eq!((even.max_tiles, even.max_tile_cols), (8, 4));
    assert_eq!(even.max_bitrate.numerator, 12_000_000);
    assert_eq!(even.max_decode_rate.numerator, 77_856_768);
    assert_eq!(even.max_display_rate.denominator.get(), 4);
    for i in 0..32 {
        op.multistream_level_idx = Av2Level::try_from(i).unwrap();
        assert_eq!(op.substream_limits(30).is_some(), (4..=21).contains(&i));
    }
}

#[test]
fn multistream_allocations_apply_in_addition_to_the_native_level() {
    let mut seq = WIDE_SEQUENCE;
    seq[3] |= 0x10; // level 2.1, picture fits its sequence
    let small = &[8, 0x50, 4, 0x24, 0x40, 2, 2, 2, 0x30];
    let mut a = Av2TemporalAssembler::default();
    invalid_at(
        a.assemble_external_unit(40, vec![obu(small), obu(&seq), obu(WIDE_KEY)]),
        40 + small.len() + seq.len(),
        "multistream_level_idx",
    );
    // Assign the larger allocation to xlayer 0 instead.
    let first = a
        .assemble_external_unit(
            200,
            vec![
                obu(&[8, 0x50, 4, 0x24, 0, 2, 2, 2, 0x30]),
                obu(&seq),
                obu(WIDE_KEY),
            ],
        )
        .unwrap();
    assert_eq!(first.frames()[0].display_size(), Some((672, 64)));
}

// §6.10.1. Local ID 1, BT.709 preset, full range. The point selects
// embedded and temporal layer zero. The second vector changes range only.
const COLOR_PAIR: &[u8] = &[13, 0x48, 10, 0, 4, 3, 0x30, 4, 0x40, 3, 0x20, 4, 0x40, 0x40];
const COLOR_FULL: &[u8] = &[9, 0x48, 9, 0, 4, 3, 0x30, 4, 0x40, 0x40];
const COLOR_STUDIO: &[u8] = &[9, 0x48, 9, 0, 4, 3, 0x20, 4, 0x40, 0x40];

#[test]
fn point_color_merge_only_fills_unspecified_components_in_either_order() {
    let full = point(&obu(COLOR_FULL))
        .ops_color_info
        .unwrap()
        .color()
        .unwrap();
    let primary = Av2Color::try_new(1, 2, 2, true).unwrap();
    let transfer_and_matrix = Av2Color::try_new(2, 1, 1, true).unwrap();
    assert_eq!(primary.merge(transfer_and_matrix), Some(full));
    assert_eq!(transfer_and_matrix.merge(primary), Some(full));
    assert_eq!(full.merge(full), Some(full));
    for conflict in [
        Av2Color::try_new(9, 1, 1, true).unwrap(),
        Av2Color::try_new(1, 16, 1, true).unwrap(),
        Av2Color::try_new(1, 1, 9, true).unwrap(),
        Av2Color::try_new(1, 1, 1, false).unwrap(),
    ] {
        assert_eq!(full.merge(conflict), None);
        assert_eq!(conflict.merge(full), None);
    }
}

#[test]
fn colors_match_the_resolved_embedded_and_temporal_layers_of_each_picture() {
    let header = |x, m, t| Av2ObuHeader::try_new(Kind::RegularTileGroup, t, Some((m, x))).unwrap();
    let local = Av2TemporalAssembler::default()
        .assemble_external_unit(0, vec![obu(COLOR_FULL), sequence(), key()])
        .unwrap();
    let point = &local.operating_point_colors()[0];
    assert!(point.applies_to(header(0, 0, 0)));
    assert!(!point.applies_to(header(0, 0, 1)));
    assert!(!point.applies_to(header(0, 1, 0)));
    assert!(!point.applies_to(header(1, 0, 0)));

    // The global point selects X0/M0/T0 and X30/{M2/T3, M7/T2}. A second
    // point inherits both maps from ID 1 before that slot is cleared.
    let sparse = obu(&[
        16, 0xc8, 31, 9, 0, 5, 9, 0x32, 0, 0, 0, 8, 8, 0xc2, 0x42, 0, 0x40,
    ]);
    let inherit = obu(&[
        14, 0xc8, 31, 17, 0, 6, 7, 0x32, 0, 0, 0, 8, 0x40, 0x40, 0x40,
    ]);
    let mut assembler = Av2TemporalAssembler::default();
    let first = assembler
        .assemble_external_unit(0, vec![sparse, inherit, sequence(), key()])
        .unwrap();
    let [direct, inherited] = first.operating_point_colors() else {
        panic!("expected both global points")
    };
    for point in [direct, inherited] {
        assert!(point.applies_to(header(0, 0, 0)));
        assert!(!point.applies_to(header(0, 2, 3)));
        assert!(!point.applies_to(header(1, 0, 0)));
        assert!(!point.applies_to(header(30, 0, 0)));
        assert!(point.applies_to(header(30, 2, 3)));
        assert!(!point.applies_to(header(30, 2, 2)));
        assert!(point.applies_to(header(30, 7, 2)));
    }
    let next = assembler
        .assemble_external_unit(500, vec![obu(&[4, 0xc8, 31, 8, 0x40]), regular()])
        .unwrap();
    assert_eq!(
        next.operating_point_colors(),
        std::slice::from_ref(inherited)
    );
}

#[test]
fn retained_color_snapshots_charge_only_distinct_per_layer_maps() {
    // Equal wire size, X0 and X30. The latter mask changes from M0/T0
    // (shared selection) to M0/T1 (distinct) to an explicitly empty one.
    let unit = |last| {
        let global = obu(&[
            15, 0xc8, 31, 9, 0, 5, 8, 0x32, 0, 0, 0, 8, 8, 0x80, last, 0x40,
        ]);
        let mut ctx = Context::default();
        ctx.apply_external(global.header(), global.operating_point_set().unwrap(), 0)
            .unwrap();
        let snapshot = Av2TemporalAssembler::default()
            .assemble_external_unit(0, vec![global, sequence(), key()])
            .unwrap();
        (ctx.retained_heap_bytes(), snapshot)
    };
    let (uniform_ctx, uniform) = unit(0x88);
    let (distinct_ctx, distinct) = unit(0x90);
    let (empty_ctx, empty) = unit(0);
    let x30 = |t| Av2ObuHeader::try_new(Kind::RegularTileGroup, t, Some((0, 30))).unwrap();
    assert!(uniform.operating_point_colors()[0].applies_to(x30(0)));
    assert!(distinct.operating_point_colors()[0].applies_to(x30(1)));
    assert!(!empty.operating_point_colors()[0].applies_to(x30(0)));
    let extra = 2 * size_of::<usize>() + 2 * size_of::<codec_av2::ops::Av2OpsMlayerInfo>();
    assert_eq!(distinct_ctx, uniform_ctx + extra);
    assert_eq!(empty_ctx, distinct_ctx);
    assert_eq!(
        distinct.retained_heap_bytes(),
        uniform.retained_heap_bytes() + extra
    );
    assert_eq!(empty.retained_heap_bytes(), distinct.retained_heap_bytes());
}

#[test]
fn operating_point_colors_survive_tu_and_sequence_boundaries_with_their_original_source() {
    let mut a = Av2TemporalAssembler::default();
    let first = a
        .assemble_external_unit(500, vec![obu(COLOR_FULL), sequence(), key()])
        .unwrap();
    let [active] = first.operating_point_colors() else {
        panic!()
    };
    assert_eq!(active.source.set, source(500, false));
    assert_eq!(active.source.op_index, 0);
    assert_eq!(active.xlayer_map, 1);
    assert_eq!(
        active.info.color(),
        Some(Av2Color::try_new(1, 1, 1, true).unwrap())
    );
    // Raw assembly must not manufacture a CI or an external property.
    assert!(first.config().unwrap().content_interpretation().is_none());
    let next = a.assemble_external_unit(1000, vec![regular()]).unwrap();
    assert_eq!(next.operating_point_colors(), std::slice::from_ref(active));
    assert!(a.parameter_offsets().any(|p| p == 500));
    let new_cvs = a
        .assemble_external_unit(1500, vec![sequence(), key()])
        .unwrap();
    assert_eq!(
        new_cvs.operating_point_colors(),
        std::slice::from_ref(active)
    );
    assert_eq!(
        a.operating_point_scope(&new_cvs).unwrap().point_mask(0, 1),
        1
    );
    // The previous set still informs colour and selection, but is unavailable
    // for a new timing reference by a decoder starting at this access point.
    invalid_at(
        a.clone()
            .assemble_external_unit(2000, vec![obu(BRT_ONE), regular()]),
        2000,
        "br_ops_id",
    );
    let revised = a
        .assemble_external_unit(2000, vec![obu(COLOR_STUDIO), regular()])
        .unwrap();
    let [current] = revised.operating_point_colors() else {
        panic!()
    };
    assert_eq!(current.source.set, source(2000, false));
    assert!(!current.info.ops_full_range_flag);
    assert!(first.operating_point_colors()[0].info.ops_full_range_flag);
    assert!(!a.parameter_offsets().any(|p| p == 500));

    // Same OBU count, identical frame and identical allocation for the
    // parsed point. Beyond wire length only the retained colour differs.
    let bare = Av2TemporalAssembler::default()
        .assemble_external_unit(500, vec![obu(SIMPLE), sequence(), key()])
        .unwrap();
    assert!(bare.operating_point_colors().is_empty());
    assert_eq!(
        first.retained_heap_bytes() - first.encoded_len(),
        bare.retained_heap_bytes() - bare.encoded_len()
            + size_of_val(first.operating_point_colors())
    );
}

#[test]
fn active_colors_obey_independent_namespaces_point_indices_and_global_masks() {
    // No per-layer PTL or embedded maps. Only the 31-bit global mask
    // identifies the target layers, even though the per-layer list is empty.
    let global = |mask: u8| obu(&[12, 0xc8, 31, 9, 0, 4, 5, 0x30, 0, 0, 0, mask << 3, 0x40]);
    let pair = obu(COLOR_PAIR);
    let mut second = COLOR_FULL.to_vec();
    second[2] = 0x11;
    let mut a = Av2TemporalAssembler::default();
    let initial = a
        .assemble_external_unit(100, vec![global(5), obu(&second), pair, sequence(), key()])
        .unwrap();
    let colors = initial.operating_point_colors();
    let unrestricted = Av2ObuHeader::try_new(Kind::RegularTileGroup, 3, Some((7, 2))).unwrap();
    assert!(colors[3].applies_to(unrestricted));
    assert!(!colors[0].applies_to(unrestricted));
    assert_eq!(
        colors
            .iter()
            .map(|c| (
                c.source.set.xlayer_id,
                c.source.set.ops_id,
                c.source.op_index,
                c.source.set.offset,
                c.xlayer_map,
                c.info.ops_full_range_flag
            ))
            .collect::<Vec<_>>(),
        [
            (0, 1, 0, 123, 1, true),
            (0, 1, 1, 123, 1, false),
            (0, 2, 0, 113, 1, true),
            (G, 1, 0, 100, 5, true)
        ]
    );
    for (update, remaining) in [(SIMPLE, 2), (CLEAR, 2), (RESET, 1), (GLOBAL_RESET, 0)] {
        let next = a
            .clone()
            .assemble_external_unit(500, vec![obu(update), regular()])
            .unwrap();
        assert_eq!(
            next.operating_point_colors(),
            &colors[colors.len() - remaining..]
        );
    }
    let other = a
        .assemble_external_unit(500, vec![global(2), regular()])
        .unwrap();
    assert_eq!(other.operating_point_colors(), &colors[..3]);
    assert!(a.parameter_offsets().any(|p| p == 500));
}

#[test]
fn failed_updates_and_skipped_leading_pictures_cannot_replace_external_colors() {
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(20, &[obu(COLOR_FULL), sequence()])
        .unwrap();
    let open = obu(&[8, 0x14, 0xe0, 0x40, 0, 0x7c, 0, 0, 0xb0]);
    let leading = obu(&[8, 0x18, 0xe8, 0x0d, 7, 0xc0, 0, 0, 0xb0]);
    let first = a.assemble_external_unit(100, vec![open]).unwrap();
    let [external] = first.operating_point_colors() else {
        panic!()
    };
    assert_eq!(external.source.set, source(20, true));
    let skipped = a
        .assemble_external_unit(200, vec![obu(COLOR_STUDIO), leading])
        .unwrap();
    assert_eq!(
        skipped.operating_point_colors()[0].source.set,
        source(200, false)
    );
    let restored = a.assemble_external_unit(300, vec![regular()]).unwrap();
    assert_eq!(
        restored.operating_point_colors(),
        std::slice::from_ref(external)
    );
    invalid_at(
        a.assemble_external_unit(600, vec![obu(CLEAR), obu(BRT_ONE), key()]),
        600 + CLEAR.len(),
        "br_ops_id",
    );
    let retry = a.assemble_external_unit(900, vec![key()]).unwrap();
    assert_eq!(
        retry.operating_point_colors(),
        std::slice::from_ref(external)
    );
    let replaced = a
        .assemble_external_unit(1200, vec![obu(COLOR_STUDIO), regular()])
        .unwrap();
    assert_eq!(
        replaced.operating_point_colors()[0].source.set,
        source(1200, false)
    );
    assert!(!a.parameter_offsets().any(|p| p == 20));
    assert!(first.operating_point_colors()[0].info.ops_full_range_flag);
}

fn sample(data: &[u8]) -> Vec<Av2Obu> {
    Av2ObuStream::decode_exact(data).unwrap().obus
}

#[test]
fn scope_counts_assembled_frames_not_declared_layers_or_colors() {
    let data = include_bytes!("data/avm-mlayer-tip.obu");
    let mut a = Av2TemporalAssembler::default();
    let first = a.assemble_external_unit(2, sample(&data[2..86])).unwrap();
    assert!(first.operating_point_colors().is_empty());
    let scope = a.operating_point_scope(&first).unwrap();
    // AVM's local OPS selects only M0. M1 is also present in this TU.
    assert_eq!(scope.mlayer_mask(0), 3);
    assert_eq!(scope.mlayer_mask(G), 0);
    assert_eq!(scope.mlayer_mask(u8::MAX), 0);
    assert_eq!(scope.point_count(0, 0), 1);
    assert_eq!(scope.point_mask(0, 0), 1);
    assert_eq!(scope.point_mask(G, 0), 0);
    assert_eq!(scope.point_count(0, 16), 0);
    assert_eq!(scope.point_mask(u8::MAX, 0), 0);
    // Streaming input commits on the following delimiter. Starting its
    // pending record must not invalidate the just-returned unit.
    let mut at = 86;
    for record in sample(&data[86..113]) {
        let len = record.encoded_len();
        assert!(a.push(at, record).unwrap().is_none());
        at += len;
    }
    let next = a.push(at, obu(&data[113..115])).unwrap().unwrap();
    assert!(a.operating_point_scope(&first).is_none());
    let scope = a.operating_point_scope(&next).unwrap();
    assert_eq!(scope.mlayer_mask(0), 3);
    assert_eq!(scope.point_mask(0, 0), 1);
}

#[test]
fn scope_selects_physical_x_after_msdo_and_preserves_inherited_maps() {
    // X0/X1 become X1/X2 without changing either logical stream ID.
    // One map-less global point targets only X0. Global IDs 2 and 3
    // retain X2/M0/T0, with ID 3 inheriting ID 2 before its cancellation.
    let data = include_bytes!("data/avm-x-closed.obu");
    let x0 = obu(&[12, 0xc8, G, 9, 0, 0, 5, 0, 0, 0, 0, 0x80, 0x40]);
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(1000, &[x0, obu(GLOBAL_2), obu(INHERIT_2), obu(SIMPLE)])
        .unwrap();
    for (start, end, x) in [(2, 89, 0), (91, 112, 0), (114, 203, 1), (205, 234, 1)] {
        let mut data = sample(&data[start..end]);
        let clear = start == 205;
        if clear {
            data.insert(0, obu(&[4, 0xc8, G, 0x10, 0x40]));
        }
        let unit = a.assemble_external_unit(start, data).unwrap();
        assert!(unit.operating_point_colors().is_empty());
        assert_eq!(unit.frames()[0].stream_id(), 0);
        assert_eq!(unit.frames()[0].header().xlayer_id(), x);
        let scope = a.operating_point_scope(&unit).unwrap();
        assert_eq!(scope.mlayer_mask(0), 1 - x);
        assert_eq!(scope.mlayer_mask(1), 1);
        assert_eq!(scope.mlayer_mask(2), x);
        assert_eq!(scope.point_mask(0, 1), 1 - x);
        assert_eq!(scope.point_mask(1, 1), 0);
        assert_eq!(scope.point_mask(G, 1), 1 - x);
        assert_eq!(scope.point_count(G, 2), u8::from(!clear));
        assert_eq!(scope.point_mask(G, 2), if clear { 0 } else { x });
        assert_eq!(scope.point_count(G, 3), 1);
        assert_eq!(scope.point_mask(G, 3), x);
    }
}

#[test]
fn scope_intersects_temporal_masks_and_replaced_sets_with_real_frames() {
    // Of three points only the middle one additionally keeps T1..T3.
    let data = include_bytes!("data/avm-leading-t3.obu");
    let mut points = THREE.to_vec();
    points[10] = 0x7c;
    let mut a = Av2TemporalAssembler::default();
    a.install_external_parameters(2000, &[obu(&points)])
        .unwrap();
    for (start, end, expected) in [(2, 77, 7), (79, 208, 7), (210, 255, 2)] {
        let unit = a
            .assemble_external_unit(start, sample(&data[start..end]))
            .unwrap();
        let scope = a.operating_point_scope(&unit).unwrap();
        assert_eq!(scope.mlayer_mask(0), 1);
        assert_eq!(scope.point_count(0, 1), 3);
        assert_eq!(scope.point_mask(0, 1), expected);
    }
    let mut a = Av2TemporalAssembler::default();
    let first = a
        .assemble_external_unit(0, vec![obu(THREE), sequence(), key()])
        .unwrap();
    assert_eq!(a.operating_point_scope(&first).unwrap().point_mask(0, 1), 7);
    for (raw, count) in [(EMPTY_MAP, 1), (CLEAR, 0)] {
        let mut trial = a.clone();
        let second = trial
            .assemble_external_unit(500, vec![obu(raw), regular()])
            .unwrap();
        let scope = trial.operating_point_scope(&second).unwrap();
        assert_eq!(scope.point_count(0, 1), count);
        assert_eq!(scope.point_mask(0, 1), 0);
        assert_eq!(scope.mlayer_mask(0), 1);
        assert!(trial.operating_point_scope(&first).is_none());
        assert!(a.operating_point_scope(&second).is_none());
    }
}

#[test]
fn scope_rejects_stale_unrelated_and_empty_units_even_at_the_same_position() {
    let data = include_bytes!("data/avm-x-restart.obu");
    let mut a = Av2TemporalAssembler::for_random_access();
    let mut b = a.clone();
    let first = a.assemble_external_unit(2, sample(&data[2..251])).unwrap();
    assert!(b.operating_point_scope(&first).is_none());
    let other = b.assemble_external_unit(2, sample(&data[2..251])).unwrap();
    assert!(a.operating_point_scope(&other).is_none());
    assert!(a.operating_point_scope(&first).is_some());
    let original = a.clone();
    let empty = a
        .assemble_external_unit(525, vec![obu(NO_MAPS), obu(&data[525..544])])
        .unwrap();
    assert_eq!(empty.waiting_xlayers(), 2);
    assert_eq!(empty.position(), first.position());
    assert!(a.operating_point_scope(&first).is_none());
    assert!(a.operating_point_scope(&empty).is_none());
    assert!(original.operating_point_scope(&empty).is_none());
    let next = a
        .assemble_external_unit(800, sample(&data[293..523]))
        .unwrap();
    assert_eq!(a.operating_point_scope(&next).unwrap().point_mask(G, 2), 1);
    assert!(a.assemble_external_unit(1500, vec![]).is_err());
    assert!(a.operating_point_scope(&next).is_none());
    b.reset();
    assert!(b.operating_point_scope(&other).is_none());
}

fn selection(x: u8, set: u8, index: u8) -> Av2OperatingPointAssembler {
    Av2OperatingPointAssembler::new(Choice::try_new(x, set, index).unwrap())
}

#[test]
fn local_point_checks_choice_identity_continuity_and_recovery() {
    for invalid in [(G, 0, 0), (0, 16, 0), (0, 0, 7)] {
        assert!(Av2LocalOperatingPoint::try_new(invalid.0, invalid.1, invalid.2).is_err());
    }
    let max = selection(30, 15, 6).choice();
    assert_eq!((max.xlayer_id(), max.ops_id(), max.op_index()), (30, 15, 6));

    let mut a = Av2TemporalAssembler::default();
    let mut branch = a.clone();
    let mut point = selection(0, 1, 0);
    let start = || vec![obu(SIMPLE), sequence(), key()];
    let first = a.assemble_external_unit(900, start()).unwrap();
    let other = branch.assemble_external_unit(900, start()).unwrap();
    assert!(matches!(
        point.select(&a, &other),
        Err(Av2CodecError::Assembly {
            offset: 900,
            problem: Av2AssemblyError::OperatingPointHistory
        })
    ));
    let result = point.select(&a, &first).unwrap();
    assert_eq!(result.source.set, source(900, false));
    assert_eq!(result.source, result.layer_map.layer(0).unwrap().origin);
    assert_eq!(result.frame_indices, [0]);
    let second = a.assemble_external_unit(200, vec![regular()]).unwrap();
    let mut skipped = point.clone();
    let next = point.select(&a, &second).unwrap().unit.unwrap();
    assert!(next.follows(&result.unit.unwrap().position()));
    assert!(selection(0, 1, 0).select(&a, &second).is_err());
    let third = a.assemble_external_unit(1000, start()).unwrap();
    assert!(skipped.select(&a, &third).is_err());
    assert!(point.select(&a, &second).is_err());
    assert!(
        point
            .select(&a, &third)
            .unwrap()
            .unit
            .unwrap()
            .is_closed_random_access()
    );
    // A signalled all-zero mask differs from a missing point.
    let mut full = a.clone();
    let mut selected = point.clone();
    let empty = full
        .assemble_external_unit(500, vec![obu(EMPTY_MAP), regular()])
        .unwrap();
    let empty = selected.select(&full, &empty).unwrap();
    assert!(empty.obu_indices.is_empty());
    assert!(empty.unit.is_none());
    assert_eq!(empty.source.set, source(500, false));
    for reset in [CLEAR, RESET] {
        let mut full = a.clone();
        let mut selected = point.clone();
        let unit = full
            .assemble_external_unit(400, vec![obu(reset), regular()])
            .unwrap();
        assert!(matches!(
            selected.select(&full, &unit),
            Err(Av2CodecError::Assembly {
                offset: 400,
                problem: Av2AssemblyError::MissingOperatingPoint {
                    x: 0,
                    id: 1,
                    index: 0
                }
            })
        ));
        assert_eq!(selected.parameter_offsets().count(), 0);
    }
    assert!(matches!(
        selection(0, 1, 1).select(&a, &third),
        Err(Av2CodecError::Assembly {
            offset: 1000,
            problem: Av2AssemblyError::MissingOperatingPoint { index: 1, .. }
        })
    ));
    let mut fresh = Av2TemporalAssembler::default();
    let no_ops = fresh
        .assemble_external_unit(1200, vec![sequence(), key()])
        .unwrap();
    assert!(matches!(
        selection(0, 0, 0).select(&fresh, &no_ops),
        Err(Av2CodecError::Assembly {
            problem: Av2AssemblyError::MissingOperatingPoint { .. },
            ..
        })
    ));
    let multi = include_bytes!("data/avm-x-closed.obu");
    let mut fresh = Av2TemporalAssembler::default();
    let first = fresh
        .assemble_external_unit(2, sample(&multi[2..89]))
        .unwrap();
    assert!(matches!(
        selection(0, 0, 0).select(&fresh, &first),
        Err(Av2CodecError::Assembly {
            problem: Av2AssemblyError::OperatingPointLayers,
            ..
        })
    ));
}

#[test]
fn local_point_preserves_native_offsets_across_jumps_and_dropped_obus() {
    let data = include_bytes!("data/avm-mlayer-tip.obu");
    for x in [0, 3] {
        let mut a = Av2TemporalAssembler::default();
        let mut point = selection(x, 0, 0);
        let mut offset = 500;
        let mut records = sample(&data[..86]);
        // M1 padding is omitted. The M0 sequence and frame retain the
        // original byte positions. The delimiter and local LCR remain.
        records.insert(3, obu(&[2, 0xe4, 0x20]));
        for record in records {
            let h = record.header();
            let record = if x == 0 || h.obu_type == Kind::TemporalDelimiter {
                record
            } else {
                Av2Obu::try_new(
                    Av2ObuHeader::try_new(h.obu_type, h.tlayer_id(), Some((h.mlayer_id(), x)))
                        .unwrap(),
                    record.payload().clone(),
                )
                .unwrap()
            };
            let size = record.encoded_len();
            assert!(a.push(offset, record).unwrap().is_none());
            offset += size + 3;
        }
        let original = a.push(offset, obu(&data[..2])).unwrap().unwrap();
        let result = point.select(&a, &original).unwrap();
        assert_eq!(result.source.set.xlayer_id, x);
        assert_eq!(result.source.set.offset, original.obus()[2].offset);
        assert_eq!(result.obu_indices, [0, 1, 2, 4, 5]);
        assert_eq!(result.frame_indices, [0]);
        let selected = result.unit.unwrap();
        assert!(selected.has_explicit_delimiter());
        for (record, i) in selected.obus().iter().zip(result.obu_indices) {
            assert_eq!(record.offset, original.obus()[i].offset);
            assert_eq!(record.obu, original.obus()[i].obu);
        }
        assert_eq!(
            selected.frames()[0].config().sequence_offset(),
            original.obus()[4].offset
        );
        assert_eq!(selected.frames()[0].obu_range(), 4..5);
        assert_eq!(original.frames().len(), 2);
        assert_eq!(original.frames()[0].obu_range(), 5..6);
        assert_eq!(
            selected.encoded_len(),
            selected
                .obus()
                .iter()
                .map(|r| r.obu.encoded_len())
                .sum::<usize>()
        );
    }
}

// §6.16.3. ITU-T T.35, LAYER_GLOBAL, NO_PERSISTENCE on physical X31.
const GLOBAL_ONCE: &[u8] = &[7, 0xa0, G, 0x12, 3, 0x41, 7, 0x80];

#[test]
fn local_point_targets_global_prefix_units_without_rewriting_the_group() {
    // §7.3.7. Two one-picture declarations in one group target X0/M1,
    // then X0/M0. A separate group targets only X1, absent here.
    let group = [
        29, 0xa4, G, 0, 1, 3, 16, 2, 0x68, 0, 0, 0, 0, 1, 2, 0x41, 9, 3, 16, 2, 0x68, 0, 0, 0, 0,
        1, 1, 0x41, 7, 0x80,
    ];
    let other = [
        17, 0xa4, G, 0, 0, 3, 16, 2, 0x68, 0, 0, 0, 0, 2, 1, 0x41, 4, 0x80,
    ];
    let data = include_bytes!("data/avm-mlayer-tip.obu");
    let mut a = Av2TemporalAssembler::default();
    let mut offset = 500;
    for obu in sample(&[&data[..2], &group, &other, &data[2..86]].concat()) {
        let len = obu.encoded_len();
        assert!(a.push(offset, obu).unwrap().is_none());
        offset += len;
    }
    let original = a.finish().unwrap().unwrap();
    assert_eq!(original.frames()[1].metadata()[0].unit_index(), 0);
    let result = selection(0, 0, 0).select(&a, &original).unwrap();
    assert_eq!(result.obu_indices, [0, 1, 2, 3, 4, 5, 6]);
    assert_eq!(result.frame_indices, [0]);
    let selected = result.unit.unwrap();
    assert_eq!(selected.obus()[1..3], original.obus()[1..3]);
    let kept = &selected.frames()[0];
    assert!(kept.same_metadata(&original.frames()[0]));
    assert_eq!(kept.metadata_updates().len(), 1);
    let [m] = kept.metadata() else { panic!() };
    assert_eq!((m.offset(), m.unit_index()), (502, 1));
    assert_eq!(m.payload_range(), Some(529..531));
    assert!(matches!(
        selection(1, 0, 0).select(&a, &original),
        Err(Av2CodecError::Assembly {
            offset: 550,
            problem: Av2AssemblyError::OperatingPointLayers,
        })
    ));
}

#[test]
fn local_point_matches_external_omitted_and_repeated_global_metadata() {
    // AV2-ISOBMFF §§3.2.2, 3.3.2. An av02 configuration can follow
    // the media. An optional copy is a distinct, real in-band origin.
    let data = include_bytes!("data/avm-mlayer-tip.obu");
    for (external, in_band) in [(false, true), (true, false), (true, true)] {
        let mut a = Av2TemporalAssembler::default();
        let mut point = selection(0, 0, 0);
        let mut records = if external {
            let bank = sample(&[GLOBAL_ONCE, &data[2..42]].concat());
            a.install_external_parameters(800, &bank).unwrap();
            point.install_external_parameters(800, &bank).unwrap();
            sample(&data[42..86])
        } else {
            sample(&data[2..86])
        };
        if in_band {
            records.insert(0, obu(GLOBAL_ONCE));
        }
        let original = a.assemble_external_unit(28, records).unwrap();
        let selected = point.select(&a, &original).unwrap().unit.unwrap();
        let kept = &selected.frames()[0];
        assert!(kept.same_metadata(&original.frames()[0]));
        let [m] = kept.metadata() else { panic!() };
        let start = if in_band { 28 } else { 800 };
        assert_eq!((m.is_external(), m.offset()), (!in_band, start));
        assert_eq!(m.payload_range(), Some(start + 5..start + 7));
        let next = a
            .assemble_external_unit(200, sample(&data[88..113]))
            .unwrap();
        let next = point.select(&a, &next).unwrap().unit.unwrap();
        assert!(next.frames()[0].metadata().is_empty());
    }
}

#[test]
fn a_filtered_temporal_unit_applies_only_persistent_global_metadata_to_the_next_picture() {
    let data = include_bytes!("data/avm-mlayer-tip.obu");
    let mut basic = GLOBAL_ONCE.to_vec();
    basic[3] = 0x11; // BASIC_PERSISTENCE
    let basic = basic.as_slice();
    let cancel = &[5, 0xa0, G, 8, 3, 0x80][..];
    // The filtered TU can also cancel a value established before it.
    for (prior, prefix, next_prefix, effective) in [
        (None, GLOBAL_ONCE, None, None),
        (None, basic, None, Some(100)),
        (None, basic, Some(cancel), None),
        (Some(basic), cancel, None, None),
    ] {
        let mut a = Av2TemporalAssembler::default();
        let mut point = selection(0, 0, 0);
        let mut first = sample(&data[2..74]);
        if let Some(value) = prior {
            first.insert(0, obu(value));
        }
        let start = a.assemble_external_unit(2, first).unwrap();
        let start = point.select(&a, &start).unwrap().unit.unwrap();
        assert_eq!(
            start.frames()[0].metadata().first().map(|m| m.offset()),
            prior.map(|_| 2)
        );
        // Only M1 is present in this TU. Its global prefix still has a
        // physical origin and a lifetime independent of the omitted key.
        let missed = a
            .assemble_external_unit(100, vec![obu(prefix), obu(&data[74..86])])
            .unwrap();
        let empty = point.select(&a, &missed).unwrap();
        assert!(empty.unit.is_none());
        assert_eq!(empty.obu_indices, [0]);
        let mut records = sample(&data[88..113]);
        if let Some(value) = next_prefix {
            records.insert(0, obu(value));
        }
        let next = a.assemble_external_unit(200, records).unwrap();
        let selected = point.select(&a, &next).unwrap().unit.unwrap();
        let current = &selected.frames()[0];
        assert!(current.same_metadata(&next.frames()[0]));
        assert_eq!(current.metadata().first().map(|m| m.offset()), effective);
        assert_eq!(
            current.metadata_updates().first().map(|m| m.offset()),
            next_prefix.map(|_| 200)
        );
        assert_eq!(
            point.parameter_offsets().any(|o| o == 100),
            effective.is_some()
        );
    }
}

#[test]
fn local_point_requires_resolved_global_targets_and_prefix_order() {
    let data = include_bytes!("data/avm-mlayer-tip.obu");
    // Unspecified layers require external information, and X31 is not a
    // current coded layer. Test a warm point so the entry check cannot
    // mask the exact offending OBU.
    for flags in [0x02, 0x22] {
        let mut a = Av2TemporalAssembler::default();
        let mut point = selection(0, 0, 0);
        let start = a.assemble_external_unit(2, sample(&data[2..86])).unwrap();
        point.select(&a, &start).unwrap();
        let mut prefix = GLOBAL_ONCE.to_vec();
        prefix[3] = flags;
        let next = a
            .assemble_external_unit(100, sample(&[&prefix[..], &data[88..113]].concat()))
            .unwrap();
        assert!(matches!(
            point.select(&a, &next),
            Err(Av2CodecError::Assembly {
                offset: 100,
                problem: Av2AssemblyError::OperatingPointLayers,
            })
        ));
    }
    let mut suffix = GLOBAL_ONCE.to_vec();
    suffix[3] |= 0x80;
    let mut a = Av2TemporalAssembler::default();
    assert!(matches!(
        a.assemble_external_unit(80, vec![obu(&suffix), sequence(), key()]),
        Err(Av2CodecError::Assembly {
            offset: 80,
            problem: Av2AssemblyError::ObuOrder,
        })
    ));
}

#[test]
fn local_point_commits_header_only_tus_without_advancing_pictures() {
    let data = include_bytes!("data/avm-mlayer-tip.obu");
    let mut a = Av2TemporalAssembler::default();
    let mut p = selection(0, 1, 0);
    let ext = [obu(SIMPLE)];
    a.install_external_parameters(2000, &ext).unwrap();
    p.install_external_parameters(2000, &ext).unwrap();
    let first = a.assemble_external_unit(2, sample(&data[2..74])).unwrap();
    let result = p.select(&a, &first).unwrap();
    assert_eq!(result.source.set, source(2000, true));
    let start = result.unit.unwrap();
    assert!(!start.has_explicit_delimiter());
    let mut headers = vec![obu(COLOR_FULL), obu(&data[17..42])];
    headers.extend(sample(&data[74..86]));
    let omitted = a.assemble_external_unit(100, headers).unwrap();
    let none = p.select(&a, &omitted).unwrap();
    assert!(none.unit.is_none());
    assert_eq!(none.obu_indices, [0, 1]);
    assert!(none.frame_indices.is_empty());
    assert_eq!(none.source.set, source(100, false));
    assert!(p.parameter_offsets().any(|offset| offset == 100));
    assert!(!p.parameter_offsets().any(|offset| offset == 2000));
    let next = a
        .assemble_external_unit(300, sample(&data[88..113]))
        .unwrap();
    let result = p.select(&a, &next).unwrap();
    assert_eq!(result.source, none.source);
    assert_eq!(result.obu_indices, [0]);
    let selected = result.unit.unwrap();
    assert_eq!(selected.obus()[0].offset, 300);
    assert_eq!(selected.operating_point_colors()[0].source, none.source);
    assert!(selected.follows(&start.position()));
    assert_eq!(
        selected.frames()[0].config().sequence_offset(),
        next.frames()[0].config().sequence_offset()
    );
    p.finish_bitstream().unwrap();
    // This extraction-only transition cannot relax the ordinary assembler.
    assert!(
        a.assemble_external_unit(100, vec![obu(COLOR_FULL), obu(&data[17..42])])
            .is_err()
    );
}

#[test]
fn local_point_replacement_needs_history_only_when_adding_layers() {
    let data = include_bytes!("data/avm-mlayer-tip.obu");
    let both = &[9, 0x48, 1, 0, 0, 3, 0, 0xc4, 0x40, 0x40];
    let key = || {
        let mut records = sample(&data[2..86]);
        records[1] = obu(both);
        records
    };
    let mut full = Av2TemporalAssembler::default();
    let mut point = selection(0, 0, 0);
    let first = full.assemble_external_unit(2, key()).unwrap();
    assert_eq!(point.select(&full, &first).unwrap().frame_indices, [0, 1]);
    let mut next = vec![obu(&data[8..17])];
    next.extend(sample(&data[88..113]));
    let second = full.assemble_external_unit(100, next).unwrap();
    assert_eq!(point.select(&full, &second).unwrap().frame_indices, [0]);
    let mut trial = full.clone();
    let mut fresh = point.clone();
    let mut next = vec![obu(both)];
    next.extend(sample(&data[115..]));
    let third = trial.assemble_external_unit(200, next).unwrap();
    assert!(matches!(
        fresh.select(&trial, &third),
        Err(Av2CodecError::Assembly {
            offset: 200,
            problem: Av2AssemblyError::OperatingPointHistory
        })
    ));
    let closed = full.assemble_external_unit(300, key()).unwrap();
    assert_eq!(point.select(&full, &closed).unwrap().frame_indices, [0, 1]);
    point.reset();
    assert_eq!(point.parameter_offsets().count(), 0);
    assert_eq!(point.choice().op_index(), 0);
    assert_eq!(point.select(&full, &closed).unwrap().frame_indices, [0, 1]);
}

#[test]
fn local_point_keeps_a_leading_only_update_out_of_regular_history() {
    let data = include_bytes!("data/avm-leading-t3.obu");
    let mut points = THREE.to_vec();
    points[10] = 0x7c;
    let mut full = Av2TemporalAssembler::default();
    let mut point = selection(0, 1, 1);
    let ext = [obu(&points)];
    full.install_external_parameters(1000, &ext).unwrap();
    point.install_external_parameters(1000, &ext).unwrap();
    for (start, end) in [
        (2, 77),
        (79, 208),
        (210, 255),
        (257, 260),
        (262, 269),
        (271, 274),
        (276, 307),
        (309, 312),
        (314, 327),
        (329, 350),
    ] {
        let mut records = sample(&data[start..end]);
        if start == 210 {
            records.insert(0, obu(THREE));
        }
        let unit = full.assemble_external_unit(start, records).unwrap();
        let selection = point.select(&full, &unit).unwrap();
        if (210..329).contains(&start) {
            assert!(selection.unit.is_none());
            assert_eq!(selection.source.set, source(210, false));
        } else {
            assert!(selection.unit.is_some());
            assert_eq!(selection.source.set, source(1000, true));
        }
    }
}

#[test]
fn local_point_only_exposes_the_selected_colour_without_changing_the_declarations() {
    let mut a = Av2TemporalAssembler::default();
    let mut colourless = SIMPLE.to_vec();
    colourless[2] = 1; // Local set 0, point 0 selects the same layer without colour.
    let original = a
        .assemble_external_unit(
            100,
            vec![obu(COLOR_PAIR), obu(&colourless), sequence(), key()],
        )
        .unwrap();
    let bare = selection(0, 0, 0)
        .select(&a, &original)
        .unwrap()
        .unit
        .unwrap();
    assert!(bare.operating_point_colors().is_empty());
    let colors = original.operating_point_colors();
    assert_eq!(colors.len(), 2);
    for index in [0, 1] {
        let selected = selection(0, 1, index)
            .select(&a, &original)
            .unwrap()
            .unit
            .unwrap();
        let color = &colors[usize::from(index)];
        assert_eq!(color.info.ops_full_range_flag, index == 0);
        assert_eq!(
            selected.operating_point_colors(),
            std::slice::from_ref(color)
        );
        assert_eq!(selected.obus()[0].obu, original.obus()[0].obu);
    }
}

#[test]
fn global_point_requires_a_declared_multistream_and_uses_its_own_namespace() {
    for (x, id, index) in [(32, 1, 0), (G, 16, 0), (G, 0, 7)] {
        assert!(Choice::try_new(x, id, index).is_err());
    }
    assert_eq!(selection(G, 15, 6).choice().to_string(), "31:15:6");
    assert_eq!(selection(3, 1, 0).choice().to_string(), "3:1:0");
    let mut full = Av2TemporalAssembler::default();
    let first = full
        .assemble_external_unit(100, vec![obu(NO_MAPS), sequence(), key()])
        .unwrap();
    assert!(matches!(
        selection(G, 2, 0).select(&full, &first),
        Err(Av2CodecError::Assembly {
            offset: 100,
            problem: Av2AssemblyError::OperatingPointLayers
        })
    ));
    let data = include_bytes!("data/avm-global-ops.obu");
    let mut full = Av2TemporalAssembler::default();
    let first = full
        .assemble_external_unit(2, sample(&data[2..180]))
        .unwrap();
    assert!(matches!(
        selection(0, 1, 0).select(&full, &first),
        Err(Av2CodecError::Assembly {
            offset: 2,
            problem: Av2AssemblyError::OperatingPointLayers
        })
    ));
    let mut selected = selection(G, 1, 0);
    selected.select(&full, &first).unwrap();
    for reset in [&[4, 0xc8, G, 8, 0x40][..], GLOBAL_RESET] {
        let mut full = full.clone();
        let mut selected = selected.clone();
        let mut records = sample(&data[182..233]);
        records.insert(0, obu(reset));
        let unit = full.assemble_external_unit(182, records).unwrap();
        assert!(matches!(
            selected.select(&full, &unit),
            Err(Av2CodecError::Assembly {
                offset: 182,
                problem: Av2AssemblyError::MissingOperatingPoint {
                    x: G,
                    id: 1,
                    index: 0
                }
            })
        ));
        let next = full
            .assemble_external_unit(500, sample(&data[2..180]))
            .unwrap();
        assert_eq!(
            selected.select(&full, &next).unwrap().source.set.offset,
            509
        );
    }
}

#[test]
fn global_point_keeps_inherited_external_maps_through_empty_units_and_reassignment() {
    let input = include_bytes!("data/avm-x-closed.obu");
    let external = [obu(GLOBAL_2), obu(INHERIT_2)];
    let mut full = Av2TemporalAssembler::default();
    let mut selected = selection(G, 3, 0);
    full.install_external_parameters(1000, &external).unwrap();
    selected
        .install_external_parameters(1000, &external)
        .unwrap();
    let mut previous = None;
    // X2 enters as logical stream 1 with a new key. Clearing set 2
    // afterwards does not change the map already bound to set 3.
    for (start, end) in [(2, 89), (91, 112), (114, 203), (205, 234)] {
        let mut records = sample(&input[start..end]);
        if start == 205 {
            records.insert(0, obu(&[4, 0xc8, G, 0x10, 0x40]));
        }
        let original = full.assemble_external_unit(start, records).unwrap();
        let projection = selected.select(&full, &original).unwrap();
        assert!(projection.source.set.external);
        assert_eq!(projection.source.set.offset, 1014);
        assert_eq!(projection.layer_map.xlayer_map, 4);
        let map = projection.layer_map.layer(2).unwrap();
        assert_eq!(map.origin.set.offset, 1000);
        assert_eq!(map.inherited_from, Some(map.origin));
        assert_eq!(projection.original_snapshots.len(), original.frames().len());
        if start < 114 {
            assert!(projection.unit.is_none());
            assert!(projection.frame_indices.is_empty());
            assert_eq!(projection.obu_indices.len(), usize::from(start == 2));
            continue;
        }
        let unit = projection.unit.unwrap();
        assert_eq!(unit.frames().len(), 1);
        assert_eq!(unit.frames()[0].stream_id(), 1);
        assert_eq!(unit.frames()[0].header().xlayer_id(), 2);
        assert_eq!(unit.is_closed_random_access(), start == 114);
        if let Some(previous) = previous {
            assert!(unit.follows(&previous));
        }
        previous = Some(unit.position());
    }
    assert!(selected.parameter_offsets().any(|p| p == 1000));
    selected.finish_bitstream().unwrap();
}

#[test]
fn global_point_switches_colour_and_coverage_at_the_declaring_tu() {
    let data = include_bytes!("data/avm-global-ops.obu");
    let global_colour = &[12, 0xc8, G, 9, 0, 4, 5, 0x30, 0, 0, 0, 0x18, 0x40];
    let x1 = &[12, 0xc8, G, 9, 0, 0, 5, 0, 0, 0, 1, 0, 0x40];
    let mut records = sample(&data[2..180]);
    records[1] = obu(global_colour);
    // Local 1:0 also carries a colour, but has a different scope.
    records.insert(3, obu(COLOR_STUDIO));
    let mut full = Av2TemporalAssembler::default();
    let mut selected = selection(G, 1, 0);
    let first = full.assemble_external_unit(2, records.clone()).unwrap();
    assert_eq!(first.operating_point_colors().len(), 2);
    let first = selected.select(&full, &first).unwrap();
    assert_eq!(first.source.set.offset, 11);
    let view = first.unit.unwrap();
    let colors = view.operating_point_colors();
    assert_eq!(colors.len(), 1);
    assert_eq!(colors[0].source, first.source);
    assert!(colors[0].info.ops_full_range_flag);
    assert!(
        view.frames()
            .iter()
            .all(|f| colors[0].applies_to(f.header()))
    );
    let mut next = sample(&data[182..233]);
    next.insert(0, obu(x1));
    let second = full.assemble_external_unit(182, next).unwrap();
    let second = selected.select(&full, &second).unwrap();
    assert_eq!(second.source.set.offset, 182);
    assert_eq!(second.frame_indices, [2, 3]);
    assert!(second.unit.unwrap().operating_point_colors().is_empty());
    // The missing X0 refresh prevents an upgrade on the TIP. An
    // independent key in that stream can activate it again.
    let mut last = sample(&data[235..]);
    last.insert(0, obu(global_colour));
    let mut bad = full.clone();
    let third = bad.assemble_external_unit(235, last).unwrap();
    let rejected = selected.clone().select(&bad, &third).unwrap_err();
    assert!(matches!(
        rejected,
        Av2CodecError::Assembly {
            offset: 235,
            problem: Av2AssemblyError::OperatingPointHistory
        }
    ));
    let restart = full.assemble_external_unit(500, records).unwrap();
    let again = selected.select(&full, &restart).unwrap();
    assert_eq!(again.source.set.offset, 509);
    assert_eq!(again.frame_indices, [0, 1, 2, 3]);
}

#[test]
fn global_point_cannot_keep_a_dependent_upper_picture_without_its_key() {
    let mut input = include_bytes!("data/avm-global-ops.obu").to_vec();
    // Change only X0's embedded mask and retain its T0 selection.
    // Both an orphan M1 and a point lacking any M in a key X violate
    // §§6.10.7 or 7.3.6 before selection, at the global declaration.
    for bytes in [[0x81, 8, 0x18, 0x88], [0x80, 1, 0x88, 0x80]] {
        input[22..26].copy_from_slice(&bytes);
        let mut full = Av2TemporalAssembler::default();
        let error = full
            .assemble_external_unit(2, sample(&input[2..180]))
            .unwrap_err();
        assert!(
            matches!(
                error,
                Av2CodecError::Assembly {
                    offset: 11,
                    problem: Av2AssemblyError::OperatingPoint { id: 1, index: 0 }
                }
            ),
            "{error:?}"
        );
    }
}
