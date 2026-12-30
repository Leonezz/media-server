//! H.274 §8.7.2, parameter set availability in decoding order.
use super::*;

const YES: &[u8] = &[129, 1, 0xc0];
const MAYBE: &[u8] = &[129, 1, 0x40];

#[test]
fn external_configuration_does_not_prove_in_band_presence_and_late_claims_cover_the_clvs() {
    let original = picture(0, &[]);
    let configured = || VvcAccessUnitAssembler::try_with_parameter_sets(&original[1..5]).unwrap();
    let mut missing = picture(0, &[YES]);
    missing.remove(1); // SPS inherited from the external configuration
    let mut reader = configured();
    assert_eq!(single(&mut reader, &missing), Err(4));
    single(&mut reader, &picture(0, &[YES])).unwrap();
    let mut reader = configured();
    missing[4] = prefix(0, MAYBE.to_vec());
    single(&mut reader, &missing).unwrap();
    single(&mut reader, &picture(1, &[])).unwrap();
    assert_eq!(single(&mut reader, &picture(2, &[YES])), Err(1));
}

fn stream(data: &'static [u8]) -> Vec<VvcNalUnit> {
    VvcAnnexB::decode_exact(data)
        .unwrap()
        .units()
        .iter()
        .map(|n| n.nal.clone())
        .collect()
}

fn retag(nal: &VvcNalUnit, kind: VvcNaluType, tid: u8) -> VvcNalUnit {
    let mut header = nal.header();
    header.nal_unit_type = kind;
    header.nuh_temporal_id_plus1 = VvcTemporalIdPlus1::try_from(tid + 1).unwrap();
    VvcNalUnit::try_new(header, nal.payload().clone()).unwrap()
}

#[test]
fn zero_makes_no_assertion_and_is_not_a_cancellation() {
    let mut reader = VvcAccessUnitAssembler::default();
    let mut omitted = [42, 1, 0x59].repeat(4096);
    omitted.extend(nested(YES));
    for (i, payload, source, update) in [
        (
            0,
            Some(omitted.as_slice()),
            Some((5, 4096 * 3 + 5)),
            Some(true),
        ),
        (1, Some(MAYBE), Some((1, 2)), Some(false)),
        (2, None, None, None),
    ] {
        let au = next(&mut reader, &picture(i, payload.as_slice()));
        let indication = au.parameter_sets_inclusion();
        assert!(indication.self_contained_signalled);
        assert_eq!(indication.source, source);
        assert_eq!(
            indication.update.map(|u| u.psii_self_contained_clvs_flag),
            update
        );
    }
    assert_eq!(
        next(&mut reader, &picture(0, &[])).parameter_sets_inclusion(),
        Default::default()
    );
    let mut cold = VvcAccessUnitAssembler::try_with_parameter_sets(&vtm()[1..5]).unwrap();
    let pu = next(&mut cold, &picture(1, &[YES]));
    assert!(!pu.lighting().starts_clvs);
    assert!(pu.parameter_sets_inclusion().self_contained_signalled);
}

#[test]
fn only_whole_picture_targets_can_establish_the_guarantee() {
    let stream = stream(include_bytes!("../../../../tests/vtm-subpic-id31.vvc"));
    let mut pieces = vec![133, 5, 0x5a, 0xe0]; // subpicture 3
    pieces.extend(YES);
    pieces.extend([133, 5, 0x5a, 0x60]); // subpicture 1
    pieces.extend(MAYBE);
    // A single wrapper explicitly naming both IDs is still scoped.
    let both = [133, 5, 0x54, 0xb6, 129, 1, 0xc0];
    for msg in [pieces.as_slice(), both.as_slice()] {
        let mut units = stream[..6].to_vec();
        units.insert(2, prefix(0, msg.to_vec()));
        let local = physical(units.clone())
            .unwrap()
            .parameter_sets_inclusion(VvcLayerId::BASE);
        assert_eq!(local.source, Some((2, 6)));
        assert_eq!(local.update, None);
        assert!(!local.self_contained_signalled);
        let au = VvcAccessUnit::try_new(None, units).unwrap();
        assert_eq!(au.parameter_sets_inclusion(), local);
    }
    let mut full = stream[..6].to_vec();
    full.insert(2, prefix(0, both.to_vec()));
    full.insert(3, prefix(0, YES.to_vec()));
    let result = physical(full.clone())
        .unwrap()
        .parameter_sets_inclusion(VvcLayerId::BASE);
    assert_eq!(result.source, Some((3, 2)));
    assert!(result.self_contained_signalled);
    full[3] = prefix(0, MAYBE.to_vec());
    assert_eq!(physical(full).err(), Some(3));
}

#[test]
fn leading_rasl_exemption_belongs_only_to_the_initial_irap() {
    let units = stream(include_bytes!("../../../../tests/vtm-crei-rasl-i.vvc"));
    let mut cra = units[5..10].to_vec();
    let mut rasl = units[10..].to_vec();
    // The RASL PH now selects external PPS 1, instead of PPS 0.
    let pps = edited(&cra[1], |bytes| bytes[0] = 4);
    rasl[0] =
        VvcNalUnit::try_new(rasl[0].header(), Bytes::from_static(&[0x08, 0x04, 0x80])).unwrap();
    cra.insert(2, prefix(0, YES.to_vec()));
    for begins in [true, false] {
        let mut reader = VvcAccessUnitAssembler::try_with_parameter_sets([&pps]).unwrap();
        if !begins {
            next(&mut reader, &units[..5]);
        }
        let au = next(&mut reader, &cra);
        assert_eq!(au.lighting().starts_clvs, begins);
        let mut radl = rasl.clone();
        radl[1] = retag(&radl[1], VvcNaluType::RadlNut, 1);
        assert_eq!(single(&mut reader.clone(), &radl), Err(0));
        assert_eq!(
            single(&mut reader, &rasl),
            if begins { Ok(()) } else { Err(0) }
        );
    }
}

#[test]
fn a_suffix_aps_only_counts_after_its_picture() {
    let mut first = picture(0, &[YES]);
    let alf = first.remove(4);
    let mut reader = VvcAccessUnitAssembler::try_with_parameter_sets([&alf]).unwrap();
    first.push(retag(&alf, VvcNaluType::SuffixApsNut, 0));
    assert_eq!(single(&mut reader, &first), Err(4));
    // An active but unreferenced external APS need not occur in this CLVS.
    let unused = edited(&alf, |body| body[0] -= 1);
    let mut reader = VvcAccessUnitAssembler::try_with_parameter_sets([&unused]).unwrap();
    let au = next(&mut reader, &picture(0, &[YES]));
    assert!(au.references_aps(&alf));
    assert!(!au.references_aps(&unused));
}

#[test]
fn stsa_requires_a_fresh_same_tid_pps_at_the_switch_and_each_later_use() {
    let v = stream(include_bytes!("../../../../tests/vtm-shutter-timing.vvc"));
    let mut idr = v[..8].to_vec();
    // VTM 24.0 POCs 0,2,1. Use PPS 1 for the IDR, keeping PPS 0 for
    // TemporalId 4. ue(1) takes two formerly zero byte-alignment bits.
    idr[6] = edited(&v[6], |u| {
        u[..6].copy_from_slice(&[0xc2, 0x00, 0x91, 0x3c, 0x02, 0x7e])
    });
    idr[1] = edited(&v[1], |u| u[0] = 4);
    let pps = retag(&v[1], VvcNaluType::PpsNut, 4);
    idr.insert(2, pps.clone());
    idr.insert(6, prefix(0, YES.to_vec()));
    let mut reader = VvcAccessUnitAssembler::default();
    next(&mut reader, &idr);
    // PPS 0 was sent before the STSA PU and its own TID is 4.
    assert_eq!(single(&mut reader.clone(), &v[8..10]), Err(0));
    let refreshed = [pps.clone(), v[8].clone(), v[9].clone()];
    single(&mut reader.clone(), &refreshed).unwrap();
    let use_one = edited(&v[8], |u| {
        u[..7].copy_from_slice(&[0x92, 0x02, 0x28, 0x44, 0xa9, 0x42, 0x78])
    });
    next(&mut reader, &[use_one, v[9].clone()]);
    // A later TID 5 picture may use the old TID 4 PPS. At TID 4 it
    // must be repeated at or after the switch, even with PSII now 0.
    single(&mut reader.clone(), &v[10..]).unwrap();
    let later = retag(&v[10], VvcNaluType::TrailNut, 4);
    let zero = retag(&prefix(0, MAYBE.to_vec()), VvcNaluType::PrefixSeiNut, 4);
    assert_eq!(single(&mut reader.clone(), &[zero, later.clone()]), Err(1));
    single(&mut reader, &[pps, later]).unwrap();
    let mut split = VvcAccessUnitSplitter::default();
    for (i, nal) in idr.into_iter().enumerate() {
        assert!(split.push(nal, i).unwrap().is_none());
    }
    split
        .finish_access_unit_tracked(|_| {}, Err)
        .unwrap()
        .unwrap();
    assert!(split.push(v[8].clone(), 17).unwrap().is_none());
    let mut at = None;
    assert!(
        split
            .finish_access_unit_tracked(|&id| at = Some(id), Err)
            .is_err()
    );
    assert_eq!(at, Some(17));
}

#[test]
fn grouped_layers_expose_separate_physical_and_projected_origins() {
    let mut units = stream(include_bytes!("../../../../tests/vtm-grouped.vvc"));
    units.truncate(13);
    units.insert(11, prefix(1, MAYBE.to_vec()));
    units.insert(6, prefix(0, YES.to_vec()));
    let mut ignored = units[6].header();
    ignored.nuh_reserved_zero_bit = true;
    units.insert(6, VvcNalUnit::try_new(ignored, Bytes::new()).unwrap());
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let group = physical(units).unwrap();
    let base = VvcLayerId::BASE;
    let upper = VvcLayerId::try_from(1).unwrap();
    assert_eq!(group.parameter_sets_inclusion(base).source, Some((7, 2)));
    assert_eq!(group.parameter_sets_inclusion(upper).source, Some((13, 2)));
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&group, None, None).unwrap() else {
        panic!()
    };
    let mut reader = plan.assembler().unwrap();
    for (n, source) in plan.extract_au(group).unwrap() {
        assert!(reader.push(n, source).unwrap().is_none());
    }
    let au = reader.finish().unwrap().unwrap();
    for pu in au.pictures() {
        let info = pu.parameter_sets_inclusion();
        assert_eq!(info, au.parameter_sets_inclusion(pu.layer_id()));
        assert_eq!(info.self_contained_signalled, pu.layer_id() == base);
        let (nal, offset) = info.source.unwrap();
        assert_eq!(offset, 2);
        assert_eq!(au.units()[nal].0.header().nuh_layer_id, pu.layer_id());
        assert_eq!(nal, if pu.layer_id() == base { 6 } else { 12 });
    }
}

#[test]
fn aps_uses_the_referring_slice_and_not_the_picture_header() {
    let v = stream(include_bytes!("../../../../tests/vtm-wpp-partition-ph.vvc"));
    let mut idr = v[..6].to_vec();
    idr.insert(3, prefix(0, YES.to_vec()));
    // Repackage the real STSA ALF APS 7 as a suffix of the preceding
    // IDR. Its bytes are unchanged, but it now predates the switch.
    idr.push(retag(&v[6], VvcNaluType::SuffixApsNut, 2));
    let mut reader = VvcAccessUnitAssembler::default();
    next(&mut reader, &idr);
    assert_eq!(single(&mut reader.clone(), &v[7..10]), Err(1));
    let refreshed = next(&mut reader, &v[6..10]);
    assert!(refreshed.references_aps(&v[6]));
    // A stale APS of the same type, but a different ID, is irrelevant.
    *idr.last_mut().unwrap() = edited(idr.last().unwrap(), |bytes| bytes[0] -= 1);
    let mut reader = VvcAccessUnitAssembler::default();
    next(&mut reader, &idr);
    single(&mut reader, &v[7..10]).unwrap();
}

#[test]
fn an_independent_operating_point_inherits_only_retained_psii_messages() {
    let mut v = stream(include_bytes!("../../../../tests/vtm-shutter-timing.vvc"));
    v.insert(
        8,
        retag(&prefix(0, YES.to_vec()), VvcNaluType::PrefixSeiNut, 4),
    );
    let survey: VvcLayerSurvey = v.iter().map(VvcNalUnit::header).collect();
    let mut split = VvcAccessUnitSplitter::default();
    let mut groups = Vec::new();
    for (i, n) in v.into_iter().enumerate() {
        groups.extend(split.push(n, i).unwrap());
    }
    groups.extend(split.finish().unwrap());
    assert_eq!(groups.len(), 3);
    for high in [0, 4, 5] {
        let point = VvcOperatingPoint::try_new(0, high).unwrap();
        let plan = survey.select(&groups[0], Some(point), None).unwrap();
        let mut reader = plan.assembler().unwrap();
        for (i, g) in groups.iter().enumerate() {
            let info = g.parameter_sets_inclusion(VvcLayerId::BASE);
            assert_eq!(info.self_contained_signalled, i != 0);
            assert_eq!(info.source, (i == 1).then_some((0, 2)));
            let units = plan.extract_au(g.units().to_vec()).unwrap();
            assert_eq!(units.is_empty(), [0, 4, 5][i] > high);
            if units.is_empty() {
                continue;
            }
            for (n, source) in units {
                assert!(reader.push(n, source).unwrap().is_none())
            }
            let au = reader.finish_access_unit().unwrap().unwrap();
            assert_eq!(au.parameter_sets_inclusion(), info);
        }
    }
}
