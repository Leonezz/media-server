//! Hand-packed USAC SBR. PCM checkpoints are from FDK AAC
//! 2.0.3, signed 16-bit output with DRC, limiter and concealment disabled.
use super::*;
use crate::mpeg4_configuration::sbr_header::SbrPatches;
use crate::{
    decode::{LowBandInput, SbrHeaderSource},
    mpeg4_configuration::usac_specific_config::StereoConfig,
};

const CONFIG: &[u8] = &[0x1b, 0x08, 0, 0x59, 0];
// Nonzero FD core, default header, FIXFIX, absolute level 12 and three tones.
const START: &[u8] = &[
    0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x0b, 0xb2, 0x90, 0x02,
];
// Inherit the header. Increase frequency resolution and reuse levels in time.
const REUSE: &[u8] = &[0x14, 0x80, 0x17, 0xd1, 0x70, 0x1c, 0, 0, 0, 0, 0, 0];

#[test]
fn lfe_upsamples_only_the_low_bands_at_each_usac_clock() {
    // LFE from a hand-packed 5.1 stream. Reference checkpoints use
    // FDK 2.0.3 with only the layout check relaxed to admit index 6.
    // The last AU is silent, but both filterbanks still carry a tail.
    for (clock, n, checkpoints) in [
        (0x1a, 2048, [(1499, -22), (1584, -653), (1231, 2383)]),
        (0x1b, 2048, [(1533, -17), (1586, -490), (1215, 1787)]),
        (0x0c, 4096, [(4081, 29), (4095, 952), (1881, 1788)]),
    ] {
        let mut d = decoder(&[clock, 0, 0x46, 0x10]);
        let frames = [
            [0xc8, 0, 0x41, 0x27, 0x8d, 0xb0].as_slice(),
            &[0xd2, 0, 0x41, 0x27, 0x8d, 0xb0],
            &[0x80, 0, 0],
        ];
        for (au, (at, expected)) in frames.into_iter().zip(checkpoints) {
            let frame = d.decode(Bytes::copy_from_slice(au)).unwrap();
            assert!(frame.sbr.is_empty());
            assert_eq!(frame.pcm.len(), n);
            check(frame.pcm[at], expected);
        }
        d.reset();
        assert!(decode(&mut d, frames[2]).iter().all(|&x| x == 0.));
    }
}

#[test]
fn eight_to_three_uses_768_core_samples_and_keeps_a_full_synthesis_block() {
    let config = &[0x1a, 0x08, 0, 0x59, 0];
    let mut d = decoder(config);
    let mut plain = decoder(config);
    let first = d.decode(Bytes::from_static(START)).unwrap();
    assert_eq!(fd_evidence(&first.channels[0]).spectrum.len(), 768);
    assert_eq!(first.pcm.len(), 2048);
    assert_eq!(first.pcm, decode(&mut plain, START));
    assert_eq!(first.sbr[0].frame_slots, 32);
    assert_eq!(first.sbr[0].envelopes[0].slots, 0..32);
    check(first.pcm[959], 51);
    check(first.pcm[1477], -680);
    assert!(d.decode_pcm(Bytes::from_static(&REUSE[..6])).is_err());
    let second = d.decode(Bytes::from_static(REUSE)).unwrap();
    assert_eq!(second.pcm, decode(&mut plain, REUSE));
    check(second.pcm[577], 1806);
    check(second.pcm[953], 2199);
    check(second.pcm[2047], 1202);
    d.reset();
    assert_eq!(decode(&mut d, START), first.pcm);
}

#[test]
fn eight_to_three_preprocessing_can_patch_from_above_the_analysis_bank() {
    // k0 = kx = 27. The first patch reaches past the 24 measured bins.
    let config = &[0x1a, 0x08, 0, 0xee, 0];
    let au = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x0c, 0, 0x58, 0x01, 0x60,
    ];
    let mut d = decoder(config);
    let mut plain = decoder(config);
    for _ in 0..2 {
        let frame = d.decode(Bytes::from_static(au)).unwrap();
        assert_eq!(frame.sbr[0].kx, 27);
        assert!(frame.sbr[0].preprocessing);
        assert_eq!(frame.pcm, decode(&mut plain, au));
        assert!(frame.pcm.iter().all(|x| x.is_finite()));
        assert!(frame.pcm.iter().any(|x| x.abs() > 0.01));
    }
}

#[test]
fn changing_resolution_preserves_predictors_across_both_decode_paths() {
    let mut d = decoder(CONFIG);
    let mut pcm = decoder(CONFIG);
    let first = d.decode(Bytes::from_static(START)).unwrap();
    assert_eq!(first.pcm, decode(&mut pcm, START));
    assert_eq!(first.pcm.len(), 2048);
    assert_eq!(fd_evidence(&first.channels[0]).spectrum.len(), 1024);
    let a = &first.sbr[0];
    assert_eq!(a.header, SbrHeaderSource::Configuration);
    assert_eq!(a.bits, 47..119);
    assert_eq!(a.kx, 13);
    assert_eq!(a.envelopes[0].slots, 0..32);
    assert_eq!(a.envelopes[0].energy[0], 4096.);
    assert_eq!(a.envelopes[0].noise[0], 0.03125);
    assert_eq!(a.harmonic.iter().filter(|&&x| x).count(), 3);
    let second = d.decode(Bytes::from_static(REUSE)).unwrap();
    assert_eq!(second.pcm, decode(&mut pcm, REUSE));
    let b = &second.sbr[0];
    assert_eq!(b.header, SbrHeaderSource::PreviousFrame);
    assert_eq!(b.bits, 38..91);
    assert_eq!(b.envelopes[0].noise, a.envelopes[0].noise);
    let high = &b.envelopes[0].energy;
    let low = &a.envelopes[0].energy;
    assert_eq!((high.len(), low.len()), (16, 8));
    for (&pair, &v) in high.as_chunks::<2>().0.iter().zip(low) {
        assert_eq!(pair, [v, v]);
    }
    for (index, expected) in [(1023, -77), (1477, -512), (2047, 163)] {
        check(first.pcm[index], expected);
    }
    check(second.pcm[1023], 1706);

    // The same effective grid from an in-band header, followed by an
    // info-only update with a low-resolution envelope.
    let mut alt = decoder(CONFIG);
    let other = alt
        .decode(Bytes::from_static(&[
            0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x01, 0x64, 0, 0, 0xc8, 0xe8, 0x02, 0xec, 0xa4, 0,
            0x80,
        ]))
        .unwrap();
    assert_eq!(other.sbr[0].header, SbrHeaderSource::InBand);
    assert_eq!(other.pcm, first.pcm);
    let carry = alt
        .decode(Bytes::from_static(&[
            0x14, 0x80, 0x17, 0xd1, 0x72, 0x80, 0x18, 0, 0, 0, 0,
        ]))
        .unwrap();
    assert_eq!(carry.sbr[0].header, SbrHeaderSource::PreviousFrame);
    assert_eq!(carry.sbr[0].envelopes[0].energy, *low);
    assert_eq!(carry.pcm, second.pcm);
}

#[test]
fn silent_core_still_renders_noise_and_tones() {
    let mut d = decoder(CONFIG);
    let first = d
        .decode(Bytes::from_static(&[
            0x80, 0, 0x04, 0x10, 0, 0x28, 0x8e, 0x80, 0x2e, 0xca, 0x40, 0x08,
        ]))
        .unwrap();
    assert!(
        fd_evidence(&first.channels[0])
            .spectrum
            .iter()
            .all(|&v| v == 0.)
    );
    for (i, v) in [
        (318, -108),
        (577, -345),
        (1023, -469),
        (1477, -796),
        (1796, 606),
        (2047, -469),
    ] {
        check(first.pcm[i], v);
    }
    let second = decode(&mut d, &[0, 0, 0, 0x18, 0, 0, 0, 0, 0, 0]);
    for (i, v) in [(0, -943), (765, -983), (1384, 999), (2022, -198)] {
        check(second[i], v);
    }
}

#[test]
fn deferred_attack_carries_only_tones_signalled_in_both_frames() {
    // Silent core, FIXVAR with a single envelope and bs_pointer = 1.
    // The first frame never activates its three signalled harmonics.
    let sent = &[
        0x80, 0, 0, 0x14, 0x20, 0x05, 0x11, 0xd0, 0x05, 0xd9, 0x48, 0x01,
    ];
    let absent = &[0x80, 0, 0, 0x14, 0x20, 0x05, 0x11, 0xd0, 0x05, 0xd8];
    let mut continuing = decoder(CONFIG);
    let mut starting = decoder(CONFIG);
    let mut released = decoder(CONFIG);
    let first = decode(&mut continuing, sent);
    assert_eq!(first, decode(&mut starting, absent));
    assert_eq!(first, decode(&mut released, sent));
    check(first[1796], -238);
    let second = decode(&mut continuing, sent);
    let new = decode(&mut starting, sent);
    let stopped = decode(&mut released, absent);
    for (i, expected) in [(959, -367), (1477, -374), (1796, 883)] {
        check(second[i], expected);
        check(new[i], 0);
        check(stopped[i], 0);
    }
    check(decode(&mut starting, sent)[1796], 883);
    check(decode(&mut released, sent)[1796], 0);

    // Move the crossover up one band. The bit indices change but the
    // three signalled QMF centers still match, in both directions.
    let shifted = &[
        0x80, 0, 0, 0x54, 0x20, 0x14, 0x47, 0x40, 0x17, 0x6c, 0x80, 0x10,
    ];
    for (before, after, expected) in [
        (sent.as_slice(), shifted.as_slice(), 883),
        (shifted.as_slice(), sent.as_slice(), 883),
        (absent.as_slice(), shifted.as_slice(), 0),
    ] {
        let mut d = decoder(CONFIG);
        decode(&mut d, before);
        check(decode(&mut d, after)[1796], expected);
    }
}

#[test]
fn coupled_pair_shares_timing_and_keeps_two_signal_histories() {
    let mut d = decoder(&[0x1b, 0x10, 0x20, 0x59, 0]);
    let packet: &'static [u8] = &[
        0x80, 0, 0, 0, 0, 0x01, 0x80, 0x01, 0x48, 0, 0x0d, 0x09, 0x68, 0x03, 0xb2, 0x08, 0x01,
        0x01, 0,
    ];
    let first = d.decode(Bytes::from_static(packet)).unwrap();
    assert_eq!(first.channels.len(), 2);
    let [a, b] = first.sbr.as_slice() else {
        panic!()
    };
    assert!(a.coupled && b.coupled);
    assert_eq!(a.bits, 41..152);
    assert_eq!(a.bits, b.bits);
    assert_eq!(a.inverse_filter, b.inverse_filter);
    assert_eq!((a.channel, b.channel), (0, 1));
    assert_ne!(a.harmonic, b.harmonic);
    assert_eq!(a.envelopes[0].energy[0] / b.envelopes[0].energy[0], 64.);
    assert_eq!(first.pcm.len(), 4096);
    for (i, v) in [
        (318, 15),
        (577, 47),
        (1796, -283),
        (2048, -447),
        (3432, -456),
    ] {
        check(first.pcm[i], v);
    }
    let second = decode(&mut d, packet);
    for (i, v) in [(0, -447), (1, -63), (2996, 437), (2997, 36)] {
        check(second[i], v);
    }
}

#[test]
fn dependent_band_changes_require_fresh_levels_and_preserve_the_core_overlap() {
    let mut d = decoder(CONFIG);
    let mut reference = decoder(CONFIG);
    assert_eq!(decode(&mut d, START), decode(&mut reference, START));
    // A failed crossover change cannot replace the old predictors.
    let bad = Bytes::from_static(&[0x14, 0x80, 0x17, 0xd1, 0x72, 0x90, 0x08, 0x03, 0, 0, 0]);
    assert!(matches!(
        d.decode_pcm(bad),
        Err(DecodeError::Syntax(AACCodecError::InvalidSyntax(_)))
    ));
    // Explicit (2, true, 2) is the configured default. A dependent
    // in-band header can therefore reuse both sets of levels.
    let same = d
        .decode(Bytes::from_static(&[
            0x14, 0x80, 0x17, 0xd1, 0x73, 0x80, 0xb3, 0x58, 0x38, 0, 0, 0, 0, 0, 0,
        ]))
        .unwrap();
    assert_eq!(same.sbr[0].header, SbrHeaderSource::InBand);
    assert_eq!(same.pcm, decode(&mut reference, REUSE));
    let mut d = decoder(CONFIG);
    decode(&mut d, START);
    let raised = d
        .decode(Bytes::from_static(&[
            0x14, 0x80, 0x17, 0xd1, 0x72, 0x90, 0, 0x03, 0, 0x01, 0x60,
        ]))
        .unwrap();
    assert_eq!(raised.sbr[0].kx, 15);
    for (i, v) in [(62, 344), (204, 728), (310, 980), (383, 1116)] {
        check(raised.pcm[i], v);
    }
}

#[test]
fn coupling_changes_predict_from_the_transmitted_indices() {
    const PAIR: &[u8] = &[0x1b, 0x10, 0x20, 0x59, 0];
    const COUPLED: &[u8] = &[
        0x80, 0, 0, 0, 0, 0x01, 0x80, 0x01, 0, 0, 0x0a, 0x06, 0, 0x30, 0xc0, 0, 0x60, 0, 0,
    ];
    const SEPARATE: &[u8] = &[
        0x80, 0, 0, 0, 0, 0x01, 0, 0, 0, 0x08, 0, 0, 0x30, 0, 0x02, 0x83, 0x06, 0, 0x03, 0, 0,
    ];
    // Both encodings of the second frame resolve to the same quantized
    // symbols. No conversion to a left/right energy pair before prediction.
    for (first, delta, absolute, middle, last) in [
        (
            COUPLED,
            [
                0, 0, 0, 0, 0, 0, 0x01, 0xe0, 0, 0, 0, 0, 0, 0, 0x18, 0, 0x0c, 0, 0,
            ]
            .as_slice(),
            [
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0x08, 0, 0, 0x30, 0, 0x02, 0x83, 0x06, 0, 0x03, 0, 0,
            ]
            .as_slice(),
            7,
            -9,
        ),
        (
            SEPARATE,
            &[
                0, 0, 0, 0, 0, 0x08, 0x3c, 0, 0, 0, 0, 0x03, 0, 0x01, 0x80, 0,
            ],
            &[
                0, 0, 0, 0, 0, 0x08, 0, 0x01, 0, 0, 0x0a, 0x06, 0, 0x30, 0xc0, 0, 0x60, 0, 0,
            ],
            25,
            -45,
        ),
    ] {
        let mut d = decoder(PAIR);
        let mut reference = decoder(PAIR);
        assert_eq!(decode(&mut d, first), decode(&mut reference, first));
        let actual = decode(&mut d, delta);
        assert_eq!(actual, decode(&mut reference, absolute));
        check(actual[804], 125);
        check(actual[1397], middle);
        check(actual[3929], last);
        assert_eq!(decode(&mut d, first), decode(&mut reference, first));
    }
    // Balance 25 (fine step, reconstructed index 50) is above twice
    // the pan midpoint but still fits the six-bit start value.
    let first = decoder(PAIR)
        .decode(Bytes::from_static(&[
            0x80, 0, 0, 0, 0, 0x01, 0x80, 0x01, 0, 0, 0x0a, 0x0c, 0x80, 0x30, 0xc0, 0, 0x60, 0, 0,
        ]))
        .unwrap();
    let energy = |i: usize| first.sbr[i].envelopes[0].energy[0];
    assert_eq!(energy(0) / energy(1), 8192.);
    check(first.pcm[1796], 79);
    check(first.pcm[577], 1);
}

#[test]
fn coupled_prediction_checks_the_reconstructed_balance_domain() {
    // Right indices inherited across a coupling change need not be
    // representable on the balance grid. Doubling only the zero delta
    // cannot restore an odd reference to that grid.
    let pair = &[0x1b, 0x10, 0x20, 0x59, 0];
    let delta = Bytes::from_static(&[
        0, 0, 0, 0, 0, 0x08, 0x3c, 0, 0, 0, 0, 0x03, 0, 0x01, 0x80, 0,
    ]);
    for (first, kind, value) in [
        (
            [
                0x80, 0, 0, 0, 0, 0x01, 0, 0, 0, 0x08, 0, 0, 0x32, 0, 0x02, 0x83, 0x06, 0, 0x03, 0,
                0,
            ]
            .as_slice(),
            SbrScaleKind::Envelope,
            25,
        ),
        (
            &[
                0x80, 0, 0, 0, 0, 0x01, 0, 0, 0, 0x08, 0, 0, 0x30, 0, 0x02, 0x83, 0x46, 0, 0x03, 0,
                0,
            ],
            SbrScaleKind::Noise,
            13,
        ),
    ] {
        let mut d = decoder(pair);
        let mut reference = decoder(pair);
        assert_eq!(decode(&mut d, first), decode(&mut reference, first));
        assert!(matches!(
            d.decode_pcm(delta.clone()),
            Err(DecodeError::SbrScale {channel:1, row:0, band:0, kind:k, value:v, ..})
                if k == kind && v == value
        ));
        assert_eq!(decode(&mut d, first), decode(&mut reference, first));
    }
    // An absolute noise balance above 24 has a different upper bound
    // from an envelope balance even when both fit their start fields.
    let large_noise = Bytes::from_static(&[
        0x80, 0, 0, 0, 0, 0x01, 0x80, 0x01, 0, 0, 0x0a, 0x06, 0, 0x68, 0xc0, 0, 0x60, 0, 0,
    ]);
    assert!(matches!(
        decoder(pair).decode(large_noise),
        Err(DecodeError::SbrScale {
            kind: SbrScaleKind::Noise,
            channel: 1,
            value: 26,
            ..
        })
    ));
}

#[test]
fn a_bad_right_balance_does_not_commit_a_mixed_pair_or_its_qmf_state() {
    let config = &[0x1b, 0x10, 0x20, 0x59, 0];
    // The left channel switches from LONG_START through TCX to
    // LONG_STOP. The right channel keeps its FD overlap throughout.
    let start = &[
        0x85, 0x22, 0x04, 0x12, 0x78, 0xdb, 0x52, 0x00, 0x41, 0x27, 0x8d, 0xb0, 0x18, 0x00, 0x14,
        0x80, 0x00, 0xd0, 0x96, 0x80, 0x3b, 0x20, 0x80, 0x10, 0x10, 0x00,
    ];
    let mixed = Bytes::from_static(&[
        0xc3, 0x22, 0xc2, 0x18, 0x07, 0xed, 0xfd, 0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x06, 0x00,
        0x04, 0x00, 0x00, 0x28, 0x18, 0x00, 0xc3, 0x00, 0x01, 0x80, 0x00,
    ]);
    let stop = &[
        0x85, 0x26, 0x04, 0x12, 0x78, 0xdb, 0x52, 0x00, 0x41, 0x27, 0x8d, 0xb0, 0x18, 0x00, 0x14,
        0x80, 0x00, 0xd0, 0x96, 0x80, 0x3b, 0x20, 0x80, 0x10, 0x10, 0x00,
    ];
    let mut d = decoder(config);
    let mut control = decoder(config);
    assert_eq!(decode(&mut d, start), decode(&mut control, start));

    let mut invalid = mixed.to_vec();
    // Absolute noise balance 26 is outside the reconstructed grid.
    invalid[20..22].copy_from_slice(&[0x01, 0xa3]);
    assert!(matches!(
        d.decode(invalid.into()),
        Err(DecodeError::SbrScale {
            kind: SbrScaleKind::Noise,
            channel: 1,
            value: 26,
            ..
        })
    ));
    let selected = d.decode(mixed.clone()).unwrap();
    assert_eq!(selected.pcm, control.decode_pcm(mixed).unwrap());
    assert!(matches!(selected.channels[0].core, CoreEvidence::Lpd(_)));
    assert!(matches!(selected.channels[1].core, CoreEvidence::Fd(_)));
    assert_eq!(selected.sbr[0].bits, 103..208);
    assert_eq!(selected.sbr[0].bits, selected.sbr[1].bits);
    check(selected.pcm[2 * 1057], 1805);
    check(selected.pcm[2 * 1057 + 1], 1754);
    assert_eq!(decode(&mut d, stop), decode(&mut control, stop));
}

#[test]
fn an_invalid_scale_cannot_commit_a_new_core_or_change_the_qmf_state() {
    let mut d = decoder(CONFIG);
    let mut reference = decoder(CONFIG);
    let initial = decode(&mut d, START);
    assert_eq!(initial, decode(&mut reference, START));
    let err = d
        .decode(Bytes::from_static(&[
            0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x1f, 0xe3, 0xa0, 0x0b, 0xb2, 0x90, 0x02,
        ]))
        .err()
        .unwrap();
    assert!(matches!(
        err,
        DecodeError::SbrScale {
            bit: 47,
            channel: 0,
            kind: SbrScaleKind::Envelope,
            row: 0,
            band: 1,
            value: 128
        }
    ));
    assert!(err.diagnostic().is_some());
    assert_eq!(decode(&mut d, REUSE), decode(&mut reference, REUSE));
    d.reset();
    assert!(matches!(
        d.decode_pcm(Bytes::from_static(REUSE)),
        Err(DecodeError::MissingHistory { .. })
    ));
    assert_eq!(decode(&mut d, START), initial);
}

#[test]
fn embedded_frames_prime_the_qmf_bank_and_rollback_with_the_outer_frame() {
    let mut d = decoder(&[0x1b, 0x08, 0xe6, 0, 0x05, 0x90]);
    let mut reference = decoder(CONFIG);
    decode(&mut reference, START);
    let expected = decode(&mut reference, REUSE);
    let bad = Bytes::from_static(&[
        0xc2, 0x40, 0x20, 0x01, 0xf1, 0x48, 0x01, 0x04, 0x9e, 0x36, 0xd0, 0x40, 0, 0x32, 0x3a, 0,
        0xbb, 0x29, 0, 0x25, 0x20, 0x04, 0x12, 0x78, 0xdb, 0x41, 0, 0x07, 0xf8, 0xe8, 0x02, 0xec,
        0xa4, 0, 0x80,
    ]);
    assert!(matches!(
        d.decode_pcm(bad),
        Err(DecodeError::SbrScale { bit: 201, .. })
    ));
    assert!(d.history.is_none());
    let bytes = Bytes::from_static(&[
        0x42, 0x40, 0x20, 0x01, 0xf1, 0x48, 0x01, 0x04, 0x9e, 0x36, 0xd0, 0x40, 0, 0x32, 0x3a, 0,
        0xbb, 0x29, 0, 0x25, 0x20, 0x05, 0xf4, 0x5c, 0x07, 0, 0, 0, 0, 0, 0,
    ]);
    let output = d.decode(bytes.clone()).unwrap();
    assert_eq!(output.pcm, expected);
    assert_eq!(output.sbr.len(), 1);
    assert_eq!(output.sbr[0].bits, 192..245);
    assert_eq!(output.sbr[0].header, SbrHeaderSource::PreviousFrame);
    d.reset();
    assert_eq!(d.decode_pcm(bytes).unwrap(), expected);
}

const SHAPING: &[u8] = &[0x1b, 0x08, 0x02, 0x59, 0];

#[test]
fn inter_tes_scales_the_adjusted_high_bands_but_keeps_the_added_tones() {
    use crate::usac_frame::InterTesMode::*;
    let plain = decode(&mut decoder(CONFIG), START);
    // Same spectrum, three tones and unchanged envelope levels. Only the
    // shaping flag and its optional two-bit mode vary between these AUs.
    let absent = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x05, 0xd9, 0x48, 0x01,
    ];
    let mut packet = [
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x11, 0x76, 0x52, 0, 0x40,
    ];
    assert_eq!(decode(&mut decoder(SHAPING), absent), plain);
    for (flag_and_mode, mode, expected) in [
        (0x11, Gamma0, 64),
        (0x15, Gamma1, 22),
        (0x19, Gamma2, 15),
        (0x1d, Gamma4, 8),
    ] {
        packet[11] = flag_and_mode;
        let out = decoder(SHAPING)
            .decode(Bytes::copy_from_slice(&packet))
            .unwrap();
        assert_eq!(out.sbr[0].envelopes[0].source.inter_tes(), Some(mode));
        assert_eq!(out.pcm, decode(&mut decoder(SHAPING), &packet));
        assert_eq!(out.pcm == plain, mode == Gamma0);
        check(out.pcm[959], expected);
    }
}

#[test]
fn changing_only_the_shaping_modes_swaps_the_coupled_outputs() {
    // Same nonzero FD spectrum, unpanned envelope and noise, identical tones.
    let mut au = [
        0x85, 0x20, 0x04, 0x12, 0x78, 0xdb, 0x52, 0, 0x41, 0x27, 0x8d, 0xb0, 0x18, 0, 0x06, 0,
        0x01, 0x54, 0x0c, 0x01, 0xcc, 0x30, 0, 0x18, 0, 0,
    ];
    let config = &[0x1b, 0x10, 0x22, 0x59, 0];
    let left = decode(&mut decoder(config), &au);
    // Swap Gamma1 and Gamma4 without changing the shared frequency grid.
    au[17] = 0xd4;
    au[20] = 0x4c;
    let right = decode(&mut decoder(config), &au);
    check(left[2 * 959], 19);
    check(left[2 * 959 + 1], 8);
    assert_eq!(left.len(), 2 * 2048);
    assert_eq!(right.len(), left.len());
    let (left, _) = left.as_chunks::<2>();
    let (right, _) = right.as_chunks::<2>();
    for (&[l, r], &swapped) in left.iter().zip(right) {
        assert_eq!(swapped, [r, l]);
    }
}

#[test]
fn all_eight_fixed_envelopes_keep_their_own_shaping_through_the_qmf_tail() {
    use crate::usac_frame::InterTesMode::*;
    // FIXFIX 11, low resolution, eight absolute envelopes, two noise floors.
    let au = [
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x04, 0xc0, 0, 0x03, 0x23, 0xa0, 0x01, 0x91, 0xd0,
        0x08, 0x32, 0x3a, 0x01, 0x46, 0x47, 0x40, 0x30, 0xc8, 0xe8, 0x07, 0x19, 0x1d, 0, 0xc3,
        0x23, 0xa0, 0x14, 0x64, 0x74, 0x03, 0xae, 0xc5, 0xd9, 0x48, 0x01,
    ];
    let mut d = decoder(SHAPING);
    let out = d.decode(Bytes::copy_from_slice(&au)).unwrap();
    let envelopes = &out.sbr[0].envelopes;
    let modes = [
        None,
        Some(Gamma0),
        Some(Gamma1),
        Some(Gamma2),
        Some(Gamma4),
        Some(Gamma2),
        Some(Gamma1),
        Some(Gamma4),
    ];
    assert_eq!(envelopes.len(), modes.len());
    for (i, (e, mode)) in envelopes.iter().zip(modes).enumerate() {
        assert_eq!(e.slots, i * 4..(i + 1) * 4);
        assert_eq!(e.source.inter_tes(), mode);
    }
    check(out.pcm[957], -20);
    check(out.pcm[1088], -156);
    let next = decode(&mut d, &au);
    // Only the last mode changes, from Gamma4 to Gamma0. Compare the
    // signed difference in the synthesis tail against the two FDK outputs.
    let mut control = decoder(SHAPING);
    let mut last_zero = au;
    last_zero[35] = 0x02;
    last_zero[36] = 0x2e;
    decode(&mut control, &last_zero);
    let other = decode(&mut control, &au);
    check(other[192] - next[192], 701 - 689);
}

#[test]
fn shaping_modes_belong_to_each_channel_across_a_coupling_change() {
    use crate::usac_frame::InterTesMode::*;
    let mut pair = decoder(&[0x1b, 0x10, 0x22, 0x59, 0]);
    // Silent cores exercise normalization at zero low-band energy.
    for (packet, coupled, modes, expected) in [
        (
            [
                0x80, 0, 0, 0, 0, 0x01, 0x80, 0x01, 0, 0, 0x15, 0x40, 0xc0, 0x1c, 0xc3, 0, 0x01,
                0x80, 0,
            ]
            .as_slice(),
            true,
            [Gamma1, Gamma4],
            -100,
        ),
        (
            &[
                0, 0, 0, 0, 0, 0, 0x01, 0xe0, 0, 0, 0, 0x18, 0, 0x02, 0, 0x60, 0, 0x30, 0, 0,
            ],
            false,
            [Gamma2, Gamma0],
            -20,
        ),
    ] {
        let output = pair.decode(Bytes::from_static(packet)).unwrap();
        assert_eq!(output.sbr.len(), 2);
        for (ch, mode) in output.sbr.iter().zip(modes) {
            assert_eq!(ch.coupled, coupled);
            assert_eq!(ch.envelopes[0].source.inter_tes(), Some(mode));
        }
        check(output.pcm[1477], expected);
        assert!(output.pcm.iter().all(|x| x.is_finite()));
    }
}

#[test]
fn preprocessing_follows_info_updates_independently_of_the_header() {
    // Identical FD cores with an arithmetic reset, constant envelope and
    // three tones. The info-only updates do not replace the default header.
    let mut update = [
        0x14, 0x80, 0x18, 0x24, 0xf1, 0xb6, 0xa1, 0, 0, 0x32, 0x3a, 0, 0xbb, 0x29, 0, 0x20,
    ];
    let reuse = &[
        0x14, 0x80, 0x18, 0x24, 0xf1, 0xb6, 0, 0, 0x19, 0x1d, 0, 0x5d, 0x94, 0x80, 0x10,
    ];
    let mut d = decoder(CONFIG);
    let first = d.decode(Bytes::from_static(START)).unwrap();
    assert!(!first.sbr[0].preprocessing);
    for enabled in [true, false] {
        if !enabled {
            update[6] = 0xa0;
        }
        for (i, frame) in [update.as_slice(), reuse.as_slice()]
            .into_iter()
            .enumerate()
        {
            let output = d.decode(Bytes::copy_from_slice(frame)).unwrap();
            let evidence = &output.sbr[0];
            assert_eq!(evidence.header, SbrHeaderSource::PreviousFrame);
            assert_eq!(evidence.preprocessing, enabled);
            let (sample, expected) = if enabled {
                [(949, 1665), (203, 1519)][i]
            } else {
                [(307, 1734), (189, 1490)][i]
            };
            check(output.pcm[sample], expected);
        }
    }
}

#[test]
fn changing_preprocessing_preserves_the_six_carried_slots() {
    // FIXVAR extends to slot 38. VARFIX starts at slot 6 of the next
    // block. Only the second frame's SBR info differs between runs.
    let first = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x0d, 0xc0, 0, 0x64, 0x74, 0x01, 0x76, 0x52, 0, 0x40,
    ];
    let second = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x06, 0xc0, 0, 0x64, 0x74, 0x01, 0x76, 0x52, 0, 0x40,
    ];
    let mut enabled = *second;
    enabled[6] |= 0x08;
    let mut switched = decoder(CONFIG);
    let mut steady = decoder(CONFIG);
    assert_eq!(decode(&mut switched, first), decode(&mut steady, first));
    let off = decode(&mut switched, second);
    let on = decode(&mut steady, &enabled);
    assert_eq!(&off[..6 * 64], &on[..6 * 64]);
    check(off[628], 1407);
    check(off[949], 1679);
    check(on[949], 1664);
}

#[test]
fn coupled_preprocessing_uses_each_channels_own_low_bands() {
    // Shared timing and balanced levels. Move the only nonzero FD core
    // between the two channels. The other side still has noise and a tone.
    let left = &[
        0x85, 0x20, 0x04, 0x12, 0x78, 0xdb, 0, 0, 0, 0xe0, 0, 0x40, 0, 0x02, 0x81, 0x80, 0x0c,
        0x30, 0, 0x18, 0, 0,
    ];
    let right = &[
        0x80, 0, 0x01, 0x48, 0x01, 0x04, 0x9e, 0x36, 0xc0, 0xe0, 0, 0x40, 0, 0x02, 0x81, 0x80,
        0x0c, 0x30, 0, 0x18, 0, 0,
    ];
    let pair = &[0x1b, 0x10, 0x20, 0x59, 0];
    let active = decode(&mut decoder(pair), left);
    let swapped = decode(&mut decoder(pair), right);
    let mut disabled = *left;
    disabled[9] &= !0x80;
    let bypass = decode(&mut decoder(pair), &disabled);
    check(active[2 * 893], -30);
    check(bypass[2 * 893], 85);
    assert_eq!(active.len(), 2 * 2048);
    assert_eq!(active.len(), swapped.len());
    assert_eq!(active.len(), bypass.len());
    let (active, _) = active.as_chunks::<2>();
    let (swapped, _) = swapped.as_chunks::<2>();
    let (bypass, _) = bypass.as_chunks::<2>();
    for ((&[l, r], &other), &dry) in active.iter().zip(swapped).zip(bypass) {
        assert_eq!(other, [r, l]);
        assert_eq!(r, dry[1]);
    }
}

#[test]
fn preprocessing_combines_with_a_crossover_change_and_with_inter_tes() {
    let mut d = decoder(CONFIG);
    let on = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x0c, 0, 0x03, 0x23, 0xa0, 0x0b, 0xb2, 0x90, 0x02,
    ];
    check(decode(&mut d, on)[959], 58);
    let raised = d
        .decode(Bytes::from_static(&[
            0x14, 0x80, 0x17, 0xd1, 0x72, 0x94, 0, 0x03, 0, 0x01, 0x60,
        ]))
        .unwrap();
    assert_eq!(raised.sbr[0].kx, 15);
    assert!(raised.sbr[0].preprocessing);
    check(raised.pcm[949], 1645);
    let both = decoder(SHAPING)
        .decode(Bytes::from_static(&[
            0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x0c, 0, 0x03, 0x23, 0xa0, 0x1d, 0x76, 0x52, 0,
            0x40,
        ]))
        .unwrap();
    assert!(both.sbr[0].preprocessing);
    assert_eq!(
        both.sbr[0].envelopes[0].source.inter_tes(),
        Some(crate::usac_frame::InterTesMode::Gamma4)
    );
    check(both.pcm[959], 5);
}

#[test]
fn inactive_pvc_and_shaping_leave_conventional_replication_unchanged() {
    let mut d = decoder(&[0x1b, 0x08, 0x03, 0x59, 0]);
    let mut reference = decoder(CONFIG);
    assert_eq!(
        decode(
            &mut d,
            &[
                0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x01, 0, 0, 0xc8, 0xe8, 0x01, 0x76, 0x52, 0,
                0x40
            ]
        ),
        decode(&mut reference, START)
    );
    assert_eq!(decode(&mut d, REUSE), decode(&mut reference, REUSE));
}

const HBE: &[u8] = &[0x1b, 0x08, 0x04, 0x59, 0];
const HELD: &[u8] = &[
    0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x06, 0, 0x01, 0x91, 0xd0, 0x05, 0xd9, 0x48, 0x01,
];
const FOLLOW: &[u8] = &[0x14, 0x80, 0x17, 0xd1, 0x71, 0x0e, 0, 0, 0, 0, 0, 0];

#[test]
fn conventional_patching_with_hbe_uses_the_previous_overlapped_core() {
    let mut d = decoder(HBE);
    let mut plain = decoder(HBE);
    let first = d.decode(Bytes::from_static(HELD)).unwrap();
    assert_eq!(first.sbr[0].low_band_input, LowBandInput::StartupSilence);
    // The low bands start silent. Tones and noise still come from this AU.
    check(first.pcm[1477], -6);
    assert_eq!(first.pcm, decode(&mut plain, HELD));
    let second = d.decode(Bytes::from_static(FOLLOW)).unwrap();
    let LowBandInput::Delayed(ref owner) = second.sbr[0].low_band_input else {
        panic!()
    };
    assert_eq!(owner.inputs_back, 1);
    assert_eq!(owner.bits, first.channels[0].bits);
    assert_eq!(second.sbr[0].bits, 38..92);
    assert_eq!(second.pcm, decode(&mut plain, FOLLOW));
    check(second.pcm[1477], -509);
    check(second.pcm[2047], 169);
    // Independence resets arithmetic coding, not the filterbank delay.
    check(decode(&mut d, HELD)[1023], 1701);
    check(decode(&mut d, FOLLOW)[1477], -626);
    d.reset();
    assert_eq!(decode(&mut d, HELD), first.pcm);
}

#[test]
fn playback_holds_the_same_analysis_and_origin_as_measurement() {
    let mut playback = decoder(HBE);
    let mut measured = decoder(HBE);
    let first = measured.decode(Bytes::from_static(HELD)).unwrap();
    assert_eq!(decode(&mut playback, HELD), first.pcm);
    let mut owner = first.channels[0].bits.clone();
    for selected in [FOLLOW, HELD, FOLLOW] {
        let frame = playback.decode(Bytes::from_static(selected)).unwrap();
        let reference = measured.decode(Bytes::from_static(selected)).unwrap();
        assert_eq!(frame.pcm, reference.pcm);
        assert_eq!(frame.sbr, reference.sbr);
        assert_eq!(
            frame.sbr[0].low_band_input,
            LowBandInput::Delayed(crate::decode::WindowInput {
                inputs_back: 1,
                bits: owner,
            })
        );
        owner = frame.channels[0].bits.clone();
    }
}

#[test]
fn eight_to_three_delays_the_768_sample_core_for_conventional_hbe_patches() {
    let mut d = decoder(&[0x1a, 0x08, 0x04, 0x59, 0]);
    let first = d.decode(Bytes::from_static(HELD)).unwrap();
    assert_eq!(first.sbr[0].low_band_input, LowBandInput::StartupSilence);
    assert_eq!(fd_evidence(&first.channels[0]).spectrum.len(), 768);
    check(first.pcm[1477], -6);
    let second = d.decode(Bytes::from_static(FOLLOW)).unwrap();
    let LowBandInput::Delayed(ref owner) = second.sbr[0].low_band_input else {
        panic!()
    };
    assert_eq!(owner.inputs_back, 1);
    assert_eq!(owner.bits, first.channels[0].bits);
    check(second.pcm[1477], -676);
    check(decode(&mut d, HELD)[1477], 1977);
}

#[test]
fn only_the_element_declaring_harmonic_sbr_delays_its_core() {
    // The SCE declares HBE. Its neighbouring CPE uses ordinary SBR.
    let mut group = decoder(&[0x1b, 0x18, 0x84, 0x59, 0x10, 0x2c, 0x80]);
    let mut mono = decoder(HBE);
    let mut stereo = decoder(&[0x1b, 0x10, 0x20, 0x59, 0]);
    let packet = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x06, 0, 0x01, 0x91, 0xd0, 0x05, 0xd9, 0x48, 0x01, 0,
        0, 0, 0, 0, 0x03, 0, 0x02, 0, 0, 0x14, 0x0c, 0, 0x61, 0x80, 0, 0xc0, 0, 0,
    ];
    let pair = &[
        0x80, 0, 0, 0, 0, 0x01, 0x80, 0x01, 0, 0, 0x0a, 0x06, 0, 0x30, 0xc0, 0, 0x60, 0, 0,
    ];
    for index in 0..2 {
        let output = group.decode(Bytes::from_static(packet)).unwrap();
        let single = mono.decode(Bytes::from_static(HELD)).unwrap();
        let channels = decode(&mut stereo, pair);
        assert_eq!(output.channels.len(), 3);
        assert_eq!(output.sbr[0].low_band_input, single.sbr[0].low_band_input);
        assert!(
            output.sbr[1..]
                .iter()
                .all(|ch| ch.low_band_input == LowBandInput::Current)
        );
        assert_eq!(output.pcm.len(), 2048 * 3);
        for (i, frame) in output.pcm.as_chunks::<3>().0.iter().enumerate() {
            assert_eq!(frame[0], single.pcm[i], "AU {index}, sample {i}");
            assert_eq!(&frame[1..], &channels[2 * i..2 * i + 2]);
        }
    }
}

#[test]
fn failed_extension_cannot_replace_the_held_input() {
    let mut d = decoder(HBE);
    let mut reference = decoder(HBE);
    assert_eq!(decode(&mut d, HELD), decode(&mut reference, HELD));
    let harmonic = Bytes::from_static(&[0x14, 0x80, 0x17, 0xd1, 0x70, 0x03, 0x80, 0, 0, 0, 0, 0]);
    assert!(matches!(
        d.decode_pcm(harmonic.slice(..harmonic.len() - 2)),
        Err(DecodeError::Syntax(_))
    ));
    let bad_scale = Bytes::from_static(&[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x06, 0, 0x0f, 0xf1, 0xd0, 0x05, 0xd9, 0x48, 0x01,
    ]);
    assert!(matches!(
        d.decode(bad_scale),
        Err(DecodeError::SbrScale { bit: 47, .. })
    ));
    assert_eq!(decode(&mut d, FOLLOW), decode(&mut reference, FOLLOW));
}

#[test]
fn qmf_harmonics_follow_pitch_and_keep_history_across_conventional_frames() {
    // Same six independent AUs at all three ratios. libxaac S16
    // checkpoints at a transposed transient and its overlap on return
    // to conventional SBR. Both the signal and pitch change.
    let frames: [&[u8]; 6] = [
        HELD,
        &[
            0x93, 0xe0, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0xa4, 0, 0, 0xc8, 0xe8, 0x02, 0xec, 0xa4, 0,
            0x80,
        ],
        &[
            0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0, 0x64, 0x74, 0x01, 0x76, 0x52, 0, 0x40,
        ],
        &[
            0x93, 0xe0, 0x10, 0x49, 0xe3, 0x6d, 0x06, 0, 0x01, 0x91, 0xd0, 0x05, 0xd9, 0x48, 0x01,
        ],
        &[
            0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0xd0, 0, 0, 0xc8, 0xe8, 0x02, 0xec, 0xa4, 0,
            0x80,
        ],
        &[
            0x93, 0xe0, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0x94, 0, 0, 0xc8, 0xe8, 0x02, 0xec, 0xa4, 0,
            0x80,
        ],
    ];
    let pitches = [
        None,
        Some(Some(36)),
        Some(None),
        None,
        Some(Some(80)),
        Some(Some(20)),
    ];
    let dual = &[13, 26, 37, 45][..];
    let points = [960, 960, 131, 1091, 323];
    for (config, edges, samples, expected) in [
        (HBE, dual, points, [26, 1625, 1043, 1702, 1201]),
        (
            &[0x1a, 0x08, 4, 0x59, 0],
            dual,
            points,
            [14, 2175, 1387, 2262, 1592],
        ),
        (
            &[0x0c, 0x08, 4, 0x89, 0],
            &[11, 22, 32, 38],
            [1471, 1117, 91, 1756, 476],
            [-68, 1573, 1167, 1670, 1126],
        ),
    ] {
        let mut detailed = decoder(config);
        let mut playback = decoder(config);
        for (i, (au, pitch)) in frames.into_iter().zip(pitches).enumerate() {
            let out = detailed.decode(Bytes::from_static(au)).unwrap();
            assert_eq!(out.pcm, decode(&mut playback, au));
            match &out.sbr[0].patches {
                SbrPatches::Conventional(_) => assert_eq!(pitch, None),
                SbrPatches::Harmonic {
                    borders,
                    pitch_in_bins,
                } => {
                    assert_eq!(borders.as_slice(), edges);
                    assert_eq!(Some(*pitch_in_bins), pitch);
                }
            }
            if i > 0 {
                let sample = samples[i - 1];
                let actual = out.pcm[sample] * 32768.;
                assert!(
                    (actual - expected[i - 1] as f32).abs() < 3.0,
                    "AU {i}: {actual}"
                );
            }
        }
        detailed.reset();
        assert_eq!(
            decode(&mut detailed, frames[1]),
            decode(&mut decoder(config), frames[1])
        );
    }
}

const QUAD_HBE: &[u8] = &[0x0c, 0x08, 4, 0x9d, 0];
const QUAD_HBE_FRAMES: [&[u8]; 4] = [
    &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0xb0, 0, 0, 0x50, 0, 0, 0x80, 0,
    ],
    &[
        0x93, 0xe0, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0xbc, 0, 0, 0x50, 0, 0, 0x80, 0,
    ],
    &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0, 0x28, 0, 0, 0x40, 0,
    ],
    &[
        0x93, 0xe0, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0xd0, 0, 0, 0x50, 0, 0, 0x80, 0,
    ],
];

#[test]
fn quad_rate_repeats_the_highest_order_before_adjusting_the_envelopes() {
    // 88.2 kHz. The first two AUs signal pitch, followed by unpitched
    // and pitched transposition. libxaac S16 checkpoints exercise both
    // repeated intervals, after accounting for the one-frame delay.
    let mut d = decoder(QUAD_HBE);
    for (i, au) in QUAD_HBE_FRAMES.into_iter().enumerate() {
        let output = d.decode(Bytes::from_static(au)).unwrap();
        let SbrPatches::Harmonic { borders, .. } = &output.sbr[0].patches else {
            panic!("missing harmonic plan")
        };
        assert_eq!(borders.as_slice(), &[12, 24, 35, 48, 58, 64]);
        assert_eq!(output.pcm.len(), 4096);
        if i > 0 {
            let (at, expected) = [(4033, 922.), (1345, 1406.), (3906, 828.)][i - 1];
            let actual = output.pcm[at] * 32768.;
            assert!((actual - expected).abs() < 3., "AU {i}: {actual}");
        }
    }
}

#[test]
fn repeated_bands_use_the_target_inverse_filter_strength() {
    // Noise bands 29..43 and 43..64 straddle the copy from 35..48.
    // Set just one of these two invf modes to High. The unpitched
    // frame omits seven pitch bits. Check the same three PCM positions
    // as the all-Off case against libxaac, in signed 16-bit units.
    for (pitched, unpitched, expected) in [
        (0x06, 0x03, [854., 1474., 902.]),
        (0x18, 0x0c, [886., 1444., 864.]),
    ] {
        let mut d = decoder(QUAD_HBE);
        for (i, au) in QUAD_HBE_FRAMES.into_iter().enumerate() {
            let mut data = au.to_vec();
            if i == 2 {
                data[8] |= unpitched;
            } else {
                data[9] |= pitched;
            }
            let output = d.decode(Bytes::from(data)).unwrap();
            if i > 0 {
                let at = [4033, 1345, 3906][i - 1];
                let actual = output.pcm[at] * 32768.;
                assert!((actual - expected[i - 1]).abs() < 8., "AU {i}: {actual}");
            }
        }
    }
}

#[test]
fn quad_rate_replays_both_half_frames_when_the_header_changes() {
    // libxaac S16. Switch 12..64 to 12..49 or 11..49 and change pitch
    // from 60 to 48. Both the older half-frame and its successor matter.
    for (change, at, expected) in [
        (
            &[
                0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x02, 0x6c, 0x2c, 0, 0, 0x50, 0, 0x02, 0,
            ],
            1345,
            1481,
        ),
        (
            &[
                0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x02, 0x2c, 0x2c, 0, 0, 0x50, 0, 0x02, 0,
            ],
            1234,
            1637,
        ),
    ] {
        let mut d = decoder(QUAD_HBE);
        for au in &QUAD_HBE_FRAMES[..2] {
            decode(&mut d, au);
        }
        check(decode(&mut d, change)[at], expected);
    }
}

#[test]
fn a_grid_change_rebuilds_the_held_overlap_with_its_own_pitch() {
    let first = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0xa4, 0, 0, 0xd0, 0, 0x20, 0,
    ];
    let second = &[
        0x93, 0xe0, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0xa4, 0, 0, 0xd0, 0, 0x20, 0,
    ];
    // Both change the high border. Only the latter also moves k_x.
    // libxaac S16 checkpoints at the exposed overlap transient.
    for (change, expected) in [
        (
            &[
                0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x01, 0x60, 0x29, 0, 0, 0xd0, 0, 0x20, 0,
            ],
            1491,
        ),
        (
            &[
                0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x01, 0xa4, 0x29, 0, 0, 0xd0, 0, 0x20, 0,
            ],
            1492,
        ),
    ] {
        let mut clean = decoder(HBE);
        let mut d = decoder(HBE);
        for au in [first, second] {
            assert_eq!(decode(&mut d, au), decode(&mut clean, au));
        }
        assert!(matches!(
            d.decode_pcm(Bytes::from_static(&change[..10])),
            Err(DecodeError::Syntax(_))
        ));
        let out = d.decode(Bytes::from_static(change)).unwrap();
        assert_eq!(out.pcm, decode(&mut clean, change));
        check(out.pcm[707], expected);
    }
}

#[test]
fn patching_follows_the_shared_or_individual_grids() {
    let pair = &[0x1b, 0x10, 0x24, 0x59, 0];
    // Distinct nonzero cores. Switch grid ownership in the same run.
    let frames: [&[u8]; 5] = [
        &[
            0x85, 0x20, 0x04, 0x12, 0x78, 0xdb, 0x4d, 0x80, 0x41, 0x27, 0x8d, 0xb0, 0x18, 0, 0x02,
            0x90, 0, 0x1a, 0x12, 0xd0, 0x07, 0x64, 0x10, 0x02, 0x02, 0,
        ],
        &[
            0x85, 0x20, 0x04, 0x12, 0x78, 0xdb, 0x4d, 0x80, 0x41, 0x27, 0x8d, 0xb0, 0x14, 0, 0, 0,
            0x08, 0, 0, 0x30, 0, 0x02, 0x83, 0x06, 0, 0x03, 0, 0,
        ],
        &[
            0x85, 0x20, 0x04, 0x12, 0x78, 0xdb, 0x4d, 0x80, 0x41, 0x27, 0x8d, 0xb0, 0x10, 0x80, 0,
            0, 0x08, 0, 0, 0x30, 0, 0x02, 0x83, 0x06, 0, 0x03, 0, 0,
        ],
        &[
            0x85, 0x20, 0x04, 0x12, 0x78, 0xdb, 0x4d, 0x80, 0x41, 0x27, 0x8d, 0xb0, 0x1c, 0, 0x0a,
            0x40, 0, 0x68, 0x4b, 0x40, 0x1d, 0x90, 0x40, 0x08, 0x08, 0,
        ],
        &[
            0x85, 0x20, 0x04, 0x12, 0x78, 0xdb, 0x4d, 0x80, 0x41, 0x27, 0x8d, 0xb0, 0x16, 0, 0, 0,
            0x20, 0, 0, 0xc0, 0, 0x0a, 0x0c, 0x18, 0, 0x0c, 0, 0,
        ],
    ];
    let choices = [
        [true, true],
        [false, true],
        [true, false],
        [false, false],
        [false, false],
    ];
    // FDK S16 at startup, libxaac S16 after switching.
    let expected = [
        [416, -69],
        [-619, -127],
        [735, 213],
        [1653, 178],
        [1019, 211],
    ];
    let mut d = decoder(pair);
    let mut plain = decoder(pair);
    for (i, packet) in frames.into_iter().enumerate() {
        let frame = d.decode(Bytes::from_static(packet)).unwrap();
        assert_eq!(frame.pcm, decode(&mut plain, packet));
        assert_eq!(frame.sbr.len(), 2);
        for (side, e) in frame.sbr.iter().enumerate() {
            assert_eq!(e.coupled, matches!(i, 0 | 3));
            assert_eq!(
                matches!(e.patches, SbrPatches::Harmonic { .. }),
                choices[i][side]
            );
            if i == 0 {
                assert_eq!(e.low_band_input, LowBandInput::StartupSilence);
            } else {
                let LowBandInput::Delayed(ref owner) = e.low_band_input else {
                    panic!()
                };
                assert_eq!(owner.inputs_back, 1);
                assert_eq!(owner.bits, frame.channels[side].bits);
            }
            let sample = frame.pcm[2 * 1477 + side] * 32768.;
            assert!(
                (sample - expected[i][side] as f32).abs() < 3.,
                "AU {i} channel {side}: {sample}"
            );
        }
    }
    let coupled = decode(
        &mut decoder(pair),
        &[
            0x80, 0, 0, 0, 0, 0x01, 0xc0, 0, 0xa4, 0, 0x06, 0x84, 0xb4, 0x01, 0xd9, 0x04, 0, 0x80,
            0x80, 0,
        ],
    );
    check(coupled[577], 47);
    check(coupled[1796], -283);
    let separate = decode(
        &mut decoder(pair),
        &[
            0x80, 0, 0, 0, 0, 0x01, 0x60, 0, 0, 0x02, 0, 0, 0x0c, 0, 0, 0xa0, 0xc1, 0x80, 0, 0xc0,
            0, 0,
        ],
    );
    check(separate[577], 13);
    check(separate[1796], 56);
}

#[test]
fn four_to_one_renders_both_halves_and_commits_only_complete_frames() {
    // 88.2 kHz output. The same syntax codes as START/REUSE select
    // a different master table at the quad-rate sampling frequency.
    let config = &[0x0c, 0x08, 0, 0x89, 0];
    let mut d = decoder(config);
    let mut plain = decoder(config);
    let first = d.decode(Bytes::from_static(START)).unwrap();
    assert_eq!(fd_evidence(&first.channels[0]).spectrum.len(), 1024);
    assert_eq!(first.pcm.len(), 4096);
    assert_eq!(first.pcm, decode(&mut plain, START));
    assert_eq!(first.sbr[0].frame_slots, 64);
    assert_eq!(first.sbr[0].envelopes[0].slots, 0..64);
    check(first.pcm[1477], -81);
    check(first.pcm[4091], 930);
    assert!(d.decode_pcm(Bytes::from_static(&REUSE[..6])).is_err());
    let second = d.decode(Bytes::from_static(REUSE)).unwrap();
    assert_eq!(second.pcm, decode(&mut plain, REUSE));
    check(second.pcm[1788], 1774);
    check(second.pcm[4095], 1041);
    d.reset();
    assert_eq!(decode(&mut d, START), first.pcm);
}

#[test]
fn four_to_one_accepts_six_patches_and_reports_seven_at_the_extension() {
    // 48 kHz. A silent FD core leaves the transmitted noise and tones.
    const CONFIG: &[u8] = &[0x1c, 0x08, 0, 0x59, 0];
    const SIX: &[u8] = &[
        0x80, 0, 0x04, 0x10, 0, 0x28, 0x8e, 0x80, 0x2e, 0xca, 0x40, 0x08,
    ];
    const REUSE: &[u8] = &[0, 0, 0, 0x18, 0, 0, 0, 0, 0, 0];
    let mut d = decoder(CONFIG);
    let first = decode(&mut d, SIX);
    check(first[512], -704);
    check(first[4095], -738);

    let check_limit = |err: DecodeError| {
        assert!(matches!(
            err,
            DecodeError::Limit(SynthesisLimit::Unsupported {
                bit: 21,
                tool: UnsupportedTool::SbrPatchCount { limit: 6 }
            })
        ));
        assert_eq!(err.diagnostic().unwrap().code(), "aac.usac.sbr_patch_limit");
    };
    // An in-band 7/13 header must not replace the previous 5/9 plan on error.
    check_limit(
        d.decode_pcm(Bytes::from_static(&[
            0x80, 0, 0x04, 0x07, 0xd0, 0, 0, 0xb4, 0, 0, 0x16, 0,
        ]))
        .unwrap_err(),
    );
    let next = decode(&mut d, REUSE);
    let mut uninterrupted = decoder(CONFIG);
    decode(&mut uninterrupted, SIX);
    assert_eq!(next, decode(&mut uninterrupted, REUSE));
    check(next[577], 890);
    check(next[4095], 620);

    let mut cold = decoder(&[0x1c, 0x08, 0, 0x7d, 0]);
    check_limit(
        cold.decode_pcm(Bytes::from_static(&[
            0x80, 0, 0x04, 0x10, 0, 0x02, 0xd0, 0, 0, 0x58, 0,
        ]))
        .unwrap_err(),
    );
    assert!(cold.history.is_none());
}

#[test]
fn quad_rate_fixvar_carries_twelve_rows_across_a_preprocessing_change() {
    let config = &[0x0c, 0x08, 0, 0x89, 0];
    let first = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x0d, 0xc0, 0, 0x64, 0x74, 0x01, 0x76, 0x52, 0, 0x40,
    ];
    let second = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x06, 0xc0, 0, 0x64, 0x74, 0x01, 0x76, 0x52, 0, 0x40,
    ];
    let mut enabled = *second;
    enabled[6] |= 0x08;
    let mut switched = decoder(config);
    let mut steady = decoder(config);
    let lead = switched.decode(Bytes::from_static(first)).unwrap();
    assert_eq!(lead.sbr[0].envelopes[0].slots, 0..76);
    assert_eq!(lead.pcm, decode(&mut steady, first));
    let off = switched.decode(Bytes::from_static(second)).unwrap();
    assert_eq!(off.sbr[0].envelopes[0].slots, 12..64);
    let on = decode(&mut steady, &enabled);
    assert_eq!(&off.pcm[..12 * 64], &on[..12 * 64]);
    check(off.pcm[512], 1328);
    check(off.pcm[1297], 1639);
    check(on[1297], 1634);
}

#[test]
fn configuration_rejects_spatial_rendering_before_decoding() {
    let cfg = UsacConfig::decode_exact(&[0x1b, 0x10, 0x24, 0x59, 0x22, 0, 4][..]).unwrap();
    let expected = SynthesisLimit::Mps(StereoConfig::ResidualMonoSbr);
    assert_eq!(cfg.check_synthesis(), Err(expected));
    assert!(matches!(Decoder::try_new(&cfg), Err(DecodeError::Limit(limit)) if limit == expected));
}
