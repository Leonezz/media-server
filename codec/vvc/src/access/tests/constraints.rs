use super::*;
use wire_codec::ebsp::{rbsp_vec_to_ebsp_bytes, unescape_ebsp_to_rbsp};

mod level;

// VTM 24 Main 12, 4:2:0, 128-sample CTUs. The SPS already signals all
// six additional GCI flags. The original stream is IDR_N_LP, TRAIL, TRAIL.
pub(super) fn sample(change: impl FnOnce(&mut Vec<u8>)) -> Vec<VvcNalUnit> {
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

pub(super) fn check_slice(nals: &[VvcNalUnit], index: usize) -> VvcCodecError {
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
pub(super) fn constrained(source: &VvcNalUnit, change: impl FnOnce(&mut Vec<u8>)) -> VvcNalUnit {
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
    let sps = constrained(&two_slices()[0], |s| s[6] |= 0x40);
    let seq = VvcSequenceHeader::inspect_bytes(sps.payload().clone())
        .parsed
        .unwrap();
    let g = super::super::constraints::BoundConstraints::new(&seq, None);
    let vps = |bytes: &'static [u8]| {
        VvcVideoParameters::inspect_bytes(Bytes::from_static(bytes))
            .parsed
            .unwrap()
    };
    let graph = vps(video::HIGHEST);
    let dependent = graph
        .layer_binding(graph.layer_id(1).unwrap())
        .unwrap()
        .rules;
    assert!(!dependent.independent());
    g.for_picture(&dependent, 0, true, false)
        .check_slice(VvcNaluType::IdrNLp, true, true)
        .unwrap();
    let each = vps(video::EACH);
    let independent = each.layer_binding(each.layer_id(1).unwrap()).unwrap().rules;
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
        super::super::constraints::BoundConstraints::new(s, None)
            .single
            .check_slice(VvcNaluType::IdrNLp, true, true)
    };
    check(&seq).unwrap();
    seq.sps_ccalf_enabled_flag = Some(true);
    assert!(check(&seq).is_err());
    seq.sps_ccalf_enabled_flag = Some(false);
    seq.sps_lmcs_enabled_flag = true;
    assert!(check(&seq).is_err());
}

// First picture of the VTM cropped 4:2:0 stream. No tool depends on an APS.
pub(super) fn aps_free_idr(restrict: bool) -> Vec<VvcNalUnit> {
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

fn first_au(bytes: &'static [u8], count: usize) -> Vec<VvcNalUnit> {
    VvcAnnexB::decode_exact(Bytes::from_static(bytes))
        .unwrap()
        .units()[..count]
        .iter()
        .map(|n| n.nal.clone())
        .collect()
}

#[test]
fn physical_profile_uses_the_referenced_sps_before_layer_selection() {
    let mut units = first_au(include_bytes!("../../../tests/vtm-ols.vvc"), 15);
    physical(units.clone()).unwrap();
    // Layer 3 declares a different level in the SPS. Its single-layer
    // OLS uses the same PTL as layer 0, but not the same SPS identifier.
    let other = edited(&units[9], |s| s[3] = 64);
    let mut spare = units.clone();
    spare.insert(9, edited(&other, |s| s[0] |= 0x20));
    physical(spare).unwrap();
    units[9] = other;
    assert!(matches!(
        VvcConfig::try_new(Some(units[2].clone()), units[9].clone(), units[10].clone()),
        Err(VvcCodecError::InvalidPicture {
            reason: "VPS and SPS profile-tier-level differ"
        })
    ));
    assert_eq!(physical(units).err(), Some(13));
}

fn spatial() -> Vec<VvcNalUnit> {
    first_au(include_bytes!("../../../tests/vtm-spatial.vvc"), 14)
}

// Rewrite only PTL 1's level and the associated multi-layer OLS's
// DPB rows and dimensions in VTM 24's spatial ILRP vector.
pub(super) fn spatial_vps(
    n: &VvcNalUnit,
    level: u8,
    size: (u64, u64),
    capacities: &[u64],
) -> VvcNalUnit {
    assert!(matches!(capacities.len(), 1 | 5));
    use wire_codec::{BitRead, BitWrite, MsbBitWriter, RbspBitReader};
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
    for dimension in [size.0, size.1] {
        assert_eq!(source.read_ue().unwrap(), 96);
        w.write_ue(dimension).unwrap();
    }
    while source.more_rbsp_data() {
        w.write_bit(source.read_bit().unwrap());
    }
    w.write_rbsp_trailing_bits();
    VvcNalUnit::try_new(n.header(), w.into_ebsp_bytes()).unwrap()
}

#[test]
fn physical_profile_checks_the_bound_dpb_limits_even_for_an_unselected_layer() {
    // VTM 24 spatial ILRP. The base is 64x64, the enhancement 96x96,
    // and both use ten-bit 4:2:0. Change one physical VPS bit per case.
    let reference = spatial();
    let wire = VvcVideoParameters::inspect_bytes(reference[2].payload().clone());
    for (field, bit, vcl, layer) in [
        ("vps_ols_dpb_pic_width", 171, 12, 1),
        ("vps_ols_dpb_pic_height", 184, 12, 1),
        ("vps_ols_dpb_chroma_format", 191, 6, 0),
        ("vps_ols_dpb_bitdepth_minus8", 194, 6, 0),
    ] {
        let node = wire
            .tree
            .find_by_path(&format!("rbsp.ols_dpb[0].{field}"))
            .unwrap();
        assert_eq!(
            wire.tree.node_at_bit(BitPos::new(bit / 8, (bit % 8) as u8)),
            BitHit::Node(node.id)
        );
        let mut units = reference.clone();
        units[2] = edited(&units[2], |v| v[bit as usize / 8] ^= 0x80 >> (bit % 8));
        let sps = if layer == 0 { 3 } else { 8 };
        let cfg = VvcConfig::try_from_active_parameter_sets_in_layer(
            [&units[2], &units[sps], &units[sps + 1]],
            VvcLayerId::try_from(layer).unwrap(),
        );
        assert!(
            matches!(
                cfg,
                Err(VvcCodecError::InvalidPicture {
                    reason: "SPS exceeds multi-layer OLS DPB limits"
                })
            ),
            "{field} {cfg:?}"
        );
        assert_eq!(physical(units).err(), Some(vcl), "{field}");
    }
}

#[test]
fn physical_profile_uses_the_vps_temporal_limit_with_the_selected_sps() {
    let mut units = spatial();
    // Four to five sublayers minus one consumes a former PTL reserved bit.
    units[8] = edited(&units[8], |s| s[1] |= 0x20);
    VvcSequenceHeader::inspect_bytes(units[8].payload().clone())
        .parsed
        .unwrap();
    let cfg = VvcConfig::try_from_active_parameter_sets_in_layer(
        [&units[2], &units[8], &units[9]],
        VvcLayerId::try_from(1).unwrap(),
    );
    assert!(matches!(
        cfg,
        Err(VvcCodecError::InvalidPicture {
            reason: "VPS/SPS temporal limit mismatch"
        })
    ));
    assert_eq!(physical(units).err(), Some(12));
}

#[test]
fn physical_profile_ignores_reserved_alignment_values_without_changing_the_wire() {
    let mut units = spatial();
    units[3] = edited(&units[3], |p| p[5] |= 1);
    let vps = VvcVideoParameters::inspect_bytes(units[2].payload().clone())
        .parsed
        .unwrap();
    let VvcSyntax::Sps(sps) = units[3].syntax() else {
        panic!()
    };
    assert_ne!(sps.profile_tier_level.as_deref(), vps.profile_for_ols(0));
    VvcConfig::try_new(Some(units[2].clone()), units[3].clone(), units[4].clone()).unwrap();
    physical(units).unwrap();
}

#[test]
fn physical_profile_compares_gci_extension_length_and_known_flags_but_not_reserved_values() {
    // Same number of additional bits in both layers of syntax. Only
    // the seventh bit of the GCI extension is reserved in V4.
    let template = sample(|s| {
        s[14] |= 0x40;
        s.insert(15, 0);
    });
    let data = unescape_ebsp_to_rbsp(template[0].payload());
    let mut rbsp = vec![0x10, 0, 0, 2, 0x33];
    rbsp.extend_from_slice(&data[4..16]);
    rbsp.extend([0, 0x40]);
    let vps = VvcNalUnit::try_new(
        VvcNaluHeader::new(VvcNaluType::VpsNut),
        rbsp_vec_to_ebsp_bytes(rbsp),
    )
    .unwrap();
    let video = VvcVideoParameters::inspect_bytes(vps.payload().clone())
        .parsed
        .unwrap();
    let original = vtm();
    let linked = linked_sps(&original[1], false);
    for (last, extra, reject) in [
        (0xc0, Some(0x80), false),
        (0xe0, Some(0x80), true),
        (0x80, None, true),
    ] {
        let mut bytes = unescape_ebsp_to_rbsp(linked.payload()).into_owned();
        let mut gci = data[4..14].to_vec();
        gci.push(last);
        gci.extend(extra);
        bytes.splice(4..5, gci);
        let sps = VvcNalUnit::try_new(linked.header(), rbsp_vec_to_ebsp_bytes(bytes)).unwrap();
        let VvcSyntax::Sps(s) = sps.syntax() else {
            panic!()
        };
        assert_ne!(s.profile_tier_level.as_deref(), video.profile_for_ols(0));
        let mut au = original[..7].to_vec();
        au[1] = sps.clone();
        au.insert(1, vps.clone());
        assert_eq!(physical(au).err(), reject.then_some(6));
        assert_eq!(
            VvcConfig::try_new(Some(vps.clone()), sps, original[2].clone()).is_err(),
            reject
        );
    }
}

// Replace only the second VPS PTL's empty GCI. Both VTM 24 streams
// keep the base SPS PTL and OLS 0 unchanged (Main 10).
pub(super) fn multilayer_gci(
    units: &mut [VvcNalUnit],
    at: usize,
    change: impl FnOnce(&mut Vec<u8>),
) {
    let template = sample(|s| {
        s[4] |= 0x40; // preserve ptl_multilayer_enabled_flag
        change(s);
    });
    let gci = unescape_ebsp_to_rbsp(template[0].payload());
    let mut rbsp = unescape_ebsp_to_rbsp(units[2].payload()).into_owned();
    assert_eq!(rbsp[at], 0xc0);
    rbsp.splice(at..at + 1, gci[4..15].iter().copied());
    units[2] = VvcNalUnit::try_new(units[2].header(), rbsp_vec_to_ebsp_bytes(rbsp)).unwrap();
}

#[test]
fn gci_multilayer_intersects_the_base_ols_and_the_reference_layer_restrictions() {
    let mut good = spatial();
    multilayer_gci(&mut good, 15, |_| {});
    physical(good).unwrap();
    for (byte, mask, reason) in [
        (4, 8, "gci_all_layers_independent_constraint_flag"),
        (4, 2, "gci_sixteen_minus_max_bitdepth_constraint_idc"),
        (6, 0x40, "VCL NAL type excluded by general constraints"),
        (12, 8, "gci_no_sao_constraint_flag"),
        (12, 4, "gci_no_alf_constraint_flag"),
    ] {
        let mut units = spatial();
        multilayer_gci(&mut units, 15, |s| s[byte] |= mask);
        // The OLS 1 PTL also governs the lower reference layer, even
        // when only OLS 0 will subsequently be extracted for playback.
        assert_eq!(physical(units.clone()).err(), Some(6), "{reason}");
        assert!(
            matches!(
                check_slice(&units[2..7], 4), VvcCodecError::InvalidPicture {reason:r} if r == reason
            ),
            "{reason}"
        );
    }
    let mut grouped = first_au(include_bytes!("../../../tests/vtm-grouped.vvc"), 13);
    multilayer_gci(&mut grouped, 12, |s| s[4] |= 8);
    physical(grouped).unwrap();
}

#[test]
fn gci_multilayer_only_checks_full_pps_facts_after_activation() {
    let mut units = spatial();
    multilayer_gci(&mut units, 15, |s| s[7] |= 0x40);
    physical(units.clone()).unwrap();
    assert!(matches!(
        check_slice(&units[2..7], 4),
        VvcCodecError::InvalidPicture {
            reason: "gci_no_rectangular_slice_constraint_flag"
        }
    ));
}

#[test]
fn gci_multilayer_rap_preserves_the_first_group_and_the_physical_flag() {
    let mut units = first_au(include_bytes!("../../../tests/vtm-spatial.vvc"), 19);
    multilayer_gci(&mut units, 15, |s| s[14] |= 0x20);
    let body = units[2].payload().clone();
    let report = VvcVideoParameters::inspect_bytes(body.clone());
    assert_eq!(
        report.parsed.unwrap(),
        VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(body.clone())).unwrap()
    );
    assert_coverage(&report.tree, body.len());
    let flag = report.tree.find_by_path(
        "rbsp.profile_tier_level[1].general_constraints_info.gci_all_rap_pictures_constraint_flag"
    ).unwrap();
    assert_eq!(flag.span.start, BitPos::new(29, 2));
    assert_eq!(
        report.tree.node_at_bit(flag.span.start),
        BitHit::Node(flag.id)
    );
    let mut reader = VvcAccessUnitSplitter::default();
    for (i, n) in units.into_iter().enumerate() {
        assert_eq!(reader.push(n, i).unwrap().is_some(), i == 14);
    }
    let mut at = None;
    assert!(
        reader
            .finish_tracked(|&i| at = Some(i), Err, |_| {})
            .is_err()
    );
    assert_eq!(at, Some(15));
}

#[test]
fn gci_multilayer_temporal_filter_applies_before_independent_selection() {
    // VTM 24 spatial ILRP, then only the lower TID 2 TRAIL PU. The
    // enhancement PU is intentionally absent so it cannot require the
    // excluded reference. OLS 0 keeps this TRAIL at either threshold.
    for (limit, prohibited) in [(3, true), (2, false), (0, false)] {
        let mut units = first_au(include_bytes!("../../../tests/vtm-spatial.vvc"), 17);
        multilayer_gci(&mut units, 15, |s| s[5] |= 4); // no TRAIL in OLS 1
        units[2] = edited(&units[2], |v| {
            // vps_max_tid_il_ref_pics_plus1[1][0] occupies VPS bits 30..33.
            v[3] = (v[3] & !3) | (limit >> 1);
            v[4] = (v[4] & 0x7f) | (limit << 7);
        });
        let video = VvcVideoParameters::inspect_bytes(units[2].payload().clone())
            .parsed
            .unwrap();
        assert_eq!(video.output_layer_sets[1].sublayers[0], Some(limit));
        let config = VvcConfig::try_from_active_parameter_sets(&units[2..6]).unwrap();
        let slice = &units[15];
        let ctx = VvcSliceContext {
            config: &config,
            kind: slice.header().nal_unit_type,
            temporal_id: slice.header().temporal_id(),
            picture_header: None,
        };
        let mut bytes = ByteReader::from_bytes(slice.payload().clone());
        let direct = VvcSliceHeader::decode_wire_with(&mut bytes, ctx);
        let (traced, remaining) = VvcSliceHeader::inspect_prefix_with(slice.payload().clone(), ctx);
        assert_eq!(direct.is_err(), prohibited);
        assert_eq!(
            direct.map_err(|e| e.to_string()),
            traced.parsed.map_err(|e| e.to_string())
        );
        assert_eq!(remaining.len(), bytes.remaining());
        let mut reader = VvcAccessUnitSplitter::default();
        for (i, n) in units.into_iter().enumerate() {
            assert_eq!(reader.push(n, i).unwrap().is_some(), i == 14);
        }
        let mut at = None;
        let result = reader.finish_tracked(|&i| at = Some(i), Err, |_| {});
        assert_eq!(result.is_err(), prohibited);
        if prohibited {
            assert_eq!(at, Some(15));
        } else {
            assert_eq!(result.unwrap().unwrap().units()[1].1, 15);
        }
    }
}

#[test]
fn gci_multilayer_applies_each_temporal_cutoff_and_the_refresh_exception() {
    use super::super::{
        constraints::BoundConstraints,
        layers::{LayerRules, immediate_refresh},
    };
    use VvcNaluType::*;
    let seq = |nals: Vec<VvcNalUnit>| {
        VvcSequenceHeader::inspect_bytes(nals[0].payload().clone())
            .parsed
            .unwrap()
    };
    let bound = BoundConstraints::new(&seq(two_slices()), None);
    for limit in [2, 0] {
        let mut data = video::EXPLICIT.to_vec();
        if limit == 0 {
            data[5] &= !0x08;
        } // vps_max_tid_il_ref_pics_plus1[2][1]
        let mut graph =
            VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(data.into())).unwrap();
        let reference = graph.layer_id(1).unwrap();
        assert_eq!(graph.output_layer_sets[2].sublayers[1], Some(limit));
        let baseline = graph.layer_binding(reference).unwrap().rules;
        assert_eq!(baseline.multilayer_limits.retained_bytes(), 0);
        let gci = |trail, rap| {
            seq(sample(|s| {
                s[5] |= trail;
                s[6] |= rap;
            }))
            .prefix
            .profile_tier_level
            .unwrap()
            .constraints
        };
        graph.profiles[0].profile_tier_level.constraints = gci(4, 0x40); // TRAIL, IDR
        graph.profiles[1].profile_tier_level.constraints = gci(2, 0x20); // STSA, CRA
        // OLS 2 applies through the reference cutoff. OLS 3 also
        // retains TID 2. Both profiles apply to an immediate refresh.
        let rules = graph.layer_binding(reference).unwrap().rules;
        assert!(rules.multilayer_limits.retained_bytes() > 0);
        let check = |rules: &LayerRules, tid, kind| {
            bound
                .for_picture(rules, tid, immediate_refresh(kind, false, None), false)
                .check_slice(kind, true, true)
        };
        for tid in 0..=3 {
            assert_eq!(check(&rules, tid, TrailNut).is_err(), tid < limit);
            if tid > 0 {
                assert_eq!(check(&rules, tid, StsaNut).is_err(), tid <= 2);
            }
        }
        assert!(check(&rules, 0, IdrNLp).is_err());
        assert!(check(&rules, 0, CraNut).is_err());
        graph.profiles[0].profile_tier_level.general_profile_idc = 127;
        let known = graph.layer_binding(reference).unwrap().rules;
        assert!(check(&known, 0, IdrNLp).is_ok());
        assert!(check(&known, 0, CraNut).is_err());
    }
}

pub(super) fn external_au(
    vps: &VvcNalUnit,
    units: &[VvcNalUnit],
) -> VvcCodecResult<Vec<VvcNalUnit>> {
    // Supply only the external AU boundary, active VPS and a base-sublayer
    // census. No SPS or PPS is supplied or implied for any picture.
    let headers = std::iter::once(VvcNaluHeader::new(VvcNaluType::IdrNLp))
        .chain(units.iter().map(VvcNalUnit::header));
    let plan =
        VvcIndependentSubBitstream::try_new(vps, VvcOperatingPoint::try_new(0, 0)?, headers)?;
    Ok(plan
        .extract_au(units.iter().map(|n| (n.clone(), ())).collect())?
        .into_iter()
        .map(|(n, _)| n)
        .collect())
}

#[test]
fn gci_external_checks_vcl_types_before_filtering_without_assuming_an_sps() {
    let original = first_au(include_bytes!("../../../tests/vtm-spatial.vvc"), 19);
    // The upper STSA_NUT at TID 2 is neither on the requested layer nor
    // retained by Htid 0. OLS 1 does include it at its own maximum Htid.
    assert_eq!(original[17].header().nal_unit_type, VvcNaluType::StsaNut);
    for (byte, mask, prohibited) in [
        (5, 2, true),
        (5, 4, false),
        (14, 0x20, true),
        (4, 8, true),
        (12, 8, false),
        (4, 0x10, false),
    ] {
        let mut nals = original.clone();
        multilayer_gci(&mut nals, 15, |s| s[byte] |= mask);
        let result = external_au(&nals[2], &nals[17..18]);
        if prohibited {
            assert!(
                matches!(result, Err(VvcCodecError::InvalidPicture { .. })),
                "{byte} {mask:x}"
            );
        } else {
            // In particular, SAO enablement and sh_slice_type are unknown.
            assert!(result.unwrap().is_empty());
        }
    }
    // No IDR is unconditional even when C.6 step 4 removes all ordinary
    // sublayers. A reserved profile contributes no header restrictions.
    let mut units = spatial();
    multilayer_gci(&mut units, 15, |s| s[6] |= 0x40);
    let restricted = edited(&units[2], |v| {
        v[3] &= 0xfc;
        v[4] &= 0x7f;
    });
    assert!(external_au(&restricted, &units[6..7]).is_err());
    let future = edited(&restricted, |v| v[13] = 0xfe);
    assert_eq!(external_au(&future, &units[6..7]).unwrap(), units[6..7]);
}

#[test]
fn gci_external_checks_only_demonstrable_picture_constraints() {
    use VvcNaluType::*;
    let split = two_slices();
    let mut mixed = split[2..].to_vec();
    mixed[0] = nal(PhNut, &[0x18]);
    mixed[2] = nal(TrailNut, &[0x40]);
    let gdr = first_au(include_bytes!("../../../tests/vtm-gdr-p.vvc"), 6)
        .pop()
        .unwrap();
    assert_eq!(gdr.header().nal_unit_type, GdrNut);
    assert_eq!(gdr.picture_header().unwrap().ph_gdr_pic_flag, Some(true));
    let mut uncertain = spatial();
    multilayer_gci(&mut uncertain, 15, |s| s[6] |= 0x10);
    let restricted = edited(&uncertain[2], |v| {
        v[3] &= 0xfc;
        v[4] &= 0x7f;
    });
    // At zero sublayers, we don't know whether OLS 1 retains this GDR.
    assert!(external_au(&restricted, std::slice::from_ref(&gdr)).is_ok());
    for (byte, mask, input, reason) in [
        (
            6,
            1,
            &split[2..],
            Some("gci_pic_header_in_slice_header_constraint_flag"),
        ),
        (
            7,
            0x80,
            &split[2..],
            Some("gci_one_slice_per_pic_constraint_flag"),
        ),
        (
            5,
            8,
            &mixed,
            Some("gci_no_mixed_nalu_types_in_pic_constraint_flag"),
        ),
        (
            14,
            0x20,
            &mixed,
            Some("gci_all_rap_pictures_constraint_flag"),
        ),
        // The PH prefix identifies the GDR, not its recovery_poc_cnt.
        (14, 0x20, std::slice::from_ref(&gdr), None),
        (
            6,
            0x10,
            std::slice::from_ref(&gdr),
            Some("gci_no_gdr_constraint_flag"),
        ),
        (7, 0x40, &split[2..], None), // no evidence of a rectangular grid
    ] {
        let mut units = spatial();
        multilayer_gci(&mut units, 15, |s| s[byte] |= mask);
        let got = external_au(&units[2], input);
        if let Some(expected) = reason {
            assert!(
                matches!(got, Err(VvcCodecError::InvalidPicture { reason }) if expected == reason),
                "{expected} {got:?}"
            );
        } else {
            assert_eq!(got.unwrap(), input);
        }
    }
}

#[test]
fn gci_external_does_not_reuse_the_previous_pictures_inferred_sps() {
    let previous = sample(|s| s[5] |= 4); // no TRAIL
    let cfg = VvcConfig::try_from_active_parameter_sets(&previous[..3]).unwrap();
    let current = sample(|_| {});
    let plan = VvcIndependentSubBitstream::for_config(
        &cfg,
        VvcOperatingPoint::try_new(0, 0).unwrap(),
        current.iter().map(VvcNalUnit::header),
    )
    .unwrap();
    // A new CVS with a replacement SPS can start on this same layer.
    // External extraction has no access to the newly bound SPS.
    assert!(
        plan.extract_au(current[..5].iter().map(|n| (n.clone(), ())).collect())
            .is_ok()
    );
    assert_eq!(current[5].header().nal_unit_type, VvcNaluType::TrailNut);
    assert_eq!(
        plan.extract_au(vec![(current[5].clone(), 5)]).unwrap()[0].0,
        current[5]
    );
}

// Replace sps_bitdepth_minus8 = ue(2) with the equally long ue(1).
// VTM 24 spatial has this field at physical bits [87,90) in both SPSs.
fn nine_bit_sps(n: &VvcNalUnit) -> VvcNalUnit {
    let report = VvcSequenceHeader::inspect_bytes(n.payload().clone());
    let field = report
        .tree
        .nodes
        .iter()
        .find(|f| f.name() == "sps_bitdepth_minus8")
        .unwrap();
    assert_eq!(field.span.effective_bits, 3);
    let last = field.span.start.to_wire_bits() as usize + 2;
    let value = edited(n, |s| s[last / 8] ^= 0x80 >> (last % 8));
    let seq = VvcSequenceHeader::inspect_bytes(value.payload().clone())
        .parsed
        .unwrap();
    assert_eq!(seq.prefix.sample_format.unwrap().sps_bitdepth_minus8, 1);
    value
}

#[test]
fn dependent_formats_before_ols_projection() {
    let mut units = spatial();
    let mut other = units.clone();
    other[8] = nine_bit_sps(&other[8]);
    // The OLS DPB permits both values. OLS 0 would entirely remove
    // the enhancement PU. The original VCLs still bind both SPSs.
    assert_eq!(physical(other.clone()).err(), Some(12));
    other[3] = nine_bit_sps(&other[3]);
    physical(other).unwrap();
    // No mismatch on a spare SPS in a dependent layer.
    let spare = edited(&nine_bit_sps(&units[8]), |s| s[0] = 0x21);
    units.insert(9, spare);
    physical(units).unwrap();
    // Shared OLS membership alone is not a dependency.
    let mut grouped = first_au(include_bytes!("../../../tests/vtm-grouped.vvc"), 13);
    grouped[8] = nine_bit_sps(&grouped[8]);
    physical(grouped).unwrap();
}

#[test]
fn dependent_formats_include_chroma_even_if_dpb_permits_422() {
    let mut units = spatial();
    // Increase the DPB limit to 4:4:4 and signal 4:2:2 on the upper
    // layer. Remove the two 4:2:0-only collocation flags, the first
    // two bits of the final three bytes before packing this SPS.
    units[2] = edited(&units[2], |v| v[23] |= 2);
    physical(units.clone()).unwrap();
    let mut s = unescape_ebsp_to_rbsp(units[8].payload()).into_owned();
    s[1] ^= 0x18;
    let start = s.len() - 3;
    let [a, b, c] = s[start..] else {
        unreachable!()
    };
    s[start..].copy_from_slice(&[(a << 2) | (b >> 6), (b << 2) | (c >> 6), c << 2]);
    s.pop(); // the original stop bit moved to the preceding byte
    units[8] = VvcNalUnit::try_new(units[8].header(), rbsp_vec_to_ebsp_bytes(s)).unwrap();
    let upper = VvcSequenceHeader::inspect_bytes(units[8].payload().clone())
        .parsed
        .unwrap();
    assert_eq!(
        upper.prefix.sps_chroma_format_idc,
        crate::VvcChromaFormat::Yuv422
    );
    assert_eq!(physical(units).err(), Some(12));
}

#[test]
fn dependent_formats_external_sets_are_checked_on_first_use() {
    let input = spatial();
    let survey: VvcLayerSurvey = input.iter().map(VvcNalUnit::header).collect();
    let first = physical(input).unwrap();
    let point = VvcOperatingPoint::try_new(1, 0).unwrap();
    let selection = survey.select_ols(&first, Some(point), None).unwrap();
    let (parameters, picture): (Vec<_>, Vec<_>) = selection
        .extract_au(first)
        .unwrap()
        .into_iter()
        .partition(|(n, _)| selection.includes_parameter(n.header()));
    let VvcOlsSelection::Layered(plan) = selection else {
        panic!()
    };
    for mismatch in [false, true] {
        let mut sets: Vec<_> = parameters.iter().map(|(n, _)| n.clone()).collect();
        let upper = sets
            .iter_mut()
            .find(|n| {
                n.header().nal_unit_type == VvcNaluType::SpsNut
                    && n.header().nuh_layer_id.get() == 1
            })
            .unwrap();
        if mismatch {
            *upper = nine_bit_sps(upper);
        }
        let mut reader =
            VvcLayeredAccessUnitAssembler::try_with_parameter_sets(plan.clone(), &sets).unwrap();
        for (n, src) in &picture {
            assert!(reader.push(n.clone(), *src.original()).unwrap().is_none());
        }
        let mut at = None;
        let result = reader.finish_tracked(|&i| at = Some(i));
        assert_eq!(result.is_err(), mismatch, "{:?}", result.err());
        if mismatch {
            assert_eq!(at, Some(12));
        }
    }
}

#[test]
fn dependent_formats_end_of_sequence_and_sparse_access_units() {
    use VvcNaluType::EosNut;
    let units = first_au(include_bytes!("../../../tests/vtm-spatial.vvc"), 19);
    let mut reader = VvcAccessUnitSplitter::default();
    let mut check = |input: &[VvcNalUnit], fail: Option<usize>| {
        for (i, n) in input.iter().enumerate() {
            assert!(reader.push(n.clone(), i).unwrap().is_none());
        }
        let mut at = None;
        let result = reader.finish_access_unit_tracked(|&i| at = Some(i), Err);
        assert_eq!(result.is_err(), fail.is_some(), "{:?}", result.err());
        if fail.is_some() {
            assert_eq!(at, fail);
        }
    };
    // EOS after the base PU cannot hide a mismatch in this same AU.
    let mut bad = units[..14].to_vec();
    bad[8] = nine_bit_sps(&bad[8]);
    bad.insert(8, nal(EosNut, &[]));
    check(&bad, Some(13));
    // Re-enter, skip the lower PU, then change both layers at a new CVS.
    check(&units[..14], None);
    check(
        &[units[14].clone(), units[17].clone(), units[18].clone()],
        None,
    );
    let mut next = units[..14].to_vec();
    for i in [3, 8] {
        next[i] = nine_bit_sps(&next[i]);
    }
    check(&next, None);
}
