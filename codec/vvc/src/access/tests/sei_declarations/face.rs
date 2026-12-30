//! H.274 §8.36 and H.266 D.12.18–19.
use super::*;

use VvcFaceVideoAssociation::{Associated, Face, Ignored, MissingFace, Unknown};
use wire_codec::{BitWrite, MsbBitWriter};

fn message(kind: u8, mut b: MsbBitWriter) -> Vec<u8> {
    b.write_bit(true);
    b.byte_align_zero();
    let data = b.into_vec();
    [vec![kind, data.len() as u8], data].concat()
}

fn face(id: u32, count: u16, base: bool) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_ue(id.into()).unwrap();
    b.write_ue(count.into()).unwrap();
    if count == 0 {
        b.write_bit(base);
        if base {
            b.write_bit(false);
        } // no network
        b.write_bit(false); // no chroma key or no fusion
    }
    // Confidence 0, coordinates present, not predicted, one 2D
    // keypoint at zero with precision one, no matrices.
    b.write_bits(9, 0b010110110).unwrap();
    message(223, b)
}

fn enhancement(id: u32, target: u32, count: u16, base: bool, x: u64) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_ue(id.into()).unwrap();
    b.write_ue(target.into()).unwrap();
    b.write_ue(count.into()).unwrap();
    if count == 0 {
        b.write_bit(base);
        if base {
            b.write_bit(false);
        }
    }
    b.write_bits(3, 2).unwrap(); // no matrices, right pupil
    if base {
        b.write_ue(0).unwrap();
    }
    b.write_ue(x).unwrap();
    if x != 0 {
        b.write_bit(false);
    }
    b.write_ue(0).unwrap();
    message(224, b)
}

fn group(n: usize, messages: &[Vec<u8>]) -> Vec<VvcNalUnit> {
    let mut u = picture(n, &[]);
    u.extend(messages.iter().map(|m| suffix(0, m)));
    u
}

#[test]
fn face_video_sources_are_logical_in_each_nal_and_decoding_order_does_not_use_poc() {
    let mut r = VvcAccessUnitAssembler::default();
    let f = face(7, 0, true);
    let e = enhancement(3, 7, 0, true, 1);
    let first = next(
        &mut r,
        &group(
            0,
            &[
                [f.clone(), e].concat(),
                face(7, 1, false),
                enhancement(3, 7, 1, false, 4),
            ],
        ),
    );
    let updates = first.face_video_updates().collect::<Vec<_>>();
    assert_eq!(updates.len(), 4);
    assert_eq!(updates[0].association, Face);
    assert_eq!(
        updates[1].association,
        Associated {
            nal: 7,
            rbsp_offset: 2
        }
    );
    assert_eq!(updates[1].rbsp_offset, f.len() as u32 + 2);
    assert_eq!(
        updates[3].association,
        Associated {
            nal: 8,
            rbsp_offset: 2
        }
    );
    for i in 0..2 {
        let expected = Some(VvcFaceVideoBaseSource {
            aus_ago: 0,
            nal: 7,
            rbsp_offset: updates[i].rbsp_offset,
        });
        assert_eq!(updates[i].base, expected);
        assert_eq!(updates[2 + i].base, expected);
    }
    next(&mut r, &picture(1, &[]));
    let mut candidate = r.clone();
    let bad = group(2, &[face(7, 0, false), enhancement(3, 7, 0, false, 5)]);
    assert_eq!(single(&mut candidate, &bad), Err(4));
    // A failed transaction did not publish a replacement. A cold
    // restart also must not invent the old predictor or its precision.
    let selected = group(2, &[face(7, 0, false), enhancement(3, 7, 0, false, 4)]);
    let later = next(&mut r, &selected);
    for (i, u) in later.face_video_updates().enumerate() {
        assert_eq!(
            u.base,
            Some(VvcFaceVideoBaseSource {
                aus_ago: 2,
                nal: 7,
                rbsp_offset: updates[i].rbsp_offset
            })
        );
    }
    let mut cold = VvcAccessUnitAssembler::try_with_parameter_sets(&vtm()[1..5]).unwrap();
    assert!(
        next(&mut cold, &bad)
            .face_video_updates()
            .all(|u| u.base.is_none())
    );
    assert_eq!(single(&mut r, &group(0, &[face(7, 0, false)])), Err(7));
}

#[test]
fn face_video_validates_counts_associated_instance_order_and_byte_identity() {
    let f = || face(7, 0, true);
    let e = || enhancement(3, 7, 0, true, 0);
    let g = || face(8, 0, true);
    let h = || enhancement(2, 8, 0, true, 0);
    let err = |messages: &[Vec<u8>]| {
        single(&mut VvcAccessUnitAssembler::default(), &group(0, messages)).unwrap_err()
    };
    assert_eq!(err(&[face(7, 1, false)]), 7);
    assert_eq!(err(&[f(), face(7, 2, false)]), 8);
    assert_eq!(err(&[e(), f()]), 8);
    assert_eq!(err(&[f(), enhancement(3, 7, 0, false, 0)]), 8);
    assert_eq!(err(&[f(), g(), h(), e()]), 10);
    assert_eq!(err(&[f(), face(7, 1, false), e()]), 9);
    assert_eq!(err(&[f(), e(), enhancement(3, 7, 0, true, 1)]), 9);
    let mut other = f();
    other[1] += 1;
    other.push(0x80); // same parsed values, different extension bytes
    assert_eq!(err(&[f(), other]), 8);

    // A reserved network transport still carries an unambiguous instance
    // number. Ignoring the network must not mask a conflicting repetition.
    let unused = || reserved_mode(7, None);
    let extra = || reserved_mode(3, Some(7));
    assert_eq!(err(&[unused(), f()]), 8);
    assert_eq!(err(&[f(), unused()]), 8);
    assert_eq!(err(&[f(), extra(), e()]), 9);
    assert_eq!(err(&[f(), e(), extra()]), 9);
    let ignored = next(
        &mut VvcAccessUnitAssembler::default(),
        &group(0, &[unused(), unused()]),
    );
    assert_eq!(
        ignored
            .face_video_updates()
            .filter(|u| u.association == Ignored)
            .count(),
        2
    );
    let ok = next(
        &mut VvcAccessUnitAssembler::default(),
        &group(0, &[f(), f(), e(), e(), g(), h()]),
    );
    let updates = ok.face_video_updates().collect::<Vec<_>>();
    assert_eq!(updates.len(), 6);
    assert_eq!(
        updates[3].association,
        Associated {
            nal: 7,
            rbsp_offset: 2
        }
    );
    assert_eq!(
        updates[5].association,
        Associated {
            nal: 11,
            rbsp_offset: 2
        }
    );
}

#[test]
fn face_video_missing_ignored_and_damaged_are_distinct_and_cannot_supply_a_layout() {
    let mut r = VvcAccessUnitAssembler::default();
    let aa = group(
        0,
        &[
            face(256, 0, false),
            enhancement(512, 7, 0, true, 0),
            face(7, 0, true),
            enhancement(256, 7, 0, true, 0),
        ],
    );
    assert_eq!(single(&mut r.clone(), &aa), Err(9));
    let ok = group(
        0,
        &[
            face(256, 0, false),
            enhancement(512, 9, 0, true, 0),
            face(7, 0, true),
            enhancement(256, 7, 0, true, 0),
        ],
    );
    let au = next(&mut r, &ok);
    assert_eq!(
        au.face_video_updates()
            .map(|v| v.association)
            .collect::<Vec<_>>(),
        [Ignored, MissingFace, Face, Ignored]
    );
    let current = group(
        1,
        &[
            face(7, 0, false),
            enhancement(512, 7, 0, false, 5),
            vec![223, 0],
            enhancement(3, 9, 0, true, 0),
        ],
    );
    let au = next(&mut r, &current);
    let updates = au.face_video_updates().collect::<Vec<_>>();
    assert_eq!(updates[1].base, None);
    assert_eq!(updates[2].association, Unknown);
    assert_eq!(updates[3].association, Unknown);
    let later = next(&mut r, &group(2, &[face(7, 0, false)]));
    assert!(later.face_video_updates().next().unwrap().base.is_none());
}

#[test]
fn face_video_checks_both_physical_pus_before_selection_and_indexes_the_retained_au() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ols.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..15].iter().map(|n| n.nal.clone()).collect();
    units.insert(9, suffix(0, &face(7, 0, true)));
    // Same GFV id in a different layer does not establish a match.
    units.push(suffix(3, &enhancement(3, 7, 0, true, 1)));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let original = physical(units.clone()).unwrap();
    let layer = VvcLayerId::try_from(3).unwrap();
    let event = original.face_video_updates(layer).next().unwrap();
    assert_eq!(
        (event.nal, event.association, event.base),
        (16, MissingFace, None)
    );
    let mut broken = units.clone();
    broken.push(suffix(3, &face(7, 0, true)));
    assert_eq!(physical(broken.clone()).err(), Some(17));
    let mut no_base = units.clone();
    no_base[16] = suffix(3, &face(7, 0, false));
    assert_eq!(physical(no_base).err(), Some(16));
    for i in [0, 1] {
        let plan = survey
            .select(
                &original,
                Some(VvcOperatingPoint::try_new(i, 0).unwrap()),
                None,
            )
            .unwrap();
        assert!(
            plan.extract_au(broken.iter().cloned().zip(0..).collect())
                .is_err()
        );
        let mut reader = plan.assembler().unwrap();
        for (n, tag) in plan.extract_au(original.units().to_vec()).unwrap() {
            reader.push(n, tag).unwrap();
        }
        let selected = reader.finish_access_unit().unwrap().unwrap();
        let mut updates = selected.face_video_updates();
        let update = updates.next().unwrap();
        assert!(updates.next().is_none());
        assert_eq!(
            *selected.units()[update.nal].1.original(),
            if i == 0 { 9 } else { 16 }
        );
        assert_eq!(update.association, if i == 0 { Face } else { MissingFace });
    }
}

#[test]
fn face_video_layered_associations_use_their_own_pu_and_whole_au_coordinates() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ilrp.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..13].iter().map(|n| n.nal.clone()).collect();
    let local = |l| {
        suffix(
            l,
            &[face(7, 0, true), enhancement(3, 7, 0, true, l.into())].concat(),
        )
    };
    units.insert(8, local(0));
    units.push(local(1));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let original = physical(units).unwrap();
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&original, None, None).unwrap() else {
        panic!()
    };
    let mut reader = plan.assembler().unwrap();
    for (n, tag) in plan.extract_au(original).unwrap() {
        reader.push(n, tag).unwrap();
    }
    let selected = reader.finish().unwrap().unwrap();
    for (i, pu) in selected.pictures().enumerate() {
        let events = pu.face_video_updates().collect::<Vec<_>>();
        assert!(
            selected
                .face_video_updates(pu.layer_id())
                .eq(events.iter().copied())
        );
        assert_eq!(events.len(), 2);
        let nal = events[0].nal;
        assert_eq!(events[1].nal, nal);
        assert_eq!(
            events[1].association,
            Associated {
                nal,
                rbsp_offset: 2
            }
        );
        assert_eq!(
            *selected.units()[nal].1.original(),
            if i == 0 { 8 } else { 14 }
        );
    }
}

fn delta(id: u32, count: u16, dx: u64) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_ue(id.into()).unwrap();
    b.write_ue(count.into()).unwrap();
    if count == 0 {
        b.write_bits(2, 0).unwrap();
    }
    b.write_bits(3, 3).unwrap(); // confidence 0, coordinates, predicted
    b.write_ue(dx).unwrap();
    if dx != 0 {
        b.write_bit(true);
    }
    b.write_ue(0).unwrap();
    b.write_bit(false);
    message(223, b)
}

fn reserved_mode(id: u32, target: Option<u32>) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_ue(id.into()).unwrap();
    if let Some(face) = target {
        b.write_ue(face.into()).unwrap();
    }
    b.write_ue(0).unwrap();
    b.write_bit(true); // base
    b.write_bit(true); // network signalled
    b.write_ue(2).unwrap(); // reserved transport
    if target.is_some() {
        b.write_bits(3, 2).unwrap();
        b.write_ue(1).unwrap(); // different precision from enhancement()
        b.write_ue(0).unwrap();
        b.write_ue(0).unwrap();
        message(224, b)
    } else {
        b.write_bit(false);
        b.write_bits(9, 0b010110110).unwrap();
        message(223, b)
    }
}

#[test]
fn face_video_reserved_mode_cannot_reuse_a_superseded_predictor() {
    let mut r = VvcAccessUnitAssembler::default();
    next(&mut r, &group(0, &[face(7, 0, true), face(8, 0, true)]));
    let au = next(&mut r, &group(1, &[reserved_mode(7, None)]));
    let ignored = au.face_video_updates().next().unwrap();
    assert_eq!((ignored.association, ignored.base), (Ignored, None));
    let au = next(&mut r, &group(2, &[delta(7, 0, 4), delta(8, 0, 4)]));
    let updates = au.face_video_updates().collect::<Vec<_>>();
    assert_eq!(updates[0].base, None);
    assert!(au.face_video_context(3).is_none());
    assert_eq!(updates[1].base.unwrap().aus_ago, 2);
    assert!(au.face_video_context(4).is_some());
}

#[test]
fn face_video_reserved_mode_is_an_unknown_predecessor_for_that_id_only() {
    let mut r = VvcAccessUnitAssembler::default();
    let au = next(&mut r, &group(0, &[reserved_mode(7, None)]));
    assert_eq!(au.face_video_updates().next().unwrap().association, Ignored);
    let au = next(&mut r.clone(), &group(1, &[delta(7, 0, 4)]));
    assert!(au.face_video_updates().next().unwrap().base.is_none());
    assert_eq!(single(&mut r.clone(), &group(1, &[delta(8, 0, 4)])), Err(3));
    let au = next(
        &mut r.clone(),
        &group(1, &[reserved_mode(7, None), delta(7, 1, 4)]),
    );
    assert!(au.face_video_updates().nth(1).unwrap().base.is_none());
    next(&mut r, &group(1, &[face(7, 0, true)]));
    let au = next(&mut r, &group(2, &[delta(7, 0, 4)]));
    assert_eq!(
        au.face_video_updates()
            .next()
            .unwrap()
            .base
            .unwrap()
            .aus_ago,
        1
    );
    assert!(au.face_video_context(3).is_some());
    assert_eq!(single(&mut r, &group(0, &[delta(7, 0, 4)])), Err(7));
}

#[test]
fn face_video_reserved_mode_drops_only_the_associated_enhancement_precision() {
    let mut r = VvcAccessUnitAssembler::default();
    next(
        &mut r,
        &group(0, &[face(7, 0, true), enhancement(3, 7, 0, true, 1)]),
    );
    let bad = group(2, &[face(7, 0, false), enhancement(3, 7, 0, false, 5)]);
    let mut missing = r.clone();
    // No corresponding GFV in this PU, so this GEFV cannot change the layout.
    next(&mut missing, &group(1, &[reserved_mode(3, Some(7))]));
    assert_eq!(single(&mut missing, &bad), Err(4));
    // An unreadable counterpart is distinct from an absent one. It
    // cannot establish new GEFV parameters or preserve the previous ones.
    let mut unavailable = r.clone();
    let au = next(
        &mut unavailable,
        &group(1, &[reserved_mode(7, None), enhancement(3, 7, 0, true, 1)]),
    );
    assert_eq!(au.face_video_updates().nth(1).unwrap().association, Unknown);
    assert!(
        next(&mut unavailable, &bad)
            .face_video_updates()
            .all(|u| u.base.is_none())
    );
    let au = next(
        &mut r,
        &group(1, &[face(7, 0, true), reserved_mode(3, Some(7))]),
    );
    assert_eq!(au.face_video_updates().nth(1).unwrap().association, Ignored);
    let au = next(&mut r, &bad);
    let updates = au.face_video_updates().collect::<Vec<_>>();
    assert_eq!(updates[0].base.unwrap().aus_ago, 1);
    assert_eq!(
        updates[1].association,
        Associated {
            nal: 3,
            rbsp_offset: 2
        }
    );
    assert!(updates[1].base.is_none());
}

fn inspect_delta(
    nal: &VvcNalUnit,
    context: &VvcFaceVideoContext,
) -> (
    std::sync::Arc<codec_h26x::VvcSeiMessages>,
    wire_codec::SyntaxTree,
) {
    use wire_codec::WireEncode;
    let raw = nal.encode_to_bytes().unwrap();
    let ctx = VvcNalContext::FaceVideo(context);
    let ordinary =
        VvcInspectedNal::decode_wire_with(&mut ByteReader::from_bytes(raw.clone()), ctx).unwrap();
    let inspected = VvcInspectedNal::inspect_bytes_with(raw.clone(), ctx);
    assert_eq!(inspected.parsed.unwrap(), ordinary);
    if inspected.tree.diagnostics.is_empty() {
        assert_coverage(&inspected.tree, raw.len());
    }
    let VvcInspectedSyntax::Basic {
        syntax: VvcSyntax::Sei(messages),
        ..
    } = ordinary.syntax
    else {
        panic!()
    };
    (messages, inspected.tree)
}

#[test]
fn face_video_wire_uses_the_exact_inherited_layout_and_unmodified_physical_position() {
    use codec_h26x::VvcFaceVideoSignal as S;
    let mut r = VvcAccessUnitAssembler::default();
    let first = next(&mut r, &group(0, &[face(7, 0, true)]));
    assert!(first.face_video_context(7).is_none());
    let make = |id, dx| [vec![5, 16], vec![0; 16], delta(id, 0, dx), vec![147, 1, 1]].concat();
    let u = group(1, &[make(7, 4)]);
    let au = next(&mut r, &u);
    let ctx = au.face_video_context(3).unwrap().clone();
    assert!(ctx.retained_heap_bytes() > 0);
    let unresolved = |signal| {
        matches!(
            signal,
            S::Face {
                prediction: Some(_),
                ..
            }
        )
    };
    let update = au.face_video_updates().next().unwrap();
    assert!(unresolved(update.signal));
    assert_eq!(update.rbsp_offset, 20);
    assert_eq!(update.base.unwrap().aus_ago, 1);
    let (parsed, tree) = inspect_delta(&u[3], &ctx);
    assert!(matches!(
        parsed.face_video_payloads().next().unwrap().2,
        S::Face {
            prediction: None,
            ..
        }
    ));
    // 2-byte NAL header, 20 logical bytes, seven physical EPBs
    // and thirteen GFV header bits precede the first predicted value.
    let name = "keypoints.point[0].gfv_coordinate_dx_abs";
    let n = tree.find_by_path(name).unwrap();
    assert_eq!(
        (n.span.start, n.span.effective_bits),
        (BitPos::new(30, 5), 5)
    );
    assert_eq!(tree.node_at_bit(n.span.start), BitHit::Node(n.id));
    // A different payload start, GFV identity or layer cannot borrow this table.
    for other in [
        suffix(0, &delta(7, 0, 4)),
        suffix(0, &make(6, 4)),
        suffix(1, &make(7, 4)),
    ] {
        let (m, t) = inspect_delta(&other, &ctx);
        assert!(unresolved(m.face_video_payloads().next().unwrap().2));
        assert!(t.find_by_path(name).is_none());
    }
    let (bad, t) = inspect_delta(&suffix(0, &make(7, 5)), &ctx);
    assert_eq!(bad.messages.last().unwrap().header.kind, 147);
    let field = t.find_by_path(name).unwrap();
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(t.diagnostics[0].node_id, field.id);
    assert!(matches!(
        bad.face_video_payloads().next().unwrap().2,
        S::InvalidFace
    ));
    drop(au);
    assert_eq!(inspect_delta(&u[3], &ctx).0, parsed);
}

#[test]
fn face_video_wire_same_nal_repeats_and_projected_pus_keep_distinct_layouts() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ilrp.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..13].iter().map(|n| n.nal.clone()).collect();
    let local = |layer, target| {
        suffix(
            layer,
            &[
                face(target, 0, true),
                delta(target, 1, 4),
                delta(target, 1, 4),
            ]
            .concat(),
        )
    };
    units.insert(8, local(0, 7));
    units.push(local(1, 12));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let source = physical(units).unwrap();
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&source, None, None).unwrap() else {
        panic!()
    };
    for n in [8, 14] {
        let (m, _) = inspect_delta(&source.units()[n].0, source.face_video_context(n).unwrap());
        assert_eq!(m.face_video_payloads().count(), 3);
    }
    let mut reader = plan.assembler().unwrap();
    for (n, tag) in plan.extract_au(source).unwrap() {
        reader.push(n, tag).unwrap();
    }
    let selected = reader.finish().unwrap().unwrap();
    for pu in selected.pictures() {
        let e = pu.face_video_updates().nth(1).unwrap();
        let ctx = selected.face_video_context(e.nal).unwrap();
        let (m, _) = inspect_delta(&selected.units()[e.nal].0, ctx);
        assert!(m.face_video_payloads().skip(1).all(|(_, _, s, _)| matches!(
            s,
            codec_h26x::VvcFaceVideoSignal::Face {
                prediction: None,
                ..
            }
        )));
    }
}
