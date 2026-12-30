//! ISO/IEC 23003-3 Table 94. S and M denote short and medium TCX
//! blocks and A is one ACELP division. A medium block occupies two slots.
use super::*;
use wire_codec::{BitWrite, MsbBitWriter};

const ZERO_PAIR: u64 = 0b1111_110_110;
const SCHEDULES: [(u8, &[u8]); 5] = [
    (5, b"SASA"),
    (16, b"MAA"),
    (20, b"AAM"),
    (10, b"ASAS"),
    (0, b"AAAA"),
];

fn packet(n: usize, index: usize, correction: bool, pitch: u64) -> Bytes {
    let (mode, blocks) = SCHEDULES[index];
    let mut prior = index
        .checked_sub(1)
        .and_then(|i| SCHEDULES[i].1.last())
        .copied();
    let first = prior.is_none();
    let switch = |last: u8, next: u8| (last == b'A') != (next == b'A');
    let leading = prior.is_some_and(|last| switch(last, blocks[0])) && correction;
    let mut w = MsbBitWriter::new();
    w.write_bit(first);
    w.write_bit(true); // LPD
    w.write_bits(3, 0).unwrap();
    w.write_bits(5, u64::from(mode)).unwrap();
    w.write_bit(true); // bass filter
    w.write_bit(!first);
    w.write_bit(leading);
    let mut reset = true;
    for (i, &current) in blocks.iter().enumerate() {
        if (i > 0 || leading) && prior.is_some_and(|last| switch(last, current)) {
            w.write_bits(10, 0b10_00000101).unwrap(); // Q2 index 5
            w.write_bits((n / 64 - 1) as u32, 0).unwrap();
        }
        if current == b'A' {
            acelp::division(&mut w, n, None, pitch);
        } else {
            w.write_bits(3, 3).unwrap();
            w.write_bits(7, 82).unwrap();
            // libxaac 2fbadd5: first coefficient 16, all other bins zero.
            if reset {
                if !first {
                    w.write_bit(true);
                }
                w.write_bits(33, 0x01ed_a4d1).unwrap();
                reset = false;
            } else {
                w.write_bits(20, 0x59bb).unwrap();
            }
        }
        prior = Some(current);
    }
    w.write_bits(18, ZERO_PAIR).unwrap();
    if first {
        w.write_bits(11, 1024 | ZERO_PAIR).unwrap();
    }
    w.write_bits(11, 1024 | ZERO_PAIR).unwrap();
    if blocks[0] != b'M' {
        w.write_bits(2, 3).unwrap();
    }
    if !blocks.ends_with(b"M") {
        w.write_bits(3, 0).unwrap();
    }
    w.into_bytes()
}

// AAAS ends in a short transform. A nonzero Q2 vector in every
// FAC group makes the response at the outgoing flank measurable.
fn terminal_short(n: usize) -> Bytes {
    let mut w = MsbBitWriter::new();
    w.write_bits(2, 0b11).unwrap();
    w.write_bits(3, 0).unwrap();
    w.write_bits(5, 8).unwrap(); // AAAS
    w.write_bits(3, 0).unwrap(); // no BPF, previous FD, no leading FAC
    for _ in 0..3 {
        acelp::division(&mut w, n, None, 2);
    }
    for _ in 0..n / 64 {
        w.write_bits(10, 0b10_00000101).unwrap();
    }
    w.write_bits(3, 3).unwrap();
    w.write_bits(7, 105).unwrap();
    w.write_bits(33, 0x01ed_a4d1).unwrap();
    w.write_bits(18, ZERO_PAIR).unwrap();
    w.write_bits(11, 1024 | ZERO_PAIR).unwrap();
    w.write_bits(11, 1024 | ZERO_PAIR).unwrap();
    w.write_bits(5, 0b11000).unwrap();
    w.into_bytes()
}

#[test]
fn short_tcx_does_not_reflect_the_fac_response_into_its_successor() {
    // The FD and TCX successors have different spectra but both must
    // leave the delayed FAC on the speech side of the boundary.
    // FDK AAC 2.0.3 and libxaac 2fbadd5 differ by at most one unit here.
    let stop = &[0x94, 0x98, 0x10, 0x49, 0xe3, 0x6c][..];
    let long = &[0x46, 0x53, 0xd3, 0x00, 0xf6, 0xd2, 0x68, 0x80, 0x7e, 0xc0][..];
    for (n, clock, next, index, expected) in [
        (768, 0x30, stop, 468, 247),
        (1024, 0x31, stop, 628, 288),
        (768, 0x30, long, 468, -190),
        (1024, 0x31, long, 614, 1594),
    ] {
        let mut d = decoder(&[clock, 8, 0]);
        d.decode_pcm(terminal_short(n)).unwrap();
        assert!(d.decode_pcm(Bytes::copy_from_slice(&next[..2])).is_err());
        let frame = d.decode(Bytes::copy_from_slice(next)).unwrap();
        check(frame.pcm[index], expected);
    }
}

#[test]
fn bass_filter_lookahead_stops_before_the_unresolved_transform_flank() {
    // A long lag reaches the outgoing TCX samples before they can
    // receive their next overlap. FDK AAC 2.0.3 and libxaac 2fbadd5
    // agree to within one integer unit at both positions.
    for (n, clock, pos, expected) in [(768, 0x30, 693, -748), (1024, 0x31, 1016, -777)] {
        let mut d = decoder(&[clock, 8, 0]);
        for i in 0..3 {
            d.decode_pcm(packet(n, i, true, 500)).unwrap();
        }
        let pcm = d.decode_pcm(packet(n, 3, true, 500)).unwrap();
        check(pcm[pos], expected);
    }
}

#[test]
fn a_boundary_without_a_correction_still_switches_the_predictor() {
    let config = &[0x31, 8, 0];
    let mut d = decoder(config);
    let mut corrected = decoder(config);
    for i in 0..SCHEDULES.len() {
        let a = d.decode_pcm(packet(1024, i, false, 2)).unwrap();
        let b = corrected.decode_pcm(packet(1024, i, true, 2)).unwrap();
        match i {
            0 => assert_eq!(a, b),
            1 => assert_ne!(a, b),
            _ => assert_eq!(a.len(), 1024),
        }
    }
}

#[test]
fn short_and_medium_transforms_join_speech_inside_and_across_superframes() {
    // Independent FDK AAC 2.0.3 checkpoints, limiter and DRC disabled.
    // Both directions carry a nonzero FAC, including the packet boundary.
    for (n, config, reference) in [
        (
            768,
            [0x30, 8, 0],
            [
                [0, 0, 0, -145, -185, -833, -74, -62],
                [67, -803, -615, -30, 78, -906, -783, -751],
                [-493, -73, 47, 0, 25, 1, 4, -37],
                [223, -401, -478, -983, -158, -60, -696, -621],
                [-395, -80, 160, -948, -129, -20, 2, 1],
            ],
        ),
        (
            1024,
            [0x31, 8, 0],
            [
                [0, 0, 0, 40, 294, -724, 6, -43],
                [-17, -834, -458, -16, 453, -790, -474, -681],
                [-256, -67, 61, 0, 25, 1, 66, -39],
                [118, -437, -897, -776, -133, -32, -461, -577],
                [-392, -63, 234, -861, -89, -5, 66, 1],
            ],
        ),
    ] {
        let mut selected = decoder(&config);
        let mut plain = decoder(&config);
        let positions = [
            0,
            n / 8 - 1,
            n / 4,
            n / 2 - 9,
            n / 2 + 11,
            3 * n / 4 - 2,
            7 * n / 8,
            n - 1,
        ];
        for (i, expected) in reference.into_iter().enumerate() {
            let au = packet(n, i, true, 2);
            let cold = decoder(&config).decode_pcm(au.clone());
            if i > 0 {
                assert!(matches!(cold, Err(DecodeError::MissingHistory { .. })));
                assert!(selected.decode(au.slice(..au.len() - 1)).is_err());
            }
            let frame = selected.decode(au.clone()).unwrap();
            assert_eq!(plain.decode_pcm(au).unwrap(), frame.pcm);
            let CoreEvidence::Lpd(core) = &frame.channels[0].core else {
                panic!()
            };
            assert_eq!(core.core_pcm, frame.pcm);
            assert_eq!(core.synthesis.len(), n);
            let kinds: Vec<_> = core
                .blocks
                .iter()
                .map(|b| match b {
                    LpdBlockEvidence::Acelp {
                        excitation,
                        enhanced,
                    } => {
                        assert_eq!((excitation.len(), enhanced.len()), (n / 4, n / 4));
                        b'A'
                    }
                    LpdBlockEvidence::Tcx { spectrum, .. } if spectrum.len() == n / 4 => b'S',
                    LpdBlockEvidence::Tcx { spectrum, .. } if spectrum.len() == n / 2 => b'M',
                    _ => panic!(),
                })
                .collect();
            assert_eq!(kinds, SCHEDULES[i].1);
            for (pos, value) in positions.into_iter().zip(expected) {
                check(frame.pcm[pos], value);
            }
        }
    }
}
