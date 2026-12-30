//! Annex A.3. VTM 24 SPS mutations, with the original VCL and DPH.
use super::*;
use crate::access::tests::constraints::{check_slice, external_au, sample};
use VvcNaluType::*;
use dci::capability;
use still::signal;

fn reject(units: &[VvcNalUnit], index: usize, expected: &str) {
    assert_eq!(physical(units.to_vec()).err(), Some(index));
    let result = VvcAccessUnit::try_new(None, units.to_vec());
    assert!(
        matches!(result, Err(VvcCodecError::InvalidPicture { reason }) if reason == expected),
        "{:?}",
        result.err()
    );
}

const DEPTH: &str = "sps_bitdepth_minus8 exceeds profile limit";
const CHROMA: &str = "sps_chroma_format_idc exceeds profile limit";
const INTRA: &str = "Intra profile requires an IRAP or immediate GDR picture";
const SPS_LAYER: &str = "profile excludes ptl_multilayer_enabled_flag in referenced SPS";

#[test]
fn profile_depth_is_checked_on_use_and_does_not_hide_gci() {
    for profile in [1, 17, 33, 49, 65, 97] {
        let units = sample(|s| signal(s, profile));
        reject(&units[..5], 3, DEPTH);
        assert!(matches!(
            check_slice(&units, 3),
            VvcCodecError::InvalidPicture { reason: DEPTH }
        ));
    }
    for profile in [2, 10, 34, 35, 42, 43, 66, 98, 99, 127] {
        Readers::default().picture(&sample(|s| signal(s, profile))[..5], None);
    }
    let units = sample(|s| {
        signal(s, 1);
        s[4] |= 1;
        s[5] |= 0x40;
    });
    reject(
        &units[..5],
        3,
        "gci_sixteen_minus_max_bitdepth_constraint_idc",
    );
    let mut control = sample(|_| {})[..5].to_vec();
    control.insert(1, edited(&units[0], |s| s[0] |= 0x10));
    Readers::default().picture(&control, None);
}

#[test]
fn profile_chroma_and_palette_are_distinct_constraints() {
    let source = include_bytes!("../../../../../../tests/vtm-skip-422-wp.vvc");
    let mut units = first(source, 6);
    for profile in [1, 17, 2, 10, 65, 66] {
        units[0] = edited(&units[0], |s| signal(s, profile));
        reject(&units, 3, CHROMA);
    }
    for profile in [33, 49, 34, 35] {
        units[0] = edited(&units[0], |s| signal(s, profile));
        Readers::default().picture(&units, None);
    }
    let mut act = first(
        include_bytes!("../../../../../../tests/vtm-act-12bit.vvc"),
        5,
    );
    act[0] = edited(&act[0], |s| signal(s, 2));
    reject(&act, 3, CHROMA);
    act[0] = edited(&act[0], |s| signal(s, 35));
    Readers::default().picture(&act, None);

    // Transform skip already signals sps_min_qp_prime_ts, so toggling
    // palette does not insert or remove any subsequent syntax element.
    let mut units = two_slices();
    let report = VvcSequenceHeader::inspect_bytes(units[0].payload().clone());
    assert!(report.parsed.unwrap().sps_transform_skip_enabled_flag);
    let node = report
        .tree
        .find_by_path("rbsp.sps_palette_enabled_flag")
        .unwrap();
    let bit = node.span.start.to_wire_bits() as usize;
    units[0] = edited(&units[0], |s| s[bit / 8] |= 0x80 >> (bit % 8));
    for profile in [1, 2, 17] {
        units[0] = edited(&units[0], |s| signal(s, profile));
        reject(&units, 3, "profile excludes sps_palette_enabled_flag");
    }
    units[0] = edited(&units[0], |s| signal(s, 33));
    Readers::default().picture(&units, None);
}

#[test]
fn intra_profile_needs_an_irap_or_immediate_gdr_even_for_i_slices() {
    for profile in [10, 42, 43] {
        let units = sample(|s| signal(s, profile));
        let idr = VvcAccessUnit::try_new(None, units[..5].to_vec()).unwrap();
        let mut selected = VvcAccessUnitAssembler::with_config(idr.config().clone());
        assert!(matches!(
            selected.push(units[5].clone(), 5),
            Err(VvcCodecError::InvalidPicture { reason: INTRA })
        ));
        assert!(matches!(
            check_slice(&units, 5),
            VvcCodecError::InvalidPicture { reason: INTRA }
        ));
        let mut physical = VvcAccessUnitSplitter::default();
        for (i, nal) in units[..7].iter().enumerate() {
            assert_eq!(physical.push(nal.clone(), i).unwrap().is_some(), i == 5);
        }
        let mut at = None;
        assert!(
            physical
                .finish_tracked(|&i| at = Some(i), Err, |_| {})
                .is_err()
        );
        assert_eq!(at, Some(5));
    }
    let mut gdr = first(include_bytes!("../../../../../../tests/vtm-gdr-p.vvc"), 6);
    gdr[1] = edited(&gdr[1], |s| signal(s, 10));
    reject(&gdr, 5, INTRA);
    let mut delayed = two_slice_refresh(GdrNut);
    delayed[0] = edited(&delayed[0], |s| signal(s, 10));
    reject(&delayed, 3, INTRA);
    // Same PH, replacing ue(2) with ue(0) and realigning its tail.
    delayed[2] = nal(PhNut, &[0xa8, 0x0c, 0xc0]);
    let au = VvcAccessUnit::try_new(None, delayed.clone()).unwrap();
    assert_eq!(au.picture_header().ph_recovery_poc_cnt, Some(0));
    physical(delayed).unwrap();
}

#[test]
fn profile_dci_must_cover_the_actual_format_and_every_nal_in_one_candidate() {
    let main10 = |s: &mut [u8]| signal(s, 1);
    let intra = |s: &mut [u8]| signal(s, 10);
    let ordinary = |s: &mut [u8]| signal(s, 34);
    let source = sample(|_| {});
    let mut first = source[..5].to_vec();
    first.insert(0, capability(&[main10]));
    Readers::default().picture(&first, Some(4));
    for (dci, fail) in [
        (capability(&[intra, main10]), true),
        (capability(&[intra, ordinary]), false),
    ] {
        let mut readers = Readers::default();
        first[0] = dci;
        readers.picture(&first, None);
        readers.picture(&source[5..7], fail.then_some(0));
    }
}

#[test]
fn intra_profile_uses_vps_before_extraction_without_guessing_missing_recovery() {
    let mut units = first(
        include_bytes!("../../../../../../tests/vtm-spatial.vvc"),
        19,
    );
    units[2] = edited(&units[2], |v| signal(&mut v[11..], 10));
    assert!(matches!(
        external_au(&units[2], &units[17..18]),
        Err(VvcCodecError::InvalidPicture { reason: INTRA })
    ));
    let gdr = first(include_bytes!("../../../../../../tests/vtm-gdr-p.vvc"), 6);
    // The standalone extractor has only the PH prefix.
    external_au(&units[2], &gdr[5..]).unwrap();
}

#[test]
fn profile_multilayer_flag_is_checked_on_referenced_sps_not_on_the_candidate() {
    for id in [1, 33, 2, 34, 35, 10, 42, 43, 65, 66, 97, 98, 99] {
        let mut units = two_slices();
        units[0] = edited(&units[0], |s| {
            signal(s, id);
            s[4] |= 0x40;
        });
        reject(&units, 3, SPS_LAYER);
    }
    for profile in [1, 2] {
        let mut grouped = first(GROUPED, 13);
        // VPS PTL 1 applies to both layers; only the upper layer has
        // ptl_multilayer_enabled_flag set in its SPS. OLS 0 is unchanged.
        grouped[2] = edited(&grouped[2], |v| {
            assert_ne!(v[12] & 0x40, 0);
            signal(&mut v[8..], profile);
        });
        assert_eq!(physical(grouped.clone()).err(), Some(11));
        let mut lower_only = grouped[..8].to_vec();
        lower_only[1] = nal(OpiNut, &[0xe5]);
        physical(lower_only).unwrap();
        // Clearing only the upper SPS flag is sufficient. The corresponding
        // VPS flag may remain set for this multi-layer OLS (§7.4.4.1).
        grouped[8] = edited(&grouped[8], |s| s[4] &= !0x40);
        physical(grouped).unwrap();
    }

    let mut units = first(GROUPED, 13);
    units.insert(
        2,
        capability(&[|s| {
            signal(s, 1);
            s[4] |= 0x40;
        }]),
    );
    assert_eq!(physical(units.clone()).err(), Some(12));
    units[9] = edited(&units[9], |s| s[4] &= !0x40);
    physical(units).unwrap();
}

#[test]
fn referenced_sps_tools_follow_vps_scope_without_importing_a_borrowed_profile() {
    use crate::access::constraints::BoundConstraints;
    let mut graph = VvcVideoParameters::inspect_bytes(Bytes::from_static(video::HIGHEST))
        .parsed
        .unwrap();
    let dependent = graph.layer_id(1).unwrap();
    let check = |sps: &VvcNalUnit, graph: &VvcVideoParameters| {
        let seq = VvcSequenceHeader::inspect_bytes(sps.payload().clone())
            .parsed
            .unwrap();
        let rules = graph.layer_binding(dependent).unwrap().rules;
        assert!(!rules.independent());
        BoundConstraints::new(&seq, None)
            .for_picture(&rules, 0, false, false)
            .check_slice(TrailNut, true, true)
    };
    // An Intra PTL attached to the independent layer does not forbid
    // TRAIL in a dependent layer that borrows the same SPS.
    let ten = edited(&two_slices()[0], |s| signal(s, 10));
    check(&ten, &graph).unwrap();
    let twelve = sample(|_| {});
    // A borrowed SPS still has to satisfy the referencing OLS's format.
    assert!(matches!(
        check(&twelve[0], &graph),
        Err(VvcCodecError::InvalidPicture { reason: DEPTH })
    ));
    for p in &mut graph.profiles {
        p.profile_tier_level.general_profile_idc = 34;
    }
    check(&twelve[0], &graph).unwrap();
    let multi = edited(&ten, |s| {
        signal(s, 17);
        s[4] |= 0x40;
    });
    assert!(matches!(
        check(&multi, &graph),
        Err(VvcCodecError::InvalidPicture { reason: SPS_LAYER })
    ));
    // There is no explicit SPS multilayer flag when PTL is omitted.
    let mut seq = VvcSequenceHeader::inspect_bytes(multi.payload().clone())
        .parsed
        .unwrap();
    seq.prefix.profile_tier_level = None;
    let rules = graph.layer_binding(dependent).unwrap().rules;
    BoundConstraints::new(&seq, None)
        .for_picture(&rules, 0, false, false)
        .check_slice(TrailNut, true, true)
        .unwrap();
}

#[test]
fn profile_limits_and_gci_share_the_referenced_layers_temporal_boundaries() {
    use crate::access::constraints::BoundConstraints;
    let units = sample(|_| {});
    let seq = VvcSequenceHeader::inspect_bytes(units[0].payload().clone())
        .parsed
        .unwrap();
    let bound = BoundConstraints::new(&seq, None);
    let mut graph = VvcVideoParameters::inspect_bytes(Bytes::from_static(video::EXPLICIT))
        .parsed
        .unwrap();
    let layer = graph.layer_id(1).unwrap();
    assert_eq!(graph.output_layer_sets[2].sublayers[1], Some(2));
    // The first two sublayers also belong to a Main 10 OLS.
    // The other OLS allows 12 bits but excludes STSA via GCI.
    let restrictive = sample(|s| s[5] |= 2);
    let seq = VvcSequenceHeader::inspect_bytes(restrictive[0].payload().clone())
        .parsed
        .unwrap();
    graph.profiles[1].profile_tier_level = *seq.prefix.profile_tier_level.unwrap();
    let rules = graph.layer_binding(layer).unwrap().rules;
    assert!(rules.multilayer_limits.retained_bytes() > 0);
    let check = |tid, kind| {
        bound
            .for_picture(&rules, tid, false, false)
            .check_slice(kind, true, true)
    };
    assert!(matches!(
        check(1, TrailNut),
        Err(VvcCodecError::InvalidPicture { reason: DEPTH })
    ));
    check(2, TrailNut).unwrap();
    assert!(check(2, StsaNut).is_err());
}
