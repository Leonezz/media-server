//! H.274 §8.37 and H.266 D.12.17. Declarations and placeholder octets
//! only. No external resource, signature or authentication is needed.
use super::*;
use VvcSignedContentAssociation::{Declared, Ignored, Unknown};
use codec_h26x::VvcSignedContentSignal as Signal;

const SELECT: [u8; 4] = [221, 2, 7, 0];

fn verification(id: u8, sub: u8, end: bool) -> [u8; 9] {
    [
        222,
        7,
        id,
        sub,
        0,
        0,
        0,
        0xaa,
        if end { 0xc0 } else { 0x40 },
    ]
}

fn init(id: u8, implicit: bool, start: bool, signing: bool) -> Vec<u8> {
    // Certificate mode, two substreams, one depends on zero.
    let flags = 0x80 | u8::from(implicit) << 6 | u8::from(start) << 5 | u8::from(signing) << 4;
    vec![220, 8, id, 2, 0x42, flags, b'x', b':', b'z', 0]
}

fn group(id: usize, init: Vec<u8>, select: &[u8], verify: &[u8]) -> Vec<VvcNalUnit> {
    let mut u = picture(
        id,
        if select.is_empty() {
            &[]
        } else {
            std::slice::from_ref(&select)
        },
    );
    if !init.is_empty() {
        u.insert(1, prefix(0, init));
    }
    if !verify.is_empty() {
        u.push(suffix(0, verify));
    }
    u
}

#[test]
fn signed_content_history_is_per_system_in_decoding_order_and_only_closes_on_evidence() {
    let a = init(7, false, true, true);
    let b = init(170, false, true, false);
    let aa = group(0, [a.as_slice(), b.as_slice()].concat(), &SELECT, &[]);
    let mut r = VvcAccessUnitAssembler::default();
    let au = next(&mut r, &aa);
    let records = au.signed_content_updates().collect::<Vec<_>>();
    assert_eq!(records.len(), 3);
    assert_eq!((records[0].nal, records[0].rbsp_offset), (1, 2));
    assert_eq!((records[1].nal, records[1].rbsp_offset), (1, 12));
    assert_eq!((records[2].nal, records[2].rbsp_offset), (6, 2));
    assert!(
        records
            .iter()
            .all(|r| r.whole_picture && r.association == Declared { aus_ago: 0 })
    );
    let bad = group(1, init(7, false, false, true), &[], &[]);
    assert_eq!(single(&mut r.clone(), &bad), Err(1));
    // A bare input boundary is not an EOB. A new period or CVS is.
    assert!(single(&mut VvcAccessUnitAssembler::default(), &aa).is_ok());
    let next_cvs = picture(0, &[]);
    assert_eq!(single(&mut r.clone(), &next_cvs), Err(1));
    let mid = group(1, vec![], &[], &[]);
    assert_eq!(next(&mut r, &mid).signed_content_updates().count(), 0);
    let close = group(
        2,
        vec![],
        &[],
        &[verification(7, 0, true), verification(170, 0, true)].concat(),
    );
    let au = next(&mut r, &close);
    let updates = au.signed_content_updates().collect::<Vec<_>>();
    assert_eq!(updates.len(), 2);
    assert!(
        updates
            .iter()
            .all(|e| matches!(e.signal, Signal::Verification(_))
                && e.association == Declared { aus_ago: 2 })
    );
    assert!(single(&mut r, &next_cvs).is_ok());
    // No prior binding after a new CVS, and an error resets the assembler.
    assert_eq!(single(&mut r, &group(1, vec![], &SELECT, &[])), Err(1));
    assert!(single(&mut r, &aa).is_ok());
}

#[test]
fn signed_content_requires_a_single_early_initializer_and_valid_substream_numbers() {
    let a = init(7, false, true, true);
    let mut late = picture(0, &[&a]);
    assert_eq!(physical(late.clone()).err(), Some(5));
    late.insert(1, prefix(0, a.clone()));
    assert_eq!(physical(late).err(), Some(5 + 1));
    for (init, select) in [
        ([a.clone(), a.clone()].concat(), vec![]),
        ([SELECT.as_slice(), a.as_slice()].concat(), vec![]),
    ] {
        assert_eq!(physical(group(0, init, &select, &[])).err(), Some(1));
    }
    for bad in [SELECT.to_vec(), verification(7, 0, true).to_vec()] {
        let units = if bad[0] == 221 {
            group(0, vec![], &bad, &[])
        } else {
            group(0, vec![], &[], &bad)
        };
        assert_eq!(
            physical(units).err(),
            Some(if bad[0] == 221 { 5 } else { 7 })
        );
    }
    for bad in [2, 255] {
        assert_eq!(
            physical(group(0, a.clone(), &[221, 2, 7, bad], &[])).err(),
            Some(6)
        );
        assert_eq!(
            physical(group(0, a.clone(), &[], &verification(7, bad, true))).err(),
            Some(8)
        );
    }
    let mut r = VvcAccessUnitAssembler::default();
    next(&mut r, &picture(0, &[]));
    assert_eq!(single(&mut r, &group(1, a, &[], &[])), Err(1));
}

#[test]
fn signed_content_selection_repeats_and_suffix_inference_follow_the_active_flags() {
    let a = init(7, true, true, true);
    let no = init(7, false, true, false);
    let one = [221, 2, 7, 1];
    let valid = group(0, a.clone(), &SELECT, &SELECT);
    assert!(physical(valid).is_ok());
    assert!(physical(group(0, a.clone(), &[], &SELECT)).is_ok());
    assert!(physical(group(0, a.clone(), &one, &one)).is_ok());
    for (start, pre, post, index) in [
        (a.clone(), &SELECT[..], &one[..], 9),
        (a.clone(), &[], &one, 8),
        (no.clone(), &[], &SELECT, 8),
        (no.clone(), &SELECT, &SELECT, 9),
    ] {
        assert_eq!(physical(group(0, start, pre, post)).err(), Some(index));
    }
    let transfer = [147, 1, 18];
    let after = [&SELECT[..], &transfer].concat();
    let before = [&transfer[..], &SELECT].concat();
    assert!(physical(group(0, a.clone(), &after, &[])).is_ok());
    assert!(physical(group(0, no, &before, &[])).is_ok());
    assert_eq!(physical(group(0, a.clone(), &before, &[])).err(), Some(6));
    let same_nal = [&SELECT[..], &verification(7, 0, true)].concat();
    assert_eq!(physical(group(0, a.clone(), &[], &same_nal)).err(), Some(8));
    let mut late = group(0, a, &[], &verification(7, 0, true));
    late.push(suffix(0, &SELECT));
    assert_eq!(physical(late).err(), Some(9));
}

#[test]
fn signed_content_ignored_system_does_not_break_another_systems_selection_prefix() {
    let mut reserved = init(7, false, true, true);
    reserved[4..6].copy_from_slice(&[0x65, 0x60]); // retrieval mode 2, signing flag set
    let valid = init(8, true, true, true);
    let both = [reserved, valid.clone()].concat();
    let signed = [221, 2, 8, 0];
    let leading = [SELECT, signed].concat();
    // Both prefix and suffix NALs can select multiple systems. The
    // reserved one does not supply a usable assignment or consume ID 8.
    let au = physical(group(0, both.clone(), &leading, &leading)).unwrap();
    let declared = Declared { aus_ago: 0 };
    assert!(
        au.signed_content_updates(VvcLayerId::BASE)
            .map(|u| (u.nal, u.rbsp_offset, u.association))
            .eq([
                (1, 2, Ignored),
                (1, 12, declared),
                (6, 2, Ignored),
                (6, 6, declared),
                (9, 2, Ignored),
                (9, 6, declared),
            ])
    );
    // Ignoring one system must not mask an unrelated message or a
    // known unsigned selection before ID 8.
    let separated = [&SELECT[..], &[147, 1, 18], &signed].concat();
    assert_eq!(physical(group(0, both, &separated, &[])).err(), Some(6));
    for start in [false, true] {
        let unsigned = [init(7, false, start, false), valid.clone()].concat();
        assert_eq!(physical(group(0, unsigned, &leading, &[])).err(), Some(6));
    }
}

#[test]
fn signed_content_sparse_idr_does_not_prove_a_source_refresh_au() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ols.vvc").as_slice())
            .unwrap();
    let mut first: Vec<_> = stream.units()[..15].iter().map(|u| u.nal.clone()).collect();
    let survey: VvcLayerSurvey = first.iter().map(VvcNalUnit::header).collect();
    let declarations = [
        prefix(3, SELECT.to_vec()),
        suffix(3, &verification(7, 0, true)),
    ];
    let mut sparse = first[13..].to_vec();
    sparse.insert(0, declarations[0].clone());
    sparse.push(declarations[1].clone());
    first.insert(2, prefix(0, init(7, false, true, true)));
    let au = physical(first.clone()).unwrap();
    // The same layer 3 IDR and declarations in a complete refresh AU
    // require a local initializer, even if layer 3 will be discarded.
    first.remove(2);
    first.insert(13, declarations[0].clone());
    first.push(declarations[1].clone());
    for index in [0, 1] {
        let target = VvcOperatingPoint::try_new(index, 0).unwrap();
        for plan in [
            survey.select(&au, Some(target), None).unwrap(),
            VvcIndependentSubBitstream::try_new(
                &first[2],
                target,
                first.iter().map(VvcNalUnit::header),
            )
            .unwrap(),
        ] {
            let project =
                |units: &[VvcNalUnit]| plan.extract_au(units.iter().cloned().zip(0..).collect());
            let kept = project(&sparse).unwrap();
            assert_eq!(kept.is_empty(), index == 0);
            if index == 1 {
                assert_eq!(kept[0].0, declarations[0]);
                assert_eq!(kept.last().unwrap().0, declarations[1]);
            }
            for kind in [
                VvcNaluType::IdrNLp,
                VvcNaluType::CraNut,
                VvcNaluType::GdrNut,
            ] {
                // Header-only classification. Neither CRA nor GDR needs
                // to start a new CVS to require a local initialization.
                let mut complete = first.clone();
                for n in &mut complete {
                    let mut h = n.header();
                    if h.nal_unit_type.is_vcl() {
                        h.nal_unit_type = kind;
                        let mut body = n.payload().to_vec();
                        if kind == VvcNaluType::GdrNut {
                            body[0] |= 0x10; // embedded ph_gdr_pic_flag
                        }
                        *n = VvcNalUnit::try_new(h, body.into()).unwrap();
                    }
                }
                assert!(matches!(
                    project(&complete),
                    Err(VvcCodecError::InvalidPicture {
                        reason: "signed content without DSCI in refresh AU",
                    })
                ));
            }
            let mut mixed = first.clone();
            // Layer 0 TRAIL and layer 3 IDR do not form an IRAP AU.
            mixed[7] = stream.units()[16].nal.clone();
            assert!(project(&mixed).is_ok());
            mixed[7] = first[7].clone();
            let mut h = mixed[7].header();
            h.nal_unit_type = VvcNaluType::IdrWRadl;
            mixed[7] = VvcNalUnit::try_new(h, mixed[7].payload().clone()).unwrap();
            assert!(matches!(
                project(&mixed),
                Err(VvcCodecError::InvalidPicture {
                    reason: "different NAL types in a refresh AU",
                })
            ));
        }
    }
}

#[test]
fn signed_content_first_verification_end_consistency_and_unfinished_epochs() {
    let a = init(7, false, true, true);
    let open = verification(7, 0, false);
    let done = verification(7, 0, true);
    assert_eq!(
        physical(group(0, a.clone(), &[], &verification(7, 1, true))).err(),
        Some(8)
    );
    assert_eq!(
        physical(group(
            0,
            a.clone(),
            &[],
            &[done, verification(7, 1, false)].concat()
        ))
        .err(),
        Some(8)
    );
    let mut r = VvcAccessUnitAssembler::default();
    next(&mut r, &group(0, a.clone(), &[], &open));
    let continuation = group(1, init(7, false, false, true), &SELECT, &done);
    assert!(single(&mut r.clone(), &continuation).is_ok());
    assert_eq!(
        single(&mut r.clone(), &group(1, a.clone(), &[], &[])),
        Err(1)
    );
    assert_eq!(single(&mut r.clone(), &picture(1, &[])), Err(1));
    assert_eq!(single(&mut r.clone(), &picture(0, &[])), Err(1));
    let mut r = VvcAccessUnitAssembler::default();
    next(&mut r, &group(0, a.clone(), &[], &done));
    assert_eq!(single(&mut r, &continuation), Err(1));
    for (end, accepted) in [(&[][..], false), (&open, false), (&done, true)] {
        let mut r = VvcAccessUnitSplitter::default();
        let units = group(0, a.clone(), &[], end);
        for (i, nal) in units.into_iter().enumerate() {
            assert!(r.push(nal, i).unwrap().is_none());
        }
        let close = r.push(nal(VvcNaluType::EobNut, &[]), 99);
        assert_eq!(close.is_ok(), accepted);
    }
}

#[test]
fn signed_content_ignored_broken_and_partial_inputs_never_establish_verified_status() {
    let mut reserved = init(7, false, true, false);
    reserved[3] = 7;
    let raw = group(0, reserved, &[221, 2, 7, 200], &verification(7, 255, true));
    let au = physical(raw).unwrap();
    assert!(
        au.signed_content_updates(VvcLayerId::BASE)
            .map(|e| e.association)
            .eq([Ignored, Unknown, Unknown])
    );
    let mut future = init(7, false, true, false);
    future[4..6].copy_from_slice(&[0x65, 0x40]); // retrieval mode 2
    let au = physical(group(
        0,
        future,
        &[221, 2, 7, 200],
        &verification(7, 255, true),
    ))
    .unwrap();
    assert!(
        au.signed_content_updates(VvcLayerId::BASE)
            .map(|e| e.association)
            .eq([Ignored; 3])
    );
    let mut r = VvcAccessUnitAssembler::default();
    next(&mut r, &group(0, init(7, false, true, false), &[], &[]));
    let damaged = group(1, vec![], &[221, 1, 7, 221, 2, 7, 255], &[]);
    assert_eq!(single(&mut r, &damaged), Err(1));
    let mut r = VvcAccessUnitAssembler::default();
    let cold = group(0, init(7, false, false, false), &SELECT, &[]);
    assert!(
        next(&mut r, &cold)
            .signed_content_updates()
            .all(|e| e.association == Unknown)
    );
    let broken = group(1, vec![220, 1, 7], &SELECT, &[]);
    let au = next(&mut r, &broken);
    assert!(
        au.signed_content_updates()
            .all(|e| e.association == Unknown)
    );
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-subpic-id31.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..6].iter().map(|u| u.nal.clone()).collect();
    units.insert(2, prefix(0, [&[133, 6, 0x5a, 0xe0][..], &SELECT].concat()));
    let group = physical(units).unwrap();
    let local = group
        .signed_content_updates(VvcLayerId::BASE)
        .next()
        .unwrap();
    assert!(!local.whole_picture);
    assert_eq!(
        (local.nal, local.rbsp_offset, local.association),
        (2, 6, Unknown)
    );
}

#[test]
fn signed_content_all_pus_are_members_before_ols_filtering_but_projected_sources_are_local() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ols.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..15].iter().map(|u| u.nal.clone()).collect();
    units.insert(2, prefix(0, init(7, true, true, true)));
    // MaxNumSubLrs * layer 3 + 0 is outside the two declared streams.
    assert_eq!(physical(units.clone()).err(), Some(14));
    // Explicitly assign layer 3 to VSS 1 instead, then close both.
    units.insert(14, prefix(3, vec![221, 2, 7, 1]));
    units.insert(10, suffix(0, &verification(7, 0, true)));
    units.push(suffix(3, &verification(7, 1, true)));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let au = physical(units.clone()).unwrap();
    let layer = VvcLayerId::try_from(3).unwrap();
    let original = au.signed_content_updates(layer).collect::<Vec<_>>();
    assert_eq!(original.len(), 2);
    assert_eq!((original[0].nal, original[1].nal), (15, 18));
    assert!(
        original
            .iter()
            .all(|v| v.association == Declared { aus_ago: 0 })
    );
    let mut broken = units.clone();
    broken[15] = prefix(3, SELECT.to_vec());
    assert_eq!(physical(broken.clone()).err(), Some(15));
    for i in [0, 1] {
        let plan = survey
            .select(&au, Some(VvcOperatingPoint::try_new(i, 0).unwrap()), None)
            .unwrap();
        assert!(
            plan.extract_au(broken.iter().cloned().zip(0..).collect())
                .is_err()
        );
        let mut reader = plan.assembler().unwrap();
        for (n, source) in plan.extract_au(au.units().to_vec()).unwrap() {
            assert!(reader.push(n, source).unwrap().is_none());
        }
        let picture = reader.finish_access_unit().unwrap().unwrap();
        let updates = picture.signed_content_updates().collect::<Vec<_>>();
        let expected = if i == 0 { [2, 10] } else { [15, 18] };
        assert_eq!(
            updates
                .iter()
                .map(|u| *picture.units()[u.nal].1.original())
                .collect::<Vec<_>>(),
            expected
        );
        assert!(updates.iter().all(|u| u.association == Unknown));
    }
}

#[test]
fn signed_content_layered_pictures_keep_whole_au_coordinates_and_the_real_vps_assignment() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ilrp.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..13].iter().map(|u| u.nal.clone()).collect();
    units.insert(2, prefix(0, init(7, true, true, true)));
    units.insert(9, suffix(0, &verification(7, 0, true)));
    units.push(suffix(1, &verification(7, 1, true)));
    let mut broken = units.clone();
    // Now both layers implicitly use 0. The second PU follows its DSCV.
    broken[2] = prefix(0, init(7, false, true, true));
    assert_eq!(physical(broken).err(), Some(13));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let au = physical(units).unwrap();
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&au, None, None).unwrap() else {
        panic!()
    };
    let mut r = plan.assembler().unwrap();
    for (n, tag) in plan.extract_au(au).unwrap() {
        r.push(n, tag).unwrap();
    }
    let out = r.finish().unwrap().unwrap();
    for (idx, pu) in out.pictures().enumerate() {
        let events = pu.signed_content_updates().collect::<Vec<_>>();
        assert_eq!(
            events,
            out.signed_content_updates(pu.layer_id())
                .collect::<Vec<_>>()
        );
        assert_eq!(events.len(), 2 - idx);
        let event = events.last().unwrap();
        assert_eq!(
            *out.units()[event.nal].1.original(),
            if idx == 0 { 9 } else { 15 }
        );
        assert!(
            matches!(event.signal,Signal::Verification(v) if usize::from(v.dscv_verification_substream_id)==idx)
        );
    }
}
