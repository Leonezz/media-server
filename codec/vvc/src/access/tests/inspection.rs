use super::*;
use crate::annexb::VvcInspectedAnnexB;
use wire_codec::WireEncode;

fn picture(config: &VvcConfig) -> VvcNalContext<'_> {
    VvcNalContext::Picture {
        config,
        picture_header: None,
    }
}

#[test]
fn annex_b_defers_au_start_validation_to_the_picture_that_proves_it() {
    let nals = vtm();
    let config = VvcConfig::try_from_active_parameter_sets(&nals[1..5]).unwrap();
    let resolved = picture(&config);
    // Replace the second AUD by either no prefix or an application prefix.
    // Its first VCL embeds a PH in the same layer as the preceding VCL.
    for extra in [&[][..], &[0, 0, 1, 0, 0xe1, 0x80]] {
        let bad = Bytes::from([&VTM[..364], extra, &VTM[371..]].concat());
        let good = Bytes::from([&VTM[..364], &[0], extra, &VTM[371..]].concat());
        let ordinary = VvcAnnexB::decode_exact(good.clone()).unwrap();
        assert_eq!(ordinary.encode_to_bytes().unwrap(), good);
        let full = VvcInspectedAnnexB::inspect_fragment(good.clone(), true, |_, _| resolved);
        assert!(full.parsed.is_ok());
        assert_coverage(&full.tree, good.len());
        let basic = VvcAnnexB::inspect_bytes(bad.clone());
        let full = VvcInspectedAnnexB::inspect_fragment(bad.clone(), true, |_, _| resolved);
        for err in [
            VvcAnnexB::decode_exact(bad).unwrap_err(),
            basic.parsed.unwrap_err(),
            full.parsed.unwrap_err(),
        ] {
            assert!(matches!(err, VvcCodecError::AnnexB { offset: 364, .. }));
        }
        for tree in [basic.tree, full.tree] {
            let path = "byte_stream_nal_unit[7].start_code_prefix_one_3bytes";
            let field = tree.find_by_path(path).unwrap();
            assert_eq!(field.status, NodeStatus::Invalid);
            assert_eq!(field.span.byte_range(), 364..367);
            assert_eq!(tree.node_at_bit(field.span.start), BitHit::Node(field.id));
            assert!(tree.diagnostics.iter().any(|d| d.node_id == field.id));
        }
    }
}

#[test]
fn annex_b_prefix_between_slices_and_a_higher_layer_need_no_extra_zero() {
    let units = two_slices();
    let mut raw = Vec::new();
    for (i, nal) in units.iter().enumerate() {
        if i == 4 {
            raw.extend_from_slice(&[0, 0, 1, 0, 0xe9, 0x80]);
        }
        if i < 2 {
            raw.push(0);
        }
        raw.extend_from_slice(&[0, 0, 1]);
        raw.extend_from_slice(&nal.encode_to_bytes().unwrap());
    }
    let first = VvcAnnexB::decode_exact(raw.as_slice()).unwrap();
    let grid = first.units().iter().map(|u| u.nal.clone()).collect();
    let au = VvcAccessUnit::try_new(None, grid).unwrap();
    assert_eq!(au.slices().len(), 2);
    // A separate PH for the next picture in the same layer proves a
    // boundary. A higher layer alone would require a POC comparison.
    let offset = raw.len();
    raw.extend_from_slice(&[0, 0, 1]);
    raw.extend_from_slice(&units[2].encode_to_bytes().unwrap());
    assert!(matches!(
        VvcAnnexB::decode_exact(raw.as_slice()),
        Err(VvcCodecError::AnnexB { offset: actual, .. }) if actual == offset
    ));
    raw[offset + 3] = 1;
    assert!(VvcAnnexB::decode_exact(raw.as_slice()).is_ok());
}

#[test]
fn contextual_inspection_obeys_the_same_layer_and_temporal_bounds_as_assembly() {
    let mut units = two_slices();
    let config = VvcConfig::try_from_active_parameter_sets(&units[..2]).unwrap();
    let original = units[2].clone();
    let mut headers = [original.header(); 2];
    headers[0].nuh_layer_id = VvcLayerId::try_from(1).unwrap();
    headers[1].nuh_temporal_id_plus1 = VvcTemporalIdPlus1::try_from(7).unwrap();
    for header in headers {
        units[2] = VvcNalUnit::try_new(header, original.payload().clone()).unwrap();
        let raw = units[2].encode_to_bytes().unwrap();
        let report = VvcInspectedNal::inspect_bytes_with(raw.clone(), picture(&config));
        let plain =
            VvcInspectedNal::decode_wire_with(&mut ByteReader::from_bytes(raw), picture(&config));
        assert_eq!(
            report.parsed.unwrap_err().to_string(),
            plain.unwrap_err().to_string()
        );
        assert!(report.tree.find_by_path("nal_unit_type").is_some());
        assert!(report.tree.find_by_path("missing_context").is_none());
        assert!(VvcAccessUnit::try_new(None, units.clone()).is_err());
    }
}

#[test]
fn bounded_nals_and_annex_b_use_the_same_active_fields_at_their_own_offsets() {
    let data = Bytes::from_static(VTM);
    let stream = VvcAnnexB::decode_exact(data.clone()).unwrap();
    let config =
        VvcConfig::try_from_active_parameter_sets(stream.units()[1..5].iter().map(|n| &n.nal))
            .unwrap();
    let resolved = picture(&config);
    let full = VvcInspectedAnnexB::inspect_fragment(data.clone(), true, |i, range| {
        assert_eq!(range, stream.units()[i].nal_range);
        resolved
    });
    let units = full.parsed.unwrap().units;
    assert_eq!(units.len(), stream.units().len());
    assert_coverage(&full.tree, data.len());
    for (i, item) in stream.units().iter().enumerate() {
        let raw = data.slice(item.nal_range.clone());
        let ordinary =
            VvcInspectedNal::decode_wire_with(&mut ByteReader::from_bytes(raw.clone()), resolved)
                .unwrap();
        let bare = VvcInspectedNal::inspect_bytes_with(raw.clone(), resolved);
        assert_eq!(ordinary, units[i]);
        assert_eq!(bare.parsed.unwrap(), ordinary);
        assert_coverage(&bare.tree, raw.len());
        let bytes = data.slice(item.packet.clone());
        let prefix = (item.nal_range.start - item.packet.start) as u32;
        let packet = VvcInspectedAnnexB::inspect_fragment(bytes.clone(), i == 0, |_, _| resolved);
        assert_eq!(packet.parsed.unwrap().units, [ordinary]);
        assert_coverage(&packet.tree, bytes.len());
        let field = match i {
            1 => "sps_sao_enabled_flag",
            2 => "pps_cabac_init_present_flag",
            3 | 4 => "aps_extension_flag",
            5 | 8 | 11 => "ph_pic_order_cnt_lsb",
            _ => "nal_unit_type",
        };
        let inner = bare.tree.find_by_path(field).unwrap();
        let outer = packet.tree.find_by_path(field).unwrap();
        assert_eq!(outer.span.start, inner.span.start.shifted_bytes(prefix));
        assert_eq!(outer.span.end, inner.span.end.shifted_bytes(prefix));
        assert_eq!(outer.value, inner.value);
        assert_eq!(outer.span.effective_bits, inner.span.effective_bits);
        assert_eq!(
            packet.tree.node_at_bit(outer.span.start),
            BitHit::Node(outer.id)
        );
        assert!(bare.tree.find_by_path("missing_context").is_none());
    }
    let VvcInspectedSyntax::Slice(sh) = &units[5].syntax else {
        panic!()
    };
    assert_eq!(sh.controls.sh_qp_delta, Some(-6));
    assert_eq!(sh.sh_alf_aps_id_luma, [7]);
    let VvcInspectedSyntax::Slice(sh) = &units[8].syntax else {
        panic!()
    };
    assert_eq!(sh.controls.lists[0].rpl_idx, Some(8));
}

#[test]
fn missing_dependencies_are_zero_width_facts_and_do_not_hide_truncation() {
    let units = two_slices();
    let config = VvcConfig::try_from_active_parameter_sets(&units[..2]).unwrap();
    for (i, expected) in [
        (1, VvcMissingContext::SequenceParameterSet(0)),
        (2, VvcMissingContext::PictureParameterSet(0)),
        (3, VvcMissingContext::PictureHeader),
    ] {
        let data = units[i].encode_to_bytes().unwrap();
        let report = VvcInspectedNal::inspect_bytes_with(data.clone(), VvcNalContext::Unresolved);
        let VvcInspectedSyntax::Basic {
            missing,
            unparsed_rbsp_bits,
            ..
        } = report.parsed.unwrap().syntax
        else {
            panic!()
        };
        assert_eq!(missing, Some(expected));
        assert!(unparsed_rbsp_bits > 0);
        assert_coverage(&report.tree, data.len());
        let reason = report.tree.find_by_path("missing_context").unwrap();
        assert_eq!(
            reason.desc.semantics.citation_policy,
            wire_codec::CitationPolicy::Local
        );
        assert!(reason.semantics().refs().next().is_none());
        assert_eq!(reason.span.wire_bits(), 0);
        assert_eq!(reason.span.start, BitPos::new(data.len() as u32, 0));
    }
    let ph =
        VvcInspectedNal::inspect_bytes_with(units[2].encode_to_bytes().unwrap(), picture(&config));
    let VvcInspectedSyntax::PictureHeader(ph) = ph.parsed.unwrap().syntax else {
        panic!()
    };
    let ctx = VvcNalContext::Picture {
        config: &config,
        picture_header: Some(&ph),
    };
    for (address, nal) in units[3..].iter().enumerate() {
        let raw = nal.encode_to_bytes().unwrap();
        let report = VvcInspectedNal::inspect_bytes_with(raw.clone(), ctx);
        let VvcInspectedSyntax::Slice(sh) = report.parsed.unwrap().syntax else {
            panic!()
        };
        assert_eq!(sh.picture_address(), address as u32);
        assert_coverage(&report.tree, raw.len());
        for cut in 0..raw.len() {
            let mut reader = ByteReader::from_bytes(raw.slice(..cut));
            let plain = VvcInspectedNal::decode_wire_with(&mut reader, ctx);
            let (trace, rest) = VvcInspectedNal::inspect_prefix_with(raw.slice(..cut), ctx);
            assert_eq!(reader.remaining(), rest.len());
            assert_eq!(
                plain.unwrap_err().to_string(),
                trace.parsed.unwrap_err().to_string()
            );
            assert!(trace.tree.find_by_path("missing_context").is_none());
            if cut >= 3 {
                assert!(
                    trace
                        .tree
                        .find_by_path("sh_picture_header_in_slice_header_flag")
                        .is_some()
                );
            }
        }
    }
}

#[test]
fn active_sets_are_exact_and_a_reserved_aps_stays_inspectable() {
    let nals = vtm();
    let cfg = VvcConfig::try_from_active_parameter_sets(&nals[1..5]).unwrap();
    assert_eq!(cfg.aps(), &[nals[4].clone(), nals[3].clone()]);
    let unrelated = edited(&nals[2], |p| p[0] = 4);
    for extra in [&nals[0], &nals[1], &nals[2], &nals[3], &unrelated] {
        assert!(
            VvcConfig::try_from_active_parameter_sets(nals[1..5].iter().chain([extra])).is_err()
        );
    }
    assert!(VvcConfig::try_from_active_parameter_sets([&nals[1]]).is_err());
    let reserved = nal(VvcNaluType::PrefixApsNut, &[0xe0, 0x40]);
    let report =
        VvcInspectedNal::inspect_bytes_with(reserved.encode_to_bytes().unwrap(), picture(&cfg));
    let VvcInspectedSyntax::Basic {
        syntax, missing, ..
    } = report.parsed.unwrap().syntax
    else {
        panic!()
    };
    assert_eq!(&syntax, reserved.syntax());
    assert_eq!(missing, None);
    assert_coverage(&report.tree, reserved.encoded_len());
    let vps = nal(VvcNaluType::VpsNut, video::EACH);
    let trace = VvcInspectedNal::inspect_bytes_with(
        vps.encode_to_bytes().unwrap(),
        VvcNalContext::Unresolved,
    );
    assert!(matches!(
        trace.parsed.unwrap().syntax,
        VvcInspectedSyntax::Vps(_)
    ));
    assert_coverage(&trace.tree, vps.encoded_len());
    assert_eq!(trace.tree.ebsp_escapes, [16]);
}
