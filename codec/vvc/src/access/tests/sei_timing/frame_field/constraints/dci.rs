//! Actual DCI alternatives and AU-level scope (§§7.4.3.1, 7.4.4.1–2).
use super::*;
use crate::access::tests::constraints::{
    aps_free_idr, constrained, external_au, multilayer_gci, sample,
};
use wire_codec::ebsp::{rbsp_vec_to_ebsp_bytes, unescape_ebsp_to_rbsp};

mod level;

// Reuse the exact Main 12 single-sublayer PTL (incl. its sub-profile
// count). Only the listed GCI bits differ between DCI alternatives.
pub(super) fn capability(profiles: &[fn(&mut [u8])]) -> VvcNalUnit {
    let template = sample(|_| {});
    let sps = unescape_ebsp_to_rbsp(template[0].payload());
    let mut bytes = vec![u8::try_from(profiles.len() - 1).unwrap()];
    for change in profiles {
        let mut v = sps.to_vec();
        change(&mut v);
        bytes.extend_from_slice(&v[2..16]);
    }
    bytes.push(0x40);
    VvcNalUnit::try_new(
        VvcNaluHeader::new(VvcNaluType::DciNut),
        rbsp_vec_to_ebsp_bytes(bytes),
    )
    .unwrap()
}

fn ten_bits(s: &mut [u8]) {
    s[4] |= 1;
    s[5] |= 0x40;
}
fn no_trail(s: &mut [u8]) {
    s[5] |= 4;
}
fn no_idr(s: &mut [u8]) {
    s[6] |= 0x40;
}

#[test]
fn dci_general_limits_need_one_real_candidate_per_ols() {
    for (dci, fail) in [
        (capability(&[|s| s[4] |= 1]), false),
        (capability(&[ten_bits]), true),
        (capability(&[ten_bits, no_idr]), true),
        (capability(&[ten_bits, no_trail]), false),
        (
            capability(&[ten_bits, |s| {
                s[2] = 0xfe;
                no_idr(s)
            }]),
            false,
        ),
    ] {
        let mut first = sample(|_| {})[..5].to_vec();
        first.insert(0, dci);
        assert_eq!(physical(first.clone()).err(), fail.then_some(4));
        assert_eq!(VvcAccessUnit::try_new(None, first).is_err(), fail);
    }
}

#[test]
fn dci_general_limits_do_not_switch_candidates_between_pictures() {
    let mut units = sample(|_| {});
    units.insert(0, capability(&[no_idr, no_trail]));
    let mut readers = Readers::default();
    readers.picture(&units[..6], None);
    readers.picture(&units[6..8], Some(0));
}

#[test]
fn dci_general_limits_late_declaration_checks_separate_cvs_requirements() {
    // One 12-bit IDR, followed by a 10-bit CVS with TRAIL. A late
    // max-10-bit PTL needs another PTL covering the earlier 12-bit CVS.
    let idr = sample(|_| {});
    let ten = vtm();
    for (dci, fail) in [
        (capability(&[ten_bits, no_trail]), false),
        (capability(&[ten_bits, no_idr]), true),
        (capability(&[no_trail]), true),
    ] {
        let mut readers = Readers::default();
        readers.picture(&idr[..5], None);
        readers.picture(&ten[..7], None);
        readers.picture(&ten[7..10], None);
        let mut next = ten[10..].to_vec();
        next.insert(1, dci);
        readers.picture(&next, fail.then_some(1));
        if fail {
            readers.picture(&idr[..5], None);
        }
    }
}

fn multilayer(s: &mut [u8]) {
    s[2] = 0x22;
    s[4] |= 0x40;
}

#[test]
fn dci_general_limits_check_retained_layers_before_projection() {
    // The first candidate permits only one layer. The second permits
    // several but excludes a tool or a VCL type used in this group.
    let grouped = first(GROUPED, 13);
    for (dci, raw_error) in [
        (
            capability(&[ten_bits, |s| {
                multilayer(s);
                no_idr(s)
            }]),
            true,
        ),
        (
            capability(&[ten_bits, |s| {
                multilayer(s);
                s[12] |= 4
            }]),
            false,
        ), // ALF
    ] {
        let mut units = grouped.clone();
        units.insert(2, dci.clone());
        assert_eq!(physical(units.clone()).err(), Some(12));
        // An externally delimited AU conveys NAL types but not which
        // SPS is active. The OLS 0 selection would drop the second PU.
        assert_eq!(external_au(&units[3], &units).is_err(), raw_error);
        let mut singletons = first(SEPARATE, 15);
        singletons.insert(2, dci);
        physical(singletons).unwrap();
    }
}

#[test]
fn dci_general_limits_take_each_ols_at_its_own_temporal_cutoff() {
    // OLS 0 can use the single-layer candidate. OLS 1 can use only
    // the no-TRAIL alternative. The sole TRAIL in AU 1 is TID 2.
    for limit in [2u8, 3] {
        let mut units = first(
            include_bytes!("../../../../../../tests/vtm-spatial.vvc"),
            17,
        );
        units[2] = edited(&units[2], |v| {
            v[3] = (v[3] & !3) | (limit >> 1);
            v[4] = (v[4] & 0x7f) | (limit << 7);
        });
        units.insert(
            2,
            capability(&[ten_bits, |s| {
                multilayer(s);
                no_trail(s)
            }]),
        );
        let mut reader = VvcAccessUnitSplitter::default();
        for (i, n) in units.into_iter().enumerate() {
            assert_eq!(reader.push(n, i).unwrap().is_some(), i == 15);
        }
        let mut at = None;
        let result = reader.finish_tracked(|&i| at = Some(i), Err, |_| {});
        assert_eq!(result.is_err(), limit == 3, "{:?}", result.err());
        if limit == 3 {
            assert_eq!(at, Some(16));
        }
    }
}

fn no_aps(s: &mut [u8]) {
    s[6] |= 8;
}

#[test]
fn dci_aps_checks_the_original_nal_even_without_any_reference() {
    let mut base = aps_free_idr(false);
    base.insert(0, capability(&[no_aps]));
    Readers::default().picture(&base, None);
    for (index, kind) in [
        (3, VvcNaluType::PrefixApsNut),
        (4, VvcNaluType::SuffixApsNut),
    ] {
        let aps =
            VvcNalUnit::try_new(VvcNaluHeader::new(kind), vtm()[3].payload().clone()).unwrap();
        let mut input = base.clone();
        input.insert(index, aps);
        let mut readers = Readers::default();
        readers.picture(&input, Some(index));
        // Recovery resets both the declaration and the APS observation.
        input.remove(0);
        readers.picture(&input, None);
        let mut late = Readers::default();
        late.picture(&input, None);
        late.picture(&base, Some(0));
    }
    // The inferred OLS has one layer and only TID 0. This prefix
    // belongs to the same PU, but its own TID excludes it from that OLS.
    let higher = VvcNaluHeader {
        nuh_temporal_id_plus1: VvcTemporalIdPlus1::TID1,
        ..vtm()[3].header()
    };
    let mut outside = base.clone();
    outside.insert(
        3,
        VvcNalUnit::try_new(higher, vtm()[3].payload().clone()).unwrap(),
    );
    physical(outside.clone()).unwrap();
    // The selected assembler still requires an already projected AU.
    assert!(matches!(
        VvcAccessUnit::try_new(None, outside.clone()),
        Err(VvcCodecError::InvalidPicture {
            reason: "temporal ID exceeds operating point"
        })
    ));
    let bound = VvcAccessUnit::try_new(None, base.clone()).unwrap();
    let plan = VvcIndependentSubBitstream::for_config(
        bound.config(),
        VvcOperatingPoint::try_new(0, 0).unwrap(),
        outside.iter().map(VvcNalUnit::header),
    )
    .unwrap();
    let kept = plan
        .extract_au(outside.into_iter().map(|n| (n, ())).collect())
        .unwrap();
    assert_eq!(kept.len(), base.len());
    VvcAccessUnit::try_new(None, kept.into_iter().map(|(n, _)| n).collect()).unwrap();
    // An APS that the decoder must discard contributes no evidence.
    let mut ignored = base.clone();
    ignored.insert(3, nal(VvcNaluType::PrefixApsNut, &[0xff, 0x20]));
    Readers::default().picture(&ignored, None);
    // Seeded, unreferenced slots are not in-band APS NAL units.
    let mut seeded = VvcAccessUnitAssembler::try_with_parameter_sets([&vtm()[3]]).unwrap();
    for (i, n) in base.into_iter().enumerate() {
        seeded.push(n, i).unwrap();
    }
    seeded.finish().unwrap().unwrap();
}

#[test]
fn dci_aps_uses_its_own_sublayer_and_stays_in_its_ols() {
    // The raw extractor sees no SPS or PPS binding. Its VPS still
    // proves which OLSs retain the APS. In the layered OLS only the
    // no-APS alternative can cover both VCL layers at once.
    for limit in [2u8, 3] {
        let mut units = first(
            include_bytes!("../../../../../../tests/vtm-spatial.vvc"),
            14,
        );
        units[2] = edited(&units[2], |v| {
            v[3] = (v[3] & !3) | (limit >> 1);
            v[4] = (v[4] & 0x7f) | (limit << 7);
        });
        let aps = units[5].clone();
        units.retain(|n| n.header().nal_unit_type != VvcNaluType::PrefixApsNut);
        units.insert(
            2,
            capability(&[ten_bits, |s| {
                multilayer(s);
                no_aps(s)
            }]),
        );
        let check = |test: &[VvcNalUnit]| external_au(&units[3], test).map(|_| ());
        check(&units).unwrap();
        for (layer, fail) in [(0, limit == 3), (1, true)] {
            let header = VvcNaluHeader {
                nuh_layer_id: VvcLayerId::try_from(layer).unwrap(),
                nuh_temporal_id_plus1: VvcTemporalIdPlus1::try_from(3).unwrap(),
                ..aps.header()
            };
            let mut input = units.clone();
            input.insert(
                6,
                VvcNalUnit::try_new(header, aps.payload().clone()).unwrap(),
            );
            let result = check(&input);
            assert_eq!(result.is_err(), fail, "{result:?}");
        }
    }
}

#[test]
fn dci_intra_only_depends_on_the_actual_slice_type() {
    let intra = |s: &mut [u8]| s[4] |= 0x10;
    let input = sample(|_| {});
    for (dci, fail) in [
        (capability(&[intra]), true),
        (capability(&[ten_bits, intra]), true),
        (capability(&[intra, |_| {}]), false),
    ] {
        let mut reader = VvcAccessUnitAssembler::default();
        reader.push(dci, 0).unwrap();
        for (i, n) in input[..7].iter().enumerate() {
            assert_eq!(reader.push(n.clone(), i + 1).unwrap().is_some(), i == 5);
        }
        let mut at = None;
        let verdict = reader.finish_tracked(|&tag| at = Some(tag), Err, |_| {});
        assert_eq!(verdict.is_err(), fail, "{:?}", verdict.err());
        if fail {
            assert_eq!(at, Some(6));
        }
    }
}

#[test]
fn dci_per_ols_full_pps_and_slice_evidence_survives_extraction() {
    let intra = |s: &mut [u8]| {
        multilayer(s);
        s[4] |= 0x10;
    };
    let rectangular = |s: &mut [u8]| {
        multilayer(s);
        s[7] |= 0x40;
    };
    for (count, dci, expected) in [
        (13, capability(&[ten_bits, rectangular]), Some(12)),
        (13, capability(&[rectangular, multilayer]), None),
        (18, capability(&[ten_bits, intra]), Some(15)),
        (18, capability(&[intra, multilayer]), None),
    ] {
        let mut input = first(GROUPED, count);
        input.insert(2, dci);
        let survey: VvcLayerSurvey = input.iter().map(VvcNalUnit::header).collect();
        let mut split = VvcAccessUnitSplitter::default();
        let mut groups = Vec::new();
        for (i, n) in input.into_iter().enumerate() {
            groups.extend(split.push(n, i).unwrap());
        }
        groups.extend(split.finish().unwrap());
        let VvcOlsSelection::Layered(plan) = survey.select_ols(&groups[0], None, None).unwrap()
        else {
            panic!("expected grouped OLS")
        };
        let mut reader = plan.assembler().unwrap();
        for group in groups {
            for (n, tag) in plan.extract_au(group).unwrap() {
                reader.push(n, tag).unwrap();
            }
        }
        let mut at = None;
        let result = reader.finish_tracked(|source| at = Some(*source.original()));
        assert_eq!(
            result.is_err(),
            expected.is_some(),
            "{count}: {:?}",
            result.err()
        );
        if expected.is_some() {
            assert_eq!(at, expected);
            // The failed candidate set and the second layer's PPS
            // must not survive a clean restart without a DCI.
            for (nal, source) in plan
                .extract_au(physical(first(GROUPED, 13)).unwrap())
                .unwrap()
            {
                assert!(reader.push(nal, source).unwrap().is_none());
            }
            assert_eq!(
                reader
                    .finish_access_unit()
                    .unwrap()
                    .unwrap()
                    .pictures()
                    .len(),
                2
            );
        }
    }
}

#[test]
fn dci_pps_evidence_is_checked_in_the_independently_selected_ols() {
    let mut units = first(GROUPED, 13);
    units.insert(
        2,
        capability(&[|s| {
            multilayer(s);
            s[7] |= 0x40;
        }]),
    );
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let source = physical(units).unwrap();
    let plan = survey
        .select(
            &source,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (n, tag) in plan.extract_au(source.into_units()).unwrap() {
        assert!(reader.push(n, tag).unwrap().is_none());
    }
    let mut at = None;
    let verdict = reader.finish_tracked(|source| at = Some(*source.original()), Err, |_| {});
    assert!(matches!(
        verdict,
        Err(VvcCodecError::InvalidPicture {
            reason: "no DCI profile covers all constraints of this OLS"
        })
    ));
    assert_eq!(at, Some(7));
}

#[test]
fn dci_alf_references_are_checked_even_when_the_aps_is_out_of_band() {
    let mut input = first(include_bytes!("../../../../../../tests/vtm-act-alf.vvc"), 6);
    let aps = input.remove(2);
    assert_eq!(aps.header().nal_unit_type, VvcNaluType::PrefixApsNut);
    for forbidden in [false, true] {
        let mut reader = VvcAccessUnitAssembler::try_with_parameter_sets([&aps]).unwrap();
        let ptl: fn(&mut [u8]) = if forbidden {
            |s| {
                s[2] = 0x42;
                no_aps(s);
            }
        } else {
            |s| s[2] = 0x42
        };
        let dci = capability(&[ptl]);
        let mut units = input.clone();
        units.insert(0, dci);
        // No APS in the PU, no CCALF, LMCS or scaling lists in the SPS.
        physical(units.clone()).unwrap();
        for (i, n) in units.into_iter().enumerate() {
            assert!(reader.push(n, i).unwrap().is_none());
        }
        let mut at = None;
        let result = reader.finish_tracked(|&tag| at = Some(tag), Err, |_| {});
        if forbidden {
            assert!(result.is_err());
            assert_eq!(at, Some(4));
        } else {
            let au = result.unwrap().unwrap();
            let sh = &au.slices()[0];
            assert!(!sh.sh_alf_aps_id_luma.is_empty() || sh.sh_alf_aps_id_chroma.is_some());
        }
    }
}

fn one_au(s: &mut [u8]) {
    s[4] |= 4;
}

#[test]
fn one_au_sps_uses_real_au_boundaries_and_ignores_unused_slots() {
    let limited = sample(|s| one_au(s));
    let payload = limited[0].payload().clone();
    let report = VvcSequenceHeader::inspect_bytes(payload.clone());
    assert_eq!(
        report.parsed.unwrap(),
        VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(payload)).unwrap()
    );
    let flag=report.tree.find_by_path(
        "rbsp.seq_parameter_set_prefix.profile_tier_level.general_constraints_info.gci_one_au_only_constraint_flag"
    ).unwrap();
    assert_eq!(flag.span.start, BitPos::new(4, 5));
    assert_eq!(
        report.tree.node_at_bit(flag.span.start),
        BitHit::Node(flag.id)
    );

    let mut readers = Readers::default();
    readers.picture(&limited[..5], None);
    readers.picture(&limited[5..7], Some(0));
    let unrestricted = sample(|_| {});
    let mut first = unrestricted[..5].to_vec();
    first.insert(1, edited(&limited[0], |s| s[0] |= 0x10));
    readers.picture(&first, None);
    readers.picture(&unrestricted[5..7], None);

    // A multi-tile picture with two VCL units is still one AU.
    let mut slices = two_slices();
    slices[0] = constrained(&slices[0], |s| one_au(s));
    Readers::default().picture(&slices, None);
}

#[test]
fn dci_one_au_checks_delayed_alternatives_against_a_whole_cvs() {
    let units = sample(|_| {});
    for late in [false, true] {
        for (dci, fail) in [
            (capability(&[one_au]), true),
            (capability(&[one_au, ten_bits]), true),
            (capability(&[one_au, |_| {}]), false),
        ] {
            let mut readers = Readers::default();
            let mut idr = units[..5].to_vec();
            if !late {
                idr.insert(0, dci.clone());
            }
            readers.picture(&idr, None);
            readers.picture(&units[5..7], (!late && fail).then_some(0));
            if late {
                let mut third = units[7..].to_vec();
                third.insert(0, dci);
                readers.picture(&third, fail.then_some(0));
            }
        }
    }

    let mut readers = Readers::default();
    readers.picture(&units[..5], None);
    readers.picture(&units[5..7], None);
    // The preceding CVS needs more than one AU and more than ten
    // bits. A late DCI must supply one candidate satisfying both.
    let low = vtm();
    let mut next = low[..7].to_vec();
    next.insert(1, capability(&[one_au, ten_bits]));
    readers.picture(&next, Some(1));

    // Conversely, a multi-AU ten-bit CVS and a single-AU twelve-bit
    // CVS can each use a different PTL in the same late DCI.
    readers.picture(&low[..7], None);
    readers.picture(&low[7..10], None);
    let mut twelve = units[..5].to_vec();
    twelve.insert(0, capability(&[one_au, ten_bits]));
    readers.picture(&twelve, None);
    readers.picture(&units[5..7], Some(0));
}

#[test]
fn one_au_is_per_ols_and_never_per_picture_or_layer() {
    // The second AU retains only the base-layer TID-2 TRAIL.
    // It counts for OLS 1 only if its reference-layer cutoff is 3.
    for limit in [0u8, 2, 3] {
        let mut units = first(
            include_bytes!("../../../../../../tests/vtm-spatial.vvc"),
            17,
        );
        multilayer_gci(&mut units, 15, |s| one_au(s));
        units[2] = edited(&units[2], |v| {
            v[3] = (v[3] & !3) | (limit >> 1);
            v[4] = (v[4] & 0x7f) | (limit << 7);
        });
        let mut splitter = VvcAccessUnitSplitter::default();
        for (i, n) in units.into_iter().enumerate() {
            assert_eq!(splitter.push(n, i).unwrap().is_some(), i == 14);
        }
        let mut at = None;
        let result = splitter.finish_tracked(|&i| at = Some(i), Err, |_| {});
        assert_eq!(result.is_err(), limit == 3, "{:?}", result.err());
        if limit == 3 {
            assert_eq!(at, Some(15));
        }
    }
}

#[test]
fn dci_one_au_selected_multilayer_path_counts_groups() {
    // Both layers belong to this OLS. Feed their original NALs with
    // physical tags to the selected assembler, including a new upper
    // CLVSS (POC 1) in the second AU. Its base PU is still a TRAIL.
    let mut units = first(GROUPED, 17);
    units[16] = edited(&units[11], |p| p[1] = 1);
    units.insert(
        2,
        capability(&[ten_bits, |s| {
            multilayer(s);
            one_au(s)
        }]),
    );
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let initial = physical(units[..14].to_vec()).unwrap();
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&initial, None, None).unwrap() else {
        panic!("expected grouped OLS");
    };
    let mut reader = VvcLayeredAccessUnitAssembler::try_new(plan).unwrap();
    for (index, nal) in units.into_iter().enumerate() {
        if let Some(au) = reader.push(nal, index).unwrap() {
            assert_eq!(index, 14);
            assert_eq!(au.pictures().len(), 2);
        }
    }
    let mut at = None;
    let err = reader.finish_tracked(|&tag| at = Some(tag));
    assert!(matches!(
        err,
        Err(VvcCodecError::InvalidPicture {
            reason: "no DCI profile covers all constraints of this OLS"
        })
    ));
    assert_eq!(at, Some(15));
}

#[test]
fn one_au_across_cvs_tracks_the_bound_sps_not_pps_or_cvs_numbers() {
    let limited = sample(|s| one_au(s));
    let plain = sample(|_| {});
    let mut other = limited[..5].to_vec();
    other[0] = edited(&other[0], |s| s[0] |= 0x10); // SPS ID 1
    other[1] = edited(&other[1], |p| p[1] |= 0x40); // same PPS -> SPS 1

    // A CVSS may replace the SPS. Reinstalling the old bytes after
    // a different binding is a fresh declaration, not proven reuse.
    let mut readers = Readers::default();
    for au in [&limited[..5], &plain[..5], &limited[..5], &other] {
        readers.picture(au, None);
    }
    // But returning to the *still available* SPS 0 reuses its PTL.
    readers.picture(&limited[1..5], Some(2));

    for from in [0, 1, 3] {
        for eos in [false, true] {
            let mut readers = Readers::default();
            let mut first = limited[..5].to_vec();
            if eos {
                first.push(nal(VvcNaluType::EosNut, &[]));
            }
            readers.picture(&first, None);
            // Equal retransmission, PPS renewal or no new sets.
            readers.picture(&limited[from..5], Some(3 - from));
            // A failed AU must not carry a consumed scope into a restart.
            readers.picture(&limited[..5], None);
        }
    }
    // The DCI rule is different: one candidate for each OLS in each CVS.
    let mut first = plain[..5].to_vec();
    first.insert(0, capability(&[one_au]));
    let mut readers = Readers::default();
    readers.picture(&first, None);
    readers.picture(&plain[3..5], None);
}

#[test]
fn one_au_across_cvs_counts_independent_ols_using_one_vps_ptl_separately() {
    // VTM 24, two independent OLSs with the same PTL. Insert the
    // same GCI in the VPS and both matching single-layer SPSs.
    let mut units = first(SEPARATE, 15);
    for i in [3, 9] {
        units[i] = constrained(&units[i], |s| one_au(s));
    }
    let sps = unescape_ebsp_to_rbsp(units[3].payload());
    let mut vps = unescape_ebsp_to_rbsp(units[2].payload()).into_owned();
    assert_eq!(vps[7], 0x80);
    vps.splice(7..8, sps[4..15].iter().copied());
    units[2] = VvcNalUnit::try_new(units[2].header(), rbsp_vec_to_ebsp_bytes(vps)).unwrap();
    check_independent_ptl(&units, "gci_one_au_only_constraint_flag");
}

pub(super) fn check_independent_ptl(units: &[VvcNalUnit], reason: &str) {
    let plan = VvcIndependentSubBitstream::try_new(
        &units[2],
        VvcOperatingPoint::try_new(1, 0).unwrap(),
        units.iter().map(VvcNalUnit::header),
    )
    .unwrap();
    let mut selected = plan.assembler().unwrap();
    for second in [false, true] {
        let source = physical(units.to_vec()).unwrap();
        for (n, tag) in plan.extract_au(source.into_units()).unwrap() {
            assert!(selected.push(n, tag).unwrap().is_none());
        }
        let mut at = None;
        let result = selected.finish_tracked(|source| at = Some(*source.original()), Err, |_| {});
        assert_eq!(result.is_err(), second, "{:?}", result.err());
        if second {
            assert!(
                matches!(result, Err(VvcCodecError::InvalidPicture {reason:got}) if got==reason)
            );
            assert_eq!(at, Some(13));
        }
    }
    let mut upper = vec![
        units[0].clone(),
        nal(VvcNaluType::OpiNut, &[0xd1, 0x40]),
        units[2].clone(),
    ];
    upper.extend_from_slice(&units[9..]);
    let mut lower = vec![units[0].clone(), nal(VvcNaluType::OpiNut, &[0xe5])];
    lower.extend_from_slice(&units[3..9]);
    let mut again = upper.clone();
    // A different POC proves the boundary from layer 0 to layer 3.
    again[7] = edited(&again[7], |v| v[1] |= 1);
    check_source_reason(&[(&upper, None), (&lower, None), (&again, Some(7))], reason);
}

#[test]
fn one_au_across_cvs_applies_before_selection_and_in_the_layered_assembler() {
    let mut units = first(GROUPED, 13);
    multilayer_gci(&mut units, 12, |s| one_au(s));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let initial = physical(units.clone()).unwrap();
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&initial, None, None).unwrap() else {
        panic!("expected grouped OLS");
    };
    for omit in [false, true] {
        let mut next = units.clone();
        if omit {
            next.remove(2);
        } else {
            let mut header = next[2].header();
            header.nuh_layer_id = VvcLayerId::try_from(1).unwrap();
            next[2] = VvcNalUnit::try_new(header, next[2].payload().clone()).unwrap();
        }
        let mut split = VvcAccessUnitSplitter::default();
        let mut grouped = VvcLayeredAccessUnitAssembler::try_new(plan.clone()).unwrap();
        for (i, n) in units.iter().chain(&next).enumerate() {
            assert_eq!(split.push(n.clone(), i).unwrap().is_some(), i == 13);
            assert_eq!(grouped.push(n.clone(), i).unwrap().is_some(), i == 13);
        }
        let mut at = None;
        let err = split.finish_tracked(|&i| at = Some(i), Err, |_| {});
        assert!(matches!(
            err,
            Err(VvcCodecError::InvalidPicture {
                reason: "gci_one_au_only_constraint_flag"
            })
        ));
        assert_eq!(at, Some(19 - usize::from(omit)));
        let mut at = None;
        let err = grouped.finish_tracked(|&i| at = Some(i));
        assert!(matches!(
            err,
            Err(VvcCodecError::InvalidPicture {
                reason: "gci_one_au_only_constraint_flag"
            })
        ));
        assert_eq!(at, Some(19 - usize::from(omit)));
    }
}

#[test]
fn one_au_across_cvs_defers_until_every_target_layer_is_present() {
    let mut all = first(GROUPED, 13);
    multilayer_gci(&mut all, 12, |s| one_au(s));
    let mut base = all[..8].to_vec();
    base[1] = nal(VvcNaluType::OpiNut, &[0xe5]);
    // OLS 0 is unrestricted. OLS 1 cannot prove two AUs until
    // its second layer actually occurs (C.6).
    check_source(&[(&base, None), (&base, None), (&all, Some(11))]);
}

fn check_source(sequence: &[(&[VvcNalUnit], Option<usize>)]) {
    check_source_reason(sequence, "gci_one_au_only_constraint_flag");
}

fn check_source_reason(sequence: &[(&[VvcNalUnit], Option<usize>)], reason: &str) {
    let mut reader = VvcAccessUnitSplitter::default();
    for &(au, expected) in sequence {
        for (i, n) in au.iter().enumerate() {
            assert!(reader.push(n.clone(), i).unwrap().is_none());
        }
        let mut at = None;
        let result = reader.finish_access_unit_tracked(|&i| at = Some(i), Err);
        if let Some(index) = expected {
            assert!(matches!(
                result,
                Err(VvcCodecError::InvalidPicture {reason:got}) if got == reason
            ));
            assert_eq!(at, Some(index));
        } else {
            assert!(result.unwrap().is_some());
        }
    }
}

#[test]
fn one_au_across_cvs_invalidates_only_the_redefined_vps_slot() {
    let plain = first(GROUPED, 13);
    let mut limited = plain.clone();
    multilayer_gci(&mut limited, 12, |s| one_au(s));
    let mut other = limited.clone();
    other[2] = edited(&other[2], |v| v[0] |= 0xf0); // VPS 15
    for i in [3, 8] {
        other[i] = edited(&other[i], |s| s[0] |= 0x0f);
    }

    // Redefining VPS 1 ends its old binding. Using VPS 15 does not.
    check_source(&[
        (&limited, None),
        (&plain, None),
        (&limited, None),
        (&other, None),
        (&limited, Some(6)),
    ]);
}

#[test]
fn one_au_across_cvs_can_witness_tid_zero_without_the_vps_maximum() {
    for limit in [0u8, 3] {
        let mut units = first(
            include_bytes!("../../../../../../tests/vtm-spatial.vvc"),
            14,
        );
        multilayer_gci(&mut units, 15, |s| one_au(s));
        units[2] = edited(&units[2], |v| {
            v[3] = (v[3] & !3) | (limit >> 1);
            v[4] = (v[4] & 0x7f) | (limit << 7);
        });
        let video = VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(
            units[2].payload().clone(),
        ))
        .unwrap();
        let map = assembler::TimingOls::explicit(&video);
        // Both layers present. A delayed GDR on layer 0 does not
        // establish its presence if only immediate refreshes survive.
        assert_eq!(map.layers_observed(1, 3, 2), limit > 0);
        assert!(map.layers_observed(1, 3, 3));
        assert!(!map.layers_observed(1, 1, 1));
        // This stream actually supplies only IDRs (TID 0). C.6
        // therefore has a valid tIdTarget below this PTL's maximum.
        let profile = video.output_layer_sets[1].vps_ols_ptl_idx;
        assert!(video.profiles[usize::from(profile)].vps_ptl_max_tid > 0);
        check_source(&[(&units, None), (&units, Some(6))]);
    }
}

#[test]
fn one_au_across_cvs_uses_the_sps_bound_before_lookahead_replaces_it() {
    let limited = sample(|s| one_au(s));
    let plain = sample(|_| {});
    // No AUD: the first VCL of AU 2 closes AU 1, after the splitter
    // has already read a replacement SPS that relaxes the limit.
    let mut reader = VvcAccessUnitSplitter::default();
    for (i, n) in limited[..5]
        .iter()
        .chain(&limited[..5])
        .chain(&plain[..3])
        .enumerate()
    {
        assert_eq!(reader.push(n.clone(), i).unwrap().is_some(), i == 8);
    }
    let mut at = None;
    let result = reader.push_tracked(plain[3].clone(), 13, |&i| at = Some(i), Err, |_| {});
    assert!(matches!(
        result,
        Err(VvcCodecError::InvalidPicture {
            reason: "gci_one_au_only_constraint_flag"
        })
    ));
    assert_eq!(at, Some(8));
}
