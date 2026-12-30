use super::*;
use wire_codec::ebsp::{rbsp_vec_to_ebsp_bytes, unescape_ebsp_to_rbsp};

// VTM 24 Main 12, 4:2:0, 128-sample CTUs. The SPS already signals all
// six additional GCI flags. The original stream is IDR_N_LP, TRAIL, TRAIL.
fn sample(change: impl FnOnce(&mut Vec<u8>)) -> Vec<VvcNalUnit> {
    let stream = include_bytes!("../../../tests/vtm-420-12bit-p.vvc");
    let mut nals: Vec<_> = VvcAnnexB::decode_exact(&stream[..])
        .unwrap()
        .units()
        .iter()
        .map(|u| u.nal.clone())
        .collect();
    let mut rbsp = unescape_ebsp_to_rbsp(nals[0].payload()).into_owned();
    change(&mut rbsp);
    nals[0] = VvcNalUnit::try_new(nals[0].header(), rbsp_vec_to_ebsp_bytes(rbsp)).unwrap();
    nals
}

fn check_slice(nals: &[VvcNalUnit], index: usize) -> VvcCodecError {
    let config = VvcConfig::try_from_active_parameter_sets(&nals[..3]).unwrap();
    let ctx = VvcSliceContext {
        config: &config,
        kind: nals[index].header().nal_unit_type,
        temporal_id: 0,
        picture_header: None,
    };
    let body = nals[index].payload().clone();
    let mut reader = ByteReader::from_bytes(body.clone());
    let error = VvcSliceHeader::decode_wire_with(&mut reader, ctx).unwrap_err();
    let (report, remaining) = VvcSliceHeader::inspect_prefix_with(body, ctx);
    assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
    assert_eq!(remaining.len(), reader.remaining());
    assert!(!report.tree.diagnostics.is_empty());
    error
}

#[test]
fn gci_applies_on_activation_not_on_receipt_of_a_spare_sps() {
    // Maximum CTU size 128 vs 32 (only the high bit changes).
    let good = sample(|s| s[7] |= 0x04);
    let bad = sample(|s| s[7] |= 0x0c);
    let mut control = good[..5].to_vec();
    control.insert(1, edited(&bad[0], |s| s[0] |= 0x10));
    VvcAccessUnit::try_new(None, control.clone()).unwrap();
    physical(control).unwrap();
    // In isolation the GCI is valid syntax. Only actual use contradicts it.
    let body = bad[0].payload().clone();
    let report = VvcSequenceHeader::inspect_bytes(body.clone());
    assert_eq!(
        report.parsed.unwrap(),
        VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(body.clone())).unwrap()
    );
    assert_coverage(&report.tree, body.len());
    assert_eq!(physical(bad[..5].to_vec()).err(), Some(3));
    let error = check_slice(&bad, 3);
    assert_eq!(
        error.to_string(),
        VvcAccessUnit::try_new(None, bad[..5].to_vec())
            .unwrap_err()
            .to_string()
    );
}

#[test]
fn gci_all_rap_and_nal_exclusions_use_the_real_picture_and_slice() {
    for (byte, mask) in [(14, 0x20), (5, 4)] {
        let nals = sample(|s| s[byte] |= mask);
        let idr = VvcAccessUnit::try_new(None, nals[..5].to_vec()).unwrap();
        let mut state = VvcAccessUnitAssembler::with_config(idr.config().clone());
        assert!(state.push(nals[5].clone(), 5).is_err());
        check_slice(&nals, 5);
        let mut splitter = VvcAccessUnitSplitter::default();
        for (i, n) in nals[..7].iter().enumerate() {
            let ready = splitter.push(n.clone(), i).unwrap();
            assert_eq!(ready.is_some(), i == 5);
        }
        let mut error_at = None;
        assert!(
            splitter
                .finish_tracked(|&tag| error_at = Some(tag), Err, |_| {})
                .is_err()
        );
        assert_eq!(error_at, Some(5));
    }
    let excluded = sample(|s| s[6] |= 0x40);
    assert_eq!(physical(excluded[..5].to_vec()).err(), Some(3));
}

#[test]
fn gci_intra_only_and_rectangular_slice_checks_need_the_bound_headers() {
    let nals = sample(|s| s[4] |= 0x10);
    VvcAccessUnit::try_new(None, nals[..5].to_vec()).unwrap();
    assert!(matches!(
        check_slice(&nals, 5),
        VvcCodecError::InvalidField {
            field: "sh_slice_type",
            ..
        }
    ));
    let nals = sample(|s| s[7] |= 0x40);
    check_slice(&nals, 3);
}

#[test]
fn gci_limits_include_the_endpoint_and_do_not_hide_behind_reserved_bits() {
    // Bound depth to 12 and chroma to 4:2:0. The seventh bit of the
    // extended GCI is reserved, and the following alignment stays zero.
    let boundary = |s: &mut Vec<u8>| {
        s[4] |= 1;
        s[5] |= 0x20;
        s[14] |= 0x40; // gci_num_additional_bits = 7
        s.insert(15, 0x80);
    };
    let control = sample(boundary);
    let au = VvcAccessUnit::try_new(None, control[..5].to_vec()).unwrap();
    let ptl = au
        .config()
        .sequence()
        .prefix
        .profile_tier_level
        .as_ref()
        .unwrap();
    assert_eq!(ptl.constraints.as_ref().unwrap().gci_reserved_bit, [true]);
    for (byte, mask, reason) in [
        (5, 0x40, "gci_sixteen_minus_max_bitdepth_constraint_idc"),
        (5, 0x10, "gci_three_minus_max_chroma_format_constraint_idc"),
        (7, 0x01, "gci_no_mtt_constraint_flag"),
    ] {
        let nals = sample(|s| {
            boundary(s);
            s[byte] |= mask;
        });
        assert_eq!(physical(nals[..5].to_vec()).err(), Some(3));
        assert!(
            matches!(check_slice(&nals, 3), VvcCodecError::InvalidPicture {reason: r} if r == reason)
        );
    }
    // The PTL remains inspectable. Reserved profile codes do not turn
    // these bits into a constraint on a known output layer set.
    let future = sample(|s| {
        s[2] = 0xfe;
        s[7] |= 0x0c;
    });
    let seq = VvcSequenceHeader::inspect_bytes(future[0].payload().clone())
        .parsed
        .unwrap();
    let ptl = seq.prefix.profile_tier_level.unwrap();
    assert_eq!(ptl.general_profile_idc, 127);
    assert!(ptl.constraints.is_some() && ptl.known_constraints().is_none());
}

#[test]
fn gci_rap_scope_keeps_wire_coordinates_and_recovers_after_a_failed_group() {
    let bad = sample(|s| s[14] |= 0x20);
    let report = VvcSequenceHeader::inspect_bytes(bad[0].payload().clone());
    let flag = report.tree.find_by_path(
        "rbsp.seq_parameter_set_prefix.profile_tier_level.general_constraints_info.gci_all_rap_pictures_constraint_flag"
    ).unwrap();
    // Original byte 24 minus start code and NAL header, including four EPBs.
    assert_eq!(flag.span.start, BitPos::new(18, 2));
    assert_eq!(
        report.tree.node_at_bit(flag.span.start),
        BitHit::Node(flag.id)
    );
    let mut splitter = VvcAccessUnitSplitter::default();
    for (i, n) in bad[..7].iter().enumerate() {
        splitter.push(n.clone(), i).unwrap();
    }
    assert!(splitter.finish().is_err());
    let good = sample(|s| {
        s[13] = 0;
        s[14] = 0;
    }); // no additional GCI flags
    for (i, n) in good.iter().enumerate() {
        splitter.push(n.clone(), i).unwrap();
    }
    assert!(splitter.finish().unwrap().is_some());
}

// Insert the same GCI layout into the original Main 10 two-slice stream.
// Both PTLs start immediately after the fixed 16-bit SPS preamble.
fn constrained(source: &VvcNalUnit, change: impl FnOnce(&mut Vec<u8>)) -> VvcNalUnit {
    let template = sample(change);
    let gci = unescape_ebsp_to_rbsp(template[0].payload());
    let mut rbsp = unescape_ebsp_to_rbsp(source.payload()).into_owned();
    assert_eq!(rbsp[4], 0x80);
    rbsp.splice(4..5, gci[4..15].iter().copied());
    VvcNalUnit::try_new(source.header(), rbsp_vec_to_ebsp_bytes(rbsp)).unwrap()
}

#[test]
fn gci_checks_the_bound_grid_and_distinguishes_a_standalone_ph() {
    for (byte, mask, physical_at) in [
        (6, 0x02, None),    // one_tile_per_pic needs the bound tile grid
        (6, 0x01, Some(3)), // PH must be in the single slice
        (7, 0x80, Some(4)), // one_slice_per_pic
        (6, 0x10, Some(3)), // no_gdr excludes SPS enablement even on IDR
    ] {
        let mut units = two_slices();
        units[0] = constrained(&units[0], |s| s[byte] |= mask);
        assert_eq!(physical(units.clone()).err(), physical_at);
        assert!(VvcAccessUnit::try_new(None, units).is_err());
    }
}

#[test]
fn sps_gci_does_not_follow_a_borrowed_sps_or_an_excluded_sublayer() {
    let nals = sample(|s| s[6] |= 0x40);
    let seq = VvcSequenceHeader::inspect_bytes(nals[0].payload().clone())
        .parsed
        .unwrap();
    let g = super::super::constraints::Constraints::new(&seq, None);
    let vps = |bytes: &'static [u8]| {
        VvcVideoParameters::inspect_bytes(Bytes::from_static(bytes))
            .parsed
            .unwrap()
    };
    let graph = vps(video::HIGHEST);
    let dependent = graph.layer_rules(graph.layer_id(1).unwrap()).unwrap();
    assert!(!dependent.independent());
    g.for_picture(&dependent, 0, true, false)
        .check_slice(VvcNaluType::IdrNLp, true, true)
        .unwrap();
    let each = vps(video::EACH);
    let independent = each.layer_rules(each.layer_id(1).unwrap()).unwrap();
    assert!(independent.sps_in_scope(1, false));
    assert!(!independent.sps_in_scope(2, false));
    assert!(independent.sps_in_scope(2, true));
    assert!(
        g.for_picture(&independent, 0, true, false)
            .check_slice(VvcNaluType::IdrNLp, true, true)
            .is_err()
    );
}

#[test]
fn gci_no_aps_permits_fixed_luma_alf_and_no_unrelated_tool_is_inferred() {
    let nals = sample(|s| s[6] |= 0x08);
    let mut seq = VvcSequenceHeader::inspect_bytes(nals[0].payload().clone())
        .parsed
        .unwrap();
    // The signalled tools here concern presence, not whether a coded CU uses them.
    seq.sps_alf_enabled_flag = true;
    seq.sps_ccalf_enabled_flag = Some(false);
    seq.sps_lmcs_enabled_flag = false;
    seq.sps_explicit_scaling_list_enabled_flag = false;
    let check = |s: &VvcSequenceHeader| {
        super::super::constraints::Constraints::new(s, None).check_slice(
            VvcNaluType::IdrNLp,
            true,
            true,
        )
    };
    check(&seq).unwrap();
    seq.sps_ccalf_enabled_flag = Some(true);
    assert!(check(&seq).is_err());
    seq.sps_ccalf_enabled_flag = Some(false);
    seq.sps_lmcs_enabled_flag = true;
    assert!(check(&seq).is_err());
}

// First picture of the VTM cropped 4:2:0 stream. No tool depends on an APS.
fn aps_free_idr(restrict: bool) -> Vec<VvcNalUnit> {
    let bytes = include_bytes!("../../../tests/vtm-trace-dbf-420-crop.vvc");
    let mut units: Vec<_> = VvcAnnexB::decode_exact(&bytes[..]).unwrap().units()[..4]
        .iter()
        .map(|n| n.nal.clone())
        .collect();
    if restrict {
        units[0] = constrained(&units[0], |s| s[6] |= 8);
    }
    units
}

#[test]
fn gci_checks_unreferenced_prefix_and_suffix_aps_at_the_original_nal() {
    for (index, kind) in [
        (2, VvcNaluType::PrefixApsNut),
        (3, VvcNaluType::SuffixApsNut),
    ] {
        let aps =
            VvcNalUnit::try_new(VvcNaluHeader::new(kind), vtm()[3].payload().clone()).unwrap();
        let mut good = aps_free_idr(false);
        good.insert(index, aps.clone());
        physical(good.clone()).unwrap();
        VvcAccessUnit::try_new(None, good).unwrap();
        let mut units = aps_free_idr(true);
        physical(units.clone()).unwrap();
        VvcAccessUnit::try_new(None, units.clone()).unwrap();
        units.insert(index, aps);
        assert_eq!(physical(units.clone()).err(), Some(index));
        let mut reader = VvcAccessUnitAssembler::default();
        for (i, n) in units.into_iter().enumerate() {
            assert!(reader.push(n, i).unwrap().is_none());
        }
        let mut at = None;
        let error = reader
            .finish_tracked(|&i| at = Some(i), Err, |_| {})
            .unwrap_err();
        assert!(matches!(
            error,
            VvcCodecError::InvalidPicture {
                reason: "gci_no_aps_constraint_flag"
            }
        ));
        assert_eq!(at, Some(index));
    }
}

#[test]
fn gci_aps_presence_uses_its_own_layer_and_tid_not_the_carrier_picture() {
    // Two single-layer OLSs, both limited to TID 0. Only layer 3 prohibits
    // APS. This AU carries a layer-0 IDR with its own LMCS and ALF APSs.
    let template = sample(|s| s[6] |= 8);
    let gci = unescape_ebsp_to_rbsp(template[0].payload());
    let mut vps = vec![0x10, 0x44, 0, 0xe0, 0x30, 2, 0x33, 0x80, 0, 2, 0x33];
    vps.extend_from_slice(&gci[4..15]);
    vps.extend([0, 0x40]);
    let vps = VvcNalUnit::try_new(
        VvcNaluHeader::new(VvcNaluType::VpsNut),
        rbsp_vec_to_ebsp_bytes(vps),
    )
    .unwrap();
    let mut units = vtm()[..7].to_vec();
    units[1] = linked_sps(&units[1], false);
    units.insert(1, vps);
    physical(units.clone()).unwrap();
    let plan = VvcIndependentSubBitstream::try_new(
        &units[1],
        VvcOperatingPoint::try_new(0, 0).unwrap(),
        units.iter().map(VvcNalUnit::header),
    )
    .unwrap();
    // A separate LMCS ID for the absent layer. C.6 step 4 never gives
    // APSs the immediate-refresh exception of their carrier's IDR.
    let second = edited(&units[4], |p| p[0] |= 1);
    for (tid, error) in [
        (VvcTemporalIdPlus1::TID1, None),
        (VvcTemporalIdPlus1::TID0, Some(4)),
    ] {
        let h = VvcNaluHeader {
            nuh_layer_id: VvcLayerId::try_from(3).unwrap(),
            nuh_temporal_id_plus1: tid,
            ..second.header()
        };
        let mut test = units.clone();
        test.insert(4, VvcNalUnit::try_new(h, second.payload().clone()).unwrap());
        assert_eq!(physical(test.clone()).err(), error);
        let result = plan.extract_au(test.into_iter().map(|n| (n, ())).collect());
        assert_eq!(result.is_err(), error.is_some());
        if let Err(e) = result {
            assert!(matches!(
                e,
                VvcCodecError::InvalidPicture {
                    reason: "gci_no_aps_constraint_flag"
                }
            ));
        }
    }
}

#[test]
fn gci_aps_excludes_discarded_units_and_does_not_rescan_parameter_snapshots() {
    let units = aps_free_idr(true);
    let mut ignored = units.clone();
    ignored.insert(2, nal(VvcNaluType::PrefixApsNut, &[0xff, 0x20]));
    ignored.insert(4, nal(VvcNaluType::SuffixApsNut, &[0xe0, 0x20]));
    physical(ignored.clone()).unwrap();
    VvcAccessUnit::try_new(None, ignored).unwrap();

    let aps = vtm()[3].clone();
    let mut seeded = VvcAccessUnitAssembler::try_with_parameter_sets([&aps]).unwrap();
    for (i, n) in units.iter().enumerate() {
        seeded.push(n.clone(), i).unwrap();
    }
    seeded.finish().unwrap().unwrap();
    let mut prior = aps_free_idr(false);
    prior.insert(2, aps);
    // An in-band alternate SPS with a different ID is not in use.
    prior.insert(1, edited(&units[0], |s| s[0] |= 0x10));
    // A stand-alone C.6 plan has no SPS binding for the next AU. An SPS
    // change need not change the identity of the inferred VPS.
    let bound = VvcAccessUnit::try_new(None, units.clone()).unwrap();
    let plan = VvcIndependentSubBitstream::for_config(
        bound.config(),
        VvcOperatingPoint::try_new(0, 0).unwrap(),
        prior.iter().map(VvcNalUnit::header),
    )
    .unwrap();
    plan.extract_au(prior.iter().cloned().map(|n| (n, ())).collect())
        .unwrap();
    // A new IDR binds a new SPS with the same ID. Both directions matter
    // since a lookahead may already have installed the next SPS.
    let sequence = prior.iter().chain(&units).chain(&prior);
    let mut single = VvcAccessUnitAssembler::default();
    let mut source = VvcAccessUnitSplitter::default();
    let mut pictures = (0, 0);
    for (i, n) in sequence.cloned().enumerate() {
        pictures.0 += usize::from(single.push(n.clone(), i).unwrap().is_some());
        pictures.1 += usize::from(source.push(n, i).unwrap().is_some());
    }
    assert_eq!(pictures, (2, 2));
    single.finish().unwrap().unwrap();
    source.finish().unwrap().unwrap();
}

#[test]
fn gci_aps_for_a_reference_layer_obeys_each_ols_temporal_limit() {
    let mut graph = VvcVideoParameters::inspect_bytes(Bytes::from_static(video::EXPLICIT))
        .parsed
        .unwrap();
    let baseline = assembler::TimingOls::explicit(&graph).retained_bytes();
    let template = sample(|s| s[6] |= 8);
    let ptl = VvcSequenceHeader::inspect_bytes(template[0].payload().clone())
        .parsed
        .unwrap()
        .prefix
        .profile_tier_level
        .unwrap();
    // VPS layer index 1 is a reference in OLS 2 at TIDs 0 and 1. OLS 3 also
    // retains its TID 2 and uses the other profile.
    let reference = graph.layer_id(1).unwrap();
    assert!(!graph.output_layer_sets[2].vps_ols_output_layer_flag[1]);
    let check = |video: &VvcVideoParameters, highest: u8| {
        let map = assembler::TimingOls::explicit(video);
        assert_eq!(
            map.retained_bytes() - baseline,
            7 * size_of::<u64>() + 2 * size_of::<usize>()
        );
        for tid in 0..=3 {
            let header = VvcNaluHeader {
                nuh_layer_id: reference,
                nuh_temporal_id_plus1: VvcTemporalIdPlus1::try_from(tid + 1).unwrap(),
                ..VvcNaluHeader::new(VvcNaluType::PrefixApsNut)
            };
            assert_eq!(
                map.check_aps_presence(header, None).is_err(),
                tid <= highest
            );
        }
    };
    graph.profiles[0].profile_tier_level.constraints = ptl.constraints.clone();
    check(&graph, 1);
    graph.profiles[1].profile_tier_level.constraints = ptl.constraints;
    check(&graph, 2);
    for p in &mut graph.profiles {
        p.profile_tier_level.general_profile_idc = 0;
    }
    assert_eq!(
        assembler::TimingOls::explicit(&graph).retained_bytes(),
        baseline
    );
}
