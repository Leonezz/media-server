//! H.266 D.2.2 order and content checks, independent of HRD syntax
//! interpretation. The short payloads stand for opaque RBSP content.
use super::*;
use crate::VvcNaluType::PrefixSeiNut;

mod buffering;

const GROUPED: &[u8] = include_bytes!("../../../tests/vtm-grouped.vvc");
const SEPARATE: &[u8] = include_bytes!("../../../tests/vtm-ols.vvc");

fn first(data: &'static [u8], count: usize) -> Vec<VvcNalUnit> {
    VvcAnnexB::decode_exact(Bytes::from_static(data))
        .unwrap()
        .units()[..count]
        .iter()
        .map(|u| u.nal.clone())
        .collect()
}
fn prefix(layer: u8, mut body: Vec<u8>) -> VvcNalUnit {
    body.push(0x80);
    let mut header = VvcNaluHeader::new(PrefixSeiNut);
    header.nuh_layer_id = VvcLayerId::try_from(layer).unwrap();
    VvcNalUnit::try_new(header, wire_codec::ebsp::rbsp_vec_to_ebsp_bytes(body)).unwrap()
}

fn physical(units: Vec<VvcNalUnit>) -> Result<VvcPhysicalAccessUnit<usize>, usize> {
    let mut reader = VvcAccessUnitSplitter::default();
    let mut at = None;
    for (i, nal) in units.into_iter().enumerate() {
        let seen = reader.push_tracked(nal, i, |&id| at = Some(id), Err, |_| {});
        assert!(seen.map_err(|_| at.unwrap_or(i))?.is_none());
    }
    let result = reader.finish_tracked(|&id| at = Some(id), Err, |_| {});
    Ok(result.map_err(|_| at.unwrap())?.unwrap())
}

#[test]
fn direct_timing_order_and_content_use_all_nals_in_the_au() {
    let check = |a, b| {
        let mut units = vtm()[..7].to_vec();
        units.insert(5, prefix(0, a));
        units.insert(6, prefix(0, b));
        let result = VvcAccessUnit::try_new(None, units.clone());
        assert_eq!(physical(units).err(), result.is_err().then_some(6));
        result.is_ok()
    };
    for (a, b) in [(203, 0), (0, 1), (0, 130), (1, 130)] {
        assert!(check(vec![a, 1, 0x58], vec![b, 1, 0xd9]));
        assert!(!check(vec![b, 1, 0xd9], vec![a, 1, 0x58]));
    }
    // No ordering edge exists between SLI and PT or DUI without BP.
    for a in [1, 130] {
        assert!(check(vec![a, 1, 0xd9], vec![203, 1, 0x58]));
    }
    for kind in [203, 0, 1] {
        assert!(check(
            vec![kind, 4, 0, 0, 1, 0x58],
            vec![kind, 4, 0, 0, 1, 0x58]
        ));
        assert!(!check(
            vec![kind, 4, 0, 0, 1, 0x58],
            vec![kind, 4, 0, 0, 1, 0x59]
        ));
    }
    // Both ue(v) prefixes identify DU 0. The remaining RBSP bits differ.
    assert!(!check(vec![130, 1, 0x80], vec![130, 1, 0xc0]));
}

#[test]
fn wrappers_are_checked_before_projection_and_across_picture_units() {
    // OLS 0 has layer 0. OLS 1 has both layers in the grouped CVS.
    let both = |kind, x| prefix(0, vec![133, 4, 0x97, kind, 1, x]);
    let base = |kind, x| prefix(0, vec![133, 4, 0xb8, kind, 1, x]);
    let direct = |kind, x| prefix(1, vec![kind, 1, x]);
    let check = |a, b| {
        let mut units = first(GROUPED, 13);
        units.insert(11, b);
        units.insert(6, a);
        physical(units).err()
    };
    assert_eq!(check(base(1, 0x58), direct(1, 0x59)), None);
    assert_eq!(check(both(1, 0x58), direct(1, 0x58)), None);
    assert_eq!(check(both(1, 0x58), direct(1, 0x59)), Some(12));
    assert_eq!(check(base(1, 0x58), direct(0, 0x59)), None);
    assert_eq!(check(both(1, 0x58), direct(0, 0x59)), Some(12));
    assert_eq!(check(both(130, 0x80), direct(1, 0x59)), Some(12));
    let wrong = prefix(1, vec![133, 4, 0x97, 1, 1, 0x58]);
    assert_eq!(check(base(1, 0x58), wrong), Some(12));
    let mut units = first(SEPARATE, 15);
    units.insert(7, direct(1, 0x59)); // no OLS includes layers 0 and 3
    assert_eq!(physical(units).err(), Some(7));
}

fn explicit(equivalent: bool) -> assembler::TimingOls {
    // FFmpeg trace_headers locates vps_max_tid_il_ref_pics_plus1[2][1]
    // at NAL bits 59..62. Raising 010 to 011 makes OLSs 2 and 3
    // equivalent, despite different output flags, DPB and PTL.
    let mut bytes = video::EXPLICIT.to_vec();
    if equivalent {
        bytes[(61 - 16) / 8] ^= 0x04;
    }
    let video = VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(bytes.into())).unwrap();
    let sets = &video.output_layer_sets;
    assert_eq!(
        sets[2].sublayers,
        [Some(1), Some(if equivalent { 3 } else { 2 }), Some(3)]
    );
    assert_eq!(sets[3].sublayers, [Some(1), Some(3), Some(3)]);
    assert_ne!(
        sets[2].vps_ols_output_layer_flag,
        sets[3].vps_ols_output_layer_flag
    );
    assembler::TimingOls::explicit(&video)
}

fn compare(
    map: &assembler::TimingOls,
    common: bool,
    first: &VvcNalUnit,
    second: &VvcNalUnit,
) -> VvcCodecResult<()> {
    let layers = (1 << 0) | (1 << 3) | (1 << 5);
    let mut au = assembler::AuSei::new(layers, layers, common, map);
    au.observe(first)?;
    au.observe(second)
}

#[test]
fn content_class_compares_sublayer_counts_but_order_is_per_ols() {
    // First wrapper selects OLS 2. The second selects 0 and 3 by
    // delta-minus-one codes 0 and 2 (the first index cannot be 3).
    let a = |kind, x| prefix(0, vec![133, 4, 0xae, kind, 1, x]);
    let b = |kind, x| prefix(0, vec![133, 5, 0x95, 0xc0, kind, 1, x]);
    for equivalent in [false, true] {
        let map = explicit(equivalent);
        for kind in [203, 0, 1, 130] {
            assert!(compare(&map, false, &a(kind, 0xd9), &b(kind, 0xd9)).is_ok());
            assert_eq!(
                compare(&map, false, &a(kind, 0xd8), &b(kind, 0xd9)).is_err(),
                equivalent
            );
        }
        assert!(compare(&map, false, &a(1, 0x58), &b(0, 0x59)).is_ok());
        // A direct PT applies to both full-layer OLSs even when their
        // sublayer counts differ, and to OLS 0 only with common PT.
        let pt = prefix(0, vec![1, 1, 0x58]);
        assert!(compare(&map, false, &pt, &a(0, 0x59)).is_err());
        let bp = prefix(0, vec![133, 4, 0xb8, 0, 1, 0x59]);
        assert!(compare(&map, false, &pt, &bp).is_ok());
        assert!(compare(&map, true, &pt, &bp).is_err());
    }
}

#[test]
fn selected_plan_checks_the_source_cvs_before_dropping_disallowed_layers() {
    for (stream, n) in [(GROUPED, 13), (SEPARATE, 15)] {
        let mut units = first(stream, n);
        let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
        let intact = physical(units.clone()).unwrap();
        let plan = survey
            .select(
                &intact,
                Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
                None,
            )
            .unwrap();
        if n == 13 {
            // OLSs 0 and 1 receive BP, and the second PU carries an
            // incompatible BP for OLS 1. Step 9 would drop the direct BP.
            units.insert(11, prefix(1, vec![0, 1, 0x59]));
            units.insert(6, prefix(0, vec![133, 4, 0x97, 0, 1, 0x58]));
        } else {
            // The active VPS has no OLS for both layers in this CVS.
            units.insert(7, prefix(0, vec![0, 1, 0x59]));
        }
        assert!(
            plan.extract_au(units.into_iter().zip(0..).collect())
                .is_err()
        );
        assert!(plan.extract_au(intact.into_units()).is_ok());
    }
}

#[test]
fn vtm_du_bp_is_identical_before_and_after_binding_the_picture() {
    use codec_h26x::{SeiData, VvcSeiPayload};
    // VTM 24.0 low-delay P, 128x64, two one-CTU slices, rate control
    // enabled with 400000 bits/s and a 400000-bit CPB at level 4.
    // Supply PT and DUI per D.4/D.5 and correct the encoder's zero
    // alternative pairs to the two signalled default pairs (D.3.2).
    // Both pictures retain the encoder's original DPH.
    let bytes = Bytes::from_static(include_bytes!("../../../tests/vtm-du.vvc"));
    let stream = VvcAnnexB::decode_exact(bytes.clone()).unwrap();
    let raw = &stream.units()[2];
    let VvcSyntax::Sei(sei) = raw.nal.syntax() else {
        panic!()
    };
    let SeiData::Codec(VvcSeiPayload::BufferingPeriod(bp)) = &sei.messages[0].data else {
        panic!()
    };
    assert_eq!(
        bp.sublayers[0][0].bp_vcl_initial_alt_cpb_removal_delay,
        Some(45000)
    );
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut aus = Vec::new();
    for unit in stream.units() {
        aus.extend(
            assembler
                .push(unit.nal.clone(), unit.nal_range.clone())
                .unwrap(),
        );
    }
    aus.extend(assembler.finish().unwrap());
    assert_eq!(aus.len(), 2);
    assert_eq!(aus[0].units()[2], (raw.nal.clone(), raw.nal_range.clone()));
    for (i, au) in aus.iter().enumerate() {
        assert_eq!(au.slices().len(), 2);
        assert_eq!(au.picture_header().ph_pic_order_cnt_lsb, i as u16);
        let bp_count = au
            .units()
            .iter()
            .filter(|(n, _)| {
                let VvcSyntax::Sei(sei) = n.syntax() else {
                    return false;
                };
                sei.messages
                    .iter()
                    .any(|m| matches!(m.data, SeiData::Codec(VvcSeiPayload::BufferingPeriod(_))))
            })
            .count();
        assert_eq!(bp_count, usize::from(i == 0));
    }
    let config = aus[0].config();
    let hrd = config.sequence().timing_hrd.as_ref().unwrap();
    assert_eq!(hrd.general.tick_divisor_minus2, Some(98));
    assert_eq!(hrd.sublayers[0].nal_schedules.len(), bp.sublayers[0].len());
    assert_eq!(hrd.sublayers[0].vcl_schedules.len(), bp.sublayers[0].len());
    let full = VvcNalContext::Picture {
        config,
        picture_header: Some(aus[0].picture_header()),
    };
    for ctx in [VvcNalContext::Unresolved, full] {
        let input = bytes.slice(raw.nal_range.clone());
        let report = VvcInspectedNal::inspect_bytes_with(input.clone(), ctx);
        let plain =
            VvcInspectedNal::decode_wire_with(&mut ByteReader::from_bytes(input), ctx).unwrap();
        assert_eq!(report.parsed.unwrap(), plain);
        assert!(
            matches!(&plain.syntax,VvcInspectedSyntax::Basic{ syntax,missing:None,.. } if syntax==raw.nal.syntax())
        );
        assert!(report.tree.diagnostics.is_empty());
        let field = report
            .tree
            .find_by_path(
                "buffering_period.sublayer[0].vcl[0].bp_vcl_initial_alt_cpb_removal_delay",
            )
            .unwrap();
        assert_eq!(field.span.start.to_wire_bits(), 32 + 141);
        assert_eq!(field.span.effective_bits, 16);
        assert_eq!(field.value, SyntaxValue::UInt(45000));
        assert_eq!(
            report.tree.node_at_bit(field.span.start),
            BitHit::Node(field.id)
        );
    }
}

#[test]
fn expanded_work_is_charged_once_per_payload_and_ols_across_nals() {
    use codec_h26x::VvcSeiMessages;
    use wire_codec::WireCodecError;
    let map = explicit(false);
    // Two OLSs, 64 equal PT declarations. Exercise the AU work budget
    // independently of the separate restriction on copies per PU.
    let mut raw = vec![133, 195, 0x96, 0x04, 0];
    raw.extend([1, 1, 0x58].repeat(64));
    let batch = prefix(0, raw);
    let extra = prefix(0, vec![133, 4, 0xb8, 1, 1, 0x58]);
    let mut au = assembler::AuSei::new(1, 1, false, &map);
    let limit = VvcSeiMessages::MAX_LAYER_TARGETS;
    for _ in 0..limit / (2 * 64) - 1 {
        au.observe(&batch).unwrap();
    }
    for _ in 0..126 {
        au.observe(&extra).unwrap();
    }
    // Both children have their own association, even with a shared
    // wrapper and identical payload bytes. No extra charge per wrapper.
    let last = prefix(0, vec![133, 7, 0xb4, 130, 1, 0x80, 130, 1, 0x80]);
    au.observe(&last).unwrap();
    let overflow = prefix(0, vec![133, 4, 0xb8, 130, 1, 0x80]);
    assert!(matches!(
        au.observe(&overflow),
        Err(VvcCodecError::Wire(WireCodecError::LengthOverflow { value, max }))
            if max == limit && value == max + 1
    ));
}

#[test]
fn ols_order_and_content_require_an_intersection_of_subpicture_targets() {
    let map = explicit(true);
    let layers = 1 | 1 << 3 | 1 << 5;
    let sub = |selector: u16, kind, value| {
        let [a, b] = selector.to_be_bytes();
        prefix(0, vec![133, 5, a, b, kind, 1, value])
    };
    let pt_a = sub(0xee98, 1, 0x58); // OLS 2, ID 1
    let pt_b = sub(0xd5d7, 1, 0x59); // OLSs 0 and 3, ID 3
    let pt_overlap = sub(0xd5d3, 1, 0x59); // OLSs 0 and 3, ID 1
    let bp_b = sub(0xeeb8, 0, 0x59); // OLS 2, ID 3
    let all = prefix(0, vec![133, 4, 0xae, 0, 1, 0x59]); // OLS 2, all
    let direct = prefix(0, vec![1, 1, 0x59]);
    let check = |single: u64, first: &VvcNalUnit, second: &VvcNalUnit| {
        let mut au = assembler::AuSei::new(layers, single, false, &map);
        au.observe(first).unwrap();
        au.observe(second)
    };
    // No singleton evidence (including an unknown SPS) is insufficient
    // to prove overlap between disjoint IDs. Equal classes still agree
    // wherever targets intersect. Order is local to each OLS.
    assert!(check(0, &pt_a, &pt_b).is_ok());
    assert!(check(0, &pt_a, &bp_b).is_ok());
    assert!(check(0, &pt_a, &pt_overlap).is_err());
    assert!(check(0, &pt_a, &all).is_err());
    assert!(check(0, &all, &pt_a).is_ok());
    assert!(check(0, &pt_a, &direct).is_err());
    assert!(check(0, &direct, &pt_a).is_err());
    // D.6.2. A proven single-subpicture layer in the selected OLS
    // belongs to both targeted sets. A layer outside the OLS does not.
    assert!(check(1 << 5, &pt_a, &pt_b).is_err());
    assert!(check(1 << 5, &pt_a, &bp_b).is_err());
    let first = sub(0xfa60, 1, 0x58); // OLS 0, ID 1
    let second = sub(0xfae0, 1, 0x59); // OLS 0, ID 3
    assert!(check(1 << 5, &first, &second).is_ok());
    assert!(check(1, &first, &second).is_err());
    let both = sub(0xf49e, 1, 0x59); // OLS 0, IDs 1 and 3
    assert!(check(0, &first, &both).is_err());
    assert!(check(0, &second, &both).is_ok());
}

#[test]
fn dui_budget_and_content_follow_a_decoding_unit_across_slices() {
    // A single-sublayer D.5.1 layout with a 7-bit CPB increment and a
    // 16-bit output delay. Index 0 and index 1 have independent budgets.
    let first = [130, 4, 0xb2, 0x80, 0, 0x40];
    let second = [130, 2, 0x40, 0x10];
    let repeated = [130, 4, 0x80, 0x80, 0, 0x40];
    let check = |before: Vec<u8>, after: Vec<u8>, error: Option<usize>| {
        let mut units = two_slices();
        let plan = VvcIndependentSubBitstream::for_config(
            VvcAccessUnit::try_new(None, units.clone())
                .unwrap()
                .config(),
            VvcOperatingPoint::try_new(0, 0).unwrap(),
            units.iter().map(VvcNalUnit::header),
        )
        .unwrap();
        units.insert(4, prefix(0, after));
        units.insert(2, prefix(0, before));
        assert_eq!(physical(units.clone()).err(), error);
        assert_eq!(
            VvcAccessUnit::try_new(None, units.clone()).is_err(),
            error.is_some()
        );
        assert_eq!(
            plan.extract_au(units.into_iter().zip(0..).collect())
                .is_err(),
            error.is_some()
        );
    };
    // D.5.2. A DUI in an external channel can fill a missing index,
    // but it cannot supply an absent VCL NAL. No DU can be empty.
    check(first.repeat(4), second.repeat(4), None);
    check(second.to_vec(), first.to_vec(), Some(2));
    check([&first[..], &second].concat(), second.to_vec(), Some(2));
    check(first.to_vec(), vec![130, 1, 0x70], Some(5));
    check(first.to_vec(), [&second[..], &first].concat(), Some(5));
    check(first.repeat(5), second.repeat(4), Some(2));
    check(first.repeat(4), second.repeat(5), Some(5));
    check(repeated.repeat(2), repeated.repeat(2), None);
    check(repeated.repeat(2), repeated.repeat(3), Some(5));
    check(repeated.to_vec(), first.to_vec(), Some(5));
    check(repeated.to_vec(), vec![130, 1, 0], Some(5));
}

#[test]
fn dui_associations_are_checked_before_layer_extraction() {
    let source = first(GROUPED, 13);
    let survey: VvcLayerSurvey = source.iter().map(VvcNalUnit::header).collect();
    let intact = physical(source.clone()).unwrap();
    let plan = survey
        .select(
            &intact,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let wrapped = [133, 4, 0x97, 130, 1, 0xc0]; // OLSs 0 and 1
    let direct = [130, 1, 0xc0]; // only OLS 1
    for (copies, tail, expected) in [
        (3, direct, None),
        (4, direct, Some(12)),
        (1, [130, 1, 0xe0], Some(12)),
    ] {
        let mut units = source.clone();
        units.insert(11, prefix(1, tail.to_vec()));
        units.insert(6, prefix(0, wrapped.repeat(copies)));
        assert_eq!(physical(units.clone()).err(), expected);
        assert_eq!(
            plan.extract_au(units.into_iter().zip(0..).collect())
                .is_err(),
            expected.is_some()
        );
    }
}

#[test]
fn dui_copies_use_actual_ols_and_intersecting_subpictures() {
    let map = explicit(true);
    let layers = 1 | 1 << 3 | 1 << 5;
    let group = |selector: u16, times| {
        let [a, b] = selector.to_be_bytes();
        prefix(0, [133, 5, a, b, 130, 1, 0xc0].repeat(times))
    };
    // Equivalent OLSs 2 and 3 agree on DU content but have separate
    // decoding units. A wrapper applying to 0 and 3 contributes once to each.
    let ols2 = prefix(0, [133, 4, 0xae, 130, 1, 0xc0].repeat(4));
    let both = group(0x95c0, 4);
    let extra = prefix(0, vec![130, 1, 0xc0]);
    let mut au = assembler::AuSei::new(layers, layers, false, &map);
    au.observe(&ols2).unwrap();
    au.observe(&both).unwrap();
    assert!(au.observe(&extra).is_err());

    let one = group(0xfa60, 3); // OLS 0, ID 1
    let three = group(0xfae0, 3); // OLS 0, ID 3
    let repeated = group(0xf496, 1); // OLS 0, IDs 1 and 1
    let whole = prefix(0, vec![133, 4, 0xb8, 130, 1, 0xc0]);
    let mut au = assembler::AuSei::new(layers, 0, false, &map);
    au.observe(&one).unwrap();
    au.observe(&three).unwrap();
    au.observe(&repeated).unwrap();
    assert!(au.observe(&whole).is_err());
    let mut au = assembler::AuSei::new(layers, 0, false, &map);
    au.observe(&whole).unwrap();
    au.observe(&one).unwrap();
    au.observe(&three).unwrap();
    assert!(au.observe(&repeated).is_err());
    let mut au = assembler::AuSei::new(layers, 1, false, &map);
    au.observe(&one).unwrap();
    assert!(au.observe(&three).is_err());
}

#[test]
fn omitted_duis_still_check_counts_and_exact_rbsp_bytes() {
    let map = explicit(false);
    for nested in [false, true] {
        let msg = |kind, value| {
            let mut record = vec![kind, 4, 0xc0, 0, 0, value];
            if nested {
                record.splice(..0, [133, 7, 0xb8]);
            }
            record
        };
        let mut lead = msg(1, 1).repeat(4096);
        lead.extend(msg(130, 1).repeat(4));
        let first = prefix(0, lead);
        for (value, expected) in [
            (
                1,
                "more than four identical DUI payloads in a decoding unit",
            ),
            (2, "different timing payloads for equivalent OLSs in one AU"),
        ] {
            let later = prefix(0, msg(130, value));
            let mut au = assembler::AuSei::new(1, 1, false, &map);
            au.observe(&first).unwrap();
            assert!(matches!(au.observe(&later),
                Err(VvcCodecError::InvalidPicture { reason }) if reason == expected));
        }
    }
}

#[test]
fn dui_distance_uses_possible_vcl_not_the_physical_nal_index() {
    use VvcNaluType::*;
    let map = explicit(false);
    let layers = 1 | 1 << 3 | 1 << 5;
    let zero = prefix(0, vec![133, 4, 0xb8, 130, 1, 0xc0]);
    let one = prefix(0, vec![133, 4, 0xb8, 130, 1, 0x50]);
    let two = prefix(0, vec![133, 4, 0xb8, 130, 1, 0x70]);
    let vcl = VvcNaluHeader::new(TrailNut);
    let mut other = vcl;
    other.nuh_layer_id = VvcLayerId::try_from(3).unwrap();
    let check = |first: Option<&VvcNalUnit>, headers: &[VvcNaluHeader], last: &VvcNalUnit| {
        let mut au = assembler::AuSei::new(layers, 0, false, &map);
        if let Some(n) = first {
            au.observe(n).unwrap();
        }
        for &h in headers {
            au.observe_vcl(h, false);
        }
        au.observe(last)
    };
    // A prior, externally supplied DUI could have identified DU 0.
    assert!(check(None, &[vcl], &one).is_ok());
    assert!(check(Some(&zero), &[vcl, vcl], &two).is_ok());
    assert!(check(Some(&zero), &[vcl, other], &two).is_err());
    assert!(check(Some(&zero), &[other], &one).is_err());
    let mut au = assembler::AuSei::new(layers, 0, false, &map);
    au.observe(&zero).unwrap();
    au.observe_vcl(vcl, false);
    au.observe(&zero).unwrap();
    assert!(au.observe(&one).is_err());
}

#[test]
fn dui_distance_respects_the_actual_ols_temporal_sublayers() {
    let tid = VvcTemporalIdPlus1::try_from(3).unwrap();
    let mut vcl = VvcNaluHeader::new(VvcNaluType::TrailNut);
    vcl.nuh_layer_id = VvcLayerId::try_from(3).unwrap();
    vcl.nuh_temporal_id_plus1 = tid;
    let raw = prefix(0, vec![133, 4, 0xae, 130, 1, 0x50]); // OLS 2, DU 1
    let mut header = raw.header();
    header.nuh_temporal_id_plus1 = tid;
    let next = VvcNalUnit::try_new(header, raw.payload().clone()).unwrap();
    for included in [false, true] {
        let map = explicit(included);
        let mut au = assembler::AuSei::new(1 | 1 << 3 | 1 << 5, 0, false, &map);
        // C.6 step 4 keeps layer 3 at TID 2 only when the active
        // VPS increases NumSubLayersInLayerInOLS[2][1] to 3.
        au.observe_vcl(vcl, false);
        assert_eq!(au.observe(&next).is_ok(), included);
    }
}

#[test]
fn dui_whole_and_subpicture_targets_keep_their_latest_intersecting_anchor() {
    let map = explicit(false);
    let sub = |selector: u16, payload| {
        let [a, b] = selector.to_be_bytes();
        prefix(0, vec![133, 5, a, b, 130, 1, payload])
    };
    let one = sub(0xfa60, 0x50); // OLS 0, ID 1, DU 1
    let other = sub(0xfae0, 0xc0); // OLS 0, ID 3, DU 0
    let both = sub(0xf49e, 0xc0);
    let all = prefix(0, vec![133, 4, 0xb8, 130, 1, 0xc0]);
    let later = prefix(0, vec![133, 4, 0xb8, 130, 1, 0x50]);
    let vcl = VvcNaluHeader::new(VvcNaluType::TrailNut);
    let check = |a: &VvcNalUnit, b: &VvcNalUnit, single| {
        let mut au = assembler::AuSei::new(1 | 1 << 3 | 1 << 5, single, false, &map);
        au.observe_vcl(vcl, false);
        au.observe(a).unwrap();
        au.observe(b)
    };
    assert!(check(&one, &other, 0).is_ok());
    assert!(check(&one, &other, 1).is_err());
    assert!(check(&one, &both, 0).is_err());
    assert!(check(&one, &all, 0).is_err());
    assert!(check(&later, &other, 0).is_err());
    assert!(check(&all, &one, 0).is_err());
    assert!(check(&one, &later, 0).is_ok());
}

#[test]
fn physical_dui_index_is_bounded_by_active_picture_dimensions() {
    // The splitter leaves slice addressing to the selected assembler.
    // Supply enough synthetic VCL prefixes for the boundary to depend
    // specifically on the bound SPS/PPS (two by two 64-sample CTUs).
    let mut units = two_slices();
    let continuation = units[4].clone();
    let cfg = VvcAccessUnit::try_new(None, units.clone()).unwrap();
    assert_eq!(
        assembler::pic_size_in_ctbs(
            &cfg.config().sequence().prefix,
            &cfg.config().picture().prefix
        ),
        4
    );
    units.extend([continuation.clone(), continuation.clone()]);
    units.push(prefix(0, vec![130, 1, 0x24])); // ue(v) 3
    units.push(continuation);
    assert!(physical(units.clone()).is_ok());
    units[7] = prefix(0, vec![130, 1, 0x2c]); // ue(v) 4
    assert_eq!(physical(units).err(), Some(7));
}

#[test]
fn zero_sublayers_keeps_only_irap_and_immediate_gdr_for_dui_order() {
    use VvcNaluType::*;
    let mut bytes = video::HIGHEST.to_vec();
    bytes[(60 - 16) / 8] ^= 0x08; // vps_max_tid_il_ref_pics_plus1
    let video = VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(bytes.into())).unwrap();
    assert_eq!(
        video.output_layer_sets[2].sublayers,
        [Some(0), Some(0), Some(3)]
    );
    let map = assembler::TimingOls::explicit(&video);
    let next = prefix(0, vec![133, 5, 0x95, 0x40, 130, 1, 0x50]); // OLSs 0 and 2, DU 1
    let layers = map.layers(2).unwrap();
    for (kind, delayed, ok) in [
        (IdrNLp, false, true),
        (CraNut, false, true),
        (GdrNut, false, true),
        (GdrNut, true, false),
        (TrailNut, false, false),
    ] {
        let mut au = assembler::AuSei::new(layers, 0, false, &map);
        au.observe_vcl(VvcNaluHeader::new(kind), delayed);
        assert_eq!(au.observe(&next).is_ok(), ok, "{kind:?}, delayed={delayed}");
    }
}
