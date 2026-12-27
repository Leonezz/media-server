//! Six-block examples from the ETSI TS 102 366 V1.4.1 grammar.
//! The layout, gain codes and payload widths are independent of allocation.
use super::super::sized_frame;
use super::{Ac3Error, Bytes, Channel, Decoder, coverage, field};
use codec_ac3::decode::{ChannelCoupling, ChannelInfo, EnhancedCouplingInfo};
use wire_codec::{BitPos, BitWrite, MsbBitWriter, NodeStatus, SyntaxValue};

fn parameters(channel: &ChannelInfo) -> &EnhancedCouplingInfo {
    let Some(ChannelCoupling::Enhanced(info)) = &channel.coupling else {
        panic!("expected enhanced coupling")
    };
    info
}

// Every spectrum starts with D45. Its exponent groups are reused by the
// following five blocks. The mask is in coupling, left, right order.
fn plan(b: &mut MsbBitWriter, mask: u64, updates: &[usize], signal: bool) {
    b.write_bits(3, 0).unwrap();
    b.write_bits(4, if mask == 0 { 8 } else { 12 }).unwrap();
    b.write_bits(8, 0x7e).unwrap();
    b.write_bit(true);
    for i in 1..6 {
        b.write_bit(updates.contains(&i));
        if updates.contains(&i) {
            b.write_bit(true);
        }
    }
    b.write_bits(6, 0b11_11_11).unwrap();
    b.write_bits(40, 0).unwrap();
    if mask != 0 {
        b.write_bits(3, mask).unwrap();
    }
    b.write_bits(10, if signal { 1023 } else { 0 }).unwrap();
    b.write_bit(false);
}

fn exponents(b: &mut MsbBitWriter, start: u64, stop: u64) {
    b.write_bits(4, 2).unwrap();
    for _ in 0..(stop - start) / 12 {
        b.write_bits(7, 62).unwrap();
    }
    for _ in 0..2 {
        b.write_bits(4, 4).unwrap();
        for _ in 0..(start - 1) / 12 {
            b.write_bits(7, 62).unwrap();
        }
        b.write_bits(2, 0).unwrap();
    }
}

fn allocation(b: &mut MsbBitWriter, t: u64) {
    b.write_bit(t == 0);
    if t == 0 {
        b.write_bits(11, 0b10_01_01_10_111).unwrap();
    }
    b.write_bits(if t == 0 { 10 } else { 5 }, 0).unwrap();
}

#[derive(Clone, Copy)]
enum Layout {
    Low,
    Hybrid,
    Merged,
    Single,
    Extension,
}

fn stereo(layout: Layout) -> Vec<u8> {
    let (size, begin, end, start, stop, count, mask, rematrix) = match layout {
        Layout::Low => (1120, 0, 0, 13, 73, 7, 0, (0, 0)),
        Layout::Hybrid => (1280, 1, 0, 25, 73, 5, 7, (1, 1)),
        Layout::Merged => (2304, 2, 6, 37, 145, 7, 4, (2, 3)),
        Layout::Single => (2304, 6, 2, 85, 97, 1, 3, (4, 10)),
        Layout::Extension => (1640, 2, 0, 37, 73, 3, 7, (2, 2)),
    };
    let spx = matches!(layout, Layout::Extension);
    let reserved = matches!(layout, Layout::Hybrid | Layout::Merged);
    sized_frame(size, 0, 0, 3, 2, |b| {
        plan(b, mask, &[], true);
        for t in 0..6 {
            b.write_bits(5, 0).unwrap();
            if spx && t == 0 {
                b.write_bits(12, 0b111_00_010_010_0).unwrap();
                for ch in 0..2 {
                    b.write_bits(7, 0b11111_00).unwrap();
                    for band in 0..3 {
                        b.write_bits(6, 16 + (ch + band) % 4).unwrap();
                    }
                }
            } else {
                b.write_bits(if spx { 3 } else { 1 }, 0).unwrap();
            }
            if t == 0 {
                b.write_bit(true);
                b.write_bits(4, begin).unwrap();
                if !spx {
                    b.write_bits(4, end).unwrap();
                }
                let explicit = matches!(layout, Layout::Merged);
                b.write_bit(explicit);
                if explicit {
                    b.write_bits(4, 0b1010).unwrap();
                }
            }
            b.write_bit(reserved);
            for ch in 0..2 {
                let refresh = t == 0
                    || (matches!(layout, Layout::Hybrid) && matches!((t, ch), (2, 1) | (4, 0)));
                if t != 0 {
                    b.write_bit(refresh);
                    if ch == 1 {
                        b.write_bit(reserved);
                    }
                }
                if refresh {
                    for i in 0..count {
                        b.write_bits(5, (5 * i + 11 * ch + 3 * t) % 32).unwrap();
                    }
                }
                if ch == 1 {
                    if t == 0 || reserved {
                        for _ in 1..count {
                            b.write_bits(9, if reserved { 331 } else { 0 }).unwrap();
                        }
                    }
                    b.write_bit(reserved);
                }
            }
            if t == 0 {
                if rematrix.0 > 0 {
                    b.write_bits(rematrix.0, rematrix.1).unwrap();
                }
                exponents(b, start, stop);
            } else {
                b.write_bit(false);
            }
            allocation(b, t);
            for (flag, range) in [(2, 0..start), (4, start..stop), (1, stop..stop + start)] {
                let hybrid = mask & flag != 0;
                if hybrid {
                    if t > 0 {
                        continue;
                    }
                    b.write_bits(2, 0).unwrap();
                }
                for k in range {
                    let times = if hybrid { 0..6 } else { t..t + 1 };
                    for j in times {
                        b.write_bits(16, ((k * 91 + j * 157) % 1201 + 65536 - 600) % 65536)
                            .unwrap();
                    }
                }
            }
        }
    })
}

#[test]
fn low_bands_start_before_any_stereo_rematrix_band() {
    let data = stereo(Layout::Low);
    let plain = Decoder::new().decode_eac3(&data).unwrap();
    let report = Decoder::new().inspect_eac3(Bytes::from(data.clone()));
    assert_eq!(report.parsed.unwrap(), plain);
    coverage(&report.tree, data.len());
    let root = "body.bits.audblk[0].coupling";
    for (name, start, bits, value) in [
        ("ecplbegf", 136, 4, SyntaxValue::UInt(0)),
        ("ecplendf", 140, 4, SyntaxValue::UInt(0)),
        (
            "ecpl_coordinates[0].band[1].ecplamp",
            151,
            5,
            SyntaxValue::UInt(5),
        ),
        (
            "ecpl_coordinates[1].band[4].ecplamp",
            201,
            5,
            SyntaxValue::UInt(31),
        ),
        (
            "ecpl_coordinates[1].reserved_band[6].extra",
            261,
            9,
            SyntaxValue::UInt(0),
        ),
        (
            "ecpl_coordinates[1].reserved",
            270,
            1,
            SyntaxValue::Bool(false),
        ),
    ] {
        field(&report.tree, &format!("{root}.{name}"), start, bits, value);
    }
    for (idx, block) in plain.blocks.iter().enumerate() {
        let cpl = block.coupling.as_ref().unwrap();
        assert_eq!((cpl.spectrum.start_bin, cpl.spectrum.end_bin), (13, 73));
        assert_eq!(cpl.band_ends, [19, 25, 31, 37, 49, 61, 73]);
        assert!(cpl.phase_flags.is_empty());
        assert_eq!(block.rematrix, [false; 4]);
        let a = parameters(&block.channels[0]);
        let b = parameters(&block.channels[1]);
        assert_eq!(a.sources, [135..145, 146..181]);
        assert_eq!(b.sources, [135..145, 181..216]);
        assert_eq!(a.amplitudes[0].gain(), 1.);
        assert_eq!(a.amplitudes[1].gain(), 27. / 64.);
        assert_eq!(a.amplitudes[6].gain(), 23. / 4096.);
        assert_eq!(b.amplitudes[4].code(), 31);
        assert_eq!(b.amplitudes[4].gain(), 0.);
        for ch in &block.channels {
            assert_eq!(ch.spectrum.end_bin, 13);
            let deps = &ch.window.current_dependencies;
            if idx == 0 {
                assert!(deps.is_empty());
            } else {
                assert_eq!(*deps, parameters(ch).sources);
            }
        }
    }
}

// Direct f64 cosine matrix and Kaiser-Bessel window, with independent
// application of table E.2.10 and, when selected, the 6x6 inverse DCT.
// Each row samples both outputs, all six blocks and the last sample.
#[test]
fn gain_refresh_aht_and_explicit_joins_match_independent_pcm() {
    let positions = [117, 412, 727, 828, 1134, 1339, 1805, 2116, 2642, 2909, 3071];
    for (layout, end, expected) in [
        (
            Layout::Low,
            8704,
            [
                -0.000122415,
                -0.001913379,
                0.006444960,
                -0.003549524,
                -0.005881637,
                0.004768036,
                -0.000985521,
                -0.003326359,
                0.006132352,
                -0.000385043,
                -0.005939618,
            ],
        ),
        (
            Layout::Hybrid,
            10065,
            [
                0.000358482,
                0.002700852,
                0.023145812,
                0.002787607,
                -0.012585577,
                -0.001446720,
                -0.0184315,
                -0.015992304,
                -0.018205064,
                -0.003184802,
                -0.029137525,
            ],
        ),
        (
            Layout::Merged,
            18257,
            [
                -0.000094458,
                -0.002032466,
                -0.006119289,
                -0.016749308,
                -0.013748379,
                -0.013034565,
                0.002189331,
                0.003739881,
                0.002428689,
                -0.005306261,
                0.005652525,
            ],
        ),
        (
            Layout::Single,
            17873,
            [
                -0.000861874,
                -0.003845244,
                0.065873401,
                -0.017430919,
                0.012494607,
                0.052401759,
                -0.023808572,
                -0.004309272,
                -0.039544552,
                0.003660769,
                0.010489128,
            ],
        ),
    ] {
        let data = stereo(layout);
        let frame = Decoder::new().decode_eac3(&data).unwrap();
        assert_eq!(frame.blocks[5].end_bit, end);
        assert_eq!(
            Decoder::new().inspect_eac3(data.into()).parsed.unwrap(),
            frame
        );
        for (i, v) in positions.into_iter().zip(expected) {
            assert!(
                (f64::from(frame.samples[i]) - v).abs() < 2e-7,
                "{i} {}",
                frame.samples[i]
            );
        }
        match layout {
            Layout::Hybrid => {
                for (t, block) in frame.blocks.iter().enumerate() {
                    assert_eq!(
                        parameters(&block.channels[0]).sources[1],
                        if t < 4 { 149..174 } else { 9940..9965 }
                    );
                    assert_eq!(
                        parameters(&block.channels[1]).sources[1],
                        if t < 2 { 174..199 } else { 9809..9834 }
                    );
                }
            }
            Layout::Merged => assert_eq!(
                frame.blocks[0].coupling.as_ref().unwrap().band_ends,
                [49, 61, 73, 85, 109, 133, 145]
            ),
            Layout::Single => {
                assert_eq!(frame.blocks[0].coupling.as_ref().unwrap().band_ends, [97])
            }
            _ => {}
        }
    }
}

#[test]
fn spectral_extension_determines_the_exclusive_upper_edge() {
    let data = stereo(Layout::Extension);
    let report = Decoder::new().inspect_eac3(data.clone().into());
    assert!(
        report
            .tree
            .find_by_path("body.bits.audblk[0].coupling.ecplendf")
            .is_none()
    );
    let frame = report.parsed.unwrap();
    assert_eq!(Decoder::new().decode_eac3(&data).unwrap(), frame);
    for block in &frame.blocks {
        let shared = block.coupling.as_ref().unwrap();
        assert_eq!(shared.spectrum.end_bin, 73);
        assert!(shared.spectrum.adaptive_hybrid.is_some());
        for ch in &block.channels {
            let extension = ch.spectral_extension.as_ref().unwrap();
            assert_eq!(extension.bands[0].bins.start, 73);
            assert_eq!(parameters(ch).amplitudes.len(), 3);
        }
    }
}

#[test]
fn illegal_boundaries_and_exhausted_reserved_words_are_located_and_atomic() {
    let valid = stereo(Layout::Low);
    let mut decoder = Decoder::new();
    decoder.decode_eac3(&valid).unwrap();
    let next = decoder.clone().decode_eac3(&valid).unwrap();
    let bad = sized_frame(64, 0, 0, 3, 2, |b| {
        plan(b, 0, &[], false);
        b.write_bits(6, 0).unwrap();
        b.write_bits(9, 0x150).unwrap(); // begin==end==73
    });
    let report = decoder.inspect_eac3(bad.clone().into());
    for result in [report.parsed, decoder.decode_eac3(&bad)] {
        assert!(matches!(
            result,
            Err(Ac3Error::Block {
                block: 0,
                field: "ecplendf",
                value: 0
            })
        ));
    }
    let node = report
        .tree
        .find_by_path("body.bits.audblk[0].coupling.ecplendf")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span.start, BitPos::from_total_bits(0, 140));
    let short = sized_frame(32, 0, 0, 3, 2, |b| {
        plan(b, 0, &[], false);
        b.write_bits(6, 0).unwrap();
        b.write_bits(10, 0x200).unwrap(); // seven bands
    });
    let report = decoder.inspect_eac3(short.clone().into());
    for result in [report.parsed, decoder.decode_eac3(&short)] {
        assert!(matches!(result, Err(Ac3Error::Wire(_))));
    }
    let node = report
        .tree
        .find_by_path("body.bits.audblk[0].coupling.ecpl_coordinates[1].reserved_band[3].extra")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Truncated);
    assert_eq!(node.span.start, BitPos::from_total_bits(0, 234));
    assert!(report.tree.diagnostics.iter().any(|v| v.node_id == node.id));
    let mut crc = stereo(Layout::Hybrid);
    *crc.last_mut().unwrap() ^= 1;
    assert!(matches!(
        decoder.decode_eac3(&crc),
        Err(Ac3Error::Crc { .. })
    ));
    assert_eq!(decoder.decode_eac3(&valid).unwrap(), next);
}

// In 3/0 the first coupling participant can be the centre channel.
// Only the common spectrum is nonzero. Use gains 1 and 1/2 to test
// both coded order (L, C, R) and speaker order (L, R, C).
fn partial(mask: u64) -> Vec<u8> {
    partial_with_transient(mask, None)
}

fn partial_with_transient(mask: u64, target: Option<usize>) -> Vec<u8> {
    sized_frame(2320, 0, 0, 3, 3, |b| {
        b.write_bits(7, 8).unwrap();
        b.write_bit(target.is_some());
        b.write_bits(7, 0x7e).unwrap();
        b.write_bits(6, 0b100000).unwrap();
        b.write_bits(8, 0xff).unwrap();
        b.write_bits(55, 0).unwrap();
        b.write_bits(10, 1023).unwrap();
        if let Some(target) = target {
            for channel in 0..3 {
                b.write_bit(channel == target);
                if channel == target {
                    b.write_bits(10, 1152 / 4).unwrap();
                    b.write_bits(8, 64).unwrap();
                }
            }
        }
        b.write_bit(false);
        for t in 0..6 {
            b.write_bits(8, 0).unwrap();
            if t == 0 {
                b.write_bit(true);
                b.write_bits(3, mask).unwrap();
                b.write_bits(8, 0x20).unwrap();
                b.write_bits(2, 0).unwrap();
                for code in [0, 4] {
                    for _ in 0..3 {
                        b.write_bits(5, code).unwrap();
                    }
                }
                b.write_bits(19, 0).unwrap();
                b.write_bits(6, 0).unwrap(); // bandwidth of L only
                b.write_bits(4, 2).unwrap();
                for _ in 0..3 {
                    b.write_bits(7, 62).unwrap();
                }
                for groups in [6, 3, 3] {
                    b.write_bits(4, 4).unwrap();
                    for _ in 0..groups {
                        b.write_bits(7, 62).unwrap();
                    }
                    b.write_bits(2, 0).unwrap();
                }
            } else {
                b.write_bits(5, 0).unwrap();
            }
            allocation(b, t);
            for i in 0..183 {
                b.write_bits(16, if (110..146).contains(&i) { 201 } else { 0 })
                    .unwrap();
            }
        }
    })
}

#[test]
fn transient_correction_follows_the_coded_channel_to_its_speaker() {
    let dry = Decoder::new().decode_eac3(&partial(0b011)).unwrap();
    for (coded, speaker) in [(1, 2), (2, 1)] {
        let data = partial_with_transient(0b011, Some(coded));
        let report = Decoder::new().inspect_eac3(data.clone().into());
        let wet = report.parsed.unwrap();
        coverage(&report.tree, data.len());
        assert_eq!(wet.channels, dry.channels);
        for slot in 0..3 {
            let differs = wet
                .samples
                .iter()
                .zip(&dry.samples)
                .skip(slot)
                .step_by(3)
                .any(|(w, d)| w != d);
            let annotated = wet
                .blocks
                .iter()
                .any(|block| !block.channels[slot].transient.is_empty());
            assert_eq!((differs, annotated), (slot == speaker, slot == speaker));
        }
    }
}

#[test]
fn only_participants_receive_the_shared_signal_in_speaker_order() {
    let data = partial(0b011);
    let mut decoder = Decoder::new();
    let report = decoder.inspect_eac3(data.clone().into());
    let frame = report.parsed.unwrap();
    assert_eq!(Decoder::new().decode_eac3(&data).unwrap(), frame);
    coverage(&report.tree, data.len());
    assert_eq!(
        frame.channels,
        [
            Channel::FrontLeft,
            Channel::FrontRight,
            Channel::FrontCenter
        ]
    );
    let root = "body.bits.audblk[0].coupling";
    for (ch, enabled) in [false, true, true].into_iter().enumerate() {
        field(
            &report.tree,
            &format!("{root}.participant[{ch}].chincpl"),
            155 + ch,
            1,
            SyntaxValue::Bool(enabled),
        );
        assert_eq!(
            report
                .tree
                .find_by_path(&format!("{root}.ecpl_coordinates[{ch}].reserved"))
                .is_some(),
            ch == 2
        );
    }
    for block in &frame.blocks {
        assert!(block.channels[0].coupling.is_none());
        assert_eq!(parameters(&block.channels[1]).amplitudes[0].code(), 4);
        assert_eq!(parameters(&block.channels[2]).amplitudes[0].code(), 0);
    }
    assert!(frame.samples.iter().any(|v| v.abs() > 1e-5));
    let (triples, tail) = frame.samples.as_chunks::<3>();
    assert!(tail.is_empty());
    for &[left, right, centre] in triples {
        assert_eq!(left, 0.);
        assert_eq!(right * 2., centre);
    }
    let next = decoder.clone().decode_eac3(&data).unwrap();
    for mask in [0, 1, 2, 4] {
        let bad = partial(mask);
        let report = decoder.inspect_eac3(bad.clone().into());
        for parsed in [report.parsed, decoder.decode_eac3(&bad)] {
            assert!(
                matches!(parsed, Err(Ac3Error::Block {block: 0, field: "chincpl", value}) if value == mask.count_ones() as i32)
            );
        }
        let node = report
            .tree
            .find_by_path(&format!("{root}.participant[2].chincpl"))
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.start.to_wire_bits(), 157);
    }
    assert_eq!(decoder.decode_eac3(&data).unwrap(), next);
}

// Only L uses spectral extension. The right speaker still needs the
// original SPX seam to interpret both enhanced coupling strategies.
fn retained_seam(begin: u64) -> Vec<u8> {
    sized_frame(128, 0, 0, 3, 2, |b| {
        plan(b, 0, &[1], false);
        for t in 0..6 {
            b.write_bits(5, 0).unwrap();
            if t == 0 {
                b.write_bits(12, 0b110_00_000_000_0).unwrap();
                b.write_bits(7, 0b11111_00).unwrap();
                for _ in 0..3 {
                    b.write_bits(6, 16).unwrap();
                }
            } else {
                b.write_bits(2, 0).unwrap();
            }
            if t < 2 {
                b.write_bit(true);
                b.write_bits(4, if t == 0 { 2 } else { begin }).unwrap();
                b.write_bit(false);
            }
            b.write_bit(false);
            if t == 0 {
                b.write_bits(11, 0).unwrap(); // two one-band amplitudes and reserved bit
                b.write_bits(2, 0).unwrap();
                exponents(b, 37, 49);
            } else {
                b.write_bits(5, 0).unwrap(); // reuse both amplitudes and rematrix flags
            }
            allocation(b, t);
        }
    })
}

#[test]
fn enhanced_bounds_keep_the_spx_source_even_for_non_extending_outputs() {
    let bytes = retained_seam(2);
    let report = Decoder::new().inspect_eac3(bytes.clone().into());
    let frame = report.parsed.unwrap();
    assert_eq!(Decoder::new().decode_eac3(&bytes).unwrap(), frame);
    coverage(&report.tree, bytes.len());
    let boundary = report
        .tree
        .find_by_path("body.bits.audblk[0].spxbegf")
        .unwrap()
        .span;
    let bits = boundary.start.to_wire_bits() as usize..boundary.end.to_wire_bits() as usize;
    assert_eq!(bits.len(), 3);
    for (idx, block) in frame.blocks.iter().enumerate() {
        assert_eq!(block.coupling.as_ref().unwrap().band_ends, [49]);
        for (i, ch) in block.channels.iter().enumerate() {
            assert_eq!(ch.spectral_extension.is_some(), i == 0);
            assert!(parameters(ch).sources.contains(&bits));
            assert_eq!(ch.window.current_dependencies.contains(&bits), idx > 0);
        }
    }
    let bad = retained_seam(3);
    let report = Decoder::new().inspect_eac3(bad.clone().into());
    for result in [report.parsed, Decoder::new().decode_eac3(&bad)] {
        assert!(matches!(
            result,
            Err(Ac3Error::Block {
                block: 1,
                field: "ecplbegf",
                value: 3
            })
        ));
    }
    assert_eq!(
        report
            .tree
            .find_by_path("body.bits.audblk[1].coupling.ecplbegf")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
}

// The same 37..145 bins are coded throughout. Changes to the band grid
// do not require new exponents. The two coordinate formats cannot share
// amplitude words, even if the participating speakers stay the same.
fn switch_modes(omit_update: Option<usize>) -> Vec<u8> {
    sized_frame(192, 0, 0, 3, 2, |b| {
        plan(b, 0, &[1, 2, 3, 4, 5], false);
        for t in 0..6 {
            b.write_bits(6, 0).unwrap();
            match t {
                0 | 2..=5 => {
                    b.write_bit(true);
                    b.write_bits(8, 0x26).unwrap();
                    b.write_bit(t != 2);
                    if t != 2 {
                        b.write_bits(
                            4,
                            match t {
                                0 | 4 => 0b1011,
                                5 => 0b0010,
                                _ => 0,
                            },
                        )
                        .unwrap();
                    }
                }
                1 => b.write_bits(11, 0b000_0000_1100).unwrap(),
                _ => {}
            }
            if t == 1 {
                for ch in 0..2 {
                    b.write_bit(ch != 0 || omit_update != Some(t));
                    b.write_bits(2, 0).unwrap();
                    for _ in 0..8 {
                        b.write_bits(8, 0x20).unwrap();
                    }
                }
            } else {
                let bands = match t {
                    3 => 9,
                    5 => 8,
                    _ => 6,
                };
                b.write_bit(false);
                for ch in 0..2 {
                    let refresh = t != 4 && !(ch == 0 && Some(t) == omit_update);
                    if t != 0 {
                        b.write_bit(refresh);
                        if ch > 0 {
                            b.write_bit(false);
                        }
                    }
                    if refresh {
                        for i in 0..bands {
                            b.write_bits(5, i + ch).unwrap();
                        }
                    }
                    if ch > 0 {
                        if t == 0 {
                            for _ in 1..bands {
                                b.write_bits(9, 0).unwrap();
                            }
                        }
                        b.write_bit(false);
                    }
                }
            }
            if t == 0 {
                b.write_bits(2, 0).unwrap();
                exponents(b, 37, 145);
            } else {
                b.write_bit(false);
            }
            allocation(b, t as u64);
        }
    })
}

#[test]
fn joins_survive_standard_coupling_but_coordinates_must_be_refreshed() {
    let data = switch_modes(None);
    let mut decoder = Decoder::new();
    let plain = decoder.decode_eac3(&data).unwrap();
    let report = Decoder::new().inspect_eac3(data.clone().into());
    assert_eq!(report.parsed.unwrap(), plain);
    coverage(&report.tree, data.len());
    let joined = [49, 61, 73, 85, 109, 145];
    for (t, size) in [6, 8, 6, 9, 6, 8].into_iter().enumerate() {
        let block = &plain.blocks[t];
        let coupling = block.coupling.as_ref().unwrap();
        assert_eq!(coupling.band_ends.len(), size);
        if matches!(t, 0 | 2 | 4) {
            assert_eq!(coupling.band_ends, joined);
        }
        if t == 1 {
            assert_eq!(block.channels[0].coupling, Some(ChannelCoupling::Standard));
        } else {
            let info = parameters(&block.channels[0]);
            assert_eq!(info.amplitudes.len(), size);
            if t == 4 {
                let earlier = parameters(&plain.blocks[3].channels[0]);
                let prefix = earlier.sources[1].start;
                assert_eq!(info.amplitudes, earlier.amplitudes[..6]);
                assert!(info.sources.contains(&(prefix..prefix + 30)));
                assert!(!info.sources.contains(&earlier.sources[1]));
            }
            if t == 2 {
                for n in 9..13 {
                    let node = report
                        .tree
                        .find_by_path(&format!(
                            "body.bits.audblk[0].coupling.ecpl_subband[{n}].ecplbndstrc"
                        ))
                        .unwrap();
                    assert!(info.sources.contains(
                        &(node.span.start.to_wire_bits() as usize
                            ..node.span.end.to_wire_bits() as usize)
                    ));
                }
            }
        }
    }
    let next = decoder.clone().decode_eac3(&data).unwrap();
    for t in [1, 2, 3, 5] {
        let (path, expected) = if t == 1 {
            ("coordinates", "cplcoe")
        } else {
            ("ecpl_coordinates", "ecplparam1e")
        };
        let invalid = switch_modes(Some(t));
        let report = decoder.inspect_eac3(invalid.clone().into());
        for result in [report.parsed, decoder.decode_eac3(&invalid)] {
            assert!(
                matches!(result,Err(Ac3Error::Block{block,field,value:0}) if field == expected && usize::from(block)==t)
            );
        }
        let node = report
            .tree
            .find_by_path(&format!(
                "body.bits.audblk[{t}].coupling.{path}[0].{expected}"
            ))
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
    }
    assert_eq!(decoder.decode_eac3(&data).unwrap(), next);
}
