use super::*;
use codec_av2::{decode::check_unit, obu::Av2ObuType};

// AVM 1.0.0, three 64x64 I420 frames, Y = 42 + (2*x + y) % 160,
// U = V = 128, qp=128, cpu-used=8, lag-in-frames=0, sframe-dist=1,
// sframe-mode=1. Both switch frames refresh slot 0. The RAS variant
// retains the long-term key in slot 0 and refreshes slots 1..7 instead.
// The GM variants add a rotzoom model while retaining the same tile bytes.
fn switch_units(kind: Av2ObuType, motion: bool) -> Vec<Av2TemporalUnit> {
    const TD: &[u8] = &[0x01, 0x08];
    const TILE: &[u8] = &[
        0xf0, 0x73, 0x02, 0x8b, 0x88, 0x0a, 0xc0, 0xa4, 0xdb, 0xe8, 0xc7, 0xdc, 0x87, 0xfc, 0xc0,
        0xab, 0xfd, 0x4b, 0x79, 0x70, 0x5a, 0x0b, 0xcd, 0x77, 0xf6, 0xde, 0xce, 0x8c, 0x95, 0x32,
        0xb8, 0x6c, 0x22, 0x1b, 0x17, 0x57, 0x5a, 0x17, 0x97, 0x57, 0xd0, 0xff, 0x70, 0xd0, 0x06,
        0x53, 0x90, 0xda, 0x81, 0x07, 0x43, 0x79, 0x2d, 0x56, 0xab, 0x67, 0x82, 0x98, 0xdc, 0xdd,
        0x06, 0xde, 0xab, 0x17, 0x2f, 0x08, 0xf8, 0xa5, 0x4e, 0xed, 0x0a, 0x51, 0xd2, 0x03, 0x88,
        0x44,
    ];
    let mut seq = [
        0x17, 0x04, 0x80, 0x0a, 0x00, 0x15, 0x7f, 0xfc, 0x1e, 0x60, 0x00, 0x00, 0x0e, 0x6e, 0xe6,
        0xa0, 0x9a, 0xbf, 0x1b, 0xbf, 0x52, 0x6e, 0x65, 0x69,
    ];
    let (key, first, second): (&[u8], &[u8], &[u8]) = match kind {
        Av2ObuType::Switch => (
            &[
                0x57, 0x10, 0xf0, 0x07, 0x24, 0x01, 0x43, 0x89, 0x8d, 0x10, 0xa6, 0x00,
            ],
            &[0xe8, 0x1f, 0xf2, 0x3f, 0xfc, 0x84, 0x00, 0xf0, 0x06],
            &[0xe8, 0x2f, 0xf2, 0x3f, 0xfc, 0x84, 0x00, 0xf0, 0x06],
        ),
        Av2ObuType::RasFrame => {
            seq[15] = 0xa3; // long_term_frame_id_bits = 3
            seq[19] = 0x9f; // no short refresh
            (
                &[
                    0x58, 0x10, 0xe6, 0x00, 0xe4, 0x80, 0x28, 0x71, 0x31, 0xa2, 0x14, 0xc0, 0x00,
                ],
                &[0xe2, 0x20, 0x48, 0xff, 0xf2, 0x10, 0x03, 0xc0],
                &[0xe2, 0x20, 0x88, 0xff, 0xf2, 0x10, 0x03, 0xc0],
            )
        }
        _ => unreachable!(),
    };
    if motion {
        seq[19] |= 0x40; // enable_global_motion
    }
    let mut raw = [TD, &seq, key, TILE].concat();
    for prefix in [first, second] {
        raw.extend_from_slice(TD);
        if kind == Av2ObuType::RasFrame {
            raw.extend_from_slice(&seq); // HLS available at each random access point
        }
        let (header, tail): ([u8; 2], &[u8]) = match (kind, motion) {
            (Av2ObuType::Switch, false) => ([0x0c, 0x28], &[0x00, 0x81]),
            (Av2ObuType::Switch, true) => ([0x0e, 0x28], &[0x72, 0x06, 0x00, 0x81]),
            (Av2ObuType::RasFrame, false) => ([0x0b, 0x54], &[0x18, 0x81]),
            (Av2ObuType::RasFrame, true) => ([0x0e, 0x54], &[0x19, 0xc8, 0x18, 0x00, 0x81]),
            _ => unreachable!(),
        };
        raw.extend_from_slice(&header);
        raw.extend_from_slice(prefix);
        raw.extend_from_slice(tail);
    }
    assemble(&raw, &[(0, raw.len())])
}

#[test]
fn switch_pictures_cannot_silently_return_different_samples() {
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        for motion in [false, true] {
            let units = switch_units(kind, motion);
            assert_eq!(units.len(), 3);
            let mut decoder = Decoder::default();
            let key = decoder.decode_frame(&units[0], 0).unwrap().unwrap();
            assert_eq!(key.size(), (64, 64));
            for unit in &units[1..] {
                let frame = &unit.frames()[0];
                assert_eq!(frame.header().obu_type, kind);
                assert_eq!(frame.info().restricted_prediction_switch, Some(false));
                assert_eq!(frame.info().reference_slots(), Some(&[0][..]));
                assert_eq!(frame.info().global_motion.is_some(), motion);
                assert!(matches!(
                    check_unit(unit),
                    Err(DecodeError::Unsupported(
                        "switch and random access switch frames"
                    ))
                ));
            }
            assert!(matches!(
                decoder.decode_frame(&units[1], 0),
                Err(DecodeError::Unsupported(
                    "switch and random access switch frames"
                ))
            ));
            assert!(matches!(
                decoder.decode_frame(&units[2], 0),
                Err(DecodeError::MissingReference)
            ));
        }
    }
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn switch_and_ras_predictions_match_the_reference_digests() {
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        for motion in [false, true] {
            let units = switch_units(kind, motion);
            let reference = grain::avm_output(&units, OutputMode::Reconstruction);
            assert_eq!(reference.len(), 3 * 64 * 64 * 3 / 2);
            let expected = match (kind, motion) {
                (_, false) => "466420f0685eba2db7a62340d72163317c339bf968a18c9d6739e42f543c513d",
                (Av2ObuType::Switch, true) => {
                    "9089e5635c784638c0b096b653afa9802b94109ba2769ed894eac2dec87e7eaa"
                }
                (Av2ObuType::RasFrame, true) => {
                    "fdca078fafbca4c436f553714769913c549f86547beeaff44ca9b7bf1f189eda"
                }
                _ => unreachable!(),
            };
            assert_eq!(format!("{:x}", Sha256::digest(reference)), expected);
        }
    }
}
