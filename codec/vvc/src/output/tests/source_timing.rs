//! H.274 V4 §8.32.2 and H.266 D.12.15. Source timing follows picture
//! release and the target's TemporalId, never the arrival of an SEI.
use super::*;
use crate::access::{
    VvcAccessUnitSplitter, VvcExtractionSource, VvcLayerSurvey, VvcOperatingPoint,
};
use VvcDisplayState::{Cancelled, Signalled, Unknown};
use codec_h26x::VvcSourcePictureTiming;
use drap::prefix;

const TIMING: &[u8] = include_bytes!("../../../tests/vtm-shutter-timing.vvc");
const GROUPED: &[u8] = include_bytes!("../../../tests/vtm-grouped.vvc");
const SUBPICS: &[u8] = include_bytes!("../../../tests/vtm-subpic-id31.vvc");
const EQUAL: &[u8] = &[216, 1, 0x70];
const ONCE: &[u8] = &[216, 1, 0x30];
const CANCEL: &[u8] = &[216, 1, 0xc0];

fn release(aus: &[VvcAccessUnit]) -> Vec<VvcDisplayOutput<usize, VvcSourcePictureTiming>> {
    let mut order = VvcOutputOrder::default();
    let mut results = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        for e in order.observe(au, i).unwrap().source_picture_timing {
            assert_eq!(
                aus[e.source.id].source_picture_timing_update(),
                Some((e.source.nal, e.source.rbsp_offset))
            );
            results.push(e);
        }
    }
    results
}

#[test]
fn vtm_source_intervals_keep_exact_negative_ticks_and_the_original_message() {
    // EncoderApp 24.0 --SEISourcePictureTimingInfo=1 --SEISPTISourceType=17
    // --SEISPTISourceTimingEqualsOutputTimingFlag=0 --SEISPTITimeScale=24000
    // --SEISPTINumUnitsInElementalInterval=1001 --SEISPTIDirectionFlag=1.
    let aus = stream_with_updates(TIMING, &[], true);
    assert!(aus.iter().map(VvcAccessUnit::temporal_id).eq([0, 4, 5]));
    let events = release(&aus);
    assert!(events.iter().map(|e| e.id).eq([0, 2, 1]));
    for (e, ticks) in events.into_iter().zip([-32_032, -1_001, -2_002]) {
        assert_eq!(
            e.source,
            VvcSeiSource {
                id: 0,
                nal: 3,
                rbsp_offset: 2
            }
        );
        let Signalled(info) = e.state else { panic!() };
        let intervals = info.intervals.unwrap();
        assert!(intervals.spti_direction_flag);
        assert_eq!(intervals.spti_time_scale, 24_000);
        assert_eq!(intervals.signed_ticks(aus[e.id].temporal_id()), Some(ticks));
    }
    // A T5 cancellation in the third decoded AU precedes T4 in output
    // order. A current-only timing claim also replaces the older one.
    for update in [CANCEL, ONCE] {
        let events = release(&stream_with_updates(TIMING, &[&[], &[], update], true));
        assert!(
            events
                .iter()
                .map(|e| (e.id, e.source.id))
                .eq([(0, 0), (2, 2)])
        );
        assert_eq!(
            events[1].state,
            if update == CANCEL {
                Cancelled
            } else {
                Signalled(VvcSourcePictureTiming {
                    spti_persistence_flag: false,
                    intervals: None,
                })
            }
        );
    }
}

#[test]
fn an_extracted_higher_tid_cancellation_cannot_reach_the_kept_picture() {
    use crate::access::VvcIndependentSubBitstream;
    let input = stream_with_updates(TIMING, &[&[], &[], CANCEL], false);
    let plan = VvcIndependentSubBitstream::for_config(
        input[0].config(),
        VvcOperatingPoint::try_new(0, 4).unwrap(),
        input
            .iter()
            .flat_map(|au| au.units().iter().map(|(n, _)| n.header())),
    )
    .unwrap();
    let mut reader = plan.assembler().unwrap();
    let mut kept = Vec::new();
    for au in input {
        for (unit, source) in plan
            .extract_au(au.into_nals().into_iter().zip(0..).collect())
            .unwrap()
        {
            kept.extend(reader.push(unit, source).unwrap());
        }
    }
    kept.extend(
        reader
            .push(
                nal(VvcNaluType::EobNut, &[]),
                VvcExtractionSource::Original(0),
            )
            .unwrap(),
    );
    kept.extend(reader.finish().unwrap());
    assert!(kept.iter().map(|au| au.temporal_id()).eq([0, 4]));
    let aus: Vec<_> = kept
        .into_iter()
        .map(VvcAccessUnit::without_sources)
        .collect();
    let events = release(&aus);
    assert!(
        events
            .iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (1, 0)])
    );
    let Signalled(timing) = events[1].state else {
        panic!()
    };
    assert_eq!(timing.intervals.unwrap().signed_ticks(4), Some(-2002));
}

#[test]
fn a_duplicate_is_excluded_only_for_its_own_release() {
    const DUPLICATE: &[u8] = &[168, 2, 0, 0x2c];
    for replacement in [&[][..], EQUAL, CANCEL] {
        let update = [DUPLICATE, replacement].concat();
        let events = release(&stream_with_updates(TIMING, &[&[], &[], &update], true));
        assert_eq!(events[1].id, 2);
        if replacement == CANCEL {
            assert_eq!(events[1].state, Cancelled);
            assert_eq!(events.len(), 2);
        } else {
            let source = if replacement.is_empty() { 0 } else { 2 };
            assert_eq!(events[1].state, Unknown);
            assert_eq!(events[1].source.id, source);
            assert_eq!(events[2].source, events[1].source);
            let Signalled(next) = events[2].state else {
                panic!()
            };
            assert_eq!(next.intervals.is_none(), source == 2);
        }
    }
    let empty = stream_with_updates(VTM, &[&[], DUPLICATE], true);
    assert!(release(&empty).is_empty());
}

#[test]
fn a_repeated_omitted_update_can_be_inherited_by_an_earlier_decoded_picture() {
    let mut delayed = [42, 1, 0x55].repeat(4096);
    delayed.extend([133, 4, 0x30]);
    delayed.extend(EQUAL);
    delayed.extend(EQUAL);
    let aus = stream_with_updates(TIMING, &[&[], &[216, 0], &delayed], true);
    let events = release(&aus);
    assert!(
        events
            .iter()
            .map(|e| (e.id, e.source.id))
            .eq([(0, 0), (2, 2), (1, 2)])
    );
    assert_eq!(events[2].source.rbsp_offset, 4096 * 3 + 5);
    assert_eq!(aus[1].source_picture_timing_update(), None);
    assert!(matches!(events[2].state,Signalled(t) if t.intervals.is_none()));
}

#[test]
fn physical_and_promoted_offsets_are_distinct_and_preserved() {
    let mut units = nals(GROUPED);
    units.truncate(13);
    units.insert(6, prefix(0, vec![133, 4, 0x30, 216, 1, 0x70]));
    units.push(nal(VvcNaluType::EobNut, &[]));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let mut split = VvcAccessUnitSplitter::default();
    let raw = units
        .into_iter()
        .enumerate()
        .find_map(|(i, n)| split.push(n, i).unwrap())
        .or_else(|| split.finish().unwrap())
        .unwrap();
    assert_eq!(
        raw.source_picture_timing_update(VvcLayerId::BASE),
        Some((6, 5))
    );
    let plan = survey
        .select(&raw, Some(VvcOperatingPoint::try_new(0, 0).unwrap()), None)
        .unwrap();
    let mut reader = plan.assembler().unwrap();
    for (n, t) in plan.extract_au(raw.units().to_vec()).unwrap() {
        assert!(reader.push(n, t).unwrap().is_none());
    }
    let au = reader.finish().unwrap().unwrap();
    let (n, offset) = au.source_picture_timing_update().unwrap();
    assert_eq!(offset, 2);
    let VvcExtractionSource::Promoted(6, origins) = &au.units()[n].1 else {
        panic!()
    };
    assert_eq!(origins.original_byte(offset), Some(5));
    let batch = VvcOutputOrder::default().observe(&au, 0).unwrap();
    assert_eq!(batch.source_picture_timing[0].source.rbsp_offset, 2);
}

#[test]
fn partial_timing_and_partial_frame_field_evidence_do_not_imply_whole_applicability() {
    for ffi in [false, true] {
        for whole in [false, true] {
            let mut body = if ffi {
                vec![133, 6, 0x5a, 0xe0, 168, 2, 0, 0x24]
            } else {
                vec![133, 5, 0x5a, 0xe0, 216, 1, 0x70]
            };
            if ffi && whole {
                body.extend([168, 2, 0, 0x24]);
            }
            let offset = if whole || ffi {
                let offset = body.len() as u32 + 2;
                body.extend(EQUAL);
                offset
            } else {
                6
            };
            let mut units = nals(SUBPICS);
            units.insert(2, prefix(0, body));
            units.push(nal(VvcNaluType::EobNut, &[]));
            let aus = assemble(units);
            assert_eq!(aus[0].source_picture_timing_update(), Some((2, offset)));
            let events = release(&aus);
            assert!(events.len() > 1);
            assert_eq!(events[0].state == Unknown, !whole);
            assert_eq!(events[1].state == Unknown, !whole && !ffi);
        }
    }
}

#[test]
fn target_layers_do_not_share_lifetimes_or_publish_hidden_sources() {
    for hidden in [false, true] {
        let mut units = nals(if hidden {
            include_bytes!("../../../tests/vtm-ilrp.vvc")
        } else {
            GROUPED
        });
        units.insert(16, prefix(1, CANCEL.to_vec()));
        units.insert(6, prefix(0, vec![133, 4, 0x30, 216, 1, 0x70]));
        units.push(nal(VvcNaluType::EobNut, &[]));
        let aus = layered::projected(units);
        for pu in aus[0].pictures() {
            assert_eq!(
                pu.source_picture_timing_update(),
                aus[0].source_picture_timing_update(pu.layer_id())
            );
            assert_eq!(pu.source_picture_timing_update().unwrap().1, 5);
        }
        let mut order = VvcLayeredOutputOrder::default();
        let mut events = Vec::new();
        for (i, au) in aus.iter().enumerate() {
            for b in order.observe_au(au, &[2 * i, 2 * i + 1]).unwrap() {
                events.extend(b.batch.source_picture_timing);
            }
        }
        assert!(
            events
                .iter()
                .map(|e| (e.id, e.source.id))
                .eq([(0, 0), (1, 1), (2, 0), (3, 3), (4, 0)]
                    .into_iter()
                    .filter(|&(id, _)| !hidden || id % 2 == 1))
        );
        assert_eq!(events.iter().find(|e| e.id == 3).unwrap().state, Cancelled);
    }
}

#[test]
fn discarded_or_released_history_never_crosses_into_the_next_clvs() {
    for discard in [false, true] {
        let mut units = reordered();
        units.insert(units.len() - 1, prefix(0, EQUAL.to_vec()));
        units.push(nal(VvcNaluType::EosNut, &[]));
        let mut next = nals(&VTM[..306]);
        if discard {
            next[5] = edit(&next[5], |idr| idr[2] |= 0x08);
        }
        units.extend(next);
        let events = release(&assemble(units));
        assert_eq!(events.len(), if discard { 1 } else { 2 });
        assert_eq!((events[0].id, events[0].source.id), (2, 2));
        if !discard {
            assert_eq!((events[1].id, events[1].source.id), (1, 2));
        }
    }
}
