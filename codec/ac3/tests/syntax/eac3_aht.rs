//! Six-block AHT access units constructed from E.1.2.3–4. None of
//! these builders obtain a pointer, gain or word length from the decoder.
use super::super::{sized_frame, sized_frame_with_layout};
use super::{Ac3Error, Bytes, Channel, Decoder, coverage, field};
use codec_ac3::decode::{GaqGain, GaqMode};
use wire_codec::{BitPos, BitWrite, MsbBitWriter, NodeStatus, SyntaxValue};

fn mono(snr: u64, lfe: bool, updated: bool, codewords: impl FnOnce(&mut MsbBitWriter)) -> Vec<u8> {
    mono_stream(snr, lfe, updated, None, None, codewords)
}

fn mono_stream(
    snr: u64,
    lfe: bool,
    updated: bool,
    map: Option<u16>,
    transient: Option<(u16, u8)>,
    codewords: impl FnOnce(&mut MsbBitWriter),
) -> Vec<u8> {
    sized_frame_with_layout(256, u8::from(map.is_some()), 0, 3, (1, lfe), |b| {
        if let Some(bits) = map {
            b.write_bit(true);
            b.write_bits(16, bits.into()).unwrap();
        }
        b.write_bits(3, 0).unwrap(); // mix, info, additional BSI
        b.write_bits(2, 1).unwrap(); // frame exponent table, AHT
        b.write_bits(2, u64::from(updated)).unwrap();
        b.write_bit(transient.is_some());
        b.write_bits(7, 0x20).unwrap(); // explicit dither, default allocation parameters
        b.write_bits(5, 0).unwrap(); // D15, then five reuses
        if lfe {
            b.write_bits(6, 0b100000).unwrap();
        }
        if map.is_none() {
            b.write_bits(5, 0).unwrap();
        } // converter
        b.write_bit(true);
        if lfe {
            b.write_bit(true);
        }
        if !updated {
            b.write_bits(10, snr).unwrap();
        }
        if let Some((location, length)) = transient {
            b.write_bit(true);
            b.write_bits(10, u64::from(location / 4)).unwrap();
            b.write_bits(8, u64::from(length)).unwrap();
        }
        b.write_bit(false); // no block start hints
        b.write_bits(3, 0).unwrap(); // dither, gain, SPX
        b.write_bits(6, 0).unwrap(); // 73 bins
        b.write_bits(4, 9).unwrap();
        for _ in 0..24 {
            b.write_bits(7, 62).unwrap();
        }
        b.write_bits(2, 0).unwrap();
        if lfe {
            b.write_bits(4, 9).unwrap();
            b.write_bits(7, 62).unwrap();
            b.write_bits(7, 62).unwrap();
        }
        if updated {
            b.write_bits(10, snr).unwrap();
        }
        if map.is_none() {
            b.write_bit(false);
        } // conversion SNR
        codewords(b);
        for i in 1..6 {
            b.write_bits(3, 0).unwrap();
            if updated {
                b.write_bit(i == 1);
                if i == 1 {
                    b.write_bits(10, 700).unwrap();
                }
            }
            if map.is_none() {
                b.write_bit(false);
            }
        }
    })
}

fn vector_words(b: &mut MsbBitWriter, widths: [u32; 3]) {
    b.write_bits(2, 0).unwrap();
    for i in 0..73 {
        let width = widths[usize::from(i >= 28) + usize::from(i >= 49)];
        b.write_bits(width, (i * 3) % (1 << width)).unwrap();
    }
}

fn vector(snr: u64, widths: [u32; 3]) -> Vec<u8> {
    mono(snr, false, false, |b| vector_words(b, widths))
}

pub(super) fn timed_vector(transient: Option<(u16, u8)>, map: Option<u16>) -> Vec<u8> {
    mono_stream(136, false, false, map, transient, |b| {
        vector_words(b, [5, 3, 2])
    })
}

#[test]
fn all_seven_vector_books_have_their_own_width_and_preserve_codeword_zero() {
    // AudioToolbox, f32 conversion of signed 16-bit output. Its initial
    // output begins 256 samples into the native decoder's PCM timeline.
    // Both probes include Table E.3.4 index 0 or its surrounding entries.
    let probes = [267, 334, 417, 611, 655, 780, 901, 1047, 1197, 1523];
    for (snr, pointers, widths, end, reference) in [
        (
            136,
            [4, 2, 1],
            [5, 3, 2],
            525,
            Some([1034, 729, -364, 21, -608, -686, 178, 69, -944, -1]),
        ),
        (144, [5, 3, 2], [7, 4, 3], 626, None),
        (152, [6, 4, 3], [8, 5, 4], 699, None),
        (
            160,
            [7, 5, 4],
            [9, 7, 5],
            793,
            Some([382, 1778, -171, -770, -56, -887, -26, -17, -131, -665]),
        ),
    ] {
        let data = vector(snr, widths);
        let plain = Decoder::new().decode_eac3(&data).unwrap();
        let report = Decoder::new().inspect_eac3(Bytes::from(data));
        assert_eq!(report.parsed.unwrap(), plain);
        coverage(&report.tree, 256);
        field(
            &report.tree,
            "body.bits.audfrm.aht[0].chahtinu",
            76,
            1,
            SyntaxValue::Bool(true),
        );
        field(
            &report.tree,
            "body.bits.audblk[0].mantissas[0].bin[0].vq_index",
            274,
            widths[0].into(),
            SyntaxValue::UInt(0),
        );
        for (block, info) in plain.blocks.iter().enumerate() {
            let spectrum = &info.channels[0].spectrum;
            let transform = spectrum.adaptive_hybrid.as_ref().unwrap();
            assert_eq!(transform.selection, 76..77);
            assert_eq!(transform.payload, 272..end);
            assert_eq!(transform.mode, GaqMode::Off);
            assert_eq!(transform.gains, vec![None; 73]);
            assert_eq!(
                spectrum.mantissa_bits,
                if block == 0 { end - 272 } else { 0 }
            );
            for (range, pointer) in [
                (0..28, pointers[0]),
                (28..49, pointers[1]),
                (49..73, pointers[2]),
            ] {
                assert!(spectrum.bit_allocation[range].iter().all(|&v| v == pointer));
            }
        }
        if let Some(expected) = reference {
            for (n, value) in probes.into_iter().zip(expected) {
                assert!(
                    (plain.samples[n] - value as f32 / 32768.).abs() < 0.000021,
                    "{snr} {n}"
                );
            }
        }
    }
}

// HEBAP 8 throughout. Alternate ordinary values with positive and
// negative escapes. 73 and 7 active bins each leave a one-element tail.
fn scalar(b: &mut MsbBitWriter, mode: u64, count: u64, offset: u64) {
    let digit = |i: u64| {
        if mode == 3 {
            (i + offset) % 3
        } else {
            ((i + offset) % 2) * mode
        }
    };
    b.write_bits(2, mode).unwrap();
    match mode {
        0 => {}
        3 => {
            for i in (0..count).step_by(3) {
                let mut word = 0;
                for j in i..i + 3 {
                    word = word * 3 + if j < count { digit(j) } else { 0 };
                }
                b.write_bits(5, word).unwrap();
            }
        }
        _ => {
            for i in 0..count {
                b.write_bit(digit(i) != 0);
            }
        }
    }
    for i in 0..count {
        let gain = digit(i) as u32;
        let width = 3 - gain;
        let half = 1u64 << (width - 1);
        for n in 0..6 {
            let k = n + i + offset;
            if gain != 0 && k.is_multiple_of(3) {
                b.write_bits(width, half).unwrap();
                let extra = 1 + gain;
                b.write_bits(extra, ((k * 29 + 4) % (1 << extra)) ^ (1 << (extra - 1)))
                    .unwrap();
            } else {
                b.write_bits(width, (k % (2 * half - 1) + 1 + half) % (2 * half))
                    .unwrap();
            }
        }
    }
}

#[test]
fn gain_words_and_both_escape_sizes_match_continuous_float_pcm() {
    // FFmpeg native E-AC-3, the four syncframes concatenated in this order.
    let mut decoder = Decoder::new();
    for (mode, expected_mode, end, expected) in [
        (
            0,
            GaqMode::Off,
            1588,
            [
                0.000034173,
                0.001595662,
                -0.009531268,
                -0.023_272_02,
                0.03431078,
                -0.003645439,
                0.047740076,
            ],
        ),
        (
            1,
            GaqMode::OneOrTwo,
            1589,
            [
                -0.003692777,
                0.06867566,
                -0.00620877,
                0.014478303,
                -0.0078167,
                -0.009593392,
                0.021244764,
            ],
        ),
        (
            2,
            GaqMode::OneOrFour,
            1445,
            [
                -0.002376263,
                0.065_696_66,
                -0.002865025,
                -0.007148089,
                -0.003033557,
                -0.003341293,
                0.031300098,
            ],
        ),
        (
            3,
            GaqMode::Grouped,
            1521,
            [
                -0.000248457,
                -0.001752182,
                -0.003536201,
                -0.006086014,
                -0.017327065,
                0.004169765,
                0.016043618,
            ],
        ),
    ] {
        let data = mono(192, false, false, |b| scalar(b, mode, 73, 0));
        let report = decoder.inspect_eac3(Bytes::from(data.clone()));
        let frame = report.parsed.unwrap();
        coverage(&report.tree, data.len());
        let spectrum = &frame.blocks[0].channels[0].spectrum;
        let aht = spectrum.adaptive_hybrid.as_ref().unwrap();
        assert_eq!(aht.mode, expected_mode);
        assert_eq!(u8::from(aht.mode), mode as u8);
        let node = report
            .tree
            .find_by_path("body.bits.audblk[0].mantissas[0].gaqmod")
            .unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(mode));
        let semantics = node.semantics();
        assert_eq!(
            semantics.field.semantics.values.map(|table| table.name),
            Some("eac3.gaqmod")
        );
        assert_eq!(
            node.value_info().map(|value| value.label),
            node.meaning.as_deref()
        );
        assert_eq!(
            node.meaning.as_deref(),
            Some(
                [
                    "GAQ disabled",
                    "GAQ gains 1 or 2",
                    "GAQ gains 1 or 4",
                    "Grouped GAQ gains 1, 2 or 4"
                ][mode as usize]
            )
        );
        assert_eq!(aht.payload, 272..end);
        assert_eq!(spectrum.bit_allocation, [8; 73]);
        field(
            &report.tree,
            "body.bits.audblk[0].mantissas[0].gaqmod",
            272,
            2,
            SyntaxValue::UInt(mode),
        );
        if mode == 3 {
            assert_eq!(
                aht.gains[..3],
                [Some(GaqGain::One), Some(GaqGain::Two), Some(GaqGain::Four)]
            );
            field(
                &report.tree,
                "body.bits.audblk[0].mantissas[0].gain[24].gaqgain",
                394,
                5,
                SyntaxValue::UInt(0),
            );
            field(
                &report.tree,
                "body.bits.audblk[0].mantissas[0].bin[0].component[0].mantissa",
                399,
                3,
                SyntaxValue::Int(-3),
            );
        }
        for (i, value) in [33, 198, 303, 592, 812, 1100, 1335]
            .into_iter()
            .zip(expected)
        {
            assert!(
                (frame.samples[i] - value).abs() < 1e-6,
                "mode {mode}, sample {i}: {}",
                frame.samples[i]
            );
        }
        let updated = mono(192, false, true, |b| scalar(b, mode, 73, 0));
        let changed = Decoder::new().decode_eac3(&updated).unwrap();
        let base = Decoder::new().decode_eac3(&data).unwrap();
        assert_eq!(base.samples, changed.samples);
        for block in &changed.blocks {
            assert_eq!(block.channels[0].spectrum.bit_allocation, [8; 73]);
            assert_eq!(block.channels[0].spectrum.snr_offset, -192);
        }
    }
}

#[test]
fn the_lfe_has_its_own_seven_vectors_after_the_full_band_channel() {
    let data = mono(192, true, false, |b| {
        scalar(b, 3, 73, 0);
        scalar(b, 3, 7, 1);
    });
    let report = Decoder::new().inspect_eac3(Bytes::from(data.clone()));
    let frame = report.parsed.unwrap();
    assert_eq!(
        frame.channels,
        [Channel::FrontCenter, Channel::LowFrequency]
    );
    coverage(&report.tree, data.len());
    let lfe = &frame.blocks[3].channels[1].spectrum;
    assert_eq!(lfe.mantissa_bits, 0);
    assert_eq!(lfe.bit_allocation, [8; 7]);
    let aht = lfe.adaptive_hybrid.as_ref().unwrap();
    assert_eq!(aht.payload, 1546..1671);
    assert_eq!(aht.gains[6], Some(GaqGain::Two));
    for channel in &frame.blocks[3].channels {
        let spectrum = channel.spectrum.adaptive_hybrid.as_ref().unwrap();
        assert_eq!(
            channel.window.current_dependencies,
            [spectrum.selection.clone(), spectrum.payload.clone()]
        );
    }
    field(
        &report.tree,
        "body.bits.audblk[0].lfe_mantissas.gaqmod",
        1546,
        2,
        SyntaxValue::UInt(3),
    );
    // Interleaved C, LFE output from FFmpeg's native decoder.
    for (i, expected) in [
        (133, -0.000915001),
        (759, 0.000400141),
        (1265, 0.011256384),
        (1741, -0.011169719),
        (2251, -0.009768996),
        (3027, -0.001830393),
    ] {
        assert!((frame.samples[i] - expected).abs() < 1e-6, "{i}");
    }
}

#[test]
fn empty_selection_and_exhausted_scalar_payload_keep_distinct_diagnostics() {
    let empty = sized_frame(64, 0, 0, 3, 1, |b| {
        b.write_bits(5, 1).unwrap(); // ahte without any selected spectrum
        b.write_bits(21, 0).unwrap();
    });
    let mut decoder = Decoder::new();
    let report = decoder.inspect_eac3(Bytes::from(empty.clone()));
    for result in [decoder.decode_eac3(&empty), report.parsed] {
        assert!(matches!(
            result,
            Err(Ac3Error::InvalidField {
                field: "ahte",
                value: 1,
                max: 0
            })
        ));
    }
    let node = report.tree.find_by_path("body.bits.audfrm.ahte").unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span.start, BitPos::from_total_bits(0, 55));
    // Valid syncframe and CRC, but 73 * 6 16-bit words cannot fit.
    let short = mono(1023, false, false, |b| b.write_bits(2, 0).unwrap());
    let report = decoder.inspect_eac3(Bytes::from(short.clone()));
    for result in [decoder.decode_eac3(&short), report.parsed] {
        assert!(matches!(result, Err(Ac3Error::Wire(_))), "{result:?}");
    }
    let node = report
        .tree
        .find_by_path("body.bits.audblk[0].mantissas[0].bin[18].component[1].mantissa")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Truncated);
    assert_eq!(node.span.start, BitPos::from_total_bits(0, 2018));
    assert!(report.tree.diagnostics.iter().any(|d| d.node_id == node.id));
}

#[test]
fn reserved_triplets_stop_on_the_gain_word_and_do_not_commit_overlap() {
    let valid = vector(152, [8, 5, 4]);
    let mut decoder = Decoder::new();
    decoder.decode_eac3(&valid).unwrap();
    let expected = decoder.clone().decode_eac3(&valid).unwrap();
    for code in 27..32 {
        let bad = mono(192, false, false, |b| {
            b.write_bits(2, 3).unwrap();
            b.write_bits(5, code).unwrap();
        });
        let report = decoder.inspect_eac3(Bytes::from(bad.clone()));
        for result in [decoder.decode_eac3(&bad), report.parsed] {
            assert!(
                matches!(result,Err(Ac3Error::Block{block:0,field:"gaqgain",value}) if value==code as i32)
            );
        }
        let node = report
            .tree
            .find_by_path("body.bits.audblk[0].mantissas[0].gain[0].gaqgain")
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.start, BitPos::from_total_bits(0, 274));
        assert_eq!(node.span.wire_bits(), 5);
        assert!(report.tree.diagnostics.iter().any(|d| d.node_id == node.id));
    }
    let mut crc = valid.clone();
    *crc.last_mut().unwrap() ^= 1;
    assert!(matches!(
        decoder.decode_eac3(&crc),
        Err(Ac3Error::Crc { .. })
    ));
    for end in 0..valid.len() {
        assert!(decoder.decode_eac3(&valid[..end]).is_err());
    }
    assert_eq!(decoder.decode_eac3(&valid).unwrap(), expected);
    let ordinary = decoder.decode_eac3(&super::silent_frame(0, 3, 0)).unwrap();
    let prior = &expected.blocks[5].channels[0].window;
    assert_eq!(
        ordinary.blocks[0].channels[0].window.previous_dependencies,
        prior.current_dependencies
    );
    for block in ordinary.blocks.iter().skip(1) {
        let window = &block.channels[0].window;
        assert!(window.current_dependencies.is_empty() && window.previous_dependencies.is_empty());
    }
}

// In these frames the first strategy is D45 for all three spectra.
// The coupling channel spans 37..73. With SPX, the upper edge is implied.
#[derive(Clone, Copy)]
enum Stereo {
    Coded(u8),
    LeftWithoutRematrix,
    RefreshCoupling,
    EnableDitherAfterFirst,
}

fn stereo(case: Stereo) -> Vec<u8> {
    let (mask, spx, refresh, signal) = match case {
        Stereo::Coded(mask) => (mask, true, false, true),
        Stereo::LeftWithoutRematrix => (2, true, false, true),
        Stereo::RefreshCoupling => (1, true, true, true),
        Stereo::EnableDitherAfterFirst => (4, false, false, false),
    };
    sized_frame(1664, 0, 0, 3, 2, |b| {
        b.write_bits(7, 0b000_11_00).unwrap(); // individual strategies, AHT, frame SNR
        b.write_bits(8, 0x7e).unwrap();
        b.write_bit(true); // coupled in block zero
        if refresh {
            b.write_bits(6, 0b11_0000).unwrap();
        } else {
            b.write_bits(5, 0).unwrap();
        }
        b.write_bits(6, 0b11_11_11).unwrap();
        b.write_bits(40, 0).unwrap(); // reuse and converter strategies
        b.write_bits(if refresh { 2 } else { 3 }, mask.into())
            .unwrap();
        b.write_bits(10, if signal { 1023 } else { 0 }).unwrap();
        b.write_bit(false);
        for t in 0..6 {
            b.write_bits(2, 0).unwrap(); // long blocks
            b.write_bits(2, if !signal && t > 0 { 3 } else { 0 })
                .unwrap();
            b.write_bit(false); // dynamic range
            if spx && t == 0 {
                b.write_bits(12, 0b111_00_010_010_0).unwrap();
                for ch in 0..2 {
                    b.write_bits(7, 0b11111_00).unwrap();
                    for band in 0..3 {
                        b.write_bits(6, 16 + (ch + band) % 4).unwrap();
                    }
                }
            } else {
                b.write_bit(false);
                if spx {
                    b.write_bits(2, 0).unwrap();
                }
            }
            if t == 0 || (refresh && t == 1) {
                b.write_bits(if spx { 7 } else { 11 }, 0).unwrap(); // standard coupling
            }
            if t == 0 {
                for _ in 0..2 {
                    b.write_bits(26, 0x20_20_20).unwrap();
                }
                b.write_bits(
                    2,
                    if matches!(case, Stereo::Coded(_)) {
                        2
                    } else {
                        0
                    },
                )
                .unwrap(); // rematrix
                for i in 0..3 {
                    b.write_bits(4, if i == 0 { 2 } else { 4 }).unwrap();
                    for _ in 0..3 {
                        b.write_bits(7, 62).unwrap();
                    }
                    if i != 0 {
                        b.write_bits(2, 0).unwrap();
                    }
                }
            } else {
                b.write_bits(3, 0).unwrap(); // keep coordinates and matrix
            }
            b.write_bit(t == 0);
            if t == 0 {
                b.write_bits(11, 0b10_01_01_10_111).unwrap();
            }
            b.write_bits(if t == 0 { 10 } else { 5 }, 0).unwrap(); // gain, converter, leak, delta, skip
            // Coupling follows the first participant, not both channels.
            for (flag, range) in [(2, 0..37), (4, 37..73), (1, 73..110)] {
                let hybrid = mask & flag != 0;
                if hybrid {
                    if t > 0 {
                        continue;
                    }
                    b.write_bits(2, 0).unwrap();
                }
                if signal {
                    for k in range {
                        let mut word = |j: i32| {
                            let v = (k * 91 + j * 157) % 1201 - 600;
                            b.write_bits(16, u64::from(v as u16)).unwrap();
                        };
                        if hybrid {
                            for j in 0..6 {
                                word(j);
                            }
                        } else {
                            word(t);
                        }
                    }
                }
            }
        }
    })
}

#[test]
fn hybrid_and_ordinary_spectra_interleave_before_coupling_rematrix_and_extension() {
    for mask in 1..=7 {
        let data = stereo(Stereo::Coded(mask));
        let report = Decoder::new().inspect_eac3(data.clone().into());
        let decoded = report.parsed.unwrap();
        assert_eq!(decoded, Decoder::new().decode_eac3(&data).unwrap());
        for info in &decoded.blocks {
            let coupling = info.coupling.as_ref().unwrap();
            assert_eq!(coupling.spectrum.adaptive_hybrid.is_some(), mask & 4 != 0);
            for (ch, channel) in info.channels.iter().enumerate() {
                assert!(channel.coupling.is_some());
                assert!(channel.spectral_extension.is_some());
                assert_eq!(
                    channel.spectrum.adaptive_hybrid.is_some(),
                    mask & (2 >> ch) != 0
                );
            }
        }
        if mask == 7 {
            let block = &decoded.blocks[5];
            let origin = |s: &codec_ac3::decode::SpectrumInfo| {
                s.adaptive_hybrid.as_ref().unwrap().payload.clone()
            };
            assert_eq!(origin(&block.channels[0].spectrum), 361..3915);
            assert_eq!(
                origin(&block.coupling.as_ref().unwrap().spectrum),
                3915..7373
            );
            assert_eq!(origin(&block.channels[1].spectrum), 7373..10927);
            // Both rematrixed outputs depend on the two full-band spectra
            // and the common coupling spectrum, in physical order.
            for channel in &block.channels {
                assert_eq!(channel.window.current_dependencies.len(), 6);
                assert_eq!(
                    &channel.window.current_dependencies[3..],
                    &[361..3915, 3915..7373, 7373..10927]
                );
            }
            // Independent f32 decode of the coupled, rematrixed SPX signal.
            for (i, v) in [
                (205, -0.003412134),
                (437, 0.009946629),
                (800, -0.021905804),
                (1139, 0.024657074),
                (1306, -0.023395685),
                (2227, -0.00837978),
                (2511, 0.019269874),
                (2872, -0.002475287),
            ] {
                assert!((decoded.samples[i] - v).abs() < 3e-6, "{i}");
            }
        }
    }
    let report = Decoder::new().inspect_eac3(stereo(Stereo::RefreshCoupling).into());
    let block = &report.parsed.unwrap().blocks[1];
    assert!(
        report
            .tree
            .find_by_path("body.bits.audfrm.cplahtinu")
            .is_none()
    );
    assert!(
        block
            .coupling
            .as_ref()
            .unwrap()
            .spectrum
            .adaptive_hybrid
            .is_none()
    );
    assert!(block.channels[1].spectrum.adaptive_hybrid.is_some());
}

#[test]
fn uncoded_hybrid_bins_honor_each_blocks_dither_and_keep_channels_independent() {
    let zero = mono(0, true, false, |b| b.write_bits(4, 0).unwrap());
    let decoded = Decoder::new().decode_eac3(&zero).unwrap();
    assert!(decoded.samples.iter().all(|&v| v == 0.));
    let data = stereo(Stereo::EnableDitherAfterFirst);
    let decoded = Decoder::new().decode_eac3(&data).unwrap();
    assert!(decoded.samples[..512].iter().all(|&v| v == 0.));
    assert!(
        decoded.samples[512..]
            .as_chunks::<2>()
            .0
            .iter()
            .any(|pair| pair[0] != pair[1])
    );
    assert_eq!(
        decoded,
        Decoder::new().inspect_eac3(data.into()).parsed.unwrap()
    );
}

#[test]
fn selection_is_required_even_when_no_spectrum_is_eligible() {
    let bad = sized_frame(64, 0, 0, 3, 1, |b| {
        b.write_bits(5, 1).unwrap(); // ahte
        b.write_bits(10, 0).unwrap();
        b.write_bits(5, 31).unwrap(); // D45 in all six blocks
        b.write_bits(5, 0).unwrap();
    });
    let report = Decoder::new().inspect_eac3(bad.into());
    assert!(matches!(
        report.parsed,
        Err(Ac3Error::InvalidField { field: "ahte", .. })
    ));
    assert_eq!(
        report
            .tree
            .find_by_path("body.bits.audfrm.ahte")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
    assert!(
        report
            .tree
            .find_by_path("body.bits.audfrm.aht[0].chahtinu")
            .is_none()
    );
}

#[test]
fn rematrix_alone_propagates_the_opposite_hybrid_sources() {
    for (case, shared) in [
        (Stereo::Coded(2), true),
        (Stereo::LeftWithoutRematrix, false),
    ] {
        let decoded = Decoder::new().decode_eac3(&stereo(case)).unwrap();
        let channels = &decoded.blocks[5].channels;
        let left = &channels[0].window.current_dependencies;
        let right = &channels[1].window.current_dependencies;
        assert_eq!(left.len(), 2);
        if shared {
            assert_eq!(right, left);
        } else {
            assert!(right.is_empty());
        }
    }
}

// Frame exponent index 0 selects D15 once for each spectrum. Write a
// nonzero final group in the left channel. Its remaining digits supply
// the first right-channel bins after the AHT coupling channel.
#[test]
fn ordinary_groups_cross_the_six_block_coupling_payload() {
    for (snr, offset, width, word, left, right, coupled, expected) in [
        (
            108,
            60,
            5,
            5,
            65,
            60,
            26,
            [
                -0.056708112,
                -0.093247131,
                0.126306459,
                0.005000840,
                -0.117614441,
            ],
        ),
        (
            124,
            63,
            7,
            19,
            85,
            78,
            98,
            [
                0.039790988,
                -0.229470551,
                0.166869968,
                0.077946544,
                -0.095701054,
            ],
        ),
        (
            188,
            140,
            7,
            10,
            147,
            140,
            650,
            [
                0.168141767,
                0.137372851,
                -0.155887693,
                -0.073066376,
                0.051892158,
            ],
        ),
    ] {
        let data = sized_frame(384, 0, 0, 3, 2, |b| {
            b.write_bits(7, 0b000_01_00).unwrap();
            b.write_bits(8, 0x7e).unwrap();
            b.write_bits(6, 0b10_0000).unwrap();
            b.write_bits(25, 0).unwrap(); // three D15 entries, two converter entries
            b.write_bits(3, 4).unwrap(); // cplahtinu only
            b.write_bits(10, snr).unwrap();
            b.write_bit(false);
            for t in 0..6 {
                b.write_bits(6, 0).unwrap();
                if t == 0 {
                    b.write_bits(11, 0).unwrap();
                    for _ in 0..2 {
                        b.write_bits(26, 0x20_20_20).unwrap();
                    }
                    b.write_bits(2, 0).unwrap();
                    for i in 0..3 {
                        b.write_bits(4, if i == 0 { 2 } else { 4 }).unwrap();
                        for _ in 0..12 {
                            b.write_bits(7, 62).unwrap();
                        }
                        if i > 0 {
                            b.write_bits(2, 0).unwrap();
                        }
                    }
                } else {
                    b.write_bits(3, 0).unwrap();
                }
                b.write_bit(t == 0);
                if t == 0 {
                    b.write_bits(11, 0b10_01_01_10_111).unwrap();
                }
                b.write_bits(if t == 0 { 10 } else { 5 }, 0).unwrap();
                for _ in 0..offset {
                    b.write_bit(false);
                }
                b.write_bits(width, word).unwrap();
                let total = left + right + if t == 0 { coupled } else { 0 };
                for _ in offset + width as usize..total {
                    b.write_bit(false);
                }
            }
        });
        let frame = Decoder::new().decode_eac3(&data).unwrap();
        let report = Decoder::new().inspect_eac3(data.into());
        assert_eq!(report.parsed.unwrap(), frame);
        for (i, block) in frame.blocks.iter().enumerate() {
            assert_eq!(block.channels[0].spectrum.mantissa_bits, left);
            assert_eq!(block.channels[1].spectrum.mantissa_bits, right);
            let shared = &block.coupling.as_ref().unwrap().spectrum;
            assert!(shared.adaptive_hybrid.is_some());
            assert_eq!(shared.mantissa_bits, if i == 0 { coupled } else { 0 });
        }
        // Right-channel PCM from FFmpeg's native floating-point decoder.
        for (index, pcm) in [415, 995, 1115, 1621, 3071].into_iter().zip(expected) {
            assert!(
                (f64::from(frame.samples[index]) - pcm).abs() < 1e-6,
                "{snr} {index}"
            );
        }
    }
}

#[test]
fn dependent_lfe_replaces_the_primary_and_keeps_packet_relative_history() {
    use codec_ac3::{
        Eac3Packet, Eac3ProgramId,
        decode::{Eac3BlockScan, Eac3Decoder, Eac3Selection},
    };
    use wire_codec::WireInspectWith;
    let primary = mono(0, true, false, |b| b.write_bits(4, 0).unwrap());
    let dependent = mono_stream(192, true, false, Some(0x0101), None, |b| {
        scalar(b, 3, 73, 0);
        scalar(b, 3, 7, 1);
    });
    let packet = Bytes::from([primary, dependent].concat());
    let scan = Eac3Packet::inspect_bytes_with(
        packet.clone(),
        Eac3BlockScan {
            cancelled: &mut || false,
        },
    );
    scan.parsed.unwrap();
    coverage(&scan.tree, packet.len());
    let prefix = "substreams.frame[1].syncframe.body.bits";
    let mut selected = Eac3Decoder::new(Eac3Selection::Complete(Eac3ProgramId::PRIMARY));
    selected.decode_pcm(&packet, None).unwrap();
    let frame = selected.decode(&packet, None).unwrap();
    assert_eq!(
        frame.channels,
        [
            Channel::FrontCenter,
            Channel::LowFrequency,
            Channel::BackCenter
        ]
    );
    assert_eq!(frame.frames[0].output_channels, [Some(0), None]);
    assert_eq!(frame.frames[1].output_channels, [Some(1), Some(2)]);
    let blocks = &frame.frames[1].blocks;
    for (slot, name) in [(0, "lfe_mantissas"), (1, "mantissas[0]")] {
        let source = scan
            .tree
            .find_by_path(&format!("{prefix}.audblk[0].{name}"))
            .unwrap();
        let first = &blocks[0].channels[slot];
        let aht = first.spectrum.adaptive_hybrid.as_ref().unwrap();
        assert_eq!(
            aht.payload,
            source.span.start.to_wire_bits() as usize..source.span.end.to_wire_bits() as usize
        );
        assert!(aht.selection.start >= 256 * 8);
        assert_eq!(
            first.window.previous_dependencies,
            [aht.selection.clone(), aht.payload.clone()]
        );
        assert_eq!(
            first.window.previous_dependencies,
            blocks[5].channels[slot].window.current_dependencies
        );
    }
}
