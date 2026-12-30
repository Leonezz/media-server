//! Annex A.4. The conformance points test schedules, not an observed
//! bitrate or a CPB removal clock inferred from the frame rate.
use super::*;
use crate::access::tests::constraints::external_au;
use wire_codec::{BitWrite, MsbBitWriter};

const VCL_RATE: &str = "VCL HRD BitRate exceeds BrVclFactor * MaxBR";
const NAL_RATE: &str = "NAL HRD BitRate exceeds BrNalFactor * MaxBR";
const VCL_SIZE: &str = "VCL HRD CpbSize exceeds CpbVclFactor * MaxCPB";
const NAL_SIZE: &str = "NAL HRD CpbSize exceeds CpbNalFactor * MaxCPB";

fn check(units: &[VvcNalUnit], reason: Option<&str>) {
    assert_eq!(
        physical(units.to_vec()).err(),
        reason.map(|_| first_vcl(units))
    );
    let result = VvcAccessUnit::try_new(None, units.to_vec());
    if let Some(expected) = reason {
        assert!(
            matches!(&result, Err(VvcCodecError::InvalidPicture { reason }) if *reason == expected),
            "{:?}",
            result.err()
        );
    } else {
        result.unwrap();
    }
}

#[test]
fn vcl_ceilings_are_independent_of_the_nal_transport_schedule() {
    // VTM 24.0 Main 10, level 4. Keep the APS, VCL and DPH, with
    // BP, PT and DUI external. Only the three SPS scales change.
    let mut units = first(ORIGINAL_DU, 10);
    units.retain(|n| n.header().nal_unit_type != VvcNaluType::PrefixSeiNut);
    let original = units[0].clone();
    for (rate, size, du, reason) in [
        (1, 3, 6, None),
        (5, 7, 7, None),           // each maximum is 6.4 M
        (6, 3, 6, Some(VCL_RATE)), // 12.8 M, above 12 M but below 13.2 M
        (1, 8, 6, Some(VCL_SIZE)),
        (1, 3, 8, Some(VCL_SIZE)),
    ] {
        units[0] = edited(&original, |s| {
            assert_eq!(&s[119..121], &[0x21, 0x36]);
            s[119] = 0x20 | rate;
            s[120] = (size << 4) | du;
        });
        let bytes = units[0].payload().clone();
        let report = VvcSequenceHeader::inspect_bytes(bytes.clone());
        assert_eq!(
            report.parsed.as_ref().unwrap(),
            &VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(bytes.clone())).unwrap()
        );
        for (name, pos) in [
            ("bit_rate_scale", BitPos::new(119, 4)),
            ("cpb_size_scale", BitPos::new(120, 0)),
            ("cpb_size_du_scale", BitPos::new(120, 4)),
        ] {
            let field = report
                .tree
                .find_by_path(&format!(
                    "rbsp.sps_timing_hrd.general_timing_hrd_parameters.{name}"
                ))
                .unwrap();
            assert_eq!(field.span.start, pos);
            assert_eq!(report.tree.node_at_bit(pos), BitHit::Node(field.id));
        }
        assert_coverage(&report.tree, bytes.len());
        let limits = report.parsed.unwrap().nal_hrd_limits(0).unwrap();
        assert_eq!(limits.max_bit_rate(), 13_200_000);
        check(&units, reason);
    }
    // The spare's general timing must still match, but its lower level
    // cannot constrain a picture that never activates it.
    units[0] = original.clone();
    units.insert(
        1,
        edited(&original, |s| {
            s[0] |= 0x10;
            s[3] = 16;
        }),
    );
    check(&units, None);
}

// NAL HRD only, both scales zero. Pairs are in whole units of
// 64 bits/s and 16 bits. VTM's original sample has one sublayer.
fn with_nal_schedule(profile: u8, tier: bool, level: u8, pairs: &[(u64, u64)]) -> Vec<VvcNalUnit> {
    let mut b = MsbBitWriter::new();
    b.write_bits(12, 0x800).unwrap();
    b.write_ue(pairs.len() as u64 - 1).unwrap();
    b.write_bit(true);
    b.write_ue(0).unwrap();
    for &(rate, size) in pairs {
        b.write_ue(rate - 1).unwrap();
        b.write_ue(size - 1).unwrap();
        b.write_bit(false);
    }
    b.write_bits(4, 1).unwrap(); // no fields, VUI or extension, then stop bit
    let mut units = vtm()[..7].to_vec();
    let sps = with_timing(&units[1], 1, 25, &b.into_vec());
    units[1] = edited(&sps, |s| {
        s[2] = profile << 1 | u8::from(tier);
        s[3] = level;
    });
    units
}

#[test]
fn independent_minima_and_profile_specific_factors() {
    const R: u64 = 13_200_000 / 64;
    const S: u64 = 13_200_000 / 16;
    for (rate, size, reason) in [
        (R, S, None),
        (R + 1, S, Some(NAL_RATE)),
        (R, S + 1, Some(NAL_SIZE)),
    ] {
        check(&with_nal_schedule(1, false, 64, &[(rate, size)]), reason);
    }
    // Each of A.4.1 g) and A.4.2 f) has its own existential index.
    // A transport might require a single usable pair, which isn't
    // required here.
    check(
        &with_nal_schedule(1, false, 64, &[(R, S + 1), (R + 1, S)]),
        None,
    );
    check(&with_nal_schedule(65, false, 64, &[(R + 1, S)]), None);
    check(
        &with_nal_schedule(65, false, 64, &[(1, S + 1)]),
        Some(NAL_SIZE),
    );
    check(&with_nal_schedule(1, false, 65, &[(R + 1, S + 1)]), None);
    check(
        &with_nal_schedule(1, false, 65, &[(22_000_000 / 64 + 1, 1)]),
        Some(NAL_RATE),
    );
    check(&with_nal_schedule(1, false, 255, &[(R + 1, S + 1)]), None);
    check(&with_nal_schedule(127, false, 64, &[(R + 1, S + 1)]), None);
    // Main 12 High tier 4 doubles the rate factor only.
    const HIGH: u64 = 1_320 * 30_000;
    check(
        &with_nal_schedule(2, true, 64, &[(2 * HIGH / 64, HIGH / 16)]),
        None,
    );
    check(
        &with_nal_schedule(2, true, 64, &[(2 * HIGH / 64, HIGH / 16 + 1)]),
        Some(NAL_SIZE),
    );
}

#[test]
fn unselected_vps_and_sps_must_signal_the_same_general_hrd() {
    let (source, _) = buffering::grouped_schedule();
    let sps = with_timing(&vtm()[1], 1, 25, &[0x31]);
    // Equal nominal clocks, but only the VPS signals both HRD tables.
    let mut reader = VvcAccessUnitAssembler::default();
    reader.push(source[2].clone(), 0).unwrap();
    assert!(matches!(
        reader.push(sps.clone(), 1),
        Err(VvcCodecError::InvalidPicture {
            reason: "inconsistent general HRD parameters in bitstream"
        })
    ));
    assert_eq!(physical(vec![source[2].clone(), sps]).err(), Some(1));
}

#[test]
fn vps_hrd_is_checked_only_when_its_multilayer_ols_is_witnessed() {
    let (mut units, _) = buffering::grouped_schedule();
    let original = units[2].clone();
    for (scale, reason) in [(14, None), (15, Some(VCL_RATE))] {
        // Main 10 Multilayer, level 3.1. VCL DU rate 7 * 2^(6 + scale)
        // crosses 10 Mbit/s. The VCL AU and both NAL rates still fit.
        units[2] = edited(&original, |v| {
            let at = v.len() - 6;
            assert_eq!(&v[at - 1..=at + 1], &[0xd0, 0, 0x12]);
            v[at] = scale;
        });
        let pair = external_au(&units[2], &units);
        if let Some(expected) = reason {
            assert!(
                matches!(pair, Err(VvcCodecError::InvalidPicture { reason }) if reason == expected),
                "{pair:?}"
            );
        } else {
            pair.unwrap();
        }
        assert_eq!(physical(units.clone()).err(), reason.map(|_| 11));
        external_au(&units[2], &units[..8]).unwrap();
    }
}

// The grouped VPS signals both HRD tables, one row each. Copy its entire
// byte-aligned general prefix up to hrd_cpb_cnt_minus1 into layer 0's SPS.
// OLS-specific rate and size values are free to differ (§7.4.6.1).
fn grouped_sps_schedule(vps: &VvcNalUnit, sps: &VvcNalUnit, count: u64) -> VvcNalUnit {
    use wire_codec::ebsp::{rbsp_vec_to_ebsp_bytes, unescape_ebsp_to_rbsp};

    let v = unescape_ebsp_to_rbsp(vps.payload());
    let mut body = unescape_ebsp_to_rbsp(sps.payload()).into_owned();
    assert_eq!(body.split_off(109), [0x10, 0x20]);
    let mut b = MsbBitWriter::new();
    b.write_bits(7, 0b000_1001).unwrap(); // set sps_timing_hrd_params_present_flag
    for &byte in &v[20..31] {
        b.write_bits(8, u64::from(byte)).unwrap();
    }
    b.write_ue(count - 1).unwrap();
    b.write_bit(true);
    b.write_ue(0).unwrap(); // fixed rate, one tick
    // One schedule table each for NAL and VCL.
    for _ in 0..2 {
        for i in 0..count {
            // AU rate, size, DU size and rate, each minus one.
            for value in [i + 1, 1, 0, i + 1] {
                b.write_ue(value).unwrap();
            }
            b.write_bit(false);
        }
    }
    b.write_bits(4, 1).unwrap(); // no fields, VUI or extension, then stop bit
    body.extend(b.into_vec());
    VvcNalUnit::try_new(sps.header(), rbsp_vec_to_ebsp_bytes(body)).unwrap()
}

#[test]
fn general_hrd_count_crosses_vps_and_sps_but_not_the_ols_schedule_values() {
    let (mut units, _) = buffering::grouped_schedule();
    let vps = units[2].clone();
    let sps = units[3].clone();
    let video = VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(vps.payload().clone()))
        .unwrap();
    let v = &video.timing_parameters[0].sublayers[0];
    assert_eq!((v.nal_schedules.len(), v.vcl_schedules.len()), (1, 1));
    for count in [1, 2] {
        units[3] = grouped_sps_schedule(&vps, &sps, count);
        let seq = VvcSequenceHeader::inspect_bytes(units[3].payload().clone())
            .parsed
            .unwrap();
        let timing = seq.timing_hrd.unwrap();
        assert_eq!(video.general_timing_hrd.as_ref(), Some(&timing.general));
        let s = &timing.sublayers[0];
        assert_eq!(s.nal_schedules.len(), count as usize);
        assert_eq!(s.vcl_schedules.len(), count as usize);
        assert_ne!(s.nal_schedules[0], v.nal_schedules[0]);

        let direct = VvcConfig::try_new(Some(vps.clone()), units[3].clone(), units[4].clone());
        if count == 1 {
            direct.unwrap();
        } else {
            assert!(matches!(
                direct,
                Err(VvcCodecError::InvalidPicture {
                    reason: "conflicting VPS and SPS general HRD parameters"
                })
            ));
        }
        for swapped in [false, true] {
            let mut source = units.clone();
            if swapped {
                source.swap(2, 3);
            }
            let mut reader = VvcAccessUnitAssembler::default();
            reader.push(source[2].clone(), 2).unwrap();
            let second = reader.push(source[3].clone(), 3);
            if count == 1 {
                second.unwrap();
            } else {
                assert!(matches!(
                    second,
                    Err(VvcCodecError::InvalidPicture {
                        reason: "inconsistent general HRD parameters in bitstream"
                    })
                ));
            }
            assert_eq!(physical(source).err(), (count == 2).then_some(3));
        }
    }
}

const DCI_ERROR: &str = "no DCI profile covers all constraints of this OLS";

fn main_ten(level: u8, p: &mut [u8]) {
    p[2] = 2;
    p[3] = level;
}

#[test]
fn one_dci_alternative_must_cover_both_hrd_extrema_of_the_same_ols() {
    // Main 10 L5.1 permits 44 Mbit/s and 44 Mbit, Main 12 High
    // L4 permits 79.2 Mbit/s and 39.6 Mbit. The SPS itself permits
    // 66 Mbit/s and 66 Mbit, so either alternative can be sufficient.
    let pair = dci::capability(&[
        |s| main_ten(83, s),
        |s| {
            s[2] = 5;
            s[3] = 64;
        },
    ]);
    for (rate, size, reason) in [
        (44_000_000, 42_000_000, None),
        (50_000_000, 39_600_000, None),
        (50_000_000, 42_000_000, Some(DCI_ERROR)),
    ] {
        let mut units = with_nal_schedule(1, false, 86, &[(rate / 64, size / 16)]);
        let mut late = Readers::default();
        late.picture(&units, None);
        units.insert(1, pair.clone());
        check(&units, reason);
        // An intervening CVS has different maxima. A late DCI needs
        // a whole candidate for *each* CVS, not one for their union.
        let other = with_nal_schedule(1, false, 86, &[(50_000_000 / 64, 39_600_000 / 16)]);
        late.picture(&other, None);
        let mut end = vtm()[..7].to_vec();
        end.insert(1, pair.clone());
        late.picture(&end, reason.map(|_| 1));
        late.picture(&end, None);
    }
}

#[test]
fn dci_uses_declared_schedules_not_the_sps_level_or_one_schedule_index() {
    const R: u64 = 13_200_000 / 64;
    const S: u64 = 13_200_000 / 16;
    let main = dci::capability(&[|s| main_ten(64, s)]);
    let still = dci::capability(&[|s| {
        s[2] = 65 << 1;
        s[3] = 64;
    }]);
    for (dci, schedule, reason) in [
        (main.clone(), vec![(R, S + 1), (R + 1, S)], None),
        (main.clone(), vec![(R + 1, S)], Some(DCI_ERROR)),
        (main, vec![(R, S + 1)], Some(DCI_ERROR)),
        (still.clone(), vec![(R + 1, S)], None),
        (still, vec![(R, S + 1)], Some(DCI_ERROR)),
        (
            dci::capability(&[|s| main_ten(255, s)]),
            vec![(R + 1, S + 1)],
            None,
        ),
    ] {
        let mut units = with_nal_schedule(1, false, 67, &schedule);
        units.insert(1, dci);
        check(&units, reason);
    }
}

#[test]
fn dci_covers_vcl_du_even_when_the_nal_limits_fit() {
    let mut units = first(ORIGINAL_DU, 10);
    units.retain(|n| n.header().nal_unit_type != VvcNaluType::PrefixSeiNut);
    units.insert(0, dci::capability(&[|s| main_ten(48, s)]));
    let original = units[1].clone();
    for (rate, size, reason) in [
        (0x21, 0x36, None),
        (0x25, 0x36, Some(DCI_ERROR)),
        (0x21, 0x37, Some(DCI_ERROR)),
    ] {
        units[1] = edited(&original, |s| {
            s[119] = rate;
            s[120] = size;
        });
        check(&units, reason);
    }
}

#[test]
fn dci_covers_the_vps_schedule_only_after_the_second_layer_is_proven() {
    let (mut units, _) = buffering::grouped_schedule();
    units.insert(
        2,
        dci::capability(&[|s| {
            s[2] = 0x22;
            s[3] = 48;
            s[4] |= 0x40;
        }]),
    );
    let original = units[3].clone();
    for (scale, fail) in [(13, false), (14, true)] {
        units[3] = edited(&original, |v| {
            let at = v.len() - 6;
            v[at] = scale;
        });
        external_au(&units[3], &units[..9]).unwrap();
        assert_eq!(physical(units.clone()).err(), fail.then_some(12));
        assert_eq!(external_au(&units[3], &units).is_err(), fail);
    }
}

#[test]
fn dci_checks_only_the_hrd_rows_witnessed_by_retained_vcl() {
    use wire_codec::{BitRead, RbspBitReader};

    // Start with rates()'s two-sublayer L3.1 version of the VTM SPS.
    // Keep the clocks but add one NAL schedule per row. Both fit L3.1.
    let sps = rates([true, true]);
    let mut b = RbspBitReader::new(sps.payload().as_ref());
    let mut w = MsbBitWriter::new();
    for _ in 0..(880 + 8 + 1 + 64) {
        w.write_bit(b.read_bit().unwrap());
    }
    assert_eq!(b.read_bits(7).unwrap(), 0b0011111);
    w.write_bits(12, 0x800).unwrap();
    w.write_ue(0).unwrap();
    w.write_bit(true); // sps_sublayer_cpb_params_present_flag
    for rate in [6_400_000, 7_040_000] {
        w.write_bit(true);
        w.write_ue(0).unwrap();
        w.write_ue(rate / 64 - 1).unwrap();
        w.write_ue(0).unwrap();
        w.write_bit(false);
    }
    w.write_bits(3, 0).unwrap();
    w.write_rbsp_trailing_bits();
    let mut source = vtm();
    source[1] = VvcNalUnit::try_new(sps.header(), w.into_ebsp_bytes()).unwrap();
    source.insert(1, dci::capability(&[|s| main_ten(48, s)]));
    let mut readers = Readers::default();
    readers.picture(&source[..8], None);
    readers.picture(&source[8..11], None);
    let last = source[11..]
        .iter()
        .map(|n| {
            VvcNalUnit::try_new(
                VvcNaluHeader {
                    nuh_temporal_id_plus1: VvcTemporalIdPlus1::TID1,
                    ..n.header()
                },
                n.payload().clone(),
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    readers.picture(&last, Some(first_vcl(&last)));
}

#[test]
fn dci_hrd_extrema_above_u32_units_cannot_wrap_into_any_finite_tier() {
    // L6.3 High Main 16 4:4:4 Intra has the greatest finite
    // A.4 NAL rate and size factors. The SPS itself uses L15.5.
    let max = dci::capability(&[|s| {
        s[2] = (43 << 1) | 1;
        s[3] = 105;
    }]);
    const R: u64 = 2 * 8_800 * 1_600_000 / 64;
    const S: u64 = 8_800 * 1_600_000 / 16;
    for (r, s, reason) in [
        (R, S, None),
        (R + 1, S, Some(DCI_ERROR)),
        (R, S + 1, Some(DCI_ERROR)),
        ((11 << 32) / 64, 1, Some(DCI_ERROR)),
        (1, (11 << 32) / 16, Some(DCI_ERROR)),
    ] {
        let mut units = with_nal_schedule(1, false, 255, &[(r, s)]);
        units.insert(1, max.clone());
        check(&units, reason);
    }
}

const ORIGINAL_DU: &[u8] = include_bytes!("../../../../../../tests/vtm-du.vvc");
const INITIAL_TILES: &str = "tile count exceeds the initial HRD AU limit";

fn rejected_at_initial_au(units: &[VvcNalUnit], expected: &str, index: usize) {
    // The physical splitter has no chosen OLS or operating point.
    physical(units.to_vec()).unwrap();
    for mut reader in [
        VvcAccessUnitAssembler::default(),
        VvcAccessUnitAssembler::default()
            .with_operating_point(VvcOperatingPoint::try_new(0, 0).unwrap()),
    ] {
        for (i, n) in units.iter().enumerate() {
            assert!(reader.push(n.clone(), i).unwrap().is_none());
        }
        let mut at = None;
        let result = reader.finish_tracked(|&id| at = Some(id), Err, |_| {});
        assert!(
            matches!(&result, Err(VvcCodecError::InvalidPicture { reason }) if *reason == expected),
            "{:?}",
            result.err()
        );
        assert_eq!(at, Some(index));
        // The invalid AU must not be committed.
        for (i, n) in first(DU, 10).into_iter().enumerate() {
            assert!(reader.push(n, i).unwrap().is_none());
        }
        assert_eq!(reader.finish().unwrap().unwrap().slices().len(), 2);
    }
}

#[test]
fn au_zero_requires_an_applicable_buffering_period() {
    let original = first(ORIGINAL_DU, 10);
    rejected_at_initial_au(&original, INITIAL_TILES, 6);
    let mut external = original.clone();
    external.retain(|n| n.header().nal_unit_type != VvcNaluType::PrefixSeiNut);
    check(&external, None);

    // No established BP. A malformed optional message with no consuming
    // PT or DUI cannot be used to infer an initialization point either.
    let mut malformed = external.clone();
    malformed.insert(2, prefix(0, vec![0, 1, 0x59]));
    check(&malformed, None);

    // The BP alone supplies the initialization point. No PT interval
    // is needed and timing messages may also be provided externally.
    let mut only_bp = external.clone();
    only_bp.insert(2, original[2].clone());
    rejected_at_initial_au(&only_bp, INITIAL_TILES, 4);

    // The later IDR starts a new CVS, but does not establish AU 0,
    // regardless of where the first BP came from.
    for first_au in [external, first(DU, 10)] {
        let mut reader = VvcAccessUnitAssembler::default();
        for picture in [&first_au, &original] {
            for n in picture {
                assert!(reader.push(n.clone(), ()).unwrap().is_none());
            }
            assert!(reader.finish_access_unit().unwrap().is_some());
        }
    }
}

const VERTICAL_PPS: &[u8] = &[
    0, 0, 0x41, 1, 2, 7, 0xa2, 0x5c, 0x84, 3, 0x3d, 0x90, 0xb2, 0xcb, 1,
];

fn transpose(s: &mut [u8]) {
    assert_eq!(&s[7..10], &[0x20, 0x40, 0x82]);
    s[7..10].copy_from_slice(&[0x41, 1, 2]);
}

#[test]
fn one_tile_two_slices_report_the_second_vcl_after_a_dui() {
    // VTM 24.0, same flat input as DU, transposed to 64×128 with
    // --Level=4 --TileRowHeightArray=2 --RectSlicePositions="0 0 1 1".
    // Keep DU's HRD parameters (omitted by the one-tile encoder), BP,
    // PT, DUIs and DPH. The following PPS, PH and VCL are VTM output.
    let mut units = first(ORIGINAL_DU, 10);
    units[0] = edited(&units[0], transpose);
    units[1] = nal(VvcNaluType::PpsNut, VERTICAL_PPS);
    units[5] = nal(VvcNaluType::PhNut, &[0x88, 0, 0x80]);
    units[6] = nal(VvcNaluType::IdrNLp, &[1, 0xbe, 0xe8, 0x73, 0xd8]);
    units[8] = nal(VvcNaluType::IdrNLp, &[0x41, 0xbe, 0xe8, 0x73, 0xd8]);
    rejected_at_initial_au(&units, "slice count exceeds the initial HRD AU limit", 8);
    units[0] = edited(&units[0], |s| s[3] = 255);
    let au = VvcAccessUnit::try_new(None, units).unwrap();
    assert_eq!(au.config().picture().tile_count(), 1);
    assert_eq!(au.slices().len(), 2);
}

fn canvas(sps: &VvcNalUnit, width: u64, height: u64) -> VvcNalUnit {
    use wire_codec::{BitRead, RbspBitReader};
    let mut b = MsbBitWriter::new();
    let mut r = RbspBitReader::new(sps.payload());
    b.write_bits(50, r.read_bits(50).unwrap()).unwrap();
    assert!(!r.read_bit().unwrap());
    b.write_bit(true); // sps_res_change_in_clvs_allowed_flag
    assert_eq!((r.read_ue().unwrap(), r.read_ue().unwrap()), (128, 64));
    b.write_ue(width).unwrap();
    b.write_ue(height).unwrap();
    while r.more_rbsp_data() {
        b.write_bit(r.read_bit().unwrap());
    }
    b.write_rbsp_trailing_bits();
    VvcNalUnit::try_new(sps.header(), b.into_ebsp_bytes()).unwrap()
}

#[test]
fn initial_bounds_use_the_sps_canvas_and_the_real_hrd_row() {
    let mut units = first(ORIGINAL_DU, 10);
    let sps = units[0].clone();
    // Fix the actual PPS at 128×64, vary the SPS maximum around
    // floor(25 * 640 * height / 2228224) == 2.
    for height in [272, 280] {
        units[0] = canvas(&sps, 640, height);
        if height == 272 {
            rejected_at_initial_au(&units, INITIAL_TILES, 6);
        } else {
            check(&units, None);
        }
    }

    // Replace fixed_pic_rate_general_flag=1 and duration_minus1=0
    // with two clear fixed-rate flags and explicit low_delay_hrd_flag.
    for low_delay in [false, true] {
        units[0] = edited(&sps, |s| {
            assert_eq!(s[121], 0xe0);
            for i in (122..s.len()).rev() {
                s[i] = s[i] >> 1 | s[i - 1] << 7;
            }
            s[121] = 0x80 | u8::from(low_delay) << 4;
        });
        if low_delay {
            let au = VvcAccessUnit::try_new(None, units.clone()).unwrap();
            let hrd = au.config().sequence().timing_hrd.as_ref().unwrap();
            assert_eq!(hrd.sublayers[0].low_delay_hrd_flag, Some(true));
            assert!(VvcHrdClock::default().observe(&au).is_err());
        } else {
            rejected_at_initial_au(&units, INITIAL_TILES, 6);
        }
    }
    // The next known level is not an upper bound for this ratio.
    for code in [65, 255] {
        units[0] = edited(&sps, |s| s[3] = code);
        check(&units, None);
    }
    // Main 10 Still Picture is subject to A.4.1, but not A.4.2.
    units[0] = edited(&sps, |s| s[2] = 65 << 1);
    check(&units, None);
}

// VTM 24.0 with the DU input, --EnablePictureHeaderInSliceHeader=0,
// a one-tile single-slice IDR and a new PPS before the P. Keep the
// original SPS HRD tail, BP and PT. One DU has a zero last increment.
fn single_idr(vertical: bool, level: u8, time_scale: u32) -> Vec<VvcNalUnit> {
    let du = first(ORIGINAL_DU, 10);
    let sps = edited(&du[0], |s| {
        if vertical {
            transpose(s);
        }
        s[3] = level;
        // Match the AU and DU CPB sizes at 400 kbit. The original
        // DU scale of six would exceed the level 2 CPB ceiling.
        assert_eq!(s[120], 0x36);
        s[120] = 0x33;
        assert_eq!(&s[114..118], &27_000_000_u32.to_be_bytes());
        s[114..118].copy_from_slice(&time_scale.to_be_bytes());
    });
    let pps = edited(&du[1], |p| {
        if vertical {
            p[2..5].copy_from_slice(&[0x41, 1, 2]);
        }
        p[6] = if vertical { 0xa6 } else { 0x56 };
        p[7..].copy_from_slice(&[0x42, 1, 0x9e, 0xc8, 0x59, 0x65, 0x80, 0x80]);
    });
    vec![
        sps,
        pps,
        du[2].clone(),
        du[3].clone(),
        prefix(0, vec![130, 4, 0x80, 0x80, 0, 0x40]),
        nal(VvcNaluType::PhNut, &[0x88, 0, 0x80]),
        nal(VvcNaluType::IdrNLp, &[3, 0x7c, 0xe8, 0x6b, 0x40, 0x6c]),
        du[9].clone(),
    ]
}

fn commit(reader: &mut VvcAccessUnitAssembler<()>, nals: &[VvcNalUnit]) -> VvcAccessUnit {
    for nal in nals {
        assert!(reader.push(nal.clone(), ()).unwrap().is_none());
    }
    reader.finish_access_unit().unwrap().unwrap()
}

// VTM 24.0, Main 10 level 1, 64x64. Identical decoded pictures. One
// stream carries both schedules, the other a VCL schedule with separate
// PH NALs. The first P picture has no filler. The second includes a
// 282-byte prefix SEI with four physical emulation-prevention bytes.
const MINCR_NAL: &[u8] = include_bytes!("../../../../../../tests/vtm-mincr-nal.vvc");
const MINCR_VCL: &[u8] = include_bytes!("../../../../../../tests/vtm-mincr-vcl.vvc");

fn with_filler(nals: &[VvcNalUnit], bytes: usize) -> Vec<VvcNalUnit> {
    let mut result = nals.to_vec();
    let mut payload = vec![0xff; bytes - 3];
    payload.push(0x80);
    result.insert(
        result.len() - 1,
        VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::FdNut), payload.into()).unwrap(),
    );
    result
}

#[test]
fn min_cr_initial_limit_counts_the_test_domain_and_reports_the_crossing_nal() {
    // §A.4.2 g. Exact limit 4096 * (15/8) / 2 = 3840 bytes.
    for (data, count, size, crossing) in [
        (MINCR_NAL, 8, 366, 8), // suffix DPH
        (MINCR_VCL, 9, 108, 8), // FD immediately after the IDR
    ] {
        let units = first(data, count);
        let exact = with_filler(&units, 3840 - size);
        let mut reader = VvcAccessUnitAssembler::default();
        let idr = commit(&mut reader, &exact);
        assert_eq!(
            VvcHrdClock::default()
                .observe(&idr)
                .unwrap()
                .unwrap()
                .removal,
            0
        );
        rejected_at_initial_au(
            &with_filler(&units, 3841 - size),
            "VVC AU exceeds the initial HRD byte limit",
            crossing,
        );
    }
}

#[test]
fn min_cr_interval_keeps_fractional_bytes_and_allows_a_corrected_retry() {
    for (data, first_end, second_end, count, size) in
        [(MINCR_NAL, 8, 11, 15, 368), (MINCR_VCL, 9, 13, 18, 26)]
    {
        let units = first(data, count);
        let mut reader = VvcAccessUnitAssembler::default();
        let mut clock = VvcHrdClock::default();
        let initial = commit(&mut reader, &units[..first_end]);
        let p = commit(&mut reader, &units[first_end..second_end]);
        let mut order = crate::output::VvcOutputOrder::default();
        for (i, au) in [initial, p].iter().enumerate() {
            order.observe(au, i).unwrap();
            assert_eq!(clock.observe(au).unwrap().unwrap().removal, i as u64);
        }
        // §A.4.2 h. One tick gives 4320.9984 bytes, never 4321.
        let last = &units[second_end..];
        let oversized = commit(&mut reader.clone(), &with_filler(last, 4321 - size));
        assert!(matches!(
            clock.observe(&oversized),
            Err(VvcCodecError::InvalidPicture {
                reason: "VVC AU exceeds the HRD removal interval byte limit"
            })
        ));
        let mut signal = None;
        assert!(
            order
                .observe_tracked(&oversized, 2, |id, at| signal = Some((id, at)))
                .is_err()
        );
        // The Type II test includes the suffix DPH. Type I crosses at FD.
        let crossing = if data == MINCR_NAL {
            last.len()
        } else {
            last.len() - 1
        };
        assert_eq!(
            signal,
            Some((2, crate::output::VvcOrderSignal::HrdBytes(crossing)))
        );
        let fits = commit(&mut reader, &with_filler(last, 4320 - size));
        assert_eq!(clock.observe(&fits).unwrap().unwrap().removal, 2);
    }
}

#[test]
fn removal_interval_bounds_follow_the_current_pps_and_roll_back() {
    let du = first(ORIGINAL_DU, 17);
    // A.4.2 d/j give exactly two slices at level 2 or two tiles at level 3
    // at 240 Hz. One more unit in the time scale drops the bound to one.
    for (vertical, level, message) in [
        (
            true,
            32,
            "slice count exceeds the HRD removal interval limit",
        ),
        (
            false,
            48,
            "tile count exceeds the HRD removal interval limit",
        ),
    ] {
        let pps = if vertical {
            nal(VvcNaluType::PpsNut, VERTICAL_PPS)
        } else {
            edited(&du[1], |p| p[9] = 0x19)
        };
        let ph = nal(VvcNaluType::PhNut, &[0x28, 9, 8]);
        let split = [
            pps,
            du[10].clone(),
            du[11].clone(),
            ph.clone(),
            nal(VvcNaluType::TrailNut, &[0x12, 0x82, 0xf0, 0x46, 0x52]),
            du[14].clone(),
            nal(VvcNaluType::TrailNut, &[0x52, 0x82, 0xf0, 0x46, 0x52]),
            du[16].clone(),
        ];
        for increment in [0, 1] {
            let initial = single_idr(vertical, level, 240 * 900_000 + increment);
            let mut reader = VvcAccessUnitAssembler::default();
            let idr = commit(&mut reader, &initial);
            let next = commit(&mut reader.clone(), &split);
            assert_eq!(next.slices().len(), 2);
            assert_eq!(
                next.config().picture().tile_count(),
                if vertical { 1 } else { 2 }
            );
            let mut clock = VvcHrdClock::default();
            assert_eq!(clock.observe(&idr).unwrap().unwrap().removal, 0);
            let observed = clock.observe(&next);
            if increment == 0 {
                assert_eq!(observed.unwrap().unwrap().removal, 1);
            } else {
                assert!(
                    matches!(observed,Err(VvcCodecError::InvalidPicture {reason}) if reason == message)
                );
                // The failed projection must not consume its predecessor.
                let single = [
                    du[10].clone(),
                    initial[4].clone(),
                    ph.clone(),
                    nal(VvcNaluType::TrailNut, &[0x25, 5, 0xe0, 0x44, 0x5d, 0xc0]),
                    du[16].clone(),
                ];
                let retry = commit(&mut reader, &single);
                assert_eq!(clock.observe(&retry).unwrap().unwrap().removal, 1);
            }
        }
    }
}

#[test]
fn removal_sample_limit_crosses_a_cvs_only_with_a_proven_predecessor() {
    // A.4.2 a uses the previous SPS. At level 2 a 128×128 maximum
    // permits 225 Hz, while 128×64 permits the full 300 Hz Main tier.
    for increment in [0, 1] {
        let small = single_idr(false, 32, 225 * 900_000 + increment);
        let mut large = small.clone();
        large[0] = canvas(&small[0], 128, 128);
        for (old, new, fail) in [(&small, &large, false), (&large, &small, increment != 0)] {
            let mut reader = VvcAccessUnitAssembler::default();
            let mut clock = VvcHrdClock::default();
            let previous = commit(&mut reader, old);
            clock.observe(&previous).unwrap().unwrap();
            let detached = VvcAccessUnit::try_new(None, new.clone()).unwrap();
            assert_eq!(
                clock.clone().observe(&detached).unwrap().unwrap().removal,
                1
            );
            let current = commit(&mut reader, new);
            let result = clock.observe(&current);
            if fail {
                assert!(matches!(
                    result,
                    Err(VvcCodecError::InvalidPicture {
                        reason: "VVC removal interval violates MaxLumaSr"
                    })
                ));
            } else {
                assert_eq!(result.unwrap().unwrap().removal, 1);
            }
        }
    }
}
