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
