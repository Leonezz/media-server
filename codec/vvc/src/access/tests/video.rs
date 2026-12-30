//! Independently generated H.266 V4 §7.3.2.3 vectors. The raw fields and
//! logical bit positions (including the NAL header) match FFmpeg trace_headers.
use super::*;
use wire_codec::ebsp::{rbsp_vec_to_ebsp_bytes, unescape_ebsp_to_rbsp};

#[test]
fn grouped_independent_layers_infer_mode_and_skip_single_layer_ols_in_dpb_order() {
    let data = Bytes::from_static(&[
        0x10, 0x84, 0x01, 0x0d, 0x01, 0x2c, 0xc0, 0x00, 0x22, 0x33, 0xc0, 0x01, 0x00, 0x00, 0x03,
        0x00, 0x01, 0x4b, 0x78, 0x0c, 0x10, 0x10, 0x2b, 0x00, 0xc0, 0x80, 0x40, 0x56, 0x80, 0x00,
        0xe0,
    ]);
    let v = checked(data.clone());
    assert_eq!(v.prefix.vps_all_independent_layers_flag, Some(true));
    assert_eq!(v.vps_ols_mode_idc, Some(VvcOlsMode::Explicit));
    let sets = &v.output_layer_sets;
    assert_eq!(sets[0].dpb, None);
    assert_eq!(sets[1].dpb, None);
    assert_eq!(sets[2].dpb.unwrap().vps_ols_dpb_params_idx, 0);
    assert_eq!(sets[3].dpb.unwrap().vps_ols_dpb_params_idx, 1);
    assert_eq!(sets[3].sublayers, [None, Some(1), Some(1)]);
    assert_eq!(v.extension_data_bits, 17);
    let report = VvcVideoParameters::inspect_bytes(data.clone());
    assert!(report.tree.find_by_path("rbsp.vps_ols_mode_idc").is_none());
    let extension = report
        .tree
        .find_by_path("rbsp.vps_extension_data_flag")
        .unwrap();
    assert_eq!(extension.span.effective_bits, 17);
    // Layer 13 is no longer output and is not a dependency of another layer.
    let missing = VvcVideoParameters::inspect_bytes(flipped(&data, &[65]));
    assert!(matches!(
        missing.parsed,
        Err(VvcCodecError::InvalidPicture { .. })
    ));
}

pub(super) const EACH: &[u8] = &[
    0x10, 0x52, 0x00, 0x70, 0x14, 0x20, 0x02, 0x33, 0x80, 0x40, 0x20, 0x01, 0x00, 0x00, 0x03, 0x00,
    0x01, 0x3c, 0xa0, 0x20, 0x40,
];
pub(super) const HIGHEST: &[u8] = &[
    0x10, 0x94, 0x00, 0x6c, 0x8a, 0xa8, 0x00, 0x22, 0x33, 0xc0, 0x40, 0x20, 0x01, 0x00, 0x00, 0x03,
    0x00, 0x01, 0x88, 0xa0, 0x30, 0x40, 0x40, 0xac, 0x03, 0x02, 0x01, 0x01, 0x5c, 0x00, 0x00, 0x0f,
    0xa4, 0x00, 0x01, 0xd4, 0xc0, 0x74,
];
pub(super) const EXPLICIT: &[u8] = &[
    0x10, 0x90, 0x00, 0x6c, 0x8a, 0xaa, 0x02, 0x45, 0x80, 0xa2, 0x22, 0x33, 0xc0, 0x40, 0x20, 0x01,
    0x00, 0x00, 0x03, 0x00, 0x01, 0x3c, 0xd0, 0x20, 0x00, 0x01, 0x00, 0x01, 0x44, 0x45, 0x45, 0x50,
    0x18, 0x20, 0x20, 0x57, 0x00, 0xc0, 0x80, 0x40, 0x56, 0x80, 0x12, 0x08, 0x06, 0x05, 0x78, 0x00,
    0x00, 0x1f, 0x48, 0x00, 0x03, 0xa9, 0x80, 0x4b, 0x54, 0xa9,
];

fn checked(bytes: Bytes) -> VvcVideoParameters {
    let mut b = ByteReader::from_bytes(bytes.clone());
    let plain = VvcVideoParameters::decode_wire(&mut b).unwrap();
    let report = VvcVideoParameters::inspect_bytes(bytes.clone());
    assert_eq!(report.parsed.unwrap(), plain);
    assert_coverage(&report.tree, bytes.len());
    plain
}

fn flipped(data: &[u8], bits: &[usize]) -> Bytes {
    let mut rbsp = unescape_ebsp_to_rbsp(data).into_owned();
    for &n in bits {
        let pos = n - 16;
        rbsp[pos / 8] ^= 0x80 >> (pos % 8);
    }
    rbsp_vec_to_ebsp_bytes(rbsp)
}

#[test]
fn independent_layers_have_distinct_ptls_and_no_vps_dpb() {
    let v = checked(Bytes::from_static(EACH));
    assert_eq!(
        v.operating_point(None, None).unwrap(),
        VvcOperatingPoint::try_new(0, 2).unwrap()
    );
    assert_eq!(
        v.operating_point(Some(1), None).unwrap(),
        VvcOperatingPoint::try_new(1, 1).unwrap()
    );
    assert!(v.operating_point(Some(1), Some(2)).is_err());
    assert!(v.operating_point(Some(2), None).is_err());
    assert!(v.vps_each_layer_is_an_ols_flag);
    assert_eq!(v.vps_ols_mode_idc, None);
    assert_eq!(v.layer_id(0), Some(VvcLayerId::BASE));
    assert_eq!(v.layer_id(1).map(u8::from), Some(3));
    assert_eq!(v.layer_id(2), None);
    assert_eq!(v.output_layer_sets[0].sublayers, [Some(3), None]);
    assert_eq!(v.output_layer_sets[1].sublayers, [None, Some(2)]);
    assert!(v.dpb_parameters.is_empty() && v.general_timing_hrd.is_none());
    assert!(v.profiles[0].vps_pt_present_flag);
    assert!(!v.profiles[1].vps_pt_present_flag);
    let first = v.profile_for_ols(0).unwrap();
    let second = v.profile_for_ols(1).unwrap();
    assert_eq!(first.general_profile_idc, 1);
    assert_eq!(first.general_sub_profile_idc, [1]);
    assert_eq!(first.sublayer_level_idc, [Some(32), None]);
    assert_eq!(second.general_profile_idc, first.general_profile_idc);
    assert_eq!(second.general_level_idc, 60);
    assert_eq!(second.sublayer_level_idc, [Some(32)]);
    assert!(v.profile_for_ols(2).is_none());
}

#[test]
fn inferred_output_sets_propagate_direct_and_transitive_temporal_limits() {
    let v = checked(Bytes::from_static(HIGHEST));
    assert_eq!(
        v.operating_point(None, None).unwrap(),
        VvcOperatingPoint::try_new(2, 2).unwrap()
    );
    assert_eq!(v.vps_ols_mode_idc, Some(VvcOlsMode::Highest));
    assert_eq!(v.output_layer_sets[1].sublayers, [Some(1), Some(3), None]);
    assert_eq!(
        v.output_layer_sets[2].sublayers,
        [Some(1), Some(2), Some(3)]
    );
    assert_eq!(
        v.output_layer_sets[2].vps_ols_output_layer_flag,
        [false, false, true]
    );
    assert_eq!(v.output_layer_sets[1].vps_ols_timing_hrd_idx, Some(0));
    assert_eq!(
        v.output_layer_sets[2].dpb.unwrap().vps_ols_dpb_pic_width,
        384
    );
    let all = checked(flipped(HIGHEST, &[63]));
    assert_eq!(all.vps_ols_mode_idc, Some(VvcOlsMode::All));
    assert_eq!(all.output_layer_sets[2].sublayers, [Some(3); 3]);
    assert_eq!(
        all.output_layer_sets[2].vps_ols_output_layer_flag,
        [true; 3]
    );
    let irap = checked(flipped(HIGHEST, &[60]));
    assert_eq!(
        irap.output_layer_sets[2].sublayers,
        [Some(0), Some(0), Some(3)]
    );
}

#[test]
fn explicit_output_sets_pair_dpb_timing_and_profiles_in_the_correct_index_domains() {
    let v = checked(Bytes::from_static(EXPLICIT));
    assert_eq!(v.operating_point(None, None).unwrap().ols_index(), 3);
    assert_eq!(v.vps_ols_mode_idc, Some(VvcOlsMode::Explicit));
    assert_eq!(v.output_layer_sets.len(), 4);
    assert_eq!(v.profiles.len(), 2);
    assert_eq!(v.dpb_parameters.len(), 2);
    assert_eq!(v.general_timing_hrd.unwrap().num_units_in_tick, 1001);
    assert_eq!(v.timing_parameters.len(), 2);
    assert_eq!(
        v.timing_parameters[1].sublayers[0].elemental_duration_in_tc_minus1,
        Some(1)
    );
    let sets = &v.output_layer_sets;
    assert_eq!(sets[0].dpb, None);
    assert_eq!(sets[0].vps_ols_timing_hrd_idx, None);
    for (i, set) in sets[1..].iter().enumerate() {
        assert_eq!(set.vps_ols_ptl_idx, [1, 0, 1][i]);
        assert_eq!(set.vps_ols_timing_hrd_idx, Some([1, 0, 1][i]));
        let dpb = set.dpb.unwrap();
        assert_eq!(dpb.vps_ols_dpb_params_idx, [0, 1, 0][i]);
        assert_eq!(dpb.vps_ols_dpb_pic_width, 192 * (1 + i as u32));
        assert_eq!(
            dpb.vps_ols_dpb_chroma_format,
            crate::VvcChromaFormat::Yuv420
        );
    }
    assert_eq!(sets[3].sublayers, [Some(1), Some(3), Some(3)]);
    let report = VvcVideoParameters::inspect_bytes(Bytes::from_static(EXPLICIT));
    for (path, label) in [
        ("rbsp.vps_ols_mode_idc", "Explicit output layers"),
        ("rbsp.ols_dpb[1].vps_ols_dpb_chroma_format", "4:2:0"),
    ] {
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.desc.semantics.domain, Some(ValueDomain::Code));
        assert_eq!(node.value_info().unwrap().label, label);
    }
    for (path, offset) in [
        (
            "layer[2].reference_layer[1].vps_max_tid_il_ref_pics_plus1",
            59 - 16,
        ),
        (
            "output_layer_set[1].output_layer[1].vps_ols_output_layer_flag",
            73 - 16,
        ),
        // One emulation prevention byte in the earlier subprofile identifier.
        ("ols_profile[1].vps_ols_ptl_idx", 208 - 16 + 8),
        ("ols_dpb[1].vps_ols_dpb_params_idx", 335 - 16 + 8),
        ("ols_timing[2].vps_ols_timing_hrd_idx", 467 - 16 + 8),
    ] {
        let node = report.tree.find_by_path(&format!("rbsp.{path}")).unwrap();
        assert_eq!(node.span.start.to_wire_bits(), offset);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
    let ptl = report
        .tree
        .find_by_path("rbsp.profile_tier_level[0].sub_profile[0].general_sub_profile_idc")
        .unwrap();
    assert_eq!(ptl.span.effective_bits, 32);
    assert_eq!(
        ptl.span.end.to_wire_bits() - ptl.span.start.to_wire_bits(),
        40
    );
}

#[test]
fn malformed_layers_and_table_indices_fail_at_their_signalling_site() {
    for (bits, path) in [
        (&[41, 42][..], "layer[1].vps_layer_id"),
        (
            &[45],
            "layer[1].reference_layer[0].vps_direct_ref_layer_flag",
        ),
        (&[63], "vps_ols_mode_idc"),
        (
            &[73],
            "output_layer_set[1].output_layer[2].vps_ols_output_layer_flag",
        ),
        (&[86], "vps_num_ptls_minus1"),
        (&[91], "profile[0].vps_ptl_max_tid"),
        (&[214], "ols_profile[1].vps_ols_ptl_idx"),
        (&[238], "dpb[0].vps_dpb_max_tid"),
        (&[337], "ols_dpb[1].vps_ols_dpb_params_idx"),
        (&[453], "timing[0].vps_hrd_max_tid"),
        (&[465], "ols_timing[0].vps_ols_timing_hrd_idx"),
    ] {
        let data = flipped(EXPLICIT, bits);
        let plain =
            VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(data.clone())).unwrap_err();
        let r = VvcVideoParameters::inspect_bytes(data);
        assert_eq!(
            r.parsed.unwrap_err().to_string(),
            plain.to_string(),
            "{path}"
        );
        let field = r
            .tree
            .find_by_path(&format!("rbsp.{path}"))
            .unwrap_or_else(|| panic!("{path} {plain}"));
        assert_eq!(field.status, NodeStatus::Invalid, "{path} {plain}");
        assert_eq!(r.tree.node_at_bit(field.span.start), BitHit::Node(field.id));
    }
    for bits in [&[215, 231][..], &[237], &[452]] {
        let r = VvcVideoParameters::inspect_bytes(flipped(EXPLICIT, bits));
        assert!(r.parsed.is_err(), "{bits:?}");
    }
    for end in 0..EXPLICIT.len() {
        let data = Bytes::from_static(&EXPLICIT[..end]);
        let plain =
            VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(data.clone())).unwrap_err();
        let r = VvcVideoParameters::inspect_bytes(data);
        assert_eq!(
            r.parsed.unwrap_err().to_string(),
            plain.to_string(),
            "{end}"
        );
        assert!(!r.tree.diagnostics.is_empty());
    }
}
