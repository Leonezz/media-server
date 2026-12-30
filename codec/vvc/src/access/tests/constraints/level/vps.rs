//! VTM 24, 64×64 base and 96×96 enhancement. Only the VPS changes.
use super::*;

// PTL 1 is for the pair. Leave the single-layer SPS/PTL and the
// coded pictures alone: A.4 uses the multi-layer OLS's own geometry.
fn declaration(n: &VvcNalUnit, level: u8, width: u64, capacity: u64) -> VvcNalUnit {
    spatial_vps(n, level, width, &[capacity])
}

#[test]
fn vps_levels_need_real_layers_but_no_external_sps_or_selected_upper_picture() {
    let mut units = spatial();
    let original = units[2].clone();
    for (level, width, capacity, reason) in [
        (16, 256, 12, None), // 2/3 of MaxLumaPs, capacity 12
        (16, 384, 8, None),
        (16, 384, 12, Some("DPB capacity exceeds MaxDpbSize")),
        (16, 392, 8, Some("PicSizeMaxInSamplesY exceeds MaxLumaPs")),
        (32, 392, 12, None),
        // Reserved level 17: no interpolation or use of L1's limits.
        // Both the axis and DPB capacity must still fit L2.
        (17, 392, 12, None),
        (17, 848, 12, None),
        (17, 856, 12, Some("DPB capacity exceeds MaxDpbSize")),
        (17, 984, 8, None),
        (
            17,
            992,
            8,
            Some("maximum picture dimension exceeds level limit"),
        ),
        (255, 392, 12, None),
    ] {
        units[2] = declaration(&original, level, width, capacity);
        let report = VvcVideoParameters::inspect_bytes(units[2].payload().clone());
        assert_eq!(
            report.parsed.unwrap(),
            VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(
                units[2].payload().clone()
            ))
            .unwrap()
        );
        assert!(
            report
                .tree
                .find_by_path("rbsp.ols_dpb[0].vps_ols_dpb_pic_width")
                .is_some()
        );
        // A base-only prefix does not prove the pair is a C.6 target.
        external_au(&units[2], &units[..8]).unwrap();
        assert_eq!(
            physical(units.clone()).err(),
            reason.map(|_| 12),
            "{level} {width} {capacity}"
        );
        let actual = external_au(&units[2], &units);
        if let Some(expected) = reason {
            assert!(
                matches!(actual, Err(VvcCodecError::InvalidPicture { reason }) if reason == expected),
                "{actual:?}"
            );
        } else {
            actual.unwrap();
        }
    }
}

// Give one lower sublayer an explicit level and restore the normal
// level immediately below it (§7.4.4.1, descending presence bits).
fn one_level(n: &VvcNalUnit, tid: u8) -> VvcNalUnit {
    let mut v = unescape_ebsp_to_rbsp(n.payload()).into_owned();
    assert_eq!(&v[14..18], &[51, 0xc0, 0, 0]);
    v[16] = 0x30 << (tid - 1);
    v.splice(17..17, [16, 51]);
    VvcNalUnit::try_new(n.header(), rbsp_vec_to_ebsp_bytes(v)).unwrap()
}

fn second_au_error(units: &[VvcNalUnit]) -> Option<(usize, &'static str)> {
    let mut reader = VvcAccessUnitSplitter::default();
    for (i, n) in units.iter().enumerate() {
        assert_eq!(reader.push(n.clone(), i).unwrap().is_some(), i == 14);
    }
    let mut at = None;
    match reader.finish_tracked(|&i| at = Some(i), Err, |_| {}) {
        Ok(Some(_)) => None,
        Err(VvcCodecError::InvalidPicture { reason }) => Some((at.unwrap(), reason)),
        other => panic!("unexpected result: {:?}", other.err()),
    }
}

#[test]
fn vps_levels_distinguish_unobserved_and_excluded_tids() {
    let mut units = first_au(include_bytes!("../../../../../tests/vtm-spatial.vvc"), 19);
    let signal = declaration(&units[2], 51, 392, 12);
    for (tid, limit, upper, expected) in [
        (1, 3, true, None),
        (2, 2, false, None),
        (2, 2, true, Some(17)),
        (2, 3, true, Some(15)),
    ] {
        units[2] = edited(&one_level(&signal, tid), |v| {
            v[3] = (v[3] & !3) | (limit >> 1);
            v[4] = (v[4] & 0x7f) | (limit << 7);
        });
        // Both original IDRs are present. In AU 1 a cutoff of two
        // removes the base TID 2 PU but leaves the enhancement PU.
        let observed = second_au_error(&units[..if upper { 19 } else { 17 }]);
        assert_eq!(
            observed,
            expected.map(|i| (i, "PicSizeMaxInSamplesY exceeds MaxLumaPs"))
        );
    }
}

#[test]
fn reserved_vps_sublayer_needs_both_an_upper_bound_and_a_retained_tid() {
    let mut units = first_au(include_bytes!("../../../../../tests/vtm-spatial.vvc"), 19);
    let source = units[2].clone();
    // The IDR pair has explicit L3.1 at TID 0. The bound at TID 2
    // only becomes testable at the first retained TRAIL of that TID.
    for (tid, width, fail) in [(1, 992, false), (2, 984, false), (2, 992, true)] {
        let signal = one_level(&declaration(&source, 51, width, 8), tid);
        units[2] = edited(&signal, |p| {
            assert_eq!(p[17], 16);
            p[17] = 17;
        });
        assert_eq!(
            second_au_error(&units),
            fail.then_some((15, "maximum picture dimension exceeds level limit"))
        );
    }
}

#[test]
fn vps_levels_use_the_target_dpb_row_and_never_an_unseen_high_row() {
    let mut units = first_au(include_bytes!("../../../../../tests/vtm-spatial.vvc"), 19);
    let original = units[2].clone();
    for (rows, expected) in [([8, 8, 8, 12, 12], None), ([8, 8, 12, 12, 12], Some(15))] {
        units[2] = spatial_vps(&original, 16, 384, &rows);
        assert_eq!(
            second_au_error(&units),
            expected.map(|i| (i, "DPB capacity exceeds MaxDpbSize"))
        );
    }
}

#[test]
fn vps_levels_apply_when_assembling_a_selected_ols_without_source_precheck() {
    let mut units = first_au(include_bytes!("../../../../../tests/vtm-spatial.vvc"), 19);
    units[2] = one_level(&declaration(&units[2], 51, 392, 12), 2);
    let first = physical(units[..14].to_vec()).unwrap();
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let point = VvcOperatingPoint::try_new(1, 2).unwrap();
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&first, Some(point), None).unwrap()
    else {
        panic!()
    };
    let mut reader = VvcLayeredAccessUnitAssembler::try_new(plan).unwrap();
    for (i, nal) in units.into_iter().enumerate() {
        assert_eq!(reader.push(nal, i).unwrap().is_some(), i == 14);
    }
    let mut at = None;
    let result = reader.finish_tracked(|&i| at = Some(i));
    assert!(
        matches!(
            result,
            Err(VvcCodecError::InvalidPicture {
                reason: "PicSizeMaxInSamplesY exceeds MaxLumaPs"
            })
        ),
        "{:?}",
        result.err()
    );
    assert_eq!(at, Some(15));
}

#[test]
fn vps_levels_retain_an_earlier_grid_for_each_ols_independently() {
    use crate::access::constraints::dci::DciProfiles;
    let source = spatial();
    let mut video =
        VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(source[2].payload().clone()))
            .unwrap();
    let grid = VvcAccessUnit::try_new(
        None,
        first_au(
            include_bytes!("../../../../../tests/vtm-subpic-dbf-closed.vvc"),
            6,
        ),
    )
    .unwrap();
    // Same layer set, distinct output flags and PTLs. The two-column
    // PPS is valid at L3.1. One applicable L1 OLS suffices to reject it.
    let mut extra = video.output_layer_sets[1].clone();
    extra.vps_ols_ptl_idx = 2;
    extra.vps_ols_output_layer_flag[0] = true;
    video.output_layer_sets.push(extra);
    video.profiles.push(video.profiles[1].clone());
    for restricted in [None, Some(1), Some(2)] {
        for (i, p) in video.profiles.iter_mut().enumerate().skip(1) {
            p.profile_tier_level.general_level_idc = if restricted == Some(i) { 16 } else { 51 };
        }
        let ols = assembler::TimingOls::explicit(&video);
        let mut reader = DciProfiles::default();
        reader.begin_au(Some(3), &ols, Default::default());
        reader
            .check_slice(
                &ols,
                &source[6],
                true,
                true,
                grid.config().dci_evidence(true, 0),
            )
            .unwrap();
        reader.begin_au(None, &ols, Default::default());
        let result = reader.check_slice(&ols, &source[12], true, true, Default::default());
        assert_eq!(result.is_err(), restricted.is_some());
        if let Err(error) = result {
            assert!(matches!(
                error,
                VvcCodecError::InvalidPicture {
                    reason: "picture partition exceeds VPS OLS level limits"
                }
            ));
        }
        // A new CVS cannot inherit a previous CVS's PPS facts.
        reader.begin_au(Some(3), &ols, Default::default());
        for i in [6, 12] {
            reader
                .check_slice(&ols, &source[i], true, true, Default::default())
                .unwrap();
        }
    }
}
