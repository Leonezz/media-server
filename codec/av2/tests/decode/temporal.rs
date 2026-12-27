use super::*;
use codec_av2::{decode::check_unit, seq::Av2Profile};
use wire_codec::WireEncode;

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
        assert_eq!(
            pixel_hash(&pictures),
            "690eb0e77a4fa7811711cec21bac9980a44bec70eb4724a131598876d8055ba0"
        );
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
fn global_motion_predictor_is_checked_and_unverified_models_are_refused() {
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

    // Valid rotzoom model on reference 0. The syntax parser records
    // coded subexponential symbols but cannot verify its final matrix.
    ivf[533] = 0x15;
    ivf.splice(544..546, [0x8f, 0x88, 0x00, 0x00]);
    ivf[287..291].copy_from_slice(&256u32.to_le_bytes());
    let units = assemble(&ivf, &[(44, 287), (299, 555)]);
    let mut decoder = Decoder::default();
    for unit in &units[..2] {
        decoder.decode_frame(unit, 0).unwrap();
    }
    assert!(matches!(
        check_unit(&units[2]),
        Err(DecodeError::Unsupported(
            "non-identity temporal global motion"
        ))
    ));
    assert!(matches!(
        decoder.decode_frame(&units[2], 0),
        Err(DecodeError::Unsupported(
            "non-identity temporal global motion"
        ))
    ));
    assert!(matches!(
        decoder.decode_frame(&units[1], 0),
        Err(DecodeError::MissingReference)
    ));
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
