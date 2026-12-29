//! H.274 §8.6.2. A signalled frame index belongs to its original
//! picture, whereas temporal constituents alternate in output order.
use super::{drap::prefix, *};
use crate::access::{
    VvcAccessUnitSplitter, VvcExtractionSource, VvcLayerSurvey, VvcOperatingPoint,
};
use VvcDisplayState::{Cancelled, Signalled, Unknown};
use codec_h26x::VvcConstituentFrame::{Frame0, Frame1};

const TIMING: &[u8] = include_bytes!("../../../tests/vtm-shutter-timing.vvc");
const GROUPED: &[u8] = include_bytes!("../../../tests/vtm-grouped.vvc");
const FIRST: &[u8] = &[45, 4, 0x82, 0x81, 0x10, 2];
const SECOND: &[u8] = &[45, 4, 0x82, 0x81, 0, 2];
const SPATIAL: &[u8] = &[45, 6, 0x81, 0x81, 0, 0, 0, 2];
const CANCEL: &[u8] = &[45, 1, 0x54]; // application ID 1 supersedes ID 0

fn release(aus: &[VvcAccessUnit]) -> Vec<VvcFramePackingOutput<usize>> {
    let mut order = VvcOutputOrder::default();
    let mut events = Vec::new();
    for (id, au) in aus.iter().enumerate() {
        for event in order.observe(au, id).unwrap().frame_packing {
            let source = event.source;
            assert_eq!(
                aus[source.id].frame_packing_update(),
                Some((source.nal, source.rbsp_offset))
            );
            events.push(event);
        }
    }
    events
}

#[test]
fn vtm_temporal_frames_keep_the_signalled_phase_and_pair_in_release_order() {
    use sha2::{Digest, Sha256};
    // VTM 24.0 --VuiParametersPresent=1 --SEIFramePacking=1
    // --SEIFramePackingType=5 --SEIFramePackingInterpretation=1.
    // Only the SPS tail and the first SEI differ from the timing fixture.
    let bytes = [
        &TIMING[..258],
        &[0x18, 0, 0x40],
        &TIMING[259..281],
        &[0, 0xb9, 45, 4, 0x82, 0x81, 0, 2, 0x80],
        &TIMING[315..],
    ]
    .concat();
    assert_eq!(
        format!("{:x}", Sha256::digest(&bytes)),
        "3e856b37f4ac673d5baf4e9d699a34950de096e87f75847ba45ae057c721611f"
    );
    let mut units = nals(&bytes);
    units.push(nal(VvcNaluType::EobNut, &[]));
    let aus = assemble(units);
    let events = release(&aus);
    assert!(
        events
            .iter()
            .map(|p| (p.id, p.constituent, p.paired_with_previous))
            .eq([
                (0, Some(Frame1), None), // an initial frame 1 has no observed mate
                (2, Some(Frame0), None),
                (1, Some(Frame1), Some(2)),
            ])
    );
    for event in events {
        let Signalled(raw) = event.state else {
            panic!()
        };
        assert_eq!(raw.arrangement.unwrap().temporal_frame(), Some(Frame1));
        assert_eq!(
            event.source,
            VvcSeiSource {
                id: 0,
                nal: 2,
                rbsp_offset: 2
            }
        );
    }
    assert_eq!(aus[1].frame_packing_update(), None);
    // Source timing still applies separately to each temporal constituent.
    let mut order = VvcOutputOrder::default();
    for (i, au) in aus.iter().enumerate() {
        let b = order.observe(au, i).unwrap();
        assert!(
            b.frame_packing
                .iter()
                .map(|p| p.id)
                .eq(b.source_picture_timing.iter().map(|p| p.id))
        );
    }
}

#[test]
fn replacement_cancellation_and_ignored_codes_are_distinct() {
    let once = &[45, 4, 0x82, 0x81, 0, 0][..];
    for update in [
        CANCEL,
        once,
        SPATIAL,
        &[45, 3, 0, 0x80, 0xf0],
        &[45, 4, 0x82, 0x83, 0, 2],
        &[45, 0],
    ] {
        let events = release(&stream_with_updates(TIMING, &[FIRST, &[], update], true));
        assert_eq!(events[1].id, 2);
        if update == CANCEL {
            assert_eq!(events.len(), 2);
            assert_eq!(events[1].state, Cancelled);
            assert_eq!(events[1].source.id, 2);
            assert_eq!(events[1].paired_with_previous, None);
        } else if update == once {
            assert_eq!(events.len(), 2);
            assert_eq!(events[1].source.id, 2);
            assert_eq!(events[1].paired_with_previous, Some(0));
        } else if update == SPATIAL {
            assert!(events[1..].iter().all(|p| p.source.id == 2
                && p.constituent.is_none()
                && p.paired_with_previous.is_none()));
        } else {
            assert!(events.iter().all(|p| p.source.id == 0));
            assert_eq!(events[1].paired_with_previous, Some(0));
            assert_eq!(events[2].constituent, Some(Frame0));
        }
    }
}

#[test]
fn the_adjacent_picture_needs_compatible_temporal_evidence() {
    // Explicitly repeated frame 0, a changed interpretation or ID and
    // a frame 1 after a picture with no valid packing cannot make a pair.
    for second in [
        FIRST,
        &[45, 4, 0x82, 0x82, 0, 2],
        &[45, 5, 0x40, 0xa0, 0x40, 0, 0xa0],
    ] {
        let events = release(&stream_with_updates(TIMING, &[FIRST, &[], second], true));
        assert_eq!(events[1].source.id, 2);
        assert_eq!(events[1].paired_with_previous, None);
        assert_eq!(
            events[2].paired_with_previous,
            (second == FIRST).then_some(2)
        );
    }
    let once = &[45, 4, 0x82, 0x81, 0x10, 0][..];
    let events = release(&stream_with_updates(TIMING, &[once, SECOND], true));
    assert!(events.iter().map(|e| e.id).eq([0, 1]));
    assert_eq!(events[1].paired_with_previous, None);
}

#[test]
fn temporal_extraction_only_advances_for_selected_and_released_frames() {
    let input = stream_with_updates(TIMING, &[FIRST, &[], CANCEL], false);
    let aus = temporal_cut(input, 4);
    assert!(aus.iter().map(VvcAccessUnit::temporal_id).eq([0, 4]));
    let events = release(&aus);
    assert!(
        events
            .iter()
            .map(|e| (e.id, e.constituent, e.paired_with_previous))
            .eq([(0, Some(Frame0), None), (1, Some(Frame1), Some(0))])
    );
}

#[test]
fn a_pair_of_fields_is_not_a_pair_of_temporal_views() {
    // ffi_bottom_field_flag and ffi_paired_with_next_field_flag
    // designate the two halves of a frame.
    let mut units: Vec<_> = fields::fields(&[fields::TOP_FIRST, 0xe9], true)
        .into_iter()
        .flat_map(VvcAccessUnit::into_nals)
        .collect();
    units.insert(5, prefix(0, FIRST.to_vec()));
    let events = release(&assemble(units));
    assert_eq!(events.len(), 2);
    for e in events {
        assert!(matches!(e.state, Signalled(_)));
        assert_eq!((e.constituent, e.paired_with_previous), (None, None));
    }
}

#[test]
fn partial_and_omitted_declarations_keep_only_their_actual_application() {
    for whole in [false, true] {
        let mut units = nals(include_bytes!("../../../tests/vtm-subpic-id31.vvc"));
        let mut raw = [42, 1, 0x55].repeat(4096);
        raw.extend([133, 8, 0x5a, 0xe0]);
        raw.extend(FIRST);
        if whole {
            raw.extend(FIRST);
        }
        units.insert(2, prefix(0, raw));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let aus = assemble(units);
        let offset = 4096 * 3 + if whole { 12 } else { 6 };
        assert_eq!(aus[0].frame_packing_update(), Some((2, offset)));
        let events = release(&aus);
        assert_eq!(events.len(), 2);
        for e in &events {
            assert_eq!(e.source.rbsp_offset, offset);
            assert_eq!(e.state == Unknown, !whole);
            assert_eq!(e.constituent.is_some(), whole);
        }
        assert_eq!(events[1].paired_with_previous, whole.then_some(0));
    }
}

#[test]
fn nested_packing_keeps_its_physical_and_projected_offsets() {
    let mut units = nals(GROUPED);
    units.truncate(13);
    units.insert(6, prefix(0, [&[133, 7, 0x30][..], FIRST].concat()));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut split = VvcAccessUnitSplitter::default();
    for (i, n) in units.into_iter().enumerate() {
        assert!(split.push(n, i).unwrap().is_none());
    }
    let input = split.finish().unwrap().unwrap();
    assert_eq!(input.frame_packing_update(VvcLayerId::BASE), Some((6, 5)));
    let plan = survey
        .select(
            &input,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (n, t) in plan.extract_au(input.units().to_vec()).unwrap() {
        assert!(reader.push(n, t).unwrap().is_none());
    }
    let au = reader.finish().unwrap().unwrap();
    let (n, offset) = au.frame_packing_update().unwrap();
    assert_eq!(offset, 2);
    let VvcExtractionSource::Promoted(6, origins) = &au.units()[n].1 else {
        panic!()
    };
    assert_eq!(origins.original_byte(offset), Some(5));
}

#[test]
fn layers_have_separate_phase_and_hidden_pictures_do_not_emit_pairs() {
    for hidden in [false, true] {
        let mut units = nals(if hidden {
            include_bytes!("../../../tests/vtm-ilrp.vvc")
        } else {
            GROUPED
        });
        units.insert(16, prefix(1, CANCEL.to_vec()));
        units.insert(6, prefix(0, [&[133, 7, 0x30][..], FIRST].concat()));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let aus = layered::projected(units);
        for pu in aus[0].pictures() {
            assert_eq!(
                pu.frame_packing_update(),
                aus[0].frame_packing_update(pu.layer_id())
            );
            assert_eq!(pu.frame_packing_update().unwrap().1, 5);
        }
        let mut order = VvcLayeredOutputOrder::default();
        let mut events = Vec::new();
        for (i, au) in aus.iter().enumerate() {
            for b in order.observe_au(au, &[i * 2, i * 2 + 1]).unwrap() {
                events.extend(b.batch.frame_packing);
            }
        }
        assert!(
            events
                .iter()
                .map(|e| (e.id, e.source.id, e.paired_with_previous))
                .eq([
                    (0, 0, None),
                    (1, 1, None),
                    (2, 0, Some(0)),
                    (3, 3, None),
                    (4, 0, None)
                ]
                .into_iter()
                .filter(|&(id, ..)| !hidden || id % 2 == 1))
        );
        assert_eq!(events.iter().find(|e| e.id == 3).unwrap().state, Cancelled);
    }
}

#[test]
fn a_new_clvs_does_not_pair_with_retired_or_discarded_output() {
    for discard in [false, true] {
        let mut units = reordered();
        let update = if discard { FIRST } else { SECOND };
        units.insert(units.len() - 1, prefix(0, update.to_vec()));
        units.push(nal(VvcNaluType::EosNut, &[]));
        let mut next = nals(&VTM[..306]);
        if discard {
            next[5] = edit(&next[5], |idr| idr[2] |= 8);
        }
        next.insert(5, prefix(0, SECOND.to_vec()));
        units.extend(next);
        units.push(nal(VvcNaluType::EobNut, &[]));
        let events = release(&assemble(units));
        let last = events.last().unwrap();
        assert_eq!(
            (
                last.id,
                last.source.id,
                last.constituent,
                last.paired_with_previous
            ),
            (3, 3, Some(Frame1), None)
        );
        assert_eq!(events.len(), if discard { 2 } else { 3 });
        // In both cases, the last old output is a matching frame 0.
        assert_eq!(events[events.len() - 2].constituent, Some(Frame0));
    }
}
