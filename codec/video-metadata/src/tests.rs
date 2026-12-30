use wire_codec::{
    BitHit, BitPos, MsbBitReader, NodeStatus, SyntaxTree, SyntaxValue,
    ebsp::rbsp_vec_to_ebsp_bytes, inspect_rbsp,
};

use super::*;

// Independently packed ST 2094-40. One window, two distribution entries,
// two Bezier anchors and saturation mapping. Also checked with FFprobe.
const HDR: &[u8] = &[
    0xb5, 0x00, 0x3c, 0x00, 0x01, 0x04, 0x01, 0x40, 0x00, 0x1f, 0x41, 0x86, 0xa0, 0x9c, 0x40, 0x3a,
    0x98, 0x13, 0x88, 0x08, 0x28, 0x2e, 0xe2, 0xfa, 0x71, 0x00, 0x40, 0x4c, 0x80, 0xe1, 0x08, 0xc8,
    0x96, 0x24, 0x00,
];
const MULTI: &[u8] = &[
    0xb5, 0x00, 0x3c, 0x00, 0x01, 0x04, 0x01, 0x80, 0x00, 0x00, 0x00, 0x40, 0x00, 0x80, 0x00, 0xc0,
    0x01, 0x00, 0x01, 0x43, 0x00, 0x00, 0xc0, 0x01, 0x00, 0x01, 0x60, 0x00, 0x3e, 0x82, 0x21, 0x00,
    0x91, 0x80, 0x24, 0x40, 0x11, 0x80, 0x08, 0x20, 0x03, 0x78, 0xcb, 0x3a, 0x98, 0x02, 0xc0, 0x09,
    0x10, 0x04, 0x60, 0x02, 0x08, 0x00, 0xde, 0x32, 0xce, 0xa6, 0x00, 0xb4, 0x42, 0x01, 0x23, 0x99,
    0x00, 0xa6, 0x88, 0x4f, 0x3e, 0x64, 0x02, 0x9a, 0x21, 0x3c, 0xf0,
];

fn inspect(bytes: &[u8]) -> SyntaxTree {
    let mut plain = MsbBitReader::new(bytes);
    let value = registered(&mut plain);
    let escaped = rbsp_vec_to_ebsp_bytes(bytes.to_vec());
    let report = inspect_rbsp(RegisteredData::SCHEMA.root, &escaped, |c| registered(c));
    match (&value, &report.parsed) {
        (Ok(a), Ok(b)) => assert_eq!(a, b),
        (Err(a), Err(b)) => assert_eq!(std::mem::discriminant(a), std::mem::discriminant(b)),
        other => panic!("cursor disagreement {other:?}"),
    }
    report.tree
}

fn continuous(tree: &SyntaxTree) {
    for node in &tree.nodes {
        let children = tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(node.id))
            .collect::<Vec<_>>();
        if children.is_empty() {
            assert!(matches!(tree.node_at_bit(node.span.start), BitHit::Node(id) if id == node.id));
        } else {
            let mut end = node.span.start;
            let mut bits = 0;
            for child in children {
                while end.bit == 0 && tree.ebsp_escapes.contains(&end.byte) {
                    end.byte += 1;
                }
                assert_eq!(child.span.start, end, "{}", child.name());
                end = child.span.end;
                bits += child.span.effective_bits;
            }
            assert_eq!(node.span.end, end);
            assert_eq!(node.span.effective_bits, bits);
        }
    }
}

#[test]
fn dynamic_windows_keep_their_indices_units_bit_positions_and_escapes() {
    for bytes in [HDR, MULTI] {
        let tree = inspect(bytes);
        assert!(
            tree.coverage().root_ok && !tree.is_partial() && tree.diagnostics.is_empty(),
            "{tree}"
        );
        assert_eq!(
            tree.root().unwrap().span.effective_bits,
            bytes.len() as u32 * 8
        );
        continuous(&tree);
        let windows = tree.find_by_path("hdr10_plus.num_windows").unwrap();
        assert_eq!(windows.span.start, BitPos::new(7, 0));
        assert_eq!(windows.span.effective_bits, 2);
        if bytes == HDR {
            for (name, value) in [
                ("targeted_system_display_maximum_luminance", 1000),
                ("statistics[0].maxscl[0].maximum", 50000),
                ("statistics[0].maxscl[2].maximum", 30000),
                ("statistics[0].average_maxrgb", 20000),
                ("distribution[1].distribution_maxrgb_percentages", 95),
                ("mapping[0].knee_point_x", 800),
                ("mapping[0].knee_point_y", 900),
                ("bezier_curve_anchors[1].anchor", 600),
                ("color_saturation_weight", 8),
            ] {
                assert_eq!(
                    tree.find_by_path(name).unwrap().value,
                    SyntaxValue::UInt(value),
                    "{name}"
                );
            }
            let knee = tree.find_by_path("knee_point_x").unwrap();
            assert_eq!(knee.unit(), Some("1/4095"));
            for (spec, clause) in [
                (&media_standards::CTA_861_H, "Annex S.2"),
                (&media_standards::SMPTE_ST_2094_40_2020, "8.7.2"),
            ] {
                assert!(
                    knee.semantics()
                        .refs()
                        .any(|r| r.spec == spec && r.clause == Some(clause))
                );
            }
        } else {
            assert!(!tree.ebsp_escapes.is_empty());
            assert_eq!(windows.value, SyntaxValue::UInt(2));
            for grid in [
                "targeted_system_display_actual_peak_luminance",
                "mastering_display_actual_peak_luminance",
            ] {
                let path = format!("{grid}.row[1].column[1].peak_luminance");
                assert_eq!(
                    tree.find_by_path(&path).unwrap().value,
                    SyntaxValue::UInt(3)
                );
            }
            assert_eq!(
                tree.find_by_path("mapping[1].color_saturation_weight")
                    .unwrap()
                    .value,
                SyntaxValue::UInt(15)
            );
        }
    }
}

#[test]
fn known_applications_are_bounded_and_future_versions_do_not_use_the_v1_layout() {
    for end in 0..HDR.len() {
        let tree = inspect(&HDR[..end]);
        assert_eq!(tree.root().unwrap().status, NodeStatus::Truncated, "{end}");
        assert!(
            tree.diagnostics
                .iter()
                .all(|d| d.span.end <= BitPos::from_byte(end))
        );
    }
    let mut invalid = HDR.to_vec();
    invalid[7] = 0;
    let bad = inspect(&invalid);
    assert_eq!(
        bad.find_by_path("num_windows").unwrap().status,
        NodeStatus::Invalid
    );
    invalid[6] = 2;
    let future = inspect(&invalid);
    assert!(future.diagnostics.is_empty() && future.find_by_path("num_windows").is_none());
    let mut plain = MsbBitReader::new(&invalid);
    let future = registered(&mut plain).unwrap();
    assert!(matches!(
        future.provider.unwrap().data,
        ProviderData::Cta(Cta {
            hdr10_plus: Some(hdr10plus::Application4::Future {
                application_version: 2
            }),
            ..
        })
    ));
    assert_eq!(plain.position_bits(), 7 * 8);
    let mut bad_grid = MULTI.to_vec();
    bad_grid[30] &= 0x0f;
    assert_eq!(
        inspect(&bad_grid).find_by_path("num_rows").unwrap().status,
        NodeStatus::Invalid
    );
    let mut bad_padding = HDR.to_vec();
    *bad_padding.last_mut().unwrap() |= 1;
    let tree = inspect(&bad_padding);
    assert!(
        tree.nodes
            .iter()
            .any(|n| n.name() == "alignment_zero_bit" && n.status == NodeStatus::Invalid)
    );
}

const EMDF: [u8; 22] = [
    0xb5, 0, 0x3b, 0, 0, 8, 0, 0x37, 0xcd, 8, 0x21, 0, 0x80, 0x90, 0x84, 0, 0, 0, 0x18, 0, 0x20, 7,
];

#[test]
fn emdf_rejects_the_whole_integer_or_the_offending_continuation_bit() {
    let mut zero = EMDF;
    zero[10] = 0x20;
    assert!(matches!(
        registered(&mut MsbBitReader::new(&zero)),
        Err(WireCodecError::ValueOutOfRange {
            value: 0,
            min: 6,
            max: 512
        })
    ));
    let tree = inspect(&zero);
    let size = tree.find_by_path("emdf_payload_size").unwrap();
    assert_eq!(size.status, NodeStatus::Invalid);
    assert_eq!(
        (size.span.start, size.span.end),
        (BitPos::new(10, 3), BitPos::new(11, 4))
    );
    for field in ["value", "read_more"] {
        let node = tree
            .find_by_path(&format!("emdf_payload_size.group[0].{field}"))
            .unwrap();
        assert_eq!(node.status, NodeStatus::Ok);
    }
    assert!(
        tree.diagnostics
            .iter()
            .any(|d| d.node_id == size.id && d.span == size.span)
    );

    let mut id = EMDF;
    id[9] ^= 8;
    assert!(matches!(
        registered(&mut MsbBitReader::new(&id)),
        Err(WireCodecError::ValueOutOfRange {
            value: 224,
            min: 225,
            max: 225
        })
    ));
    let tree = inspect(&id);
    let field = tree.find_by_path("emdf_payload_id_ext").unwrap();
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(
        (field.span.start, field.span.end),
        (BitPos::new(8, 2), BitPos::new(9, 6))
    );
    for group in 0..=1 {
        let flag = tree
            .find_by_path(&format!("emdf_payload_id_ext.group[{group}].read_more"))
            .unwrap();
        assert_eq!(flag.status, NodeStatus::Ok);
    }

    let mut continuation = EMDF;
    continuation[9] |= 4;
    let tree = inspect(&continuation);
    let flag = tree
        .find_by_path("emdf_payload_id_ext.group[1].read_more")
        .unwrap();
    assert_eq!(flag.status, NodeStatus::Invalid);
    assert_eq!(
        (flag.span.start, flag.span.end),
        (BitPos::new(9, 5), BitPos::new(9, 6))
    );
    assert!(
        tree.diagnostics
            .iter()
            .any(|d| d.node_id == flag.id && d.span == flag.span)
    );
}

#[test]
fn emdf_and_escaped_nalu_share_the_header_but_keep_their_own_bit_domains() {
    // Same synthetic RPU in an unaligned EMDF payload and an escaped NAL.
    let t35 = EMDF;
    let nalu = [0x19, 8, 9, 8, 0x40, 0, 0, 3, 1, 0x80];
    let header = dovi::RpuHeader::Vdr(dovi::VdrHeader {
        rpu_format: 18,
        vdr_rpu_profile: 1,
        vdr_rpu_level: 0,
        vdr_seq_info_present_flag: true,
    });
    let nal = dovi::inspect_nalu(&nalu);
    assert_eq!(nal.parsed.unwrap(), header);
    assert_eq!(dovi::decode_nalu(&nalu).unwrap(), header);
    let data = registered(&mut MsbBitReader::new(&t35)).unwrap();
    let ProviderData::Dolby(dolby) = data.provider.unwrap().data else {
        panic!()
    };
    assert_eq!(dolby.dolby_provider_code, DOLBY_EMDF);
    let envelope = dolby.dolby_vision.unwrap();
    assert_eq!(envelope.rpu, header);
    assert_eq!(envelope.emdf_payload_size, 8);
    let emdf = inspect(&t35);
    // The wire name is shared, the code space and field widths are not.
    let hdr = inspect(HDR);
    let code = |tree: &SyntaxTree| {
        let node = tree.find_by_path("provider_oriented_code").unwrap();
        (node.semantics().field, node.span.effective_bits)
    };
    let (hdr_code, hdr_width) = code(&hdr);
    let (dolby_code, dolby_width) = code(&emdf);
    assert_eq!((hdr_width, dolby_width), (16, 32));
    assert_ne!(hdr_code.key, dolby_code.key);
    let hdr_table = hdr_code.semantics.values.unwrap();
    let dolby_table = dolby_code.semantics.values.unwrap();
    assert_eq!(hdr_table.lookup(1).unwrap().label, "DynamicMetadata");
    assert_eq!(dolby_table.lookup(0x800).unwrap().label, "DolbyVisionEMDF");
    assert!(hdr_table.lookup(0x800).is_none());
    assert!(dolby_table.lookup(1).is_none());
    for (field, expected) in [
        (hdr_code, &media_standards::CTA_861_H),
        (dolby_code, &media_standards::DOVI_AV1_3_5),
    ] {
        let semantics = field.resolve(None);
        let mut refs = semantics.refs().map(|r| r.spec);
        assert_eq!(refs.next(), Some(expected));
        assert!(refs.all(|spec| spec == expected));
    }
    for tree in [&emdf, &nal.tree] {
        for (field, label) in [
            ("rpu_type", "VDR"),
            ("rpu_format", "VDR format 18"),
            ("vdr_rpu_profile", "VDR profile 1"),
            ("vdr_rpu_level", "VDR level 0"),
        ] {
            assert_eq!(
                tree.find_by_path(field)
                    .unwrap()
                    .value_info()
                    .unwrap()
                    .label,
                label
            );
        }
        let field = tree.find_by_path("vdr_rpu_profile").unwrap();
        assert_eq!(field.role(), wire_codec::FieldRole::Stored);
        let source = field.semantics().refs().next().unwrap().spec;
        assert_eq!(source, &media_standards::DOVI_RPU_HEADER_3_5);
        assert_eq!(
            source.kind,
            wire_codec::DocumentKind::ReferenceImplementation
        );
        assert_eq!(tree.coverage().opaque_ranges, 1);
        assert!(tree.coverage().root_ok && tree.diagnostics.is_empty());
        continuous(tree);
        let rest = tree.find_by_path("rpu_payload_and_trailer").unwrap();
        assert!(rest.is_opaque() && rest.span.has_emulation_prevention());
        assert_eq!(rest.span.effective_bits, 8 * 8 - 26);
    }
    assert_eq!(nal.tree.ebsp_escapes, vec![7]);
    assert!(matches!(
        nal.tree.node_at_bit(BitPos::new(7, 0)),
        BitHit::EmulationPreventionByte { byte: 7, .. }
    ));
    assert_eq!(
        emdf.find_by_path("next_payload_id").unwrap().span.start,
        BitPos::new(20, 4)
    );
    for end in 0..t35.len() {
        assert_eq!(
            inspect(&t35[..end]).root().unwrap().status,
            NodeStatus::Truncated,
            "{end}"
        );
    }
    for end in 0..5 {
        assert!(dovi::decode_nalu(&nalu[..end]).is_err());
        assert_eq!(
            dovi::inspect_nalu(&nalu[..end]).tree.root().unwrap().status,
            NodeStatus::Truncated
        );
    }
}

#[test]
fn registered_captions_preserve_flags_and_invalid_constructs_without_consuming_the_tail() {
    let bytes = [
        0xb5, 0, 0x31, b'G', b'A', b'9', b'4', 3, 0xe2, 0xff, 0xfc, 0x94, 0x2c, 0xfb, 0x30, 0xa1,
        0xff, 0x88,
    ];
    let mut plain = MsbBitReader::new(&bytes);
    let data = registered(&mut plain).unwrap();
    assert_eq!(plain.position_bits(), 17 * 8);
    assert_eq!(data.itu_t_t35_country_code, 0xb5);
    assert_eq!(data.itu_t_t35_country_code_extension_byte, None);
    let provider = data.provider.unwrap();
    assert_eq!(provider.itu_t_t35_provider_code, 0x31);
    let ProviderData::Atsc(atsc) = provider.data else {
        panic!()
    };
    assert_eq!(atsc.user_identifier, u32::from_be_bytes(*b"GA94"));
    assert_eq!(atsc.user_data_type_code, Some(3));
    let cc = atsc.cc_data.unwrap();
    assert!(cc.reserved && cc.process_cc_data_flag && cc.additional_data_flag);
    assert_eq!(cc.reserved_byte, 0xff);
    assert_eq!(
        cc.cc_construct,
        [
            CaptionConstruct {
                cc_valid: true,
                cc_type: CaptionType::NtscField1,
                cc_data_1: 0x94,
                cc_data_2: 0x2c
            },
            CaptionConstruct {
                cc_valid: false,
                cc_type: CaptionType::DtvccPacketStart,
                cc_data_1: 0x30,
                cc_data_2: 0xa1
            },
        ]
    );
    let tree = inspect(&bytes[..17]);
    continuous(&tree);
    let kind = tree
        .find_by_path("cc_data.cc_construct[1].cc_type")
        .unwrap();
    assert_eq!(kind.role(), wire_codec::FieldRole::Stored);
    assert_eq!(kind.span.start, BitPos::new(13, 6));
    assert_eq!(kind.value_info().unwrap().label, "DtvccPacketStart");
    assert_eq!(
        tree.find_by_path("user_data_type_code")
            .unwrap()
            .value_info()
            .unwrap()
            .label,
        "cc_data"
    );
    assert_eq!(kind.span.effective_bits, 2);
    assert_eq!(tree.node_at_bit(kind.span.start), BitHit::Node(kind.id));
    assert_eq!(
        tree.find_by_path("cc_count").unwrap().role(),
        wire_codec::FieldRole::Transient
    );
    for end in 0..17 {
        let partial = inspect(&bytes[..end]);
        assert_eq!(
            partial.root().unwrap().status,
            NodeStatus::Truncated,
            "{end}"
        );
    }
    let mut bad = bytes;
    bad[13] &= 0x7f;
    let tree = inspect(&bad);
    assert_eq!(
        tree.find_by_path("cc_construct[1].marker_bits")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
}

#[test]
fn t35_tables_separate_country_extension_and_us_registration_spaces() {
    use wire_codec::{ValueKey, ValueStatus};

    for (code, label) in [
        (0, "Japan"),
        (0x26, "China"),
        (0x71, "Mauritania"),
        (0xb5, "United States"),
        (0xc4, "Zimbabwe"),
    ] {
        let tree = inspect(&[code]);
        let node = tree.find_by_path("itu_t_t35_country_code").unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(code.into()));
        let info = node.value_info().unwrap();
        assert_eq!(
            (info.key, info.label),
            (ValueKey::Exact(code.into()), label)
        );
        assert_eq!(info.status, ValueStatus::Assigned);
    }

    let extension = "itu_t_t35_country_code_extension_byte";
    let tree = inspect(&[0xff, 0xff]);
    let escape = tree.find_by_path("itu_t_t35_country_code").unwrap();
    assert_eq!(escape.value_info().unwrap().label, "Extension");
    let extra = tree.find_by_path(extension).unwrap();
    assert_eq!(extra.span.byte_range(), 1..2);
    assert_eq!(extra.value_info().unwrap().status, ValueStatus::Reserved);
    for table in [CountryCode::TABLE, CountryExtension::TABLE] {
        assert_eq!(table.lookup(0xcf).unwrap().status, ValueStatus::Unassigned);
        assert!(table.lookup(0xd0).is_none());
        assert!(table.lookup(0xfe).is_none());
    }
    assert_eq!(
        CountryExtension::TABLE.lookup(0).unwrap().status,
        ValueStatus::Unassigned
    );
    for (raw, name) in [
        (&[0xff][..], extension),
        (&[0xb5, 0][..], "itu_t_t35_provider_code"),
    ] {
        let tree = inspect(raw);
        let partial = tree.find_by_path(name).unwrap();
        assert_eq!(partial.status, NodeStatus::Truncated);
        assert!(partial.value_info().is_none());
    }

    let provider = "itu_t_t35_provider_code";
    for (raw, expected) in [
        (&[0xb5, 0, 0x31][..], "ATSC"),
        (&EMDF[..], "Dolby"),
        (HDR, "HDR10+ provider"),
    ] {
        let tree = inspect(raw);
        let entry = tree.find_by_path(provider).unwrap().value_info().unwrap();
        assert_eq!(entry.label, expected);
    }
    // A recognised provider alone does not identify the application.
    let other = inspect(&[0xb5, 0, 0x3c, 0, 1, 0xff]);
    assert_eq!(
        other
            .find_by_path(provider)
            .unwrap()
            .value_info()
            .unwrap()
            .label,
        "HDR10+ provider"
    );
    assert!(
        other
            .find_by_path("application_identifier")
            .unwrap()
            .value_info()
            .is_none()
    );
    assert!(other.find_by_path("hdr10_plus").is_none());
    let unknown = inspect(&[0xb5, 0xfe, 0x43]);
    assert!(
        unknown
            .find_by_path(provider)
            .unwrap()
            .value_info()
            .is_none()
    );
    let bars = inspect(&[0xb5, 0, 0x31, b'G', b'A', b'9', b'4', 6]);
    assert_eq!(
        bars.find_by_path("user_identifier")
            .unwrap()
            .value_info()
            .unwrap()
            .label,
        "GA94"
    );
    assert_eq!(
        bars.find_by_path("user_data_type_code")
            .unwrap()
            .value_info()
            .unwrap()
            .label,
        "bar_data"
    );
}

#[test]
fn identifiers_survive_unknown_providers_and_partially_known_applications() {
    let mut extension = MsbBitReader::new(&[0xff, 0x15, 0xb5]);
    let data = registered(&mut extension).unwrap();
    assert_eq!(data.itu_t_t35_country_code_extension_byte, Some(0x15));
    assert!(data.provider.is_none());
    assert_eq!(extension.position_bits(), 16);
    let mut unknown = MsbBitReader::new(&[0xb5, 0xfe, 0x43, 1]);
    let data = registered(&mut unknown).unwrap().provider.unwrap();
    assert_eq!(data.itu_t_t35_provider_code, 0xfe43);
    assert_eq!(data.data, ProviderData::Unknown);
    assert_eq!(unknown.position_bits(), 24);
    let mut atsc = MsbBitReader::new(&[0xb5, 0, 0x31, b'G', b'A', b'9', b'5', 3]);
    let data = registered(&mut atsc).unwrap().provider.unwrap();
    assert_eq!(
        data.data,
        ProviderData::Atsc(Atsc {
            user_identifier: u32::from_be_bytes(*b"GA95"),
            user_data_type_code: None,
            cc_data: None
        })
    );
    assert_eq!(atsc.position_bits(), 56);
}

#[test]
fn hdr_metadata_joins_the_three_runs_by_window_index() {
    fn parse(bytes: &[u8]) -> Hdr10Plus {
        let data = registered(&mut MsbBitReader::new(bytes)).unwrap();
        let ProviderData::Cta(Cta {
            hdr_provider_code: 1,
            application_identifier: Some(4),
            hdr10_plus: Some(hdr10plus::Application4::Known(hdr)),
        }) = data.provider.unwrap().data
        else {
            panic!()
        };
        hdr
    }
    let hdr = parse(HDR);
    assert_eq!(hdr.application_version, 1);
    assert_eq!(hdr.windows.len(), 1);
    assert_eq!(hdr.targeted_system_display_maximum_luminance, 1000);
    assert!(hdr.targeted_system_display_actual_peak_luminance.is_none());
    let first = &hdr.windows[0];
    assert_eq!(first.window, None);
    assert_eq!(
        first.statistics.maxscl.map(|v| v.maximum),
        [50000, 40000, 30000]
    );
    assert_eq!(first.statistics.average_maxrgb, 20000);
    assert_eq!(
        first.statistics.distribution[1].distribution_maxrgb_percentages,
        95
    );
    let curve = first.mapping.tone_mapping.as_ref().unwrap();
    assert_eq!((curve.knee_point_x, curve.knee_point_y), (800, 900));
    assert_eq!(curve.bezier_curve_anchors[1].anchor, 600);
    assert_eq!(first.mapping.color_saturation_weight, Some(8));
    let multi = parse(MULTI);
    assert_eq!(multi.windows.len(), 2);
    assert_eq!(multi.windows[0].window, None);
    let window = multi.windows[1].window.unwrap();
    assert_eq!(window.window_upper_left_corner_y, 1);
    assert_eq!(window.window_lower_right_corner_x, 2);
    assert_eq!(window.center_of_ellipse_y, 5);
    assert_eq!(multi.windows[1].mapping.color_saturation_weight, Some(15));
    for grid in [
        multi.targeted_system_display_actual_peak_luminance,
        multi.mastering_display_actual_peak_luminance,
    ] {
        let rows = grid.unwrap().row;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].column[1].peak_luminance, 3);
    }
    let tree = inspect(MULTI);
    assert_eq!(
        tree.find_by_path("application_identifier")
            .unwrap()
            .value_info()
            .unwrap()
            .label,
        "HDR10+"
    );
    let version = tree.find_by_path("application_version").unwrap();
    assert_eq!(version.value_info().unwrap().label, "Version 1");
    let overlap = tree
        .find_by_path("window[1].overlap_process_option")
        .unwrap();
    assert_eq!(overlap.value_info().unwrap().label, "Layering");
    let mut future = HDR[..7].to_vec();
    future[6] = 2;
    let future = inspect(&future);
    assert!(
        future
            .find_by_path("application_version")
            .unwrap()
            .value_info()
            .is_none()
    );
    assert!(future.find_by_path("num_windows").is_none());
    for name in [
        "window[1].center_of_ellipse_y",
        "statistics[1].average_maxrgb",
        "mapping[1].color_saturation_weight",
    ] {
        assert_eq!(
            tree.find_by_path(name).unwrap().role(),
            wire_codec::FieldRole::Stored
        );
    }
    for end in 0..MULTI.len() {
        assert_eq!(
            inspect(&MULTI[..end]).root().unwrap().status,
            NodeStatus::Truncated,
            "{end}"
        );
    }
}
