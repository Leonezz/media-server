//! H.266 D.12.4 and D.12.8. Prefix SEI messages on the original VTM slices.
use super::{buffering::Readers, *};

const DRAP: &[u8] = &[145, 0];
const EDRAP: &[u8] = &[206, 6, 0, 0, 0x80, 0, 0, 0];

#[test]
fn drap_requires_trail_even_when_nested_or_past_the_detail_budget() {
    let stream = vtm();
    for message in [DRAP, EDRAP] {
        for skip in [0, 4096] {
            for nesting in [None, Some(0x30), Some(0x7e)] {
                let mut raw = [42, 1, 0x55].repeat(skip);
                if let Some(flags) = nesting {
                    // All layers, or a subpicture list on a singleton layer.
                    raw.extend([133, 1 + message.len() as u8, flags]);
                }
                raw.extend(message);
                let sei = prefix(0, raw);
                let mut units = stream[..7].to_vec();
                units.insert(5, sei.clone());
                let mut readers = Readers::default();
                readers.picture(&units, Some(5));
                readers.picture(&stream[..7], None);
                let mut trail = stream[7..10].to_vec();
                trail.insert(1, sei);
                readers.picture(&trail, None);
            }
        }
    }
}

#[test]
fn drap_requires_tid_zero_and_never_provides_a_cold_start() {
    let stream = first(
        include_bytes!("../../../../tests/vtm-tile-symmetric-refine-b.vvc"),
        11,
    );
    let mut readers = Readers::default();
    readers.picture(&stream[..5], None);
    readers.picture(&stream[5..8], None);
    let mut trail = stream[8..].to_vec();
    let mut h = trail[1].header();
    assert_eq!(h.nal_unit_type, VvcNaluType::TrailNut);
    assert_eq!(h.temporal_id(), 5);
    h.nal_unit_type = VvcNaluType::PrefixSeiNut;
    trail.insert(
        1,
        VvcNalUnit::try_new(h, prefix(0, DRAP.to_vec()).payload().clone()).unwrap(),
    );
    readers.picture(&trail, Some(1));

    let stream = vtm();
    let idr = VvcAccessUnit::try_new(None, stream[..7].to_vec()).unwrap();
    for message in [DRAP, EDRAP] {
        let mut units = stream[7..10].to_vec();
        units.insert(1, prefix(0, message.to_vec()));
        let au = VvcAccessUnit::try_new(Some(idr.config().clone()), units).unwrap();
        assert!(!au.is_decoding_refresh());
        assert!(!au.is_random_access());
        assert!(!au.can_start_stream());
    }
}

#[test]
fn drap_ignores_reserved_suffix_and_damaged_optional_details() {
    for message in [DRAP, EDRAP] {
        let mut units = vtm()[..7].to_vec();
        let raw = prefix(0, message.to_vec());
        units.push(
            VvcNalUnit::try_new(
                VvcNaluHeader::new(VvcNaluType::SuffixSeiNut),
                raw.payload().clone(),
            )
            .unwrap(),
        );
        Readers::default().picture(&units, None);
    }
    let mut units = vtm()[..7].to_vec();
    units.insert(5, prefix(0, vec![206, 2, 0, 0]));
    Readers::default().picture(&units, None);
}

#[test]
fn drap_bad_upper_layer_is_not_hidden_by_ols_extraction() {
    let units = first(SEPARATE, 15);
    let source = physical(units.clone()).unwrap();
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let plan = survey
        .select(
            &source,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    assert_eq!(plan.layer_id().get(), 0);
    assert!(plan.extract_au(source.into_units()).is_ok());
    let mut units = units;
    units.insert(13, nal(VvcNaluType::RsvNvcl26, &[0x80]));
    units.insert(14, prefix(3, vec![133, 3, 0x18, 145, 0]));
    assert_eq!(physical(units.clone()).err(), Some(14));
    assert!(
        plan.extract_au(units.into_iter().map(|n| (n, ())).collect())
            .is_err()
    );
}
