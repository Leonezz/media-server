//! Natural-order reference vectors. The arithmetic payloads were
//! encoded with libxaac 2fbadd5. FDK AAC 2.0.3 supplies the signed
//! 16-bit checkpoints with limiter and DRC disabled.
use super::*;
use crate::usac_frame::SynthesisEntry;

const SCE: &[u8] = &[0x31, 8, 0];
pub(super) const LONG: &[u8] = &[0xc6, 0x45, 0x84, 0x30, 0x0f, 0xdb, 0xfb, 0x00];
pub(super) const TWO_MEDIUM: &[u8] = &[0x46, 0x15, 0x85, 0x1d, 0x84, 0x04, 0x4f, 0xf6, 0xfe, 0xc0];
const MEDIUM_FIRST: &[u8] = &[
    0x44, 0xd5, 0x85, 0x1d, 0x84, 0x06, 0xc2, 0x02, 0x01, 0xfb, 0x7f, 0x60,
];
const MEDIUM_LAST: &[u8] = &[
    0x45, 0xd5, 0x85, 0x1d, 0x84, 0x06, 0xc2, 0x02, 0x01, 0xfb, 0x7f, 0x6c,
];
const FOUR_SHORT: &[u8] = &[
    0x43, 0xd5, 0x85, 0x1d, 0x84, 0x06, 0xc2, 0x03, 0x61, 0x01, 0x00, 0xfd, 0xbf, 0xb6, 0x00,
];
const STOP: &[u8] = &[0x94, 0x98, 0x10, 0x49, 0xe3, 0x6c];

fn checkpoints(pcm: &[f32], expected: [i16; 7]) {
    let n = pcm.len();
    let positions = [
        3 * n / 8 + 1,
        n / 2 - 10,
        n / 2,
        5 * n / 8 - 1,
        3 * n / 4 + 4,
        n - 25,
        n - 1,
    ];
    for (i, want) in positions.into_iter().zip(expected) {
        let actual = pcm[i] * 32768.;
        assert!(
            (actual - f32::from(want)).abs() < 2.1,
            "sample {i}: {actual} vs {want}"
        );
    }
}

#[test]
fn all_five_tcx_schedules_share_noise_and_prediction_on_both_clocks() {
    // Noise-only transforms vary the grouping and LPC address. Then
    // a sparse long block exercises sign, order and gain on coded lines.
    for (cfg, sparse, expected) in [
        (
            &[0x30, 8, 0][..],
            &[
                0x46, 0x75, 0x85, 0x00, 0xdf, 0xe7, 0x7c, 0x50, 0xe7, 0x8f, 0xff, 0xff, 0xd4, 0x22,
                0xb0, 0x36, 0xbf, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
                0xff, 0xff, 0xc9, 0x6c, 0x74, 0xc4, 0xff, 0x60,
            ][..],
            [
                [-1, 20, -101, 156, 26, -57, 10],
                [-228, -108, 53, -38, -142, 74, 282],
                [62, -9, -3, -133, -87, 300, 52],
                [199, 60, 92, -22, -142, 222, 144],
                [63, -90, 153, -10, -69, 75, 271],
                [-115, -163, -225, -199, -68, -330, 2],
                [-854, -146, -221, 1117, 1771, 2142, 2207],
                [959, 1116, 1180, 1992, 2519, 2253, 2209],
            ],
        ),
        (
            SCE,
            &[
                0x46, 0x75, 0x85, 0x00, 0xdf, 0xe7, 0x7c, 0x50, 0xe7, 0x8f, 0xff, 0xff, 0xff, 0x90,
                0x96, 0x06, 0x74, 0x9f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
                0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, 0xa5, 0xf7, 0xa6, 0x27, 0xfb, 0x00,
            ][..],
            [
                [2, -121, -88, 142, 0, -53, 93],
                [267, 188, 33, 90, 153, 107, 224],
                [118, 81, 51, 22, 274, -244, 178],
                [-174, 199, 127, -110, 97, 120, 405],
                [-241, 31, -251, 96, -89, -244, 171],
                [-145, -310, -123, -124, 71, -116, -103],
                [-963, -121, -223, 838, 1325, 1619, 1655],
                [720, 848, 884, 1495, 1888, 1681, 1657],
            ],
        ),
    ] {
        let mut d = decoder(cfg);
        let n = d.config().frame_length().core_samples() as usize;
        let mut plain = decoder(cfg);
        let packets = [
            LONG,
            TWO_MEDIUM,
            MEDIUM_FIRST,
            MEDIUM_LAST,
            FOUR_SHORT,
            sparse,
            STOP,
            FIRST,
        ];
        let spans: [&[usize]; 6] = [&[4], &[2, 2], &[2, 1, 1], &[1, 1, 2], &[1, 1, 1, 1], &[4]];
        for (i, (&packet, values)) in packets.iter().zip(expected).enumerate() {
            let decoded = d.decode(Bytes::copy_from_slice(packet)).unwrap();
            assert_eq!(decoded.pcm, decode(&mut plain, packet));
            assert_eq!(decoded.pcm.len(), n);
            checkpoints(&decoded.pcm, values);
            if let Some(durations) = spans.get(i) {
                let CoreEvidence::Lpd(lp) = &decoded.channels[0].core else {
                    panic!()
                };
                assert_eq!(lp.core_pcm, decoded.pcm);
                assert_eq!(lp.blocks.len(), durations.len());
                for (block, &slots) in lp.blocks.iter().zip(*durations) {
                    let LpdBlockEvidence::Tcx { spectrum, gain } = block else {
                        panic!()
                    };
                    assert_eq!(spectrum.len(), slots * n / 4);
                    assert!(gain.is_finite() && *gain > 0.);
                }
            } else if i == 6 {
                let FdInput::Lpd {
                    last: LpdKind::Tcx,
                    prior,
                    core_pcm,
                } = &fd_evidence(&decoded.channels[0]).input
                else {
                    panic!()
                };
                assert_eq!(*core_pcm, decoded.pcm);
                assert_eq!(prior.inputs_back, 1);
            } else {
                assert!(matches!(
                    fd_evidence(&decoded.channels[0]).input,
                    FdInput::Overlap { .. }
                ));
            }
        }
    }
}

#[test]
fn two_channels_keep_their_own_durations_and_noise_signs() {
    let mut d = decoder(&[0x31, 0x10, 0x20]);
    let packet = Bytes::from_static(&[
        0xe3, 0x21, 0x49, 0x18, 0x5f, 0xed, 0xfd, 0x83, 0xc2, 0x92, 0x35, 0x24, 0x0a, 0x92, 0x05,
        0x49, 0x02, 0x17, 0xfb, 0x7f, 0x6f, 0xed, 0x80,
    ]);
    let output = d.decode(packet).unwrap();
    for (i, values) in [
        [2, -58, -24, 308, -70, 28, 204],
        [-1, 35, -65, 12, -1068, 73, -24],
    ]
    .into_iter()
    .enumerate()
    {
        let CoreEvidence::Lpd(lp) = &output.channels[i].core else {
            panic!()
        };
        assert_eq!(lp.blocks.len(), [1, 4][i]);
        assert!(lp.core_pcm.iter().eq(output.pcm.iter().skip(i).step_by(2)));
        checkpoints(&lp.core_pcm, values);
    }
}

#[test]
fn a_dependent_transform_requires_the_prior_filter_even_with_an_entropy_reset() {
    let mut d = decoder(SCE);
    let packet = Bytes::from_static(TWO_MEDIUM);
    let frame =
        UsacFrame::decode_with_exact(packet.clone(), FrameContext::new(d.config())).unwrap();
    assert_eq!(
        frame.synthesis_entry(d.config()),
        Ok(SynthesisEntry::Dependent)
    );
    assert!(matches!(
        d.decode_pcm(packet.clone()),
        Err(DecodeError::MissingHistory { .. })
    ));
    let mut plain = decoder(SCE);
    assert_eq!(decode(&mut d, LONG), decode(&mut plain, LONG));
    assert!(d.decode_pcm(packet.slice(..packet.len() - 1)).is_err());
    assert_eq!(
        d.decode_pcm(packet).unwrap(),
        decode(&mut plain, TWO_MEDIUM)
    );
    d.reset();
    assert_eq!(decode(&mut d, LONG), decode(&mut decoder(SCE), LONG));
}

#[test]
fn entering_tcx_uses_the_actual_slope_and_retains_the_physical_source() {
    let start = &[0x94, 0x88, 0x10, 0x49, 0xe3, 0x6c];
    let kbd = &[0x94, 0x8c, 0x10, 0x49, 0xe3, 0x6c];
    let short = &[
        0x92, 0x90, 0x7b, 0xc0, 0x46, 0xc6, 0x40, 0xf2, 0x14, 0x95, 0x09, 0x5b, 0x9d, 0x9c, 0xed,
        0x6c, 0x67, 0x20,
    ];
    let tcx = &[0xc6, 0x42, 0x92, 0x30, 0xbf, 0xdb, 0xfb, 0x00];
    // Conforming FD-to-LPD boundaries use the sine shape. The KBD
    // robustness vector follows libxaac's sine transition as well.
    for (before, expected) in [
        (&[start.as_slice()][..], [1431, 875, 856, 313, -70, 28, 204]),
        (&[kbd.as_slice()][..], [1430, 874, 855, 313, -70, 28, 203]),
        (
            &[start.as_slice(), short][..],
            [-210, -370, -308, 308, -70, 28, 204],
        ),
    ] {
        let mut d = decoder(SCE);
        let mut previous = None;
        for packet in before {
            previous = Some(d.decode(Bytes::copy_from_slice(packet)).unwrap());
        }
        let out = d.decode(Bytes::copy_from_slice(tcx)).unwrap();
        checkpoints(&out.pcm, expected);
        let CoreEvidence::Lpd(lp) = &out.channels[0].core else {
            panic!()
        };
        let LpdInput::Overlap {
            prior: Some(prior),
            samples,
        } = &lp.input
        else {
            panic!()
        };
        assert_eq!(prior.bits, previous.unwrap().channels[0].bits);
        assert_eq!(prior.inputs_back, 1);
        assert_eq!(samples.len(), 512);
    }
}
