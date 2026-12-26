use bytes::{Bytes, BytesMut};
use wire_codec::{
    BitHit, BitPos, ByteWriter, NodeStatus, SyntaxTree, SyntaxValue, WireCodecError, WireDecode,
    WireEncode, WireInspect,
};

use crate::*;

// Independently packed H.266 §7.3.2 prefixes, not complete parameter sets.
// SPS 3, VPS 0, Main 10, 4:2:0, 1920x1088, bottom crop 4, 10 bits.
const SPS: &[u8] = &[
    0x00, 0x79, 0x30, 0x0b, 0x02, 0x23, 0x80, 0x00, 0x00, 0x0f, 0x02, 0x00, 0x44, 0x1f, 0x29, 0xe8,
    0xb0,
];
const PPS: &[u8] = &[0x00, 0x81, 0x14, 0xc0, 0x07, 0x81, 0x00, 0x22, 0x0a, 0xa0];
const AUD: &[u8] = &[0x00, 0xa1, 0x98];
const PH: &[u8] = &[0x00, 0x99, 0x83, 0x4c, 0xc0];
const IDR: &[u8] = &[0x00, 0x39, 0xc1, 0xa6, 0x60];

/// Every direct child consumes a distinct piece of the parent's logical
/// range. Escape bytes can fall between children as well as inside a field.
fn assert_coverage(tree: &SyntaxTree, bytes: usize) {
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    assert!(!tree.output_budget_exhausted);
    let root = tree.root().unwrap();
    assert_eq!(root.span.start, BitPos::new(0, 0));
    assert_eq!(root.span.end, BitPos::new(bytes as u32, 0));
    for node in &tree.nodes {
        assert_eq!(node.status, NodeStatus::Ok, "{}", tree.node_path(node.id));
        let children = tree.nodes.iter().filter(|n| n.parent == Some(node.id));
        let mut next = node.span.start.to_wire_bits();
        let mut total = 0;
        let mut has_children = false;
        for child in children {
            // The shared H.26x SEI inspector is mounted as an additional
            // interpretation of the raw EBSP. Check its own descendants
            // below, without charging the same bytes twice to the parent.
            if child.name() == "sei_rbsp" {
                assert_eq!(child.span, node.span);
                continue;
            }
            has_children = true;
            while next < child.span.start.to_wire_bits() {
                assert!(
                    tree.ebsp_escapes.contains(&((next / 8) as u32)),
                    "gap before {}",
                    tree.node_path(child.id)
                );
                next += 8;
            }
            assert_eq!(
                child.span.start.to_wire_bits(),
                next,
                "{}",
                tree.node_path(child.id)
            );
            next = child.span.end.to_wire_bits();
            total += child.span.effective_bits;
        }
        if has_children {
            assert_eq!(
                next,
                node.span.end.to_wire_bits(),
                "{}",
                tree.node_path(node.id)
            );
            assert_eq!(
                total,
                node.span.effective_bits,
                "{}",
                tree.node_path(node.id)
            );
        }
    }
}

fn segments(data: &[u8], split: usize) -> std::collections::VecDeque<u8> {
    let mut buf = std::collections::VecDeque::with_capacity(data.len());
    let pad = buf.capacity() - split;
    buf.resize(pad, 0);
    buf.extend(&data[..split]);
    buf.drain(..pad);
    buf.extend(&data[split..]);
    if split > 0 && split < data.len() {
        assert_eq!(buf.as_slices().0.len(), split);
    }
    buf
}

fn roundtrip(input: &'static [u8]) -> VvcNalUnit {
    let data = Bytes::from_static(input);
    let parsed = VvcNalUnit::decode_exact(data.clone()).unwrap();
    let report = VvcNalUnit::inspect_bytes(data.clone());
    assert_eq!(report.parsed.unwrap(), parsed);
    assert_coverage(&report.tree, data.len());
    if !parsed.payload().is_empty() {
        assert_eq!(parsed.payload().as_ptr(), input[2..].as_ptr());
    }
    for split in 0..=data.len() {
        let parts = segments(&data, split);
        assert_eq!(VvcNalUnit::decode_exact(parts).unwrap(), parsed);
    }
    assert_eq!(parsed.encode_to_bytes().unwrap(), data);
    assert_eq!(
        VvcNalUnit::try_new(parsed.header(), parsed.payload().clone()).unwrap(),
        parsed
    );
    parsed
}

#[test]
fn table_5_covers_all_codes_and_keeps_gdr_distinct_from_irap() {
    for code in 0u8..32 {
        let t = VvcNaluType::try_from(code).unwrap();
        assert_eq!(u8::from(t), code);
        assert_eq!(t.is_vcl(), code <= 11);
        assert_eq!(t.is_idr(), matches!(code, 7 | 8));
        assert_eq!(t.is_irap(), matches!(code, 7..=9));
        assert_eq!(t.is_parameter_set(), matches!(code, 14..=18));
        assert_eq!(t.is_reserved(), matches!(code, 4..=6 | 11 | 26..=27));
        assert_eq!(t.is_unspecified(), code >= 28);
        assert!(t.requires_zero_byte(true));
        assert_eq!(t.requires_zero_byte(false), matches!(code, 12..=18 | 20));
        let input = [0x37, (code << 3) | 1];
        let header = VvcNaluHeader::decode_exact(&input[..]).unwrap();
        assert_eq!(header.nal_unit_type, t);
        assert_eq!(header.nuh_layer_id.get(), 55);
        assert_eq!(header.to_bytes().unwrap(), input);
        let trace = VvcNaluHeader::inspect_slice(&input);
        assert_coverage(&trace.tree, 2);
        assert_eq!(trace.parsed.unwrap(), header);
        let field = trace
            .tree
            .find_by_path("nalu_header.nal_unit_type")
            .unwrap();
        assert_eq!(field.value_info().unwrap().label, t.label());
        assert_eq!(field.span.start, BitPos::new(1, 0));
        assert_eq!(field.span.end, BitPos::new(1, 5));
        assert_eq!(
            trace.tree.node_at_bit(BitPos::new(1, 4)),
            BitHit::Node(field.id)
        );
        let elevated = [0, (code << 3) | 7];
        assert_eq!(
            VvcNaluHeader::decode_exact(&elevated[..]).is_err(),
            matches!(code, 7..=15 | 21..=22)
        );
    }
    assert!(VvcNaluType::try_from(32).is_err());
    assert!(VvcLayerId::try_from(64).is_err());
    assert!(VvcTemporalIdPlus1::try_from(0).is_err());
    assert!(VvcTemporalIdPlus1::try_from(8).is_err());
}

#[test]
fn header_prefix_exact_truncated_and_invalid_fields_have_distinct_results() {
    for n in 0..VvcNaluHeader::LEN {
        let r = VvcNaluHeader::inspect_slice(&AUD[..n]);
        assert!(matches!(
            r.parsed,
            Err(VvcCodecError::Wire(WireCodecError::UnexpectedEof { .. }))
        ));
        assert!(
            r.tree
                .nodes
                .iter()
                .any(|n| n.status == NodeStatus::Truncated)
        );
    }
    let (header, rem) = VvcNaluHeader::decode_prefix(AUD).unwrap();
    assert_eq!(header.nal_unit_type, VvcNaluType::AudNut);
    let (trace, suffix) = VvcNaluHeader::inspect_prefix(Bytes::from_static(AUD));
    assert_eq!(trace.parsed.unwrap(), header);
    assert_eq!(suffix, rem);
    assert_eq!(rem, [0x98]);
    assert!(VvcNaluHeader::decode_exact(AUD).is_err());
    assert!(VvcNaluHeader::inspect_slice(AUD).parsed.is_err());
    for (data, field) in [
        ([0x80, 1], "forbidden_zero_bit"),
        ([0, 0], "nuh_temporal_id_plus1"),
        ([0, 0x7a], "nuh_temporal_id_plus1"),
    ] {
        let r = VvcNaluHeader::inspect_slice(&data);
        assert!(VvcNaluHeader::decode_exact(&data[..]).is_err() && r.parsed.is_err());
        let bad = r.tree.nodes.iter().find(|n| n.name() == field).unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert!(r.tree.diagnostics.iter().any(|d| d.node_id == bad.id));
    }
    let mut h = VvcNaluHeader::new(VvcNaluType::GdrNut);
    h.nuh_temporal_id_plus1 = VvcTemporalIdPlus1::try_from(2).unwrap();
    let mut out = BytesMut::from(&[0xac][..]);
    assert!(h.encode(&mut ByteWriter::new(&mut out)).is_err());
    assert_eq!(&out[..], &[0xac]);
}

#[test]
fn reserved_values_are_retained_but_never_activated() {
    for data in [
        &[0x40, 0x79, 0x81][..],
        &[0x38, 0x79, 0x81],
        &[0, 0x21, 0x81],
    ] {
        let nal = roundtrip(data);
        assert!(nal.header().must_discard());
        assert_eq!(nal.syntax(), &VvcSyntax::Discarded);
        assert_eq!(nal.parameter_set_id(), None);
    }
    assert_eq!(
        roundtrip(&[0, 0xf9, 0x81]).syntax(),
        &VvcSyntax::Unspecified
    );
    let reserved = roundtrip(&[0, 0xa1, 0x78]);
    assert!(matches!(
        reserved.syntax(),
        VvcSyntax::Aud(VvcAud {
            aud_pic_type: VvcAudPicType::Reserved(7),
            ..
        })
    ));
    let aps = roundtrip(&[0, 0x89, 0xff, 0x40]);
    assert_eq!(aps.parameter_set_id(), None);
}

#[test]
fn aud_end_markers_and_filler_require_exact_bodies() {
    let aud = roundtrip(AUD);
    assert_eq!(
        aud.syntax(),
        &VvcSyntax::Aud(VvcAud {
            aud_irap_or_gdr_flag: true,
            aud_pic_type: VvcAudPicType::POrI
        })
    );
    assert_eq!(roundtrip(&[0, 0xa9]).syntax(), &VvcSyntax::EndOfSequence);
    assert_eq!(roundtrip(&[0, 0xb1]).syntax(), &VvcSyntax::EndOfBitstream);
    assert_eq!(
        roundtrip(&[0, 0xc9, 0xff, 0xff, 0x80]).syntax(),
        &VvcSyntax::Filler { bytes: 2 }
    );
    for data in [
        &[0, 0xc9][..],
        &[0, 0xc9, 0xfe, 0x80],
        &[0, 0xa9, 0x80],
        &[0, 0xb1, 0x80],
        &[0, 0xa1],
        &[0, 0xa1, 0x90],
        &[0, 0xa1, 0x9c],
        &[0, 0xa1, 0x98, 0x80],
    ] {
        assert!(VvcNalUnit::decode_exact(data).is_err(), "{data:?}");
        assert!(VvcNalUnit::inspect_slice(data).parsed.is_err(), "{data:?}");
    }
}

#[test]
fn parameter_sets_expose_independent_ids_dimensions_and_profile() {
    let vps = roundtrip(&[0, 0x71, 0x10, 0x00, 0x0f, 0x80]);
    assert_eq!(vps.parameter_set_id(), Some(1));
    let sps = roundtrip(SPS);
    assert_eq!(sps.parameter_set_id(), Some(3));
    let VvcSyntax::Sps(s) = sps.syntax() else {
        panic!()
    };
    assert_eq!(
        (
            s.sps_pic_width_max_in_luma_samples,
            s.sps_pic_height_max_in_luma_samples
        ),
        (1920, 1088)
    );
    assert_eq!(s.sps_chroma_format_idc, VvcChromaFormat::Yuv420);
    assert_eq!(s.conformance_window.unwrap().sps_conf_win_bottom_offset, 4);
    let ptl = s.profile_tier_level.as_ref().unwrap();
    assert_eq!((ptl.general_profile_idc, ptl.general_level_idc), (1, 35));
    assert_eq!(s.sample_format.unwrap().sps_bitdepth_minus8, 2);
    assert_eq!(
        s.sample_format
            .unwrap()
            .sps_log2_max_pic_order_cnt_lsb_minus4,
        4
    );
    let pps = roundtrip(PPS);
    let VvcSyntax::Pps(p) = pps.syntax() else {
        panic!()
    };
    assert_eq!(
        (pps.parameter_set_id(), p.pps_seq_parameter_set_id),
        (Some(5), 3)
    );
    assert_eq!(
        (
            p.pps_pic_width_in_luma_samples,
            p.pps_pic_height_in_luma_samples
        ),
        (1920, 1088)
    );
    let aps = roundtrip(&[0, 0x89, 0x22, 0x3c]);
    assert_eq!(aps.parameter_set_id(), Some(2));
    assert!(matches!(
        aps.syntax(),
        VvcSyntax::Aps(VvcApsPrefix {
            aps_params_type: VvcApsType::Lmcs,
            ..
        })
    ));
    let subpics = roundtrip(&[0, 0x79, 0x31, 0x0a, 0x00, 0x14, 0x08, 0x07, 0x85, 0x58]);
    let VvcSyntax::Sps(s) = subpics.syntax() else {
        panic!()
    };
    assert_eq!(s.sps_video_parameter_set_id, 1);
    assert!(s.profile_tier_level.is_none() && s.sample_format.is_none());
    assert!(subpics.unparsed_rbsp_bits() > 0);
}

#[test]
fn gci_and_physical_offsets_survive_emulation_prevention() {
    let input = &[
        0, 0x79, 0, 0x0b, 0x02, 0x23, 0xa0, 0, 0, 3, 0, 0, 3, 0, 0, 3, 0, 0, 3, 0x01, 0xab, 0, 0,
        0x14, 0x08, 0x07, 0x85, 0xc0,
    ];
    let nal = roundtrip(input);
    let VvcSyntax::Sps(s) = nal.syntax() else {
        panic!()
    };
    let gci = s
        .profile_tier_level
        .as_ref()
        .unwrap()
        .constraints
        .as_ref()
        .unwrap();
    let extra = gci.additional.as_ref().unwrap();
    assert!(
        extra.gci_all_rap_pictures_constraint_flag
            && extra.gci_no_reverse_last_sig_coeff_constraint_flag
    );
    assert!(!extra.gci_no_extended_precision_processing_constraint_flag);
    let tree = VvcNalUnit::inspect_slice(input).tree;
    assert_eq!(tree.ebsp_escapes, [9, 12, 15, 18]);
    let width = tree
        .find_by_path(
            "ebsp_payload.rbsp.seq_parameter_set_prefix.sps_pic_width_max_in_luma_samples",
        )
        .unwrap();
    assert_eq!(width.value, SyntaxValue::UInt(640));
    assert_eq!(width.span.start, BitPos::new(22, 2));
    assert_eq!(tree.node_at_bit(width.span.start), BitHit::Node(width.id));
    let tail = tree
        .find_by_path("ebsp_payload.rbsp.unparsed_rbsp_bits")
        .unwrap();
    assert!(tail.is_opaque());
    assert_eq!(tail.span.effective_bits, nal.unparsed_rbsp_bits());
}

#[test]
fn picture_headers_share_syntax_across_embedded_and_standalone_forms() {
    let standalone = roundtrip(PH);
    let slice = roundtrip(IDR);
    assert_eq!(slice.picture_header(), standalone.picture_header());
    let ph = standalone.picture_header().unwrap();
    assert!(ph.ph_gdr_or_irap_pic_flag);
    assert_eq!(ph.ph_gdr_pic_flag, Some(false));
    assert_eq!(ph.ph_pic_parameter_set_id, 5);
    assert_eq!(ph.ph_intra_slice_allowed_flag, None);
    assert_eq!(roundtrip(&[0, 1, 0x21, 0x80]).picture_header(), None);
}

#[test]
fn operating_point_capabilities_and_sei_are_bounded() {
    let opi = roundtrip(&[0, 0x61, 0xf1]);
    assert_eq!(
        opi.syntax(),
        &VvcSyntax::Opi(VvcOpi {
            opi_ols_idx: Some(0),
            opi_htid_plus1: Some(4),
            opi_extension_flag: false,
        })
    );
    let dci = roundtrip(&[0, 0x69, 0x10, 2, 0x23, 0x80, 0, 0x40]);
    let VvcSyntax::Dci(d) = dci.syntax() else {
        panic!()
    };
    assert_eq!(d.dci_reserved_zero_4bits, 1);
    assert_eq!(d.profile_tier_levels[0].general_level_idc, 0x23);
    assert_eq!(
        roundtrip(&[0, 0xb9, 42, 1, 7, 0x80]).syntax(),
        &VvcSyntax::Sei
    );
    assert!(VvcNalUnit::decode_exact(&[0, 0xc1, 42, 5, 7, 0x80][..]).is_err());
}

#[test]
fn inspection_and_production_agree_on_truncation_and_invalid_values() {
    for input in [SPS, PPS, PH, IDR, AUD] {
        for n in 0..input.len() {
            let bytes = &input[..n];
            let result = VvcNalUnit::decode_exact(bytes);
            let trace = VvcNalUnit::inspect_slice(bytes);
            assert_eq!(result.is_ok(), trace.parsed.is_ok(), "{bytes:?}");
            if let Err(error) = result {
                assert_eq!(error.to_string(), trace.parsed.unwrap_err().to_string());
                assert!(!trace.tree.diagnostics.is_empty());
            }
        }
    }
    for (bytes, field) in [
        (&[0, 0x71, 0, 0x10][..], "vps_video_parameter_set_id"),
        (
            &[0, 0x79, 0, 0x0a, 0x80],
            "sps_ptl_dpb_hrd_params_present_flag",
        ),
        (&[0, 0x79, 0, 0xeb, 0x80], "sps_max_sublayers_minus1"),
        (&[0, 0x81, 0, 0x10, 0x80], "pps_pic_width_in_luma_samples"),
        (&[0, 0x89, 0x24, 0x40], "aps_adaptation_parameter_set_id"),
        (&[0, 0x99, 0, 0x10, 0x60], "ph_pic_parameter_set_id"),
    ] {
        let trace = VvcNalUnit::inspect_slice(bytes);
        assert!(trace.parsed.is_err(), "{bytes:?}");
        let bad = trace.tree.nodes.iter().find(|n| n.name() == field).unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid, "{field}");
        assert!(trace.tree.diagnostics.iter().any(|d| d.node_id == bad.id));
    }
    for data in [
        &[0, 1, 0x21, 0, 0, 0, 0x80][..],
        &[0, 1, 0x21, 0, 0, 1, 0x80],
        &[0, 1, 0x21, 0, 0, 2, 0x80],
        &[0, 1, 0x21, 0, 0, 3, 4],
        &[0, 1, 0x21, 0],
    ] {
        assert!(matches!(
            VvcNalUnit::decode_exact(data),
            Err(VvcCodecError::InvalidEbsp { .. })
        ));
        assert!(matches!(
            VvcNalUnit::inspect_slice(data).parsed,
            Err(VvcCodecError::InvalidEbsp { .. })
        ));
    }
}

#[test]
fn annex_b_preserves_leading_and_trailing_zeros_and_mixed_start_codes() {
    let bytes = Bytes::from_static(&[
        0, 0, 0, 0, 1, 0, 0xa1, 0x98, 0, 0, 1, 0, 0x39, 0xc1, 0xa6, 0x60, 0, 0, 0, 1, 0, 0xa9, 0, 0,
    ]);
    let stream = VvcAnnexB::decode_exact(bytes.clone()).unwrap();
    assert_eq!(VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN, 4);
    assert_eq!(stream.leading_zero_bytes(), 1);
    assert_eq!(stream.units().len(), 3);
    assert_eq!(stream.units()[0].packet, 1..8);
    assert_eq!(stream.units()[1].nal_range, 11..16);
    assert_eq!(
        stream.units()[1].nal.payload().as_ptr(),
        bytes[13..].as_ptr()
    );
    assert_eq!(stream.encode_to_bytes().unwrap(), bytes);
    for split in 0..bytes.len() {
        assert_eq!(
            VvcAnnexB::decode_exact(segments(&bytes, split)).unwrap(),
            stream
        );
    }
    let report = VvcAnnexB::inspect_bytes(bytes.clone());
    assert_eq!(report.parsed.unwrap(), stream);
    assert_coverage(&report.tree, bytes.len());
    let idr = report
        .tree
        .find_by_path("byte_stream_nal_unit[1].nal.nalu_header.nal_unit_type")
        .unwrap();
    assert_eq!(idr.span.start, BitPos::new(12, 0));
    assert_eq!(
        report.tree.node_at_bit(idr.span.start),
        BitHit::Node(idr.id)
    );
}

#[test]
fn annex_b_rejects_bare_units_junk_missing_zero_byte_and_empty_packets() {
    for data in [
        AUD,
        &[],
        &[0, 0, 1, 0, 0xa9],
        &[7, 0, 0, 0, 1, 0, 0xa9],
        &[0, 0, 0, 1],
        &[0, 0, 0, 1, 0, 0xa9, 0, 0, 1],
        &[0, 0, 0, 1, 0, 0xa9, 0, 0, 1, 0, 0x89, 0x22, 0x3c],
    ] {
        let bytes = Bytes::copy_from_slice(data);
        let err = VvcAnnexB::decode_exact(bytes.clone()).unwrap_err();
        let trace = VvcAnnexB::inspect_bytes(bytes);
        assert_eq!(err.to_string(), trace.parsed.unwrap_err().to_string());
    }
}

#[test]
fn vtm_24_main10_annex_b_roundtrips_within_original_boundaries() {
    // VTM 24.0 encoder_intra_vtm.cfg, one 64x64 I420 frame (Y=100 U=V=128),
    // 30 fps, QP 37, level 3.1, input 8 bits, internal 10 bits.
    const SAMPLE: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x00, 0x79, 0x00, 0x0d, 0x02, 0x33, 0x80, 0x00, 0x40, 0x41, 0x02,
        0x08, 0xd4, 0x07, 0xd1, 0x1b, 0xa2, 0x11, 0xa2, 0x14, 0x99, 0x1b, 0x84, 0xd8, 0xa3, 0x15,
        0x0c, 0x1b, 0xe1, 0x57, 0x1f, 0xc1, 0xf8, 0xc4, 0x08, 0x00, 0x00, 0x00, 0x01, 0x00, 0x81,
        0x00, 0x00, 0x41, 0x02, 0x08, 0xa4, 0x20, 0x05, 0x9e, 0xc8, 0x51, 0x65, 0x16, 0x51, 0x62,
        0x00, 0x00, 0x01, 0x00, 0x41, 0xc4, 0x00, 0x1f, 0x0d, 0xff, 0xff, 0x96, 0x7b, 0x80,
    ];
    let data = Bytes::from_static(SAMPLE);
    let full = VvcAnnexB::decode_exact(data.clone()).unwrap();
    let trace = VvcAnnexB::inspect_bytes(data.clone());
    assert_eq!(trace.parsed.unwrap(), full);
    assert_coverage(&trace.tree, data.len());
    let [sps, pps, idr] = full.units() else {
        panic!()
    };
    assert_eq!(sps.nal_range, 4..39);
    assert_eq!(pps.nal_range, 43..60);
    assert_eq!(idr.nal_range, 63..74);
    let VvcSyntax::Sps(s) = sps.nal.syntax() else {
        panic!()
    };
    assert_eq!(
        (
            s.sps_pic_width_max_in_luma_samples,
            s.sps_pic_height_max_in_luma_samples
        ),
        (64, 64)
    );
    let profile = s.profile_tier_level.as_ref().unwrap();
    assert_eq!(
        (profile.general_profile_idc, profile.general_level_idc),
        (1, 51)
    );
    assert_eq!(s.sample_format.unwrap().sps_bitdepth_minus8, 2);
    let VvcSyntax::Pps(p) = pps.nal.syntax() else {
        panic!()
    };
    assert_eq!(sps.nal.parameter_set_id(), Some(p.pps_seq_parameter_set_id));
    assert_eq!(
        (
            p.pps_pic_width_in_luma_samples,
            p.pps_pic_height_in_luma_samples
        ),
        (64, 64)
    );
    assert_eq!(idr.nal.header().nal_unit_type, VvcNaluType::IdrNLp);
    let ph = idr.nal.picture_header().unwrap();
    assert_eq!(pps.nal.parameter_set_id(), Some(ph.ph_pic_parameter_set_id));
    assert!(ph.ph_gdr_or_irap_pic_flag && !ph.ph_inter_slice_allowed_flag);
    assert_eq!(full.encode_to_bytes().unwrap(), data);
    for unit in full.units() {
        assert_eq!(roundtrip(&SAMPLE[unit.nal_range.clone()]), unit.nal);
    }
}

#[test]
fn stsa_tid_and_subpicture_constraints_are_checked_where_context_is_known() {
    let base = VvcNaluHeader::new(VvcNaluType::StsaNut);
    assert_eq!(base.to_bytes().unwrap(), [0, 0x0a]);
    assert!(VvcNaluHeader::from_prefix(&[0, 9]).is_err());
    assert!(VvcNaluHeader::from_prefix(&[1, 9]).is_ok());
    // Resampling and in-CLVS resolution change preclude subpictures.
    let report = VvcNalUnit::inspect_slice(&[0, 0x79, 0x31, 0x0a, 0x62, 0x44, 0xb0]);
    let invalid = report
        .tree
        .nodes
        .iter()
        .find(|node| node.name() == "sps_subpic_info_present_flag")
        .unwrap();
    assert_eq!(invalid.status, NodeStatus::Invalid);
    assert!(report.parsed.is_err());
}

#[test]
fn slice_suffix_preserves_escapes_including_cabac_zero_word_at_end() {
    let raw = &[0, 1, 0x21, 0, 0, 3, 1, 0x80, 0, 0, 3];
    let nal = roundtrip(raw);
    assert_eq!(nal.unparsed_rbsp_bits(), 55);
    let trace = VvcNalUnit::inspect_slice(raw);
    assert_eq!(trace.tree.ebsp_escapes, [5, 10]);
    let tail = trace
        .tree
        .find_by_path("ebsp_payload.rbsp.unparsed_rbsp_bits")
        .unwrap();
    assert_eq!(tail.span.end, BitPos::new(11, 0));
    assert!(matches!(
        trace.tree.node_at_bit(BitPos::new(10, 5)),
        BitHit::EmulationPreventionByte { byte: 10, .. }
    ));
}

#[test]
fn annex_b_failure_retains_the_local_nal_cause_and_stops_at_its_boundary() {
    use wire_codec::ByteReader;
    use yams_diagnostics::find_source;
    let data = &[0, 0, 0, 1, 0, 0xa9, 0, 0, 1, 0, 0, 0x80, 0, 0, 1, 0, 0xb1][..];
    let mut r = ByteReader::from_slice(data);
    let e = VvcAnnexB::decode(&mut r).unwrap_err();
    assert!(matches!(e, VvcCodecError::StreamNal(_)));
    assert!(find_source::<VvcCodecError>(&e).is_some());
    assert_eq!(r.remaining(), 5);
    let trace = VvcAnnexB::inspect_bytes(Bytes::from_static(data));
    assert!(trace.parsed.is_err());
    let field = trace
        .tree
        .find_by_path("byte_stream_nal_unit[1].nal.nalu_header.nuh_temporal_id_plus1")
        .unwrap();
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(field.span.start, BitPos::new(10, 5));
}

#[test]
fn selected_annex_b_slice_keeps_its_original_zero_byte_context() {
    let data = Bytes::from_static(&[0, 0, 1, 0, 0x39, 0xc1, 0xa6, 0x60, 0, 0]);
    assert!(VvcAnnexB::inspect_bytes(data.clone()).parsed.is_err());
    assert!(
        VvcAnnexB::inspect_fragment(data.clone(), true)
            .parsed
            .is_err()
    );
    let trace = VvcAnnexB::inspect_fragment(data.clone(), false);
    let fragment = trace.parsed.unwrap();
    assert_coverage(&trace.tree, data.len());
    assert_eq!(fragment.units()[0].nal_range, 3..8);
    assert_eq!(
        fragment.units()[0].nal.header().nal_unit_type,
        VvcNaluType::IdrWRadl
    );
    assert_eq!(fragment.encode_to_bytes().unwrap(), data);
    let padding = trace
        .tree
        .find_by_path("byte_stream_nal_unit[0].trailing_zero_8bits")
        .unwrap();
    assert_eq!(padding.span.byte_range(), 8..10);

    for raw in [SPS, PPS, AUD] {
        let packet = Bytes::from([&[0, 0, 1][..], raw].concat());
        let report = VvcAnnexB::inspect_fragment(packet, false);
        assert!(matches!(
            report.parsed,
            Err(VvcCodecError::AnnexB { offset: 0, .. })
        ));
        let prefix = report
            .tree
            .find_by_path("byte_stream_nal_unit[0].start_code_prefix_one_3bytes")
            .unwrap();
        assert_eq!(prefix.status, NodeStatus::Invalid);
        assert_eq!(prefix.span.byte_range(), 0..3);
    }
}
