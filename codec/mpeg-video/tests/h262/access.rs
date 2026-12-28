use super::*;
use codec_mpeg_video::h262::access::{AccessUnit, Configuration};

fn headers(records: &[&[u8]]) -> Headers {
    check(&records.concat()).0
}

#[test]
fn config_and_picture_have_disjoint_boundaries_and_share_the_unit_coordinates() {
    let cfg = headers(&[SEQUENCE, EXT]);
    let config = Configuration::from_headers(&cfg).unwrap();
    assert_eq!(config.sequence().dimensions(), (160, 96));
    assert!(config.display().is_none());
    assert!(AccessUnit::plan(&cfg, None).is_err());
    let pic = headers(&[I, IC, FIRST]);
    assert!(Configuration::from_headers(&pic).is_err());
    assert!(matches!(
        AccessUnit::plan(&pic, None),
        Err(VideoError::Missing {
            syntax: "active sequence"
        })
    ));
    let plan = AccessUnit::plan(&pic, Some(&config)).unwrap();
    assert_eq!(plan.next_configuration(), Some(&config));
    assert!(plan.second_field().is_none());
    let first = plan.first_picture();
    assert_eq!(first.header().picture_coding_type, PictureType::Intra);
    assert_eq!(first.coding().picture_structure, PictureStructure::Frame);
    assert_eq!(first.first_slice_index(), 2);
    assert_eq!(first.slices(), &pic.units()[2..]);
    let slice = Slice::decode_with_exact(FIRST, first.context()).unwrap();
    assert_eq!(slice.macroblocks().len(), 1);
    for invalid in [
        headers(&[I, IC]),
        headers(&[I, IC, FIRST, P, PC, FIRST]),
        headers(&[I, IC, FIRST, GROUP]),
    ] {
        assert!(AccessUnit::plan(&invalid, Some(&config)).is_err());
    }
}

#[test]
fn config_survives_reference_barriers_and_retires_at_sequence_end() {
    let full = headers(&[SEQUENCE, EXT, I, IC, FIRST]);
    let cold = AccessUnit::plan(&full, None).unwrap();
    assert!(cold.resets_references());
    let active = cold.next_configuration().unwrap();
    let mut changed = SEQUENCE.to_vec();
    changed[4] += 1;
    for (seq, group, reset) in [
        (SEQUENCE, &[][..], false),
        (SEQUENCE, GROUP, true),
        (&changed, &[][..], true),
    ] {
        let h = headers(&[seq, EXT, group, I, IC, FIRST]);
        let a = AccessUnit::plan(&h, Some(active)).unwrap();
        assert_eq!(a.resets_references(), reset);
        assert_eq!(a.next_configuration() == Some(active), seq == SEQUENCE);
    }
    let end = headers(&[I, IC, FIRST, b"\0\0\x01\xb7"]);
    let last = AccessUnit::plan(&end, Some(active)).unwrap();
    assert!(last.next_configuration().is_none());
    assert_eq!(last.first_picture().configuration(), active);
}

#[test]
fn complementary_fields_capture_matrix_downloads_at_their_own_position() {
    let mut ext = EXT.to_vec();
    ext[5] &= !0x08;
    let field = |id: u8| {
        let mut coding = IC.to_vec();
        coding[6..].copy_from_slice(&[0xf0 | id, 0, 0]);
        coding
    };
    let mut matrix = vec![(4, 3), (1, 1), (8, 8)];
    matrix.extend([(8, 112); 63]);
    matrix.extend([(1, 0); 3]);
    let update = bits(0xb5, &matrix);
    let base = Configuration::from_headers(&headers(&[SEQUENCE, &ext])).unwrap();
    let incomplete = headers(&[I, &field(1), &update, FIRST]);
    assert!(AccessUnit::plan(&incomplete, Some(&base)).is_err());
    let pair = headers(&[I, &field(1), FIRST, I, &field(2), &update, FIRST]);
    let step = AccessUnit::plan(&pair, Some(&base)).unwrap();
    assert_eq!(step.first_picture().configuration(), &base);
    let second = step.second_field().unwrap();
    assert_eq!(
        second.coding().picture_structure,
        PictureStructure::BottomField
    );
    assert_eq!(second.first_slice_index(), 6);
    assert_ne!(second.configuration(), &base);
    assert_eq!(step.next_configuration(), Some(second.configuration()));
}
