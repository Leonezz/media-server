//! H.274 §8.18.2 and H.266 D.12.7, before any OLS projection.
use super::*;
use wire_codec::{BitWrite, MsbBitWriter};

const EMPTY: &[u8] = &[202, 1, 1];
const CANCEL: &[u8] = &[202, 1, 0xc0];
const OCCLUDED: &[u8] = &[202, 1, 0x11];

fn boxed(left: u16, top: u16, width: u16, height: u16) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_bits(7, 0).unwrap();
    b.write_ue(1).unwrap();
    b.write_ue(0).unwrap();
    b.write_bits(3, 2).unwrap(); // Track object 0 and set its box.
    for v in [top, left, width, height] {
        b.write_bits(16, u64::from(v)).unwrap();
    }
    b.write_rbsp_trailing_bits();
    let data = b.into_vec();
    let mut body = vec![202, data.len() as u8];
    body.extend(data);
    body
}

#[test]
fn annotated_region_origin_and_extent_must_fit_the_referenced_crop() {
    // The VTM IDR is 128x96 4:2:0. A zero-valued size still requires
    // the origin to lie inside the cropped 64x48 grid.
    for (x, y, w, h, bad) in [
        (63, 47, 0, 0, false),
        (63, 47, 1, 1, false),
        (64, 47, 0, 1, true),
        (63, 48, 1, 0, true),
        (63, 47, 2, 1, true),
        (63, 47, 1, 2, true),
        (u16::MAX, 0, u16::MAX, 0, true),
    ] {
        let message = boxed(x, y, w, h);
        for count in [0, 4096] {
            let lead = [42, 1, 55].repeat(count);
            for body in [message.clone(), nested(&message)] {
                let units = picture(0, &[&[lead.as_slice(), &body].concat()]);
                assert_eq!(physical(units.clone()).err(), bad.then_some(5));
                assert_eq!(
                    single(&mut VvcAccessUnitAssembler::default(), &units).err(),
                    bad.then_some(5)
                );
            }
        }
    }
    // The PPS overrides the SPS with a cropped 62x62 picture, signalled
    // as 64x64. The splitter has only the activated PPS prefix at first.
    for x in [30, 31] {
        let mut units = picture(0, &[&boxed(x, 30, 1, 1)]);
        units[1] = edited(&units[1], |b| b[6] |= 0x20);
        units[2] = nal(
            VvcNaluType::PpsNut,
            &[0, 0, 0x41, 0x02, 0x0e, 0xa8, 0x98, 0x40, 0x80],
        );
        assert_eq!(physical(units.clone()).err(), (x == 31).then_some(5));
        assert_eq!(
            single(&mut VvcAccessUnitAssembler::default(), &units).err(),
            (x == 31).then_some(5)
        );
    }
}

#[test]
fn annotated_region_format_is_cvs_wide_and_survives_cancel() {
    let mut reader = VvcAccessUnitAssembler::default();
    let partial = &[202, 1, 9][..];
    let confidence1 = &[202, 2, 2, 0x18][..];
    let confidence2 = &[202, 2, 2, 0x38][..];
    for (first, changed) in [
        (EMPTY, OCCLUDED),
        (EMPTY, partial),
        (EMPTY, confidence1),
        (confidence1, confidence2),
    ] {
        for lead in [vec![], [42, 1, 55].repeat(4096)] {
            single(&mut reader, &picture(0, &[first])).unwrap();
            single(&mut reader, &picture(1, &[CANCEL])).unwrap();
            let bad = [lead, nested(changed)].concat();
            assert_eq!(single(&mut reader, &picture(2, &[&bad])), Err(1));
            // A failed AU and a new independently delimited CVS can each
            // be followed by a different format.
            single(&mut reader, &picture(0, &[changed])).unwrap();
        }
    }
    // Viewing, motion and label presence need not remain constant.
    single(&mut reader, &picture(0, &[EMPTY])).unwrap();
    single(&mut reader, &picture(1, &[&[202, 1, 0x61]])).unwrap();
    single(&mut reader, &picture(2, &[&[202, 2, 4, 0xe0]])).unwrap();

    // The reserved suffix has no AR format to carry to the next AU.
    let mut units = picture(0, &[]);
    units.insert(6, nal(VvcNaluType::SuffixSeiNut, &[202, 1, 0x11, 0x80]));
    single(&mut reader, &units).unwrap();
    single(&mut reader, &picture(1, &[EMPTY])).unwrap();
    physical(units.clone()).unwrap();
    // D.2.2 compares payloads of the same type within one AU even then.
    units.insert(5, prefix(0, EMPTY.to_vec()));
    assert_eq!(physical(units).err(), Some(7));
}

#[test]
fn annotated_regions_resolve_each_vtm_layer_before_projection() {
    // The two PUs in vtm-spatial have cropped grids 32x32 and 48x48.
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-spatial.vvc").as_slice())
            .unwrap();
    let group: Vec<_> = stream.units()[..14].iter().map(|n| n.nal.clone()).collect();
    let larger = boxed(47, 47, 1, 1);
    let mut units = group.clone();
    units.insert(12, prefix(1, larger.clone()));
    units.insert(6, prefix(0, boxed(31, 31, 1, 1)));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let valid = physical(units.clone()).unwrap();
    let plan = survey
        .select(
            &valid,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    plan.extract_au(valid.units().to_vec()).unwrap();
    units[13] = prefix(1, boxed(48, 47, 0, 1));
    assert_eq!(physical(units.clone()).err(), Some(13));
    units[13] = prefix(1, OCCLUDED.to_vec());
    // Different targets may have different payloads but the same CVS
    // cannot have two formats. Even the excluded PU identifies its SEI.
    assert_eq!(physical(units.clone()).err(), Some(13));
    assert!(
        plan.extract_au(units.into_iter().zip(0..).collect())
            .is_err()
    );
    let mut units = group;
    units.insert(6, prefix(0, nested(&larger)));
    assert_eq!(physical(units).err(), Some(6));
}

#[test]
fn nested_region_targets_are_not_promoted_across_multiple_subpictures() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-subpic-id31.vvc").as_slice())
            .unwrap();
    let mut multi: Vec<_> = stream.units()[..6].iter().map(|u| u.nal.clone()).collect();
    // Different attributes for the two subpicture IDs. D.6.2 applies
    // each target to the sole picture when the SPS signals only one region.
    let sub3 = &[133, 5, 0x5a, 0xe0, 202, 1, 1][..];
    let sub1 = &[133, 5, 0x5a, 0x60, 202, 1, 0x61][..];
    let parts = [sub3, sub1].concat();
    multi.insert(2, prefix(0, parts.clone()));
    physical(multi.clone()).unwrap();
    single(&mut VvcAccessUnitAssembler::default(), &multi).unwrap();
    assert_eq!(physical(picture(0, &[&parts])).err(), Some(5));
    let mut different = parts;
    *different.last_mut().unwrap() = 0x11;
    multi[2] = prefix(0, different);
    assert_eq!(physical(multi).err(), Some(2));
}
