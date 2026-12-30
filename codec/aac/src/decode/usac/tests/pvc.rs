//! USAC PVC. The two ordinary rates share the same two-row prediction
//! step. Quad rate predicts four QMF rows at a time.
use super::*;
use crate::decode::{EnvelopeSource, PvcModel, PvcSignal};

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
                    model: PvcModel::SixGroups,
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
            model: PvcModel::EightGroups,
            id: 18,
            smoothing_slots: 4
        }
    );
    assert_eq!(next.sbr[0].kx, first.sbr[0].kx);
    assert!((start.energy[0] - 99.03219).abs() < 0.001);
    assert_eq!(start.energy[..4], [start.energy[0]; 4]);
    assert_ne!(start.energy[4], start.energy[0]);
}

const PVC: &[u8] = &[0, 0, 0x02, 0x81, 0, 0, 0x05, 0xce, 0];

#[test]
fn time_deltas_after_pvc_use_the_last_transmitted_levels() {
    // FDK AAC 2.0.3 also produces identical PCM for each pair. Both
    // return paths reuse the final PVC noise floor, not an older one.
    const TIME: &[u8] = &[0, 0, 0x02, 0, 0x0e, 0, 0, 0, 0, 0, 0];
    const LOW: &[u8] = &[0x80, 0, 0, 0x04, 0, 0x03, 0xa4, 0x92, 0x48, 0x70];
    const HIGH: &[u8] = &[
        0x80, 0, 0, 0x04, 0x20, 0x02, 0xa4, 0x92, 0x49, 0x24, 0x92, 0x48, 0x70,
    ];
    const RAISED: &[u8] = &[
        0, 0, 0x02, 0x8a, 0x80, 0, 0x09, 0xa8, 0x11, 0x88, 0x03, 0x28,
    ];
    for (prefix, delta, absolute) in [
        // No ordinary row yet. All predictor slots start at zero.
        (
            &[START_AT_FIVE][..],
            TIME,
            [0, 0, 0x02, 0, 0x0a, 0, 0, 0, 0, 0, 0, 0].as_slice(),
        ),
        // Ascending low bands 14..21, replicated twice each on return.
        (
            &[LOW, START_AT_FIVE, START_AT_FIVE],
            TIME,
            &[0, 0, 0x02, 0, 0x0a, 0, 0x38, 0x84, 0x21, 0x08, 0x42, 0],
        ),
        // 16 ascending high bands. Raising the crossover during PVC
        // leaves 15 bands. The new low grid selects indices 0,1,3,...,13.
        (
            &[HIGH, RAISED],
            &[0, 0, 0x02, 0x08, 0x06, 0, 0, 0, 0],
            &[0, 0, 0x02, 0x08, 0x02, 0, 0xa9, 0xbb, 0xbb, 0xba, 0],
        ),
        // A single FIXFIX row uses 1.5 dB, FIXVAR uses 3 dB. Both FDK
        // and libxaac carry index 20 unchanged across the PVC interval
        // in either direction. The returning grid supplies the new step.
        (
            &[
                [0x80, 0, 0x04, 0x04, 0, 0x05, 0, 0, 0x30, 0].as_slice(),
                PVC,
            ],
            &[0, 0, 0x02, 0x80, 0x40, 0x80, 0, 0x06, 0x30, 0, 0],
            &[0, 0, 0x02, 0x80, 0x40, 0, 0x14, 0, 0x31, 0x80, 0],
        ),
        (
            &[
                [0x80, 0, 0x04, 0x05, 0, 0x01, 0x40, 0x06, 0].as_slice(),
                PVC,
            ],
            &[0, 0, 0x02, 0x80, 0x04, 0, 0, 0, 0x31, 0x80, 0],
            &[0, 0, 0x02, 0x80, 0, 0, 0x50, 0, 0x01, 0x8c, 0, 0],
        ),
        // A temporary 15-band row must not overwrite the 16th predictor.
        (
            &[
                [0x80, 0, 0, 0x04, 0x20, 0, 0x80, 0, 0, 0, 0x38, 0].as_slice(),
                &[0x80, 0, 0, 0x44, 0x20, 0x01, 0, 0, 0, 0x03, 0x80],
                START_AT_FIVE,
            ],
            TIME,
            &[0, 0, 0x02, 0, 0x0a, 0, 0x04, 0, 0, 0, 0x20, 0],
        ),
    ] {
        for config in [TWO, FRACTIONAL, FOUR] {
            let mut d = decoder(config);
            let mut reference = decoder(config);
            for &au in prefix {
                decode(&mut d, au);
                decode(&mut reference, au);
            }
            let current = d.decode(Bytes::copy_from_slice(delta)).unwrap();
            let expected = reference.decode(Bytes::copy_from_slice(absolute)).unwrap();
            assert_eq!(current.sbr[0].envelopes, expected.sbr[0].envelopes);
            assert_eq!(current.pcm, expected.pcm);

            d.reset();
            assert!(matches!(
                d.decode_pcm(Bytes::copy_from_slice(delta)),
                Err(DecodeError::MissingHistory { .. })
            ));
        }
    }
}

#[test]
fn pvc_history_follows_the_core_index_after_an_lfe_and_a_pair() {
    // Explicit LFE, L/R and center. Both the pair and the single have
    // bs_pvc set. Only the single switches to PVC and back (delta zero).
    let mut d = decoder(&[0x1b, 0x01, 0x06, 0, 0x88, 0xa4, 0x2b, 0x20, 0x05, 0x64, 0]);
    let mut center = decoder(TWO);
    let sequence: &[(&[u8], &[u8])] = &[
        (
            &[
                0x80, 0, 0, 0, 0, 0, 0, 0, 0x18, 0, 0x10, 0, 0, 0xa0, 0x60, 0x03, 0x0c, 0, 0x06, 0,
                0, 0, 0, 0x20, 0x20, 0, 0x28, 0, 0x01, 0x80,
            ],
            &[0x80, 0, 0x04, 0x04, 0, 0x05, 0, 0, 0x30, 0],
        ),
        (
            &[
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01, 0, 0, 0x06, 0, 0, 0x50, 0x60, 0xc0, 0, 0x60,
                0, 0, 0, 0x01, 0x40, 0x80, 0, 0x02, 0xe7, 0,
            ],
            PVC,
        ),
        (
            &[
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01, 0, 0, 0x06, 0, 0, 0x50, 0x60, 0xc0, 0, 0x60,
                0, 0, 0, 0x01, 0x40, 0x20, 0x40, 0, 0x03, 0x18, 0, 0,
            ],
            &[0, 0, 0x02, 0x80, 0x40, 0x80, 0, 0x06, 0x30, 0, 0],
        ),
    ];
    for &(multi, mono) in sequence {
        let frame = d.decode(Bytes::copy_from_slice(multi)).unwrap();
        let single = center.decode(Bytes::copy_from_slice(mono)).unwrap();
        let [left, right, last] = frame.sbr.as_slice() else {
            panic!()
        };
        assert_eq!((left.channel, right.channel, last.channel), (1, 2, 3));
        assert_eq!(left.bits, right.bits);
        assert_eq!(last.envelopes, single.sbr[0].envelopes);
        let (rows, rest) = frame.pcm.as_chunks::<4>();
        assert!(rest.is_empty());
        assert_eq!(rows.len(), single.pcm.len());
        for (row, expected) in rows.iter().zip(single.pcm) {
            assert_eq!(row[0], 0.);
            assert_eq!(row[3], expected);
        }
    }
}

#[test]
fn returning_from_pvc_checks_the_new_index_range_before_commit() {
    // 70 fits a 1.5 dB row. Returning with zero delta at 3 dB
    // would exceed 63, even though the previous index was legal.
    let mut d = decoder(TWO);
    let mut reference = decoder(TWO);
    for au in [
        [0x80, 0, 0x04, 0x04, 0, 0x11, 0x80, 0, 0x30, 0].as_slice(),
        PVC,
    ] {
        assert_eq!(decode(&mut d, au), decode(&mut reference, au));
    }
    let delta = Bytes::from_static(&[0, 0, 0x02, 0x80, 0x40, 0x80, 0, 0x06, 0x30, 0, 0]);
    // A second attempt must still see the same 1.5 dB predictor.
    for _ in 0..2 {
        assert!(matches!(
            d.decode_pcm(delta.clone()),
            Err(DecodeError::SbrScale {
                channel: 0,
                kind: SbrScaleKind::Envelope,
                row: 0,
                band: 0,
                value: 70,
                ..
            })
        ));
    }
    let absolute = &[0, 0, 0x02, 0x80, 0x40, 0, 0x14, 0, 0x31, 0x80, 0];
    assert_eq!(decode(&mut d, absolute), decode(&mut reference, absolute));
}

#[test]
fn pvc_low_power_restarts_after_a_crossover_change_or_conventional_sbr() {
    // Identical core signals. Only the envelope model or crossover of
    // the first frame differs. Compare the predicted targets, not QMF tails.
    const ORDINARY: &[u8] = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x01, 0, 0, 0xe0, 0, 0x0e, 0,
    ];
    const BASE: &[u8] = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x05, 0x80, 0, 0x09, 0xa8, 0x08, 0x62, 0, 0xe5,
    ];
    const RAISED: &[u8] = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x15, 0x80, 0, 0x26, 0xa0, 0x46, 0x20, 0x0c, 0xa0,
    ];
    const NEXT_RAISED: &[u8] = &[
        0x14, 0x80, 0x17, 0xd1, 0x72, 0x8a, 0x80, 0, 0x09, 0xa8, 0x11, 0x88, 0x03, 0x28,
    ];
    const BANDS: &[u8] = &[0x80, 0, 0, 0x04, 0, 0x03, 0x80, 0, 0x38, 0];
    let targets = |prefix: &[&[u8]], last: &'static [u8]| {
        let mut d = decoder(TWO);
        for au in prefix {
            decode(&mut d, au);
        }
        d.decode(Bytes::from_static(last))
            .unwrap()
            .sbr
            .remove(0)
            .envelopes
    };
    let changed = targets(&[BASE], NEXT_RAISED);
    assert_eq!(changed, targets(&[ORDINARY], NEXT_RAISED));
    assert_ne!(changed, targets(&[RAISED], NEXT_RAISED));
    let back = targets(&[BASE, BANDS], START_AT_FIVE);
    assert_eq!(back, targets(&[ORDINARY, BANDS], START_AT_FIVE));
    assert_ne!(back, targets(&[BASE, START_AT_FIVE], START_AT_FIVE));
}

const EXTENDED: &[u8] = &[0x80, 0, 0x04, 0x16, 0x30, 0, 0x09, 0x90, 0x2c, 0];
const RESUME: &[u8] = &[0, 0, 0x02, 0x82, 0xa0, 0, 0x02, 0x26, 0x0a, 0];

#[test]
fn a_variable_pvc_tail_uses_new_predictions_and_previous_controls() {
    // The first frame ends at 19. ID 17 is already active at zero,
    // but the last noise floor from ID 19 covers the first three slots.
    for (config, rate) in [(TWO, 2), (FRACTIONAL, 2), (FOUR, 4)] {
        let mut d = decoder(config);
        let first = d.decode(Bytes::from_static(EXTENDED)).unwrap();
        let prior = &first.sbr[0];
        assert!(prior.pvc_overlap.is_none());
        assert_eq!(prior.envelopes.last().unwrap().slots.end, 16 * rate);
        let next = d.decode(Bytes::from_static(RESUME)).unwrap();
        let current = &next.sbr[0];
        let lead = current.pvc_overlap.as_ref().unwrap();
        assert_eq!(lead.slots, 3 * rate);
        assert!(matches!(lead.signal, PvcSignal::Predicted { .. }));
        assert_eq!(lead.input.inputs_back, 1);
        assert_eq!(lead.input.bits, prior.bits);
        assert_eq!(current.envelopes.len(), 16);
        for (i, row) in current.envelopes.iter().enumerate() {
            assert_eq!(row.slots, i * rate..(i + 1) * rate);
            assert!(matches!(row.source, EnvelopeSource::Pvc { id: 17, .. }));
            let noise = match i {
                0..=2 => 0.03125,
                3..=9 => 1.,
                _ => 0.0625,
            };
            assert_eq!(row.noise, [noise; 4]);
        }
        d.reset();
        assert!(matches!(
            d.decode_pcm(Bytes::from_static(RESUME)),
            Err(DecodeError::MissingHistory { .. })
        ));
        assert_eq!(decode(&mut d, EXTENDED), first.pcm);
        // Reject a FIXFIX frame before changing any of the held samples.
        assert!(matches!(
            d.decode_pcm(Bytes::from_static(&[
                0, 0, 0x02, 0, 0, 0, 0x3c, 0, 0x03, 0x80
            ])),
            Err(DecodeError::Syntax(_))
        ));
        assert_eq!(decode(&mut d, RESUME), next.pcm);
        let last = d
            .decode(Bytes::from_static(&[0, 0, 0, 0, 0, 0x08, 0xac, 0]))
            .unwrap();
        assert!(last.sbr[0].pvc_overlap.is_none());
    }
}

#[test]
fn a_conventional_successor_cannot_play_raw_pvc_patches() {
    // At gain 180 the unadjusted patches are audible in the second
    // block. FDK AAC 2.0.3 keeps the low bands through the VARFIX lead.
    let first = &[
        0x96, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x05, 0x8c, 0, 0x02, 0x64, 0x0b, 0,
    ];
    let next = &[
        0x14, 0x80, 0x17, 0xd1, 0x72, 0, 0xb0, 0, 0x07, 0x80, 0, 0x70,
    ];
    for (config, slots, at, expected) in [
        (TWO, 6, 639, 22572),
        (FRACTIONAL, 6, 639, 30085),
        (FOUR, 12, 1086, 24850),
    ] {
        let mut d = decoder(config);
        let before = d.decode(Bytes::copy_from_slice(first)).unwrap();
        let after = d.decode(Bytes::copy_from_slice(next)).unwrap();
        let packet = &after.sbr[0];
        let overlap = packet.pvc_overlap.as_ref().unwrap();
        assert_eq!(
            overlap.signal,
            PvcSignal::LowOnly {
                kx: before.sbr[0].kx
            }
        );
        assert_eq!(overlap.input.bits, before.sbr[0].bits);
        assert_eq!(overlap.slots, slots);
        assert_eq!(packet.envelopes[0].slots.start, slots);
        check(after.pcm[at], expected);
        d.reset();
        decode(&mut d, first);
        assert_eq!(decode(&mut d, next), after.pcm);
    }
}

#[test]
fn pvc_smoothing_tracks_relative_bands_when_the_crossover_moves() {
    // bs_smoothing_mode = 0. Noise only, so these FDK AAC 2.0.3
    // checkpoints isolate the history of the four preceding QMF rows.
    let config = &[0x1b, 0x08, 0x01, 0x59, 0x6a, 0];
    let higher = &[0, 0, 0x02, 0x8a, 0xa0, 0, 0x08, 0x98, 0x50];
    let lowered = &[0x80, 0, 0x04, 0x56, 0x30, 0, 0x26, 0x41, 0x60];
    for (start, next, at, expected) in [
        (lowered.as_slice(), RESUME, 750, -16),
        (EXTENDED, higher, 694, -2),
    ] {
        let mut d = decoder(config);
        decode(&mut d, start);
        check(decode(&mut d, next)[at], expected);
    }
}

#[test]
fn pvc_tones_can_start_in_the_pending_rows_of_the_next_frame() {
    // FDK AAC 2.0.3 checkpoints for positions 18 and 19. Both transmit
    // the same flags and finish at 19, only 18 falls inside the tail.
    const LATE_START: &[u8] = &[
        0x80, 0, 0x04, 0x16, 0x30, 0, 0x09, 0x90, 0x2c, 0x72, 0, 0x72,
    ];
    const AT_END: &[u8] = &[
        0x80, 0, 0x04, 0x16, 0x30, 0, 0x09, 0x90, 0x2c, 0x72, 0, 0x73,
    ];
    for (config, rate, at, active, absent) in [
        (TWO, 2, 635, -45, 6),
        (FRACTIONAL, 2, 635, -45, 6),
        (FOUR, 4, 901, -37, 5),
    ] {
        let mut a = decoder(config);
        let mut b = decoder(config);
        assert_eq!(decode(&mut a, LATE_START), decode(&mut b, AT_END));
        let started = decode(&mut a, RESUME);
        let quiet = decode(&mut b, RESUME);
        let onset = 2 * rate * 64;
        assert_eq!(started[..onset], quiet[..onset]);
        assert_ne!(started[onset..onset + 64], quiet[onset..onset + 64]);
        check(started[at], active);
        check(quiet[at], absent);
    }
}

#[test]
fn pvc_entering_after_an_adjusted_tail_observes_absolute_tone_slots() {
    const LEAD: &[u8] = &[0x80, 0, 0, 0x05, 0xc0, 0, 0x70, 0, 0x07, 0];
    const AT_FIVE: &[u8] = &[
        0, 0, 0x02, 0x82, 0x80, 0, 0x02, 0x6a, 0x02, 0x18, 0x80, 0x19, 0x40,
    ];
    const DEFER: &[u8] = &[
        0, 0, 0x02, 0x82, 0x80, 0, 0x02, 0x6a, 0x02, 0x18, 0x80, 0x1f, 0xc0,
    ];
    for (config, rate) in [(TWO, 2), (FRACTIONAL, 2), (FOUR, 4)] {
        let render = |au| {
            let mut d = decoder(config);
            decode(&mut d, LEAD);
            decode(&mut d, au)
        };
        let started = render(AT_FIVE);
        let deferred = render(DEFER);
        let onset = 5 * rate * 64;
        assert_eq!(started[..onset], deferred[..onset]);
        assert_ne!(started[onset..onset + 64], deferred[onset..onset + 64]);
    }
}
