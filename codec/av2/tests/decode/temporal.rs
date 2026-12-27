use super::*;
use codec_av2::{
    decode::check_unit,
    frame::{Av2FrameContext, Av2FrameInfo, Av2ReferenceState},
    seq::Av2Profile,
};
use wire_codec::{BitHit, BitPos, SyntaxValue, WireEncode, WireInspectWith};

// Both sequences advertise T0 and T1. The second spells out both T1
// dependencies. Frame and sequence bytes below are source syntax,
// independently decoded by AVM 1.0.0 with the same three visible images.
const DEFAULT: [u8; 23] = [
    0x16, 0x04, 0x80, 0x0a, 0x04, 0x19, 0xbf, 0xdf, 0x54, 0x20, 0xf1, 0x77, 0x34, 0x98, 0xc5, 0x95,
    0x8b, 0xf7, 0xa6, 0xe6, 0x8a, 0xd0, 0x80,
];
const EXPLICIT: [u8; 23] = [
    0x16, 0x04, 0x80, 0x0a, 0x04, 0x19, 0xbf, 0xdf, 0x55, 0xc8, 0x3c, 0x5d, 0xcd, 0x26, 0x31, 0x65,
    0x62, 0xfd, 0xe9, 0xb9, 0xa2, 0xb4, 0x20,
];

fn stream(seq: [u8; 23], future: u8, current: u8) -> Vec<u8> {
    let mut ivf = IVF.to_vec();
    ivf.splice(46..68, seq);
    ivf[32..36].copy_from_slice(&243u32.to_le_bytes());
    ivf[303] |= future;
    ivf[534] |= current;
    ivf
}

fn verify(units: &[Av2TemporalUnit]) {
    verify_hash(
        units,
        "690eb0e77a4fa7811711cec21bac9980a44bec70eb4724a131598876d8055ba0",
    );
}

fn verify_hash(units: &[Av2TemporalUnit], expected: &str) {
    assert_eq!(units.len(), 3);
    for unit in units {
        check_unit(unit).unwrap();
    }
    for mode in [OutputMode::Reconstruction, OutputMode::Display] {
        let mut pictures = decode_mode(units, mode);
        assert_eq!(
            pictures.iter().map(Picture::order_hint).collect::<Vec<_>>(),
            [Some(0), Some(2), Some(1)]
        );
        pictures.sort_by_key(Picture::order_hint);
        assert_eq!(pixel_hash(&pictures), expected);
    }
}

#[test]
fn both_dependency_forms_preserve_source_layers_ranked_slots_and_pixels() {
    for seq in [DEFAULT, EXPLICIT] {
        for (future, current) in [(0, 0), (0, 1), (1, 1)] {
            let ivf = stream(seq, future, current);
            let units = assemble(&ivf, &[(44, 287), (299, 552)]);
            verify(&units);
            for (unit, (layer, slots)) in
                units
                    .iter()
                    .zip([(0, &[][..]), (future, &[0][..]), (current, &[0, 1][..])])
            {
                let f = &unit.frames()[0];
                assert_eq!(f.header().tlayer_id(), layer);
                assert_eq!(f.info().reference_slots(), Some(slots));
                assert_eq!(f.config().sequence().encode_to_vec().unwrap(), seq);
                assert!(
                    f.info()
                        .parameters
                        .as_ref()
                        .unwrap()
                        .ref_frame_idx
                        .is_none()
                );
            }
            assert_eq!(units[2].frames()[0].info().primary_reference(), Some(1));
        }
    }
}

#[test]
fn sequence_without_an_explicit_map_flag_preserves_signaled_primary() {
    let mut ivf = stream(DEFAULT, 1, 1);
    ivf[59] = 0x18; // explicit_ref_frame_map = 0
    ivf[304..313].copy_from_slice(&[0xf4, 0x08, 0x98, 0xcf, 0x00, 0x51, 0x0a, 0x01, 0xc0]);
    ivf[535..545].copy_from_slice(&[0xf8, 0x0c, 0x73, 0x8c, 0xf0, 0x3c, 0x14, 0x41, 0x00, 0x60]);
    let units = assemble(&ivf, &[(44, 287), (299, 552)]);
    let p = units[2].frames()[0].info().parameters.as_ref().unwrap();
    assert_eq!(p.frame_explicit_ref_frame_map, None);
    assert_eq!(p.primary_ref_frame, Some(1));
    verify(&units);
}

#[test]
fn disabled_reference_mvs_and_inherited_dimensions_survive_reranking() {
    let mut ivf = stream(DEFAULT, 1, 1);
    ivf[306] = 0x90; // use_ref_frame_mvs = 0
    let units = assemble(&ivf, &[(44, 287), (299, 552)]);
    assert!(
        !units[1].frames()[0]
            .info()
            .prediction
            .unwrap()
            .use_ref_frame_mvs
    );
    verify(&units);
    // Resolve the size from slot 0 on the first inter frame and from
    // the second pre-size candidate on the next frame.
    ivf[304..313].copy_from_slice(&[0xf6, 0x08, 0x96, 0x33, 0xc0, 0x14, 0x42, 0x80, 0x70]);
    ivf[535..545].copy_from_slice(&[0xfc, 0x09, 0x87, 0x8c, 0xf0, 0x3c, 0x14, 0x41, 0x00, 0x60]);
    let units = assemble(&ivf, &[(44, 287), (299, 552)]);
    assert_eq!(
        units[2].frames()[0]
            .info()
            .parameters
            .as_ref()
            .unwrap()
            .found_ref,
        [false, true]
    );
    verify(&units);
}

#[test]
fn non_default_dependencies_and_explicit_frame_maps_keep_source_order() {
    // T3 may only reference T2 and T0. Four temporal layers require
    // nine dependency bits, shifting the entire remaining sequence.
    let mut ivf = stream(DEFAULT, 2, 3);
    ivf.splice(
        46..69,
        [
            0x17, 0x04, 0x80, 0x0a, 0x0c, 0x19, 0xbf, 0xdf, 0x55, 0xfa, 0x90, 0x78, 0xbb, 0x9a,
            0x4c, 0x62, 0xca, 0xc5, 0xfb, 0xd3, 0x73, 0x45, 0x68, 0x40,
        ],
    );
    ivf[32..36].copy_from_slice(&244u32.to_le_bytes());
    let units = assemble(&ivf, &[(44, 288), (300, 553)]);
    assert_eq!(
        units[2].frames()[0].config().syntax().tlayer_dependency_map,
        [vec![1, 3, 7, 5]]
    );
    verify(&units);

    // Both frame headers already carry the ordered slot lists.
    let mut ivf = stream(EXPLICIT, 1, 1);
    ivf.splice(
        533..545,
        [
            0x13, 0x1d, 0xf8, 0x09, 0x94, 0x0f, 0x19, 0xe0, 0x78, 0x28, 0x82, 0x00, 0xc0,
        ],
    );
    ivf.splice(
        301..313,
        [
            0xe5, 0x01, 0x1d, 0xf4, 0x08, 0x99, 0x11, 0x9e, 0x00, 0xa2, 0x14, 0x03, 0x80,
        ],
    );
    ivf[287..291].copy_from_slice(&255u32.to_le_bytes());
    let units = assemble(&ivf, &[(44, 287), (299, 554)]);
    assert_eq!(
        units[2].frames()[0]
            .info()
            .parameters
            .as_ref()
            .unwrap()
            .ref_frame_idx
            .as_deref(),
        Some(&[0, 1][..])
    );
    verify(&units);
}

#[test]
fn global_motion_predictor_and_independent_rotzoom_model_are_checked() {
    let mut seq = DEFAULT;
    seq[16] = 0x8f; // enable_global_motion
    let mut ivf = stream(seq, 1, 1);
    // our_ref = 1, inferred their_ref = 0, both models identity.
    ivf[533] = 0x13;
    ivf.splice(544..545, [0x8c, 0x00]);
    ivf[287..291].copy_from_slice(&254u32.to_le_bytes());
    let units = assemble(&ivf, &[(44, 287), (299, 553)]);
    let g = units[2].frames()[0].info().global_motion.as_ref().unwrap();
    assert_eq!((g.our_ref, g.their_ref), (1, Some(0)));
    assert!(g.models.iter().all(Option::is_none));
    verify(&units);

    // A rotzoom model on reference 0, using the default base warp.
    ivf[533] = 0x15;
    ivf.splice(544..546, [0x8f, 0x88, 0x00, 0x00]);
    ivf[287..291].copy_from_slice(&256u32.to_le_bytes());
    let units = assemble(&ivf, &[(44, 287), (299, 555)]);
    let g = units[2].frames()[0].info().global_motion.as_ref().unwrap();
    assert_eq!((g.our_ref, g.their_ref), (2, None));
    assert!(g.models[0].as_ref().unwrap().is_rot_zoom);
    verify(&units);
}

#[test]
fn scaled_rotzoom_and_affine_models_change_pixels_in_both_directions() {
    // AVM 1.0.0, 8-bit I420. The T1 producer with hint 2 predicts from
    // the key. Its saved model becomes the predictor at distances +1
    // and -1 for hint 1. Only headers differ from the SVT sample.
    for (future, current, hash) in [
        (
            &[
                0xe7, 0x01, 0x1d, 0xf4, 0x08, 0x94, 0x67, 0x80, 0x28, 0x85, 0x00, 0xe7, 0xa1, 0xb2,
                0x80,
            ][..],
            [
                0x18, 0x1d, 0xf8, 0x09, 0x8e, 0x33, 0xc0, 0xf0, 0x51, 0x04, 0x01, 0x8d, 0x80, 0x00,
                0x40, 0x00, 0x00, 0x00,
            ],
            "9ef3b4ed2af955077d2014e9ae12b0e4323a04658f7a8065a491f0847ed2d0ae",
        ),
        (
            &[
                0xe8, 0x01, 0x1d, 0xf4, 0x08, 0x94, 0x67, 0x80, 0x28, 0x85, 0x00, 0xe7, 0x2b, 0x1a,
                0x10, 0x80,
            ][..],
            [
                0x18, 0x1d, 0xf8, 0x09, 0x8e, 0x33, 0xc0, 0xf0, 0x51, 0x04, 0x01, 0x8d, 0x21, 0x89,
                0x11, 0xe0, 0x00, 0x00,
            ],
            "cd655ef29b300a8da259f00fca9f430a336ed83105eed371a937e54b929f4dd5",
        ),
    ] {
        let mut seq = DEFAULT;
        seq[16] = 0x8f;
        let mut ivf = stream(seq, 1, 1);
        ivf.splice(533..545, current);
        ivf.splice(301..313, future.iter().copied());
        let size = u32::try_from(ivf.len() - 299).unwrap();
        ivf[287..291].copy_from_slice(&size.to_le_bytes());
        let units = assemble(&ivf, &[(44, 287), (299, ivf.len())]);
        let g = units[2].frames()[0].info().global_motion.as_ref().unwrap();
        assert_eq!((g.our_ref, g.their_ref), (1, Some(0)));
        assert_ne!(
            g.models[0].as_ref().unwrap().is_rot_zoom,
            g.models[1].as_ref().unwrap().is_rot_zoom
        );
        verify_hash(&units, hash);
    }
}

fn verify_motion_coordinates(units: &[Av2TemporalUnit]) {
    use SyntaxValue::{Bool, UInt};

    let mut refs = Av2ReferenceState::default();
    refs.observe(&units[0].frames()[0], true);
    for (unit, index, header, leaves) in [
        (
            &units[0],
            1,
            73,
            &[
                ("use_global_motion", 52, 53, Bool(true)),
                ("global_motion.our_ref", 53, 54, UInt(1)),
                ("apply_grain", 54, 55, Bool(true)),
                ("fgm_id", 55, 58, UInt(5)),
                ("grain_seed", 58, 74, UInt(0x1234)),
            ][..],
        ),
        (
            &units[1],
            0,
            75,
            &[
                ("use_global_motion", 55, 56, Bool(true)),
                ("global_motion.our_ref", 56, 57, UInt(0)),
                ("global_motion.reference[0].is_global", 57, 58, Bool(true)),
                ("apply_grain", 75, 76, Bool(false)),
            ][..],
        ),
    ] {
        let frame = &unit.frames()[index];
        let payload = unit.obus()[frame.obu_range().start].obu.payload();
        let report = Av2FrameInfo::inspect_bytes_with(
            payload.clone(),
            Av2FrameContext {
                header: frame.header(),
                sequence: frame.config().sequence(),
                multi_frame: frame.config().multi_frame(),
                references: Some(&refs),
                first_picture_in_tu: index == 0,
            },
        );
        let parsed = report.parsed.unwrap();
        assert_eq!(&parsed, frame.info());
        assert_eq!(parsed.header_bits(), Some(header));
        assert_eq!(parsed.tile_groups[0].tiles[0].data, 10..12);
        assert!(!report.tree.output_budget_exhausted);
        assert!(report.tree.diagnostics.is_empty());
        if index == 1 {
            assert!(
                report
                    .tree
                    .find_by_path("frame_header_info.global_motion.reference[0].is_global")
                    .is_none()
            );
        }
        for (path, lo, hi, value) in leaves {
            let field = report
                .tree
                .find_by_path(&format!("frame_header_info.{path}"))
                .unwrap_or_else(|| panic!("missing source field {path}"));
            assert_eq!(field.value, *value);
            assert_eq!(field.span.start, BitPos::from_total_bits(0, *lo));
            assert_eq!(field.span.end, BitPos::from_total_bits(0, *hi));
            for bit in *lo..*hi {
                assert_eq!(
                    report.tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                    BitHit::Node(field.id)
                );
            }
        }
        refs.observe(frame, index == 0);
    }
}

#[test]
fn coincident_reference_and_predictor_preserve_following_grain_controls() {
    verify_coincident_motion(
        &[
            0x18, 0x04, 0x80, 0x0a, 0x04, 0x19, 0xbf, 0xdf, 0x03, 0xcc, 0x00, 0x00, 0x01, 0xdd,
            0xdc, 0xd2, 0x13, 0x57, 0xe7, 0x7f, 0xea, 0x4d, 0xcc, 0xad, 0x28,
        ],
        1,
    );
}

#[test]
fn single_temporal_layer_also_infers_identity_and_the_default_predictor() {
    // With max_tlayer_id = 0 the sequence omits the dependency table
    // flag and neither frame needs a projected reference map. AVM 1.0.0
    // produces identical visible samples in both output modes.
    verify_coincident_motion(
        &[
            0x18, 0x04, 0x80, 0x0a, 0x00, 0x19, 0xbf, 0xdf, 0x07, 0x98, 0x00, 0x00, 0x03, 0xbb,
            0xb9, 0xa4, 0x26, 0xaf, 0xce, 0xff, 0xd4, 0x9b, 0x99, 0x5a, 0x50,
        ],
        0,
    );
}

fn verify_coincident_motion(sequence: &[u8; 25], last_layer: u8) {
    // AVM's hidden key and its overlay both have hint 0. The overlay
    // infers identity without an is_global bit and refreshes slot 1.
    // The next picture uses that zero-distance model as its base for rotzoom.
    let source = include_bytes!("../data/avm-overlay.ivf");
    let header = 0x1c | last_layer;
    let raw = [
        &[0x01, 0x08][..],
        sequence,
        &source[71..333],
        &[
            0x0b, 0x5c, 0x20, 0xcb, 0xa0, 0x14, 0x7f, 0xd0, 1, 2, 1, 0x60,
        ],
        &[
            0x0d, 0x1c, 0xf8, 0x01, 0x29, 0x09, 0, 0, 0x8f, 0x44, 0x8d, 0, 0x81, 0x54,
        ],
        &[
            0x01, 0x08, 0x0d, header, 0xf8, 0x08, 0x93, 0x21, 0x20, 0, 0x11, 0x64, 0x04, 0, 0x81,
            0x54,
        ],
    ]
    .concat();
    let units = assemble(&raw, &[(0, raw.len())]);
    assert_eq!(units.len(), 2);
    verify_motion_coordinates(&units);
    for unit in &units {
        check_unit(unit).unwrap();
    }
    let overlay = units[0].frames()[1].info();
    assert_eq!(overlay.order_hint, Some(0));
    assert_eq!(overlay.global_motion.as_ref().unwrap().models, [None]);
    assert_eq!(
        (overlay.fgm_id, overlay.grain_seed),
        (Some(5), Some(0x1234))
    );
    let frame = &units[1].frames()[0];
    assert_eq!(frame.header().tlayer_id(), last_layer);
    assert_eq!(frame.config().syntax().prefix.max_tlayer_id, last_layer);
    assert_eq!(
        frame.config().sequence().encode_to_vec().unwrap(),
        *sequence
    );
    let next = frame.info();
    let g = next.global_motion.as_ref().unwrap();
    assert_eq!(next.reference_slots(), Some(&[1][..]));
    assert_eq!((g.our_ref, g.their_ref), (0, Some(0)));
    assert!(g.models[0].as_ref().unwrap().is_rot_zoom);
    for (mode, hash) in [
        (
            OutputMode::Reconstruction,
            "c9159df90cae06dd7791518ecfdea8d38a33ae071f78c34870ef270525825ab6",
        ),
        (
            OutputMode::Display,
            "e8eaa5331c3fda3eb765e9cacc1a14d9406acdf3f062b15dfc21c72247343e8d",
        ),
    ] {
        let pictures = decode_mode(&units, mode);
        assert_eq!(pictures.len(), 3);
        assert_eq!(pixel_hash(&pictures[1..]), hash);
    }
}

#[test]
fn compatible_profiles_keep_original_signaling_in_the_assembler() {
    for (byte, profile) in [
        (0x8c, Av2Profile::Main422Ip1),
        (0x90, Av2Profile::Main444Ip1),
        (0xfc, Av2Profile::Configurable),
    ] {
        for temporal in [false, true] {
            let mut ivf = if temporal {
                stream(EXPLICIT, 1, 1)
            } else {
                IVF.to_vec()
            };
            ivf[48] = byte;
            let ranges = if temporal {
                [(44, 287), (299, 552)]
            } else {
                [(44, 286), (298, 551)]
            };
            let units = assemble(&ivf, &ranges);
            verify(&units);
            for unit in units {
                let config = unit.frames()[0].config();
                assert_eq!(config.syntax().prefix.seq_profile_idc, profile);
                assert_eq!(config.sequence().encode_to_vec().unwrap()[2], byte);
            }
        }
    }
    let mut ivf = IVF.to_vec();
    ivf[48] = 0x94; // reserved profile 5
    let units = assemble(&ivf, &[(44, 286), (298, 551)]);
    assert!(matches!(
        check_unit(&units[0]),
        Err(DecodeError::Unsupported("reserved sequence profile"))
    ));
}
