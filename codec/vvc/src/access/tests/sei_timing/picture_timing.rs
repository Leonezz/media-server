//! D.4.1 and D.4.2 require the actual BP, not simply the last BP in the NAL.
use super::{
    buffering::{DU, Readers},
    *,
};
use wire_codec::{BitWrite, MsbBitWriter};

fn short() -> VvcNalUnit {
    prefix(0, vec![1, 1, 0x68])
}

#[test]
fn suffix_reserved_types_do_not_discard_the_active_bp_or_supply_delays() {
    let stream = first(DU, 17);
    let (idr, p) = stream.split_at(10);
    let mut bad = p.to_vec();
    bad[0] = short();
    // D.2.1. In suffix NALs all four codes are reserved_message().
    // H.274 §8.41.2 says to ignore them, even after a real PT or DUI.
    for kind in [0, 1, 130, 203] {
        let mut picture = idr.to_vec();
        picture.push(
            VvcNalUnit::try_new(
                VvcNaluHeader::new(VvcNaluType::SuffixSeiNut),
                vec![kind, 1, 0x58, 0x80].into(),
            )
            .unwrap(),
        );
        let mut readers = Readers::default();
        readers.picture(&picture, None);
        readers.picture(&bad, Some(0));
    }

    // A suffix BP also cannot revoke the layout when there is no other
    // timing in the same AU, so this checks more than message ordering.
    let mut middle = p.to_vec();
    middle.retain(|nal| nal.header().nal_unit_type != VvcNaluType::PrefixSeiNut);
    middle.push(
        VvcNalUnit::try_new(
            VvcNaluHeader::new(VvcNaluType::SuffixSeiNut),
            vec![0, 1, 0x58, 0x80].into(),
        )
        .unwrap(),
    );
    let mut readers = Readers::default();
    readers.picture(idr, None);
    readers.picture(&middle, None);
    readers.picture(&bad, Some(0));
}

#[test]
fn pt_uses_the_cvs_period_and_reports_the_actual_message_not_the_closing_picture() {
    let stream = first(DU, 17);
    let (idr, p) = stream.split_at(10);
    let mut readers = Readers::default();
    let mut bad_idr = idr.to_vec();
    bad_idr[3] = short();
    readers.picture(&bad_idr, Some(3));
    readers.picture(idr, None);
    let mut bad_p = p.to_vec();
    bad_p[0] = short();
    readers.picture(&bad_p, Some(0));
    readers.picture(idr, None);
    readers.picture(p, None);
    // Reset on a new CVS. With no BP in-band, Annex C.1 permits
    // out-of-band timing. Do not parse even a short PT under the old BP.
    bad_idr.remove(2);
    readers.picture(&bad_idr, None);
    readers.picture(&bad_p, None);
    // The PT can also follow its own BP in the same NAL.
    let mut same = idr.to_vec();
    let mut both = wire_codec::ebsp::unescape_ebsp_to_rbsp(idr[2].payload()).into_owned();
    assert_eq!(both.pop(), Some(0x80));
    both.extend([1, 1, 0x68]);
    same[2] = prefix(0, both);
    same.remove(3);
    readers.picture(&same, Some(2));
}

#[test]
fn a_new_period_replaces_or_invalidates_the_old_layout_for_its_target() {
    let stream = first(DU, 17);
    let (idr, p) = stream.split_at(10);
    let du_in_pt = edited(&idr[2], |b| b[5] |= 8); // type, size, then bit 28 of BP
    for (bp, pt, reject) in [
        (idr[2].clone(), short(), true),
        (du_in_pt.clone(), p[0].clone(), true),
        (
            du_in_pt.clone(),
            prefix(0, vec![1, 4, 0, 0, 0x20, 0x10]),
            false,
        ),
        (prefix(0, vec![0, 1, 0x58]), short(), false),
    ] {
        let mut readers = Readers::default();
        readers.picture(idr, None);
        let mut second = p.to_vec();
        second[0] = pt;
        let single_du = bp == du_in_pt && !reject;
        second.insert(0, bp);
        if single_du {
            // This PT declares one DU. A remaining index 1 contradicts it.
            readers.picture(&second, Some(5));
            readers.picture(idr, None);
            second[2] = prefix(0, vec![130, 3, 0xc0, 0, 0x20]);
            second.remove(5);
        }
        readers.picture(&second, reject.then_some(1));
    }
}

#[test]
fn physical_pt_uses_applicable_ols_before_the_unselected_pu_is_removed() {
    // OLS 0 is the base layer. OLS 1 contains both layers, so only the
    // second wrapper selects the direct PT in the following PU.
    for (target, fail) in [(0xb8, false), (0x97, true)] {
        let mut source = first(GROUPED, 13);
        source.insert(11, prefix(1, vec![1, 1, 0x60]));
        source.insert(6, prefix(0, vec![133, 7, target, 0, 4, 0x80, 0, 0, 0xc8]));
        assert_eq!(physical(source).err(), fail.then_some(12));
    }
}

#[test]
fn pt_checks_du_and_nal_counts_against_the_actual_two_ctu_pictures() {
    let mut units = first(DU, 10);
    units[2] = edited(&units[2], |b| b[5] |= 8);
    // With DU CPB carried in PT, only the optional 16-bit output
    // delay follows each index. The second DUI now depends on PT count.
    units[4] = prefix(0, vec![130, 3, 0xc0, 0, 0x20]);
    units[7] = prefix(0, vec![130, 1, 0x48]);
    for (count, nalus, reject) in [(1, 0, false), (2, 1, false), (2, 2, true), (3, 0, true)] {
        let mut b = MsbBitWriter::new();
        b.write_bits(18, 0).unwrap();
        b.write_ue(count - 1).unwrap();
        if count > 1 {
            b.write_bit(true);
            b.write_bits(7, 4).unwrap();
            for _ in 0..count {
                b.write_ue(nalus).unwrap();
            }
        }
        b.write_bits(8, 0).unwrap();
        if !b.bits_written().is_multiple_of(8) {
            b.write_bit(true);
        }
        let body = b.into_vec();
        units[3] = prefix(0, [&[1, body.len() as u8][..], &body].concat());
        let mut picture = units.clone();
        if count == 1 {
            Readers::default().picture(&picture, Some(7));
            picture.remove(7);
        }
        Readers::default().picture(&picture, reject.then_some(3));
        if count == 2 && !reject {
            // Four CTUs are sufficient, but one VCL cannot form two
            // DUs (§3.49). The declared count already fails in the PT.
            let mut single = first(include_bytes!("../../../../tests/vtm-mts-wpp.vvc"), 4);
            single.splice(2..2, picture[2..4].iter().cloned());
            Readers::default().picture(&single, Some(3));
        }
    }
}

#[test]
fn active_sps_limits_the_display_period_and_dpb_delay_independently() {
    let units = first(DU, 10);
    let mut field = units.clone();
    let mut slot = units.clone();
    // FFmpeg trace_headers locates sps_field_seq_flag at NAL bit
    // 1173 and dpb_max_dec_pic_buffering_minus1[0] at bits 111..116.
    field[0] = super::field_sps(&units[0]);
    // §7.4.3.4 requires a matching FFI on every field.
    field.insert(4, prefix(0, vec![168, 1, 0x92]));
    let bytes = units[0].payload();
    let mut b = MsbBitWriter::new();
    let copy = |range: std::ops::Range<usize>, b: &mut MsbBitWriter| {
        for bit in range {
            b.write_bit(bytes[bit / 8] & (0x80 >> (bit % 8)) != 0);
        }
    };
    copy(0..95, &mut b);
    b.write_ue(0).unwrap();
    copy(100..bytes.len() * 8 - 7, &mut b);
    slot[0] = VvcNalUnit::try_new(
        units[0].header(),
        wire_codec::ebsp::rbsp_vec_to_ebsp_bytes(b.into_vec()),
    )
    .unwrap();
    for (mut picture, field, slot) in [
        (units, false, false),
        (field, true, false),
        (slot, false, true),
    ] {
        let seq = VvcSequenceHeader::inspect_bytes(picture[0].payload().clone())
            .parsed
            .unwrap();
        assert_eq!(seq.sps_field_seq_flag, field);
        assert_eq!(
            seq.dpb_parameters[0].dpb_max_dec_pic_buffering_minus1 == 0,
            slot
        );
        Readers::default().picture(&picture, None);
        picture[3] = prefix(0, vec![1, 4, 0, 0, 0, 0x60]); // display period minus one = 1
        Readers::default().picture(&picture, field.then_some(3));
        picture[3] = prefix(0, vec![1, 4, 0, 0, 0x40, 0x20]); // DPB output delay = 1
        Readers::default().picture(&picture, slot.then_some(3));
    }
}

#[test]
fn all_rasl_constraint_uses_the_projected_ols_not_the_layer_carrying_pt() {
    let source = first(GROUPED, 18);
    for (base_only, rasl, expected) in [
        (false, [true, true], true),
        (false, [true, false], false),
        (true, [true, false], true),
        (true, [false, true], false),
    ] {
        let make = |mut body: Vec<u8>| {
            if base_only {
                body.splice(..0, [133, body.len() as u8 + 1, 0xb8]);
            }
            prefix(0, body)
        };
        let mut idr = source[..13].to_vec();
        let mut next = source[13..].to_vec();
        idr.insert(6, make(vec![0, 4, 0x80, 0, 0, 0xd4]));
        for (i, flag) in [1, 3].into_iter().zip(rasl) {
            if flag {
                let mut h = next[i].header();
                h.nal_unit_type = VvcNaluType::RaslNut;
                next[i] = VvcNalUnit::try_new(h, next[i].payload().clone()).unwrap();
            }
        }
        // 1 + 1 bit delays, alternative flag, one 4-bit NAL row, display period and marker.
        next.insert(1, make(vec![1, 2, 0x20, 1]));
        let mut split = VvcAccessUnitSplitter::default();
        for (units, reject) in [(&idr, false), (&next, expected)] {
            for (i, nal) in units.iter().enumerate() {
                assert!(split.push(nal.clone(), i).unwrap().is_none());
            }
            let mut at = None;
            let result = split.finish_access_unit_tracked(|&id| at = Some(id), Err);
            assert_eq!(
                result.is_err(),
                reject,
                "{base_only} {rasl:?} {:?}",
                result.err()
            );
            if reject {
                assert_eq!(at, Some(1));
            }
        }
    }
}

pub(super) fn trace_pt(
    nal: &VvcNalUnit,
    context: &VvcTimingContext,
) -> (
    std::sync::Arc<codec_h26x::VvcSeiMessages>,
    wire_codec::SyntaxTree,
) {
    use wire_codec::WireEncode;
    let bytes = nal.encode_to_bytes().unwrap();
    let context = VvcNalContext::Timing(context);
    let report = VvcInspectedNal::inspect_bytes_with(bytes.clone(), context);
    let ordinary =
        VvcInspectedNal::decode_wire_with(&mut ByteReader::from_bytes(bytes.clone()), context)
            .unwrap();
    assert_eq!(report.parsed.unwrap(), ordinary);
    assert_coverage(&report.tree, bytes.len());
    let VvcInspectedSyntax::Basic {
        syntax: VvcSyntax::Sei(sei),
        missing: None,
        ..
    } = ordinary.syntax
    else {
        panic!("expected inspected SEI");
    };
    (sei, report.tree)
}

#[test]
fn committed_pt_preserves_ebsp_in_both_readers_and_survives_detaching_tags() {
    use codec_h26x::{SeiData, VvcSeiPayload};
    let source = first(DU, 17);
    let mut split = VvcAccessUnitSplitter::default();
    let mut reader = VvcAccessUnitAssembler::default();
    let mut retained = None;
    for (picture, pt) in [(&source[..10], 3), (&source[10..], 0)] {
        for (i, n) in picture.iter().enumerate() {
            assert!(split.push(n.clone(), 200 + i).unwrap().is_none());
            assert!(reader.push(n.clone(), 200 + i).unwrap().is_none());
        }
        let au = reader.finish_access_unit().unwrap().unwrap();
        let physical = split
            .finish_access_unit_tracked(|_| {}, Err)
            .unwrap()
            .unwrap();
        assert_eq!(au.units(), physical.units());
        for index in 0..=picture.len() {
            let context = au.timing(index);
            assert_eq!(context, physical.timing(index));
            assert_eq!(context.is_some(), [pt, pt + 1, pt + 4].contains(&index));
        }
        let context = au.timing(pt).unwrap().clone();
        assert_eq!(retained.get_or_insert_with(|| context.clone()), &context);
        let heap = au.retained_heap_bytes();
        let detached = au.without_sources();
        assert_eq!(detached.timing(pt), Some(&context));
        assert!(heap > context.retained_heap_bytes());
        let VvcSyntax::Sei(original) = detached.units()[pt].0.syntax() else {
            panic!()
        };
        assert_eq!(original.messages[0].data, SeiData::Opaque);
        let (sei, tree) = trace_pt(&picture[pt], &context);
        let SeiData::Codec(VvcSeiPayload::PictureTiming(value)) = &sei.messages[0].data else {
            panic!()
        };
        assert_eq!(
            (
                value.pt_dpb_output_delay,
                value.pt_display_elemental_periods_minus1
            ),
            (0, 0)
        );
        let node = tree.find_by_path("pic_timing.pt_dpb_output_delay").unwrap();
        assert_eq!(tree.ebsp_escapes, [6]);
        assert_eq!(
            (node.span.start, node.span.end, node.span.effective_bits),
            (BitPos::new(5, 1), BitPos::new(7, 2), 9)
        );
        assert_eq!(tree.node_at_bit(BitPos::new(7, 1)), BitHit::Node(node.id));
    }
    // An unreadable replacement only preserves the raw PT bytes.
    let mut later = source[10..].to_vec();
    later.insert(0, prefix(0, vec![0, 1, 0x58]));
    for (i, n) in later.iter().enumerate() {
        assert!(reader.push(n.clone(), i).unwrap().is_none());
    }
    let reset = reader.finish_access_unit().unwrap().unwrap();
    assert!(reset.timing(1).is_none());
    assert_eq!(reset.units()[1].0, later[1]);
}

#[test]
fn projection_rebinds_promoted_payloads_in_their_own_coordinate_space() {
    use codec_h26x::{SeiData, VvcSeiPayload};
    let mut units = first(GROUPED, 13);
    units.insert(6, prefix(0, vec![133, 7, 0xb8, 0, 4, 0x80, 0, 0, 0xc8]));
    units.insert(7, prefix(0, vec![133, 5, 0xb8, 1, 2, 0, 0x20]));
    let source = physical(units.clone()).unwrap();
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let point = VvcOperatingPoint::try_new(0, 0).unwrap();
    let plan = survey.select(&source, Some(point), None).unwrap();
    let (original, tree) = trace_pt(&units[7], source.timing(7).unwrap());
    let SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) = &original.messages[0].data else {
        panic!()
    };
    assert_eq!(sn.nested.messages[0].rbsp_offset, 5);
    let first_bit = |tree: &wire_codec::SyntaxTree| {
        tree.find_by_path("pic_timing.pt_cpb_removal_delay_minus1")
            .unwrap()
            .span
            .start
    };
    assert_eq!(first_bit(&tree), BitPos::new(7, 0));
    let mut reader = VvcAccessUnitAssembler::default();
    for (n, t) in plan.extract_au(source.into_units()).unwrap() {
        assert!(reader.push(n, t).unwrap().is_none());
    }
    let projected = reader.finish().unwrap().unwrap();
    let (at, (promoted, _)) = projected
        .units()
        .iter()
        .enumerate()
        .find(|(_, (_, tag))| matches!(tag, VvcExtractionSource::Promoted(7, origins) if origins.original_byte(2) == Some(5)))
        .unwrap();
    let (sei, tree) = trace_pt(promoted, projected.timing(at).unwrap());
    assert_eq!(sei.messages[0].data, sn.nested.messages[0].data);
    assert_eq!(sei.messages[0].rbsp_offset, 2);
    assert_eq!(first_bit(&tree), BitPos::new(4, 0));
}

#[test]
fn later_pu_uses_its_actual_array_index_after_discarded_nals() {
    let mut units = first(GROUPED, 13);
    units.insert(11, prefix(1, vec![1, 2, 0, 0x20]));
    units.insert(6, prefix(0, vec![0, 4, 0x80, 0, 0, 0xc8]));
    let source = physical(units.clone()).unwrap();
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&source, None, None).unwrap() else {
        panic!()
    };
    let original = source.timing(12).unwrap().clone();
    let mut reader = plan.assembler().unwrap();
    for (n, t) in plan.extract_au(source).unwrap() {
        if *t.original() == 12 {
            let mut header = n.header();
            header.nuh_reserved_zero_bit = true;
            let discard = VvcNalUnit::try_new(header, n.payload().clone()).unwrap();
            assert!(
                reader
                    .push(discard, VvcExtractionSource::Original(99))
                    .unwrap()
                    .is_none()
            );
        }
        assert!(reader.push(n, t).unwrap().is_none());
    }
    let projected = reader.finish().unwrap().unwrap();
    let mut found = false;
    for (i, (n, t)) in projected.units().iter().enumerate() {
        assert_ne!(*t.original(), 99);
        if *t.original() == 12 {
            assert_eq!(projected.timing(i), Some(&original));
            assert_eq!(trace_pt(n, &original).0.messages[0].interpreted_bits, 10);
            found = true;
        } else {
            assert!(projected.timing(i).is_none());
        }
    }
    assert!(found);
}

#[test]
fn sparse_nested_offsets_never_assign_a_siblings_missing_layout() {
    use codec_h26x::{SeiData, VvcSeiPayload};
    let mut units = first(GROUPED, 13);
    units.insert(6, prefix(0, vec![133, 7, 0xb8, 0, 4, 0x80, 0, 0, 0xc8])); // OLS 0 only
    // Only the middle copy includes OLS 1, which has no buffering period.
    let wrappers = [0xb8, 0x97, 0xb8]
        .into_iter()
        .flat_map(|selector| [133, 5, selector, 1, 2, 0, 0x20])
        .collect();
    units.insert(7, prefix(0, wrappers));
    let source = physical(units.clone()).unwrap();
    let (sei, _) = trace_pt(&units[7], source.timing(7).unwrap());
    assert_eq!(sei.messages.len(), 3);
    for (i, m) in sei.messages.iter().enumerate() {
        let SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) = &m.data else {
            panic!()
        };
        let child = &sn.nested.messages[0];
        assert_eq!(child.rbsp_offset, 5 + i as u32 * 7);
        assert_eq!(child.data == SeiData::Opaque, i == 1);
        assert_eq!(child.interpreted_bits, if i == 1 { 0 } else { 10 });
    }
}

pub(super) fn grouped_context() -> (assembler::TimingOls, assembler::BpLimits) {
    let stream = first(GROUPED, 4);
    let video =
        VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(stream[2].payload().clone()))
            .unwrap();
    let sps =
        VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(stream[3].payload().clone()))
            .unwrap();
    (
        assembler::TimingOls::explicit(&video),
        assembler::BpLimits::sequence(&sps),
    )
}

#[test]
fn sparse_au_keeps_the_single_subpicture_scope_of_absent_layers() {
    // Both OLS 0 and OLS 1 use only single-subpicture layers. D.6.2
    // therefore applies both IDs to the same pictures, even if layer 1
    // has no PU in the second AU. A broken BP must retire both layouts.
    let stream = first(GROUPED, 18);
    for (keep_enhancement, replace) in [(true, true), (false, false), (false, true)] {
        let mut first = stream[..13].to_vec();
        first.insert(6, prefix(0, vec![133, 7, 0x97, 0, 4, 0x80, 0, 0, 0xc8]));
        let mut next = stream[13..if keep_enhancement { 18 } else { 16 }].to_vec();
        // This PT is too short for the old BP. Without any layout it
        // remains opaque, never validated against an unrelated schedule.
        let pt = if replace {
            vec![133, 5, 0xd7, 0x4c, 1, 1, 0x60]
        } else {
            vec![133, 6, 0xd7, 0x4c, 1, 2, 0, 0x20]
        };
        next.insert(1, prefix(0, pt)); // ID 1
        if replace {
            next.insert(1, prefix(0, vec![133, 5, 0xd7, 0x44, 0, 1, 0x58])); // ID 0
        }
        let mut reader = VvcAccessUnitSplitter::default();
        for (index, group) in [first, next].into_iter().enumerate() {
            for (i, nal) in group.into_iter().enumerate() {
                assert!(reader.push(nal, i).unwrap().is_none());
            }
            let au = reader
                .finish_access_unit_tracked(|_| {}, Err)
                .unwrap()
                .unwrap();
            if index == 1 {
                assert_eq!(au.timing(1 + usize::from(replace)).is_some(), !replace);
            }
        }
    }
}

#[test]
fn common_pt_needs_one_unambiguous_layout_across_the_actual_olss() {
    let (map, limits) = grouped_context();
    let base = prefix(0, vec![133, 7, 0xb8, 0, 4, 0x80, 0, 0, 0xc8]);
    let pt = prefix(0, vec![1, 2, 0, 0x10]);
    for (second, bound) in [(None, false), (Some(0xc8), true), (Some(0xd4), false)] {
        let other = second.map(|end| prefix(1, vec![0, 4, 0x80, 0, 0, end]));
        let mut history = assembler::CvsBuffering::default();
        let mut au =
            assembler::AuSei::new(3, 3, true, &map).with_buffering(&mut history, true, limits);
        au.observe(&base).unwrap();
        if let Some(other) = &other {
            au.observe(other).unwrap();
        }
        // The two valid readings differ by the optional alternative CPB
        // flag. The earlier stop position has a reserved extension bit.
        assert_eq!(au.observe(&pt).unwrap().is_some(), bound);
    }
}

#[test]
fn unreadable_local_replacement_clears_only_the_selected_subpicture() {
    let (map, limits) = grouped_context();
    let all = prefix(0, vec![133, 7, 0xb8, 0, 4, 0x80, 0, 0, 0xc8]);
    let invalid_one = prefix(0, vec![133, 5, 0xfa, 0x60, 0, 1, 0x58]);
    let part = |id: u16| {
        let [a, b] = id.to_be_bytes();
        prefix(0, vec![133, 6, a, b, 1, 2, 0, 0x20])
    };
    let mut history = assembler::CvsBuffering::default();
    assembler::AuSei::new(3, 0, false, &map)
        .with_buffering(&mut history, true, limits)
        .observe(&all)
        .unwrap();
    let mut prior = history.clone();
    assembler::AuSei::new(3, 0, false, &map)
        .with_buffering(&mut history, false, limits)
        .observe(&invalid_one)
        .unwrap();
    for (state, valid) in [(&mut history, false), (&mut prior, true)] {
        for (target, expected) in [(0xfa60, valid), (0xfae0, true), (0xf49e, valid)] {
            let context = assembler::AuSei::new(3, 0, false, &map)
                .with_buffering(state, false, limits)
                .observe(&part(target))
                .unwrap();
            assert_eq!(context.is_some(), expected);
        }
    }
}

#[test]
fn identical_pt_copies_share_one_binding_run_even_after_detail_is_omitted() {
    // Exercise the per-NAL and AU indexes independently of the PU copy rule.
    let (map, limits) = grouped_context();
    let bp = prefix(0, vec![0, 4, 0x80, 0, 0, 0xc8]);
    let one = prefix(0, vec![1, 2, 0, 0x20]);
    let many = prefix(
        0,
        [1, 2, 0, 0x20].repeat(codec_h26x::VvcSeiMessages::MAX_PU_PAYLOADS),
    );
    let VvcSyntax::Sei(messages) = many.syntax() else {
        panic!()
    };
    assert!(messages.omitted_messages > 0);
    let mut history = assembler::CvsBuffering::default();
    let mut au =
        assembler::AuSei::new(3, 3, false, &map).with_buffering(&mut history, true, limits);
    au.observe(&bp).unwrap();
    let single = au.observe(&one).unwrap().unwrap();
    let repeated = au.observe(&many).unwrap().unwrap();
    assert_eq!(single.retained_heap_bytes(), repeated.retained_heap_bytes());
    assert_ne!(single, repeated);
}
