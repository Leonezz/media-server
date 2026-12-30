//! Annex A.4, Tables A.2–3. Keep the VCL, APS and suffixes from VTM 24.
use super::*;

mod vps;
#[path = "../../../../tests/support/wpp.rs"]
mod wpp;

fn reject(nals: &[VvcNalUnit], first: usize, reason: &str) {
    assert_eq!(physical(nals.to_vec()).err(), Some(first));
    assert!(matches!(
        VvcAccessUnit::try_new(None, nals.to_vec()),
        Err(VvcCodecError::InvalidPicture { reason: found }) if found == reason
    ));
}

#[test]
fn level_uses_the_referenced_sps_shape_and_preserves_wire_and_invalid_spares() {
    let mut nals = first_au(
        include_bytes!("../../../../tests/vtm-large-intra-ibc.vvc"),
        5,
    );
    let bad = edited(&nals[0], |s| s[3] = 16);
    let bytes = bad.payload().clone();
    let report = VvcSequenceHeader::inspect_bytes(bytes.clone());
    let general = report
        .tree
        .find_by_path("rbsp.seq_parameter_set_prefix.profile_tier_level.general_level_idc")
        .unwrap();
    assert_eq!(general.span.start, BitPos::new(3, 0));
    assert_eq!(
        report.tree.node_at_bit(general.span.start),
        BitHit::Node(general.id)
    );
    assert_eq!(
        report.parsed.unwrap(),
        VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(bytes.clone())).unwrap()
    );
    assert_coverage(&report.tree, bytes.len());

    // 512 × 384 fits 2.1. It exceeds level 1 by area alone.
    nals[0] = edited(&nals[0], |s| s[3] = 35);
    let mut with_spare = nals.clone();
    with_spare.insert(1, edited(&bad, |s| s[0] |= 0x10));
    physical(with_spare.clone()).unwrap();
    VvcAccessUnit::try_new(None, with_spare).unwrap();
    nals[0] = bad;
    reject(&nals, 3, "PicSizeMaxInSamplesY exceeds MaxLumaPs");
    // §A.2. The upper neighbour of 17 is level 2, which still
    // cannot fit 512 × 384. The received code remains unmodified.
    nals[0] = edited(&nals[0], |s| s[3] = 17);
    let report = VvcSequenceHeader::inspect_bytes(nals[0].payload().clone());
    assert_eq!(
        report
            .parsed
            .unwrap()
            .prefix
            .profile_tier_level
            .unwrap()
            .general_level_idc,
        17
    );
    reject(&nals, 3, "PicSizeMaxInSamplesY exceeds MaxLumaPs");
    // 33 lies between levels 2 and 2.1 and has no exact threshold.
    // 0 has no lower neighbour. Above 6.3 there is no finite upper
    // bound, and the decoder ignores tier 0 for 15.5 (§A.4.1).
    for level in [0, 33, 106, 254, 255] {
        nals[0] = edited(&nals[0], |s| s[3] = level);
        physical(nals.clone()).unwrap();
        VvcAccessUnit::try_new(None, nals.clone()).unwrap();
    }
}

#[test]
fn level_dpb_uses_declared_capacity_including_the_current_picture() {
    let mut nals = first_au(
        include_bytes!("../../../../tests/vtm-wpp-tb32-bdpcm-b.vvc"),
        5,
    );
    nals[0] = edited(&nals[0], |s| s[3] = 16);
    // 264 × 136: Eq. (1595) permits eight. ue(7) and ue(8) each
    // occupy seven bits at [98,105) relative to the SPS payload.
    let read = |n: &VvcNalUnit| {
        let report = VvcSequenceHeader::inspect_bytes(n.payload().clone());
        let node = report
            .tree
            .nodes
            .iter()
            .find(|f| f.name() == "dpb_max_dec_pic_buffering_minus1")
            .unwrap();
        assert_eq!(node.span.start, BitPos::new(12, 2));
        assert_eq!(node.span.effective_bits, 7);
        report
            .parsed
            .unwrap()
            .dpb_for_tid(0)
            .unwrap()
            .dpb_max_dec_pic_buffering_minus1
    };
    assert_eq!(read(&nals[0]), 7);
    VvcAccessUnit::try_new(None, nals.clone()).unwrap();
    nals[0] = edited(&nals[0], |s| s[13] |= 0x80);
    assert_eq!(read(&nals[0]), 8);
    reject(&nals, 3, "DPB capacity exceeds MaxDpbSize");
    // §A.4.2 excludes still picture profiles from Eq. (1595).
    nals[0] = edited(&nals[0], |s| s[2] = 65 << 1);
    VvcAccessUnit::try_new(None, nals).unwrap();
}

#[test]
fn level_distinguishes_tier_from_area_and_profile_constraints() {
    let mut nals = first_au(include_bytes!("../../../../tests/vtm-rpr-sao.vvc"), 5);
    // 128 × 288 reaches the exact level 1 bound.
    nals[0] = edited(&nals[0], |s| s[3] = 16);
    VvcAccessUnit::try_new(None, nals.clone()).unwrap();
    nals[0] = edited(&nals[0], |s| s[2] |= 1);
    reject(&nals, 3, "High tier below level 4");
    assert!(matches!(
        check_slice(&nals, 3),
        VvcCodecError::InvalidPicture {
            reason: "High tier below level 4"
        }
    ));
    nals[0] = edited(&nals[0], |s| s[3] = 64);
    VvcAccessUnit::try_new(None, nals).unwrap();
}

#[test]
fn level_tiles_need_the_bound_pps() {
    let mut units = first_au(
        include_bytes!("../../../../tests/vtm-subpic-dbf-closed.vvc"),
        6,
    );
    VvcAccessUnit::try_new(None, units.clone()).unwrap();
    units[0] = edited(&units[0], |s| s[3] = 16);
    // No full PPS grid in the physical prefix. VTM 24 rejects the
    // second column when the first IDR activates this PPS.
    physical(units.clone()).unwrap();
    assert!(matches!(
        VvcAccessUnit::try_new(None, units),
        Err(VvcCodecError::InvalidPicture {
            reason: "NumTileColumns exceeds MaxTileCols"
        })
    ));
}

#[test]
fn level_vvenc_wpp_requires_more_than_level_two() {
    let input = include_bytes!("../../../../tests/vvenc-wpp.vvc");
    reject(
        &first_au(input, 5),
        4,
        "PicSizeMaxInSamplesY exceeds MaxLumaPs",
    );
    let mut reader = VvcAccessUnitAssembler::default();
    let mut pictures = 0;
    let mut check = |au: VvcAccessUnit| {
        let config = au.config();
        let seq = config.sequence();
        assert_eq!(
            (
                seq.prefix.sps_pic_width_max_in_luma_samples,
                seq.prefix.sps_pic_height_max_in_luma_samples
            ),
            (512, 256)
        );
        assert_eq!(
            seq.prefix
                .profile_tier_level
                .as_ref()
                .unwrap()
                .general_level_idc,
            48
        );
        assert_eq!(config.sps().payload()[3], 48);
        let hrd = seq.timing_hrd.as_ref().unwrap();
        assert_eq!(
            (hrd.general.num_units_in_tick, hrd.general.time_scale),
            (1, 24)
        );
        assert!(
            !hrd.general.general_nal_hrd_params_present_flag
                && !hrd.general.general_vcl_hrd_params_present_flag
        );
        assert_eq!(
            seq.dpb_for_tid(5).unwrap().dpb_max_dec_pic_buffering_minus1,
            6
        );
        pictures += 1;
    };
    for unit in VvcAnnexB::decode_exact(Bytes::from(wpp::compliant_wpp()))
        .unwrap()
        .units()
    {
        if let Some(au) = reader.push(unit.nal.clone(), ()).unwrap() {
            check(au);
        }
    }
    check(reader.finish().unwrap().unwrap());
    assert_eq!(pictures, 3);
}

#[test]
fn level_uses_external_htid_but_not_a_bare_vcl_or_opi_as_the_sps_level_index() {
    let mut units = first_au(
        include_bytes!("../../../../tests/vtm-tile-symmetric-refine-b.vvc"),
        5,
    );
    // Five lower sublayer flags. Declare level 2 only for TID 1;
    // TID 0 inherits it. General level 4 permits the 2×2 grid.
    let mut rbsp = unescape_ebsp_to_rbsp(units[0].payload()).into_owned();
    assert_eq!(&rbsp[3..7], &[64, 0x80, 0, 0]);
    rbsp[5] = 0x10;
    rbsp.insert(6, 32);
    units[0] = VvcNalUnit::try_new(units[0].header(), rbsp_vec_to_ebsp_bytes(rbsp)).unwrap();

    let mut opi = units.clone();
    opi.insert(0, nal(VvcNaluType::OpiNut, &[0x4a]));
    let au = VvcAccessUnit::try_new(None, opi).unwrap();
    assert_eq!(au.operating_point().highest_tid(), 0);
    let sps = &au.config().sequence().prefix;
    let ptl = sps.profile_tier_level.as_ref().unwrap();
    assert_eq!(ptl.sublayer_level_idc, [None, Some(32), None, None, None]);
    assert_eq!(ptl.level_for_sublayer(0), 32);

    for tid in [0, 1, 2] {
        let mut reader = VvcAccessUnitAssembler::default()
            .with_operating_point(VvcOperatingPoint::try_new(0, tid).unwrap());
        for (i, n) in units.iter().enumerate() {
            assert!(reader.push(n.clone(), i).unwrap().is_none());
        }
        let mut at = None;
        let result = reader.finish_tracked(|&i| at = Some(i), Err, |_| {});
        if tid < 2 {
            assert!(matches!(
                result,
                Err(VvcCodecError::InvalidPicture {
                    reason: "NumTileColumns exceeds MaxTileCols"
                })
            ));
            assert_eq!(at, Some(3));
            // A rejected operating point must not leak its profile or PPS.
            for (i, n) in first_au(
                include_bytes!("../../../../tests/vtm-tile-symmetric-refine-b.vvc"),
                5,
            )
            .into_iter()
            .enumerate()
            {
                assert!(reader.push(n, i).unwrap().is_none());
            }
            assert!(reader.finish().unwrap().is_some());
        } else {
            assert!(result.unwrap().is_some());
            assert!(at.is_none());
        }
    }
}

#[test]
fn level_axis_and_declared_dpb_thresholds_use_integer_arithmetic() {
    use crate::access::{constraints::BoundConstraints, layers::LayerRules};
    let units = first_au(
        include_bytes!("../../../../tests/vtm-wpp-tb32-bdpcm-b.vvc"),
        5,
    );
    let mut seq = VvcSequenceHeader::inspect_bytes(units[0].payload().clone())
        .parsed
        .unwrap();
    seq.prefix
        .profile_tier_level
        .as_mut()
        .unwrap()
        .general_level_idc = 16;
    let rules = LayerRules::single(units[0].header().nuh_layer_id);
    let check = |s: &VvcSequenceHeader| {
        BoundConstraints::new(s, None)
            .for_picture(&rules, 0, true, false)
            .check_slice(VvcNaluType::IdrNLp, false, true)
    };
    for (w, h) in [(544, 64), (64, 544)] {
        seq.prefix.sps_pic_width_max_in_luma_samples = w;
        seq.prefix.sps_pic_height_max_in_luma_samples = h;
        assert!(matches!(
            check(&seq),
            Err(VvcCodecError::InvalidPicture {
                reason: "maximum picture dimension exceeds level limit"
            })
        ));
    }
    seq.prefix.sps_pic_width_max_in_luma_samples = 192;
    for (h, limit) in [(96, 16), (104, 12), (128, 12), (136, 8)] {
        seq.prefix.sps_pic_height_max_in_luma_samples = h;
        seq.dpb_parameters[0].dpb_max_dec_pic_buffering_minus1 = limit - 1;
        check(&seq).unwrap();
        if limit < 16 {
            seq.dpb_parameters[0].dpb_max_dec_pic_buffering_minus1 = limit;
            assert!(matches!(
                check(&seq),
                Err(VvcCodecError::InvalidPicture {
                    reason: "DPB capacity exceeds MaxDpbSize"
                })
            ));
        }
    }
}

#[test]
fn level_column_width_includes_the_partial_last_ctu() {
    use crate::access::{constraints::BoundConstraints, layers::LayerRules};
    let units = first_au(
        include_bytes!("../../../../tests/vtm-large-intra-ibc.vvc"),
        5,
    );
    let au = VvcAccessUnit::try_new(None, units).unwrap();
    let mut seq = au.config().sequence().clone();
    seq.prefix
        .profile_tier_level
        .as_mut()
        .unwrap()
        .general_level_idc = 64;
    seq.prefix.sps_pic_width_max_in_luma_samples = 2056;
    let mut picture = au.config().picture().clone();
    assert!(picture.grid.is_none());
    let rules = LayerRules::single(au.config().layer_id());
    // A single 2056-sample column fits 2111 samples before CTU
    // rounding, but the 17th 128-wide CTU crosses the limit.
    let check = |p: &VvcPictureParameters| {
        BoundConstraints::new(&seq, Some(p))
            .for_picture(&rules, 0, true, false)
            .check_slice(VvcNaluType::IdrNLp, false, true)
    };
    picture.prefix.pps_pic_width_in_luma_samples = 2048;
    check(&picture).unwrap();
    picture.prefix.pps_pic_width_in_luma_samples = 2056;
    assert!(matches!(
        check(&picture),
        Err(VvcCodecError::InvalidPicture {
            reason: "tile column width exceeds level limit"
        })
    ));
}

#[test]
fn reserved_levels_need_neighbours_of_the_same_tier_and_preserve_still_picture_rules() {
    use crate::access::{constraints::BoundConstraints, layers::LayerRules};
    let units = first_au(
        include_bytes!("../../../../tests/vtm-wpp-tb32-bdpcm-b.vvc"),
        5,
    );
    let mut seq = VvcSequenceHeader::inspect_bytes(units[0].payload().clone())
        .parsed
        .unwrap();
    let rules = LayerRules::single(units[0].header().nuh_layer_id);
    let mut check = |level, high, still, w, h, capacity: u8| {
        let ptl = seq.prefix.profile_tier_level.as_mut().unwrap();
        ptl.general_level_idc = level;
        ptl.general_tier_flag = high;
        ptl.general_profile_idc = if still { 65 } else { 1 };
        seq.prefix.sps_pic_width_max_in_luma_samples = w;
        seq.prefix.sps_pic_height_max_in_luma_samples = h;
        seq.dpb_parameters[0].dpb_max_dec_pic_buffering_minus1 = capacity - 1;
        BoundConstraints::new(&seq, None)
            .for_picture(&rules, 0, true, false)
            .check_slice(VvcNaluType::IdrNLp, false, true)
    };
    // Main tier's 3.1 and 4 bound 63. High tier starts only at 4.
    assert!(check(63, false, false, 2056, 1088, 8).is_err());
    check(63, true, false, 2056, 1088, 8).unwrap();
    for high in [false, true] {
        // Levels 4 and 4.1 have identical geometry. Searching only
        // rows at which MaxLumaPs changes would skip this upper bound.
        check(65, high, false, 2048, 1088, 8).unwrap();
        assert!(matches!(
            check(65, high, false, 2056, 1088, 8),
            Err(VvcCodecError::InvalidPicture {
                reason: "PicSizeMaxInSamplesY exceeds MaxLumaPs"
            })
        ));
        assert!(matches!(
            check(65, high, false, 2048, 1088, 9),
            Err(VvcCodecError::InvalidPicture {
                reason: "DPB capacity exceeds MaxDpbSize"
            })
        ));
        check(65, high, true, 2048, 1088, 9).unwrap();
        // The next defined code after 6.3 is unbounded 15.5.
        check(106, high, false, 8192, 8192, 16).unwrap();
    }
}
