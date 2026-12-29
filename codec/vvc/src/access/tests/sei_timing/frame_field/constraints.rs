//! H.266 §§7.4.3.1, 7.4.3.3 and 7.4.4.1. Fields in actual PTL scopes.
use super::*;
use wire_codec::WireEncode;

fn field_au(frame_only: bool) -> Vec<VvcNalUnit> {
    let mut units = vtm()[..7].to_vec();
    units[1] = edited(&units[1], |s| {
        if !frame_only {
            s[4] &= !0x80;
        }
        s[110] |= 0x80; // sps_field_seq_flag
    });
    units.insert(5, prefix(0, vec![168, 1, 0x92]));
    units
}

#[test]
fn frame_only_sps_requires_actual_activation() {
    let field = field_au(true);
    // The bare SPS still exposes both original bits with no picture context.
    let sps = &field[1];
    let report = VvcSequenceHeader::inspect_bytes(sps.payload().clone());
    let plain =
        VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(sps.payload().clone())).unwrap();
    assert_eq!(report.parsed.unwrap(), plain);
    assert!(plain.sps_field_seq_flag);
    assert!(
        plain
            .prefix
            .profile_tier_level
            .unwrap()
            .ptl_frame_only_constraint_flag
    );
    assert!(VvcAccessUnit::try_new(None, field.clone()).is_err());
    assert_eq!(physical(field.clone()).err(), Some(6));
    let mut config = VvcAccessUnitAssembler::<()>::try_with_parameter_sets(&field[1..5]).unwrap();
    config.push(field[5].clone(), ()).unwrap();
    assert!(config.push(field[6].clone(), ()).is_err());
    // The same record with a different ID is never referenced by the PU.
    let mut ordinary = vtm()[..7].to_vec();
    ordinary.insert(2, edited(sps, |s| s[0] |= 0x10));
    Readers::default().picture(&ordinary, None);
    Readers::default().picture(&field_au(false), None);
}

fn dci(alternative: bool) -> VvcNalUnit {
    if alternative {
        nal(
            VvcNaluType::DciNut,
            &[1, 2, 0x33, 0x80, 0, 2, 0x33, 0, 0, 0x40],
        )
    } else {
        nal(VvcNaluType::DciNut, &[0, 2, 0x33, 0x80, 0, 0x40])
    }
}

#[test]
fn frame_only_dci_uses_every_alternative_and_crosses_cvs_boundaries() {
    for alternative in [false, true] {
        let mut readers = Readers::default();
        let mut initial = vtm()[..7].to_vec();
        initial.insert(1, dci(alternative));
        readers.picture(&initial, None);
        let field = field_au(false);
        readers.picture(&field, (!alternative).then_some(6));
        // A different bitstream after a rejected AU has no DCI history.
        readers.picture(&field, None);
        let mut first = field.clone();
        first.insert(1, dci(alternative));
        Readers::default().picture(&first, (!alternative).then_some(7));
        // A reader may begin before a repeated DCI. The DCI itself
        // then proves the contradiction with an earlier field.
        let mut late = Readers::default();
        late.picture(&field, None);
        late.picture(&initial, (!alternative).then_some(1));
    }
    let mut ignored = field_au(false);
    let dci = dci(false);
    let mut header = dci.header();
    header.nuh_reserved_zero_bit = true;
    ignored.insert(
        1,
        VvcNalUnit::try_new(header, dci.payload().clone()).unwrap(),
    );
    Readers::default().picture(&ignored, None);
}

fn grouped_field(frame_only: bool) -> Vec<VvcNalUnit> {
    let mut units = first(GROUPED, 13);
    // Lower-only OLS 0 remains frame-only. The upper SPS is used by OLS 1.
    if !frame_only {
        units[2] = edited(&units[2], |v| v[12] &= !0x80);
    }
    units[8] = edited(&units[8], |s| {
        s[4] &= !0x80;
        s[109] |= 1;
    });
    units.insert(11, prefix(1, vec![168, 1, 0x92]));
    units
}

#[test]
fn frame_only_vps_checks_the_ols_including_the_picture_before_projection() {
    for frame_only in [false, true] {
        let mut units = grouped_field(frame_only);
        // An SPS may arrive before its VPS, which must be available at PH.
        units.swap(2, 3);
        assert_eq!(physical(units.clone()).err(), frame_only.then_some(12));
        let config = VvcConfig::try_from_active_parameter_sets_in_layer(
            [&units[3], &units[8], &units[9], &units[10]],
            VvcLayerId::try_from(1).unwrap(),
        )
        .unwrap();
        let ctx = VvcNalContext::Picture {
            config: &config,
            picture_header: None,
        };
        let raw = units[12].encode_to_bytes().unwrap();
        let report = VvcInspectedNal::inspect_bytes_with(raw.clone(), ctx);
        let ordinary = VvcInspectedNal::decode_wire_with(&mut ByteReader::from_bytes(raw), ctx);
        assert_eq!(ordinary.is_err(), frame_only);
        assert_eq!(
            report.parsed.map_err(|e| e.to_string()),
            ordinary.map_err(|e| e.to_string())
        );
    }
    let mut units = grouped_field(false);
    // An unrelated VPS cannot impose a frame-only restriction.
    units.insert(
        3,
        edited(&units[2], |v| {
            v[0] ^= 0x30;
            v[12] |= 0x80;
        }),
    );
    assert!(physical(units).is_ok());
}

#[test]
fn frame_only_reference_layer_uses_the_actual_sublayer_limit() {
    use crate::access::layers::immediate_refresh;
    use VvcNaluType::*;
    for limit in [0, 2] {
        let mut data = video::EXPLICIT.to_vec();
        // PTL 0 applies to OLS 0 and 2. PTL 1, used by OLSs 1 and 3,
        // permits fields. Layer index 1 is a reference in OLS 2.
        data[22] &= !0x80;
        if limit == 0 {
            data[5] &= !0x08; // vps_max_tid_il_ref_pics_plus1[2][1] = 0
        }
        let mut video =
            VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(data.into())).unwrap();
        assert_eq!(video.output_layer_sets[2].sublayers[1], Some(limit));
        let rules = video.layer_rules(video.layer_id(1).unwrap()).unwrap();
        for tid in 0..=2 {
            assert_eq!(rules.check_field_picture(tid, false).is_err(), tid < limit);
        }
        for (kind, mixed, recovery, immediate) in [
            (CraNut, false, None, true),
            (IdrNLp, true, None, false),
            (GdrNut, false, Some(0), true),
            (GdrNut, false, Some(1), false),
        ] {
            assert_eq!(immediate_refresh(kind, mixed, recovery), immediate);
            assert_eq!(
                rules.check_field_picture(0, immediate).is_err(),
                limit > 0 || immediate
            );
        }
        // Isolate the layer's reference role in OLS 2. A DCI applies
        // to every OLS but not to an ordinary PU removed from them all.
        let layer = video.layer_id(1).unwrap();
        let all = assembler::TimingOls::explicit(&video);
        assert!(all.includes_picture(layer, 2, false));
        video.output_layer_sets.truncate(3);
        video.output_layer_sets.remove(1);
        let reference = assembler::TimingOls::explicit(&video);
        assert!(reference.includes_picture(layer, 0, true));
        for tid in 0..=2 {
            assert_eq!(reference.includes_picture(layer, tid, false), tid < limit);
        }
    }
}
