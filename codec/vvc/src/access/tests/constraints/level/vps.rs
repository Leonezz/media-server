//! VTM 24, 64×64 base and 96×96 enhancement. Only the VPS changes.
use super::*;
use wire_codec::{BitRead, BitWrite, MsbBitWriter, RbspBitReader};

// PTL 1 is for the pair. Leave the single-layer SPS/PTL and the
// coded pictures alone: A.4 uses the multi-layer OLS's own geometry.
fn declaration(n: &VvcNalUnit, level: u8, width: u64, capacity: u64) -> VvcNalUnit {
    with_capacities(n, level, width, &[capacity])
}

fn with_capacities(n: &VvcNalUnit, level: u8, width: u64, capacities: &[u64]) -> VvcNalUnit {
    assert!(matches!(capacities.len(), 1 | 5));
    let mut source = RbspBitReader::new(n.payload().as_ref());
    let mut w = MsbBitWriter::new();
    for _ in 0..112 {
        w.write_bit(source.read_bit().unwrap());
    }
    assert_eq!(source.read_bits(8).unwrap(), 51);
    w.write_bits(8, level.into()).unwrap();
    for _ in 120..145 {
        w.write_bit(source.read_bit().unwrap());
    }
    // vps_sublayer_dpb_params_present_flag is originally zero.
    assert!(!source.read_bit().unwrap());
    w.write_bit(capacities.len() > 1);
    for _ in 146..149 {
        w.write_bit(source.read_bit().unwrap());
    }
    assert_eq!(source.read_bits(7).unwrap(), 12);
    assert_eq!(source.read_bits(7).unwrap(), 12);
    assert!(source.read_bit().unwrap());
    for capacity in capacities {
        w.write_ue(capacity - 1).unwrap();
        // Keep the signalled reorder bound strictly below capacity.
        w.write_ue(capacity - 1).unwrap();
        w.write_ue(0).unwrap();
    }
    assert_eq!(source.read_bits(13).unwrap(), 97);
    w.write_ue(width).unwrap();
    while source.more_rbsp_data() {
        w.write_bit(source.read_bit().unwrap());
    }
    w.write_rbsp_trailing_bits();
    VvcNalUnit::try_new(n.header(), w.into_ebsp_bytes()).unwrap()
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
        (17, 392, 12, None), // reserved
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
fn vps_levels_use_the_target_dpb_row_and_never_an_unseen_high_row() {
    let mut units = first_au(include_bytes!("../../../../../tests/vtm-spatial.vvc"), 19);
    let original = units[2].clone();
    for (rows, expected) in [([8, 8, 8, 12, 12], None), ([8, 8, 12, 12, 12], Some(15))] {
        units[2] = with_capacities(&original, 16, 384, &rows);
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
                grid.config().dci_evidence(true),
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
