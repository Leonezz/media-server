use bytes::{Bytes, BytesMut};
use wire_codec::{
    BitHit, BitPos, ByteWriter, InspectValues, NodeStatus, SyntaxTree, SyntaxValue, ValueDomain,
    ValueStatus, WireCodecError, WireDecode, WireEncode, WireInspect,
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
pub(crate) fn assert_coverage(tree: &SyntaxTree, bytes: usize) {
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
        &[0x40, 0x7a, 0x81],
        &[0x40, 0x09, 0x81],
        &[0x38, 0x79, 0x81],
        &[0x38, 0x7a, 0x81],
        &[0, 0x21, 0x81],
    ] {
        let nal = roundtrip(data);
        assert!(nal.header().must_discard());
        assert!(nal.must_discard());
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
    assert!(aps.must_discard());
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
fn profile_and_sublayer_codes_preserve_reserved_values_and_short_reads() {
    // SPS with two temporal sublayers and an explicit level for TemporalId 0.
    let mut input = vec![0, 0x79, 0x30, 0x2b, 0x02, 0x33, 0x80, 0x80, 0x23];
    input.extend_from_slice(&SPS[7..]);
    let sublayer = "sublayer[0].sublayer_level_idc";
    let fields = [
        ("general_profile_idc", 4, 1, VvcProfileIdc::TABLE, "Main 10"),
        ("general_level_idc", 5, 51, VvcLevelIdc::TABLE, "Level 3.1"),
        (sublayer, 8, 35, VvcLevelIdc::TABLE, "Level 2.1"),
    ];
    let report = VvcNalUnit::inspect_slice(&input);
    assert_eq!(
        report.parsed.unwrap(),
        VvcNalUnit::decode_exact(input.as_slice()).unwrap()
    );
    assert_coverage(&report.tree, input.len());
    for (path, offset, code, table, label) in fields {
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.span.start, BitPos::from_byte(offset));
        assert_eq!(node.value, SyntaxValue::UInt(code));
        assert_eq!(node.desc.semantics.domain, Some(ValueDomain::Code));
        assert!(std::ptr::eq(node.desc.semantics.values.unwrap(), table));
        assert_eq!(node.value_info().unwrap().label, label);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
    let short = VvcNalUnit::inspect_slice(&input[..8]);
    assert!(short.parsed.is_err());
    let missing = short.tree.find_by_path(sublayer).unwrap();
    assert_eq!(missing.status, NodeStatus::Truncated);
    assert!(missing.value_info().is_none());

    input[4] = 0xfe; // Seven-bit profile 127 followed by the tier flag.
    input[5] = 254;
    input[8] = 34;
    let report = VvcNalUnit::inspect_slice(&input);
    let nal = VvcNalUnit::decode_exact(input.as_slice()).unwrap();
    assert_eq!(report.parsed.unwrap(), nal);
    assert_eq!(nal.encode_to_bytes().unwrap(), input);
    for (path, code) in [
        ("general_profile_idc", 127),
        ("general_level_idc", 254),
        (sublayer, 34),
    ] {
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(code));
        assert_eq!(node.value_info().unwrap().status, ValueStatus::Reserved);
    }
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
    let ptl = s.profile_tier_level.as_ref().unwrap();
    let raw = ptl.encode_constraints().unwrap();
    assert_eq!(
        &raw[..],
        wire_codec::ebsp::unescape_ebsp_to_rbsp(&input[6..21]).as_ref()
    );
    let mut reader = wire_codec::MsbBitReader::new(&raw);
    let (frame, multilayer, decoded) =
        VvcProfileTierLevel::decode_constraints(&mut reader).unwrap();
    assert_eq!((frame, multilayer), (true, false));
    assert_eq!(decoded.as_ref(), Some(gci));
    assert_eq!(reader.position_bits(), raw.len() * 8);
    // V4 decoders must accept additional bits beyond the six defined flags.
    let mut future = ptl.clone();
    future.constraints.as_mut().unwrap().gci_reserved_bit = vec![true, false];
    let extended = future.encode_constraints().unwrap();
    let mut reader = wire_codec::MsbBitReader::new(&extended);
    let (_, _, decoded) = VvcProfileTierLevel::decode_constraints(&mut reader).unwrap();
    assert_eq!(decoded, future.constraints);
    assert_eq!(reader.position_bits(), extended.len() * 8);
    let mut invalid = ptl.clone();
    invalid.constraints.as_mut().unwrap().gci_reserved_bit = vec![true; 250];
    assert!(invalid.encode_constraints().is_err());
    let extra = gci.additional.as_ref().unwrap();
    assert!(
        extra.gci_all_rap_pictures_constraint_flag
            && extra.gci_no_reverse_last_sig_coeff_constraint_flag
    );
    assert!(!extra.gci_no_extended_precision_processing_constraint_flag);
    let tree = VvcNalUnit::inspect_slice(input).tree;
    assert_eq!(tree.ebsp_escapes, [9, 12, 15, 18]);
    for (path, label) in [
        ("sps_chroma_format_idc", "4:2:0"),
        (
            "gci_three_minus_max_chroma_format_constraint_idc",
            "Unconstrained",
        ),
    ] {
        assert_eq!(
            tree.find_by_path(path).unwrap().value_info().unwrap().label,
            label
        );
    }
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
fn embedded_picture_header_must_agree_with_the_gdr_nal_type() {
    for (raw, field, bit) in [
        (&[0, 0x51, 0xc4, 0x80][..], "ph_gdr_pic_flag", 3),
        (&[0, 0x41, 0xd4, 0x80], "ph_gdr_pic_flag", 3),
        (&[0, 0x51, 0x88, 0x80], "ph_gdr_or_irap_pic_flag", 1),
    ] {
        let trace = VvcNalUnit::inspect_slice(raw);
        for result in [VvcNalUnit::decode_exact(raw), trace.parsed] {
            assert!(matches!(
                result,
                Err(VvcCodecError::InvalidField { field: name, .. }) if name == field
            ));
        }
        let bad = trace.tree.find_by_path(field).unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(bad.span.start, BitPos::new(2, bit));
        assert_eq!(bad.span.end, BitPos::new(2, bit + 1));
        assert!(
            trace
                .tree
                .diagnostics
                .iter()
                .any(|d| d.node_id == bad.id && d.span == bad.span)
        );
    }
    // A PH not carried in a slice has no known VCL type, and vice versa.
    let embedded = roundtrip(&[0, 0x51, 0xd4, 0x80]);
    let standalone = roundtrip(&[0, 0x99, 0xa8, 0x80]);
    assert_eq!(embedded.picture_header(), standalone.picture_header());
    assert_eq!(
        embedded.picture_header().unwrap().ph_gdr_pic_flag,
        Some(true)
    );
    assert_eq!(roundtrip(&[0, 0x51, 0x40]).picture_header(), None);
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
    assert!(matches!(
        roundtrip(&[0, 0xb9, 42, 1, 7, 0x80]).syntax(),
        VvcSyntax::Sei(sei) if sei.messages.len() == 1 && sei.messages[0].header.kind == 42
    ));
    assert!(VvcNalUnit::decode_exact(&[0, 0xc1, 42, 5, 7, 0x80][..]).is_err());
}

#[test]
fn sei_payload_type_uses_the_vvc_nal_type_and_preserves_reserved_messages() {
    for (header, kind, expected) in [
        (0xc1, 137, "reserved_message"),
        (0xc1, 144, "reserved_message"),
        (0xb9, 6, "reserved_message"),
        (0xc1, 6, "reserved_message"),
        (0xc1, 0, "reserved_message"),
        (0xc1, 1, "reserved_message"),
        (0xb9, 132, "reserved_message"),
        (0xb9, 1, "pic_timing"),
    ] {
        let bytes = Bytes::from(vec![0, 0, 0, 1, 0, header, kind, 1, 0x80, 0x80]);
        let stream = VvcAnnexB::decode_exact(bytes.clone()).unwrap();
        let trace = VvcAnnexB::inspect_bytes(bytes.clone());
        assert_eq!(trace.parsed.unwrap(), stream);
        assert_eq!(stream.encode_to_bytes().unwrap(), bytes);
        assert_coverage(&trace.tree, bytes.len());
        let field = trace.tree.find_by_path("message[0].payload_type").unwrap();
        assert_eq!(field.value, SyntaxValue::UInt(kind.into()));
        assert_eq!(field.meaning.as_deref(), Some(expected));
        assert_eq!(field.span.byte_range(), 6..7);
        assert_eq!(
            trace.tree.node_at_bit(field.span.start),
            BitHit::Node(field.id)
        );
        let raw = trace
            .tree
            .find_by_path("message[0].payload.payload_bytes")
            .unwrap();
        assert_eq!(raw.value, SyntaxValue::BytesRange { start: 8, len: 1 });
        assert!(trace.tree.find_by_path("timing_context").is_none());
    }
}

#[test]
fn prefix_sei_inspects_hdr_and_registered_user_data_with_vvc_sources() {
    let raw = &[
        0, 0xb9, 137, 24, 0, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6, 0, 7, 0, 8, 0, 0x98, 0x96, 0x80, 0,
        0, 0x10, 0, 144, 4, 3, 0xe8, 1, 0x90, 4, 1, 0x22, 0x80,
    ];
    let nal = roundtrip(raw);
    let VvcSyntax::Sei(sei) = nal.syntax() else {
        panic!()
    };
    assert_eq!(sei.messages.len(), 3);
    assert!(matches!(
        sei.messages[0].data,
        codec_h26x::SeiData::MasteringDisplay(_)
    ));
    assert!(matches!(
        sei.messages[1].data,
        codec_h26x::SeiData::ContentLight(_)
    ));
    assert!(matches!(
        sei.messages[2].data,
        codec_h26x::SeiData::Registered(_)
    ));
    let tree = VvcNalUnit::inspect_slice(raw).tree;
    for (field, value, clause) in [
        ("display_primaries[2].display_primaries_y", 6, "8.9.1"),
        ("max_content_light_level", 1000, "8.10.1"),
        ("itu_t_t35_country_code", 0x22, "8.3.1"),
    ] {
        let node = tree.find_by_path(field).unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(value));
        assert!(
            node.semantics()
                .refs()
                .any(|r| { r.spec == &media_standards::H274_V4 && r.clause == Some(clause) })
        );
    }
    for (path, clause) in [
        ("sei_rbsp", "7.3.2.9"),
        ("message[0]", "7.3.6"),
        ("message[0].payload_type", "Annex D.2.1"),
        ("message[0].payload_size", "7.4.7"),
        ("message[0].payload", "Annex D.2.1"),
        ("rbsp_stop_one_bit", "7.4.3.16"),
    ] {
        let node = tree.find_by_path(path).unwrap();
        assert!(
            node.semantics()
                .refs()
                .any(|r| { r.spec == &media_standards::H266_V4 && r.clause == Some(clause) }),
            "{path}"
        );
    }
}

#[test]
fn sei_inspection_preserves_optional_diagnostics_and_validates_past_the_tree_budget() {
    // A complete envelope can contain an incomplete optional HDR interpretation.
    let raw = &[0, 0xb9, 137, 1, 0x80, 144, 4, 3, 0xe8, 1, 0x90, 0x80];
    let report = VvcNalUnit::inspect_slice(raw);
    assert_eq!(
        report.parsed.unwrap(),
        VvcNalUnit::decode_exact(&raw[..]).unwrap()
    );
    let first = report.tree.find_by_path("display_primaries_x").unwrap();
    assert_eq!(first.status, NodeStatus::Truncated);
    assert_eq!(first.span.byte_range(), 4..5);
    let second = report.tree.find_by_path("max_content_light_level").unwrap();
    assert_eq!(second.value, SyntaxValue::UInt(1000));

    // Each complete message records five nodes. The last envelope is truncated.
    let mut bytes = vec![0, 0xc1];
    bytes.extend([42, 1, 0x55].repeat(SyntaxTree::MAX_NODES / 5 + 1));
    bytes.extend([137, 4, 0x80]);
    let plain = VvcNalUnit::decode_exact(&bytes[..]).unwrap_err();
    let traced = VvcNalUnit::inspect_slice(&bytes);
    assert!(traced.tree.output_budget_exhausted);
    assert_eq!(plain.to_string(), traced.parsed.unwrap_err().to_string());
}

#[test]
fn sei_uuid_and_raw_ebsp_share_the_mounted_logical_span() {
    let raw = &[
        0, 0xb9, 5, 16, 0, 0, 3, 1, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 0x80,
    ];
    assert_eq!(roundtrip(raw).payload().as_ref(), &raw[2..]);
    let tree = VvcNalUnit::inspect_slice(raw).tree;
    assert_eq!(tree.ebsp_escapes, [6]);
    for field in ["ebsp_payload", "ebsp_payload.ebsp_payload", "sei_rbsp"] {
        let span = tree.find_by_path(field).unwrap().span;
        assert_eq!(span.byte_range(), 2..22);
        assert_eq!((span.wire_bits(), span.effective_bits), (160, 152));
    }
    let uuid = tree.find_by_path("uuid_iso_iec_11578").unwrap();
    assert_eq!(uuid.span.byte_range(), 4..21);
    assert_eq!(
        (uuid.span.wire_bits(), uuid.span.effective_bits),
        (136, 128)
    );
    assert_eq!(
        uuid.value,
        SyntaxValue::Text("00000105-0708-090a-0b0c-0d0e0f101112".into())
    );
    assert_eq!(
        tree.node_at_bit(BitPos::new(6, 0)),
        BitHit::EmulationPreventionByte {
            byte: 6,
            enclosing_node: Some(uuid.id)
        }
    );
    assert!(
        uuid.semantics()
            .refs()
            .any(|r| { r.spec == &media_standards::H274_V4 && r.clause == Some("8.4.1") })
    );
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
fn prefixes_require_a_stop_bit_after_the_last_decoded_field() {
    // VTM 24 PPS truncated just after 128x96: the sole remaining bit is zero.
    let pps = &[0, 0x81, 0, 0, 0x20, 0x40, 0xc2][..];
    for (raw, remaining) in [
        (pps, 1),
        (&[0, 0x61, 0x20], 5),  // The last one is opi_extension_flag.
        (&[0, 1, 0, 0, 3], 15), // A terminal escape is not an RBSP bit.
    ] {
        let trace = VvcNalUnit::inspect_slice(raw);
        for result in [VvcNalUnit::decode_exact(raw), trace.parsed] {
            assert!(matches!(
                result,
                Err(VvcCodecError::Wire(WireCodecError::UnexpectedEof {
                    needed: 1,
                    remaining: 0,
                    unit: "bits",
                    ..
                }))
            ));
        }
        let tail = trace.tree.find_by_path("unparsed_rbsp_bits").unwrap();
        assert_eq!(tail.span.effective_bits, remaining);
        assert_eq!(tail.span.end, BitPos::from_byte(raw.len()));
        let stop = trace.tree.find_by_path("rbsp_stop_one_bit").unwrap();
        assert_eq!(stop.status, NodeStatus::Truncated);
        assert_eq!(stop.span.start, tail.span.end);
        assert_eq!(stop.span.end, tail.span.end);
        assert!(
            trace
                .tree
                .diagnostics
                .iter()
                .any(|d| d.node_id == stop.id && d.span == stop.span)
        );
    }
    // A stop bit can be the very first bit of the suffix.
    assert_eq!(roundtrip(&[0, 0x61, 0x30]).unparsed_rbsp_bits(), 5);
    assert_eq!(roundtrip(&[0, 1, 0x40, 0, 0, 3]).unparsed_rbsp_bits(), 23);
}

#[test]
fn incomplete_annex_b_prefix_is_truncated_at_the_available_source_bytes() {
    let path = "byte_stream_nal_unit[0].start_code_prefix_one_3bytes";
    for len in 0usize..=6 {
        let bytes = Bytes::from_static(&[0; 6]).slice(..len);
        let trace = VvcAnnexB::inspect_bytes(bytes.clone());
        for result in [VvcAnnexB::decode_exact(bytes), trace.parsed] {
            assert!(matches!(
                result,
                Err(VvcCodecError::Wire(WireCodecError::UnexpectedEof {
                    needed: 3, remaining, unit: "bytes", ..
                })) if remaining == len.min(2)
            ));
        }
        let prefix = trace.tree.find_by_path(path).unwrap();
        assert_eq!(prefix.status, NodeStatus::Truncated);
        assert_eq!(prefix.span.byte_range(), len.saturating_sub(2)..len);
        assert!(
            trace
                .tree
                .diagnostics
                .iter()
                .any(|d| d.node_id == prefix.id && d.span == prefix.span)
        );
        if len >= 3 {
            let zero = trace.tree.find_by_path("zero_byte").unwrap();
            assert_eq!(zero.span.byte_range(), len - 3..len - 2);
        }
    }
    for raw in [&[0x7f][..], &[0, 2], &[0, 0, 0, 0, 2]] {
        let trace = VvcAnnexB::inspect_bytes(Bytes::copy_from_slice(raw));
        for result in [VvcAnnexB::decode_exact(raw), trace.parsed] {
            assert!(matches!(
                result,
                Err(VvcCodecError::AnnexB { offset, .. }) if offset == raw.len() - 1
            ));
        }
        let bad = trace.tree.find_by_path(path).unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(
            bad.span.byte_range(),
            raw.len().saturating_sub(3)..raw.len()
        );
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
    for (path, domain) in [
        ("leading_zero_8bits", ValueDomain::Reserved),
        ("zero_byte", ValueDomain::Fixed),
        ("start_code_prefix_one_3bytes", ValueDomain::Fixed),
        ("byte_stream_nal_unit[0].nal", ValueDomain::Structure),
        ("nal.ebsp_payload", ValueDomain::Structure),
        ("nalu_header.nuh_layer_id", ValueDomain::Identifier),
        ("trailing_zero_8bits", ValueDomain::Reserved),
    ] {
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.desc.semantics.domain, Some(domain), "{path}");
    }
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
fn annex_b_diagnostics_preserve_offsets_and_distinguish_framing_errors() {
    use yams_diagnostics::{Diagnostic, reason};

    // The AUD is valid. The following SPS lacks its required zero_byte.
    let missing_zero = [&[0, 0, 0, 1][..], AUD, &[0, 0, 1], SPS].concat();
    for (data, offset, span, message, label) in [
        (
            &[0, 0, 2][..],
            2usize,
            0..3,
            "expected a start code",
            "expected_start_code",
        ),
        (
            &[0, 0, 0, 1][..],
            4,
            4..4,
            "empty NAL unit",
            "empty_nal_unit",
        ),
        (
            missing_zero.as_slice(),
            7,
            7..10,
            "missing required zero_byte",
            "missing_required_zero_byte",
        ),
    ] {
        let trace = VvcAnnexB::inspect_bytes(Bytes::copy_from_slice(data));
        let plain = VvcAnnexB::decode_exact(data).unwrap_err();
        let display = format!("invalid VVC Annex B framing at byte {offset}: {message}");
        assert!(
            trace
                .tree
                .diagnostics
                .iter()
                .any(|d| d.span.byte_range() == span && d.message == display)
        );
        for error in [plain, trace.parsed.unwrap_err()] {
            assert!(matches!(error, VvcCodecError::AnnexB { offset: at, reason }
                if at == offset && reason == message));
            assert_eq!(error.to_string(), display);
            let diagnostic = error.diagnostic().unwrap();
            assert!(!diagnostic.truncated());
            assert_eq!(diagnostic, reason!("vvc.annex_b", offset, reason = label));
        }
    }
}

#[test]
fn annex_b_diagnostics_omit_unreviewed_reasons_even_when_they_are_valid_labels() {
    use yams_diagnostics::{Diagnostic, reason};

    for reason in ["private_token", "private text with spaces"] {
        let error = VvcCodecError::AnnexB { offset: 7, reason };
        let diagnostic = error.diagnostic().unwrap();
        assert!(!diagnostic.truncated());
        assert_eq!(diagnostic, reason!("vvc.annex_b", offset = 7usize));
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
    let au =
        VvcAccessUnit::try_new(None, full.units().iter().map(|u| u.nal.clone()).collect()).unwrap();
    assert!(au.is_random_access());
    assert_eq!((au.config().width(), au.config().height()), (64, 64));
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
    // A future header with an AUD type code cannot start an AU.
    let discarded = Bytes::from_static(&[0, 0, 1, 0x40, 0xa1, 0x80]);
    let report = VvcAnnexB::inspect_fragment(discarded, false);
    assert!(report.parsed.unwrap().units()[0].nal.must_discard());
    assert_eq!(
        report
            .tree
            .find_by_path("discarded_payload")
            .unwrap()
            .span
            .byte_range(),
        5..6
    );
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
