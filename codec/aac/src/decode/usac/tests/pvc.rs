//! USAC PVC. The two ordinary rates share the same two-row prediction
//! step. Quad rate predicts four QMF rows at a time.
use super::*;
use crate::{decode::EnvelopeSource, usac_frame::PvcMode};

const TWO: &[u8] = &[0x1b, 0x08, 0x01, 0x59, 0];
const FRACTIONAL: &[u8] = &[0x1a, 0x08, 0x01, 0x59, 0];
const FOUR: &[u8] = &[0x0c, 0x08, 0x01, 0x89, 0];

// Zero-band core. Mode 2, ID 19, noise split at slot 8. A position of
// 31 starts no new tone. The flags still participate in the next AU.
const LATE: &[u8] = &[
    0x80, 0, 0x04, 0x16, 0, 0, 0x26, 0xa0, 0x21, 0x88, 0x03, 0xfc,
];
const NO_TONES: &[u8] = &[0x80, 0, 0x04, 0x16, 0, 0, 0x26, 0xa0, 0x20];
const START_AT_FIVE: &[u8] = &[
    0x80, 0, 0x04, 0x16, 0, 0, 0x26, 0xa0, 0x21, 0x88, 0x03, 0x94,
];

#[test]
fn signalled_tones_can_outlive_a_deferred_start() {
    for (config, first_at, next_at, expected, without) in [
        (TWO, 1250, 1250, -39, -1),
        (FRACTIONAL, 1250, 1250, -39, -1),
        (FOUR, 1658, 378, -34, -5),
    ] {
        let mut delayed = decoder(config);
        let mut absent = decoder(config);
        let first = decode(&mut delayed, LATE);
        assert_eq!(first, decode(&mut absent, NO_TONES));
        check(
            decode(&mut decoder(config), START_AT_FIVE)[first_at],
            if config == FOUR { -27 } else { -39 },
        );
        check(decode(&mut delayed, LATE)[next_at], expected);
        check(decode(&mut absent, NO_TONES)[next_at], without);
        delayed.reset();
        assert_eq!(decode(&mut delayed, LATE), first);
    }
}

#[test]
fn pvc_ids_and_log_power_survive_only_committed_frames() {
    // Nonzero spectral lines followed by an AU reusing both SBR info and ID.
    const FIRST: &[u8] = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x05, 0x80, 0, 0x09, 0xa8, 0x08, 0x62, 0, 0xc0,
    ];
    const REUSE: &[u8] = &[
        0x14, 0x80, 0x17, 0xd1, 0x71, 0, 0, 0x2a, 0x02, 0x18, 0x80, 0x30,
    ];
    for (config, rate) in [(TWO, 2), (FRACTIONAL, 2), (FOUR, 4)] {
        let mut d = decoder(config);
        let mut plain = decoder(config);
        assert!(matches!(
            d.decode_pcm(Bytes::from_static(REUSE)),
            Err(DecodeError::MissingHistory { .. })
        ));
        let first = d.decode(Bytes::from_static(FIRST)).unwrap();
        assert_eq!(first.pcm, decode(&mut plain, FIRST));
        let sbr = &first.sbr[0];
        assert_eq!(sbr.envelopes.len(), 16);
        assert_eq!(sbr.frame_slots, 16 * rate);
        for (i, envelope) in sbr.envelopes.iter().enumerate() {
            assert_eq!(envelope.slots, i * rate..(i + 1) * rate);
            assert_eq!(
                envelope.source,
                EnvelopeSource::Pvc {
                    mode: PvcMode::Mode2,
                    id: 19,
                    smoothing_slots: 12,
                }
            );
            assert_eq!(
                envelope.energy.len(),
                usize::from(sbr.high_bands.last().unwrap() - sbr.kx)
            );
            assert_eq!(envelope.noise[0], if i < 8 { 0.0625 } else { 16.0 });
        }
        assert!(
            d.decode_pcm(Bytes::from_static(&REUSE[..REUSE.len() - 1]))
                .is_err()
        );
        let next = d.decode(Bytes::from_static(REUSE)).unwrap();
        assert_eq!(next.pcm, decode(&mut plain, REUSE));
        let after = &next.sbr[0].envelopes[0];
        assert_eq!(after.source, sbr.envelopes[0].source);
        assert_ne!(after.energy, sbr.envelopes[0].energy);
        d.reset();
        assert_eq!(decode(&mut d, FIRST), first.pcm);
    }
}

#[test]
fn a_model_change_preserves_the_same_crossover_history() {
    let mut d = decoder(TWO);
    let first = d
        .decode(Bytes::from_static(&[
            0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x05, 0x80, 0, 0x09, 0xa8, 0x08, 0x62, 0, 0xe0,
        ]))
        .unwrap();
    let next = d
        .decode(Bytes::from_static(&[
            0x14, 0x80, 0x17, 0xd1, 0x72, 0x81, 0x50, 0, 0x22, 0x47, 0x04, 0x18, 0, 0x48, 0,
        ]))
        .unwrap();
    let start = &next.sbr[0].envelopes[0];
    assert_eq!(
        start.source,
        EnvelopeSource::Pvc {
            mode: PvcMode::Mode1,
            id: 18,
            smoothing_slots: 4
        }
    );
    assert_eq!(next.sbr[0].kx, first.sbr[0].kx);
    assert!((start.energy[0] - 99.03219).abs() < 0.001);
    assert_eq!(start.energy[..4], [start.energy[0]; 4]);
    assert_ne!(start.energy[4], start.energy[0]);
}
