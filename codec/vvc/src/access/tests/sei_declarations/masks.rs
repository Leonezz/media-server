//! H.274 §8.33.2. Independently packed SDI and OMI messages injected
//! into VTM 24 two-layer streams before projection.
use super::*;
use wire_codec::{BitWrite, MsbBitWriter};

// Primary layer 0, with AUX_OBJECT_MASK at layer 3 or 1 respectively.
const MASK_3: &[u8] = &[208, 6, 5, 0, 0, 0x30, 0x30, 0];
const MASK_1: &[u8] = &[208, 6, 5, 0, 0, 0x10, 0x30, 0];
// One-bit IDs, 10-bit samples. Each explicit update clears the mask list.
const CLEAR: &[u8] = &[217, 2, 0x36, 0x1c];
const INHERIT: &[u8] = &[217, 2, 0x36, 8];
const TWO: &[u8] = &[217, 3, 0x15, 0x87, 0xc0];
const CANCEL: &[u8] = &[217, 1, 0xc0];

fn first(data: Vec<u8>) -> Vec<VvcNalUnit> {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ols.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..15].iter().map(|u| u.nal.clone()).collect();
    units.insert(7, prefix(0, data));
    units
}

fn boxed(bits: u32, value: u64, left: u16, top: u16) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_bits(2, 0).unwrap(); // nonpersistent, not cancelled
    b.write_ue(0).unwrap();
    b.write_ue(0).unwrap();
    b.write_ue(u64::from(bits - 8)).unwrap();
    b.write_bits(4, 0).unwrap();
    b.write_bit(true);
    b.write_ue(1).unwrap();
    b.write_bits(2, 1).unwrap(); // ID 0, new object
    b.write_bits(bits, value).unwrap();
    b.write_bit(true);
    for v in [top, left, 1, 2] {
        b.write_bits(16, u64::from(v)).unwrap();
    }
    if !b.is_byte_aligned() {
        b.write_rbsp_trailing_bits();
    }
    let rbsp = b.into_vec();
    let mut body = vec![217, rbsp.len() as u8];
    body.extend(rbsp);
    body
}

#[test]
fn omi_obeys_sdi_order_scope_and_ignore_rules_even_when_detail_is_omitted() {
    let primary_only = |m: &[u8]| [&[133, 1 + m.len() as u8, 0x18][..], m].concat();
    for count in [0, 4096] {
        let lead = [42, 1, 0x59].repeat(count);
        let body = |a: &[u8], b: &[u8]| [lead.as_slice(), a, b].concat();
        for m in [CLEAR.to_vec(), CANCEL.to_vec(), primary_only(CLEAR)] {
            let au = physical(first(body(MASK_3, &m))).unwrap();
            assert_eq!(
                au.layer_role(VvcLayerId::BASE),
                VvcLayerRole::Known(VvcAuxiliaryId::Primary)
            );
            assert_eq!(physical(first(body(&m, MASK_3))).err(), Some(7));
            let mut later = first(body(&m, &[]));
            later.insert(8, prefix(0, MASK_3.to_vec()));
            assert_eq!(physical(later).err(), Some(8));
        }
        for m in [
            TWO.to_vec(),
            INHERIT.to_vec(),
            primary_only(INHERIT),
            nested(CLEAR),
        ] {
            assert_eq!(physical(first(body(MASK_3, &m))).err(), Some(7));
        }
        // Without a suitable SDI there is no usable mask association.
        physical(first(body(INHERIT, &[]))).unwrap();
        physical(first(body(INHERIT, DEPTH_3))).unwrap();
        let mut wrong = first(MASK_3.to_vec());
        wrong.insert(14, prefix(3, body(CANCEL, &[])));
        assert_eq!(physical(wrong).err(), Some(14));
    }
}

#[test]
fn omi_checks_the_active_auxiliary_picture_before_selection() {
    // Both VTM PUs have 128x96 4:2:0 and 10-bit samples. The box is two
    // by three chroma units and touches both exclusive cropped edges.
    for (bits, value, x, y, bad) in [
        (10, 1023, 62, 45, false),
        (11, 1024, 62, 45, true),
        (11, 1023, 62, 45, true), // EOF proves the maximum is 10 bits
        (17, 1, 62, 45, true),
        (10, 1, 63, 45, true),
        (10, 1, 62, 46, true),
    ] {
        let message = boxed(bits, value, x, y);
        for lead in [vec![], [42, 1, 0x59].repeat(4096)] {
            let body = [lead, message.clone()].concat();
            let mut group = first(MASK_3.to_vec());
            group.insert(8, prefix(0, body.clone()));
            assert_eq!(physical(group.clone()).err(), bad.then_some(8));
            group.remove(8);
            let suffix = VvcNalUnit::try_new(
                VvcNaluHeader::new(VvcNaluType::SuffixSeiNut),
                prefix(0, body).payload().clone(),
            )
            .unwrap();
            group.insert(9, suffix);
            assert_eq!(physical(group).err(), bad.then_some(9));
        }
    }
    let valid = first([MASK_3, CLEAR].concat());
    let survey: VvcLayerSurvey = valid.iter().map(VvcNalUnit::header).collect();
    let group = physical(valid).unwrap();
    for index in [0, 1] {
        let plan = survey
            .select(
                &group,
                Some(VvcOperatingPoint::try_new(index, 0).unwrap()),
                None,
            )
            .unwrap();
        let mut reader = plan.assembler().unwrap();
        for (n, origin) in plan.extract_au(group.units().to_vec()).unwrap() {
            assert!(reader.push(n, origin).unwrap().is_none());
        }
        assert!(reader.finish_access_unit().unwrap().is_some());
        let wrong = first([MASK_3, TWO].concat());
        assert!(
            plan.extract_au(wrong.into_iter().zip(0..).collect())
                .is_err()
        );
    }
}

fn push_group(
    splitter: &mut VvcAccessUnitSplitter<usize>,
    units: &[VvcNalUnit],
) -> Result<(), usize> {
    let mut at = None;
    for (i, n) in units.iter().enumerate() {
        assert!(
            splitter
                .push_tracked(n.clone(), i, |&j| at = Some(j), Err, |_| {})
                .map_err(|_| at.unwrap())?
                .is_none()
        );
    }
    assert!(
        splitter
            .finish_access_unit_tracked(|&j| at = Some(j), Err)
            .map_err(|_| at.unwrap())?
            .is_some()
    );
    Ok(())
}

#[test]
fn omi_layout_survives_cancellation_but_not_a_clvs_restart_or_failed_au() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-grouped.vvc").as_slice())
            .unwrap();
    let raw: Vec<_> = stream.units().iter().map(|u| u.nal.clone()).collect();
    let initial = |msg: &[u8]| {
        let mut units = raw[..13].to_vec();
        units.insert(6, prefix(0, [MASK_1, msg].concat()));
        units
    };
    let second = |msg: &[u8]| {
        let mut units = raw[13..18].to_vec();
        units.insert(1, prefix(0, msg.to_vec()));
        units
    };
    let wider = &[217, 2, 0x32, 7];
    let mut split = VvcAccessUnitSplitter::default();
    push_group(&mut split, &initial(CLEAR)).unwrap();
    push_group(&mut split, &second(INHERIT)).unwrap();
    push_group(&mut split, &initial(CLEAR)).unwrap();
    push_group(&mut split, &second(CANCEL)).unwrap();
    let mut last = raw[18..].to_vec();
    last.insert(1, prefix(0, wider.to_vec()));
    assert_eq!(push_group(&mut split, &last), Err(1));
    // Change format at a new CLVS without exceeding this stream's 10-bit SPS.
    push_group(&mut split, &initial(&[217, 2, 0x38, 0x70])).unwrap();
    push_group(&mut split, &initial(CLEAR)).unwrap();
    assert_eq!(push_group(&mut split, &initial(INHERIT)), Err(6));
    push_group(&mut split, &initial(&[])).unwrap();
    assert_eq!(push_group(&mut split, &second(INHERIT)), Err(1));
}

#[test]
fn omi_precision_is_provisional_until_the_physical_cvs_closes() {
    let bad = first([MASK_3, &boxed(11, 1, 0, 0)].concat());
    let good = first([MASK_3, CLEAR].concat());
    for next in [false, true] {
        let mut reader = VvcAccessUnitSplitter::default();
        for (i, n) in bad.iter().enumerate() {
            assert!(reader.push(n.clone(), i).unwrap().is_none());
        }
        let group = reader
            .finish_access_unit_tracked(|_| {}, Err)
            .unwrap()
            .unwrap();
        assert_eq!(
            group.mask_precision_sources().collect::<Vec<_>>(),
            [(0, &7)]
        );
        let mut confirmed = None;
        if next {
            for (i, n) in good.iter().enumerate() {
                assert!(reader.push(n.clone(), 100 + i).unwrap().is_none());
            }
            let fresh = reader
                .finish_access_unit_tracked(
                    |_| {},
                    |error| {
                        confirmed = Some(error);
                        Ok(())
                    },
                )
                .unwrap()
                .unwrap();
            assert!(fresh.starts_cvs());
            assert_eq!(
                fresh.mask_precision_sources().collect::<Vec<_>>(),
                [(0, &107)]
            );
            assert!(reader.finish().unwrap().is_none());
        } else {
            confirmed = reader
                .finish_tracked(|_| {}, Err, |source| assert!(source.is_none()))
                .err();
        }
        assert!(matches!(
            confirmed,
            Some(VvcCodecError::MaskSampleWidth {
                primary: 0,
                bits: 11,
                depth: 10
            })
        ));
    }
}

#[test]
fn omi_absent_associated_picture_is_ignored_without_reusing_an_old_sps() {
    let mut split = VvcAccessUnitSplitter::default();
    push_group(&mut split, &first([MASK_3, CLEAR].concat())).unwrap();
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-ols.vvc").as_slice())
            .unwrap();
    let raw = stream.units();
    let mut sparse: Vec<_> = raw[15..18].iter().map(|u| u.nal.clone()).collect();
    sparse.insert(1, prefix(0, boxed(11, 1024, 63, 46)));
    push_group(&mut split, &sparse).unwrap();
    let mut next: Vec<_> = raw[20..].iter().map(|u| u.nal.clone()).collect();
    next.insert(1, prefix(0, INHERIT.to_vec()));
    push_group(&mut split, &next).unwrap();
}
