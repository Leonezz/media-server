//! ISO/IEC 14496-12 §§8.9, 10.9–10.10. Resolve both visual properties
//! against the original table and row, independently of SAP and stss.
use super::{
    sap::{compact, fragment, table},
    *,
};
use mp4_adapter::inventory::{VisualDescription, VisualGroupDefaults};
use mp4_formats::boxes::{
    CleanApertureBox, PixelAspectRatioBox, SampleGroupDescriptionBox, SampleGroupDescriptionEntry,
    SampleGroupMapping,
};
use std::sync::Arc;

const PASR: FourCC = FourCC::PASR;
const CASG: FourCC = FourCC::CASG;
const RATIO: PixelAspectRatioBox = PixelAspectRatioBox {
    h_spacing: 4,
    v_spacing: 3,
};
const CROP: CleanApertureBox = CleanApertureBox {
    clean_aperture_width_n: 60,
    clean_aperture_width_d: 1,
    clean_aperture_height_n: 58,
    clean_aperture_height_d: 1,
    horiz_off_n: -1,
    horiz_off_d: 2,
    vert_off_n: 1,
    vert_off_d: 1,
};

fn description(kind: FourCC, default: u32) -> SampleGroupDescriptionBox {
    let entry = match kind {
        PASR => SampleGroupDescriptionEntry::try_from(RATIO).unwrap(),
        CASG => SampleGroupDescriptionEntry::try_from(CROP).unwrap(),
        _ => unreachable!(),
    };
    SampleGroupDescriptionBox {
        full_header: FullBoxHeader::new(2, 0),
        grouping_type: kind,
        default_length: Some(entry.payload.len() as u32),
        default_sample_description_index: Some(default),
        entries: vec![entry],
    }
}

fn runs(kind: FourCC, parameter: Option<u32>, values: &[(u32, u32)]) -> SampleGroupMapping {
    let SampleGroupMapping::Runs(mut group) = sap::runs(parameter, values) else {
        unreachable!()
    };
    group.grouping_type = kind;
    SampleGroupMapping::Runs(group)
}

pub(super) fn group(kind: FourCC) -> Arc<mp4_adapter::inventory::SampleVisualGroups> {
    let mut stbl = table(Au02);
    stbl.sgpd = vec![description(kind, 1)];
    VisualGroupDefaults::new(&stbl)
        .samples(&stbl)
        .next_sample()
        .unwrap()
}

#[test]
fn flat_copy_validates_visual_properties_before_committing_samples_and_slots() {
    use mp4_adapter::mux::{Av2FileRemuxEntry, Av2FileValidator};

    let ratio = group(PASR);
    let source = |fixed| {
        Av2FileRemuxEntry::decode_exact(remux::source(Au02, fixed), if fixed { 4 } else { 7 })
            .unwrap()
    };
    let plain = source(false);
    let fixed = source(true);
    let key = |index, mapped: bool| RemuxSample {
        sap_groups: None,
        visual_groups: mapped.then(|| ratio.clone()),
        pts_ns: index * STEP,
        clock: sample_clock(index),
        ..raw(&IVF[46..286], index, true)
    };

    // A generic copy has no checked description dictionary to carry the mapping.
    let mut out = Cursor::new(Vec::new());
    let mut generic = Mp4Muxer::new(&mut out);
    let header = &av2_frames()[0];
    generic.write_frame(header).unwrap();
    assert!(matches!(
        generic.write_sample(header, key(0, true)),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));
    generic.write_sample(header, key(0, false)).unwrap();
    assert_eq!(generic.finish().unwrap().video_frames, 1);

    for mapped_first in [false, true] {
        let mut file = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut file);
        let mut validator = Av2FileValidator::default();
        let mut accept = |entry, sample: RemuxSample, expected| {
            let offset = 400 + sample.clock.dts * 10;
            let check = validator.validate(entry, None, offset, &sample);
            let write = mux.write_av2_file_sample(entry, None, offset, sample);
            assert_eq!(check.is_ok(), expected, "{check:?}");
            assert_eq!(write.is_ok(), expected, "{write:?}");
        };
        accept(&fixed, key(0, true), false);
        accept(&plain, key(0, false), true);
        let mut failed = key(1, true);
        failed.dts_ns = 0;
        accept(&plain, failed, false);
        let (first, second) = if mapped_first {
            (&plain, &fixed)
        } else {
            (&fixed, &plain)
        };
        accept(first, key(1, mapped_first), true);
        accept(second, key(2, !mapped_first), false);
        accept(first, key(2, mapped_first), true);
        validator.finish().unwrap();
        assert_eq!(mux.finish().unwrap().video_frames, 3);
        let movie = init(file.get_ref()).1;
        let written = &movie.tracks[0].mdia.minf.stbl;
        assert_eq!(written.stsd.entries.len(), if mapped_first { 1 } else { 2 });
        if mapped_first {
            assert_eq!(written.sbgp, [runs(PASR, None, &[(1, 0), (2, 1)])]);
            assert_eq!(written.sgpd[0].entries[0].as_pasr().unwrap(), RATIO);
        } else {
            assert!(written.sbgp.is_empty() && written.sgpd.is_empty());
        }
    }
}

#[test]
fn independent_properties_preserve_slots_and_reuse_cycle_values() {
    for entry in [Au02, Av02] {
        let mut stbl = table(entry);
        let mut ratio = description(PASR, 2);
        // Index one has no usable denominator. Its presence cannot shift
        // subsequent indices or invalidate samples selecting a good value.
        ratio.entries.insert(
            0,
            SampleGroupDescriptionEntry {
                payload: Bytes::from_static(b"\0\0\0\x04\0\0\0\0"),
            },
        );
        stbl.sgpd = vec![ratio, description(CASG, 1), sap::descriptions(2)];
        stbl.sbgp = vec![
            compact(b"\0\0\0\0pasr\0\0\0\x01\x23\x21"),
            runs(CASG, None, &[(1, 1), (1, 0)]),
        ];
        let parsed = SampleTableBox::decode_exact(stbl.encode_to_bytes().unwrap()).unwrap();
        let mut groups = VisualGroupDefaults::new(&parsed).samples(&parsed);
        let first = groups.next_sample().unwrap();
        assert_eq!(first.first_kind(), PASR);
        assert_eq!(first.unsupported, None);
        assert_eq!(
            first.pixel_aspect_ratio,
            Some(VisualDescription {
                fragment_local: false,
                index: 2,
                entry: RATIO
            })
        );
        assert_eq!(
            first.clean_aperture,
            Some(VisualDescription {
                fragment_local: false,
                index: 1,
                entry: CROP
            })
        );
        let second = groups.next_sample().unwrap();
        assert_eq!(
            (
                second.unsupported,
                second.pixel_aspect_ratio,
                second.clean_aperture
            ),
            (Some(PASR), None, None)
        );
        assert_eq!(
            groups
                .sample_sap()
                .unwrap()
                .iter()
                .next()
                .unwrap()
                .unwrap()
                .description
                .unwrap()
                .index,
            2
        );
        // The compact cycle restarts, while the short sbgp inherits the default.
        assert!(Arc::ptr_eq(&first, &groups.next_sample().unwrap()));
        assert!(groups.next_sample().is_none());
        assert!(groups.sample_sap().is_none());
    }
}

#[test]
fn dormant_bad_entries_and_dangling_indices_only_affect_referenced_rows() {
    let mut stbl = table(Au02);
    let mut crop = description(CASG, 1);
    crop.entries.push(SampleGroupDescriptionEntry {
        payload: Bytes::from_static(&[0; 32]),
    });
    stbl.sgpd = vec![crop, description(PASR, 1)];
    for bad in [0, 2, 3] {
        stbl.sbgp = vec![runs(CASG, None, &[(1, 1), (1, bad)])];
        let mut groups = VisualGroupDefaults::new(&stbl).samples(&stbl);
        let first = groups.next_sample().unwrap();
        assert_eq!(first.unsupported, None);
        let middle = groups.next_sample().unwrap();
        assert_eq!(middle.pixel_aspect_ratio.unwrap().entry, RATIO);
        assert_eq!(middle.clean_aperture, None);
        assert_eq!(middle.unsupported, (bad != 0).then_some(CASG));
        assert_eq!(middle.first_kind(), if bad == 0 { PASR } else { CASG });
        assert!(Arc::ptr_eq(&first, &groups.next_sample().unwrap()));
    }
}

#[test]
fn fragment_indices_and_default_cancellation_are_scope_local() {
    let mut stbl = table(Av02);
    stbl.sgpd = vec![description(PASR, 1), description(CASG, 1)];
    let defaults = VisualGroupDefaults::new(&stbl);
    let mut traf = fragment();
    let local = PixelAspectRatioBox {
        h_spacing: 16,
        v_spacing: 15,
    };
    let mut ratio = description(PASR, 0x10001);
    ratio.entries[0] = local.try_into().unwrap();
    traf.sgpd = vec![ratio, description(CASG, 0x10000)];
    traf.sbgp = vec![
        compact(b"\0\0\0\x80pasr\0\0\0\x01\x22\x18"),
        runs(CASG, None, &[(1, 0x10000), (1, 0x10001), (1, 1)]),
    ];
    let wire = TrackFragmentBox::decode_exact(traf.encode_to_bytes().unwrap()).unwrap();
    let mut groups = defaults.fragment(&wire);
    let first = groups.next_sample().unwrap();
    assert_eq!(first.unsupported, Some(CASG));
    assert_eq!(first.pixel_aspect_ratio.unwrap().entry, RATIO);
    let second = groups.next_sample().unwrap();
    assert_eq!(
        (second.unsupported, second.pixel_aspect_ratio),
        (None, None)
    );
    assert_eq!(
        second.clean_aperture,
        Some(VisualDescription {
            fragment_local: true,
            index: 1,
            entry: CROP
        })
    );
    let third = groups.next_sample().unwrap();
    assert_eq!(
        third.pixel_aspect_ratio,
        Some(VisualDescription {
            fragment_local: true,
            index: 1,
            entry: local
        })
    );
    assert!(!third.clean_aperture.unwrap().fragment_local);

    traf.sbgp.clear();
    for (value, expected) in [
        (0, None),
        (0x10000, None),
        (1, Some(RATIO)),
        (0x10001, Some(local)),
    ] {
        traf.sgpd[0].default_sample_description_index = Some(value);
        let mut groups = defaults.fragment(&traf);
        let row = groups.next_sample();
        assert_eq!(row.is_some(), expected.is_some());
        assert_eq!(row.map(|v| v.pixel_aspect_ratio.unwrap().entry), expected);
    }
    traf.sgpd.clear();
    let next = defaults.fragment(&traf).next_sample().unwrap();
    assert_eq!(next.pixel_aspect_ratio.unwrap().entry, RATIO);
    assert_eq!(next.clean_aperture.unwrap().entry, CROP);
}

#[test]
fn unsupported_subtypes_only_apply_to_members_and_share_one_namespace() {
    let mut stbl = table(Au02);
    stbl.sgpd = vec![description(PASR, 0)];
    for parameter in [Some(0), Some(1), Some(2), None] {
        stbl.sbgp = vec![
            runs(PASR, parameter, &[(1, 0), (1, 1)]),
            compact(b"\0\0\0\x40pasr\0\0\0\x01\0\0\0\x01\x33\0\x10"),
        ];
        let mut groups = VisualGroupDefaults::new(&stbl).samples(&stbl);
        let invalid = parameter.is_none() || parameter == Some(1);
        assert_eq!(
            groups.next_sample().map(|s| s.first_kind()),
            invalid.then_some(PASR)
        );
        for _ in 1..3 {
            let row = groups.next_sample().unwrap();
            assert_eq!(
                (row.unsupported, row.pixel_aspect_ratio),
                (Some(PASR), None)
            );
        }
    }
    stbl.sbgp = vec![runs(PASR, Some(0), &[(3, 0)])];
    let mut groups = VisualGroupDefaults::new(&stbl).samples(&stbl);
    assert!((0..3).all(|_| groups.next_sample().is_none()));
}

#[test]
fn malformed_scope_and_coverage_do_not_consume_independent_properties() {
    let mut stbl = table(Av02);
    stbl.sgpd = vec![description(PASR, 0), description(CASG, 1)];
    let defaults = VisualGroupDefaults::new(&stbl);
    let mut traf = fragment();
    for fault in 0..5 {
        traf.sgpd = vec![description(PASR, 0x10001)];
        traf.sbgp.clear();
        match fault {
            0 => traf.sgpd[0].full_header.flags = 1,
            1 => traf.sgpd.push(description(PASR, 0)),
            2 => traf.sbgp.push(runs(PASR, None, &[(2, 0)])),
            3 => traf.sbgp.push(runs(PASR, None, &[(4, 1)])),
            _ => traf.sgpd[0].default_sample_description_index = Some(0x10002),
        }
        let mut groups = defaults.fragment(&traf);
        for _ in 0..3 {
            let row = groups.next_sample().unwrap();
            assert_eq!(
                (row.unsupported, row.pixel_aspect_ratio),
                (Some(PASR), None)
            );
            assert_eq!(row.clean_aperture.unwrap().entry, CROP);
        }
    }
    stbl.sbgp = vec![compact(b"\0\0\0\x80pasr\0\0\0\x01\x13\x90")];
    let mut groups = defaults.samples(&stbl);
    assert_eq!(groups.next_sample().unwrap().unsupported, Some(PASR));
}

#[test]
fn track_conflicts_consider_inactive_sample_descriptions_but_require_membership() {
    for kind in [PASR, CASG] {
        let mut stbl = table(Au02);
        stbl.stsd.entries.push(SampleEntry::Avc {
            kind: AvcSampleEntryKind::Avc1,
            visual: VisualSampleEntryHeader::new(64, 64),
            avcc: avcc_bytes(),
            pasp: Some(RATIO),
            btrt: None,
            visual_ext: VisualSampleExtensions {
                clap: Some(CROP),
                ..Default::default()
            },
        });
        stbl.sgpd = vec![description(kind, 0)];
        let defaults = VisualGroupDefaults::new(&stbl);
        assert_eq!(defaults.samples(&stbl).track_conflict(), None);
        stbl.sbgp = vec![runs(kind, None, &[(1, 0), (1, 1)])];
        let mut groups = defaults.samples(&stbl);
        assert_eq!(groups.track_conflict(), Some(kind));
        assert!(groups.next_sample().is_none());
        assert_eq!(groups.next_sample().unwrap().first_kind(), kind);
        assert!(groups.next_sample().is_none());
    }
}

#[test]
fn static_mapping_empty_track_and_opaque_groups_keep_their_own_scope() {
    let mut stbl = table(Av02);
    stbl.stsz.mode = SampleSizeMode::Variable(vec![]);
    let mut ratio = description(PASR, 1);
    ratio.full_header.flags = 2;
    stbl.sgpd = vec![ratio];
    let defaults = VisualGroupDefaults::new(&stbl);
    assert!(defaults.samples(&stbl).next_sample().is_none());
    let mut traf = fragment();
    let mut other = description(CASG, 0);
    other.grouping_type = FourCC::ILCE;
    other.default_length = Some(1);
    other.entries[0].payload = Bytes::from_static(b"\x40");
    traf.sgpd = vec![other];
    traf.sbgp = vec![runs(FourCC::ILCE, None, &[(1, 0), (1, 0x10001), (1, 0)])];
    let mut cursor = defaults.fragment(&traf);
    let first = cursor.next_sample().unwrap();
    assert_eq!(first.pixel_aspect_ratio.unwrap().entry, RATIO);
    let middle = cursor.next_sample().unwrap();
    assert_eq!(middle.unsupported, Some(FourCC::ILCE));
    assert_eq!(middle.pixel_aspect_ratio, first.pixel_aspect_ratio);
    assert!(Arc::ptr_eq(&first, &cursor.next_sample().unwrap()));
    traf.sbgp.push(runs(PASR, None, &[(3, 0)]));
    assert_eq!(
        defaults.fragment(&traf).next_sample().unwrap().unsupported,
        Some(PASR)
    );
    stbl.sgpd[0].full_header.flags = 1;
    traf.sbgp.clear();
    traf.sgpd = vec![description(PASR, 0x10001)];
    assert_eq!(
        VisualGroupDefaults::new(&stbl)
            .fragment(&traf)
            .next_sample()
            .unwrap()
            .unsupported,
        Some(PASR)
    );
}
