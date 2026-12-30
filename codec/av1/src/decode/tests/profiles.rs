//! Independently encoded low-overhead streams. Sample expectations were
//! obtained by decoding each stream with FFmpeg/libdav1d in its native
//! pixel format, without conversion to an 8-bit preview.
use wire_codec::{WireDecode, cicp::CicpMatrixCoefficients};

use super::*;
use crate::{
    decode::{Frame, PredictionDetail, Tap, Upscale},
    obu::{Av1Obu, Av1ObuType},
    seq::{Av1BitDepth, Av1Profile},
};

/// Replay the same OBUs through the syntax reader and the traced decoder.
fn replay(bytes: &[u8]) -> Vec<Unit> {
    replay_observing(bytes, |_| {})
}

fn replay_observing(
    mut bytes: &[u8],
    mut observe: impl FnMut(&wire_codec::SyntaxTree),
) -> Vec<Unit> {
    let mut active = None;
    let mut pictures = Vec::new();
    while !bytes.is_empty() {
        let (obu, rest) = Av1Obu::decode_prefix(bytes).unwrap();
        let raw = &bytes[..bytes.len() - rest.len()];
        bytes = rest;
        match obu.header.obu_type {
            Av1ObuType::TemporalDelimiter => continue,
            Av1ObuType::SequenceHeader => {
                let seq = Av1SequenceHeader::from_obu(&obu).unwrap();
                let checked = Av1SequenceHeader::inspect_payload(&obu.payload);
                assert_eq!(checked.parsed.unwrap(), seq);
                assert!(!checked.tree.is_partial());
                active = Some((Decoder::new(seq.clone()).unwrap(), SyntaxReader::new(seq)));
                continue;
            }
            _ => {}
        }
        let (full, syntax) = active.as_mut().unwrap();
        let report = DecodedObu::inspect_slice_with(raw, request(full, &mut || false));
        let parsed = ParsedObu::decode_with_exact(
            raw,
            SyntaxRequest {
                reader: syntax,
                cancelled: &mut || false,
            },
        )
        .unwrap();
        let unit = report.parsed.unwrap();
        assert_eq!(report.tree.nodes[0].span.byte_range(), 0..raw.len());
        observe(&report.tree);
        assert!(!report.tree.is_partial());
        assert_eq!(parsed.picture.is_some(), unit.picture.is_some());
        if let Some(picture) = unit.picture {
            let symbols = parsed.picture.unwrap();
            assert_eq!(symbols.header, picture.header);
            assert_eq!(symbols.redisplay, picture.redisplay);
            if let Some(inspect) = &picture.inspection {
                assert_eq!(inspect.tiles, symbols.tiles);
                assert!(!inspect.samples_limited());
                let samples = inspect.samples.as_ref().unwrap();
                let before = &samples.before;
                for (plane, p) in before.planes.iter().enumerate() {
                    let (x, y) = (p.width - 1, p.height - 1);
                    let (_, _, tx) = inspect.at(plane, x, y).unwrap();
                    assert_eq!(usize::from(tx.plane), plane);
                    assert!(inspect.at(plane, p.width, y).is_none());
                    assert!(inspect.at(plane, x, p.height).is_none());
                    assert!(inspect.prediction(plane, x, y).is_ok());
                }
            } else {
                assert!(picture.redisplay.is_some());
            }
            pictures.push(picture);
        }
    }
    pictures
}

fn uniform(frame: &Frame, values: [u16; 3]) {
    assert_eq!(frame.planes.len(), 3);
    for (p, value) in frame.planes.iter().zip(values) {
        assert!(p.rows().flatten().all(|&v| v == value));
    }
}

// FNV-1a over the native u16 samples, excluding stride and frame padding.
fn check_planes<const N: usize>(frame: &Frame, expected: [u64; N]) {
    assert_eq!(frame.planes.len(), N);
    for (p, hash) in frame.planes.iter().zip(expected) {
        let actual = p.rows().flatten().fold(0xcbf29ce484222325u64, |a, &v| {
            (a ^ u64::from(v)).wrapping_mul(0x100000001b3)
        });
        assert_eq!(actual, hash);
    }
}

// aomenc 3.15.3 --monochrome --limit=1 --lag-in-frames=0 --passes=1
// --obu --cpu-used=2 --end-usage=q
// --cq-level=46 --enable-restoration=1 --enable-cdef=0 --loopfilter-control=0.
// Sequence payload and frame OBU are separate, as in the other profile tests.
fn restored_monochrome(seq: &[u8], frame: &[u8], hash: u64) -> (Unit, wire_codec::SyntaxTree) {
    let plain = read(&mut decoder(seq), frame).unwrap().unwrap();
    let report = DecodedObu::inspect_slice_with(frame, request(&mut decoder(seq), &mut || false));
    let picture = report.parsed.unwrap().picture.unwrap();
    assert!(!report.tree.is_partial());
    assert_eq!(picture.header, plain.header);
    assert_eq!(
        picture.inspection.as_ref().unwrap().tiles,
        plain.inspection.as_ref().unwrap().tiles
    );
    check_planes(&plain.reference, [hash]);
    check_planes(&picture.reference, [hash]);
    (picture, report.tree)
}

fn restoration_symbol(
    tree: &wire_codec::SyntaxTree,
    unit: usize,
    field: &str,
    value: u64,
    label: &str,
    bits: std::ops::Range<u64>,
) {
    let path = format!("restoration_unit[{unit}].{field}");
    let node = tree.find_by_path(&path).unwrap();
    assert_eq!(node.desc.key, format!("codec-av1/filter@1.{field}"));
    assert_eq!(
        node.desc.semantics.domain,
        Some(wire_codec::ValueDomain::Code)
    );
    assert_eq!(node.value, SyntaxValue::UInt(value));
    let info = node.value_info().unwrap();
    assert_eq!(info.key, wire_codec::ValueKey::Exact(value));
    assert_eq!(info.label, label);
    // The range decoder may retire fewer bits than the symbol's nominal width.
    assert_eq!(node.coding, wire_codec::BitCoding::Arithmetic);
    assert_eq!(
        node.span.start.to_wire_bits()..node.span.end.to_wire_bits(),
        bits
    );
    assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
}

#[test]
fn switchable_plane_and_individual_restoration_units_use_distinct_code_spaces() {
    // 512x16. Left half: Y=163 at x=0,9,18,... and 128 elsewhere.
    // Right half: repeat [118, 122, 127, 129, 134] on every row.
    let (picture, tree) = restored_monochrome(
        &[0x18, 0x20, 0xff, 0xfe, 0xca, 0x20],
        &[
            0x32, 0x55, 0x45, 0x70, 0x00, 0x00, 0x27, 0x80, 0x9d, 0x2d, 0x8d, 0xdc, 0x61, 0x53,
            0x7b, 0x21, 0x29, 0x3d, 0x7a, 0xc6, 0xa8, 0xd0, 0x63, 0xd4, 0xfe, 0xf7, 0xf1, 0xd8,
            0x3d, 0xee, 0x3e, 0x8d, 0x0e, 0xa0, 0x3c, 0x3c, 0xdd, 0x86, 0xd5, 0xa0, 0xa3, 0x1d,
            0xab, 0x35, 0x92, 0xdb, 0xca, 0x40, 0xd7, 0x22, 0xd2, 0x35, 0xb5, 0x19, 0xa0, 0xda,
            0xc9, 0x7c, 0x99, 0x23, 0x56, 0x3f, 0xf1, 0x1c, 0x5b, 0xd9, 0x39, 0xb0, 0x18, 0x7d,
            0x90, 0xaa, 0x11, 0x5e, 0xea, 0x8e, 0xea, 0x31, 0x1e, 0x0f, 0xd7, 0x37, 0xd5, 0x2c,
            0xbb, 0xb5, 0x48,
        ],
        0x493e2e57128606f7,
    );
    let plane = tree.find_by_path("lr_params.plane[0].lr_type").unwrap();
    assert_eq!(plane.value, SyntaxValue::UInt(1));
    assert_eq!(plane.value_info().unwrap().label, "RESTORE_SWITCHABLE");
    restoration_symbol(&tree, 0, "restoration_type", 1, "RESTORE_WIENER", 64..66);
    restoration_symbol(&tree, 1, "restoration_type", 2, "RESTORE_SGRPROJ", 544..545);
    restoration_symbol(&tree, 1, "lr_sgr_set", 14, "SGR 14", 545..549);
    let inspect = picture.inspection.unwrap();
    let left = inspect.restoration_at(&picture.header, 0, 255, 0).unwrap();
    let right = inspect.restoration_at(&picture.header, 0, 256, 0).unwrap();
    assert_eq!((left.col, left.kind), (0, 1));
    assert_eq!((right.col, right.kind, right.sgr_set), (1, 2, 14));
    assert!(
        tree.find_by_path("restoration_unit[0].lr_sgr_set")
            .is_none()
    );
    // Set 14 disables the radius-one pass. Its second weight is inferred.
    assert_eq!(right.sgr_xqd, [-61, 95]);
    assert!(
        tree.find_by_path("restoration_unit[1].sgr_xqd[0]")
            .is_some()
    );
    assert!(
        tree.find_by_path("restoration_unit[1].sgr_xqd[1]")
            .is_none()
    );
}

#[test]
fn fixed_self_guided_plane_signals_a_flag_and_both_weights_for_set_seven() {
    // 64x32, alternating 13-column stripes of Y=118 and Y=138.
    let (picture, tree) = restored_monochrome(
        &[0x18, 0x15, 0x3f, 0xfb, 0x28, 0x80],
        &[
            0x32, 0x12, 0x46, 0xe0, 0x00, 0x00, 0x5e, 0x00, 0xc1, 0xfd, 0xfa, 0xb9, 0x3b, 0x11,
            0x91, 0x14, 0xd1, 0xbf, 0xd8, 0x14,
        ],
        0xe2e850d1d0c83925,
    );
    let plane = tree.find_by_path("lr_params.plane[0].lr_type").unwrap();
    assert_eq!(plane.value, SyntaxValue::UInt(3));
    assert_eq!(plane.value_info().unwrap().label, "RESTORE_SGRPROJ");
    assert!(tree.find_by_path("restoration_type").is_none());
    let flag = tree
        .find_by_path("restoration_unit[0].use_sgrproj")
        .unwrap();
    assert_eq!(flag.value, SyntaxValue::Bool(true));
    restoration_symbol(&tree, 0, "lr_sgr_set", 7, "SGR 7", 66..70);
    let inspect = picture.inspection.unwrap();
    let unit = inspect.restoration_at(&picture.header, 0, 0, 0).unwrap();
    assert_eq!((unit.kind, unit.sgr_set), (2, 7));
    for index in 0..2 {
        let path = format!("restoration_unit[0].sgr_xqd[{index}]");
        assert!(tree.find_by_path(&path).is_some());
    }
}

#[test]
fn monochrome_has_one_native_plane_in_every_stage() {
    // aomenc --monochrome --cpu-used=8 --cq-level=28 --lag-in-frames=0.
    // The 8/10-bit pictures also work with manually signaled profile 2.
    // All five streams were compared with dav1d (gray/gray10le/gray12le).
    let inter: &[u8] = &[
        0x32, 0x10, 0x30, 3, 0xc0, 0x80, 0, 0, 0x46, 0xb8, 0, 0, 9, 0, 8, 0, 0x76, 0x90,
    ];
    let key_8 = &[
        0x32, 0x0d, 0x10, 0, 0x8c, 0, 0, 8, 0, 0, 1, 0x10, 0xd3, 0x86, 0x10,
    ];
    let key_10 = &[
        0x32, 0x0d, 0x10, 0, 0x90, 0x80, 0, 8, 0, 0, 1, 0x10, 0xd3, 0x83, 0xd0,
    ];
    let key_12 = &[
        0x32, 0x0d, 0x10, 0, 0x91, 0, 0, 8, 0, 0, 1, 0x10, 0xd3, 0x85, 0x10,
    ];
    for (seq, key, depth, value) in [
        (&[0, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0x44], key_8, 8, 81),
        (&[0, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0xc4], key_10, 10, 324),
        (&[0x40, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0x44], key_8, 8, 81),
        (
            &[0x40, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0xa2],
            key_10,
            10,
            324,
        ),
        (
            &[0x40, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0xe2],
            key_12,
            12,
            1301,
        ),
    ] {
        let mut full = decoder(seq);
        for bytes in [key.as_slice(), inter] {
            let report = DecodedObu::inspect_slice_with(bytes, request(&mut full, &mut || false));
            assert!(!report.tree.is_partial());
            let picture = report.parsed.unwrap().picture.unwrap();
            let display = picture.display.unwrap();
            assert_eq!((display.planes.len(), display.bit_depth), (1, depth));
            assert_eq!(display.planes[0].rows().flatten().count(), 256);
            assert!(display.planes[0].rows().flatten().all(|&v| v == value));
            let inspection = picture.inspection.unwrap();
            assert!(!inspection.samples_limited());
            let samples = inspection.samples.as_ref().unwrap();
            assert_eq!(samples.before.planes.len(), 1);
            assert!(samples.cell(0, 0, 0).is_some());
            assert!(samples.cell(1, 0, 0).is_none());
            for tile in &inspection.tiles {
                assert!(tile.blocks.iter().all(|b| !b.chroma));
                assert!(tile.transforms.iter().all(|t| t.plane == 0));
            }
            assert!(inspection.prediction(0, 15, 15).is_ok());
            assert!(inspection.at(1, 0, 0).is_none());
            assert!(inspection.cdef_index(1, 0, 0).is_none());
            assert!(matches!(
                inspection.prediction(1, 0, 0),
                Err(crate::decode::PredictionError::OutsidePicture)
            ));
        }
    }
}

#[test]
fn hidden_references_preserve_inter_prediction_symbols() {
    use wire_codec::{
        BitCoding, SyntaxTree,
        SyntaxValue::{Bool, UInt},
    };

    // First two temporal units of 16x16 fading quadrants and a 32x32 moving
    // edge, encoded by aomenc at speed 1 with CQ 44 and 32 respectively.
    // The visible inter pictures depend on the hidden references below.
    let mut observed = Vec::new();
    let mut check = |tree: &SyntaxTree| {
        for n in &tree.nodes {
            if !matches!(
                n.name(),
                "interintra_mode"
                    | "interp_filter"
                    | "compound_mode"
                    | "compound_type"
                    | "mask_type"
            ) {
                continue;
            }
            assert_eq!(n.coding, BitCoding::Arithmetic);
            assert_eq!(n.status, NodeStatus::Ok);
            assert_eq!(tree.node_at_bit(n.span.start), BitHit::Node(n.id));
            observed.push((
                n.name(),
                n.value.clone(),
                n.value_info().unwrap().label,
                n.span.start.to_wire_bits()..n.span.end.to_wire_bits(),
            ));
        }
    };
    let fade = replay_observing(
        &[
            0x12, 0, 0x0a, 0x0a, 0, 0, 0, 1, 0x9f, 0xf9, 0xf5, 0xf0, 0, 0x80, 0x32, 0x10, 0x14, 0,
            0x23, 0, 0, 0, 0xa0, 0x11, 0x7e, 6, 0x8e, 0x58, 0x54, 0x92, 0x3a, 0x20, 0x12, 0, 0x32,
            0x1f, 0x29, 4, 0x70, 0x20, 0, 0, 1, 0xb1, 0xe0, 0, 0x20, 0, 8, 0x80, 0, 0xc9, 0x7b,
            0x42, 0xda, 0xb5, 0xf9, 0x83, 0x5a, 0xdb, 0x78, 0xb5, 0x4b, 0x8e, 0x82, 0xa6, 0x94,
            0x32, 0x11, 0x29, 2, 0x70, 0x40, 0, 0x10, 0x11, 0xb4, 0, 0, 0x20, 0, 9, 0xc0, 0, 0x79,
            0x60, 0x32, 0x10, 0x29, 1, 0x40, 0x80, 0, 0x20, 0x51, 0xb5, 0, 0, 0x20, 0, 9, 0xc0, 0,
            0x7c, 0x32, 0x11, 0x32, 1, 0xe2, 0, 0, 0x68, 0xa3, 0x6c, 0, 0, 0x40, 0, 0x13, 0x80, 0,
            0x79, 0x60,
        ],
        &mut check,
    );
    let edge = replay_observing(
        &[
            0x12, 0, 0x0a, 0x0a, 0, 0, 0, 2, 0x27, 0xfe, 0x7d, 0x7c, 0, 0x20, 0x32, 0x1c, 0x14, 0,
            0x22, 0x20, 0, 0, 0xa0, 0xb4, 0xcb, 0x51, 0xb4, 0x8f, 0x30, 0xb3, 0xca, 0xe1, 0x7b, 1,
            0x28, 0x75, 0x5f, 0x83, 0x40, 0x76, 0x68, 0xee, 0x14, 0x80, 0x12, 0, 0x32, 0x12, 0x29,
            3, 0xf0, 0x20, 0, 0, 0x1e, 0xb1, 0, 0, 2, 0x20, 0, 0xb4, 0x3c, 0x97, 0x75, 0x3a, 0x32,
            0x11, 0x29, 1, 0xf0, 0x40, 0, 0x10, 0x13, 0xae, 0x20, 0, 0, 0x94, 0, 0xb4, 0xac, 0xf2,
            0x10, 0x32, 0x0f, 0x32, 1, 0xe1, 0, 0, 0x40, 0xa3, 0x60, 0, 0, 1, 0x10, 0, 0x8e, 0x68,
        ],
        &mut check,
    );
    assert_eq!(
        observed,
        [
            ("interintra_mode", UInt(0), "II_DC_PRED", 153..157),
            ("interp_filter", UInt(2), "EIGHTTAP_SHARP", 143..151),
            ("interp_filter", UInt(1), "EIGHTTAP_SMOOTH", 155..158),
            ("compound_mode", UInt(0), "NEAREST_NEARESTMV", 135..137),
            ("compound_type", Bool(true), "COMPOUND_DIFFWTD", 139..140),
            ("mask_type", Bool(false), "UNIFORM_45", 140..141),
        ]
    );
    for (pictures, expected) in [
        (
            fade,
            [0x0d8bdf56b406010a, 0xf906f6dd67750825, 0xf906f6dd67750825],
        ),
        (
            edge,
            [0x78bea1255a857765, 0x8e998f63c54bb725, 0x8e998f63c54bb725],
        ),
    ] {
        let mut visible = pictures.iter().filter_map(|p| p.display.as_deref());
        assert_eq!(visible.clone().count(), 2);
        check_planes(visible.nth(1).unwrap(), expected);
    }
}

#[test]
fn twelve_bit_chroma_survives_hidden_refresh_and_redisplay() {
    // Three 16x16 pictures from rav1e -s 8 --quantizer 112. The encoder
    // stores a hidden picture in slot 4 and displays it last.
    for (data, subsampling_x, values) in [
        (
            &[
                0x12, 0, 0x0a, 0x0a, 0x40, 0, 0, 0xf8, 0xcf, 0xfc, 0x42, 0x14, 0x62, 0xa0, 0x32,
                0x24, 0x10, 0, 0x93, 0x19, 0x99, 0x8b, 0xfe, 0xf5, 0x60, 0, 0x10, 0, 8, 0, 0, 0, 0,
                0, 0, 0, 0x61, 0x86, 0x18, 0x10, 0x1c, 0xe8, 0x15, 0xaf, 0x58, 0xa6, 0xd6, 7, 0xf8,
                0xc8, 0x5e, 0x80, 0x12, 0, 0x32, 0x15, 0x28, 9, 8, 0, 0x80, 2, 0, 0xef, 0x1b, 0x90,
                0x82, 0xf9, 0xed, 0x61, 4, 0x10, 0x40, 0x18, 0, 0x7a, 0xe8, 0x32, 0x15, 0x30, 0x0a,
                0x20, 1, 0x40, 0x10, 2, 0x2a, 0x43, 0x1d, 0xfd, 0xf1, 0xd4, 0xc2, 0x8a, 0x28, 0xa0,
                0x28, 0, 0x7a, 0xe8, 0x12, 0, 0x1a, 1, 0xc8,
            ]
            .as_slice(),
            true,
            [1294, 1437, 3841],
        ),
        (
            &[
                0x12, 0, 0x0a, 0x0a, 0x40, 0, 0, 0xf8, 0xcf, 0xfc, 0x42, 0x14, 0x61, 0x40, 0x32,
                0x23, 0x10, 2, 0x93, 0x19, 0xa4, 0x99, 0x8c, 0x30, 0, 8, 0, 4, 0, 0, 0, 0, 0, 0, 0,
                0x30, 0xc3, 0x0c, 8, 0x1c, 0xe8, 0x15, 0xaf, 0x58, 0x66, 0x13, 0x21, 0x54, 0xce,
                0x61, 0x70, 0x12, 0, 0x32, 0x15, 0x28, 9, 8, 0, 0x80, 2, 2, 0xef, 0x1b, 0xa0, 0x90,
                0x89, 0xfc, 0x61, 4, 0x10, 0x40, 0x18, 0, 0x7a, 0xe8, 0x32, 0x15, 0x30, 0x0a, 0x20,
                1, 0x40, 0x10, 6, 0x2a, 0x43, 0x43, 0x1b, 0x15, 0xf4, 0xc2, 0x8a, 0x28, 0xa0, 0x28,
                0, 0x7a, 0xe8, 0x12, 0, 0x1a, 1, 0xc8,
            ]
            .as_slice(),
            false,
            [1294, 1440, 3838],
        ),
    ] {
        let pictures = replay(data);
        assert_eq!(pictures.len(), 4);
        let hidden = &pictures[1];
        assert!(hidden.display.is_none());
        assert_eq!(hidden.refresh, 1 << 4);
        let shown = &pictures[3];
        assert_eq!(shown.redisplay, Some(4));
        assert!(Arc::ptr_eq(
            &hidden.reference,
            shown.display.as_ref().unwrap()
        ));
        for unit in &pictures {
            assert_eq!(unit.reference.bit_depth, 12);
            assert_eq!(
                (unit.color.subsampling_x, unit.color.subsampling_y),
                (subsampling_x, false)
            );
            let uv = &unit.reference.planes[1];
            assert_eq!(
                (uv.width, uv.height),
                (16 >> usize::from(subsampling_x), 16)
            );
            uniform(&unit.reference, values);
        }
    }
}

#[test]
fn professional_420_and_high_identity_preserve_depth_and_plane_order() {
    // aomenc --profile=2 --bit-depth=12 and aomenc --profile=1 with
    // CICP 1/13/0 respectively. Identity implies full-range G, B, R.
    let yuv = replay(&[
        0x12, 0, 0x0a, 0x0a, 0x40, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0xc6, 0x10, 0x32, 0x16, 0x10,
        0, 0x91, 0, 0, 2, 0, 0, 0, 0, 0x57, 0xb6, 0xd8, 0x6b, 0x98, 0xe3, 0xbf, 0x91, 0xe7, 0xed,
        0xee, 0x80,
    ]);
    let frame = &yuv[0].reference;
    assert_eq!(frame.bit_depth, 12);
    assert_eq!((frame.planes[1].width, frame.planes[1].height), (8, 8));
    uniform(frame, [1301, 1447, 3830]);

    let rgb = replay(&[
        0x12, 0, 0x0a, 0x0c, 0x20, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0x40, 0x43, 0x40, 8, 0x32,
        0x16, 0x10, 0, 0x8c, 0, 0, 2, 0, 0, 0, 0, 0x57, 0xb6, 0xd8, 0xb5, 0xec, 0x3c, 0x52, 0x0b,
        0x35, 0x80, 0x21, 0xb0,
    ]);
    let color = rgb[0].color;
    assert!(color.color_range && !color.subsampling_x && !color.subsampling_y);
    assert_eq!(color.matrix_coefficients, CicpMatrixCoefficients::Identity);
    uniform(&rgb[0].reference, [81, 90, 240]);
}

#[test]
fn split_422_tile_groups_commit_one_picture_and_keep_their_sample_coordinates() {
    // aomenc --sb-size=64 --tile-columns=1 --num-tile-groups=2.
    let pictures = replay(&[
        0x12, 0, 0x0a, 0x0a, 0x40, 0, 0, 3, 0x2f, 0xff, 0xcd, 0xaf, 0x98, 0x10, 0x1a, 0x0a, 0x10,
        0, 0xd8, 0xc0, 0, 0, 0x20, 0, 0, 8, 0x22, 0x0e, 0x80, 0, 0xeb, 0xc9, 0x56, 0x2b, 0x65,
        0xcd, 0x0a, 0x42, 0xe1, 0xb8, 0x59, 0x9e, 0x22, 0x0e, 0xe0, 0, 0xeb, 0xc9, 0x56, 0x2b,
        0x65, 0xcd, 0x0a, 0x42, 0xe1, 0xb8, 0x59, 0x9e, 0x12, 0, 0x1a, 0x10, 0x30, 3, 0xc0, 0x80,
        0, 0, 0x46, 0xdb, 0x80, 0, 0, 0x24, 0, 0, 8, 4, 0x22, 3, 0x80, 0x99, 0x10, 0x22, 3, 0xe0,
        0x99, 0x10, 0x12, 0, 0x1a, 0x10, 0x30, 5, 0xc1, 4, 0, 0, 0x46, 0xdb, 0x80, 0, 0, 0x24, 0,
        0, 8, 4, 0x22, 3, 0x80, 0x9c, 0xf0, 0x22, 3, 0xe0, 0x9c, 0xf0,
    ]);
    assert_eq!(pictures.len(), 3);
    for picture in pictures {
        uniform(&picture.reference, [81, 90, 240]);
        let inspect = picture.inspection.unwrap();
        assert_eq!(inspect.tiles.len(), 2);
        for plane in 1..3 {
            for (x, group) in [(31, 0), (32, 1)] {
                let (_, b, tx) = inspect.at(plane, x, 63).unwrap();
                assert_eq!(b.group, group);
                assert_eq!((tx.width, tx.height), (32, 32));
                assert!(inspect.prediction(plane, x, 63).is_ok());
            }
        }
    }
}

#[test]
fn subsampled_cfl_cdef_superres_and_restoration_use_distinct_axes() {
    // aomenc 10-bit waves at 160x144, --superres-mode=1 and denominator
    // 10 for all frames. Key CDEF strengths set to Y(7,2), UV(9,1)
    // before the independent decode to exercise directional remapping.
    let pictures = replay(include_bytes!("../../../tests/data/422-filters-10.obu"));
    let expected = [
        [0xec54e4fbe1287bed, 0x6764cb09cc6fd49e, 0xe0c68df81ead88a7],
        [0x6d456275b4de3db4, 0xfaf4b4a57403d968, 0x9d4cf29b28361f9b],
        [0x9b542e97f2613271, 0xe39639b4a58d3ece, 0x3cec28f191941cd],
        [0x83a27615b3460ff1, 0xcdc2b911cf134e8a, 0xc70dd36dee630033],
    ];
    assert_eq!(pictures.len(), expected.len());
    for (unit, hashes) in pictures.iter().zip(expected) {
        check_planes(unit.display.as_ref().unwrap(), hashes);
    }
    let key = &pictures[0];
    let inspect = key.inspection.as_ref().unwrap();
    let samples = inspect.samples.as_ref().unwrap();
    assert!(samples.stages.deblocked.is_some());
    assert!(samples.stages.enhanced.is_some());
    let uv = &samples.before.planes[1];
    assert_eq!((uv.width, uv.height), (64, 144));
    let output = &key.reference.planes[1];
    assert_eq!((output.width, output.height), (80, 144));
    assert_eq!(inspect.cdef_index(1, 16, 128), Some(0));
    let inputs = inspect.prediction(1, 16, 128).unwrap();
    let luma = inputs
        .iter()
        .find(|src| matches!(src.detail, PredictionDetail::Luma { .. }))
        .unwrap();
    let center = luma
        .reads
        .iter()
        .filter(|r| r.tap == Tap::Center)
        .map(|r| r.at.unwrap())
        .collect::<Vec<_>>();
    assert_eq!(center, [(32, 128), (33, 128)]);
    let reads = Upscale::new(&key.header, 1)
        .reads(samples, 1, 79, 143)
        .unwrap();
    assert!(
        reads
            .iter()
            .all(|read| read.at.is_some_and(|(x, y)| x < 64 && y == 143))
    );
    let unit = inspect.restoration_at(&key.header, 1, 79, 143).unwrap();
    assert_eq!(key.header.restoration.unit_size[1], 128);
    assert_eq!((unit.plane, unit.row), (1, 0));
    assert!(inspect.restoration_at(&key.header, 1, 80, 143).is_none());
}

#[test]
fn overlap_grain_affects_only_the_display_on_native_chroma_grids() {
    // Constant 68x50 inputs, aomenc --film-grain-test=11, CQ 28.
    // The reference hashes use the same independent decoder with -filmgrain 0.
    for (data, reference, hashes) in [
        (
            include_bytes!("../../../tests/data/422-grain-8.obu").as_slice(),
            [0xf7cf5b665ddcc8ad, 0x48ddbb0f80ca9885, 0xe37d6051d441f235],
            [
                [0x98b7ec718f8f4466, 0xafe25e8ce7ffbfa, 0x25aeb4c421a45c4b],
                [0x8e03ac873bf260ee, 0xc438bde062d6b3f6, 0xaa2394c1574c99e7],
            ],
        ),
        (
            include_bytes!("../../../tests/data/444-grain-10.obu").as_slice(),
            [0xdee71a6b6a253ce5, 0x66af74c07bc66145, 0xaf1d018f2a616272],
            [
                [0xc4d03bba44f93e02, 0x4c42c5a2b5e37ff5, 0x5b53ee3c4e4c0ed],
                [0x95a51e9fc18d1a25, 0x24ce0cd1203e2fd, 0x35e6c216d3db43eb],
            ],
        ),
    ] {
        let pictures = replay(data);
        assert_eq!(pictures.len(), hashes.len());
        for (picture, expected) in pictures.iter().zip(hashes) {
            assert!(picture.header.grain.as_ref().unwrap().overlap_flag);
            let display = picture.display.as_ref().unwrap();
            assert!(!Arc::ptr_eq(&picture.reference, display));
            check_planes(&picture.reference, reference);
            check_planes(display, expected);
        }
    }
}

#[test]
fn unsupported_profile_layouts_fail_before_allocating_planes() {
    let mut seq = Av1SequenceHeader::parse_payload(SEQ).unwrap();
    for (profile, depth, mono, sx, sy) in [
        (Av1Profile::Main, 12, false, true, true),
        (Av1Profile::Main, 8, false, false, false),
        (Av1Profile::High, 8, true, true, true),
        (Av1Profile::High, 10, false, true, false),
        (Av1Profile::Professional, 8, false, false, false),
        (Av1Profile::Professional, 10, false, true, true),
        (Av1Profile::Professional, 12, false, false, true),
    ] {
        seq.seq_profile = profile;
        seq.color_config.bit_depth = Av1BitDepth::try_from_u8(depth).unwrap();
        seq.color_config.mono_chrome = mono;
        seq.color_config.subsampling_x = sx;
        seq.color_config.subsampling_y = sy;
        assert!(matches!(
            Decoder::new(seq.clone()),
            Err(DecodeError::Unsupported)
        ));
        assert!(matches!(
            seq.to_obu(),
            Err(Av1CodecError::InvalidSequenceHeader { .. })
        ));
    }
}
