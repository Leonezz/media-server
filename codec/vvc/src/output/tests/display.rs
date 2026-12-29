//! H.274 §§8.17.2 and 8.25.2. Signal arrival, picture release and
//! source coordinates are independent across pictures and layers.
use super::*;
use crate::access::{
    VvcAccessUnitSplitter, VvcExtractionSource, VvcLayerSurvey, VvcOperatingPoint,
};
use VvcDisplayState::{Cancelled, Signalled, Unknown};
use codec_h26x::{VvcDisplayTransform, VvcExtendedSar, vui::AspectRatioIdc};
use drap::prefix;

const SARI: &[u8] = include_bytes!("../../../tests/vtm-sari.vvc");
const GROUPED: &[u8] = include_bytes!("../../../tests/vtm-grouped.vvc");
const ROTATE: &[u8] = &[47, 1, 0x68];
const CANCEL: &[u8] = &[47, 1, 0xc0];
const SQUARE: &[u8] = &[204, 2, 0x40, 0x60];
const RESET: &[u8] = &[204, 1, 0xc0];

fn release(aus: &[VvcAccessUnit]) -> Vec<VvcOutputBatch<usize>> {
    let mut order = VvcOutputOrder::default();
    let batches: Vec<_> = aus
        .iter()
        .enumerate()
        .map(|(id, au)| order.observe(au, id).unwrap())
        .collect();
    for batch in &batches {
        for event in &batch.display_orientation {
            let s = event.source;
            assert_eq!(
                aus[s.id].display_orientation_update(),
                Some((s.nal, s.rbsp_offset))
            );
        }
        for event in &batch.sample_aspect_ratio {
            let s = event.source;
            assert_eq!(
                aus[s.id].sample_aspect_ratio_update(),
                Some((s.nal, s.rbsp_offset))
            );
        }
    }
    batches
}

#[test]
fn vtm_sari_and_orientation_have_independent_lifetimes() {
    // EncoderApp 24.0, 128×96 low-delay P, square VUI samples and
    // --SEISampleAspectRatioInfo=1 --SEISARIAspectRatioIdc=255
    // --SEISARISarWidth=4 --SEISARISarHeight=3. The two extra 47 messages
    // are synthetic. DecoderApp reports transform 5, then cancel, with
    // all three decoded picture hashes unchanged.
    let mut units = nals(SARI);
    units.insert(6, prefix(0, CANCEL.to_vec()));
    units.insert(2, prefix(0, ROTATE.to_vec()));
    let aus = assemble(units);
    let batches = release(&aus);
    assert_eq!(batches.len(), 3);
    assert_eq!(
        aus[0]
            .config()
            .sequence()
            .vui
            .as_ref()
            .unwrap()
            .sample_size(),
        Some((1, 1))
    );
    assert_eq!(
        aus[0]
            .config()
            .sequence()
            .vui
            .as_ref()
            .unwrap()
            .vui_aspect_ratio_idc,
        Some(AspectRatioIdc::Square)
    );
    for (id, b) in batches.iter().enumerate() {
        let [event] = b.sample_aspect_ratio.as_slice() else {
            panic!()
        };
        assert_eq!(event.id, id);
        assert_eq!(
            event.source,
            VvcSeiSource {
                id: 0,
                nal: 3,
                rbsp_offset: 2
            }
        );
        let Signalled(info) = event.state else {
            panic!()
        };
        assert_eq!(info.sample_size(), Some((4, 3)));
        assert_eq!(
            info.extended,
            Some(VvcExtendedSar {
                sari_sar_width: 4,
                sari_sar_height: 3
            })
        );
    }
    let Signalled(do_info) = batches[0].display_orientation[0].state else {
        panic!()
    };
    assert_eq!(
        do_info.display_orientation_transform_type,
        VvcDisplayTransform::Rotate90
    );
    assert_eq!(batches[1].display_orientation[0].state, Cancelled);
    assert!(batches[2].display_orientation.is_empty());
}

#[test]
fn delayed_and_omitted_updates_replace_state_in_output_order() {
    // The later decoded POC 0 supplies both declarations to the already
    // queued POC 1. An identical direct copy must not replace the first source.
    let mut delayed = [42, 1, 0x59].repeat(4096);
    delayed.extend([133, 4, 0x30]);
    delayed.extend(ROTATE);
    delayed.extend([133, 5, 0x30]);
    delayed.extend(SQUARE);
    delayed.extend(ROTATE);
    delayed.extend(SQUARE);
    let once = [47, 1, 0x20]; // 90° then mirror, current picture only
    let reserved = [204, 2, 0x44, 0x60]; // reserved 17, persists as unspecified
    let updates: &[&[u8]] = &[
        RESET,
        &once,
        &[],
        &delayed,
        &[47, 0, 204, 0],
        ROTATE,
        &reserved,
        CANCEL,
    ];
    let aus = stream_with_updates(VVENC_B, updates, true);
    let batches = release(&aus);
    let orientation: Vec<_> = batches
        .iter()
        .flat_map(|b| &b.display_orientation)
        .collect();
    let aspect: Vec<_> = batches
        .iter()
        .flat_map(|b| &b.sample_aspect_ratio)
        .collect();
    assert!(orientation.iter().map(|e| (e.id, e.source.id)).eq([
        (3, 3),
        (2, 3),
        (4, 3),
        (1, 1),
        (5, 5),
        (7, 7)
    ]));
    assert!(aspect.iter().map(|e| (e.id, e.source.id)).eq([
        (3, 3),
        (2, 3),
        (4, 3),
        (1, 3),
        (6, 6),
        (5, 6),
        (7, 6),
        (0, 0)
    ]));
    assert_eq!(orientation[0].source.rbsp_offset, 4096 * 3 + 5);
    assert_eq!(aspect[0].source.rbsp_offset, 4096 * 3 + 11);
    let Signalled(local) = orientation[3].state else {
        panic!()
    };
    assert_eq!(
        local.display_orientation_transform_type,
        VvcDisplayTransform::Rotate90ThenMirror
    );
    assert!(!local.display_orientation_persistence_flag);
    assert_eq!(orientation[5].state, Cancelled);
    let Signalled(unspecified) = aspect[6].state else {
        panic!()
    };
    assert_eq!(
        unspecified.sari_aspect_ratio_idc,
        AspectRatioIdc::Reserved(17)
    );
    assert_eq!(unspecified.sample_size(), None);
    assert_eq!(aspect[7].state, Cancelled);
    // Bare EOF leaves POC 7 and its cancellation pending.
    let eof = release(&stream_with_updates(VVENC_B, updates, false));
    assert!(
        eof.iter()
            .flat_map(|b| &b.sample_aspect_ratio)
            .eq(aspect[..7].iter().copied())
    );
}

#[test]
fn partial_nested_scope_keeps_a_source_without_claiming_the_whole_picture() {
    for whole in [false, true] {
        let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
        // ID 3 of two subpictures. D.6.2 associates both children with that ID.
        let mut body = vec![133, 9, 0x5a, 0xd0];
        body.extend(ROTATE);
        body.extend(SQUARE);
        if whole {
            body.extend(ROTATE);
            body.extend(SQUARE);
        }
        units.insert(2, prefix(0, body));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let mut splitter = VvcAccessUnitSplitter::default();
        let raw = units
            .iter()
            .enumerate()
            .find_map(|(i, n)| splitter.push(n.clone(), i).unwrap())
            .unwrap();
        let offset = if whole { 13 } else { 6 };
        assert_eq!(
            raw.display_orientation_update(VvcLayerId::BASE),
            Some((2, offset))
        );
        assert_eq!(
            raw.sample_aspect_ratio_update(VvcLayerId::BASE),
            Some((2, offset + 3))
        );
        let batches = release(&assemble(units));
        let mut count = 0;
        for b in batches {
            for (d, r) in b.display_orientation.iter().zip(&b.sample_aspect_ratio) {
                assert_eq!(d.id, r.id);
                assert_eq!(d.source.id, 0);
                assert_eq!(d.source.rbsp_offset, offset);
                assert_eq!(r.source.rbsp_offset, offset + 3);
                assert_eq!(d.state == Unknown, !whole);
                assert_eq!(r.state == Unknown, !whole);
                count += 1;
            }
        }
        assert_eq!(count, 2);
    }
}

fn nested_updates() -> VvcNalUnit {
    let mut body = vec![133, 4, 0x30];
    body.extend(ROTATE);
    body.extend([133, 5, 0x30]);
    body.extend(SQUARE);
    prefix(0, body)
}

#[test]
fn ols_promotion_preserves_both_physical_payloads_and_their_separate_offsets() {
    let mut units = nals(GROUPED);
    units.truncate(13);
    units.insert(6, nested_updates());
    units.push(nal(VvcNaluType::EobNut, &[]));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut splitter = VvcAccessUnitSplitter::default();
    let mut groups = Vec::new();
    for (i, n) in units.into_iter().enumerate() {
        groups.extend(splitter.push(n, i).unwrap());
    }
    groups.extend(splitter.finish().unwrap());
    let [raw] = groups.as_slice() else { panic!() };
    let base = VvcLayerId::BASE;
    assert_eq!(raw.display_orientation_update(base), Some((6, 5)));
    assert_eq!(raw.sample_aspect_ratio_update(base), Some((6, 11)));
    let plan = survey
        .select(raw, Some(VvcOperatingPoint::try_new(0, 0).unwrap()), None)
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (n, t) in plan.extract_au(raw.units().to_vec()).unwrap() {
        assert!(reader.push(n, t).unwrap().is_none());
    }
    let au = reader.finish().unwrap().unwrap();
    let (n, offset) = au.display_orientation_update().unwrap();
    assert_eq!(offset, 2);
    assert_eq!(au.sample_aspect_ratio_update(), Some((n, 5)));
    let VvcExtractionSource::Promoted(6, origins) = &au.units()[n].1 else {
        panic!()
    };
    assert_eq!(origins.original_byte(offset), Some(5));
    assert_eq!(origins.original_byte(5), Some(11));
    let batch = VvcOutputOrder::default().observe(&au, 0).unwrap();
    assert_eq!(batch.display_orientation[0].source.rbsp_offset, 2);
    assert_eq!(batch.sample_aspect_ratio[0].source.rbsp_offset, 5);
}

#[test]
fn a_nested_carrier_serves_both_targets_but_only_their_own_outputs_change_history() {
    for hidden in [false, true] {
        let mut units = nals(if hidden {
            include_bytes!("../../../tests/vtm-ilrp.vvc")
        } else {
            GROUPED
        });
        units.insert(16, prefix(1, RESET.to_vec()));
        units.insert(14, prefix(0, CANCEL.to_vec()));
        units.insert(6, nested_updates());
        units.insert(6, nal(VvcNaluType::RsvVcl4, &[0x80]));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let mut splitter = VvcAccessUnitSplitter::default();
        let raw = units
            .iter()
            .enumerate()
            .find_map(|(i, n)| splitter.push(n.clone(), i).unwrap())
            .unwrap();
        let aus = layered::projected(units);
        for pu in aus[0].pictures() {
            let layer = pu.layer_id();
            assert_eq!(raw.display_orientation_update(layer), Some((7, 5)));
            assert_eq!(raw.sample_aspect_ratio_update(layer), Some((7, 11)));
            assert_eq!(
                pu.display_orientation_update(),
                aus[0].display_orientation_update(layer)
            );
            assert_eq!(
                pu.sample_aspect_ratio_update(),
                aus[0].sample_aspect_ratio_update(layer)
            );
            let (n, offset) = pu.display_orientation_update().unwrap();
            assert_eq!(pu.sample_aspect_ratio_update(), Some((n, 11)));
            assert_eq!(offset, 5);
            assert_eq!(aus[0].units()[n].0, raw.units()[7].0);
            if layer != VvcLayerId::BASE {
                assert!(n < pu.unit_range().start);
            }
        }
        let mut order = VvcLayeredOutputOrder::default();
        let mut orientation = Vec::new();
        let mut aspect = Vec::new();
        for (i, au) in aus.iter().enumerate() {
            for b in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
                orientation.extend(b.batch.display_orientation);
                aspect.extend(b.batch.sample_aspect_ratio);
            }
        }
        let pairs = |id: usize| !hidden || id % 2 == 1;
        assert!(
            orientation.iter().map(|e| (e.id, e.source.id)).eq([
                (0, 0),
                (1, 1),
                (2, 2),
                (3, 1),
                (5, 1)
            ]
            .into_iter()
            .filter(|&(id, _)| pairs(id)))
        );
        assert!(
            aspect
                .iter()
                .map(|e| (e.id, e.source.id))
                .eq([(0, 0), (1, 1), (2, 0), (3, 3), (4, 0)]
                    .into_iter()
                    .filter(|&(id, _)| pairs(id)))
        );
        assert_eq!(aspect.iter().find(|e| e.id == 3).unwrap().state, Cancelled);
    }
}

#[test]
fn a_temporal_cut_removes_the_cancel_without_changing_kept_picture_order() {
    use crate::access::VvcIndependentSubBitstream;
    let on = [ROTATE, SQUARE].concat();
    let off = [CANCEL, RESET].concat();
    let inputs = stream_with_updates(VVENC_B, &[&[], &on, &[], &[], &[], &[], &off], false);
    assert!(inputs[6].temporal_id() > 3);
    let plan = VvcIndependentSubBitstream::for_config(
        inputs[0].config(),
        VvcOperatingPoint::try_new(0, 3).unwrap(),
        inputs
            .iter()
            .flat_map(|au| au.units().iter().map(|(n, _)| n.header())),
    )
    .unwrap();
    let mut reader = plan.assembler().unwrap();
    let mut selected = Vec::new();
    for au in inputs {
        for (n, tag) in plan
            .extract_au(au.into_nals().into_iter().zip(0..).collect())
            .unwrap()
        {
            selected.extend(reader.push(n, tag).unwrap());
        }
    }
    selected.extend(
        reader
            .push(
                nal(VvcNaluType::EobNut, &[]),
                VvcExtractionSource::Original(0),
            )
            .unwrap(),
    );
    selected.extend(reader.finish().unwrap());
    assert!(selected.iter().map(|au| au.temporal_id()).eq([0, 3, 3]));
    let mut order = VvcOutputOrder::default();
    let mut released = Vec::new();
    for (i, au) in selected.iter().enumerate() {
        let batch = order.observe(au, i).unwrap();
        for event in batch.display_orientation {
            assert_eq!(event.source.id, 1);
            assert!(matches!(event.state, Signalled(_)));
            released.push(event.id);
        }
        assert!(batch.sample_aspect_ratio.iter().all(|e| e.source.id == 1));
    }
    assert_eq!(released, [1, 0, 2]);
}

#[test]
fn a_fresh_clvs_with_a_new_sps_releases_or_discards_old_declarations() {
    for discard in [false, true] {
        let mut units = reordered();
        // The last coded picture, POC 1, is output before POC 2 (id 1).
        units.insert(units.len() - 1, prefix(0, [ROTATE, SQUARE].concat()));
        units.push(nal(VvcNaluType::EosNut, &[]));
        let mut next = nals(&VTM[..306]);
        if discard {
            next[5] = edit(&next[5], |idr| idr[2] |= 0x08);
        }
        units.extend(next);
        let batches = release(&assemble(units));
        assert_eq!(batches.len(), 4);
        let boundary = &batches[3];
        assert_eq!(boundary.output, VvcPictureOutput::Immediate);
        assert_eq!(boundary.display_orientation.len(), usize::from(!discard));
        assert_eq!(boundary.sample_aspect_ratio.len(), usize::from(!discard));
        if discard {
            assert_eq!(boundary.discarded, [1]);
        } else {
            assert_eq!(boundary.before, [1]);
            let d = boundary.display_orientation[0];
            let r = boundary.sample_aspect_ratio[0];
            assert_eq!((d.id, d.source.id, r.id, r.source.id), (1, 2, 1, 2));
        }
    }
}

#[test]
fn only_an_immediate_gdr_requires_atc_and_ave_on_the_initial_picture() {
    // H.266 D.12.1 applies the H.274 IRAP definition without
    // reclassifying the GDR for random access. MDCV requires the first
    // picture even with delayed recovery. CLLI has no placement rule.
    for count in 0..=2 {
        for (message, ok) in [
            (vec![147, 1, 16], count != 0),
            (
                vec![148, 8, 0, 1, 0x86, 0xa0, 0x3d, 0x13, 0x40, 0x42],
                count != 0,
            ),
            ([&[137, 24][..], &[0; 24]].concat(), false),
            (vec![144, 4, 3, 0xe8, 1, 0x90], true),
        ] {
            let mut units = nals(&refresh_fixture::intra_gdr(count));
            units.truncate(10);
            units.insert(8, prefix(0, message));
            let mut single = VvcAccessUnitAssembler::default();
            let mut physical = VvcAccessUnitSplitter::default();
            for (i, unit) in units.into_iter().enumerate() {
                single.push(unit.clone(), i).unwrap();
                physical.push(unit, i).unwrap();
            }
            assert_eq!(single.finish().is_ok(), ok);
            assert_eq!(physical.finish().is_ok(), ok);
        }
    }
}
