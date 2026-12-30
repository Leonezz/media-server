//! H.266 D.8–D.10 apply to the CVS, before temporal and layer extraction.
use super::*;
use codec_h26x::{VvcAuxiliaryId, VvcLayerRole};

mod alpha;
mod face;
mod film_grain;
mod hash;
mod inclusion;
mod masks;
mod neural;
mod processing;
mod regions;
mod signed;
mod text;

fn manifest(entries: &[(u16, u8)]) -> Vec<u8> {
    let mut m = vec![200, (2 + 3 * entries.len()) as u8];
    m.extend((entries.len() as u16).to_be_bytes());
    for &(target, description) in entries {
        m.extend(target.to_be_bytes());
        m.push(description);
    }
    m
}

fn indication(target: u16, byte: u8) -> Vec<u8> {
    let mut m = vec![201, 6];
    m.extend(target.to_be_bytes());
    m.extend([0, 0, 7, byte]);
    m
}

pub(super) fn nested(data: &[u8]) -> Vec<u8> {
    let mut outer = vec![133, (1 + data.len()) as u8, 0x30];
    outer.extend(data);
    outer
}

fn picture(id: usize, messages: &[&[u8]]) -> Vec<VvcNalUnit> {
    let (range, index) = [(0..7, 5), (7..10, 1), (10..13, 1)][id].clone();
    let mut units = vtm()[range].to_vec();
    units.splice(index..index, messages.iter().map(|m| prefix(0, m.to_vec())));
    units
}

pub(super) fn single(
    reader: &mut VvcAccessUnitAssembler<usize>,
    units: &[VvcNalUnit],
) -> Result<(), usize> {
    for (i, n) in units.iter().enumerate() {
        assert!(reader.push(n.clone(), i).map_err(|_| i)?.is_none());
    }
    let mut at = None;
    let result = reader.finish_tracked(|&i| at = Some(i), Err, |_| {});
    assert!(result.map_err(|_| at.unwrap())?.is_some());
    Ok(())
}

const CREI: &[u8] = &[207, 0];

// SDI has explicit view IDs [1, 0] on layers 0 and 3. The CVS is
// allowed to carry only a subset of the views in the declaration.
const VIEWS: &[u8] = &[208, 4, 6, 0, 0x21, 0xa0];
const POSITIONS: &[u8] = &[180, 1, 0x4b]; // ue(v): 1, 1, 0
const ONE_VIEW: &[u8] = &[180, 1, 0xe0];

// H.274 §8.22.1. ZNear=1.5, ZFar=4, DMin=-2, DMax=11,
// disparity view 0 and three nonlinear deviations [0, 2, 65535].
const DRI: &[u8] = &[
    177, 14, 0xf2, 0x47, 0xc1, 0x21, 2, 0x80, 2, 0x21, 0x37, 0x60, 0, 0x10, 0, 8,
];
// The depth layer ID is independent of its index in the SDI.
const DEPTH_0: &[u8] = &[208, 6, 5, 0, 8, 0, 0x43, 0];
const DEPTH_3: &[u8] = &[208, 7, 7, 0, 0, 1, 0x80, 0x80, 2];

#[test]
fn depth_requires_the_advertised_target_and_can_change_after_the_first_au() {
    let mut reader = VvcAccessUnitAssembler::default();
    // DecoderApp 24.0 decodes all three pictures with the same YUV when
    // this single prefix NAL is inserted at Annex B byte 187 of vtm.vvc.
    single(&mut reader, &picture(0, &[&[DEPTH_0, DRI].concat()])).unwrap();
    assert_eq!(
        single(&mut reader, &picture(0, &[&[DRI, DEPTH_0].concat()])),
        Err(5)
    );
    for skip in [0, 4096] {
        let lead = [42, 1, 0x59].repeat(skip);
        let together = |a: &[u8], b: &[u8]| [lead.as_slice(), a, b].concat();
        for msg in [DRI.to_vec(), nested(DRI), vec![177, 2, 0xf2, 0x80]] {
            assert_eq!(single(&mut reader, &picture(0, &[&msg])), Err(5));
            for other in [VIEWS, DEPTH_3] {
                assert_eq!(single(&mut reader, &picture(0, &[other, &msg])), Err(6));
                assert_eq!(
                    physical(picture(0, &[&together(other, &msg)])).err(),
                    Some(5)
                );
            }
            single(&mut reader, &picture(0, &[DEPTH_0])).unwrap();
            assert_eq!(
                single(&mut reader.clone(), &picture(1, &[&msg, DEPTH_0])),
                Err(2)
            );
            assert_eq!(
                single(
                    &mut reader.clone(),
                    &picture(1, &[&together(&msg, DEPTH_0)])
                ),
                Err(1)
            );
            single(&mut reader, &picture(1, &[&together(DEPTH_0, &msg)])).unwrap();
            single(&mut reader, &picture(2, &[&[177, 1, 0x0c]])).unwrap();
        }
    }
    // A cold AU does not prove the absence of SDI. The next declaration
    // must agree with the depth layer that the first DRI required.
    let first = VvcAccessUnit::try_new(None, picture(0, &[])).unwrap();
    let mut cold = VvcAccessUnitAssembler::with_config(first.config().clone());
    single(&mut cold, &picture(1, &[DRI])).unwrap();
    assert_eq!(single(&mut cold.clone(), &picture(2, &[DEPTH_3])), Err(1));
    single(&mut cold, &picture(2, &[DEPTH_0])).unwrap();
}

#[test]
fn depth_target_checks_precede_ols_projection_and_include_nested_layers() {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-ols.vvc"
    )))
    .unwrap();
    let mut idr: Vec<_> = stream.units()[..15].iter().map(|u| u.nal.clone()).collect();
    idr.insert(13, prefix(3, DRI.to_vec()));
    idr.insert(7, prefix(0, DEPTH_3.to_vec()));
    let survey: VvcLayerSurvey = idr.iter().map(VvcNalUnit::header).collect();
    let group = physical(idr.clone()).unwrap();
    let depth = VvcLayerId::try_from(3).unwrap();
    assert_eq!(
        group.layer_role(depth),
        VvcLayerRole::Known(VvcAuxiliaryId::Depth)
    );
    assert_eq!(group.sdi_update(), Some((7, 2)));
    assert_eq!(group.depth_update(depth), Some((14, 2)));
    let mut wrong = idr.clone();
    wrong[7] = prefix(0, DEPTH_0.to_vec());
    assert_eq!(physical(wrong.clone()).err(), Some(14));
    for index in [0, 1] {
        let target = VvcOperatingPoint::try_new(index, 0).unwrap();
        let plan = survey.select(&group, Some(target), None).unwrap();
        assert!(
            plan.extract_au(wrong.clone().into_iter().zip(0..).collect())
                .is_err()
        );
        let mut reader = plan.assembler().unwrap();
        for (nal, tag) in plan.extract_au(group.units().to_vec()).unwrap() {
            assert!(reader.push(nal, tag).unwrap().is_none());
        }
        let au = reader.finish_access_unit().unwrap().unwrap();
        let present = |i| au.units().iter().any(|(n, _)| *n == idr[i]);
        assert_eq!(present(7), index == 0);
        assert_eq!(present(14), index == 1);
        assert_eq!(
            au.layer_role(),
            if index == 0 {
                VvcLayerRole::Known(VvcAuxiliaryId::Primary)
            } else {
                VvcLayerRole::Unknown
            }
        );
        assert_eq!(au.sdi_update().is_some(), index == 0);
        assert_eq!(au.depth_representation().is_some(), index == 1);
        if index == 1 {
            let (i, offset) = au.depth_update().unwrap();
            assert_eq!((au.units()[i].1.original(), offset), (&14, 2));
            assert_eq!(au.depth_representation(), group.depth_representation(depth));
        }
    }
    let both = &[208, 10, 9, 0, 8, 0, 0x83, 2, 0, 0x21, 0x40, 0x20][..];
    let explicit = [&[133, 18, 8, 0x38][..], DRI].concat();
    for nested in [nested(DRI), explicit] {
        for (sdi, bad) in [(DEPTH_0, true), (DEPTH_3, true), (both, false)] {
            let mut au = idr.clone();
            au[7] = prefix(0, [sdi, &nested].concat());
            assert_eq!(physical(au).err(), bad.then_some(7));
        }
    }
}

#[test]
fn promoted_depth_has_a_new_rbsp_offset_but_keeps_the_physical_nal_tag() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../tests/vtm-ols.vvc").as_slice()).unwrap();
    let mut units: Vec<_> = stream.units()[..15].iter().map(|u| u.nal.clone()).collect();
    // SDI marks both VCL layers (0 and 3) as depth. C.6 step 9c
    // replaces the whole NAL with the children of its matching wrapper.
    let sdi = [208, 10, 9, 0, 8, 0, 0x83, 2, 0, 0x21, 0x40, 0x20];
    units.insert(7, prefix(0, [&sdi[..], &nested(DRI)].concat()));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let source = physical(units).unwrap();
    let layer = VvcLayerId::BASE;
    assert_eq!(source.depth_update(layer), Some((7, 17)));
    assert_eq!(
        source.depth_updates().collect::<Vec<_>>(),
        [(layer, 7, 17), (VvcLayerId::try_from(3).unwrap(), 7, 17)]
    );
    assert_eq!(source.sdi_update(), Some((7, 2)));
    assert_eq!(
        source.layer_role(layer),
        VvcLayerRole::Known(VvcAuxiliaryId::Depth)
    );
    let point = VvcOperatingPoint::try_new(0, 0).unwrap();
    let plan = survey.select(&source, Some(point), None).unwrap();
    let mut reader = plan.assembler().unwrap();
    for (nal, tag) in plan.extract_au(source.units().to_vec()).unwrap() {
        assert!(reader.push(nal, tag).unwrap().is_none());
    }
    let projected = reader.finish_access_unit().unwrap().unwrap();
    assert_eq!(projected.sdi_update(), None);
    assert_eq!(projected.layer_role(), VvcLayerRole::Unknown);
    assert_eq!(
        projected.depth_representation(),
        source.depth_representation(layer)
    );
    let (i, offset) = projected.depth_update().unwrap();
    let (rewritten, origin) = &projected.units()[i];
    assert!(
        matches!(origin, VvcExtractionSource::Promoted(7, origins) if origins.original_byte(2) == Some(17))
    );
    assert_eq!(offset, 2);
    assert_eq!(rewritten, &prefix(0, DRI.to_vec()));
    assert_eq!(
        plan.rewrite().apply(&source.units()[7].0).unwrap(),
        *rewritten
    );
}

#[test]
fn depth_scope_in_a_sparse_au_retains_the_actual_cvss_layer_set() {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-ols.vvc"
    )))
    .unwrap();
    let units = stream.units();
    for (sdi, bad) in [(DEPTH_0, true), (DEPTH_3, false)] {
        let mut nals: Vec<_> = units[..18].iter().map(|u| u.nal.clone()).collect();
        nals.insert(16, prefix(3, nested(DRI)));
        nals.insert(7, prefix(0, sdi.to_vec()));
        let mut reader = VvcAccessUnitSplitter::default();
        for (i, n) in nals.into_iter().enumerate() {
            reader.push(n, i).unwrap();
        }
        let mut at = None;
        let result = reader.finish_tracked(|&i| at = Some(i), Err, |_| {});
        assert_eq!(result.is_err(), bad);
        if bad {
            assert_eq!(at, Some(17));
        } else {
            let sparse = result.unwrap().unwrap();
            let layer = VvcLayerId::try_from(3).unwrap();
            assert_eq!(sparse.depth_update(layer), Some((1, 5)));
            assert_eq!(sparse.depth_updates().collect::<Vec<_>>(), [(layer, 1, 5)]);
            assert!(sparse.depth_representation(layer).is_some());
        }
    }
}

fn depth_picture(
    reader: &mut VvcAccessUnitAssembler<usize>,
    units: Vec<VvcNalUnit>,
) -> VvcAccessUnit<usize> {
    for (i, unit) in units.into_iter().enumerate() {
        assert!(reader.push(unit, i + 70).unwrap().is_none());
    }
    reader.finish_access_unit().unwrap().unwrap()
}

#[test]
fn depth_value_persists_but_its_local_nal_index_does_not() {
    use codec_h26x::VvcDepthRepresentationType as Kind;
    let mut r = VvcAccessUnitAssembler::default();
    for skip in [0, 4096] {
        let mut body = [42, 1, 0x59].repeat(skip);
        let offset = (body.len() + DEPTH_0.len() + 5) as u32;
        body.extend(DEPTH_0);
        body.extend(nested(DRI));
        let first = depth_picture(&mut r, picture(0, &[&body]));
        assert_eq!(first.sdi_update(), Some((5, (skip * 3 + 2) as u32)));
        assert_eq!(
            first.layer_role(),
            VvcLayerRole::Known(VvcAuxiliaryId::Depth)
        );
        assert_eq!(first.depth_update(), Some((5, offset)));
        assert_eq!(first.units()[5].1, 75);
        let info = first.depth_representation().unwrap();
        assert_eq!(
            (info.z_near.value(), info.z_far.value()),
            (Some(1.5), Some(4.0))
        );
        assert_eq!(
            (info.d_min.value(), info.d_max.value()),
            (Some(-2.0), Some(11.0))
        );
        assert_eq!(&*info.depth_nonlinear_representation_model, &[0, 2, 65535]);

        // A malformed local update stays diagnosable but cannot replace
        // an earlier, valid DRI. Failure on a different branch is isolated.
        let mut faulty = r.clone();
        assert_eq!(
            single(&mut faulty, &picture(1, &[DRI, &[177, 1, 0x0c]])),
            Err(2)
        );
        assert!(
            depth_picture(&mut faulty, picture(0, &[DEPTH_0]))
                .depth_representation()
                .is_none()
        );
        for messages in [&[][..], &[&[177, 2, 0, 0x8c][..]]] {
            let inherited = depth_picture(&mut r.clone(), picture(1, messages));
            assert!(inherited.follows(&first.position()));
            assert_eq!(inherited.depth_update(), None);
            assert_eq!(inherited.depth_representation(), Some(info));
        }
        let replaced = depth_picture(&mut r, picture(1, &[&[177, 1, 0x0c]]));
        assert_eq!(replaced.depth_update(), Some((1, 2)));
        assert_eq!(
            replaced
                .depth_representation()
                .unwrap()
                .depth_representation_type,
            Kind::InverseZ
        );
        let next = depth_picture(&mut r, picture(2, &[])).without_sources();
        assert_eq!(next.sdi_update(), None);
        assert_eq!(next.layer_role(), first.layer_role());
        assert_eq!(next.depth_update(), None);
        assert_eq!(next.depth_representation(), replaced.depth_representation());
        assert_eq!(
            first
                .depth_representation()
                .unwrap()
                .depth_representation_type,
            Kind::NonlinearDisparity
        );
        let reset = depth_picture(&mut r, picture(0, &[]));
        assert!(reset.depth_representation().is_none());
        assert_eq!(reset.layer_role(), VvcLayerRole::Unknown);
        assert_eq!(reset.sdi_update(), None);
    }
}

#[test]
fn depth_subpicture_update_invalidates_only_an_unproven_whole_picture() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../tests/vtm-subpic-id31.vvc").as_slice())
            .unwrap();
    let units: Vec<_> = stream.units().iter().map(|n| n.nal.clone()).collect();
    let scoped = [133, 5, 0x5a, 0xe0, 177, 1, 0x0c];
    let common = [177, 1, 0x0c];
    for skip in [0, 4096] {
        let lead = [42, 1, 0x59].repeat(skip);
        let body = |parts: &[&[u8]]| [lead.as_slice(), &parts.concat()].concat();
        let mut r = VvcAccessUnitAssembler::default();
        let mut idr = units[..6].to_vec();
        idr.insert(2, prefix(0, body(&[DEPTH_0, DRI])));
        assert!(depth_picture(&mut r, idr).depth_representation().is_some());
        for (data, expected) in [
            (body(&[&scoped]), None),
            (body(&[&scoped, &common]), Some(9)),
            (body(&[&common, &scoped]), Some(2)),
        ] {
            let mut following = units[6..].to_vec();
            following.insert(0, prefix(0, data));
            let au = depth_picture(&mut r.clone(), following);
            assert_eq!(au.depth_representation().is_some(), expected.is_some());
            assert_eq!(
                au.depth_update(),
                expected.map(|n| (0, n + lead.len() as u32))
            );
        }
        // The exact same ID list covers an SPS with one subpicture.
        let au = depth_picture(&mut r, picture(0, &[DEPTH_0, &body(&[&scoped])]));
        assert_eq!(au.depth_update(), Some((6, lead.len() as u32 + 6)));
    }
}

// Layer 0 and layer 1 are AUX_DEPTH, both associated with layer 3.
fn grouped_depth() -> Vec<VvcNalUnit> {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../tests/vtm-grouped.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units().iter().map(|n| n.nal.clone()).collect();
    let sdi = [208, 10, 9, 0, 8, 0, 0x81, 2, 0, 0x20, 0xc0, 0x20];
    units.insert(6, prefix(0, [&sdi[..], &nested(DRI)].concat()));
    units.insert(6, nal(VvcNaluType::RsvNvcl26, &[0x80]));
    units
}

#[test]
fn depth_layer_updates_keep_their_original_and_projected_sources_separate() {
    let mut units = grouped_depth();
    let zero = VvcLayerId::try_from(0).unwrap();
    let one = VvcLayerId::try_from(1).unwrap();
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut split = VvcAccessUnitSplitter::default();
    let mut groups = Vec::new();
    // In AU 1 only layer 1 changes. Each layer inherits its own value in AU 2.
    units.insert(18, prefix(1, vec![177, 1, 0x0c]));
    for (i, unit) in units.into_iter().enumerate() {
        if let Some(au) = split.push(unit, i).unwrap() {
            groups.push(au);
        }
    }
    groups.extend(split.finish().unwrap());
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0].depth_update(zero), Some((7, 17)));
    assert_eq!(groups[0].sdi_update(), Some((7, 2)));
    assert_eq!(groups[1].sdi_update(), None);
    assert_eq!(groups[0].depth_update(one), Some((7, 17)));
    assert_eq!(groups[1].depth_update(zero), None);
    assert_eq!(groups[1].depth_update(one), Some((3, 2)));
    assert_eq!(
        groups[0].depth_representation(zero),
        groups[2].depth_representation(zero)
    );
    assert_ne!(
        groups[0].depth_representation(one),
        groups[2].depth_representation(one)
    );
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&groups[0], None, None).unwrap() else {
        panic!("expected grouped OLS");
    };
    let mut reader = plan.assembler().unwrap();
    let mut last = [None, None];
    for (i, input) in groups.into_iter().enumerate() {
        let expected = [zero, one].map(|layer| input.depth_representation(layer).cloned());
        for (n, tag) in plan.extract_au(input).unwrap() {
            if *tag.original() == 7 {
                // A reader may encounter an additional discarded unit in
                // the projected stream. Its index must not enter units().
                let dropped = nal(VvcNaluType::RsvNvcl26, &[0x80]);
                assert!(
                    reader
                        .push(dropped, VvcExtractionSource::Original(6))
                        .unwrap()
                        .is_none()
                );
            }
            assert!(reader.push(n, tag).unwrap().is_none());
        }
        let au = reader.finish_access_unit().unwrap().unwrap();
        assert_eq!(au.pictures().len(), 2);
        if let Some((index, offset)) = au.sdi_update() {
            assert_eq!((i, *au.units()[index].1.original(), offset), (0, 7, 2));
        }
        assert_eq!(au.sdi_update().is_some(), i == 0);
        for pu in au.pictures() {
            let layer = pu.layer_id();
            assert_eq!(pu.sdi_update(), au.sdi_update());
            assert_eq!(pu.layer_role(), au.layer_role(layer));
            assert_eq!(pu.layer_role(), VvcLayerRole::Known(VvcAuxiliaryId::Depth));
            let j = usize::from(layer.get());
            assert_eq!(pu.depth_representation(), expected[j].as_ref());
            assert_eq!(pu.depth_representation(), au.depth_representation(layer));
            assert_eq!(pu.depth_update(), au.depth_update(layer));
            assert_eq!(pu.depth_update().is_some(), i == 0 || (i == 1 && j == 1));
            if let Some((nal, offset)) = pu.depth_update() {
                last[j] = Some((*au.units()[nal].1.original(), offset));
                if i == 0 && j == 1 {
                    assert!(nal < pu.unit_range().start);
                }
            }
        }
        assert_eq!(last[0], Some((7, 17)));
        assert_eq!(last[1], Some(if i == 0 { (7, 17) } else { (18, 2) }));
    }
}

#[test]
fn depth_ends_at_its_own_clvs_even_when_only_the_other_layer_continues() {
    let units = grouped_depth();
    let zero = VvcLayerId::try_from(0).unwrap();
    let one = VvcLayerId::try_from(1).unwrap();
    let mut reader = VvcAccessUnitSplitter::default();
    for n in &units[..15] {
        assert!(reader.push(n.clone(), ()).unwrap().is_none());
    }
    assert!(
        reader
            .push(nal(VvcNaluType::EosNut, &[]), ())
            .unwrap()
            .is_none()
    );
    let first = reader.push(units[15].clone(), ()).unwrap().unwrap();
    assert!(first.depth_representation(zero).is_some());
    for n in &units[18..20] {
        assert!(reader.push(n.clone(), ()).unwrap().is_none());
    }
    let following = reader.finish().unwrap().unwrap();
    assert!(following.depth_representation(zero).is_none());
    assert!(following.depth_representation(one).is_some());
    assert!(following.depth_update(one).is_none());

    // Reverse the EOS. A nested all-layers message carried by layer 0
    // during the resulting gap cannot revive layer 1's ended CLVS.
    let mut reader = VvcAccessUnitSplitter::default();
    let mut header = VvcNaluHeader::new(VvcNaluType::EosNut);
    header.nuh_layer_id = one;
    for n in &units[..15] {
        reader.push(n.clone(), ()).unwrap();
    }
    reader
        .push(VvcNalUnit::try_new(header, Bytes::new()).unwrap(), ())
        .unwrap();
    let first = reader.push(units[15].clone(), ()).unwrap().unwrap();
    assert!(first.depth_representation(one).is_some());
    reader.push(prefix(0, nested(&[177, 1, 0x0c])), ()).unwrap();
    for n in &units[16..18] {
        reader.push(n.clone(), ()).unwrap();
    }
    let gap = reader.finish().unwrap().unwrap();
    assert_eq!(gap.depth_update(zero), Some((1, 5)));
    assert!(gap.depth_representation(one).is_none());
    assert!(gap.depth_update(one).is_none());
}

#[test]
fn vtm_24_acquisition_message_precedes_the_first_vcl() {
    // Insert this prefix SEI at byte 187 of vtm.vvc. DecoderApp
    // --OutputDecodedSEIMessagesFilename reports the 31-bit skew
    // mantissa 1879048193 and three unchanged decoded picture hashes.
    let camera = [
        179, 12, 0x95, 0x82, 9, 0xfe, 0, 0x0c, 0x1b, 0xee, 0, 0, 0, 0x30,
    ];
    let mut reader = VvcAccessUnitAssembler::default();
    let body = [VIEWS, &camera, POSITIONS].concat();
    single(&mut reader, &picture(0, &[&body])).unwrap();
    single(&mut reader, &picture(1, &[])).unwrap();
    single(&mut reader, &picture(2, &[])).unwrap();
    assert_eq!(physical(picture(0, &[&camera])).err(), Some(5));
    single(&mut reader, &picture(0, &[VIEWS])).unwrap();
    assert_eq!(single(&mut reader, &picture(1, &[&camera])), Err(1));
}

#[test]
fn acquisition_shares_the_view_count_but_has_its_own_cvs_declaration() {
    let cameras = [179, 1, 0x14]; // Both parameter sets absent, two views.
    let one = [179, 1, 0x30];
    let mut reader = VvcAccessUnitAssembler::default();
    for skip in [0, 4096] {
        let mut late = [42, 1, 0x59].repeat(skip);
        late.extend(cameras);
        assert_eq!(single(&mut reader, &picture(0, &[&late])), Err(5));
        assert_eq!(single(&mut reader, &picture(0, &[VIEWS, &one])), Err(6));
        single(&mut reader, &picture(0, &[VIEWS, POSITIONS])).unwrap();
        assert_eq!(single(&mut reader, &picture(1, &[&late])), Err(1));
        single(&mut reader, &picture(0, &[VIEWS, &late, POSITIONS])).unwrap();
        single(&mut reader, &picture(1, &[POSITIONS, &cameras])).unwrap();
        assert_eq!(
            single(&mut reader.clone(), &picture(2, &[&late, VIEWS])),
            Err(2)
        );
        // Same view count, different extension.
        assert_eq!(single(&mut reader, &picture(2, &[&[179, 1, 0x16]])), Err(1));
        single(&mut reader, &picture(0, &[&[208, 1, 0], &one])).unwrap();
    }
}

#[test]
fn multiview_declarations_persist_in_the_source_cvs() {
    let mut reader = VvcAccessUnitAssembler::default();
    for messages in [&[POSITIONS][..], &[POSITIONS, VIEWS], &[VIEWS, ONE_VIEW]] {
        let invalid = picture(0, messages);
        let expected = Some(if messages[0] == VIEWS { 6 } else { 5 });
        assert_eq!(single(&mut reader, &invalid).err(), expected);
        assert_eq!(physical(invalid).err(), expected);
    }
    single(&mut reader, &picture(0, &[])).unwrap();
    assert_eq!(single(&mut reader, &picture(1, &[VIEWS])), Err(1));
    single(&mut reader, &picture(0, &[VIEWS])).unwrap();
    assert_eq!(single(&mut reader, &picture(1, &[POSITIONS])), Err(1));
    single(&mut reader, &picture(0, &[VIEWS, POSITIONS])).unwrap();
    for bad in [&[180, 1, 0x55][..], &[208, 4, 6, 0, 0x20, 0xa0]] {
        assert_eq!(single(&mut reader.clone(), &picture(1, &[bad])), Err(1));
    }
    assert_eq!(
        single(&mut reader.clone(), &picture(1, &[POSITIONS, VIEWS])),
        Err(2)
    );
    single(&mut reader, &picture(1, &[POSITIONS])).unwrap();
    single(&mut reader, &picture(2, &[VIEWS, POSITIONS])).unwrap();
    // The same typed fields do not imply identical SEI payload bytes.
    let extended = |tail| [208, 2, 0, tail];
    single(&mut reader, &picture(0, &[&extended(0x60), ONE_VIEW])).unwrap();
    assert_eq!(single(&mut reader, &picture(1, &[&extended(0x70)])), Err(1));
    // No initial AU is available from an isolated parameter snapshot.
    let first = VvcAccessUnit::try_new(None, picture(0, &[])).unwrap();
    let mut cold = VvcAccessUnitAssembler::with_config(first.config().clone());
    single(&mut cold, &picture(1, &[POSITIONS])).unwrap();
    assert_eq!(single(&mut cold, &picture(2, &[&[208, 1, 0]])), Err(1));
}

#[test]
fn multiview_order_and_alpha_dependencies_survive_detail_omission() {
    // Layer 0 carries AUX_ALPHA for primary layer 1.
    let alpha = [208, 6, 5, 0, 4, 0, 0x41, 0];
    let cancel = [165, 1, 0xc0];
    let value = [165, 4, 4, 0, 0x20, 5]; // ten-bit ACI, like the VTM SPS
    let reserved = [165, 4, 0x70, 0, 0x7f, 0xd0];
    for skip in [0, 4096] {
        let mut reader = VvcAccessUnitAssembler::default();
        let lead = [42, 1, 0x59].repeat(skip);
        let together = |a: &[u8], b: &[u8]| [lead.as_slice(), a, b].concat();
        single(&mut reader, &picture(0, &[&together(VIEWS, POSITIONS)])).unwrap();
        assert_eq!(
            single(&mut reader, &picture(1, &[&together(POSITIONS, VIEWS)])),
            Err(1)
        );
        for aci in [cancel.as_slice(), &value, &nested(&cancel), &nested(&value)] {
            single(&mut reader, &picture(0, &[&together(&alpha, aci)])).unwrap();
            single(&mut reader, &picture(1, &[aci])).unwrap();
            assert_eq!(single(&mut reader, &picture(2, &[aci, &alpha])), Err(2));
            assert_eq!(
                single(&mut reader, &picture(0, &[&together(VIEWS, aci)])),
                Err(5)
            );
            assert_eq!(
                single(&mut reader, &picture(0, &[&together(aci, &alpha)])),
                Err(5)
            );
        }
        single(&mut reader, &picture(0, &[&together(&reserved, VIEWS)])).unwrap();
    }
}

#[test]
fn multiview_source_checks_precede_discard_of_either_carrier_layer() {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-ols.vvc"
    )))
    .unwrap();
    let mut idr: Vec<_> = stream.units()[..15].iter().map(|n| n.nal.clone()).collect();
    idr.insert(13, prefix(3, POSITIONS.to_vec()));
    idr.insert(7, prefix(0, VIEWS.to_vec()));
    let survey: VvcLayerSurvey = idr.iter().map(VvcNalUnit::header).collect();
    let group = physical(idr.clone()).unwrap();
    let mut too_many_layers = idr.clone();
    too_many_layers[7] = prefix(0, vec![208, 1, 0]);
    too_many_layers[14] = prefix(3, ONE_VIEW.to_vec());
    assert_eq!(physical(too_many_layers.clone()).err(), Some(7));
    let mut conflict = idr.clone();
    conflict[14] = prefix(3, ONE_VIEW.to_vec());
    assert_eq!(physical(conflict.clone()).err(), Some(14));
    for index in [0, 1] {
        let target = VvcOperatingPoint::try_new(index, 0).unwrap();
        let plan = survey.select(&group, Some(target), None).unwrap();
        assert!(
            plan.extract_au(too_many_layers.clone().into_iter().zip(0..).collect())
                .is_err()
        );
        assert!(
            plan.extract_au(conflict.clone().into_iter().zip(0..).collect())
                .is_err()
        );
        let mut reader = plan.assembler().unwrap();
        for (n, tag) in plan.extract_au(group.units().to_vec()).unwrap() {
            assert!(reader.push(n, tag).unwrap().is_none());
        }
        let au = reader.finish_access_unit().unwrap().unwrap();
        let present = |i| au.units().iter().any(|(n, _)| *n == idr[i]);
        assert_eq!(present(7), index == 0);
        assert_eq!(present(14), index == 1);
    }
}

#[test]
fn a_nested_aci_only_needs_an_alpha_layer_if_a_target_picture_is_present() {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-ols.vvc"
    )))
    .unwrap();
    let units = stream.units();
    let cancel = prefix(3, nested(&[165, 1, 0xc0]));
    let mut first: Vec<_> = units[..15].iter().map(|n| n.nal.clone()).collect();
    first.insert(7, cancel.clone());
    assert_eq!(physical(first).err(), Some(7));
    // A second AU consisting of layer 0 alone has no picture in layer 3.
    let mut splitter = VvcAccessUnitSplitter::default();
    for (i, u) in units[..16].iter().enumerate() {
        splitter.push(u.nal.clone(), i).unwrap();
    }
    splitter.push(cancel, 16).unwrap();
    for (i, u) in units[16..18].iter().enumerate() {
        splitter.push(u.nal.clone(), i + 17).unwrap();
    }
    assert!(splitter.finish().unwrap().is_some());
}

fn crei_stream() -> Vec<VvcNalUnit> {
    VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-crei.vvc"
    )))
    .unwrap()
    .units()
    .iter()
    .map(|n| n.nal.clone())
    .collect()
}

#[test]
fn a_cra_repeating_crei_does_not_restart_an_open_cvs() {
    // VTM 24.0, 64x64 flat 4:2:0, GOP and intra period 2,
    // SEIConstrainedRASL=1. IDR 0, CRA 2 and its RASL 1.
    let units = crei_stream();
    let mut reader = VvcAccessUnitAssembler::default();
    for range in [0..6, 6..12, 12..15] {
        single(&mut reader, &units[range]).unwrap();
    }
    let mut idr = units[..6].to_vec();
    idr.remove(2);
    single(&mut reader, &idr).unwrap();
    assert_eq!(single(&mut reader, &units[6..12]), Err(2));
    // The very same CRA as the first AU of the bitstream is a CVSS.
    let mut cold = VvcAccessUnitAssembler::default();
    single(&mut cold, &units[6..12]).unwrap();
    single(&mut cold, &units[12..]).unwrap();
}

#[test]
fn crei_constrains_the_rasl_ph_even_without_a_message_at_the_cra() {
    let units = crei_stream();
    let mut cra = units[6..12].to_vec();
    cra.remove(2);
    let mut leading = units[12..].to_vec();
    let mut reader = VvcAccessUnitAssembler::default();
    single(&mut reader, &units[..6]).unwrap();
    single(&mut reader, &cra).unwrap();
    single(&mut reader.clone(), &leading).unwrap();
    // VTM's VCL, references and DPH are unchanged. Disable the constraint
    // on DMVR at PH bit 33 (including the NAL header).
    leading[0] = edited(&leading[0], |ph| ph[2] ^= 0x40);
    assert_eq!(single(&mut reader.clone(), &leading), Err(0));
    let mut not_rasl = leading.clone();
    let mut header = not_rasl[1].header();
    header.nal_unit_type = VvcNaluType::RadlNut;
    not_rasl[1] = VvcNalUnit::try_new(header, not_rasl[1].payload().clone()).unwrap();
    single(&mut reader, &not_rasl).unwrap();
    // Removing both declarations is a valid unconstrained control.
    let mut idr = units[..6].to_vec();
    idr.remove(2);
    single(&mut reader, &idr).unwrap();
    single(&mut reader, &cra).unwrap();
    single(&mut reader, &leading).unwrap();
}

#[test]
fn crei_requires_the_first_picture_and_resets_only_at_a_cvs_boundary() {
    let mut reader = VvcAccessUnitAssembler::default();
    for skip in [0, 4096] {
        let mut late = [42, 1, 55].repeat(skip);
        late.extend(nested(CREI));
        let next = picture(1, &[&late]);
        let idr = picture(0, &[CREI]);
        single(&mut reader, &idr).unwrap();
        let mut branch = reader.clone();
        single(&mut reader, &next).unwrap();
        single(&mut branch, &picture(1, &[])).unwrap();
        single(&mut branch, &picture(2, &[CREI])).unwrap();
        // An IDR with no CREI ends that guarantee. A valid declaration
        // after a reserved, malformed or unrelated message is still late.
        let mut fresh = picture(0, &[&indication(207, 0x80)]);
        fresh.push(nal(VvcNaluType::SuffixSeiNut, &[207, 0, 0x80]));
        single(&mut reader, &fresh).unwrap();
        assert_eq!(single(&mut reader, &next), Err(1));
        single(&mut reader, &picture(0, &[&late])).unwrap();
        single(&mut reader, &picture(1, &[CREI])).unwrap();
        single(&mut reader, &picture(0, &[&[207, 1, 0]])).unwrap();
        assert_eq!(single(&mut reader, &next), Err(1));
    }
    // A parameter snapshot says nothing about declarations in an
    // unobserved first AU. An isolated P picture cannot imply absence.
    let first = VvcAccessUnit::try_new(None, picture(0, &[])).unwrap();
    let mut cold = VvcAccessUnitAssembler::with_config(first.config().clone());
    single(&mut cold, &picture(1, &[])).unwrap();
    single(&mut cold, &picture(2, &[CREI])).unwrap();
}

#[test]
fn the_first_crei_target_is_checked_before_removing_a_layer() {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-ols.vvc"
    )))
    .unwrap();
    let mut idr: Vec<_> = stream.units()[..15].iter().map(|n| n.nal.clone()).collect();
    let survey: VvcLayerSurvey = idr.iter().map(VvcNalUnit::header).collect();
    let checked = physical(idr.clone()).unwrap();
    let base = survey.select(&checked, None, None).unwrap();
    let upper = survey
        .select(
            &checked,
            Some(VvcOperatingPoint::try_new(1, 0).unwrap()),
            None,
        )
        .unwrap();
    // This nested message is in PU 0 but only applies to layer 3.
    idr.insert(7, prefix(3, nested(CREI)));
    assert_eq!(physical(idr.clone()).err(), Some(7));
    assert!(
        base.extract_au(idr.clone().into_iter().zip(0..).collect())
            .is_err()
    );
    idr.insert(8, prefix(0, CREI.to_vec()));
    let full = physical(idr).unwrap().into_units();
    for plan in [base, upper] {
        let mut decoder = plan.assembler().unwrap();
        let mut seen = Vec::new();
        for (nal, tag) in plan.extract_au(full.clone()).unwrap() {
            if let VvcSyntax::Sei(messages) = nal.syntax() {
                let targets = messages.constrained_rasl_layers(nal.header().nuh_layer_id.get());
                if targets != 0 {
                    seen.push(targets);
                }
            }
            assert!(decoder.push(nal, tag).unwrap().is_none());
        }
        let au = decoder.finish_access_unit().unwrap().unwrap();
        assert_eq!(seen, [1 << au.layer_id().get()]);
    }
}

#[test]
fn a_nested_crei_can_address_one_of_multiple_subpictures() {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-subpic-id31.vvc"
    )))
    .unwrap();
    let units: Vec<_> = stream.units().iter().map(|n| n.nal.clone()).collect();
    let mut second = units[6..].to_vec();
    // One two-bit ID, set to 3. The other subpicture has ID 1.
    let nested = prefix(0, vec![133, 4, 0x5a, 0xe0, 207, 0]);
    second.insert(0, nested.clone());
    for declared in [false, true] {
        let mut idr = units[..6].to_vec();
        if declared {
            idr.insert(2, nested.clone());
        }
        let mut reader = VvcAccessUnitSplitter::default();
        for (i, nal) in idr.into_iter().chain(second.clone()).enumerate() {
            reader.push(nal, i).unwrap();
        }
        let mut at = None;
        let end = reader.finish_tracked(|&i| at = Some(i), Err, |_| {});
        assert_eq!(end.is_ok(), declared);
        if !declared {
            assert_eq!(at, Some(6));
        }
    }
}

#[test]
fn first_au_requires_each_declaration_class_and_retains_exact_payloads() {
    let a = indication(4, 0x26);
    let b = indication(4, 0x27);
    let m = manifest(&[(4, 1), (256, 3)]);
    let another = indication(256, 0x70);
    let mut empty = VvcAccessUnitAssembler::default();
    single(&mut empty, &picture(0, &[])).unwrap();
    for late in [&m, &a] {
        assert_eq!(single(&mut empty.clone(), &picture(1, &[late])), Err(1));
    }
    let mut reader = VvcAccessUnitAssembler::default();
    single(&mut reader, &picture(0, &[&m])).unwrap();
    assert_eq!(single(&mut reader, &picture(1, &[&a])), Err(1));
    // A new IDR can replace both declarations. Within its CVS a new target is legal.
    single(&mut reader, &picture(0, &[&a, &m])).unwrap();
    let mut fork = reader.clone();
    single(&mut reader, &picture(1, &[&another, &a, &m])).unwrap();
    single(&mut fork, &picture(1, &[&indication(256, 0x71)])).unwrap();
    assert_eq!(single(&mut fork, &picture(2, &[&another])), Err(1));
    for bad in [b.clone(), manifest(&[(4, 2), (256, 3)]), indication(255, 7)] {
        assert_eq!(single(&mut reader.clone(), &picture(2, &[&bad])), Err(1));
    }
    single(&mut reader, &picture(2, &[&another])).unwrap();
    single(&mut reader, &picture(0, &[&b])).unwrap();
    single(&mut reader, &picture(1, &[&b])).unwrap();
}

#[test]
fn manifest_checks_are_order_independent_and_respect_reserved_descriptions() {
    let a = indication(4, 0x26);
    let b = indication(4, 0x27);
    for forbidden in [manifest(&[(4, 0)]), manifest(&[(260, 1)]), manifest(&[])] {
        for (messages, index) in [([&a[..], &forbidden[..]], 5), ([&forbidden, &a], 6)] {
            let units = picture(0, &messages);
            assert_eq!(physical(units.clone()).err(), Some(index));
            assert_eq!(
                single(&mut VvcAccessUnitAssembler::default(), &units),
                Err(index)
            );
        }
    }
    for description in [4, 255] {
        let reserved = manifest(&[(4, description)]);
        let mut reader = VvcAccessUnitAssembler::default();
        let units = picture(0, &[&a, &b, &reserved]);
        single(&mut reader, &units).unwrap();
        physical(units).unwrap();
        single(&mut reader, &picture(1, &[&a, &b])).unwrap();
    }
    // Identical parsed data does not permit rewriting an opaque extension.
    let extended = |tail| {
        let mut data = a.clone();
        data[1] += 1;
        data.push(tail);
        data
    };
    let mut reader = VvcAccessUnitAssembler::default();
    single(&mut reader, &picture(0, &[&extended(0x60)])).unwrap();
    assert_eq!(single(&mut reader, &picture(1, &[&extended(0x50)])), Err(1));
}

#[test]
fn independent_extraction_keeps_the_manifest_scope_of_the_checked_stream() {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-grouped.vvc"
    )))
    .unwrap();
    let mut units: Vec<_> = stream.units()[..18].iter().map(|n| n.nal.clone()).collect();
    // The first AU suppresses all indications for payload type 4 (D.8.2).
    // AU 1 has no repeated manifest and two different indications.
    units.splice(
        14..14,
        [
            prefix(0, indication(4, 0x26)),
            prefix(0, indication(4, 0x27)),
        ],
    );
    units.insert(6, prefix(0, manifest(&[(4, 4)])));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut splitter = VvcAccessUnitSplitter::default();
    let mut groups = vec![];
    for (slot, unit) in units.into_iter().enumerate() {
        if let Some(group) = splitter.push(unit, slot).unwrap() {
            groups.push(group);
        }
    }
    let last = splitter.finish().unwrap().unwrap();
    assert_eq!(groups.len(), 1);
    let first = groups.pop().unwrap();
    let plan = survey
        .select(
            &first,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for au in [first, last] {
        for (nal, source) in plan.extract_au(au.into_units()).unwrap() {
            assert!(reader.push(nal, source).unwrap().is_none());
        }
        assert!(reader.finish_access_unit().unwrap().is_some());
    }
}

#[test]
fn repeated_declarations_cross_nal_and_nesting_boundaries_before_selection() {
    let m = manifest(&[(4, 1)]);
    let a = indication(4, 0x26);
    let b = indication(4, 0x27);
    let mut reader = VvcAccessUnitAssembler::default();
    single(&mut reader, &picture(0, &[&nested(&a), &m])).unwrap();
    single(&mut reader, &picture(1, &[&a, &nested(&m)])).unwrap();
    assert_eq!(single(&mut reader, &picture(2, &[&nested(&b)])), Err(1));

    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../tests/vtm-grouped.vvc"
    )))
    .unwrap();
    let units: Vec<_> = stream.units().iter().map(|n| n.nal.clone()).collect();
    let mut first = units[..13].to_vec();
    first.insert(11, prefix(1, m));
    first.insert(6, prefix(0, a));
    let survey: VvcLayerSurvey = first.iter().map(VvcNalUnit::header).collect();
    let intact = physical(first.clone()).unwrap();
    let plan = survey
        .select(
            &intact,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut changed = first.clone();
    changed.insert(13, prefix(1, b.clone()));
    assert_eq!(physical(changed.clone()).err(), Some(13));
    assert!(
        plan.extract_au(changed.into_iter().zip(0..).collect())
            .is_err()
    );
    assert!(plan.extract_au(intact.into_units()).is_ok());
    let mut splitter = VvcAccessUnitSplitter::default();
    let mut second = units[13..18].to_vec();
    second.insert(3, prefix(1, b));
    let slot = first.len() + 3;
    for (i, n) in first.into_iter().chain(second).enumerate() {
        splitter.push(n, i).unwrap();
    }
    let mut at = None;
    assert!(
        splitter
            .finish_tracked(|&i| at = Some(i), Err, |_| {})
            .is_err()
    );
    assert_eq!(at, Some(slot));
}

fn suffix(layer: u8, body: &[u8]) -> VvcNalUnit {
    let mut header = VvcNaluHeader::new(VvcNaluType::SuffixSeiNut);
    header.nuh_layer_id = VvcLayerId::try_from(layer).unwrap();
    VvcNalUnit::try_new(
        header,
        wire_codec::ebsp::rbsp_vec_to_ebsp_bytes([body, &[0x80]].concat()),
    )
    .unwrap()
}

fn next(reader: &mut VvcAccessUnitAssembler<usize>, units: &[VvcNalUnit]) -> VvcAccessUnit<usize> {
    for (index, n) in units.iter().enumerate() {
        assert!(reader.push(n.clone(), index).unwrap().is_none());
    }
    reader.finish_access_unit().unwrap().unwrap()
}
