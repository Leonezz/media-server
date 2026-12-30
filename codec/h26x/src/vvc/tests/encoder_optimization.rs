use super::*;
use crate::{VvcOptimizationMethod, VvcOptimizationPurpose, VvcSpatialResampling};
use wire_codec::{BitWrite, MsbBitWriter};

// VTM 24.0 --SEIEOIEnabled, including payload type, size and RBSP stop bit.
const COMBINED: &[u8] = &[
    215, 14, 0x78, 0, 63, 0, 27, 0x11, 0x93, 0, 255, 0, 191, 0, 13, 7, 0x80,
];
const AXES: &[u8] = &[215, 7, 44, 0, 5, 0, 2, 48, 176, 128];
const CANCEL: &[u8] = &[215, 1, 0xc0, 128];

fn value(sei: &VvcSeiMessages) -> Option<VvcEncoderOptimizationInfo> {
    let VvcSeiPayload::EncoderOptimizationInfo(v) = codec(sei, 0) else {
        panic!("missing EOI")
    };
    v
}

fn body(payload: &[u8]) -> VvcEncoderOptimizationInfo {
    value(&valid(Prefix, &frame_then_transfer(215, payload)).0).unwrap()
}

#[test]
fn vtm_encoder_optimization_is_shared_by_prefix_suffix_and_indication() {
    for placement in [Prefix, Suffix] {
        let (messages, tree) = valid(placement, COMBINED);
        assert!(messages.has_vcl_associated());
        assert_eq!(messages.messages[0].interpreted_bits, 112);
        let v = value(&messages).unwrap();
        assert!(v.eoi_persistence_flag);
        assert_eq!(
            v.eoi_for_human_viewing_idc,
            VvcOptimizationPurpose::Optimized
        );
        assert_eq!(
            v.eoi_for_machine_analysis_idc,
            VvcOptimizationPurpose::Suitable
        );
        assert_eq!(v.effective_type(), Some(63));
        assert!(v.indicates(VvcOptimizationMethod::TemporalResampling));
        assert_eq!(v.eoi_object_based_idc, Some(27));
        assert_eq!(v.eoi_quant_threshold_delta, Some(7));
        assert_eq!(v.eoi_pic_quant_object_flag, Some(true));
        assert_eq!(v.eoi_temporal_resampling_type_flag, Some(true));
        assert_eq!(v.eoi_num_int_pics, Some(3));
        assert_eq!(v.eoi_src_pic_flag, Some(true));
        assert_eq!(v.original_size(), Some((256, 192)));
        assert_eq!(v.eoi_spatial_hor_resampling_type_idc, None);
        assert_eq!(v.eoi_privacy_protection_method_idc, Some(13));
        assert_eq!(v.eoi_privacy_info_type, Some(7));
        for (name, byte, bit) in [
            ("eoi_quant_threshold_delta", 7, 0),
            ("eoi_pic_quant_object_flag", 7, 7),
            ("eoi_num_int_pics", 8, 1),
            ("eoi_src_pic_flag", 8, 6),
            ("eoi_orig_pic_width_minus1", 9, 0),
            ("eoi_orig_pic_height_minus1", 11, 0),
            ("eoi_privacy_protection_method_idc", 13, 0),
            ("eoi_privacy_info_type", 15, 0),
        ] {
            let n = node(&tree, name);
            assert_eq!(n.span.start, BitPos::new(byte, bit));
            assert_eq!(tree.node_at_bit(n.span.start), BitHit::Node(n.id));
        }
        let v = value(&valid(placement, AXES).0).unwrap();
        assert!(!v.eoi_persistence_flag);
        assert_eq!(
            v.eoi_for_human_viewing_idc,
            VvcOptimizationPurpose::Suitable
        );
        assert_eq!(
            v.eoi_for_machine_analysis_idc,
            VvcOptimizationPurpose::Optimized
        );
        assert_eq!(v.eoi_quant_threshold_delta, Some(5));
        assert_eq!(v.eoi_pic_quant_object_flag, Some(false));
        assert_eq!(
            v.eoi_spatial_hor_resampling_type_idc,
            Some(VvcSpatialResampling::Downsampled)
        );
        assert_eq!(
            v.eoi_spatial_ver_resampling_type_idc,
            Some(VvcSpatialResampling::Downsampled)
        );
        assert_eq!(v.original_size(), None);
        assert_eq!(value(&valid(placement, CANCEL).0), None);
    }
    for bits in 1..=112 {
        check_prefix(
            215,
            &COMBINED[2..16],
            bits,
            matches!(
                bits,
                1 | 2 | 4 | 6 | 8 | 24 | 40 | 47 | 48 | 49 | 54 | 55 | 56 | 72 | 88 | 104 | 112
            ),
        );
    }
}

#[test]
fn ignore_only_the_reserved_scope_and_keep_transmitted_values() {
    // VTM emits 1 for both axes in AXES. Exercise distinct directions independently.
    let v = body(&[0, 0, 4, 0x34]);
    assert_eq!(
        v.eoi_spatial_hor_resampling_type_idc,
        Some(VvcSpatialResampling::Downsampled)
    );
    assert_eq!(
        v.eoi_spatial_ver_resampling_type_idc,
        Some(VvcSpatialResampling::Upsampled)
    );
    assert_eq!(body(&[0, 0, 0]).effective_type(), Some(0));
    let v = body(&[3, 0, 64]);
    assert_eq!(v.effective_type(), None);
    assert_eq!(v.eoi_type, 64);
    assert_eq!(v.eoi_reserved_zero_2bits, 3);
    let v = body(&[0, 0, 33, 0, 32, 0, 16, 8]);
    assert_eq!(v.effective_type(), Some(33));
    assert_eq!(v.effective_object_based_idc(), None);
    assert_eq!(v.effective_privacy_protection_method_idc(), None);
    assert_eq!(v.effective_privacy_info_type(), None);
    let v = body(&[0, 0, 33, 0, 0, 0, 0, 0]);
    assert_eq!(v.effective_object_based_idc(), Some(0));
    assert_eq!(v.effective_privacy_protection_method_idc(), Some(0));
    assert_eq!(v.effective_privacy_info_type(), Some(0));
    let v = body(&[0, 128, 33, 128, 12, 128, 9, 129]);
    assert_eq!(v.eoi_type, 0x8021);
    assert_eq!(v.effective_type(), Some(33));
    assert_eq!(v.effective_object_based_idc(), Some(12));
    assert_eq!(v.effective_privacy_protection_method_idc(), Some(9));
    assert_eq!(v.effective_privacy_info_type(), Some(1));
    let v = body(&[0, 0, 4, 0x64]);
    assert_eq!(
        v.eoi_spatial_hor_resampling_type_idc,
        Some(VvcSpatialResampling::Reserved)
    );
    assert_eq!(
        v.eoi_spatial_ver_resampling_type_idc,
        Some(VvcSpatialResampling::Unchanged)
    );
    assert_eq!(
        body(&[0, 0, 4, 255, 255, 255, 255, 0xc0]).original_size(),
        Some((65536, 65536))
    );
}

fn variable(prefix: &[u8], count: u64, flag: bool) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_bytes(prefix).unwrap();
    b.write_ue(count).unwrap();
    if flag {
        b.write_bit(false);
    }
    if !b.is_byte_aligned() {
        b.write_rbsp_trailing_bits();
    }
    b.into_vec()
}

#[test]
fn zero_and_extreme_values_preserve_syntax_and_physical_epb() {
    // §8.31.2 permits unknown delta (0) even though VTM 24.0's encoder requires a positive value.
    let prefix = [0, 0, 1, 0, 2];
    let (messages, tree) = valid(
        Prefix,
        &frame_then_transfer(215, &variable(&prefix, 0, false)),
    );
    let v = value(&messages).unwrap();
    assert_eq!(v.eoi_quant_threshold_delta, Some(0));
    assert_eq!(v.eoi_pic_quant_object_flag, None);
    assert_eq!(messages.messages[0].interpreted_bits, 41);
    assert_eq!(tree.ebsp_escapes, [4]);
    let field = node(&tree, "eoi_type");
    assert_eq!(field.span.start, BitPos::new(3, 0));
    assert_eq!(field.span.end, BitPos::new(6, 0));
    assert_eq!(tree.node_at_bit(BitPos::new(5, 7)), BitHit::Node(field.id));
    assert_eq!(
        body(&variable(&prefix, 1023, true)).eoi_quant_threshold_delta,
        Some(1023)
    );
    malformed_field(
        215,
        &variable(&prefix, 1024, true),
        "eoi_quant_threshold_delta",
        false,
    );
    for up in [false, true] {
        for count in [0u8, 63, 64] {
            let mut b = MsbBitWriter::new();
            b.write_bytes(&[64, 0, 2]).unwrap();
            b.write_bit(up);
            b.write_ue(count.into()).unwrap();
            let has_flag = up && count != 0;
            if has_flag {
                b.write_bit(false);
            }
            if !b.is_byte_aligned() {
                b.write_rbsp_trailing_bits();
            }
            let data = b.into_vec();
            if count > 63 {
                malformed_field(215, &data, "eoi_num_int_pics", false);
            } else {
                let v = body(&data);
                assert_eq!(v.eoi_num_int_pics, Some(count));
                assert_eq!(v.eoi_src_pic_flag, has_flag.then_some(false));
            }
        }
    }
}

#[test]
fn invalid_optimization_does_not_consume_the_next_message() {
    malformed_field(215, &[0x14, 0, 0], "eoi_for_machine_analysis_idc", false);
    for kind in [2, 8, 66, 10] {
        malformed_field(215, &[0, 0, kind], "eoi_type", false);
    }
    malformed_field(
        215,
        &[0, 0, 4, 4],
        "eoi_spatial_ver_resampling_type_idc",
        false,
    );
    for (len, path) in [
        (2, "eoi_type"),
        (4, "eoi_object_based_idc"),
        (5, "eoi_quant_threshold_delta"),
        (6, "eoi_temporal_resampling_type_flag"),
        (8, "eoi_orig_pic_width_minus1"),
        (10, "eoi_orig_pic_height_minus1"),
        (12, "eoi_privacy_protection_method_idc"),
        (13, "eoi_privacy_info_type"),
    ] {
        malformed_field(215, &COMBINED[2..2 + len], path, true);
    }
}

#[test]
fn omission_keeps_optimization_signals_at_nested_and_suffix_offsets() {
    let mut raw = [42, 1, 0x55].repeat(MAX_SEI_MESSAGES);
    let at = raw.len() as u32 + 5;
    raw.extend([133, 17, 0x30]);
    raw.extend(&COMBINED[..16]);
    raw.extend(CANCEL);
    let sei = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
    let updates: Vec<_> = sei
        .layer_payloads(0)
        .filter_map(|(h, o, ..)| Some((o, sei.encoder_optimization_at(h, o)?)))
        .collect();
    assert_eq!(
        updates,
        [
            (
                at,
                VvcDisplayUpdate::Signalled(value(&plain(Prefix, COMBINED).unwrap()).unwrap())
            ),
            (at + 16, VvcDisplayUpdate::Cancelled)
        ]
    );
    assert_eq!(sei.omitted_arrays.len(), 2);
    assert_eq!(
        sei.retained_heap_bytes(),
        buffer_bytes(&sei.messages)
            + buffer_bytes(&sei.omitted_arrays)
            + buffer_bytes(&sei.omitted_pu_payloads)
            + sei.omitted_targets.as_ref().unwrap().heap_bytes()
    );

    let limit = VvcSeiMessages::MAX_PU_PAYLOADS;
    let mut raw = CANCEL[..3].repeat(limit);
    raw.push(0x80);
    let sei = plain(Suffix, &raw).unwrap();
    assert_eq!(sei.omitted_arrays.len(), limit - MAX_SEI_MESSAGES);
    let (h, o, ..) = sei.layer_payloads(0).last().unwrap();
    assert_eq!(
        sei.encoder_optimization_at(h, o),
        Some(VvcDisplayUpdate::Cancelled)
    );
    raw.pop();
    raw.extend(CANCEL);
    assert!(
        matches!(plain(Suffix,&raw),Err(SeiError::Framing(WireCodecError::LengthOverflow{value,max})) if value==limit+1&&max==limit)
    );
}
