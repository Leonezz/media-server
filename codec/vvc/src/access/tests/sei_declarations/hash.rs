//! H.274 §8.8 and H.266 D.6.2/D.12.3. Component count, not digest equality.
use super::*;
use VvcHashComponentCheck::{IgnoredReservedMethod, Matches, Mismatch};
use VvcHashScope::{OnlySubpicture, Picture, Subpictures};
use codec_h26x::{VvcHashMethod, VvcHashSignal};

const SINGLE: &[u8] = &[132, 4, 1, 0xff, 0x12, 0x34];
const THREE: &[u8] = &[132, 8, 1, 0x7f, 1, 2, 3, 4, 5, 6];

fn units(data: &'static [u8], count: usize) -> Vec<VvcNalUnit> {
    VvcAnnexB::decode_exact(data).unwrap().units()[..count]
        .iter()
        .map(|u| u.nal.clone())
        .collect()
}

#[test]
fn picture_hash_components_check_the_bound_chroma_and_keep_independent_methods() {
    let base = VvcLayerId::BASE;
    for (source, mono, count) in [
        (
            include_bytes!("../../../../tests/vtm-mono8-p.vvc").as_slice(),
            true,
            5,
        ),
        (
            include_bytes!("../../../../tests/vtm-420-12bit-p.vvc").as_slice(),
            false,
            5,
        ),
        (
            include_bytes!("../../../../tests/vtm-wpp-422-b.vvc").as_slice(),
            false,
            6,
        ),
        (
            include_bytes!("../../../../tests/vtm-wpp-444-p.vvc").as_slice(),
            false,
            6,
        ),
    ] {
        let mut picture = units(source, count);
        let wrong = if mono { THREE } else { SINGLE };
        let reserved = [132, 2, 255, if mono { 0 } else { 0x80 }];
        picture.push(suffix(0, &[wrong, &reserved].concat()));
        let raw = physical(picture.clone()).unwrap();
        let au = VvcAccessUnit::try_new(None, picture).unwrap();
        let values = au.picture_hash_components().collect::<Vec<_>>();
        assert!(raw.picture_hash_components(base).eq(values.iter().copied()));
        assert!(values.iter().all(|v| v.scope == Picture));
        assert_eq!(
            values.iter().map(|v| v.check).collect::<Vec<_>>(),
            [Matches, Mismatch, IgnoredReservedMethod]
        );
        assert_eq!(
            values[0].signal,
            VvcHashSignal {
                method: VvcHashMethod::Md5,
                single_component: mono
            }
        );
        assert_eq!(
            values[1].signal,
            VvcHashSignal {
                method: VvcHashMethod::Crc,
                single_component: !mono
            }
        );
        assert_eq!(values[2].signal.method, VvcHashMethod::Reserved(255));
        assert_eq!((values[1].nal, values[1].rbsp_offset), (count, 2));
        assert_eq!(values[2].rbsp_offset, wrong.len() as u32 + 2);
    }
}

#[test]
fn picture_hash_components_preserve_multi_subpicture_ids_without_promoting_them() {
    let base = VvcLayerId::BASE;
    for skip in [0, 4096] {
        let mut data = [42, 1, 0x55].repeat(skip);
        let start = data.len() as u32;
        data.extend([133, 8, 0x5a, 0xe0]); // ID 3
        data.extend(SINGLE);
        data.extend([133, 12, 0x54, 0xb6]); // IDs 3 and 1
        data.extend(THREE);
        let mut picture = units(include_bytes!("../../../../tests/vtm-subpic-id31.vvc"), 6);
        picture.push(suffix(0, &data));
        let raw = physical(picture.clone()).unwrap();
        let au = VvcAccessUnit::try_new(None, picture).unwrap();
        let found = au.picture_hash_components().collect::<Vec<_>>();
        assert!(raw.picture_hash_components(base).eq(found.iter().copied()));
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].scope, Picture);
        assert_eq!(
            (found[1].scope, found[1].rbsp_offset, found[1].check),
            (Subpictures([3].as_slice()), start + 6, Mismatch)
        );
        assert_eq!(
            (found[2].scope, found[2].rbsp_offset, found[2].check),
            (Subpictures([3, 1].as_slice()), start + 16, Matches)
        );
        let VvcSyntax::Sei(sei) = au.units()[6].0.syntax() else {
            panic!()
        };
        assert!(sei.picture_hashes().iter().next().is_none());
    }
}

#[test]
fn picture_hash_components_bind_the_target_layer_and_the_actual_carrier() {
    let mut nals = units(include_bytes!("../../../../tests/vtm-grouped.vvc"), 13);
    // Replace only layer 0 with the VTM monochrome IDR. Its SPS must name
    // VPS 1 and use the base OLS's level (the coded dimensions are equal).
    let mut mono = units(include_bytes!("../../../../tests/vtm-mono8-p.vvc"), 5);
    mono[0] = edited(&mono[0], |v| {
        v[0] = 1;
        v[3] = 0x33;
        // Insert sps_inter_layer_prediction_enabled_flag = 0 before
        // sps_idr_rpl_present_flag at byte 18, bit 6. No EPBs in this SPS.
        for i in (19..v.len()).rev() {
            v[i] = (v[i - 1] << 7) | (v[i] >> 1);
        }
        v[18] = (v[18] & 0xfc) | ((v[18] & 3) >> 1);
    });
    nals[3..8].clone_from_slice(&mono);
    let mut data = vec![133, 8, 0x75, 0xc0]; // from layer 0 upwards, ID 3
    data.extend(SINGLE);
    nals.insert(7, suffix(0, &data));
    let mut ignored = nals[7].header();
    ignored.nuh_reserved_zero_bit = true;
    nals.insert(7, VvcNalUnit::try_new(ignored, Bytes::new()).unwrap());
    let survey: VvcLayerSurvey = nals.iter().map(VvcNalUnit::header).collect();
    let raw = physical(nals).unwrap();
    let upper = VvcLayerId::try_from(1).unwrap();
    let absent = VvcLayerId::try_from(2).unwrap();
    assert!(raw.picture_hash_components(absent).next().is_none());
    for layer in [VvcLayerId::BASE, upper] {
        let mut found = raw.picture_hash_components(layer);
        let nested = found.next().unwrap();
        assert_eq!((nested.nal, nested.rbsp_offset), (8, 6));
        assert_eq!(nested.scope, OnlySubpicture([3].as_slice()));
        assert_eq!(
            nested.check,
            if layer == upper { Mismatch } else { Matches }
        );
        assert_eq!(found.next().unwrap().check, Matches);
        assert!(found.next().is_none());
    }
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&raw, None, None).unwrap() else {
        panic!()
    };
    let mut reader = plan.assembler().unwrap();
    for (nal, origin) in plan.extract_au(raw).unwrap() {
        assert!(reader.push(nal, origin).unwrap().is_none());
    }
    let au = reader.finish().unwrap().unwrap();
    assert!(au.picture_hash_components(absent).next().is_none());
    for layer in [VvcLayerId::BASE, upper] {
        let mut found = au.picture_hash_components(layer);
        let nested = found.next().unwrap();
        assert_eq!(nested.scope, OnlySubpicture([3].as_slice()));
        assert_eq!(
            nested.check,
            if layer == upper { Mismatch } else { Matches }
        );
        let (nal, tag) = &au.units()[nested.nal];
        assert_eq!(nal.header().nuh_layer_id, VvcLayerId::BASE);
        assert_eq!(tag.original(), &8);
        let direct = found.next().unwrap();
        assert_eq!(direct.scope, Picture);
        assert_eq!(direct.check, Matches);
        assert_eq!(au.units()[direct.nal].0.header().nuh_layer_id, layer);
        assert!(found.next().is_none());
    }
}

#[test]
fn picture_hash_components_do_not_reinstate_a_filtered_carrier() {
    let mut nals = units(include_bytes!("../../../../tests/vtm-ols.vvc"), 15);
    let mut data = vec![133, 8, 0x75, 0xc0];
    data.extend(SINGLE);
    nals.insert(8, suffix(0, &data));
    let survey: VvcLayerSurvey = nals.iter().map(VvcNalUnit::header).collect();
    let raw = physical(nals).unwrap();
    let upper = VvcLayerId::try_from(3).unwrap();
    assert_eq!(
        raw.picture_hash_components(upper).next().unwrap().check,
        Mismatch
    );
    for ols in [0, 1] {
        let point = VvcOperatingPoint::try_new(ols, 0).unwrap();
        let plan = survey.select(&raw, Some(point), None).unwrap();
        let mut reader = plan.assembler().unwrap();
        for (nal, origin) in plan.extract_au(raw.units().to_vec()).unwrap() {
            assert!(reader.push(nal, origin).unwrap().is_none());
        }
        let au = reader.finish_access_unit().unwrap().unwrap();
        let mut found = au.picture_hash_components();
        if ols == 0 {
            let nested = found.next().unwrap();
            assert_eq!(nested.check, Mismatch);
            assert_eq!(nested.scope, OnlySubpicture([3].as_slice()));
            assert_eq!(*au.units()[nested.nal].1.original(), 8);
        }
        let direct = found.next().unwrap();
        assert_eq!(direct.scope, Picture);
        assert_eq!(direct.check, Matches);
        assert!(found.next().is_none());
    }
}
