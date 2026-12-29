//! H.274 §8.12.2. Alternative transfer characteristics persist in
//! decoding order. H.266 D.12.1 also treats a zero-recovery GDR as IRAP.
use super::{buffering::Readers, sei_declarations::nested, *};

// VTM 24.0 low-delay P, --ColourPrimaries=9 --TransferCharacteristics=14
// --MatrixCoefficients=9 --SEIPreferredTransferCharacteristics=16
// --SEICCVEnabled=1 --SEICCVCancelFlag=0 --SEICCVPersistenceFlag=1.
const STREAM: &[u8] = include_bytes!("../../../../tests/vtm-atc-ccv.vvc");
const PQ: &[u8] = &[147, 1, 16];
const HLG: &[u8] = &[147, 1, 18];

#[test]
fn atc_requires_the_first_irap_and_preserves_exact_payload_identity() {
    let stream = first(STREAM, 11);
    assert_eq!(stream[2], prefix(0, PQ.to_vec()));
    for (initial, later, ok) in [
        (None, PQ, false),
        (Some(PQ), PQ, true),
        (Some(PQ), HLG, false),
        (Some(PQ), &[147, 2, 16, 0x80], false),
        (Some(&[147, 2, 16, 0x80][..]), &[147, 2, 16, 0x80], true),
        (Some(&[147, 2, 16, 0x40][..]), &[147, 2, 16, 0x80], false),
    ] {
        let mut idr = stream[..7].to_vec();
        if let Some(data) = initial {
            idr[2] = prefix(0, data.to_vec());
        } else {
            idr.remove(2);
        }
        for skip in [0, 4096] {
            let mut readers = Readers::default();
            readers.picture(&idr, None);
            readers.picture(&stream[7..9], None);
            let mut picture = stream[9..].to_vec();
            let mut bytes = [42, 1, 0x59].repeat(skip);
            bytes.extend(nested(later));
            picture.insert(0, prefix(0, bytes));
            readers.picture(&picture, (!ok).then_some(0));
            readers.picture(&stream[..7], None);
        }
    }
}

pub(super) fn push(
    r: &mut VvcAccessUnitAssembler<usize>,
    picture: &[VvcNalUnit],
) -> VvcAccessUnit<usize> {
    for (i, n) in picture.iter().enumerate() {
        assert!(r.push(n.clone(), i).unwrap().is_none());
    }
    r.finish_access_unit().unwrap().unwrap()
}

#[test]
fn a_whole_transfer_is_inherited_without_a_stale_source_or_overwriting_vui() {
    let mut stream = first(STREAM, 11);
    let mut reader = VvcAccessUnitAssembler::default();
    for code in [16, 253] {
        stream[2] = prefix(0, vec![147, 1, code]);
        let au = push(&mut reader, &stream[..7]);
        let transfer = au.alternative_transfer().unwrap();
        assert_eq!(transfer.preferred_transfer_characteristics.as_u8(), code);
        assert_eq!(
            au.config()
                .sequence()
                .vui
                .as_ref()
                .unwrap()
                .vui_transfer_characteristics
                .unwrap()
                .as_u8(),
            14
        );
        assert_eq!(au.alternative_transfer_update(), Some((2, 2)));
        assert_eq!(au.alternative_transfer_source(), Some((2, 2)));
        let mut next = stream[7..9].to_vec();
        next.insert(0, prefix(0, vec![147, 0]));
        let mut last = stream[9..].to_vec();
        last.push(nal(VvcNaluType::SuffixSeiNut, &[147, 1, 18, 0x80]));
        for units in [next, last] {
            let au = push(&mut reader, &units);
            assert_eq!(au.alternative_transfer(), Some(transfer));
            assert_eq!(au.alternative_transfer_update(), None);
            assert_eq!(au.alternative_transfer_source(), None);
        }
    }
}

#[test]
fn a_partial_repetition_neither_replaces_the_whole_source_nor_hides_a_conflict() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-subpic-id31.vvc").as_slice())
            .unwrap();
    let nals: Vec<_> = stream.units().iter().map(|n| n.nal.clone()).collect();
    let mut idr = nals[..6].to_vec();
    let mut later = nals[6..].to_vec();
    let sub3 = [133, 5, 0x5a, 0xe0, 147, 1, 16];
    let sub1 = [133, 5, 0x5a, 0x60, 147, 1, 18];
    idr.insert(2, prefix(0, PQ.to_vec()));
    later.insert(0, prefix(0, sub3.to_vec()));
    let mut reader = VvcAccessUnitAssembler::default();
    let original = push(&mut reader, &idr);
    let repeated = push(&mut reader, &later);
    assert_eq!(
        repeated.alternative_transfer(),
        original.alternative_transfer()
    );
    assert_eq!(repeated.alternative_transfer_update(), None);
    assert_eq!(repeated.alternative_transfer_source(), Some((0, 6)));
    for (first, change, expected) in [
        (PQ, &sub1[..], Some(0)),
        (&sub3, &sub1, None),
        (&sub3, HLG, Some(0)),
        (&sub3, &sub3, None),
    ] {
        let mut readers = Readers::default();
        idr[2] = prefix(0, first.to_vec());
        later[0] = prefix(0, change.to_vec());
        readers.picture(&idr, None);
        readers.picture(&later, expected);
    }
}

#[test]
fn nested_transfer_updates_identify_the_actual_carrier_after_ols_promotion() {
    let mut units = first(SEPARATE, 15);
    units.insert(7, prefix(0, nested(PQ)));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let physical = physical(units).unwrap();
    let layer = VvcLayerId::BASE;
    assert_eq!(physical.alternative_transfer_update(layer), Some((7, 5)));
    assert_eq!(physical.alternative_transfer_source(layer), Some((7, 5)));
    let plan = survey
        .select(
            &physical,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (nal, tag) in plan.extract_au(physical.units().to_vec()).unwrap() {
        assert!(reader.push(nal, tag).unwrap().is_none());
    }
    let au = reader.finish_access_unit().unwrap().unwrap();
    assert_eq!(
        au.alternative_transfer(),
        physical.alternative_transfer(layer)
    );
    let (i, offset) = au.alternative_transfer_update().unwrap();
    assert_eq!(offset, 2);
    assert!(
        matches!(&au.units()[i].1, VvcExtractionSource::Promoted(7, origins) if origins.original_byte(offset) == Some(5))
    );
}

#[test]
fn grouped_layers_inherit_separately_and_repetition_is_local_to_its_target() {
    let data = VvcAnnexB::decode_exact(Bytes::from_static(GROUPED)).unwrap();
    let mut units: Vec<_> = data.units().iter().map(|n| n.nal.clone()).collect();
    units.insert(16, prefix(1, HLG.to_vec()));
    units.insert(11, prefix(1, HLG.to_vec()));
    units.insert(6, prefix(0, PQ.to_vec()));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut split = VvcAccessUnitSplitter::default();
    let mut groups = Vec::new();
    for (i, n) in units.into_iter().enumerate() {
        groups.extend(split.push(n, i).unwrap());
    }
    groups.extend(split.finish().unwrap());
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&groups[0], None, None).unwrap() else {
        panic!("expected grouped OLS")
    };
    let mut r = plan.assembler().unwrap();
    assert_eq!(groups.len(), 3);
    for (i, physical) in groups.into_iter().enumerate() {
        for (n, tag) in plan.extract_au(physical).unwrap() {
            assert!(r.push(n, tag).unwrap().is_none());
        }
        let au = r.finish_access_unit().unwrap().unwrap();
        for pu in au.pictures() {
            let layer = pu.layer_id();
            let upper = layer != VvcLayerId::BASE;
            assert_eq!(pu.alternative_transfer(), au.alternative_transfer(layer));
            assert_eq!(
                pu.alternative_transfer()
                    .unwrap()
                    .preferred_transfer_characteristics
                    .as_u8(),
                if upper { 18 } else { 16 }
            );
            assert_eq!(
                pu.alternative_transfer_update(),
                au.alternative_transfer_update(layer)
            );
            assert_eq!(
                pu.alternative_transfer_source(),
                au.alternative_transfer_source(layer)
            );
            assert_eq!(
                pu.alternative_transfer_update(),
                pu.alternative_transfer_source()
            );
            assert_eq!(
                pu.alternative_transfer_update().is_some(),
                i == 0 || (i == 1 && upper)
            );
        }
    }
}
