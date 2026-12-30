//! H.274 §8.39.2, H.266 D.12.20. AU checks happen before OLS filtering.
use super::{buffering::Readers, sei_declarations::nested, transfer::push, *};
use wire_codec::{BitWrite, MsbBitWriter};

const BASE: VvcLayerId = VvcLayerId::BASE;
const TIMING: &[u8] = include_bytes!("../../../../tests/vtm-shutter-timing.vvc");
const RPR: &[u8] = include_bytes!("../../../../tests/vtm-rpr-p.vvc");
const CANCEL: &[u8] = &[226, 1, 0xc0];
// 128x96, regions 9 and 2. VTM 24.0 --SEIPRIEnabled=1,
// --SEIPRIResamplingWidthNumMinus1=0,1 and the same vertical factors.
const FIXED: &[u8] = &[
    226, 20, 80, 13, 128, 63, 128, 47, 165, 138, 0, 1, 253, 240, 0, 15, 0, 3, 235, 240, 0, 64,
];

fn message(mut b: MsbBitWriter) -> Vec<u8> {
    if !b.is_byte_aligned() {
        b.write_rbsp_trailing_bits();
    }
    let payload = b.into_vec();
    let mut m = vec![226, payload.len() as u8];
    m.extend(payload);
    m
}

fn whole(ids: &[u64]) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_bits(2, 1).unwrap();
    b.write_ue(ids.len() as u64 - 1).unwrap();
    b.write_bits(12, 1 << 11).unwrap(); // explicit layers, implicit IDs, no target
    b.write_ue(0).unwrap();
    for &layer in ids {
        b.write_ue(layer).unwrap();
        b.write_bit(true);
    }
    message(b)
}

fn rect(max: bool, x: u64, w: u64, target_width: u64, dest_x: u64) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_bits(2, 1).unwrap();
    b.write_ue(0).unwrap();
    b.write_bit(false);
    b.write_bit(max);
    b.write_bits(10, (7 << 2) | 1).unwrap(); // unit=1, coordinates u(8), target present
    b.write_bits(16, target_width - 1).unwrap();
    b.write_bits(16, 31).unwrap();
    b.write_ue(0).unwrap();
    for v in [x, 0, w - 1, 31, dest_x, 0] {
        b.write_bits(8, v).unwrap();
    }
    message(b)
}

#[test]
fn packed_regions_original_scope_and_derived_bounds_on_both_paths() {
    let base = first(TIMING, 8);
    for (data, ok) in [
        (FIXED.to_vec(), true),
        (rect(false, 0, 128, 128, 0), true),
        (rect(false, 1, 126, 128, 0), false),
        (rect(false, 0, 127, 128, 0), false),
        (rect(false, 2, 128, 128, 0), false),
        (rect(false, 0, 126, 127, 0), false),
        (rect(false, 0, 126, 128, 1), false),
        (rect(false, 0, 126, 128, 2), true),
        (rect(false, 0, 126, 128, 4), false),
        (whole(&[0]), true),
        (whole(&[1]), false),
        (whole(&[0, 1]), false),
        (whole(&[56]), true), // D.12.20 discards the entire message
        ([whole(&[0, 63]), CANCEL.to_vec()].concat(), true),
    ] {
        let mut reader = Readers::default();
        for omit in [0, 4096] {
            let mut raw = [42, 1, 0x55].repeat(omit);
            raw.extend(nested(&data));
            let mut units = base.clone();
            units.insert(6, prefix(0, raw));
            reader.picture(&units, (!ok).then_some(6));
            reader.picture(&base, None);
        }
    }
}

#[test]
fn packed_regions_maximum_mode_scales_each_axis_then_rounds_target_back() {
    // 192, 96, 192. A source width of 190 rounds to 95 on the smaller
    // picture. An unscaled width of 96 needs only a 96-sample target.
    let original = first(RPR, 8);
    for (max, x, w, tw, ok) in [
        (false, 0, 96, 96, true),
        (false, 0, 192, 192, false),
        (true, 0, 192, 192, true),
        (true, 0, 190, 192, false),
        (true, 2, 188, 192, false),
        (true, 4, 188, 188, true),
        (true, 0, 192, 190, false),
    ] {
        let mut r = Readers::default();
        r.picture(&original[..5], None);
        let mut p = original[5..].to_vec();
        p.insert(1, prefix(0, rect(max, x, w, tw, 0)));
        r.picture(&p, (!ok).then_some(1));
    }
}

#[test]
fn packed_regions_disjoint_subpictures_still_share_one_physical_pu() {
    let stream = first(include_bytes!("../../../../tests/vtm-subpic-id31.vvc"), 6);
    let sub = |id, data: &[u8]| {
        prefix(
            0,
            [&[133, 2 + data.len() as u8, 0x5a, id][..], data].concat(),
        )
    };
    let mut idr = stream;
    idr.insert(2, sub(0xe0, &whole(&[0])));
    idr.insert(3, sub(0x60, &whole(&[0])));
    let au = push(&mut VvcAccessUnitAssembler::default(), &idr);
    assert_eq!(au.packed_regions_update(), Some((2, 6)));
    let source = physical(idr.clone()).unwrap();
    assert_eq!(source.packed_regions_update(BASE), Some((2, 6)));
    idr[3] = sub(0x60, CANCEL);
    Readers::default().picture(&idr, Some(3));
    // Identical known fields with a different extension bit also conflict.
    let mut extended = whole(&[0]);
    extended[1] += 1;
    extended.push(0xc0);
    idr[3] = sub(0x60, &extended);
    Readers::default().picture(&idr, Some(3));
}

#[test]
fn packed_regions_different_pus_must_be_disjoint_and_fit_one_output_set() {
    let high = VvcLayerId::try_from(1).unwrap();
    let mut stream = first(GROUPED, 13);
    stream.insert(11, prefix(1, whole(&[1])));
    stream.insert(6, prefix(0, whole(&[0])));
    let group = physical(stream.clone()).unwrap();
    assert_eq!(group.packed_regions_update(BASE), Some((6, 2)));
    assert_eq!(group.packed_regions_update(high), Some((12, 2)));
    stream[6] = prefix(0, whole(&[1, 0]));
    assert_eq!(physical(stream.clone()).err(), Some(12));
    stream[12] = prefix(1, CANCEL.to_vec());
    assert!(physical(stream.clone()).is_ok());
    stream[12] = prefix(1, whole(&[0, 1]));
    assert_eq!(physical(stream).err(), Some(12));
    // OLS 1 decodes layer 0 as a dependency but outputs only layer 1.
    let mut dependent = first(include_bytes!("../../../../tests/vtm-ilrp.vvc"), 13);
    dependent.insert(6, prefix(0, whole(&[0, 1])));
    assert_eq!(physical(dependent).err(), Some(6));
}

#[test]
fn packed_regions_ols_checks_the_input_before_discard_and_preserves_the_promoted_source() {
    let mut stream = first(SEPARATE, 15);
    stream.insert(7, prefix(0, nested(&whole(&[0]))));
    let survey: VvcLayerSurvey = stream.iter().map(VvcNalUnit::header).collect();
    let group = physical(stream.clone()).unwrap();
    assert_eq!(group.packed_regions_update(BASE), Some((7, 5)));
    let plan = survey
        .select(
            &group,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (n, tag) in plan.extract_au(group.units().to_vec()).unwrap() {
        assert!(reader.push(n, tag).unwrap().is_none());
    }
    let au = reader.finish_access_unit().unwrap().unwrap();
    let (i, at) = au.packed_regions_update().unwrap();
    assert_eq!(at, 2);
    assert!(
        matches!(&au.units()[i].1,VvcExtractionSource::Promoted(7,origins) if origins.original_byte(at)==Some(5))
    );
    stream.remove(7);
    let mut dropped = stream.clone();
    dropped.insert(13, prefix(3, whole(&[3])));
    let source = physical(dropped).unwrap();
    assert_eq!(
        source.packed_regions_update(VvcLayerId::try_from(3).unwrap()),
        Some((13, 2))
    );
    let mut reader = plan.assembler().unwrap();
    for (n, tag) in plan.extract_au(source.into_units()).unwrap() {
        assert!(reader.push(n, tag).unwrap().is_none());
    }
    assert_eq!(
        reader
            .finish_access_unit()
            .unwrap()
            .unwrap()
            .packed_regions_update(),
        None
    );
    stream.insert(13, prefix(3, whole(&[0, 3])));
    assert_eq!(physical(stream.clone()).err(), Some(13));
    assert!(
        plan.extract_au(stream.into_iter().map(|n| (n, ())).collect())
            .is_err()
    );
}

#[test]
fn packed_regions_layered_and_inter_slice_owner_use_the_actual_vcl() {
    let mut group = first(GROUPED, 13);
    group.insert(6, prefix(0, nested(&whole(&[1, 0]))));
    let survey: VvcLayerSurvey = group.iter().map(VvcNalUnit::header).collect();
    let au = physical(group).unwrap();
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&au, None, None).unwrap() else {
        panic!()
    };
    let mut reader = plan.assembler().unwrap();
    for (nal, tag) in plan.extract_au(au).unwrap() {
        assert!(reader.push(nal, tag).unwrap().is_none());
    }
    let au = reader.finish().unwrap().unwrap();
    for pu in au.pictures() {
        let source = pu.packed_regions_update();
        assert_eq!(source, au.packed_regions_update(pu.layer_id()));
        let (i, offset) = source.unwrap();
        assert_eq!(*au.units()[i].1.original(), 6);
        assert_eq!(offset, 5);
    }

    // A nested NAL for all layers may have a different header layer
    // from its containing PU. The implicit ID is still that of the VCL.
    let mut cross = first(GROUPED, 13);
    cross.insert(11, prefix(0, nested(&whole(&[1]))));
    let upper = VvcLayerId::try_from(1).unwrap();
    assert_eq!(
        physical(cross.clone())
            .unwrap()
            .packed_regions_update(upper),
        Some((11, 5))
    );
    cross[11] = prefix(0, nested(&whole(&[0])));
    assert_eq!(physical(cross).err(), Some(11));

    let mut slices = two_slices();
    slices.insert(4, prefix(0, whole(&[0])));
    slices.insert(3, prefix(0, whole(&[0])));
    Readers::default().picture(&slices, None);
    slices[5] = prefix(0, CANCEL.to_vec());
    Readers::default().picture(&slices, Some(5));
}
